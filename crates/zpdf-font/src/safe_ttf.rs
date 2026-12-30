//! Pure-Rust pre-validation wrappers around `ttf-parser` entry points.
//!
//! `ttf-parser 0.25.1`'s `Stream::read_bytes` asserts
//! `self.offset as u64 + len as u64 <= u32::MAX as u64` in debug builds (and
//! computes `usize::num_from(count) * T::SIZE` without overflow checks in
//! `read_array32`, which wraps on 32-bit targets such as `wasm32`). Any
//! untrusted font containing a `u32` element count or CFF INDEX offset whose
//! byte span pushes `offset + len` past `u32::MAX` (for example a malformed
//! TrueType Collection `"ttcf"` header with a huge `numFonts`) panics or wraps
//! inside `ttf-parser` instead of returning `Err`/`None`.
//!
//! Every production `ttf_parser::Face::parse`, `ttf_parser::RawFace::parse`,
//! `ttf_parser::fonts_in_collection`, and `ttf_parser::cff::Table::parse` call
//! in the workspace should go through these helpers.

use std::collections::HashSet;
use ttf_parser::FaceParsingError;

/// Upper bound on font byte slices accepted by the safe parser wrappers.
///
/// Keeping every in-bounds offset `<= i32::MAX` (2 GiB) guarantees that no
/// `u16`-sized array read (`read_array16`, at most ~1.3 MiB) or fixed-size
/// header read can approach `u32::MAX`.
const MAX_FONT_DATA_LEN: usize = i32::MAX as usize;

#[inline]
fn read_u16_be(data: &[u8], offset: usize) -> Option<u16> {
    let bytes = data.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_be_bytes([bytes[0], bytes[1]]))
}

#[inline]
fn read_u32_be(data: &[u8], offset: usize) -> Option<u32> {
    let bytes = data.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

#[inline]
fn is_sfnt_magic(magic: &[u8]) -> bool {
    matches!(magic, [0x00, 0x01, 0x00, 0x00] | b"true" | b"OTTO")
}

/// Returns `true` when `ttf_parser::parser::Stream::read_bytes` at `offset`
/// with byte length `len` would trip its `offset + len <= u32::MAX` assertion
/// (or overflow `u32`/`usize` on 32-bit targets).
#[inline]
fn overflows_u32_read(offset: usize, len: u64) -> bool {
    (offset as u64).saturating_add(len) > u64::from(u32::MAX)
}

/// Validate the outer SFNT or TrueType Collection (`"ttcf"`) container header
/// and SFNT table directory before passing untrusted bytes to `ttf-parser`.
///
/// Returns the byte offset of the selected SFNT header (`0` for a single
/// TTF/OTF, or the face's `TableDirectory` offset inside a TTC), or the
/// corresponding [`FaceParsingError`].
pub fn validate_sfnt_or_ttc_header(
    data: &[u8],
    face_index: u32,
) -> Result<usize, FaceParsingError> {
    if data.len() > MAX_FONT_DATA_LEN {
        return Err(FaceParsingError::MalformedFont);
    }

    let sfnt_offset = match data.get(0..4) {
        Some(b"ttcf") => {
            let num_fonts = read_u32_be(data, 8).ok_or(FaceParsingError::MalformedFont)?;
            let offsets_end = 12u64 + u64::from(num_fonts) * 4u64;
            if offsets_end > data.len() as u64 {
                return Err(FaceParsingError::MalformedFont);
            }
            if face_index >= num_fonts {
                return Err(FaceParsingError::FaceIndexOutOfBounds);
            }
            let entry_pos = 12usize + (face_index as usize) * 4;
            let face_offset =
                read_u32_be(data, entry_pos).ok_or(FaceParsingError::MalformedFont)? as usize;
            if (face_offset as u64) < offsets_end || face_offset > data.len() {
                return Err(FaceParsingError::MalformedFont);
            }
            let Some(face_magic) = data.get(face_offset..face_offset.saturating_add(4)) else {
                return Err(FaceParsingError::UnknownMagic);
            };
            if !is_sfnt_magic(face_magic) {
                return Err(FaceParsingError::UnknownMagic);
            }
            face_offset
        }
        Some(magic) if is_sfnt_magic(magic) => {
            if face_index != 0 {
                return Err(FaceParsingError::FaceIndexOutOfBounds);
            }
            0
        }
        _ => return Err(FaceParsingError::UnknownMagic),
    };

    let num_tables = read_u16_be(data, sfnt_offset + 4).ok_or(FaceParsingError::MalformedFont)?;
    let dir_end = (sfnt_offset as u64) + 12u64 + u64::from(num_tables) * 16u64;
    if dir_end > data.len() as u64 {
        return Err(FaceParsingError::MalformedFont);
    }

    Ok(sfnt_offset)
}

/// Safe wrapper around [`ttf_parser::fonts_in_collection`] that also verifies
/// the declared `numFonts` offset table fits inside `data` without overflowing
/// `u32`.
pub fn fonts_in_collection_safe(data: &[u8]) -> Option<u32> {
    if data.len() > MAX_FONT_DATA_LEN || data.get(0..4) != Some(b"ttcf") {
        return None;
    }
    let num_fonts = read_u32_be(data, 8)?;
    let offsets_end = 12u64 + u64::from(num_fonts) * 4u64;
    if offsets_end > data.len() as u64 {
        return None;
    }
    Some(num_fonts)
}

/// Safe wrapper around [`ttf_parser::RawFace::parse`] that pre-validates the
/// TTC/SFNT header and table directory before invoking `ttf-parser`.
pub fn parse_raw_face_safe(
    data: &[u8],
    face_index: u32,
) -> Result<ttf_parser::RawFace<'_>, FaceParsingError> {
    validate_sfnt_or_ttc_header(data, face_index)?;
    ttf_parser::RawFace::parse(data, face_index)
}

