//! Round-trip tests: PDFs authored by DocumentBuilder must parse and render
//! with zpdf's own reader.

use zpdf_document::{PdfDocument, StructRole};
use zpdf_writer::{
    BlendMode, DocumentBuilder, ImageData, ImageOptions, PathPaintOptions, PathSegment, PathStyle,
    TagSpec, DEFAULT_CFF_SUBSET_BUDGET,
};

#[test]
fn built_pdf_with_path_round_trips() {
    let mut builder = DocumentBuilder::new();
    let p = builder.add_page(200.0, 200.0);
    builder
        .add_path(
            p,
            vec![
                PathSegment::Rect {
                    x: 10.0,
                    y: 10.0,
                    width: 100.0,
                    height: 50.0,
                },
                PathSegment::MoveTo { x: 20.0, y: 100.0 },
                PathSegment::LineTo { x: 150.0, y: 150.0 },
            ],
            PathStyle {
                stroke: Some((0.0, 0.0, 0.0)),
                fill: Some((1.0, 0.0, 0.0)),
                line_width: 2.0,
            },
        )
        .unwrap();
    let bytes = builder.build().unwrap();
    let doc = PdfDocument::open(bytes).unwrap();
    let page = doc.page(0).unwrap();
    let content = doc.file().resolve_stream_data(page.contents[0]).unwrap();
    let text = String::from_utf8_lossy(&content);
    assert!(text.contains("re"), "rect op missing: {text}");
    assert!(text.contains("B"), "fill+stroke op missing: {text}");
}

#[test]
fn nan_path_is_rejected() {
    let mut builder = DocumentBuilder::new();
    let p = builder.add_page(200.0, 200.0);
    let result = builder.add_path(
        p,
        vec![PathSegment::MoveTo {
            x: f64::NAN,
            y: 0.0,
        }],
        PathStyle::default(),
    );
    assert!(result.is_err());
}

#[test]
fn garbage_font_is_rejected() {
    let mut builder = DocumentBuilder::new();
    assert!(builder.embed_font(vec![0u8; 64]).is_err());
}

#[test]
fn built_pdf_opens_and_has_pages() {
    let mut builder = DocumentBuilder::new();
    let p1 = builder.add_page(612.0, 792.0);
    builder
        .add_text(
            p1,
            "Hello from zpdf!",
            72.0,
            720.0,
            "Helvetica",
            24.0,
            (0.0, 0.0, 0.0),
        )
        .unwrap();
    builder
        .add_text(
            p1,
            "Second line",
            72.0,
            680.0,
            "Times-Roman",
            14.0,
            (0.8, 0.1, 0.1),
        )
        .unwrap();
    builder.add_page(400.0, 600.0);

    let bytes = builder.build().unwrap();
    let doc = PdfDocument::open(bytes).unwrap();
    assert_eq!(doc.page_count(), 2);

    let page = doc.page(0).unwrap();
    let rect = page.effective_box();
    assert_eq!((rect.x1 - rect.x0) as u32, 612);
    assert_eq!((rect.y1 - rect.y0) as u32, 792);
}

#[test]
fn standard_latin_fonts_round_trip_winansi_text() {
    let text = "Café's €10 — déjà vu";
    for name in ["Helvetica", "Times-Roman", "Courier-Bold", "Arial"] {
        let mut builder = DocumentBuilder::new();
        let page = builder.add_page(300.0, 100.0);
        builder
            .add_text(page, text, 10.0, 50.0, name, 12.0, (0.0, 0.0, 0.0))
            .unwrap();
        let doc = PdfDocument::open(builder.build().unwrap())
            .unwrap()
            .with_font_provider(std::sync::Arc::new(zpdf_font::FontProvider::memory_only()));
        let page = doc.page(0).unwrap();
        let mut fonts = doc.load_page_fonts(&page);
        let mut spans = Vec::new();
        zpdf_content::interpreter::ContentInterpreter::new(page.effective_box())
            .with_fonts(&mut fonts)
            .with_document(doc.file(), &page.resources)
            .with_text_sink(&mut spans)
            .interpret(&doc.page_content_bytes(&page).unwrap());
        let extracted: String = spans.into_iter().map(|span| span.text).collect();
        assert_eq!(extracted, text, "{name}");
    }
}

#[test]
fn symbolic_standard_fonts_keep_their_builtin_encoding() {
    let mut builder = DocumentBuilder::new();
    let page = builder.add_page(200.0, 100.0);
    for name in ["Symbol", "ZapfDingbats"] {
        builder
            .add_text(page, "A", 10.0, 50.0, name, 12.0, (0.0, 0.0, 0.0))
            .unwrap();
    }
    let doc = PdfDocument::open(builder.build().unwrap()).unwrap();
    let page = doc.page(0).unwrap();
    for name in ["F1", "F2"] {
        let font = doc.file().resolve(page.resources.fonts[name]).unwrap();
        assert!(font.as_dict().unwrap().get("Encoding").is_none());
    }
}

#[test]
fn built_pdf_content_stream_decodes() {
    let mut builder = DocumentBuilder::new();
    let p = builder.add_page(300.0, 300.0);
    builder
        .add_text(
            p,
            "content (with) \\ escapes",
            10.0,
            200.0,
            "Courier",
            10.0,
            (0.0, 0.0, 0.0),
        )
        .unwrap();
    let bytes = builder.build().unwrap();

    let doc = PdfDocument::open(bytes).unwrap();
    let page = doc.page(0).unwrap();
    let content = doc.file().resolve_stream_data(page.contents[0]).unwrap();
    let text = String::from_utf8_lossy(&content);
    assert!(
        text.contains("BT"),
        "content must contain text block: {text}"
    );
    assert!(text.contains("Tj"), "content must show text: {text}");
    assert!(
        text.contains("content \\(with\\) \\\\ escapes"),
        "string must be escaped: {text}"
    );
}

#[test]
fn built_pdf_with_rgb_image_round_trips() {
    let mut builder = DocumentBuilder::new();
    let p = builder.add_page(200.0, 200.0);
    // 2x2 red/green/blue/white image.
    let pixels = vec![
        255, 0, 0, 0, 255, 0, //
        0, 0, 255, 255, 255, 255,
    ];
    builder
        .add_image(
            p,
            ImageData::Rgb8 {
                width: 2,
                height: 2,
                pixels,
            },
            50.0,
            50.0,
            100.0,
            100.0,
        )
        .unwrap();
    let bytes = builder.build().unwrap();

    let doc = PdfDocument::open(bytes).unwrap();
    let page = doc.page(0).unwrap();
    let content = doc.file().resolve_stream_data(page.contents[0]).unwrap();
    let text = String::from_utf8_lossy(&content);
    assert!(text.contains("/Im1 Do"), "image draw op missing: {text}");
}

#[test]
fn built_pdf_with_rgba_image_has_smask() {
    let mut builder = DocumentBuilder::new();
    let p = builder.add_page(200.0, 200.0);
    let pixels = vec![
        255, 0, 0, 128, 0, 255, 0, 255, 0, 0, 255, 0, 255, 255, 255, 64,
    ];
    builder
        .add_image(
            p,
            ImageData::Rgba8 {
                width: 2,
                height: 2,
                pixels,
            },
            10.0,
            10.0,
            80.0,
            80.0,
        )
        .unwrap();
    let bytes = builder.build().unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("/SMask"), "RGBA image must carry an SMask");

    // The document must still parse.
    let doc = PdfDocument::open(bytes.clone()).unwrap();
    assert_eq!(doc.page_count(), 1);
}

#[test]
fn image_buffer_size_mismatch_is_rejected() {
    let mut builder = DocumentBuilder::new();
    let p = builder.add_page(200.0, 200.0);
    builder
        .add_image(
            p,
            ImageData::Rgb8 {
                width: 10,
                height: 10,
                pixels: vec![0; 5], // wrong size
            },
            0.0,
            0.0,
            10.0,
            10.0,
        )
        .unwrap();
    assert!(builder.build().is_err());
}

