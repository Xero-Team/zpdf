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
fn fuzz_font_crash_reproducer_252_byte_cff1() {
    // Exact 252-byte libFuzzer input from crash-3eb932ac05ef6a0713c9a478b6e169f2cb3ab3be:
    // raw CFF1 whose Top DICT contains reserved byte 255 before char_strings_offset,
    // followed by a Global Subroutines INDEX with 4-byte last offset 0xFFFF_FFFF.
    const CRASH_252: &[u8] = &[
        15, 1, 0, 6, 87, 255, 1, 0, 1, 1, 255, 1, 0, 1, 1, 1, 57, 255, 101, 1, 0, 1, 1, 1, 2, 6, 2,
        2, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 3, 98, 0, 1, 1, 0, 1, 4, 126, 0,
        47, 0, 255, 255, 15, 1, 0, 6, 87, 255, 1, 0, 1, 1, 255, 1, 0, 1, 1, 1, 4, 0, 211, 17, 0, 0,
        0, 1, 4, 32, 0, 255, 255, 255, 255, 255, 255, 239, 255, 255, 45, 45, 45, 45, 45, 255, 45,
        45, 255, 6, 255, 255, 255, 255, 0, 0, 8, 0, 45, 45, 45, 45, 50, 255, 45, 45, 255, 255, 255,
        43, 255, 255, 255, 255, 255, 255, 255, 12, 255, 120, 205, 253, 14, 47, 37, 101, 255, 255,
        255, 255, 255, 8, 0, 120, 101, 99, 0, 72, 62, 0, 101, 101, 255, 97, 118, 97, 114, 255, 120,
        101, 99, 101, 101, 120, 101, 99, 101, 203, 120, 101, 1, 4, 47, 0, 6, 87, 255, 1, 0, 1, 1,
        255, 1, 0, 1, 1, 1, 57, 255, 101, 1, 0, 1, 1, 1, 2, 6, 2, 2, 255, 255, 255, 255, 255, 255,
        255, 255, 255, 255, 255, 3, 98, 0, 1, 1, 0, 1, 4, 126, 0, 47, 0, 255, 255, 255, 255, 255,
        255, 255, 255, 255, 255, 163, 0, 13, 101, 62, 0, 101, 101, 255, 97, 118, 97, 114, 255, 120,
        101, 99, 101, 99, 101, 203, 1, 4, 47, 47,
    ];
    let payload = &CRASH_252[1..];

    // 1. Exact fuzz/fuzz_targets/font.rs harness path
    run_fuzz_font_target(CRASH_252);

    // 2. Direct CFF safe wrapper rejects cleanly
    assert!(parse_cff_table_safe(payload).is_none());

    // 3. Additional LoadedFont APIs (width + decode) stay panic-free
    let font = LoadedFont::new_with_data(
        PdfFontType::TrueType,
        "FuzzFont".to_string(),
        payload.to_vec(),
        CidWidths::new(500.0),
    );
    let _ = font.glyph_advance(0);
    let _ = font.glyph_advance(1);
    let _ = font.unicode_glyph(b'A' as u32);
    let _ = font.decode_to_string(&[0x41, 0x42]);
}

