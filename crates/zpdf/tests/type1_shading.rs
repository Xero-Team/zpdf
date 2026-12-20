//! Regression tests for Issue #161: Type 1 (function-based) shadings
//! (ISO 32000-1 §8.7.4.5.2).
#![cfg(feature = "cpu-render")]

use zpdf::cpu::CpuRenderer;
use zpdf::{ContentInterpreter, ImageCache, PdfDocument, RenderBackend};

fn build_pdf(objects: &[String]) -> Vec<u8> {
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
    }
    let startxref = out.len();
    out.extend_from_slice(
        format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
    );
    for off in offsets {
        out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{startxref}\n%%EOF\n",
            objects.len() + 1
        )
        .as_bytes(),
    );
    out
}

fn render_pdf(pdf_bytes: &[u8]) -> zpdf::cpu::RenderedPage {
    render_with_images(pdf_bytes, true)
}

fn render_with_images(pdf_bytes: &[u8], cache_images: bool) -> zpdf::cpu::RenderedPage {
    let doc = PdfDocument::open(pdf_bytes).expect("open pdf");
    let page = doc.page(0).expect("page 0");
    let content = doc.page_content_bytes(&page).expect("content bytes");
    let mut images = ImageCache::new();
    let interpreter =
        ContentInterpreter::new(page.media_box).with_document(doc.file(), &page.resources);
    let dl = if cache_images {
        interpreter.with_images(&mut images).interpret(&content)
    } else {
        interpreter.interpret(&content)
    };
    CpuRenderer::new()
        .with_images(&images)
        .render_display_list(&dl, 1.0)
        .expect("cpu render")
}

fn pixel(img: &zpdf::cpu::RenderedPage, x: u32, y: u32) -> [u8; 4] {
    let o = ((y * img.width + x) * 4) as usize;
    [
        img.data[o],
        img.data[o + 1],
        img.data[o + 2],
        img.data[o + 3],
    ]
}

fn stream(dict: &str, content: &str) -> String {
    format!(
        "<< {dict} /Length {} >>\nstream\n{content}\nendstream",
        content.len()
    )
}

fn calculator(range: &str, program: &str) -> String {
    stream(
        &format!("/FunctionType 4 /Domain [0 1 0 1] /Range [{range}]"),
        program,
    )
}

#[test]
fn type1_small_domain_survives_expensive_raster_budget() {
    let program = format!("{{ true {{ {} }} if pop }}", "dup pop ".repeat(4800));
    let mut objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 768 768] /Contents 4 0 R \
         /Resources << /Shading << /S 5 0 R >> /Pattern << /P 7 0 R >> >> >>"
            .into(),
        String::new(),
        "<< /ShadingType 1 /ColorSpace /DeviceRGB /Matrix [8 0 0 8 0 0] \
         /Background [1 0 0] /Function [6 0 R 6 0 R 6 0 R] >>"
            .into(),
        calculator("0 1", &program),
        "<< /PatternType 2 /Shading 5 0 R >>".into(),
    ];
    for (content, outside) in [
        ("/S sh", [255; 4]),
        ("/Pattern cs /P scn 0 0 768 768 re f", [255, 0, 0, 255]),
    ] {
        objects[3] = stream("", content);
        let img = render_pdf(&build_pdf(&objects));
        let left = pixel(&img, 1, 764);
        let right = pixel(&img, 6, 764);
        assert!(
            left[0] < 80 && right[1] > 175,
            "{content}: {left:?} {right:?}"
        );
        assert_eq!(pixel(&img, 10, 764), outside);
        assert_eq!(pixel(&img, 760, 10), outside);
    }
}

