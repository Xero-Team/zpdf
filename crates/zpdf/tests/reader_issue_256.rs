//! End-to-end regression tests for issue #256:
//! 1. Non-embedded font fallback hook & missing-outline diagnostics
//! 2. Complete ZapfDingbats glyph-name-to-Unicode mapping (ZDGL)
//! 3. `/Pages` tree recovery diagnostics (`PageTreeDiagnostics`)
//! 4. Bounded breadth-first outline traversal (`outline_with_limits`)

use std::sync::Arc;

use zpdf::{
    ConversionMode, ConversionOptions, FontProvider, OutlineLimits, PdfDocument,
    ProcessingDiagnostics, SystemFontMatch,
};

const PRIMARY_TTF: &[u8] = include_bytes!("../../zpdf-font/tests/fixtures/coverage-primary.ttf");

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

fn stream(extra_dict: &str, body: &[u8]) -> Vec<u8> {
    let mut out = format!("<< /Length {} {extra_dict}>>\nstream\n", body.len()).into_bytes();
    out.extend_from_slice(body);
    out.extend_from_slice(b"\nendstream");
    out
}

fn extract_page_text(doc: &PdfDocument, page: usize) -> String {
    let converted = zpdf::convert_pdf(
        doc,
        &[page],
        ConversionOptions {
            mode: ConversionMode::TextOnly,
            use_structure: false,
        },
    )
    .expect("convert_pdf");
    converted.pages[0].text.clone()
}

// ---------------------------------------------------------------------------
// 1. Non-embedded font missing-outline diagnostics & platform resolver hook
// ---------------------------------------------------------------------------

fn non_embedded_hebrew_pdf(content: &[u8]) -> Vec<u8> {
    // Non-embedded TrueType font `ArialHebrew` with explicit `/ToUnicode` mapping
    // <41> -> U+05D0 (Hebrew Alef 'א'), <42> -> U+05D1 ('ב'), <20> -> U+0020 (' ').
    let to_unicode = b"\
/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
1 begincodespacerange <00> <FF> endcodespacerange
3 beginbfchar
<41> <05D0>
<42> <05D1>
<20> <0020>
endbfchar
endcmap
CMapName currentdict /CMap defineresource pop
end end";
    assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] \
          /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>"
            .to_vec(),
        stream("", content),
        b"<< /Type /Font /Subtype /TrueType /BaseFont /ArialHebrew \
          /Encoding << /Type /Encoding /Differences [32 /space 65 /uni05D0 66 /uni05D1] >> \
          /FirstChar 32 /LastChar 66 \
          /Widths [278 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 600 600] \
          /ToUnicode 6 0 R >>"
            .to_vec(),
        stream("", to_unicode),
    ])
}

