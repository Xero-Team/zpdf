//! Integration tests for `DocumentBuilder::add_shaped_text_with_fonts` (#184):
//! - OpenType GSUB ligatures (`fi`) with cluster-level `/ToUnicode` extraction
//!   and subset retention of non-`cmap` GSUB glyph IDs.
//! - OpenType GPOS kerning (`AV`) and vertical `y_offset` positioning.
//! - Unicode BiDi (UAX #9) visual reordering for pure RTL and mixed LTR/RTL
//!   text under `Auto`, `Ltr`, and `Rtl` paragraph directions.
//! - Provider-based multi-font run splitting and atomic rollback on uncovered
//!   characters.

use std::sync::Arc;

use zpdf_content::interpreter::ContentInterpreter;
use zpdf_content::text::TextSpan;
use zpdf_display_list::RenderCommand;
use zpdf_document::PdfDocument;
use zpdf_font::system::SubstituteHints;
use zpdf_font::FontProvider;
use zpdf_writer::{DocumentBuilder, ShapedTextOptions, TextDirection};

fn pad4(buf: &mut Vec<u8>) {
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}

fn table_checksum(data: &[u8]) -> u32 {
    data.chunks(4).fold(0u32, |sum, chunk| {
        let mut word = [0u8; 4];
        word[..chunk.len()].copy_from_slice(chunk);
        sum.wrapping_add(u32::from_be_bytes(word))
    })
}

/// Build a simple 1-contour square glyph record for TrueType `glyf`.
fn simple_rect_glyph(x0: i16, y0: i16, x1: i16, y1: i16) -> Vec<u8> {
    let mut g = Vec::new();
    g.extend_from_slice(&1i16.to_be_bytes()); // numberOfContours = 1
    g.extend_from_slice(&x0.to_be_bytes());
    g.extend_from_slice(&y0.to_be_bytes());
    g.extend_from_slice(&x1.to_be_bytes());
    g.extend_from_slice(&y1.to_be_bytes());
    g.extend_from_slice(&3u16.to_be_bytes()); // endPtsOfContours[0] = 3 (4 pts)
    g.extend_from_slice(&0u16.to_be_bytes()); // instructionLength = 0
                                              // Flags: 4 on-curve points using 16-bit signed deltas (bits 1,2,4,5 clear).
    g.extend_from_slice(&[0x01, 0x01, 0x01, 0x01]);
    // X deltas: x0, (x1 - x0), 0, -(x1 - x0)
    let w = x1 - x0;
    let h = y1 - y0;
    g.extend_from_slice(&x0.to_be_bytes());
    g.extend_from_slice(&w.to_be_bytes());
    g.extend_from_slice(&0i16.to_be_bytes());
    g.extend_from_slice(&(-w).to_be_bytes());
    // Y deltas: y0, 0, (y1 - y0), 0
    g.extend_from_slice(&y0.to_be_bytes());
    g.extend_from_slice(&0i16.to_be_bytes());
    g.extend_from_slice(&h.to_be_bytes());
    g.extend_from_slice(&0i16.to_be_bytes());
    pad4(&mut g);
    g
}

/// Build a minimal valid Format-4 `cmap` table from `(codepoint, gid)` pairs.
fn build_cmap_format4(entries: &[(u16, u16)]) -> Vec<u8> {
    let mut sorted = entries.to_vec();
    sorted.sort_unstable_by_key(|&(cp, _)| cp);
    let seg_count = sorted.len() + 1;
    let seg_count_x2 = (seg_count * 2) as u16;
    let entry_selector = (seg_count as u16).ilog2() as u16;
    let search_range = (1u16 << entry_selector) * 2;
    let range_shift = seg_count_x2 - search_range;

    let mut sub = Vec::new();
    sub.extend_from_slice(&4u16.to_be_bytes()); // format 4
    let length = (16 + seg_count * 8) as u16;
    sub.extend_from_slice(&length.to_be_bytes());
    sub.extend_from_slice(&0u16.to_be_bytes()); // language
    sub.extend_from_slice(&seg_count_x2.to_be_bytes());
    sub.extend_from_slice(&search_range.to_be_bytes());
    sub.extend_from_slice(&entry_selector.to_be_bytes());
    sub.extend_from_slice(&range_shift.to_be_bytes());
    // endCode
    for &(cp, _) in &sorted {
        sub.extend_from_slice(&cp.to_be_bytes());
    }
    sub.extend_from_slice(&0xFFFFu16.to_be_bytes());
    sub.extend_from_slice(&0u16.to_be_bytes()); // reservedPad
                                                // startCode
    for &(cp, _) in &sorted {
        sub.extend_from_slice(&cp.to_be_bytes());
    }
    sub.extend_from_slice(&0xFFFFu16.to_be_bytes());
    // idDelta
    for &(cp, gid) in &sorted {
        let delta = gid.wrapping_sub(cp) as i16;
        sub.extend_from_slice(&delta.to_be_bytes());
    }
    sub.extend_from_slice(&1i16.to_be_bytes());
    // idRangeOffset (all 0)
    for _ in 0..seg_count {
        sub.extend_from_slice(&0u16.to_be_bytes());
    }

    let mut cmap = Vec::new();
    cmap.extend_from_slice(&0u16.to_be_bytes()); // version
    cmap.extend_from_slice(&1u16.to_be_bytes()); // numTables
    cmap.extend_from_slice(&3u16.to_be_bytes()); // Windows
    cmap.extend_from_slice(&1u16.to_be_bytes()); // Unicode BMP
    cmap.extend_from_slice(&12u32.to_be_bytes()); // offset
    cmap.extend_from_slice(&sub);
    cmap
}