#[test]
fn type1_background_only_paints_in_patterns_within_bbox() {
    let draw = |background: &str, content: &str| {
        render_pdf(&build_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R \
             /Resources << /Shading << /S 5 0 R >> /Pattern << /P 6 0 R >> >> >>"
                .into(),
            stream("", content),
            format!(
                "<< /ShadingType 1 /ColorSpace /DeviceRGB /Matrix [50 0 0 50 25 25] \
                     /BBox [5 5 95 95] {background} /Function 7 0 R >>"
            ),
            "<< /PatternType 2 /Shading 5 0 R >>".into(),
            calculator("0 1 0 1 0 1", "{ pop pop 0 0 1 }"),
            "[1 0 0]".into(),
        ]))
    };
    let fill = "/Pattern cs /P scn 0 0 100 100 re f";
    let img = draw("/Background 8 0 R", fill);
    assert_eq!(pixel(&img, 50, 50), [0, 0, 255, 255]);
    assert_eq!(pixel(&img, 15, 50), [255, 0, 0, 255]);
    assert_eq!(pixel(&img, 2, 50), [255; 4]);
    for img in [draw("/Background [1 0 0]", "/S sh"), draw("", fill)] {
        assert_eq!(pixel(&img, 50, 50), [0, 0, 255, 255]);
        assert_eq!(pixel(&img, 15, 50), [255; 4]);
    }
    // A disjoint domain is a successful empty paint, even if the fallback is blue.
    let img = draw("", "/Pattern cs /P scn 5 5 15 90 re f");
    assert_eq!(pixel(&img, 15, 50), [255; 4]);
}

#[test]
fn type1_subpixel_pattern_foreground_and_background_share_opacity() {
    let pdf = build_pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 2048 2048] /Contents 4 0 R \
         /Resources << /ExtGState << /Fade << /ca 0.5 >> >> /Pattern << /P 5 0 R >> >> >>"
            .into(),
        stream("", "/Fade gs /Pattern cs /P scn 0 0 2048 2048 re f"),
        "<< /PatternType 2 /Shading << /ShadingType 1 /ColorSpace /DeviceRGB \
         /Background [0 0 1] /Matrix [1 0 0 1 100.25 100.25] /Function 6 0 R >> >>"
            .into(),
        calculator("0 1 0 1 0 1", "{ pop pop 1 0 0 }"),
    ]);
    let img = render_pdf(&pdf);
    let red = pixel(&img, 100, 1947);
    let blue = pixel(&img, 1024, 1024);
    assert!(
        red[0] == 255 && red[1].abs_diff(128) <= 1 && red[2] == red[1],
        "{red:?}"
    );
    assert!(
        blue[2] == 255 && blue[1].abs_diff(128) <= 1 && blue[0] == blue[1],
        "{blue:?}"
    );
}

#[test]
fn type1_pattern_background_uses_the_shading_tint_transform() {
    let img = render_pdf(&build_pdf(&[
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R \
         /Resources << /Shading << /S 5 0 R >> /Pattern << /P 6 0 R >> >> >>"
            .into(),
        stream(
            "",
            "/Pattern cs /P scn 0 0 50 100 re f 50 0 50 100 re W n /S sh",
        ),
        "<< /ShadingType 1 /ColorSpace [/Separation /Spot /DeviceRGB \
         << /FunctionType 2 /Domain [0 1] /C0 [1 0 0] /C1 [0 0 1] /N 1 >>] \
         /Matrix [100 0 0 50 0 25] /Background [0] /Function 7 0 R >>"
            .into(),
        "<< /PatternType 2 /Shading 5 0 R >>".into(),
        calculator("0 1", "{ pop pop 1 }"),
    ]));
    assert_eq!(pixel(&img, 25, 10), [255, 0, 0, 255]);
    assert_eq!(pixel(&img, 75, 10), [255; 4]);
    for x in [25, 75] {
        assert_eq!(pixel(&img, x, 50), [0, 0, 255, 255]);
    }
}

