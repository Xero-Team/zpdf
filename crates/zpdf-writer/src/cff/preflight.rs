//! Bound Type 2 charstring expansion before CFF1 subsetting.

use super::{
    cff_index_entry, cff_integer, count_cff_index_entries, find_cff_table, next_dict_entry,
    read_bytes, skip_cff_index,
};
use subsetter::GlyphRemapper;

// Subsetter retains decompiled instructions for all selected glyphs at once.
// Bound their cumulative Type 2 source bytes, counting each call separately.
// 8 MiB comfortably accommodates large CJK documents (>20,000 distinct CFF1
// glyphs from fonts such as NotoSansCJK) while still capping adversarial
// subroutine bombs. Callers can adjust the budget via
// `DocumentBuilder::with_cff_subset_budget`.
pub(crate) const DEFAULT_MAX_EXPANDED_BYTES: usize = 8 * 1024 * 1024;

// Minimum metadata scan budget so small explicit charstring expansion budgets
// (e.g. unit tests or tight caller caps) still parse standard CFF DICTs.
const MIN_METADATA_BUDGET: usize = 1024 * 1024;

pub(super) fn subset_cff1(
    font: &[u8],
    remapper: &GlyphRemapper,
    mut remaining: usize,
) -> Option<Vec<u8>> {
    if remaining == 0 {
        return None;
    }
    let (offset, len) = find_cff_table(font)?;
    let cff = font.get(offset..offset.checked_add(len)?)?;
    let top_index = skip_cff_index(cff, usize::from(*cff.get(2)?))?;
    let strings = skip_cff_index(cff, top_index)?;
    let global_index = skip_cff_index(cff, strings)?;
    // Bound repeated metadata scans, including shared FD data and FDSelect
    // lookups, scaling with the caller's configured expansion budget so large
    // CID-keyed CJK subsets are not capped at an unrelated fixed ceiling.
    let mut metadata = remaining.max(MIN_METADATA_BUDGET);
    let top = Dict::parse(cff_index_entry(cff, top_index, 0)?, &mut metadata)?;
    let global = subrs(cff, global_index, &mut metadata)?;
    let chars = top.char_strings?;
    let glyph_count = count_cff_index_entries(cff, chars)?;
    let (fds, locals) = if top.cid {
        let array = top.fd_array?;
        let count = count_cff_index_entries(cff, array)?;
        // CID fonts select Private DICTs through FDArray. Do not accept an
        // ambiguous second source of local subroutines in the Top DICT.
        if top.private.is_some() || count > 255 {
            return None;
        }
        let mut locals = Vec::with_capacity(count);
        for fd in 0..count {
            let dict = Dict::parse(cff_index_entry(cff, array, fd)?, &mut metadata)?;
            locals.push(dict.local_subrs(cff, &mut metadata)?);
        }
        let fds = fd_select(
            cff.get(top.fd_select?..)?,
            glyph_count,
            remapper,
            &mut metadata,
        )?;
        (fds, locals)
    } else {
        (
            vec![0; glyph_count],
            vec![top.local_subrs(cff, &mut metadata)?],
        )
    };

    let mut state = CharString::default();
    for gid in remapper.remapped_gids().map(usize::from) {
        let local = locals.get(usize::from(*fds.get(gid)?))?;
        let glyph = cff_index_entry(cff, chars, gid)?;
        state.stack.clear();
        state.hints = 0;
        state.mask_bytes = 0;
        state.walk(glyph, global, local, &mut remaining, 1)?;
    }
    subsetter::subset(font, 0, remapper).ok()
}

#[derive(Default)]
struct Dict {
    char_strings: Option<usize>,
    private: Option<(usize, usize)>,
    subrs: Option<usize>,
    cid: bool,
    fd_array: Option<usize>,
    fd_select: Option<usize>,
}

impl Dict {
    fn parse(mut data: &[u8], work: &mut usize) -> Option<Self> {
        const ROS: u16 = 256 + 30;
        const FD_ARRAY: u16 = 256 + 36;
        const FD_SELECT: u16 = 256 + 37;
        *work = work.checked_sub(data.len())?;
        let mut dict = Self::default();
        let mut args = Vec::new();
        while !data.is_empty() {
            let key = next_dict_entry(&mut data, &mut args)?;
            // Decline duplicate offsets instead of guessing which value the
            // subsetter will follow. Escaped DICT operators use 256 + op.
            let slot = match key {
                17 => &mut dict.char_strings,
                18 => {
                    let [len, start] = *args.as_slice() else {
                        return None;
                    };
                    if dict.private.is_some() {
                        return None;
                    }
                    dict.private = Some((start.try_into().ok()?, len.try_into().ok()?));
                    continue;
                }
                19 => &mut dict.subrs,
                ROS => {
                    dict.cid = true;
                    continue;
                }
                FD_ARRAY => &mut dict.fd_array,
                FD_SELECT => &mut dict.fd_select,
                _ => continue,
            };
            let [offset] = *args.as_slice() else {
                return None;
            };
            if slot.replace(offset.try_into().ok()?).is_some() {
                return None;
            }
        }
        Some(dict)
    }

