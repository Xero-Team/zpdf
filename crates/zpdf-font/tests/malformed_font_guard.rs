use ttf_parser::FaceParsingError;
use zpdf_font::{
    fonts_in_collection_safe, parse_cff_table_safe, parse_raw_face_safe, parse_ttf_face_safe,
    validate_sfnt_or_ttc_header, CidWidths, FontProvider, FontProviderLimits, LoadedFont,
    PdfFontType,
};

const VALID_TTF: &[u8] = include_bytes!("fixtures/coverage-primary.ttf");
const VALID_OTF: &[u8] = include_bytes!("fixtures/coverage-cid.otf");
const VALID_UVS_TTF: &[u8] = include_bytes!("fixtures/coverage-uvs.ttf");

/// Mirrors `fuzz/fuzz_targets/font.rs` verbatim so every test exercises the
/// exact fuzz harness entry point.
fn run_fuzz_font_target(data: &[u8]) {
    let Some((&sel, payload)) = data.split_first() else {
        return;
    };

    let font_type = match sel % 3 {
        0 => PdfFontType::TrueType,
        1 => PdfFontType::Type1,
        _ => PdfFontType::Type0CidType2,
    };

    let font = LoadedFont::new_with_data(
        font_type,
        "FuzzFont".to_string(),
        payload.to_vec(),
        CidWidths::new(500.0),
    );
    let _ = font.estimated_cache_bytes();

    for gid in 0..32u16 {
        let _ = font.glyph_outline(gid);
    }
    for &chunk in payload.as_chunks::<2>().0.iter().take(16) {
        let gid = u16::from_be_bytes(chunk);
        let _ = font.glyph_outline(gid);
    }
}