#[test]
fn type1_pattern_strokes_use_stroking_alpha() {
    for (alpha, stroke, fill) in [
        ("/CA 0 /ca 1", [255; 4], [0, 0, 255, 255]),
        ("/CA 1 /ca 0", [0, 0, 255, 255], [255; 4]),
    ] {
        let img = render_pdf(&build_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            format!(
                "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R \
                     /Resources << /ExtGState << /GS << {alpha} >> >> \
                     /Shading << /S 5 0 R >> /Pattern << /P 6 0 R >> >> >>"
            ),
            stream(
                "",
                "/GS gs /Pattern CS /P SCN 10 w 10 15 m 90 15 l S \
                        q 2 0 0 1 0 0 cm 5 40 m 45 40 l S Q \
                        /Pattern cs /P scn 10 55 80 15 re f 10 80 80 15 re W n /S sh",
            ),
            "<< /ShadingType 1 /ColorSpace /DeviceRGB /Matrix [100 0 0 100 0 0] \
             /Function 7 0 R >>"
                .into(),
            "<< /PatternType 2 /Shading 5 0 R >>".into(),
            calculator("0 1 0 1 0 1", "{ pop pop 0 0 1 }"),
        ]));
        assert_eq!(pixel(&img, 50, 85), stroke, "{alpha}, ordinary stroke");
        assert_eq!(pixel(&img, 50, 60), stroke, "{alpha}, expanded outline");
        assert_eq!(pixel(&img, 50, 38), fill, "{alpha}, pattern fill");
        assert_eq!(pixel(&img, 50, 12), fill, "{alpha}, direct sh");
    }
}

#[test]
fn type1_none_colorants_leave_existing_marks_intact() {
    let separation = "[/Separation /None /DeviceGray \
                      << /FunctionType 2 /Domain [0 1] /C0 [0] /C1 [0] /N 1 >>]";
    for (space, function, background) in [
        (separation, "7 0 R", "1"),
        (
            "[/DeviceN [/None /None] /DeviceGray 8 0 R]",
            "[7 0 R 7 0 R]",
            "1 1",
        ),
    ] {
        let pdf = build_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R \
             /Resources << /Shading << /S 5 0 R >> /Pattern << /P 6 0 R >> >> >>"
                .into(),
            stream(
                "",
                "0 1 0 rg 0 0 100 100 re f q 0 0 50 100 re W n /S sh Q \
                        /Pattern cs /P scn 50 0 50 100 re f \
                        /Pattern CS /P SCN 10 w 0 50 m 100 50 l S",
            ),
            format!(
                "<< /ShadingType 1 /ColorSpace {space} /Matrix [80 0 0 80 10 10] \
                     /Background [{background}] /Function {function} >>"
            ),
            "<< /PatternType 2 /Shading 5 0 R >>".into(),
            calculator("0 1", "{ pop pop 1 }"),
            calculator("0 1", "{ pop pop 0 }"),
        ]);
        for cache in [true, false] {
            let img = render_with_images(&pdf, cache);
            for (x, y) in [(25, 25), (75, 25), (95, 25), (50, 50)] {
                assert_eq!(
                    pixel(&img, x, y),
                    [0, 255, 0, 255],
                    "{space}, cache={cache}, ({x}, {y})"
                );
            }
        }
    }
}

