//! Regression tests for Issue #167: ExtGState `/TR` and `/TR2` transfer
//! functions (ISO 32000-1 §10.5, Table 58).

#![cfg(feature = "cpu-render")]

use zpdf::cpu::CpuRenderer;
use zpdf::display_list::{Paint, RenderCommand};
use zpdf::{
    ContentInterpreter, DisplayList, ImageCache, PageInterpretOptions, PdfDocument, RenderBackend,
};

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
fn nonlinear_tr2_maps_gradient_samples_and_restore_reuses_the_native_paint() {
    // Squaring the black and white stops would leave both unchanged.
    // The interpolated midpoint must instead fall from about 128 to 64.
    let pdf = assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 30] /Contents 4 0 R \
           /Resources << /ExtGState << /Square << /TR2 5 0 R >> >> /Pattern << /P 6 0 R >> >> >>"
            .to_vec(),
        stream_obj(
            "",
            b"/Pattern cs /P scn /Pattern CS /P SCN q /Square gs \
                         0 0 100 10 re f 6 w 0 15 m 100 15 l S Q 0 20 100 10 re f",
        ),
        b"<< /FunctionType 2 /Domain [0 1] /C0 [0] /C1 [1] /N 2 >>".to_vec(),
        b"<< /PatternType 2 /Shading << /ShadingType 2 /ColorSpace /DeviceGray \
           /Coords [0 0 100 0] /Extend [true true] /Function << /FunctionType 2 \
           /Domain [0 1] /C0 [0] /C1 [1] /N 1 >> >> >>"
            .to_vec(),
    ]);
    let doc = PdfDocument::open(pdf).unwrap();
    let page = zpdf::interpret_page(&doc, 0, PageInterpretOptions::default()).unwrap();
    page.ensure_complete().unwrap();
    assert_eq!(page.stats.shading_rasters, 2);
    assert!(matches!(
        page.display_list.commands.last(),
        Some(RenderCommand::FillPath {
            paint: Paint::Gradient(_),
            ..
        })
    ));
    let rendered = CpuRenderer::new()
        .with_images(&page.images)
        .render_display_list(&page.display_list, 1.0)
        .unwrap();
    let gray = |y: usize| rendered.data[((29 - y) * 100 + 50) * 4];
    assert!(gray(5).abs_diff(65) <= 2, "fill {}", gray(5));
    assert!(gray(15).abs_diff(65) <= 2, "stroke {}", gray(15));
    assert!(gray(25).abs_diff(129) <= 2, "restored {}", gray(25));
}

#[test]
fn transferred_shading_patterns_map_both_background_and_foreground_once() {
    // Type 1 paints the background outside its domain. Axial patterns
    // paint it under the clipped foreground in a separate blend group.
    for (geometry, function) in [
        (
            "/ShadingType 1 /Matrix [20 0 0 20 10 0]",
            stream_obj(
                "/FunctionType 4 /Domain [0 1 0 1] /Range [0 1 0 1 0 1]",
                b"{ pop pop 0 0 1 }",
            ),
        ),
        (
            "/ShadingType 2 /Coords [10 0 30 0]",
            b"<< /FunctionType 2 /Domain [0 1] /C0 [0 0 1] /C1 [0 0 1] /N 1 >>".to_vec(),
        ),
    ] {
        let pdf = assemble(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 40 20] /Contents 4 0 R \
              /Resources << /ExtGState << /Inv << /TR2 5 0 R >> >> /Pattern << /P 6 0 R >> >> >>"
                .to_vec(),
            stream_obj("", b"/Pattern cs /P scn /Inv gs 0 0 40 20 re f"),
            b"<< /FunctionType 2 /Domain [0 1] /C0 [1] /C1 [0] /N 1 >>".to_vec(),
            format!(
                "<< /PatternType 2 /Shading << {geometry} /ColorSpace /DeviceRGB \
                     /Background [1 0 0] /Function 7 0 R >> >>"
            )
            .into_bytes(),
            function,
        ]);
        assert_eq!(
            render_rgb_at(pdf.clone(), 5, 10),
            [0, 255, 255, 255],
            "{geometry}"
        );
        assert_eq!(render_rgb_at(pdf, 20, 10), [255, 255, 0, 255], "{geometry}");
    }
}

