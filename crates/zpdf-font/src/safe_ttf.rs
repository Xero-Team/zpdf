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
/// semantics) and verify no eagerly parsed table — or lazily queried table —
/// contains a `u32` count or offset that trips `ttf-parser`'s
/// `offset + len <= u32::MAX` assertion (or debug integer overflow).
fn validate_sfnt_tables_no_u32_overflow(
    data: &[u8],
    sfnt_offset: usize,
) -> Result<(), FaceParsingError> {
    let num_tables = read_u16_be(data, sfnt_offset + 4).ok_or(FaceParsingError::MalformedFont)?;
    let records_start = sfnt_offset + 12;

    let mut sbix: Option<&[u8]> = None;
    let mut colr: Option<&[u8]> = None;
    let mut cpal: Option<&[u8]> = None;
    let mut gdef: Option<&[u8]> = None;
    let mut gpos: Option<&[u8]> = None;
    let mut gsub: Option<&[u8]> = None;
    let mut hvar: Option<&[u8]> = None;
    let mut vvar: Option<&[u8]> = None;
    let mut mvar: Option<&[u8]> = None;
    let mut cff: Option<&[u8]> = None;
    let mut cff2: Option<&[u8]> = None;
    let mut cmap: Option<&[u8]> = None;
    let mut kern: Option<&[u8]> = None;
    let mut kerx: Option<&[u8]> = None;
    let mut morx: Option<&[u8]> = None;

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
            b"GDEF" => gdef = slice,
            b"GPOS" => gpos = slice,
            b"GSUB" => gsub = slice,
            b"HVAR" => hvar = slice,
            b"VVAR" => vvar = slice,
            b"MVAR" => mvar = slice,
            b"CFF " => cff = slice,
            b"CFF2" => cff2 = slice,
            b"cmap" => cmap = slice,
            b"kern" => kern = slice,
            b"kerx" => kerx = slice,
            b"morx" => morx = slice,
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
    if let Some(table) = gdef {
        validate_gdef_table(table)?;
    }
    if let Some(table) = gpos {
        validate_layout_feature_variations(table)?;
    }
    if let Some(table) = gsub {
        validate_layout_feature_variations(table)?;
    }
    if let Some(table) = hvar {
        validate_hvar_or_vvar_table(table)?;
    }
    if let Some(table) = vvar {
        validate_hvar_or_vvar_table(table)?;
    }
    if let Some(table) = mvar {
        validate_mvar_table(table)?;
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
    if let Some(table) = kern {
        validate_kern_table(table)?;
    }
    if let Some(table) = kerx {
        validate_kerx_table(table)?;
    }
    if let Some(table) = morx {
        validate_morx_table(table)?;
    }

    Ok(())
}

/// `ttf-parser/src/var_store.rs:45, 97-102`: `ItemVariationStore::parse` calls
/// `regions_s.advance(region_list_offset)` before `regions_s.read::<u16>()`,
/// which trips `offset + 2 <= u32::MAX` when `base_offset + region_list_offset`
/// exceeds `u32::MAX - 2`. `parse_delta` also computes
/// `word_delta_count + region_index_count` / `* 2` without overflow checks and
/// `s.advance(inner_index * delta_set_len)` before reading deltas.
fn validate_item_variation_store(data: &[u8], base_offset: usize) -> Result<(), FaceParsingError> {
    if base_offset > data.len() {
        return Ok(());
    }
    let Some(format) = read_u16_be(data, base_offset) else {
        return Ok(());
    };
    if format != 1 {
        return Ok(());
    }
    let Some(region_list_offset) = read_u32_be(data, base_offset + 2) else {
        return Ok(());
    };
    let Some(count) = read_u16_be(data, base_offset + 6) else {
        return Ok(());
    };
    let offsets_start = base_offset + 8;
    let offsets_len = usize::from(count) * 4;
    let Some(offsets_end) = offsets_start.checked_add(offsets_len) else {
        return Ok(());
    };
    if offsets_end > data.len() {
        return Ok(());
    }

    if overflows_u32_read(base_offset, u64::from(region_list_offset).saturating_add(2)) {
        return Err(FaceParsingError::MalformedFont);
    }

    let store_data = &data[base_offset..];
    let mut seen_sub: Option<HashSet<usize>> = None;
    for i in 0..usize::from(count) {
        let Some(sub_off) = read_u32_be(data, offsets_start + i * 4) else {
            continue;
        };
        let sub_off = sub_off as usize;
        if count > 1 {
            let seen = seen_sub.get_or_insert_with(HashSet::new);
            if !seen.insert(sub_off) {
                continue;
            }
        }
        let Some(sub) = store_data.get(sub_off..) else {
            continue;
        };
        let (Some(item_count), Some(raw_word_delta_count), Some(region_index_count)) = (
            read_u16_be(sub, 0),
            read_u16_be(sub, 2),
            read_u16_be(sub, 4),
        ) else {
            continue;
        };
        let Some(region_indices_end) = 6usize.checked_add(usize::from(region_index_count) * 2)
        else {
            continue;
        };
        if region_indices_end > sub.len() {
            continue;
        }
        let has_long_words = (raw_word_delta_count & 0x8000) != 0;
        let word_delta_count = raw_word_delta_count & 0x7FFF;
        let Some(mut delta_set_len) = word_delta_count.checked_add(region_index_count) else {
            return Err(FaceParsingError::MalformedFont);
        };
        if has_long_words {
            let Some(doubled) = delta_set_len.checked_mul(2) else {
                return Err(FaceParsingError::MalformedFont);
            };
            delta_set_len = doubled;
        }
        if item_count > 0 {
            let max_advance = u64::from(item_count - 1) * u64::from(delta_set_len);
            let read_base = sub_off.saturating_add(region_indices_end);
            if overflows_u32_read(read_base, max_advance.saturating_add(4)) {
                return Err(FaceParsingError::MalformedFont);
            }
        }
    }

    Ok(())
}

/// `ttf-parser/src/delta_set.rs:39`: `DeltaSetIndexMap::map` advances by
/// `entry_size * index` where `index` is clamped to `map_count - 1` (`u32`).
fn validate_delta_set_index_map(data: &[u8]) -> Result<(), FaceParsingError> {
    let (Some(&format), Some(&entry_format)) = (data.first(), data.get(1)) else {
        return Ok(());
    };
    if format == 0 {
        return Ok(());
    }
    let Some(map_count) = read_u32_be(data, 2) else {
        return Ok(());
    };
    if map_count == 0 {
        return Ok(());
    }
    let entry_size = u64::from(((entry_format >> 4) & 3) + 1);
    let max_advance = u64::from(map_count - 1) * entry_size;
    if overflows_u32_read(6, max_advance.saturating_add(entry_size)) {
        return Err(FaceParsingError::MalformedFont);
    }
    Ok(())
}

/// `ttf-parser/src/tables/gdef.rs:97`: GDEF v1.3 `ItemVariationStore::parse`.
fn validate_gdef_table(data: &[u8]) -> Result<(), FaceParsingError> {
    if read_u32_be(data, 0) != Some(0x0001_0003) {
        return Ok(());
    }
    let Some(var_store_off) = read_u32_be(data, 14).filter(|&o| o != 0) else {
        return Ok(());
    };
    if let Some(sub) = data.get(var_store_off as usize..) {
        validate_item_variation_store(sub, 0)?;
    }
    Ok(())
}

/// `ttf-parser/src/tables/hvar.rs:32` / `vvar.rs:33`: `ItemVariationStore::parse`
/// via `Stream::new_at(data, variation_store_offset)`.
pub(crate) fn validate_hvar_or_vvar_table(data: &[u8]) -> Result<(), FaceParsingError> {
    if read_u32_be(data, 0) != Some(0x0001_0000) {
        return Ok(());
    }
    let Some(var_store_off) = read_u32_be(data, 4) else {
        return Ok(());
    };
    validate_item_variation_store(data, var_store_off as usize)
}

/// `ttf-parser/src/tables/mvar.rs:61`: `ItemVariationStore::parse` via
/// `Stream::new_at(data, var_store_offset)`.
fn validate_mvar_table(data: &[u8]) -> Result<(), FaceParsingError> {
    if read_u32_be(data, 0) != Some(0x0001_0000) {
        return Ok(());
    }
    if read_u16_be(data, 6) != Some(8) {
        return Ok(());
    }
    let Some(count) = read_u16_be(data, 8).filter(|&c| c != 0) else {
        return Ok(());
    };
    let Some(var_store_off) = read_u16_be(data, 10).filter(|&o| o != 0) else {
        return Ok(());
    };
    let records_end = 12usize + usize::from(count) * 8;
    if records_end > data.len() {
        return Ok(());
    }
    validate_item_variation_store(data, usize::from(var_store_off))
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

/// `ttf-parser/src/tables/colr.rs:782, 789, 800, 809, 818`: COLR v1
/// `read_array32`, `ItemVariationStore::parse`, and `DeltaSetIndexMap`.
fn validate_colr_table(data: &[u8]) -> Result<(), FaceParsingError> {
    if read_u16_be(data, 0) != Some(1) {
        return Ok(());
    }
    let Some(base_paints_off) = read_u32_be(data, 14) else {
        return Ok(());
    };
    let layer_list_off = read_u32_be(data, 18).unwrap_or(0);
    let clip_list_off = read_u32_be(data, 22).unwrap_or(0);
    let var_index_map_off = read_u32_be(data, 26).unwrap_or(0);
    let item_variation_off = read_u32_be(data, 30).unwrap_or(0);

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

    if item_variation_off != 0 {
        if let Some(item_var_data) = data.get(item_variation_off as usize..) {
            validate_item_variation_store(item_var_data, 0)?;
        }
    }

    if var_index_map_off != 0 {
        if let Some(var_map_data) = data.get(var_index_map_off as usize..) {
            validate_delta_set_index_map(var_map_data)?;
        }
    }

    Ok(())
}

/// `ttf-parser/src/tables/kern.rs:231`: AAT `kern` subtable `read_bytes(table_len - 8)`.
fn validate_kern_table(data: &[u8]) -> Result<(), FaceParsingError> {
    let Some(version) = read_u16_be(data, 0) else {
        return Ok(());
    };
    if version == 0 {
        return Ok(());
    }
    let Some(count) = read_u32_be(data, 4) else {
        return Ok(());
    };
    let Some(sub_data) = data.get(8..) else {
        return Ok(());
    };
    let mut pos = 0usize;
    for _ in 0..count {
        if pos >= sub_data.len() {
            break;
        }
        let Some(table_len) = read_u32_be(sub_data, pos) else {
            break;
        };
        let Some(&format_id) = sub_data.get(pos + 5) else {
            break;
        };
        if format_id > 3 {
            break;
        }
        let Some(data_len) = table_len.checked_sub(8) else {
            break;
        };
        if overflows_u32_read(pos + 8, u64::from(data_len)) {
            return Err(FaceParsingError::MalformedFont);
        }
        let Some(next) = (pos + 8).checked_add(data_len as usize) else {
            return Err(FaceParsingError::MalformedFont);
        };
        if next > sub_data.len() {
            break;
        }
        pos = next;
    }
    Ok(())
}

/// `ttf-parser/src/tables/kerx.rs:33, 437`: `kerx` subtable `read_bytes` and
/// Format 0 `read_array32::<KerningPair>`.
fn validate_kerx_table(data: &[u8]) -> Result<(), FaceParsingError> {
    let Some(count) = read_u32_be(data, 4) else {
        return Ok(());
    };
    let Some(sub_data) = data.get(8..) else {
        return Ok(());
    };
    let mut pos = 0usize;
    for _ in 0..count {
        if pos >= sub_data.len() {
            break;
        }
        let Some(table_len) = read_u32_be(sub_data, pos) else {
            break;
        };
        let Some(&raw_format) = sub_data.get(pos + 7) else {
            break;
        };
        if read_u32_be(sub_data, pos + 8).is_none() {
            break;
        }
        let Some(data_len) = table_len.checked_sub(12) else {
            break;
        };
        if overflows_u32_read(pos + 12, u64::from(data_len)) {
            return Err(FaceParsingError::MalformedFont);
        }
        let Some(next) = (pos + 12).checked_add(data_len as usize) else {
            return Err(FaceParsingError::MalformedFont);
        };
        let Some(sub) = sub_data.get(pos + 12..next) else {
            break;
        };
        if raw_format == 0 {
            if let Some(num_pairs) = read_u32_be(sub, 0) {
                // KerningPair::SIZE == 6, header == 16
                if overflows_u32_read(16, u64::from(num_pairs) * 6) {
                    return Err(FaceParsingError::MalformedFont);
                }
            }
        }
        pos = next;
    }
    Ok(())
}

/// `ttf-parser/src/tables/morx.rs:302, 424, 431`: `morx` chain
/// `read_array32::<Feature>` and chain/subtable `read_bytes`.
fn validate_morx_table(data: &[u8]) -> Result<(), FaceParsingError> {
    let Some(count) = read_u32_be(data, 4) else {
        return Ok(());
    };
    let Some(chains_data) = data.get(8..) else {
        return Ok(());
    };
    let mut pos = 0usize;
    for _ in 0..count {
        if pos >= chains_data.len() {
            break;
        }
        let (Some(len), Some(features_count), Some(subtables_count)) = (
            read_u32_be(chains_data, pos + 4),
            read_u32_be(chains_data, pos + 8),
            read_u32_be(chains_data, pos + 12),
        ) else {
            break;
        };
        // Feature::SIZE == 12
        let feat_bytes = u64::from(features_count) * 12;
        if overflows_u32_read(pos + 16, feat_bytes) {
            return Err(FaceParsingError::MalformedFont);
        }
        let Some(after_feat) = (pos + 16).checked_add(feat_bytes as usize) else {
            return Err(FaceParsingError::MalformedFont);
        };
        if after_feat > chains_data.len() {
            break;
        }
        let Some(sub_len) = u64::from(len)
            .checked_sub(16)
            .and_then(|v| v.checked_sub(feat_bytes))
        else {
            break;
        };
        if overflows_u32_read(after_feat, sub_len) {
            return Err(FaceParsingError::MalformedFont);
        }
        let Some(next) = after_feat.checked_add(sub_len as usize) else {
            return Err(FaceParsingError::MalformedFont);
        };
        let Some(sub_data) = chains_data.get(after_feat..next) else {
            break;
        };
        let mut spos = 0usize;
        for _ in 0..subtables_count {
            if spos >= sub_data.len() {
                break;
            }
            let Some(slen) = read_u32_be(sub_data, spos) else {
                break;
            };
            if read_u32_be(sub_data, spos + 8).is_none() {
                break;
            }
            let Some(dlen) = slen.checked_sub(12) else {
                break;
            };
            if overflows_u32_read(spos + 12, u64::from(dlen)) {
                return Err(FaceParsingError::MalformedFont);
            }
            let Some(snext) = (spos + 12).checked_add(dlen as usize) else {
                return Err(FaceParsingError::MalformedFont);
            };
            if snext > sub_data.len() {
                break;
            }
            spos = snext;
        }
        pos = next;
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
    data_end: usize,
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
        table.get(self.data_start..self.data_end)?.get(start..end)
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
            data_end: *offset,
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
            data_end: offsets_end,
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
        data_end,
    }))
}