#[test]
fn type1_requires_exact_geometry_and_function_shapes() {
    let draw = |entries: &str| {
        let pdf = build_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>".into(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] /Contents 4 0 R \
             /Resources << /Shading << /S 5 0 R >> >> >>"
                .into(),
            stream("", "10 0 0 10 0 0 cm /S sh"),
            format!("<< /ShadingType 1 /ColorSpace /DeviceRGB {entries} >>"),
            calculator("0 1 0 1 0 1", "{ pop pop 1 0 0 }"),
            calculator("0 1", "{ pop pop 0 }"),
            calculator("0 1", "{ pop pop 1 }"),
            "[0 1 0 1]".into(),
            "[1 0 0 1 0 0]".into(),
            "[8 0 R 7 0 R 7 0 R]".into(),
            stream(
                "/FunctionType 4 /Domain 9 0 R /Range 13 0 R",
                "{ pop pop 1 0 0 }",
            ),
            "[0 1 0 1 0 1]".into(),
            stream(
                "/FunctionType 0 /Domain 9 0 R /Range 13 0 R /Size 15 0 R \
                 /Encode 9 0 R /Decode 13 0 R /BitsPerSample 8",
                &"\x7f\0\0".repeat(4),
            ),
            "[2 16 0 R]".into(),
            "2".into(),
        ]);
        pixel(&render_pdf(&pdf), 5, 5)
    };
    assert_eq!(draw("/Function 6 0 R"), [255, 0, 0, 255]);
    assert_eq!(draw("/Domain 9 0 R /Function 12 0 R"), [255, 0, 0, 255]);
    assert_eq!(draw("/Domain 9 0 R /Function 14 0 R"), [127, 0, 0, 255]);
    assert_eq!(
        draw("/Domain 9 0 R /Matrix 10 0 R /Function 11 0 R"),
        [255, 0, 0, 255]
    );
    for invalid in [
        "/Domain [0 1 0] /Function 6 0 R",
        "/Domain [0 1 null 0 1] /Function 6 0 R",
        "/Domain [0 1 0 1 2] /Function 6 0 R",
        "/Matrix [1 0 0 1 0] /Function 6 0 R",
        "/Matrix [1 0 /Bad 0 1 0 0] /Function 6 0 R",
        "/Matrix [1 0 0 1 0 0 0] /Function 6 0 R",
        "/BBox [0 0 1 null 1] /Function 6 0 R",
        "/Function [8 0 R null 7 0 R 7 0 R]",
        "/Function 7 0 R",
        "/Function [6 0 R]",
        "/Function [8 0 R 7 0 R]",
        "/Function [6 0 R 7 0 R 7 0 R]",
    ] {
        assert_eq!(draw(invalid), [255; 4], "{invalid}");
    }
}

#[test]
fn type1_sh_and_pattern_resolve_color_in_the_current_form() {
    // Both forms inherit the same shading and pattern at the same CTM, but
    // bind the shading's one-component /Local to different spot colours.
    let form = |rgb: &str| {
        stream(
            &format!(
                "/Type /XObject /Subtype /Form /BBox [0 0 100 100] \
                      /Resources << /ColorSpace << /Local [/Separation /Spot /DeviceRGB \
                      << /FunctionType 2 /Domain [0 1] /C0 [{rgb}] /C1 [{rgb}] /N 1 >>] >> >>"
            ),
            "q 0 50 100 50 re W n /S sh Q /Pattern cs /P scn 0 0 100 50 re f",
        )
    };
    let mut objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".into(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".into(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Contents 4 0 R \
         /Resources << /XObject << /A 5 0 R /B 6 0 R >> /Shading << /S 7 0 R >> \
         /Pattern << /P 8 0 R >> >> >>"
            .into(),
        stream(
            "",
            "q 0 0 50 100 re W n /A Do Q q 50 0 50 100 re W n /B Do Q",
        ),
        form("1 0 0"),
        form("0 0 1"),
        String::new(),
        "<< /PatternType 2 /Shading 7 0 R >>".into(),
        calculator("0 1", "{ pop }"),
        "[/Indexed /Local 0 <00>]".into(),
    ];
    // Exercise a direct name and the same name nested in an indirect space.
    for space in ["/Local", "10 0 R"] {
        objects[6] = format!(
            "<< /ShadingType 1 /ColorSpace {space} /Matrix [100 0 0 100 0 0] /Function 9 0 R >>"
        );
        let img = render_pdf(&build_pdf(&objects));
        for y in [25, 75] {
            assert_eq!(pixel(&img, 25, y), [255, 0, 0, 255], "{space}, left, y={y}");
            assert_eq!(
                pixel(&img, 75, y),
                [0, 0, 255, 255],
                "{space}, right, y={y}"
            );
        }
    }
}