#[test]
fn add_path_default_emits_no_ext_gstate() {
    let mut builder = DocumentBuilder::new();
    let p = builder.add_page(200.0, 200.0);
    builder
        .add_path(
            p,
            vec![PathSegment::Rect {
                x: 10.0,
                y: 10.0,
                width: 80.0,
                height: 40.0,
            }],
            PathStyle {
                stroke: Some((0.0, 0.0, 0.0)),
                fill: Some((0.2, 0.5, 0.8)),
                line_width: 2.0,
            },
        )
        .unwrap();
    // Explicit default options must also stay ExtGState-free.
    builder
        .add_path_with_options(
            p,
            vec![PathSegment::Rect {
                x: 100.0,
                y: 10.0,
                width: 50.0,
                height: 40.0,
            }],
            PathStyle::default(),
            PathPaintOptions::default(),
        )
        .unwrap();
    let bytes = builder.build().unwrap();
    let doc = PdfDocument::open(bytes).unwrap();
    let page = doc.page(0).unwrap();
    assert!(
        page.resources.ext_g_state.is_empty(),
        "default paths must not emit /ExtGState resources"
    );
    let content = doc.file().resolve_stream_data(page.contents[0]).unwrap();
    let text = String::from_utf8_lossy(&content);
    assert!(
        !text.contains(" gs\n"),
        "default paths must not emit gs operator: {text}"
    );
}

#[test]
fn path_opacity_and_blend_mode_emit_deduped_ext_gstates_across_pages() {
    let mut builder = DocumentBuilder::new();
    let p1 = builder.add_page(200.0, 200.0);
    let p2 = builder.add_page(200.0, 200.0);

    let highlighter = PathPaintOptions::new()
        .with_fill_opacity(0.4)
        .with_stroke_opacity(0.8)
        .with_blend_mode(BlendMode::Multiply);
    let translucent_zero_neg = PathPaintOptions::new()
        .with_fill_opacity(-0.0)
        .with_stroke_opacity(0.5);
    let translucent_zero_pos = PathPaintOptions::new()
        .with_fill_opacity(0.0)
        .with_stroke_opacity(0.5);

    // Page 1 uses `highlighter` twice and `-0.0`/`+0.0` variants once each.
    for opts in [
        highlighter,
        highlighter,
        translucent_zero_neg,
        translucent_zero_pos,
    ] {
        builder
            .add_path_with_options(
                p1,
                vec![PathSegment::Rect {
                    x: 10.0,
                    y: 10.0,
                    width: 40.0,
                    height: 20.0,
                }],
                PathStyle {
                    fill: Some((1.0, 1.0, 0.0)),
                    stroke: Some((0.0, 0.0, 0.0)),
                    line_width: 1.0,
                },
                opts,
            )
            .unwrap();
    }

    // Page 2 reuses `highlighter` and introduces a distinct Screen config.
    let screen = PathPaintOptions::new()
        .with_opacity(0.75)
        .with_blend_mode(BlendMode::Screen);
    builder
        .add_path_with_options(
            p2,
            vec![PathSegment::Rect {
                x: 20.0,
                y: 20.0,
                width: 60.0,
                height: 30.0,
            }],
            PathStyle {
                fill: Some((0.0, 1.0, 1.0)),
                stroke: None,
                line_width: 1.0,
            },
            highlighter,
        )
        .unwrap();
    builder
        .add_path_with_options(
            p2,
            vec![PathSegment::Rect {
                x: 80.0,
                y: 20.0,
                width: 60.0,
                height: 30.0,
            }],
            PathStyle {
                fill: Some((1.0, 0.0, 1.0)),
                stroke: None,
                line_width: 1.0,
            },
            screen,
        )
        .unwrap();

    let bytes = builder.build().unwrap();
    let doc = PdfDocument::open(bytes).unwrap();
    let page1 = doc.page(0).unwrap();
    let page2 = doc.page(1).unwrap();

    // Page 1 deduplicates the 4 paths down to 2 distinct ExtGState resources.
    assert_eq!(page1.resources.ext_g_state.len(), 2);
    assert_eq!(page2.resources.ext_g_state.len(), 2);

    let p1_gs1 = page1.resources.ext_g_state.get("GS1").expect("page 1 GS1");
    let p1_gs2 = page1.resources.ext_g_state.get("GS2").expect("page 1 GS2");
    let p2_gs1 = page2.resources.ext_g_state.get("GS1").expect("page 2 GS1");
    let p2_gs2 = page2.resources.ext_g_state.get("GS2").expect("page 2 GS2");

    // Identical configuration across pages shares one indirect object.
    assert_eq!(p1_gs1, p2_gs1);
    assert_ne!(p1_gs1, p1_gs2);
    assert_ne!(p2_gs1, p2_gs2);
    assert_ne!(p1_gs2, p2_gs2);

    // Inspect the indirect /ExtGState dictionaries.
    let gs1_obj = doc.file().resolve(*p1_gs1).unwrap();
    let gs1_dict = gs1_obj.as_dict().unwrap();
    assert_eq!(gs1_dict.get_name("Type").unwrap(), "ExtGState");
    assert!((gs1_dict.get_f64("ca").unwrap() - 0.4).abs() < 1e-6);
    assert!((gs1_dict.get_f64("CA").unwrap() - 0.8).abs() < 1e-6);
    assert_eq!(gs1_dict.get_name("BM").unwrap(), "Multiply");

    let gs2_obj = doc.file().resolve(*p1_gs2).unwrap();
    let gs2_dict = gs2_obj.as_dict().unwrap();
    assert_eq!(gs2_dict.get_f64("ca").unwrap(), 0.0);
    assert!((gs2_dict.get_f64("CA").unwrap() - 0.5).abs() < 1e-6);
    assert_eq!(gs2_dict.get_name("BM").unwrap(), "Normal");

    let p2_gs2_obj = doc.file().resolve(*p2_gs2).unwrap();
    let p2_gs2_dict = p2_gs2_obj.as_dict().unwrap();
    assert!((p2_gs2_dict.get_f64("ca").unwrap() - 0.75).abs() < 1e-6);
    assert!((p2_gs2_dict.get_f64("CA").unwrap() - 0.75).abs() < 1e-6);
    assert_eq!(p2_gs2_dict.get_name("BM").unwrap(), "Screen");

    // Content stream isolates every `gs` inside `q ... Q`.
    let content1 = doc.file().resolve_stream_data(page1.contents[0]).unwrap();
    let text1 = String::from_utf8_lossy(&content1);
    assert_eq!(text1.matches("q\n/GS1 gs\n").count(), 2, "{text1}");
    assert_eq!(text1.matches("q\n/GS2 gs\n").count(), 2, "{text1}");
    assert_eq!(text1.matches("\nQ\n").count(), 4, "{text1}");
}

#[test]
fn invalid_path_opacity_returns_error_without_mutating_page() {
    let mut builder = DocumentBuilder::new();
    let p = builder.add_page(200.0, 200.0);
    builder
        .add_text(
            p,
            "Baseline content",
            20.0,
            100.0,
            "Helvetica",
            12.0,
            (0.0, 0.0, 0.0),
        )
        .unwrap();
    let before = builder.build().unwrap();

    let bad_values = [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.001, 1.001];
    for bad in bad_values {
        let err_fill = builder.add_path_with_options(
            p,
            vec![PathSegment::Rect {
                x: 0.0,
                y: 0.0,
                width: 10.0,
                height: 10.0,
            }],
            PathStyle::default(),
            PathPaintOptions::new().with_fill_opacity(bad),
        );
        assert!(
            err_fill.is_err(),
            "expected fill_opacity={bad:?} to be rejected"
        );

        let err_stroke = builder.add_path_with_options(
            p,
            vec![PathSegment::Rect {
                x: 0.0,
                y: 0.0,
                width: 10.0,
                height: 10.0,
            }],
            PathStyle::default(),
            PathPaintOptions::new().with_stroke_opacity(bad),
        );
        assert!(
            err_stroke.is_err(),
            "expected stroke_opacity={bad:?} to be rejected"
        );
    }

    // Rejected calls must not leave partial page content or resources behind.
    let after = builder.build().unwrap();
    assert_eq!(
        before, after,
        "failed add_path_with_options must not mutate builder state"
    );
}

