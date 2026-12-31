//! SVG↔CPU acceptance harness. Builds the same style of synthetic
//! single-feature corpus as `zpdf/tests/gpu_acceptance.rs`, runs each page
//! through the full pipeline, exports SVG, rasterizes it with resvg (pure
//! Rust, tiny-skia based — an independent SVG implementation), and asserts
//! the result matches the tiny-skia CPU oracle within a small differing-pixel
//! budget.

use zpdf::{ContentInterpreter, ImageCache, PdfDocument, RenderBackend};
use zpdf_svg_export::{display_list_to_svg, SvgOptions};

const SCALE: f32 = 2.0;
const THRESHOLD: u8 = 16;
const MAX_DIFF_PCT: f64 = 1.5;

/// Real embedded TrueType font (not Type3) — its Unicode cmap maps 'A' (0x41)
/// to GID 1, a filled-rectangle outline.
const TEST_TTF: &[u8] = include_bytes!("../../zpdf-font/tests/fixtures/var.ttf");

/// Concatenate 1-based objects with a classic xref table + trailer.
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

/// A 4-object PDF (catalog/pages/page/content) with an empty resource dict.
fn simple_pdf(content: &[u8]) -> Vec<u8> {
    assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R /Resources << >> >>"
            .to_vec(),
        stream_obj("", content),
    ])
}

fn inline_img(w: u32, h: u32, rgb: &[u8]) -> Vec<u8> {
    let mut v = format!("BI /W {w} /H {h} /CS /RGB /BPC 8 ID ").into_bytes();
    v.extend_from_slice(rgb);
    v.extend_from_slice(b" EI");
    v
}

/// A Type3 font PDF: glyph 'sq' (code 65) is a filled square; the page paints "AAA".
fn type3_pdf() -> Vec<u8> {
    let glyph = b"1000 0 d0\n150 150 700 700 re\nf";
    let content = b"0 0 0 rg\nBT /F1 60 Tf 15 70 Td (AAA) Tj ET";
    assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R \
          /Resources << /Font << /F1 5 0 R >> >> >>"
            .to_vec(),
        stream_obj("", content),
        b"<< /Type /Font /Subtype /Type3 /FontBBox [0 0 1000 1000] \
          /FontMatrix [0.001 0 0 0.001 0 0] /CharProcs 6 0 R /Encoding 7 0 R \
          /FirstChar 65 /LastChar 65 /Widths [1000] /Resources << >> >>"
            .to_vec(),
        b"<< /sq 8 0 R >>".to_vec(),
        b"<< /Type /Encoding /Differences [65 /sq] >>".to_vec(),
        stream_obj("", glyph),
    ])
}

/// A Type3 font whose glyph (code 65) is `glyph`, painted by `content`.
fn type3_font_pdf(glyph: &[u8], content: &[u8]) -> Vec<u8> {
    assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R \
          /Resources << /Font << /F1 5 0 R >> >> >>"
            .to_vec(),
        stream_obj("", content),
        b"<< /Type /Font /Subtype /Type3 /FontBBox [0 0 1000 1000] \
          /FontMatrix [0.001 0 0 0.001 0 0] /CharProcs 6 0 R /Encoding 7 0 R \
          /FirstChar 65 /LastChar 65 /Widths [1000] /Resources << >> >>"
            .to_vec(),
        b"<< /g 8 0 R >>".to_vec(),
        b"<< /Type /Encoding /Differences [65 /g] >>".to_vec(),
        stream_obj("", glyph),
    ])
}

/// A stroked Type3 glyph under a scaled text matrix: the stroke width scales
/// with the whole glyph-to-page transform, not just FontMatrix × size.
fn type3_stroke_pdf() -> Vec<u8> {
    type3_font_pdf(
        b"1000 0 d0\n60 w 100 100 m 900 900 l 900 100 l S",
        b"0 0 0 rg\nBT /F1 20 Tf 3 0 0 3 20 40 Tm (AA) Tj ET",
    )
}