#[test]
fn thresholded_stencils_keep_the_transferred_ink_across_downscaling() {
    // The left block has only one painted sample, so its filtered RGB cannot
    // identify the original ink. Reuse the stencil before and after /TR2.
    let mut samples = [0xff, 0xff, 0, 0].repeat(16);
    samples[0] = 0x7f;
    let pdf = assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 6 1] /Contents 4 0 R \
          /Resources << /ExtGState << /Inv << /TR2 5 0 R >> >> /XObject << /St 6 0 R >> >> >>"
            .to_vec(),
        stream_obj(
            "",
            b"0.6 0.6 0.6 rg q 2 0 0 1 0 0 cm /St Do Q \
              q /Inv gs 2 0 0 1 2 0 cm /St Do Q q 2 0 0 1 4 0 cm /St Do Q",
        ),
        b"<< /FunctionType 2 /Domain [0 1] /C0 [1] /C1 [0] /N 1 >>".to_vec(),
        stream_obj(
            "/Type /XObject /Subtype /Image /Width 32 /Height 16 /ImageMask true /BitsPerComponent 1",
            &samples,
        ),
    ]);
    let doc = PdfDocument::open(pdf).unwrap();
    let mut options = PageInterpretOptions::default();
    options.image_downscale = Some(1.0);
    options.mask_upsample_scale = Some(1.0);
    let page = zpdf::interpret_page(&doc, 0, options).unwrap();
    page.ensure_complete().unwrap();
    assert_eq!(page.images.bytes_used(), 2 * 2 * 4);
    let rendered = CpuRenderer::new()
        .with_images(&page.images)
        .with_aliasing_threshold(Some(127))
        .render_display_list(&page.display_list, 1.0)
        .unwrap();
    let expected = [255, 153, 255, 102, 255, 153].map(|g| [g, g, g, 255]);
    assert_eq!(rendered.data, expected.as_flattened());
}

#[test]
fn reduced_jpx_and_capped_mask_copies_are_specific_to_the_transfer() {
    // Switch transfers for the same two XObjects, then return to identity.
    let draws = "q 200 0 0 200 0 0 cm /J Do Q q 2 0 0 1 0 0 cm /M Do Q";
    let pdf = assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Contents 4 0 R \
          /Resources << /ExtGState << /Inv << /TR 5 0 R >> >> /XObject << /J 6 0 R /M 7 0 R >> >> >>"
            .to_vec(),
        stream_obj("", format!("{draws} q /Inv gs {draws} Q {draws}").as_bytes()),
        b"<< /FunctionType 2 /Domain [0 1] /C0 [1] /C1 [0] /N 1 >>".to_vec(),
        stream_obj(
            "/Type /XObject /Subtype /Image /Width 1024 /Height 1024 /Filter /JPXDecode",
            include_bytes!("../../zpdf-image/tests/fixtures/large_rgb.jp2"),
        ),
        stream_obj(
            "/Type /XObject /Subtype /Image /Width 2 /Height 1 /ColorSpace /DeviceRGB \
             /BitsPerComponent 8 /Mask 8 0 R",
            &[255, 0, 0, 0, 0, 255],
        ),
        stream_obj(
            "/Type /XObject /Subtype /Image /Width 8 /Height 1 /ImageMask true /BitsPerComponent 1",
            &[0xCF],
        ),
    ]);
    let doc = PdfDocument::open(pdf).unwrap();
    let mut options = PageInterpretOptions::default();
    options.image_downscale = Some(1.0);
    options.mask_upsample_scale = Some(1.0);
    let page = zpdf::interpret_page(&doc, 0, options).unwrap();
    page.ensure_complete().unwrap();
    let images: Vec<_> = page
        .display_list
        .commands
        .iter()
        .filter_map(|cmd| match cmd {
            RenderCommand::DrawImage(draw) => page.images.get(draw.image_id),
            _ => None,
        })
        .collect();
    assert_eq!(images.len(), 6);
    assert!(std::ptr::eq(images[0], images[4]));
    assert!(std::ptr::eq(images[1], images[5]));
    assert_eq!((images[0].width, images[2].width), (256, 256));
    for channel in 0..3 {
        assert_eq!(images[2].data[channel], 255 - images[0].data[channel]);
    }
    assert_eq!((images[1].width, images[3].width), (2, 2));
    assert_eq!(&images[1].data[..4], &[128, 0, 0, 128]);
    assert_eq!(&images[3].data[..4], &[0, 128, 128, 128]);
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