#[test]
fn tagged_path_with_options_preserves_ext_gstate_and_structure() {
    let mut builder = DocumentBuilder::new();
    let p = builder.add_page(200.0, 200.0);
    builder
        .add_tagged_path_with_options(
            p,
            vec![PathSegment::Rect {
                x: 10.0,
                y: 10.0,
                width: 100.0,
                height: 40.0,
            }],
            PathStyle {
                fill: Some((1.0, 0.9, 0.0)),
                stroke: None,
                line_width: 1.0,
            },
            PathPaintOptions::new()
                .with_fill_opacity(0.5)
                .with_blend_mode(BlendMode::Multiply),
            TagSpec {
                role: StructRole::Figure,
                alt: Some("Highlight".into()),
                actual_text: None,
            },
        )
        .unwrap();

    let bytes = builder.build().unwrap();
    let doc = PdfDocument::open(bytes).unwrap();
    let page = doc.page(0).unwrap();
    assert_eq!(page.resources.ext_g_state.len(), 1);
    let content = doc.file().resolve_stream_data(page.contents[0]).unwrap();
    let text = String::from_utf8_lossy(&content);
    assert!(text.contains("q\n/GS1 gs\n/Figure <</MCID 0>> BDC\n"));
    assert!(text.contains("EMC\nQ\n"));
    let tree = doc.struct_tree().expect("struct tree present");
    assert_eq!(tree.children.len(), 1);
    assert_eq!(tree.children[0].alt.as_deref(), Some("Highlight"));
}

#[test]
fn tagged_path_escapes_custom_role_name_and_rejects_empty_or_nul() {
    let mut builder = DocumentBuilder::new();
    let p = builder.add_page(200.0, 200.0);

    // Empty and NUL-containing custom roles are rejected without mutating state.
    for bad_role in ["", "Role\0Injected"] {
        let err = builder.add_tagged_path_with_options(
            p,
            vec![PathSegment::Rect {
                x: 0.0,
                y: 0.0,
                width: 10.0,
                height: 10.0,
            }],
            PathStyle::default(),
            PathPaintOptions::new().with_fill_opacity(0.5),
            TagSpec {
                role: StructRole::Other(bad_role.into()),
                alt: None,
                actual_text: None,
            },
        );
        assert!(err.is_err(), "role {bad_role:?} should be rejected");
    }

    // Custom role containing PDF delimiters, spaces, and operators must be
    // encoded as a single `#XX`-escaped PDF name token.
    let hostile = "Fig <</MCID 99>> BDC\n1 0 0 rg /Evil";
    builder
        .add_tagged_path_with_options(
            p,
            vec![PathSegment::Rect {
                x: 10.0,
                y: 10.0,
                width: 40.0,
                height: 20.0,
            }],
            PathStyle {
                fill: Some((0.0, 0.0, 1.0)),
                stroke: None,
                line_width: 1.0,
            },
            PathPaintOptions::new().with_fill_opacity(0.5),
            TagSpec {
                role: StructRole::Other(hostile.into()),
                alt: None,
                actual_text: None,
            },
        )
        .unwrap();

    let bytes = builder.build().unwrap();
    let doc = PdfDocument::open(bytes).unwrap();
    let page = doc.page(0).unwrap();
    let content = doc.file().resolve_stream_data(page.contents[0]).unwrap();
    let text = String::from_utf8_lossy(&content);
    assert!(
        !text.contains("1 0 0 rg"),
        "raw operator from custom role must not appear in content stream: {text}"
    );
    assert!(
        text.contains(
            "/Fig#20#3C#3C#2FMCID#2099#3E#3E#20BDC#0A1#200#200#20rg#20#2FEvil <</MCID 0>> BDC\n"
        ),
        "expected escaped PDF name token in BDC: {text}"
    );
    let tree = doc.struct_tree().expect("struct tree present");
    assert_eq!(tree.children.len(), 1);
    assert_eq!(tree.children[0].role.as_str(), hostile);
}

#[test]
fn tagged_text_embedded_and_image_reject_invalid_role_without_mutating_page() {
    let font_bytes = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../crates/zpdf-font/tests/fixtures/var.ttf"
    ))
    .expect("read var.ttf");
    let mut builder = DocumentBuilder::new();
    let p = builder.add_page(200.0, 200.0);
    let font = builder.embed_font(font_bytes).expect("embed font");

    builder
        .add_tagged_text(
            p,
            "Valid earlier content",
            20.0,
            150.0,
            "Helvetica",
            12.0,
            (0.0, 0.0, 0.0),
            TagSpec {
                role: StructRole::P,
                alt: None,
                actual_text: None,
            },
        )
        .unwrap();
    let before = builder.build().unwrap();

    for bad_role in ["", "Role\0Injected"] {
        let bad_tag = || TagSpec {
            role: StructRole::Other(bad_role.into()),
            alt: None,
            actual_text: None,
        };

        assert!(
            builder
                .add_tagged_text(
                    p,
                    "Rejected standard text",
                    20.0,
                    120.0,
                    "Helvetica",
                    12.0,
                    (0.0, 0.0, 0.0),
                    bad_tag(),
                )
                .is_err(),
            "add_tagged_text should reject role {bad_role:?}"
        );
        assert!(
            builder
                .add_tagged_text_embedded(
                    p,
                    "Rejected embedded text",
                    20.0,
                    100.0,
                    font,
                    12.0,
                    (0.0, 0.0, 0.0),
                    bad_tag(),
                )
                .is_err(),
            "add_tagged_text_embedded should reject role {bad_role:?}"
        );
        assert!(
            builder
                .add_tagged_image(
                    p,
                    ImageData::Rgb8 {
                        width: 1,
                        height: 1,
                        pixels: vec![255, 0, 0],
                    },
                    20.0,
                    40.0,
                    20.0,
                    20.0,
                    bad_tag(),
                )
                .is_err(),
            "add_tagged_image should reject role {bad_role:?}"
        );
        assert!(
            builder
                .add_tagged_path(
                    p,
                    vec![PathSegment::Rect {
                        x: 0.0,
                        y: 0.0,
                        width: 10.0,
                        height: 10.0,
                    }],
                    PathStyle::default(),
                    bad_tag(),
                )
                .is_err(),
            "add_tagged_path should reject role {bad_role:?}"
        );
    }

    // Earlier valid content must still build identically with no poisoned items.
    let after = builder
        .build()
        .expect("earlier valid content must still build after rejected adds");
    assert_eq!(
        before, after,
        "rejected tagged adds must not mutate builder state"
    );
    let doc = PdfDocument::open(after).unwrap();
    let tree = doc.struct_tree().expect("struct tree present");
    assert_eq!(tree.children.len(), 1);
    assert_eq!(tree.children[0].role, StructRole::P);
}

#[test]
fn metadata_round_trips_ascii_cjk_and_dates() {
    use zpdf_writer::DocumentMetadata;

    let mut builder = DocumentBuilder::new();
    let page = builder.add_page(595.0, 842.0);
    builder
        .add_text(
            page,
            "Hello",
            72.0,
            750.0,
            "Helvetica",
            12.0,
            (0.0, 0.0, 0.0),
        )
        .unwrap();
    builder.set_metadata(
        DocumentMetadata::new()
            .with_title("Phase 2 导出评估 · Alcyo")
            .with_author("张伟 / Café Author")
            .with_subject("Meeting export 😀")
            .with_keywords("pdf, zpdf, 中文")
            .with_creator("Alcyo")
            .with_producer("zpdf-writer")
            .with_creation_date("D:20261219123045+08'00'")
            .with_mod_date("D:20261219123045Z"),
    );

    let bytes1 = builder.build().expect("build with metadata");
    let bytes2 = builder.build().expect("deterministic rebuild");
    assert_eq!(
        bytes1, bytes2,
        "building twice with the same metadata must be byte-for-byte deterministic"
    );

    let doc = PdfDocument::open(bytes1).expect("open built PDF");
    assert!(
        doc.file().trailer.get("Info").is_some(),
        "trailer must carry /Info when metadata is set"
    );
    let info = doc.info().expect("document info present");
    assert_eq!(info.title.as_deref(), Some("Phase 2 导出评估 · Alcyo"));
    assert_eq!(info.author.as_deref(), Some("张伟 / Café Author"));
    assert_eq!(info.subject.as_deref(), Some("Meeting export 😀"));
    assert_eq!(info.keywords.as_deref(), Some("pdf, zpdf, 中文"));
    assert_eq!(info.creator.as_deref(), Some("Alcyo"));
    assert_eq!(info.producer.as_deref(), Some("zpdf-writer"));
    assert_eq!(
        info.creation_date.as_deref(),
        Some("D:20261219123045+08'00'")
    );
    assert_eq!(info.mod_date.as_deref(), Some("D:20261219123045Z"));
}