/// A bitmap Type3 glyph (an `/ImageMask` inline image, as TeX bitmap fonts
/// emit) painted in red.
fn type3_bitmap_pdf() -> Vec<u8> {
    let mut glyph = b"1000 0 0 0 1000 1000 d1\nq 1000 0 0 1000 0 0 cm \
        BI /W 8 /H 8 /IM true /BPC 1 ID "
        .to_vec();
    glyph.extend_from_slice(&[0xFF, 0xC3, 0xA5, 0x99, 0x99, 0xA5, 0xC3, 0xFF]);
    glyph.extend_from_slice(b" EI Q");
    type3_font_pdf(&glyph, b"1 0 0 rg\nBT /F1 60 Tf 15 70 Td (AAA) Tj ET")
}

/// One image XObject drawn at several places and sizes.
fn repeated_image_pdf() -> Vec<u8> {
    let pixels = [255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0];
    assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R \
          /Resources << /XObject << /Im1 5 0 R >> >> >>"
            .to_vec(),
        stream_obj(
            "",
            b"q 60 0 0 60 10 10 cm /Im1 Do Q q 80 0 0 80 100 20 cm /Im1 Do Q \
              q 0 50 -50 0 80 120 cm /Im1 Do Q",
        ),
        stream_obj(
            "/Type /XObject /Subtype /Image /Width 2 /Height 2 /ColorSpace /DeviceRGB \
             /BitsPerComponent 8",
            &pixels,
        ),
    ])
}

/// One luminosity soft-mask ExtGState applied to several objects.
fn repeated_soft_mask_pdf() -> Vec<u8> {
    assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R \
          /Resources << /ExtGState << /GS1 5 0 R >> >> >>"
            .to_vec(),
        stream_obj(
            "",
            b"q /GS1 gs 0 0 1 rg 10 10 80 80 re f Q q /GS1 gs 1 0 0 rg 60 60 120 120 re f Q",
        ),
        b"<< /Type /ExtGState /SMask << /Type /Mask /S /Luminosity /G 6 0 R >> >>".to_vec(),
        stream_obj(
            "/Type /XObject /Subtype /Form /BBox [0 0 200 200] \
             /Group << /S /Transparency /CS /DeviceGray >>",
            b"1 g 0 0 120 200 re f 0.5 g 120 0 80 200 re f",
        ),
    ])
}

/// Real outline glyph ('A' → GID 1 in `TEST_TTF`) repeated across a grid.
fn outline_text_pdf(font_size: f32) -> Vec<u8> {
    outline_text_with_backdrop(font_size, "")
}

fn outline_text_with_backdrop(font_size: f32, backdrop: &str) -> Vec<u8> {
    let content = format!(
        "{backdrop}\nBT /F1 {font_size} Tf 0 0 0 rg\n\
        20 150 Td (A) Tj 40 0 Td (A) Tj 40 0 Td (A) Tj 40 0 Td (A) Tj\n\
        -120 -50 Td (A) Tj 40 0 Td (A) Tj 40 0 Td (A) Tj 40 0 Td (A) Tj\n\
        -120 -50 Td (A) Tj 40 0 Td (A) Tj 40 0 Td (A) Tj 40 0 Td (A) Tj\nET"
    );
    assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R \
          /Resources << /Font << /F1 5 0 R >> /Shading << /Ramp 8 0 R >> >> >>"
            .to_vec(),
        stream_obj("", content.as_bytes()),
        b"<< /Type /Font /Subtype /TrueType /BaseFont /ZpdfSans /FirstChar 65 \
          /LastChar 65 /Widths [500] /FontDescriptor 6 0 R >>"
            .to_vec(),
        b"<< /Type /FontDescriptor /FontName /ZpdfSans /Flags 32 \
          /FontBBox [0 -200 700 800] /FontFile2 7 0 R >>"
            .to_vec(),
        stream_obj(&format!("/Length1 {}", TEST_TTF.len()), TEST_TTF),
        b"<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [0 0 200 0] /Extend [true true] \
          /Function << /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [0 0 1] /N 1 >> >>"
            .to_vec(),
    ])
}

/// Transparency-group Form XObjects composited with a Multiply blend.
fn blend_groups_pdf(count: usize) -> Vec<u8> {
    let mut content = b"0.9 0.9 0.2 rg 0 0 200 200 re f\n".to_vec();
    for i in 0..count {
        let x = 10 + (i % 8) * 20;
        let y = 10 + (i % 6) * 25;
        content.extend_from_slice(format!("q 1 0 0 1 {x} {y} cm /GS1 gs /Fm1 Do Q\n").as_bytes());
    }
    let form = b"0 0 1 rg 0 0 60 60 re f\n0.2 0.8 0.2 rg 20 20 50 50 re f";
    assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R \
          /Resources << /XObject << /Fm1 5 0 R >> /ExtGState << /GS1 6 0 R >> >> >>"
            .to_vec(),
        stream_obj("", &content),
        stream_obj(
            "/Type /XObject /Subtype /Form /BBox [0 0 60 60] \
             /Group << /Type /Group /S /Transparency /I true >>",
            form,
        ),
        b"<< /Type /ExtGState /BM /Multiply /ca 0.8 /CA 0.8 >>".to_vec(),
    ])
}

