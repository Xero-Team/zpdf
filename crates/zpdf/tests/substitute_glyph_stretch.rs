//! Regression tests for issue #159: substituted non-embedded glyphs must stretch
//! horizontally to match the PDF `/Widths` (while embedded fonts stay unstretched).

use std::sync::Arc;

use zpdf::display_list::RenderCommand;
#[cfg(feature = "cpu-render")]
use zpdf::{cpu::CpuRenderer, RenderBackend};
use zpdf::{FontProvider, PageInterpretOptions, PdfDocument};

const COVERAGE_PRIMARY_TTF: &[u8] =
    include_bytes!("../../zpdf-font/tests/fixtures/coverage-primary.ttf");

fn assemble_pdf(objs: &[Vec<u8>]) -> Vec<u8> {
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

/// Build a single-page PDF drawing `'A'` (code 65, `/Widths` = 2000) and `'B'`
/// (code 66, `/Widths` = 500) at 40pt on separate rows so their horizontal ink
/// spans can be measured cleanly. When `embed` is true, `COVERAGE_PRIMARY_TTF`
/// is embedded as `/FontFile2`; otherwise the font is non-embedded and resolved
/// via a memory-only `FontProvider` substitute.
#[cfg(feature = "cpu-render")]
fn build_widths_pdf(embed: bool, content: &[u8]) -> Vec<u8> {
    let mut objs: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 240 160] /Contents 4 0 R \
          /Resources << /Font << /F1 5 0 R >> >> >>"
            .to_vec(),
        stream_obj("", content),
    ];
    if embed {
        objs.push(
            b"<< /Type /Font /Subtype /TrueType /BaseFont /ZpdfCoveragePrimary \
              /FirstChar 65 /LastChar 66 /Widths [2000 500] /Encoding /WinAnsiEncoding \
              /FontDescriptor 6 0 R >>"
                .to_vec(),
        );
        objs.push(
            b"<< /Type /FontDescriptor /FontName /ZpdfCoveragePrimary /Flags 32 \
              /FontBBox [0 -200 1000 900] /Ascent 900 /Descent -200 /CapHeight 700 \
              /ItalicAngle 0 /StemV 80 /FontFile2 7 0 R >>"
                .to_vec(),
        );
        objs.push(stream_obj(
            &format!("/Length1 {}", COVERAGE_PRIMARY_TTF.len()),
            COVERAGE_PRIMARY_TTF,
        ));
    } else {
        objs.push(
            b"<< /Type /Font /Subtype /TrueType /BaseFont /ZpdfCoveragePrimary \
              /FirstChar 65 /LastChar 66 /Widths [2000 500] /Encoding /WinAnsiEncoding \
              /FontDescriptor 6 0 R >>"
                .to_vec(),
        );
        objs.push(
            b"<< /Type /FontDescriptor /FontName /ZpdfCoveragePrimary /Flags 32 \
              /FontBBox [0 -200 1000 900] /Ascent 900 /Descent -200 /CapHeight 700 \
              /ItalicAngle 0 /StemV 80 >>"
                .to_vec(),
        );
    }
    assemble_pdf(&objs)
}

/// Measure horizontal dark-pixel span `(min_x, max_x)` inside vertical device
/// row band `y0..y1` of an RGBA8 raster.
#[cfg(feature = "cpu-render")]
fn ink_x_span(data: &[u8], width: u32, y0: u32, y1: u32) -> Option<(u32, u32)> {
    let mut min_x = u32::MAX;
    let mut max_x = 0u32;
    for y in y0..y1 {
        for x in 0..width {
            let i = ((y * width + x) * 4) as usize;
            // White background is 255; dark ink has low RGB channels.
            if data[i] < 200 || data[i + 1] < 200 || data[i + 2] < 200 {
                min_x = min_x.min(x);
                max_x = max_x.max(x);
            }
        }
    }
    (min_x <= max_x).then_some((min_x, max_x))
}

#[cfg(feature = "cpu-render")]
fn memory_provider_with_fixture() -> Arc<FontProvider> {
    let provider = FontProvider::memory_only();
    provider
        .register(COVERAGE_PRIMARY_TTF.to_vec(), 0)
        .expect("register fixture font");
    Arc::new(provider)
}