#[test]
fn metadata_unset_emits_no_info_and_stays_byte_identical() {
    use zpdf_writer::DocumentMetadata;

    let mut plain = DocumentBuilder::new();
    let p1 = plain.add_page(200.0, 200.0);
    plain
        .add_text(p1, "Plain", 20.0, 100.0, "Helvetica", 12.0, (0.0, 0.0, 0.0))
        .unwrap();
    let plain_bytes = plain.build().expect("build plain");

    let mut reset = DocumentBuilder::new();
    let p2 = reset.add_page(200.0, 200.0);
    reset
        .add_text(p2, "Plain", 20.0, 100.0, "Helvetica", 12.0, (0.0, 0.0, 0.0))
        .unwrap();
    reset.set_title("Temporary");
    reset.set_metadata(DocumentMetadata::default());
    let reset_bytes = reset.build().expect("build reset");

    assert_eq!(
        plain_bytes, reset_bytes,
        "clearing metadata back to empty must produce byte-identical output"
    );
    let doc = PdfDocument::open(plain_bytes).expect("open plain PDF");
    assert!(doc.file().trailer.get("Info").is_none());
    assert!(doc.info().is_none());
}

#[test]
fn metadata_convenience_setters_and_incremental_update_compose() {
    use zpdf_writer::{IncrementalWriter, InfoUpdate};

    let mut builder = DocumentBuilder::new();
    let page = builder.add_page(200.0, 200.0);
    builder
        .add_text(page, "Doc", 20.0, 100.0, "Helvetica", 12.0, (0.0, 0.0, 0.0))
        .unwrap();
    builder.set_title("Initial Title");
    builder.set_author("Alice");
    builder.set_creation_date("D:20240229000000-05'30");
    assert_eq!(builder.metadata().title.as_deref(), Some("Initial Title"));
    builder.metadata_mut().producer = Some("zpdf".into());

    let initial_bytes = builder.build().expect("build");
    let doc = PdfDocument::open(initial_bytes.clone()).expect("open");
    let info = doc.info().expect("info");
    assert_eq!(info.title.as_deref(), Some("Initial Title"));
    assert_eq!(info.author.as_deref(), Some("Alice"));
    assert_eq!(info.producer.as_deref(), Some("zpdf"));
    assert_eq!(
        info.creation_date.as_deref(),
        Some("D:20240229000000-05'30")
    );

    // Updating the built PDF incrementally preserves existing /Info fields.
    let mut writer = IncrementalWriter::new(initial_bytes).expect("incremental writer");
    writer
        .set_info(&InfoUpdate {
            title: Some(Some("Updated Title".into())),
            ..Default::default()
        })
        .expect("set_info");
    let mut updated = std::io::Cursor::new(Vec::new());
    writer.write(&mut updated).expect("write");

    let doc2 = PdfDocument::open(updated.into_inner()).expect("reopen updated");
    let info2 = doc2.info().expect("info2");
    assert_eq!(info2.title.as_deref(), Some("Updated Title"));
    assert_eq!(info2.author.as_deref(), Some("Alice"));
    assert_eq!(
        info2.creation_date.as_deref(),
        Some("D:20240229000000-05'30")
    );
}

#[test]
fn metadata_validates_pdf_date_format() {
    for valid in [
        "D:2026",
        "D:202612",
        "D:20261219",
        "D:2026121912",
        "D:202612191230",
        "D:20261219123045",
        "D:20261219123045Z",
        "D:20261219123045+08'00'",
        "D:20240229235959-05'30",
    ] {
        let mut b = DocumentBuilder::new();
        b.add_page(100.0, 100.0);
        b.set_creation_date(valid);
        assert!(b.build().is_ok(), "valid PDF date {valid:?} must succeed");
    }

    for invalid in [
        "",
        "20261219",
        "D:202",
        "D:20261",
        "D:202600",
        "D:202613",
        "D:20250229", // non-leap year Feb 29
        "D:20260431", // April 31
        "D:20261219240000Z",
        "D:20261219126000Z",
        "D:20261219120060Z",
        "D:20261219123045Z00'",
        "D:20261219123045Z00'00",
        "D:20261219123045Z00'00'",
        "D:20261219123045+08'",
        "D:20261219120000+24'00'",
        "D:20261219120000+08'60'",
        "D:20261219120000+0800",
        "D:20261219120000Z01'00'",
        "D:20261219120000Zextra",
        "D:2026年",
    ] {
        let mut b = DocumentBuilder::new();
        b.add_page(100.0, 100.0);
        b.set_mod_date(invalid);
        assert!(
            b.build().is_err(),
            "invalid PDF date {invalid:?} must be rejected"
        );
    }
}

#[test]
fn empty_document_rejected_by_default_and_allowed_when_opted_in() {
    let default_builder = DocumentBuilder::new();
    assert!(!default_builder.allow_empty());
    let err = default_builder
        .build()
        .expect_err("0-page build must fail by default");
    match err {
        zpdf_core::Error::Io(io_err) => {
            assert_eq!(io_err.kind(), std::io::ErrorKind::InvalidInput);
        }
        other => panic!("expected InvalidInput Io error, got {other:?}"),
    }

    let mut opted_in = DocumentBuilder::new().with_allow_empty(true);
    assert!(opted_in.allow_empty());
    let bytes = opted_in.build().expect("0-page build with allow_empty");
    let text = String::from_utf8_lossy(&bytes);
    assert!(text.contains("/Type /Catalog"));
    assert!(text.contains("/Type /Pages"));
    assert!(text.contains("/Count 0"));
    assert!(text.contains("/Kids []"));
    assert!(text.contains("xref\n0 3\n"));
    assert!(text.contains("%%EOF"));

    let doc = PdfDocument::open(bytes).expect("zpdf-document opens 0-page PDF");
    assert_eq!(doc.page_count(), 0);
    assert!(doc.page(0).is_err());

    // Toggling back to false restores the default rejection.
    opted_in.set_allow_empty(false);
    assert!(!opted_in.allow_empty());
    assert!(opted_in.build().is_err());
}

#[test]
fn empty_document_title_cannot_create_a_page() {
    for title in [
        "Example 4 0 obj << /Type /Page >> endobj",
        "Example 4 0 obj << /MediaBox [0 0 10 10] >> endobj",
    ] {
        let mut builder = DocumentBuilder::new().with_allow_empty(true);
        builder.set_title(title);
        let doc = PdfDocument::open(builder.build().unwrap()).unwrap();
        assert_eq!(doc.page_count(), 0, "{title}");
        assert_eq!(doc.info().unwrap().title.as_deref(), Some(title));
    }
}

#[test]
fn empty_document_supports_metadata_lang_and_rejects_invalid_handles() {
    // Obtain a PageHandle from another builder and ensure an empty allow_empty
    // builder still rejects it.
    let mut other = DocumentBuilder::new();
    let foreign_page = other.add_page(200.0, 200.0);

    let mut builder = DocumentBuilder::new();
    builder.set_allow_empty(true);
    builder.set_title("Empty Meeting Notes");
    builder.set_author("Alcyo");
    builder.set_creation_date("D:20261220143000+08'00'");
    builder.set_lang("en-US");

    assert!(builder
        .add_text(
            foreign_page,
            "should fail",
            10.0,
            10.0,
            "Helvetica",
            12.0,
            (0.0, 0.0, 0.0)
        )
        .is_err());

    let bytes = builder.build().expect("0-page PDF with metadata");
    let doc = PdfDocument::open(bytes).expect("open 0-page PDF with metadata");
    assert_eq!(doc.page_count(), 0);
    let info = doc.info().expect("info dict");
    assert_eq!(info.title.as_deref(), Some("Empty Meeting Notes"));
    assert_eq!(info.author.as_deref(), Some("Alcyo"));
    assert_eq!(
        info.creation_date.as_deref(),
        Some("D:20261220143000+08'00'")
    );

    // Invalid metadata date is still rejected on 0-page builds.
    builder.set_mod_date("not-a-date");
    assert!(builder.build().is_err());
}