fn corpus() -> Vec<(&'static str, Vec<u8>)> {
    let img_a = [255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0];
    let img_b = [0, 255, 255, 255, 0, 255, 255, 255, 255, 0, 0, 0];
    let mut image_rgb = Vec::new();
    image_rgb.extend_from_slice(b"q 70 0 0 70 20 110 cm ");
    image_rgb.extend_from_slice(&inline_img(2, 2, &img_a));
    image_rgb.extend_from_slice(b" Q\nq 70 0 0 70 110 110 cm ");
    image_rgb.extend_from_slice(&inline_img(2, 2, &img_b));
    image_rgb.extend_from_slice(b" Q\nq 80 0 0 -80 60 90 cm ");
    image_rgb.extend_from_slice(&inline_img(2, 2, &img_a));
    image_rgb.extend_from_slice(b" Q");

    let mut img_clip =
        b"1 1 0 rg 0 0 200 200 re f\nq 50 50 100 100 re W n\nq 200 0 0 200 0 0 cm ".to_vec();
    img_clip.extend_from_slice(&inline_img(2, 2, &img_b));
    img_clip.extend_from_slice(b" Q\nQ");

    vec![
        (
            "rect_fills",
            simple_pdf(
                b"0 0 1 rg 20 20 80 80 re f\n0 1 0 rg 110 20 70 70 re f\n\
                  1 0 0 rg 40 120 m 100 190 l 160 120 l h f\n\
                  0 0 0 rg 30 140 140 40 re 60 150 80 20 re f*",
            ),
        ),
        (
            "strokes",
            simple_pdf(
                b"0 0 0 RG 8 w 1 J 1 j 20 30 m 100 170 l 180 30 l S\n\
                  2 w 0 J 0 j 1 0 0 RG 20 100 m 180 100 l S\n\
                  14 w 2 J 0 0 1 RG 40 60 m 160 60 l S",
            ),
        ),
        (
            "strokes_dashed",
            simple_pdf(
                b"0 0 0 RG 4 w [8 4] 0 d 20 30 m 180 30 l S\n\
                  1 0 0 RG 3 w [6] 3 d 20 80 m 180 80 l S\n\
                  0 0 1 RG 5 w [10 5 2 5] 0 d 20 130 m 180 130 l 180 180 l S",
            ),
        ),
        (
            "curves",
            simple_pdf(
                b"0.2 0.4 0.8 rg 30 100 m 30 170 90 170 100 100 c 110 30 170 30 170 100 c f\n\
                  0 0 0 RG 1 w 20 50 m 60 10 140 190 180 150 c S",
            ),
        ),
        (
            "clip",
            simple_pdf(
                b"1 1 0 rg 0 0 200 200 re f\nq 30 30 140 140 re W n\n\
                  0 0 1 rg 0 0 200 200 re f\nq 60 60 120 60 re W n\n\
                  1 0 0 rg 0 0 200 200 re f\nQ\n0 1 0 rg 0 0 200 45 re f\nQ\n\
                  0 0 0 rg 175 175 20 20 re f",
            ),
        ),
        ("image_rgb", simple_pdf(&image_rgb)),
        ("image_under_clip", simple_pdf(&img_clip)),
        ("text_type3", type3_pdf()),
        ("text_outline", outline_text_pdf(40.0)),
        ("blend_group", blend_groups_pdf(6)),
        ("text_type3_stroke", type3_stroke_pdf()),
        ("text_type3_bitmap", type3_bitmap_pdf()),
        ("image_repeated", repeated_image_pdf()),
        ("soft_mask_repeated", repeated_soft_mask_pdf()),
    ]
}