/// Build an OpenType `GSUB` table with a `liga` feature replacing
/// `(first_gid, second_gid)` -> `lig_gid` under `DFLT` and `latn`.
fn build_gsub_ligature(first_gid: u16, second_gid: u16, lig_gid: u16) -> Vec<u8> {
    // LookupType 4 (LigatureSubstFormat1) subtable:
    //   format=1, coverageOffset=8, ligSetCount=1, ligSetOffset[0]=14
    //   CoverageFormat1 at +8 (6 bytes): format=1, glyphCount=1, glyph[0]=first_gid
    //   LigatureSet at +14 (4 bytes): ligCount=1, ligOffset[0]=4
    //   Ligature at +18 (6 bytes): ligGlyph=lig_gid, compCount=2, comp[0]=second_gid
    let mut subtable = Vec::new();
    subtable.extend_from_slice(&1u16.to_be_bytes());
    subtable.extend_from_slice(&8u16.to_be_bytes());
    subtable.extend_from_slice(&1u16.to_be_bytes());
    subtable.extend_from_slice(&14u16.to_be_bytes());
    // Coverage (+8)
    subtable.extend_from_slice(&1u16.to_be_bytes());
    subtable.extend_from_slice(&1u16.to_be_bytes());
    subtable.extend_from_slice(&first_gid.to_be_bytes());
    // LigatureSet (+14)
    subtable.extend_from_slice(&1u16.to_be_bytes());
    subtable.extend_from_slice(&4u16.to_be_bytes());
    // Ligature (+18)
    subtable.extend_from_slice(&lig_gid.to_be_bytes());
    subtable.extend_from_slice(&2u16.to_be_bytes());
    subtable.extend_from_slice(&second_gid.to_be_bytes());

    build_gsub(b"latn", b"liga", 4, &subtable)
}

fn build_gsub(script: &[u8; 4], feature: &[u8; 4], lookup: u16, subtable: &[u8]) -> Vec<u8> {
    // Layout:
    // Header: 10 bytes (v1.0, scriptList=10, featureList=46, lookupList=60)
    let mut script_list = Vec::new();
    // ScriptList: 2 scripts ("DFLT", requested script) pointing to same ScriptTable at offset 14
    script_list.extend_from_slice(&2u16.to_be_bytes());
    script_list.extend_from_slice(b"DFLT");
    script_list.extend_from_slice(&14u16.to_be_bytes());
    script_list.extend_from_slice(script);
    script_list.extend_from_slice(&14u16.to_be_bytes());
    // ScriptTable at +14: defaultLangSys=4, langSysCount=0
    script_list.extend_from_slice(&4u16.to_be_bytes());
    script_list.extend_from_slice(&0u16.to_be_bytes());
    // LangSysTable at +18: lookupOrder=0, reqFeature=0xFFFF, featureCount=1, featureIndex[0]=0
    script_list.extend_from_slice(&0u16.to_be_bytes());
    script_list.extend_from_slice(&0xFFFFu16.to_be_bytes());
    script_list.extend_from_slice(&1u16.to_be_bytes());
    script_list.extend_from_slice(&0u16.to_be_bytes());

    let mut feature_list = Vec::new();
    // FeatureList: 1 feature -> FeatureTable at +8
    feature_list.extend_from_slice(&1u16.to_be_bytes());
    feature_list.extend_from_slice(feature);
    feature_list.extend_from_slice(&8u16.to_be_bytes());
    // FeatureTable at +8: featureParams=0, lookupCount=1, lookupIndex[0]=0
    feature_list.extend_from_slice(&0u16.to_be_bytes());
    feature_list.extend_from_slice(&1u16.to_be_bytes());
    feature_list.extend_from_slice(&0u16.to_be_bytes());

    let mut lookup_list = Vec::new();
    // LookupList: count=1, lookupOffset[0]=4
    lookup_list.extend_from_slice(&1u16.to_be_bytes());
    lookup_list.extend_from_slice(&4u16.to_be_bytes());
    // Lookup (+4): flag=0, subTableCount=1, subtableOffset[0]=8
    lookup_list.extend_from_slice(&lookup.to_be_bytes());
    lookup_list.extend_from_slice(&0u16.to_be_bytes());
    lookup_list.extend_from_slice(&1u16.to_be_bytes());
    lookup_list.extend_from_slice(&8u16.to_be_bytes());
    lookup_list.extend_from_slice(subtable);

    let script_off = 10u16;
    let feature_off = script_off + script_list.len() as u16;
    let lookup_off = feature_off + feature_list.len() as u16;

    let mut gsub = Vec::new();
    gsub.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    gsub.extend_from_slice(&script_off.to_be_bytes());
    gsub.extend_from_slice(&feature_off.to_be_bytes());
    gsub.extend_from_slice(&lookup_off.to_be_bytes());
    gsub.extend_from_slice(&script_list);
    gsub.extend_from_slice(&feature_list);
    gsub.extend_from_slice(&lookup_list);
    gsub
}