    fn local_subrs<'a>(&self, cff: &'a [u8], work: &mut usize) -> Option<&'a [u8]> {
        let Some((start, len)) = self.private else {
            return Some(&[]);
        };
        let private = Self::parse(cff.get(start..start.checked_add(len)?)?, work)?;
        match private.subrs {
            Some(offset) => subrs(cff, start.checked_add(offset)?, work),
            None => Some(&[]),
        }
    }
}

// Subsetter collects each subroutine INDEX before computing its bias. Check
// that iteration cannot stop early at an invalid offset and change that bias.
fn subrs<'a>(cff: &'a [u8], start: usize, work: &mut usize) -> Option<&'a [u8]> {
    let index = cff.get(start..skip_cff_index(cff, start)?)?;
    let count = count_cff_index_entries(index, 0)?;
    *work = work.checked_sub(count)?;
    for i in 0..count {
        cff_index_entry(index, 0, i)?;
    }
    Some(index)
}

// Materialize at most one byte per glyph for CFF1 FDSelect formats 0 and 3.
fn fd_select(
    mut data: &[u8],
    glyph_count: usize,
    remapper: &GlyphRemapper,
    work: &mut usize,
) -> Option<Vec<u8>> {
    match read_bytes::<1>(&mut data)?[0] {
        0 => Some(data.get(..glyph_count)?.to_vec()),
        3 => {
            let ranges = u16::from_be_bytes(read_bytes(&mut data)?);
            let mut fds = Vec::with_capacity(glyph_count);
            let mut start = u16::from_be_bytes(read_bytes(&mut data)?);
            for ordinal in 1..=ranges {
                let fd = read_bytes::<1>(&mut data)?[0];
                let end = u16::from_be_bytes(read_bytes(&mut data)?);
                if usize::from(start) != fds.len() || end <= start || usize::from(end) > glyph_count
                {
                    return None;
                }
                // For each kept glyph, subsetter scans from the first range
                // in both subset_charstrings and rewrite_fd_index.
                for gid in start..end {
                    if remapper.get(gid).is_some() {
                        *work = work.checked_sub(2 * usize::from(ordinal))?;
                    }
                }
                fds.resize(usize::from(end), fd);
                start = end;
            }
            (fds.len() == glyph_count).then_some(fds)
        }
        _ => None,
    }
}

#[derive(Default)]
struct CharString {
    stack: Vec<i32>,
    hints: u16,
    mask_bytes: usize,
}

