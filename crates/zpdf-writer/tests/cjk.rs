//! CJK-capable authoring round-trip: embed a font as a Type0/Identity-H
//! composite font, write text, and read it back through the document/font
//! pipeline.
//!
//! `var.ttf` (the committed Latin variable-font fixture) is tiny and lacks
//! most glyphs, so it is used only for the always-on structural and
//! classification assertions. The load-bearing round-trip uses a real embedded
//! CJK font program pulled from the committed local corpus (`tests/test1/1.pdf`)
//! — skipped if the corpus is absent.

use zpdf_core::PdfObject;
use zpdf_document::PdfDocument;
use zpdf_writer::{classify_font_program, DocumentBuilder, FontProgram, PredefinedOrdering};

const VAR_TTF: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../crates/zpdf-font/tests/fixtures/var.ttf"
);
const CJK_CORPUS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/test1/1.pdf");

/// Extract text from page 0 by running the content interpreter with a text
/// sink (the same path the `zpdf text` CLI uses), then collapsing the spans.
fn page0_text(pdf: &[u8]) -> String {
    let doc = PdfDocument::open(pdf.to_vec()).expect("open PDF");
    let page = doc.page(0).expect("page 0");
    let mut font_cache = doc.load_page_fonts(&page);
    let content = doc.page_content_bytes(&page).expect("content bytes");
    let mut spans: Vec<zpdf_content::text::TextSpan> = Vec::new();
    {
        let interp = zpdf_content::interpreter::ContentInterpreter::new(page.effective_box())
            .with_fonts(&mut font_cache)
            .with_document(doc.file(), &page.resources)
            .with_text_sink(&mut spans);
        let _ = interp.interpret(&content);
    }
    zpdf_content::text::spans_to_text(spans, 2.0)
}

#[test]
fn classify_var_ttf_as_truetype() {
    let font_bytes = std::fs::read(VAR_TTF).expect("read var.ttf");
    // var.ttf is a TrueType-flavored sfnt (has a glyf table, no CFF table).
    assert_eq!(
        classify_font_program(&font_bytes),
        Some(FontProgram::TrueType),
    );
}

#[test]
fn composite_font_emits_type0_structure() {
    // var.ttf lacks most glyphs (the single char below resolves to .notdef),
    // but the *emission* path is what matters here: a Type0/Identity-H font
    // with a CIDFontType2 descendant, /W, /ToUnicode, and an embedded
    // FontFile2 must be produced and parse back cleanly.
    let font_bytes = std::fs::read(VAR_TTF).expect("read var.ttf");
    let mut builder = DocumentBuilder::new();
    let page = builder.add_page(400.0, 200.0);
    let font = builder
        .embed_composite_font(font_bytes)
        .expect("embed composite");
    builder
        .add_text_embedded(page, "A", 40.0, 120.0, font, 24.0, (0.0, 0.0, 0.0))
        .expect("add text");
    let pdf = builder.build().expect("build");

    let body = String::from_utf8_lossy(&pdf);
    assert!(body.contains("/Subtype /Type0"), "missing Type0: {body}");
    assert!(body.contains("/Identity-H"), "missing Identity-H: {body}");
    assert!(
        body.contains("/CIDFontType2"),
        "missing CIDFontType2: {body}"
    );
    assert!(
        body.contains("/CIDToGIDMap /Identity"),
        "missing CIDToGIDMap"
    );
    assert!(body.contains("/ToUnicode"), "missing ToUnicode");
    assert!(body.contains("/FontFile2"), "missing FontFile2");
    // The produced PDF parses back through the document pipeline.
    let doc = PdfDocument::open(pdf.to_vec()).expect("re-open built PDF");
    assert_eq!(doc.page_count(), 1);
}

/// The load-bearing CJK round-trip: pull a real embedded Type0 font program
/// from the committed corpus, re-embed it as a composite font, write a CJK
/// glyph the font's cmap supports, and confirm it survives the round-trip
/// (2-byte GID codes + /ToUnicode + subsetting). Skipped when the corpus is
/// absent or has no extractable Type0 font.
#[test]
fn cjk_corpus_font_round_trips() {
    let Ok(corpus) = std::fs::read(CJK_CORPUS) else {
        eprintln!("(skipping CJK corpus test: {CJK_CORPUS} not present)");
        return;
    };
    let doc = PdfDocument::open(corpus).expect("open corpus");
    let Some((font_bytes, program)) = first_embedded_type0_program(&doc) else {
        eprintln!("(skipping CJK corpus test: no embedded Type0 font found)");
        return;
    };

    // Pick a CJK character the font's cmap actually maps, so the 2-byte code
    // is a real GID (not .notdef) and the ToUnicode round-trips.
    let face = match ttf_parser::Face::parse(&font_bytes, 0) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("(skipping CJK corpus test: cannot parse extracted font: {e})");
            return;
        }
    };
    let Some(cjk_char) = (0x4E00u32..=0x9FFF)
        .find_map(|cp| char::from_u32(cp).filter(|ch| face.glyph_index(*ch).is_some()))
    else {
        eprintln!("(skipping CJK corpus test: font has no CJK BMP glyph");
        return;
    };

    let mut builder = DocumentBuilder::new();
    let page = builder.add_page(400.0, 200.0);
    let font = builder
        .embed_composite_font(font_bytes)
        .expect("embed composite");
    let s: String = (0..3).map(|_| cjk_char).collect();
    builder
        .add_text_embedded(page, &s, 40.0, 120.0, font, 24.0, (0.0, 0.0, 0.0))
        .expect("add text");
    let pdf = builder.build().expect("build");

    let body = String::from_utf8_lossy(&pdf);
    assert!(body.contains("/Subtype /Type0"), "missing Type0");
    assert!(body.contains("/Identity-H"), "missing Identity-H");
    let expected_descendant = match program {
        FontProgram::TrueType => "/CIDFontType2",
        FontProgram::OpenTypeCff => "/CIDFontType0",
    };
    assert!(
        body.contains(expected_descendant),
        "missing {expected_descendant}"
    );

    let text = page0_text(&pdf);
    assert!(
        text.contains(&s),
        "expected {s:?} in extracted CJK text, got: {text:?}"
    );
}

