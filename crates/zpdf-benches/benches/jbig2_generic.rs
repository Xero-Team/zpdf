//! Criterion benchmark for JBIG2 arithmetic generic-region decoding (#172).
//!
//! Measures both a large sparse page (`2550×3300`, modeled after
//! `GHOSTSCRIPT-693513-4.pdf`, exercising packed-word MPS fast runs) and a
//! dense patterned `512×512` region (exercising incremental sliding-window
//! context updates without long uniform runs).

use std::hint::black_box;
use std::time::Duration;

use criterion::{Criterion, Throughput, criterion_group, criterion_main};
use zpdf_core::{PdfDict, PdfName, PdfObject};
use zpdf_parser::filters::decode_stream;

/// Minimal T.88 Annex E MQ encoder to synthesize self-contained JBIG2 generic
/// region streams for reproducible benchmarks without external PDF fixtures.
struct MqEncoder {
    a: u32,
    c: u32,
    ct: i32,
    b: u32,
    first: bool,
    out: Vec<u8>,
}

#[rustfmt::skip]
const QE_TABLE: [(u16, u8, u8, u8); 47] = [
    (0x5601,  1,  1, 1), (0x3401,  2,  6, 0), (0x1801,  3,  9, 0), (0x0AC1,  4, 12, 0),
    (0x0521,  5, 29, 0), (0x0221, 38, 33, 0), (0x5601,  7,  6, 1), (0x5401,  8, 14, 0),
    (0x4801,  9, 14, 0), (0x3801, 10, 14, 0), (0x3001, 11, 17, 0), (0x2401, 12, 18, 0),
    (0x1C01, 13, 20, 0), (0x1601, 29, 21, 0), (0x5601, 15, 14, 1), (0x5401, 16, 14, 0),
    (0x5101, 17, 15, 0), (0x4801, 18, 16, 0), (0x3801, 19, 17, 0), (0x3401, 20, 18, 0),
    (0x3001, 21, 19, 0), (0x2801, 22, 19, 0), (0x2401, 23, 20, 0), (0x2201, 24, 21, 0),
    (0x1C01, 25, 22, 0), (0x1801, 26, 23, 0), (0x1601, 27, 24, 0), (0x1401, 28, 25, 0),
    (0x1201, 29, 26, 0), (0x1101, 30, 27, 0), (0x0AC1, 31, 28, 0), (0x09C1, 32, 29, 0),
    (0x08A1, 33, 30, 0), (0x0521, 34, 31, 0), (0x0441, 35, 32, 0), (0x02A1, 36, 33, 0),
    (0x0221, 37, 34, 0), (0x0141, 38, 35, 0), (0x0111, 39, 36, 0), (0x0085, 40, 37, 0),
    (0x0049, 41, 38, 0), (0x0025, 42, 39, 0), (0x0015, 43, 40, 0), (0x0009, 44, 41, 0),
    (0x0005, 45, 42, 0), (0x0001, 45, 43, 0), (0x5601, 46, 46, 0),
];

impl MqEncoder {
    fn new() -> Self {
        Self {
            a: 0x8000,
            c: 0,
            ct: 12,
            b: 0,
            first: true,
            out: Vec::new(),
        }
    }

    fn emit(&mut self, byte: u8) {
        if !self.first {
            self.out.push(self.b as u8);
        }
        self.first = false;
        self.b = byte as u32;
    }

    fn byte_out(&mut self) {
        if self.b == 0xFF {
            self.emit((self.c >> 20) as u8);
            self.c &= 0xFFFFF;
            self.ct = 7;
        } else if self.c < 0x800_0000 {
            self.emit((self.c >> 19) as u8);
            self.c &= 0x7FFFF;
            self.ct = 8;
        } else {
            self.b += 1;
            if self.b == 0xFF {
                self.c &= 0x7FF_FFFF;
                self.emit((self.c >> 20) as u8);
                self.c &= 0xFFFFF;
                self.ct = 7;
            } else {
                self.emit((self.c >> 19) as u8);
                self.c &= 0x7FFFF;
                self.ct = 8;
            }
        }
    }

    fn renorm(&mut self) {
        loop {
            self.a <<= 1;
            self.c <<= 1;
            self.ct -= 1;
            if self.ct == 0 {
                self.byte_out();
            }
            if self.a & 0x8000 != 0 {
                break;
            }
        }
    }

    #[inline(always)]
    fn encode(&mut self, cx: &mut [u8], idx: usize, bit: u8) {
        let state = cx[idx];
        let mut i = (state >> 1) as usize;
        let mut mps = state & 1;
        let (qe16, nmps, nlps, switch) = QE_TABLE[i];
        let qe = qe16 as u32;

        self.a -= qe;
        if bit == mps {
            if self.a & 0x8000 == 0 {
                if self.a < qe {
                    self.a = qe;
                } else {
                    self.c += qe;
                }
                i = nmps as usize;
                self.renorm();
            } else {
                self.c += qe;
                return;
            }
        } else {
            if self.a < qe {
                self.c += qe;
            } else {
                self.a = qe;
            }
            if switch == 1 {
                mps ^= 1;
            }
            i = nlps as usize;
            self.renorm();
        }
        cx[idx] = ((i as u8) << 1) | mps;
    }