#[test]
fn failed_sampled_transfer_reports_its_stream_once_and_rejects_partial_output() {
    let samples: Vec<u8> = (0..=255).collect();
    let pdf = assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 20 20] /Contents 4 0 R \
          /Resources << /ExtGState << /Inv 5 0 R /Id 6 0 R >> >> >>"
            .to_vec(),
        stream_obj("", b"0 g /Inv gs /Id gs /Id gs 0 0 20 20 re f"),
        b"<< /TR << /FunctionType 2 /Domain [0 1] /C0 [1] /C1 [0] /N 1 >> >>".to_vec(),
        b"<< /TR 7 0 R >>".to_vec(),
        stream_obj(
            "/FunctionType 0 /Domain [0 1] /Range [0 1] /Size [256] /BitsPerSample 8",
            &samples,
        ),
    ]);
    for limit in [128, 256] {
        let limits = zpdf::ParseLimits {
            max_decoded_stream_bytes: limit,
            ..Default::default()
        };
        let doc = PdfDocument::open_with_limits(pdf.clone(), limits).unwrap();
        let page = zpdf::interpret_page(&doc, 0, Default::default()).unwrap();
        let diagnostics = page.stats.diagnostics;
        if limit < 256 {
            assert!(page.ensure_complete().is_err());
            assert!(diagnostics.resource_limit_reached);
            assert_eq!(diagnostics.decode_failures, 1);
            assert_eq!(diagnostics.first_failed_object, Some(zpdf::ObjectId(7, 0)));
            assert_eq!(diagnostics.first_affected_page, Some(0));
        } else {
            page.ensure_complete().unwrap();
        }
        let [RenderCommand::FillPath {
            paint: Paint::Solid(color),
            ..
        }] = page.display_list.commands.as_slice()
        else {
            panic!("expected one solid fill");
        };
        // A failed update leaves inversion active. At the exact size limit
        // the sampled identity succeeds and restores the black fill.
        let expected = if limit < 256 { 1.0 } else { 0.0 };
        assert_eq!([color.r, color.g, color.b], [expected; 3]);
    }
}

#[test]
fn soft_mask_ignores_page_transfer_but_colored_tiles_inherit_it() {
    // The first two panels share one alpha mask. The last two share a
    // colored pattern. Only the page transfer changes within each pair.
    let content = b"q 1 0 0 rg /M gs 0 0 20 20 re f /Inv gs /M gs 20 0 20 20 re f Q \
                    q /Pattern cs /P scn 40 0 20 20 re f /Inv gs 60 0 20 20 re f Q";
    let pdf = assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 80 20] /Contents 4 0 R \
          /Resources << /ExtGState << /M 5 0 R /Inv 6 0 R >> /Pattern << /P 8 0 R >> >> >>"
            .to_vec(),
        stream_obj("", content),
        b"<< /SMask << /S /Alpha /G 7 0 R >> >>".to_vec(),
        b"<< /TR << /FunctionType 2 /Domain [0 1] /C0 [1] /C1 [0] /N 1 >> >>".to_vec(),
        stream_obj(
            "/Type /XObject /Subtype /Form /BBox [0 0 40 20] \
             /Group << /S /Transparency /CS /DeviceGray >>",
            b"40 0 0 20 0 0 cm BI /W 1 /H 1 /BPC 8 /CS /G ID \xff EI",
        ),
        stream_obj(
            "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 \
             /BBox [0 0 20 20] /XStep 20 /YStep 20 /Resources << >>",
            b"1 0 0 rg 0 0 20 20 re f",
        ),
    ]);
    let doc = PdfDocument::open(pdf).unwrap();
    let page = doc.page(0).unwrap();
    let mut images = ImageCache::new();
    let (dl, stats) = ContentInterpreter::new(page.media_box)
        .with_document(doc.file(), &page.resources)
        .with_images(&mut images)
        .with_image_cache_limit(4)
        .interpret_with_stats(&doc.page_content_bytes(&page).unwrap());
    let rendered = CpuRenderer::new()
        .with_images(&images)
        .render_display_list(&dl, 1.0)
        .unwrap();
    for (x, rgb) in [
        (10, [255, 0, 0]),
        (30, [0, 255, 255]),
        (50, [255, 0, 0]),
        (70, [0, 255, 255]),
    ] {
        let offset = ((10 * rendered.width + x) * 4) as usize;
        assert_eq!(&rendered.data[offset..offset + 3], &rgb, "x={x}");
    }
    assert!(!stats.diagnostics.resource_limit_reached);
    assert_eq!(images.bytes_used(), 4);
    let masks: Vec<_> = dl
        .commands
        .iter()
        .filter_map(|cmd| match cmd {
            RenderCommand::PushBlendGroup { mask: Some(m), .. } => Some(&m.commands),
            _ => None,
        })
        .collect();
    assert_eq!(masks.len(), 2);
    assert!(std::sync::Arc::ptr_eq(masks[0], masks[1]));
}