/// Build an OpenType `GPOS` table with a `kern` feature (PairPosFormat1):
/// - `(kern_a, kern_b)` adjusts first glyph's `x_advance` by `kern_dx`.
/// - `(shift_a, shift_b)` adjusts second glyph's `y_placement` by `shift_dy`.
fn build_gpos_kern_and_offset(
    kern_a: u16,
    kern_b: u16,
    kern_dx: i16,
    shift_a: u16,
    shift_b: u16,
    shift_dy: i16,
) -> Vec<u8> {
    assert!(kern_a < shift_a, "coverage glyphs must be ascending");
    let mut script_list = Vec::new();
    script_list.extend_from_slice(&2u16.to_be_bytes());
    script_list.extend_from_slice(b"DFLT");
    script_list.extend_from_slice(&14u16.to_be_bytes());
    script_list.extend_from_slice(b"latn");
    script_list.extend_from_slice(&14u16.to_be_bytes());
    script_list.extend_from_slice(&4u16.to_be_bytes());
    script_list.extend_from_slice(&0u16.to_be_bytes());
    script_list.extend_from_slice(&0u16.to_be_bytes());
    script_list.extend_from_slice(&0xFFFFu16.to_be_bytes());
    script_list.extend_from_slice(&1u16.to_be_bytes());
    script_list.extend_from_slice(&0u16.to_be_bytes());

    let mut feature_list = Vec::new();
    feature_list.extend_from_slice(&1u16.to_be_bytes());
    feature_list.extend_from_slice(b"kern");
    feature_list.extend_from_slice(&8u16.to_be_bytes());
    feature_list.extend_from_slice(&0u16.to_be_bytes());
    feature_list.extend_from_slice(&1u16.to_be_bytes());
    feature_list.extend_from_slice(&0u16.to_be_bytes());

    // PairPosFormat1:
    //   format=1, coverageOffset=14, valueFormat1=0x0004 (XAdvance),
    //   valueFormat2=0x0002 (YPlacement), pairSetCount=2,
    //   pairSetOffset[0]=22, pairSetOffset[1]=30
    // Coverage (+14, 8 bytes): format=1, glyphCount=2, [kern_a, shift_a]
    // PairSet[0] (+22, 8 bytes): pairValueCount=1, second=kern_b, v1=kern_dx, v2=0
    // PairSet[1] (+30, 8 bytes): pairValueCount=1, second=shift_b, v1=0, v2=shift_dy
    let mut subtable = Vec::new();
    subtable.extend_from_slice(&1u16.to_be_bytes());
    subtable.extend_from_slice(&14u16.to_be_bytes());
    subtable.extend_from_slice(&0x0004u16.to_be_bytes()); // valueFormat1 = XAdvance
    subtable.extend_from_slice(&0x0002u16.to_be_bytes()); // valueFormat2 = YPlacement
    subtable.extend_from_slice(&2u16.to_be_bytes()); // pairSetCount
    subtable.extend_from_slice(&22u16.to_be_bytes()); // pairSetOffset[0]
    subtable.extend_from_slice(&30u16.to_be_bytes()); // pairSetOffset[1]
                                                      // Coverage (+14)
    subtable.extend_from_slice(&1u16.to_be_bytes());
    subtable.extend_from_slice(&2u16.to_be_bytes());
    subtable.extend_from_slice(&kern_a.to_be_bytes());
    subtable.extend_from_slice(&shift_a.to_be_bytes());
    // PairSet[0] (+22)
    subtable.extend_from_slice(&1u16.to_be_bytes());
    subtable.extend_from_slice(&kern_b.to_be_bytes());
    subtable.extend_from_slice(&kern_dx.to_be_bytes());
    subtable.extend_from_slice(&0i16.to_be_bytes());
    // PairSet[1] (+30)
    subtable.extend_from_slice(&1u16.to_be_bytes());
    subtable.extend_from_slice(&shift_b.to_be_bytes());
    subtable.extend_from_slice(&0i16.to_be_bytes());
    subtable.extend_from_slice(&shift_dy.to_be_bytes());

    let mut lookup_list = Vec::new();
    lookup_list.extend_from_slice(&1u16.to_be_bytes());
    lookup_list.extend_from_slice(&4u16.to_be_bytes());
    // Lookup (+4): type=2 (PairPos), flag=0, subTableCount=1, subtableOffset[0]=8
    lookup_list.extend_from_slice(&2u16.to_be_bytes());
    lookup_list.extend_from_slice(&0u16.to_be_bytes());
    lookup_list.extend_from_slice(&1u16.to_be_bytes());
    lookup_list.extend_from_slice(&8u16.to_be_bytes());
    lookup_list.extend_from_slice(&subtable);

    let script_off = 10u16;
    let feature_off = script_off + script_list.len() as u16;
    let lookup_off = feature_off + feature_list.len() as u16;

    let mut gpos = Vec::new();
    gpos.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    gpos.extend_from_slice(&script_off.to_be_bytes());
    gpos.extend_from_slice(&feature_off.to_be_bytes());
    gpos.extend_from_slice(&lookup_off.to_be_bytes());
    gpos.extend_from_slice(&script_list);
    gpos.extend_from_slice(&feature_list);
    gpos.extend_from_slice(&lookup_list);
    gpos
}

/// Build a complete self-contained TrueType font (`unitsPerEm = 1000`).
/// When `include_hebrew` is true, maps `'א'..'ג'` as well; when `include_latin`
/// is true, maps `'A', 'V', 'f', 'i', ' '` plus GSUB `fi` ligature (gid 9) and
/// GPOS kerning `AV` (-150) and vertical offset `V`+` ` (+200).
fn build_shaping_ttf(ps_name: &str, include_latin: bool, include_hebrew: bool) -> Vec<u8> {
    let mut cmap_entries = Vec::new();
    if include_latin {
        cmap_entries.extend_from_slice(&[
            (b'A' as u16, 1),
            (b'V' as u16, 2),
            (b'f' as u16, 3),
            (b'i' as u16, 4),
            (b' ' as u16, 5),
        ]);
    }
    if include_hebrew {
        cmap_entries.extend_from_slice(&[(0x05D0, 6), (0x05D1, 7), (0x05D2, 8)]);
    }
    let gsub = include_latin.then(|| build_gsub_ligature(3, 4, 9));
    build_test_face(ps_name, &cmap_entries, 1000, 600, gsub)
}

