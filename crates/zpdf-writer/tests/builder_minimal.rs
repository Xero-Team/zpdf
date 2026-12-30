//! Pure `DocumentBuilder` integration tests that must compile and pass with
//! `--no-default-features` (no `rewrite`, `encrypt`, `sign`, or `zpdf-document`
//! dependency).

use zpdf_writer::{
    DocumentBuilder, ImageData, ImageOptions, PathSegment, PathStyle, StructRole, TagSpec,
    DEFAULT_CFF_SUBSET_BUDGET,
};

fn bytes_contain(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn minimal_no_default_features_builder_emits_resources_and_dedups_images() {
    let mut builder = DocumentBuilder::new();
    assert_eq!(builder.cff_subset_budget(), DEFAULT_CFF_SUBSET_BUDGET);
    assert_eq!(DEFAULT_CFF_SUBSET_BUDGET, 8 * 1024 * 1024);
    builder.set_cff_subset_budget(2 * 1024 * 1024);
    assert_eq!(builder.cff_subset_budget(), 2 * 1024 * 1024);

    // Page 1: blank page (must still emit `/Resources << >>`).
    let _blank = builder.add_page(200.0, 200.0);

    // Page 2: path-only opaque page (must still emit `/Resources << >>`).
    let path_page = builder.add_page(200.0, 200.0);
    builder
        .add_path(
            path_page,
            vec![PathSegment::Rect {
                x: 10.0,
                y: 10.0,
                width: 50.0,
                height: 50.0,
            }],
            PathStyle::default(),
        )
        .unwrap();

    // Page 3: shared image handle with `/Interpolate true` + Tagged PDF `StructRole`.
    let img_page = builder.add_page(300.0, 300.0);
    let img = ImageData::Rgba16 {
        width: 2,
        height: 1,
        pixels: vec![65535, 0, 0, 32768, 0, 65535, 0, 65535],
    };
    let opts = ImageOptions::new().with_interpolate(true);
    let h1 = builder
        .embed_image_with_options(img.clone(), opts.clone())
        .unwrap();
    let h2 = builder.embed_image_with_options(img, opts).unwrap();
    assert_eq!(h1, h2, "identical image+options must dedup to same handle");

    builder
        .add_image_handle(img_page, h1, 10.0, 10.0, 100.0, 50.0)
        .unwrap();
    builder
        .add_tagged_image_handle(
            img_page,
            h1,
            120.0,
            10.0,
            100.0,
            50.0,
            TagSpec {
                role: StructRole::Figure,
                alt: Some("16-bit figure".into()),
                actual_text: None,
            },
        )
        .unwrap();

    // Invalid placement geometry must fail without mutating state.
    assert!(builder
        .add_image_handle(img_page, h1, f64::NAN, 0.0, 10.0, 10.0)
        .is_err());
    assert!(builder
        .add_image_handle(img_page, h1, 0.0, 0.0, 0.0, 10.0)
        .is_err());
    assert!(builder
        .add_image_handle(img_page, h1, 0.0, 0.0, 10.0, -5.0)
        .is_err());

    let pdf = builder.build().unwrap();
    assert!(pdf.starts_with(b"%PDF-1.7"));
    assert!(bytes_contain(&pdf, b"/Resources << >>"));
    assert!(bytes_contain(&pdf, b"/BitsPerComponent 16"));
    assert!(bytes_contain(&pdf, b"/Interpolate true"));
    assert!(bytes_contain(&pdf, b"/StructTreeRoot"));
    // Exactly 1 main Image XObject + 1 SMask XObject = 2 `/Subtype /Image` entries.
    let image_subtype_count = pdf
        .windows(b"/Subtype /Image".len())
        .filter(|w| *w == b"/Subtype /Image")
        .count();
    assert_eq!(image_subtype_count, 2);
}
