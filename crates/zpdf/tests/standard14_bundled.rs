//! End-to-end tests for bundled Foxit/PDFium Standard-14 outlines (#158).

use std::sync::Arc;

#[cfg(feature = "embed-standard-14-fonts")]
use zpdf::{display_list::RenderCommand, InterpretedPage};
#[cfg(all(feature = "embed-standard-14-fonts", feature = "cpu-render"))]
use zpdf::{ContentInterpreter, ImageCache, RenderBackend};
use zpdf::{FontProvider, PdfDocument};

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

fn standard14_showcase_pdf() -> Vec<u8> {
    let content = b"\
0 0 0 rg
BT /F1 18 Tf 10 170 Td (Helvetica 123) Tj ET
BT /F2 18 Tf 10 135 Td (Times Roman) Tj ET
BT /F3 18 Tf 10 100 Td (Courier Mono) Tj ET
BT /F4 18 Tf 10 65 Td (ABp) Tj ET
BT /F5 18 Tf 10 30 Td ( !\"#) Tj ET";
    let stream = format!("<< /Length {} >>\nstream\n", content.len())
        .into_bytes()
        .into_iter()
        .chain(content.iter().copied())
        .chain(b"\nendstream".iter().copied())
        .collect::<Vec<u8>>();
    assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 220 200] /Contents 4 0 R \
          /Resources << /Font << /F1 5 0 R /F2 6 0 R /F3 7 0 R /F4 8 0 R /F5 9 0 R >> >> >>"
            .to_vec(),
        stream,
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>"
            .to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Times-Roman /Encoding /WinAnsiEncoding >>"
            .to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Courier /Encoding /WinAnsiEncoding >>".to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Symbol >>".to_vec(),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /ZapfDingbats >>".to_vec(),
    ])
}

#[cfg(all(feature = "embed-standard-14-fonts", feature = "cpu-render"))]
fn dark_pixels_in_band(page: &zpdf::cpu::RenderedPage, y_top: u32, y_bottom: u32) -> usize {
    let mut dark = 0usize;
    for y in y_top..y_bottom.min(page.height) {
        for x in 0..page.width {
            let i = ((y * page.width + x) * 4) as usize;
            if page.data[i] < 128 && page.data[i + 1] < 128 && page.data[i + 2] < 128 {
                dark += 1;
            }
        }
    }
    dark
}

#[test]
fn strict_memory_only_provider_keeps_standard14_outline_less() {
    let provider = Arc::new(FontProvider::memory_only());
    let doc = PdfDocument::open(standard14_showcase_pdf())
        .expect("open")
        .with_font_provider(provider);
    let page = doc.page(0).expect("page 0");
    let fonts = doc.load_page_fonts(&page);
    for name in ["F1", "F2", "F3", "F4", "F5"] {
        let (_, font) = fonts
            .get_by_name(name)
            .unwrap_or_else(|| panic!("missing {name}"));
        assert!(
            !font.has_font_data(),
            "strict FontProvider::memory_only() must leave {name} outline-less"
        );
    }
}

#[cfg(all(feature = "embed-standard-14-fonts", feature = "cpu-render"))]
#[test]
fn bundled_standard14_renders_all_five_families_headlessly_without_system_fonts() {
    let provider = Arc::new(FontProvider::memory_only().with_bundled_standard_14(true));
    let doc = PdfDocument::open(standard14_showcase_pdf())
        .expect("open")
        .with_font_provider(provider);
    let page = doc.page(0).expect("page 0");
    let mut fonts = doc.load_page_fonts(&page);
    for name in ["F1", "F2", "F3", "F4", "F5"] {
        let (_, font) = fonts
            .get_by_name(name)
            .unwrap_or_else(|| panic!("missing {name}"));
        assert!(font.has_font_data(), "{name} must carry bundled outlines");
        assert!(font.is_substitute, "{name} bundled face is a substitute");
    }

    let content = doc.page_content_bytes(&page).expect("content");
    let mut images = ImageCache::new();
    let dl = ContentInterpreter::new(page.media_box)
        .with_fonts(&mut fonts)
        .with_document(doc.file(), &page.resources)
        .with_images(&mut images)
        .interpret(&content);
    let rendered = zpdf::cpu::CpuRenderer::new()
        .with_fonts(&fonts)
        .with_images(&images)
        .render_display_list(&dl, 2.0)
        .expect("render");

    // Five baselines at PDF y = 170, 135, 100, 65, 30 on a 200pt-tall page
    // rendered at scale 2.0 (height 400 px; top-down y = (200 - pdf_y) * 2).
    for (label, band_top, band_bottom) in [
        ("Helvetica", 20, 80),
        ("Times-Roman", 90, 150),
        ("Courier", 160, 220),
        ("Symbol", 230, 290),
        ("ZapfDingbats", 300, 360),
    ] {
        let dark = dark_pixels_in_band(&rendered, band_top, band_bottom);
        assert!(
            dark > 40,
            "{label} rendered too few dark pixels ({dark}) in y={band_top}..{band_bottom}"
        );
    }
}