    fn finish(mut self) -> Vec<u8> {
        let temp = self.c + self.a;
        self.c |= 0xFFFF;
        if self.c >= temp {
            self.c -= 0x8000;
        }
        self.c <<= self.ct;
        self.byte_out();
        self.c <<= self.ct;
        self.byte_out();
        if !self.first {
            self.out.push(self.b as u8);
        }
        self.out.push(0xFF);
        self.out.push(0xAC);
        self.out
    }
}

fn push_segment(stream: &mut Vec<u8>, num: u32, seg_type: u8, payload: &[u8]) {
    stream.extend_from_slice(&num.to_be_bytes());
    stream.push(seg_type & 0x3F);
    stream.push(0); // 0 referred-to segments
    stream.push(1); // page 1
    stream.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    stream.extend_from_slice(payload);
}

fn build_generic_stream(width: u32, height: u32, pixel_at: impl Fn(usize, usize) -> u8) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let mut grid = vec![0u8; w * h];
    for y in 0..h {
        for x in 0..w {
            grid[y * w + x] = pixel_at(x, y);
        }
    }
    let get = |x: i64, y: i64| -> usize {
        if x < 0 || y < 0 || x >= w as i64 || y >= h as i64 {
            0
        } else {
            grid[y as usize * w + x as usize] as usize
        }
    };

    let mut enc = MqEncoder::new();
    let mut cx = vec![0u8; 1 << 16];
    for y in 0..h as i64 {
        for x in 0..w as i64 {
            // Template 0 nominal AT: [(3,-1), (-3,-1), (2,-2), (-2,-2)]
            let ctx = get(x - 1, y)
                | (get(x - 2, y) << 1)
                | (get(x - 3, y) << 2)
                | (get(x - 4, y) << 3)
                | (get(x + 3, y - 1) << 4)
                | (get(x + 2, y - 1) << 5)
                | (get(x + 1, y - 1) << 6)
                | (get(x, y - 1) << 7)
                | (get(x - 1, y - 1) << 8)
                | (get(x - 2, y - 1) << 9)
                | (get(x - 3, y - 1) << 10)
                | (get(x + 2, y - 2) << 11)
                | (get(x + 1, y - 2) << 12)
                | (get(x, y - 2) << 13)
                | (get(x - 1, y - 2) << 14)
                | (get(x - 2, y - 2) << 15);
            enc.encode(&mut cx, ctx, grid[y as usize * w + x as usize]);
        }
    }
    let mq_bytes = enc.finish();

    let mut stream = Vec::new();
    // Page Information segment (type 48).
    let mut page_info = Vec::with_capacity(19);
    page_info.extend_from_slice(&width.to_be_bytes());
    page_info.extend_from_slice(&height.to_be_bytes());
    page_info.extend_from_slice(&0u32.to_be_bytes()); // x res
    page_info.extend_from_slice(&0u32.to_be_bytes()); // y res
    page_info.push(0); // flags
    page_info.extend_from_slice(&0u16.to_be_bytes()); // striping
    push_segment(&mut stream, 1, 48, &page_info);

    // Immediate Generic Region segment (type 38), template 0, nominal AT, TPGDON=0.
    let mut generic = Vec::with_capacity(17 + 1 + 8 + mq_bytes.len());
    generic.extend_from_slice(&width.to_be_bytes());
    generic.extend_from_slice(&height.to_be_bytes());
    generic.extend_from_slice(&0u32.to_be_bytes()); // x
    generic.extend_from_slice(&0u32.to_be_bytes()); // y
    generic.push(0); // OR
    generic.push(0); // flags: mmr=0, template=0, tpgdon=0
    generic.extend_from_slice(&[3u8, (-1i8) as u8, (-3i8) as u8, (-1i8) as u8]);
    generic.extend_from_slice(&[2u8, (-2i8) as u8, (-2i8) as u8, (-2i8) as u8]);
    generic.extend_from_slice(&mq_bytes);
    push_segment(&mut stream, 2, 38, &generic);

    // End of Page (type 49).
    push_segment(&mut stream, 3, 49, &[]);
    stream
}

fn bench_jbig2_generic(c: &mut Criterion) {
    let sparse_stream = build_generic_stream(2550, 3300, |x, y| {
        u8::from((1200..1350).contains(&x) && (1600..1640).contains(&y))
    });
    let dense_stream = build_generic_stream(512, 512, |x, y| {
        let cell_x = x % 12;
        let cell_y = y % 16;
        let stroke = (cell_x == 2 || cell_x == 9) && (2..13).contains(&cell_y)
            || (cell_y == 2 || cell_y == 7) && (2..=9).contains(&cell_x);
        u8::from(stroke ^ (((x * 7 + y * 13) % 29) == 0))
    });

    let mut dict = PdfDict::new();
    dict.insert(
        PdfName::new("Filter"),
        PdfObject::Name(PdfName::new("JBIG2Decode")),
    );
    let mut group = c.benchmark_group("jbig2_generic");
    group.warm_up_time(Duration::from_millis(300));
    group.measurement_time(Duration::from_secs(2));
    group.sample_size(20);

    group.throughput(Throughput::Elements(2550 * 3300));
    group.bench_function("sparse_2550x3300_t0", |b| {
        b.iter(|| black_box(decode_stream(&sparse_stream, &dict).unwrap()));
    });

    group.throughput(Throughput::Elements(512 * 512));
    group.bench_function("dense_512x512_t0", |b| {
        b.iter(|| black_box(decode_stream(&dense_stream, &dict).unwrap()));
    });

    group.finish();
}

criterion_group!(benches, bench_jbig2_generic);
criterion_main!(benches);
