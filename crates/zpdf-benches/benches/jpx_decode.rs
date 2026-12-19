//! Benchmark comparing 72 DPI rendering of a page with a large (1024×1024)
//! JPEG 2000 image drawn at small page size (128×128 pt) with and without
//! `with_image_downscale` / JPX `target_resolution` (Issue #169).
//!
//! Run:
//!   cargo bench -p zpdf-benches --bench jpx_decode

use criterion::{criterion_group, criterion_main, Criterion};
use std::hint::black_box;
use zpdf::{ContentInterpreter, ImageCache, PdfDocument, RenderBackend};

const LARGE_RGB_JP2: &[u8] = include_bytes!("../../zpdf-image/tests/fixtures/large_rgb.jp2");

fn assemble(objs: &[Vec<u8>]) -> Vec<u8> {
    let mut out = b"%PDF-1.7\n%\xe2\xe3\xcf\xd3\n".to_vec();
    let mut offsets = Vec::with_capacity(objs.len());
    for (i, body) in objs.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n", i + 1).as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    }
    let xref_pos = out.len();
    let n = objs.len() + 1;
    out.extend_from_slice(format!("xref\n0 {n}\n0000000000 65535 f \n").as_bytes());
    for off in &offsets {
        out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!("trailer\n<< /Size {n} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n").as_bytes(),
    );
    out
}

fn stream_obj(dict: &str, data: &[u8]) -> Vec<u8> {
    let mut out = format!("<< {dict} /Length {} >>\nstream\n", data.len()).into_bytes();
    out.extend_from_slice(data);
    out.extend_from_slice(b"\nendstream");
    out
}

fn build_large_jpx_page_pdf() -> Vec<u8> {
    let img_obj = stream_obj(
        "/Type /XObject /Subtype /Image /Width 1024 /Height 1024 /Filter /JPXDecode",
        LARGE_RGB_JP2,
    );
    assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R \
          /Resources << /XObject << /Im0 5 0 R >> >> >>"
            .to_vec(),
        stream_obj("", b"q 128 0 0 128 36 36 cm /Im0 Do Q"),
        img_obj,
    ])
}

fn bench_jpx_decode(c: &mut Criterion) {
    let pdf_bytes = build_large_jpx_page_pdf();
    let doc = PdfDocument::open(pdf_bytes).expect("open jpx PDF");
    let page = doc.page(0).expect("page 0");
    let content = doc.page_content_bytes(&page).expect("content bytes");

    let mut group = c.benchmark_group("jpx_decode_72dpi");
    group.sample_size(20);

    group.bench_function("full_resolution", |b| {
        b.iter(|| {
            let mut fonts = doc.load_page_fonts(&page);
            let mut images = ImageCache::new();
            let dl = ContentInterpreter::new(page.effective_box())
                .with_fonts(&mut fonts)
                .with_document(doc.file(), &page.resources)
                .with_images(&mut images)
                .interpret(&content);
            let rendered = zpdf::cpu::CpuRenderer::new()
                .with_fonts(&fonts)
                .with_images(&images)
                .render_display_list(&dl, 1.0)
                .expect("render");
            black_box(rendered.data.len())
        })
    });

    group.bench_function("reduced_resolution_target", |b| {
        b.iter(|| {
            let mut fonts = doc.load_page_fonts(&page);
            let mut images = ImageCache::new();
            let dl = ContentInterpreter::new(page.effective_box())
                .with_fonts(&mut fonts)
                .with_document(doc.file(), &page.resources)
                .with_images(&mut images)
                .with_image_downscale(1.0)
                .interpret(&content);
            let rendered = zpdf::cpu::CpuRenderer::new()
                .with_fonts(&fonts)
                .with_images(&images)
                .render_display_list(&dl, 1.0)
                .expect("render");
            black_box(rendered.data.len())
        })
    });

    group.finish();
}

criterion_group!(benches, bench_jpx_decode);
criterion_main!(benches);