#[derive(Default)]
struct CffDictOffsets {
    char_strings: Option<usize>,
    private_ranges: Vec<(usize, usize)>,
    fd_array: Option<usize>,
    variation_store: Option<usize>,
    local_subrs: Vec<usize>,
    has_ros: bool,
}

/// Exact mirror of `ttf-parser/src/tables/cff/dict.rs::is_dict_one_byte_op`.
///
/// Crucially includes reserved bytes `22..=27`, `31`, and `255` as one-byte
/// operators so a reserved byte never causes our scanner to abort early while
/// `ttf-parser`'s `DictionaryParser` keeps scanning past it.
#[inline]
fn is_cff_dict_one_byte_op(b: u8) -> bool {
    matches!(b, 0..=27 | 31 | 255)
}

/// Exact mirror of `ttf-parser/src/tables/cff/dict.rs::skip_number`.
fn skip_cff_dict_number(b0: u8, data: &[u8], offset: &mut usize) -> bool {
    match b0 {
        28 => *offset = offset.saturating_add(2),
        29 => *offset = offset.saturating_add(4),
        30 => {
            while let Some(&b1) = data.get(*offset) {
                *offset += 1;
                if (b1 >> 4) == 0xF || (b1 & 0xF) == 0xF {
                    break;
                }
            }
        }
        32..=246 => {}
        247..=254 => *offset = offset.saturating_add(1),
        _ => return false,
    }
    true
}