#[test]
fn non_embedded_missing_outlines_recorded_without_false_positives() {
    // Visible Hebrew run with no matching font (strict memory-only provider):
    // must report `non_embedded_missing_outlines == 1`, stay distinct from
    // `embedded_font_fallbacks` / `missing_glyph_outlines`, and keep text
    // extraction working via `/ToUnicode`.
    let visible_pdf = non_embedded_hebrew_pdf(b"0 0 0 rg BT /F1 24 Tf 20 40 Td <4142> Tj ET");
    let doc = PdfDocument::open(visible_pdf)
        .unwrap()
        .with_font_provider(Arc::new(FontProvider::memory_only()));
    let page = zpdf::interpret_page(&doc, 0, Default::default()).unwrap();
    assert_eq!(page.stats.diagnostics.embedded_font_fallbacks, 0);
    assert_eq!(page.stats.diagnostics.missing_glyph_outlines, 0);
    assert_eq!(page.stats.diagnostics.non_embedded_missing_outlines, 1);
    assert!(!page.stats.diagnostics.is_empty());
    assert_eq!(page.stats.diagnostics.first_affected_page, Some(0));
    assert!(page.is_complete());
    assert!(page
        .stats
        .diagnostics
        .to_json()
        .contains("\"non_embedded_missing_outlines\":1"));
    // PDF stores glyphs in visual L->R order (`א` then `ב`), so text extraction
    // reverses the RTL Hebrew run into logical reading order (`בא`).
    assert_eq!(extract_page_text(&doc, 0).trim(), "\u{05D1}\u{05D0}");

    // Non-embedded font substituted by a face lacking Hebrew coverage:
    // PRIMARY_TTF only covers Latin, not U+05D0/U+05D1 -> still reports
    // `non_embedded_missing_outlines == 1`.
    let latin_only = Arc::new(FontProvider::memory_only());
    latin_only
        .register_with_aliases(PRIMARY_TTF, 0, &["ArialHebrew"])
        .unwrap();
    let doc_sub = PdfDocument::open(non_embedded_hebrew_pdf(
        b"0 0 0 rg BT /F1 24 Tf 20 40 Td <4142> Tj ET",
    ))
    .unwrap()
    .with_font_provider(latin_only);
    let page_sub = zpdf::interpret_page(&doc_sub, 0, Default::default()).unwrap();
    assert_eq!(page_sub.stats.diagnostics.non_embedded_missing_outlines, 1);

    // Invisible text (Tr 3): must NOT record missing outlines.
    let invisible_pdf =
        non_embedded_hebrew_pdf(b"0 0 0 rg BT /F1 24 Tf 3 Tr 20 40 Td <4142> Tj ET");
    let doc_inv = PdfDocument::open(invisible_pdf)
        .unwrap()
        .with_font_provider(Arc::new(FontProvider::memory_only()));
    let page_inv = zpdf::interpret_page(&doc_inv, 0, Default::default()).unwrap();
    assert_eq!(page_inv.stats.diagnostics, ProcessingDiagnostics::default());

    // Whitespace-only visible run (<2020>): must NOT record missing outlines.
    let ws_pdf = non_embedded_hebrew_pdf(b"0 0 0 rg BT /F1 24 Tf 20 40 Td <2020> Tj ET");
    let doc_ws = PdfDocument::open(ws_pdf)
        .unwrap()
        .with_font_provider(Arc::new(FontProvider::memory_only()));
    let page_ws = zpdf::interpret_page(&doc_ws, 0, Default::default()).unwrap();
    assert_eq!(page_ws.stats.diagnostics, ProcessingDiagnostics::default());
}

#[test]
fn platform_resolver_hook_supplies_non_embedded_font_and_clears_diagnostic() {
    let content = b"0 0 0 rg BT /F1 24 Tf 20 40 Td (ABC) Tj ET";
    let pdf = assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 180 100] \
          /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>"
            .to_vec(),
        stream("", content),
        b"<< /Type /Font /Subtype /TrueType /BaseFont /CustomPlatformFace \
          /Encoding /WinAnsiEncoding >>"
            .to_vec(),
    ]);

    // Without resolver -> missing non-embedded outline recorded.
    let doc_missing = PdfDocument::open(pdf.clone())
        .unwrap()
        .with_font_provider(Arc::new(FontProvider::memory_only()));
    let page_missing = zpdf::interpret_page(&doc_missing, 0, Default::default()).unwrap();
    assert_eq!(
        page_missing.stats.diagnostics.non_embedded_missing_outlines,
        1
    );

    // With platform resolver supplying PRIMARY_TTF -> clean diagnostics + ink.
    let provider = Arc::new(FontProvider::memory_only().with_platform_resolver(
        |base_font, _, _| {
            (base_font == "CustomPlatformFace").then(|| SystemFontMatch {
                data: Arc::from(PRIMARY_TTF),
                face_index: 0,
            })
        },
    ));
    let doc_ok = PdfDocument::open(pdf).unwrap().with_font_provider(provider);
    let page_ok = zpdf::interpret_page(&doc_ok, 0, Default::default()).unwrap();
    assert_eq!(page_ok.stats.diagnostics, ProcessingDiagnostics::default());
    #[cfg(feature = "cpu-render")]
    {
        use zpdf::RenderBackend;
        let rendered = zpdf::cpu::CpuRenderer::new()
            .with_fonts(&page_ok.fonts)
            .render_display_list(&page_ok.display_list, 1.0)
            .unwrap();
        let dark = rendered
            .data
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[0] < 128 && px[1] < 128 && px[2] < 128)
            .count();
        assert!(dark > 20, "expected rendered glyph ink, got {dark} pixels");
    }
}