fn build_test_face(
    ps_name: &str,
    entries: &[(u16, u16)],
    upem: u16,
    first_advance: u16,
    gsub: Option<Vec<u8>>,
) -> Vec<u8> {
    build_test_face_with_cmap(
        ps_name,
        build_cmap_format4(entries),
        upem,
        first_advance,
        gsub,
    )
}

fn build_test_face_with_cmap(
    ps_name: &str,
    cmap: Vec<u8>,
    upem: u16,
    first_advance: u16,
    gsub: Option<Vec<u8>>,
) -> Vec<u8> {
    // GIDs in the default fixture:
    // 0: .notdef
    // 1: 'A' (advance 600)
    // 2: 'V' (advance 600)
    // 3: 'f' (advance 400)
    // 4: 'i' (advance 300)
    // 5: ' ' (advance 300)
    // 6: 'א' U+05D0 (advance 600)
    // 7: 'ב' U+05D1 (advance 550)
    // 8: 'ג' U+05D2 (advance 500)
    // 9: 'fi' ligature (advance 650, NOT in cmap!)
    let advances: [u16; 10] = [500, first_advance, 600, 400, 300, 300, 600, 550, 500, 650];
    let num_glyphs = advances.len() as u16;

    let mut glyf = Vec::new();
    let mut loca = Vec::new();
    for gid in 0..num_glyphs {
        loca.extend_from_slice(&(glyf.len() as u32).to_be_bytes());
        if gid != 5 {
            // Distinct non-empty rectangles so every glyph is verifiable.
            let x1 = 100 + (gid as i16 + 1) * 40;
            glyf.extend_from_slice(&simple_rect_glyph(50, 0, x1, 700));
        }
    }
    loca.extend_from_slice(&(glyf.len() as u32).to_be_bytes());

    let mut head = vec![0u8; 54];
    head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes());
    head[18..20].copy_from_slice(&upem.to_be_bytes());
    head[40..42].copy_from_slice(&700i16.to_be_bytes());
    head[42..44].copy_from_slice(&700i16.to_be_bytes());
    head[50..52].copy_from_slice(&1u16.to_be_bytes()); // long loca

    let mut hhea = vec![0u8; 36];
    hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    hhea[4..6].copy_from_slice(&800i16.to_be_bytes());
    hhea[6..8].copy_from_slice(&(-200i16).to_be_bytes());
    hhea[34..36].copy_from_slice(&num_glyphs.to_be_bytes());

    let mut hmtx = Vec::new();
    for &adv in &advances {
        hmtx.extend_from_slice(&adv.to_be_bytes());
        hmtx.extend_from_slice(&50i16.to_be_bytes());
    }

    let mut maxp = vec![0u8; 32];
    maxp[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    maxp[4..6].copy_from_slice(&num_glyphs.to_be_bytes());
    maxp[6..8].copy_from_slice(&4u16.to_be_bytes()); // maxPoints
    maxp[8..10].copy_from_slice(&1u16.to_be_bytes()); // maxContours

    let ps_utf16: Vec<u8> = ps_name.encode_utf16().flat_map(u16::to_be_bytes).collect();
    let mut name = Vec::new();
    name.extend_from_slice(&0u16.to_be_bytes());
    name.extend_from_slice(&2u16.to_be_bytes());
    name.extend_from_slice(&30u16.to_be_bytes()); // 6 + 2 * 12
    for name_id in [1u16, 6u16] {
        name.extend_from_slice(&3u16.to_be_bytes());
        name.extend_from_slice(&1u16.to_be_bytes());
        name.extend_from_slice(&0x0409u16.to_be_bytes());
        name.extend_from_slice(&name_id.to_be_bytes());
        name.extend_from_slice(&(ps_utf16.len() as u16).to_be_bytes());
        name.extend_from_slice(&0u16.to_be_bytes());
    }
    name.extend_from_slice(&ps_utf16);

    let mut post = vec![0u8; 32];
    post[0..4].copy_from_slice(&0x0003_0000u32.to_be_bytes());

    let gpos = build_gpos_kern_and_offset(1, 2, -150, 2, 1, 200); // AV kern -150; VA shifts A up +200

    let mut tables: Vec<([u8; 4], Vec<u8>)> = vec![
        (*b"cmap", cmap),
        (*b"glyf", glyf),
        (*b"head", head),
        (*b"hhea", hhea),
        (*b"hmtx", hmtx),
        (*b"loca", loca),
        (*b"maxp", maxp),
        (*b"name", name),
        (*b"post", post),
    ];
    if let Some(gsub) = gsub {
        tables.push((*b"GPOS", gpos));
        tables.push((*b"GSUB", gsub));
    }
    build_sfnt(0x0001_0000u32.to_be_bytes(), tables)
}

fn build_sfnt(flavor: [u8; 4], mut tables: Vec<([u8; 4], Vec<u8>)>) -> Vec<u8> {
    tables.sort_unstable_by_key(|(tag, _)| *tag);

    let n = tables.len() as u16;
    let entry_selector = n.ilog2() as u16;
    let search_range = (1u16 << entry_selector) * 16;
    let range_shift = n * 16 - search_range;

    let mut sfnt = Vec::new();
    sfnt.extend_from_slice(&flavor);
    sfnt.extend_from_slice(&n.to_be_bytes());
    sfnt.extend_from_slice(&search_range.to_be_bytes());
    sfnt.extend_from_slice(&entry_selector.to_be_bytes());
    sfnt.extend_from_slice(&range_shift.to_be_bytes());

    let mut offset = 12 + tables.len() * 16;
    let mut head_offset = 0usize;
    for (tag, data) in &tables {
        let padded = (data.len() + 3) & !3;
        if tag == b"head" {
            head_offset = offset;
        }
        sfnt.extend_from_slice(tag);
        sfnt.extend_from_slice(&table_checksum(data).to_be_bytes());
        sfnt.extend_from_slice(&(offset as u32).to_be_bytes());
        sfnt.extend_from_slice(&(data.len() as u32).to_be_bytes());
        offset += padded;
    }
    for (_, data) in &tables {
        sfnt.extend_from_slice(data);
        pad4(&mut sfnt);
    }
    let adj = 0xB1B0AFBAu32.wrapping_sub(table_checksum(&sfnt));
    sfnt[head_offset + 8..head_offset + 12].copy_from_slice(&adj.to_be_bytes());
    sfnt
}