/// Exact mirror of `ttf-parser/src/tables/cff/dict.rs::parse_float`.
fn parse_cff_dict_float(data: &[u8], offset: &mut usize) -> Option<f64> {
    const FLOAT_STACK_LEN: usize = 64;
    let mut buf = [0u8; FLOAT_STACK_LEN];
    let mut idx = 0usize;

    let push_nibble =
        |nibble: u8, idx: &mut usize, buf: &mut [u8; FLOAT_STACK_LEN]| -> Option<()> {
            if *idx == FLOAT_STACK_LEN {
                return None;
            }
            match nibble {
                0..=9 => {
                    buf[*idx] = b'0' + nibble;
                    *idx += 1;
                }
                10 => {
                    buf[*idx] = b'.';
                    *idx += 1;
                }
                11 => {
                    buf[*idx] = b'E';
                    *idx += 1;
                }
                12 => {
                    if *idx + 1 == FLOAT_STACK_LEN {
                        return None;
                    }
                    buf[*idx] = b'E';
                    buf[*idx + 1] = b'-';
                    *idx += 2;
                }
                14 => {
                    buf[*idx] = b'-';
                    *idx += 1;
                }
                _ => return None,
            }
            Some(())
        };

    loop {
        let &b1 = data.get(*offset)?;
        *offset += 1;
        let nibble1 = b1 >> 4;
        let nibble2 = b1 & 0xF;
        if nibble1 == 0xF {
            break;
        }
        push_nibble(nibble1, &mut idx, &mut buf)?;
        if nibble2 == 0xF {
            break;
        }
        push_nibble(nibble2, &mut idx, &mut buf)?;
    }

    core::str::from_utf8(&buf[..idx]).ok()?.parse().ok()
}