/// Render one PDF via CPU backend and via SVG-export→resvg; return the
/// percentage of pixels whose max channel delta exceeds `THRESHOLD`.
fn compare_svg_vs_cpu(name: &str, pdf: Vec<u8>) -> f64 {
    let doc = PdfDocument::open(pdf).expect("open pdf");
    let page = doc.page(0).expect("page 0");
    let mut fonts = doc.load_page_fonts(&page);
    let content = doc.page_content_bytes(&page).expect("content bytes");
    let mut images = ImageCache::new();
    let dl = ContentInterpreter::new(page.media_box)
        .with_fonts(&mut fonts)
        .with_document(doc.file(), &page.resources)
        .with_images(&mut images)
        .interpret(&content);

    let cpu = zpdf::cpu::CpuRenderer::new()
        .with_fonts(&fonts)
        .with_images(&images)
        .render_display_list(&dl, SCALE)
        .expect("cpu render");

    let svg = display_list_to_svg(&dl, &fonts, &images, &SvgOptions::default());

    let tree = resvg::usvg::Tree::from_data(
        svg.as_bytes(),
        &resvg::usvg::Options::default(),
        &resvg::usvg::Resolvers::default(),
    )
    .unwrap_or_else(|e| panic!("{name}: resvg failed to parse exported SVG: {e}"));
    let mut pixmap = resvg::tiny_skia::Pixmap::new(cpu.width, cpu.height).expect("pixmap alloc");
    let sx = cpu.width as f32 / tree.size().width();
    let sy = cpu.height as f32 / tree.size().height();
    resvg::render(
        &tree,
        resvg::tiny_skia::Transform::from_scale(sx, sy),
        &mut pixmap.as_mut(),
    );

    let svg_px = pixmap.data();
    let total = (cpu.width * cpu.height) as u64;
    let mut diff = 0u64;
    for i in 0..total as usize {
        let b = i * 4;
        let dr = (svg_px[b] as i32 - cpu.data[b] as i32).unsigned_abs();
        let dg = (svg_px[b + 1] as i32 - cpu.data[b + 1] as i32).unsigned_abs();
        let db = (svg_px[b + 2] as i32 - cpu.data[b + 2] as i32).unsigned_abs();
        if dr.max(dg).max(db) > THRESHOLD as u32 {
            diff += 1;
        }
    }
    diff as f64 / total as f64 * 100.0
}

#[test]
fn svg_export_matches_cpu_oracle() {
    let mut failures = Vec::new();
    for (name, pdf) in corpus() {
        let pct = compare_svg_vs_cpu(name, pdf);
        eprintln!("svg fidelity {name}: {pct:.3}% differing pixels");
        if pct > MAX_DIFF_PCT {
            failures.push(format!("{name}: {pct:.3}% > {MAX_DIFF_PCT}%"));
        }
    }
    assert!(failures.is_empty(), "SVG fidelity failures: {failures:?}");
}

/// Export page 0 of `pdf` to SVG.
fn export_svg(pdf: Vec<u8>) -> String {
    let doc = PdfDocument::open(pdf).expect("open pdf");
    let page = doc.page(0).expect("page 0");
    let mut fonts = doc.load_page_fonts(&page);
    let content = doc.page_content_bytes(&page).expect("content bytes");
    let mut images = ImageCache::new();
    let dl = ContentInterpreter::new(page.media_box)
        .with_fonts(&mut fonts)
        .with_document(doc.file(), &page.resources)
        .with_images(&mut images)
        .interpret(&content);
    display_list_to_svg(&dl, &fonts, &images, &SvgOptions::default())
}

#[test]
fn svg_reuses_gradient_and_glyph_definitions_on_the_same_page() {
    let pdf = outline_text_with_backdrop(24.0, "/Ramp sh /Ramp sh");
    let svg = export_svg(pdf.clone());
    assert_eq!(svg.matches("<linearGradient ").count(), 1);
    assert_eq!(svg.matches("fill=\"url(#gr").count(), 2);
    assert_eq!(svg.matches("<path id=\"g").count(), 1);
    assert_eq!(svg.matches("<use href=\"#g").count(), 12);
    assert!(compare_svg_vs_cpu("gradient_with_glyph_uses", pdf) <= MAX_DIFF_PCT);
}