fn type3_transfer(
    glyph: &[u8],
    content: &[u8],
    external_cache: bool,
    budget: u64,
) -> (DisplayList, ImageCache) {
    let doc = PdfDocument::open(assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 50] /Contents 4 0 R \
          /Resources << /Font << /F 5 0 R >> /ExtGState << /Inv 6 0 R /Reset << /TR /Identity >> >> >> >>".to_vec(),
        stream_obj("", content),
        b"<< /Type /Font /Subtype /Type3 /FontBBox [0 0 1000 1000] \
          /FontMatrix [0.001 0 0 0.001 0 0] /CharProcs << /A 7 0 R >> \
          /Encoding << /Type /Encoding /Differences [65 /A] >> /ToUnicode 8 0 R \
          /FirstChar 65 /LastChar 65 /Widths [1000] /Resources << /XObject << /Img 9 0 R >> >> >>".to_vec(),
        b"<< /TR << /FunctionType 2 /Domain [0 1] /C0 [1] /C1 [0] /N 1 >> >>".to_vec(),
        stream_obj("", glyph),
        stream_obj("", b"begincmap 1 begincodespacerange <00> <FF> endcodespacerange \
                         1 beginbfchar <41> <0041> endbfchar endcmap"),
        stream_obj("/Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceRGB /BitsPerComponent 8", &[255, 0, 0]),
    ])).unwrap();
    let page = doc.page(0).unwrap();
    let mut fonts = doc.load_page_fonts(&page);
    let mut images = ImageCache::new();
    let mut interp = ContentInterpreter::new(page.media_box)
        .with_fonts(&mut fonts)
        .with_document(doc.file(), &page.resources)
        .with_image_cache_limit(budget);
    if external_cache {
        interp = interp.with_images(&mut images);
    }
    let (dl, stats) = interp.interpret_with_stats(&doc.page_content_bytes(&page).unwrap());
    assert!(!stats.diagnostics.resource_limit_reached);
    (dl, images)
}

#[test]
fn type3_transferred_bitmaps_reuse_one_pixel_per_transfer() {
    for glyph in [
        &b"1000 0 d0 1000 0 0 1000 0 0 cm BI /W 1 /H 1 /BPC 8 /CS /RGB ID \xff\0\0 EI"[..],
        b"1000 0 d0 1000 0 0 1000 0 0 cm /Img Do",
    ] {
        for external in [true, false] {
            let content = b"/Inv gs BT /F 40 Tf (AA) Tj ET";
            let (dl, _) = type3_transfer(glyph, content, external, 4);
            assert_eq!(dl.commands.len(), 2);

            let mixed = b"/Inv gs BT /F 40 Tf (AA) Tj /Reset gs (A) Tj /Inv gs (A) Tj ET";
            let (dl, images) = type3_transfer(glyph, mixed, external, 8);
            let pixels: Vec<_> = dl
                .commands
                .iter()
                .map(|cmd| match cmd {
                    RenderCommand::DrawImage(d) if external => {
                        &images.get(d.image_id).unwrap().data
                    }
                    RenderCommand::DrawInlineImage(d) if !external => &d.image.data,
                    _ => panic!("unexpected image command {cmd:?}"),
                })
                .collect();
            let cyan = &[0, 255, 255, 255];
            let red = &[255, 0, 0, 255];
            assert_eq!(pixels, [cyan, cyan, red, cyan]);
            assert!(std::ptr::eq(pixels[0], pixels[1]));
            assert!(std::ptr::eq(pixels[0], pixels[3]));
        }
    }
}

#[test]
fn type3_transfer_verifies_paths_and_stencils_against_the_effective_caller() {
    let content = b"0 g /Inv gs BT /F 40 Tf (A) Tj ET";
    for external in [true, false] {
        for (glyph, matches) in [
            (&b"1000 0 d0 1 g 0 0 800 800 re f"[..], false),
            (b"1000 0 d0 0 0 800 800 re f", true),
            (
                b"1000 0 d0 /Reset gs BI /W 1 /H 1 /IM true /BPC 1 ID \0 EI",
                false,
            ),
            (b"1000 0 d0 BI /W 1 /H 1 /IM true /BPC 1 ID \0 EI", true),
        ] {
            let (dl, _) = type3_transfer(glyph, content, external, 4);
            assert_eq!(dl.commands.len(), 1);
            let runs = dl.expanded_glyph_runs();
            assert_eq!(runs.len(), usize::from(matches), "{glyph:?}");
            if matches {
                assert!(
                    matches!(runs[0].run.paint, Paint::Solid(c) if [c.r, c.g, c.b, c.a] == [1.0; 4])
                );
            }
        }
    }
}