#[test]
fn cff1_dict_parser_edge_cases_and_cid_local_subrs_do_not_panic() {
    // 1. Reserved one-byte operators (22, 27, 31, 255) before char_strings_offset
    //    must not stop DICT scanning early while ttf-parser keeps going.
    for reserved_op in [22u8, 27, 31, 255] {
        // Header (4) + empty Name INDEX (2) + Top DICT INDEX (count=1, offSize=1, offsets=[1,4],
        // data=[reserved_op, 160(=21), 17(char_strings)]) = 4+2+2+1+2+3 = 14 bytes
        // String INDEX at 14: empty (2) -> 16
        // Global Subrs INDEX at 16: count=1, offSize=4, offsets=[1, 0xFFFF_FFFF]
        let cff: Vec<u8> = vec![
            1,
            0,
            4,
            4, // header
            0,
            0, // empty Name INDEX
            0,
            1,
            1,
            1,
            4, // Top DICT INDEX: 1 entry of 3 bytes
            reserved_op,
            160,
            17, // reserved op, char_strings = 21
            0,
            0, // empty String INDEX
            0,
            1,
            4,
            0,
            0,
            0,
            1,
            0xFF,
            0xFF,
            0xFF,
            0xFF, // overflowing Global Subrs INDEX
        ];
        assert!(
            parse_cff_table_safe(&cff).is_none(),
            "reserved op {reserved_op} bypassed CFF1 guard"
        );
        let sfnt = build_minimal_sfnt(&[(*b"CFF ", cff.clone())]);
        assert_eq!(
            parse_ttf_face_safe(&sfnt, 0).err(),
            Some(FaceParsingError::MalformedFont)
        );
        let mut fuzz_in = vec![0u8];
        fuzz_in.extend_from_slice(&cff);
        run_fuzz_font_target(&fuzz_in);
    }

    // 2. Float-encoded char_strings_offset (byte 30, BCD "20" = 0x20, 0xFF) followed by
    //    an overflowing CharStrings INDEX at offset 20.
    let cff_float_offset: Vec<u8> = vec![
        1, 0, 4, 4, // header (4)
        0, 0, // empty Name INDEX (2) -> 6
        0, 1, 1, 1, 5, // Top DICT INDEX: 1 entry of 4 bytes (5) -> 11
        30, 0x20, 0xFF, 17, // char_strings = 20.0 (float) (4) -> 15
        0, 0, // empty String INDEX (2) -> 17
        0, 0, // empty Global Subrs INDEX (2) -> 19
        0, // pad to offset 20
        0, 1, 4, 0, 0, 0, 1, 0xFF, 0xFF, 0xFF, 0xFF, // overflowing CharStrings INDEX at 20
    ];
    assert!(parse_cff_table_safe(&cff_float_offset).is_none());
    let mut fuzz_float = vec![0u8];
    fuzz_float.extend_from_slice(&cff_float_offset);
    run_fuzz_font_target(&fuzz_float);

    // 3. CID CFF1 Font DICT with TWO Private DICT (op 18) operators:
    //    ttf-parser's `parse_font_dict` returns on the FIRST op 18, which points to
    //    a Private DICT with an overflowing Local Subrs INDEX, while the SECOND op 18
    //    is empty (0, 0).
    let mut cid_cff = vec![
        1, 0, 4, 4, // 0..4: header
        0, 0, // 4..6: Name INDEX (empty)
    ];
    // Top DICT: ROS (0 0 0 12 30), charset=3, CharStrings=off_cs, FDArray=off_fda, FDSelect=off_fds
    // Build with fixed offsets by filling placeholder then patching.
    // Offsets (all < 107 so single-byte ints `n + 139`):
    // Top DICT bytes (len 14):
    //   139, 139, 139, 12, 30 (ROS) [5]
    //   142, 15 (charset=3 -> wait needs >2, put charset at 30) [2]
    //   off_cs+139, 17 [2]
    //   off_fda+139, 12, 36 [3]
    //   off_fds+139, 12, 37 [3]
    // Total Top DICT = 15 bytes.
    // Top DICT INDEX: 6..11 (5 bytes header) + 15 bytes data = 6..26
    // String INDEX: 26..28 (empty)
    // Global Subrs INDEX: 28..30 (empty)
    // Charset at 30: format 0, 0 extra glyphs (1 byte: [0]) -> 30..31
    // FDSelect at 31: format 0, 1 glyph -> [0, 0] -> 31..33
    // CharStrings at 33: count=1, offSize=1, offsets=[1, 4], data=[139, 10, 14] (-107 callsubr endchar) -> 33..41
    // FDArray at 41: count=1, offSize=1, offsets=[1, 7], data=[len=2, start=52, 18, len=0, start=0, 18] -> 41..52
    // Private DICT at 52..54: [141(=2), 19] -> local_subrs at 52 + 2 = 54
    // Local Subrs INDEX at 54: count=1, offSize=4, offsets=[1, 0xFFFF_FFFF]
    let top_dict: [u8; 15] = [
        139,
        139,
        139,
        12,
        30, // ROS
        139 + 30,
        15, // charset = 30
        139 + 33,
        17, // char_strings = 33
        139 + 41,
        12,
        36, // fd_array = 41
        139 + 31,
        12,
        37, // fd_select = 31
    ];
    cid_cff.extend_from_slice(&[0, 1, 1, 1, 16]); // 6..11
    cid_cff.extend_from_slice(&top_dict); // 11..26
    cid_cff.extend_from_slice(&[0, 0]); // 26..28 String INDEX
    cid_cff.extend_from_slice(&[0, 0]); // 28..30 Global Subrs INDEX
    cid_cff.push(0); // 30: Charset format 0
    cid_cff.extend_from_slice(&[0, 0]); // 31..33: FDSelect format 0 -> FD 0
    cid_cff.extend_from_slice(&[0, 1, 1, 1, 4, 139, 10, 14]); // 33..41: CharStrings (calls local subr)
    cid_cff.extend_from_slice(&[
        0,
        1,
        1,
        1,
        7, // 41..46: FDArray INDEX (1 entry of 6 bytes)
        139 + 2,
        139 + 52,
        18, // FIRST Private DICT: len=2, start=52
        139,
        139,
        18, // SECOND Private DICT: len=0, start=0
    ]); // 46..52
    cid_cff.extend_from_slice(&[139 + 2, 19]); // 52..54: Private DICT -> local_subrs = +2 (offset 54)
    cid_cff.extend_from_slice(&[0, 1, 4, 0, 0, 0, 1, 0xFF, 0xFF, 0xFF, 0xFF]); // 54..65: overflowing Local Subrs
    assert!(parse_cff_table_safe(&cid_cff).is_none());
    let mut fuzz_cid = vec![2u8];
    fuzz_cid.extend_from_slice(&cid_cff);
    run_fuzz_font_target(&fuzz_cid);
}