#[test]
fn reencoded_standard_widths_follow_names_but_pdf_widths_follow_codes() {
    let provider = Arc::new(FontProvider::memory_only());
    provider
        .register_with_aliases(COVERAGE_PRIMARY_TTF, 0, &["Helvetica"])
        .unwrap();
    for (widths, expected) in [
        ("", 0.944_f32),
        ("/FirstChar 105 /LastChar 105 /Widths [375]", 0.375),
    ] {
        let pdf = assemble_pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] /Contents 4 0 R \
              /Resources << /Font << /F1 5 0 R >> >> >>"
                .to_vec(),
            stream_obj("", b"BT /F1 40 Tf 10 40 Td (iW) Tj ET"),
            format!(
                "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica {widths} \
                /Encoding << /BaseEncoding /WinAnsiEncoding /Differences [105 /W] >> >>"
            )
            .into_bytes(),
        ]);
        let doc = PdfDocument::open(pdf)
            .unwrap()
            .with_font_provider(Arc::clone(&provider));
        let page = zpdf::interpret_page(&doc, 0, PageInterpretOptions::default()).unwrap();
        let RenderCommand::DrawGlyphRun(run) = &page.display_list.commands[0] else {
            panic!("expected substituted text")
        };
        let font = page.fonts.get(run.font_id).unwrap();
        assert!(font.is_substitute);
        let [first, second] = run.glyphs.as_slice() else {
            panic!("expected two W glyphs")
        };
        assert_eq!(first.glyph_id, font.unicode_glyph('W' as u32).unwrap().0);
        assert_eq!(first.glyph_id, second.glyph_id);
        assert!(
            (first.x_scale - expected).abs() < 1e-5,
            "{widths}: {first:?}"
        );
        assert!((first.advance - 40.0 * expected).abs() < 1e-4);
        assert_eq!(second.x, first.advance);
    }
}