/// Inspect all emitted glyphs `(gid, x, y)` and extracted text from page 0.
fn inspect_page0(pdf: &[u8]) -> (Vec<(u16, f64, f64)>, String) {
    inspect_page(pdf, 0)
}

fn inspect_page(pdf: &[u8], index: usize) -> (Vec<(u16, f64, f64)>, String) {
    let doc = PdfDocument::open(pdf.to_vec())
        .expect("open PDF")
        .with_font_provider(Arc::new(FontProvider::memory_only()));
    let page = doc.page(index).expect("page");
    let mut fonts = doc.load_page_fonts(&page);
    let content = doc.page_content_bytes(&page).expect("content bytes");
    let mut spans: Vec<TextSpan> = Vec::new();
    let dl = ContentInterpreter::new(page.effective_box())
        .with_fonts(&mut fonts)
        .with_document(doc.file(), &page.resources)
        .with_text_sink(&mut spans)
        .interpret(&content);

    let mut glyphs = Vec::new();
    for cmd in &dl.commands {
        if let RenderCommand::DrawGlyphRun(run) = cmd {
            let font = fonts.get(run.font_id).expect("loaded font");
            for g in &run.glyphs {
                if g.glyph_id != 5 {
                    let outline = font
                        .glyph_outline(g.glyph_id)
                        .unwrap_or_else(|| panic!("missing outline for gid {}", g.glyph_id));
                    assert!(
                        !outline.commands.is_empty(),
                        "empty outline for gid {}",
                        g.glyph_id
                    );
                }
                let px = run.transform.e + f64::from(g.x);
                let py = run.transform.f + f64::from(g.y);
                glyphs.push((g.glyph_id, px, py));
            }
        }
    }
    let text: String = spans.into_iter().map(|s| s.text).collect();
    (glyphs, text)
}

fn shaped_pages(faces: Vec<Vec<u8>>, texts: &[&str]) -> Vec<u8> {
    let provider = FontProvider::memory_only();
    for face in faces {
        provider.register(face, 0).unwrap();
    }
    let mut builder = DocumentBuilder::new();
    for text in texts {
        let page = builder.add_page(12000.0, 200.0);
        builder
            .add_shaped_text_with_fonts(
                page,
                text,
                10.0,
                100.0,
                &provider,
                SubstituteHints::default(),
                20.0,
                (0.0, 0.0, 0.0),
                ShapedTextOptions::default(),
            )
            .unwrap();
    }
    builder.build().unwrap()
}

fn shared_ligature_face() -> Vec<u8> {
    build_test_face(
        "SharedLigature",
        &[(0x66, 3), (0x69, 4), (0xfb01, 9)],
        1000,
        600,
        Some(build_gsub_ligature(3, 4, 9)),
    )
}

#[test]
fn scalar_text_preserves_distinct_characters_sharing_one_glyph() {
    // Micro sign and Greek small mu often share an outline in real fonts.
    let face = build_test_face(
        "SharedMu",
        &[(0x41, 1), (0x00b5, 2), (0x03bc, 2)],
        1000,
        600,
        None,
    );
    let mut builder = DocumentBuilder::new();
    let font = builder.embed_composite_font(face).unwrap();
    let texts = ["AµA", "μAµµμA", "µμ"];
    for text in texts {
        let page = builder.add_page(300.0, 100.0);
        builder
            .add_text_embedded(page, text, 10.0, 50.0, font, 20.0, (0.0, 0.0, 0.0))
            .unwrap();
    }
    let pdf = builder.build().unwrap();
    for (index, expected) in texts.iter().enumerate() {
        let (glyphs, text) = inspect_page(&pdf, index);
        assert_eq!(text, *expected, "page {index}");
        assert_eq!(glyphs.len(), expected.chars().count());
        for (i, (&(gid, x, _), ch)) in glyphs.iter().zip(expected.chars()).enumerate() {
            assert_eq!(gid, if ch == 'A' { 1 } else { 2 });
            assert!((x - (10.0 + i as f64 * 12.0)).abs() < 0.001);
        }
    }
}

#[test]
fn one_ligature_gid_preserves_each_source_on_every_page() {
    let texts = ["fi", "ﬁ", "ﬁfifiﬁ"];
    let pdf = shaped_pages(vec![shared_ligature_face()], &texts);
    for (index, expected) in texts.iter().enumerate() {
        let (glyphs, text) = inspect_page(&pdf, index);
        assert!(glyphs.iter().all(|g| g.0 == 9));
        assert_eq!(text, *expected);
    }
}

