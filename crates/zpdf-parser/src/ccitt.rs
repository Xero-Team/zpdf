//! CCITTFaxDecode — ITU-T T.4 (Group 3) and T.6 (Group 4) fax decoding.
//!
//! Pure Rust, zero deps. Decodes the bi-level fax stream into packed 1-bit rows
//! (MSB-first, `ceil(columns/8)` bytes per row) following the PDF sample
//! convention controlled by `/BlackIs1`: by default (false) a **black** pixel is
//! sample value 0 and **white** is 1.
//!
//! Supports `/K < 0` (pure 2-D, Group 4), `/K == 0` (pure 1-D, Group 3), and
//! `/K > 0` (mixed 1-D/2-D, Group 3) with `/EncodedByteAlign`. EOL codes are
//! tolerated and skipped.

use zpdf_core::{Error, PdfDict, Result};

use crate::filters::DecodeBudget;

/// Parsed `/DecodeParms` for a CCITTFaxDecode filter (ISO 32000-1 Table 11).
#[derive(Clone, Copy, Debug)]
pub struct CcittParams {
    pub k: i64,
    pub columns: usize,
    pub rows: usize, // 0 = unknown → decode until RTC/EOFB or input exhaustion
    pub black_is_1: bool,
    pub byte_align: bool,
    pub end_of_line: bool,
    pub end_of_block: bool,
    /// Optional explicit `/DamagedRowsBeforeError` cap (ISO 32000-1 Table 11).
    /// Applies only when `end_of_line` is `true` and `k >= 0`. When `None`
    /// (absent from `/DecodeParms`), damaged Group 3 rows resync leniently at
    /// the next EOL.
    pub damaged_rows_before_error: Option<usize>,
}

impl Default for CcittParams {
    fn default() -> Self {
        Self {
            k: 0,
            columns: 1728,
            rows: 0,
            black_is_1: false,
            byte_align: false,
            end_of_line: false,
            end_of_block: true,
            damaged_rows_before_error: None,
        }
    }
}

impl CcittParams {
    pub fn from_dict(params: Option<&PdfDict>) -> Self {
        let g =
            |key: &str, default: i64| params.and_then(|p| p.get_i64(key).ok()).unwrap_or(default);
        let b = |key: &str, default: bool| {
            params
                .and_then(|p| match p.get(key) {
                    Some(zpdf_core::PdfObject::Bool(v)) => Some(*v),
                    _ => None,
                })
                .unwrap_or(default)
        };
        let damaged_rows_before_error = params
            .and_then(|p| p.get_i64("DamagedRowsBeforeError").ok())
            .map(|v| v.max(0) as usize);
        CcittParams {
            k: g("K", 0),
            columns: g("Columns", 1728).max(1) as usize,
            rows: g("Rows", 0).max(0) as usize,
            black_is_1: b("BlackIs1", false),
            byte_align: b("EncodedByteAlign", false),
            end_of_line: b("EndOfLine", false),
            end_of_block: b("EndOfBlock", true),
            damaged_rows_before_error,
        }
    }
}

/// Decode a CCITTFax stream into packed 1-bpp rows.
///
/// M1 Fix: Now tracks cumulative budget to prevent decompression bombs where
/// a tiny CCITT stream expands to hundreds of MiB. The existing MAX_OUTPUT
/// heuristic (256 MiB) is replaced by explicit budget reservation.
pub fn decode(data: &[u8], params: &CcittParams, budget: &mut DecodeBudget) -> Result<Vec<u8>> {
    let columns = params.columns;
    if columns == 0 || columns > 1 << 20 {
        return Err(Error::StreamDecode(format!(
            "CCITTFaxDecode: implausible /Columns {columns}"
        )));
    }
    let row_bytes = columns.div_ceil(8);

    // M1 Fix: Use budget system instead of hardcoded MAX_OUTPUT. Honour an
    // explicit /Rows; otherwise bound by the input size (each decoded row
    // consumes at least one bit).
    let max_rows = if params.rows > 0 {
        params.rows
    } else {
        data.len().saturating_mul(8).max(1)
    };

    let mut reader = BitReader::new(data);
    let mut out: Vec<u8> = Vec::new();
    // The reference line above row 0 is imaginary all-white: no changing
    // elements, so both b1/b2 lookups fall through to `columns`.
    let mut reference: Vec<usize> = vec![columns, columns];

    if params.k < 0 {
        decode_group4(
            &mut reader,
            params,
            columns,
            row_bytes,
            max_rows,
            &mut reference,
            &mut out,
            budget,
        )?;
    } else {
        decode_group3(
            &mut reader,
            params,
            columns,
            row_bytes,
            max_rows,
            &mut reference,
            &mut out,
            budget,
        )?;
    }

    Ok(out)
}

/// Keep complete black runs and leave the rest of a damaged row white.
fn pad_partial_row_white(mut changes: Vec<usize>) -> Vec<usize> {
    if !changes.len().is_multiple_of(2) {
        // A duplicate transition would still be visible to the next b1 lookup.
        changes.pop();
    }
    changes
}

/// Group 4 (T.6, `/K < 0`) decoder with explicit EOFB (2×EOL) and optional EOL
/// tolerance (ISO 32000-1 §7.4.6). Reference: `hayro-ccitt` `src/group4.rs`.
#[allow(clippy::too_many_arguments)]
fn decode_group4(
    reader: &mut BitReader,
    params: &CcittParams,
    columns: usize,
    row_bytes: usize,
    max_rows: usize,
    reference: &mut Vec<usize>,
    out: &mut Vec<u8>,
    budget: &mut DecodeBudget,
) -> Result<()> {
    let mut row_index = 0usize;
    while row_index < max_rows {
        // Group 4 does not require EOLs, but PDF allows them and signals EOFB
        // with two consecutive EOLs (T.6 §2.4.1.1). Cap at 2 when EndOfBlock is
        // true so trailing bytes after EOFB are not over-consumed.
        let eol_count = if params.end_of_block {
            reader.read_eols(2)
        } else {
            reader.read_eol_if_available()
        };
        if params.end_of_block && eol_count >= 2 {
            break;
        }
        if reader.is_exhausted() || reader.zero_run().1.is_none() {
            break;
        }

        let Ok(changes) = decode_row_2d(reader, reference, columns, false) else {
            break;
        };

        budget.reserve(row_bytes as u64)?;
        let mut row = vec![0u8; row_bytes];
        emit_row(&changes, columns, params.black_is_1, &mut row);
        out.extend_from_slice(&row);

        *reference = changes;
        reference.push(columns);
        reference.push(columns);
        row_index += 1;

        if params.byte_align {
            reader.align_to_byte();
        }
    }
    Ok(())
}

/// Look ahead on a copy so a short sequence leaves the next row intact.
/// In mixed mode each of the six EOLs needs a 1 tag (T.4 §4.2.4).
fn group3_rtc(mut reader: BitReader<'_>, mixed: bool) -> bool {
    (0..6).all(|_| reader.read_eols(1) == 1 && (!mixed || reader.read_bit() == Some(1)))
}

/// Commit only a complete row. On failure the cursor still points at the
/// line start so resync can find an EOL partially consumed by a failed code.
/// A speculative row must fit exactly, without the usual overrun clipping.
fn decode_group3_row(
    reader: &mut BitReader,
    params: &CcittParams,
    reference: &[usize],
    probe: bool,
) -> std::result::Result<Vec<usize>, Vec<usize>> {
    let mut next = *reader;
    let changes = if params.k > 0 && next.read_bit() == Some(0) {
        decode_row_2d(&mut next, reference, params.columns, probe)?
    } else {
        decode_row_1d(&mut next, params.columns, probe)?
    };
    *reader = next;
    Ok(changes)
}