/// Exact mirror of `ttf-parser/src/tables/cff/dict.rs::parse_number`.
fn parse_cff_dict_number(b0: u8, data: &[u8], offset: &mut usize) -> Option<f64> {
    match b0 {
        28 => {
            let n = read_u16_be(data, *offset)? as i16;
            *offset += 2;
            Some(f64::from(n))
        }
        29 => {
            let n = read_u32_be(data, *offset)? as i32;
            *offset += 4;
            Some(f64::from(n))
        }
        30 => parse_cff_dict_float(data, offset),
        32..=246 => Some(f64::from(i32::from(b0) - 139)),
        247..=250 => {
            let b1 = i32::from(*data.get(*offset)?);
            *offset += 1;
            Some(f64::from((i32::from(b0) - 247) * 256 + b1 + 108))
        }
        251..=254 => {
            let b1 = i32::from(*data.get(*offset)?);
            *offset += 1;
            Some(f64::from(-(i32::from(b0) - 251) * 256 - b1 - 108))
        }
        _ => None,
    }
}

/// Exact mirror of `ttf-parser/src/tables/cff/dict.rs::DictionaryParser::parse_operands`.
fn parse_cff_dict_operands(dict: &[u8], start: usize, operands: &mut [f64]) -> Option<usize> {
    let mut pos = start;
    let mut len = 0usize;
    while pos < dict.len() {
        let b = dict[pos];
        pos += 1;
        if is_cff_dict_one_byte_op(b) {
            break;
        }
        let val = parse_cff_dict_number(b, dict, &mut pos)?;
        operands[len] = val;
        len += 1;
        if len >= operands.len() {
            break;
        }
    }
    Some(len)
}