/// Walk the corpus object graph for the first `/Subtype /Type0` font and
/// return its embedded program bytes (FontFile2 or FontFile3) plus the
/// detected program flavor.
fn first_embedded_type0_program(doc: &PdfDocument) -> Option<(Vec<u8>, FontProgram)> {
    let file = doc.file();
    for id in file.all_object_ids() {
        let Ok(obj) = file.resolve(id) else { continue };
        let Ok(dict) = obj.as_dict() else { continue };
        if dict.get_name("Subtype").ok() != Some("Type0") {
            continue;
        }
        let desc = dict.get("DescendantFonts").and_then(|o| deref(file, o))?;
        let PdfObject::Array(a) = desc else { continue };
        let first = deref(file, a.first()?)?;
        let PdfObject::Dict(cid) = first else {
            continue;
        };
        let fd = cid.get("FontDescriptor").and_then(|o| deref(file, o))?;
        let PdfObject::Dict(fd) = fd else { continue };
        // FontFile2 (TrueType) or FontFile3 (OpenType/CFF).
        if let Ok(ref_id) = fd.get_ref("FontFile2") {
            if let Ok(data) = file.resolve_stream_data(ref_id) {
                return Some((data, FontProgram::TrueType));
            }
        }
        if let Ok(ref_id) = fd.get_ref("FontFile3") {
            if let Ok(data) = file.resolve_stream_data(ref_id) {
                // The /Subtype on the FontFile3 stream decides CFF vs OpenType,
                // but for re-embedding both go through the OTF/CFF path here.
                return Some((data, FontProgram::OpenTypeCff));
            }
        }
    }
    None
}

fn deref(file: &zpdf_parser::PdfFile, obj: &PdfObject) -> Option<PdfObject> {
    match obj {
        PdfObject::Ref(r) => file.resolve(*r).ok(),
        other => Some(other.clone()),
    }
}

// ---- Identity-V (vertical writing mode) ----------------------------------

/// `embed_composite_font_vertical` produces a Type0 font whose `/Encoding`
/// is `Identity-V` and whose descendant CIDFont carries `/DW2` vertical
/// metrics. WMode chooses the vertical advance axis while the text matrix
/// keeps glyphs upright (`1 0 0 1 x y`). Uses var.ttf for structural assertions (the glyph
/// itself is .notdef, but the emission path is what we check here).
#[test]
fn vertical_identity_v_emits_dw2_and_upright_matrix() {
    let font_bytes = std::fs::read(VAR_TTF).expect("read var.ttf");
    let mut builder = DocumentBuilder::new();
    let page = builder.add_page(400.0, 200.0);
    let font = builder
        .embed_composite_font_vertical(font_bytes)
        .expect("embed vertical composite");
    builder
        .add_text_embedded(page, "A", 40.0, 120.0, font, 24.0, (0.0, 0.0, 0.0))
        .expect("add text");
    let pdf = builder.build().expect("build");

    let body = String::from_utf8_lossy(&pdf);
    assert!(
        body.contains("/Identity-V"),
        "missing Identity-V encoding: {body}"
    );
    assert!(
        body.contains("/DW2"),
        "missing /DW2 vertical metrics: {body}"
    );
    // WMode selects vertical advances without rotating glyph shapes.
    assert!(
        body.contains("1 0 0 1 40 120 Tm"),
        "vertical writing must keep the glyph matrix upright: {body}"
    );
    // Still a Type0 with Identity CID→GID mapping.
    assert!(body.contains("/Subtype /Type0"));
    assert!(body.contains("/CIDToGIDMap /Identity"));

    // Parses back cleanly.
    let doc = PdfDocument::open(pdf.to_vec()).expect("re-open built PDF");
    assert_eq!(doc.page_count(), 1);
}