/// Group 3 (T.4, `/K >= 0`) 1-D and mixed 1-D/2-D decoder with damaged-row
/// EOL resync, RTC (6×EOL) handling, `/DamagedRowsBeforeError`, and
/// `/EncodedByteAlign` + EOL compatibility. Reference: `hayro-ccitt` `src/group3.rs`.
#[allow(clippy::too_many_arguments)]
fn decode_group3(
    reader: &mut BitReader,
    params: &CcittParams,
    columns: usize,
    row_bytes: usize,
    max_rows: usize,
    reference: &mut Vec<usize>,
    out: &mut Vec<u8>,
    budget: &mut DecodeBudget,
) -> Result<()> {
    let is_2d_stream = params.k > 0;
    let damage_limit = params
        .damaged_rows_before_error
        .filter(|_| params.end_of_line);
    let mut seek_eol = params.end_of_line;
    let mut damaged_rows = 0usize;
    let mut previous_damaged = false;

    for row_index in 0..max_rows {
        // Inspect just the first marker. Padding and the start of a valid
        // aligned row can look like an extra EOL immediately before RTC.
        let mut boundary = *reader;
        let mut has_eol = reader.read_eols(1) != 0;
        if !has_eol && row_index > 0 && seek_eol {
            // Required framing allows trailing overrun bits. Stop searching
            // once we know there are no more markers in this suffix.
            seek_eol = reader.skip_to_eol();
            boundary = *reader;
            has_eol = seek_eol && reader.read_eols(1) != 0;
        }
        let mut aligned = boundary;
        let mut aligned_row = None;
        if has_eol && params.byte_align && !params.end_of_line && !previous_damaged {
            aligned.align_to_byte();
            if reader.bit - aligned.bit < 12 {
                aligned_row = decode_group3_row(&mut aligned, params, reference, true).ok();
            }
        }
        // A candidate may borrow bits from a real RTC. Prefer the row only
        // if it leaves all six markers intact when both parses are possible.
        if has_eol
            && params.end_of_block
            && group3_rtc(boundary, is_2d_stream)
            && (aligned_row.is_none() || !group3_rtc(aligned, is_2d_stream))
        {
            break;
        }
        let row_result = if let Some(changes) = aligned_row {
            *reader = aligned;
            Ok(changes)
        } else {
            if !has_eol && params.byte_align {
                reader.align_to_byte();
            }
            if reader.is_exhausted() || reader.zero_run().1.is_none() {
                break;
            }
            decode_group3_row(reader, params, reference, false)
        };

        let damaged = row_result.is_err();
        let changes = match row_result {
            Ok(changes) => Some(changes),
            Err(partial) => {
                // Count the failed row even when its terminating EOL is missing.
                damaged_rows += 1;
                if let Some(limit) = damage_limit {
                    if damaged_rows > limit {
                        return Err(Error::StreamDecode(format!(
                            "CCITTFaxDecode: {damaged_rows} damaged rows exceeded /DamagedRowsBeforeError ({limit})"
                        )));
                    }
                }
                if !reader.skip_to_eol() {
                    break;
                }
                if damage_limit.is_some() {
                    // ISO 32000-1 Table 11. Reuse the preceding good reference
                    // (initially white), or reset to white on consecutive damage.
                    previous_damaged.then(Vec::new)
                } else {
                    Some(pad_partial_row_white(partial))
                }
            }
        };
        previous_damaged = damaged;

        budget.reserve(row_bytes as u64)?;
        // Emit exactly the reference that the next 2-D row will use.
        if let Some(changes) = changes {
            *reference = changes;
            reference.extend([columns, columns]);
        }
        let mut row = vec![0u8; row_bytes];
        emit_row(reference, columns, params.black_is_1, &mut row);
        out.extend_from_slice(&row);
    }

    Ok(())
}

/// Pack a run-length row (transition positions) into MSB-first 1-bpp samples.
/// `changes` holds ascending transition columns; the row begins white.
fn emit_row(changes: &[usize], columns: usize, black_is_1: bool, row: &mut [u8]) {
    // sample bit for a white / black pixel under the BlackIs1 convention.
    let (white_bit, black_bit) = if black_is_1 { (0u8, 1u8) } else { (1u8, 0u8) };
    let mut color_black = false;
    let mut x = 0usize;
    for &change in changes {
        let end = change.min(columns);
        let bit = if color_black { black_bit } else { white_bit };
        if bit == 1 {
            for col in x..end {
                row[col / 8] |= 0x80 >> (col % 8);
            }
        }
        x = end;
        color_black = !color_black;
        if x >= columns {
            break;
        }
    }
    // Trailing run to the row end keeps the last colour.
    if x < columns {
        let bit = if color_black { black_bit } else { white_bit };
        if bit == 1 {
            for col in x..columns {
                row[col / 8] |= 0x80 >> (col % 8);
            }
        }
    }
}

/// Decode one 1-D (Modified Huffman) coded row → transition columns.
/// On an invalid code, premature EOL, or EOF, returns `Err(partial_changes)`
/// containing transitions decoded before the failure.
fn decode_row_1d(
    reader: &mut BitReader,
    columns: usize,
    probe: bool,
) -> std::result::Result<Vec<usize>, Vec<usize>> {
    let mut changes = Vec::new();
    let mut a0 = 0usize;
    let mut white = true;
    while a0 < columns {
        let Some(run) = read_run(reader, white) else {
            return Err(changes);
        };
        if probe && run > columns - a0 {
            return Err(changes);
        }
        a0 = (a0 + run).min(columns);
        changes.push(a0);
        white = !white;
        // A stream of zero-length runs never advances a0. Bound the vector the
        // same way the 2-D decoder does so a tiny input cannot allocate
        // millions of transitions.
        if changes.len() > columns + 2 {
            return Err(changes);
        }
    }
    Ok(changes)
}

/// Decode one 2-D (READ) coded row against the reference line → transition cols.
/// On an invalid mode/run code, premature EOL, or EOF, returns
/// `Err(partial_changes)`.
fn decode_row_2d(
    reader: &mut BitReader,
    reference: &[usize],
    columns: usize,
    probe: bool,
) -> std::result::Result<Vec<usize>, Vec<usize>> {
    let mut changes = Vec::new();
    let mut a0: i64 = -1;
    let mut color_white = true; // current coding colour
    let reference = RefLine::new(reference);

    while a0 < columns as i64 {
        let (b1, b2) = find_b1_b2(&reference, a0, color_white, columns);

        let Some(mode) = read_mode(reader) else {
            return Err(changes);
        };
        match mode {
            Mode::Pass => {
                // Run from a0 to b2 stays the current colour; no transition.
                a0 = b2 as i64;
            }
            Mode::Horizontal => {
                let start = if a0 < 0 { 0 } else { a0 as usize };
                let Some(run1) = read_run(reader, color_white) else {
                    return Err(changes);
                };
                if probe && run1 > columns - start {
                    return Err(changes);
                }
                // Keep a completed black run even if the second code is missing.
                let a1 = (start + run1).min(columns);
                changes.push(a1);
                let Some(run2) = read_run(reader, !color_white) else {
                    return Err(changes);
                };
                if probe && run2 > columns - a1 {
                    return Err(changes);
                }
                let a2 = (a1 + run2).min(columns);
                changes.push(a2);
                a0 = a2 as i64;
                // colour unchanged (two runs return to the same colour)
            }
            Mode::Vertical(delta) => {
                let target = b1 as i64 + delta as i64;
                if probe && !(a0.max(0)..=columns as i64).contains(&target) {
                    return Err(changes);
                }
                let a1 = target.clamp(0, columns as i64) as usize;
                changes.push(a1);
                a0 = a1 as i64;
                color_white = !color_white;
            }
        }

        if changes.len() > columns + 2 {
            // Malformed: more transitions than pixels.
            return Err(changes);
        }
    }
    Ok(changes)
}

/// A reference line prepared for b1 lookups.
///
/// The b1 search wants the first element greater than a0. Rescanning from
/// index 0 for every coded element is O(columns²) per row, and /Columns may
/// be 2^20. The running prefix maximum is non-decreasing even when a corrupt
/// stream leaves the line out of order (a vertical-left code can step back
/// past earlier transitions), and its first entry above a0 sits at exactly
/// the index a linear scan from 0 stops at. So a binary search over it is
/// exact for every input. Well-formed lines are already sorted and are used
/// as they are.
struct RefLine<'a> {
    elements: &'a [usize],
    prefix_max: std::borrow::Cow<'a, [usize]>,
}