/// CFF1/CFF2 DICT scanner matching `ttf-parser`'s `DictionaryParser` operator
/// framing, reserved-byte handling, float-to-offset conversion, and operand
/// stack limits (48 for CFF1, 513 for CFF2).
///
/// Records every valid Private DICT range (operator 18) and Local Subrs offset
/// (operator 19) so both first-wins (`parse_font_dict`, CFF2 `parse_private_dict`)
/// and last-wins (`parse_top_dict`, CFF1 `parse_private_dict`) callers are covered.
/// Returns `None` only when `ttf-parser`'s `parse_top_dict` itself returns `None`
/// (invalid `CHAR_STRINGS_OFFSET` operand when `is_top_dict == true`).
fn scan_cff_dict_offsets(dict: &[u8], is_cff2: bool, is_top_dict: bool) -> Option<CffDictOffsets> {
    let mut out = CffDictOffsets::default();
    let mut operands_buf = [0.0f64; 513];
    let max_operands = if is_cff2 { 513 } else { 48 };
    let operands = &mut operands_buf[..max_operands];
    let mut offset = 0usize;

    while offset < dict.len() {
        let operands_offset = offset;
        let mut op_found: Option<u16> = None;

        while offset < dict.len() {
            let b = dict[offset];
            offset += 1;
            if is_cff_dict_one_byte_op(b) {
                let mut operator = u16::from(b);
                if b == 12 {
                    let Some(&b1) = dict.get(offset) else {
                        break;
                    };
                    offset += 1;
                    operator = 1200 + u16::from(b1);
                }
                op_found = Some(operator);
                break;
            } else if !skip_cff_dict_number(b, dict, &mut offset) {
                break;
            }
        }

        let Some(op) = op_found else {
            break;
        };

        let parse_offset = |operands: &mut [f64]| -> Option<usize> {
            let n = parse_cff_dict_operands(dict, operands_offset, operands)?;
            if n == 1 {
                usize::try_from(operands[0] as i32).ok()
            } else {
                None
            }
        };

        match op {
            17 => {
                if is_top_dict {
                    out.char_strings = Some(parse_offset(operands)?);
                }
            }
            18 => {
                if let Some(n) = parse_cff_dict_operands(dict, operands_offset, operands) {
                    if n == 2 {
                        if let (Ok(len), Ok(start)) = (
                            usize::try_from(operands[0] as i32),
                            usize::try_from(operands[1] as i32),
                        ) {
                            if let Some(end) = start.checked_add(len) {
                                out.private_ranges.push((start, end));
                            }
                        }
                    }
                }
            }
            19 => {
                if let Some(subr) = parse_offset(operands) {
                    out.local_subrs.push(subr);
                }
            }
            24 if is_cff2 => {
                out.variation_store = parse_offset(operands);
            }
            1230 => out.has_ros = true,
            1236 => {
                out.fd_array = parse_offset(operands);
            }
            _ => {}
        }
    }

    Some(out)
}