/// Vertical mode on a real CJK corpus font round-trips: the /DW2 advance
/// is read back, and the emitted text survives extraction. Skipped when the
/// corpus or a mappable CJK glyph is unavailable.
#[test]
fn vertical_cjk_corpus_round_trips() {
    let Ok(corpus) = std::fs::read(CJK_CORPUS) else {
        eprintln!("(skipping vertical CJK test: corpus absent)");
        return;
    };
    let doc = PdfDocument::open(corpus).expect("open corpus");
    let Some((font_bytes, _program)) = first_embedded_type0_program(&doc) else {
        eprintln!("(skipping vertical CJK test: no embedded Type0 font)");
        return;
    };
    let face = match ttf_parser::Face::parse(&font_bytes, 0) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("(skipping vertical CJK test: {e})");
            return;
        }
    };
    let Some(cjk_char) = (0x4E00u32..=0x9FFF)
        .find_map(|cp| char::from_u32(cp).filter(|ch| face.glyph_index(*ch).is_some()))
    else {
        eprintln!("(skipping vertical CJK test: no CJK BMP glyph");
        return;
    };

    let mut builder = DocumentBuilder::new();
    let page = builder.add_page(400.0, 400.0);
    let font = builder
        .embed_composite_font_vertical(font_bytes)
        .expect("embed vertical");
    let s: String = (0..3).map(|_| cjk_char).collect();
    builder
        .add_text_embedded(page, &s, 60.0, 360.0, font, 24.0, (0.0, 0.0, 0.0))
        .expect("add text");
    let pdf = builder.build().expect("build");

    let body = String::from_utf8_lossy(&pdf);
    assert!(body.contains("/Identity-V"), "missing Identity-V");
    assert!(body.contains("/DW2"), "missing /DW2");

    let text = page0_text(&pdf);
    assert!(
        text.contains(&s),
        "vertical CJK text did not round-trip: {text:?}"
    );
}

// ---- Predefined 2-byte CMaps (UniGB-UCS2 etc.) -----------------------------

/// A predefined-CMap composite font emits the named CMap as `/Encoding`, an
/// explicit `/CIDToGIDMap` stream (not /Identity), and the collection's
/// `/CIDSystemInfo` ordering. Uses var.ttf for structure; the content stream
/// 2-byte codes are Unicode scalars.
#[test]
fn predefined_cmap_emits_named_encoding_and_explicit_map() {
    let font_bytes = std::fs::read(VAR_TTF).expect("read var.ttf");
    let mut builder = DocumentBuilder::new();
    let page = builder.add_page(400.0, 200.0);
    let font = builder
        .embed_composite_font_predefined(font_bytes, PredefinedOrdering::Gb, false)
        .expect("embed predefined");
    // 'A' = U+0041 → 2-byte code <0041>.
    builder
        .add_text_embedded(page, "A", 40.0, 120.0, font, 24.0, (0.0, 0.0, 0.0))
        .expect("add text");
    let pdf = builder.build().expect("build");

    let body = String::from_utf8_lossy(&pdf);
    assert!(
        body.contains("/UniGB-UCS2-H"),
        "missing UniGB-UCS2-H encoding: {body}"
    );
    assert!(
        body.contains("/Ordering (GB1)"),
        "missing GB1 CIDSystemInfo ordering: {body}"
    );
    // Predefined CMaps need an explicit /CIDToGIDMap, NOT /Identity.
    assert!(
        !body.contains("/CIDToGIDMap /Identity"),
        "predefined CMap must not use /Identity CIDToGIDMap: {body}"
    );
    // The content stream emits the Unicode code <0041> for 'A'.
    assert!(
        body.contains("<0041> Tj"),
        "expected 2-byte Unicode code <0041> for 'A': {body}"
    );

    let doc = PdfDocument::open(pdf.to_vec()).expect("re-open built PDF");
    assert_eq!(doc.page_count(), 1);
}

/// A vertical predefined CMap (`-V` variant) emits the `-V` encoding name.
#[test]
fn predefined_cmap_vertical_uses_v_variant() {
    let font_bytes = std::fs::read(VAR_TTF).expect("read var.ttf");
    let mut builder = DocumentBuilder::new();
    let page = builder.add_page(400.0, 200.0);
    let font = builder
        .embed_composite_font_predefined(font_bytes, PredefinedOrdering::Jis, true)
        .expect("embed vertical predefined");
    builder
        .add_text_embedded(page, "A", 40.0, 120.0, font, 24.0, (0.0, 0.0, 0.0))
        .expect("add text");
    let pdf = builder.build().expect("build");

    let body = String::from_utf8_lossy(&pdf);
    assert!(
        body.contains("/UniJIS-UCS2-V"),
        "missing UniJIS-UCS2-V encoding: {body}"
    );
    assert!(body.contains("/Ordering (Japan1)"));
    assert!(body.contains("/DW2"), "vertical predefined needs /DW2");
    assert!(
        body.contains("1 0 0 1 40 120 Tm"),
        "vertical writing must keep the glyph matrix upright: {body}"
    );
}