impl<'a> RefLine<'a> {
    fn new(elements: &'a [usize]) -> Self {
        let prefix_max = if elements.windows(2).all(|w| w[0] <= w[1]) {
            std::borrow::Cow::Borrowed(elements)
        } else {
            let mut max = 0usize;
            std::borrow::Cow::Owned(
                elements
                    .iter()
                    .map(|&e| {
                        max = max.max(e);
                        max
                    })
                    .collect(),
            )
        };
        Self {
            elements,
            prefix_max,
        }
    }
}

/// b1 = first changing element on the reference line right of a0 with colour
/// opposite to the current coding colour; b2 = the element after b1.
/// Reference elements alternate colour starting black (index 0 = white→black).
fn find_b1_b2(reference: &RefLine, a0: i64, color_white: bool, columns: usize) -> (usize, usize) {
    // First i with reference[i] > a0 (see `RefLine`).
    let mut i = reference.prefix_max.partition_point(|&e| (e as i64) <= a0);
    // Colour of reference changing element i: black when i even, white when odd.
    // We want b1's colour opposite to a0's colour.
    let want_black = color_white; // opposite of white is black
                                  // Fix parity so reference[i] has the wanted colour.
    let is_black = |idx: usize| idx.is_multiple_of(2);
    let reference = reference.elements;
    if i < reference.len() && is_black(i) != want_black {
        i += 1;
    }
    let b1 = reference.get(i).copied().unwrap_or(columns);
    let b2 = reference.get(i + 1).copied().unwrap_or(columns);
    (b1.min(columns), b2.min(columns))
}

/// Read a full run length: zero or more make-up codes (≥64) then one
/// terminating code (0..=63).
fn read_run(reader: &mut BitReader, white: bool) -> Option<usize> {
    let mut total = 0usize;
    let lut = run_lut(white);
    loop {
        let run = match_code(reader, lut)?;
        total += run as usize;
        if run < 64 {
            return Some(total);
        }
        // make-up code → continue reading; extended make-up (≥1792) is shared.
    }
}

#[derive(Clone, Copy)]
enum Mode {
    Pass,
    Horizontal,
    Vertical(i8),
}

/// Read a 2-D mode code (T.6 Table 1).
fn read_mode(reader: &mut BitReader) -> Option<Mode> {
    // Codes (MSB-first):
    // V0   = 1
    // VR1  = 011   VL1 = 010
    // H    = 001
    // Pass = 0001
    // VR2  = 000011 VL2 = 000010
    // VR3  = 0000011 VL3 = 0000010
    if reader.read_bit()? == 1 {
        return Some(Mode::Vertical(0));
    }
    // 0…
    if reader.read_bit()? == 1 {
        // 01x → VR1 / VL1
        return Some(if reader.read_bit()? == 1 {
            Mode::Vertical(1)
        } else {
            Mode::Vertical(-1)
        });
    }
    // 00…
    if reader.read_bit()? == 1 {
        // 001 → Horizontal
        return Some(Mode::Horizontal);
    }
    // 000…
    if reader.read_bit()? == 1 {
        // 0001 → Pass
        return Some(Mode::Pass);
    }
    // 0000…
    if reader.read_bit()? == 1 {
        // 00001x → VR2 / VL2
        return Some(if reader.read_bit()? == 1 {
            Mode::Vertical(2)
        } else {
            Mode::Vertical(-2)
        });
    }
    // 00000…
    if reader.read_bit()? == 1 {
        // 000001x → VR3 / VL3
        return Some(if reader.read_bit()? == 1 {
            Mode::Vertical(3)
        } else {
            Mode::Vertical(-3)
        });
    }
    // Anything longer (EOL / extensions) is not a valid in-row mode here.
    None
}

/// Longest T.4 run-length code (the black make-up codes are 13 bits).
const MAX_CODE_LEN: u8 = 13;
/// Empty [`run_lut`] slot.
const NO_CODE: u16 = u16::MAX;

/// Direct-lookup form of a run-length code table, indexed by `1 << len | code`.
/// The leading marker bit keeps codes of different lengths in separate slots,
/// so each bit read costs one probe instead of a scan of the whole table.
fn build_run_lut(table: &[(u8, u16, u16)]) -> Box<[u16]> {
    let mut lut = vec![NO_CODE; 1 << (MAX_CODE_LEN + 1)].into_boxed_slice();
    // Insert in reverse so the first entry for a slot wins, as the linear
    // scan did (the tables are prefix-free, so no slot is actually shared).
    for &(len, code, run) in table.iter().rev() {
        // A code wider than its length could never equal a `len`-bit read.
        if (1..=MAX_CODE_LEN).contains(&len) && (code as usize) < 1 << len {
            lut[1 << len | code as usize] = run;
        }
    }
    lut
}

/// The white or black run-length lookup table, built on first use.
fn run_lut(white: bool) -> &'static [u16] {
    static WHITE: std::sync::OnceLock<Box<[u16]>> = std::sync::OnceLock::new();
    static BLACK: std::sync::OnceLock<Box<[u16]>> = std::sync::OnceLock::new();
    if white {
        WHITE.get_or_init(|| build_run_lut(&WHITE_CODES))
    } else {
        BLACK.get_or_init(|| build_run_lut(&BLACK_CODES))
    }
}

/// Match the next bits against a prefix-free code table (in [`run_lut`] form);
/// returns the run value.
fn match_code(reader: &mut BitReader, lut: &[u16]) -> Option<u16> {
    let mut code = 0usize;
    let mut len: u8 = 0;
    while len < 14 {
        code = (code << 1) | reader.read_bit()? as usize;
        len += 1;
        match lut.get(1 << len | code) {
            Some(&run) if run != NO_CODE => return Some(run),
            _ => {}
        }
    }
    None
}

/// MSB-first bit reader over a byte slice.
#[derive(Clone, Copy)]
struct BitReader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit: 0 }
    }

    #[inline]
    fn read_bit(&mut self) -> Option<u8> {
        let byte = self.bit / 8;
        if byte >= self.data.len() {
            return None;
        }
        let shift = 7 - (self.bit % 8);
        self.bit += 1;
        Some((self.data[byte] >> shift) & 1)
    }

    fn align_to_byte(&mut self) {
        if !self.bit.is_multiple_of(8) {
            self.bit = (self.bit / 8 + 1) * 8;
        }
    }

    fn is_exhausted(&self) -> bool {
        self.bit / 8 >= self.data.len()
    }

    /// Count consecutive `0` bits from `self.bit`. Returns `(zeros, Some(after))`
    /// where `after` is the reader positioned immediately past the terminating
    /// `1` bit, or `(zeros, None)` if the rest of the stream is all zeros.
    fn zero_run(&self) -> (usize, Option<Self>) {
        let mut cursor = *self;
        let mut zeros = 0usize;
        // Fast byte skip once byte-aligned.
        while !cursor.is_exhausted() {
            if cursor.bit.is_multiple_of(8) {
                let byte_idx = cursor.bit / 8;
                let b = cursor.data[byte_idx];
                if b == 0 {
                    zeros += 8;
                    cursor.bit += 8;
                    continue;
                }
                let lz = b.leading_zeros() as usize;
                zeros += lz;
                cursor.bit += lz + 1;
                return (zeros, Some(cursor));
            }
            match cursor.read_bit() {
                Some(0) => zeros += 1,
                Some(_) => return (zeros, Some(cursor)),
                None => return (zeros, None),
            }
        }
        (zeros, None)
    }

    /// Consume up to `max` consecutive EOL codes (each `>= 11` zero bits
    /// including optional fill, followed by a `1` bit). Returns the count.
    fn read_eols(&mut self, max: usize) -> usize {
        let mut count = 0usize;
        while count < max {
            let (zeros, Some(after)) = self.zero_run() else {
                break;
            };
            if zeros < 11 {
                break;
            }
            *self = after;
            count += 1;
        }
        count
    }

    /// Consume all consecutive EOL codes at the cursor.
    fn read_eol_if_available(&mut self) -> usize {
        self.read_eols(usize::MAX)
    }

    /// Advance to the start of the next EOL (including any fill zeros before
    /// it) without consuming it. Returns `false` (leaving cursor unchanged) if
    /// no EOL exists in the remaining stream.
    fn skip_to_eol(&mut self) -> bool {
        let mut cursor = *self;
        while let (zeros, Some(after)) = cursor.zero_run() {
            if zeros >= 11 {
                *self = cursor;
                return true;
            }
            cursor = after;
        }
        false
    }
}