// ---------------------------------------------------------------------------
// 2. Complete ZapfDingbats glyph-name-to-Unicode mapping
// ---------------------------------------------------------------------------

#[test]
fn zapf_dingbats_extracts_exact_unicode_for_issue_256_repro_and_respects_tounicode() {
    // Exact repro from issue #256:
    // <333435> -> ✓✔✕, <616263> -> ❁❂❃, <ACADAEAF> -> ①②③④
    let pdf = assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 100] \
          /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>"
            .to_vec(),
        stream(
            "",
            b"BT /F1 24 Tf 10 55 Td <333435> Tj 80 0 Td <616263> Tj 80 0 Td <ACADAEAF> Tj ET",
        ),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /ZapfDingbats >>".to_vec(),
    ]);
    let doc = PdfDocument::open(pdf)
        .unwrap()
        .with_font_provider(Arc::new(FontProvider::memory_only()));
    let extracted = extract_page_text(&doc, 0);
    assert!(
        extracted.contains("\u{2713}\u{2714}\u{2715}"),
        "expected ✓✔✕ in {extracted:?}"
    );
    assert!(
        extracted.contains("\u{2741}\u{2742}\u{2743}"),
        "expected ❁❂❃ in {extracted:?}"
    );
    assert!(
        extracted.contains("\u{2460}\u{2461}\u{2462}\u{2463}"),
        "expected ①②③④ in {extracted:?}"
    );

    // Explicit `/ToUnicode` must keep highest priority over ZDGL.
    let to_unicode = b"\
/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
1 begincodespacerange <00> <FF> endcodespacerange
1 beginbfchar <33> <0058> endbfchar
endcmap
CMapName currentdict /CMap defineresource pop
end end";
    let pdf_override = assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] \
          /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>"
            .to_vec(),
        stream("", b"BT /F1 24 Tf 10 55 Td <3334> Tj ET"),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /ZapfDingbats /ToUnicode 6 0 R >>".to_vec(),
        stream("", to_unicode),
    ]);
    let doc_override = PdfDocument::open(pdf_override)
        .unwrap()
        .with_font_provider(Arc::new(FontProvider::memory_only()));
    assert_eq!(extract_page_text(&doc_override, 0).trim(), "X\u{2714}");

    // Non-ZapfDingbats font with a custom `/a19` glyph name in `/Differences`
    // must NOT collide with ZDGL (`✓`).
    let pdf_non_zd = assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 100] \
          /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>"
            .to_vec(),
        stream("", b"BT /F1 24 Tf 10 55 Td <33> Tj ET"),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica \
          /Encoding << /Type /Encoding /BaseEncoding /WinAnsiEncoding /Differences [51 /a19] >> >>"
            .to_vec(),
    ]);
    let doc_non_zd = PdfDocument::open(pdf_non_zd)
        .unwrap()
        .with_font_provider(Arc::new(FontProvider::memory_only()));
    let text_non_zd = extract_page_text(&doc_non_zd, 0);
    assert!(
        !text_non_zd.contains('\u{2713}'),
        "non-ZapfDingbats /a19 must not map to ✓: {text_non_zd:?}"
    );
}

