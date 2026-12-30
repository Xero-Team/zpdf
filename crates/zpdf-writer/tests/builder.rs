//! Round-trip tests: PDFs authored by DocumentBuilder must parse and render
//! with zpdf's own reader.

use zpdf_document::{PdfDocument, StructRole};
use zpdf_writer::{
    BlendMode, DocumentBuilder, ImageData, PathPaintOptions, PathSegment, PathStyle, TagSpec,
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