#[test]
fn soft_mask_multiply_sees_the_correct_initial_backdrop() {
    // White multiplied over the default black luminosity backdrop hides the
    // left half. An alpha mask starts transparent and records coverage there.
    // Normal white reveals the next quarter. The last quarter is unpainted.
    for kind in ["Luminosity", "Alpha"] {
        let pdf = assemble(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R \
              /Resources << /ExtGState << /GS 5 0 R >> >> >>"
                .to_vec(),
            stream_obj("", b"/GS gs 0 g 0 0 200 200 re f"),
            format!("<< /Type /ExtGState /SMask << /S /{kind} /G 6 0 R >> >>").into_bytes(),
            stream_obj(
                "/Type /XObject /Subtype /Form /BBox [0 0 200 200] \
                 /Group << /S /Transparency /CS /DeviceGray /I false >> \
                 /Resources << /ExtGState << /Mul << /BM /Multiply >> >> >>",
                b"1 g q /Mul gs 0 0 100 200 re f Q 100 0 50 200 re f",
            ),
        ]);
        let svg = export_svg(pdf.clone());
        assert!(svg.contains("<mask ") && svg.contains("mix-blend-mode:multiply"));
        let diff = compare_svg_vs_cpu(kind, pdf);
        assert!(diff < 0.1, "{kind}: {diff:.3}% differing pixels");
    }
}

#[test]
fn repeated_shading_fills_share_one_svg_gradient_definition() {
    use std::fmt::Write;
    use zpdf::display_list::{Paint, RenderCommand};

    let mut content = String::from("/Pattern cs /P scn\n");
    for y in 0..100 {
        for x in 0..100 {
            writeln!(content, "{x} {y} 1 1 re f").unwrap();
        }
    }
    let mut bounds = String::new();
    for i in 1..256 {
        write!(bounds, "{} ", i as f64 / 256.0).unwrap();
    }
    let pdf = assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R \
           /Resources << /Pattern << /P 5 0 R >> >> >>"
            .to_vec(),
        stream_obj("", content.as_bytes()),
        format!(
            "<< /Type /Pattern /PatternType 2 /Shading << /ShadingType 2 /ColorSpace /DeviceGray \
            /Coords [0 0 100 0] /Extend [true true] /Function << /FunctionType 3 /Domain [0 1] \
            /Functions [{}] /Bounds [{bounds}] /Encode [{}] >> >> >>",
            "6 0 R 7 0 R ".repeat(128),
            "0 1 ".repeat(256)
        )
        .into_bytes(),
        b"<< /FunctionType 2 /Domain [0 1] /C0 [0] /C1 [0] /N 1 >>".to_vec(),
        b"<< /FunctionType 2 /Domain [0 1] /C0 [1] /C1 [1] /N 1 >>".to_vec(),
    ]);
    let doc = PdfDocument::open(pdf).unwrap();
    let page = doc.page(0).unwrap();
    let mut images = ImageCache::new();
    let dl = ContentInterpreter::new(page.media_box)
        .with_document(doc.file(), &page.resources)
        .with_images(&mut images)
        .interpret(&doc.page_content_bytes(&page).unwrap());
    let mut paints = dl.commands.iter().filter_map(|cmd| match cmd {
        RenderCommand::FillPath {
            paint: Paint::Gradient(gradient),
            ..
        } => Some(gradient),
        _ => None,
    });
    let first = paints.next().expect("native shading");
    assert_eq!(first.stops.len(), 512);
    assert_eq!(paints.clone().count(), 9_999);
    assert!(paints.all(|p| std::sync::Arc::ptr_eq(first, p)));
    let svg = display_list_to_svg(
        &dl,
        &zpdf::FontCache::new(),
        &images,
        &SvgOptions::default(),
    );
    assert_eq!(svg.matches("<linearGradient ").count(), 1);
    assert_eq!(svg.matches("<stop ").count(), 512);
}