#[test]
fn embed_font_rejects_malformed_ttc_without_panicking() {
    // Regression test for fuzz (font) crash-82f7e6e12da257d1255ae092494444df9e88fc09
    let malformed_ttc = b"ttcfccxaA\r\x01\x00".to_vec();
    let mut builder = DocumentBuilder::new();
    assert!(builder.embed_font(malformed_ttc.clone()).is_err());
    assert!(builder.embed_composite_font(malformed_ttc).is_err());
}

#[test]
fn built_pdf_with_borrowed_jpeg_and_pixel_images_round_trips_deterministically() {
    let jpeg_rgb = vec![
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, 0x4A, 0x46, 0x49, 0x46, 0xFF, 0xD9,
    ];
    let jpeg_gray = vec![0xFF, 0xD8, 0xFF, 0xDB, 0x00, 0x04, 0x11, 0x22, 0xFF, 0xD9];

    let mut builder = DocumentBuilder::new();
    let p1 = builder.add_page(300.0, 300.0);
    builder
        .add_image(
            p1,
            ImageData::Jpeg {
                data: jpeg_rgb.clone(),
                width: 16,
                height: 12,
                components: 3,
            },
            10.0,
            10.0,
            100.0,
            75.0,
        )
        .unwrap();
    builder
        .add_image(
            p1,
            ImageData::Jpeg {
                data: jpeg_gray.clone(),
                width: 8,
                height: 8,
                components: 1,
            },
            120.0,
            10.0,
            64.0,
            64.0,
        )
        .unwrap();

    let p2 = builder.add_page(300.0, 300.0);
    builder
        .add_image(
            p2,
            ImageData::Rgb8 {
                width: 2,
                height: 1,
                pixels: vec![255, 0, 0, 0, 0, 255],
            },
            10.0,
            10.0,
            50.0,
            25.0,
        )
        .unwrap();
    builder
        .add_image(
            p2,
            ImageData::Rgba8 {
                width: 1,
                height: 2,
                pixels: vec![10, 20, 30, 128, 40, 50, 60, 255],
            },
            80.0,
            10.0,
            25.0,
            50.0,
        )
        .unwrap();

    // Calling build(&self) twice borrows the stored images without consuming
    // or mutating them and must yield identical PDF bytes.
    let bytes1 = builder.build().unwrap();
    let bytes2 = builder.build().unwrap();
    assert_eq!(bytes1, bytes2);

    let doc = PdfDocument::open(bytes1).unwrap();
    assert_eq!(doc.page_count(), 2);

    let page1 = doc.page(0).unwrap();
    let im1_id = page1.resources.xobjects["Im1"];
    let im1 = doc.file().resolve(im1_id).unwrap();
    let im1_stream = im1.as_stream().unwrap();
    assert_eq!(im1_stream.dict.get_name("Filter").unwrap(), "DCTDecode");
    assert_eq!(im1_stream.dict.get_name("ColorSpace").unwrap(), "DeviceRGB");
    assert_eq!(im1_stream.data.as_ref(), jpeg_rgb.as_slice());

    let im2_id = page1.resources.xobjects["Im2"];
    let im2 = doc.file().resolve(im2_id).unwrap();
    let im2_stream = im2.as_stream().unwrap();
    assert_eq!(im2_stream.dict.get_name("Filter").unwrap(), "DCTDecode");
    assert_eq!(
        im2_stream.dict.get_name("ColorSpace").unwrap(),
        "DeviceGray"
    );
    assert_eq!(im2_stream.data.as_ref(), jpeg_gray.as_slice());

    let page2 = doc.page(1).unwrap();
    let rgb_id = page2.resources.xobjects["Im1"];
    let rgb_decoded = doc.file().resolve_stream_data(rgb_id).unwrap();
    assert_eq!(rgb_decoded, vec![255, 0, 0, 0, 0, 255]);

    let rgba_id = page2.resources.xobjects["Im2"];
    let rgba_decoded = doc.file().resolve_stream_data(rgba_id).unwrap();
    assert_eq!(rgba_decoded, vec![10, 20, 30, 40, 50, 60]);
    let rgba_obj = doc.file().resolve(rgba_id).unwrap();
    let smask_id = rgba_obj.as_stream().unwrap().dict.get_ref("SMask").unwrap();
    let smask_decoded = doc.file().resolve_stream_data(smask_id).unwrap();
    assert_eq!(smask_decoded, vec![128, 255]);
}

#[test]
fn blank_and_path_only_pages_emit_empty_resources_dict() {
    let mut builder = DocumentBuilder::new();
    let _blank = builder.add_page(300.0, 400.0);
    let path_only = builder.add_page(300.0, 400.0);
    builder
        .add_path(
            path_only,
            vec![PathSegment::Rect {
                x: 20.0,
                y: 20.0,
                width: 100.0,
                height: 60.0,
            }],
            PathStyle {
                fill: Some((0.9, 0.9, 0.9)),
                stroke: Some((0.0, 0.0, 0.0)),
                line_width: 1.0,
            },
        )
        .unwrap();

    let bytes = builder.build().unwrap();
    let text = String::from_utf8_lossy(&bytes);
    assert_eq!(
        text.matches("/Resources << >>").count(),
        2,
        "both blank and opaque path-only pages must emit /Resources << >>"
    );

    let doc = PdfDocument::open(bytes).unwrap();
    assert_eq!(doc.page_count(), 2);
    for idx in 0..2 {
        let page_id = doc.page_id(idx).unwrap();
        let page_obj = doc.file().resolve(page_id).unwrap();
        let page_dict = page_obj.as_dict().unwrap();
        let res = page_dict
            .get("Resources")
            .expect("ISO 32000-1 Table 30 requires /Resources on every page");
        assert!(
            res.as_dict().unwrap().0.is_empty(),
            "resource-less page {idx} must carry an empty /Resources dict"
        );
    }
}

#[test]
fn image_xobject_dedup_via_add_image_and_embed_image_across_pages() {
    let mut builder = DocumentBuilder::new();
    let p1 = builder.add_page(400.0, 400.0);
    let p2 = builder.add_page(400.0, 400.0);

    let rgba = ImageData::Rgba8 {
        width: 2,
        height: 2,
        pixels: vec![
            255, 0, 0, 200, 0, 255, 0, 128, 0, 0, 255, 64, 255, 255, 0, 255,
        ],
    };

    // Embedding twice returns the exact same handle; changing options creates a distinct handle.
    let h1 = builder.embed_image(rgba.clone()).unwrap();
    let h1_dup = builder.embed_image(rgba.clone()).unwrap();
    assert_eq!(h1, h1_dup);

    let h_interp = builder
        .embed_image_with_options(rgba.clone(), ImageOptions::new().with_interpolate(true))
        .unwrap();
    assert_ne!(h1, h_interp);

    // Embed an unused image and verify it is never emitted into the PDF.
    let _unused = builder
        .embed_image(ImageData::Rgb8 {
            width: 1,
            height: 1,
            pixels: vec![1, 2, 3],
        })
        .unwrap();

    // Mix `add_image` and `add_image_handle` with the same payload across two pages.
    builder
        .add_image(p1, rgba.clone(), 10.0, 10.0, 80.0, 80.0)
        .unwrap();
    builder
        .add_image_handle(p1, h1, 110.0, 10.0, 80.0, 80.0)
        .unwrap();
    builder
        .add_image(p2, rgba, 20.0, 20.0, 120.0, 120.0)
        .unwrap();
    builder
        .add_image_handle(p2, h_interp, 160.0, 20.0, 120.0, 120.0)
        .unwrap();

    let bytes = builder.build().unwrap();
    let doc = PdfDocument::open(bytes.clone()).unwrap();
    let page1 = doc.page(0).unwrap();
    let page2 = doc.page(1).unwrap();

    // Page 1 drew the same image twice -> only 1 XObject resource `/Im1`, drawn twice.
    assert_eq!(page1.resources.xobjects.len(), 1);
    let p1_im1 = *page1.resources.xobjects.get("Im1").unwrap();
    let content1 = doc.file().resolve_stream_data(page1.contents[0]).unwrap();
    assert_eq!(
        String::from_utf8_lossy(&content1)
            .matches("/Im1 Do\n")
            .count(),
        2
    );

    // Page 2 shares the exact same indirect object for `h1` (`/Im1`), plus `h_interp` (`/Im2`).
    assert_eq!(page2.resources.xobjects.len(), 2);
    let p2_im1 = *page2.resources.xobjects.get("Im1").unwrap();
    let p2_im2 = *page2.resources.xobjects.get("Im2").unwrap();
    assert_eq!(
        p1_im1, p2_im1,
        "shared image across pages must reference one XObject"
    );
    assert_ne!(p2_im1, p2_im2);

    // Total image XObjects in the PDF: 2 main images + 2 SMasks = 4 (the unused image is absent).
    let text = String::from_utf8_lossy(&bytes);
    assert_eq!(text.matches("/Subtype /Image").count(), 4);

    // Invalid foreign handle is rejected without mutating state.
    let mut other = DocumentBuilder::new();
    let _ = other
        .embed_image(ImageData::Rgb8 {
            width: 1,
            height: 1,
            pixels: vec![0, 0, 0],
        })
        .unwrap();
    let _ = other
        .embed_image(ImageData::Rgb8 {
            width: 1,
            height: 1,
            pixels: vec![1, 1, 1],
        })
        .unwrap();
    let _ = other
        .embed_image(ImageData::Rgb8 {
            width: 1,
            height: 1,
            pixels: vec![2, 2, 2],
        })
        .unwrap();
    let foreign = other
        .embed_image(ImageData::Rgb8 {
            width: 1,
            height: 1,
            pixels: vec![3, 3, 3],
        })
        .unwrap();
    assert!(builder
        .add_image_handle(p1, foreign, 0.0, 0.0, 10.0, 10.0)
        .is_err());
}

