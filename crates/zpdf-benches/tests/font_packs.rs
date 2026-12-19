use std::sync::Arc;

use zpdf::{FontProvider, PdfDocument};
use zpdf_benches::{font_pack_workloads as fixtures, font_workloads};

#[test]
fn lazy_real_cjk_font_renders_headlessly_with_original_pdf_metrics() {
    let encoded = fixtures::compress(fixtures::CJK);
    let pack = fixtures::pack(encoded, fixtures::CJK.len() as u64);
    let provider = Arc::new(FontProvider::memory_only());
    provider
        .register_pack(Arc::clone(&pack), 0, &[fixtures::ALIAS])
        .unwrap();
    let doc = PdfDocument::open(fixtures::pdf())
        .unwrap()
        .with_font_provider(provider);
    assert!(!pack.is_decoded());
    let setup = fixtures::assert_cjk(&doc);
    assert!(pack.is_decoded());
    let svg = zpdf_svg_export::display_list_to_svg(
        &setup.dl,
        &setup.font_cache,
        &setup.image_cache,
        &zpdf_svg_export::SvgOptions::default(),
    );
    // Resolve the four uses in paint order and check all twenty closed contours.
    let (defs, body) = svg.split_once("</defs>").expect("SVG glyph definitions");
    let mut outlines = std::collections::HashMap::new();
    for path in defs
        .split(['<', '>'])
        .filter(|tag| tag.starts_with("path "))
    {
        let attr = |key: &str| path.split_once(key).unwrap().1.split_once('"').unwrap().0;
        let id = attr(" id=\"");
        let d = attr(" d=\"");
        let count = d.matches('M').count();
        assert_eq!(d.matches('Z').count(), count, "open contour in {id}");
        assert!(outlines.insert(id, count).is_none(), "duplicate {id}");
    }
    let contours: Vec<_> = body
        .split(['<', '>'])
        .filter(|tag| tag.starts_with("use "))
        .map(|tag| {
            let id = tag
                .split_once(" href=\"#")
                .unwrap()
                .1
                .split_once('"')
                .unwrap()
                .0;
            *outlines.get(id).expect("glyph use must resolve to a path")
        })
        .collect();
    assert_eq!(outlines.len(), 4);
    assert_eq!(contours, [3, 4, 6, 7]);
}

#[test]
fn late_font_pack_registration_refreshes_a_missing_face() {
    let provider = Arc::new(FontProvider::memory_only());
    let doc = PdfDocument::open(fixtures::pdf())
        .unwrap()
        .with_font_provider(Arc::clone(&provider));
    let before = font_workloads::setup(&doc, 144.0);
    assert!(!before
        .font_cache
        .get_by_name("F1")
        .unwrap()
        .1
        .has_font_data());
    provider
        .register_pack(
            fixtures::pack(
                fixtures::compress(fixtures::CJK),
                fixtures::CJK.len() as u64,
            ),
            0,
            &[fixtures::ALIAS],
        )
        .unwrap();
    fixtures::assert_cjk(&doc);
    assert!(!before
        .font_cache
        .get_by_name("F1")
        .unwrap()
        .1
        .has_font_data());
}