#[test]
fn item_variation_store_and_aat_tables_u32_overflows_do_not_panic() {
    // Minimal ItemVariationStore (format=1, region_list_offset=0xFFFF_FFFF, count=0).
    let ivs_region_overflow: [u8; 8] = [
        0, 1, // format = 1
        0xFF, 0xFF, 0xFF,
        0xFF, // region_list_offset = u32::MAX -> advance + read::<u16>() panics
        0, 0, // data_offsets count = 0
    ];

    // 1. GDEF v1.3 with overflowing ItemVariationStore
    let mut gdef = vec![0u8; 18];
    gdef[0..4].copy_from_slice(&0x0001_0003u32.to_be_bytes());
    gdef[14..18].copy_from_slice(&18u32.to_be_bytes()); // var_store_offset = 18
    gdef.extend_from_slice(&ivs_region_overflow);
    let sfnt_gdef = build_minimal_sfnt(&[(*b"GDEF", gdef)]);
    assert_eq!(
        parse_ttf_face_safe(&sfnt_gdef, 0).err(),
        Some(FaceParsingError::MalformedFont)
    );

    // 2. HVAR with overflowing ItemVariationStore (both parse_ttf_face_safe and unicode_lookup path)
    let mut hvar = vec![0u8; 20];
    hvar[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    hvar[4..8].copy_from_slice(&20u32.to_be_bytes()); // variation_store_offset = 20
    hvar.extend_from_slice(&ivs_region_overflow);
    let sfnt_hvar = build_minimal_sfnt(&[(*b"HVAR", hvar.clone())]);
    assert_eq!(
        parse_ttf_face_safe(&sfnt_hvar, 0).err(),
        Some(FaceParsingError::MalformedFont)
    );
    // Also exercise HVAR with fvar present through LoadedFont::new_with_data + glyph_width
    let mut fvar = vec![0u8; 36];
    fvar[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    fvar[4..6].copy_from_slice(&16u16.to_be_bytes()); // axesArrayOffset
    fvar[8..10].copy_from_slice(&1u16.to_be_bytes()); // axisCount = 1
    fvar[10..12].copy_from_slice(&20u16.to_be_bytes()); // axisSize
    let sfnt_fvar_hvar = build_minimal_sfnt(&[(*b"fvar", fvar), (*b"HVAR", hvar)]);
    let font_hvar = LoadedFont::new_with_data(
        PdfFontType::TrueType,
        "VarHvar".to_string(),
        sfnt_fvar_hvar,
        CidWidths::new(500.0),
    );
    let _ = font_hvar.glyph_advance(0);
    let _ = font_hvar.unicode_glyph(b'A' as u32);

    // 3. HVAR with ItemVariationData parse_delta u16 overflow (word_delta_count + region_index_count > u16::MAX)
    let mut hvar_delta_overflow = vec![0u8; 20];
    hvar_delta_overflow[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    hvar_delta_overflow[4..8].copy_from_slice(&20u32.to_be_bytes());
    // ItemVariationStore at offset 20: format=1, region_list_offset=12, count=1, offsets=[16]
    hvar_delta_overflow.extend_from_slice(&1u16.to_be_bytes());
    hvar_delta_overflow.extend_from_slice(&12u32.to_be_bytes());
    hvar_delta_overflow.extend_from_slice(&1u16.to_be_bytes());
    hvar_delta_overflow.extend_from_slice(&16u32.to_be_bytes()); // sub_off = 16
                                                                 // Region list at +12: axis_count=0, count=0
    hvar_delta_overflow.extend_from_slice(&[0, 0, 0, 0]);
    // ItemVariationData at +16: item_count=1, word_delta_count=0xFFFF (has_long_words | 32767),
    // region_index_count=1 -> (32767 + 1) * 2 = 65536 (overflows u16 in parse_delta!).
    hvar_delta_overflow.extend_from_slice(&1u16.to_be_bytes());
    hvar_delta_overflow.extend_from_slice(&0xFFFFu16.to_be_bytes());
    hvar_delta_overflow.extend_from_slice(&1u16.to_be_bytes());
    hvar_delta_overflow.extend_from_slice(&0u16.to_be_bytes()); // 1 region index
    let sfnt_hvar_delta = build_minimal_sfnt(&[(*b"HVAR", hvar_delta_overflow)]);
    assert_eq!(
        parse_ttf_face_safe(&sfnt_hvar_delta, 0).err(),
        Some(FaceParsingError::MalformedFont)
    );

    // 4. VVAR with overflowing ItemVariationStore
    let mut vvar = vec![0u8; 24];
    vvar[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    vvar[4..8].copy_from_slice(&24u32.to_be_bytes());
    vvar.extend_from_slice(&ivs_region_overflow);
    let sfnt_vvar = build_minimal_sfnt(&[(*b"VVAR", vvar)]);
    assert_eq!(
        parse_ttf_face_safe(&sfnt_vvar, 0).err(),
        Some(FaceParsingError::MalformedFont)
    );

    // 5. MVAR with overflowing ItemVariationStore
    let mut mvar = vec![0u8; 20];
    mvar[0..4].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    mvar[6..8].copy_from_slice(&8u16.to_be_bytes()); // valueRecordSize = 8
    mvar[8..10].copy_from_slice(&1u16.to_be_bytes()); // valueRecordCount = 1
    mvar[10..12].copy_from_slice(&20u16.to_be_bytes()); // itemVariationStoreOffset = 20
    mvar.extend_from_slice(&ivs_region_overflow);
    let sfnt_mvar = build_minimal_sfnt(&[(*b"MVAR", mvar)]);
    assert_eq!(
        parse_ttf_face_safe(&sfnt_mvar, 0).err(),
        Some(FaceParsingError::MalformedFont)
    );

    // 6. COLR v1 with overflowing ItemVariationStore and overflowing DeltaSetIndexMap
    let mut cpal = vec![0u8; 16];
    cpal[2..4].copy_from_slice(&1u16.to_be_bytes());
    cpal[4..6].copy_from_slice(&1u16.to_be_bytes());
    cpal[6..8].copy_from_slice(&1u16.to_be_bytes());
    cpal[8..12].copy_from_slice(&12u32.to_be_bytes());

    let mut colr_ivs = vec![0u8; 38];
    colr_ivs[0..2].copy_from_slice(&1u16.to_be_bytes()); // version = 1
    colr_ivs[14..18].copy_from_slice(&34u32.to_be_bytes()); // baseGlyphListOffset = 34 (count=0)
    colr_ivs[30..34].copy_from_slice(&38u32.to_be_bytes()); // itemVariationStoreOffset = 38
    colr_ivs.extend_from_slice(&ivs_region_overflow);
    let sfnt_colr_ivs = build_minimal_sfnt(&[(*b"CPAL", cpal.clone()), (*b"COLR", colr_ivs)]);
    assert_eq!(
        parse_ttf_face_safe(&sfnt_colr_ivs, 0).err(),
        Some(FaceParsingError::MalformedFont)
    );

    let mut colr_dsim = vec![0u8; 38];
    colr_dsim[0..2].copy_from_slice(&1u16.to_be_bytes());
    colr_dsim[14..18].copy_from_slice(&34u32.to_be_bytes());
    colr_dsim[26..30].copy_from_slice(&38u32.to_be_bytes()); // varIndexMapOffset = 38
                                                             // DeltaSetIndexMap format=1, entry_format=0x30 (entry_size=4), map_count=0x4000_0000
    colr_dsim.extend_from_slice(&[1, 0x30, 0x40, 0x00, 0x00, 0x00]);
    let sfnt_colr_dsim = build_minimal_sfnt(&[(*b"CPAL", cpal), (*b"COLR", colr_dsim)]);
    assert_eq!(
        parse_ttf_face_safe(&sfnt_colr_dsim, 0).err(),
        Some(FaceParsingError::MalformedFont)
    );

    // 7. CFF2 with overflowing ItemVariationStore (Top DICT op 24)
    let mut cff2 = vec![
        2,
        0,
        5,
        0,
        4, // header (5): topDictLen = 4
        139 + 13,
        17, // char_strings = 13
        139 + 17,
        24, // variation_store = 17
        0,
        0,
        0,
        0, // 9..13: empty Global Subrs INDEX
        0,
        0,
        0,
        0, // 13..17: empty CharStrings INDEX
        0,
        8, // 17..19: VariationStore length prefix (2 bytes)
    ];
    cff2.extend_from_slice(&ivs_region_overflow);
    let sfnt_cff2_ivs = build_minimal_sfnt(&[(*b"CFF2", cff2)]);
    assert_eq!(
        parse_ttf_face_safe(&sfnt_cff2_ivs, 0).err(),
        Some(FaceParsingError::MalformedFont)
    );

    // 8. AAT kern with a second subtable having table_len = 0xFFFF_FFFF
    //    (stream offset = 8 + 8 = 16, data_len = 0xFFFF_FFF7 -> 16 + data_len > u32::MAX).
    let kern_aat: Vec<u8> = vec![
        0, 1, 0, 0, // version = 1.0 (AAT)
        0, 0, 0, 2, // nTables = 2
        0, 0, 0, 8, 0, 0, 0, 0, // subtable 0: len=8 (empty), format=0
        0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0, // subtable 1: table_len = u32::MAX
    ];
    let sfnt_kern = build_minimal_sfnt(&[(*b"kern", kern_aat)]);
    assert_eq!(
        parse_ttf_face_safe(&sfnt_kern, 0).err(),
        Some(FaceParsingError::MalformedFont)
    );

    // 9. kerx with a second subtable having table_len = 0xFFFF_FFFF and Format 0 overflow
    let kerx_len: Vec<u8> = vec![
        0, 2, 0, 0, // version, padding
        0, 0, 0, 2, // nTables = 2
        0, 0, 0, 12, 0, 0, 0, 2, 0, 0, 0, 0, // subtable 0: len=12, format=2
        0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0, 0, 0, 0, 0, // subtable 1: table_len = u32::MAX
    ];
    let sfnt_kerx = build_minimal_sfnt(&[(*b"kerx", kerx_len)]);
    assert_eq!(
        parse_ttf_face_safe(&sfnt_kerx, 0).err(),
        Some(FaceParsingError::MalformedFont)
    );
    let kerx_f0: Vec<u8> = vec![
        0, 2, 0, 0, // version, padding
        0, 0, 0, 1, // nTables = 1
        0, 0, 0, 28, 0, 0, 0, 0, 0, 0, 0,
        0, // subtable 0: len=28 (16 payload bytes), format=0
        0x40, 0x00, 0x00, 0x00, // number_of_pairs = 0x4000_0000 -> * 6 > u32::MAX
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // searchRange, entrySelector, rangeShift
    ];
    let sfnt_kerx_f0 = build_minimal_sfnt(&[(*b"kerx", kerx_f0)]);
    assert_eq!(
        parse_ttf_face_safe(&sfnt_kerx_f0, 0).err(),
        Some(FaceParsingError::MalformedFont)
    );

    // 10. morx with features_count = 0x4000_0000
    let morx_feat: Vec<u8> = vec![
        0, 2, 0, 0, // version, reserved
        0, 0, 0, 1, // nChains = 1
        0, 0, 0, 0, // defaultFlags
        0, 0, 0, 16, // chainLength
        0x40, 0x00, 0x00, 0x00, // nFeatureEntries = 0x4000_0000
        0, 0, 0, 0, // nSubtables
    ];
    let sfnt_morx = build_minimal_sfnt(&[(*b"morx", morx_feat)]);
    assert_eq!(
        parse_ttf_face_safe(&sfnt_morx, 0).err(),
        Some(FaceParsingError::MalformedFont)
    );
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

#[test]
fn stress_test_50000_mutated_cff_sfnt_ttc_inputs() {
    // Seed corpus spanning raw CFF1 (including the exact 252-byte crash seed),
    // CFF2, SFNT (with optional variation/color/AAT tables), and TTC containers.
    const CRASH_252_PAYLOAD: &[u8] = &[
        1, 0, 6, 87, 255, 1, 0, 1, 1, 255, 1, 0, 1, 1, 1, 57, 255, 101, 1, 0, 1, 1, 1, 2, 6, 2, 2,
        255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 3, 98, 0, 1, 1, 0, 1, 4, 126, 0, 47,
        0, 255, 255, 15, 1, 0, 6, 87, 255, 1, 0, 1, 1, 255, 1, 0, 1, 1, 1, 4, 0, 211, 17, 0, 0, 0,
        1, 4, 32, 0, 255, 255, 255, 255, 255, 255, 239, 255, 255, 45, 45, 45, 45, 45, 255, 45, 45,
        255, 6, 255, 255, 255, 255, 0, 0, 8, 0, 45, 45, 45, 45, 50, 255, 45, 45, 255, 255, 255, 43,
        255, 255, 255, 255, 255, 255, 255, 12, 255, 120, 205, 253, 14, 47, 37, 101, 255, 255, 255,
        255, 255, 8, 0, 120, 101, 99, 0, 72, 62, 0, 101, 101, 255, 97, 118, 97, 114, 255, 120, 101,
        99, 101, 101, 120, 101, 99, 101, 203, 120, 101, 1, 4, 47, 0, 6, 87, 255, 1, 0, 1, 1, 255,
        1, 0, 1, 1, 1, 57, 255, 101, 1, 0, 1, 1, 1, 2, 6, 2, 2, 255, 255, 255, 255, 255, 255, 255,
        255, 255, 255, 255, 3, 98, 0, 1, 1, 0, 1, 4, 126, 0, 47, 0, 255, 255, 255, 255, 255, 255,
        255, 255, 255, 255, 163, 0, 13, 101, 62, 0, 101, 101, 255, 97, 118, 97, 114, 255, 120, 101,
        99, 101, 99, 101, 203, 1, 4, 47, 47,
    ];

    let ivs_seed: Vec<u8> = vec![0, 1, 0xFF, 0xFF, 0xFF, 0xFF, 0, 0];
    let sfnt_var_seed = build_minimal_sfnt(&[
        (
            *b"GDEF",
            [0, 1, 0, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 18]
                .into_iter()
                .chain(ivs_seed.iter().copied())
                .collect(),
        ),
        (
            *b"HVAR",
            [0, 1, 0, 0, 0, 0, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
                .into_iter()
                .chain(ivs_seed.iter().copied())
                .collect(),
        ),
        (
            *b"CFF2",
            vec![
                2, 0, 5, 0, 4, 152, 17, 156, 24, 0, 0, 0, 0, 0, 0, 0, 0, 0, 8, 0, 1, 0xFF, 0xFF,
                0xFF, 0xFF, 0, 0,
            ],
        ),
    ]);
    let ttc_seed = wrap_sfnt_in_ttc(&sfnt_var_seed);

    let seeds: [&[u8]; 4] = [
        CRASH_252_PAYLOAD,
        &sfnt_var_seed,
        &ttc_seed,
        &VALID_OTF[..VALID_OTF.len().min(256)],
    ];

    let mut state: u64 = 0x3eb9_32ac_05ef_6a07;
    let mut next_u64 = || {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        state.wrapping_mul(0x2545_F491_4F6C_DD1D)
    };

    let mut buf = Vec::with_capacity(512);
    for i in 0..50_000u32 {
        buf.clear();
        let seed = seeds[(i as usize) % seeds.len()];
        let take_len = if i % 5 == 0 {
            16 + (next_u64() as usize % seed.len().max(1))
        } else {
            seed.len()
        };
        buf.extend_from_slice(&seed[..take_len.min(seed.len())]);

        // Apply 1..=6 targeted byte/u32 mutations biased toward 0xFF, reserved CFF ops,
        // float operands (30), and boundary values.
        let mutations = 1 + (next_u64() as usize % 6);
        for _ in 0..mutations {
            if buf.is_empty() {
                break;
            }
            let pos = next_u64() as usize % buf.len();
            match next_u64() % 5 {
                0 => buf[pos] = 0xFF,
                1 => {
                    const SPECIAL: [u8; 10] = [0, 1, 4, 12, 17, 18, 19, 24, 30, 31];
                    buf[pos] = SPECIAL[next_u64() as usize % SPECIAL.len()];
                }
                2 if pos + 4 <= buf.len() => {
                    buf[pos..pos + 4].copy_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
                }
                3 if pos + 4 <= buf.len() => {
                    buf[pos..pos + 4].copy_from_slice(&0x4000_0000u32.to_be_bytes());
                }
                _ => buf[pos] = (next_u64() & 0xFF) as u8,
            }
        }

        let font_type = match i % 3 {
            0 => PdfFontType::TrueType,
            1 => PdfFontType::Type1,
            _ => PdfFontType::Type0CidType2,
        };
        let font = LoadedFont::new_with_data(
            font_type,
            "StressFont".to_string(),
            buf.clone(),
            CidWidths::new(500.0),
        );
        let _ = font.glyph_outline(0);
        let _ = font.glyph_outline(1);
        let _ = font.glyph_advance(0);
        let _ = font.unicode_glyph(b'A' as u32);
        let _ = font.decode_to_string(&[0x41, 0x00, 0x01]);
        let _ = parse_ttf_face_safe(&buf, 0);
        let _ = parse_cff_table_safe(&buf);
    }
}
