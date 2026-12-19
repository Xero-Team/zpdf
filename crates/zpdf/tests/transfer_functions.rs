//! Regression tests for Issue #167: ExtGState `/TR` and `/TR2` transfer
//! functions (ISO 32000-1 §10.5, Table 58).

#![cfg(feature = "cpu-render")]

use zpdf::cpu::CpuRenderer;
use zpdf::{PageInterpretOptions, PdfDocument, RenderBackend};

fn assemble(objs: &[Vec<u8>]) -> Vec<u8> {
    let mut out = b"%PDF-1.4\n".to_vec();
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

fn render_rgb_at(pdf: Vec<u8>, x: u32, y_pdf: u32) -> [u8; 4] {
    let doc = PdfDocument::open(pdf).expect("open pdf");
    let page = zpdf::interpret_page(&doc, 0, PageInterpretOptions::default()).expect("interpret");
    let rendered = CpuRenderer::new()
        .with_fonts(&page.fonts)
        .with_images(&page.images)
        .render_display_list(&page.display_list, 1.0)
        .expect("render");
    let row = rendered.height - 1 - y_pdf;
    let o = ((row * rendered.width + x) * 4) as usize;
    [
        rendered.data[o],
        rendered.data[o + 1],
        rendered.data[o + 2],
        rendered.data[o + 3],
    ]
}

#[test]
fn inverting_tr_turns_black_to_white_for_fills_images_and_shadings() {
    // Gray background (0.5) so white (255) is clearly distinct from black (0)
    // and from the backdrop (128).
    // - Left strip (x=10..50): solid black fill set BEFORE /GSInv gs -> must be white
    // - Middle-left (x=60..100): black 2x2 image drawn normal (black)
    // - Middle-right (x=110..150): SAME black 2x2 image drawn under /GSInv gs (white)
    // - Right strip (x=160..200): black axial shading under /GSInv gs (white)
    let content = b"0.5 g 0 0 220 100 re f\n\
                    q 0 0 0 rg /GSInv gs 10 10 40 80 re f Q\n\
                    q 40 0 0 80 60 10 cm /ImBlack Do Q\n\
                    q /GSInv gs 40 0 0 80 110 10 cm /ImBlack Do Q\n\
                    q /GSInv gs 160 10 40 80 re W n /ShBlack sh Q";

    let inv_fn = b"<< /FunctionType 2 /Domain [0 1] /C0 [1] /C1 [0] /N 1 >>".to_vec();
    let gs_inv = b"<< /Type /ExtGState /TR 5 0 R >>".to_vec();
    let img_black = stream_obj(
        "/Type /XObject /Subtype /Image /Width 2 /Height 2 /ColorSpace /DeviceRGB /BitsPerComponent 8",
        &[0u8; 12],
    );
    let sh_black =
        b"<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [160 0 200 0] /Extend [true true] \
        /Function << /FunctionType 2 /Domain [0 1] /C0 [0 0 0] /C1 [0 0 0] /N 1 >> >>"
            .to_vec();

    let pdf = assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 220 100] /Contents 4 0 R \
          /Resources << /ExtGState << /GSInv 6 0 R >> /XObject << /ImBlack 7 0 R >> \
                        /Shading << /ShBlack 8 0 R >> >> >>"
            .to_vec(),
        stream_obj("", content),
        inv_fn,
        gs_inv,
        img_black,
        sh_black,
    ]);

    let doc = PdfDocument::open(pdf).expect("open pdf");
    let page = zpdf::interpret_page(&doc, 0, PageInterpretOptions::default()).expect("interpret");
    let rendered = CpuRenderer::new()
        .with_fonts(&page.fonts)
        .with_images(&page.images)
        .render_display_list(&page.display_list, 1.0)
        .expect("render");
    let px = |x: u32, y_pdf: u32| -> [u8; 4] {
        let row = rendered.height - 1 - y_pdf;
        let o = ((row * rendered.width + x) * 4) as usize;
        [
            rendered.data[o],
            rendered.data[o + 1],
            rendered.data[o + 2],
            rendered.data[o + 3],
        ]
    };

    assert_eq!(
        px(30, 50),
        [255, 255, 255, 255],
        "fill under inverting /TR must be white"
    );
    assert_eq!(
        px(80, 50),
        [0, 0, 0, 255],
        "normal image draw must remain black"
    );
    assert_eq!(
        px(130, 50),
        [255, 255, 255, 255],
        "same image under inverting /TR must be white"
    );
    assert_eq!(
        px(180, 50),
        [255, 255, 255, 255],
        "shading under inverting /TR must be white"
    );
}

#[test]
fn tr2_precedence_default_reset_and_four_channel_array() {
    // 1. /GSInv sets inverting /TR; /GSTr2Default has BOTH /TR (invert) and /TR2 /Default:
    //    /TR2 must win and reset to identity (black stays black).
    // 2. /GSR4 sets 4-channel array [invert, /Identity, /Identity, /Identity]:
    //    black (0, 0, 0) turns pure red (255, 0, 0).
    let content = b"0.5 g 0 0 160 80 re f\n\
                    q /GSInv gs /GSTr2Default gs 0 0 0 rg 10 10 40 60 re f Q\n\
                    q /GSR4 gs 0 0 0 rg 60 10 40 60 re f Q\n\
                    q /GSInv gs /GSIdent gs 0 0 0 rg 110 10 40 60 re f Q";

    let inv_fn = b"<< /FunctionType 2 /Domain [0 1] /C0 [1] /C1 [0] /N 1 >>".to_vec();
    let gs_inv = b"<< /Type /ExtGState /TR 5 0 R >>".to_vec();
    let gs_tr2_default = b"<< /Type /ExtGState /TR 5 0 R /TR2 /Default >>".to_vec();
    let gs_r4 = b"<< /Type /ExtGState /TR2 [5 0 R /Identity /Identity /Identity] >>".to_vec();
    let gs_ident = b"<< /Type /ExtGState /TR /Identity >>".to_vec();

    let pdf = assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 160 80] /Contents 4 0 R \
          /Resources << /ExtGState << /GSInv 6 0 R /GSTr2Default 7 0 R /GSR4 8 0 R /GSIdent 9 0 R >> >> >>"
            .to_vec(),
        stream_obj("", content),
        inv_fn,
        gs_inv,
        gs_tr2_default,
        gs_r4,
        gs_ident,
    ]);

    assert_eq!(
        render_rgb_at(pdf.clone(), 30, 40),
        [0, 0, 0, 255],
        "/TR2 /Default must override /TR"
    );
    assert_eq!(
        render_rgb_at(pdf.clone(), 80, 40),
        [255, 0, 0, 255],
        "4-channel /TR2 must invert only red"
    );
    assert_eq!(
        render_rgb_at(pdf, 130, 40),
        [0, 0, 0, 255],
        "/TR /Identity must reset transfer"
    );
}