#[test]
fn shading_background_and_image_share_one_svg_stroke_mask() {
    for (state, expected, masks) in [("", 0, 1), ("/Half gs", 127, 2)] {
        let content = format!("{state} /Pattern CS /P SCN 8 w 20 20 m 180 180 l S");
        let svg = export_svg(assemble(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R \
          /Resources << /Pattern << /P 5 0 R >> /ExtGState << /Half << \
          /SMask << /S /Luminosity /G 6 0 R >> >> >> >> >>"
                .to_vec(),
            stream_obj("", content.as_bytes()),
            b"<< /Type /Pattern /PatternType 2 /Shading << /ShadingType 2 /ColorSpace /DeviceRGB \
            /Coords [0 0 200 0] /Extend [true true] /Background [0 1 0] /BBox [0 0 120 200] \
            /Function << /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [1 0 0] /N 1 >> >> >>"
                .to_vec(),
            stream_obj(
                "/Type /XObject /Subtype /Form /BBox [0 0 200 200] \
             /Group << /S /Transparency /CS /DeviceGray >>",
                b"0.5 g 0 0 200 200 re f",
            ),
        ]));
        let tree = resvg::usvg::Tree::from_data(
            svg.as_bytes(),
            &resvg::usvg::Options::default(),
            &resvg::usvg::Resolvers::default(),
        )
        .expect("valid SVG");
        let mut pixmap = resvg::tiny_skia::Pixmap::new(200, 200).unwrap();
        let transform = resvg::tiny_skia::Transform::from_scale(
            200.0 / tree.size().width(),
            200.0 / tree.size().height(),
        );
        resvg::render(&tree, transform, &mut pixmap.as_mut());
        // The red layer completely covers the green background inside /BBox.
        // Even at fractional coverage, the only other colour is the white page.
        let mut fractional = 0;
        for y in 130..170 {
            let p = pixmap.pixel(50, y).unwrap();
            assert!(
                p.red() >= 254 && p.green().abs_diff(p.blue()) <= 1,
                "fringe at y={y}: {p:?}"
            );
            if p.green() > expected + 2 && p.green() < 255 {
                fractional += 1;
            }
        }
        assert!(fractional > 0, "expected antialiased coverage");
        let inside = pixmap.pixel(50, 150).unwrap();
        let outside = pixmap.pixel(150, 50).unwrap();
        assert!(inside.green().abs_diff(expected) <= 2, "{inside:?}");
        assert!(
            outside.red().abs_diff(expected) <= 2 && outside.green() == 255,
            "{outside:?}"
        );
        assert_eq!(svg.matches("mask=\"url(#m").count(), masks);
    }
}

/// A repeated image is embedded once and a repeated soft mask defined once;
/// every draw references the shared def.
#[test]
fn repeated_images_and_masks_are_defined_once() {
    let svg = export_svg(repeated_image_pdf());
    assert_eq!(svg.matches("<image ").count(), 1, "{svg}");
    assert_eq!(svg.matches("<use ").count(), 3, "{svg}");

    let svg = export_svg(repeated_soft_mask_pdf());
    assert_eq!(svg.matches("<mask ").count(), 1, "{svg}");
    assert_eq!(svg.matches("mask=\"url(#m").count(), 2, "{svg}");
}

#[test]
fn magnified_image_interpolate_sets_svg_pixelated_rendering() {
    let checker = [0, 0, 0, 255, 255, 255, 255, 255, 255, 0, 0, 0];
    let mut default_content = b"q 80 0 0 80 10 60 cm ".to_vec();
    default_content.extend_from_slice(&inline_img(2, 2, &checker));
    default_content.extend_from_slice(b" Q");

    let mut interp_content =
        b"q 80 0 0 80 10 60 cm BI /W 2 /H 2 /CS /RGB /BPC 8 /I true ID ".to_vec();
    interp_content.extend_from_slice(&checker);
    interp_content.extend_from_slice(b" EI Q");

    let default_pdf = simple_pdf(&default_content);
    let interp_pdf = simple_pdf(&interp_content);

    let default_svg = export_svg(default_pdf.clone());
    assert!(
        default_svg.contains("style=\"image-rendering:pixelated\""),
        "magnified non-interpolated image should emit pixelated rendering: {default_svg}"
    );
    let interp_svg = export_svg(interp_pdf.clone());
    assert!(
        !interp_svg.contains("image-rendering:pixelated"),
        "interpolated image must not force pixelated rendering: {interp_svg}"
    );

    let pct_default = compare_svg_vs_cpu("image_nearest", default_pdf);
    assert!(
        pct_default <= MAX_DIFF_PCT,
        "nearest SVG diff {pct_default:.3}% > {MAX_DIFF_PCT}%"
    );
    let pct_interp = compare_svg_vs_cpu("image_interp", interp_pdf);
    assert!(
        pct_interp <= MAX_DIFF_PCT,
        "interpolated SVG diff {pct_interp:.3}% > {MAX_DIFF_PCT}%"
    );
}
