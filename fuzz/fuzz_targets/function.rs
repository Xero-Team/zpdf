#![no_main]
//! Fuzz PDF function parsing and evaluation (`zpdf_color::PdfFunction`):
//! Type 0 (Sampled), Type 2 (Exponential), Type 3 (Stitching / arbitrary PDF
//! object graph), and Type 4 (PostScript calculator).
//!
//! Invariant: never panic, never hang, never over-allocate.

use libfuzzer_sys::fuzz_target;
use zpdf_color::PdfFunction;
use zpdf_core::{ParseLimits, PdfDict, PdfName, PdfObject};
use zpdf_parser::ObjectParser;

const BPS_CHOICES: &[i64] = &[1, 2, 4, 8, 12, 16, 24, 32];

fn exercise_function(f: &PdfFunction) {
    let n_in = f.n_inputs().min(16);
    if n_in == 0 {
        return;
    }
    let _ = f.n_outputs();
    let _ = f.estimated_cost();
    let _ = f.heap_bytes();
    let _ = f.eval_work_estimate();
    for sample in [0.0f64, 0.25, 0.5, 1.0, -1.0, 2.0, f64::NAN] {
        let inputs = vec![sample; n_in];
        let _ = f.eval(&inputs);
    }
}

fuzz_target!(|data: &[u8]| {
    let (&hdr, rest) = match data.split_first() {
        Some(pair) => pair,
        None => return,
    };
    let mut no_resolve = |_id| None;

    match hdr & 0b11 {
        0 => {
            // Type 4: PostScript calculator function.
            let n_in = usize::from((hdr >> 2) & 0b11) + 1;
            let n_out = usize::from((hdr >> 4) & 0b11) + 1;
            let mut dict = PdfDict::new();
            dict.insert(PdfName::new("FunctionType"), PdfObject::Integer(4));
            dict.insert(
                PdfName::new("Domain"),
                PdfObject::Array(
                    (0..n_in)
                        .flat_map(|_| [PdfObject::Real(0.0), PdfObject::Real(1.0)])
                        .collect(),
                ),
            );
            dict.insert(
                PdfName::new("Range"),
                PdfObject::Array(
                    (0..n_out)
                        .flat_map(|_| [PdfObject::Real(0.0), PdfObject::Real(1.0)])
                        .collect(),
                ),
            );
            if let Some(f) = PdfFunction::parse(&dict, Some(rest), &mut no_resolve) {
                exercise_function(&f);
            }
        }
        1 => {
            // Type 0: Sampled function.
            let (&meta, stream) = match rest.split_first() {
                Some(pair) => pair,
                None => return,
            };
            let n_in = usize::from((hdr >> 2) & 0b1) + 1;
            let n_out = usize::from((hdr >> 3) & 0b11) + 1;
            let bps = BPS_CHOICES[(meta as usize) % BPS_CHOICES.len()];
            let order = if meta & 0x80 != 0 { 3 } else { 1 };
            let dim_size = i64::from((meta >> 3) & 0x0f).max(2);

            let mut dict = PdfDict::new();
            dict.insert(PdfName::new("FunctionType"), PdfObject::Integer(0));
            dict.insert(
                PdfName::new("Domain"),
                PdfObject::Array(
                    (0..n_in)
                        .flat_map(|_| [PdfObject::Real(0.0), PdfObject::Real(1.0)])
                        .collect(),
                ),
            );
            dict.insert(
                PdfName::new("Range"),
                PdfObject::Array(
                    (0..n_out)
                        .flat_map(|_| [PdfObject::Real(0.0), PdfObject::Real(1.0)])
                        .collect(),
                ),
            );
            dict.insert(
                PdfName::new("Size"),
                PdfObject::Array(vec![PdfObject::Integer(dim_size); n_in]),
            );
            dict.insert(PdfName::new("BitsPerSample"), PdfObject::Integer(bps));
            dict.insert(PdfName::new("Order"), PdfObject::Integer(order));
            if let Some(f) = PdfFunction::parse(&dict, Some(stream), &mut no_resolve) {
                exercise_function(&f);
            }
        }
        2 => {
            // Type 2: Exponential interpolation function.
            let n = if let Some(&b) = rest.first() {
                (f64::from(b) - 128.0) / 32.0
            } else {
                1.0
            };
            let mut dict = PdfDict::new();
            dict.insert(PdfName::new("FunctionType"), PdfObject::Integer(2));
            dict.insert(
                PdfName::new("Domain"),
                PdfObject::Array(vec![PdfObject::Real(0.0), PdfObject::Real(1.0)]),
            );
            dict.insert(PdfName::new("N"), PdfObject::Real(n));
            if rest.len() >= 7 {
                dict.insert(
                    PdfName::new("C0"),
                    PdfObject::Array(
                        rest[1..4]
                            .iter()
                            .map(|&b| PdfObject::Real(f64::from(b) / 255.0))
                            .collect(),
                    ),
                );
                dict.insert(
                    PdfName::new("C1"),
                    PdfObject::Array(
                        rest[4..7]
                            .iter()
                            .map(|&b| PdfObject::Real(f64::from(b) / 255.0))
                            .collect(),
                    ),
                );
            }
            if let Some(f) = PdfFunction::parse(&dict, None, &mut no_resolve) {
                exercise_function(&f);
            }
        }
        _ => {
            // Arbitrary indirect PDF object parsed into a function (covers
            // Type 3 stitching dicts, malformed entries, and stream objects).
            let limits = ParseLimits {
                max_stream_bytes: 256 * 1024,
                max_decoded_stream_bytes: 256 * 1024,
                ..Default::default()
            };
            let mut wrapped = b"1 0 obj\n".to_vec();
            wrapped.extend_from_slice(rest);
            wrapped.extend_from_slice(b"\nendobj\n");
            if let Ok(obj) = ObjectParser::new(&wrapped, &limits).parse_indirect_at(0) {
                if let Some(f) = PdfFunction::parse_object(&obj, &mut no_resolve) {
                    exercise_function(&f);
                }
            }
        }
    }
});