#[test]
fn zadb_alias_without_encoding_extracts_zapf_dingbats_unicode() {
    // Acrobat's short standard name `/BaseFont /ZaDb` without explicit `/Encoding`
    // must receive `ZAPF_DINGBATS_ENCODING` and ZDGL Unicode extraction.
    let pdf = assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 100] \
          /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>"
            .to_vec(),
        stream(
            "",
            b"BT /F1 24 Tf 10 55 Td <333435> Tj 80 0 Td <616263> Tj 80 0 Td <ACADAEAF> Tj ET",
        ),
        b"<< /Type /Font /Subtype /Type1 /BaseFont /ZaDb >>".to_vec(),
    ]);
    let doc = PdfDocument::open(pdf)
        .unwrap()
        .with_font_provider(Arc::new(FontProvider::memory_only()));
    let extracted = extract_page_text(&doc, 0);
    assert!(
        extracted.contains("\u{2713}\u{2714}\u{2715}"),
        "expected ✓✔✕ for /ZaDb in {extracted:?}"
    );
    assert!(
        extracted.contains("\u{2741}\u{2742}\u{2743}"),
        "expected ❁❂❃ for /ZaDb in {extracted:?}"
    );
    assert!(
        extracted.contains("\u{2460}\u{2461}\u{2462}\u{2463}"),
        "expected ①②③④ for /ZaDb in {extracted:?}"
    );
}

// ---------------------------------------------------------------------------
// 3. `/Pages` tree recovery diagnostics (facade re-export)
// ---------------------------------------------------------------------------

#[test]
fn facade_exposes_page_tree_diagnostics_for_missing_kid() {
    let pdf = assemble(&[
        b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
        b"<< /Type /Pages /Count 3 /Kids [3 0 R 9 0 R 6 0 R] >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>".to_vec(),
        b"<< >>".to_vec(),
        b"<< >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >>".to_vec(),
    ]);
    let doc = PdfDocument::open(pdf).unwrap();
    assert_eq!(doc.page_count(), 2);
    let diag = doc.page_tree_diagnostics();
    assert_eq!(diag.declared_count, Some(3));
    assert_eq!(diag.recovered_count, 2);
    assert_eq!(diag.skipped_page_nodes, 1);
    assert!(!diag.used_fallback_scan);
    assert!(diag.has_issues());
}

// ---------------------------------------------------------------------------
// 4. Bounded outline traversal (`outline_with_limits`, facade re-export)
// ---------------------------------------------------------------------------

#[test]
fn facade_outline_with_limits_returns_later_sibling_despite_bloated_first_subtree() {
    let mut objs: Vec<Vec<u8>> = vec![
        b"<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R >>".to_vec(),
        b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>".to_vec(),
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>".to_vec(),
        b"<< /Type /Outlines /First 6 0 R /Last 7 0 R /Count 2 >>".to_vec(),
        b"<< /Title (Heavy) /Parent 5 0 R /Next 7 0 R /First 8 0 R /Count 250 >>".to_vec(),
        b"<< /Title (Sibling 2) /Parent 5 0 R /Prev 6 0 R /Dest [4 0 R /Fit] >>".to_vec(),
    ];
    for i in 0..250usize {
        let obj_num = 8 + i;
        let next = if i + 1 < 250 {
            format!(" /Next {} 0 R", obj_num + 1)
        } else {
            String::new()
        };
        objs.push(format!("<< /Title (Junk {i}) /Parent 6 0 R{next} >>").into_bytes());
    }
    let doc = PdfDocument::open(assemble(&objs)).unwrap();

    let items = doc
        .outline_with_limits(OutlineLimits {
            max_depth: 5,
            max_items: 50,
            max_siblings: 10,
        })
        .unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].title, "Heavy");
    assert_eq!(items[0].children.len(), 10);
    assert_eq!(items[1].title, "Sibling 2");
    assert_eq!(items[1].dest.as_ref().unwrap().page, Some(1));
}