// ---------------------------------------------------------------------------
// ITU-T T.4 run-length code tables: (bit_length, code, run_length).
// White and black terminating + make-up codes, plus the shared extended
// make-up codes (1792..=2560).
// ---------------------------------------------------------------------------

#[rustfmt::skip]
const EXT_MAKEUP: [(u8, u16, u16); 13] = [
    (11, 0b00000001000, 1792), (11, 0b00000001100, 1856), (11, 0b00000001101, 1920),
    (12, 0b000000010010, 1984), (12, 0b000000010011, 2048), (12, 0b000000010100, 2112),
    (12, 0b000000010101, 2176), (12, 0b000000010110, 2240), (12, 0b000000010111, 2304),
    (12, 0b000000011100, 2368), (12, 0b000000011101, 2432), (12, 0b000000011110, 2496),
    (12, 0b000000011111, 2560),
];

#[rustfmt::skip]
const WHITE_CODES: [(u8, u16, u16); 64 + 27 + 13] = [
    // Terminating codes 0..=63
    (8,0b00110101,0),(6,0b000111,1),(4,0b0111,2),(4,0b1000,3),(4,0b1011,4),(4,0b1100,5),
    (4,0b1110,6),(4,0b1111,7),(5,0b10011,8),(5,0b10100,9),(5,0b00111,10),(5,0b01000,11),
    (6,0b001000,12),(6,0b000011,13),(6,0b110100,14),(6,0b110101,15),(6,0b101010,16),(6,0b101011,17),
    (7,0b0100111,18),(7,0b0001100,19),(7,0b0001000,20),(7,0b0010111,21),(7,0b0000011,22),(7,0b0000100,23),
    (7,0b0101000,24),(7,0b0101011,25),(7,0b0010011,26),(7,0b0100100,27),(7,0b0011000,28),(8,0b00000010,29),
    (8,0b00000011,30),(8,0b00011010,31),(8,0b00011011,32),(8,0b00010010,33),(8,0b00010011,34),(8,0b00010100,35),
    (8,0b00010101,36),(8,0b00010110,37),(8,0b00010111,38),(8,0b00101000,39),(8,0b00101001,40),(8,0b00101010,41),
    (8,0b00101011,42),(8,0b00101100,43),(8,0b00101101,44),(8,0b00000100,45),(8,0b00000101,46),(8,0b00001010,47),
    (8,0b00001011,48),(8,0b01010010,49),(8,0b01010011,50),(8,0b01010100,51),(8,0b01010101,52),(8,0b00100100,53),
    (8,0b00100101,54),(8,0b01011000,55),(8,0b01011001,56),(8,0b01011010,57),(8,0b01011011,58),(8,0b01001010,59),
    (8,0b01001011,60),(8,0b00110010,61),(8,0b00110011,62),(8,0b00110100,63),
    // Make-up codes 64..=1728
    (5,0b11011,64),(5,0b10010,128),(6,0b010111,192),(7,0b0110111,256),(8,0b00110110,320),(8,0b00110111,384),
    (8,0b01100100,448),(8,0b01100101,512),(8,0b01101000,576),(8,0b01100111,640),(9,0b011001100,704),(9,0b011001101,768),
    (9,0b011010010,832),(9,0b011010011,896),(9,0b011010100,960),(9,0b011010101,1024),(9,0b011010110,1088),(9,0b011010111,1152),
    (9,0b011011000,1216),(9,0b011011001,1280),(9,0b011011010,1344),(9,0b011011011,1408),(9,0b010011000,1472),(9,0b010011001,1536),
    (9,0b010011010,1600),(6,0b011000,1664),(9,0b010011011,1728),
    // Shared extended make-up 1792..=2560
    EXT_MAKEUP[0],EXT_MAKEUP[1],EXT_MAKEUP[2],EXT_MAKEUP[3],EXT_MAKEUP[4],EXT_MAKEUP[5],EXT_MAKEUP[6],
    EXT_MAKEUP[7],EXT_MAKEUP[8],EXT_MAKEUP[9],EXT_MAKEUP[10],EXT_MAKEUP[11],EXT_MAKEUP[12],
];