#[test]
fn type1_standalone_type3_replay_preserves_matrix_and_function_array() {
    let pdf = build_pdf(&[
        "<< /Type /Font /Subtype /Type3 /FontBBox [0 0 100 100] /FontMatrix [1 0 0 1 0 0] \
         /CharProcs << /A 2 0 R >> /Encoding << /Differences [65 /A] >> \
         /FirstChar 65 /LastChar 65 /Widths [100] \
         /Resources << /Shading << /S 3 0 R /Bad 7 0 R /Wrong 9 0 R /Tint 11 0 R >> >> >>"
            .into(),
        stream("", "100 0 d0 /S sh"),
        "<< /ShadingType 1 /ColorSpace /DeviceRGB /Matrix 6 0 R /Function [4 0 R 5 0 R 5 0 R] >>"
            .into(),
        calculator("0 1", "{ pop pop 1 }"),
        calculator("0 1", "{ pop pop 0 }"),
        "[50 0 0 50 25 25]".into(),
        "<< /ShadingType 1 /ColorSpace /DeviceRGB /Function [4 0 R 8 0 R 5 0 R 5 0 R] >>".into(),
        calculator("0 1", "{ invalid }"),
        "<< /ShadingType 1 /ColorSpace /DeviceRGB /Function [10 0 R] >>".into(),
        calculator("0 1 0 1 0 1", "{ pop pop 1 0 0 }"),
        "<< /ShadingType 1 /ColorSpace [/Separation /Spot /DeviceRGB \
         << /FunctionType 2 /Domain [0 1] /C0 [0 0 0] /C1 [1 0 0] /N 1 >>] \
         /Matrix [10 0 0 10 0 0] /Function 4 0 R >>"
            .into(),
    ]);
    let file = zpdf::PdfFile::parse(pdf).unwrap();
    let font = zpdf_document::font_loader::load_single_font(&file, zpdf::ObjectId(1, 0)).unwrap();
    let mut images = ImageCache::new();
    let (dl, stats) = ContentInterpreter::new(zpdf::Rect::new(0.0, 0.0, 100.0, 100.0))
        .for_type3_glyph()
        .with_type3_resources(font.type3_resources())
        .with_images(&mut images)
        .interpret_with_stats(b"/S sh /Bad sh /Wrong sh /Tint sh");
    let img = CpuRenderer::new()
        .with_images(&images)
        .render_display_list(&dl, 1.0)
        .unwrap();
    assert_eq!(pixel(&img, 50, 50), [255, 0, 0, 255]);
    assert_eq!(pixel(&img, 20, 50), [255; 4]);
    assert_eq!(pixel(&img, 5, 95), [255, 0, 0, 255]);
    assert_eq!(stats.shading_rasters, 2);
}

#[test]
fn type1_standalone_type3_replay_retains_stream_tint_transforms() {
    let pdf = build_pdf(&[
        "<< /Type /Font /Subtype /Type3 /FontBBox [0 0 100 100] /FontMatrix [1 0 0 1 0 0] \
         /CharProcs << /A 2 0 R >> /Encoding << /Differences [65 /A] >> \
         /FirstChar 65 /LastChar 65 /Widths [100] /Resources << \
         /Shading << /Tint 3 0 R /Named 4 0 R >> /ColorSpace << /Local 7 0 R >> >> >>"
            .into(),
        stream("", "100 0 d0 /Tint sh /Named sh"),
        "<< /ShadingType 1 /ColorSpace [/Separation /Spot /DeviceRGB 6 0 R] \
         /Matrix [50 0 0 100 0 0] /Function 5 0 R >>"
            .into(),
        "<< /ShadingType 1 /ColorSpace /Local /Matrix [50 0 0 100 50 0] /Function 5 0 R >>".into(),
        calculator("0 1", "{ pop pop 1 }"),
        // ASCIIHex-encoded "{ pop 1 0 0 }" maps tint 1 to red.
        stream(
            "/FunctionType 4 /Domain [0 1] /Range [0 1 0 1 0 1] /Filter /ASCIIHexDecode",
            "7b20706f70203120302030207d>",
        ),
        "[/DeviceN [/Spot] /DeviceRGB 8 0 R]".into(),
        "<< /FunctionType 3 /Domain [0 1] /Functions [6 0 R 6 0 R] \
         /Bounds [0.5] /Encode [0 1 0 1] >>"
            .into(),
    ]);
    let file = zpdf::PdfFile::parse(pdf).unwrap();
    let font = zpdf_document::font_loader::load_single_font(&file, zpdf::ObjectId(1, 0)).unwrap();
    drop(file);
    let mut images = ImageCache::new();
    let dl = ContentInterpreter::new(zpdf::Rect::new(0.0, 0.0, 100.0, 100.0))
        .for_type3_glyph()
        .with_type3_resources(font.type3_resources())
        .with_images(&mut images)
        .interpret(b"/Tint sh /Named sh");
    let img = CpuRenderer::new()
        .with_images(&images)
        .render_display_list(&dl, 1.0)
        .unwrap();
    assert_eq!(pixel(&img, 25, 50), [255, 0, 0, 255]);
    assert_eq!(pixel(&img, 75, 50), [255, 0, 0, 255]);
}

