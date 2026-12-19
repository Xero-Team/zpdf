//! Regression tests for Issue #169: reduced-resolution JPEG 2000 decoding for
//! small draws (`DecodeSettings::target_resolution`).

#![cfg(feature = "cpu-render")]

use zpdf::cpu::CpuRenderer;
use zpdf::display_list::RenderCommand;
use zpdf::{PageInterpretOptions, PdfDocument, RenderBackend};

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

fn jpx_page_pdf(media_box: &str, content: &[u8]) -> Vec<u8> {
    let img_obj = stream_obj(
        "/Type /XObject /Subtype /Image /Width 1024 /Height 1024 /Filter /JPXDecode",
        LARGE_RGB_JP2,
    );
    assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        format!(
            "<< /Type /Page /Parent 2 0 R /MediaBox [{media_box}] /Contents 4 0 R \
             /Resources << /XObject << /Im0 5 0 R >> >> >>"
        )
        .into_bytes(),
        stream_obj("", content),
        img_obj,
    ])
}

#[test]
fn small_jpx_render_decodes_reduced_resolution_and_keeps_exact_page_dimensions() {
    let pdf = jpx_page_pdf("0 0 200 200", b"q 200 0 0 200 0 0 cm /Im0 Do Q");
    let doc = PdfDocument::open(pdf).expect("open pdf");

    let full_page = zpdf::interpret_page(&doc, 0, PageInterpretOptions::default()).expect("full");
    let mut reduced_opts = PageInterpretOptions::default();
    reduced_opts.image_downscale = Some(1.0);
    let reduced_page = zpdf::interpret_page(&doc, 0, reduced_opts).expect("reduced");

    let dims_of = |page: &zpdf::InterpretedPage| -> Vec<(u32, u32)> {
        page.display_list
            .commands
            .iter()
            .filter_map(|cmd| match cmd {
                RenderCommand::DrawImage(d) => {
                    page.images.get(d.image_id).map(|i| (i.width, i.height))
                }
                _ => None,
            })
            .collect()
    };
    assert_eq!(dims_of(&full_page), vec![(1024, 1024)]);
    let reduced_dims = dims_of(&reduced_page);
    assert_eq!(reduced_dims.len(), 1);
    assert!(
        reduced_dims[0].0 < 1024 && reduced_dims[0].1 < 1024,
        "expected reduced-resolution JPX image in cache, got {reduced_dims:?}"
    );

    let full_rendered = CpuRenderer::new()
        .with_fonts(&full_page.fonts)
        .with_images(&full_page.images)
        .render_display_list(&full_page.display_list, 1.0)
        .expect("render full");
    let reduced_rendered = CpuRenderer::new()
        .with_fonts(&reduced_page.fonts)
        .with_images(&reduced_page.images)
        .render_display_list(&reduced_page.display_list, 1.0)
        .expect("render reduced");
    assert_eq!(
        (reduced_rendered.width, reduced_rendered.height),
        (200, 200)
    );
    assert_eq!(reduced_rendered.data.len(), full_rendered.data.len());

    let mean_diff = full_rendered
        .data
        .iter()
        .zip(&reduced_rendered.data)
        .map(|(&a, &b)| u64::from(a.abs_diff(b)))
        .sum::<u64>() as f64
        / full_rendered.data.len() as f64;
    assert!(
        mean_diff < 4.0,
        "reduced-resolution JPX render should closely match full render, got mean_diff={mean_diff:.3}"
    );
}

#[test]
fn small_then_large_draw_of_same_jpx_redecodes_full_resolution() {
    let pdf = jpx_page_pdf(
        "0 0 1024 1024",
        b"q 128 0 0 128 0 0 cm /Im0 Do Q\nq 1024 0 0 1024 0 0 cm /Im0 Do Q",
    );
    let doc = PdfDocument::open(pdf).expect("open pdf");
    let mut opts = PageInterpretOptions::default();
    opts.image_downscale = Some(1.0);
    let page = zpdf::interpret_page(&doc, 0, opts).expect("interpret");
    let dims: Vec<(u32, u32)> = page
        .display_list
        .commands
        .iter()
        .filter_map(|cmd| match cmd {
            RenderCommand::DrawImage(d) => page.images.get(d.image_id).map(|i| (i.width, i.height)),
            _ => None,
        })
        .collect();
    assert_eq!(dims.len(), 2);
    assert!(
        dims[0].0 < 1024 && dims[0].1 < 1024,
        "first small draw should decode reduced resolution, got {:?}",
        dims[0]
    );
    assert_eq!(
        dims[1],
        (1024, 1024),
        "second full-size draw must re-decode at full resolution"
    );
}