#[test]
fn image_interpolate_flag_opt_in_and_applies_to_smask() {
    let mut builder = DocumentBuilder::new();
    let p = builder.add_page(300.0, 200.0);
    let rgba = ImageData::Rgba8 {
        width: 2,
        height: 2,
        pixels: vec![255; 16],
    };
    builder
        .add_image(p, rgba.clone(), 10.0, 10.0, 80.0, 80.0)
        .unwrap();
    builder
        .add_image_with_options(
            p,
            rgba,
            110.0,
            10.0,
            80.0,
            80.0,
            ImageOptions::new().with_interpolate(true),
        )
        .unwrap();

    let bytes = builder.build().unwrap();
    let doc = PdfDocument::open(bytes).unwrap();
    let page = doc.page(0).unwrap();

    let default_id = *page.resources.xobjects.get("Im1").unwrap();
    let default_stream = doc.file().resolve(default_id).unwrap();
    let default_dict = &default_stream.as_stream().unwrap().dict;
    assert!(
        default_dict.get("Interpolate").is_none(),
        "default image must omit /Interpolate"
    );
    let default_smask_id = default_dict.get_ref("SMask").unwrap();
    let default_smask = doc.file().resolve(default_smask_id).unwrap();
    assert!(
        default_smask
            .as_stream()
            .unwrap()
            .dict
            .get("Interpolate")
            .is_none(),
        "default SMask must omit /Interpolate"
    );

    let interp_id = *page.resources.xobjects.get("Im2").unwrap();
    let interp_stream = doc.file().resolve(interp_id).unwrap();
    let interp_dict = &interp_stream.as_stream().unwrap().dict;
    assert_eq!(
        interp_dict.get("Interpolate"),
        Some(&zpdf_core::PdfObject::Bool(true))
    );
    let interp_smask_id = interp_dict.get_ref("SMask").unwrap();
    let interp_smask = doc.file().resolve(interp_smask_id).unwrap();
    assert_eq!(
        interp_smask.as_stream().unwrap().dict.get("Interpolate"),
        Some(&zpdf_core::PdfObject::Bool(true)),
        "SMask must inherit /Interpolate true"
    );
}

fn minimal_icc_header(color_space: &[u8; 4]) -> Vec<u8> {
    let mut profile = vec![0u8; 128];
    profile[0..4].copy_from_slice(&128u32.to_be_bytes());
    profile[16..20].copy_from_slice(color_space);
    profile[36..40].copy_from_slice(b"acsp");
    profile
}

#[test]
fn image_icc_profile_emits_deduped_iccbased_and_validates_channels() {
    let srgb = include_bytes!("../src/srgb.icc").to_vec();
    let gray_icc = minimal_icc_header(b"GRAY");
    let cmyk_icc = minimal_icc_header(b"CMYK");

    let mut builder = DocumentBuilder::new();
    let p = builder.add_page(400.0, 400.0);

    // Three distinct 3-channel images sharing the same sRGB ICC profile.
    builder
        .add_image_with_options(
            p,
            ImageData::Rgb8 {
                width: 1,
                height: 1,
                pixels: vec![200, 100, 50],
            },
            10.0,
            10.0,
            50.0,
            50.0,
            ImageOptions::new().with_icc_profile(srgb.clone()),
        )
        .unwrap();
    builder
        .add_image_with_options(
            p,
            ImageData::Rgba8 {
                width: 1,
                height: 1,
                pixels: vec![50, 100, 200, 128],
            },
            70.0,
            10.0,
            50.0,
            50.0,
            ImageOptions::new().with_icc_profile(srgb.clone()),
        )
        .unwrap();
    builder
        .add_image_with_options(
            p,
            ImageData::Jpeg {
                data: vec![0xFF, 0xD8, 0xFF, 0xD9],
                width: 1,
                height: 1,
                components: 3,
            },
            130.0,
            10.0,
            50.0,
            50.0,
            ImageOptions::new().with_icc_profile(srgb.clone()),
        )
        .unwrap();

    // 1-channel Gray JPEG + 4-channel CMYK JPEG with matching ICC profiles.
    builder
        .add_image_with_options(
            p,
            ImageData::Jpeg {
                data: vec![0xFF, 0xD8, 0x01, 0xFF, 0xD9],
                width: 1,
                height: 1,
                components: 1,
            },
            190.0,
            10.0,
            50.0,
            50.0,
            ImageOptions::new().with_icc_profile(gray_icc.clone()),
        )
        .unwrap();
    builder
        .add_image_with_options(
            p,
            ImageData::Jpeg {
                data: vec![0xFF, 0xD8, 0x04, 0xFF, 0xD9],
                width: 1,
                height: 1,
                components: 4,
            },
            250.0,
            10.0,
            50.0,
            50.0,
            ImageOptions::new().with_icc_profile(cmyk_icc.clone()),
        )
        .unwrap();

    // Validation failures must error eagerly without mutating builder state.
    let before = builder.build().unwrap();
    // Too short
    assert!(builder
        .embed_image_with_options(
            ImageData::Rgb8 {
                width: 1,
                height: 1,
                pixels: vec![0, 0, 0],
            },
            ImageOptions::new().with_icc_profile(vec![0; 64]),
        )
        .is_err());
    // Missing 'acsp'
    let mut bad_sig = minimal_icc_header(b"RGB ");
    bad_sig[36..40].copy_from_slice(b"XXXX");
    assert!(builder
        .embed_image_with_options(
            ImageData::Rgb8 {
                width: 1,
                height: 1,
                pixels: vec![0, 0, 0],
            },
            ImageOptions::new().with_icc_profile(bad_sig),
        )
        .is_err());
    // Channel mismatch: GRAY profile on RGB image, RGB profile on Gray JPEG
    assert!(builder
        .embed_image_with_options(
            ImageData::Rgb8 {
                width: 1,
                height: 1,
                pixels: vec![0, 0, 0],
            },
            ImageOptions::new().with_icc_profile(gray_icc),
        )
        .is_err());
    assert!(builder
        .embed_image_with_options(
            ImageData::Jpeg {
                data: vec![0xFF, 0xD8, 0xFF, 0xD9],
                width: 1,
                height: 1,
                components: 1,
            },
            ImageOptions::new().with_icc_profile(srgb.clone()),
        )
        .is_err());
    assert_eq!(before, builder.build().unwrap());

    let doc = PdfDocument::open(before).unwrap();
    let page = doc.page(0).unwrap();

    let icc_ref_of = |name: &str| {
        let id = *page.resources.xobjects.get(name).unwrap();
        let stream = doc.file().resolve(id).unwrap();
        let cs = stream.as_stream().unwrap().dict.get("ColorSpace").unwrap();
        let arr = cs.as_array().unwrap();
        assert_eq!(arr[0].as_name().unwrap(), "ICCBased");
        arr[1].as_ref().unwrap()
    };

    let icc1 = icc_ref_of("Im1");
    let icc2 = icc_ref_of("Im2");
    let icc3 = icc_ref_of("Im3");
    assert_eq!(
        icc1, icc2,
        "identical RGB ICC profiles must be deduplicated"
    );
    assert_eq!(icc2, icc3, "JPEG and RGB8 must share the same ICC stream");

    let rgb_icc_stream = doc.file().resolve(icc1).unwrap();
    let rgb_icc_dict = &rgb_icc_stream.as_stream().unwrap().dict;
    assert_eq!(rgb_icc_dict.get_i64("N").unwrap(), 3);
    assert_eq!(rgb_icc_dict.get_name("Alternate").unwrap(), "DeviceRGB");
    assert_eq!(doc.file().resolve_stream_data(icc1).unwrap(), srgb);

    // Rgba8 SMask must stay DeviceGray (never ICCBased).
    let rgba_id = *page.resources.xobjects.get("Im2").unwrap();
    let smask_id = doc
        .file()
        .resolve(rgba_id)
        .unwrap()
        .as_stream()
        .unwrap()
        .dict
        .get_ref("SMask")
        .unwrap();
    let smask_obj = doc.file().resolve(smask_id).unwrap();
    let smask_dict = &smask_obj.as_stream().unwrap().dict;
    assert_eq!(smask_dict.get_name("ColorSpace").unwrap(), "DeviceGray");

    let icc_gray = icc_ref_of("Im4");
    let gray_obj = doc.file().resolve(icc_gray).unwrap();
    let gray_dict = &gray_obj.as_stream().unwrap().dict;
    assert_eq!(gray_dict.get_i64("N").unwrap(), 1);
    assert_eq!(gray_dict.get_name("Alternate").unwrap(), "DeviceGray");

    let icc_cmyk = icc_ref_of("Im5");
    let cmyk_obj = doc.file().resolve(icc_cmyk).unwrap();
    let cmyk_dict = &cmyk_obj.as_stream().unwrap().dict;
    assert_eq!(cmyk_dict.get_i64("N").unwrap(), 4);
    assert_eq!(cmyk_dict.get_name("Alternate").unwrap(), "DeviceCMYK");
}