#[test]
fn type1_shading_type4_postscript_2in_3out_via_sh_operator() {
    // 2-in, 3-out Type 4 PostScript calculator function:
    //   input: (x, y) on stack
    //   output: (x, y, 1 - x) -> R = x, G = y, B = 1 - x
    // PostScript: `exch dup 1 exch sub 3 1 roll exch`
    // Let's trace with (x, y):
    //   `1 index 1 exch sub` -> stack: x, y, (1 - x)
    let ps = "{ 1 index 1 exch sub }";
    let content = "/Sh1 sh";
    let objects = vec![
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << /Shading << /Sh1 5 0 R >> >> /Contents 4 0 R >>".to_string(),
        format!("<< /Length {} >>\nstream\n{content}\nendstream", content.len()),
        // Domain [0, 1] x [0, 1] mapped by /Matrix [80 0 0 80 10 10] -> page [10..90] x [10..90].
        "<< /ShadingType 1 /ColorSpace /DeviceRGB /Domain [0 1 0 1] /Matrix [80 0 0 80 10 10] /Function 6 0 R >>".to_string(),
        format!(
            "<< /FunctionType 4 /Domain [0 1 0 1] /Range [0 1 0 1 0 1] /Length {} >>\nstream\n{ps}\nendstream",
            ps.len()
        ),
    ];

    let img = render_pdf(&build_pdf(&objects));

    // Outside /Domain (page (5, 5) -> pixel (5, 95)): remains white page background.
    assert_eq!(pixel(&img, 5, 95), [255, 255, 255, 255]);

    // Near domain (0, 0) -> page (11, 11) -> pixel (11, 89): R≈0, G≈0, B≈255.
    let bl = pixel(&img, 11, 89);
    assert!(
        bl[0] < 15 && bl[1] < 15 && bl[2] > 240,
        "bottom-left expected blue, got {bl:?}"
    );

    // Near domain (1, 0) -> page (89, 11) -> pixel (89, 89): R≈255, G≈0, B≈0.
    let br = pixel(&img, 89, 89);
    assert!(
        br[0] > 240 && br[1] < 15 && br[2] < 15,
        "bottom-right expected red, got {br:?}"
    );

    // Near domain (0, 1) -> page (11, 89) -> pixel (11, 11): R≈0, G≈255, B≈255 (cyan).
    let tl = pixel(&img, 11, 11);
    assert!(
        tl[0] < 15 && tl[1] > 240 && tl[2] > 240,
        "top-left expected cyan, got {tl:?}"
    );

    // Near domain (1, 1) -> page (89, 89) -> pixel (89, 11): R≈255, G≈255, B≈0 (yellow).
    let tr = pixel(&img, 89, 11);
    assert!(
        tr[0] > 240 && tr[1] > 240 && tr[2] < 15,
        "top-right expected yellow, got {tr:?}"
    );

    // Center of domain (0.5, 0.5) -> page (50, 50) -> pixel (50, 50): (~128, ~128, ~128).
    let mid = pixel(&img, 50, 50);
    assert!(
        mid[0].abs_diff(128) <= 6 && mid[1].abs_diff(128) <= 6 && mid[2].abs_diff(128) <= 6,
        "center expected mid-gray, got {mid:?}"
    );
}