#[test]
fn cff1_remaps_a_gsub_only_ligature_and_preserves_both_source_clusters() {
    // In the fixture, GID 3 has CID 655. Only the ligature survives shaping,
    // so it must become code 1 in the dense subset, even without a cmap entry.
    let raw = ttf_parser::RawFace::parse(
        include_bytes!("../../zpdf-font/tests/fixtures/coverage-cid.otf"),
        0,
    )
    .unwrap();
    let mut tables = Vec::new();
    for record in raw.table_records {
        let tag = record.tag.to_bytes();
        let mut data = raw.table(record.tag).unwrap().to_vec();
        if &tag == b"cmap" {
            data = build_cmap_format4(&[(0x66, 1), (0x69, 2)]);
        } else if &tag == b"head" {
            data[8..12].fill(0);
        }
        tables.push((tag, data));
    }
    tables.push((*b"GSUB", build_gsub_ligature(1, 2, 3)));
    let face = build_sfnt(*b"OTTO", tables);
    let sources = ["fi", "f\u{200d}i"];
    let pdf = shaped_pages(vec![face], &sources);
    for (index, source) in sources.iter().enumerate() {
        let (glyphs, text) = inspect_page(&pdf, index);
        assert_eq!(glyphs.len(), 1);
        assert_eq!(glyphs[0].0, 1);
        assert_eq!(&text, source);
    }
}

#[test]
fn scalar_and_shaped_text_can_share_a_ligature_gid() {
    let provider = FontProvider::memory_only();
    provider.register(shared_ligature_face(), 0).unwrap();
    let mut builder = DocumentBuilder::new();
    let page = builder.add_page(400.0, 200.0);
    builder
        .add_shaped_text_with_fonts(
            page,
            "fi",
            10.0,
            100.0,
            &provider,
            SubstituteHints::default(),
            20.0,
            (0.0, 0.0, 0.0),
            ShapedTextOptions::default(),
        )
        .unwrap();
    builder
        .add_text_with_fonts(
            page,
            "ﬁ",
            22.0,
            100.0,
            &provider,
            SubstituteHints::default(),
            20.0,
            (0.0, 0.0, 0.0),
        )
        .unwrap();
    let (glyphs, text) = inspect_page0(&builder.build().unwrap());
    assert_eq!(glyphs.iter().map(|g| g.0).collect::<Vec<_>>(), [9, 9]);
    assert_eq!(text, "fiﬁ");
}

// SingleSubst format 1 with one covered glyph. The script/feature tags
// determine which contextual substitutions the shaper may apply.
fn single_substitution(script: &[u8; 4], feature: &[u8; 4], from: u16, to: u16) -> Vec<u8> {
    let data: Vec<_> = [1, 6, to.wrapping_sub(from), 1, 1, from]
        .into_iter()
        .flat_map(u16::to_be_bytes)
        .collect();
    build_gsub(script, feature, 1, &data)
}

#[test]
fn mixed_scripts_in_one_face_reorder_the_devanagari_vowel() {
    // Advertise deva shaping with an unrelated lookup. The pre-base
    // reordering itself is done by the Indic shaper.
    let face = build_test_face(
        "LatinAndDeva",
        &[(0x41, 1), (0x0915, 3), (0x093f, 4), (0x20, 5)],
        1000,
        600,
        Some(single_substitution(b"deva", b"ccmp", 7, 8)),
    );
    let pdf = shaped_pages(vec![face], &["Aकि", "A कि"]);
    for (i, expected) in [vec![1, 4, 3], vec![1, 5, 4, 3]].iter().enumerate() {
        let (glyphs, text) = inspect_page(&pdf, i);
        assert_eq!(text, ["Aकि", "A कि"][i]);
        assert_eq!(&glyphs.iter().map(|g| g.0).collect::<Vec<_>>(), expected);
    }
}

#[test]
fn arabic_joining_uses_logical_neighbors_across_font_boundaries() {
    let beh = build_test_face(
        "BehOnly",
        &[(0x0628, 1)],
        1000,
        600,
        Some(single_substitution(b"arab", b"init", 1, 6)),
    );
    let teh = build_test_face(
        "TehOnly",
        &[(0x062a, 2)],
        1000,
        600,
        Some(single_substitution(b"arab", b"fina", 2, 7)),
    );
    let pdf = shaped_pages(vec![beh, teh], &["بت", "ب\u{200c}ت"]);
    // Visual order is teh, beh. A ZWNJ between them blocks joining.
    for (index, expected) in [[7, 6], [2, 1]].iter().enumerate() {
        let (glyphs, text) = inspect_page(&pdf, index);
        assert_eq!(text.contains('\u{200c}'), index == 1);
        assert_eq!(glyphs.iter().map(|g| g.0).collect::<Vec<_>>(), expected);
    }
}

#[test]
fn cluster_text_keeps_joiners_without_requiring_font_coverage() {
    let face = build_shaping_ttf("Joiners", true, false);
    let texts = ["f\u{200d}i", "f\u{200c}i"];
    let pdf = shaped_pages(vec![face], &texts);
    for (index, expected) in texts.iter().enumerate() {
        let (glyphs, text) = inspect_page(&pdf, index);
        assert_eq!(text, *expected);
        if index == 0 {
            assert_eq!(glyphs.len(), 1);
            assert_eq!(glyphs[0].0, 9);
        }
    }
}

#[test]
fn emoji_ligature_keeps_the_joiner_in_to_unicode() {
    // Format 12 cmap with two supplementary-plane scalars. The ligature
    // lookup joins them across an unmapped, default-ignorable ZWJ.
    let mut cmap = vec![0, 0, 0, 1, 0, 3, 0, 10, 0, 0, 0, 12, 0, 12, 0, 0];
    for field in [40u32, 0, 2, 0x1f469, 0x1f469, 3, 0x1f4bb, 0x1f4bb, 4] {
        cmap.extend_from_slice(&field.to_be_bytes());
    }
    let face = build_test_face_with_cmap(
        "EmojiJoiner",
        cmap,
        1000,
        600,
        Some(build_gsub_ligature(3, 4, 9)),
    );
    let pdf = shaped_pages(vec![face], &["👩‍💻"]);
    let (glyphs, text) = inspect_page0(&pdf);
    assert_eq!(glyphs.len(), 1);
    assert_eq!(glyphs[0].0, 9);
    assert_eq!(text, "👩‍💻");
}