#[test]
fn image_rgb16_and_rgba16_png_round_trip() {
    use image::{ImageBuffer, ImageFormat, Rgb, Rgba};
    use std::io::Cursor;

    // 1. Encode a 2x2 16-bit RGB PNG and decode it back through the `image` crate.
    let rgb16_src: ImageBuffer<Rgb<u16>, Vec<u16>> = ImageBuffer::from_raw(
        2,
        2,
        vec![
            0xFFFF, 0x0000, 0x1234, // (0,0)
            0x0000, 0x8000, 0xABCD, // (1,0)
            0x4321, 0xFFFF, 0x0000, // (0,1)
            0x0102, 0x0304, 0x0506, // (1,1)
        ],
    )
    .unwrap();
    let mut rgb16_png = Cursor::new(Vec::new());
    rgb16_src
        .write_to(&mut rgb16_png, ImageFormat::Png)
        .unwrap();
    let decoded_rgb16 = image::load_from_memory_with_format(rgb16_png.get_ref(), ImageFormat::Png)
        .unwrap()
        .into_rgb16();

    // 2. Encode a 2x1 16-bit RGBA PNG and decode it back through the `image` crate.
    let rgba16_src: ImageBuffer<Rgba<u16>, Vec<u16>> = ImageBuffer::from_raw(
        2,
        1,
        vec![
            0xFFFF, 0x1111, 0x2222, 0x8000, // (0,0)
            0x3333, 0xFFFF, 0x4444, 0xFFFF, // (1,0)
        ],
    )
    .unwrap();
    let mut rgba16_png = Cursor::new(Vec::new());
    rgba16_src
        .write_to(&mut rgba16_png, ImageFormat::Png)
        .unwrap();
    let decoded_rgba16 =
        image::load_from_memory_with_format(rgba16_png.get_ref(), ImageFormat::Png)
            .unwrap()
            .into_rgba16();

    // Also verify `from_rgb16_be` and `from_rgba16_be` helpers.
    let be_rgb: Vec<u8> = decoded_rgb16
        .as_raw()
        .iter()
        .flat_map(|s| s.to_be_bytes())
        .collect();
    let from_be_rgb = ImageData::from_rgb16_be(2, 2, &be_rgb).unwrap();
    let be_rgba: Vec<u8> = decoded_rgba16
        .as_raw()
        .iter()
        .flat_map(|s| s.to_be_bytes())
        .collect();
    let from_be_rgba = ImageData::from_rgba16_be(2, 1, &be_rgba).unwrap();
    assert_eq!(
        from_be_rgb,
        ImageData::Rgb16 {
            width: 2,
            height: 2,
            pixels: decoded_rgb16.clone().into_raw(),
        }
    );
    assert_eq!(
        from_be_rgba,
        ImageData::Rgba16 {
            width: 2,
            height: 1,
            pixels: decoded_rgba16.clone().into_raw(),
        }
    );
    assert!(ImageData::from_rgb16_be(2, 2, &[0u8; 5]).is_err());
    assert!(ImageData::from_rgba16_be(2, 1, &[0u8; 7]).is_err());

    let mut builder = DocumentBuilder::new();
    let p = builder.add_page(300.0, 200.0);
    builder
        .add_image(p, from_be_rgb, 10.0, 10.0, 100.0, 100.0)
        .unwrap();
    builder
        .add_image_with_options(
            p,
            from_be_rgba,
            130.0,
            10.0,
            100.0,
            50.0,
            ImageOptions::new().with_interpolate(true),
        )
        .unwrap();

    let bytes = builder.build().unwrap();
    let doc = PdfDocument::open(bytes).unwrap();
    let page = doc.page(0).unwrap();

    // Verify 16-bit RGB image stream is big-endian exact.
    let rgb_id = *page.resources.xobjects.get("Im1").unwrap();
    let rgb_obj = doc.file().resolve(rgb_id).unwrap();
    let rgb_dict = &rgb_obj.as_stream().unwrap().dict;
    assert_eq!(rgb_dict.get_i64("BitsPerComponent").unwrap(), 16);
    assert_eq!(rgb_dict.get_name("ColorSpace").unwrap(), "DeviceRGB");
    assert_eq!(doc.file().resolve_stream_data(rgb_id).unwrap(), be_rgb);

    // Verify 16-bit RGBA image + 16-bit SMask streams are big-endian exact.
    let rgba_id = *page.resources.xobjects.get("Im2").unwrap();
    let rgba_obj = doc.file().resolve(rgba_id).unwrap();
    let rgba_dict = &rgba_obj.as_stream().unwrap().dict;
    assert_eq!(rgba_dict.get_i64("BitsPerComponent").unwrap(), 16);
    assert_eq!(
        rgba_dict.get("Interpolate"),
        Some(&zpdf_core::PdfObject::Bool(true))
    );
    let expected_rgb: Vec<u8> = [0xFFFFu16, 0x1111, 0x2222, 0x3333, 0xFFFF, 0x4444]
        .into_iter()
        .flat_map(u16::to_be_bytes)
        .collect();
    assert_eq!(
        doc.file().resolve_stream_data(rgba_id).unwrap(),
        expected_rgb
    );

    let smask_id = rgba_dict.get_ref("SMask").unwrap();
    let smask_obj = doc.file().resolve(smask_id).unwrap();
    let smask_dict = &smask_obj.as_stream().unwrap().dict;
    assert_eq!(smask_dict.get_i64("BitsPerComponent").unwrap(), 16);
    assert_eq!(smask_dict.get_name("ColorSpace").unwrap(), "DeviceGray");
    assert_eq!(
        smask_dict.get("Interpolate"),
        Some(&zpdf_core::PdfObject::Bool(true))
    );
    let expected_alpha: Vec<u8> = [0x8000u16, 0xFFFF]
        .into_iter()
        .flat_map(u16::to_be_bytes)
        .collect();
    assert_eq!(
        doc.file().resolve_stream_data(smask_id).unwrap(),
        expected_alpha
    );
}