#[test]
fn type1_shading_sampled_2in_3out_as_shading_pattern() {
    // 2-in, 3-out Type 0 sampled function (2×2 grid, 8 bits/sample):
    // In PDF Table 40, index varies fastest in input 0 (x), then input 1 (y):
    //   (x=0, y=0) -> [255, 0, 0]   (red)
    //   (x=1, y=0) -> [0, 255, 0]   (green)
    //   (x=0, y=1) -> [0, 0, 255]   (blue)
    //   (x=1, y=1) -> [255, 255, 0] (yellow)
    let samples: [u8; 12] = [255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0];
    let content = "/Pattern cs /P1 scn 0 0 100 100 re f";

    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    let push_obj = |out: &mut Vec<u8>, offsets: &mut Vec<usize>, id: usize, body: &[u8]| {
        offsets.push(out.len());
        out.extend_from_slice(format!("{id} 0 obj\n").as_bytes());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\nendobj\n");
    };

    push_obj(
        &mut out,
        &mut offsets,
        1,
        b"<< /Type /Catalog /Pages 2 0 R >>",
    );
    push_obj(
        &mut out,
        &mut offsets,
        2,
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
    );
    push_obj(
        &mut out,
        &mut offsets,
        3,
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Resources << /Pattern << /P1 5 0 R >> >> /Contents 4 0 R >>",
    );
    push_obj(
        &mut out,
        &mut offsets,
        4,
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        )
        .as_bytes(),
    );
    push_obj(
        &mut out,
        &mut offsets,
        5,
        b"<< /Type /Pattern /PatternType 2 /Shading 6 0 R >>",
    );
    push_obj(
        &mut out,
        &mut offsets,
        6,
        b"<< /ShadingType 1 /ColorSpace /DeviceRGB /Domain [0 1 0 1] /Matrix [100 0 0 100 0 0] /Function 7 0 R >>",
    );
    let mut fn_obj = format!(
        "<< /FunctionType 0 /Domain [0 1 0 1] /Range [0 1 0 1 0 1] /Size [2 2] /BitsPerSample 8 /Length {} >>\nstream\n",
        samples.len()
    )
    .into_bytes();
    fn_obj.extend_from_slice(&samples);
    fn_obj.extend_from_slice(b"\nendstream");
    push_obj(&mut out, &mut offsets, 7, &fn_obj);

    let startxref = out.len();
    out.extend_from_slice(b"xref\n0 8\n0000000000 65535 f \n");
    for off in offsets {
        out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
    }
    out.extend_from_slice(
        format!("trailer\n<< /Size 8 /Root 1 0 R >>\nstartxref\n{startxref}\n%%EOF\n").as_bytes(),
    );

    let img = render_pdf(&out);
    // (x≈0, y≈0) -> pixel (2, 98): red
    let bl = pixel(&img, 2, 98);
    assert!(
        bl[0] > 235 && bl[1] < 20 && bl[2] < 20,
        "expected red at (0,0), got {bl:?}"
    );
    // (x≈1, y≈0) -> pixel (98, 98): green
    let br = pixel(&img, 98, 98);
    assert!(
        br[0] < 20 && br[1] > 235 && br[2] < 20,
        "expected green at (1,0), got {br:?}"
    );
    // (x≈0, y≈1) -> pixel (2, 2): blue
    let tl = pixel(&img, 2, 2);
    assert!(
        tl[0] < 20 && tl[1] < 20 && tl[2] > 235,
        "expected blue at (0,1), got {tl:?}"
    );
    // (x≈1, y≈1) -> pixel (98, 2): yellow
    let tr = pixel(&img, 98, 2);
    assert!(
        tr[0] > 235 && tr[1] > 235 && tr[2] < 20,
        "expected yellow at (1,1), got {tr:?}"
    );
}