/// Predefined-CMap round-trip on a real CJK font: the 2-byte Unicode codes
/// resolve to the right GIDs via the explicit /CIDToGIDMap, and text
/// extracts back. Skipped when the corpus is unavailable.
#[test]
fn predefined_cmap_corpus_round_trips() {
    let Ok(corpus) = std::fs::read(CJK_CORPUS) else {
        eprintln!("(skipping predefined CJK test: corpus absent)");
        return;
    };
    let doc = PdfDocument::open(corpus).expect("open corpus");
    let Some((font_bytes, _program)) = first_embedded_type0_program(&doc) else {
        eprintln!("(skipping predefined CJK test: no embedded Type0 font)");
        return;
    };
    let face = match ttf_parser::Face::parse(&font_bytes, 0) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("(skipping predefined CJK test: {e})");
            return;
        }
    };
    let Some(cjk_char) = (0x4E00u32..=0x9FFF)
        .find_map(|cp| char::from_u32(cp).filter(|ch| face.glyph_index(*ch).is_some()))
    else {
        eprintln!("(skipping predefined CJK test: no CJK BMP glyph");
        return;
    };

    let mut builder = DocumentBuilder::new();
    let page = builder.add_page(400.0, 200.0);
    let font = builder
        .embed_composite_font_predefined(font_bytes, PredefinedOrdering::Gb, false)
        .expect("embed predefined");
    let s: String = (0..3).map(|_| cjk_char).collect();
    builder
        .add_text_embedded(page, &s, 40.0, 120.0, font, 24.0, (0.0, 0.0, 0.0))
        .expect("add text");
    let pdf = builder.build().expect("build");

    // The explicit /CIDToGIDMap must map the Unicode CIDs back to the right
    // GIDs, so the read side resolves glyphs and ToUnicode extracts text.
    let text = page0_text(&pdf);
    assert!(
        text.contains(&s),
        "predefined-CMap CJK text did not round-trip: {text:?}"
    );
}

const COVERAGE_CID_OTF: &[u8] = include_bytes!("../../zpdf-font/tests/fixtures/coverage-cid.otf");

