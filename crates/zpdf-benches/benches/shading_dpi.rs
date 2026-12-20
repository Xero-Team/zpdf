//! Benchmark comparing thumbnail shading rasterization with DPI-aware scaling
//! (`with_shading_scale`) against the legacy unscaled 768 px cap (Issue #163).
//!
//! Run:
//!   cargo bench -p zpdf-benches --bench shading_dpi

use criterion::{criterion_group, criterion_main, Criterion};
use std::hint::black_box;
use zpdf::{ContentInterpreter, ImageCache, PdfDocument, RenderBackend};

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
    out.extend_from_slice(format!("xref\n0 {n}\n").as_bytes());
    out.extend_from_slice(b"0000000000 65535 f \n");
    for off in &offsets {
        out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!("trailer\n<< /Size {n} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n").as_bytes(),
    );
    out
}

fn stream_obj(dict: &str, content: &[u8]) -> Vec<u8> {
    let mut v = format!("<< {dict} /Length {} >>\nstream\n", content.len()).into_bytes();
    v.extend_from_slice(content);
    v.extend_from_slice(b"\nendstream");
    v
}

/// US Letter (612×792 pt) page with a full-page axial gradient and four small
/// Type 4 Gouraud meshes.
fn build_shading_page_pdf() -> Vec<u8> {
    let enc_x = |x: f64| -> [u8; 2] { ((x / 612.0 * 65535.0).round() as u16).to_be_bytes() };
    let enc_y = |y: f64| -> [u8; 2] { ((y / 792.0 * 65535.0).round() as u16).to_be_bytes() };
    let mut mesh = Vec::new();
    for (x, y, rgb) in [
        (50.0, 50.0, [255u8, 40, 40]),
        (130.0, 50.0, [40, 220, 40]),
        (50.0, 130.0, [40, 40, 255]),
        (130.0, 130.0, [240, 220, 40]),
    ] {
        mesh.push(if mesh.is_empty() { 0 } else { 1 });
        mesh.extend_from_slice(&enc_x(x));
        mesh.extend_from_slice(&enc_y(y));
        mesh.extend_from_slice(&rgb);
    }
    // Keep the corner outside the ramp so both scales exercise rasterization.
    let axial =
        b"<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [1 1 612 792] /Extend [false true] \
        /Function << /FunctionType 2 /Domain [0 1] /C0 [0.9 0.2 0.1] /C1 [0.1 0.3 0.9] /N 1 >> >>"
            .to_vec();
    let mesh_dict = "/ShadingType 4 /ColorSpace /DeviceRGB \
        /BitsPerCoordinate 16 /BitsPerComponent 8 /BitsPerFlag 8 \
        /Decode [0 612 0 792 0 1 0 1 0 1]";
    let content = b"/ShAxial sh\n\
                    q /ShMesh sh Q\n\
                    q 1 0 0 1 200 0 cm /ShMesh sh Q\n\
                    q 1 0 0 1 0 300 cm /ShMesh sh Q\n\
                    q 1 0 0 1 200 300 cm /ShMesh sh Q";

    assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R \
          /Resources << /Shading << /ShAxial 5 0 R /ShMesh 6 0 R >> >> >>"
            .to_vec(),
        stream_obj("", content),
        axial,
        stream_obj(mesh_dict, &mesh),
    ])
}

fn bench_shading_dpi(c: &mut Criterion) {
    let pdf_bytes = build_shading_page_pdf();
    let doc = PdfDocument::open(pdf_bytes).expect("open shading PDF");
    let page = doc.page(0).expect("page 0");
    let content = doc.page_content_bytes(&page).expect("content bytes");

    let mut group = c.benchmark_group("shading_dpi");
    group.sample_size(20);

    let thumb_scale = 0.25_f32; // 18 DPI thumbnail (~153×198 px)
    group.bench_function("thumbnail_18dpi_unscaled_legacy", |b| {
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
                .render_display_list(&dl, thumb_scale)
                .expect("render");
            black_box(rendered.data.len())
        })
    });

    group.bench_function("thumbnail_18dpi_dpi_aware", |b| {
        b.iter(|| {
            let mut fonts = doc.load_page_fonts(&page);
            let mut images = ImageCache::new();
            let dl = ContentInterpreter::new(page.effective_box())
                .with_fonts(&mut fonts)
                .with_document(doc.file(), &page.resources)
                .with_images(&mut images)
                .with_shading_scale(thumb_scale)
                .interpret(&content);
            let rendered = zpdf::cpu::CpuRenderer::new()
                .with_fonts(&fonts)
                .with_images(&images)
                .render_display_list(&dl, thumb_scale)
                .expect("render");
            black_box(rendered.data.len())
        })
    });

    group.finish();
}

criterion_group!(benches, bench_shading_dpi);
criterion_main!(benches);