#[cfg(feature = "embed-standard-14-fonts")]
#[test]
fn registered_provider_font_takes_priority_over_bundled_standard14() {
    let custom_ttf: &[u8] = include_bytes!("../../zpdf-font/tests/fixtures/var.ttf");
    let provider = Arc::new(FontProvider::memory_only().with_bundled_standard_14(true));
    provider
        .register_with_aliases(custom_ttf, 0, &["Courier"])
        .expect("register custom Courier");

    let doc = PdfDocument::open(standard14_showcase_pdf())
        .expect("open")
        .with_font_provider(provider);
    let page = doc.page(0).expect("page 0");
    let fonts = doc.load_page_fonts(&page);

    let (_, courier) = fonts.get_by_name("F3").expect("F3");
    let (_, times) = fonts.get_by_name("F2").expect("F2");
    assert!(courier.has_font_data());
    assert!(times.has_font_data());
    // Registered TTF matches `custom_ttf` bytes directly, whereas unregistered
    // Times-Roman falls back to the bundled Foxit CFF-in-OTF wrapper.
    assert_eq!(courier.font_data.as_deref(), Some(custom_ttf));
    assert_ne!(times.font_data.as_deref(), Some(custom_ttf));
}

#[cfg(feature = "embed-standard-14-fonts")]
fn helvetica_page(provider: FontProvider, entries: &str, text: &str) -> InterpretedPage {
    let content = format!("BT /F1 40 Tf 10 40 Td ({text}) Tj ET");
    let pdf = assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Contents 4 0 R \
          /Resources << /Font << /F1 5 0 R >> >> >>"
            .to_vec(),
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        )
        .into_bytes(),
        format!("<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica {entries} >>").into_bytes(),
    ]);
    let doc = PdfDocument::open(pdf)
        .unwrap()
        .with_font_provider(Arc::new(provider));
    let page = zpdf::interpret_page(&doc, 0, Default::default()).unwrap();
    page.ensure_complete().unwrap();
    page
}

#[cfg(feature = "embed-standard-14-fonts")]
#[test]
fn bundled_aliases_follow_differences_and_missing_glyphs_use_the_provider() {
    let provider = FontProvider::memory_only().with_bundled_standard_14(true);
    let fallback = include_bytes!("../../zpdf-font/tests/fixtures/coverage-cmap.ttf");
    provider.register(fallback.to_vec(), 0).unwrap();
    let page = helvetica_page(
        provider,
        "/Encoding << /Differences [65 /uni0042 67 /uni4E2D] >>",
        "ABC",
    );
    let (id, font) = page.fonts.get_by_name("F1").unwrap();
    assert_eq!(font.decode_to_string(b"ABC"), "BB中");
    let b = font.code_to_gid(66).unwrap();
    assert_eq!(font.code_to_gid(65), Some(b));
    assert_eq!(font.code_to_gid(67), None);
    let [RenderCommand::DrawGlyphRun(latin), RenderCommand::DrawGlyphRun(cjk)] =
        page.display_list.commands.as_slice()
    else {
        panic!("expected separate bundled and fallback runs")
    };
    assert_eq!(latin.font_id, id);
    assert_eq!(latin.glyphs.len(), 2);
    assert_eq!(latin.glyphs[0].glyph_id, b);
    assert_eq!(latin.glyphs[1].glyph_id, b);
    let resolved = page.fonts.get(cjk.font_id).unwrap();
    assert_eq!(resolved.font_data.as_deref(), Some(fallback.as_slice()));
    assert_eq!(
        cjk.glyphs[0].glyph_id,
        resolved.unicode_glyph('中' as u32).unwrap().0
    );
}

#[cfg(feature = "embed-standard-14-fonts")]
#[test]
fn bundled_native_advance_is_independent_of_pdf_widths() {
    let page = helvetica_page(
        FontProvider::memory_only().with_bundled_standard_14(true),
        "/FirstChar 87 /LastChar 87 /Widths [472]",
        "WW",
    );
    let [RenderCommand::DrawGlyphRun(run)] = page.display_list.commands.as_slice() else {
        panic!("expected one bundled run")
    };
    let font = page.fonts.get(run.font_id).unwrap();
    assert_eq!(run.glyphs.len(), 2);
    for glyph in &run.glyphs {
        assert_eq!(font.native_glyph_advance_em(glyph.glyph_id), Some(0.944));
        assert_eq!(glyph.x_scale, 0.5);
        assert!((glyph.advance - 40.0 * 0.472).abs() < 1e-4);
    }
    assert_eq!(run.glyphs[1].x, run.glyphs[0].advance);
}