/// Build a conforming multi-glyph OpenType CFF2 variable font (`OTTO` with
/// `CFF2`, `fvar`, `cmap`, `head`, `hhea`, `hmtx`, `maxp`, `name`, `post`)
/// containing `.notdef` plus 10 distinct rectangle glyphs mapped to `'A'..='J'`.
fn synthetic_cff2_variable_otf(extra_cff: Option<&[u8]>) -> Vec<u8> {
    fn encode_cff2_index(items: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&(items.len() as u32).to_be_bytes());
        if items.is_empty() {
            return out;
        }
        out.push(2);
        let mut offset = 1u16;
        out.extend_from_slice(&offset.to_be_bytes());
        for item in items {
            offset = offset.checked_add(item.len() as u16).unwrap();
            out.extend_from_slice(&offset.to_be_bytes());
        }
        for item in items {
            out.extend_from_slice(item);
        }
        out
    }
    fn encode_cs_int(out: &mut Vec<u8>, v: i32) {
        if (-107..=107).contains(&v) {
            out.push((v + 139) as u8);
        } else if (108..=1131).contains(&v) {
            let d = v - 108;
            out.push((247 + d / 256) as u8);
            out.push((d % 256) as u8);
        } else if (-1131..=-108).contains(&v) {
            let d = -v - 108;
            out.push((251 + d / 256) as u8);
            out.push((d % 256) as u8);
        } else {
            panic!("unexpected test charstring int {v}");
        }
    }
    fn push_i32(out: &mut Vec<u8>, v: i32) {
        out.push(29);
        out.extend_from_slice(&v.to_be_bytes());
    }

    // 11 glyphs: gid 0 = .notdef, gids 1..=10 = 'A'..='J' with distinct widths
    // and variable `blend` deltas on the right edge.
    let mut glyph_cs: Vec<Vec<u8>> = vec![Vec::new()];
    for i in 1..=10i32 {
        let mut cs = Vec::new();
        let w = 200 + i * 30;
        let h = 500 + i * 20;
        encode_cs_int(&mut cs, 100);
        encode_cs_int(&mut cs, 100);
        cs.push(21); // rmoveto
        encode_cs_int(&mut cs, w);
        encode_cs_int(&mut cs, 100);
        encode_cs_int(&mut cs, 1);
        cs.push(16); // blend
        encode_cs_int(&mut cs, 0);
        cs.push(5); // rlineto
        encode_cs_int(&mut cs, 0);
        encode_cs_int(&mut cs, h);
        cs.push(5); // rlineto
        encode_cs_int(&mut cs, -w);
        encode_cs_int(&mut cs, -100);
        encode_cs_int(&mut cs, 1);
        cs.push(16); // blend
        encode_cs_int(&mut cs, 0);
        cs.push(5); // rlineto
        glyph_cs.push(cs);
    }
    let cs_refs: Vec<&[u8]> = glyph_cs.iter().map(Vec::as_slice).collect();
    let char_strings = encode_cff2_index(&cs_refs);
    let global_subrs = encode_cff2_index(&[]);

    // 1-axis VariationStore (`wght` 400..900).
    let mut vstore = Vec::new();
    vstore.extend_from_slice(&30u16.to_be_bytes());
    vstore.extend_from_slice(&1u16.to_be_bytes());
    vstore.extend_from_slice(&12u32.to_be_bytes());
    vstore.extend_from_slice(&1u16.to_be_bytes());
    vstore.extend_from_slice(&22u32.to_be_bytes());
    vstore.extend_from_slice(&1u16.to_be_bytes());
    vstore.extend_from_slice(&1u16.to_be_bytes());
    vstore.extend_from_slice(&0i16.to_be_bytes());
    vstore.extend_from_slice(&0x4000i16.to_be_bytes());
    vstore.extend_from_slice(&0x4000i16.to_be_bytes());
    vstore.extend_from_slice(&0u16.to_be_bytes());
    vstore.extend_from_slice(&0u16.to_be_bytes());
    vstore.extend_from_slice(&1u16.to_be_bytes());
    vstore.extend_from_slice(&0u16.to_be_bytes());

    let mut fd = Vec::new();
    push_i32(&mut fd, 0);
    push_i32(&mut fd, 0);
    fd.push(18); // Private
    let fd_array = encode_cff2_index(&[&fd]);

    let build_top = |cs_off: usize, fd_arr_off: usize, vstore_off: usize| -> Vec<u8> {
        let mut d = Vec::new();
        push_i32(&mut d, cs_off as i32);
        d.push(17); // CharStrings
        push_i32(&mut d, fd_arr_off as i32);
        d.extend_from_slice(&[12, 36]); // FDArray
        push_i32(&mut d, vstore_off as i32);
        d.push(24); // vstore
        d
    };
    let top_len = build_top(0, 0, 0).len();
    let cs_off = 5 + top_len + global_subrs.len();
    let fd_arr_off = cs_off + char_strings.len();
    let vstore_off = fd_arr_off + fd_array.len();
    let top = build_top(cs_off, fd_arr_off, vstore_off);

    let mut cff2 = vec![2u8, 0, 5];
    cff2.extend_from_slice(&(top.len() as u16).to_be_bytes());
    cff2.extend_from_slice(&top);
    cff2.extend_from_slice(&global_subrs);
    cff2.extend_from_slice(&char_strings);
    cff2.extend_from_slice(&fd_array);
    cff2.extend_from_slice(&vstore);

    // Format 4 cmap mapping 'A'..='J' (0x41..=0x4A) -> gids 1..=10.
    let mut cmap_sub = Vec::new();
    cmap_sub.extend_from_slice(&4u16.to_be_bytes()); // format 4
    cmap_sub.extend_from_slice(&32u16.to_be_bytes()); // length
    cmap_sub.extend_from_slice(&0u16.to_be_bytes()); // language
    cmap_sub.extend_from_slice(&4u16.to_be_bytes()); // segCountX2 = 2 * 2
    cmap_sub.extend_from_slice(&4u16.to_be_bytes()); // searchRange
    cmap_sub.extend_from_slice(&1u16.to_be_bytes()); // entrySelector
    cmap_sub.extend_from_slice(&0u16.to_be_bytes()); // rangeShift
    cmap_sub.extend_from_slice(&0x004Au16.to_be_bytes()); // endCode[0] = 'J'
    cmap_sub.extend_from_slice(&0xFFFFu16.to_be_bytes()); // endCode[1]
    cmap_sub.extend_from_slice(&0u16.to_be_bytes()); // reservedPad
    cmap_sub.extend_from_slice(&0x0041u16.to_be_bytes()); // startCode[0] = 'A'
    cmap_sub.extend_from_slice(&0xFFFFu16.to_be_bytes()); // startCode[1]
    cmap_sub.extend_from_slice(&(-0x40i16).to_be_bytes()); // idDelta[0]: 0x41 - 0x40 = 1
    cmap_sub.extend_from_slice(&1i16.to_be_bytes()); // idDelta[1]
    cmap_sub.extend_from_slice(&0u16.to_be_bytes()); // idRangeOffset[0]
    cmap_sub.extend_from_slice(&0u16.to_be_bytes()); // idRangeOffset[1]
    let mut cmap = Vec::new();
    cmap.extend_from_slice(&0u16.to_be_bytes());
    cmap.extend_from_slice(&1u16.to_be_bytes());
    cmap.extend_from_slice(&3u16.to_be_bytes()); // Windows
    cmap.extend_from_slice(&1u16.to_be_bytes()); // Unicode BMP
    cmap.extend_from_slice(&12u32.to_be_bytes());
    cmap.extend_from_slice(&cmap_sub);

    let mut fvar = Vec::new();
    fvar.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    fvar.extend_from_slice(&16u16.to_be_bytes());
    fvar.extend_from_slice(&2u16.to_be_bytes());
    fvar.extend_from_slice(&1u16.to_be_bytes());
    fvar.extend_from_slice(&20u16.to_be_bytes());
    fvar.extend_from_slice(&0u16.to_be_bytes());
    fvar.extend_from_slice(&8u16.to_be_bytes());
    fvar.extend_from_slice(b"wght");
    fvar.extend_from_slice(&(400i32 << 16).to_be_bytes());
    fvar.extend_from_slice(&(400i32 << 16).to_be_bytes());
    fvar.extend_from_slice(&(900i32 << 16).to_be_bytes());
    fvar.extend_from_slice(&0u16.to_be_bytes());
    fvar.extend_from_slice(&256u16.to_be_bytes());

    let mut head = vec![0u8; 54];
    head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes());
    head[18..20].copy_from_slice(&1000u16.to_be_bytes());
    head[40..42].copy_from_slice(&1000i16.to_be_bytes());
    head[42..44].copy_from_slice(&1000i16.to_be_bytes());

    let num_glyphs = 11u16;
    let mut hhea = vec![0u8; 36];
    hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    hhea[4..6].copy_from_slice(&800i16.to_be_bytes());
    hhea[6..8].copy_from_slice(&(-200i16).to_be_bytes());
    hhea[34..36].copy_from_slice(&num_glyphs.to_be_bytes());

    let mut hmtx = Vec::new();
    for g in 0..num_glyphs {
        let adv = 500 + g * 20;
        hmtx.extend_from_slice(&adv.to_be_bytes());
        hmtx.extend_from_slice(&100i16.to_be_bytes());
    }

    let mut maxp = Vec::new();
    maxp.extend_from_slice(&0x0000_5000u32.to_be_bytes());
    maxp.extend_from_slice(&num_glyphs.to_be_bytes());

    // Minimal `name` table with PostScript name (nameID 6) = "SynthCFF2Var".
    let ps_utf16: Vec<u8> = "SynthCFF2Var"
        .encode_utf16()
        .flat_map(u16::to_be_bytes)
        .collect();
    let mut name = Vec::new();
    name.extend_from_slice(&0u16.to_be_bytes()); // format 0
    name.extend_from_slice(&1u16.to_be_bytes()); // count = 1
    name.extend_from_slice(&18u16.to_be_bytes()); // stringOffset = 6 + 12
    name.extend_from_slice(&3u16.to_be_bytes()); // platformID = Windows
    name.extend_from_slice(&1u16.to_be_bytes()); // encodingID = Unicode BMP
    name.extend_from_slice(&0x0409u16.to_be_bytes()); // en-US
    name.extend_from_slice(&6u16.to_be_bytes()); // nameID = PostScript name
    name.extend_from_slice(&(ps_utf16.len() as u16).to_be_bytes());
    name.extend_from_slice(&0u16.to_be_bytes()); // offset
    name.extend_from_slice(&ps_utf16);

    let mut post = vec![0u8; 32];
    post[0..4].copy_from_slice(&0x0003_0000u32.to_be_bytes());

    let mut tables: Vec<(&[u8; 4], &[u8])> = vec![
        (b"CFF2", &cff2),
        (b"cmap", &cmap),
        (b"fvar", &fvar),
        (b"head", &head),
        (b"hhea", &hhea),
        (b"hmtx", &hmtx),
        (b"maxp", &maxp),
        (b"name", &name),
        (b"post", &post),
    ];
    if let Some(cff) = extra_cff {
        tables.insert(0, (b"CFF ", cff));
    }
    let n = tables.len() as u16;
    let mut sfnt = Vec::new();
    sfnt.extend_from_slice(b"OTTO");
    sfnt.extend_from_slice(&n.to_be_bytes());
    sfnt.extend_from_slice(&128u16.to_be_bytes());
    sfnt.extend_from_slice(&3u16.to_be_bytes());
    sfnt.extend_from_slice(&(n * 16 - 128).to_be_bytes());
    let mut offset = 12 + tables.len() * 16;
    for &(tag, data) in &tables {
        sfnt.extend_from_slice(tag);
        sfnt.extend_from_slice(&0u32.to_be_bytes());
        sfnt.extend_from_slice(&(offset as u32).to_be_bytes());
        sfnt.extend_from_slice(&(data.len() as u32).to_be_bytes());
        offset += (data.len() + 3) & !3;
    }
    for (_, data) in tables {
        sfnt.extend_from_slice(data);
        while sfnt.len() % 4 != 0 {
            sfnt.push(0);
        }
    }
    sfnt
}