/// Build a minimal synthetic SFNT container with valid `head`, `hhea`, `maxp`
/// tables plus arbitrary extra tables so `ttf_parser::Face::parse` reaches
/// optional table parsers (`sbix`, `COLR`, `GSUB`, `GPOS`, `CFF `, `CFF2`, `cmap`).
fn build_minimal_sfnt(extra_tables: &[([u8; 4], Vec<u8>)]) -> Vec<u8> {
    let mut head = vec![0u8; 54];
    head[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes()); // major/minor
    head[12..16].copy_from_slice(&0x5F0F_3CF5u32.to_be_bytes()); // magicNumber
    head[18..20].copy_from_slice(&1000u16.to_be_bytes()); // unitsPerEm

    let mut hhea = vec![0u8; 36];
    hhea[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    hhea[34..36].copy_from_slice(&1u16.to_be_bytes()); // numberOfHMetrics

    let mut maxp = vec![0u8; 6];
    maxp[0..4].copy_from_slice(&0x0000_5000u32.to_be_bytes());
    maxp[4..6].copy_from_slice(&1u16.to_be_bytes()); // numGlyphs

    let mut tables: Vec<([u8; 4], Vec<u8>)> =
        vec![(*b"head", head), (*b"hhea", hhea), (*b"maxp", maxp)];
    tables.extend_from_slice(extra_tables);
    tables.sort_by_key(|(tag, _)| *tag);

    let num_tables = tables.len() as u16;
    let mut out = Vec::new();
    out.extend_from_slice(&[0x00, 0x01, 0x00, 0x00]); // sfntVersion
    out.extend_from_slice(&num_tables.to_be_bytes());
    out.extend_from_slice(&[0u8; 6]); // searchRange, entrySelector, rangeShift

    let mut offset = 12usize + tables.len() * 16;
    for (tag, payload) in &tables {
        out.extend_from_slice(tag);
        out.extend_from_slice(&0u32.to_be_bytes()); // checksum
        out.extend_from_slice(&(offset as u32).to_be_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        offset += (payload.len() + 3) & !3;
    }
    for (_, payload) in &tables {
        out.extend_from_slice(payload);
        while out.len() % 4 != 0 {
            out.push(0);
        }
    }
    out
}

/// Wrap a single SFNT font into a valid 1-face TrueType Collection (`"ttcf"`),
/// adjusting every SFNT table record offset by the 16-byte TTC header.
fn wrap_sfnt_in_ttc(sfnt: &[u8]) -> Vec<u8> {
    let face_offset: u32 = 16;
    let mut ttc = Vec::with_capacity(face_offset as usize + sfnt.len());
    ttc.extend_from_slice(b"ttcf");
    ttc.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // major/minor
    ttc.extend_from_slice(&1u32.to_be_bytes()); // numFonts = 1
    ttc.extend_from_slice(&face_offset.to_be_bytes());
    ttc.extend_from_slice(sfnt);

    let num_tables = u16::from_be_bytes([sfnt[4], sfnt[5]]) as usize;
    for i in 0..num_tables {
        let off_pos = face_offset as usize + 12 + i * 16 + 8;
        let orig = u32::from_be_bytes([
            ttc[off_pos],
            ttc[off_pos + 1],
            ttc[off_pos + 2],
            ttc[off_pos + 3],
        ]);
        let shifted = orig + face_offset;
        ttc[off_pos..off_pos + 4].copy_from_slice(&shifted.to_be_bytes());
    }
    ttc
}

#[test]
fn fuzz_font_crash_reproducer_malformed_ttc_header() {
    // Exact 13-byte libFuzzer input from crash-82f7e6e12da257d1255ae092494444df9e88fc09
    let data: &[u8] = &[101, 116, 116, 99, 102, 99, 99, 120, 97, 65, 13, 1, 0];
    let payload = &data[1..];
    assert_eq!(payload, b"ttcfccxaA\r\x01\x00");

    // 1. Exact fuzz target code path (LoadedFont::new_with_data + glyph_outline)
    run_fuzz_font_target(data);

    // 2. Direct safe-parser helpers
    assert_eq!(
        validate_sfnt_or_ttc_header(payload, 0),
        Err(FaceParsingError::MalformedFont)
    );
    assert_eq!(fonts_in_collection_safe(payload), None);
    assert_eq!(
        parse_raw_face_safe(payload, 0).err(),
        Some(FaceParsingError::MalformedFont)
    );
    assert_eq!(
        parse_ttf_face_safe(payload, 0).err(),
        Some(FaceParsingError::MalformedFont)
    );

    // 3. FontProvider registration rejects cleanly without panicking
    let provider = FontProvider::new(false, FontProviderLimits::default());
    assert!(provider.register(payload.to_vec(), 0).is_err());
}

#[test]
fn ttc_header_edge_cases() {
    // num_fonts = u32::MAX
    let mut max_fonts = Vec::new();
    max_fonts.extend_from_slice(b"ttcf");
    max_fonts.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    max_fonts.extend_from_slice(&u32::MAX.to_be_bytes());
    assert_eq!(fonts_in_collection_safe(&max_fonts), None);
    assert_eq!(
        parse_ttf_face_safe(&max_fonts, 0).err(),
        Some(FaceParsingError::MalformedFont)
    );

    // num_fonts = 0x4000_0000 (exact 32-bit `num_fonts * 4` wrap boundary)
    let mut wrap_fonts = Vec::new();
    wrap_fonts.extend_from_slice(b"ttcf");
    wrap_fonts.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    wrap_fonts.extend_from_slice(&0x4000_0000u32.to_be_bytes());
    assert_eq!(fonts_in_collection_safe(&wrap_fonts), None);
    assert_eq!(
        parse_ttf_face_safe(&wrap_fonts, 0).err(),
        Some(FaceParsingError::MalformedFont)
    );

    // num_fonts = 0x3FFF_FFFD (exact `12 + num_fonts * 4 == 0x1_0000_0000` boundary)
    let mut boundary_fonts = Vec::new();
    boundary_fonts.extend_from_slice(b"ttcf");
    boundary_fonts.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    boundary_fonts.extend_from_slice(&0x3FFF_FFFDu32.to_be_bytes());
    assert_eq!(fonts_in_collection_safe(&boundary_fonts), None);
    assert_eq!(
        parse_ttf_face_safe(&boundary_fonts, 0).err(),
        Some(FaceParsingError::MalformedFont)
    );

    // num_fonts = 0
    let mut zero_fonts = Vec::new();
    zero_fonts.extend_from_slice(b"ttcf");
    zero_fonts.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    zero_fonts.extend_from_slice(&0u32.to_be_bytes());
    assert_eq!(fonts_in_collection_safe(&zero_fonts), Some(0));
    assert_eq!(
        parse_ttf_face_safe(&zero_fonts, 0).err(),
        Some(FaceParsingError::FaceIndexOutOfBounds)
    );

    // Valid TTC header with out-of-bounds face offset
    let mut oob_offset = Vec::new();
    oob_offset.extend_from_slice(b"ttcf");
    oob_offset.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    oob_offset.extend_from_slice(&1u32.to_be_bytes());
    oob_offset.extend_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
    assert_eq!(fonts_in_collection_safe(&oob_offset), Some(1));
    assert_eq!(
        parse_ttf_face_safe(&oob_offset, 0).err(),
        Some(FaceParsingError::MalformedFont)
    );

    // Valid TTC header with face offset pointing inside header (< 16)
    let mut overlap_offset = Vec::new();
    overlap_offset.extend_from_slice(b"ttcf");
    overlap_offset.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    overlap_offset.extend_from_slice(&1u32.to_be_bytes());
    overlap_offset.extend_from_slice(&4u32.to_be_bytes());
    assert_eq!(
        parse_ttf_face_safe(&overlap_offset, 0).err(),
        Some(FaceParsingError::MalformedFont)
    );

    // Valid TTC header with face offset pointing to nested `ttcf` magic
    let mut nested_ttc = Vec::new();
    nested_ttc.extend_from_slice(b"ttcf");
    nested_ttc.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    nested_ttc.extend_from_slice(&1u32.to_be_bytes());
    nested_ttc.extend_from_slice(&16u32.to_be_bytes());
    nested_ttc.extend_from_slice(b"ttcf\0\x01\0\0\0\0\0\0");
    assert_eq!(
        parse_ttf_face_safe(&nested_ttc, 0).err(),
        Some(FaceParsingError::UnknownMagic)
    );

    // Valid TTC wrapping a real TTF parses cleanly
    let valid_ttc = wrap_sfnt_in_ttc(VALID_TTF);
    assert_eq!(fonts_in_collection_safe(&valid_ttc), Some(1));
    let ttc_face = parse_ttf_face_safe(&valid_ttc, 0).expect("valid TTC should parse");
    assert!(ttc_face.number_of_glyphs() > 0);
    assert_eq!(
        parse_ttf_face_safe(&valid_ttc, 1).err(),
        Some(FaceParsingError::FaceIndexOutOfBounds)
    );
}

#[test]
fn valid_single_ttf_and_otf_unaffected() {
    assert_eq!(fonts_in_collection_safe(VALID_TTF), None);
    let ttf = parse_ttf_face_safe(VALID_TTF, 0).expect("valid TTF must parse");
    assert!(ttf.number_of_glyphs() > 0);
    assert_eq!(
        parse_ttf_face_safe(VALID_TTF, 1).err(),
        Some(FaceParsingError::FaceIndexOutOfBounds)
    );

    assert_eq!(fonts_in_collection_safe(VALID_OTF), None);
    let otf = parse_ttf_face_safe(VALID_OTF, 0).expect("valid OTF must parse");
    assert!(otf.number_of_glyphs() > 0);

    // Font with cmap format 14 (UVS) must continue to parse cleanly
    let uvs = parse_ttf_face_safe(VALID_UVS_TTF, 0).expect("valid UVS TTF must parse");
    assert!(uvs.tables().cmap.is_some());
}

#[test]
fn overflowing_optional_tables_and_raw_cff_do_not_panic() {
    // 1. Raw CFF1 Name INDEX with 4-byte offset 0xFFFF_FFFF (skip_index advance overflow)
    let raw_cff_name_overflow: &[u8] = &[
        1, 0, 4, 4, // CFF1 header: major=1, minor=0, hdrSize=4, offSize=4
        0, 1, // Name INDEX count=1
        4, // offSize=4
        0, 0, 0, 1, // offset[0]=1
        0xFF, 0xFF, 0xFF, 0xFF, // offset[1]=u32::MAX -> last_offset=u32::MAX-1
    ];
    assert!(parse_cff_table_safe(raw_cff_name_overflow).is_none());
    let mut fuzz_input = vec![0u8];
    fuzz_input.extend_from_slice(raw_cff_name_overflow);
    run_fuzz_font_target(&fuzz_input);

    // 2. Raw CFF1 Top DICT INDEX with 4-byte offset 0xFFFF_FFFF (parse_index read_bytes overflow)
    let raw_cff_topdict_overflow: &[u8] = &[
        1, 0, 4, 4, // header
        0, 0, // empty Name INDEX
        0, 1, // Top DICT INDEX count=1
        4, // offSize=4
        0, 0, 0, 1, // offset[0]=1
        0xFF, 0xFF, 0xFF, 0xFF, // offset[1]=u32::MAX
    ];
    assert!(parse_cff_table_safe(raw_cff_topdict_overflow).is_none());
    let mut fuzz_input2 = vec![2u8];
    fuzz_input2.extend_from_slice(raw_cff_topdict_overflow);
    run_fuzz_font_target(&fuzz_input2);

    // 3. sbix table with strikes_count = 0x4000_0000
    let sbix = [
        0, 1, // version = 1
        0, 0, // flags
        0x40, 0x00, 0x00, 0x00, // strikes_count
    ]
    .to_vec();
    let sfnt_sbix = build_minimal_sfnt(&[(*b"sbix", sbix)]);
    assert_eq!(
        parse_ttf_face_safe(&sfnt_sbix, 0).err(),
        Some(FaceParsingError::MalformedFont)
    );

    // 4. CPAL + COLR v1 with base_glyph_paints count = 0x4000_0000
    let mut cpal = vec![0u8; 16];
    cpal[2..4].copy_from_slice(&1u16.to_be_bytes()); // numPaletteEntries
    cpal[4..6].copy_from_slice(&1u16.to_be_bytes()); // numPalettes
    cpal[6..8].copy_from_slice(&1u16.to_be_bytes()); // numColorRecords
    cpal[8..12].copy_from_slice(&12u32.to_be_bytes()); // colorRecordsArrayOffset
    let mut colr = vec![0u8; 38];
    colr[0..2].copy_from_slice(&1u16.to_be_bytes()); // version = 1
    colr[14..18].copy_from_slice(&34u32.to_be_bytes()); // baseGlyphListOffset = 34
    colr[34..38].copy_from_slice(&0x4000_0000u32.to_be_bytes()); // count
    let sfnt_colr = build_minimal_sfnt(&[(*b"CPAL", cpal), (*b"COLR", colr)]);
    assert_eq!(
        parse_ttf_face_safe(&sfnt_colr, 0).err(),
        Some(FaceParsingError::MalformedFont)
    );

    // 5. GSUB v1.1 with FeatureVariations count = 0x4000_0000
    let mut gsub = vec![0u8; 26];
    gsub[0..2].copy_from_slice(&1u16.to_be_bytes()); // major = 1
    gsub[2..4].copy_from_slice(&1u16.to_be_bytes()); // minor = 1
    gsub[4..6].copy_from_slice(&14u16.to_be_bytes()); // scripts offset
    gsub[6..8].copy_from_slice(&14u16.to_be_bytes()); // features offset
    gsub[8..10].copy_from_slice(&14u16.to_be_bytes()); // lookups offset
    gsub[10..14].copy_from_slice(&16u32.to_be_bytes()); // featureVariationsOffset = 16
    gsub[16..18].copy_from_slice(&1u16.to_be_bytes()); // FeatureVariations major = 1
    gsub[20..24].copy_from_slice(&0x4000_0000u32.to_be_bytes()); // count
    let sfnt_gsub = build_minimal_sfnt(&[(*b"GSUB", gsub)]);
    assert_eq!(
        parse_ttf_face_safe(&sfnt_gsub, 0).err(),
        Some(FaceParsingError::MalformedFont)
    );

    // 6. cmap format 12 with group count = 0x4000_0000
    let mut cmap12 = vec![0u8; 28];
    cmap12[2..4].copy_from_slice(&1u16.to_be_bytes()); // numTables = 1
    cmap12[4..6].copy_from_slice(&3u16.to_be_bytes()); // Windows
    cmap12[6..8].copy_from_slice(&10u16.to_be_bytes()); // UCS-4
    cmap12[8..12].copy_from_slice(&12u32.to_be_bytes()); // subtable offset = 12
    cmap12[12..14].copy_from_slice(&12u16.to_be_bytes()); // format 12
    cmap12[24..28].copy_from_slice(&0x4000_0000u32.to_be_bytes()); // numGroups
    let sfnt_cmap12 = build_minimal_sfnt(&[(*b"cmap", cmap12)]);
    assert_eq!(
        parse_ttf_face_safe(&sfnt_cmap12, 0).err(),
        Some(FaceParsingError::MalformedFont)
    );

    // 7. CFF2 with Global Subrs INDEX count = 0x3FFF_FFFE -> (count + 1) * 4 = 0xFFFF_FFFC
    // which fits in u32 (`checked_mul` succeeds) but `offset (10) + 0xFFFF_FFFC > u32::MAX`.
    let cff2 = [
        2, 0, 5, 0, 0, // major=2, minor=0, hdrSize=5, topDictLen=0
        0x3F, 0xFF, 0xFF, 0xFE, // count = 0x3FFF_FFFE
        4,    // offSize = 4
    ]
    .to_vec();
    let sfnt_cff2 = build_minimal_sfnt(&[(*b"CFF2", cff2)]);
    assert_eq!(
        parse_ttf_face_safe(&sfnt_cff2, 0).err(),
        Some(FaceParsingError::MalformedFont)
    );
}

#[test]
fn stress_test_10000_mutated_ttc_and_cff_headers() {
    // Deterministic xorshift64* PRNG for reproducible stress testing.
    let mut state: u64 = 0x82f7_e6e1_2da2_57d1;
    let mut next_u64 = || {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        state.wrapping_mul(0x2545_F491_4F6C_DD1D)
    };

    for i in 0..10_000u32 {
        let len = 8 + (next_u64() as usize % 64);
        let mut buf = vec![0u8; len];
        buf[0] = (next_u64() & 0xFF) as u8;
        match i % 3 {
            0 => {
                // Mutated TTC header
                buf[1..5].copy_from_slice(b"ttcf");
                for b in &mut buf[5..] {
                    *b = (next_u64() & 0xFF) as u8;
                }
            }
            1 => {
                // Mutated raw CFF1 header (triggers wrap_cff_in_otf)
                buf[1..5].copy_from_slice(&[1, 0, 4, 4]);
                for b in &mut buf[5..] {
                    *b = (next_u64() & 0xFF) as u8;
                }
            }
            _ => {
                // Mutated SFNT header
                let magic: &[u8; 4] = if i % 2 == 0 {
                    b"OTTO"
                } else {
                    &[0x00, 0x01, 0x00, 0x00]
                };
                buf[1..5].copy_from_slice(magic);
                for b in &mut buf[5..] {
                    *b = (next_u64() & 0xFF) as u8;
                }
            }
        }

        run_fuzz_font_target(&buf);
        let payload = &buf[1..];
        let _ = fonts_in_collection_safe(payload);
        let _ = parse_raw_face_safe(payload, 0);
        let _ = parse_ttf_face_safe(payload, 0);
    }
}