fn validate_cff_private_subrs(
    data: &[u8],
    range: (usize, usize),
    is_cff2: bool,
    seen_priv: &mut Option<HashSet<(usize, usize)>>,
) -> Result<(), FaceParsingError> {
    let (start, end) = range;
    if let Some(seen) = seen_priv.as_mut() {
        if !seen.insert((start, end)) {
            return Ok(());
        }
    }
    let Some(priv_bytes) = data.get(start..end) else {
        return Ok(());
    };
    let Some(pdict) = scan_cff_dict_offsets(priv_bytes, is_cff2, false) else {
        return Ok(());
    };
    let mut seen_subr = (pdict.local_subrs.len() > 1).then(HashSet::new);
    for subr_rel in pdict.local_subrs {
        if let Some(subr_start) = start.checked_add(subr_rel) {
            if let Some(seen) = seen_subr.as_mut() {
                if !seen.insert(subr_start) {
                    continue;
                }
            }
            if let Some(subr_slice) = data.get(subr_start..) {
                let mut subr_off = 0usize;
                validate_cff_index(subr_slice, &mut subr_off, is_cff2)?;
            }
        }
    }
    Ok(())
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
    let Some(top_dict) = scan_cff_dict_offsets(top_dict_bytes, false, true) else {
        return Ok(());
    };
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
                    let mut seen_priv = (fd_idx.count > 1).then(HashSet::new);
                    for i in 0..fd_idx.count {
                        let Some(fd_bytes) = fd_idx.entry(data, i) else {
                            continue;
                        };
                        let Some(fd) = scan_cff_dict_offsets(fd_bytes, false, false) else {
                            continue;
                        };
                        for range in fd.private_ranges {
                            validate_cff_private_subrs(data, range, false, &mut seen_priv)?;
                        }
                    }
                }
            }
        }
    } else {
        let mut seen_priv = (top_dict.private_ranges.len() > 1).then(HashSet::new);
        for range in top_dict.private_ranges {
            validate_cff_private_subrs(data, range, false, &mut seen_priv)?;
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
    let Some(top_dict) = scan_cff_dict_offsets(top_dict_bytes, true, true) else {
        return Ok(());
    };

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

    // ItemVariationStore (preceded by a 2-byte length field)
    if let Some(var_off) = top_dict.variation_store {
        if let Some(store_off) = var_off.checked_add(2) {
            if store_off <= data.len() {
                validate_item_variation_store(data, store_off)?;
            }
        }
    }

    // FDArray INDEX and Private DICT Local Subrs INDEX
    if let Some(mut fd_off) = top_dict.fd_array {
        if fd_off < data.len() {
            if let Some(fd_idx) = validate_cff_index(data, &mut fd_off, true)? {
                let mut seen_priv = (fd_idx.count > 1).then(HashSet::new);
                for i in 0..fd_idx.count {
                    let Some(fd_bytes) = fd_idx.entry(data, i) else {
                        continue;
                    };
                    let Some(fd) = scan_cff_dict_offsets(fd_bytes, true, false) else {
                        continue;
                    };
                    for range in fd.private_ranges {
                        validate_cff_private_subrs(data, range, true, &mut seen_priv)?;
                    }
                }
            }
        }
    }

    Ok(())
}