#[test]
fn cff1_otf_is_truly_subset_remapped_and_round_trips_deterministically() {
    let orig_face = ttf_parser::Face::parse(COVERAGE_CID_OTF, 0).expect("parse coverage-cid.otf");
    let orig_glyphs = orig_face.number_of_glyphs();
    assert!(
        orig_glyphs >= 3,
        "fixture must have multiple glyphs to verify subsetting: {orig_glyphs}"
    );
    // Pick a single character covered by `coverage-cid.otf`.
    let ch = (0x20u32..=0x9FFF)
        .filter_map(char::from_u32)
        .find(|&c| orig_face.glyph_index(c).is_some_and(|g| g.0 > 0))
        .expect("at least one mapped character in coverage-cid.otf");
    let text = ch.to_string();

    let build_once = || {
        let mut builder = DocumentBuilder::new();
        let page = builder.add_page(200.0, 120.0);
        let font = builder
            .embed_composite_font(COVERAGE_CID_OTF.to_vec())
            .expect("embed CFF1 OTF");
        builder
            .add_text_embedded(page, &text, 20.0, 60.0, font, 24.0, (0.0, 0.0, 0.0))
            .expect("add text");
        builder.build().expect("build PDF")
    };

    let pdf1 = build_once();
    let pdf2 = build_once();
    assert_eq!(pdf1, pdf2, "CFF1 subset PDF output must be deterministic");

    let doc = PdfDocument::open(pdf1.clone()).expect("open subset PDF");
    let (embedded_bytes, program) =
        first_embedded_type0_program(&doc).expect("embedded Type0 program");
    assert_eq!(program, FontProgram::OpenTypeCff);
    let sub_face = ttf_parser::Face::parse(&embedded_bytes, 0).expect("parse subset CFF1");
    assert_eq!(
        sub_face.number_of_glyphs(),
        2,
        "subset CFF1 must densely remap .notdef + 1 used glyph (got {} from {})",
        sub_face.number_of_glyphs(),
        orig_glyphs
    );
    assert!(
        embedded_bytes.len() < COVERAGE_CID_OTF.len(),
        "subset CFF1 ({} B) must be smaller than original ({} B)",
        embedded_bytes.len(),
        COVERAGE_CID_OTF.len()
    );

    // Round-trip text extraction and glyph outline rendering.
    assert!(
        page0_text(&pdf1).contains(&text),
        "extracted text must round-trip: {:?}",
        page0_text(&pdf1)
    );
    let page = doc.page(0).expect("page 0");
    let fonts = doc.load_page_fonts(&page);
    let (_, loaded) = fonts.get_by_name("F1").expect("F1 loaded");
    let outline = loaded
        .glyph_outline(1)
        .expect("remapped GID 1 must have a valid CFF1 outline");
    assert!(
        !outline.commands.is_empty(),
        "remapped CFF1 outline must paint"
    );
}