#[test]
fn add_image_rejects_non_finite_or_non_positive_geometry_without_mutating() {
    let mut builder = DocumentBuilder::new();
    let p = builder.add_page(200.0, 200.0);
    let pixel = ImageData::Rgb8 {
        width: 1,
        height: 1,
        pixels: vec![10, 20, 30],
    };
    let handle = builder.embed_image(pixel.clone()).unwrap();
    builder
        .add_image_handle(p, handle, 10.0, 10.0, 20.0, 20.0)
        .unwrap();
    let before = builder.build().unwrap();

    let bad_rects = [
        (f64::NAN, 0.0, 10.0, 10.0),
        (0.0, f64::NAN, 10.0, 10.0),
        (0.0, 0.0, f64::NAN, 10.0),
        (0.0, 0.0, 10.0, f64::NAN),
        (f64::INFINITY, 0.0, 10.0, 10.0),
        (0.0, f64::NEG_INFINITY, 10.0, 10.0),
        (0.0, 0.0, f64::INFINITY, 10.0),
        (0.0, 0.0, 10.0, f64::INFINITY),
        (0.0, 0.0, 0.0, 10.0),
        (0.0, 0.0, 10.0, 0.0),
        (0.0, 0.0, -1.0, 10.0),
        (0.0, 0.0, 10.0, -1.0),
    ];

    for (x, y, w, h) in bad_rects {
        assert!(
            builder.add_image(p, pixel.clone(), x, y, w, h).is_err(),
            "add_image must reject ({x:?}, {y:?}, {w:?}, {h:?})"
        );
        assert!(
            builder.add_image_handle(p, handle, x, y, w, h).is_err(),
            "add_image_handle must reject ({x:?}, {y:?}, {w:?}, {h:?})"
        );
        assert!(
            builder
                .add_image_with_options(p, pixel.clone(), x, y, w, h, ImageOptions::default())
                .is_err(),
            "add_image_with_options must reject ({x:?}, {y:?}, {w:?}, {h:?})"
        );
        assert!(
            builder
                .add_tagged_image_handle(
                    p,
                    handle,
                    x,
                    y,
                    w,
                    h,
                    TagSpec {
                        role: StructRole::Figure,
                        alt: Some("img".into()),
                        actual_text: None,
                    },
                )
                .is_err(),
            "add_tagged_image_handle must reject ({x:?}, {y:?}, {w:?}, {h:?})"
        );
    }

    assert_eq!(
        before,
        builder.build().unwrap(),
        "rejected image placements must not mutate builder state"
    );
}

#[test]
fn cff1_subset_budget_controls_dense_vs_sparse_subsetting() {
    let cid_otf = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../crates/zpdf-font/tests/fixtures/coverage-cid.otf"
    ))
    .expect("read coverage-cid.otf");
    let orig_glyphs = ttf_parser::Face::parse(&cid_otf, 0)
        .unwrap()
        .number_of_glyphs();
    assert!(orig_glyphs > 2, "fixture must have more than 2 glyphs");

    let embedded_glyph_count = |pdf: Vec<u8>| -> u16 {
        let doc = PdfDocument::open(pdf).unwrap();
        let page = doc.page(0).unwrap();
        let font_ref = *page.resources.fonts.get("F1").unwrap();
        let font = doc.file().resolve(font_ref).unwrap();
        let cid_ref = font
            .as_dict()
            .unwrap()
            .get("DescendantFonts")
            .unwrap()
            .as_array()
            .unwrap()[0]
            .as_ref()
            .unwrap();
        let cid = doc.file().resolve(cid_ref).unwrap();
        let fd_ref = cid.as_dict().unwrap().get_ref("FontDescriptor").unwrap();
        let fd = doc.file().resolve(fd_ref).unwrap();
        let ff3_ref = fd.as_dict().unwrap().get_ref("FontFile3").unwrap();
        let ff3_bytes = doc.file().resolve_stream_data(ff3_ref).unwrap();
        ttf_parser::Face::parse(&ff3_bytes, 0)
            .unwrap()
            .number_of_glyphs()
    };

    // Default budget (8 MiB): densely remaps CFF1 to just .notdef + 'A' (2 glyphs).
    let mut dense_builder = DocumentBuilder::new();
    assert_eq!(dense_builder.cff_subset_budget(), DEFAULT_CFF_SUBSET_BUDGET);
    let p1 = dense_builder.add_page(200.0, 200.0);
    let f1 = dense_builder.embed_composite_font(cid_otf.clone()).unwrap();
    dense_builder
        .add_text_embedded(p1, "A", 10.0, 100.0, f1, 12.0, (0.0, 0.0, 0.0))
        .unwrap();
    let dense_glyphs = embedded_glyph_count(dense_builder.build().unwrap());
    assert_eq!(
        dense_glyphs, 2,
        "default budget must densely subset CFF1 to .notdef + used glyph"
    );

    // Budget 0: falls back to sparse CFF1 subsetting, preserving all glyph slots.
    let mut sparse_builder = DocumentBuilder::new().with_cff_subset_budget(0);
    assert_eq!(sparse_builder.cff_subset_budget(), 0);
    let p2 = sparse_builder.add_page(200.0, 200.0);
    let f2 = sparse_builder.embed_composite_font(cid_otf).unwrap();
    sparse_builder
        .add_text_embedded(p2, "A", 10.0, 100.0, f2, 12.0, (0.0, 0.0, 0.0))
        .unwrap();
    let sparse_glyphs = embedded_glyph_count(sparse_builder.build().unwrap());
    assert_eq!(
        sparse_glyphs, orig_glyphs,
        "zero budget must fall back to sparse CFF1 subsetting"
    );
}

#[test]
fn adobe_app14_cmyk_jpeg_emits_inverted_decode_in_parsed_xobject() {
    let adobe_cmyk = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../zpdf-image/src/testdata/cmyk_cyan_8x8.jpg"
    ))
    .expect("read cmyk_cyan_8x8.jpg");
    let plain_cmyk = vec![0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02, 0xFF, 0xD9];

    let mut builder = DocumentBuilder::new();
    let page = builder.add_page(200.0, 200.0);
    builder
        .add_image(
            page,
            ImageData::Jpeg {
                data: adobe_cmyk,
                width: 8,
                height: 8,
                components: 4,
            },
            10.0,
            10.0,
            80.0,
            80.0,
        )
        .unwrap();
    builder
        .add_image(
            page,
            ImageData::Jpeg {
                data: plain_cmyk,
                width: 8,
                height: 8,
                components: 4,
            },
            100.0,
            10.0,
            80.0,
            80.0,
        )
        .unwrap();

    let pdf = builder.build().unwrap();
    let doc = PdfDocument::open(pdf).unwrap();
    let p0 = doc.page(0).unwrap();

    let im1 = doc
        .file()
        .resolve(*p0.resources.xobjects.get("Im1").unwrap())
        .unwrap();
    let im1_dict = &im1.as_stream().unwrap().dict;
    assert_eq!(im1_dict.get_name("ColorSpace").unwrap(), "DeviceCMYK");
    let decode = im1_dict
        .get("Decode")
        .expect("Adobe APP14 4-component JPEG must emit /Decode")
        .as_array()
        .unwrap();
    let expected: Vec<zpdf_core::PdfObject> = [1, 0, 1, 0, 1, 0, 1, 0]
        .into_iter()
        .map(zpdf_core::PdfObject::Integer)
        .collect();
    assert_eq!(decode, expected.as_slice());

    let im2 = doc
        .file()
        .resolve(*p0.resources.xobjects.get("Im2").unwrap())
        .unwrap();
    let im2_dict = &im2.as_stream().unwrap().dict;
    assert_eq!(im2_dict.get_name("ColorSpace").unwrap(), "DeviceCMYK");
    assert!(
        im2_dict.get("Decode").is_none(),
        "plain 4-component JPEG without Adobe APP14 must omit /Decode"
    );
}