#[test]
fn overflowing_total_advance_does_not_enqueue_text_or_embed_the_font() {
    let face = build_shaping_ttf("Overflow", true, false);
    let provider = FontProvider::memory_only();
    provider.register(face.clone(), 0).unwrap();
    let mut builder = DocumentBuilder::new();
    let page = builder.add_page(400.0, 200.0);
    // Each 0.6 em step keeps the pen finite, but the sum exceeds f64::MAX.
    let result = builder.add_shaped_text_with_fonts(
        page,
        "AA",
        -1e308,
        100.0,
        &provider,
        SubstituteHints::default(),
        1.7e308,
        (0.0, 0.0, 0.0),
        ShapedTextOptions::default(),
    );
    assert!(result.is_err(), "unexpected advance {result:?}");
    let first = DocumentBuilder::new()
        .embed_composite_font(face.clone())
        .unwrap();
    assert_eq!(builder.embed_composite_font(face).unwrap(), first);
    let (glyphs, text) = inspect_page0(&builder.build().unwrap());
    assert!(glyphs.is_empty() && text.is_empty());
}

#[test]
fn fractional_advances_do_not_drift_along_a_long_line() {
    for advance in [1028, 1025] {
        let face = build_test_face("Fractional", &[(0x41, 1)], 2048, advance, None);
        let pdf = shaped_pages(vec![face], &[&"A".repeat(1001)]);
        let (glyphs, _) = inspect_page0(&pdf);
        assert_eq!(glyphs.len(), 1001);
        let expected = 10.0 + 1000.0 * 20.0 * f64::from(advance) / 2048.0;
        assert!(
            (glyphs[1000].1 - expected).abs() < 0.01,
            "advance {advance}, expected {expected}, got {}",
            glyphs[1000].1
        );
    }
}

#[test]
fn shaped_text_applies_ligatures_kerning_y_offset_and_cluster_tounicode() {
    let ttf = build_shaping_ttf("ShapingTestFont", true, true);
    let provider = FontProvider::memory_only();
    provider.register(ttf, 0).expect("register shaping TTF");

    let mut builder = DocumentBuilder::new();
    let page = builder.add_page(400.0, 200.0);
    // "AV fi" at 10pt:
    // - 'A' (600) + kern (-150) = 450 -> 'V' at x = 20 + 4.5 = 24.5
    // - 'V' (600) -> ' ' at x = 30.5
    // - ' ' (300) -> 'fi' ligature (gid 9, advance 650) at x = 33.5
    // Total advance = (450 + 600 + 300 + 650) / 1000 * 10 = 20.0 pt.
    let advance = builder
        .add_shaped_text_with_fonts(
            page,
            "AV fi",
            20.0,
            100.0,
            &provider,
            SubstituteHints::default(),
            10.0,
            (0.0, 0.0, 0.0),
            ShapedTextOptions::default(),
        )
        .expect("shape AV fi");
    assert!(
        (advance - 20.0).abs() < 1e-6,
        "expected kerned+ligated advance 20.0, got {advance}"
    );

    // "VA" triggers GPOS y_placement = +200 on 'A' (+2.0 pt at 10pt).
    let va_advance = builder
        .add_shaped_text_with_fonts(
            page,
            "VA",
            20.0,
            60.0,
            &provider,
            SubstituteHints::default(),
            10.0,
            (0.0, 0.0, 0.0),
            ShapedTextOptions::default(),
        )
        .expect("shape VA");
    assert!((va_advance - 12.0).abs() < 1e-6);

    let pdf = builder.build().expect("build PDF");
    let (glyphs, extracted) = inspect_page0(&pdf);

    // First line: 4 glyphs (A=1, V=2, space=5, fi=9) — NOT 5!
    assert_eq!(
        glyphs.len(),
        6,
        "4 glyphs on line 1 + 2 on line 2: {glyphs:?}"
    );
    assert_eq!(glyphs[0].0, 1); // 'A'
    assert_eq!(glyphs[1].0, 2); // 'V'
    assert_eq!(glyphs[2].0, 5); // ' '
    assert_eq!(glyphs[3].0, 9); // 'fi' ligature (kept in subset glyf!)
    assert!((glyphs[0].1 - 20.0).abs() < 0.05);
    assert!(
        (glyphs[1].1 - 24.5).abs() < 0.05,
        "AV kerning must place V at 24.5, got {}",
        glyphs[1].1
    );
    assert!((glyphs[3].1 - 33.5).abs() < 0.05);

    // Second line ("VA"): 'A' shifted upward by +2.0 pt.
    assert_eq!(glyphs[4].0, 2);
    assert_eq!(glyphs[5].0, 1);
    assert!((glyphs[4].2 - 60.0).abs() < 0.05);
    assert!(
        (glyphs[5].2 - 62.0).abs() < 0.05,
        "GPOS y_offset must raise A to y=62.0, got {}",
        glyphs[5].2
    );

    // Cluster `/ToUnicode` must expand the single `fi` ligature back to "fi"!
    assert!(
        extracted.contains("AV fi"),
        "cluster ToUnicode must extract 'AV fi', got {extracted:?}"
    );
    assert!(
        extracted.contains("VA"),
        "expected 'VA' in extracted text, got {extracted:?}"
    );
}