#[test]
fn missing_hmtx_keeps_the_sparse_cff_program_and_codes_together() {
    // Remove hmtx from the directory while keeping the other records sorted.
    let mut otf = COVERAGE_CID_OTF.to_vec();
    let hmtx = otf[12..]
        .as_chunks_mut::<16>()
        .0
        .iter_mut()
        .find(|record| &record[..4] == b"hmtx")
        .unwrap();
    hmtx[..4].copy_from_slice(b"hmty");
    let mut builder = DocumentBuilder::new();
    let page = builder.add_page(200.0, 120.0);
    let font = builder.embed_composite_font(otf).unwrap();
    builder
        .add_text_embedded(page, "A", 20.0, 60.0, font, 24.0, (0.0, 0.0, 0.0))
        .unwrap();
    let pdf = builder.build().unwrap();
    let doc = PdfDocument::open(pdf.clone()).unwrap();
    let (bytes, program) = first_embedded_type0_program(&doc).unwrap();
    let face = ttf_parser::Face::parse(&bytes, 0).expect("embedded font must reopen");
    assert_eq!(program, FontProgram::OpenTypeCff);
    let gid = face.glyph_index('A').unwrap();
    assert_eq!(face.tables().cff.unwrap().glyph_cid(gid), Some(7));
    assert!(face.glyph_bounding_box(gid).is_some());
    assert!(String::from_utf8_lossy(&pdf).contains("<0007> Tj"));
    assert_eq!(page0_text(&pdf), "A");
}

fn dual_cff_otf() -> Vec<u8> {
    let face = ttf_parser::RawFace::parse(COVERAGE_CID_OTF, 0).unwrap();
    let cff = face.table(ttf_parser::Tag::from_bytes(b"CFF ")).unwrap();
    synthetic_cff2_variable_otf(Some(cff))
}

#[test]
fn dual_cff_tables_embed_the_cff1_subset_as_opentype() {
    let mut builder = DocumentBuilder::new();
    let page = builder.add_page(200.0, 120.0);
    let font = builder.embed_composite_font(dual_cff_otf()).unwrap();
    builder
        .add_text_embedded(page, "B", 20.0, 60.0, font, 24.0, (0.0, 0.0, 0.0))
        .unwrap();
    let pdf = builder.build().unwrap();
    let doc = PdfDocument::open(pdf.clone()).unwrap();
    let (bytes, program) = first_embedded_type0_program(&doc).unwrap();
    let subset = ttf_parser::Face::parse(&bytes, 0).unwrap();
    assert!(subset.tables().cff.is_some());
    assert_eq!(subset.number_of_glyphs(), 2);
    assert_eq!(program, FontProgram::OpenTypeCff);
    assert!(String::from_utf8_lossy(&pdf).contains("/CIDFontType0"));
}

#[test]
fn dual_cff_tables_preserve_predefined_cmap_validation() {
    // The CFF1 fixture uses Adobe-Identity, which cannot back a GB1 CMap.
    let mut builder = DocumentBuilder::new();
    let page = builder.add_page(200.0, 120.0);
    let font = builder
        .embed_composite_font_predefined(dual_cff_otf(), PredefinedOrdering::Gb, false)
        .unwrap();
    builder
        .add_text_embedded(page, "B", 20.0, 60.0, font, 24.0, (0.0, 0.0, 0.0))
        .unwrap();
    let err = builder.build().expect_err("incompatible CFF collection");
    assert!(err.to_string().contains("CFF collection does not match"));
}