/// Safe wrapper around [`ttf_parser::Face::parse`] that pre-validates the
/// TTC/SFNT header and guards against `u32`-overflowing `read_array32` /
/// `read_bytes` traps in `ttf-parser 0.25.1`.
pub fn parse_ttf_face_safe(
    data: &[u8],
    face_index: u32,
) -> Result<ttf_parser::Face<'_>, FaceParsingError> {
    let sfnt_offset = validate_sfnt_or_ttc_header(data, face_index)?;
    validate_sfnt_tables_no_u32_overflow(data, sfnt_offset)?;
    ttf_parser::Face::parse(data, face_index)
}

/// Safe wrapper around [`ttf_parser::cff::Table::parse`] that pre-validates
/// CFF1 INDEX structures against `u32`-overflowing `read_bytes`/`advance` calls
/// in `ttf-parser 0.25.1`.
pub fn parse_cff_table_safe(data: &[u8]) -> Option<ttf_parser::cff::Table<'_>> {
    if data.len() > MAX_FONT_DATA_LEN {
        return None;
    }
    validate_cff1_table(data).ok()?;
    ttf_parser::cff::Table::parse(data)
}

/// Validate a raw `cmap` table slice against `u32`-overflowing `read_array32`
/// calls in `ttf-parser`'s format 10, 12, 13, and 14 subtable parsers.
pub(crate) fn validate_cmap_table(data: &[u8]) -> Result<(), FaceParsingError> {
    if data.len() > MAX_FONT_DATA_LEN {
        return Err(FaceParsingError::MalformedFont);
    }
    let Some(num_records) = read_u16_be(data, 2) else {
        return Ok(());
    };
    let records_end = 4usize + usize::from(num_records) * 8;
    if records_end > data.len() {
        return Ok(());
    }

    let mut seen_f14_offsets: Option<HashSet<usize>> = None;
    for i in 0..usize::from(num_records) {
        let Some(sub_offset) = read_u32_be(data, 4 + i * 8 + 4) else {
            continue;
        };
        let sub_offset = sub_offset as usize;
        let Some(sub) = data.get(sub_offset..) else {
            continue;
        };
        let Some(format) = read_u16_be(sub, 0) else {
            continue;
        };
        match format {
            10 => {
                // Subtable10: header (20 bytes) + count * GlyphId (2 bytes)
                if let Some(count) = read_u32_be(sub, 16) {
                    if overflows_u32_read(20, u64::from(count) * 2) {
                        return Err(FaceParsingError::MalformedFont);
                    }
                }
            }
            12 | 13 => {
                // Subtable12 / Subtable13: header (16 bytes) + count * SequentialMapGroup (12 bytes)
                if let Some(count) = read_u32_be(sub, 12) {
                    if overflows_u32_read(16, u64::from(count) * 12) {
                        return Err(FaceParsingError::MalformedFont);
                    }
                }
            }
            14 => {
                // Subtable14: header (10 bytes) + count * VariationSelectorRecord (11 bytes)
                let seen = seen_f14_offsets.get_or_insert_with(HashSet::new);
                if !seen.insert(sub_offset) {
                    continue;
                }
                let Some(count) = read_u32_be(sub, 6) else {
                    continue;
                };
                if overflows_u32_read(10, u64::from(count) * 11) {
                    return Err(FaceParsingError::MalformedFont);
                }
                let recs_len = (count as usize) * 11;
                let Some(recs_end) = 10usize.checked_add(recs_len) else {
                    return Err(FaceParsingError::MalformedFont);
                };
                if recs_end > sub.len() {
                    continue;
                }
                for j in 0..(count as usize) {
                    let rec = 10 + j * 11;
                    if let Some(def_off) = read_u32_be(sub, rec + 3).filter(|&o| o != 0) {
                        if let Some(slice) = sub.get(def_off as usize..) {
                            if let Some(r_count) = read_u32_be(slice, 0) {
                                // UnicodeRangeRecord::SIZE == 4
                                if overflows_u32_read(4, u64::from(r_count) * 4) {
                                    return Err(FaceParsingError::MalformedFont);
                                }
                            }
                        }
                    }
                    if let Some(non_def_off) = read_u32_be(sub, rec + 7).filter(|&o| o != 0) {
                        if let Some(slice) = sub.get(non_def_off as usize..) {
                            if let Some(m_count) = read_u32_be(slice, 0) {
                                // UVSMappingRecord::SIZE == 5
                                if overflows_u32_read(4, u64::from(m_count) * 5) {
                                    return Err(FaceParsingError::MalformedFont);
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Walk the SFNT table directory (matching `Face::collect_tables`'s last-wins
/// semantics) and verify no eagerly parsed table — or lazily queried `cmap` —
/// contains a `u32` count or offset that trips `ttf-parser`'s
/// `offset + len <= u32::MAX` assertion.
fn validate_sfnt_tables_no_u32_overflow(
    data: &[u8],
    sfnt_offset: usize,
) -> Result<(), FaceParsingError> {
    let num_tables = read_u16_be(data, sfnt_offset + 4).ok_or(FaceParsingError::MalformedFont)?;
    let records_start = sfnt_offset + 12;

    let mut sbix: Option<&[u8]> = None;
    let mut colr: Option<&[u8]> = None;
    let mut cpal: Option<&[u8]> = None;
    let mut gpos: Option<&[u8]> = None;
    let mut gsub: Option<&[u8]> = None;
    let mut cff: Option<&[u8]> = None;
    let mut cff2: Option<&[u8]> = None;
    let mut cmap: Option<&[u8]> = None;

    for i in 0..usize::from(num_tables) {
        let rec = records_start + i * 16;
        let tag = &data[rec..rec + 4];
        let offset = read_u32_be(data, rec + 8).ok_or(FaceParsingError::MalformedFont)? as usize;
        let length = read_u32_be(data, rec + 12).ok_or(FaceParsingError::MalformedFont)? as usize;
        let slice = offset
            .checked_add(length)
            .and_then(|end| data.get(offset..end));

        match tag {
            b"sbix" => sbix = slice,
            b"COLR" => colr = slice,
            b"CPAL" => cpal = slice,
            b"GPOS" => gpos = slice,
            b"GSUB" => gsub = slice,
            b"CFF " => cff = slice,
            b"CFF2" => cff2 = slice,
            b"cmap" => cmap = slice,
            _ => {}
        }
    }

    if let Some(table) = sbix {
        validate_sbix_table(table)?;
    }
    if cpal.is_some() {
        if let Some(table) = colr {
            validate_colr_table(table)?;
        }
    }
    if let Some(table) = gpos {
        validate_layout_feature_variations(table)?;
    }
    if let Some(table) = gsub {
        validate_layout_feature_variations(table)?;
    }
    if let Some(table) = cff {
        validate_cff1_table(table)?;
    }
    if let Some(table) = cff2 {
        validate_cff2_table(table)?;
    }
    if let Some(table) = cmap {
        validate_cmap_table(table)?;
    }

    Ok(())
}

/// `ttf-parser/src/tables/sbix.rs:213`: `read_array32::<Offset32>(strikes_count)`.
fn validate_sbix_table(data: &[u8]) -> Result<(), FaceParsingError> {
    if read_u16_be(data, 0) != Some(1) {
        return Ok(());
    }
    let Some(strikes_count) = read_u32_be(data, 4) else {
        return Ok(());
    };
    if strikes_count != 0 && overflows_u32_read(8, u64::from(strikes_count) * 4) {
        return Err(FaceParsingError::MalformedFont);
    }
    Ok(())
}

/// `ttf-parser/src/tables/colr.rs:782, 789, 800`: COLR v1 `read_array32` calls.
fn validate_colr_table(data: &[u8]) -> Result<(), FaceParsingError> {
    if read_u16_be(data, 0) != Some(1) {
        return Ok(());
    }
    let Some(base_paints_off) = read_u32_be(data, 14) else {
        return Ok(());
    };
    let layer_list_off = read_u32_be(data, 18).unwrap_or(0);
    let clip_list_off = read_u32_be(data, 22).unwrap_or(0);

    // BaseGlyphPaintRecord::SIZE == 6
    let off = base_paints_off as usize;
    if let Some(count) = read_u32_be(data, off) {
        if overflows_u32_read(off + 4, u64::from(count) * 6) {
            return Err(FaceParsingError::MalformedFont);
        }
    }

    // Offset32::SIZE == 4
    if layer_list_off != 0 {
        let off = layer_list_off as usize;
        if let Some(count) = read_u32_be(data, off) {
            if overflows_u32_read(off + 4, u64::from(count) * 4) {
                return Err(FaceParsingError::MalformedFont);
            }
        }
    }

    // ClipRecord::SIZE == 7 (parsed on a sub-slice starting at clip_list_off: skip u8 + u32 count = 5)
    if clip_list_off != 0 {
        if let Some(clip_data) = data.get(clip_list_off as usize..) {
            if let Some(count) = read_u32_be(clip_data, 1) {
                if overflows_u32_read(5, u64::from(count) * 7) {
                    return Err(FaceParsingError::MalformedFont);
                }
            }
        }
    }

    Ok(())
}

/// `ttf-parser/src/ggg/feature_variations.rs:23`: `read_array32::<FeatureVariationRecord>(count)`.
fn validate_layout_feature_variations(data: &[u8]) -> Result<(), FaceParsingError> {
    let (Some(major), Some(minor)) = (read_u16_be(data, 0), read_u16_be(data, 2)) else {
        return Ok(());
    };
    if major != 1 || minor < 1 {
        return Ok(());
    }
    let Some(var_off) = read_u32_be(data, 10).filter(|&o| o != 0) else {
        return Ok(());
    };
    let Some(var_data) = data.get(var_off as usize..) else {
        return Ok(());
    };
    if read_u16_be(var_data, 0) != Some(1) {
        return Ok(());
    }
    // FeatureVariationRecord::SIZE == 8
    if let Some(count) = read_u32_be(var_data, 4) {
        if overflows_u32_read(8, u64::from(count) * 8) {
            return Err(FaceParsingError::MalformedFont);
        }
    }
    Ok(())
}

/// Parsed bounds of a validated CFF1/CFF2 INDEX.
struct CffIndexSlice {
    count: u32,
    offset_size: u8,
    offsets_start: usize,
    data_start: usize,
}

impl CffIndexSlice {
    fn entry<'a>(&self, table: &'a [u8], index: u32) -> Option<&'a [u8]> {
        if index >= self.count {
            return None;
        }
        let off_size = usize::from(self.offset_size);
        let p0 = self.offsets_start + (index as usize) * off_size;
        let p1 = p0 + off_size;
        let start = read_cff_offset(table, p0, self.offset_size)?.checked_sub(1)? as usize;
        let end = read_cff_offset(table, p1, self.offset_size)?.checked_sub(1)? as usize;
        if end < start {
            return None;
        }
        table.get(self.data_start.checked_add(start)?..self.data_start.checked_add(end)?)
    }
}

fn read_cff_offset(data: &[u8], offset: usize, offset_size: u8) -> Option<u32> {
    match offset_size {
        1 => data.get(offset).map(|&b| u32::from(b)),
        2 => read_u16_be(data, offset).map(u32::from),
        3 => {
            let b = data.get(offset..offset.checked_add(3)?)?;
            Some((u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]))
        }
        4 => read_u32_be(data, offset),
        _ => None,
    }
}

/// Validate a CFF1 (`is_cff2 == false`) or CFF2 (`is_cff2 == true`) INDEX at
/// `*offset` against `ttf-parser/src/tables/cff/index.rs`'s `read_bytes` and
/// `skip_index` `advance` `u32::MAX` overflow traps.
///
/// Returns:
/// - `Err(MalformedFont)` if `ttf-parser` would trip its `offset + len <= u32::MAX` assertion.
/// - `Ok(None)` if the INDEX is truncated or invalid in a way `ttf-parser` rejects cleanly.
/// - `Ok(Some(slice))` if the INDEX fits inside `data`, advancing `*offset` past the INDEX.
fn validate_cff_index(
    data: &[u8],
    offset: &mut usize,
    is_cff2: bool,
) -> Result<Option<CffIndexSlice>, FaceParsingError> {
    let count = if is_cff2 {
        let Some(c) = read_u32_be(data, *offset) else {
            return Ok(None);
        };
        *offset += 4;
        c
    } else {
        let Some(c) = read_u16_be(data, *offset) else {
            return Ok(None);
        };
        *offset += 2;
        u32::from(c)
    };

    if count == 0 || count == u32::MAX {
        return Ok(Some(CffIndexSlice {
            count: 0,
            offset_size: 1,
            offsets_start: *offset,
            data_start: *offset,
        }));
    }

    let Some(&offset_size) = data.get(*offset) else {
        return Ok(None);
    };
    if !(1..=4).contains(&offset_size) {
        return Ok(None);
    }
    *offset += 1;

    let Some(offsets_len) = count
        .checked_add(1)
        .and_then(|c| c.checked_mul(u32::from(offset_size)))
    else {
        return Ok(None);
    };
    // Guard `parse_index_impl` / `skip_index_impl`: `s.read_bytes(offsets_len)`.
    if overflows_u32_read(*offset, u64::from(offsets_len)) {
        return Err(FaceParsingError::MalformedFont);
    }

    let offsets_start = *offset;
    let Some(offsets_end) = offsets_start.checked_add(offsets_len as usize) else {
        return Err(FaceParsingError::MalformedFont);
    };
    if offsets_end > data.len() {
        return Ok(None);
    }
    *offset = offsets_end;

    let last_pos = offsets_end - usize::from(offset_size);
    let Some(raw_last) = read_cff_offset(data, last_pos, offset_size) else {
        return Ok(None);
    };
    let Some(last_offset) = raw_last.checked_sub(1) else {
        return Ok(Some(CffIndexSlice {
            count: 0,
            offset_size,
            offsets_start,
            data_start: offsets_end,
        }));
    };

    // Guard both `parse_index_impl` (`s.read_bytes(last_offset)`) and
    // `skip_index_impl` (`s.advance(last_offset)` followed by another read).
    // The +4 margin ensures a subsequent `read::<u32>()` still stays <= u32::MAX.
    if overflows_u32_read(offsets_end, u64::from(last_offset).saturating_add(4)) {
        return Err(FaceParsingError::MalformedFont);
    }

    let Some(data_end) = offsets_end.checked_add(last_offset as usize) else {
        return Err(FaceParsingError::MalformedFont);
    };
    if data_end > data.len() {
        return Ok(None);
    }
    *offset = data_end;

    Ok(Some(CffIndexSlice {
        count,
        offset_size,
        offsets_start,
        data_start: offsets_end,
    }))
}

#[derive(Default)]
struct CffDictOffsets {
    char_strings: Option<usize>,
    private_range: Option<(usize, usize)>,
    fd_array: Option<usize>,
    local_subrs: Option<usize>,
    has_ros: bool,
}

/// Minimal CFF1/CFF2 DICT scanner that extracts only the INDEX offsets
/// `ttf-parser` dereferences during `cff1::Table::parse` / `cff2::Table::parse`.
fn scan_cff_dict_offsets(dict: &[u8]) -> CffDictOffsets {
    let mut out = CffDictOffsets::default();
    let mut operands = [0i64; 48];
    let mut op_len = 0usize;
    let mut i = 0usize;

    while i < dict.len() {
        let b0 = dict[i];
        i += 1;
        match b0 {
            0..=21 => {
                let op = if b0 == 12 {
                    let Some(&b1) = dict.get(i) else {
                        break;
                    };
                    i += 1;
                    1200u16 + u16::from(b1)
                } else {
                    u16::from(b0)
                };
                match op {
                    17 if op_len >= 1 => {
                        out.char_strings = usize::try_from(operands[op_len - 1]).ok();
                    }
                    18 if op_len >= 2 => {
                        if let (Ok(len), Ok(start)) = (
                            usize::try_from(operands[op_len - 2]),
                            usize::try_from(operands[op_len - 1]),
                        ) {
                            if let Some(end) = start.checked_add(len) {
                                out.private_range = Some((start, end));
                            }
                        }
                    }
                    19 if op_len >= 1 => {
                        out.local_subrs = usize::try_from(operands[op_len - 1]).ok();
                    }
                    1230 => out.has_ros = true,
                    1236 if op_len >= 1 => {
                        out.fd_array = usize::try_from(operands[op_len - 1]).ok();
                    }
                    _ => {}
                }
                op_len = 0;
            }
            28 => {
                let Some(val) = read_u16_be(dict, i) else {
                    break;
                };
                i += 2;
                if op_len < operands.len() {
                    operands[op_len] = i64::from(val as i16);
                    op_len += 1;
                }
            }
            29 => {
                let Some(val) = read_u32_be(dict, i) else {
                    break;
                };
                i += 4;
                if op_len < operands.len() {
                    operands[op_len] = i64::from(val as i32);
                    op_len += 1;
                }
            }
            30 => {
                // Real number: nibble-packed until 0xF terminator.
                while let Some(&byte) = dict.get(i) {
                    i += 1;
                    if (byte >> 4) == 0xF || (byte & 0xF) == 0xF {
                        break;
                    }
                }
                if op_len < operands.len() {
                    operands[op_len] = 0;
                    op_len += 1;
                }
            }
            32..=246 => {
                if op_len < operands.len() {
                    operands[op_len] = i64::from(b0) - 139;
                    op_len += 1;
                }
            }
            247..=250 => {
                let Some(&b1) = dict.get(i) else {
                    break;
                };
                i += 1;
                if op_len < operands.len() {
                    operands[op_len] = (i64::from(b0) - 247) * 256 + i64::from(b1) + 108;
                    op_len += 1;
                }
            }
            251..=254 => {
                let Some(&b1) = dict.get(i) else {
                    break;
                };
                i += 1;
                if op_len < operands.len() {
                    operands[op_len] = -(i64::from(b0) - 251) * 256 - i64::from(b1) - 108;
                    op_len += 1;
                }
            }
            _ => break,
        }
    }

    out
}

fn validate_cff1_table(data: &[u8]) -> Result<(), FaceParsingError> {
    if data.len() < 4 || data[0] != 1 {
        return Ok(());
    }
    let header_size = usize::from(data[2]);
    let mut offset = header_size.max(4);
    if offset >= data.len() {
        return Ok(());
    }

    // Name INDEX (`skip_index`)
    let Some(_) = validate_cff_index(data, &mut offset, false)? else {
        return Ok(());
    };
    // Top DICT INDEX
    let Some(top_dict_idx) = validate_cff_index(data, &mut offset, false)? else {
        return Ok(());
    };
    let Some(top_dict_bytes) = top_dict_idx.entry(data, 0) else {
        return Ok(());
    };
    let top_dict = scan_cff_dict_offsets(top_dict_bytes);
    if top_dict.char_strings.unwrap_or(0) == 0 {
        return Ok(());
    }

    // String INDEX
    let Some(_) = validate_cff_index(data, &mut offset, false)? else {
        return Ok(());
    };
    // Global Subroutines INDEX
    let Some(_) = validate_cff_index(data, &mut offset, false)? else {
        return Ok(());
    };

    // CharStrings INDEX
    if let Some(mut cs_off) = top_dict.char_strings {
        if cs_off < data.len() {
            validate_cff_index(data, &mut cs_off, false)?;
        }
    }

    if top_dict.has_ros {
        if let Some(mut fd_off) = top_dict.fd_array {
            if fd_off < data.len() {
                if let Some(fd_idx) = validate_cff_index(data, &mut fd_off, false)? {
                    let mut seen_priv: Option<HashSet<(usize, usize)>> = None;
                    for i in 0..fd_idx.count {
                        let Some(fd_bytes) = fd_idx.entry(data, i) else {
                            continue;
                        };
                        let fd = scan_cff_dict_offsets(fd_bytes);
                        if let Some((start, end)) = fd.private_range {
                            if fd_idx.count > 1 {
                                let seen = seen_priv.get_or_insert_with(HashSet::new);
                                if !seen.insert((start, end)) {
                                    continue;
                                }
                            }
                            if let Some(priv_bytes) = data.get(start..end) {
                                let pdict = scan_cff_dict_offsets(priv_bytes);
                                if let Some(subr_rel) = pdict.local_subrs {
                                    if let Some(subr_start) = start.checked_add(subr_rel) {
                                        if let Some(subr_slice) = data.get(subr_start..) {
                                            let mut subr_off = 0usize;
                                            validate_cff_index(subr_slice, &mut subr_off, false)?;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    } else if let Some((start, end)) = top_dict.private_range {
        if let Some(priv_bytes) = data.get(start..end) {
            let pdict = scan_cff_dict_offsets(priv_bytes);
            if let Some(subr_rel) = pdict.local_subrs {
                if let Some(subr_start) = start.checked_add(subr_rel) {
                    if let Some(subr_slice) = data.get(subr_start..) {
                        let mut subr_off = 0usize;
                        validate_cff_index(subr_slice, &mut subr_off, false)?;
                    }
                }
            }
        }
    }

    Ok(())
}

fn validate_cff2_table(data: &[u8]) -> Result<(), FaceParsingError> {
    if data.len() < 5 || data[0] != 2 {
        return Ok(());
    }
    let header_size = usize::from(data[2]);
    let Some(top_dict_len) = read_u16_be(data, 3) else {
        return Ok(());
    };
    let top_dict_start = header_size.max(5);
    let Some(top_dict_end) = top_dict_start.checked_add(usize::from(top_dict_len)) else {
        return Ok(());
    };
    let Some(top_dict_bytes) = data.get(top_dict_start..top_dict_end) else {
        return Ok(());
    };
    let top_dict = scan_cff_dict_offsets(top_dict_bytes);

    // Global Subroutines INDEX
    let mut offset = top_dict_end;
    let Some(_) = validate_cff_index(data, &mut offset, true)? else {
        return Ok(());
    };

    // CharStrings INDEX
    if let Some(mut cs_off) = top_dict.char_strings {
        if cs_off < data.len() {
            validate_cff_index(data, &mut cs_off, true)?;
        }
    }

    // FDArray INDEX and Private DICT Local Subrs INDEX
    if let Some(mut fd_off) = top_dict.fd_array {
        if fd_off < data.len() {
            if let Some(fd_idx) = validate_cff_index(data, &mut fd_off, true)? {
                let mut seen_priv: Option<HashSet<(usize, usize)>> = None;
                for i in 0..fd_idx.count {
                    let Some(fd_bytes) = fd_idx.entry(data, i) else {
                        continue;
                    };
                    let fd = scan_cff_dict_offsets(fd_bytes);
                    if let Some((start, end)) = fd.private_range {
                        if fd_idx.count > 1 {
                            let seen = seen_priv.get_or_insert_with(HashSet::new);
                            if !seen.insert((start, end)) {
                                continue;
                            }
                        }
                        if let Some(priv_bytes) = data.get(start..end) {
                            let pdict = scan_cff_dict_offsets(priv_bytes);
                            if let Some(subr_rel) = pdict.local_subrs {
                                if let Some(subr_start) = start.checked_add(subr_rel) {
                                    if let Some(subr_slice) = data.get(subr_start..) {
                                        let mut subr_off = 0usize;
                                        validate_cff_index(subr_slice, &mut subr_off, true)?;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(())
}