#[rustfmt::skip]
const BLACK_CODES: [(u8, u16, u16); 64 + 27 + 13] = [
    // Terminating codes 0..=63
    (10,0b0000110111,0),(3,0b010,1),(2,0b11,2),(2,0b10,3),(3,0b011,4),(4,0b0011,5),
    (4,0b0010,6),(5,0b00011,7),(6,0b000101,8),(6,0b000100,9),(7,0b0000100,10),(7,0b0000101,11),
    (7,0b0000111,12),(8,0b00000100,13),(8,0b00000111,14),(9,0b000011000,15),(10,0b0000010111,16),(10,0b0000011000,17),
    (10,0b0000001000,18),(11,0b00001100111,19),(11,0b00001101000,20),(11,0b00001101100,21),(11,0b00000110111,22),(11,0b00000101000,23),
    (11,0b00000010111,24),(11,0b00000011000,25),(12,0b000011001010,26),(12,0b000011001011,27),(12,0b000011001100,28),(12,0b000011001101,29),
    (12,0b000001101000,30),(12,0b000001101001,31),(12,0b000001101010,32),(12,0b000001101011,33),(12,0b000011010010,34),(12,0b000011010011,35),
    (12,0b000011010100,36),(12,0b000011010101,37),(12,0b000011010110,38),(12,0b000011010111,39),(12,0b000001101100,40),(12,0b000001101101,41),
    (12,0b000011011010,42),(12,0b000011011011,43),(12,0b000001010100,44),(12,0b000001010101,45),(12,0b000001010110,46),(12,0b000001010111,47),
    (12,0b000001100100,48),(12,0b000001100101,49),(12,0b000001010010,50),(12,0b000001010011,51),(12,0b000000100100,52),(12,0b000000110111,53),
    (12,0b000000111000,54),(12,0b000000100111,55),(12,0b000000101000,56),(12,0b000001011000,57),(12,0b000001011001,58),(12,0b000000101011,59),
    (12,0b000000101100,60),(12,0b000001011010,61),(12,0b000001100110,62),(12,0b000001100111,63),
    // Make-up codes 64..=1728
    (10,0b0000001111,64),(12,0b000011001000,128),(12,0b000011001001,192),(12,0b000001011011,256),(12,0b000000110011,320),(12,0b000000110100,384),
    (12,0b000000110101,448),(13,0b0000001101100,512),(13,0b0000001101101,576),(13,0b0000001001010,640),(13,0b0000001001011,704),(13,0b0000001001100,768),
    (13,0b0000001001101,832),(13,0b0000001110010,896),(13,0b0000001110011,960),(13,0b0000001110100,1024),(13,0b0000001110101,1088),(13,0b0000001110110,1152),
    (13,0b0000001110111,1216),(13,0b0000001010010,1280),(13,0b0000001010011,1344),(13,0b0000001010100,1408),(13,0b0000001010101,1472),(13,0b0000001011010,1536),
    (13,0b0000001011011,1600),(13,0b0000001100100,1664),(13,0b0000001100101,1728),
    // Shared extended make-up 1792..=2560
    EXT_MAKEUP[0],EXT_MAKEUP[1],EXT_MAKEUP[2],EXT_MAKEUP[3],EXT_MAKEUP[4],EXT_MAKEUP[5],EXT_MAKEUP[6],
    EXT_MAKEUP[7],EXT_MAKEUP[8],EXT_MAKEUP[9],EXT_MAKEUP[10],EXT_MAKEUP[11],EXT_MAKEUP[12],
];

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper for tests: decode with unlimited budget
    fn decode_test(data: &[u8], params: &CcittParams) -> Result<Vec<u8>> {
        let mut budget = crate::filters::DecodeBudget::new(u64::MAX);
        decode(data, params, &mut budget)
    }

    /// A single all-white 8-pixel row, 1-D coded: white run 8 (10011) then black
    /// run 0 (0000110111).
    #[test]
    fn one_d_simple_row() {
        let bits = "100110000110111";
        let data = bits_to_bytes(bits);
        let p = CcittParams {
            k: 0,
            columns: 8,
            rows: 1,
            black_is_1: false,
            byte_align: false,
            ..Default::default()
        };
        let out = decode_test(&data, &p).unwrap();
        // 8 white pixels, BlackIs1 false → white = sample 1 → 0xFF
        assert_eq!(out, vec![0xFF]);
    }

    /// 1-D row: 3 white, 2 black, 3 white (columns = 8).
    #[test]
    fn one_d_mixed_row() {
        // white 3 = 1000, black 2 = 11, white 3 = 1000
        let bits = "1000111000";
        let data = bits_to_bytes(bits);
        let p = CcittParams {
            k: 0,
            columns: 8,
            rows: 1,
            black_is_1: false,
            byte_align: false,
            ..Default::default()
        };
        let out = decode_test(&data, &p).unwrap();
        // pixels WWWBBWWW, white=1 black=0 → 1110 0111 = 0xE7
        assert_eq!(out, vec![0b11100111]);
    }

    /// Same row with BlackIs1 = true inverts the sample bits.
    #[test]
    fn black_is_1_inverts() {
        let bits = "1000111000";
        let data = bits_to_bytes(bits);
        let p = CcittParams {
            k: 0,
            columns: 8,
            rows: 1,
            black_is_1: true,
            byte_align: false,
            ..Default::default()
        };
        let out = decode_test(&data, &p).unwrap();
        // WWWBBWWW, white=0 black=1 → 0001 1000 = 0x18
        assert_eq!(out, vec![0b00011000]);
    }

    #[test]
    fn one_d_zero_length_runs_are_bounded() {
        // Alternating zero-length white/black runs never advance a0. Without a
        // cap this would push one transition per code until the input ends.
        let mut bits = String::new();
        for _ in 0..4000 {
            bits.push_str("00110101"); // white run 0
            bits.push_str("0000110111"); // black run 0
        }
        let data = bits_to_bytes(&bits);
        let mut reader = BitReader::new(&data);
        assert!(decode_row_1d(&mut reader, 1000, false).is_err());
        // Running out of input also yields None: the cap must stop the row
        // after ~1000 transitions, long before the 8000 coded runs end.
        assert!(
            reader.bit < bits.len() / 4,
            "zero-length run stream must hit the transition cap (read {} of {} bits)",
            reader.bit,
            bits.len()
        );
    }

    /// A crafted stream that would expand without bound (huge declared /Rows,
    /// 1 bit per row) must terminate, bounded by the available input bits —
    /// the decompression-bomb guard.
    #[test]
    fn rows_bounded_by_input() {
        // 4 bytes = 32 bits; under K=-1 each 0xFF bit is a V0 row at columns=8.
        let data = vec![0xFFu8; 4];
        let p = CcittParams {
            k: -1,
            columns: 8,
            rows: 1_000_000_000,
            black_is_1: false,
            byte_align: false,
            ..Default::default()
        };
        let out = decode_test(&data, &p).unwrap();
        assert!(
            out.len() <= 32,
            "output must stay bounded by input bits, got {}",
            out.len()
        );
    }

    /// Hand-coded Group 4 rows exercising every 2-D mode (pass, horizontal,
    /// V0, VR1, VR2, VL1) against real reference lines, checked pixel-exact.
    #[test]
    fn two_d_modes_decode_exactly() {
        let bits = concat!(
            "001", "1000", "11", "1", // row 1 WWWBBWWW: H(W3,B2), V0
            "1", "1", "1", //            row 2 WWWBBWWW: V0, V0, V0
            "0001", "1", //              row 3 WWWWWWWW: P, V0
            "001", "0111", "011", "1", // row 4 WWBBBBWW: H(W2,B4), V0
            "011", "000011", //          row 5 WWWBBBBB: VR1, VR2
            "010", "1", //               row 6 WWBBBBBB: VL1, V0
        );
        let p = CcittParams {
            k: -1,
            columns: 8,
            rows: 6,
            black_is_1: false,
            byte_align: false,
            ..Default::default()
        };
        let out = decode_test(&bits_to_bytes(bits), &p).unwrap();
        assert_eq!(out, vec![0xE7, 0xE7, 0xFF, 0xC3, 0xE0, 0xC0]);
    }

    /// The pre-cursor `find_b1_b2`: a linear scan from index 0 on every call.
    fn find_b1_b2_linear(
        reference: &[usize],
        a0: i64,
        color_white: bool,
        columns: usize,
    ) -> (usize, usize) {
        let want_black = color_white;
        let mut i = 0;
        while i < reference.len() && (reference[i] as i64) <= a0 {
            i += 1;
        }
        if i < reference.len() && i.is_multiple_of(2) != want_black {
            i += 1;
        }
        let b1 = reference.get(i).copied().unwrap_or(columns);
        let b2 = reference.get(i + 1).copied().unwrap_or(columns);
        (b1.min(columns), b2.min(columns))
    }

    /// The prefix-maximum binary search must agree with the linear scan for
    /// every a0 and colour, including malformed (non-monotonic, duplicated)
    /// reference lines that corrupt streams can produce.
    #[test]
    fn find_b1_b2_matches_linear_scan() {
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for case in 0..400 {
            let columns = 1 + (next() % 40) as usize;
            let len = (next() % 24) as usize;
            let mut reference: Vec<usize> = (0..len)
                .map(|_| (next() % (columns as u64 + 1)) as usize)
                .collect();
            if case % 2 == 0 {
                reference.sort_unstable(); // well-formed lines are sorted
            }
            reference.push(columns);
            reference.push(columns);
            let prefix_max = RefLine::new(&reference);
            for a0 in -1..=columns as i64 + 1 {
                for color_white in [true, false] {
                    assert_eq!(
                        find_b1_b2(&prefix_max, a0, color_white, columns),
                        find_b1_b2_linear(&reference, a0, color_white, columns),
                        "reference {reference:?}, a0 {a0}, white {color_white}"
                    );
                }
            }
        }
    }

    /// MSB-first bit packer for building large fixtures.
    #[derive(Default)]
    struct Bits {
        out: Vec<u8>,
        n: usize,
    }

    impl Bits {
        fn push(&mut self, code: &str) {
            for ch in code.bytes() {
                if self.n.is_multiple_of(8) {
                    self.out.push(0);
                }
                if ch == b'1' {
                    *self.out.last_mut().unwrap() |= 0x80 >> (self.n % 8);
                }
                self.n += 1;
            }
        }
    }

    /// Regression for the O(columns²) reference rescan: a maximally wide row
    /// with a transition every two pixels, followed by rows that each code
    /// every transition in V0 against it. Rescanning the reference line from
    /// index 0 per b1 lookup made this ~10^10 comparisons; it must now finish
    /// promptly and still decode exactly.
    #[test]
    fn wide_dense_rows_decode_quickly() {
        let columns = 1usize << 20;
        let mut bits = Bits::default();
        // Row 1: H(W2, B2) repeated → WWBB WWBB …
        for _ in 0..columns / 4 {
            bits.push("001");
            bits.push("0111"); // white 2
            bits.push("11"); // black 2
        }
        // Rows 2–4: every changing element vertically aligned (V0).
        for _ in 0..3 {
            for _ in 0..columns / 2 {
                bits.push("1");
            }
        }
        let p = CcittParams {
            k: -1,
            columns,
            rows: 4,
            black_is_1: false,
            byte_align: false,
            ..Default::default()
        };
        let start = std::time::Instant::now();
        let out = decode_test(&bits.out, &p).unwrap();
        assert_eq!(out.len(), 4 * columns / 8);
        assert!(out.iter().all(|&b| b == 0xCC), "rows must read WWBB…");
        // Generous bound (debug build); the quadratic scan took minutes.
        assert!(
            start.elapsed() < std::time::Duration::from_secs(30),
            "wide dense rows took {:?}",
            start.elapsed()
        );
    }

    /// The direct-lookup run-code matcher must accept exactly the table
    /// codes, at exactly their lengths, for both colours.
    #[test]
    fn run_code_lookup_matches_tables() {
        for (white, table) in [(true, &WHITE_CODES[..]), (false, &BLACK_CODES[..])] {
            for &(len, code, run) in table {
                let bits: String = (0..len)
                    .rev()
                    .map(|b| if (code >> b) & 1 == 1 { '1' } else { '0' })
                    .collect();
                let data = bits_to_bytes(&bits);
                let mut reader = BitReader::new(&data);
                assert_eq!(match_code(&mut reader, run_lut(white)), Some(run));
                assert_eq!(reader.bit, len as usize, "code for run {run} length");
            }
        }
        // EOL (000000000001) is no run code: the matcher gives up.
        let data = bits_to_bytes("0000000000010000");
        let mut reader = BitReader::new(&data);
        assert_eq!(match_code(&mut reader, run_lut(true)), None);
    }

    fn bits_to_bytes(bits: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cur = 0u8;
        let mut n = 0;
        for ch in bits.chars() {
            cur = (cur << 1) | if ch == '1' { 1 } else { 0 };
            n += 1;
            if n == 8 {
                out.push(cur);
                cur = 0;
                n = 0;
            }
        }
        if n > 0 {
            out.push(cur << (8 - n));
        }
        out
    }

    const EOL: &str = "000000000001";

    #[test]
    fn group3_optional_leading_eol_does_not_skip_unframed_rows() {
        for byte_align in [false, true] {
            let mut bits = Bits::default();
            bits.push(EOL);
            bits.push("10011"); // W8
            if byte_align {
                bits.push("0000000"); // 17 bits so far, next row starts at bit 24
            }
            bits.push("1000111000"); // W3 B2 W3
            bits.push(&EOL.repeat(6));
            bits.push("10011"); // ignored after RTC
            for rows in [2, 0] {
                let params = CcittParams {
                    columns: 8,
                    rows,
                    byte_align,
                    ..Default::default()
                };
                assert_eq!(decode_test(&bits.out, &params).unwrap(), [0xFF, 0xE7]);
            }
        }
    }

    #[test]
    fn group3_byte_padding_cannot_turn_the_next_run_into_an_optional_eol() {
        let params = CcittParams {
            columns: 16,
            rows: 2,
            byte_align: true,
            ..Default::default()
        };
        let end_aligned = "0000000000000001";
        for prefix in ["", EOL, end_aligned] {
            let mut bits = Bits::default();
            bits.push(prefix);
            bits.push("001110010"); // W10 B6
            while !bits.n.is_multiple_of(8) {
                bits.push("0");
            }
            bits.push("00001110"); // W13 B3, starts with four more zeros
            assert_eq!(
                decode_test(&bits.out, &params).unwrap(),
                [0xFF, 0xC0, 0xFF, 0xF8]
            );
        }
        // A real end-aligned EOL can also occur without an initial marker.
        let framed = format!("001110010000{EOL}00001110");
        assert_eq!(
            decode_test(&bits_to_bytes(&framed), &params).unwrap(),
            [0xFF, 0xC0, 0xFF, 0xF8]
        );

        // Six fill zeros followed by the 2-D tag and VL2 also mimic an EOL.
        let mut mixed = Bits::default();
        mixed.push(EOL);
        mixed.push("110011"); // 1-D W8
        mixed.push("000000");
        mixed.push("00000101"); // 2-D VL2 V0
        let two_d = CcittParams {
            k: 2,
            columns: 8,
            ..params
        };
        assert_eq!(decode_test(&mixed.out, &two_d).unwrap(), [0xFF, 0xFC]);

        // A valid extended white make-up code can even put the apparent
        // marker's final 1 on a byte boundary in an unframed stream.
        let mut bits = Bits::default();
        bits.push("00110101"); // W0
        bits.push("0000001100101"); // B1728
        bits.push("0000001111"); // B64
        bits.push("0000110111"); // B0
        bits.push("0000000"); // pad to bit 48
        bits.push("00000001000"); // W1792
        bits.push("00110101"); // W0
        let wide = CcittParams {
            columns: 1792,
            ..params
        };
        for prefix in ["", end_aligned] {
            let mut data = bits_to_bytes(prefix);
            data.extend_from_slice(&bits.out);
            let out = decode_test(&data, &wide).unwrap();
            assert_eq!(out[..224], [0; 224]);
            assert_eq!(out[224..], [0xFF; 224]);
        }
    }

    #[test]
    fn group3_aligned_white_row_before_rtc_is_not_a_seventh_eol() {
        // W21 B2, seven fill bits, W23, one fill bit. The seven zeros
        // plus the first five bits of W23 also spell an EOL.
        let mut bits = Bits::default();
        bits.push("001011111"); // W21 B2
        bits.push("0000000");
        bits.push("00001000"); // W23 and padding
        bits.push(&EOL.repeat(6));
        bits.push("0000100"); // ignored after RTC
        let params = CcittParams {
            columns: 23,
            byte_align: true,
            ..Default::default()
        };
        assert_eq!(
            decode_test(&bits.out, &params).unwrap(),
            [0xff, 0xff, 0xf8, 0xff, 0xff, 0xfe]
        );
    }

    #[test]
    fn group3_six_real_eols_do_not_create_an_aligned_white_row() {
        // Starting at the next byte would borrow two bits of the second EOL
        // to finish W23. This time there are only six markers, not seven.
        let bits = format!("001011111{}0000100", EOL.repeat(6));
        let params = CcittParams {
            columns: 23,
            byte_align: true,
            ..Default::default()
        };
        assert_eq!(
            decode_test(&bits_to_bytes(&bits), &params).unwrap(),
            [0xff, 0xff, 0xf8]
        );
    }

    #[test]
    fn group3_aligned_incomplete_row_preserves_the_real_eol() {
        // W2048 + W0 takes 20 bits. Starting four bits into the EOL
        // yields a plausible W1815 but cannot complete a 2048-pixel row.
        let white = "00000001001100110101";
        let bits = format!("{white}{EOL}{white}");
        let params = CcittParams {
            columns: 2048,
            byte_align: true,
            ..Default::default()
        };
        let out = decode_test(&bits_to_bytes(&bits), &params).unwrap();
        assert_eq!(out.len(), 512);
        assert!(out.iter().all(|&byte| byte == 0xff));
    }

    #[test]
    fn group3_empty_tagged_row_counts_as_damage_unless_a_complete_rtc_follows() {
        let bits = format!("{EOL}11000111000{EOL}1{EOL}101110110111");
        let data = bits_to_bytes(&bits);
        for end_of_block in [false, true] {
            let params = CcittParams {
                k: 2,
                columns: 8,
                rows: 3,
                end_of_line: true,
                end_of_block,
                damaged_rows_before_error: Some(0),
                ..Default::default()
            };
            assert!(matches!(
                decode_test(&data, &params),
                Err(Error::StreamDecode(message)) if message.contains("DamagedRowsBeforeError")
            ));
            let recover = CcittParams {
                damaged_rows_before_error: Some(1),
                ..params
            };
            assert_eq!(decode_test(&data, &recover).unwrap(), [0xe7, 0xe7, 0xc3]);
        }
    }

    #[test]
    fn group3_rtc_requires_six_tags_and_end_of_block_in_mixed_mode() {
        let params = CcittParams {
            k: 2,
            columns: 8,
            end_of_line: true,
            damaged_rows_before_error: Some(0),
            ..Default::default()
        };
        let rtc = format!("{EOL}1").repeat(6);
        assert!(decode_test(&bits_to_bytes(&rtc), &params)
            .unwrap()
            .is_empty());
        let missing_tag = &rtc[..rtc.len() - 1];
        assert!(decode_test(&bits_to_bytes(missing_tag), &params).is_err());
        let disabled = CcittParams {
            end_of_block: false,
            ..params
        };
        assert!(decode_test(&bits_to_bytes(&rtc), &disabled).is_err());
    }

    #[test]
    fn group3_truncated_horizontal_pair_preserves_the_completed_black_run() {
        let mut bits = Bits::default();
        for row in [
            "110001101000", // 1-D W3 B2 W11
            "010010010",    // 2-D V0 H B6, missing the white run
            "0111",         // 2-D V0 V0 V0 copies the recovered reference
        ] {
            bits.push(EOL);
            bits.push(row);
        }
        let params = CcittParams {
            k: 2,
            columns: 16,
            rows: 3,
            ..Default::default()
        };
        assert_eq!(
            decode_test(&bits.out, &params).unwrap(),
            [0xe7, 0xff, 0xe0, 0x7f, 0xe0, 0x7f]
        );
    }

    #[test]
    fn group3_eol_search_recovers_after_damage_or_required_row_overrun() {
        let params = CcittParams {
            columns: 8,
            ..Default::default()
        };
        // The first EOL in this stream is just after a damaged row.
        let optional = format!("10011000000001{EOL}1000111000");
        assert_eq!(
            decode_test(&bits_to_bytes(&optional), &params).unwrap(),
            [0xFF, 0xFF, 0xE7]
        );
        // Required framing still skips stray bits between W8 and its EOL.
        let required = format!("{EOL}10011101{EOL}1000111000");
        let params = CcittParams {
            end_of_line: true,
            ..params
        };
        assert_eq!(
            decode_test(&bits_to_bytes(&required), &params).unwrap(),
            [0xFF, 0xE7]
        );
    }

    #[test]
    fn group3_lenient_white_padding_has_no_phantom_2d_transition() {
        let mut bits = Bits::default();
        bits.push(EOL);
        bits.push("1");
        bits.push("1000"); // W3, cut off before the black run
        bits.push(EOL);
        bits.push("0");
        bits.push("0000101"); // VL2, V0 relative to the white replacement
        bits.push(EOL);
        let params = CcittParams {
            k: 2,
            columns: 8,
            rows: 2,
            end_of_line: true,
            ..Default::default()
        };
        assert_eq!(decode_test(&bits.out, &params).unwrap(), [0xFF, 0xFC]);
    }

    #[test]
    fn group3_explicit_replacements_are_used_as_2d_references() {
        let mut bits = Bits::default();
        for row in [
            "11000111000", // 1-D W3 B2 W3
            "10111011",    // 1-D W2 B4 cut short, copy the preceding row
            "0111",        // 2-D V0 V0 V0 reproduces the copy
            "00000001",    // damaged 2-D row, copy again
            "00000001",    // consecutive damage, substitute white
            "01",          // 2-D V0 against the white reference
        ] {
            bits.push(EOL);
            bits.push(row);
        }
        let params = CcittParams {
            k: 6,
            columns: 8,
            rows: 6,
            end_of_line: true,
            damaged_rows_before_error: Some(3),
            ..Default::default()
        };
        let expected = [0xE7, 0xE7, 0xE7, 0xE7, 0xFF, 0xFF];
        assert_eq!(decode_test(&bits.out, &params).unwrap(), expected);
        let inverted = CcittParams {
            black_is_1: true,
            ..params
        };
        assert_eq!(
            decode_test(&bits.out, &inverted).unwrap(),
            expected.map(|b| !b)
        );
        let mut budget = DecodeBudget::new(5);
        assert!(decode(&bits.out, &params, &mut budget).is_err());
        assert!(budget.is_exhausted());
    }

    #[test]
    fn group3_counts_last_damaged_row_without_a_terminating_eol() {
        let bits = format!("{EOL}000000001{EOL}000000001");
        let params = CcittParams {
            columns: 8,
            rows: 2,
            end_of_line: true,
            damaged_rows_before_error: Some(1),
            ..Default::default()
        };
        assert!(matches!(
            decode_test(&bits_to_bytes(&bits), &params),
            Err(Error::StreamDecode(message)) if message.contains("DamagedRowsBeforeError")
        ));
    }

    #[test]
    fn group3_1d_damaged_row_resyncs_at_next_eol_and_stops_at_rtc() {
        // Issue #174: Group 3 1-D stream with 3 rows where row 1 is corrupted
        // mid-row and followed by a valid EOL, then row 2, then 6xEOL RTC +
        // trailing junk that must not produce extra rows.
        let mut bits = Bits::default();
        bits.push(EOL);
        // Row 0: W3 (1000) B2 (11) W3 (1000) -> WWWBBWWW = 0xE7
        bits.push("1000111000");
        bits.push(EOL);
        // Row 1 (damaged): W3 (1000) B2 (11) then invalid premature EOL/corrupt bits
        bits.push("100011");
        bits.push("00000000"); // 8 zeros + EOL -> invalid white code mid-row
        bits.push(EOL);
        // Row 2: W2 (0111) B4 (011) W2 (0111) -> WWBBBBWW = 0xC3
        bits.push("01110110111");
        // RTC: 6 consecutive EOLs
        for _ in 0..6 {
            bits.push(EOL);
        }
        // Trailing data after RTC must be ignored when EndOfBlock=true
        bits.push("100110000110111");

        let p = CcittParams {
            k: 0,
            columns: 8,
            rows: 0,
            end_of_line: true,
            end_of_block: true,
            ..Default::default()
        };
        let out = decode_test(&bits.out, &p).unwrap();
        // Row 0 = 0xE7, Row 1 = partial W3 B2 padded white -> 0xE7, Row 2 = 0xC3
        assert_eq!(out, vec![0xE7, 0xE7, 0xC3]);
    }

    #[test]
    fn group3_2d_damaged_row_resyncs_and_stops_at_rtc() {
        // Group 3 mixed 1-D/2-D (K = 2) with a corrupted 2-D row followed by
        // EOL + 1-D row + 2-D RTC (6 × (EOL + 1)) + trailing junk.
        let mut bits = Bits::default();
        bits.push(EOL);
        // Row 0 (tag 1 = 1-D): W3 B2 W3 -> 0xE7
        bits.push("1");
        bits.push("1000111000");
        bits.push(EOL);
        // Row 1 (tag 0 = 2-D): corrupted code (tag 0 + 6 zeros + 1 = 7 zeros < 11, not an EOL, invalid 2-D mode)
        bits.push("0");
        bits.push("0000001");
        bits.push(EOL);
        // Row 2 (tag 1 = 1-D): W2 B4 W2 -> 0xC3
        bits.push("1");
        bits.push("01110110111");
        // 2-D RTC: 6 × (EOL + 1)
        for _ in 0..6 {
            bits.push(EOL);
            bits.push("1");
        }
        // Trailing row after RTC must not be decoded
        bits.push("100110000110111");

        let p = CcittParams {
            k: 2,
            columns: 8,
            rows: 0,
            end_of_line: true,
            end_of_block: true,
            ..Default::default()
        };
        let out = decode_test(&bits.out, &p).unwrap();
        assert_eq!(out, vec![0xE7, 0xFF, 0xC3]);
    }

    #[test]
    fn group3_encoded_byte_align_with_eols_handles_both_eol_alignments() {
        // Issue #174: EncodedByteAlign=true with EOLs must not align before
        // looking for the EOL (which used to eat leading EOL zeros and truncate).
        //
        // Case A: fill zeros before EOL so the EOL *ends* on a byte boundary.
        // Row 0: W2(0111) B2(11) W4(1011) = 10 bits -> 2 fill zeros + 12-bit EOL = 24 bits!
        // Notice: aligning at bit 10 would jump to bit 16, leaving only 8 bits of EOL!
        let mut bits_end_aligned = Bits::default();
        bits_end_aligned.push("0000"); // leading fill so initial EOL ends on byte boundary (16 bits)
        bits_end_aligned.push(EOL);
        bits_end_aligned.push("0111111011"); // 10 bits: WWBBWWWW = 0xCF
        bits_end_aligned.push("00"); // 2 fill bits so EOL ends at bit 24 (byte-aligned)
        bits_end_aligned.push(EOL);
        bits_end_aligned.push("1000111000"); // 10 bits: WWWBBWWW = 0xE7
        bits_end_aligned.push("00");
        bits_end_aligned.push(EOL);
        bits_end_aligned.push("01110110111"); // 11 bits: WWBBBBWW = 0xC3
        bits_end_aligned.push("0"); // 1 fill bit so EOL ends at bit 24
        bits_end_aligned.push(EOL);

        let p = CcittParams {
            k: 0,
            columns: 8,
            rows: 3,
            byte_align: true,
            end_of_line: true,
            end_of_block: true,
            ..Default::default()
        };
        let out_a = decode_test(&bits_end_aligned.out, &p).unwrap();
        assert_eq!(out_a, vec![0xCF, 0xE7, 0xC3]);

        // Case B: fill zeros before EOL so the EOL *starts* on a byte boundary.
        let mut bits_start_aligned = Bits::default();
        bits_start_aligned.push(EOL); // byte 0..1.5
        bits_start_aligned.push("0111111011"); // 10 bits -> bit 22
        bits_start_aligned.push("00"); // 2 fill zeros to bit 24 (byte boundary)
        bits_start_aligned.push(EOL); // byte 3..4.5
        bits_start_aligned.push("1000111000"); // 10 bits -> bit 46
        bits_start_aligned.push("00"); // 2 fill zeros to bit 48
        bits_start_aligned.push(EOL);
        bits_start_aligned.push("01110110111"); // 11 bits
        bits_start_aligned.push("0");
        bits_start_aligned.push(EOL);

        let out_b = decode_test(&bits_start_aligned.out, &p).unwrap();
        assert_eq!(out_b, vec![0xCF, 0xE7, 0xC3]);
        let optional = CcittParams {
            end_of_line: false,
            ..p
        };
        assert_eq!(
            decode_test(&bits_end_aligned.out, &optional).unwrap(),
            out_a
        );
        assert_eq!(
            decode_test(&bits_start_aligned.out, &optional).unwrap(),
            out_b
        );

        // Case C: EncodedByteAlign=true WITHOUT EOLs still byte-aligns every row.
        let mut bits_no_eol = Bits::default();
        bits_no_eol.push("0111111011"); // 10 bits
        bits_no_eol.push("000000"); // pad to 16 bits
        bits_no_eol.push("1000111000"); // 10 bits
        bits_no_eol.push("000000"); // pad to 16 bits
        bits_no_eol.push("01110110111"); // 11 bits
        bits_no_eol.push("00000"); // pad to 16 bits

        let p_no_eol = CcittParams {
            k: 0,
            columns: 8,
            rows: 3,
            byte_align: true,
            end_of_line: false,
            end_of_block: false,
            ..Default::default()
        };
        let out_c = decode_test(&bits_no_eol.out, &p_no_eol).unwrap();
        assert_eq!(out_c, vec![0xCF, 0xE7, 0xC3]);
    }

    #[test]
    fn damaged_rows_before_error_is_honoured_when_end_of_line_true() {
        // Two damaged rows separated by valid rows (`000000001` is invalid in
        // WHITE_CODES and has 8 < 11 zeros so it is not an EOL).
        let mut bits = Bits::default();
        bits.push(EOL);
        bits.push("000000001"); // damaged row 0
        bits.push(EOL);
        bits.push("1000111000"); // valid row 1: 0xE7
        bits.push(EOL);
        bits.push("000000001"); // damaged row 2
        bits.push(EOL);
        bits.push("01110110111"); // valid row 3: 0xC3
        bits.push(EOL);

        let base = CcittParams {
            k: 0,
            columns: 8,
            rows: 4,
            end_of_line: true,
            ..Default::default()
        };
        // The first replacement is white. Row 2 copies the good row 1.
        let ok = decode_test(
            &bits.out,
            &CcittParams {
                damaged_rows_before_error: Some(2),
                ..base
            },
        )
        .unwrap();
        assert_eq!(ok, vec![0xFF, 0xE7, 0xE7, 0xC3]);

        // Limit 1 rejects on the second damaged row.
        assert!(decode_test(
            &bits.out,
            &CcittParams {
                damaged_rows_before_error: Some(1),
                ..base
            },
        )
        .is_err());

        // Limit 0 rejects on the first damaged row.
        assert!(decode_test(
            &bits.out,
            &CcittParams {
                damaged_rows_before_error: Some(0),
                ..base
            },
        )
        .is_err());

        // ISO 32000-1 Table 11: DamagedRowsBeforeError is ignored when EndOfLine is false.
        let ignored = decode_test(
            &bits.out,
            &CcittParams {
                end_of_line: false,
                damaged_rows_before_error: Some(0),
                ..base
            },
        )
        .unwrap();
        assert_eq!(ignored, vec![0xFF, 0xE7, 0xFF, 0xC3]);
    }

    #[test]
    fn group4_end_of_block_stops_at_eofb_and_honours_false() {
        let mut bits = Bits::default();
        // Row 0: H(W3, B2), V0 -> 0xE7
        bits.push("0011000111");
        // Row 1: V0, V0, V0 -> 0xE7
        bits.push("111");
        // EOFB: 2 consecutive EOLs
        bits.push(EOL);
        bits.push(EOL);
        // Trailing row bits after EOFB: P, V0 -> 0xFF
        bits.push("00011");

        let p_eob = CcittParams {
            k: -1,
            columns: 8,
            rows: 0,
            end_of_block: true,
            ..Default::default()
        };
        let out_eob = decode_test(&bits.out, &p_eob).unwrap();
        assert_eq!(out_eob, vec![0xE7, 0xE7]);

        let p_no_eob = CcittParams {
            k: -1,
            columns: 8,
            rows: 3,
            end_of_block: false,
            ..Default::default()
        };
        let out_no_eob = decode_test(&bits.out, &p_no_eob).unwrap();
        assert_eq!(out_no_eob, vec![0xE7, 0xE7, 0xFF]);
    }

    #[test]
    fn from_dict_parses_all_ccitt_decode_parms() {
        let defaults = CcittParams::from_dict(None);
        assert_eq!(defaults.k, 0);
        assert_eq!(defaults.columns, 1728);
        assert_eq!(defaults.rows, 0);
        assert!(!defaults.black_is_1);
        assert!(!defaults.byte_align);
        assert!(!defaults.end_of_line);
        assert!(defaults.end_of_block);
        assert_eq!(defaults.damaged_rows_before_error, None);

        let mut dict = PdfDict::new();
        dict.insert(
            zpdf_core::PdfName::new("K"),
            zpdf_core::PdfObject::Integer(4),
        );
        dict.insert(
            zpdf_core::PdfName::new("Columns"),
            zpdf_core::PdfObject::Integer(640),
        );
        dict.insert(
            zpdf_core::PdfName::new("Rows"),
            zpdf_core::PdfObject::Integer(480),
        );
        dict.insert(
            zpdf_core::PdfName::new("BlackIs1"),
            zpdf_core::PdfObject::Bool(true),
        );
        dict.insert(
            zpdf_core::PdfName::new("EncodedByteAlign"),
            zpdf_core::PdfObject::Bool(true),
        );
        dict.insert(
            zpdf_core::PdfName::new("EndOfLine"),
            zpdf_core::PdfObject::Bool(true),
        );
        dict.insert(
            zpdf_core::PdfName::new("EndOfBlock"),
            zpdf_core::PdfObject::Bool(false),
        );
        dict.insert(
            zpdf_core::PdfName::new("DamagedRowsBeforeError"),
            zpdf_core::PdfObject::Integer(3),
        );

        let parsed = CcittParams::from_dict(Some(&dict));
        assert_eq!(parsed.k, 4);
        assert_eq!(parsed.columns, 640);
        assert_eq!(parsed.rows, 480);
        assert!(parsed.black_is_1);
        assert!(parsed.byte_align);
        assert!(parsed.end_of_line);
        assert!(!parsed.end_of_block);
        assert_eq!(parsed.damaged_rows_before_error, Some(3));
    }
}