#[test]
fn shaped_text_reorders_bidi_rtl_and_mixed_runs() {
    let ttf = build_shaping_ttf("BidiTestFont", true, true);
    let provider = FontProvider::memory_only();
    provider.register(ttf, 0).expect("register BiDi TTF");

    // 1. Mixed LTR paragraph: "AV אבג"
    //    Visual left-to-right order: 'A', 'V', ' ', 'ג'(8), 'ב'(7), 'א'(6).
    let mut builder = DocumentBuilder::new();
    let page = builder.add_page(400.0, 200.0);
    builder
        .add_shaped_text_with_fonts(
            page,
            "AV \u{05D0}\u{05D1}\u{05D2}",
            20.0,
            120.0,
            &provider,
            SubstituteHints::default(),
            10.0,
            (0.0, 0.0, 0.0),
            ShapedTextOptions {
                direction: TextDirection::Ltr,
            },
        )
        .expect("shape LTR mixed");
    let pdf = builder.build().expect("build LTR mixed");
    let (glyphs, extracted) = inspect_page0(&pdf);
    let gids: Vec<u16> = glyphs.iter().map(|g| g.0).collect();
    assert_eq!(
        gids,
        vec![1, 2, 5, 8, 7, 6],
        "Hebrew run must be reversed visually to [ג, ב, א]"
    );
    // Monotonically increasing visual x coordinates left-to-right.
    assert!(
        glyphs.windows(2).all(|w| w[0].1 < w[1].1),
        "visual x positions must increase left-to-right: {glyphs:?}"
    );
    assert!(extracted.contains('א') && extracted.contains('ב') && extracted.contains('ג'));

    // 2. Auto-detected RTL paragraph: "אבג AV"
    //    First strong character is Hebrew -> RTL base level.
    //    Visual left-to-right order: 'A'(1), 'V'(2), ' '(5), 'ג'(8), 'ב'(7), 'א'(6).
    let mut builder_rtl = DocumentBuilder::new();
    let page_rtl = builder_rtl.add_page(400.0, 200.0);
    builder_rtl
        .add_shaped_text_with_fonts(
            page_rtl,
            "\u{05D0}\u{05D1}\u{05D2} AV",
            20.0,
            120.0,
            &provider,
            SubstituteHints::default(),
            10.0,
            (0.0, 0.0, 0.0),
            ShapedTextOptions {
                direction: TextDirection::Auto,
            },
        )
        .expect("shape Auto RTL mixed");
    let pdf_rtl = builder_rtl.build().expect("build RTL mixed");
    let (rtl_glyphs, _) = inspect_page0(&pdf_rtl);
    let rtl_gids: Vec<u16> = rtl_glyphs.iter().map(|g| g.0).collect();
    assert_eq!(
        rtl_gids,
        vec![1, 2, 5, 8, 7, 6],
        "RTL paragraph must place LTR run 'AV' visually left of reversed Hebrew 'גבא'"
    );
}

#[test]
fn shaped_text_splits_multi_font_runs_and_rolls_back_on_uncovered_char() {
    let latin_ttf = build_shaping_ttf("LatinOnlyFont", true, false);
    let hebrew_ttf = build_shaping_ttf("HebrewOnlyFont", false, true);
    let provider = FontProvider::memory_only();
    provider.register(latin_ttf, 0).expect("register Latin");
    provider.register(hebrew_ttf, 0).expect("register Hebrew");

    let mut builder = DocumentBuilder::new();
    let page = builder.add_page(400.0, 200.0);
    builder
        .add_shaped_text_with_fonts(
            page,
            "fi \u{05D0}\u{05D1}",
            20.0,
            100.0,
            &provider,
            SubstituteHints::default(),
            10.0,
            (0.0, 0.0, 0.0),
            ShapedTextOptions::default(),
        )
        .expect("shape multi-font run");

    // Uncovered CJK character must error atomically without corrupting the page.
    let err = builder.add_shaped_text_with_fonts(
        page,
        "AV 中",
        20.0,
        60.0,
        &provider,
        SubstituteHints::default(),
        10.0,
        (0.0, 0.0, 0.0),
        ShapedTextOptions::default(),
    );
    assert!(err.is_err(), "uncovered character must return Err");

    let pdf = builder.build().expect("build after rollback");
    let (glyphs, extracted) = inspect_page0(&pdf);
    let gids: Vec<u16> = glyphs.iter().map(|g| g.0).collect();
    // 'fi'(9), ' '(5) from LatinOnlyFont + 'ב'(7), 'א'(6) from HebrewOnlyFont.
    assert_eq!(gids, vec![9, 5, 7, 6]);
    assert!(glyphs.windows(2).all(|w| w[0].1 < w[1].1));
    assert!(extracted.contains("fi"), "extracted: {extracted:?}");
    assert!(extracted.contains('א') && extracted.contains('ב'));
    assert!(
        !extracted.contains("AV"),
        "failed call must not add content"
    );
}

#[test]
fn unshaped_add_text_with_fonts_preserves_legacy_scalar_behavior() {
    let ttf = build_shaping_ttf("LegacyScalarFont", true, false);
    let provider = FontProvider::memory_only();
    provider.register(ttf, 0).expect("register TTF");

    let mut builder = DocumentBuilder::new();
    let page = builder.add_page(400.0, 200.0);
    builder
        .add_text_with_fonts(
            page,
            "AV fi",
            20.0,
            100.0,
            &provider,
            SubstituteHints::default(),
            10.0,
            (0.0, 0.0, 0.0),
        )
        .expect("legacy add_text_with_fonts");
    let pdf = builder.build().expect("build legacy");
    let (glyphs, extracted) = inspect_page0(&pdf);
    // Legacy scalar API does not ligate 'f'+'i' or kern 'AV': 5 glyphs, V at 26.0.
    assert_eq!(glyphs.len(), 5);
    assert_eq!(glyphs[3].0, 3); // 'f'
    assert_eq!(glyphs[4].0, 4); // 'i'
    assert!((glyphs[1].1 - 26.0).abs() < 0.05);
    assert_eq!(extracted.trim(), "AV fi");
}