#[test]
fn failed_cff2_conversion_cannot_back_a_predefined_cmap() {
    // ttf-parser accepts the face, but subsetter needs the full post version.
    let mut otf = synthetic_cff2_variable_otf(None);
    let post = otf[12..]
        .as_chunks_mut::<16>()
        .0
        .iter_mut()
        .find(|record| &record[..4] == b"post")
        .unwrap();
    post[12..16].copy_from_slice(&2u32.to_be_bytes());
    let mut builder = DocumentBuilder::new();
    let page = builder.add_page(200.0, 120.0);
    let font = builder
        .embed_composite_font_predefined(otf, PredefinedOrdering::Gb, false)
        .unwrap();
    builder
        .add_text_embedded(page, "A", 20.0, 60.0, font, 24.0, (0.0, 0.0, 0.0))
        .unwrap();
    let err = builder.build().expect_err("CFF2 requires a CID-to-GID map");
    assert!(err.to_string().contains("CFF2"));
}

#[test]
fn cff2_scalar_and_shaped_text_share_the_remapped_truetype_subset() {
    use zpdf_font::{system::SubstituteHints, FontProvider};
    use zpdf_writer::ShapedTextOptions;

    let provider = FontProvider::memory_only();
    provider
        .register(synthetic_cff2_variable_otf(None), 0)
        .unwrap();
    let mut builder = DocumentBuilder::new();
    let page = builder.add_page(200.0, 120.0);
    let black = (0.0, 0.0, 0.0);
    let advance = builder
        .add_shaped_text_with_fonts(
            page,
            "HH",
            10.0,
            60.0,
            &provider,
            SubstituteHints::default(),
            20.0,
            black,
            ShapedTextOptions::default(),
        )
        .unwrap();
    builder
        .add_text_with_fonts(
            page,
            "B",
            10.0 + advance,
            60.0,
            &provider,
            SubstituteHints::default(),
            20.0,
            black,
        )
        .unwrap();

    let pdf = builder.build().unwrap();
    let doc = PdfDocument::open(pdf.clone()).unwrap();
    let (bytes, program) = first_embedded_type0_program(&doc).unwrap();
    assert_eq!(program, FontProgram::TrueType);
    let face = ttf_parser::Face::parse(&bytes, 0).unwrap();
    assert_eq!(face.number_of_glyphs(), 3);
    // GIDs 2 (B) and 8 (H) become 1 and 2 in the same subset.
    assert_eq!(face.glyph_hor_advance(ttf_parser::GlyphId(1)), Some(540));
    assert_eq!(face.glyph_hor_advance(ttf_parser::GlyphId(2)), Some(660));
    assert_eq!(page0_text(&pdf).trim(), "HHB");
}

#[test]
fn cff2_variable_otf_is_subset_and_round_trips_deterministically() {
    let cff2_otf = synthetic_cff2_variable_otf(None);
    assert_eq!(
        classify_font_program(&cff2_otf),
        Some(FontProgram::OpenTypeCff)
    );
    let orig_face = ttf_parser::Face::parse(&cff2_otf, 0).expect("parse synthetic CFF2");
    assert_eq!(orig_face.number_of_glyphs(), 11);

    let build_once = || {
        let mut builder = DocumentBuilder::new();
        let page = builder.add_page(200.0, 120.0);
        let font = builder
            .embed_composite_font(cff2_otf.clone())
            .expect("embed CFF2 OTF");
        builder
            .add_text_embedded(page, "BH", 20.0, 60.0, font, 24.0, (0.0, 0.0, 0.0))
            .expect("add text");
        builder.build().expect("build PDF")
    };

    let pdf1 = build_once();
    let pdf2 = build_once();
    assert_eq!(pdf1, pdf2, "CFF2 subset PDF output must be deterministic");

    let doc = PdfDocument::open(pdf1.clone()).expect("open CFF2 subset PDF");
    let (embedded_bytes, program) =
        first_embedded_type0_program(&doc).expect("embedded Type0 program");
    // `subsetter` instantiates CFF2 into compact TrueType `glyf`/`loca`.
    assert_eq!(program, FontProgram::TrueType);
    let sub_face = ttf_parser::Face::parse(&embedded_bytes, 0).expect("parse subset CFF2->TTF");
    assert_eq!(
        sub_face.number_of_glyphs(),
        3,
        "subset CFF2 must densely remap .notdef + 'B' + 'H' (3 glyphs, down from 11)"
    );
    assert!(
        embedded_bytes.len() < cff2_otf.len(),
        "subset CFF2 ({} B) must be smaller than original ({} B)",
        embedded_bytes.len(),
        cff2_otf.len()
    );

    // Round-trip text extraction and glyph outlines.
    assert_eq!(page0_text(&pdf1).trim(), "BH");
    let page = doc.page(0).expect("page 0");
    let fonts = doc.load_page_fonts(&page);
    let (_, loaded) = fonts.get_by_name("F1").expect("F1 loaded");
    for gid in [1u16, 2u16] {
        let outline = loaded
            .glyph_outline(gid)
            .unwrap_or_else(|| panic!("remapped CFF2 gid {gid} must have an outline"));
        assert!(
            !outline.commands.is_empty(),
            "remapped CFF2 gid {gid} outline must paint"
        );
    }
}