impl CharString {
    // Track only the state needed to follow calls and skip hint masks.
    // endchar terminates the whole glyph, even inside a subroutine.
    fn walk(
        &mut self,
        mut code: &[u8],
        global: &[u8],
        local: &[u8],
        remaining: &mut usize,
        depth: u8,
    ) -> Option<bool> {
        if depth > 64 {
            return None;
        }
        *remaining = remaining.checked_sub(code.len().max(1))?;
        while let Some((&op, rest)) = code.split_first() {
            code = rest;
            match op {
                28 | 32..=255 => {
                    if self.stack.len() == 48 {
                        return None;
                    }
                    let value = if op == 255 {
                        let fixed = i32::from_be_bytes(read_bytes(&mut code)?);
                        // A fractional coordinate cannot serve as a call index.
                        if fixed & 0xffff == 0 {
                            fixed >> 16
                        } else {
                            i32::MIN
                        }
                    } else {
                        cff_integer(op, &mut code)?
                    };
                    self.stack.push(value);
                }
                10 | 29 => {
                    let index = if op == 10 { local } else { global };
                    let bias = match count_cff_index_entries(index, 0)? {
                        0..1240 => 107,
                        1240..33900 => 1131,
                        _ => 32768,
                    };
                    let id = usize::try_from(self.stack.pop()?.checked_add(bias)?).ok()?;
                    let callee = cff_index_entry(index, 0, id)?;
                    if self.walk(callee, global, local, remaining, depth + 1)? {
                        return Some(true);
                    }
                }
                11 => return Some(false),
                14 => return Some(true),
                1 | 3 | 18 | 19 | 20 | 23 => {
                    let mask = matches!(op, 19 | 20);
                    if !mask || self.mask_bytes == 0 {
                        self.hints = self.hints.checked_add(self.stack.len() as u16 / 2)?;
                        self.stack.clear();
                    }
                    if mask {
                        if self.mask_bytes == 0 {
                            self.mask_bytes = usize::from(self.hints.div_ceil(8));
                        }
                        code = code.get(self.mask_bytes..)?;
                    }
                }
                12 => {
                    // The subsetter supports only flex operators after escape.
                    if !matches!(read_bytes::<1>(&mut code)?[0], 34..=37) {
                        return None;
                    }
                    self.stack.clear();
                }
                4..=8 | 21 | 22 | 24..=27 | 30 | 31 => self.stack.clear(),
                _ => return None,
            }
        }
        Some(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Each glyph calls the same global subroutine,
    // which draws two lines by calling the local subroutine twice.
    fn subroutine_font(cid: bool) -> Vec<u8> {
        fn index(out: &mut Vec<u8>, entries: &[&[u8]]) {
            out.extend_from_slice(&(entries.len() as u16).to_be_bytes());
            if !entries.is_empty() {
                out.extend_from_slice(&[1, 1]);
                let mut end = 1;
                for entry in entries {
                    end += entry.len();
                    out.push(u8::try_from(end).unwrap());
                }
                for entry in entries {
                    out.extend_from_slice(entry);
                }
            }
        }
        let mut cff = vec![1, 0, 4, 1];
        index(&mut cff, &[b"Lines"]);
        let top = cff.len() + 5;
        if cid {
            // CharStrings, FDArray, FDSelect, ROS
            index(
                &mut cff,
                &[&[0, 17, 0, 12, 36, 0, 12, 37, 139, 139, 139, 12, 30]],
            );
        } else {
            index(&mut cff, &[&[0, 17, 141, 0, 18]]); // CharStrings, Private
        }
        index(&mut cff, &[]);
        index(&mut cff, &[&[32, 10, 32, 10, 11]]);
        cff[top] = 139 + cff.len() as u8;
        let glyph = [139, 139, 21, 32, 29, 14];
        index(&mut cff, &[&[14], &glyph, &glyph, &glyph]);
        if cid {
            cff[top + 5] = 139 + cff.len() as u8;
            // Format 3: .notdef uses FD 0, all other glyphs use FD 1.
            cff.extend_from_slice(&[3, 0, 2, 0, 0, 0, 0, 1, 1, 0, 4]);
            cff[top + 2] = 139 + cff.len() as u8;
            index(&mut cff, &[&[], &[141, 0, 18]]);
            let private = cff.len();
            cff[private - 2] = 139 + private as u8;
        } else {
            cff[top + 3] = 139 + cff.len() as u8;
        }
        cff.extend_from_slice(&[141, 19]); // Subrs at Private + 2
        index(&mut cff, &[&[149, 139, 5, 11]]);
        let base = include_bytes!("../../../zpdf-font/tests/fixtures/coverage-cid.otf");
        crate::subset::rebuild_sfnt(base, &[(*b"CFF ", cff)], false).unwrap()
    }

    #[test]
    fn expanded_bytes_are_charged_per_call_and_across_glyphs() {
        let font = subroutine_font(false);
        let mut remapper = GlyphRemapper::new();
        remapper.remap(1);
        // One byte for .notdef, then 6 + 5 + 2 * 4 bytes per glyph.
        assert!(subset_cff1(&font, &remapper, 20).is_some());
        assert!(subset_cff1(&font, &remapper, 19).is_none());
        remapper.remap(2);
        assert!(subset_cff1(&font, &remapper, 39).is_some());
        assert!(subset_cff1(&font, &remapper, 38).is_none());
        assert!(crate::cff::subset_cff(&font, &[0, 1, 2].into()).is_some());
    }

    #[test]
    fn cid_subroutines_use_the_selected_font_dict() {
        let font = subroutine_font(true);
        let mut remapper = GlyphRemapper::new();
        remapper.remap(2);
        assert!(subset_cff1(&font, &remapper, 20).is_some());
        assert!(subset_cff1(&font, &remapper, 19).is_none());
    }

    #[test]
    fn fd_select_charges_both_range_scans_for_selected_glyphs() {
        // Ranges 0..2, 2..5 and 5..6. Only .notdef, 1 and 5 are kept.
        let format3 = [3, 0, 3, 0, 0, 0, 0, 2, 1, 0, 5, 0, 0, 6];
        let mut kept = GlyphRemapper::new();
        kept.remap(1);
        kept.remap(5);
        let mut work = 2 * (1 + 1 + 3);
        assert_eq!(
            fd_select(&format3, 6, &kept, &mut work).unwrap(),
            [0, 0, 1, 1, 1, 0]
        );
        assert_eq!(work, 0);
        let mut short = 9;
        assert!(fd_select(&format3, 6, &kept, &mut short).is_none());
        // Format 0 uses direct indexing with no range scans.
        assert!(fd_select(&[0, 0, 0, 1, 1, 1, 0], 6, &kept, &mut work).is_some());
    }

    #[test]
    fn hint_mask_bytes_are_not_operators() {
        // The mask itself is 0x0e (endchar). The following call must count.
        let glyph = [139, 149, 1, 19, 14, 32, 29, 14];
        let global = [0, 1, 1, 1, 2, 11];
        let mut budget = glyph.len();
        assert_eq!(
            CharString::default().walk(&glyph, &global, &[], &mut budget, 1),
            None
        );
        let mut budget = glyph.len() + 1;
        assert_eq!(
            CharString::default().walk(&glyph, &global, &[], &mut budget, 1),
            Some(true)
        );
    }

    #[test]
    fn default_budget_exceeds_one_mib_for_large_cff1_expansion() {
        // Build a synthetic CFF1 font whose single glyph expands to >1 MiB via
        // nested global subroutines (depth 4: 8^4 = 4,096 leaves × ~260 B
        // ≈ 1.07 MiB), well above the old 1 MiB ceiling yet within the 8 MiB
        // default budget.
        fn index(out: &mut Vec<u8>, entries: &[&[u8]]) {
            out.extend_from_slice(&(entries.len() as u16).to_be_bytes());
            if entries.is_empty() {
                return;
            }
            let total: usize = entries.iter().map(|e| e.len()).sum();
            let off_size: u8 = if total < 0xff { 1 } else { 2 };
            out.push(off_size);
            let mut end = 1usize;
            let push_off = |out: &mut Vec<u8>, val: usize| {
                if off_size == 1 {
                    out.push(val as u8);
                } else {
                    out.extend_from_slice(&(val as u16).to_be_bytes());
                }
            };
            push_off(out, end);
            for entry in entries {
                end += entry.len();
                push_off(out, end);
            }
            for entry in entries {
                out.extend_from_slice(entry);
            }
        }
        fn push_int(out: &mut Vec<u8>, val: i32) {
            if (-107..=107).contains(&val) {
                out.push((val + 139) as u8);
            } else {
                out.push(28);
                out.extend_from_slice(&(val as i16).to_be_bytes());
            }
        }
        // Global subr 0 (leaf): 256-byte return body (84 × (0 0 rlineto) + return)
        let mut leaf = Vec::new();
        for _ in 0..84 {
            leaf.extend_from_slice(&[139, 139, 5]); // 0 0 rlineto
        }
        leaf.push(11); // return (253 bytes)
                       // Global subr 1: calls subr 0 (biased -107) 16 times -> ~4,080 B
        let mut lvl1 = Vec::new();
        for _ in 0..16 {
            push_int(&mut lvl1, -107);
            lvl1.push(29); // callgsubr
        }
        lvl1.push(11);
        // Global subr 2: calls subr 1 (biased -106) 16 times -> ~65,300 B
        let mut lvl2 = Vec::new();
        for _ in 0..16 {
            push_int(&mut lvl2, -106);
            lvl2.push(29);
        }
        lvl2.push(11);
        // Global subr 3: calls subr 2 (biased -105) 18 times -> ~1,175,000 B (>1 MiB)
        let mut lvl3 = Vec::new();
        for _ in 0..18 {
            push_int(&mut lvl3, -105);
            lvl3.push(29);
        }
        lvl3.push(11);

        let mut cff = vec![1, 0, 4, 1];
        index(&mut cff, &[b"BigCJK"]);
        // Top DICT with 3-byte placeholder for CharStrings offset (28 hi lo 17).
        let top_dict_start = cff.len() + 5;
        index(&mut cff, &[&[28, 0, 0, 17]]);
        index(&mut cff, &[]); // String INDEX
        index(&mut cff, &[&leaf, &lvl1, &lvl2, &lvl3]); // Global Subrs
        let charstrings_off = cff.len() as u16;
        cff[top_dict_start + 1..top_dict_start + 3].copy_from_slice(&charstrings_off.to_be_bytes());
        // Glyph 1: rmoveto(0,0), callgsubr(3 -> -104), endchar.
        let glyph1 = [139, 139, 21, 35, 29, 14];
        index(&mut cff, &[&[14], &glyph1]);

        let base = include_bytes!("../../../zpdf-font/tests/fixtures/coverage-cid.otf");
        let font = crate::subset::rebuild_sfnt(base, &[(*b"CFF ", cff)], false).unwrap();

        let mut remapper = GlyphRemapper::new();
        remapper.remap(1);

        assert!(
            subset_cff1(&font, &remapper, 0).is_none(),
            "zero budget must disable dense CFF1 subsetting"
        );
        assert!(
            subset_cff1(&font, &remapper, 1024 * 1024).is_none(),
            "old 1 MiB ceiling must reject >1 MiB expansion"
        );
        assert!(
            subset_cff1(&font, &remapper, DEFAULT_MAX_EXPANDED_BYTES).is_some(),
            "raised 8 MiB default budget must allow >1 MiB CFF1 expansion"
        );
    }
}