#[cfg(feature = "cpu-render")]
#[test]
fn substituted_glyphs_stretch_to_pdf_widths_while_embedded_stay_native() {
    // Draw 'A' at y=100 (device y in 20..65) and 'B' at y=30 (device y in 95..140).
    let content = b"BT /F1 40 Tf 0 0 0 rg 20 100 Td (A) Tj 0 -70 Td (B) Tj ET";

    let provider = memory_provider_with_fixture();

    // 1. Non-embedded font substituted by fixture (native hmtx advance = 1000/1000 em).
    //    Declared /Widths: 'A' = 2000 (x_scale = 2.0), 'B' = 500 (x_scale = 0.5).
    let sub_doc = PdfDocument::open(build_widths_pdf(false, content))
        .expect("open sub")
        .with_font_provider(Arc::clone(&provider));
    let sub_interpreted =
        zpdf::interpret_page(&sub_doc, 0, PageInterpretOptions::default()).expect("interpret sub");

    let mut sub_scales = Vec::new();
    for cmd in &sub_interpreted.display_list.commands {
        if let RenderCommand::DrawGlyphRun(run) = cmd {
            for g in &run.glyphs {
                sub_scales.push(g.x_scale);
            }
        }
    }
    assert_eq!(sub_scales.len(), 2, "expected 2 glyphs, got {sub_scales:?}");
    assert!(
        (sub_scales[0] - 2.0).abs() < 1e-3,
        "substituted 'A' must stretch by 2.0, got {}",
        sub_scales[0]
    );
    assert!(
        (sub_scales[1] - 0.5).abs() < 1e-3,
        "substituted 'B' must condense by 0.5, got {}",
        sub_scales[1]
    );

    let sub_cpu = CpuRenderer::new()
        .with_fonts(&sub_interpreted.fonts)
        .with_images(&sub_interpreted.images)
        .render_display_list(&sub_interpreted.display_list, 1.0)
        .expect("render sub cpu");

    // 2. Embedded control: exact same font bytes and /Widths [2000 500],
    //    must keep x_scale == 1.0 (native unstretched glyph outlines).
    let emb_doc = PdfDocument::open(build_widths_pdf(true, content))
        .expect("open emb")
        .with_font_provider(Arc::clone(&provider));
    let emb_interpreted =
        zpdf::interpret_page(&emb_doc, 0, PageInterpretOptions::default()).expect("interpret emb");

    for cmd in &emb_interpreted.display_list.commands {
        if let RenderCommand::DrawGlyphRun(run) = cmd {
            for g in &run.glyphs {
                assert_eq!(
                    g.x_scale, 1.0,
                    "embedded glyph must never be stretched (got {})",
                    g.x_scale
                );
            }
        }
    }

    let emb_cpu = CpuRenderer::new()
        .with_fonts(&emb_interpreted.fonts)
        .with_images(&emb_interpreted.images)
        .render_display_list(&emb_interpreted.display_list, 1.0)
        .expect("render emb cpu");

    // Compare CPU ink widths: substituted 'A' must be ~2x embedded 'A', and
    // substituted 'B' must be ~0.5x embedded 'B'.
    let (sub_a0, sub_a1) = ink_x_span(&sub_cpu.data, sub_cpu.width, 20, 65).expect("sub A ink");
    let (sub_b0, sub_b1) = ink_x_span(&sub_cpu.data, sub_cpu.width, 95, 140).expect("sub B ink");
    let (emb_a0, emb_a1) = ink_x_span(&emb_cpu.data, emb_cpu.width, 20, 65).expect("emb A ink");
    let (emb_b0, emb_b1) = ink_x_span(&emb_cpu.data, emb_cpu.width, 95, 140).expect("emb B ink");

    let sub_a_w = (sub_a1 - sub_a0 + 1) as f32;
    let sub_b_w = (sub_b1 - sub_b0 + 1) as f32;
    let emb_a_w = (emb_a1 - emb_a0 + 1) as f32;
    let emb_b_w = (emb_b1 - emb_b0 + 1) as f32;

    assert!(
        (sub_a_w / emb_a_w - 2.0).abs() < 0.15,
        "substituted 'A' ink width ({sub_a_w}) should be ~2x native ({emb_a_w})"
    );
    assert!(
        (sub_b_w / emb_b_w - 0.5).abs() < 0.15,
        "substituted 'B' ink width ({sub_b_w}) should be ~0.5x native ({emb_b_w})"
    );

    // 3. Verify text clipping (Tr 7) also honours x_scale on substituted glyphs.
    let clip_content =
        b"q BT /F1 40 Tf 7 Tr 20 100 Td (A) Tj 0 -70 Td (B) Tj ET 0 0 0 rg 0 0 240 160 re f Q";
    let clip_doc = PdfDocument::open(build_widths_pdf(false, clip_content))
        .expect("open clip")
        .with_font_provider(Arc::clone(&provider));
    let clip_interpreted = zpdf::interpret_page(&clip_doc, 0, PageInterpretOptions::default())
        .expect("interpret clip");
    let clip_cpu = CpuRenderer::new()
        .with_fonts(&clip_interpreted.fonts)
        .with_images(&clip_interpreted.images)
        .render_display_list(&clip_interpreted.display_list, 1.0)
        .expect("render clip cpu");

    let (clip_a0, clip_a1) =
        ink_x_span(&clip_cpu.data, clip_cpu.width, 20, 65).expect("clip A ink");
    let (clip_b0, clip_b1) =
        ink_x_span(&clip_cpu.data, clip_cpu.width, 95, 140).expect("clip B ink");
    assert!(
        clip_a0.abs_diff(sub_a0) <= 1 && clip_a1.abs_diff(sub_a1) <= 1,
        "clipped 'A' span ({clip_a0}..={clip_a1}) must match filled span ({sub_a0}..={sub_a1})"
    );
    assert!(
        clip_b0.abs_diff(sub_b0) <= 1 && clip_b1.abs_diff(sub_b1) <= 1,
        "clipped 'B' span ({clip_b0}..={clip_b1}) must match filled span ({sub_b0}..={sub_b1})"
    );

    // 4. Verify wgpu backend matches CPU ink spans when gpu-render is enabled.
    #[cfg(feature = "gpu-render")]
    {
        if let Ok(ctx) = zpdf::gpu::GpuContext::new_headless() {
            let mut gpu = zpdf::gpu::WgpuRenderer::new()
                .with_context(ctx)
                .with_fonts(&sub_interpreted.fonts)
                .with_images(&sub_interpreted.images);
            let sub_gpu = gpu
                .render_display_list(&sub_interpreted.display_list, 1.0)
                .expect("render sub gpu");
            let (gpu_a0, gpu_a1) =
                ink_x_span(&sub_gpu.data, sub_gpu.width, 20, 65).expect("gpu A ink");
            let (gpu_b0, gpu_b1) =
                ink_x_span(&sub_gpu.data, sub_gpu.width, 95, 140).expect("gpu B ink");
            assert!(
                gpu_a0.abs_diff(sub_a0) <= 2 && gpu_a1.abs_diff(sub_a1) <= 2,
                "GPU 'A' span ({gpu_a0}..={gpu_a1}) must match CPU ({sub_a0}..={sub_a1})"
            );
            assert!(
                gpu_b0.abs_diff(sub_b0) <= 2 && gpu_b1.abs_diff(sub_b1) <= 2,
                "GPU 'B' span ({gpu_b0}..={gpu_b1}) must match CPU ({sub_b0}..={sub_b1})"
            );
        }
    }
}
