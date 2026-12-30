//! JBIG2Decode — ITU-T T.88 bi-level image decoding (embedded PDF profile).
//!
//! Pure Rust, zero deps. Covers the full set of region flavours seen in
//! real-world PDFs: segment headers, the MQ arithmetic decoder (Annex E),
//! generic regions (GB templates 0–3, with/without TPGDON), generic refinement
//! regions (GR templates 0–1, TPGRON), symbol dictionaries (arithmetic and
//! Huffman, with refinement/aggregation), text regions (arithmetic and Huffman,
//! with per-instance refinement), pattern dictionaries and halftone regions,
//! custom and standard Huffman tables (Annex B, tables B.1–B.15), page
//! assembly, and the PDF embedding rules (optional `/JBIG2Globals` stream
//! processed first). MMR-coded regions reuse the sibling CCITT Group 4 decoder.
//! A region that fails to decode renders blank with a warning rather than
//! failing the whole image; corrupt mandatory structures (segment headers,
//! page info) are hard errors.
//!
//! Output follows the PDF sample convention for 1-bpc images: packed MSB-first
//! rows of `ceil(width/8)` bytes with **black = 0** / white = 1. JBIG2's
//! native polarity is 1 = black, so bits are inverted when packing.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use tracing::{debug, warn};
use zpdf_core::{Error, PdfDict, PdfObject, Result};

use crate::filters::DecodeBudget;

/// Output-size safety cap for the packed page bitmap (matches the sibling
/// CCITT decoder and the ParseLimits::max_stream_bytes default).
const MAX_OUTPUT: usize = 256 * 1024 * 1024;
/// Hard cap on any single bitmap's pixel count (page, region, or symbol).
/// `ParseLimits::max_image_pixels` tightens it per decode. [`PixelLimits`]
/// accounts for retained storage separately, including row padding.
const MAX_BITMAP_PIXELS: usize = 1 << 28;
/// Region drawing (halftone pattern placement, text-region symbol placement)
/// may composite at most this many passes over the largest page or region
/// bitmap of the decode. Real streams tile their patterns and glyphs; a grid
/// or instance list that piles placements onto one spot is a hang vector,
/// since its cost is placements × pattern area, not output area.
const DRAW_BUDGET_FACTOR: u64 = 64;
/// Floor of the drawing budget, so small pages and dictionaries decoded
/// before any page (globals) are never constrained by the factor alone.
const DRAW_BUDGET_FLOOR: u64 = 1 << 26;
/// Plausibility bound on any declared width/height/placement (mirrors the
/// CCITT decoder's /Columns bound).
const MAX_DIMENSION: usize = 1 << 20;
/// Cap on the symbols a single dictionary may declare. The MQ decoder never
/// runs out of input (it feeds 1-bits forever), so every decode loop must be
/// bounded by a checked header-declared count, not by data exhaustion.
const MAX_SYMBOLS: usize = 1 << 18;
/// Cap on text-region symbol instances (same rationale as [`MAX_SYMBOLS`]).
const MAX_INSTANCES: usize = 1 << 22;
/// Per-segment MQ decode iteration budget: caps the number of `mq.decode()`
/// calls in arithmetic-coded regions to prevent hangs on pathological inputs
/// (huge declared dimensions + tiny compressed payload). Computed per segment
/// based on payload size: even highly compressible data requires roughly 1 bit
/// per 16 output pixels (MQ symbols are cheap but not free), so a reasonable
/// upper bound is `payload_bytes * 8 * 1024`. This covers real PDFs while
/// failing fast on fuzzer bombs (e.g., 38-byte payloads declaring 1M pixels).
fn mq_iteration_budget(payload_bytes: usize) -> usize {
    // Base budget: 8K iterations per payload byte (covers 1 bit per 16 pixels).
    // Clamp to [1K, 64M] so tiny payloads don't loop forever and huge payloads
    // don't wrap. Real encoders stay well below this; adversarial ones abort fast.
    payload_bytes
        .saturating_mul(8 * 1024)
        .clamp(1024, 64 * 1024 * 1024)
}

/// Cap on past-EOF / post-marker synthetic `0xFF00` byte-ins in `MqDecoder`.
/// Even a 100M-pixel all-white image with every trailing `0xFF 0x7F` pair
/// trimmed needs at most ~382 synthetic bytes at state 45 (`Qe = 1`); 4,096
/// leaves >10× headroom while aborting state-0 EOF spins quickly.
const MQ_MAX_EOF_BYTE_INS: u32 = 4096;

/// Effective byte length of an MQ codestream up to the first marker code
/// (`0xFF` followed by a byte `> 0x8F`, such as `0xFF 0xAC`). Per T.88 E.3.4
/// (`BYTEIN`), `bp` never advances past a marker code, so trailing bytes after
/// it are unreachable and must not inflate the scalar operation budget.
fn mq_effective_len(data: &[u8]) -> usize {
    for i in 0..data.len() {
        if data[i] == 0xFF && data.get(i + 1).copied().unwrap_or(0xFF) > 0x8F {
            return i.saturating_add(2).min(data.len());
        }
    }
    data.len()
}

/// Budget for scalar (non-MPS-run) `MqDecoder::decode()` calls derived from
/// the reachable payload size. Uniform runs handled by O(1) `decode_mps_run()`
/// do not spend this budget, so valid sparse 300-dpi pages succeed in
/// milliseconds while adversarial tiny payloads that defeat uniform runs
/// (custom causal AT pixels, alternating MPS contexts, noisy refinement) abort
/// fast instead of burning tens of seconds on tens of millions of scalar calls.
fn mq_scalar_budget(effective_bytes: usize) -> usize {
    effective_bytes
        .saturating_mul(8 * 1024)
        .clamp(16 * 1024, MAX_BITMAP_PIXELS)
}

/// Budget for one immediate generic or refinement region: never less than one
/// MQ decision per pixel plus one typical-prediction decision per row. A
/// sparse 300-dpi page (one signature on a 2550x3300 region) codes to a few
/// dozen bytes, far below its pixel count; the declared area is already
/// bounded by the bitmap pixel limit, so it caps the work instead.
fn region_iteration_budget(payload_bytes: usize, width: usize, height: usize) -> usize {
    let area = width
        .saturating_mul(height)
        .saturating_add(height)
        .min(MAX_BITMAP_PIXELS + MAX_BITMAP_PIXELS / 8);
    mq_iteration_budget(payload_bytes).max(area)
}

/// Parsed `/DecodeParms` for a JBIG2Decode filter.
pub struct Jbig2Params {
    /// Decoded bytes of the `/JBIG2Globals` stream, if any. The stream is an
    /// indirect reference the filter layer cannot chase, so the parser inlines
    /// its decoded bytes as a string before the dict reaches this layer.
    pub globals: Option<Vec<u8>>,
}

impl Jbig2Params {
    pub fn from_dict(params: Option<&PdfDict>) -> Self {
        let globals = params.and_then(|p| match p.get("JBIG2Globals") {
            Some(PdfObject::String(s)) => Some(s.0.clone()),
            Some(PdfObject::Stream(st)) => Some(st.data.to_vec()),
            Some(other) => {
                warn!(
                    "JBIG2Decode: /JBIG2Globals is {} (expected an inlined stream); ignored",
                    other.type_name()
                );
                None
            }
            None => None,
        });
        Jbig2Params { globals }
    }
}

/// Decode an embedded JBIG2 stream into packed 1-bpp rows (PDF polarity).
///
/// M2 Fix: Now tracks cumulative budget to prevent decompression bombs. The
/// budget is threaded through to nested CCITT MMR decoding within JBIG2.
/// `max_image_pixels` (from `ParseLimits`) caps every bitmap and halftone grid
/// the decoder allocates, the page included.
pub fn decode(
    data: &[u8],
    params: &Jbig2Params,
    max_image_pixels: u64,
    budget: &mut DecodeBudget,
) -> Result<Vec<u8>> {
    let mut dec = Decoder::new(budget, max_image_pixels);
    if let Some(globals) = &params.globals {
        dec.process_segments(globals)?;
    }
    dec.process_segments(data)?;
    dec.into_packed_output()
}

fn err(msg: impl std::fmt::Display) -> Error {
    Error::StreamDecode(format!("JBIG2Decode: {msg}"))
}

/// Per-decode pixel limits shared by every segment of one stream.
struct PixelLimits {
    /// Cap on any single bitmap or halftone grid: [`MAX_BITMAP_PIXELS`]
    /// tightened by `ParseLimits::max_image_pixels`.
    max_pixels: usize,
    /// Generic, refinement, and halftone pixel work across globals and all page
    /// segments. Two bitmap passes cover one full-sized region (or one
    /// max-sized halftone grid) plus row predictions; unlike the per-region MQ
    /// allowance this is never replenished.
    region_work: u64,
    region_work_limit: u64,
    /// Pixels composited so far by the region drawing loops.
    drawn: u64,
    /// Ceiling for `drawn`: [`DRAW_BUDGET_FACTOR`] passes over the largest
    /// page or region bitmap seen, and at least [`DRAW_BUDGET_FLOOR`].
    draw_limit: u64,
    /// Bytes retained by intermediate regions and dictionaries.
    retained: u64,
    /// Cumulative cap for `retained`. One bitmap is capped by `max_pixels`;
    /// this bounds the *sum* so many small-but-legal segments cannot exhaust
    /// memory.
    retained_limit: u64,
    /// Addresses of shared (`Rc`) bitmaps already charged to `retained`, so a
    /// symbol re-exported by several dictionaries is paid for once. Retained
    /// bitmaps live until the decode ends, so an address is never reused.
    charged: HashSet<usize>,
}

/// Bytes charged per retained bitmap on top of its storage: the `Bitmap`
/// header and its `Rc` allocation.
const RETAINED_BITMAP_OVERHEAD: u64 = 64;

impl PixelLimits {
    fn new(max_image_pixels: u64) -> Self {
        Self {
            max_pixels: usize::try_from(max_image_pixels)
                .unwrap_or(usize::MAX)
                .min(MAX_BITMAP_PIXELS),
            region_work: 0,
            region_work_limit: max_image_pixels
                .min(MAX_BITMAP_PIXELS as u64)
                .saturating_mul(2),
            drawn: 0,
            draw_limit: DRAW_BUDGET_FLOOR,
            retained: 0,
            retained_limit: (usize::try_from(max_image_pixels).unwrap_or(usize::MAX) as u64)
                .saturating_mul(4)
                .max(64 * 1024 * 1024),
            charged: HashSet::new(),
        }
    }

    /// Reject a `width`×`height` bitmap (or grid) above the pixel cap.
    fn check(&self, width: usize, height: usize, what: &str) -> Result<()> {
        match width.checked_mul(height) {
            Some(p) if p <= self.max_pixels => Ok(()),
            _ => Err(err(format!(
                "{what} {width}x{height} exceeds the {}-pixel limit",
                self.max_pixels
            ))),
        }
    }

    /// Charge cumulative pixel work before allocation or traversal loops, even
    /// if decoding later fails.
    fn charge_region_work(&mut self, work: u64) -> Result<()> {
        self.region_work = self.region_work.saturating_add(work);
        self.check_region_work()
    }

    /// Charge before allocation or pixel loops, even if decoding later fails.
    fn charge_region(&mut self, width: usize, height: usize) -> Result<()> {
        self.charge_region_work(
            (width as u64)
                .saturating_mul(height as u64)
                .saturating_add(height as u64),
        )
    }

    fn check_region_work(&self) -> Result<()> {
        if self.region_work > self.region_work_limit {
            return Err(err("cumulative region decoding exceeded pixel-work budget"));
        }
        Ok(())
    }

    /// Extend the drawing budget to cover a destination of `area` pixels.
    fn cover(&mut self, area: usize) {
        self.draw_limit = self
            .draw_limit
            .max((area as u64).saturating_mul(DRAW_BUDGET_FACTOR));
    }

    /// Check, before allocating, that `bytes` more would still fit the
    /// retention budget. Nothing is charged.
    fn reserve(&self, bytes: u64, what: &str) -> Result<()> {
        if self.retained.saturating_add(bytes) > self.retained_limit {
            return Err(err(format!(
                "retained {what} would exceed the {}-byte budget",
                self.retained_limit
            )));
        }
        Ok(())
    }

    /// Account for bitmap bytes kept alive for later segments.
    fn retain(&mut self, bytes: u64, what: &str) -> Result<()> {
        self.reserve(bytes, what)?;
        self.retained += bytes;
        Ok(())
    }

    /// Account for an owned bitmap kept alive for later segments.
    fn retain_bitmap(&mut self, bm: &Bitmap, what: &str) -> Result<()> {
        self.retain(Bitmap::retention_bytes(bm.width, bm.height), what)
    }

    /// Account for a dictionary's list of shared bitmaps: one pointer slot per
    /// entry, each newly retained bitmap once, and any saved coding contexts.
    /// A rejected dictionary drops its bitmaps, so commit addresses only
    /// after the entire export list fits.
    fn retain_shared(
        &mut self,
        bitmaps: &[Rc<Bitmap>],
        context_bytes: u64,
        what: &str,
    ) -> Result<()> {
        let mut bytes = (std::mem::size_of_val(bitmaps) as u64).saturating_add(context_bytes);
        let mut pending = HashSet::new();
        for bm in bitmaps {
            let addr = Rc::as_ptr(bm) as usize;
            if !self.charged.contains(&addr) && pending.insert(addr) {
                bytes = bytes.saturating_add(Bitmap::retention_bytes(bm.width, bm.height));
            }
        }
        self.retain(bytes, what)?;
        self.charged.extend(pending);
        Ok(())
    }

    /// Account for `pixels` about to be composited. Once the budget is spent
    /// every later placement fails too, so the offending region (and any
    /// after it) renders blank instead of spinning.
    fn charge(&mut self, pixels: usize) -> Result<()> {
        self.drawn = self.drawn.saturating_add(pixels as u64);
        if self.drawn > self.draw_limit {
            return Err(err(format!(
                "region drawing exceeded the {}-pixel budget",
                self.draw_limit
            )));
        }
        Ok(())
    }
}

/// All newly decoded symbols stay live until the export flags are read.
/// Check their cumulative pixel and storage limits independently.
#[derive(Default)]
struct SymbolBudget {
    pixels: usize,
    bytes: u64,
}

impl SymbolBudget {
    fn reserve(&mut self, limits: &PixelLimits, width: usize, height: usize) -> Result<()> {
        self.pixels = self.pixels.saturating_add(width.saturating_mul(height));
        if self.pixels > limits.max_pixels {
            return Err(err("symbol dictionary exceeds the pixel limit"));
        }
        self.bytes = self
            .bytes
            .saturating_add(Bitmap::retention_bytes(width, height));
        limits.reserve(self.bytes, "symbol dictionary")
    }
}

// ---------------------------------------------------------------------------
// Bitmaps — bit-packed MSB-first `u64` rows (0 = white, 1 = black, JBIG2
// native polarity). Trailing padding bits past `width` in the last word of
// each row are always kept 0. Modeled after `hayro-jbig2`'s `bitmap.rs`.
// ---------------------------------------------------------------------------

const WORD_BITS: usize = 64;

#[inline]
fn tail_word_mask(width: usize) -> u64 {
    let rem = width & (WORD_BITS - 1);
    if rem == 0 {
        u64::MAX
    } else {
        u64::MAX << (WORD_BITS - rem)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Bitmap {
    width: usize,
    height: usize,
    /// `u64` words per row (`width.div_ceil(64)`).
    stride: usize,
    words: Vec<u64>,
}

impl Bitmap {
    fn words_per_row(width: usize) -> usize {
        width.div_ceil(WORD_BITS)
    }

    /// Keep the one-byte-per-pixel budget floor, but cover the full padded
    /// word when a row is narrower than eight pixels.
    fn retention_bytes(width: usize, height: usize) -> u64 {
        let row_bytes = Self::words_per_row(width) as u64 * std::mem::size_of::<u64>() as u64;
        row_bytes
            .max(width as u64)
            .saturating_mul(height as u64)
            .saturating_add(RETAINED_BITMAP_OVERHEAD)
    }

    fn new(width: usize, height: usize, fill: u8) -> Result<Self> {
        let _pixels = width
            .checked_mul(height)
            .filter(|&p| p <= MAX_BITMAP_PIXELS)
            .ok_or_else(|| err(format!("bitmap {width}x{height} exceeds the pixel limit")))?;
        let stride = Self::words_per_row(width);
        let word_count = stride.saturating_mul(height);
        let mut words = if fill == 0 {
            vec![0u64; word_count]
        } else {
            vec![u64::MAX; word_count]
        };
        if fill != 0 && stride > 0 {
            let mask = tail_word_mask(width);
            if mask != u64::MAX {
                for y in 0..height {
                    words[y * stride + stride - 1] &= mask;
                }
            }
        }
        Ok(Self {
            width,
            height,
            stride,
            words,
        })
    }

    #[inline]
    fn pixel_count(&self) -> usize {
        self.width.saturating_mul(self.height)
    }

    fn resize_rows(&mut self, new_h: usize, fill: u8) {
        if new_h <= self.height {
            return;
        }
        let old_h = self.height;
        let fill_word = if fill == 0 { 0u64 } else { u64::MAX };
        self.words.resize(new_h * self.stride, fill_word);
        if fill != 0 && self.stride > 0 {
            let mask = tail_word_mask(self.width);
            if mask != u64::MAX {
                for y in old_h..new_h {
                    self.words[y * self.stride + self.stride - 1] &= mask;
                }
            }
        }
        self.height = new_h;
    }

    /// Pixel value with all-white (0) outside the bitmap, as the generic
    /// decoding templates require at the edges.
    #[inline(always)]
    fn get(&self, x: i64, y: i64) -> u8 {
        if x < 0 || y < 0 || x >= self.width as i64 || y >= self.height as i64 {
            0
        } else {
            let xu = x as usize;
            let yu = y as usize;
            ((self.words[yu * self.stride + (xu >> 6)] >> (63 - (xu & 63))) & 1) as u8
        }
    }

    /// Load 64 MSB-first pixels starting at signed coordinate `(x, y)`; bits
    /// outside the bitmap are 0 (trailing padding past `width` is always 0).
    #[inline(always)]
    fn load_word_signed(&self, x: i64, y: i64) -> u64 {
        if y < 0
            || y >= self.height as i64
            || x >= self.width as i64
            || x <= -64
            || self.stride == 0
        {
            return 0;
        }
        let row = &self.words[(y as usize) * self.stride..(y as usize + 1) * self.stride];
        if x >= 0 {
            let xu = x as usize;
            let widx = xu >> 6;
            let bit = xu & 63;
            let hi = row.get(widx).copied().unwrap_or(0);
            if bit == 0 {
                hi
            } else {
                let lo = row.get(widx + 1).copied().unwrap_or(0);
                (hi << bit) | (lo >> (64 - bit))
            }
        } else {
            let shift = (-x) as u32;
            row[0] >> shift
        }
    }

    #[inline(always)]
    fn set(&mut self, x: usize, y: usize, v: u8) {
        let idx = y * self.stride + (x >> 6);
        let bit = 1u64 << (63 - (x & 63));
        if v != 0 {
            self.words[idx] |= bit;
        } else {
            self.words[idx] &= !bit;
        }
    }

    #[inline(always)]
    fn get_row_byte(&self, y: usize, byte_idx: usize) -> u32 {
        let word_idx = byte_idx >> 3;
        if word_idx >= self.stride {
            return 0;
        }
        let shift = (7 - (byte_idx & 7)) * 8;
        ((self.words[y * self.stride + word_idx] >> shift) & 0xFF) as u32
    }

    #[inline(always)]
    fn set_row_byte(&mut self, y: usize, byte_idx: usize, value: u8) {
        let word_idx = byte_idx >> 3;
        let shift = (7 - (byte_idx & 7)) * 8;
        let idx = y * self.stride + word_idx;
        let mask = 0xFFu64 << shift;
        self.words[idx] = (self.words[idx] & !mask) | ((value as u64) << shift);
    }

    #[inline]
    fn copy_row_above(&mut self, y: usize) {
        if y > 0 && self.stride > 0 {
            let s = self.stride;
            self.words.copy_within((y - 1) * s..y * s, y * s);
        }
    }
}

/// Apply JBIG2 combination operator `op` to `d` and `s` under bitmask `mask`.
#[inline(always)]
fn combine_word_masked(d: u64, s: u64, op: u8, mask: u64) -> u64 {
    let combined = match op {
        0 => d | s,
        1 => d & s,
        2 => d ^ s,
        3 => !(d ^ s),
        _ => s,
    };
    (d & !mask) | (combined & mask)
}

/// Combine `len` bits starting at `src_bit` of `src_row` into `dst_row`
/// starting at `dst_bit` using JBIG2 combination operator `op`.
#[inline]
fn combine_row_bits(
    dst_row: &mut [u64],
    dst_bit: usize,
    src_row: &[u64],
    src_bit: usize,
    mut len: usize,
    op: u8,
) {
    if len == 0 {
        return;
    }
    if (dst_bit & 63) == 0 && (src_bit & 63) == 0 {
        let mut dw = dst_bit >> 6;
        let mut sw = src_bit >> 6;
        let full_words = len >> 6;
        match op {
            0 => {
                for i in 0..full_words {
                    dst_row[dw + i] |= src_row[sw + i];
                }
            }
            1 => {
                for i in 0..full_words {
                    dst_row[dw + i] &= src_row[sw + i];
                }
            }
            2 => {
                for i in 0..full_words {
                    dst_row[dw + i] ^= src_row[sw + i];
                }
            }
            3 => {
                for i in 0..full_words {
                    dst_row[dw + i] = !(dst_row[dw + i] ^ src_row[sw + i]);
                }
            }
            _ => {
                dst_row[dw..dw + full_words].copy_from_slice(&src_row[sw..sw + full_words]);
            }
        }
        dw += full_words;
        sw += full_words;
        let rem = len & 63;
        if rem > 0 {
            let mask = u64::MAX << (64 - rem);
            dst_row[dw] = combine_word_masked(dst_row[dw], src_row[sw], op, mask);
        }
        return;
    }

    let mut d_pos = dst_bit;
    let mut s_pos = src_bit;
    while len > 0 {
        let d_off = d_pos & 63;
        let chunk = len.min(64 - d_off);
        let s_word_idx = s_pos >> 6;
        let s_off = s_pos & 63;
        let mut s_bits = src_row[s_word_idx] << s_off;
        if s_off + chunk > 64 {
            s_bits |= src_row[s_word_idx + 1] >> (64 - s_off);
        }
        let shifted_src = s_bits >> d_off;
        let mask = if chunk == 64 {
            u64::MAX
        } else {
            ((1u64 << chunk) - 1) << (64 - d_off - chunk)
        };
        let d_word = &mut dst_row[d_pos >> 6];
        *d_word = combine_word_masked(*d_word, shifted_src, op, mask);
        d_pos += chunk;
        s_pos += chunk;
        len -= chunk;
    }
}

/// Combine `src` onto `dst` at (x0, y0) with a JBIG2 combination operator
/// (0 = OR, 1 = AND, 2 = XOR, 3 = XNOR, 4 = REPLACE), clipping to `dst`.
fn compose_bitmap(dst: &mut Bitmap, src: &Bitmap, x0: usize, y0: usize, op: u8) {
    if x0 >= dst.width || y0 >= dst.height || src.width == 0 || src.height == 0 {
        return;
    }
    let w = src.width.min(dst.width - x0);
    let h = src.height.min(dst.height - y0);
    let ds = dst.stride;
    let ss = src.stride;
    for sy in 0..h {
        let py = y0 + sy;
        combine_row_bits(
            &mut dst.words[py * ds..(py + 1) * ds],
            x0,
            &src.words[sy * ss..(sy + 1) * ss],
            0,
            w,
            op,
        );
    }
}

/// Composite `src` onto `dst` with its top-left corner at (x0, y0), which may
/// lie partly or wholly outside `dst`, using a combination operator (0 = OR,
/// 1 = AND, 2 = XOR, 3 = XNOR, 4+ = REPLACE). Places halftone patterns and
/// text-region symbols (SBCOMBOP only spans 0–3). Only the overlapping
/// rectangle is visited, and its area is charged to the drawing budget first,
/// so a placement costs what it draws rather than the full source area.
fn draw_clipped(
    dst: &mut Bitmap,
    src: &Bitmap,
    x0: i64,
    y0: i64,
    op: u8,
    pixels: &mut PixelLimits,
) -> Result<()> {
    // Overlap in destination coordinates; empty when `src` misses `dst`.
    let dx0 = x0.max(0);
    let dy0 = y0.max(0);
    let dx1 = x0.saturating_add(src.width as i64).min(dst.width as i64);
    let dy1 = y0.saturating_add(src.height as i64).min(dst.height as i64);
    if dx0 >= dx1 || dy0 >= dy1 {
        return Ok(());
    }
    let (w, h) = ((dx1 - dx0) as usize, (dy1 - dy0) as usize);
    pixels.charge(w * h)?;
    let (sx0, sy0) = ((dx0 - x0) as usize, (dy0 - y0) as usize);
    let (dx0, dy0) = (dx0 as usize, dy0 as usize);
    let ds = dst.stride;
    let ss = src.stride;
    for row in 0..h {
        let sy = sy0 + row;
        let dy = dy0 + row;
        combine_row_bits(
            &mut dst.words[dy * ds..(dy + 1) * ds],
            dx0,
            &src.words[sy * ss..(sy + 1) * ss],
            sx0,
            w,
            op,
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// MQ arithmetic decoder (T.88 Annex E, software conventions).
// ---------------------------------------------------------------------------

/// (Qe, NMPS, NLPS, SWITCH) — T.88 Table E.1.
#[rustfmt::skip]
const QE_TABLE: [(u16, u8, u8, u8); 47] = [
    (0x5601,  1,  1, 1), (0x3401,  2,  6, 0), (0x1801,  3,  9, 0), (0x0AC1,  4, 12, 0),
    (0x0521,  5, 29, 0), (0x0221, 38, 33, 0), (0x5601,  7,  6, 1), (0x5401,  8, 14, 0),
    (0x4801,  9, 14, 0), (0x3801, 10, 14, 0), (0x3001, 11, 17, 0), (0x2401, 12, 18, 0),
    (0x1C01, 13, 20, 0), (0x1601, 29, 21, 0), (0x5601, 15, 14, 1), (0x5401, 16, 14, 0),
    (0x5101, 17, 15, 0), (0x4801, 18, 16, 0), (0x3801, 19, 17, 0), (0x3401, 20, 18, 0),
    (0x3001, 21, 19, 0), (0x2801, 22, 19, 0), (0x2401, 23, 20, 0), (0x2201, 24, 21, 0),
    (0x1C01, 25, 22, 0), (0x1801, 26, 23, 0), (0x1601, 27, 24, 0), (0x1401, 28, 25, 0),
    (0x1201, 29, 26, 0), (0x1101, 30, 27, 0), (0x0AC1, 31, 28, 0), (0x09C1, 32, 29, 0),
    (0x08A1, 33, 30, 0), (0x0521, 34, 31, 0), (0x0441, 35, 32, 0), (0x02A1, 36, 33, 0),
    (0x0221, 37, 34, 0), (0x0141, 38, 35, 0), (0x0111, 39, 36, 0), (0x0085, 40, 37, 0),
    (0x0049, 41, 38, 0), (0x0025, 42, 39, 0), (0x0015, 43, 40, 0), (0x0009, 44, 41, 0),
    (0x0005, 45, 42, 0), (0x0001, 45, 43, 0), (0x5601, 46, 46, 0),
];

/// MQ decoder. Exhausted input feeds 0xFF bytes per the spec, so decoding
/// never fails mid-stream; the loops above are bounded by declared counts.
/// Per-context adaptive state is packed one byte per context: `index << 1 |
/// mps` (index < 47). A decode budget caps total operations to prevent hangs.
struct MqDecoder<'a> {
    data: &'a [u8],
    bp: usize,
    chigh: u32,
    clow: u32,
    ct: i32,
    a: u32,
    /// Total symbols decoded (incremented by 1 on scalar `decode()` and by
    /// `count` on O(1) `decode_mps_run()`).
    decode_count: usize,
    decode_budget: usize,
    /// Scalar (per-symbol) `decode()` calls only, bounded by reachable payload
    /// size so tiny adversarial streams cannot burn millions of scalar steps.
    scalar_count: usize,
    scalar_budget: usize,
    /// Number of synthetic `0xFF00` byte-ins triggered at EOF or after a marker.
    eof_byte_ins: u32,
}

impl<'a> MqDecoder<'a> {
    fn new(data: &'a [u8], budget: usize) -> Self {
        // INITDEC (T.88 E.3.5).
        let scalar_budget = mq_scalar_budget(mq_effective_len(data));
        let mut d = MqDecoder {
            data,
            bp: 0,
            chigh: 0,
            clow: 0,
            ct: 0,
            a: 0,
            decode_count: 0,
            decode_budget: budget,
            scalar_count: 0,
            scalar_budget,
            eof_byte_ins: 0,
        };
        d.chigh = d.byte_at(0) as u32;
        d.byte_in();
        d.chigh = ((d.chigh << 7) & 0xFFFF) | ((d.clow >> 9) & 0x7F);
        d.clow = (d.clow << 7) & 0xFFFF;
        d.ct -= 7;
        d.a = 0x8000;
        d
    }

    /// Past the end of the data the spec feeds 1-bits (0xFF bytes) forever.
    #[inline]
    fn byte_at(&self, i: usize) -> u8 {
        self.data.get(i).copied().unwrap_or(0xFF)
    }

    /// BYTEIN (T.88 E.3.4) with 0xFF stuffing.
    fn byte_in(&mut self) {
        if self.byte_at(self.bp) == 0xFF {
            if self.byte_at(self.bp + 1) > 0x8F {
                self.clow += 0xFF00;
                self.ct = 8;
                self.eof_byte_ins = self.eof_byte_ins.saturating_add(1);
            } else {
                self.bp += 1;
                self.clow += (self.byte_at(self.bp) as u32) << 9;
                self.ct = 7;
            }
        } else {
            self.bp += 1;
            self.clow += (self.byte_at(self.bp) as u32) << 8;
            self.ct = 8;
        }
        if self.clow > 0xFFFF {
            self.chigh += self.clow >> 16;
            self.clow &= 0xFFFF;
        }
    }

    /// DECODE (T.88 E.3.2): one bit under the adaptive context `cx[idx]`.
    #[inline(always)]
    fn decode(&mut self, cx: &mut [u8], idx: usize) -> Result<u8> {
        self.decode_count += 1;
        if self.decode_count > self.decode_budget {
            return Err(err("MQ decoder exceeded operation budget"));
        }
        self.scalar_count += 1;
        if self.scalar_count > self.scalar_budget {
            return Err(err("MQ decoder exceeded scalar operation budget"));
        }
        if self.eof_byte_ins > MQ_MAX_EOF_BYTE_INS {
            return Err(err("MQ decoder exceeded end-of-stream padding limit"));
        }

        let state = cx[idx];
        let mut i = (state >> 1) as usize;
        let mut mps = state & 1;
        let (qe16, nmps, nlps, switch) = QE_TABLE[i];
        let qe = qe16 as u32;

        let mut a = self.a.wrapping_sub(qe);
        if self.chigh >= qe {
            self.chigh -= qe;
            if a & 0x8000 != 0 {
                self.a = a;
                return Ok(mps);
            }
            let d = if a < qe {
                // Conditional exchange: actually the LPS.
                let lps = 1 ^ mps;
                if switch == 1 {
                    mps = lps;
                }
                i = nlps as usize;
                lps
            } else {
                i = nmps as usize;
                mps
            };
            self.renormalize(&mut a);
            self.a = a;
            cx[idx] = ((i as u8) << 1) | mps;
            return Ok(d);
        }

        // LPS interval selected on the code register.
        let d = if a < qe {
            // Conditional exchange: actually the MPS.
            a = qe;
            i = nmps as usize;
            mps
        } else {
            a = qe;
            let lps = 1 ^ mps;
            if switch == 1 {
                mps = lps;
            }
            i = nlps as usize;
            lps
        };
        self.renormalize(&mut a);
        self.a = a;
        cx[idx] = ((i as u8) << 1) | mps;
        Ok(d)
    }

    /// Batched RENORMD (T.88 E.3.3): shifts `a`, `chigh`, `clow` in batches up
    /// to `self.ct`, bit-identical to the single-bit shift loop.
    #[inline(always)]
    fn renormalize(&mut self, a: &mut u32) {
        while *a & 0x8000 == 0 {
            if self.ct == 0 {
                self.byte_in();
            }
            let shifts_needed = a.leading_zeros() - 16;
            let batch = shifts_needed.min(self.ct as u32);
            *a <<= batch;
            self.chigh = ((self.chigh << batch) | (self.clow >> (16 - batch))) & 0xFFFF;
            self.clow = (self.clow << batch) & 0xFFFF;
            self.ct -= batch as i32;
        }
    }

    /// Decode `count` consecutive MPS symbols under `state` in O(1) when every
    /// symbol stays on the non-renormalizing MPS path and fits the budget
    /// (modeled after `hayro-jbig2`'s `decode_mps_run`, adapted to T.88 Annex E
    /// `chigh` convention).
    #[inline(always)]
    fn decode_mps_run(&mut self, state: u8, count: u32) -> bool {
        let qe = QE_TABLE[(state >> 1) as usize].0 as u32;
        let total_qe = qe * count;
        if self.chigh >= total_qe
            && self.a >= 0x8000 + total_qe
            && self.decode_count.saturating_add(count as usize) <= self.decode_budget
        {
            self.chigh -= total_qe;
            self.a -= total_qe;
            self.decode_count += count as usize;
            true
        } else {
            false
        }
    }
}

// ---------------------------------------------------------------------------
// Arithmetic integer decoding (T.88 Annex A).
// ---------------------------------------------------------------------------

/// Size of each IAx context array (PREV is clamped to 9 bits).
const INT_CTX_SIZE: usize = 512;

/// Read `n` bits under the running PREV context (A.2 step 2).
fn read_int_bits(mq: &mut MqDecoder, cx: &mut [u8], prev: &mut usize, n: u32) -> Result<u32> {
    let mut v = 0u32;
    for _ in 0..n {
        let bit = mq.decode(cx, *prev)? as u32;
        *prev = if *prev < 256 {
            (*prev << 1) | bit as usize
        } else {
            (((*prev << 1) | bit as usize) & 511) | 256
        };
        v = (v << 1) | bit;
    }
    Ok(v)
}

/// IAx integer decoding procedure (T.88 A.2). Returns `None` for OOB.
fn decode_int(mq: &mut MqDecoder, cx: &mut [u8]) -> Result<Option<i64>> {
    let mut prev = 1usize;
    let sign = read_int_bits(mq, cx, &mut prev, 1)?;
    let value = if read_int_bits(mq, cx, &mut prev, 1)? == 0 {
        read_int_bits(mq, cx, &mut prev, 2)? as i64
    } else if read_int_bits(mq, cx, &mut prev, 1)? == 0 {
        read_int_bits(mq, cx, &mut prev, 4)? as i64 + 4
    } else if read_int_bits(mq, cx, &mut prev, 1)? == 0 {
        read_int_bits(mq, cx, &mut prev, 6)? as i64 + 20
    } else if read_int_bits(mq, cx, &mut prev, 1)? == 0 {
        read_int_bits(mq, cx, &mut prev, 8)? as i64 + 84
    } else if read_int_bits(mq, cx, &mut prev, 1)? == 0 {
        read_int_bits(mq, cx, &mut prev, 12)? as i64 + 340
    } else {
        read_int_bits(mq, cx, &mut prev, 32)? as i64 + 4436
    };
    if sign == 1 {
        if value == 0 {
            return Ok(None); // OOB
        }
        return Ok(Some(-value));
    }
    Ok(Some(value))
}

/// IAID decoding procedure (T.88 A.3): a `code_len`-bit symbol ID. The
/// context array must hold `1 << (code_len + 1)` entries.
fn decode_iaid(mq: &mut MqDecoder, cx: &mut [u8], code_len: u32) -> Result<usize> {
    let mut prev = 1usize;
    for _ in 0..code_len {
        let bit = mq.decode(cx, prev)? as usize;
        prev = (prev << 1) | bit;
    }
    Ok(prev - (1usize << code_len))
}

/// `ceil(log2(n))` for n ≥ 1.
fn ceil_log2(n: usize) -> u32 {
    usize::BITS - n.saturating_sub(1).leading_zeros()
}

// ---------------------------------------------------------------------------
// Generic region decoding (T.88 6.2).
// ---------------------------------------------------------------------------

struct GenericParams {
    template: u8,
    tpgdon: bool,
    /// Adaptive template pixels A1..A4 (templates 1–3 use only A1).
    at: [(i8, i8); 4],
    /// Extended template (EXTTEMPLATE=1, GBTEMPLATE=0) AT pixels A1..A12 (T.88 7.4.6.3).
    ext_at: Option<[(i8, i8); 12]>,
}

/// Number of context bits for a generic region template (T.88 6.2.5.3).
#[inline]
fn gb_context_bits(template: u8) -> u32 {
    match template {
        0 => 16,
        1 => 13,
        _ => 10,
    }
}

/// Number of context bits for a generic refinement template (T.88 6.3.5.3).
#[inline]
fn gr_context_bits(r_template: u8) -> u32 {
    if r_template == 0 {
        13
    } else {
        10
    }
}

/// Validate an adaptive template pixel offset (T.88 6.2.5.4 / Figure 7):
/// it must reference an already-decoded pixel (`y < 0`, or `y == 0 && x < 0`).
#[inline]
fn validate_at_pixel(at: (i8, i8)) -> Result<(i8, i8)> {
    if at.1 > 0 || (at.1 == 0 && at.0 >= 0) {
        return Err(err(format!(
            "invalid non-causal adaptive template pixel ({}, {})",
            at.0, at.1
        )));
    }
    Ok(at)
}

#[inline]
fn at_pixel(bm: &Bitmap, x: i64, y: i64, at: (i8, i8)) -> usize {
    bm.get(x + at.0 as i64, y + at.1 as i64) as usize
}

/// Context bit positions for EXTTEMPLATE AT pixels A1..A12 (T.88 6.2.5.7 /
/// Figure 3(b)), aligned with `context0`'s nominal layout so the SLTP context
/// (`0x9B25`) is preserved. Matches `hayro-jbig2` `src/decode/generic.rs`.
const EXTENDED_TEMPLATE_BITS: [u32; 12] = [1, 13, 9, 14, 12, 5, 2, 3, 11, 4, 15, 10];

/// GB extended template 0 context — 16 bits (4 fixed pixels + 12 AT pixels A1..A12).
#[inline]
fn context0_ext(bm: &Bitmap, x: i64, y: i64, at: &[(i8, i8); 12]) -> usize {
    let mut ctx = (bm.get(x - 1, y) as usize)
        | (bm.get(x + 1, y - 1) as usize) << 6
        | (bm.get(x, y - 1) as usize) << 7
        | (bm.get(x - 1, y - 1) as usize) << 8;
    for (i, &bit) in EXTENDED_TEMPLATE_BITS.iter().enumerate() {
        ctx |= at_pixel(bm, x, y, at[i]) << bit;
    }
    ctx
}

/// GB template 0 context — 16 bits, bit layout per T.88 6.2.5.7 (AT pixels
/// A1..A4 occupy bits 4, 10, 11 and 15; nominal AT yields the spec figure).
#[inline]
fn context0(bm: &Bitmap, x: i64, y: i64, at: &[(i8, i8); 4]) -> usize {
    (bm.get(x - 1, y) as usize)
        | (bm.get(x - 2, y) as usize) << 1
        | (bm.get(x - 3, y) as usize) << 2
        | (bm.get(x - 4, y) as usize) << 3
        | at_pixel(bm, x, y, at[0]) << 4
        | (bm.get(x + 2, y - 1) as usize) << 5
        | (bm.get(x + 1, y - 1) as usize) << 6
        | (bm.get(x, y - 1) as usize) << 7
        | (bm.get(x - 1, y - 1) as usize) << 8
        | (bm.get(x - 2, y - 1) as usize) << 9
        | at_pixel(bm, x, y, at[1]) << 10
        | at_pixel(bm, x, y, at[2]) << 11
        | (bm.get(x + 1, y - 2) as usize) << 12
        | (bm.get(x, y - 2) as usize) << 13
        | (bm.get(x - 1, y - 2) as usize) << 14
        | at_pixel(bm, x, y, at[3]) << 15
}

/// GB template 1 context — 13 bits (A1 at bit 3).
#[inline]
fn context1(bm: &Bitmap, x: i64, y: i64, at: &[(i8, i8); 4]) -> usize {
    (bm.get(x - 1, y) as usize)
        | (bm.get(x - 2, y) as usize) << 1
        | (bm.get(x - 3, y) as usize) << 2
        | at_pixel(bm, x, y, at[0]) << 3
        | (bm.get(x + 2, y - 1) as usize) << 4
        | (bm.get(x + 1, y - 1) as usize) << 5
        | (bm.get(x, y - 1) as usize) << 6
        | (bm.get(x - 1, y - 1) as usize) << 7
        | (bm.get(x - 2, y - 1) as usize) << 8
        | (bm.get(x + 2, y - 2) as usize) << 9
        | (bm.get(x + 1, y - 2) as usize) << 10
        | (bm.get(x, y - 2) as usize) << 11
        | (bm.get(x - 1, y - 2) as usize) << 12
}

/// GB template 2 context — 10 bits (A1 at bit 2).
#[inline]
fn context2(bm: &Bitmap, x: i64, y: i64, at: &[(i8, i8); 4]) -> usize {
    (bm.get(x - 1, y) as usize)
        | (bm.get(x - 2, y) as usize) << 1
        | at_pixel(bm, x, y, at[0]) << 2
        | (bm.get(x + 1, y - 1) as usize) << 3
        | (bm.get(x, y - 1) as usize) << 4
        | (bm.get(x - 1, y - 1) as usize) << 5
        | (bm.get(x - 2, y - 1) as usize) << 6
        | (bm.get(x + 1, y - 2) as usize) << 7
        | (bm.get(x, y - 2) as usize) << 8
        | (bm.get(x - 1, y - 2) as usize) << 9
}

/// GB template 3 context — 10 bits, single reference row (A1 at bit 4).
#[inline]
fn context3(bm: &Bitmap, x: i64, y: i64, at: &[(i8, i8); 4]) -> usize {
    (bm.get(x - 1, y) as usize)
        | (bm.get(x - 2, y) as usize) << 1
        | (bm.get(x - 3, y) as usize) << 2
        | (bm.get(x - 4, y) as usize) << 3
        | at_pixel(bm, x, y, at[0]) << 4
        | (bm.get(x + 1, y - 1) as usize) << 5
        | (bm.get(x, y - 1) as usize) << 6
        | (bm.get(x - 1, y - 1) as usize) << 7
        | (bm.get(x - 2, y - 1) as usize) << 8
        | (bm.get(x - 3, y - 1) as usize) << 9
}

/// Context builder for one GB template: (bitmap, x, y, AT pixels) → context.
type ContextFn = fn(&Bitmap, i64, i64, &[(i8, i8); 4]) -> usize;

fn context_fn(template: u8) -> ContextFn {
    match template {
        0 => context0,
        1 => context1,
        2 => context2,
        _ => context3,
    }
}

/// TPGDON pseudo-pixel context value per template (T.88 6.2.5.7).
fn tpgd_context(template: u8) -> usize {
    match template {
        0 => 0x9B25,
        1 => 0x0795,
        2 => 0x00E5,
        _ => 0x0195,
    }
}

/// Decode a generic region bitmap (T.88 6.2.5, arithmetic coding). `cx` must
/// hold `1 << 16` contexts and is shared across calls within one segment
/// (symbol dictionaries decode many bitmaps with one context set).
fn decode_generic(
    mq: &mut MqDecoder,
    cx: &mut [u8],
    width: usize,
    height: usize,
    p: &GenericParams,
    budget: usize,
) -> Result<Bitmap> {
    decode_generic_with_skip(mq, cx, width, height, p, None, budget)
}

#[derive(Clone, Copy)]
struct DefaultTemplateFastParams {
    prev2_initial_shift: u32,
    prev2_initial_mask: u32,
    prev1_shift: u32,
    prev1_initial_mask: u32,
    shift_mask: u32,
    prev2_next_mask: u32,
    prev1_next_mask: u32,
    full_context: u32,
}

/// Bit-exact incremental sliding-window masks for T.88 nominal AT templates
/// 0–3 (credited to `hayro-jbig2`'s `decode/generic.rs`).
const DEFAULT_TEMPLATE0_FAST_PARAMS: DefaultTemplateFastParams = DefaultTemplateFastParams {
    prev2_initial_shift: 6,
    prev2_initial_mask: 0xf800,
    prev1_shift: 0,
    prev1_initial_mask: 0x07f0,
    shift_mask: 0x7bf7,
    prev2_next_mask: 0x0800,
    prev1_next_mask: 0x0010,
    full_context: 0xffff,
};

const DEFAULT_TEMPLATE1_FAST_PARAMS: DefaultTemplateFastParams = DefaultTemplateFastParams {
    prev2_initial_shift: 4,
    prev2_initial_mask: 0x1e00,
    prev1_shift: 1,
    prev1_initial_mask: 0x01f8,
    shift_mask: 0x0efb,
    prev2_next_mask: 0x0200,
    prev1_next_mask: 0x0008,
    full_context: 0x1fff,
};

const DEFAULT_TEMPLATE2_FAST_PARAMS: DefaultTemplateFastParams = DefaultTemplateFastParams {
    prev2_initial_shift: 1,
    prev2_initial_mask: 0x0380,
    prev1_shift: 3,
    prev1_initial_mask: 0x007c,
    shift_mask: 0x01bd,
    prev2_next_mask: 0x0080,
    prev1_next_mask: 0x0004,
    full_context: 0x03ff,
};

const DEFAULT_TEMPLATE3_FAST_PARAMS: DefaultTemplateFastParams = DefaultTemplateFastParams {
    prev2_initial_shift: 0,
    prev2_initial_mask: 0x0000,
    prev1_shift: 1,
    prev1_initial_mask: 0x03f0,
    shift_mask: 0x01f7,
    prev2_next_mask: 0x0000,
    prev1_next_mask: 0x0010,
    full_context: 0x03ff,
};

#[inline]
fn has_default_at_pixels(template: u8, at: &[(i8, i8); 4]) -> bool {
    match template {
        0 => at[0] == (3, -1) && at[1] == (-3, -1) && at[2] == (2, -2) && at[3] == (-2, -2),
        1 => at[0] == (3, -1),
        2 | 3 => at[0] == (2, -1),
        _ => false,
    }
}

/// Fast-path arithmetic generic region decoder for nominal AT templates 0–3
/// without a SKIP bitmap: operates on packed `u64` rows with 64-pixel word-level
/// and 8-pixel byte-level MPS run skipping plus incremental sliding-window
/// context updates (modeled after `hayro-jbig2`'s `decode/generic.rs`).
macro_rules! decode_default_template_fast_loop {
    (
        $bm:expr,
        $mq:expr,
        $cx:expr,
        $tpgdon:expr,
        $tpgd_cx:expr,
        $budget:expr,
        $params:expr
    ) => {{
        const BYTE_BITS: u32 = 8;
        let width = $bm.width;
        let height = $bm.height;
        let stride = $bm.stride;
        let uses_prev2 = ($params).prev2_next_mask != 0;
        let full_bytes = (width - 1) / 8;
        let last_byte_bits = ((width - 1) & 7) + 1;
        let mut ltp = false;
        let mut iterations = 0usize;

        for y in 0..height {
            if $tpgdon {
                iterations += 1;
                if iterations > $budget {
                    return Err(err("generic region MQ decode exceeded iteration budget"));
                }
                ltp ^= $mq.decode($cx, $tpgd_cx)? == 1;
                if ltp {
                    $bm.copy_row_above(y);
                    continue;
                }
            }

            let has_prev2 = uses_prev2 && y >= 2;
            let has_prev1 = y >= 1;
            let mut val_prev2 = if has_prev2 {
                $bm.get_row_byte(y - 2, 0) << ($params).prev2_initial_shift
            } else {
                0
            };
            let mut val_prev1 = if has_prev1 {
                $bm.get_row_byte(y - 1, 0)
            } else {
                0
            };
            let mut context = (val_prev2 & ($params).prev2_initial_mask)
                | ((val_prev1 >> ($params).prev1_shift) & ($params).prev1_initial_mask);

            let mut byte_idx = 0usize;
            while byte_idx < full_bytes {
                // 64-pixel word-level MPS fast-run on aligned word boundaries
                // when both reference rows and their lookahead byte are uniform.
                if (byte_idx & 7) == 0 && byte_idx + 8 <= full_bytes && iterations + 64 <= $budget {
                    let word_idx = byte_idx >> 3;
                    if context == 0 {
                        let p2_zero = !has_prev2
                            || ($bm.words[(y - 2) * stride + word_idx] == 0
                                && $bm.get_row_byte(y - 2, byte_idx + 8) == 0);
                        let p1_zero = !has_prev1
                            || ($bm.words[(y - 1) * stride + word_idx] == 0
                                && $bm.get_row_byte(y - 1, byte_idx + 8) == 0);
                        if p2_zero && p1_zero {
                            let state = $cx[0];
                            if (state & 1) == 0 && $mq.decode_mps_run(state, 64) {
                                iterations += 64;
                                // Output word is already 0 from Bitmap::new.
                                val_prev2 = 0;
                                val_prev1 = 0;
                                byte_idx += 8;
                                continue;
                            }
                        }
                    } else if context == ($params).full_context {
                        let p2_ones = !uses_prev2
                            || (has_prev2
                                && $bm.words[(y - 2) * stride + word_idx] == u64::MAX
                                && $bm.get_row_byte(y - 2, byte_idx + 8) == 0xFF);
                        let p1_ones = has_prev1
                            && $bm.words[(y - 1) * stride + word_idx] == u64::MAX
                            && $bm.get_row_byte(y - 1, byte_idx + 8) == 0xFF;
                        if p2_ones && p1_ones {
                            let state = $cx[context as usize];
                            if (state & 1) == 1 && $mq.decode_mps_run(state, 64) {
                                iterations += 64;
                                $bm.words[y * stride + word_idx] = u64::MAX;
                                val_prev2 = if has_prev2 {
                                    0xFF << ($params).prev2_initial_shift
                                } else {
                                    0
                                };
                                val_prev1 = 0xFF;
                                byte_idx += 8;
                                continue;
                            }
                        }
                    }
                }

                val_prev2 = if has_prev2 {
                    (val_prev2 << BYTE_BITS)
                        | ($bm.get_row_byte(y - 2, byte_idx + 1) << ($params).prev2_initial_shift)
                } else {
                    0
                };
                val_prev1 = if has_prev1 {
                    (val_prev1 << BYTE_BITS) | $bm.get_row_byte(y - 1, byte_idx + 1)
                } else {
                    0
                };

                // 8-pixel byte-level MPS fast-run when the sliding context stays
                // constant across all 8 pixels of this byte.
                if iterations + 8 <= $budget {
                    let prev2_mask = ($params).prev2_next_mask * 0xFF;
                    let prev1_mask = ($params).prev1_next_mask * 0xFF;
                    let incoming_prev2 = val_prev2 & prev2_mask;
                    let incoming_prev1 = (val_prev1 >> ($params).prev1_shift) & prev1_mask;
                    let uniform_color =
                        if context == 0 && incoming_prev2 == 0 && incoming_prev1 == 0 {
                            Some(0u8)
                        } else if context == ($params).full_context
                            && incoming_prev2 == prev2_mask
                            && incoming_prev1 == prev1_mask
                        {
                            Some(1u8)
                        } else {
                            None
                        };
                    if let Some(color) = uniform_color {
                        let state = $cx[context as usize];
                        if (state & 1) == color && $mq.decode_mps_run(state, BYTE_BITS) {
                            iterations += 8;
                            if color == 1 {
                                $bm.set_row_byte(y, byte_idx, 0xFF);
                            }
                            byte_idx += 1;
                            continue;
                        }
                    }
                }

                let mut byte = 0u8;
                for bit in (0..BYTE_BITS).rev() {
                    iterations += 1;
                    if iterations > $budget {
                        return Err(err("generic region MQ decode exceeded iteration budget"));
                    }
                    let pixel = $mq.decode($cx, context as usize)? as u32;
                    byte |= (pixel as u8) << bit;
                    context = ((context & ($params).shift_mask) << 1)
                        | pixel
                        | ((val_prev2 >> bit) & ($params).prev2_next_mask)
                        | ((val_prev1 >> (bit + ($params).prev1_shift))
                            & ($params).prev1_next_mask);
                }
                if byte != 0 {
                    $bm.set_row_byte(y, byte_idx, byte);
                }
                byte_idx += 1;
            }

            val_prev2 <<= BYTE_BITS;
            val_prev1 <<= BYTE_BITS;
            if iterations + last_byte_bits <= $budget {
                let prev2_mask = ($params).prev2_next_mask * 0xFF;
                let prev1_mask = ($params).prev1_next_mask * 0xFF;
                if context == 0
                    && (val_prev2 & prev2_mask) == 0
                    && ((val_prev1 >> ($params).prev1_shift) & prev1_mask) == 0
                {
                    let state = $cx[0];
                    if (state & 1) == 0 && $mq.decode_mps_run(state, last_byte_bits as u32) {
                        iterations += last_byte_bits;
                        continue;
                    }
                }
            }
            let mut byte = 0u8;
            for k in 0..last_byte_bits {
                iterations += 1;
                if iterations > $budget {
                    return Err(err("generic region MQ decode exceeded iteration budget"));
                }
                let pixel = $mq.decode($cx, context as usize)? as u32;
                byte |= (pixel as u8) << (7 - k);
                context = ((context & ($params).shift_mask) << 1)
                    | pixel
                    | ((val_prev2 >> (7 - k)) & ($params).prev2_next_mask)
                    | ((val_prev1 >> (7 + ($params).prev1_shift - k as u32))
                        & ($params).prev1_next_mask);
            }
            if byte != 0 {
                $bm.set_row_byte(y, full_bytes, byte);
            }
        }
    }};
}

/// Generic region decoder with an optional `SKIP` bitmap (T.88 6.2.5.7 step
/// 3a / Annex C.5 Table C.4). Pixels where `skip` is non-zero stay 0 without
/// consuming an MQ decision.
fn decode_generic_with_skip(
    mq: &mut MqDecoder,
    cx: &mut [u8],
    width: usize,
    height: usize,
    p: &GenericParams,
    skip: Option<&Bitmap>,
    budget: usize,
) -> Result<Bitmap> {
    // Without TPGDON or SKIP every pixel costs one iteration, so a region
    // larger than the budget is bound to fail; fail before allocating it.
    if !p.tpgdon && skip.is_none() && width.saturating_mul(height) > budget {
        return Err(err("generic region MQ decode exceeded iteration budget"));
    }
    let mut bm = Bitmap::new(width, height, 0)?;
    if width == 0 || height == 0 {
        return Ok(bm);
    }
    let tpgd_cx = tpgd_context(p.template);
    if skip.is_none() && p.ext_at.is_none() && has_default_at_pixels(p.template, &p.at) {
        match p.template {
            0 => decode_default_template_fast_loop!(
                bm,
                mq,
                cx,
                p.tpgdon,
                tpgd_cx,
                budget,
                DEFAULT_TEMPLATE0_FAST_PARAMS
            ),
            1 => decode_default_template_fast_loop!(
                bm,
                mq,
                cx,
                p.tpgdon,
                tpgd_cx,
                budget,
                DEFAULT_TEMPLATE1_FAST_PARAMS
            ),
            2 => decode_default_template_fast_loop!(
                bm,
                mq,
                cx,
                p.tpgdon,
                tpgd_cx,
                budget,
                DEFAULT_TEMPLATE2_FAST_PARAMS
            ),
            _ => decode_default_template_fast_loop!(
                bm,
                mq,
                cx,
                p.tpgdon,
                tpgd_cx,
                budget,
                DEFAULT_TEMPLATE3_FAST_PARAMS
            ),
        }
        return Ok(bm);
    }

    let ctx_at = context_fn(p.template);
    let mut ltp = false;
    let mut iterations = 0usize;

    // When every active AT pixel is causal and there is no SKIP map, any row
    // preceded by at least `max_lookback_y` all-white rows has `ctx == 0`
    // while the current row remains white, enabling O(1) 64-pixel MPS runs.
    let active_at: &[(i8, i8)] = if let Some(ext_at) = &p.ext_at {
        ext_at
    } else if p.template == 0 {
        &p.at[..4]
    } else {
        &p.at[..1]
    };
    let all_causal = active_at
        .iter()
        .all(|&(ax, ay)| ay < 0 || (ay == 0 && ax < 0));
    let mut max_lookback_y: usize = if p.template == 3 { 1 } else { 2 };
    if all_causal {
        for &(_, ay) in active_at {
            if ay < 0 {
                max_lookback_y = max_lookback_y.max((-ay as i32) as usize);
            }
        }
    }
    let can_white_run = skip.is_none() && all_causal;
    let mut white_row_streak: usize = usize::MAX;

    for y in 0..height {
        if p.tpgdon {
            // Typical prediction: SLTP toggles LTP; an LTP row repeats the
            // row above (all-white above row 0).
            iterations += 1;
            if iterations > budget {
                return Err(err("generic region MQ decode exceeded iteration budget"));
            }
            ltp ^= mq.decode(cx, tpgd_cx)? == 1;
            if ltp {
                bm.copy_row_above(y);
                if white_row_streak > 0 {
                    white_row_streak = white_row_streak.saturating_add(1);
                }
                continue;
            }
        }
        let mut row_all_zero = true;
        let mut x = 0usize;
        while x < width {
            if can_white_run && row_all_zero && white_row_streak >= max_lookback_y {
                let run = (width - x).min(64);
                if iterations + run <= budget {
                    let state = cx[0];
                    if (state & 1) == 0 && mq.decode_mps_run(state, run as u32) {
                        iterations += run;
                        x += run;
                        continue;
                    }
                }
            }
            if skip.is_some_and(|s| s.get(x as i64, y as i64) != 0) {
                x += 1;
                continue;
            }
            iterations += 1;
            if iterations > budget {
                return Err(err("generic region MQ decode exceeded iteration budget"));
            }
            let ctx = if let Some(ext_at) = &p.ext_at {
                context0_ext(&bm, x as i64, y as i64, ext_at)
            } else {
                ctx_at(&bm, x as i64, y as i64, &p.at)
            };
            let pixel = mq.decode(cx, ctx)?;
            if pixel == 1 {
                bm.set(x, y, 1);
                row_all_zero = false;
            }
            x += 1;
        }
        if row_all_zero {
            white_row_streak = white_row_streak.saturating_add(1);
        } else {
            white_row_streak = 0;
        }
    }
    Ok(bm)
}

// ---------------------------------------------------------------------------
// Generic refinement region decoding (T.88 6.3).
// ---------------------------------------------------------------------------

/// Parameters for the generic refinement decoder (T.88 6.3.2).
struct RefinementParams {
    /// GRTEMPLATE: 0 (13-pixel context, 2 AT pixels) or 1 (10-pixel context).
    template: u8,
    /// TPGRON typical-prediction flag.
    tpgron: bool,
    /// Adaptive template pixels A1 (current-bitmap offset) and A2 (reference
    /// offset); only consulted when `template == 0`.
    at: [(i8, i8); 2],
    /// Reference bitmap offset: the reference pixel for output (x, y) is the
    /// reference bitmap at (x - dx, y - dy).
    dx: i32,
    dy: i32,
}

/// Refinement coding/reference template pixels (T.88 6.3.5.3), matching the
/// canonical bit ordering: the first listed pixel is the most significant bit
/// of the context. Template 0 appends AT1 to the coding set and AT2 to the
/// reference set; template 1 has no adaptive pixels.
///
/// The context is built coding-pixels-first then reference-pixels, folding left
/// so the first pixel ends up in the high bit. This matches the SLTP reused
/// context constants 0x0020 (template 0) and 0x0008 (template 1).
#[inline]
#[allow(clippy::too_many_arguments)]
fn refine_context(
    template: u8,
    cur: &Bitmap,
    refr: &Bitmap,
    x: i64,
    y: i64,
    rx: i64,
    ry: i64,
    at: &[(i8, i8); 2],
) -> usize {
    let mut ctx = 0usize;
    if template == 0 {
        // Coding pixels: (0,-1), (1,-1), (-1,0), then AT1 (nominal (-1,-1)).
        ctx = (ctx << 1) | cur.get(x, y - 1) as usize;
        ctx = (ctx << 1) | cur.get(x + 1, y - 1) as usize;
        ctx = (ctx << 1) | cur.get(x - 1, y) as usize;
        ctx = (ctx << 1) | cur.get(x + at[0].0 as i64, y + at[0].1 as i64) as usize;
        // Reference pixels: (0,-1),(1,-1),(-1,0),(0,0),(1,0),(-1,1),(0,1),(1,1),
        // then AT2 (nominal (-1,-1)).
        ctx = (ctx << 1) | refr.get(rx, ry - 1) as usize;
        ctx = (ctx << 1) | refr.get(rx + 1, ry - 1) as usize;
        ctx = (ctx << 1) | refr.get(rx - 1, ry) as usize;
        ctx = (ctx << 1) | refr.get(rx, ry) as usize;
        ctx = (ctx << 1) | refr.get(rx + 1, ry) as usize;
        ctx = (ctx << 1) | refr.get(rx - 1, ry + 1) as usize;
        ctx = (ctx << 1) | refr.get(rx, ry + 1) as usize;
        ctx = (ctx << 1) | refr.get(rx + 1, ry + 1) as usize;
        ctx = (ctx << 1) | refr.get(rx + at[1].0 as i64, ry + at[1].1 as i64) as usize;
    } else {
        // Coding pixels: (-1,-1),(0,-1),(1,-1),(-1,0).
        ctx = (ctx << 1) | cur.get(x - 1, y - 1) as usize;
        ctx = (ctx << 1) | cur.get(x, y - 1) as usize;
        ctx = (ctx << 1) | cur.get(x + 1, y - 1) as usize;
        ctx = (ctx << 1) | cur.get(x - 1, y) as usize;
        // Reference pixels: (0,-1),(-1,0),(0,0),(1,0),(0,1),(1,1).
        ctx = (ctx << 1) | refr.get(rx, ry - 1) as usize;
        ctx = (ctx << 1) | refr.get(rx - 1, ry) as usize;
        ctx = (ctx << 1) | refr.get(rx, ry) as usize;
        ctx = (ctx << 1) | refr.get(rx + 1, ry) as usize;
        ctx = (ctx << 1) | refr.get(rx, ry + 1) as usize;
        ctx = (ctx << 1) | refr.get(rx + 1, ry + 1) as usize;
    }
    ctx
}

/// Compute 64-bit typical-prediction uniformity masks for 64 consecutive
/// pixels starting at `(rx, ry)` in `refr`: bit `63 - b` is 1 in
/// `all_zero` (resp. `all_one`) iff the 3×3 neighborhood centered at
/// `(rx + b, ry)` is all 0s (resp. all 1s).
#[inline(always)]
fn tpgr_word_masks(refr: &Bitmap, rx: i64, ry: i64) -> (u64, u64) {
    let m1_c = refr.load_word_signed(rx, ry - 1);
    let m1_l = (m1_c >> 1) | ((refr.get(rx - 1, ry - 1) as u64) << 63);
    let m1_r = (m1_c << 1) | (refr.get(rx + 64, ry - 1) as u64);

    let c_c = refr.load_word_signed(rx, ry);
    let c_l = (c_c >> 1) | ((refr.get(rx - 1, ry) as u64) << 63);
    let c_r = (c_c << 1) | (refr.get(rx + 64, ry) as u64);

    let p1_c = refr.load_word_signed(rx, ry + 1);
    let p1_l = (p1_c >> 1) | ((refr.get(rx - 1, ry + 1) as u64) << 63);
    let p1_r = (p1_c << 1) | (refr.get(rx + 64, ry + 1) as u64);

    let any_one = m1_l | m1_c | m1_r | c_l | c_c | c_r | p1_l | p1_c | p1_r;
    let all_one = m1_l & m1_c & m1_r & c_l & c_c & c_r & p1_l & p1_c & p1_r;
    (!any_one, all_one)
}

/// Decode a generic refinement region (T.88 6.3.5). The caller owns the
/// template-sized context array and may retain it across dictionaries.
fn decode_refinement(
    mq: &mut MqDecoder,
    cx: &mut [u8],
    width: usize,
    height: usize,
    refr: &Bitmap,
    p: &RefinementParams,
    budget: usize,
) -> Result<Bitmap> {
    let mut bm = Bitmap::new(width, height, 0)?;
    if width == 0 || height == 0 {
        return Ok(bm);
    }
    let stride = bm.stride;
    let use_word_mps = p.template == 1 || (p.template == 0 && p.at == [(-1, -1), (-1, -1)]);
    let full_ctx: usize = if p.template == 0 { 0x1FFF } else { 0x03FF };
    let sltp_cx = if p.template == 0 { 0x0020 } else { 0x0008 };
    let mut ltp = false;
    let mut iterations = 0usize;

    for y in 0..height as i64 {
        if p.tpgron {
            // SLTP reused context (T.88 6.3.5.6): the pseudo-pixel context for
            // the canonical bit ordering is 0x0020 (template 0) / 0x0008
            // (template 1).
            iterations += 1;
            if iterations > budget {
                return Err(err("refinement region MQ decode exceeded iteration budget"));
            }
            ltp ^= mq.decode(cx, sltp_cx)? == 1;
        }
        let ry = y - p.dy as i64;
        if ltp {
            // If all three reference rows (ry-1..=ry+1) fall outside `refr`,
            // every pixel in this row has an all-white 3x3 neighbourhood and
            // predicts 0 without touching the MQ decoder.
            if ry < -1 || ry > refr.height as i64 {
                continue;
            }
            let mut x = 0usize;
            while x < width {
                let rx = x as i64 - p.dx as i64;
                let (all_zero, all_one) = tpgr_word_masks(refr, rx, ry);
                let chunk = (width - x).min(64);
                let chunk_mask = if chunk == 64 {
                    u64::MAX
                } else {
                    u64::MAX << (64 - chunk)
                };
                if (all_zero & chunk_mask) == chunk_mask {
                    x += chunk;
                    continue;
                }
                if (all_one & chunk_mask) == chunk_mask && (x & 63) == 0 {
                    bm.words[(y as usize) * stride + (x >> 6)] = chunk_mask;
                    x += chunk;
                    continue;
                }
                for b in 0..chunk {
                    let bit = 1u64 << (63 - b);
                    if (all_zero & bit) != 0 {
                        continue;
                    }
                    let px = x + b;
                    if (all_one & bit) != 0 {
                        bm.set(px, y as usize, 1);
                        continue;
                    }
                    iterations += 1;
                    if iterations > budget {
                        return Err(err("refinement region MQ decode exceeded iteration budget"));
                    }
                    let ctx = refine_context(
                        p.template,
                        &bm,
                        refr,
                        px as i64,
                        y,
                        rx + b as i64,
                        ry,
                        &p.at,
                    );
                    if mq.decode(cx, ctx)? == 1 {
                        bm.set(px, y as usize, 1);
                    }
                }
                x += chunk;
            }
            continue;
        }

        let mut x = 0usize;
        while x < width {
            if use_word_mps && (x & 63) == 0 {
                let chunk = (width - x).min(64);
                if iterations + chunk <= budget {
                    let xi = x as i64;
                    let rx = xi - p.dx as i64;
                    let chunk_mask = if chunk == 64 {
                        u64::MAX
                    } else {
                        u64::MAX << (64 - chunk)
                    };
                    let prev_y_w = bm.load_word_signed(xi, y - 1);
                    let prev_y_l = bm.get(xi - 1, y - 1);
                    let prev_y_r = bm.get(xi + chunk as i64, y - 1);
                    let cur_l = bm.get(xi - 1, y);
                    let (ref_all_zero, ref_all_one) = tpgr_word_masks(refr, rx, ry);

                    if prev_y_l == 0
                        && (prev_y_w & chunk_mask) == 0
                        && prev_y_r == 0
                        && cur_l == 0
                        && (ref_all_zero & chunk_mask) == chunk_mask
                    {
                        let state = cx[0];
                        if (state & 1) == 0 && mq.decode_mps_run(state, chunk as u32) {
                            iterations += chunk;
                            x += chunk;
                            continue;
                        }
                    } else if chunk == 64
                        && prev_y_l == 1
                        && prev_y_w == u64::MAX
                        && prev_y_r == 1
                        && cur_l == 1
                        && ref_all_one == u64::MAX
                    {
                        let state = cx[full_ctx];
                        if (state & 1) == 1 && mq.decode_mps_run(state, 64) {
                            bm.words[(y as usize) * stride + (x >> 6)] = u64::MAX;
                            iterations += 64;
                            x += 64;
                            continue;
                        }
                    }
                }
            }
            let chunk_end = if use_word_mps {
                ((x | 63) + 1).min(width)
            } else {
                width
            };
            while x < chunk_end {
                iterations += 1;
                if iterations > budget {
                    return Err(err("refinement region MQ decode exceeded iteration budget"));
                }
                let rx = x as i64 - p.dx as i64;
                let ctx = refine_context(p.template, &bm, refr, x as i64, y, rx, ry, &p.at);
                if mq.decode(cx, ctx)? == 1 {
                    bm.set(x, y as usize, 1);
                }
                x += 1;
            }
        }
    }
    Ok(bm)
}

// ---------------------------------------------------------------------------
// Text region core (T.88 6.4) — shared by standalone text regions and the
// symbol-dictionary aggregate case.
// ---------------------------------------------------------------------------

/// Text-region geometry and placement flags, decoupled from the entropy coder
/// so the arithmetic and Huffman paths and the symbol-dict aggregate case all
/// share one placement loop.
struct TextRegionGeom {
    /// SBSTRIPS = 1 << log_strips.
    log_strips: u32,
    strips: i64,
    /// Reference corner: 0 = BL, 1 = TL, 2 = BR, 3 = TR.
    ref_corner: u8,
    transposed: bool,
    comb_op: u8,
    def_pixel: u8,
    ds_offset: i64,
    sb_refine: bool,
    r_template: u8,
    r_at: [(i8, i8); 2],
}

impl TextRegionGeom {
    /// The implicit geometry used when a symbol dictionary aggregates symbols
    /// (T.88 6.5.8.2.2): SBSTRIPS = 1, TOPLEFT, OR, refinement on.
    fn aggregate(r_template: u8, r_at: [(i8, i8); 2]) -> Self {
        Self {
            log_strips: 0,
            strips: 1,
            ref_corner: 1, // TOPLEFT
            transposed: false,
            comb_op: 0, // OR
            def_pixel: 0,
            ds_offset: 0,
            sb_refine: true,
            r_template,
            r_at,
        }
    }
}

/// Mutable arithmetic integer-context bundle for the text-region core.
struct TextArithCtx<'a> {
    iadt: &'a mut [u8],
    iafs: &'a mut [u8],
    iads: &'a mut [u8],
    iait: &'a mut [u8],
    iari: &'a mut [u8],
    iardw: &'a mut [u8],
    iardh: &'a mut [u8],
    iardx: &'a mut [u8],
    iardy: &'a mut [u8],
    iaid: &'a mut [u8],
    cx_gr: &'a mut [u8],
}

/// Place one symbol instance onto the region bitmap, applying per-instance
/// refinement if requested. Returns the advance along the S axis.
#[allow(clippy::too_many_arguments)]
fn place_instance(
    bm: &mut Bitmap,
    sym: &Bitmap,
    refined: Option<Bitmap>,
    t: i64,
    curs: i64,
    geom: &TextRegionGeom,
    pixels: &mut PixelLimits,
) -> Result<i64> {
    let placed = refined.as_ref().unwrap_or(sym);
    let (w, hh) = (placed.width as i64, placed.height as i64);
    if !geom.transposed {
        let y0 = t - if geom.ref_corner & 1 == 0 { hh - 1 } else { 0 };
        let x0 = curs;
        draw_clipped(bm, placed, x0, y0, geom.comb_op, pixels)?;
        Ok(w - 1)
    } else {
        let x0 = t - if geom.ref_corner & 2 != 0 { w - 1 } else { 0 };
        let y0 = curs;
        draw_clipped(bm, placed, x0, y0, geom.comb_op, pixels)?;
        Ok(hh - 1)
    }
}

fn warn_skipped_symbols(skipped: usize) {
    if skipped != 0 {
        warn!("JBIG2Decode: skipped {skipped} text region instances with out-of-range symbol IDs");
    }
}

/// Arithmetic text-region core (T.88 6.4.5). Decodes `num_instances` placements
/// off the live MQ stream and returns the region bitmap.
#[allow(clippy::too_many_arguments)]
fn decode_text_region_arith(
    mq: &mut MqDecoder,
    width: usize,
    height: usize,
    symbols: &[Rc<Bitmap>],
    num_instances: usize,
    sym_code_len: u32,
    geom: &TextRegionGeom,
    ctx: &mut TextArithCtx,
    budget: usize,
    pixels: &mut PixelLimits,
) -> Result<Bitmap> {
    let mut bm = Bitmap::new(width, height, geom.def_pixel)?;
    pixels.cover(bm.pixel_count());
    let strips = geom.strips;

    let mut stript =
        -decode_int(mq, ctx.iadt)?.ok_or_else(|| err("unexpected OOB in IADT"))? * strips;
    let mut firsts: i64 = 0;
    let mut inst = 0usize;
    let mut skipped = 0;

    'instances: while inst < num_instances {
        let dt = decode_int(mq, ctx.iadt)?.ok_or_else(|| err("unexpected OOB in IADT"))?;
        stript += dt * strips;
        let dfs = decode_int(mq, ctx.iafs)?.ok_or_else(|| err("unexpected OOB in IAFS"))?;
        firsts += dfs;
        let mut curs = firsts;
        let mut first = true;
        loop {
            if !first {
                let Some(ids) = decode_int(mq, ctx.iads)? else {
                    break; // OOB ends the strip
                };
                curs += ids + geom.ds_offset;
            }
            first = false;
            if inst >= num_instances {
                break 'instances;
            }

            let curt = if strips == 1 {
                0
            } else {
                decode_int(mq, ctx.iait)?.ok_or_else(|| err("unexpected OOB in IAIT"))?
            };
            let t = stript + curt;
            let id = decode_iaid(mq, ctx.iaid, sym_code_len)?;
            let sym_opt = symbols.get(id).cloned();

            // Per-instance refinement (T.88 6.4.11). Decode IARI before
            // skipping an out-of-range symbol ID so the MQ stream stays
            // synchronized when RI == 0 (matching hayro-jbig2 `decode/text.rs`).
            let refined = if geom.sb_refine {
                let ri = decode_int(mq, ctx.iari)?.ok_or_else(|| err("unexpected OOB in IARI"))?;
                if ri != 0 {
                    let sym = sym_opt
                        .as_ref()
                        .ok_or_else(|| err(format!("symbol id {id} out of range")))?;
                    let rdw =
                        decode_int(mq, ctx.iardw)?.ok_or_else(|| err("unexpected OOB in IARDW"))?;
                    let rdh =
                        decode_int(mq, ctx.iardh)?.ok_or_else(|| err("unexpected OOB in IARDH"))?;
                    let rdx =
                        decode_int(mq, ctx.iardx)?.ok_or_else(|| err("unexpected OOB in IARDX"))?;
                    let rdy =
                        decode_int(mq, ctx.iardy)?.ok_or_else(|| err("unexpected OOB in IARDY"))?;
                    let nw = sym.width as i64 + rdw;
                    let nh = sym.height as i64 + rdh;
                    if nw <= 0 || nh <= 0 || nw > MAX_DIMENSION as i64 || nh > MAX_DIMENSION as i64
                    {
                        return Err(err("implausible refined symbol size"));
                    }
                    pixels.check(nw as usize, nh as usize, "refined symbol")?;
                    // The reference offset (T.88 6.4.11): floor(RDW/2)+RDX,
                    // floor(RDH/2)+RDY.
                    let dx = (rdw >> 1) + rdx;
                    let dy = (rdh >> 1) + rdy;
                    Some(decode_refinement(
                        mq,
                        ctx.cx_gr,
                        nw as usize,
                        nh as usize,
                        sym,
                        &RefinementParams {
                            template: geom.r_template,
                            tpgron: false,
                            at: geom.r_at,
                            dx: dx as i32,
                            dy: dy as i32,
                        },
                        budget,
                    )?)
                } else {
                    None
                }
            } else {
                None
            };

            let Some(sym) = sym_opt else {
                skipped += 1;
                inst += 1;
                continue;
            };

            curs += place_instance(&mut bm, &sym, refined, t, curs, geom, pixels)?;
            inst += 1;
        }
    }
    warn_skipped_symbols(skipped);
    Ok(bm)
}

// ---------------------------------------------------------------------------
// Huffman decoding (T.88 Annex B).
// ---------------------------------------------------------------------------

/// MSB-first bit reader over the entropy payload. Past the end it yields 0
/// bits (Huffman streams declare their own counts, so reads stay bounded).
struct BitReader<'a> {
    data: &'a [u8],
    /// Next bit position, counted in bits from the start of `data`.
    pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    #[inline]
    fn read_bit(&mut self) -> u32 {
        let byte = self.pos >> 3;
        let bit = 7 - (self.pos & 7);
        self.pos += 1;
        match self.data.get(byte) {
            Some(&b) => ((b >> bit) & 1) as u32,
            None => 0,
        }
    }

    /// Read `n` bits MSB-first (n ≤ 32).
    fn read_bits(&mut self, n: u32) -> u32 {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.read_bit();
        }
        v
    }

    /// Skip to the next byte boundary (used at the end of a Huffman region).
    fn byte_align(&mut self) {
        self.pos = self.pos.div_ceil(8) * 8;
    }

    /// Current byte offset (rounded up), used to locate trailing MMR/BMSIZE
    /// payloads inside a Huffman symbol dictionary.
    fn byte_pos(&self) -> usize {
        self.pos.div_ceil(8)
    }
}

/// One Huffman table line (T.88 B.4): a prefix length, a range length and a
/// range low value, plus flags for the lower-range and OOB line kinds.
#[derive(Clone, Copy)]
struct HuffLine {
    prefix_len: u8,
    range_len: u8,
    range_low: i32,
    /// Lower-range line: the magnitude is subtracted from `range_low`.
    is_lower: bool,
    /// Out-of-band line (HUFFDEC returns OOB).
    is_oob: bool,
}

impl HuffLine {
    const fn normal(prefix_len: u8, range_len: u8, range_low: i32) -> Self {
        Self {
            prefix_len,
            range_len,
            range_low,
            is_lower: false,
            is_oob: false,
        }
    }
    const fn lower(prefix_len: u8, range_len: u8, range_low: i32) -> Self {
        Self {
            prefix_len,
            range_len,
            range_low,
            is_lower: true,
            is_oob: false,
        }
    }
    const fn upper(prefix_len: u8, range_len: u8, range_low: i32) -> Self {
        // Upper range line: 32-bit magnitude added to range_low (B.5 reserves
        // this for the highest line; encoded identically to a normal line).
        Self::normal(prefix_len, range_len, range_low)
    }
    const fn oob(prefix_len: u8) -> Self {
        Self {
            prefix_len,
            range_len: 0,
            range_low: 0,
            is_lower: false,
            is_oob: true,
        }
    }
}

/// A built Huffman table: lines plus their canonical prefix-code layout
/// (T.88 B.3), indexed by prefix length for decoding.
///
/// B.3 hands out the codes of each length consecutively, in line order,
/// starting at that length's first code. So the line whose length-`L` code is
/// `c` is the `(c - first_code[L])`-th length-`L` line, and HUFFDEC needs one
/// subtraction per bit read rather than a scan over every line (symbol-ID
/// tables hold one line per symbol, up to [`MAX_SYMBOLS`]).
#[derive(Clone)]
struct HuffTable {
    lines: Vec<HuffLine>,
    /// Longest prefix length in use (0 when every line is unused).
    max_len: usize,
    /// First code assigned at each prefix length (index = length). `u64`: a
    /// complete code with 32-bit prefixes carries the B.3 arithmetic past
    /// 2^32, which overflowed the old `u32` accumulator.
    first_code: Vec<u64>,
    /// `by_len[len_start[L]..len_start[L + 1]]` are the indices of the
    /// length-`L` lines, in table order (= code order). Unused lines
    /// (`prefix_len == 0`) are left out: they never match.
    len_start: Vec<usize>,
    by_len: Vec<u32>,
}

impl HuffTable {
    /// Assign prefix codes from the lines' prefix lengths (T.88 B.3).
    fn build(lines: Vec<HuffLine>) -> Result<Self> {
        let max_len = lines.iter().map(|l| l.prefix_len).max().unwrap_or(0) as usize;
        if max_len > 32 {
            return Err(err("Huffman prefix length exceeds 32 bits"));
        }
        let mut len_count = vec![0usize; max_len + 1];
        for l in &lines {
            len_count[l.prefix_len as usize] += 1;
        }
        len_count[0] = 0;
        // First code per length (T.88 B.3 step 3).
        let mut first_code = vec![0u64; max_len + 1];
        let mut curcode = 0u64;
        for len in 1..=max_len {
            first_code[len] = curcode;
            curcode = (curcode + len_count[len] as u64) << 1;
        }
        // Bucket the lines by prefix length, keeping table order per bucket.
        let mut len_start = vec![0usize; max_len + 2];
        for len in 1..=max_len {
            len_start[len + 1] = len_start[len] + len_count[len];
        }
        let mut fill = len_start.clone();
        let mut by_len = vec![0u32; len_start[max_len + 1]];
        for (i, l) in lines.iter().enumerate() {
            let len = l.prefix_len as usize;
            if len > 0 {
                by_len[fill[len]] = i as u32;
                fill[len] += 1;
            }
        }
        Ok(Self {
            lines,
            max_len,
            first_code,
            len_start,
            by_len,
        })
    }

    /// HUFFDEC (T.88 B.2): read a value or OOB. Returns `None` for OOB.
    fn decode(&self, br: &mut BitReader) -> Option<i64> {
        let mut code = 0u64;
        // Bound the prefix scan by the longest assigned length plus slack so a
        // corrupt stream cannot loop forever. The slack is two bits: an
        // unmatched prefix consumes `max_len + 2` bits, and callers keep
        // reading after the resulting OOB.
        for len in 1..=self.max_len + 2 {
            code = (code << 1) | br.read_bit() as u64;
            if len > self.max_len {
                continue;
            }
            let bucket = &self.by_len[self.len_start[len]..self.len_start[len + 1]];
            let line = code
                .checked_sub(self.first_code[len])
                .and_then(|rank| usize::try_from(rank).ok())
                .and_then(|rank| bucket.get(rank));
            if let Some(&i) = line {
                let l = &self.lines[i as usize];
                if l.is_oob {
                    return None;
                }
                // The upper/lower range lines carry a 32-bit magnitude.
                let mag = br.read_bits(l.range_len as u32) as i64;
                return Some(if l.is_lower {
                    l.range_low as i64 - mag
                } else {
                    l.range_low as i64 + mag
                });
            }
        }
        // No prefix matched (corrupt table or stream): treat as OOB so the
        // caller's bounded loop terminates rather than spinning.
        None
    }
}

/// Standard Huffman table B.`n` (1-based, T.88 Annex B.5 tables B.1–B.15).
fn standard_huff_table(n: usize) -> HuffTable {
    use HuffLine as L;
    let lines: Vec<HuffLine> = match n {
        1 => vec![
            L::normal(1, 4, 0),
            L::normal(2, 8, 16),
            L::normal(3, 16, 272),
            L::upper(3, 32, 65808),
        ],
        2 => vec![
            L::normal(1, 0, 0),
            L::normal(2, 0, 1),
            L::normal(3, 0, 2),
            L::normal(4, 3, 3),
            L::normal(5, 6, 11),
            L::upper(6, 32, 75),
            L::oob(6),
        ],
        3 => vec![
            L::normal(8, 8, -256),
            L::normal(1, 0, 0),
            L::normal(2, 0, 1),
            L::normal(3, 0, 2),
            L::normal(4, 3, 3),
            L::normal(5, 6, 11),
            L::lower(8, 32, -257),
            L::upper(7, 32, 75),
            L::oob(6),
        ],
        4 => vec![
            L::normal(1, 0, 1),
            L::normal(2, 0, 2),
            L::normal(3, 0, 3),
            L::normal(4, 3, 4),
            L::normal(5, 6, 12),
            L::upper(5, 32, 76),
        ],
        5 => vec![
            L::normal(7, 8, -255),
            L::normal(1, 0, 1),
            L::normal(2, 0, 2),
            L::normal(3, 0, 3),
            L::normal(4, 3, 4),
            L::normal(5, 6, 12),
            L::lower(7, 32, -256),
            L::upper(6, 32, 76),
        ],
        6 => vec![
            L::normal(5, 10, -2048),
            L::normal(4, 9, -1024),
            L::normal(4, 8, -512),
            L::normal(4, 7, -256),
            L::normal(5, 6, -128),
            L::normal(5, 5, -64),
            L::normal(4, 5, -32),
            L::normal(2, 7, 0),
            L::normal(3, 7, 128),
            L::normal(3, 8, 256),
            L::normal(4, 9, 512),
            L::normal(4, 10, 1024),
            L::lower(6, 32, -2049),
            L::upper(6, 32, 2048),
        ],
        7 => vec![
            L::normal(4, 9, -1024),
            L::normal(3, 8, -512),
            L::normal(4, 7, -256),
            L::normal(5, 6, -128),
            L::normal(5, 5, -64),
            L::normal(4, 5, -32),
            L::normal(4, 5, 0),
            L::normal(5, 5, 32),
            L::normal(5, 6, 64),
            L::normal(4, 7, 128),
            L::normal(3, 8, 256),
            L::normal(3, 9, 512),
            L::normal(3, 10, 1024),
            L::lower(5, 32, -1025),
            L::upper(5, 32, 2048),
        ],
        8 => vec![
            L::normal(8, 3, -15),
            L::normal(9, 1, -7),
            L::normal(8, 1, -5),
            L::normal(9, 0, -3),
            L::normal(7, 0, -2),
            L::normal(4, 0, -1),
            L::normal(2, 1, 0),
            L::normal(5, 0, 2),
            L::normal(6, 0, 3),
            L::normal(3, 4, 4),
            L::normal(6, 1, 20),
            L::normal(4, 4, 22),
            L::normal(4, 5, 38),
            L::normal(5, 6, 70),
            L::normal(5, 7, 134),
            L::normal(6, 7, 262),
            L::normal(7, 8, 390),
            L::normal(6, 10, 646),
            L::lower(9, 32, -16),
            L::upper(9, 32, 1670),
            L::oob(2),
        ],
        9 => vec![
            L::normal(8, 4, -31),
            L::normal(9, 2, -15),
            L::normal(8, 2, -11),
            L::normal(9, 1, -7),
            L::normal(7, 1, -5),
            L::normal(4, 1, -3),
            L::normal(3, 1, -1),
            L::normal(3, 1, 1),
            L::normal(5, 1, 3),
            L::normal(6, 1, 5),
            L::normal(3, 5, 7),
            L::normal(6, 2, 39),
            L::normal(4, 5, 43),
            L::normal(4, 6, 75),
            L::normal(5, 7, 139),
            L::normal(5, 8, 267),
            L::normal(6, 8, 523),
            L::normal(7, 9, 779),
            L::normal(6, 11, 1291),
            L::lower(9, 32, -32),
            L::upper(9, 32, 3339),
            L::oob(2),
        ],
        10 => vec![
            L::normal(7, 4, -21),
            L::normal(8, 0, -5),
            L::normal(7, 0, -4),
            L::normal(5, 0, -3),
            L::normal(2, 2, -2),
            L::normal(5, 0, 2),
            L::normal(6, 0, 3),
            L::normal(7, 0, 4),
            L::normal(8, 0, 5),
            L::normal(2, 6, 6),
            L::normal(5, 5, 70),
            L::normal(6, 5, 102),
            L::normal(6, 6, 134),
            L::normal(6, 7, 198),
            L::normal(6, 8, 326),
            L::normal(6, 9, 582),
            L::normal(6, 10, 1094),
            L::normal(7, 11, 2118),
            L::lower(8, 32, -22),
            L::upper(8, 32, 4166),
            L::oob(2),
        ],
        11 => vec![
            L::normal(1, 0, 1),
            L::normal(2, 1, 2),
            L::normal(4, 0, 4),
            L::normal(4, 1, 5),
            L::normal(5, 1, 7),
            L::normal(5, 2, 9),
            L::normal(6, 2, 13),
            L::normal(7, 2, 17),
            L::normal(7, 3, 21),
            L::normal(7, 4, 29),
            L::normal(7, 5, 45),
            L::normal(7, 6, 77),
            L::upper(7, 32, 141),
        ],
        12 => vec![
            L::normal(1, 0, 1),
            L::normal(2, 0, 2),
            L::normal(3, 1, 3),
            L::normal(5, 0, 5),
            L::normal(5, 1, 6),
            L::normal(6, 1, 8),
            L::normal(7, 0, 10),
            L::normal(7, 1, 11),
            L::normal(7, 2, 13),
            L::normal(7, 3, 17),
            L::normal(7, 4, 25),
            L::normal(8, 5, 41),
            L::upper(8, 32, 73),
        ],
        13 => vec![
            L::normal(1, 0, 1),
            L::normal(3, 0, 2),
            L::normal(4, 0, 3),
            L::normal(5, 0, 4),
            L::normal(4, 1, 5),
            L::normal(3, 3, 7),
            L::normal(6, 1, 15),
            L::normal(6, 2, 17),
            L::normal(6, 3, 21),
            L::normal(6, 4, 29),
            L::normal(6, 5, 45),
            L::normal(7, 6, 77),
            L::upper(7, 32, 141),
        ],
        14 => vec![
            L::normal(3, 0, -2),
            L::normal(3, 0, -1),
            L::normal(1, 0, 0),
            L::normal(3, 0, 1),
            L::normal(3, 0, 2),
        ],
        15 => vec![
            L::normal(7, 4, -24),
            L::normal(6, 2, -8),
            L::normal(5, 1, -4),
            L::normal(4, 0, -2),
            L::normal(3, 0, -1),
            L::normal(1, 0, 0),
            L::normal(3, 0, 1),
            L::normal(4, 0, 2),
            L::normal(5, 1, 3),
            L::normal(6, 2, 5),
            L::normal(7, 4, 9),
            L::lower(7, 32, -25),
            L::upper(7, 32, 25),
        ],
        _ => vec![L::normal(1, 0, 0)],
    };
    HuffTable::build(lines).expect("standard Huffman table is well-formed")
}

/// Build a custom Huffman table from a type-53 segment (T.88 B.2 / 7.4.5).
fn parse_custom_huff_table(data: &[u8]) -> Result<HuffTable> {
    let mut r = Reader::new(data);
    let flags = r.u8()?;
    let oob = flags & 1 != 0;
    let prefix_size = (((flags >> 1) & 7) + 1) as u32;
    let range_size = (((flags >> 4) & 7) + 1) as u32;
    let low = r.u32()? as i32;
    let high = r.u32()? as i32;
    if high < low {
        return Err(err("Huffman table HIGH < LOW"));
    }
    let mut br = BitReader::new(r.rest());
    let mut lines = Vec::new();
    let mut cur = low;
    // Normal lines until cur reaches HIGH (T.88 B.2 step 4).
    let mut guard = 0;
    while cur < high {
        let prefix_len = br.read_bits(prefix_size) as u8;
        let range_len = br.read_bits(range_size) as u8;
        lines.push(HuffLine::normal(prefix_len, range_len, cur));
        // Avoid overflow: range_len up to 32.
        cur = cur.saturating_add(1i32.checked_shl(range_len as u32).unwrap_or(i32::MAX));
        guard += 1;
        if guard > MAX_SYMBOLS {
            return Err(err("custom Huffman table has too many lines"));
        }
    }
    // Lower-range line.
    let lower_prefix = br.read_bits(prefix_size) as u8;
    let lower_low = low
        .checked_sub(1)
        .ok_or_else(|| err("Huffman table LOW underflows lower-range base"))?;
    lines.push(HuffLine::lower(lower_prefix, 32, lower_low));
    // Upper-range line.
    let upper_prefix = br.read_bits(prefix_size) as u8;
    lines.push(HuffLine::normal(upper_prefix, 32, high));
    // Optional OOB line.
    if oob {
        let oob_prefix = br.read_bits(prefix_size) as u8;
        lines.push(HuffLine::oob(oob_prefix));
    }
    HuffTable::build(lines)
}

/// A runtime-selectable Huffman table: a standard table or a borrowed custom
/// one resolved from the region's referred type-53 segments.
enum HuffSel<'a> {
    Std(HuffTable),
    Custom(&'a HuffTable),
}

impl HuffSel<'_> {
    fn table(&self) -> &HuffTable {
        match self {
            HuffSel::Std(t) => t,
            HuffSel::Custom(t) => t,
        }
    }
}

/// Text segments supply an ID table. Dictionary aggregates instead use
/// fixed-width IDs over all imported and declared new symbols (T.88 Table 17).
enum HuffSymbolIds {
    Table(HuffTable),
    Fixed(u32),
}

impl HuffSymbolIds {
    fn read(&self, br: &mut BitReader) -> Result<usize> {
        match self {
            Self::Fixed(bits) => Ok(br.read_bits(*bits) as usize),
            Self::Table(table) => table
                .decode(br)
                .and_then(|v| usize::try_from(v).ok())
                .ok_or_else(|| err("unexpected OOB in symbol ID")),
        }
    }
}

struct HuffTextTables<'a> {
    ids: HuffSymbolIds,
    fs: HuffSel<'a>,
    ds: HuffSel<'a>,
    dt: HuffSel<'a>,
    rdw: HuffSel<'a>,
    rdh: HuffSel<'a>,
    rdx: HuffSel<'a>,
    rdy: HuffSel<'a>,
    rsize: HuffSel<'a>,
}

/// A Huffman dictionary still codes refinement bitmaps arithmetically.
struct HuffRefAgg<'a> {
    instances: HuffSel<'a>,
    geom: TextRegionGeom,
    tables: HuffTextTables<'a>,
    cx_gr: &'a mut [u8],
}

impl<'a> HuffTextTables<'a> {
    fn select(ids: HuffSymbolIds, huff_flags: u16, custom: &'a [HuffTable]) -> Result<Self> {
        // Resolve in field order so each custom selector consumes the next
        // referred table (T.88 7.4.4.1.2 Table 32).
        let mut custom = custom.iter();
        let mut pick = |selector: u16, standard: &[usize]| {
            if let Some(&n) = standard.get(usize::from(selector)) {
                Ok(HuffSel::Std(standard_huff_table(n)))
            } else {
                custom
                    .next()
                    .map(HuffSel::Custom)
                    .ok_or_else(|| err("SBHUFF references missing custom table"))
            }
        };
        Ok(Self {
            ids,
            fs: pick(huff_flags & 3, &[6, 7])?,
            ds: pick((huff_flags >> 2) & 3, &[8, 9, 10])?,
            dt: pick((huff_flags >> 4) & 3, &[11, 12, 13])?,
            rdw: pick((huff_flags >> 6) & 3, &[14, 15])?,
            rdh: pick((huff_flags >> 8) & 3, &[14, 15])?,
            rdx: pick((huff_flags >> 10) & 3, &[14, 15])?,
            rdy: pick((huff_flags >> 12) & 3, &[14, 15])?,
            rsize: pick((huff_flags >> 14) & 1, &[1])?,
        })
    }

    /// Each RSIZE block starts a fresh MQ decoder, but the GR state belongs
    /// to the surrounding text region or symbol dictionary.
    fn refinement(
        &self,
        br: &mut BitReader,
        cx_gr: &mut [u8],
        geom: &TextRegionGeom,
        sym: &Bitmap,
        dictionary_size: Option<(usize, usize)>,
        pixels: &mut PixelLimits,
    ) -> Result<Bitmap> {
        // AGGINST=1 supplies the size directly. Text placements (including
        // aggregates) code the change in size relative to the reference.
        let (width, height, rdw, rdh) = if let Some((w, h)) = dictionary_size {
            (w, h, 0, 0)
        } else {
            let rdw = self
                .rdw
                .table()
                .decode(br)
                .ok_or_else(|| err("unexpected OOB in Huffman RDW"))?;
            let rdh = self
                .rdh
                .table()
                .decode(br)
                .ok_or_else(|| err("unexpected OOB in Huffman RDH"))?;
            let w = sym.width as i64 + rdw;
            let h = sym.height as i64 + rdh;
            if w <= 0 || h <= 0 || w > MAX_DIMENSION as i64 || h > MAX_DIMENSION as i64 {
                return Err(err("implausible refined symbol size"));
            }
            (w as usize, h as usize, rdw, rdh)
        };
        pixels.check(width, height, "refined symbol")?;
        let rdx = self
            .rdx
            .table()
            .decode(br)
            .ok_or_else(|| err("unexpected OOB in Huffman RDX"))?;
        let rdy = self
            .rdy
            .table()
            .decode(br)
            .ok_or_else(|| err("unexpected OOB in Huffman RDY"))?;
        let rsize = self
            .rsize
            .table()
            .decode(br)
            .ok_or_else(|| err("unexpected OOB in Huffman RSIZE"))?;
        let rsize = usize::try_from(rsize).map_err(|_| err("negative or invalid Huffman RSIZE"))?;
        br.byte_align();
        let start = br.byte_pos();
        let end = start
            .checked_add(rsize)
            .filter(|&e| e <= br.data.len())
            .ok_or_else(|| err("truncated Huffman refinement payload"))?;
        br.pos = end
            .checked_mul(8)
            .ok_or_else(|| err("Huffman refinement bit offset overflow"))?;
        // TPGRON is off, so even a very sparse bitmap needs exactly one MQ
        // decision per pixel. Charge that work before allocating the bitmap.
        let budget = width * height;
        pixels.charge_region_work(budget as u64)?;
        let mut mq = MqDecoder::new(&br.data[start..end], budget);
        decode_refinement(
            &mut mq,
            cx_gr,
            width,
            height,
            sym,
            &RefinementParams {
                template: geom.r_template,
                tpgron: false,
                at: geom.r_at,
                dx: ((rdw >> 1) + rdx) as i32,
                dy: ((rdh >> 1) + rdy) as i32,
            },
            budget,
        )
    }
}

/// Read the runtime symbol-ID Huffman table for a Huffman text region
/// (T.88 7.4.4.1.4). First 35 run-code lengths (4 bits each) build a run-code
/// table; that table then decodes `n_syms` code lengths, with run codes 32–34
/// expanding to repeat counts. The result is a Huffman table mapping codes to
/// symbol indices 0..n_syms.
fn read_symbol_id_huff_table(br: &mut BitReader, n_syms: usize) -> Result<HuffTable> {
    // 35 run-code prefix lengths.
    let mut runcode_lines = Vec::with_capacity(35);
    for i in 0..35i32 {
        let len = br.read_bits(4) as u8;
        runcode_lines.push(HuffLine::normal(len, 0, i));
    }
    let runcode_tab = HuffTable::build(runcode_lines)?;

    // Decode n_syms symbol code lengths.
    let mut code_lengths = vec![0u8; n_syms];
    let mut prev_len = 0i64;
    let mut i = 0usize;
    let mut guard = 0usize;
    while i < n_syms {
        guard += 1;
        if guard > n_syms.saturating_add(64).saturating_mul(4) {
            return Err(err("symbol ID Huffman table failed to terminate"));
        }
        let code = runcode_tab
            .decode(br)
            .ok_or_else(|| err("OOB decoding symbol ID run code"))?;
        match code {
            0..=31 => {
                code_lengths[i] = code as u8;
                prev_len = code;
                i += 1;
            }
            32 => {
                // Repeat the previous length 3..=6 times.
                let rep = br.read_bits(2) as usize + 3;
                for _ in 0..rep {
                    if i >= n_syms {
                        break;
                    }
                    code_lengths[i] = prev_len as u8;
                    i += 1;
                }
            }
            33 => {
                // Repeat length 0, 3..=10 times.
                let rep = br.read_bits(3) as usize + 3;
                for _ in 0..rep {
                    if i >= n_syms {
                        break;
                    }
                    code_lengths[i] = 0;
                    i += 1;
                }
            }
            34 => {
                // Repeat length 0, 11..=138 times.
                let rep = br.read_bits(7) as usize + 11;
                for _ in 0..rep {
                    if i >= n_syms {
                        break;
                    }
                    code_lengths[i] = 0;
                    i += 1;
                }
            }
            _ => return Err(err("invalid symbol ID run code")),
        }
    }

    // T.88 7.4.3.1.7 step 6: skip remaining padding bits so the text region
    // data begins on a byte boundary.
    br.byte_align();

    let lines: Vec<HuffLine> = code_lengths
        .iter()
        .enumerate()
        .map(|(idx, &len)| HuffLine::normal(len, 0, idx as i32))
        .collect();
    HuffTable::build(lines)
}

// ---------------------------------------------------------------------------
// Segment headers (T.88 7.2).
// ---------------------------------------------------------------------------

/// Bounds-checked big-endian reader over a segment byte slice.
struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.data.len() - self.pos
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.remaining() {
            return Err(err("truncated segment data"));
        }
        let s = &self.data[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    /// Everything from the cursor to the end (the entropy-coded payload).
    fn rest(&self) -> &'a [u8] {
        &self.data[self.pos..]
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn i8(&mut self) -> Result<i8> {
        Ok(self.u8()? as i8)
    }

    fn u16(&mut self) -> Result<u16> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
}

struct SegmentHeader {
    number: u32,
    seg_type: u8,
    referred: Vec<u32>,
    #[allow(dead_code)]
    page: u32,
    /// 0xFFFFFFFF = unknown length (unsupported).
    data_length: u32,
}

fn parse_segment_header(r: &mut Reader) -> Result<SegmentHeader> {
    let number = r.u32()?;
    let flags = r.u8()?;
    let seg_type = flags & 0x3F;
    let page_assoc_4 = flags & 0x40 != 0;

    // Referred-to segment count: short form packs 0..=4 into the top 3 bits;
    // 7 marks the long form (29-bit count + retain-flag bytes).
    let first = r.u8()?;
    let count = match first >> 5 {
        c @ 0..=4 => c as usize,
        7 => {
            let rest = r.take(3)?;
            let count = (((first as u32 & 0x1F) << 24)
                | ((rest[0] as u32) << 16)
                | ((rest[1] as u32) << 8)
                | rest[2] as u32) as usize;
            // ceil((count + 1) / 8) retain-flag bytes follow; parsed, unused.
            r.take((count + 8) / 8)?;
            count
        }
        c => return Err(err(format!("invalid referred-to segment count code {c}"))),
    };

    // Referred segment numbers are sized by this segment's own number.
    let ref_size = if number <= 256 {
        1
    } else if number <= 65536 {
        2
    } else {
        4
    };
    if count.saturating_mul(ref_size) > r.remaining() {
        return Err(err("referred-to segment list exceeds segment data"));
    }
    let mut referred = Vec::with_capacity(count);
    for _ in 0..count {
        referred.push(match ref_size {
            1 => r.u8()? as u32,
            2 => r.u16()? as u32,
            _ => r.u32()?,
        });
    }

    let page = if page_assoc_4 {
        r.u32()?
    } else {
        r.u8()? as u32
    };
    let data_length = r.u32()?;
    Ok(SegmentHeader {
        number,
        seg_type,
        referred,
        page,
        data_length,
    })
}

/// Region segment information field (T.88 7.4.1): geometry plus the external
/// combination operator.
#[derive(Clone)]
struct RegionInfo {
    width: usize,
    height: usize,
    x: usize,
    y: usize,
    op: u8,
}

fn parse_region_info(r: &mut Reader, limits: &PixelLimits) -> Result<RegionInfo> {
    let width = r.u32()? as usize;
    let height = r.u32()? as usize;
    let x = r.u32()? as usize;
    let y = r.u32()? as usize;
    let op = r.u8()? & 7;
    if width > MAX_DIMENSION || height > MAX_DIMENSION || x > MAX_DIMENSION || y > MAX_DIMENSION {
        return Err(err(format!(
            "implausible region geometry {width}x{height}+{x}+{y}"
        )));
    }
    limits.check(width, height, "region")?;
    Ok(RegionInfo {
        width,
        height,
        x,
        y,
        op,
    })
}

// ---------------------------------------------------------------------------
// Segment processing and page assembly.
// ---------------------------------------------------------------------------

/// Scan for the byte length of an immediate generic region segment whose header
/// declared unknown length `0xFFFF_FFFF` (T.88 7.2.7 & 7.4.6.4).
///
/// The data part ends with a 2-byte terminator (`0x00 0x00` for MMR,
/// `0xFF 0xAC` for arithmetic coding) immediately followed by the 4-byte
/// big-endian actual row count. Reference: `hayro-jbig2` `src/segment.rs`.
fn scan_unknown_generic_region_length(rest: &[u8]) -> Result<usize> {
    if rest.len() < 18 {
        return Err(err(
            "unknown-length generic region truncated before flags byte",
        ));
    }
    let flags = rest[17];
    let mmr = flags & 1 != 0;
    let template = (flags >> 1) & 3;
    let ext_template = !mmr && template == 0 && (flags & 0x10 != 0);
    let at_bytes = if mmr {
        0
    } else if ext_template {
        24
    } else if template == 0 {
        8
    } else {
        2
    };
    let start = 18 + at_bytes;
    if rest.len() < start + 6 {
        return Err(err("unknown-length generic region missing end marker"));
    }
    let end_marker: [u8; 2] = if mmr { [0x00, 0x00] } else { [0xFF, 0xAC] };
    for pos in start..=rest.len() - 6 {
        if rest[pos..pos + 2] == end_marker {
            return Ok(pos + 6);
        }
    }
    Err(err("unknown-length generic region missing end marker"))
}

/// Retained arithmetic coding contexts from a symbol dictionary segment with
/// `SDCTXRETAINED` set (T.88 7.4.2.1.1 & 7.4.2.2).
struct RetainedSymbolContexts {
    template: u8,
    r_template: u8,
    cx_gb: Vec<u8>,
    cx_gr: Vec<u8>,
}

/// A decoded pattern dictionary (T.88 6.7): HDPW×HDPH patterns indexed 0..=HDMAX.
struct PatternDict {
    patterns: Vec<Rc<Bitmap>>,
}

struct Decoder<'a> {
    page: Option<Bitmap>,
    /// Page height was declared 0xFFFFFFFF (striped): grow rows on demand.
    page_auto_height: bool,
    page_default_pixel: u8,
    /// Exported symbols per symbol-dictionary segment number; `None` records
    /// a dictionary that failed to decode (dependent regions render blank).
    symbol_dicts: HashMap<u32, Option<Vec<Rc<Bitmap>>>>,
    /// Retained bitmap coding contexts per symbol-dictionary segment number
    /// when `SDCTXRETAINED` was set (T.88 7.4.2.2).
    symbol_contexts: HashMap<u32, RetainedSymbolContexts>,
    /// Intermediate region bitmaps keyed by segment number (types 4/20/36/40/42),
    /// with their region geometry, for use as refinement references and for
    /// the (rare) referred-intermediate case.
    regions: HashMap<u32, (RegionInfo, Bitmap)>,
    /// Pattern dictionaries keyed by segment number (type 16).
    pattern_dicts: HashMap<u32, Option<PatternDict>>,
    /// Custom Huffman tables keyed by type-53 segment number.
    huff_tables: HashMap<u32, HuffTable>,
    /// M2 Fix: DecodeBudget for tracking cumulative output across filter chain
    budget: &'a mut DecodeBudget,
    /// Bitmap size cap and cumulative drawing budget for this decode.
    pixels: PixelLimits,
}

impl<'a> Decoder<'a> {
    fn new(budget: &'a mut DecodeBudget, max_image_pixels: u64) -> Self {
        Self {
            page: None,
            page_auto_height: false,
            page_default_pixel: 0,
            symbol_dicts: HashMap::new(),
            symbol_contexts: HashMap::new(),
            regions: HashMap::new(),
            pattern_dicts: HashMap::new(),
            huff_tables: HashMap::new(),
            budget,
            pixels: PixelLimits::new(max_image_pixels),
        }
    }
    /// Parse and process every segment in `data` (globals or page stream).
    fn process_segments(&mut self, data: &[u8]) -> Result<()> {
        let mut r = Reader::new(data);
        let mut segments_processed = 0usize;
        // Bound the number of segments: even tiny headers are 11 bytes, so this
        // is generous. Malformed streams that loop forever on bogus headers abort.
        let max_segments = data
            .len()
            .saturating_div(5)
            .saturating_add(100)
            .min(100_000);
        // A header is at least 11 bytes; shorter trailers are padding.
        while r.remaining() >= 11 {
            segments_processed += 1;
            if segments_processed > max_segments {
                return Err(err("segment processing exceeded iteration budget"));
            }
            let h = parse_segment_header(&mut r)?;
            let payload = if h.data_length == 0xFFFF_FFFF {
                // T.88 7.2.7: unknown length is permitted only for immediate
                // generic region segments (types 38 / 39).
                if !matches!(h.seg_type, 38 | 39) {
                    return Err(err(format!(
                        "segment {} (type {}) has unknown data length (only valid for immediate generic regions)",
                        h.number, h.seg_type
                    )));
                }
                let len = scan_unknown_generic_region_length(r.rest())?;
                r.take(len)?
            } else {
                let len = h.data_length as usize;
                if len <= r.remaining() {
                    r.take(len)?
                } else {
                    warn!(
                        "JBIG2Decode: segment {} declares {len} data bytes but only {} remain",
                        h.number,
                        r.remaining()
                    );
                    r.take(r.remaining())?
                }
            };
            self.process_segment(&h, payload)?;
        }
        if r.remaining() > 0 {
            debug!("JBIG2Decode: {} trailing byte(s) ignored", r.remaining());
        }
        Ok(())
    }

    fn process_segment(&mut self, h: &SegmentHeader, data: &[u8]) -> Result<()> {
        // Only valid intermediate regions can exhaust the retention budget.
        // Leave malformed headers to the segment-local error handlers below.
        if matches!(h.seg_type, 4 | 20 | 36 | 40) {
            if let Ok(info) = parse_region_info(&mut Reader::new(data), &self.pixels) {
                self.pixels.reserve(
                    Bitmap::retention_bytes(info.width, info.height),
                    "intermediate region",
                )?;
            }
        }
        match h.seg_type {
            // Symbol dictionary: a failure poisons only dependent regions.
            0 => {
                let (dict, retained_ctx) = match self.decode_symbol_dict(h, data) {
                    Ok((d, ctx)) => (Some(d), ctx),
                    Err(e) => {
                        warn!(
                            "JBIG2Decode: symbol dictionary segment {} failed ({e}); \
                             dependent text regions will be blank",
                            h.number
                        );
                        (None, None)
                    }
                };
                if let Some(ctx) = retained_ctx {
                    self.symbol_contexts.insert(h.number, ctx);
                } else {
                    self.symbol_contexts.remove(&h.number);
                }
                self.symbol_dicts.insert(h.number, dict);
            }
            // Text region: intermediate (4) is stored; immediate (6/7) composes.
            4 | 6 | 7 => match self.decode_text_region(h, data) {
                Ok((info, bm)) => {
                    if h.seg_type == 4 {
                        self.pixels.retain_bitmap(&bm, "intermediate region")?;
                        self.regions.insert(h.number, (info, bm));
                    } else {
                        self.compose_to_page(&info, &bm)?;
                    }
                }
                Err(e) => warn!(
                    "JBIG2Decode: text region segment {} failed ({e}); region left blank",
                    h.number
                ),
            },
            // Generic region: intermediate (36) stored; immediate (38/39) composes.
            36 | 38 | 39 => {
                let unknown_length = h.data_length == 0xFFFF_FFFF;
                match self.decode_generic_region_segment(data, unknown_length) {
                    Ok((info, bm)) => {
                        if h.seg_type == 36 {
                            self.pixels.retain_bitmap(&bm, "intermediate region")?;
                            self.regions.insert(h.number, (info, bm));
                        } else {
                            self.compose_to_page(&info, &bm)?;
                        }
                    }
                    Err(e) => warn!(
                        "JBIG2Decode: generic region segment {} failed ({e}); region left blank",
                        h.number
                    ),
                }
            }
            // Generic refinement region: intermediate (40) stored; immediate
            // (42/43) composes. The reference is a referred intermediate region
            // or, by default, the page area at the region's location.
            40 | 42 | 43 => match self.decode_refinement_region_segment(h, data) {
                Ok((info, bm)) => {
                    if h.seg_type == 40 {
                        self.pixels.retain_bitmap(&bm, "intermediate region")?;
                        self.regions.insert(h.number, (info, bm));
                    } else {
                        self.compose_to_page(&info, &bm)?;
                    }
                }
                Err(e) => warn!(
                    "JBIG2Decode: refinement region segment {} failed ({e}); region left blank",
                    h.number
                ),
            },
            // Pattern dictionary: cache by segment number.
            16 => {
                let pd = match self.decode_pattern_dict(data) {
                    Ok(d) => Some(d),
                    Err(e) => {
                        warn!(
                            "JBIG2Decode: pattern dictionary segment {} failed ({e}); \
                             dependent halftone regions will be blank",
                            h.number
                        );
                        None
                    }
                };
                self.pattern_dicts.insert(h.number, pd);
            }
            // Halftone region: intermediate (20) stored; immediate (22/23) composes.
            20 | 22 | 23 => match self.decode_halftone_region(h, data) {
                Ok((info, bm)) => {
                    if h.seg_type == 20 {
                        self.pixels.retain_bitmap(&bm, "intermediate region")?;
                        self.regions.insert(h.number, (info, bm));
                    } else {
                        self.compose_to_page(&info, &bm)?;
                    }
                }
                Err(e) => warn!(
                    "JBIG2Decode: halftone region segment {} failed ({e}); region left blank",
                    h.number
                ),
            },
            48 => self.process_page_info(data)?,
            50 => self.process_end_of_stripe(data)?,
            // End of page / end of file / profiles / extensions: no action.
            49 | 51 | 52 | 62 => {}
            // Custom Huffman table segment (T.88 7.4.5): parse and cache.
            53 => match parse_custom_huff_table(data) {
                Ok(t) => {
                    self.huff_tables.insert(h.number, t);
                }
                Err(e) => warn!(
                    "JBIG2Decode: custom Huffman table segment {} failed ({e}); ignored",
                    h.number
                ),
            },
            other => warn!("JBIG2Decode: unknown segment type {other} ignored"),
        }
        // Ordinary damaged regions remain salvageable; cumulative exhaustion
        // is a hard failure, not a silently blank successful image.
        self.pixels.check_region_work()
    }

    /// Page information segment (T.88 7.4.8).
    fn process_page_info(&mut self, data: &[u8]) -> Result<()> {
        let mut r = Reader::new(data);
        let width = r.u32()? as usize;
        let height = r.u32()?;
        let _xres = r.u32()?;
        let _yres = r.u32()?;
        let flags = r.u8()?;
        // Striping information (2 bytes) is tolerated if absent.
        let _striping = r.u16().unwrap_or(0);

        let auto_height = height == 0xFFFF_FFFF;
        let h = if auto_height { 0 } else { height as usize };
        if width == 0 || width > MAX_DIMENSION || h > MAX_DIMENSION {
            return Err(err(format!("implausible page size {width}x{height}")));
        }
        if width.div_ceil(8).saturating_mul(h) > MAX_OUTPUT {
            return Err(err("page exceeds the output size limit"));
        }
        self.pixels.check(width, h, "page")?;
        self.pixels.cover(width * h);
        self.page_default_pixel = (flags >> 2) & 1;
        self.page_auto_height = auto_height;
        self.page = Some(Bitmap::new(width, h, self.page_default_pixel)?);
        Ok(())
    }

    /// End-of-stripe segment: 4-byte Y coordinate of the stripe's last row.
    fn process_end_of_stripe(&mut self, data: &[u8]) -> Result<()> {
        let mut r = Reader::new(data);
        let y = r.u32()? as usize;
        self.grow_page_rows(y.saturating_add(1));
        Ok(())
    }

    /// Grow an auto-height page to at least `rows` rows (clamped to the
    /// safety caps — clamping warns instead of failing the whole image).
    fn grow_page_rows(&mut self, rows: usize) {
        if !self.page_auto_height {
            return;
        }
        let Some(page) = &mut self.page else { return };
        if rows <= page.height {
            return;
        }
        let row_cap = (self.pixels.max_pixels / page.width.max(1))
            .min(MAX_OUTPUT / page.width.div_ceil(8))
            .min(MAX_DIMENSION);
        let new_h = rows.min(row_cap);
        if new_h < rows {
            warn!("JBIG2Decode: striped page growth clamped to {new_h} rows");
        }
        if new_h > page.height {
            page.resize_rows(new_h, self.page_default_pixel);
        }
    }

    /// Compose a decoded region bitmap onto the page with its combination
    /// operator, creating an implicit page if no page info segment was seen.
    fn compose_to_page(&mut self, info: &RegionInfo, bm: &Bitmap) -> Result<()> {
        if self.page.is_none() {
            warn!("JBIG2Decode: region segment before page information; creating implicit page");
            let (w, h) = (
                info.x.saturating_add(bm.width),
                info.y.saturating_add(bm.height),
            );
            self.pixels.check(w, h, "implicit page")?;
            self.page = Some(Bitmap::new(w, h, 0)?);
        } else {
            self.grow_page_rows(info.y.saturating_add(bm.height));
        }
        let page = self.page.as_mut().expect("page was just ensured");
        compose_bitmap(page, bm, info.x, info.y, info.op);
        Ok(())
    }

    /// Generic region segment (T.88 7.4.6): MMR or arithmetic coding.
    fn decode_generic_region_segment(
        &mut self,
        data: &[u8],
        unknown_length: bool,
    ) -> Result<(RegionInfo, Bitmap)> {
        let (body, unknown_row_count) = if unknown_length {
            if data.len() < 22 {
                return Err(err("unknown-length generic region payload too short"));
            }
            let (head, tail) = data.split_at(data.len() - 4);
            let row_count = u32::from_be_bytes(tail.try_into().unwrap()) as usize;
            (head, Some(row_count))
        } else {
            (data, None)
        };

        let mut r = Reader::new(body);
        let info = if let Some(row_count) = unknown_row_count {
            // T.88 7.4.6.4: row_count must be <= declared region height;
            // validate actual decoded dimensions against safety limits.
            let width = r.u32()? as usize;
            let declared_height = r.u32()? as usize;
            let x = r.u32()? as usize;
            let y = r.u32()? as usize;
            let op = r.u8()? & 7;
            if row_count > declared_height {
                return Err(err(format!(
                    "unknown-length generic region row count {row_count} exceeds declared height {declared_height}"
                )));
            }
            if width > MAX_DIMENSION
                || row_count > MAX_DIMENSION
                || x > MAX_DIMENSION
                || y > MAX_DIMENSION
            {
                return Err(err(format!(
                    "implausible region geometry {width}x{row_count}+{x}+{y}"
                )));
            }
            self.pixels.check(width, row_count, "region")?;
            RegionInfo {
                width,
                height: row_count,
                x,
                y,
                op,
            }
        } else {
            parse_region_info(&mut r, &self.pixels)?
        };

        let flags = r.u8()?;
        let mmr = flags & 1 != 0;
        let template = (flags >> 1) & 3;
        let tpgdon = flags & 8 != 0;
        // T.88 Table 2 / 7.4.6.2: EXTTEMPLATE applies only when MMR=0 and GBTEMPLATE=0.
        let ext_template = !mmr && template == 0 && (flags & 0x10 != 0);

        self.pixels.charge_region(info.width, info.height)?;

        if mmr {
            if info.height == 0 {
                return Ok((info.clone(), Bitmap::new(info.width, 0, 0)?));
            }
            // MMR is T.6 (Group 4) with 1 = black, exactly the CCITT decoder's
            // /BlackIs1 true packing; unpack its rows into the native bitmap.
            let params = crate::ccitt::CcittParams {
                k: -1,
                columns: info.width.max(1),
                rows: info.height,
                black_is_1: true,
                byte_align: false,
                ..Default::default()
            };
            let packed = crate::ccitt::decode(r.rest(), &params, self.budget)?;
            let bm = unpack_rows(&packed, info.width, info.height)?;
            return Ok((info, bm));
        }

        let mut at = [(0i8, 0i8); 4];
        let ext_at = if ext_template {
            let mut pixels = [(0i8, 0i8); 12];
            for slot in &mut pixels {
                *slot = validate_at_pixel((r.i8()?, r.i8()?))?;
            }
            Some(pixels)
        } else {
            let n_at = if template == 0 { 4 } else { 1 };
            for slot in at.iter_mut().take(n_at) {
                *slot = validate_at_pixel((r.i8()?, r.i8()?))?;
            }
            None
        };
        let payload = r.rest();
        let budget = region_iteration_budget(payload.len(), info.width, info.height);
        let mut mq = MqDecoder::new(payload, budget);
        let mut cx = vec![0u8; 1 << gb_context_bits(template)];
        let bm = decode_generic(
            &mut mq,
            &mut cx,
            info.width,
            info.height,
            &GenericParams {
                template,
                tpgdon,
                at,
                ext_at,
            },
            budget,
        )?;
        Ok((info, bm))
    }

    /// Generic refinement region segment (T.88 7.4.7). The reference bitmap is
    /// a referred intermediate region (if exactly one is referred) or the
    /// current page contents at the region's location.
    fn decode_refinement_region_segment(
        &mut self,
        h: &SegmentHeader,
        data: &[u8],
    ) -> Result<(RegionInfo, Bitmap)> {
        let mut r = Reader::new(data);
        let info = parse_region_info(&mut r, &self.pixels)?;
        let flags = r.u8()?;
        let template = flags & 1;
        let tpgron = flags & 2 != 0;

        self.pixels.charge_region(info.width, info.height)?;

        let mut at = [(0i8, 0i8); 2];
        if template == 0 {
            at[0] = validate_at_pixel((r.i8()?, r.i8()?))?;
            at[1] = (r.i8()?, r.i8()?);
        }

        // Locate the reference: a referred region segment, else the page.
        // Per T.88 7.4.7.5 and Table 38, standalone generic refinement region
        // segments share their referred region's origin and use zero offsets.
        let owned_refr: Option<Bitmap>;
        let refr: &Bitmap =
            if let Some(num) = h.referred.iter().find(|n| self.regions.contains_key(n)) {
                &self.regions[num].1
            } else {
                let page = self
                    .page
                    .as_ref()
                    .ok_or_else(|| err("refinement region with no page reference"))?;
                let mut refr = Bitmap::new(info.width, info.height, 0)?;
                if info.x < page.width && info.y < page.height {
                    let copy_w = info.width.min(page.width - info.x);
                    let copy_h = info.height.min(page.height - info.y);
                    let ds = refr.stride;
                    let ss = page.stride;
                    for y in 0..copy_h {
                        let py = info.y + y;
                        combine_row_bits(
                            &mut refr.words[y * ds..(y + 1) * ds],
                            0,
                            &page.words[py * ss..(py + 1) * ss],
                            info.x,
                            copy_w,
                            4, // REPLACE
                        );
                    }
                }
                owned_refr = Some(refr);
                owned_refr.as_ref().expect("just assigned Some")
            };

        let payload = r.rest();
        let budget = region_iteration_budget(payload.len(), info.width, info.height);
        let mut mq = MqDecoder::new(payload, budget);
        let mut cx = vec![0u8; 1 << 13];
        let bm = decode_refinement(
            &mut mq,
            &mut cx,
            info.width,
            info.height,
            refr,
            &RefinementParams {
                template,
                tpgron,
                at,
                dx: 0,
                dy: 0,
            },
            budget,
        )?;
        // When refining the page in place, the result REPLACES the page area
        // (operator REPLACE), since the reference already held those pixels.
        let mut info = info;
        if !h.referred.iter().any(|n| self.regions.contains_key(n)) {
            info.op = 4; // REPLACE
        }
        Ok((info, bm))
    }

    /// Collect referred custom Huffman tables (type-53 segments) in referral
    /// order, for runtime table selection in regions/dictionaries.
    /// M2 Fix: Clone the tables to avoid borrow conflicts when budget is threaded.
    fn referred_huff_tables(&self, h: &SegmentHeader) -> Vec<HuffTable> {
        h.referred
            .iter()
            .filter_map(|n| self.huff_tables.get(n).cloned())
            .collect()
    }

    /// Check the aggregate import count before allocating the temporary list.
    /// Referral order and repeated occurrences are meaningful symbol indices.
    fn imported_symbols(&self, h: &SegmentHeader, limit: usize) -> Result<Vec<Rc<Bitmap>>> {
        let mut total = 0usize;
        for referred in &h.referred {
            match self.symbol_dicts.get(referred) {
                Some(Some(symbols)) => {
                    total = total
                        .checked_add(symbols.len())
                        .filter(|&count| count <= limit)
                        .ok_or_else(|| err("too many imported symbols"))?;
                }
                Some(None) => return Err(err("referred symbol dictionary failed to decode")),
                None => {}
            }
        }
        let mut imported = Vec::new();
        imported
            .try_reserve_exact(total)
            .map_err(|_| err("cannot reserve imported symbols"))?;
        for referred in &h.referred {
            if let Some(Some(symbols)) = self.symbol_dicts.get(referred) {
                imported.extend(symbols.iter().cloned());
            }
        }
        Ok(imported)
    }

    /// Symbol dictionary segment (T.88 6.5 / 7.4.3). Supports arithmetic and
    /// Huffman entropy coding, refinement/aggregate (SDREFAGG) symbols, and
    /// retained/imported bitmap coding contexts (`SDCTXUSED` / `SDCTXRETAINED`).
    fn decode_symbol_dict(
        &mut self,
        h: &SegmentHeader,
        data: &[u8],
    ) -> Result<(Vec<Rc<Bitmap>>, Option<RetainedSymbolContexts>)> {
        let mut r = Reader::new(data);
        let flags = r.u16()?;
        let sd_huff = flags & 1 != 0;
        let sd_refagg = flags & 2 != 0;
        let huff_dh_sel = ((flags >> 2) & 3) as usize;
        let huff_dw_sel = ((flags >> 4) & 3) as usize;
        let huff_bm_sel = ((flags >> 6) & 1) as usize;
        let huff_agg_sel = ((flags >> 7) & 1) as usize;
        let ctx_used = flags & 0x100 != 0;
        let ctx_retained = flags & 0x200 != 0;
        let template = ((flags >> 10) & 3) as u8;
        let r_template = ((flags >> 12) & 1) as u8;

        // T.88 7.4.2.2 step 3: when SDCTXUSED=1, clone GB/GR contexts from the
        // last referred symbol dictionary segment (templates must match).
        let (init_cx_gb, mut init_cx_gr) = if ctx_used {
            let Some(prev_num) = h
                .referred
                .iter()
                .rev()
                .copied()
                .find(|num| self.symbol_dicts.contains_key(num))
            else {
                return Err(err("SDCTXUSED set without a referred symbol dictionary"));
            };
            let Some(retained) = self.symbol_contexts.get(&prev_num) else {
                return Err(err(format!(
                    "SDCTXUSED refers to symbol dictionary {prev_num} with no retained contexts"
                )));
            };
            if retained.template != template || retained.r_template != r_template {
                return Err(err(
                    "SDCTXUSED template mismatch with referred symbol dictionary",
                ));
            }
            (retained.cx_gb.clone(), retained.cx_gr.clone())
        } else {
            (
                vec![0u8; 1 << gb_context_bits(template)],
                vec![0u8; 1 << gr_context_bits(r_template)],
            )
        };

        let mut at = [(0i8, 0i8); 4];
        if !sd_huff {
            let n_at = if template == 0 { 4 } else { 1 };
            for slot in at.iter_mut().take(n_at) {
                *slot = validate_at_pixel((r.i8()?, r.i8()?))?;
            }
        }
        // Refinement AT pixels (only when refinement is used and r_template 0).
        let mut r_at = [(0i8, 0i8); 2];
        if sd_refagg && r_template == 0 {
            r_at[0] = validate_at_pixel((r.i8()?, r.i8()?))?;
            r_at[1] = (r.i8()?, r.i8()?);
        }

        let num_ex = r.u32()? as usize;
        let num_new = r.u32()? as usize;
        if num_ex > MAX_SYMBOLS || num_new > MAX_SYMBOLS {
            return Err(err(format!(
                "symbol dictionary declares too many symbols ({num_new} new, {num_ex} exported)"
            )));
        }

        // Input symbols: the exported symbols of referred symbol dictionaries,
        // in referral order. Other referred segment types are ignored.
        let input = self.imported_symbols(h, MAX_SYMBOLS)?;

        let total_input_plus_new = input.len() + num_new;
        // T.88 6.5.8.2.3 / A.3: arithmetic IAID uses ceil(log2(n)) bits (0 when
        // there is a single symbol); only Huffman coding clamps to >= 1.
        let sym_code_len = ceil_log2(total_input_plus_new.max(1));

        // Plausibility check for arithmetic symbol dictionaries: similar to pattern
        // dicts, reject when declared symbol count vastly exceeds the payload size.
        // Each symbol needs at least a few bytes (height-class delta, width delta,
        // bitmap or refinement data). 1K:1 is generous; real encoders are denser.
        if !sd_huff && num_new > r.remaining().saturating_mul(1024) {
            return Err(err(format!(
                "symbol dictionary: {num_new} new symbols declared, only {} bytes payload",
                r.remaining()
            )));
        }

        // Decode the new symbols, then the export flags, off one live stream.
        let (exported, retained) = if sd_huff {
            // Resolve the Huffman tables for SDHUFF (selectors 0/1 = standard,
            // 3 = next custom table in referral order). DH uses B.4/B.5, DW uses
            // B.2/B.3, BMSIZE uses B.1, AGGINST uses B.1.
            let custom = self.referred_huff_tables(h);
            let mut custom_iter = custom.iter();
            let mut next_custom = || -> Result<&HuffTable> {
                custom_iter
                    .next()
                    .ok_or_else(|| err("SDHUFF references missing custom table"))
            };
            let dh = match huff_dh_sel {
                0 => HuffSel::Std(standard_huff_table(4)),
                1 => HuffSel::Std(standard_huff_table(5)),
                _ => HuffSel::Custom(next_custom()?),
            };
            let dw = match huff_dw_sel {
                0 => HuffSel::Std(standard_huff_table(2)),
                1 => HuffSel::Std(standard_huff_table(3)),
                _ => HuffSel::Custom(next_custom()?),
            };
            let bmsize = match huff_bm_sel {
                0 => HuffSel::Std(standard_huff_table(1)),
                _ => HuffSel::Custom(next_custom()?),
            };
            let aggregation = if sd_refagg {
                let instances = match huff_agg_sel {
                    0 => HuffSel::Std(standard_huff_table(1)),
                    _ => HuffSel::Custom(next_custom()?),
                };
                // Table 17: B.6/B.8/B.11 for placement, B.15 for all four
                // refinement deltas and B.1 for RSIZE, with fixed-width IDs.
                let flags = (1 << 6) | (1 << 8) | (1 << 10) | (1 << 12);
                let ids = HuffSymbolIds::Fixed(sym_code_len.max(1));
                Some(HuffRefAgg {
                    instances,
                    geom: TextRegionGeom::aggregate(r_template, r_at),
                    tables: HuffTextTables::select(ids, flags, &[])?,
                    cx_gr: &mut init_cx_gr,
                })
            } else {
                None
            };
            let exported = self.decode_symbol_dict_huff(
                r.rest(),
                num_new,
                num_ex,
                input,
                dh.table(),
                dw.table(),
                bmsize.table(),
                aggregation,
            )?;
            let retained = ctx_retained.then_some(RetainedSymbolContexts {
                template,
                r_template,
                cx_gb: init_cx_gb,
                cx_gr: init_cx_gr,
            });
            (exported, retained)
        } else {
            self.decode_symbol_dict_arith(
                r.rest(),
                num_new,
                num_ex,
                &input,
                template,
                at,
                sd_refagg,
                r_template,
                r_at,
                sym_code_len,
                init_cx_gb,
                init_cx_gr,
                ctx_retained,
            )?
        };
        // Admit the export list and retained coding state together so a
        // rejected dictionary never charges bitmaps or publishes contexts.
        let context_bytes = retained
            .as_ref()
            .map_or(0, |ctx| (ctx.cx_gb.len() + ctx.cx_gr.len()) as u64);
        self.pixels
            .retain_shared(&exported, context_bytes, "symbol dictionary")?;
        Ok((exported, retained))
    }

    /// Arithmetic symbol-dictionary body: decode the new symbols (with optional
    /// refinement/aggregation) then the export flags, all off the live MQ
    /// stream, returning the exported symbols and optional retained contexts
    /// (T.88 6.5.5–6.5.10, 7.4.2.2).
    #[allow(clippy::too_many_arguments)]
    fn decode_symbol_dict_arith(
        &mut self,
        payload: &[u8],
        num_new: usize,
        num_ex: usize,
        input: &[Rc<Bitmap>],
        template: u8,
        at: [(i8, i8); 4],
        sd_refagg: bool,
        r_template: u8,
        r_at: [(i8, i8); 2],
        sym_code_len: u32,
        mut cx_gb: Vec<u8>,
        mut cx_gr: Vec<u8>,
        ctx_retained: bool,
    ) -> Result<(Vec<Rc<Bitmap>>, Option<RetainedSymbolContexts>)> {
        let budget = mq_iteration_budget(payload.len());
        let mut mq = MqDecoder::new(payload, budget);
        let mut iadh = vec![0u8; INT_CTX_SIZE];
        let mut iadw = vec![0u8; INT_CTX_SIZE];
        let mut iaex = vec![0u8; INT_CTX_SIZE];
        let mut iaai = vec![0u8; INT_CTX_SIZE];
        let mut iadt = vec![0u8; INT_CTX_SIZE];
        let mut iafs = vec![0u8; INT_CTX_SIZE];
        let mut iads = vec![0u8; INT_CTX_SIZE];
        let mut iait = vec![0u8; INT_CTX_SIZE];
        let mut iari = vec![0u8; INT_CTX_SIZE];
        let mut iardw = vec![0u8; INT_CTX_SIZE];
        let mut iardh = vec![0u8; INT_CTX_SIZE];
        let mut iardx = vec![0u8; INT_CTX_SIZE];
        let mut iardy = vec![0u8; INT_CTX_SIZE];
        let mut iaid = vec![0u8; 1usize << (sym_code_len + 1)];
        let gp = GenericParams {
            template,
            tpgdon: false,
            at,
            ext_at: None,
        };

        let mut new_syms: Vec<Rc<Bitmap>> = Vec::with_capacity(num_new.min(1024));
        // REFAGG symbol IDs index input ++ new (T.88 6.5.8.2); keep that
        // concatenation up to date as symbols are decoded instead of
        // rebuilding it for every symbol (quadratic in the symbol count).
        let mut refagg_syms: Vec<Rc<Bitmap>> = if sd_refagg {
            input.to_vec()
        } else {
            Vec::new()
        };
        let mut hc_height: i64 = 0;
        let mut symbols = SymbolBudget::default();
        let mut iterations = 0usize;
        // Total decode_int budget: each symbol needs ~2 decode_int calls (DH, DW),
        // plus some for export flags. Cap at 10K total IAx calls for tiny payloads.
        let max_iterations = num_new.saturating_mul(2).saturating_add(num_ex).min(10_000);
        while new_syms.len() < num_new {
            iterations += 1;
            if iterations > max_iterations {
                return Err(err("symbol dictionary decode exceeded iteration budget"));
            }
            let dh =
                decode_int(&mut mq, &mut iadh)?.ok_or_else(|| err("unexpected OOB in IADH"))?;
            hc_height += dh;
            if hc_height <= 0 || hc_height > MAX_DIMENSION as i64 {
                return Err(err(format!("implausible symbol height {hc_height}")));
            }
            let mut sym_width: i64 = 0;
            let mut width_iterations = 0usize;
            let max_width_iterations = num_new.saturating_add(1).min(10_000);
            while let Some(dw) = decode_int(&mut mq, &mut iadw)? {
                width_iterations += 1;
                if width_iterations > max_width_iterations {
                    return Err(err(
                        "symbol dictionary width loop exceeded iteration budget",
                    ));
                }
                sym_width += dw;
                if sym_width <= 0 || sym_width > MAX_DIMENSION as i64 {
                    return Err(err(format!("implausible symbol width {sym_width}")));
                }
                if new_syms.len() >= num_new {
                    return Err(err("more symbols coded than declared"));
                }
                symbols.reserve(&self.pixels, sym_width as usize, hc_height as usize)?;
                let bm = if sd_refagg {
                    // REFAGG: IAAI counts the aggregate instances (T.88 6.5.8.2).
                    let n_inst = decode_int(&mut mq, &mut iaai)?
                        .ok_or_else(|| err("unexpected OOB in IAAI"))?;
                    if n_inst == 1 {
                        // Single-instance refinement of an existing symbol.
                        let id = decode_iaid(&mut mq, &mut iaid, sym_code_len)?;
                        let rdx = decode_int(&mut mq, &mut iardx)?
                            .ok_or_else(|| err("unexpected OOB in IARDX"))?;
                        let rdy = decode_int(&mut mq, &mut iardy)?
                            .ok_or_else(|| err("unexpected OOB in IARDY"))?;
                        let refr = refagg_syms.get(id).ok_or_else(|| {
                            err(format!("refinement symbol id {id} out of range"))
                        })?;
                        decode_refinement(
                            &mut mq,
                            &mut cx_gr,
                            sym_width as usize,
                            hc_height as usize,
                            refr,
                            &RefinementParams {
                                template: r_template,
                                tpgron: false,
                                at: r_at,
                                dx: rdx as i32,
                                dy: rdy as i32,
                            },
                            budget,
                        )?
                    } else {
                        // Aggregate: a text region placing n_inst instances.
                        if n_inst <= 0 || n_inst as usize > MAX_INSTANCES {
                            return Err(err("implausible aggregate instance count"));
                        }
                        let mut ctx = TextArithCtx {
                            iadt: &mut iadt,
                            iafs: &mut iafs,
                            iads: &mut iads,
                            iait: &mut iait,
                            iari: &mut iari,
                            iardw: &mut iardw,
                            iardh: &mut iardh,
                            iardx: &mut iardx,
                            iardy: &mut iardy,
                            iaid: &mut iaid,
                            cx_gr: &mut cx_gr,
                        };
                        decode_text_region_arith(
                            &mut mq,
                            sym_width as usize,
                            hc_height as usize,
                            &refagg_syms,
                            n_inst as usize,
                            sym_code_len,
                            &TextRegionGeom::aggregate(r_template, r_at),
                            &mut ctx,
                            budget,
                            &mut self.pixels,
                        )?
                    }
                } else {
                    decode_generic(
                        &mut mq,
                        &mut cx_gb,
                        sym_width as usize,
                        hc_height as usize,
                        &gp,
                        budget,
                    )?
                };
                let bm = Rc::new(bm);
                if sd_refagg {
                    refagg_syms.push(Rc::clone(&bm));
                }
                new_syms.push(bm);
            }
        }

        // Export flags (T.88 6.5.10): IAEX run lengths over input++new.
        let total = input.len() + new_syms.len();
        let mut exported: Vec<Rc<Bitmap>> = Vec::with_capacity(num_ex.min(1024));
        let mut idx = 0usize;
        let mut exporting = false;
        let mut export_iterations = 0usize;
        while idx < total {
            export_iterations += 1;
            if export_iterations > total.saturating_mul(2) {
                return Err(err(
                    "symbol dictionary export loop exceeded iteration budget",
                ));
            }
            let run =
                decode_int(&mut mq, &mut iaex)?.ok_or_else(|| err("unexpected OOB in IAEX"))?;
            if run < 0 || idx as i64 + run > total as i64 {
                return Err(err("invalid symbol export run length"));
            }
            if exporting {
                for i in idx..idx + run as usize {
                    exported.push(if i < input.len() {
                        Rc::clone(&input[i])
                    } else {
                        Rc::clone(&new_syms[i - input.len()])
                    });
                }
            }
            idx += run as usize;
            exporting = !exporting;
        }
        if exported.len() != num_ex {
            warn!(
                "JBIG2Decode: symbol dictionary exported {} symbols, declared {num_ex}",
                exported.len()
            );
        }
        let retained = ctx_retained.then_some(RetainedSymbolContexts {
            template,
            r_template,
            cx_gb,
            cx_gr,
        });
        Ok((exported, retained))
    }

    /// Decode one SDREFAGG symbol before reading the next width (T.88 6.5.8.2).
    fn decode_huff_aggregate(
        &mut self,
        br: &mut BitReader,
        size: (usize, usize),
        symbols: &[Rc<Bitmap>],
        agg: &mut HuffRefAgg,
    ) -> Result<Bitmap> {
        let count = agg
            .instances
            .table()
            .decode(br)
            .ok_or_else(|| err("unexpected OOB in Huffman AGGINST"))?;
        if !(1..=MAX_INSTANCES as i64).contains(&count) {
            return Err(err("implausible aggregate instance count"));
        }
        if count == 1 {
            let id = agg.tables.ids.read(br)?;
            let sym = symbols
                .get(id)
                .ok_or_else(|| err(format!("refinement symbol id {id} out of range")))?;
            return agg.tables.refinement(
                br,
                agg.cx_gr,
                &agg.geom,
                sym,
                Some(size),
                &mut self.pixels,
            );
        }
        // Each placement needs at least one ID bit and one RI bit. Do not
        // let the reader's zero padding manufacture arbitrarily many instances.
        let bits_left = br.data.len().saturating_mul(8).saturating_sub(br.pos);
        if count as usize > bits_left / 2 {
            return Err(err("truncated Huffman aggregate"));
        }
        self.decode_huff_placements(
            br,
            size,
            &agg.geom,
            symbols,
            count as usize,
            &agg.tables,
            agg.cx_gr,
        )
    }

    /// Huffman symbol dictionaries (T.88 6.5.8.2.3 / 6.5.9) either refine
    /// each symbol inline or slice a collective bitmap after the height class.
    #[allow(clippy::too_many_arguments)]
    fn decode_symbol_dict_huff(
        &mut self,
        payload: &[u8],
        num_new: usize,
        num_ex: usize,
        mut symbols: Vec<Rc<Bitmap>>,
        dh_tab: &HuffTable,
        dw_tab: &HuffTable,
        bmsize_tab: &HuffTable,
        mut aggregation: Option<HuffRefAgg>,
    ) -> Result<Vec<Rc<Bitmap>>> {
        let mut br = BitReader::new(payload);
        // Previously decoded symbols immediately become valid references.
        let total = symbols.len() + num_new;
        let mut hc_height: i64 = 0;
        let mut symbol_budget = SymbolBudget::default();
        let mut iterations = 0usize;
        while symbols.len() < total {
            iterations += 1;
            if iterations > num_new.saturating_mul(2) {
                return Err(err("symbol dictionary decode exceeded iteration budget"));
            }
            let dh = dh_tab
                .decode(&mut br)
                .ok_or_else(|| err("unexpected OOB in Huffman DH"))?;
            hc_height += dh;
            if hc_height <= 0 || hc_height > MAX_DIMENSION as i64 {
                return Err(err(format!("implausible symbol height {hc_height}")));
            }
            let mut widths: Vec<usize> = Vec::new();
            let mut sym_width: i64 = 0;
            let mut totwidth: i64 = 0;
            let mut width_iterations = 0usize;
            // OOB from DW ends the height class.
            while let Some(dw) = dw_tab.decode(&mut br) {
                width_iterations += 1;
                if width_iterations > num_new.saturating_add(1) {
                    return Err(err(
                        "symbol dictionary width loop exceeded iteration budget",
                    ));
                }
                sym_width += dw;
                if sym_width <= 0 || sym_width > MAX_DIMENSION as i64 {
                    return Err(err(format!("implausible symbol width {sym_width}")));
                }
                let index = symbols.len() + widths.len();
                if index >= total {
                    return Err(err("more symbols coded than declared"));
                }
                symbol_budget.reserve(&self.pixels, sym_width as usize, hc_height as usize)?;
                if let Some(agg) = &mut aggregation {
                    let bm = self.decode_huff_aggregate(
                        &mut br,
                        (sym_width as usize, hc_height as usize),
                        &symbols,
                        agg,
                    )?;
                    symbols.push(Rc::new(bm));
                } else {
                    totwidth += sym_width;
                    widths.push(sym_width as usize);
                }
            }
            if totwidth <= 0 {
                continue;
            }
            // BMSIZE (T.88 6.5.9): 0 → uncompressed byte-aligned rows of
            // `ch * ceil(cw / 8)` bytes; >0 → MMR-coded in `bmsize` bytes.
            let bmsize = bmsize_tab
                .decode(&mut br)
                .ok_or_else(|| err("unexpected OOB in Huffman BMSIZE"))?;
            let bmsize =
                usize::try_from(bmsize).map_err(|_| err("negative or invalid Huffman BMSIZE"))?;
            br.byte_align();
            let cw = totwidth as usize;
            let ch = hc_height as usize;
            let start = br.byte_pos();
            let (collective, end) = if bmsize == 0 {
                let raw_len = cw
                    .div_ceil(8)
                    .checked_mul(ch)
                    .ok_or_else(|| err("collective bitmap size overflow"))?;
                let end = start
                    .checked_add(raw_len)
                    .filter(|&e| e <= payload.len())
                    .ok_or_else(|| err("truncated uncompressed collective bitmap"))?;
                self.budget.reserve(raw_len as u64)?;
                (unpack_rows(&payload[start..end], cw, ch)?, end)
            } else {
                let end = start
                    .checked_add(bmsize)
                    .filter(|&e| e <= payload.len())
                    .ok_or_else(|| err("truncated MMR collective bitmap"))?;
                let mmr_data = &payload[start..end];
                let params = crate::ccitt::CcittParams {
                    k: -1,
                    columns: cw.max(1),
                    rows: ch,
                    black_is_1: true,
                    byte_align: false,
                    ..Default::default()
                };
                let packed = crate::ccitt::decode(mmr_data, &params, self.budget)?;
                (unpack_rows(&packed, cw, ch)?, end)
            };
            br.pos = end
                .checked_mul(8)
                .ok_or_else(|| err("Huffman collective bitmap bit offset overflow"))?;
            let mut x0 = 0usize;
            for &w in &widths {
                let mut sym = Bitmap::new(w, ch, 0)?;
                for yy in 0..ch {
                    for xx in 0..w {
                        if collective.get((x0 + xx) as i64, yy as i64) != 0 {
                            sym.set(xx, yy, 1);
                        }
                    }
                }
                symbols.push(Rc::new(sym));
                x0 += w;
            }
        }

        // Export flags via table B.1 run lengths (T.88 6.5.10).
        let ex_tab = standard_huff_table(1);
        let mut exported: Vec<Rc<Bitmap>> = Vec::with_capacity(num_ex.min(1024));
        let mut idx = 0usize;
        let mut exporting = false;
        let mut export_iterations = 0usize;
        while idx < total {
            export_iterations += 1;
            if export_iterations > total.saturating_mul(2) {
                return Err(err(
                    "symbol dictionary export loop exceeded iteration budget",
                ));
            }
            let run = ex_tab
                .decode(&mut br)
                .ok_or_else(|| err("unexpected OOB in Huffman EXFLAGS"))?;
            if run < 0 || idx as i64 + run > total as i64 {
                return Err(err("invalid symbol export run length"));
            }
            if exporting {
                exported.extend_from_slice(&symbols[idx..idx + run as usize]);
            }
            idx += run as usize;
            exporting = !exporting;
        }
        if exported.len() != num_ex {
            warn!(
                "JBIG2Decode: Huffman symbol dictionary exported {} symbols, declared {num_ex}",
                exported.len()
            );
        }
        Ok(exported)
    }

    /// Text region segment (T.88 6.4 / 7.4.4): arithmetic or Huffman coding,
    /// with optional per-instance symbol refinement.
    fn decode_text_region(
        &mut self,
        h: &SegmentHeader,
        data: &[u8],
    ) -> Result<(RegionInfo, Bitmap)> {
        let mut r = Reader::new(data);
        let info = parse_region_info(&mut r, &self.pixels)?;
        let flags = r.u16()?;
        let sb_huff = flags & 1 != 0;
        let sb_refine = flags & 2 != 0;
        let log_strips = ((flags >> 2) & 3) as u32;
        let strips = 1i64 << log_strips;
        let ref_corner = ((flags >> 4) & 3) as u8; // 0=BL 1=TL 2=BR 3=TR
        let transposed = flags & 0x40 != 0;
        let comb_op = ((flags >> 7) & 3) as u8;
        let def_pixel = ((flags >> 9) & 1) as u8;
        let mut ds_offset = ((flags >> 10) & 0x1F) as i64; // 5-bit signed
        if ds_offset > 15 {
            ds_offset -= 32;
        }
        let r_template = ((flags >> 15) & 1) as u8;

        // Huffman flags (T.88 7.4.4.1.2): per-field table selectors.
        let huff_flags = if sb_huff { r.u16()? } else { 0 };

        let mut r_at = [(0i8, 0i8); 2];
        if sb_refine && r_template == 0 {
            r_at[0] = validate_at_pixel((r.i8()?, r.i8()?))?;
            r_at[1] = (r.i8()?, r.i8()?);
        }
        let num_instances = r.u32()? as usize;
        if num_instances > MAX_INSTANCES {
            return Err(err(format!(
                "text region declares too many instances ({num_instances})"
            )));
        }

        // Gather symbols from the referred symbol dictionaries.
        let symbols = self.imported_symbols(h, MAX_SYMBOLS)?;
        if symbols.is_empty() {
            return Err(err("text region refers to no usable symbols"));
        }
        // The import admission check also bounds the IAID context allocation.
        // T.88 7.4.3.1 / A.3: arithmetic IAID uses ceil(log2(SBNUMSYMS)) bits
        // (0 bits when SBNUMSYMS == 1, returning symbol 0 without reading MQ).
        let sym_code_len = ceil_log2(symbols.len());

        let geom = TextRegionGeom {
            log_strips,
            strips,
            ref_corner,
            transposed,
            comb_op,
            def_pixel,
            ds_offset,
            sb_refine,
            r_template,
            r_at,
        };

        if sb_huff {
            return self.decode_text_region_huff(
                r.rest(),
                &info,
                &geom,
                huff_flags,
                h,
                &symbols,
                num_instances,
            );
        }

        let payload = r.rest();
        let budget = mq_iteration_budget(payload.len());
        let mut mq = MqDecoder::new(payload, budget);
        let mut iadt = vec![0u8; INT_CTX_SIZE];
        let mut iafs = vec![0u8; INT_CTX_SIZE];
        let mut iads = vec![0u8; INT_CTX_SIZE];
        let mut iait = vec![0u8; INT_CTX_SIZE];
        let mut iari = vec![0u8; INT_CTX_SIZE];
        let mut iardw = vec![0u8; INT_CTX_SIZE];
        let mut iardh = vec![0u8; INT_CTX_SIZE];
        let mut iardx = vec![0u8; INT_CTX_SIZE];
        let mut iardy = vec![0u8; INT_CTX_SIZE];
        let mut iaid = vec![0u8; 1usize << (sym_code_len + 1)];
        let mut cx_gr = vec![0u8; 1 << 13];
        let mut ctx = TextArithCtx {
            iadt: &mut iadt,
            iafs: &mut iafs,
            iads: &mut iads,
            iait: &mut iait,
            iari: &mut iari,
            iardw: &mut iardw,
            iardh: &mut iardh,
            iardx: &mut iardx,
            iardy: &mut iardy,
            iaid: &mut iaid,
            cx_gr: &mut cx_gr,
        };
        let bm = decode_text_region_arith(
            &mut mq,
            info.width,
            info.height,
            &symbols,
            num_instances,
            sym_code_len,
            &geom,
            &mut ctx,
            budget,
            &mut self.pixels,
        )?;
        Ok((info, bm))
    }

    /// Huffman text-region body (T.88 6.4.5 with Huffman entropy). Resolves the
    /// FS/DS/DT/RDW/RDH/RDX/RDY tables and the runtime symbol-ID table, then
    /// runs the placement loop with optional refinement.
    #[allow(clippy::too_many_arguments)]
    fn decode_text_region_huff(
        &mut self,
        payload: &[u8],
        info: &RegionInfo,
        geom: &TextRegionGeom,
        huff_flags: u16,
        h: &SegmentHeader,
        symbols: &[Rc<Bitmap>],
        num_instances: usize,
    ) -> Result<(RegionInfo, Bitmap)> {
        let custom = self.referred_huff_tables(h);
        let mut br = BitReader::new(payload);
        let ids = HuffSymbolIds::Table(read_symbol_id_huff_table(&mut br, symbols.len())?);
        let bits_left = br.data.len().saturating_mul(8).saturating_sub(br.pos);
        if num_instances > bits_left.saturating_add(8) {
            return Err(err("truncated Huffman text region"));
        }
        let tables = HuffTextTables::select(ids, huff_flags, &custom)?;
        // T.88 6.4.11: refinement arithmetic contexts persist across all
        // refined instances in the same Huffman text region.
        let mut cx_gr = if geom.sb_refine {
            vec![0u8; 1 << gr_context_bits(geom.r_template)]
        } else {
            Vec::new()
        };
        let bm = self.decode_huff_placements(
            &mut br,
            (info.width, info.height),
            geom,
            symbols,
            num_instances,
            &tables,
            &mut cx_gr,
        )?;
        Ok((info.clone(), bm))
    }

    /// A dictionary aggregate uses the same placement stream as a Huffman
    /// text region, starting at the current bit position (T.88 Table 17).
    #[allow(clippy::too_many_arguments)]
    fn decode_huff_placements(
        &mut self,
        br: &mut BitReader,
        size: (usize, usize),
        geom: &TextRegionGeom,
        symbols: &[Rc<Bitmap>],
        num_instances: usize,
        tables: &HuffTextTables,
        cx_gr: &mut [u8],
    ) -> Result<Bitmap> {
        let mut bm = Bitmap::new(size.0, size.1, geom.def_pixel)?;
        self.pixels.cover(bm.pixel_count());
        let strips = geom.strips;
        let mut stript = -tables
            .dt
            .table()
            .decode(br)
            .ok_or_else(|| err("unexpected OOB in Huffman DT"))?
            * strips;
        let mut firsts: i64 = 0;
        let mut inst = 0usize;
        let mut skipped = 0;

        'instances: while inst < num_instances {
            let dt = tables
                .dt
                .table()
                .decode(br)
                .ok_or_else(|| err("unexpected OOB in Huffman DT"))?;
            stript += dt * strips;
            let dfs = tables
                .fs
                .table()
                .decode(br)
                .ok_or_else(|| err("unexpected OOB in Huffman FS"))?;
            firsts += dfs;
            let mut curs = firsts;
            let mut first = true;
            loop {
                if !first {
                    let Some(ids) = tables.ds.table().decode(br) else {
                        break; // OOB ends the strip
                    };
                    curs += ids + geom.ds_offset;
                }
                first = false;
                if inst >= num_instances {
                    break 'instances;
                }
                let curt = if strips == 1 {
                    0
                } else {
                    br.read_bits(geom.log_strips) as i64
                };
                let t = stript + curt;
                let id = tables.ids.read(br)?;
                let sym_opt = symbols.get(id);

                let refined = if geom.sb_refine && br.read_bit() != 0 {
                    let sym = sym_opt.ok_or_else(|| err(format!("symbol id {id} out of range")))?;
                    Some(tables.refinement(br, cx_gr, geom, sym, None, &mut self.pixels)?)
                } else {
                    None
                };

                let Some(sym) = sym_opt else {
                    skipped += 1;
                    inst += 1;
                    continue;
                };

                curs += place_instance(&mut bm, sym, refined, t, curs, geom, &mut self.pixels)?;
                inst += 1;
            }
        }
        warn_skipped_symbols(skipped);
        Ok(bm)
    }

    /// Pattern dictionary segment (T.88 6.7 / 7.4.4). Decodes one wide generic
    /// region holding HDMAX+1 patterns side by side and slices it into the
    /// individual pattern bitmaps.
    fn decode_pattern_dict(&mut self, data: &[u8]) -> Result<PatternDict> {
        let mut r = Reader::new(data);
        let flags = r.u8()?;
        let mmr = flags & 1 != 0;
        let template = (flags >> 1) & 3;
        let hdpw = r.u8()? as usize;
        let hdph = r.u8()? as usize;
        let gray_max = r.u32()? as usize; // HDMAX (largest pattern index)
        if hdpw == 0 || hdph == 0 || hdpw > MAX_DIMENSION || hdph > MAX_DIMENSION {
            return Err(err(format!("implausible pattern size {hdpw}x{hdph}")));
        }
        let n_patterns = gray_max
            .checked_add(1)
            .filter(|&n| n <= MAX_SYMBOLS)
            .ok_or_else(|| err("pattern dictionary declares too many patterns"))?;
        let collective_w = hdpw
            .checked_mul(n_patterns)
            .filter(|&w| w <= MAX_DIMENSION)
            .ok_or_else(|| err("pattern dictionary collective bitmap too wide"))?;
        if collective_w
            .checked_mul(hdph)
            .map(|p| p > self.pixels.max_pixels)
            .unwrap_or(true)
        {
            return Err(err("pattern dictionary exceeds the pixel limit"));
        }

        // Plausibility check: arithmetic-coded regions require roughly 1 bit per
        // pixel minimum (highly compressible white fills still consume MQ symbols);
        // reject when declared dimensions dwarf the available compressed payload.
        // Real JBIG2 encoders emit proportional payloads; this catches fuzzer bombs.
        let pixels = collective_w * hdph;
        let payload_bytes = r.remaining();
        if !mmr && pixels > payload_bytes.saturating_mul(8 * 1024) {
            return Err(err(format!(
                "pattern dictionary: {pixels} px declared, only {payload_bytes} bytes payload"
            )));
        }
        // The patterns are retained; the collective bitmap they are sliced
        // from is alive alongside them until this returns.
        let slices = Bitmap::retention_bytes(hdpw, hdph)
            .saturating_add(std::mem::size_of::<Rc<Bitmap>>() as u64)
            .saturating_mul(n_patterns as u64);
        let collective_bytes = Bitmap::retention_bytes(collective_w, hdph);
        self.pixels.reserve(
            slices.saturating_add(collective_bytes),
            "pattern dictionary",
        )?;

        // Decode the collective bitmap. The AT pixels are fixed (T.88 6.7.5):
        // A1 = (-HDPW, 0), A2 = (-3, -1), A3 = (2, -2), A4 = (-2, -2).
        let collective = if mmr {
            let params = crate::ccitt::CcittParams {
                k: -1,
                columns: collective_w.max(1),
                rows: hdph,
                black_is_1: true,
                byte_align: false,
                ..Default::default()
            };
            let packed = crate::ccitt::decode(r.rest(), &params, self.budget)?;
            unpack_rows(&packed, collective_w, hdph)?
        } else {
            // A1 = -HDPW, clamped to the i8 AT range: exact up to HDPW = 128
            // (wider patterns cannot express their nominal A1 offset).
            let at = [
                ((-(hdpw as i64)).max(i8::MIN as i64) as i8, 0i8),
                (-3, -1),
                (2, -2),
                (-2, -2),
            ];
            let payload = r.rest();
            let budget = mq_iteration_budget(payload.len());
            let mut mq = MqDecoder::new(payload, budget);
            let mut cx = vec![0u8; 1 << 16];
            decode_generic(
                &mut mq,
                &mut cx,
                collective_w,
                hdph,
                &GenericParams {
                    template,
                    tpgdon: false,
                    at,
                    ext_at: None,
                },
                budget,
            )?
        };

        // Slice into HDMAX+1 patterns (T.88 6.7.5 step 4).
        let mut patterns = Vec::with_capacity(n_patterns);
        for idx in 0..n_patterns {
            let x0 = idx * hdpw;
            let mut p = Bitmap::new(hdpw, hdph, 0)?;
            for yy in 0..hdph {
                for xx in 0..hdpw {
                    if collective.get((x0 + xx) as i64, yy as i64) != 0 {
                        p.set(xx, yy, 1);
                    }
                }
            }
            patterns.push(Rc::new(p));
        }
        self.pixels
            .retain_shared(&patterns, 0, "pattern dictionary")?;
        Ok(PatternDict { patterns })
    }

    /// Halftone region segment (T.88 6.6 / 7.4.5). Decodes the grayscale image
    /// (HBPP Gray-coded bitplanes) and tiles the referred pattern dictionary
    /// across the HGW×HGH grid.
    fn decode_halftone_region(
        &mut self,
        h: &SegmentHeader,
        data: &[u8],
    ) -> Result<(RegionInfo, Bitmap)> {
        let mut r = Reader::new(data);
        let info = parse_region_info(&mut r, &self.pixels)?;
        let flags = r.u8()?;
        let mmr = flags & 1 != 0;
        let template = (flags >> 1) & 3;
        let enable_skip = flags & 8 != 0;
        let comb_op = (flags >> 4) & 7;
        let def_pixel = (flags >> 7) & 1;
        let hgw = r.u32()? as usize;
        let hgh = r.u32()? as usize;
        let hgx = r.u32()? as i32;
        let hgy = r.u32()? as i32;
        let hrx = r.u16()?;
        let hry = r.u16()?;

        if hgw == 0 || hgh == 0 || hgw > MAX_DIMENSION || hgh > MAX_DIMENSION {
            return Err(err(format!("implausible halftone grid {hgw}x{hgh}")));
        }
        self.pixels.check(hgw, hgh, "halftone grid")?;
        let grid_cells = hgw * hgh;
        // Cell (m, n) origin (T.88 6.6.5.2). In i64: with HGW/HGH up to 2^20
        // and HRX/HRY up to 0xFFFF the products overflow i32.
        let cell_origin = |m: usize, n: usize| -> (i64, i64) {
            let (m, n) = (m as i64, n as i64);
            let (hrx, hry) = (hrx as i64, hry as i64);
            (
                (hgx as i64 + m * hry + n * hrx) >> 8,
                (hgy as i64 + m * hrx - n * hry) >> 8,
            )
        };

        // Find the referred pattern dictionary.
        let pd = h
            .referred
            .iter()
            .find_map(|n| self.pattern_dicts.get(n))
            .ok_or_else(|| err("halftone region refers to no pattern dictionary"))?
            .as_ref()
            .ok_or_else(|| err("referred pattern dictionary failed to decode"))?;
        if pd.patterns.is_empty() {
            return Err(err("empty pattern dictionary"));
        }
        let pat_w = pd.patterns[0].width;
        let pat_h = pd.patterns[0].height;
        // HBPP = ceil(log2(number of patterns)) (T.88 C.5).
        let hbpp = ceil_log2(pd.patterns.len()).max(1) as usize;
        if hbpp > 31 {
            return Err(err("implausible halftone bit depth"));
        }
        // Each cell holds a `u32` gray value and is decoded once per bitplane:
        // charge the grid as a bitmap that many times wider, so a halftone
        // (MMR planes have no payload-tied budget) costs no more than the
        // largest bitmap the decode may allocate.
        self.pixels.check(
            hgw.saturating_mul(hbpp.max(4)),
            hgh,
            "halftone grayscale image",
        )?;
        let payload = r.rest();
        let budget = mq_iteration_budget(payload.len());
        // Without a skip map every cell is MQ-coded; reject over-budget
        // arithmetic grids in O(1) before charging cumulative traversal work.
        if !enable_skip && !mmr && grid_cells.saturating_mul(hbpp) > budget {
            return Err(err("halftone grid exceeds the MQ iteration budget"));
        }
        // Charge only the skip-map grid scan before allocating `skip`, keeping
        // the output/bitplane/placement charge after the post-skip MQ check so
        // a rejected skip-enabled region pays only for the skip scan that ran.
        let grid_cells_u64 = grid_cells as u64;
        let skip_charge = if enable_skip {
            self.pixels.charge_region_work(grid_cells_u64)?;
            grid_cells_u64
        } else {
            0
        };
        // Optional skip bitmap (T.88 6.6.5.1): a cell is skipped when its
        // pattern would fall entirely outside the region.
        let (skip, coded_cells) = if enable_skip {
            let mut s = Bitmap::new(hgw, hgh, 0)?;
            let mut coded = 0usize;
            for m in 0..hgh {
                for n in 0..hgw {
                    let (x, y) = cell_origin(m, n);
                    if x + (pat_w as i64) <= 0
                        || x >= info.width as i64
                        || y + (pat_h as i64) <= 0
                        || y >= info.height as i64
                    {
                        s.set(n, m, 1);
                    } else {
                        coded += 1;
                    }
                }
            }
            (Some(s), coded)
        } else {
            (None, grid_cells)
        };

        // Arithmetic bitplanes cost one MQ decode per coded (unskipped) cell
        // per plane, all off one budget: reject before charging or allocating
        // the output bitmap and grayscale bitplanes.
        if enable_skip && !mmr && coded_cells.saturating_mul(hbpp) > budget {
            return Err(err("halftone grid exceeds the MQ iteration budget"));
        }

        // Charge the remaining output/bitplane/placement work before
        // allocating `bm` or `gray`.
        let decode_grid_work = if !mmr && coded_cells == 0 {
            skip_charge
        } else {
            let grid_passes = u64::from(enable_skip)
                .saturating_add(hbpp as u64)
                .saturating_add(1);
            grid_cells_u64.saturating_mul(grid_passes)
        };
        let region_area = (info.width as u64).saturating_mul(info.height as u64);
        let remaining_work = decode_grid_work
            .max(region_area)
            .saturating_sub(skip_charge);
        self.pixels.charge_region_work(remaining_work)?;

        let mut bm = Bitmap::new(info.width, info.height, def_pixel)?;
        self.pixels.cover(bm.pixel_count());
        if !mmr && coded_cells == 0 {
            return Ok((info, bm));
        }

        // Decode the grayscale image: HBPP bitplanes, MSB first, Gray-coded
        // (T.88 Annex C.5). Each plane is a generic region of size HGW×HGH.
        let mut gray = vec![0u32; grid_cells];
        // The grayscale generic regions use template AT pixels per T.88 C.2:
        // A1 = (template<=1 ? 3 : 2, -1), then (-3,-1), (2,-2), (-2,-2).
        let at = [
            (if template <= 1 { 3 } else { 2 }, -1),
            (-3, -1),
            (2, -2),
            (-2, -2),
        ];
        let mut mq = if mmr {
            None
        } else {
            Some(MqDecoder::new(payload, budget))
        };
        let mut cx = if mmr { Vec::new() } else { vec![0u8; 1 << 16] };
        // MMR planes are concatenated; the CCITT decoder consumes one full
        // image per call but does not report bytes consumed, so multi-plane
        // MMR halftones can only be tracked for the common single-plane case.
        let mmr_data = payload;
        for j in (0..hbpp).rev() {
            let plane = if let Some(mqd) = mq.as_mut() {
                decode_generic_with_skip(
                    mqd,
                    &mut cx,
                    hgw,
                    hgh,
                    &GenericParams {
                        template,
                        tpgdon: false,
                        at,
                        ext_at: None,
                    },
                    skip.as_ref(),
                    budget,
                )?
            } else {
                let params = crate::ccitt::CcittParams {
                    k: -1,
                    columns: hgw.max(1),
                    rows: hgh,
                    black_is_1: true,
                    byte_align: false,
                    ..Default::default()
                };
                let packed = crate::ccitt::decode(mmr_data, &params, self.budget)?;
                unpack_rows(&packed, hgw, hgh)?
            };
            // Gray-code combine: the j-th gray bit is plane XOR the (j+1)-th
            // bit, already in `gray` (zero above the top plane). The plane is
            // exactly HGW×HGH, so cell i is its i-th pixel.
            for m in 0..hgh {
                for n in 0..hgw {
                    let g = &mut gray[m * hgw + n];
                    let p = plane.get(n as i64, m as i64) as u32;
                    let bit = p ^ ((*g >> (j + 1)) & 1);
                    *g |= bit << j;
                }
            }
        }

        // Place patterns on the grid (T.88 6.6.5.2).
        let n_pat = pd.patterns.len();
        for m in 0..hgh {
            for n in 0..hgw {
                if let Some(s) = &skip {
                    if s.get(n as i64, m as i64) != 0 {
                        continue;
                    }
                }
                let gi = gray[m * hgw + n] as usize;
                let idx = gi.min(n_pat - 1);
                let pat = &pd.patterns[idx];
                let (x, y) = cell_origin(m, n);
                draw_clipped(&mut bm, pat, x, y, comb_op, &mut self.pixels)?;
            }
        }
        Ok((info, bm))
    }

    /// Final page bitmap → packed MSB-first rows, inverted to PDF polarity
    /// (JBIG2 1 = black becomes the PDF 1-bpc convention black = 0).
    #[allow(clippy::wrong_self_convention)]
    fn into_packed_output(&mut self) -> Result<Vec<u8>> {
        let Some(bm) = self.page.take() else {
            return Err(err("stream contains no page"));
        };
        let row_bytes = bm.width.div_ceil(8);
        let size = row_bytes
            .checked_mul(bm.height)
            .ok_or_else(|| err("page size computation overflow"))?;

        // M2 Fix: Reserve budget for the packed output
        self.budget.reserve(size as u64)?;

        let mut out = vec![0u8; size];
        let rem_bits = bm.width & 7;
        let last_byte_mask = if rem_bits == 0 {
            0xFFu8
        } else {
            0xFFu8 << (8 - rem_bits)
        };
        for y in 0..bm.height {
            let out_row = &mut out[y * row_bytes..(y + 1) * row_bytes];
            let full_words = row_bytes >> 3;
            let row_words = &bm.words[y * bm.stride..(y + 1) * bm.stride];
            for (wi, &word) in row_words.iter().take(full_words).enumerate() {
                let inv = (!word).to_be_bytes();
                out_row[wi * 8..(wi + 1) * 8].copy_from_slice(&inv);
            }
            for (b_idx, out_byte) in out_row.iter_mut().enumerate().skip(full_words * 8) {
                let byte = bm.get_row_byte(y, b_idx) as u8;
                *out_byte = !byte;
            }
            if row_bytes > 0 {
                out_row[row_bytes - 1] &= last_byte_mask;
            }
        }
        Ok(out)
    }
}

/// Unpack CCITT-style packed rows (MSB-first, 1 = black) into a bitmap.
/// Short input leaves the remaining rows white, matching the lenient CCITT
/// decoder, which stops at input exhaustion.
fn unpack_rows(packed: &[u8], width: usize, height: usize) -> Result<Bitmap> {
    let mut bm = Bitmap::new(width, height, 0)?;
    let row_bytes = width.div_ceil(8);
    let mask = tail_word_mask(width);
    for y in 0..height {
        let Some(row) = packed.get(y * row_bytes..(y + 1) * row_bytes) else {
            break;
        };
        let dst_row = &mut bm.words[y * bm.stride..(y + 1) * bm.stride];
        let full_words = row_bytes >> 3;
        for (wi, chunk) in row[..full_words * 8].as_chunks::<8>().0.iter().enumerate() {
            dst_row[wi] = u64::from_be_bytes(*chunk);
        }
        if row_bytes > full_words * 8 {
            let mut buf = [0u8; 8];
            let tail = &row[full_words * 8..];
            buf[..tail.len()].copy_from_slice(tail);
            dst_row[full_words] = u64::from_be_bytes(buf);
        }
        if bm.stride > 0 {
            dst_row[bm.stride - 1] &= mask;
        }
    }
    Ok(bm)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper for tests: decode with unlimited budget
    fn decode_test(data: &[u8], params: &Jbig2Params) -> Result<Vec<u8>> {
        let mut budget = crate::filters::DecodeBudget::new(u64::MAX);
        decode(data, params, u64::MAX, &mut budget)
    }

    // -----------------------------------------------------------------------
    // Test-only MQ *encoder* (T.88 E.3.2–E.3.8, software conventions). Used to
    // hand-build JBIG2 fixtures; validated against the spec's Annex H.2
    // conformance vector below, so the decoder is checked against an external
    // reference rather than only its own mirror image.
    // -----------------------------------------------------------------------

    struct MqEncoder {
        a: u32,
        c: u32,
        ct: i32,
        /// Byte at the (conceptual) BP pointer; the first one is fictitious
        /// (INITENC starts BP one before the output) and is never emitted.
        b: u32,
        first: bool,
        out: Vec<u8>,
    }

    impl MqEncoder {
        fn new() -> Self {
            // INITENC: A = 0x8000, C = 0, CT = 12 (the fictitious B is not 0xFF).
            MqEncoder {
                a: 0x8000,
                c: 0,
                ct: 12,
                b: 0,
                first: true,
                out: Vec::new(),
            }
        }

        /// Advance BP: flush the current B (skipping the fictitious first one).
        fn push_b(&mut self) {
            if !self.first {
                self.out.push(self.b as u8);
            }
            self.first = false;
        }

        /// BYTEOUT (T.88 E.3.7) with carry propagation and 0xFF stuffing.
        fn byte_out(&mut self) {
            if self.b == 0xFF {
                self.push_b();
                self.b = self.c >> 20;
                self.c &= 0xF_FFFF;
                self.ct = 7;
            } else if self.c < 0x800_0000 {
                self.push_b();
                self.b = self.c >> 19;
                self.c &= 0x7_FFFF;
                self.ct = 8;
            } else {
                self.b += 1; // carry into the previous byte
                if self.b == 0xFF {
                    self.c &= 0x7FF_FFFF;
                    self.push_b();
                    self.b = self.c >> 20;
                    self.c &= 0xF_FFFF;
                    self.ct = 7;
                } else {
                    self.push_b();
                    self.b = self.c >> 19;
                    self.c &= 0x7_FFFF;
                    self.ct = 8;
                }
            }
        }

        /// ENCODE: one bit `d` under the adaptive context `cx[idx]`.
        fn encode(&mut self, cx: &mut [u8], idx: usize, d: u8) {
            let state = cx[idx];
            let i = (state >> 1) as usize;
            let mps = state & 1;
            let (qe16, nmps, nlps, switch) = QE_TABLE[i];
            let qe = qe16 as u32;
            if d == mps {
                // CODEMPS
                self.a -= qe;
                if self.a & 0x8000 == 0 {
                    if self.a < qe {
                        self.a = qe;
                    } else {
                        self.c += qe;
                    }
                    cx[idx] = (nmps << 1) | mps;
                    self.renorm();
                } else {
                    self.c += qe;
                }
            } else {
                // CODELPS
                self.a -= qe;
                if self.a < qe {
                    self.c += qe;
                } else {
                    self.a = qe;
                }
                let mps = if switch == 1 { 1 - mps } else { mps };
                cx[idx] = (nlps << 1) | mps;
                self.renorm();
            }
        }

        /// RENORME.
        fn renorm(&mut self) {
            loop {
                self.a <<= 1;
                self.c <<= 1;
                self.ct -= 1;
                if self.ct == 0 {
                    self.byte_out();
                }
                if self.a & 0x8000 != 0 {
                    break;
                }
            }
        }

        /// FLUSH (SETBITS + two byteouts), returning the code stream.
        fn finish(mut self) -> Vec<u8> {
            // SETBITS: set as many trailing C bits to 1 as possible without
            // leaving the [C, C + A) interval.
            let tempc = self.c + self.a;
            self.c |= 0xFFFF;
            if self.c >= tempc {
                self.c -= 0x8000;
            }
            self.c <<= self.ct;
            self.byte_out();
            self.c <<= self.ct;
            self.byte_out();
            self.push_b();
            // The spec terminates the code stream with the 0xFF 0xAC marker.
            self.out.push(0xFF);
            self.out.push(0xAC);
            self.out
        }
    }

    /// Encoder mirror of [`read_int_bits`].
    fn encode_int_bits(enc: &mut MqEncoder, cx: &mut [u8], prev: &mut usize, v: u32, n: u32) {
        for k in (0..n).rev() {
            let bit = ((v >> k) & 1) as u8;
            enc.encode(cx, *prev, bit);
            *prev = if *prev < 256 {
                (*prev << 1) | bit as usize
            } else {
                (((*prev << 1) | bit as usize) & 511) | 256
            };
        }
    }

    /// Encoder mirror of [`decode_int`] (`None` encodes OOB).
    fn encode_int(enc: &mut MqEncoder, cx: &mut [u8], value: Option<i64>) {
        let mut prev = 1usize;
        let (sign, mag) = match value {
            None => (1u32, 0i64), // OOB = "negative zero"
            Some(v) if v < 0 => (1, -v),
            Some(v) => (0, v),
        };
        encode_int_bits(enc, cx, &mut prev, sign, 1);
        if mag < 4 {
            encode_int_bits(enc, cx, &mut prev, 0b0, 1);
            encode_int_bits(enc, cx, &mut prev, mag as u32, 2);
        } else if mag < 20 {
            encode_int_bits(enc, cx, &mut prev, 0b10, 2);
            encode_int_bits(enc, cx, &mut prev, (mag - 4) as u32, 4);
        } else if mag < 84 {
            encode_int_bits(enc, cx, &mut prev, 0b110, 3);
            encode_int_bits(enc, cx, &mut prev, (mag - 20) as u32, 6);
        } else if mag < 340 {
            encode_int_bits(enc, cx, &mut prev, 0b1110, 4);
            encode_int_bits(enc, cx, &mut prev, (mag - 84) as u32, 8);
        } else if mag < 4436 {
            encode_int_bits(enc, cx, &mut prev, 0b11110, 5);
            encode_int_bits(enc, cx, &mut prev, (mag - 340) as u32, 12);
        } else {
            encode_int_bits(enc, cx, &mut prev, 0b11111, 5);
            encode_int_bits(enc, cx, &mut prev, (mag - 4436) as u32, 32);
        }
    }

    /// Encoder mirror of [`decode_iaid`].
    fn encode_iaid(enc: &mut MqEncoder, cx: &mut [u8], code_len: u32, id: usize) {
        let mut prev = 1usize;
        for k in (0..code_len).rev() {
            let bit = ((id >> k) & 1) as u8;
            enc.encode(cx, prev, bit);
            prev = (prev << 1) | bit as usize;
        }
    }

    /// Encoder mirror of [`decode_generic`]. Valid AT pixels reference only
    /// already-coded pixels, so encoding straight off the full bitmap matches
    /// the decoder's progressive reconstruction.
    fn encode_generic(enc: &mut MqEncoder, cx: &mut [u8], bm: &Bitmap, p: &GenericParams) {
        encode_generic_with_skip(enc, cx, bm, p, None);
    }

    /// Encoder mirror of [`decode_generic_with_skip`].
    fn encode_generic_with_skip(
        enc: &mut MqEncoder,
        cx: &mut [u8],
        bm: &Bitmap,
        p: &GenericParams,
        skip: Option<&Bitmap>,
    ) {
        let ctx_at = context_fn(p.template);
        let tpgd_cx = tpgd_context(p.template);
        let row_eq_prev = |y: usize| {
            let s = bm.stride;
            let row = &bm.words[y * s..(y + 1) * s];
            if y == 0 {
                row.iter().all(|&w| w == 0)
            } else {
                row == &bm.words[(y - 1) * s..y * s]
            }
        };
        let mut ltp = false;
        for y in 0..bm.height {
            if p.tpgdon {
                let typical = row_eq_prev(y);
                enc.encode(cx, tpgd_cx, (typical != ltp) as u8); // SLTP
                ltp = typical;
                if ltp {
                    continue;
                }
            }
            for x in 0..bm.width {
                if skip.is_some_and(|s| s.get(x as i64, y as i64) != 0) {
                    continue;
                }
                let ctx = if let Some(ext_at) = &p.ext_at {
                    context0_ext(bm, x as i64, y as i64, ext_at)
                } else {
                    ctx_at(bm, x as i64, y as i64, &p.at)
                };
                enc.encode(cx, ctx, bm.get(x as i64, y as i64));
            }
        }
    }

    /// Encoder mirror of [`decode_refinement`]: encodes `bm` as a refinement of
    /// `refr` using the scalar 3x3 TPGRON definition (T.88 6.3.5.6).
    fn encode_refinement(
        enc: &mut MqEncoder,
        cx: &mut [u8],
        bm: &Bitmap,
        refr: &Bitmap,
        p: &RefinementParams,
    ) {
        let sltp_cx = if p.template == 0 { 0x0020 } else { 0x0008 };
        let mut ltp = false;
        for y in 0..bm.height as i64 {
            if p.tpgron {
                let mut can_tpgr = true;
                for x in 0..bm.width as i64 {
                    let rx = x - p.dx as i64;
                    let ry = y - p.dy as i64;
                    let mut sum = 0i32;
                    for ddy in -1..=1 {
                        for ddx in -1..=1 {
                            sum += refr.get(rx + ddx, ry + ddy) as i32;
                        }
                    }
                    if (sum == 0 && bm.get(x, y) != 0) || (sum == 9 && bm.get(x, y) != 1) {
                        can_tpgr = false;
                        break;
                    }
                }
                let sltp = u8::from(can_tpgr != ltp);
                enc.encode(cx, sltp_cx, sltp);
                ltp = can_tpgr;
            }
            for x in 0..bm.width as i64 {
                let rx = x - p.dx as i64;
                let ry = y - p.dy as i64;
                if ltp {
                    let mut sum = 0i32;
                    for ddy in -1..=1 {
                        for ddx in -1..=1 {
                            sum += refr.get(rx + ddx, ry + ddy) as i32;
                        }
                    }
                    if sum == 0 || sum == 9 {
                        continue;
                    }
                }
                let ctx = refine_context(p.template, bm, refr, x, y, rx, ry, &p.at);
                enc.encode(cx, ctx, bm.get(x, y));
            }
        }
    }

    // -----------------------------------------------------------------------
    // Test-only Huffman bit writer and table encoder.
    // -----------------------------------------------------------------------

    /// MSB-first bit writer, the encode mirror of [`BitReader`].
    struct BitWriter {
        out: Vec<u8>,
        cur: u8,
        nbits: u32,
    }

    impl BitWriter {
        fn new() -> Self {
            Self {
                out: Vec::new(),
                cur: 0,
                nbits: 0,
            }
        }
        fn write_bit(&mut self, bit: u32) {
            self.cur = (self.cur << 1) | (bit & 1) as u8;
            self.nbits += 1;
            if self.nbits == 8 {
                self.out.push(self.cur);
                self.cur = 0;
                self.nbits = 0;
            }
        }
        fn write_bits(&mut self, v: u32, n: u32) {
            for k in (0..n).rev() {
                self.write_bit((v >> k) & 1);
            }
        }
        fn byte_align(&mut self) {
            if self.nbits > 0 {
                self.cur <<= 8 - self.nbits;
                self.out.push(self.cur);
                self.cur = 0;
                self.nbits = 0;
            }
        }
        fn finish(mut self) -> Vec<u8> {
            self.byte_align();
            self.out
        }
    }

    /// Independent T.88 B.3 prefix-code assignment, one code per line (0 for
    /// unused lines): the encoder side, kept apart from the decoder's
    /// per-length index so round trips check one against the other.
    fn assign_codes(lines: &[HuffLine]) -> Vec<u64> {
        let max_len = lines.iter().map(|l| l.prefix_len).max().unwrap_or(0) as usize;
        let mut len_count = vec![0u64; max_len + 1];
        for l in lines {
            len_count[l.prefix_len as usize] += 1;
        }
        len_count[0] = 0;
        let mut next = vec![0u64; max_len + 1];
        let mut curcode = 0u64;
        for len in 1..=max_len {
            next[len] = curcode;
            curcode = (curcode + len_count[len]) << 1;
        }
        lines
            .iter()
            .map(|l| {
                let len = l.prefix_len as usize;
                if len == 0 {
                    return 0;
                }
                next[len] += 1;
                next[len] - 1
            })
            .collect()
    }

    /// Encode `value` (or OOB) with a Huffman table by finding the matching
    /// line and emitting its prefix code plus the range magnitude.
    fn huff_encode(bw: &mut BitWriter, tab: &HuffTable, value: Option<i64>) {
        let codes = assign_codes(&tab.lines);
        for (i, l) in tab.lines.iter().enumerate() {
            let matches = match value {
                None => l.is_oob,
                Some(v) => {
                    if l.is_oob {
                        false
                    } else if l.range_len == 32 {
                        if l.is_lower {
                            v <= l.range_low as i64
                        } else {
                            v >= l.range_low as i64
                        }
                    } else {
                        let span = 1i64 << l.range_len;
                        if l.is_lower {
                            v <= l.range_low as i64 && v > l.range_low as i64 - span
                        } else {
                            v >= l.range_low as i64 && v < l.range_low as i64 + span
                        }
                    }
                }
            };
            if matches && l.prefix_len > 0 {
                bw.write_bits(codes[i] as u32, l.prefix_len as u32);
                if l.is_oob {
                    return;
                }
                let mag = if l.is_lower {
                    l.range_low as i64 - value.unwrap()
                } else {
                    value.unwrap() - l.range_low as i64
                };
                let bits = if l.range_len == 32 {
                    32
                } else {
                    l.range_len as u32
                };
                bw.write_bits(mag as u32, bits);
                return;
            }
        }
        panic!("no Huffman line matches {value:?}");
    }

    // -----------------------------------------------------------------------
    // Fixture-building helpers.
    // -----------------------------------------------------------------------

    /// Nominal AT pixel positions per GB template.
    fn nominal_at(template: u8) -> [(i8, i8); 4] {
        match template {
            0 => [(3, -1), (-3, -1), (2, -2), (-2, -2)],
            1 | 2 => [
                (if template == 1 { 3 } else { 2 }, -1),
                (0, 0),
                (0, 0),
                (0, 0),
            ],
            _ => [(2, -1), (0, 0), (0, 0), (0, 0)],
        }
    }

    /// Bitmap from ASCII art: '#' = black (JBIG2 native 1).
    fn bitmap_from(rows: &[&str]) -> Bitmap {
        let mut bm = Bitmap::new(rows[0].len(), rows.len(), 0).unwrap();
        for (y, row) in rows.iter().enumerate() {
            for (x, c) in row.chars().enumerate() {
                if c == '#' {
                    bm.set(x, y, 1);
                }
            }
        }
        bm
    }

    /// Expected packed PDF-polarity rows: '#' (black) = 0, anything else = 1.
    fn packed_from(rows: &[&str]) -> Vec<u8> {
        let row_bytes = rows[0].len().div_ceil(8);
        let mut out = vec![0u8; row_bytes * rows.len()];
        for (y, row) in rows.iter().enumerate() {
            for (x, c) in row.chars().enumerate() {
                if c != '#' {
                    out[y * row_bytes + x / 8] |= 0x80 >> (x % 8);
                }
            }
        }
        out
    }

    /// Wrap a payload in a segment header (short forms only: number ≤ 256,
    /// ≤ 4 referred segments, 1-byte page association).
    fn segment(number: u32, seg_type: u8, referred: &[u32], page: u8, payload: &[u8]) -> Vec<u8> {
        assert!(number <= 256 && referred.len() <= 4);
        let mut out = Vec::new();
        out.extend_from_slice(&number.to_be_bytes());
        out.push(seg_type);
        out.push((referred.len() as u8) << 5);
        for &r in referred {
            out.push(r as u8);
        }
        out.push(page);
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn page_info_payload(width: u32, height: u32, flags: u8) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&width.to_be_bytes());
        p.extend_from_slice(&height.to_be_bytes());
        p.extend_from_slice(&[0; 8]); // X/Y resolution: unspecified
        p.push(flags);
        p.extend_from_slice(&[0, 0]); // striping information
        p
    }

    fn region_info(w: u32, h: u32, x: u32, y: u32, op: u8) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&w.to_be_bytes());
        p.extend_from_slice(&h.to_be_bytes());
        p.extend_from_slice(&x.to_be_bytes());
        p.extend_from_slice(&y.to_be_bytes());
        p.push(op);
        p
    }

    /// Arithmetic generic region segment payload.
    fn generic_region_payload(bm: &Bitmap, template: u8, tpgdon: bool) -> Vec<u8> {
        let at = nominal_at(template);
        let mut p = region_info(bm.width as u32, bm.height as u32, 0, 0, 0);
        p.push(((tpgdon as u8) << 3) | (template << 1)); // MMR = 0
        let n_at = if template == 0 { 4 } else { 1 };
        for &(ax, ay) in at.iter().take(n_at) {
            p.push(ax as u8);
            p.push(ay as u8);
        }
        let mut enc = MqEncoder::new();
        let mut cx = vec![0u8; 1 << 16];
        encode_generic(
            &mut enc,
            &mut cx,
            bm,
            &GenericParams {
                template,
                tpgdon,
                at,
                ext_at: None,
            },
        );
        p.extend_from_slice(&enc.finish());
        p
    }

    /// Symbol dictionary payload: all `symbols` (equal heights, one height
    /// class) coded with GB template 0 and exported.
    fn symbol_dict_payload(symbols: &[&Bitmap]) -> Vec<u8> {
        let at = nominal_at(0);
        let gp = GenericParams {
            template: 0,
            tpgdon: false,
            at,
            ext_at: None,
        };
        let mut p = Vec::new();
        p.extend_from_slice(&0u16.to_be_bytes()); // flags: arithmetic, template 0
        for &(ax, ay) in at.iter() {
            p.push(ax as u8);
            p.push(ay as u8);
        }
        p.extend_from_slice(&(symbols.len() as u32).to_be_bytes()); // SDNUMEXSYMS
        p.extend_from_slice(&(symbols.len() as u32).to_be_bytes()); // SDNUMNEWSYMS

        let mut enc = MqEncoder::new();
        let mut cx_gb = vec![0u8; 1 << 16];
        let mut iadh = vec![0u8; INT_CTX_SIZE];
        let mut iadw = vec![0u8; INT_CTX_SIZE];
        let mut iaex = vec![0u8; INT_CTX_SIZE];

        let height = symbols[0].height as i64;
        encode_int(&mut enc, &mut iadh, Some(height)); // HCDH from 0
        let mut width = 0i64;
        for sym in symbols {
            assert_eq!(sym.height as i64, height, "one height class only");
            encode_int(&mut enc, &mut iadw, Some(sym.width as i64 - width));
            width = sym.width as i64;
            encode_generic(&mut enc, &mut cx_gb, sym, &gp);
        }
        encode_int(&mut enc, &mut iadw, None); // OOB closes the height class
        encode_int(&mut enc, &mut iaex, Some(0)); // run of 0 not exported …
        encode_int(&mut enc, &mut iaex, Some(symbols.len() as i64)); // … then all
        p.extend_from_slice(&enc.finish());
        p
    }

    /// Text region payload placing `placements` = (symbol id, ds-delta before
    /// the instance, dt) on one strip (SBSTRIPS = 1, TOPLEFT, OR).
    fn text_region_payload(
        w: u32,
        h: u32,
        num_syms: usize,
        placements: &[(usize, i64)],
    ) -> Vec<u8> {
        let mut p = region_info(w, h, 0, 0, 0);
        p.extend_from_slice(&(1u16 << 4).to_be_bytes()); // flags: REFCORNER = TOPLEFT
        p.extend_from_slice(&(placements.len() as u32).to_be_bytes());

        let code_len = ceil_log2(num_syms);
        let mut enc = MqEncoder::new();
        let mut iadt = vec![0u8; INT_CTX_SIZE];
        let mut iafs = vec![0u8; INT_CTX_SIZE];
        let mut iads = vec![0u8; INT_CTX_SIZE];
        let mut iaid = vec![0u8; 1usize << (code_len + 1)];

        encode_int(&mut enc, &mut iadt, Some(0)); // initial STRIPT
        encode_int(&mut enc, &mut iadt, Some(0)); // strip DT
        for (i, &(id, ds)) in placements.iter().enumerate() {
            if i == 0 {
                encode_int(&mut enc, &mut iafs, Some(ds)); // first S
            } else {
                encode_int(&mut enc, &mut iads, Some(ds)); // IDS
            }
            encode_iaid(&mut enc, &mut iaid, code_len, id);
        }
        encode_int(&mut enc, &mut iads, None); // OOB ends the strip
        p.extend_from_slice(&enc.finish());
        p
    }

    // -----------------------------------------------------------------------
    // MQ coder conformance and round trips.
    // -----------------------------------------------------------------------

    /// T.88 Annex H.2 arithmetic coder test sequence: 256 bits in …
    const H2_INPUT: [u8; 32] = [
        0x00, 0x02, 0x00, 0x51, 0x00, 0x00, 0x00, 0xC0, 0x03, 0x52, 0x87, 0x2A, 0xAA, 0xAA, 0xAA,
        0xAA, 0x82, 0xC0, 0x20, 0x00, 0xFC, 0xD7, 0x9E, 0xF6, 0xBF, 0x7F, 0xED, 0x90, 0x4F, 0x46,
        0xA3, 0xBF,
    ];
    /// … and the expected code stream out (single context, initial state 0/0).
    const H2_ENCODED: [u8; 30] = [
        0x84, 0xC7, 0x3B, 0xFC, 0xE1, 0xA1, 0x43, 0x04, 0x02, 0x20, 0x00, 0x00, 0x41, 0x0D, 0xBB,
        0x86, 0xF4, 0x31, 0x7F, 0xFF, 0x88, 0xFF, 0x37, 0x47, 0x1A, 0xDB, 0x6A, 0xDF, 0xFF, 0xAC,
    ];

    #[test]
    fn mq_decoder_t88_h2_vector() {
        let mut dec = MqDecoder::new(&H2_ENCODED, 1_000_000);
        let mut cx = vec![0u8; 1];
        let mut out = vec![0u8; 32];
        for i in 0..256 {
            let bit = dec.decode(&mut cx, 0).unwrap();
            out[i / 8] |= bit << (7 - i % 8);
        }
        assert_eq!(out, H2_INPUT);
    }

    #[test]
    fn mq_encoder_t88_h2_vector() {
        let mut enc = MqEncoder::new();
        let mut cx = vec![0u8; 1];
        for i in 0..256 {
            enc.encode(&mut cx, 0, (H2_INPUT[i / 8] >> (7 - i % 8)) & 1);
        }
        assert_eq!(
            format!("{:02X?}", enc.finish()),
            format!("{:02X?}", H2_ENCODED)
        );
    }

    #[test]
    fn mq_round_trip_random_bits() {
        // Deterministic pseudo-random bits across several contexts.
        let mut state = 0x2545_F491u64;
        let bits: Vec<u8> = (0..4096)
            .map(|_| {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                ((state >> 41) & 1) as u8
            })
            .collect();
        let mut enc = MqEncoder::new();
        let mut cx = vec![0u8; 5];
        for (i, &b) in bits.iter().enumerate() {
            enc.encode(&mut cx, i % 5, b);
        }
        let data = enc.finish();
        let mut dec = MqDecoder::new(&data, 1_000_000);
        let mut cx = vec![0u8; 5];
        for (i, &b) in bits.iter().enumerate() {
            assert_eq!(dec.decode(&mut cx, i % 5).unwrap(), b, "bit {i}");
        }
    }

    #[test]
    fn integer_decoding_round_trip_all_buckets() {
        let values: Vec<Option<i64>> = vec![
            Some(0),
            Some(1),
            Some(3),
            Some(4),
            Some(19),
            Some(20),
            Some(83),
            Some(84),
            Some(339),
            Some(340),
            Some(4435),
            Some(4436),
            Some(100_000),
            Some(1 << 30),
            Some(-1),
            Some(-4),
            Some(-20),
            Some(-84),
            Some(-340),
            Some(-4436),
            Some(-99_999),
            None,
            Some(7),
            None,
            Some(-2),
        ];
        let mut enc = MqEncoder::new();
        let mut cx = vec![0u8; INT_CTX_SIZE];
        for v in &values {
            encode_int(&mut enc, &mut cx, *v);
        }
        let data = enc.finish();
        let mut dec = MqDecoder::new(&data, 1_000_000);
        let mut cx = vec![0u8; INT_CTX_SIZE];
        for v in &values {
            assert_eq!(decode_int(&mut dec, &mut cx).unwrap(), *v);
        }
    }

    #[test]
    fn iaid_round_trip() {
        let ids = [0usize, 1, 2, 5, 7, 6, 3, 4];
        let code_len = 3;
        let mut enc = MqEncoder::new();
        let mut cx = vec![0u8; 1 << (code_len + 1)];
        for &id in &ids {
            encode_iaid(&mut enc, &mut cx, code_len as u32, id);
        }
        let data = enc.finish();
        let mut dec = MqDecoder::new(&data, 1_000_000);
        let mut cx = vec![0u8; 1 << (code_len + 1)];
        for &id in &ids {
            assert_eq!(decode_iaid(&mut dec, &mut cx, code_len as u32).unwrap(), id);
        }
    }

    // -----------------------------------------------------------------------
    // Generic region decoding.
    // -----------------------------------------------------------------------

    fn test_pattern() -> Bitmap {
        bitmap_from(&[
            "................",
            ".####....####...",
            ".#...#..#....#..",
            ".####...#....#..",
            ".#...#..#....#..",
            ".####....####...",
            "................",
            "#.#.#.#.#.#.#.#.",
        ])
    }

    #[test]
    fn generic_region_round_trip_all_templates() {
        let bm = test_pattern();
        for template in 0..4u8 {
            let p = GenericParams {
                template,
                tpgdon: false,
                at: nominal_at(template),
                ext_at: None,
            };
            let mut enc = MqEncoder::new();
            let mut cx = vec![0u8; 1 << 16];
            encode_generic(&mut enc, &mut cx, &bm, &p);
            let data = enc.finish();
            let mut dec = MqDecoder::new(&data, 1_000_000);
            let mut cx = vec![0u8; 1 << 16];
            let out =
                decode_generic(&mut dec, &mut cx, bm.width, bm.height, &p, usize::MAX).unwrap();
            assert_eq!(out, bm, "template {template}");
        }
    }

    #[test]
    fn generic_region_round_trip_tpgdon() {
        // Repeated rows exercise the typical-prediction (LTP) path.
        let bm = bitmap_from(&[
            "........", "..####..", "..####..", "..####..", "........", "........",
        ]);
        for template in 0..4u8 {
            let p = GenericParams {
                template,
                tpgdon: true,
                at: nominal_at(template),
                ext_at: None,
            };
            let mut enc = MqEncoder::new();
            let mut cx = vec![0u8; 1 << 16];
            encode_generic(&mut enc, &mut cx, &bm, &p);
            let data = enc.finish();
            let mut dec = MqDecoder::new(&data, 1_000_000);
            let mut cx = vec![0u8; 1 << 16];
            let out =
                decode_generic(&mut dec, &mut cx, bm.width, bm.height, &p, usize::MAX).unwrap();
            assert_eq!(out, bm, "template {template}");
        }
    }

    #[test]
    fn generic_region_round_trip_custom_at() {
        // Non-nominal (but valid: above/left) AT pixels.
        let bm = test_pattern();
        let p = GenericParams {
            template: 0,
            tpgdon: false,
            at: [(-1, -1), (1, -2), (-4, 0), (1, -1)],
            ext_at: None,
        };
        let mut enc = MqEncoder::new();
        let mut cx = vec![0u8; 1 << 16];
        encode_generic(&mut enc, &mut cx, &bm, &p);
        let data = enc.finish();
        let mut dec = MqDecoder::new(&data, 1_000_000);
        let mut cx = vec![0u8; 1 << 16];
        let out = decode_generic(&mut dec, &mut cx, bm.width, bm.height, &p, 1_000_000).unwrap();
        assert_eq!(out, bm);
    }

    // -----------------------------------------------------------------------
    // Segment header parsing.
    // -----------------------------------------------------------------------

    #[test]
    fn segment_header_short_form() {
        // Number 2, type 6, referred [1], 1-byte page association, length 7.
        let bytes = [0, 0, 0, 2, 0x06, 0x20, 0x01, 0x01, 0, 0, 0, 7];
        let h = parse_segment_header(&mut Reader::new(&bytes)).unwrap();
        assert_eq!(h.number, 2);
        assert_eq!(h.seg_type, 6);
        assert_eq!(h.referred, vec![1]);
        assert_eq!(h.page, 1);
        assert_eq!(h.data_length, 7);
    }

    #[test]
    fn segment_header_long_form_wide_numbers() {
        // Segment number 70000 (> 65536 → 4-byte referred numbers), 5 referred
        // segments (> 4 → long count form + 1 retain byte), 4-byte page assoc.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&70000u32.to_be_bytes());
        bytes.push(0x40); // type 0, 4-byte page association
        bytes.extend_from_slice(&0xE000_0005u32.to_be_bytes()); // long form, count 5
        bytes.push(0x00); // retain flags: ceil(6/8) = 1 byte
        for r in [1u32, 2, 3, 65537, 69999] {
            bytes.extend_from_slice(&r.to_be_bytes());
        }
        bytes.extend_from_slice(&9u32.to_be_bytes()); // page
        bytes.extend_from_slice(&42u32.to_be_bytes()); // data length
        let h = parse_segment_header(&mut Reader::new(&bytes)).unwrap();
        assert_eq!(h.number, 70000);
        assert_eq!(h.referred, vec![1, 2, 3, 65537, 69999]);
        assert_eq!(h.page, 9);
        assert_eq!(h.data_length, 42);
    }

    #[test]
    fn segment_header_rejects_bad_count_code() {
        // Count code 5 in the top 3 bits is reserved.
        let bytes = [0, 0, 0, 1, 0x30, 0xA0, 0x01, 0, 0, 0, 0];
        assert!(parse_segment_header(&mut Reader::new(&bytes)).is_err());
    }

    #[test]
    fn segment_header_truncated_is_error() {
        let bytes = [0, 0, 0, 1, 0x30];
        assert!(parse_segment_header(&mut Reader::new(&bytes)).is_err());
        // And via the full decode path (header shorter than the 11-byte
        // minimum is treated as trailing padding → "no page" error).
        let params = Jbig2Params { globals: None };
        assert!(decode_test(&bytes, &params).is_err());
    }

    #[test]
    fn referred_list_longer_than_data_is_error() {
        // Long form claiming 2^20 referred segments with only a few bytes left.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&1u32.to_be_bytes());
        bytes.push(0x00);
        bytes.extend_from_slice(&(0xE000_0000u32 | (1 << 20)).to_be_bytes());
        bytes.extend_from_slice(&[0u8; 64]);
        assert!(parse_segment_header(&mut Reader::new(&bytes)).is_err());
    }

    // -----------------------------------------------------------------------
    // End-to-end embedded streams.
    // -----------------------------------------------------------------------

    #[test]
    fn end_to_end_generic_region() {
        let art = [
            "................",
            ".####....####...",
            ".#...#..#....#..",
            ".####...#....#..",
            ".#...#..#....#..",
            ".####....####...",
            "................",
            "#.#.#.#.#.#.#.#.",
        ];
        let bm = bitmap_from(&art);
        for (template, tpgdon) in [(0u8, false), (0, true), (2, false), (3, true)] {
            let mut stream = segment(0, 48, &[], 1, &page_info_payload(16, 8, 0));
            stream.extend_from_slice(&segment(
                1,
                38, // immediate generic region
                &[],
                1,
                &generic_region_payload(&bm, template, tpgdon),
            ));
            let out = decode_test(&stream, &Jbig2Params { globals: None }).unwrap();
            assert_eq!(
                out,
                packed_from(&art),
                "template {template} tpgdon {tpgdon}"
            );
        }
    }

    /// A sparse page codes to far fewer payload bytes than it has pixels; the
    /// region budget must follow the declared area, not the payload size.
    #[test]
    fn sparse_generic_region_is_not_cut_off_by_payload_budget() {
        let (w, h) = (1700usize, 1100usize);
        let mut bm = Bitmap::new(w, h, 0).unwrap();
        for y in 500..540 {
            for x in 800..830 {
                bm.set(x, y, 1);
            }
        }
        let payload = generic_region_payload(&bm, 0, false);
        assert!(
            mq_iteration_budget(payload.len()) < w * h,
            "fixture must be sparse"
        );
        let mut stream = segment(0, 48, &[], 1, &page_info_payload(w as u32, h as u32, 0));
        stream.extend_from_slice(&segment(1, 38, &[], 1, &payload));
        let out = decode_test(&stream, &Jbig2Params { globals: None }).unwrap();
        let stride = w.div_ceil(8);
        // Decoded output follows the DeviceGray convention: a set bit is white.
        let ink = |x: usize, y: usize| out[y * stride + x / 8] & (0x80 >> (x % 8)) == 0;
        assert!(ink(815, 520) && !ink(10, 10) && !ink(815, 600));
    }

    #[test]
    fn region_work_budget_is_shared_across_globals_and_page_segments() {
        let bm = Bitmap::new(8, 8, 0).unwrap();
        let region = generic_region_payload(&bm, 0, false);
        let mut globals = segment(0, 48, &[], 1, &page_info_payload(1, 1, 0));
        globals.extend_from_slice(&segment(1, 38, &[], 1, &region));
        let mut page = segment(2, 48, &[], 1, &page_info_payload(1, 1, 0));
        page.extend_from_slice(&segment(3, 38, &[], 1, &region));
        let mut budget = DecodeBudget::new(u64::MAX);
        assert!(decode(&globals, &Jbig2Params { globals: None }, 64, &mut budget).is_ok());
        let mut budget = DecodeBudget::new(u64::MAX);
        assert!(decode(&page, &Jbig2Params { globals: None }, 64, &mut budget).is_ok());
        let mut budget = DecodeBudget::new(u64::MAX);
        let result = decode(
            &page,
            &Jbig2Params {
                globals: Some(globals),
            },
            64,
            &mut budget,
        );
        assert!(
            result.is_err(),
            "each region must not receive a fresh area allowance"
        );
        page.extend_from_slice(&segment(4, 38, &[], 1, &region));
        let mut budget = DecodeBudget::new(u64::MAX);
        assert!(decode(&page, &Jbig2Params { globals: None }, 64, &mut budget).is_err());
    }

    #[test]
    fn failed_refinement_keeps_its_region_work_charge() {
        let mut budget = DecodeBudget::new(u64::MAX);
        let mut dec = Decoder::new(&mut budget, 64);
        // Valid dimensions and flags, but no page to use as the reference.
        let mut data = Vec::new();
        for value in [8u32, 8, 0, 0] {
            data.extend_from_slice(&value.to_be_bytes());
        }
        data.extend_from_slice(&[0, 1]); // OR, refinement template 1
        let bytes = segment(1, 42, &[], 1, &data);
        let mut reader = Reader::new(&bytes);
        let header = parse_segment_header(&mut reader).unwrap();
        for _ in 0..8 {
            assert!(dec
                .decode_refinement_region_segment(&header, &data)
                .is_err());
        }
        let bm = Bitmap::new(8, 8, 0).unwrap();
        assert!(dec
            .decode_generic_region_segment(&generic_region_payload(&bm, 0, false), false)
            .is_err());
    }

    #[test]
    fn end_to_end_mmr_generic_region() {
        // Two identical rows "WWWBBWWW" hand-coded in T.6: H(001) W3(1000)
        // B2(11) V0(1) for row 0, then V0 V0 V0 for row 1 → 0x31 0xF8.
        let mut payload = region_info(8, 2, 0, 0, 0);
        payload.push(0x01); // generic flags: MMR
        payload.extend_from_slice(&[0x31, 0xF8]);
        let mut stream = segment(0, 48, &[], 1, &page_info_payload(8, 2, 0));
        stream.extend_from_slice(&segment(1, 38, &[], 1, &payload));
        let out = decode_test(&stream, &Jbig2Params { globals: None }).unwrap();
        assert_eq!(out, vec![0xE7, 0xE7]); // WWWBBWWW, white = 1
    }

    #[test]
    fn end_to_end_symbol_dict_and_text_region() {
        let sym0 = bitmap_from(&["#.#", ".#.", "#.#"]);
        let sym1 = bitmap_from(&["..#", ".#.", "#.."]);
        // TOPLEFT placement on one strip: sym0 at S=0, then IDS=2 advances S
        // from 2 (= 0 + w-1) to 4 for sym1.
        let mut stream = segment(0, 48, &[], 1, &page_info_payload(10, 4, 0));
        stream.extend_from_slice(&segment(
            1,
            0,
            &[],
            1,
            &symbol_dict_payload(&[&sym0, &sym1]),
        ));
        stream.extend_from_slice(&segment(
            2,
            6, // immediate text region
            &[1],
            1,
            &text_region_payload(10, 4, 2, &[(0, 0), (1, 2)]),
        ));
        let out = decode_test(&stream, &Jbig2Params { globals: None }).unwrap();
        let expected = packed_from(&["#.#...#...", ".#...#....", "#.#.#.....", ".........."]);
        assert_eq!(out, expected);
    }

    #[test]
    fn globals_stream_supplies_dictionary() {
        // PDF embedding rule: page info + symbol dictionary live in the
        // /JBIG2Globals stream; the image stream holds only the text region.
        let sym = bitmap_from(&["##", "##"]);
        let mut globals = segment(0, 48, &[], 1, &page_info_payload(4, 2, 0));
        globals.extend_from_slice(&segment(1, 0, &[], 1, &symbol_dict_payload(&[&sym])));
        let stream = segment(2, 6, &[1], 1, &text_region_payload(4, 2, 1, &[(0, 1)]));
        let out = decode_test(
            &stream,
            &Jbig2Params {
                globals: Some(globals),
            },
        )
        .unwrap();
        assert_eq!(out, packed_from(&[".##.", ".##."]));
    }

    fn pdf_with_jbig2_globals(
        page: &[u8],
        globals_filter: &str,
        globals_data: &[u8],
        filter_entries: &str,
    ) -> Vec<u8> {
        let stream = |entries: &str, bytes: &[u8]| {
            let mut object =
                format!("<< /Length {} {entries} >>\nstream\n", bytes.len()).into_bytes();
            object.extend_from_slice(bytes);
            object.extend_from_slice(b"\nendstream");
            object
        };
        let objects = [
            (1, b"<< /Type /Catalog >>".to_vec()),
            (3, stream(filter_entries, page)),
            (4, stream(globals_filter, globals_data)),
            (5, b"<< /JBIG2Globals 4 0 R >>".to_vec()),
            (6, b"[5 0 R]".to_vec()),
        ];
        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (number, body) in objects {
            offsets.push((number, pdf.len()));
            pdf.extend_from_slice(format!("{number} 0 obj\n").as_bytes());
            pdf.extend_from_slice(&body);
            pdf.extend_from_slice(b"\nendobj\n");
        }
        let xref = pdf.len();
        pdf.extend_from_slice(b"xref\n0 1\n0000000000 65535 f \n");
        for (number, offset) in offsets {
            pdf.extend_from_slice(format!("{number} 1\n{offset:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!("trailer\n<< /Size 7 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").as_bytes(),
        );
        pdf
    }

    #[test]
    fn globals_decode_allowance_failure_is_not_a_blank_page() {
        use crate::PdfFile;
        use flate2::{write::ZlibEncoder, Compression};
        use std::io::Write;
        use zpdf_core::{ObjectId, ParseLimits};

        // The packed page is just two bytes, but its required global symbol
        // dictionary is larger. Dropping the globals silently turns the glyph
        // into a white page because region failures are intentionally lenient.
        let sym = bitmap_from(&["##", "##"]);
        let globals = segment(1, 0, &[], 0, &symbol_dict_payload(&[&sym]));
        let mut page = segment(2, 48, &[], 1, &page_info_payload(4, 2, 0));
        page.extend_from_slice(&segment(
            3,
            6,
            &[1],
            1,
            &text_region_payload(4, 2, 1, &[(0, 1)]),
        ));
        let expected = packed_from(&[".##.", ".##."]);
        let allowance = globals.len() as u64 - 1;
        assert!(expected.len() as u64 <= allowance);
        assert_eq!(
            decode_test(&page, &Jbig2Params { globals: None }).unwrap(),
            packed_from(&["....", "...."])
        );
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&globals).unwrap();
        let compressed = encoder.finish().unwrap();

        let assert_allowance_failure = |result: Result<Vec<u8>>, compressed: bool| match result {
            Err(Error::StreamSizeLimit(limit)) if !compressed => assert_eq!(limit, allowance),
            // The filter pipeline reports DecodeBudget exhaustion using this
            // variant; it must be propagated just like the raw-stream limit.
            Err(Error::StreamDecode(message)) if compressed => {
                assert!(message.starts_with("decoded stream exceeds budget:"));
            }
            other => panic!("expected globals allowance failure, got {other:?}"),
        };
        // Cover both raw and compressed globals, direct/indirect parameter
        // dictionaries and arrays, and /DP. None may replace a failure by Null.
        for (globals_filter, data) in [
            ("", globals.as_slice()),
            ("/Filter /FlateDecode", compressed.as_slice()),
        ] {
            let is_compressed = !globals_filter.is_empty();
            for filter_entries in [
                "/Filter /JBIG2Decode /DecodeParms << /JBIG2Globals 4 0 R >>",
                "/Filter [/JBIG2Decode] /DecodeParms [5 0 R]",
                "/Filter [/JBIG2Decode] /DecodeParms 6 0 R",
                "/Filter /JBIG2Decode /DP 5 0 R",
            ] {
                let pdf = pdf_with_jbig2_globals(&page, globals_filter, data, filter_entries);
                let file = PdfFile::parse(pdf.clone()).unwrap();
                assert_eq!(file.resolve_stream_data(ObjectId(3, 0)).unwrap(), expected);
                assert_allowance_failure(
                    file.resolve_stream_data_with_limit(ObjectId(4, 0), allowance),
                    is_compressed,
                );
                assert_allowance_failure(
                    file.resolve_stream_data_with_limit(ObjectId(3, 0), allowance),
                    is_compressed,
                );
                // A failed tight decode must not poison a sufficient retry.
                assert_eq!(
                    file.resolve_stream_data_with_limit(ObjectId(3, 0), globals.len() as u64)
                        .unwrap(),
                    expected
                );
                let limits = ParseLimits {
                    max_decoded_stream_bytes: allowance,
                    ..ParseLimits::default()
                };
                let file = PdfFile::parse_with_limits(pdf, limits).unwrap();
                assert_allowance_failure(file.resolve_stream_data(ObjectId(3, 0)), is_compressed);
                assert_allowance_failure(
                    file.resolve_stream_data_with_limit(ObjectId(3, 0), u64::MAX),
                    is_compressed,
                );
            }
        }
        // An existing globals stream with an unsupported filter still fails;
        // this must not be mistaken for a missing or non-stream globals object.
        let invalid = PdfFile::parse(pdf_with_jbig2_globals(
            &page,
            "/Filter /UnsupportedGlobals",
            &globals,
            "/Filter /JBIG2Decode /DecodeParms << /JBIG2Globals 4 0 R >>",
        ))
        .unwrap();
        assert!(matches!(
            invalid.resolve_stream_data(ObjectId(3, 0)),
            Err(Error::UnsupportedFilter(name)) if name == "UnsupportedGlobals"
        ));
    }

    #[test]
    fn missing_or_non_stream_globals_keep_independent_page_content() {
        use crate::PdfFile;
        use zpdf_core::ObjectId;

        // This page has its own generic region. A damaged optional globals
        // reference must not hide independently decodable visible content.
        let art = ["#..#", ".##."];
        let bitmap = bitmap_from(&art);
        let mut page = segment(1, 48, &[], 1, &page_info_payload(4, 2, 0));
        page.extend_from_slice(&segment(
            2,
            38,
            &[],
            1,
            &generic_region_payload(&bitmap, 0, false),
        ));
        let expected = packed_from(&art);
        assert_eq!(
            decode_test(&page, &Jbig2Params { globals: None }).unwrap(),
            expected
        );

        // 99 is absent, 1 and 5 are dictionaries, and 6 is an array.
        for globals_id in [99, 1, 5, 6] {
            for filter_entries in [
                format!("/Filter /JBIG2Decode /DecodeParms << /JBIG2Globals {globals_id} 0 R >>"),
                format!(
                    "/Filter [/JBIG2Decode] /DecodeParms [<< /JBIG2Globals {globals_id} 0 R >>]"
                ),
                format!("/Filter /JBIG2Decode /DP << /JBIG2Globals {globals_id} 0 R >>"),
            ] {
                let file = PdfFile::parse(pdf_with_jbig2_globals(&page, "", &[], &filter_entries))
                    .unwrap();
                assert_eq!(
                    file.resolve_stream_data(ObjectId(3, 0)).unwrap(),
                    expected,
                    "globals {globals_id}; {filter_entries}"
                );
            }
        }
    }

    #[test]
    fn decode_parms_presence_ignores_inactive_dp_globals() {
        use crate::PdfFile;
        use zpdf_core::ObjectId;

        let art = ["#..#", ".##."];
        let mut page = segment(1, 48, &[], 1, &page_info_payload(4, 2, 0));
        page.extend_from_slice(&segment(
            2,
            38,
            &[],
            1,
            &generic_region_payload(&bitmap_from(&art), 0, false),
        ));
        let expected = packed_from(&art);
        for parameters in ["<< >>", "null", "[null]", "1 0 R"] {
            for ignored in ["<< /JBIG2Globals 4 0 R >>", "5 0 R", "6 0 R"] {
                let entries =
                    format!("/Filter /JBIG2Decode /DecodeParms {parameters} /DP {ignored}");
                let file = PdfFile::parse(pdf_with_jbig2_globals(
                    &page,
                    "/Filter /UnsupportedGlobals",
                    b"ignored",
                    &entries,
                ))
                .unwrap();
                assert_eq!(
                    file.resolve_stream_data(ObjectId(3, 0)).unwrap(),
                    expected,
                    "DecodeParms {parameters}; DP {ignored}"
                );
            }
        }
        // Removing DecodeParms makes DP active again; actual decode failures
        // must still propagate rather than producing a partially decoded page.
        let file = PdfFile::parse(pdf_with_jbig2_globals(
            &page,
            "/Filter /UnsupportedGlobals",
            b"required",
            "/Filter /JBIG2Decode /DP << /JBIG2Globals 4 0 R >>",
        ))
        .unwrap();
        assert!(matches!(file.resolve_stream_data(ObjectId(3, 0)),
            Err(Error::UnsupportedFilter(name)) if name == "UnsupportedGlobals"));
    }

    #[test]
    fn page_default_pixel_and_packing_polarity() {
        // A page with no regions: default pixel 0 = white = PDF sample 1.
        let stream = segment(0, 48, &[], 1, &page_info_payload(10, 3, 0));
        let out = decode_test(&stream, &Jbig2Params { globals: None }).unwrap();
        assert_eq!(out, vec![0xFF, 0xC0, 0xFF, 0xC0, 0xFF, 0xC0]);

        // Default pixel 1 (page flags bit 2) = black = PDF sample 0.
        let stream = segment(0, 48, &[], 1, &page_info_payload(10, 3, 0x04));
        let out = decode_test(&stream, &Jbig2Params { globals: None }).unwrap();
        assert_eq!(out, vec![0u8; 6]);
    }

    #[test]
    fn unsupported_segments_leave_page_blank() {
        // A Huffman symbol dictionary (flags bit 0) fails decode; the text
        // region depending on it is skipped with a warning, not an error.
        let mut dict_payload = vec![0x00, 0x01]; // SDHUFF = 1
        dict_payload.extend_from_slice(&[0u8; 16]);
        let mut stream = segment(0, 48, &[], 1, &page_info_payload(8, 2, 0));
        stream.extend_from_slice(&segment(1, 0, &[], 1, &dict_payload));
        stream.extend_from_slice(&segment(
            2,
            6,
            &[1],
            1,
            &text_region_payload(8, 2, 1, &[(0, 0)]),
        ));
        // A halftone region segment is skipped wholesale.
        stream.extend_from_slice(&segment(3, 22, &[], 1, &[0u8; 20]));
        let out = decode_test(&stream, &Jbig2Params { globals: None }).unwrap();
        assert_eq!(out, vec![0xFF, 0xFF]); // page stays white
    }

    #[test]
    fn missing_page_info_is_error_but_unknown_length_too() {
        // Empty stream: nothing decoded → no page.
        assert!(decode_test(&[], &Jbig2Params { globals: None }).is_err());
        // Unknown segment data length (0xFFFFFFFF) is unsupported.
        let mut stream = segment(0, 48, &[], 1, &page_info_payload(8, 2, 0));
        let mut bad = segment(1, 38, &[], 1, &[]);
        let n = bad.len();
        bad[n - 4..].copy_from_slice(&[0xFF; 4]);
        stream.extend_from_slice(&bad);
        assert!(decode_test(&stream, &Jbig2Params { globals: None }).is_err());
    }

    #[test]
    fn implausible_page_size_is_error() {
        let stream = segment(0, 48, &[], 1, &page_info_payload(u32::MAX - 1, 2, 0));
        assert!(decode_test(&stream, &Jbig2Params { globals: None }).is_err());
    }

    #[test]
    fn oversized_region_is_skipped_not_fatal() {
        // Region pixel-limit breach fails that region (blank), not the image.
        let mut payload = region_info(1 << 19, 1 << 19, 0, 0, 0);
        payload.push(0x00); // arithmetic, template 0
        payload.extend_from_slice(&[3, 0xFF, 0xFD, 0xFF, 2, 0xFE, 0xFE, 0xFE]); // AT
        let mut stream = segment(0, 48, &[], 1, &page_info_payload(8, 1, 0));
        stream.extend_from_slice(&segment(1, 38, &[], 1, &payload));
        let out = decode_test(&stream, &Jbig2Params { globals: None }).unwrap();
        assert_eq!(out, vec![0xFF]);
    }

    #[test]
    fn region_composition_clips_and_offsets() {
        // A 4x1 black bar composed at (6, 1) on an 8x3 page: clipped at x = 8.
        let bar = bitmap_from(&["####"]);
        let mut payload = region_info(4, 1, 6, 1, 0);
        payload.push(0x00);
        let at = nominal_at(0);
        for &(ax, ay) in at.iter() {
            payload.push(ax as u8);
            payload.push(ay as u8);
        }
        let mut enc = MqEncoder::new();
        let mut cx = vec![0u8; 1 << 16];
        encode_generic(
            &mut enc,
            &mut cx,
            &bar,
            &GenericParams {
                template: 0,
                tpgdon: false,
                at,
                ext_at: None,
            },
        );
        payload.extend_from_slice(&enc.finish());
        let mut stream = segment(0, 48, &[], 1, &page_info_payload(8, 3, 0));
        stream.extend_from_slice(&segment(1, 38, &[], 1, &payload));
        let out = decode_test(&stream, &Jbig2Params { globals: None }).unwrap();
        assert_eq!(out, packed_from(&["........", "......##", "........"]));
    }

    // -----------------------------------------------------------------------
    // Generic refinement region (step 1).
    // -----------------------------------------------------------------------

    /// Nominal refinement AT pixels per GRTEMPLATE (T.88 6.3.5.3): A1 = (-1,-1)
    /// in the current bitmap, A2 = (-1,-1) in the reference.
    fn nominal_refine_at() -> [(i8, i8); 2] {
        [(-1, -1), (-1, -1)]
    }

    #[test]
    fn refinement_round_trip_both_templates() {
        // Reference is a coarse blob; the refined bitmap tweaks a few pixels.
        let refr = bitmap_from(&[
            "........", ".#####..", ".#####..", ".#####..", ".#####..", "........",
        ]);
        let target = bitmap_from(&[
            "..####..", ".#...#..", ".#...#..", ".#...#..", ".#####..", "...#....",
        ]);
        for template in 0..2u8 {
            let p = RefinementParams {
                template,
                tpgron: false,
                at: nominal_refine_at(),
                dx: 0,
                dy: 0,
            };
            let mut enc = MqEncoder::new();
            let mut cx = vec![0u8; 1 << 13];
            encode_refinement(&mut enc, &mut cx, &target, &refr, &p);
            let data = enc.finish();
            let mut dec = MqDecoder::new(&data, 1_000_000);
            let mut cx = vec![0u8; 1 << 13];
            let out = decode_refinement(
                &mut dec,
                &mut cx,
                target.width,
                target.height,
                &refr,
                &p,
                usize::MAX,
            )
            .unwrap();
            assert_eq!(out, target, "template {template}");
        }
    }

    #[test]
    fn refinement_round_trip_with_offset() {
        // A non-zero reference offset (dx, dy) exercises the rx = x - dx path
        // shared by symbol-dict and text-region refinement.
        let refr = bitmap_from(&[
            "........", "..####..", "..#..#..", "..#..#..", "..####..", "........",
        ]);
        let target = bitmap_from(&[
            "........", "..####..", "..#.##..", "..#..#..", "..####..", "........",
        ]);
        for (dx, dy) in [(1, 0), (-1, 1), (0, -1)] {
            for template in 0..2u8 {
                let p = RefinementParams {
                    template,
                    tpgron: false,
                    at: nominal_refine_at(),
                    dx,
                    dy,
                };
                let mut enc = MqEncoder::new();
                let mut cx = vec![0u8; 1 << 13];
                encode_refinement(&mut enc, &mut cx, &target, &refr, &p);
                let data = enc.finish();
                let mut dec = MqDecoder::new(&data, 1_000_000);
                let mut cx = vec![0u8; 1 << 13];
                let out = decode_refinement(
                    &mut dec,
                    &mut cx,
                    target.width,
                    target.height,
                    &refr,
                    &p,
                    1_000_000,
                )
                .unwrap();
                assert_eq!(out, target, "template {template} offset ({dx},{dy})");
            }
        }
    }

    #[test]
    fn refinement_identity_reproduces_reference() {
        // Refining a bitmap against itself must reproduce it exactly.
        let refr = test_pattern();
        let p = RefinementParams {
            template: 1,
            tpgron: false,
            at: nominal_refine_at(),
            dx: 0,
            dy: 0,
        };
        let mut enc = MqEncoder::new();
        let mut cx = vec![0u8; 1 << 13];
        encode_refinement(&mut enc, &mut cx, &refr, &refr, &p);
        let data = enc.finish();
        let mut dec = MqDecoder::new(&data, 1_000_000);
        let mut cx = vec![0u8; 1 << 13];
        let out = decode_refinement(
            &mut dec,
            &mut cx,
            refr.width,
            refr.height,
            &refr,
            &p,
            usize::MAX,
        )
        .unwrap();
        assert_eq!(out, refr);
    }

    /// Immediate generic refinement region segment (type 42) refining the page.
    #[test]
    fn end_to_end_refinement_region_over_page() {
        // Page starts with a generic region (a 8x6 box); a refinement region
        // then refines that page area into a slightly different shape.
        let initial = bitmap_from(&[
            "........", ".#####..", ".#...#..", ".#...#..", ".#####..", "........",
        ]);
        let refined = bitmap_from(&[
            "..###...", ".#...#..", ".#...#..", ".#...#..", ".#####..", "...#....",
        ]);
        let mut stream = segment(0, 48, &[], 1, &page_info_payload(8, 6, 0));
        stream.extend_from_slice(&segment(
            1,
            38,
            &[],
            1,
            &generic_region_payload(&initial, 0, false),
        ));
        // Refinement region payload: region info, flags (template 1), then MQ.
        let mut payload = region_info(8, 6, 0, 0, 4); // op REPLACE on the page
        payload.push(0x01); // GRTEMPLATE 1, TPGRON off
        let p = RefinementParams {
            template: 1,
            tpgron: false,
            at: nominal_refine_at(),
            dx: 0,
            dy: 0,
        };
        let mut enc = MqEncoder::new();
        let mut cx = vec![0u8; 1 << 13];
        encode_refinement(&mut enc, &mut cx, &refined, &initial, &p);
        payload.extend_from_slice(&enc.finish());
        stream.extend_from_slice(&segment(2, 42, &[], 1, &payload));
        let out = decode_test(&stream, &Jbig2Params { globals: None }).unwrap();
        // The refinement region REPLACEs the page area with the refined art.
        assert_eq!(
            out,
            packed_from(&["..###...", ".#...#..", ".#...#..", ".#...#..", ".#####..", "...#....",])
        );
    }

    // -----------------------------------------------------------------------
    // Symbol dictionary refinement / aggregation (step 2).
    // -----------------------------------------------------------------------

    #[test]
    fn symbol_dict_refagg_refines_input_symbol() {
        // Build a refagg dictionary by hand so the refinement bytes line up
        // with the chosen reference. One input symbol; the new symbol is its
        // refinement.
        let input = bitmap_from(&["####", "#..#", "#..#", "####"]);
        let target = bitmap_from(&["####", "#..#", "#.##", "####"]);

        // flags: SDREFAGG=1, SDRTEMPLATE=1.
        let mut p = Vec::new();
        let flags: u16 = 0x0002 | (1 << 12);
        p.extend_from_slice(&flags.to_be_bytes());
        for &(ax, ay) in nominal_at(0).iter() {
            p.push(ax as u8);
            p.push(ay as u8);
        }
        p.extend_from_slice(&1u32.to_be_bytes()); // SDNUMEXSYMS
        p.extend_from_slice(&1u32.to_be_bytes()); // SDNUMNEWSYMS

        let code_len = ceil_log2(2).max(1); // input(1) + new(1) = 2 → 1 bit
        let mut enc = MqEncoder::new();
        let mut cx_gr = vec![0u8; 1 << 13];
        let mut iadh = vec![0u8; INT_CTX_SIZE];
        let mut iadw = vec![0u8; INT_CTX_SIZE];
        let mut iaex = vec![0u8; INT_CTX_SIZE];
        let mut iaai = vec![0u8; INT_CTX_SIZE];
        let mut iardx = vec![0u8; INT_CTX_SIZE];
        let mut iardy = vec![0u8; INT_CTX_SIZE];
        let mut iaid = vec![0u8; 1usize << (code_len + 1)];

        encode_int(&mut enc, &mut iadh, Some(target.height as i64));
        encode_int(&mut enc, &mut iadw, Some(target.width as i64));
        encode_int(&mut enc, &mut iaai, Some(1)); // one aggregate instance
        encode_iaid(&mut enc, &mut iaid, code_len, 0); // refine input symbol 0
        encode_int(&mut enc, &mut iardx, Some(0));
        encode_int(&mut enc, &mut iardy, Some(0));
        encode_refinement(
            &mut enc,
            &mut cx_gr,
            &target,
            &input,
            &RefinementParams {
                template: 1,
                tpgron: false,
                at: nominal_refine_at(),
                dx: 0,
                dy: 0,
            },
        );
        encode_int(&mut enc, &mut iadw, None); // OOB ends the height class
        encode_int(&mut enc, &mut iaex, Some(1)); // skip the input symbol
        encode_int(&mut enc, &mut iaex, Some(1)); // export the new symbol
        p.extend_from_slice(&enc.finish());

        // Compose: globals carry the input symbol dictionary; page stream has
        // the refagg dictionary (referring to the input) and a text region.
        let input_dict = symbol_dict_payload(&[&input]);
        let mut stream = segment(0, 48, &[], 1, &page_info_payload(8, 4, 0));
        stream.extend_from_slice(&segment(1, 0, &[], 1, &input_dict));
        stream.extend_from_slice(&segment(2, 0, &[1], 1, &p));
        stream.extend_from_slice(&segment(
            3,
            6,
            &[2],
            1,
            &text_region_payload(8, 4, 1, &[(0, 0)]),
        ));
        let out = decode_test(&stream, &Jbig2Params { globals: None }).unwrap();
        assert_eq!(
            out,
            packed_from(&["####....", "#..#....", "#.##....", "####...."])
        );
    }

    // -----------------------------------------------------------------------
    // Text region per-instance refinement (step 3).
    // -----------------------------------------------------------------------

    #[test]
    fn text_region_per_instance_refinement() {
        // One symbol placed once, refined in place into a different bitmap.
        let sym = bitmap_from(&["####", "#..#", "#..#", "####"]);
        let refined = bitmap_from(&["####", "##.#", "#..#", "####"]);

        let dict = symbol_dict_payload(&[&sym]);

        // Text region with SBREFINE = 1, SBRTEMPLATE = 1.
        let mut p = region_info(4, 4, 0, 0, 0);
        let flags: u16 = (1 << 4) /* TOPLEFT */ | 0x0002 /* SBREFINE */ | (1 << 15) /* SBRTEMPLATE */;
        p.extend_from_slice(&flags.to_be_bytes());
        // SBRTEMPLATE = 1 → no refinement AT pixels in the header.
        p.extend_from_slice(&1u32.to_be_bytes()); // SBNUMINSTANCES

        let code_len = ceil_log2(1);
        let mut enc = MqEncoder::new();
        let mut iadt = vec![0u8; INT_CTX_SIZE];
        let mut iafs = vec![0u8; INT_CTX_SIZE];
        let mut iads = vec![0u8; INT_CTX_SIZE];
        let mut iari = vec![0u8; INT_CTX_SIZE];
        let mut iardw = vec![0u8; INT_CTX_SIZE];
        let mut iardh = vec![0u8; INT_CTX_SIZE];
        let mut iardx = vec![0u8; INT_CTX_SIZE];
        let mut iardy = vec![0u8; INT_CTX_SIZE];
        let mut iaid = vec![0u8; 1usize << (code_len + 1)];
        let mut cx_gr = vec![0u8; 1 << 13];

        encode_int(&mut enc, &mut iadt, Some(0)); // STRIPT
        encode_int(&mut enc, &mut iadt, Some(0)); // strip DT
        encode_int(&mut enc, &mut iafs, Some(0)); // first S
        encode_iaid(&mut enc, &mut iaid, code_len, 0);
        encode_int(&mut enc, &mut iari, Some(1)); // RI != 0 → refine
        encode_int(&mut enc, &mut iardw, Some(0)); // same width
        encode_int(&mut enc, &mut iardh, Some(0)); // same height
        encode_int(&mut enc, &mut iardx, Some(0));
        encode_int(&mut enc, &mut iardy, Some(0));
        // dx = floor(0/2)+0 = 0, dy = 0.
        encode_refinement(
            &mut enc,
            &mut cx_gr,
            &refined,
            &sym,
            &RefinementParams {
                template: 1,
                tpgron: false,
                at: nominal_refine_at(),
                dx: 0,
                dy: 0,
            },
        );
        encode_int(&mut enc, &mut iads, None); // OOB ends the strip
        p.extend_from_slice(&enc.finish());

        let mut stream = segment(0, 48, &[], 1, &page_info_payload(4, 4, 0));
        stream.extend_from_slice(&segment(1, 0, &[], 1, &dict));
        stream.extend_from_slice(&segment(2, 6, &[1], 1, &p));
        let out = decode_test(&stream, &Jbig2Params { globals: None }).unwrap();
        assert_eq!(out, packed_from(&["####", "##.#", "#..#", "####"]));
    }

    // -----------------------------------------------------------------------
    // Huffman decoding (step 4).
    // -----------------------------------------------------------------------

    #[test]
    fn standard_huff_tables_round_trip() {
        // Encode and decode representative values through every standard table.
        for n in 1..=15usize {
            let tab = standard_huff_table(n);
            // Pick values inside the table's coverage from each line's low.
            let samples: Vec<Option<i64>> = tab
                .lines
                .iter()
                .filter(|l| l.prefix_len > 0)
                .map(|l| {
                    if l.is_oob {
                        None
                    } else {
                        Some(l.range_low as i64)
                    }
                })
                .collect();
            let mut bw = BitWriter::new();
            for v in &samples {
                huff_encode(&mut bw, &tab, *v);
            }
            let data = bw.finish();
            let mut br = BitReader::new(&data);
            for v in &samples {
                assert_eq!(tab.decode(&mut br), *v, "table B.{n} value {v:?}");
            }
        }
    }

    #[test]
    fn custom_huff_table_round_trip() {
        // Build a type-53 custom table segment, parse it, and round-trip values.
        // Flags: OOB present, prefix size 4 bits, range size 3 bits.
        let oob = 1u8;
        let prefix_size = 4u8;
        let range_size = 3u8;
        let flags = oob | ((prefix_size - 1) << 1) | ((range_size - 1) << 4);
        let low = 0i32;
        let high = 8i32;
        let mut seg = Vec::new();
        seg.push(flags);
        seg.extend_from_slice(&(low as u32).to_be_bytes());
        seg.extend_from_slice(&(high as u32).to_be_bytes());
        // Code lengths via a bit writer: lines for cur=0..high in steps of
        // 2^range_len. With range_len = 1, values 0..8 → 8 normal lines.
        let mut bw = BitWriter::new();
        // 8 normal lines, each prefix_len=4, range_len=1 (covers 2 values).
        // cur advances by 2 each line → 4 lines reach high=8.
        for _ in 0..4 {
            bw.write_bits(4, prefix_size as u32); // prefix length 4
            bw.write_bits(1, range_size as u32); // range length 1
        }
        bw.write_bits(4, prefix_size as u32); // lower-range prefix length
        bw.write_bits(4, prefix_size as u32); // upper-range prefix length
        bw.write_bits(4, prefix_size as u32); // OOB prefix length
        seg.extend_from_slice(&bw.finish());

        let tab = parse_custom_huff_table(&seg).unwrap();
        let samples = [Some(0i64), Some(1), Some(4), Some(7), None];
        let mut wb = BitWriter::new();
        for v in &samples {
            huff_encode(&mut wb, &tab, *v);
        }
        let data = wb.finish();
        let mut br = BitReader::new(&data);
        for v in &samples {
            assert_eq!(tab.decode(&mut br), *v, "custom table value {v:?}");
        }
    }

    #[test]
    fn malformed_custom_huff_low_min_does_not_panic() {
        // Regression for the filters fuzz crash: a type-53 table with LOW =
        // i32::MIN used to panic while constructing its lower-range line.
        let mut table = vec![0u8]; // no OOB, one-bit prefix and range sizes
        table.extend_from_slice(&i32::MIN.to_be_bytes());
        table.extend_from_slice(&i32::MIN.to_be_bytes());

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            parse_custom_huff_table(&table)
        }));
        assert!(result.is_ok(), "malformed custom table must not panic");
        assert!(result.unwrap().is_err());

        // Keep the original minimized fuzz input covered through the complete
        // JBIG2 segment path as well (the first two bytes are the fuzz target's
        // filter-selection header and are omitted here).
        let fuzz_payload = [
            0x00, 0xFF, 0xFC, 0x05, 0x35, 0x05, 0xE1, 0xF1, 0x36, 0x00, 0x00, 0x00, 0x80, 0x00,
            0x00, 0x00, 0x80, 0x00, 0x00, 0xFF, 0x00, 0x43, 0xFF, 0xFF, 0xFF, 0x00, 0x07, 0xE8,
            0x45,
        ];
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            decode_test(&fuzz_payload, &Jbig2Params { globals: None })
        }));
        assert!(result.is_ok(), "minimized fuzz input must not panic");
    }

    /// Huffman symbol-dictionary payload with a hand-coded MMR collective
    /// bitmap. The height class holds the supplied symbols (equal height); the
    /// caller provides the matching MMR bytes for their concatenation.
    fn huff_symbol_dict_payload(widths: &[usize], height: usize, mmr: &[u8]) -> Vec<u8> {
        // flags: SDHUFF=1; DH=B.4(0), DW=B.2(0), BMSIZE=B.1(0), AGG=0.
        let flags: u16 = 0x0001;
        let mut p = Vec::new();
        p.extend_from_slice(&flags.to_be_bytes());
        p.extend_from_slice(&(widths.len() as u32).to_be_bytes()); // SDNUMEXSYMS
        p.extend_from_slice(&(widths.len() as u32).to_be_bytes()); // SDNUMNEWSYMS

        let dh_tab = standard_huff_table(4);
        let dw_tab = standard_huff_table(2);
        let bm_tab = standard_huff_table(1);

        let mut bw = BitWriter::new();
        huff_encode(&mut bw, &dh_tab, Some(height as i64)); // HCHEIGHT delta from 0
        let mut prev_w = 0i64;
        for &w in widths {
            huff_encode(&mut bw, &dw_tab, Some(w as i64 - prev_w));
            prev_w = w as i64;
        }
        huff_encode(&mut bw, &dw_tab, None); // OOB ends the height class
                                             // BMSIZE: use the explicit byte count so the decoder knows the span.
        huff_encode(&mut bw, &bm_tab, Some(mmr.len() as i64));
        bw.byte_align();
        p.extend_from_slice(&bw.finish());
        p.extend_from_slice(mmr);

        // Export flags (table B.1) on the same bit stream, byte-aligned after
        // the collective bitmap: skip 0, export all.
        let mut bw2 = BitWriter::new();
        huff_encode(&mut bw2, &bm_tab, Some(0));
        huff_encode(&mut bw2, &bm_tab, Some(widths.len() as i64));
        p.extend_from_slice(&bw2.finish());
        p
    }

    #[test]
    fn huff_symbol_dict_and_text_region() {
        // Reuse the known T.6 fixture: two rows "WWWBBWWW" → 0x31 0xF8. As a
        // collective bitmap that is a single 8x2 symbol with black at cols 3-4.
        // We export it and place it via an arithmetic text region.
        let mmr = [0x31u8, 0xF8];
        let dict = huff_symbol_dict_payload(&[8], 2, &mmr);
        let mut stream = segment(0, 48, &[], 1, &page_info_payload(8, 2, 0));
        stream.extend_from_slice(&segment(1, 0, &[], 1, &dict));
        stream.extend_from_slice(&segment(
            2,
            6,
            &[1],
            1,
            &text_region_payload(8, 2, 1, &[(0, 0)]),
        ));
        let out = decode_test(&stream, &Jbig2Params { globals: None }).unwrap();
        // The symbol is WWWBBWWW on both rows (black at cols 3-4).
        assert_eq!(out, packed_from(&["...##...", "...##..."]));
    }

    #[test]
    fn sparse_huff_refinement_uses_the_shared_pixel_budget() {
        const SIDE: usize = 512;
        const AREA: u64 = (SIDE * SIDE) as u64;
        let white = Bitmap::new(SIDE, SIDE, 0).unwrap();
        let mut target = white.clone();
        target.set(SIDE - 1, SIDE - 1, 1);
        let mut enc = MqEncoder::new();
        let mut cx_gr = vec![0; 1 << gr_context_bits(1)];
        encode_refinement(
            &mut enc,
            &mut cx_gr,
            &target,
            &white,
            &RefinementParams {
                template: 1,
                tpgron: false,
                at: nominal_refine_at(),
                dx: 0,
                dy: 0,
            },
        );
        let mq = enc.finish();
        assert!(mq_iteration_budget(mq.len()) < SIDE * SIDE);

        let mut dict = 0x1203u16.to_be_bytes().to_vec(); // Huffman, REFAGG, retain, GR template 1
        dict.extend(1u32.to_be_bytes()); // one exported
        dict.extend(1u32.to_be_bytes()); // one new
        let mut bits = BitWriter::new();
        let b1 = standard_huff_table(1);
        let b2 = standard_huff_table(2);
        let b15 = standard_huff_table(15);
        huff_encode(&mut bits, &standard_huff_table(4), Some(SIDE as i64));
        huff_encode(&mut bits, &b2, Some(SIDE as i64));
        huff_encode(&mut bits, &b1, Some(1)); // AGGINST
        bits.write_bit(0); // imported white symbol
        huff_encode(&mut bits, &b15, Some(0)); // RDX
        huff_encode(&mut bits, &b15, Some(0)); // RDY
        huff_encode(&mut bits, &b1, Some(mq.len() as i64));
        bits.byte_align();
        bits.out.extend(mq);
        huff_encode(&mut bits, &b2, None);
        huff_encode(&mut bits, &b1, Some(1)); // skip white
        huff_encode(&mut bits, &b1, Some(1)); // export refined
        dict.extend(bits.finish());

        // MMR vertical-0 reproduces the all-white reference row for each line.
        let input = huff_symbol_dict_payload(&[SIDE], SIDE, &[0xff; SIDE / 8]);
        let side = SIDE as u32;
        let mut stream = segment(0, 48, &[], 1, &page_info_payload(side, side, 0));
        stream.extend(segment(1, 0, &[], 1, &input));
        stream.extend(segment(2, 0, &[1], 1, &dict));
        stream.extend(segment(
            3,
            6,
            &[2],
            1,
            &text_region_payload(side, side, 1, &[(0, 0)]),
        ));
        let mut budget = DecodeBudget::new(u64::MAX);
        let mut decoder = Decoder::new(&mut budget, AREA);
        decoder.process_segments(&stream).unwrap();
        let out = decoder.into_packed_output().unwrap();
        assert_eq!(out.last(), Some(&0xfe));
        assert_eq!(decoder.symbol_contexts[&2].cx_gr, cx_gr);
        assert_matches_hayro_oracle(&stream, &out);

        // Two full bitmap passes fit. Another dictionary gets no fresh budget.
        assert_eq!(decoder.pixels.region_work, AREA);
        decoder
            .process_segments(&segment(4, 0, &[1], 1, &dict))
            .unwrap();
        assert_eq!(decoder.pixels.region_work, AREA * 2);
        let error = decoder
            .process_segments(&segment(5, 0, &[1], 1, &dict))
            .unwrap_err();
        assert!(error.to_string().contains("pixel-work budget"));
        assert!(!decoder.symbol_contexts.contains_key(&5));
    }

    #[test]
    fn huff_refagg_updates_and_reuses_gr_contexts() {
        let input = bitmap_from(&["####", "#..#", "#..#", "####"]);
        let first = bitmap_from(&["#..#", ".##.", ".##.", "#..#"]);
        let second = bitmap_from(&["####", "#.##", "##.#", "####"]);
        for template in [0, 1] {
            let mut stream = segment(0, 48, &[], 1, &page_info_payload(8, 4, 0));
            stream.extend(segment(1, 0, &[], 1, &symbol_dict_payload(&[&input])));
            let mut cx_gr = vec![0; 1 << gr_context_bits(template)];
            let mut budget = DecodeBudget::new(u64::MAX);
            let mut decoder = Decoder::new(&mut budget, u64::MAX);
            decoder.process_segments(&stream).unwrap();

            // First refine one symbol, then reuse its GR state in an aggregate
            // containing the refined and unrefined versions side by side.
            for (number, reference, target) in [(2, &input, &first), (3, &first, &second)] {
                let aggregate = number == 3;
                let mut flags = 0x0203u16 | (u16::from(template) << 12);
                if aggregate {
                    flags |= 0x0100; // SDCTXUSED
                }
                let mut dict = flags.to_be_bytes().to_vec();
                let params = RefinementParams {
                    template,
                    tpgron: false,
                    at: nominal_refine_at(),
                    dx: 0,
                    dy: 0,
                };
                if template == 0 {
                    for (x, y) in params.at {
                        dict.extend([x as u8, y as u8]);
                    }
                }
                dict.extend(1u32.to_be_bytes()); // one exported
                dict.extend(1u32.to_be_bytes()); // one new
                let mut bits = BitWriter::new();
                let b1 = standard_huff_table(1);
                let b15 = standard_huff_table(15);
                huff_encode(&mut bits, &standard_huff_table(4), Some(4)); // DH
                huff_encode(
                    &mut bits,
                    &standard_huff_table(2),
                    Some(if aggregate { 8 } else { 4 }),
                );
                huff_encode(&mut bits, &b1, Some(if aggregate { 2 } else { 1 })); // AGGINST
                if aggregate {
                    huff_encode(&mut bits, &standard_huff_table(11), Some(1)); // initial DT
                    huff_encode(&mut bits, &standard_huff_table(11), Some(1)); // DT
                    huff_encode(&mut bits, &standard_huff_table(6), Some(0)); // FS
                }
                bits.write_bit(0); // fixed-width ID of the imported symbol
                if aggregate {
                    bits.write_bit(1); // RI
                    huff_encode(&mut bits, &b15, Some(0)); // RDW
                    huff_encode(&mut bits, &b15, Some(0)); // RDH
                }
                huff_encode(&mut bits, &b15, Some(0)); // RDX
                huff_encode(&mut bits, &b15, Some(0)); // RDY
                let mut mq = MqEncoder::new();
                encode_refinement(&mut mq, &mut cx_gr, target, reference, &params);
                let payload = mq.finish();
                huff_encode(&mut bits, &b1, Some(payload.len() as i64));
                bits.byte_align();
                bits.out.extend(payload);
                if aggregate {
                    huff_encode(&mut bits, &standard_huff_table(8), Some(1)); // DS
                    bits.write_bit(0); // ID
                    bits.write_bit(0); // RI
                    huff_encode(&mut bits, &standard_huff_table(8), None); // end strip
                }
                huff_encode(&mut bits, &standard_huff_table(2), None); // end class
                huff_encode(&mut bits, &b1, Some(1)); // skip imported symbol
                huff_encode(&mut bits, &b1, Some(1)); // export new symbol
                dict.extend(bits.finish());
                let encoded = segment(number, 0, &[number - 1], 1, &dict);
                decoder.process_segments(&encoded).unwrap();
                let retained = decoder
                    .symbol_contexts
                    .get(&number)
                    .expect("retained GR state");
                assert_eq!(retained.cx_gr, cx_gr);
                stream.extend(encoded);
            }
            // Only the two 4x4 refinements consume MQ work. The second
            // placement of the aggregate reuses a symbol without refinement.
            assert_eq!(decoder.pixels.region_work, 2 * 4 * 4);
            stream.extend(segment(
                4,
                6,
                &[3],
                1,
                &text_region_payload(8, 4, 1, &[(0, 0)]),
            ));
            let out = decode_test(&stream, &Jbig2Params { globals: None }).unwrap();
            assert_eq!(
                out,
                packed_from(&["#####..#", "#.##.##.", "##.#.##.", "#####..#"])
            );
            assert_matches_hayro_oracle(&stream, &out);
        }
    }

    #[test]
    fn huff_refagg_can_reference_new_symbols_but_never_retains_a_failed_dictionary() {
        let input = bitmap_from(&["####", "#..#", "#..#", "####"]);
        let first = bitmap_from(&["#..#", ".##.", ".##.", "#..#"]);
        let second = bitmap_from(&["####", "#.##", "##.#", "####"]);
        let mut budget = DecodeBudget::new(u64::MAX);
        let mut decoder = Decoder::new(&mut budget, u64::MAX);
        decoder
            .process_segments(&segment(1, 0, &[], 1, &symbol_dict_payload(&[&input])))
            .unwrap();

        let mut dict = 0x1203u16.to_be_bytes().to_vec(); // Huffman, REFAGG, retain, GR template 1
        dict.extend(1u32.to_be_bytes()); // export the last symbol
        dict.extend(2u32.to_be_bytes());
        let mut bits = BitWriter::new();
        let mut cx_gr = vec![0; 1 << gr_context_bits(1)];
        let params = RefinementParams {
            template: 1,
            tpgron: false,
            at: nominal_refine_at(),
            dx: 1,
            dy: -1,
        };
        let b1 = standard_huff_table(1);
        let b2 = standard_huff_table(2);
        let b15 = standard_huff_table(15);
        huff_encode(&mut bits, &standard_huff_table(4), Some(4));
        for (id, reference, target) in [(0, &input, &first), (1, &first, &second)] {
            huff_encode(&mut bits, &b2, Some(if id == 0 { 4 } else { 0 }));
            huff_encode(&mut bits, &b1, Some(1));
            bits.write_bits(id, 2); // one input + two new symbols
            huff_encode(&mut bits, &b15, Some(1));
            huff_encode(&mut bits, &b15, Some(-1));
            let mut mq = MqEncoder::new();
            encode_refinement(&mut mq, &mut cx_gr, target, reference, &params);
            let payload = mq.finish();
            huff_encode(&mut bits, &b1, Some(payload.len() as i64));
            bits.byte_align();
            bits.out.extend(payload);
        }
        let truncated = dict.len() + bits.out.len() - 1;
        huff_encode(&mut bits, &b2, None);
        huff_encode(&mut bits, &b1, Some(2));
        huff_encode(&mut bits, &b1, Some(1));
        dict.extend(bits.finish());

        decoder
            .process_segments(&segment(2, 0, &[1], 1, &dict[..truncated]))
            .unwrap();
        assert!(decoder.symbol_dicts[&2].is_none());
        assert!(!decoder.symbol_contexts.contains_key(&2));
        decoder
            .process_segments(&segment(3, 0, &[1], 1, &dict))
            .unwrap();
        let exported = decoder.symbol_dicts[&3].as_ref().unwrap();
        assert_eq!(exported.len(), 1);
        assert_eq!(exported[0].as_ref(), &second);
        assert_eq!(decoder.symbol_contexts[&3].cx_gr, cx_gr);
    }

    #[test]
    fn huff_symbol_dict_rejects_bmsize_past_segment_end() {
        // Positive BMSIZE values extending past the segment payload — including
        // values large enough to saturate `usize::MAX` on 32-bit/WASM targets
        // when converted to bit offsets — must fail cleanly before decoding.
        let dh_tab = standard_huff_table(4);
        let dw_tab = standard_huff_table(2);
        let bm_tab = standard_huff_table(1);
        for declared_bmsize in [3i64, 0x2000_0000i64, i64::from(u32::MAX)] {
            let mut p = Vec::new();
            p.extend_from_slice(&0x0001u16.to_be_bytes()); // SDHUFF=1
            p.extend_from_slice(&1u32.to_be_bytes()); // SDNUMEXSYMS
            p.extend_from_slice(&1u32.to_be_bytes()); // SDNUMNEWSYMS
            let mut bw = BitWriter::new();
            huff_encode(&mut bw, &dh_tab, Some(2));
            huff_encode(&mut bw, &dw_tab, Some(8));
            huff_encode(&mut bw, &dw_tab, None);
            huff_encode(&mut bw, &bm_tab, Some(declared_bmsize));
            bw.byte_align();
            p.extend_from_slice(&bw.finish());
            p.extend_from_slice(&[0x31, 0xF8]); // only 2 bytes present

            let mut budget = crate::filters::DecodeBudget::new(u64::MAX);
            let mut dec = Decoder::new(&mut budget, u64::MAX);
            let h = SegmentHeader {
                number: 1,
                seg_type: 0,
                referred: Vec::new(),
                page: 1,
                data_length: p.len() as u32,
            };
            let err = match dec.decode_symbol_dict(&h, &p) {
                Err(e) => e,
                Ok(_) => panic!("bmsize={declared_bmsize}: BMSIZE past segment end must fail"),
            };
            assert!(
                err.to_string().contains("truncated MMR collective bitmap"),
                "bmsize={declared_bmsize}: unexpected error {err}"
            );
        }
    }

    #[test]
    fn huff_symbol_dict_uncompressed_charges_decode_budget() {
        // 16x16 uncompressed collective bitmap (BMSIZE == 0, raw_len = 32 bytes)
        // placed onto a 16x16 page (packed output = 32 bytes; combined = 64).
        // A budget that fits either output alone (63) must fail; exact sum (64)
        // must succeed and reproduce the symbol.
        let dh_tab = standard_huff_table(4);
        let dw_tab = standard_huff_table(2);
        let bm_tab = standard_huff_table(1);
        let mut raw_rows = Vec::with_capacity(32);
        for row in 0..16u8 {
            raw_rows.push(if row % 2 == 0 { 0xAA } else { 0x55 });
            raw_rows.push(0x0F);
        }
        let mut dict = Vec::new();
        dict.extend_from_slice(&0x0001u16.to_be_bytes()); // SDHUFF=1
        dict.extend_from_slice(&1u32.to_be_bytes()); // SDNUMEXSYMS
        dict.extend_from_slice(&1u32.to_be_bytes()); // SDNUMNEWSYMS
        let mut bw = BitWriter::new();
        huff_encode(&mut bw, &dh_tab, Some(16));
        huff_encode(&mut bw, &dw_tab, Some(16));
        huff_encode(&mut bw, &dw_tab, None);
        huff_encode(&mut bw, &bm_tab, Some(0)); // BMSIZE == 0 (uncompressed)
        bw.byte_align();
        dict.extend_from_slice(&bw.finish());
        dict.extend_from_slice(&raw_rows);
        let mut bw_ex = BitWriter::new();
        huff_encode(&mut bw_ex, &bm_tab, Some(0));
        huff_encode(&mut bw_ex, &bm_tab, Some(1));
        dict.extend_from_slice(&bw_ex.finish());

        let mut stream = segment(0, 48, &[], 1, &page_info_payload(16, 16, 0));
        stream.extend_from_slice(&segment(1, 0, &[], 1, &dict));
        stream.extend_from_slice(&segment(
            2,
            6,
            &[1],
            1,
            &text_region_payload(16, 16, 1, &[(0, 0)]),
        ));

        let expected_pdf: Vec<u8> = raw_rows.iter().map(|&b| !b).collect();
        // Combined packed bytes = 32 (raw dict) + 32 (page) = 64.
        let mut exact = DecodeBudget::new(64);
        assert_eq!(
            decode(
                &stream,
                &Jbig2Params { globals: None },
                u64::MAX,
                &mut exact
            )
            .unwrap(),
            expected_pdf
        );

        // 63 fits the dictionary (32) and page (32) individually, not both.
        let mut tight = DecodeBudget::new(63);
        assert!(
            decode(
                &stream,
                &Jbig2Params { globals: None },
                u64::MAX,
                &mut tight
            )
            .is_err(),
            "combined uncompressed collective bitmap + page must exceed 63-byte budget"
        );

        // Direct check: below raw_len (31) rejects before unpacking the dict.
        let mut below_dict = DecodeBudget::new(31);
        let mut dec = Decoder::new(&mut below_dict, u64::MAX);
        let h = SegmentHeader {
            number: 1,
            seg_type: 0,
            referred: Vec::new(),
            page: 1,
            data_length: dict.len() as u32,
        };
        assert!(dec.decode_symbol_dict(&h, &dict).is_err());
    }

    #[test]
    fn pattern_dict_and_halftone_round_trip() {
        // 2x2 patterns, 4 of them (HDMAX=3 → 2 bitplanes). Build a pattern
        // dictionary and a halftone region selecting patterns by gray value.
        let p0 = bitmap_from(&["..", ".."]); // gray 0 (white)
        let p1 = bitmap_from(&["#.", ".."]); // gray 1
        let p2 = bitmap_from(&["#.", ".#"]); // gray 2
        let p3 = bitmap_from(&["##", "##"]); // gray 3 (black)
        let patterns = [&p0, &p1, &p2, &p3];

        // Pattern dictionary payload (arithmetic, template 0).
        let hdpw = 2u8;
        let hdph = 2u8;
        let hdmax = 3u32;
        let mut pd = Vec::new();
        pd.push(0x00); // flags: MMR=0, template 0
        pd.push(hdpw);
        pd.push(hdph);
        pd.extend_from_slice(&hdmax.to_be_bytes());
        // Collective bitmap: patterns side by side (8x2).
        let mut collective = Bitmap::new((hdpw as usize) * 4, hdph as usize, 0).unwrap();
        for (i, pat) in patterns.iter().enumerate() {
            for yy in 0..hdph as usize {
                for xx in 0..hdpw as usize {
                    if pat.get(xx as i64, yy as i64) != 0 {
                        collective.set(i * hdpw as usize + xx, yy, 1);
                    }
                }
            }
        }
        let at = [(-(hdpw as i64) as i8, 0i8), (-3, -1), (2, -2), (-2, -2)];
        let mut enc = MqEncoder::new();
        let mut cx = vec![0u8; 1 << 16];
        encode_generic(
            &mut enc,
            &mut cx,
            &collective,
            &GenericParams {
                template: 0,
                tpgdon: false,
                at,
                ext_at: None,
            },
        );
        pd.extend_from_slice(&enc.finish());

        // Halftone region: 2x2 grid, HRX=HRY*256 so each cell is at (n*2, m*2).
        // Gray values: top-left=1, top-right=2, bottom-left=0, bottom-right=3.
        let gray = [[1u32, 2], [0, 3]];
        let hgw = 2usize;
        let hgh = 2usize;
        let mut ht = region_info(4, 4, 0, 0, 0);
        ht.push(0x00); // flags: MMR=0, template 0, no skip, OR, def_pixel 0
        ht.extend_from_slice(&(hgw as u32).to_be_bytes());
        ht.extend_from_slice(&(hgh as u32).to_be_bytes());
        ht.extend_from_slice(&0u32.to_be_bytes()); // HGX
        ht.extend_from_slice(&0u32.to_be_bytes()); // HGY
        ht.extend_from_slice(&((2u16) << 8).to_be_bytes()); // HRX = 2.0 (fixed 8.8)
        ht.extend_from_slice(&0u16.to_be_bytes()); // HRY = 0
                                                   // Encode the grayscale image as 2 Gray-coded bitplanes (MSB first).
        let hbpp = 2usize;
        let mut enc2 = MqEncoder::new();
        let mut cx2 = vec![0u8; 1 << 16];
        let at2 = [(3i8, -1i8), (-3, -1), (2, -2), (-2, -2)];
        // Build planes from gray via Gray code: g = v ^ (v>>1).
        for j in (0..hbpp).rev() {
            let mut plane = Bitmap::new(hgw, hgh, 0).unwrap();
            for (m, row) in gray.iter().enumerate() {
                for (n, &v) in row.iter().enumerate() {
                    let g = v ^ (v >> 1);
                    if (g >> j) & 1 == 1 {
                        plane.set(n, m, 1);
                    }
                }
            }
            encode_generic(
                &mut enc2,
                &mut cx2,
                &plane,
                &GenericParams {
                    template: 0,
                    tpgdon: false,
                    at: at2,
                    ext_at: None,
                },
            );
        }
        ht.extend_from_slice(&enc2.finish());

        let mut stream = segment(0, 48, &[], 1, &page_info_payload(4, 4, 0));
        stream.extend_from_slice(&segment(1, 16, &[], 1, &pd)); // pattern dict
        stream.extend_from_slice(&segment(2, 22, &[1], 1, &ht)); // halftone region
        let out = decode_test(&stream, &Jbig2Params { globals: None }).unwrap();
        // Expected page: cell (m,n) draws pattern[gray[m][n]] at (n*2, m*2).
        // gray = [[1,2],[0,3]] → patterns p1,p2 (top), p0,p3 (bottom).
        let expected = packed_from(&[
            "#.#.", // p1 row0 (#.) | p2 row0 (#.)
            "...#", // p1 row1 (..) | p2 row1 (.#)
            "..##", // p0 row0 (..) | p3 row0 (##)
            "..##", // p0 row1 (..) | p3 row1 (##)
        ]);
        assert_eq!(out, expected);
    }

    #[test]
    fn huge_pattern_dict_rejects() {
        // Regression test for fuzzer hang: pattern dictionary with huge declared
        // dimensions (430652×227 collective bitmap, 97M pixels) but only 19 bytes
        // of compressed data. The plausibility check now rejects it instantly; the
        // page decodes with the pattern dict segment failed (logged as a warning).
        // Before the fix, this took 6+ seconds; after, it's instant.
        let mut stream = segment(0, 48, &[], 1, &page_info_payload(100, 100, 0));
        // Segment 1: pattern dict (type 16) with pathological params.
        // flags=0x2e (arithmetic, template 3), hdpw=46, hdph=227, gray_max=9361.
        // n_patterns=9362, collective_w=430652, pixels=97M (within limits),
        // but only 19 bytes of payload after the 7-byte header.
        let pd_payload = [
            0x2e, 0x2e, 0xe3, 0x00, 0x00, 0x24, 0x91, 0xff, 0x84, 0xff, 0xf2, 0x2e, 0x00, 0xf7,
            0x40, 0xe3, 0x00, 0x00, 0x00, 0x10, 0x84, 0xff, 0x40, 0xf7, 0x05, 0x05,
        ];
        stream.extend_from_slice(&segment(1, 16, &[], 1, &pd_payload));
        let result = decode_test(&stream, &Jbig2Params { globals: None });
        // The pattern dict segment fails the plausibility check and is logged as
        // a warning; the page itself decodes (all-white since no valid patterns).
        // The key win: no hang, instant return.
        assert!(
            result.is_ok(),
            "decode should succeed with failed pattern dict"
        );
    }

    #[test]
    fn huge_symbol_dict_rejects() {
        // Regression test for second fuzzer hang: symbol dictionary declaring
        // 16,712 new symbols with only 12 bytes of payload. The plausibility check
        // rejects it instantly; page decodes with the symbol dict failed (warning).
        let mut stream = segment(0, 48, &[], 1, &page_info_payload(100, 100, 0));
        // Segment 1: symbol dict (type 0) with pathological params.
        // flags=0x3600 (arithmetic, template 1), num_ex=0, num_new=16712.
        let sd_payload = [
            0x36, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x41, 0x48, 0x78, 0x24, 0x46,
            0x5e, 0x45, 0x24, 0x46, 0x5e, 0x45, 0x00, 0x00, 0x00,
        ];
        stream.extend_from_slice(&segment(1, 0, &[], 1, &sd_payload));
        let result = decode_test(&stream, &Jbig2Params { globals: None });
        assert!(
            result.is_ok(),
            "decode should succeed with failed symbol dict"
        );
    }

    #[test]
    fn symbol_dict_iteration_budget_prevents_hang() {
        // Fuzzer-found hang: symbol dictionary with huge num_new and MQ data
        // that never produces symbols (keeps decoding height deltas without OOB).
        let mut stream = segment(0, 48, &[], 1, &page_info_payload(10, 10, 0));
        // Symbol dict with num_new = 1000, but MQ stream that loops on height deltas.
        let mut sd_payload = Vec::new();
        sd_payload.extend_from_slice(&0u16.to_be_bytes()); // flags: arithmetic, template 0
        for &(ax, ay) in nominal_at(0).iter() {
            sd_payload.push(ax as u8);
            sd_payload.push(ay as u8);
        }
        sd_payload.extend_from_slice(&0u32.to_be_bytes()); // SDNUMEXSYMS
        sd_payload.extend_from_slice(&1000u32.to_be_bytes()); // SDNUMNEWSYMS
                                                              // Append MQ data that decodes small positive deltas forever (never OOB).
                                                              // This is a pathological stream crafted to trigger the iteration budget.
        for _ in 0..20 {
            sd_payload.extend_from_slice(&[0x84, 0xC7, 0x3B, 0xFC]);
        }
        stream.extend_from_slice(&segment(1, 0, &[], 1, &sd_payload));
        let result = decode_test(&stream, &Jbig2Params { globals: None });
        // The symbol dict should fail with iteration budget exceeded.
        assert!(
            result.is_ok(),
            "page decodes with failed symbol dict (warns, not fatal)"
        );
    }

    // -----------------------------------------------------------------------
    // Audit regressions: halftone overflow, drawing budget, pixel limits,
    // Huffman lookup, REFAGG indexing, pattern-dict AT1.
    // -----------------------------------------------------------------------

    /// Decode with a chosen drawing-budget floor (`DRAW_BUDGET_FLOOR` by
    /// default), returning the output plus the decoder's (drawn, limit).
    fn decode_with_draw_floor(data: &[u8], floor: u64) -> (Result<Vec<u8>>, u64, u64) {
        let mut budget = crate::filters::DecodeBudget::new(u64::MAX);
        let mut dec = Decoder::new(&mut budget, u64::MAX);
        dec.pixels.draw_limit = floor;
        let out = dec
            .process_segments(data)
            .and_then(|()| dec.into_packed_output());
        (out, dec.pixels.drawn, dec.pixels.draw_limit)
    }

    /// Arithmetic (template 0) pattern-dictionary payload holding `patterns`
    /// side by side, encoded with the spec's A1 = (-HDPW, 0).
    fn pattern_dict_payload(patterns: &[&Bitmap]) -> Vec<u8> {
        let (hdpw, hdph) = (patterns[0].width, patterns[0].height);
        let mut pd = vec![0x00, hdpw as u8, hdph as u8];
        pd.extend_from_slice(&(patterns.len() as u32 - 1).to_be_bytes());
        let mut collective = Bitmap::new(hdpw * patterns.len(), hdph, 0).unwrap();
        for (i, pat) in patterns.iter().enumerate() {
            for y in 0..hdph {
                for x in 0..hdpw {
                    if pat.get(x as i64, y as i64) != 0 {
                        collective.set(i * hdpw + x, y, 1);
                    }
                }
            }
        }
        let at = [(-(hdpw as i64) as i8, 0i8), (-3, -1), (2, -2), (-2, -2)];
        let mut enc = MqEncoder::new();
        let mut cx = vec![0u8; 1 << 16];
        encode_generic(
            &mut enc,
            &mut cx,
            &collective,
            &GenericParams {
                template: 0,
                tpgdon: false,
                at,
                ext_at: None,
            },
        );
        pd.extend_from_slice(&enc.finish());
        pd
    }

    /// MMR halftone-region payload with an empty gray-scale stream, so every
    /// cell selects pattern 0. `flags` is OR-ed onto MMR = 1.
    fn mmr_halftone_payload(
        region: (u32, u32),
        flags: u8,
        grid: (u32, u32),
        origin: (u32, u32),
        vector: (u16, u16),
    ) -> Vec<u8> {
        let mut ht = region_info(region.0, region.1, 0, 0, 0);
        ht.push(0x01 | flags);
        ht.extend_from_slice(&grid.0.to_be_bytes()); // HGW
        ht.extend_from_slice(&grid.1.to_be_bytes()); // HGH
        ht.extend_from_slice(&origin.0.to_be_bytes()); // HGX
        ht.extend_from_slice(&origin.1.to_be_bytes()); // HGY
        ht.extend_from_slice(&vector.0.to_be_bytes()); // HRX
        ht.extend_from_slice(&vector.1.to_be_bytes()); // HRY
        ht
    }

    /// Page + pattern dictionary + immediate halftone region stream.
    fn halftone_stream(page: (u32, u32), pd: &[u8], ht: &[u8]) -> Vec<u8> {
        let mut stream = segment(0, 48, &[], 1, &page_info_payload(page.0, page.1, 0));
        stream.extend_from_slice(&segment(1, 16, &[], 1, pd));
        stream.extend_from_slice(&segment(2, 22, &[1], 1, ht));
        stream
    }

    /// Audit repro: HGH = 40000 with HRY = 0xFFFF made `m * HRY` overflow i32
    /// (a panic in debug builds) in the grid-placement loop.
    #[test]
    fn halftone_audit_overflow_repro_does_not_panic() {
        // MMR pattern dictionary: one 1x1 pattern, empty MMR data (white).
        let mut pd = vec![0x01, 1, 1];
        pd.extend_from_slice(&0u32.to_be_bytes());
        let ht = mmr_halftone_payload((4, 4), 0, (1, 40000), (0, 0), (0, 0xFFFF));
        let stream = halftone_stream((100, 100), &pd, &ht);
        let out = decode_test(&stream, &Jbig2Params { globals: None }).unwrap();
        let mut row = vec![0xFFu8; 12];
        row.push(0xF0);
        assert_eq!(out, row.repeat(100));
    }

    /// Grid coordinates must be computed exactly (i64), in both the placement
    /// loop and the skip computation. Cell m = 65536 with HRY = 0x8000 adds
    /// exactly 2^31 to HGX.
    #[test]
    fn halftone_grid_coordinates_are_exact() {
        let pd = pattern_dict_payload(&[&bitmap_from(&["##"])]);
        for skip in [0u8, 0x08] {
            // HGX = 2^31 - 128: the last cell's true x is (2^32 - 128) >> 8,
            // far right of the region. Wrapping i32 arithmetic put it at
            // x = -1, painting column 0.
            let ht = mmr_halftone_payload((4, 1), skip, (1, 65537), (0x7FFF_FF80, 0), (0, 0x8000));
            let out = decode_test(
                &halftone_stream((4, 1), &pd, &ht),
                &Jbig2Params { globals: None },
            )
            .unwrap();
            assert_eq!(
                out,
                vec![0xF0],
                "skip flag {skip:#x}: nothing lands on the page"
            );

            // HGX = -2^31: the same cell lands exactly at x = 0.
            let ht = mmr_halftone_payload((4, 1), skip, (1, 65537), (0x8000_0000, 0), (0, 0x8000));
            let out = decode_test(
                &halftone_stream((4, 1), &pd, &ht),
                &Jbig2Params { globals: None },
            )
            .unwrap();
            assert_eq!(
                out,
                vec![0x30],
                "skip flag {skip:#x}: pattern drawn at x = 0"
            );
        }
    }

    /// Audit repro: a 2048x2048 grid of 255x255 patterns over a 64x64 region
    /// took ~12 s (debug) visiting every pattern pixel, though almost every
    /// cell misses the region. Clipping makes each cell cost its overlap.
    #[test]
    fn halftone_audit_hang_repro_is_clipped() {
        let mut pd = vec![0x01, 255, 255];
        pd.extend_from_slice(&0u32.to_be_bytes());
        let ht = mmr_halftone_payload((64, 64), 0, (2048, 2048), (0, 0), (256, 0));
        let (out, drawn, _) =
            decode_with_draw_floor(&halftone_stream((64, 64), &pd, &ht), DRAW_BUDGET_FLOOR);
        assert_eq!(out.unwrap(), vec![0xFF; 512]);
        // Cells (n, m) with n, m < 64 overlap (64 - n) x (64 - m) pixels.
        assert_eq!(drawn, (64 * 65 / 2u64).pow(2));
    }

    /// Placements piled onto one spot (HRX = HRY = 0) cost cells × pattern
    /// area no matter how small the region. The cumulative drawing budget
    /// stops the region (left blank) instead of compositing 2^22 cells.
    #[test]
    fn halftone_pileup_stops_at_draw_budget() {
        let black = Bitmap::new(64, 64, 1).unwrap();
        let pd = pattern_dict_payload(&[&black]);

        // Within budget: 16 stacked cells draw the black pattern.
        let ht = mmr_halftone_payload((64, 64), 0, (4, 4), (0, 0), (0, 0));
        let (out, drawn, limit) =
            decode_with_draw_floor(&halftone_stream((64, 64), &pd, &ht), DRAW_BUDGET_FLOOR);
        assert_eq!(out.unwrap(), vec![0x00; 512]);
        assert_eq!((drawn, limit), (16 * 4096, DRAW_BUDGET_FLOOR));

        // 2048x2048 stacked cells: stopped once the floor is spent.
        let ht = mmr_halftone_payload((64, 64), 0, (2048, 2048), (0, 0), (0, 0));
        let (out, drawn, limit) =
            decode_with_draw_floor(&halftone_stream((64, 64), &pd, &ht), DRAW_BUDGET_FLOOR);
        assert_eq!(out.unwrap(), vec![0xFF; 512], "region blank, page kept");
        assert!(drawn > limit && drawn <= limit + 4096);
    }

    /// Heavily clipped halftone grids with `ENABLE_SKIP = 1` barely touch the
    /// MQ counter or `draw_clipped`, yet still scan the full grid for `HSKIP`,
    /// per-plane bitplanes, and placement. Charging full-grid traversal to the
    /// shared `region_work` allowance lets one clipped region render while
    /// stopping repeated scans before allocating `HSKIP`.
    #[test]
    fn halftone_clipped_grid_traversal_is_charged_cumulatively() {
        let p0 = bitmap_from(&["..", ".."]);
        let p1 = bitmap_from(&["#.", ".."]);
        let p2 = bitmap_from(&["#.", ".#"]);
        let p3 = bitmap_from(&["##", "##"]);
        let pd = pattern_dict_payload(&[&p0, &p1, &p2, &p3]);

        // 64x64 grid (4,096 cells, hbpp = 2, ENABLE_SKIP = 1) clipped to a 4x4
        // region: only 4 cells overlap the region (16 drawn pixels).
        let (hgw, hgh) = (64usize, 64usize);
        let mut ht = region_info(4, 4, 0, 0, 0);
        ht.push(0x08); // MMR=0, template=0, ENABLE_SKIP=1, OR, def_pixel=0
        ht.extend_from_slice(&(hgw as u32).to_be_bytes());
        ht.extend_from_slice(&(hgh as u32).to_be_bytes());
        ht.extend_from_slice(&0u32.to_be_bytes()); // HGX
        ht.extend_from_slice(&0u32.to_be_bytes()); // HGY
        ht.extend_from_slice(&(2u16 << 8).to_be_bytes()); // HRX = 2.0
        ht.extend_from_slice(&0u16.to_be_bytes()); // HRY = 0

        let mut skip = Bitmap::new(hgw, hgh, 1).unwrap();
        for m in 0..2 {
            for n in 0..2 {
                skip.set(n, m, 0);
            }
        }
        let visible_gray = [[1u32, 2], [0, 3]];
        let mut enc = MqEncoder::new();
        let mut cx = vec![0u8; 1 << 16];
        let at = [(3i8, -1i8), (-3, -1), (2, -2), (-2, -2)];
        for j in (0..2usize).rev() {
            let mut plane = Bitmap::new(hgw, hgh, 0).unwrap();
            for (m, row) in visible_gray.iter().enumerate() {
                for (n, &v) in row.iter().enumerate() {
                    let g = v ^ (v >> 1);
                    if (g >> j) & 1 == 1 {
                        plane.set(n, m, 1);
                    }
                }
            }
            encode_generic_with_skip(
                &mut enc,
                &mut cx,
                &plane,
                &GenericParams {
                    template: 0,
                    tpgdon: false,
                    at,
                    ext_at: None,
                },
                Some(&skip),
            );
        }
        ht.extend_from_slice(&enc.finish());

        let expected = packed_from(&["#.#.", "...#", "..##", "..##"]);
        // Charge per segment: (1 skip + 2 bitplanes + 1 placement) * 4,096 = 16,384.
        let single_charge = (1 + 2 + 1) * (hgw * hgh) as u64;

        // With a shared allowance sized for one clipped halftone, a single
        // region renders cleanly while repeated scans stop on the second one.
        let one_region = halftone_stream((4, 4), &pd, &ht);
        let mut budget = DecodeBudget::new(u64::MAX);
        let mut dec = Decoder::new(&mut budget, single_charge);
        dec.pixels.region_work_limit = single_charge;
        dec.process_segments(&one_region).unwrap();
        assert_eq!(dec.pixels.region_work, single_charge);
        assert_eq!(dec.pixels.drawn, 16);
        assert_eq!(dec.into_packed_output().unwrap(), expected);

        let mut repeated = one_region.clone();
        for seg_num in 3..12u32 {
            repeated.extend_from_slice(&segment(seg_num, 22, &[1], 1, &ht));
        }
        let mut budget = DecodeBudget::new(u64::MAX);
        let mut dec = Decoder::new(&mut budget, single_charge);
        dec.pixels.region_work_limit = single_charge;
        let err = dec.process_segments(&repeated).unwrap_err();
        assert!(err.to_string().contains("pixel-work budget"), "{err}");
        assert_eq!(
            dec.pixels.region_work,
            single_charge + (hgw * hgh) as u64,
            "repeated scans must halt on the second segment's skip-map charge before allocating HSKIP"
        );

        // Through the public `decode()` entry point (`region_work_limit = 2 * max_image_pixels`),
        // one region renders while 3 repeated regions — or regions split across
        // globals and the page — exceed the shared budget.
        let mut budget = DecodeBudget::new(u64::MAX);
        assert_eq!(
            decode(
                &one_region,
                &Jbig2Params { globals: None },
                single_charge,
                &mut budget,
            )
            .unwrap(),
            expected
        );
        let mut three_regions = one_region;
        three_regions.extend_from_slice(&segment(3, 22, &[1], 1, &ht));
        three_regions.extend_from_slice(&segment(4, 22, &[1], 1, &ht));
        let mut budget = DecodeBudget::new(u64::MAX);
        let err = decode(
            &three_regions,
            &Jbig2Params { globals: None },
            single_charge,
            &mut budget,
        )
        .unwrap_err();
        assert!(err.to_string().contains("pixel-work budget"), "{err}");

        let mut globals = segment(1, 16, &[], 0, &pd);
        globals.extend_from_slice(&segment(2, 20, &[1], 0, &ht));
        let mut page = segment(3, 48, &[], 1, &page_info_payload(4, 4, 0));
        page.extend_from_slice(&segment(4, 22, &[1], 1, &ht));
        page.extend_from_slice(&segment(5, 22, &[1], 1, &ht));
        let mut budget = DecodeBudget::new(u64::MAX);
        let err = decode(
            &page,
            &Jbig2Params {
                globals: Some(globals),
            },
            single_charge,
            &mut budget,
        )
        .unwrap_err();
        assert!(err.to_string().contains("pixel-work budget"), "{err}");
    }

    /// With `ENABLE_SKIP = 0`, an arithmetic halftone whose `grid_cells * hbpp`
    /// exceeds the MQ iteration budget is rejected in O(1) before any grid
    /// scan runs, so it must not spend `region_work` or trip cumulative limits
    /// for subsequent valid regions on the same page.
    #[test]
    fn halftone_no_skip_mq_precheck_does_not_charge_region_work() {
        let p0 = bitmap_from(&["..", ".."]);
        let p1 = bitmap_from(&["#.", ".."]);
        let p2 = bitmap_from(&["#.", ".#"]);
        let p3 = bitmap_from(&["##", "##"]);
        let pd = pattern_dict_payload(&[&p0, &p1, &p2, &p3]);

        // 64x64 no-skip arithmetic halftone (4,096 cells, hbpp = 2 => 8,192 MQ
        // decisions > mq_iteration_budget(0) = 1,024) with no MQ payload bytes.
        let mut empty_ht = region_info(32, 32, 0, 0, 0);
        empty_ht.push(0x00); // MMR=0, template=0, ENABLE_SKIP=0, OR, def_pixel=0
        empty_ht.extend_from_slice(&64u32.to_be_bytes()); // HGW
        empty_ht.extend_from_slice(&64u32.to_be_bytes()); // HGH
        empty_ht.extend_from_slice(&0u32.to_be_bytes()); // HGX
        empty_ht.extend_from_slice(&0u32.to_be_bytes()); // HGY
        empty_ht.extend_from_slice(&(2u16 << 8).to_be_bytes()); // HRX = 2.0
        empty_ht.extend_from_slice(&0u16.to_be_bytes()); // HRY = 0

        let max_pixels = 16_384u64; // fits 64*4*64 halftone check; region_work_limit = 32,768
        let mut single_ht = segment(0, 48, &[], 1, &page_info_payload(32, 32, 0));
        single_ht.extend_from_slice(&segment(1, 16, &[], 1, &pd));
        single_ht.extend_from_slice(&segment(2, 22, &[1], 1, &empty_ht));
        let mut budget = DecodeBudget::new(u64::MAX);
        let mut dec = Decoder::new(&mut budget, max_pixels);
        dec.process_segments(&single_ht).unwrap();
        assert_eq!(
            dec.pixels.region_work, 0,
            "O(1)-rejected no-skip arithmetic halftone must not charge region_work"
        );

        // Three rejected no-skip halftones (which would have charged 3 * 12,288
        // = 36,864 > 32,768 before the fix) followed by a valid 32x32 generic
        // region must isolate the failed halftones and render the generic region.
        let valid_bm = checker_bitmap(32, 32);
        let mut isolated = segment(0, 48, &[], 1, &page_info_payload(32, 32, 0));
        isolated.extend_from_slice(&segment(1, 16, &[], 1, &pd));
        for seg_num in 2..=4u32 {
            isolated.extend_from_slice(&segment(seg_num, 22, &[1], 1, &empty_ht));
        }
        isolated.extend_from_slice(&segment(
            5,
            38,
            &[],
            1,
            &generic_region_payload(&valid_bm, 0, false),
        ));
        let mut budget = DecodeBudget::new(u64::MAX);
        let out = decode(
            &isolated,
            &Jbig2Params { globals: None },
            max_pixels,
            &mut budget,
        )
        .expect("rejected no-skip halftones must not exhaust region_work for following region");

        let mut want = segment(0, 48, &[], 1, &page_info_payload(32, 32, 0));
        want.extend_from_slice(&segment(
            1,
            38,
            &[],
            1,
            &generic_region_payload(&valid_bm, 0, false),
        ));
        assert_eq!(
            out,
            decode_test(&want, &Jbig2Params { globals: None }).unwrap()
        );
    }

    /// With `ENABLE_SKIP = 1`, a region rejected by the post-skip MQ budget
    /// check only built the skip map: it must charge the skip scan (`hgw*hgh`)
    /// without debiting the unallocated output area or bitplanes, so repeated
    /// rejected small-grid / large-region halftones still isolate a following
    /// valid region while many repeated skip scans still exhaust the shared
    /// `region_work` allowance.
    #[test]
    fn halftone_skip_mq_rejection_charges_only_skip_scan() {
        let p0 = bitmap_from(&["..", ".."]);
        let p1 = bitmap_from(&["#.", ".."]);
        let p2 = bitmap_from(&["#.", ".#"]);
        let p3 = bitmap_from(&["##", "##"]);
        let pd = pattern_dict_payload(&[&p0, &p1, &p2, &p3]);

        // Output area = 128x128 = 16,384 (equals `max_pixels`), while the grid
        // is only 64x32 = 2,048 cells (all visible inside 128x128 at HRX=2.0).
        // With hbpp = 2 and empty MQ payload (budget = 1,024), coded_cells*hbpp
        // = 4,096 > 1,024 fails the post-skip MQ check.
        let grid_cells = 64u64 * 32;
        let max_pixels = 128u64 * 128; // region_work_limit = 32,768 = 16 * 2,048
        let mut rejected_ht = region_info(128, 128, 0, 0, 0);
        rejected_ht.push(0x08); // MMR=0, template=0, ENABLE_SKIP=1, OR, def_pixel=0
        rejected_ht.extend_from_slice(&64u32.to_be_bytes()); // HGW
        rejected_ht.extend_from_slice(&32u32.to_be_bytes()); // HGH
        rejected_ht.extend_from_slice(&0u32.to_be_bytes()); // HGX
        rejected_ht.extend_from_slice(&0u32.to_be_bytes()); // HGY
        rejected_ht.extend_from_slice(&(2u16 << 8).to_be_bytes()); // HRX = 2.0
        rejected_ht.extend_from_slice(&0u16.to_be_bytes()); // HRY = 0

        // Two rejected skip-enabled regions charge exactly 2 * 2,048 = 4,096
        // (skip scans only, NOT 2 * 16,384 = 32,768 output area).
        let mut two_rejected = segment(0, 48, &[], 1, &page_info_payload(128, 128, 0));
        two_rejected.extend_from_slice(&segment(1, 16, &[], 1, &pd));
        two_rejected.extend_from_slice(&segment(2, 22, &[1], 1, &rejected_ht));
        two_rejected.extend_from_slice(&segment(3, 22, &[1], 1, &rejected_ht));
        let mut budget = DecodeBudget::new(u64::MAX);
        let mut dec = Decoder::new(&mut budget, max_pixels);
        dec.process_segments(&two_rejected).unwrap();
        assert_eq!(
            dec.pixels.region_work,
            2 * grid_cells,
            "rejected skip-enabled halftones must charge only their skip scans"
        );

        // Following valid 32x32 generic region renders cleanly instead of
        // failing with cumulative budget exhaustion.
        let valid_bm = checker_bitmap(32, 32);
        let mut with_valid = two_rejected;
        with_valid.extend_from_slice(&segment(
            4,
            38,
            &[],
            1,
            &generic_region_payload(&valid_bm, 0, false),
        ));
        let mut budget = DecodeBudget::new(u64::MAX);
        let out = decode(
            &with_valid,
            &Jbig2Params { globals: None },
            max_pixels,
            &mut budget,
        )
        .expect("two rejected skip-enabled halftones must leave budget for a valid region");
        let mut want = segment(0, 48, &[], 1, &page_info_payload(128, 128, 0));
        want.extend_from_slice(&segment(
            1,
            38,
            &[],
            1,
            &generic_region_payload(&valid_bm, 0, false),
        ));
        assert_eq!(
            out,
            decode_test(&want, &Jbig2Params { globals: None }).unwrap()
        );

        // Skip scans still count cumulatively: 16 * 2,048 == 32,768 fits, while
        // the 17th halts immediately on cumulative pixel-work budget exhaustion
        // without scanning segments 18..30.
        let mut many_rejected = segment(0, 48, &[], 1, &page_info_payload(128, 128, 0));
        many_rejected.extend_from_slice(&segment(1, 16, &[], 1, &pd));
        for seg_num in 2..32u32 {
            many_rejected.extend_from_slice(&segment(seg_num, 22, &[1], 1, &rejected_ht));
        }
        let mut budget = DecodeBudget::new(u64::MAX);
        let mut dec = Decoder::new(&mut budget, max_pixels);
        let err = dec.process_segments(&many_rejected).unwrap_err();
        assert!(err.to_string().contains("pixel-work budget"), "{err}");
        assert_eq!(
            dec.pixels.region_work,
            17 * grid_cells,
            "repeated rejected skip scans must still count and halt at segment 17"
        );
    }

    /// The text-region placement loop shares the budget: with no floor it is
    /// DRAW_BUDGET_FACTOR passes over the largest page/region (8x8 here).
    #[test]
    fn text_region_pileup_stops_at_draw_budget() {
        let sym = Bitmap::new(8, 8, 1).unwrap();
        let dict = symbol_dict_payload(&[&sym]);
        let stream = |n: usize| {
            // First instance at S = 0, then IDS = -7 undoes the advance.
            let placements: Vec<(usize, i64)> =
                (0..n).map(|i| (0, if i == 0 { 0 } else { -7 })).collect();
            let mut s = segment(0, 48, &[], 1, &page_info_payload(8, 8, 0));
            s.extend_from_slice(&segment(1, 0, &[], 1, &dict));
            s.extend_from_slice(&segment(
                2,
                6,
                &[1],
                1,
                &text_region_payload(8, 8, 1, &placements),
            ));
            s
        };
        let limit = 64 * DRAW_BUDGET_FACTOR;
        let (out, drawn, got_limit) = decode_with_draw_floor(&stream(64), 0);
        assert_eq!(out.unwrap(), vec![0x00; 8]);
        assert_eq!((drawn, got_limit), (limit, limit));

        let (out, drawn, _) = decode_with_draw_floor(&stream(65), 0);
        assert_eq!(out.unwrap(), vec![0xFF; 8], "region blank, page kept");
        assert_eq!(drawn, limit + 64);
    }

    /// The clipped compositor must match the per-pixel loop it replaced for
    /// every operator and any placement, on or off the destination.
    #[test]
    fn draw_clipped_matches_per_pixel_reference() {
        let mut seed = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let random_bitmap = |w: usize, h: usize, next: &mut dyn FnMut(u64) -> u64| {
            let mut bm = Bitmap::new(w, h, 0).unwrap();
            for y in 0..h {
                for x in 0..w {
                    bm.set(x, y, next(2) as u8);
                }
            }
            bm
        };
        for _ in 0..2000 {
            let (dw, dh) = (1 + next(12) as usize, 1 + next(12) as usize);
            let (sw, sh) = (1 + next(12) as usize, 1 + next(12) as usize);
            let dst = random_bitmap(dw, dh, &mut next);
            let src = random_bitmap(sw, sh, &mut next);
            let x0 = next(40) as i64 - 20;
            let y0 = next(40) as i64 - 20;
            let op = next(5) as u8;

            let mut want = dst.clone();
            for sy in 0..sh as i64 {
                for sx in 0..sw as i64 {
                    let (px, py) = (x0 + sx, y0 + sy);
                    if px < 0 || py < 0 || px >= dw as i64 || py >= dh as i64 {
                        continue;
                    }
                    let s = src.get(sx, sy);
                    let d = want.get(px, py);
                    let v = match op {
                        0 => d | s,
                        1 => d & s,
                        2 => d ^ s,
                        3 => 1 ^ (d ^ s),
                        _ => s,
                    };
                    want.set(px as usize, py as usize, v);
                }
            }
            let mut got = dst.clone();
            let mut pixels = PixelLimits::new(u64::MAX);
            draw_clipped(&mut got, &src, x0, y0, op, &mut pixels).unwrap();
            assert_eq!(got, want, "{sw}x{sh} at ({x0},{y0}) on {dw}x{dh}, op {op}");
            let overlap = |a: i64, len: usize, max: usize| {
                (a + len as i64)
                    .min(max as i64)
                    .saturating_sub(a.max(0))
                    .max(0) as u64
            };
            assert_eq!(pixels.drawn, overlap(x0, sw, dw) * overlap(y0, sh, dh));
        }
    }

    /// `ParseLimits::max_image_pixels` caps the page, every region and the
    /// halftone grid (the u32-per-cell gray image was up to 1 GiB before).
    #[test]
    fn max_image_pixels_bounds_page_regions_and_grid() {
        let pd = pattern_dict_payload(&[&bitmap_from(&["#"])]);
        // A 200x100 grid at 1-pixel spacing blackens the 100x100 page.
        let ht = mmr_halftone_payload((100, 100), 0, (200, 100), (0, 0), (256, 0));
        let stream = halftone_stream((100, 100), &pd, &ht);
        let decode_limited = |data: &[u8], max_pixels: u64| {
            let mut budget = crate::filters::DecodeBudget::new(u64::MAX);
            decode(
                data,
                &Jbig2Params { globals: None },
                max_pixels,
                &mut budget,
            )
        };
        let black_page = [0u8; 13].repeat(100);
        assert_eq!(decode_limited(&stream, u64::MAX).unwrap(), black_page);
        // 20,000 grid cells > 10,000: the region is refused, the page kept.
        let mut white_row = vec![0xFFu8; 12];
        white_row.push(0xF0);
        assert_eq!(
            decode_limited(&stream, 10_000).unwrap(),
            white_row.repeat(100)
        );
        // A page above the limit is a hard error, as for oversized JPEGs.
        assert!(decode_limited(&stream, 9_999).is_err());
        // The grid's gray values take four bytes per cell: 20,000 cells cost
        // as much as an 80,000-pixel bitmap.
        assert_eq!(
            decode_limited(&stream, 79_999).unwrap(),
            white_row.repeat(100)
        );
        assert_eq!(decode_limited(&stream, 80_000).unwrap(), black_page);

        // A region above the limit is refused on its own.
        let mut region = mmr_halftone_payload((101, 100), 0, (1, 1), (0, 0), (0, 0));
        region[0..4].copy_from_slice(&101u32.to_be_bytes());
        let stream = halftone_stream((100, 100), &pd, &region);
        assert_eq!(
            decode_limited(&stream, 10_000).unwrap(),
            white_row.repeat(100)
        );

        // The limit arrives from ParseLimits through the filter layer.
        let mut dict = PdfDict::new();
        dict.insert(
            zpdf_core::PdfName::new("Filter"),
            PdfObject::Name(zpdf_core::PdfName::new("JBIG2Decode")),
        );
        let limits = zpdf_core::ParseLimits {
            max_image_pixels: 9_999,
            ..Default::default()
        };
        let stream = halftone_stream((100, 100), &pd, &ht);
        assert!(crate::filters::decode_stream_with_limits(&stream, &dict, &limits).is_err());
        assert!(crate::filters::decode_stream_with_limits(
            &stream,
            &dict,
            &zpdf_core::ParseLimits::default()
        )
        .is_ok());
    }

    /// A1 for a 128-pixel-wide pattern dictionary is (-128, 0). The old clamp
    /// `-(hdpw).min(127)` produced -127, desynchronising the context.
    #[test]
    fn pattern_dict_at1_reaches_minus_128() {
        let mut seed = 0x1234_5678u32;
        let mut patterns = Vec::new();
        for _ in 0..2 {
            let mut p = Bitmap::new(128, 6, 0).unwrap();
            for y in 0..6 {
                for x in 0..128 {
                    seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    p.set(x, y, ((seed >> 16) & 1) as u8);
                }
            }
            patterns.push(p);
        }
        let refs: Vec<&Bitmap> = patterns.iter().collect();
        let payload = pattern_dict_payload(&refs);
        let mut budget = crate::filters::DecodeBudget::new(u64::MAX);
        let mut dec = Decoder::new(&mut budget, u64::MAX);
        let pd = dec.decode_pattern_dict(&payload).unwrap();
        assert_eq!(pd.patterns.len(), 2);
        for (got, want) in pd.patterns.iter().zip(&patterns) {
            assert_eq!(got.as_ref(), want);
        }
    }

    /// The pre-index HUFFDEC: scan every line at every prefix length.
    fn huff_decode_linear(tab: &HuffTable, codes: &[u64], br: &mut BitReader) -> Option<i64> {
        let max_len = tab.lines.iter().map(|l| l.prefix_len).max().unwrap_or(0) as u32;
        let mut len = 0u32;
        let mut code = 0u64;
        while len <= max_len + 1 {
            code = (code << 1) | br.read_bit() as u64;
            len += 1;
            for (i, l) in tab.lines.iter().enumerate() {
                if l.prefix_len as u32 == len && codes[i] == code {
                    if l.is_oob {
                        return None;
                    }
                    let mag = br.read_bits(l.range_len as u32) as i64;
                    return Some(if l.is_lower {
                        l.range_low as i64 - mag
                    } else {
                        l.range_low as i64 + mag
                    });
                }
            }
        }
        None
    }

    /// The per-length index must decode exactly like the linear scan —
    /// values, OOBs and bits consumed — on arbitrary tables, including
    /// incomplete, over-subscribed and unused-line ones, over random bits.
    #[test]
    fn huff_index_matches_linear_scan() {
        let mut seed = 0xD1B5_4A32_D192_ED03u64;
        let mut next = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        for _ in 0..500 {
            let n_lines = 1 + next(48) as usize;
            let lines: Vec<HuffLine> = (0..n_lines)
                .map(|_| {
                    let prefix_len = next(10) as u8;
                    let range_len = next(6) as u8;
                    let low = next(2000) as i32 - 1000;
                    match next(10) {
                        0 => HuffLine::oob(prefix_len),
                        1 | 2 => HuffLine::lower(prefix_len, range_len, low),
                        _ => HuffLine::normal(prefix_len, range_len, low),
                    }
                })
                .collect();
            let tab = HuffTable::build(lines).unwrap();
            let codes = assign_codes(&tab.lines);
            let data: Vec<u8> = (0..48).map(|_| next(256) as u8).collect();
            let (mut fast, mut slow) = (BitReader::new(&data), BitReader::new(&data));
            for _ in 0..64 {
                assert_eq!(
                    tab.decode(&mut fast),
                    huff_decode_linear(&tab, &codes, &mut slow)
                );
                assert_eq!(fast.pos, slow.pos);
            }
        }
    }

    /// A complete code with 32-bit prefixes (lengths 1..=31 once, 32 twice)
    /// drove the u32 B.3 arithmetic past 2^32: a debug-build overflow panic
    /// on a valid custom table. Its longest codes must round-trip.
    #[test]
    fn huff_table_with_32_bit_prefixes_builds_and_decodes() {
        let mut lines: Vec<HuffLine> = (1..=31)
            .map(|len| HuffLine::normal(len, 0, len as i32))
            .collect();
        lines.push(HuffLine::normal(32, 0, 100));
        lines.push(HuffLine::normal(32, 2, 200));
        let tab = HuffTable::build(lines).unwrap();
        let samples = [Some(1), Some(31), Some(100), Some(203), Some(17)];
        let mut bw = BitWriter::new();
        for v in &samples {
            huff_encode(&mut bw, &tab, *v);
        }
        let data = bw.finish();
        let mut br = BitReader::new(&data);
        for v in &samples {
            assert_eq!(tab.decode(&mut br), *v);
        }
    }

    #[test]
    fn retained_bitmap_budget_is_cumulative() {
        let mut limits = PixelLimits::new(1024);
        let cap = limits.retained_limit;
        limits.retain(cap, "test").unwrap();
        assert!(limits.retain(1, "test").is_err());
    }

    fn checker_bitmap(w: usize, h: usize) -> Bitmap {
        let mut bm = Bitmap::new(w, h, 0).unwrap();
        for y in 0..h {
            for x in 0..w {
                if (x + y) % 3 == 0 {
                    bm.set(x, y, 1);
                }
            }
        }
        bm
    }

    /// Stored (intermediate) regions are charged as they are kept, so a run of
    /// individually small segments still hits the cumulative budget.
    #[test]
    fn intermediate_regions_are_charged_cumulatively() {
        let bm = checker_bitmap(32, 32);
        let cost = 32 * 32 + RETAINED_BITMAP_OVERHEAD;
        let mut stream = segment(0, 48, &[], 1, &page_info_payload(32, 32, 0));
        for n in 1..=3 {
            stream.extend(segment(
                n,
                36,
                &[],
                1,
                &generic_region_payload(&bm, 0, false),
            ));
        }
        let mut budget = crate::filters::DecodeBudget::new(u64::MAX);
        let mut dec = Decoder::new(&mut budget, 1 << 20);
        dec.pixels.retained_limit = 3 * cost;
        dec.process_segments(&stream).unwrap();
        assert_eq!(dec.pixels.retained, 3 * cost);

        let fourth = segment(4, 36, &[], 1, &generic_region_payload(&bm, 0, false));
        let e = dec.process_segments(&fourth).unwrap_err();
        assert!(e.to_string().contains("budget"), "{e}");
    }

    #[test]
    fn malformed_intermediate_geometry_preserves_later_regions() {
        let art = ["#...##.."];
        let valid = generic_region_payload(&bitmap_from(&art), 0, false);
        for kind in [4, 20, 36, 40] {
            let mut stream = segment(0, 48, &[], 1, &page_info_payload(8, 1, 0));
            // The padded height would cost 800 MB, but the geometry is invalid.
            let invalid = region_info(1, 100_000_000, 0, 0, 0);
            stream.extend(segment(1, kind, &[], 1, &invalid));
            stream.extend(segment(2, 38, &[], 1, &valid));

            let mut budget = DecodeBudget::new(u64::MAX);
            let mut dec = Decoder::new(&mut budget, 100_000_000);
            dec.process_segments(&stream).unwrap();
            assert_eq!(dec.pixels.retained, 0);
            assert_eq!(
                dec.into_packed_output().unwrap(),
                packed_from(&art),
                "type {kind}"
            );
        }
    }

    /// The budget is checked before a stored region is decoded: a segment
    /// that cannot fit is refused even if its body would not decode at all.
    #[test]
    fn intermediate_region_is_refused_before_allocation() {
        let mut payload = region_info(64, 64, 0, 0, 0);
        payload.push(0); // flags; the rest of the body is missing
        for kind in [4, 20, 36, 40] {
            let stream = segment(1, kind, &[], 1, &payload);
            let mut budget = DecodeBudget::new(u64::MAX);
            let mut dec = Decoder::new(&mut budget, 1 << 20);
            dec.pixels.retained_limit = 1024;
            let e = dec.process_segments(&stream).unwrap_err();
            assert!(e.to_string().contains("would exceed"), "type {kind}: {e}");
            assert_eq!(dec.pixels.region_work, 0);
        }
    }

    #[test]
    fn narrow_intermediate_region_reserves_and_retains_padded_rows() {
        let bm = checker_bitmap(1, 1024);
        let stream = segment(1, 36, &[], 1, &generic_region_payload(&bm, 0, false));
        let mut budget = crate::filters::DecodeBudget::new(u64::MAX);
        let mut dec = Decoder::new(&mut budget, 1024);

        dec.pixels.retained_limit = 2048;
        let e = dec.process_segments(&stream).unwrap_err();
        assert!(
            e.to_string().contains("retained intermediate region"),
            "{e}"
        );
        assert_eq!(dec.pixels.region_work, 0);

        dec.pixels.retained_limit = 8192 + RETAINED_BITMAP_OVERHEAD;
        dec.process_segments(&stream).unwrap();
        assert_eq!(dec.pixels.retained, dec.pixels.retained_limit);
        assert_eq!(dec.pixels.region_work, 1024 + 1024); // pixels + rows
    }

    #[test]
    fn narrow_symbols_reserve_each_padded_bitmap_before_export() {
        let sym = checker_bitmap(1, 128);
        let cost = 2 * (128 * 8 + RETAINED_BITMAP_OVERHEAD);
        let slots = 2 * std::mem::size_of::<Rc<Bitmap>>() as u64;
        for payload in [
            symbol_dict_payload(&[&sym, &sym]),
            huff_symbol_dict_payload(&[1, 1], 128, &[0xff; 16]), // 128 white MMR rows
        ] {
            let stream = segment(1, 0, &[], 1, &payload);
            let mut budget = crate::filters::DecodeBudget::new(u64::MAX);
            let mut dec = Decoder::new(&mut budget, 256);
            // Refuse the dictionary locally if either the bitmaps or the
            // exported pointer slots do not fit. A retry must pay in full.
            for limit in [cost - 1, cost, cost + slots - 1] {
                dec.pixels.retained_limit = limit;
                dec.process_segments(&stream).unwrap();
                assert!(dec.symbol_dicts[&1].is_none());
                assert_eq!(dec.pixels.retained, 0);
                assert!(dec.pixels.charged.is_empty());
            }

            dec.pixels.retained_limit = cost + slots;
            dec.process_segments(&stream).unwrap();
            assert_eq!(dec.pixels.retained, cost + slots);
        }
    }

    #[test]
    fn narrow_symbol_and_retained_contexts_are_admitted_together() {
        let sym = checker_bitmap(1, 128);
        let mut payload = symbol_dict_payload(&[&sym]);
        payload[..2].copy_from_slice(&0x200u16.to_be_bytes()); // SDCTXRETAINED
        let stream = segment(1, 0, &[], 1, &payload);
        let mut budget = crate::filters::DecodeBudget::new(u64::MAX);
        let mut dec = Decoder::new(&mut budget, 256);
        let bitmap = 128 * 8 + RETAINED_BITMAP_OVERHEAD;
        let contexts = (1 << gb_context_bits(0)) + (1 << gr_context_bits(0));
        let cost = bitmap + std::mem::size_of::<Rc<Bitmap>>() as u64 + contexts;

        dec.pixels.retained_limit = cost - 1;
        dec.process_segments(&stream).unwrap();
        assert!(dec.symbol_dicts[&1].is_none());
        assert!(!dec.symbol_contexts.contains_key(&1));
        assert_eq!(dec.pixels.retained, 0);
        assert!(dec.pixels.charged.is_empty());

        dec.pixels.retained_limit = cost;
        dec.process_segments(&stream).unwrap();
        assert_eq!(dec.symbol_dicts[&1].as_ref().unwrap()[0].as_ref(), &sym);
        assert!(dec.symbol_contexts.contains_key(&1));
        assert_eq!(dec.pixels.retained, cost);
    }

    #[test]
    fn narrow_patterns_reserve_both_slices_and_collective_bitmap() {
        let pat = checker_bitmap(1, 128);
        let stream = segment(1, 16, &[], 1, &pattern_dict_payload(&[&pat, &pat]));
        let mut budget = crate::filters::DecodeBudget::new(u64::MAX);
        let mut dec = Decoder::new(&mut budget, 256);
        // Both 1-pixel slices and the 2-pixel collective use one word per row.
        let cost = 128 * 8 + RETAINED_BITMAP_OVERHEAD;
        let slots = 2 * std::mem::size_of::<Rc<Bitmap>>() as u64;
        dec.pixels.retained_limit = 3 * cost + slots - 1;
        dec.process_segments(&stream).unwrap();
        assert!(dec.pattern_dicts[&1].is_none());
        assert_eq!(dec.pixels.retained, 0);

        dec.pixels.retained_limit = 3 * cost + slots;
        dec.process_segments(&stream).unwrap();
        assert_eq!(dec.pixels.retained, 2 * cost + slots);
    }

    #[test]
    fn pattern_slots_over_budget_do_not_abort_the_page() {
        let pat = checker_bitmap(1, 1);
        let art = ["#.##...."];
        let mut stream = segment(0, 48, &[], 1, &page_info_payload(8, 1, 0));
        stream.extend(segment(1, 16, &[], 1, &pattern_dict_payload(&[&pat; 64])));
        let valid = generic_region_payload(&bitmap_from(&art), 0, false);
        stream.extend(segment(2, 38, &[], 1, &valid));
        let mut budget = DecodeBudget::new(u64::MAX);
        let mut dec = Decoder::new(&mut budget, 256);
        dec.pixels.retained_limit = 4800;
        dec.process_segments(&stream).unwrap();
        assert!(dec.pattern_dicts[&1].is_none());
        assert_eq!(dec.pixels.retained, 0);
        assert!(dec.pixels.charged.is_empty());
        assert_eq!(dec.into_packed_output().unwrap(), packed_from(&art));
    }

    /// Arithmetic symbol dictionary that imports `n` symbols and re-exports
    /// all of them without coding new ones.
    fn reexport_dict_payload(n: usize) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&0u16.to_be_bytes()); // flags: arithmetic, template 0
        for &(ax, ay) in nominal_at(0).iter() {
            p.push(ax as u8);
            p.push(ay as u8);
        }
        p.extend_from_slice(&(n as u32).to_be_bytes()); // SDNUMEXSYMS
        p.extend_from_slice(&0u32.to_be_bytes()); // SDNUMNEWSYMS
        let mut enc = MqEncoder::new();
        let mut iaex = vec![0u8; INT_CTX_SIZE];
        encode_int(&mut enc, &mut iaex, Some(0));
        encode_int(&mut enc, &mut iaex, Some(n as i64));
        p.extend_from_slice(&enc.finish());
        p
    }

    #[test]
    fn imported_symbol_limit_precedes_pointer_growth() {
        let first = Rc::new(checker_bitmap(1, 1));
        let second = Rc::new(checker_bitmap(1, 1));
        let mut budget = crate::filters::DecodeBudget::new(u64::MAX);
        let mut decoder = Decoder::new(&mut budget, 16);
        decoder
            .symbol_dicts
            .insert(1, Some(vec![Rc::clone(&first)]));
        decoder
            .symbol_dicts
            .insert(2, Some(vec![Rc::clone(&second)]));
        let header = SegmentHeader {
            number: 3,
            seg_type: 0,
            referred: vec![1, 2, 1],
            page: 1,
            data_length: 0,
        };
        let owners = Rc::strong_count(&first);
        assert!(decoder.imported_symbols(&header, 2).is_err());
        assert_eq!(Rc::strong_count(&first), owners);
        let imported = decoder.imported_symbols(&header, 3).unwrap();
        assert_eq!(imported.len(), 3);
        assert!(Rc::ptr_eq(&imported[0], &first));
        assert!(Rc::ptr_eq(&imported[1], &second));
        assert!(Rc::ptr_eq(&imported[2], &first));
    }

    #[test]
    fn shared_bitmap_slots_are_charged_per_occurrence() {
        let bm = Rc::new(checker_bitmap(1, 1));
        let entries = [Rc::clone(&bm), bm];
        let slots = std::mem::size_of_val(&entries) as u64;
        let mut limits = PixelLimits::new(1);
        limits.retained_limit = 8 + RETAINED_BITMAP_OVERHEAD + slots;
        limits
            .retain_shared(&entries, 0, "symbol dictionary")
            .unwrap();
        assert_eq!(limits.retained, limits.retained_limit);
        assert_eq!(limits.charged.len(), 1);
    }

    /// A symbol re-exported by a second dictionary shares the first one's
    /// bitmap: only the second list's pointer slots are charged again.
    #[test]
    fn reexported_symbols_are_charged_once() {
        let (a, b) = (checker_bitmap(8, 8), checker_bitmap(8, 8));
        let mut budget = crate::filters::DecodeBudget::new(u64::MAX);
        let mut dec = Decoder::new(&mut budget, 1 << 20);
        dec.process_segments(&segment(1, 0, &[], 1, &symbol_dict_payload(&[&a, &b])))
            .unwrap();
        let slot = std::mem::size_of::<Rc<Bitmap>>() as u64;
        let first = 2 * (slot + 64 + RETAINED_BITMAP_OVERHEAD);
        assert_eq!(dec.pixels.retained, first);

        dec.process_segments(&segment(2, 0, &[1], 1, &reexport_dict_payload(2)))
            .unwrap();
        assert_eq!(dec.symbol_dicts[&2].as_ref().map(Vec::len), Some(2));
        assert_eq!(dec.pixels.retained, first + 2 * slot);
    }

    /// Symbol-ID tables hold one line per symbol. The linear scan (plus a
    /// per-call max-length pass) cost O(lines) per bit; 2^16 symbols × 10^5
    /// IDs was ~10^11 steps. The index makes each bit one lookup.
    #[test]
    fn huff_symbol_id_table_decodes_quickly() {
        let n = 1usize << 16;
        let tab =
            HuffTable::build((0..n).map(|i| HuffLine::normal(16, 0, i as i32)).collect()).unwrap();
        // A complete 16-bit code: line i's code is i.
        let ids: Vec<u32> = (0..100_000u32)
            .map(|i| i.wrapping_mul(40_503) % n as u32)
            .collect();
        let mut bw = BitWriter::new();
        for &id in &ids {
            bw.write_bits(id, 16);
        }
        let data = bw.finish();
        let mut br = BitReader::new(&data);
        for &id in &ids {
            assert_eq!(tab.decode(&mut br), Some(id as i64));
        }
    }

    /// REFAGG symbols may refer to symbols decoded earlier in the same
    /// dictionary (IDs past the input symbols), both as a single refinement
    /// reference and as aggregate instances. Covers the incremental
    /// input ++ new list that replaced the per-symbol rebuild.
    #[test]
    fn symbol_dict_refagg_refers_to_new_symbols() {
        let a = bitmap_from(&["####", "#..#", "#..#", "####"]);
        let t1 = bitmap_from(&["####", "#..#", "#.##", "####"]);
        let t2 = bitmap_from(&["####", "##.#", "#.##", "####"]);

        // flags: SDREFAGG = 1, SDRTEMPLATE = 1 (no refinement AT bytes).
        let mut p = Vec::new();
        p.extend_from_slice(&(0x0002u16 | (1 << 12)).to_be_bytes());
        for &(ax, ay) in nominal_at(0).iter() {
            p.push(ax as u8);
            p.push(ay as u8);
        }
        p.extend_from_slice(&3u32.to_be_bytes()); // SDNUMEXSYMS
        p.extend_from_slice(&3u32.to_be_bytes()); // SDNUMNEWSYMS

        let code_len = ceil_log2(4).max(1); // 1 input + 3 new symbols
        let mut enc = MqEncoder::new();
        let mut cx_gr = vec![0u8; 1 << 13];
        let mut iadh = vec![0u8; INT_CTX_SIZE];
        let mut iadw = vec![0u8; INT_CTX_SIZE];
        let mut iaex = vec![0u8; INT_CTX_SIZE];
        let mut iaai = vec![0u8; INT_CTX_SIZE];
        let mut iardx = vec![0u8; INT_CTX_SIZE];
        let mut iardy = vec![0u8; INT_CTX_SIZE];
        let mut iadt = vec![0u8; INT_CTX_SIZE];
        let mut iafs = vec![0u8; INT_CTX_SIZE];
        let mut iads = vec![0u8; INT_CTX_SIZE];
        let mut iari = vec![0u8; INT_CTX_SIZE];
        let mut iaid = vec![0u8; 1usize << (code_len + 1)];
        let refine = |enc: &mut MqEncoder, cx: &mut [u8], target: &Bitmap, refr: &Bitmap| {
            let params = RefinementParams {
                template: 1,
                tpgron: false,
                at: nominal_refine_at(),
                dx: 0,
                dy: 0,
            };
            encode_refinement(enc, cx, target, refr, &params);
        };

        encode_int(&mut enc, &mut iadh, Some(4)); // one height class of 4
                                                  // New symbol 1 (ID 1): t1, refined from input symbol A (ID 0).
        encode_int(&mut enc, &mut iadw, Some(4));
        encode_int(&mut enc, &mut iaai, Some(1));
        encode_iaid(&mut enc, &mut iaid, code_len, 0);
        encode_int(&mut enc, &mut iardx, Some(0));
        encode_int(&mut enc, &mut iardy, Some(0));
        refine(&mut enc, &mut cx_gr, &t1, &a);
        // New symbol 2 (ID 2): t2, refined from new symbol 1 (ID 1).
        encode_int(&mut enc, &mut iadw, Some(0));
        encode_int(&mut enc, &mut iaai, Some(1));
        encode_iaid(&mut enc, &mut iaid, code_len, 1);
        encode_int(&mut enc, &mut iardx, Some(0));
        encode_int(&mut enc, &mut iardy, Some(0));
        refine(&mut enc, &mut cx_gr, &t2, &t1);
        // New symbol 3 (8x4): aggregate of A (ID 0) at S = 0 and new symbol
        // 2 (ID 2) at S = 4, no per-instance refinement.
        encode_int(&mut enc, &mut iadw, Some(4));
        encode_int(&mut enc, &mut iaai, Some(2));
        encode_int(&mut enc, &mut iadt, Some(0)); // STRIPT
        encode_int(&mut enc, &mut iadt, Some(0)); // strip DT
        encode_int(&mut enc, &mut iafs, Some(0)); // first S
        encode_iaid(&mut enc, &mut iaid, code_len, 0);
        encode_int(&mut enc, &mut iari, Some(0));
        encode_int(&mut enc, &mut iads, Some(1)); // S = 0 + 3 + 1
        encode_iaid(&mut enc, &mut iaid, code_len, 2);
        encode_int(&mut enc, &mut iari, Some(0));
        encode_int(&mut enc, &mut iads, None); // OOB ends the strip
        encode_int(&mut enc, &mut iadw, None); // OOB ends the height class
        encode_int(&mut enc, &mut iaex, Some(1)); // skip the input symbol
        encode_int(&mut enc, &mut iaex, Some(3)); // export the three new ones
        p.extend_from_slice(&enc.finish());

        // Page: exported symbol 1 (t2) at S = 0, symbol 2 (A | t2) at S = 4.
        let mut stream = segment(0, 48, &[], 1, &page_info_payload(12, 4, 0));
        stream.extend_from_slice(&segment(1, 0, &[], 1, &symbol_dict_payload(&[&a])));
        stream.extend_from_slice(&segment(2, 0, &[1], 1, &p));
        stream.extend_from_slice(&segment(
            3,
            6,
            &[2],
            1,
            &text_region_payload(12, 4, 3, &[(1, 0), (2, 1)]),
        ));
        let out = decode_test(&stream, &Jbig2Params { globals: None }).unwrap();
        assert_eq!(
            out,
            packed_from(&[
                "############",
                "##.##..###.#",
                "#.###..##.##",
                "############"
            ])
        );
    }

    #[test]
    fn pixel_limits_cap_and_budget() {
        let mut px = PixelLimits::new(1_000);
        assert_eq!(px.max_pixels, 1_000);
        assert!(px.check(10, 100, "bitmap").is_ok());
        assert!(px.check(10, 101, "bitmap").is_err());
        assert!(px.check(usize::MAX, 2, "bitmap").is_err());
        assert_eq!(PixelLimits::new(u64::MAX).max_pixels, MAX_BITMAP_PIXELS);

        assert_eq!(px.draw_limit, DRAW_BUDGET_FLOOR);
        px.cover(10); // below the floor: no change
        assert_eq!(px.draw_limit, DRAW_BUDGET_FLOOR);
        px.cover(1 << 22);
        assert_eq!(px.draw_limit, (1 << 22) * DRAW_BUDGET_FACTOR);
        assert!(px.charge(1 << 28).is_ok());
        assert!(px.charge(1).is_err());
        assert!(px.charge(0).is_err(), "a spent budget stays spent");
    }

    /// Cross-check a synthetic JBIG2 stream against `hayro-jbig2` (non-strict)
    /// and verify byte-identical packed PDF-polarity output with `zpdf`.
    fn assert_matches_hayro_oracle(stream: &[u8], zpdf_out: &[u8]) {
        let settings = hayro_jbig2::DecodeSettings::default();
        let page = hayro_jbig2::Page::new_embedded(stream, None, &settings)
            .expect("hayro-jbig2 should parse synthetic stream");
        let bitmap = page
            .decode()
            .expect("hayro-jbig2 should decode synthetic stream");
        let width = bitmap.width() as usize;
        let height = bitmap.height() as usize;
        let stride = width.div_ceil(8);
        let mut hayro_packed = vec![0xFFu8; stride * height];
        for (y, row) in bitmap.rows().enumerate() {
            for x in 0..width {
                let black = ((row[x / 32] >> (31 - (x % 32))) & 1) != 0;
                if black {
                    // PDF 1-bpc polarity: black = 0 bit.
                    hayro_packed[y * stride + x / 8] &= !(1 << (7 - (x % 8)));
                }
            }
        }
        assert_eq!(
            zpdf_out, hayro_packed,
            "zpdf output diverged from hayro-jbig2 oracle"
        );
    }

    #[test]
    fn unknown_length_immediate_generic_region_arith_and_mmr() {
        // Issue #171 item 1: immediate generic region (type 38) with data_length = 0xFFFFFFFF
        // (T.88 7.2.7 & 7.4.6.4), terminated by 0xFF 0xAC (arithmetic) or 0x00 0x00 (MMR)
        // plus a 4-byte actual row count, followed by another segment on the same page.
        let top = bitmap_from(&["##..##..", ".##..##.", "..##..##", "#..##..#"]);
        let bot = bitmap_from(&["........", "########"]);

        // Build arithmetic immediate generic region declaring height 10, actual row_count = 4.
        let mut payload = region_info(8, 10, 0, 0, 0);
        payload.push(0x00); // arithmetic, template 0
        let at = nominal_at(0);
        for &(ax, ay) in &at {
            payload.push(ax as u8);
            payload.push(ay as u8);
        }
        let mut enc = MqEncoder::new();
        let mut cx = vec![0u8; 1 << 16];
        encode_generic(
            &mut enc,
            &mut cx,
            &top,
            &GenericParams {
                template: 0,
                tpgdon: false,
                at,
                ext_at: None,
            },
        );
        payload.extend_from_slice(&enc.finish()); // already ends with 0xFF 0xAC
        payload.extend_from_slice(&4u32.to_be_bytes()); // actual row count

        // Build segment header with 0xFFFFFFFF data length + raw payload.
        let mut seg1 = segment(1, 38, &[], 1, &[]);
        let hdr_len = seg1.len();
        seg1[hdr_len - 4..].copy_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
        seg1.extend_from_slice(&payload);

        // Trailing known-length generic region at y=4 proves the scanner consumed exact bytes.
        let mut payload2 = region_info(8, 2, 0, 4, 0);
        payload2.push(0x00);
        for &(ax, ay) in &at {
            payload2.push(ax as u8);
            payload2.push(ay as u8);
        }
        let mut enc2 = MqEncoder::new();
        let mut cx2 = vec![0u8; 1 << 16];
        encode_generic(
            &mut enc2,
            &mut cx2,
            &bot,
            &GenericParams {
                template: 0,
                tpgdon: false,
                at,
                ext_at: None,
            },
        );
        payload2.extend_from_slice(&enc2.finish());

        let mut stream = segment(0, 48, &[], 1, &page_info_payload(8, 6, 0));
        stream.extend_from_slice(&seg1);
        stream.extend_from_slice(&segment(2, 38, &[], 1, &payload2));
        let out = decode_test(&stream, &Jbig2Params { globals: None }).unwrap();
        assert_eq!(
            out,
            packed_from(&["##..##..", ".##..##.", "..##..##", "#..##..#", "........", "########",])
        );
        assert_matches_hayro_oracle(&stream, &out);

        // MMR unknown-length immediate generic region: all-white 2 rows encoded as V(0), V(0)
        // (bits 1, 1 -> 0xC0) followed by EOFB (0x00 0x10 0x01? No: 000000000001 x2) and 0x00 0x00 + row_count.
        // Simpler: two all-black rows via horizontal mode or V(0) after first row:
        // Row 0: H(0 white, 8 black) = 001 + 00110101 + 000101 = 00100110 10100010 1...
        // Row 1: V(0) = 1
        // Followed by 0x00 0x00 terminator + row_count = 2.
        let mut mmr_payload = region_info(8, 8, 0, 0, 0);
        mmr_payload.push(0x01); // MMR=1
                                // Row 0: H(0W, 8B) = 001 (3) + 00110101 (8) + 000101 (6) = 17 bits.
                                // Row 1: V(0) at col 0 (`1`) + V(0) at col 8 (`1`) = 19 bits total.
                                // 00100110_10100010_11100000 = [0x26, 0xA2, 0xE0].
        mmr_payload.extend_from_slice(&[0x26, 0xA2, 0xE0, 0x00, 0x00]);
        mmr_payload.extend_from_slice(&2u32.to_be_bytes());
        let mut mmr_seg = segment(1, 38, &[], 1, &[]);
        let mlen = mmr_seg.len();
        mmr_seg[mlen - 4..].copy_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
        mmr_seg.extend_from_slice(&mmr_payload);
        let mut mmr_stream = segment(0, 48, &[], 1, &page_info_payload(8, 3, 0));
        mmr_stream.extend_from_slice(&mmr_seg);
        let mmr_out = decode_test(&mmr_stream, &Jbig2Params { globals: None }).unwrap();
        assert_eq!(mmr_out, packed_from(&["########", "########", "........"]));
        assert_matches_hayro_oracle(&mmr_stream, &mmr_out);

        // Non-immediate-generic segment with 0xFFFFFFFF must still be rejected.
        let mut bad_stream = segment(0, 48, &[], 1, &page_info_payload(8, 2, 0));
        let mut bad_seg = segment(1, 0, &[], 1, &[]);
        let blen = bad_seg.len();
        bad_seg[blen - 4..].copy_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
        bad_stream.extend_from_slice(&bad_seg);
        assert!(decode_test(&bad_stream, &Jbig2Params { globals: None }).is_err());
    }

    #[test]
    fn extended_template_12_at_pixels_decodes_generic_region() {
        // Issue #171 item 2: EXTTEMPLATE (flags bit 4 = 0x10) with GBTEMPLATE=0
        // supplies 12 AT pixels (24 bytes) before MQ data (T.88 7.4.6.2 / 7.4.6.3).
        let img = bitmap_from(&[
            "#.#.##.#", ".##.#.#.", "##..##..",
            "##..##..", // repeated row exercises TPGDON alongside EXTTEMPLATE
            "..####.#", "#....###",
        ]);
        // Non-nominal causal AT offsets (distinct from nominal Figure 3(b) so
        // using regular template 0 would diverge immediately).
        let ext_at: [(i8, i8); 12] = [
            (-2, 0),
            (0, -3),
            (-2, -1),
            (-1, -2),
            (2, -3),
            (2, -1),
            (-3, 0),
            (-5, 0),
            (1, -2),
            (4, -1),
            (-3, -2),
            (-4, -1),
        ];

        let mut payload = region_info(8, 6, 0, 0, 0);
        payload.push(0x18); // MMR=0, GBTEMPLATE=0, TPGDON=1 (0x08), EXTTEMPLATE=1 (0x10)
        for &(ax, ay) in &ext_at {
            payload.push(ax as u8);
            payload.push(ay as u8);
        }
        let mut enc = MqEncoder::new();
        let mut cx = vec![0u8; 1 << 16];
        encode_generic(
            &mut enc,
            &mut cx,
            &img,
            &GenericParams {
                template: 0,
                tpgdon: true,
                at: [(0, 0); 4],
                ext_at: Some(ext_at),
            },
        );
        payload.extend_from_slice(&enc.finish());

        let mut stream = segment(0, 48, &[], 1, &page_info_payload(8, 6, 0));
        stream.extend_from_slice(&segment(1, 38, &[], 1, &payload));
        let out = decode_test(&stream, &Jbig2Params { globals: None }).unwrap();
        assert_eq!(
            out,
            packed_from(&["#.#.##.#", ".##.#.#.", "##..##..", "##..##..", "..####.#", "#....###",])
        );
        assert_matches_hayro_oracle(&stream, &out);

        // Non-causal AT pixel (0, 0) in EXTTEMPLATE fails the region cleanly (page stays white).
        let mut bad_payload = region_info(8, 2, 0, 0, 0);
        bad_payload.push(0x10); // EXTTEMPLATE=1
        bad_payload.extend_from_slice(&[0u8; 24]); // (0, 0) is non-causal
        bad_payload.extend_from_slice(&[0xFF, 0xAC]);
        let mut bad_stream = segment(0, 48, &[], 1, &page_info_payload(8, 2, 0));
        bad_stream.extend_from_slice(&segment(1, 38, &[], 1, &bad_payload));
        let bad_out = decode_test(&bad_stream, &Jbig2Params { globals: None }).unwrap();
        assert_eq!(bad_out, vec![0xFF, 0xFF]);
    }

    #[test]
    fn symbol_dictionary_context_retained_and_used_across_segments() {
        // Issue #171 item 3: SDCTXRETAINED (bit 9 = 0x0200) retains GB/GR coding
        // contexts for a subsequent symbol dictionary with SDCTXUSED (bit 8 = 0x0100)
        // (T.88 7.4.2.1.1 & 7.4.2.2).
        let sym_a = bitmap_from(&["####", "#..#", "#..#", "####"]);
        let sym_b = bitmap_from(&["#..#", ".##.", ".##.", "#..#"]);
        let sym_c = bitmap_from(&["####", ".##.", ".##.", "####"]);
        let at = nominal_at(0);
        let gp = GenericParams {
            template: 0,
            tpgdon: false,
            at,
            ext_at: None,
        };

        // Dict 1: SDCTXRETAINED=1 (0x0200), encodes sym_a and sym_b, retains cx_gb.
        let mut cx_gb = vec![0u8; 1 << 16];
        let dict1_payload = {
            let mut p = Vec::new();
            p.extend_from_slice(&0x0200u16.to_be_bytes()); // SDCTXRETAINED=1, template=0
            for &(ax, ay) in &at {
                p.push(ax as u8);
                p.push(ay as u8);
            }
            p.extend_from_slice(&2u32.to_be_bytes()); // SDNUMEXSYMS
            p.extend_from_slice(&2u32.to_be_bytes()); // SDNUMNEWSYMS
            let mut enc = MqEncoder::new();
            let mut iadh = vec![0u8; INT_CTX_SIZE];
            let mut iadw = vec![0u8; INT_CTX_SIZE];
            let mut iaex = vec![0u8; INT_CTX_SIZE];
            encode_int(&mut enc, &mut iadh, Some(4)); // height 4
            encode_int(&mut enc, &mut iadw, Some(4)); // width 4
            encode_generic(&mut enc, &mut cx_gb, &sym_a, &gp);
            encode_int(&mut enc, &mut iadw, Some(0)); // width 4
            encode_generic(&mut enc, &mut cx_gb, &sym_b, &gp);
            encode_int(&mut enc, &mut iadw, None); // end height class
            encode_int(&mut enc, &mut iaex, Some(0)); // skip 0
            encode_int(&mut enc, &mut iaex, Some(2)); // export 2
            p.extend_from_slice(&enc.finish());
            p
        };

        // Dict 2: SDCTXUSED=1 (0x0100), refers to Dict 1, encodes sym_c using
        // Dict 1's mutated `cx_gb` directly! Exports sym_a (input 0) and sym_c (new 0).
        let dict2_payload = {
            let mut p = Vec::new();
            p.extend_from_slice(&0x0100u16.to_be_bytes()); // SDCTXUSED=1, template=0
            for &(ax, ay) in &at {
                p.push(ax as u8);
                p.push(ay as u8);
            }
            p.extend_from_slice(&2u32.to_be_bytes()); // SDNUMEXSYMS
            p.extend_from_slice(&1u32.to_be_bytes()); // SDNUMNEWSYMS
            let mut enc = MqEncoder::new();
            let mut iadh = vec![0u8; INT_CTX_SIZE];
            let mut iadw = vec![0u8; INT_CTX_SIZE];
            let mut iaex = vec![0u8; INT_CTX_SIZE];
            encode_int(&mut enc, &mut iadh, Some(4));
            encode_int(&mut enc, &mut iadw, Some(4));
            encode_generic(&mut enc, &mut cx_gb, &sym_c, &gp);
            encode_int(&mut enc, &mut iadw, None);
            // Export input[0] (sym_a), skip input[1] (sym_b), export new[0] (sym_c).
            encode_int(&mut enc, &mut iaex, Some(0));
            encode_int(&mut enc, &mut iaex, Some(1));
            encode_int(&mut enc, &mut iaex, Some(1));
            encode_int(&mut enc, &mut iaex, Some(1));
            p.extend_from_slice(&enc.finish());
            p
        };

        let mut stream = segment(0, 48, &[], 1, &page_info_payload(8, 4, 0));
        stream.extend_from_slice(&segment(1, 0, &[], 1, &dict1_payload));
        stream.extend_from_slice(&segment(2, 0, &[1], 1, &dict2_payload));
        stream.extend_from_slice(&segment(
            3,
            6,
            &[2],
            1,
            &text_region_payload(8, 4, 2, &[(0, 0), (1, 1)]),
        ));
        let out = decode_test(&stream, &Jbig2Params { globals: None }).unwrap();
        assert_eq!(
            out,
            packed_from(&["########", "#..#.##.", "#..#.##.", "########",])
        );
        assert_matches_hayro_oracle(&stream, &out);

        // Template mismatch on SDCTXUSED (template=1 vs retained template=0) poisons Dict 2.
        let mut mismatch_payload = Vec::new();
        mismatch_payload.extend_from_slice(&((1u16 << 10) | 0x0100).to_be_bytes());
        mismatch_payload.extend_from_slice(&[3u8, (-1i8) as u8]); // 1 AT pixel for template 1
        mismatch_payload.extend_from_slice(&1u32.to_be_bytes());
        mismatch_payload.extend_from_slice(&0u32.to_be_bytes());
        let mut bad_stream = segment(0, 48, &[], 1, &page_info_payload(8, 4, 0));
        bad_stream.extend_from_slice(&segment(1, 0, &[], 1, &dict1_payload));
        bad_stream.extend_from_slice(&segment(2, 0, &[1], 1, &mismatch_payload));
        bad_stream.extend_from_slice(&segment(
            3,
            6,
            &[2],
            1,
            &text_region_payload(8, 4, 1, &[(0, 0)]),
        ));
        let bad_out = decode_test(&bad_stream, &Jbig2Params { globals: None }).unwrap();
        assert_eq!(bad_out, vec![0xFF; 4]); // dependent text region stays white
    }

    #[test]
    fn repeated_bad_symbol_ids_warn_once_per_region() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use tracing::{span, Event, Metadata, Subscriber};

        struct Warnings(Arc<AtomicUsize>);
        impl Subscriber for Warnings {
            fn enabled(&self, meta: &Metadata<'_>) -> bool {
                *meta.level() == tracing::Level::WARN
            }
            fn event(&self, _: &Event<'_>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
            fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
                span::Id::from_u64(1)
            }
            fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
            fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
            fn enter(&self, _: &span::Id) {}
            fn exit(&self, _: &span::Id) {}
        }

        let symbol = bitmap_from(&["##"]);
        let mut stream = segment(0, 48, &[], 1, &page_info_payload(8, 1, 0));
        stream.extend(segment(1, 0, &[], 1, &symbol_dict_payload(&[&symbol; 3])));
        let mut ids = vec![(3, 0); 64];
        ids.push((1, 2));
        let region = text_region_payload(8, 1, 3, &ids);
        stream.extend(segment(2, 6, &[1], 1, &region));
        stream.extend(segment(3, 6, &[1], 1, &region));
        let warnings = Arc::new(AtomicUsize::new(0));
        // Keep both dispatchers registered so tracing considers our scoped
        // subscriber even if another test first hits this callsite in parallel.
        let _other = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let out = tracing::subscriber::with_default(Warnings(warnings.clone()), || {
            decode_test(&stream, &Jbig2Params { globals: None }).unwrap()
        });
        assert_eq!(out, packed_from(&["..##...."]));
        assert_eq!(warnings.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn out_of_range_symbol_id_skips_only_that_instance() {
        // Issue #171 item 4: an out-of-range symbol ID in a text region skips
        // only that instance instead of discarding the whole region.
        let left = bitmap_from(&["##", "##"]);
        let right = bitmap_from(&["#.", ".#"]);

        // Arithmetic text region with 3 symbols exported? Use 3 symbols vs 2:
        // With 3 exported symbols, ceil(log2(3)) = 2 bits, so ID 3 is out of range!
        let mid = bitmap_from(&["..", ".."]);
        let mut payload = region_info(8, 2, 0, 0, 0);
        // flags: SBHUFF=0, SBREFINE=1 (bit 1 = 0x0002), LOGSBSTRIPS=0, REFCORNER=TOPLEFT (1<<4)
        payload.extend_from_slice(&((1u16 << 4) | 0x0002).to_be_bytes());
        // Refinement AT pixels (r_template=0 -> 2 AT pixels = 4 bytes).
        payload.extend_from_slice(&[(-1i8) as u8, (-1i8) as u8, (-1i8) as u8, (-1i8) as u8]);
        payload.extend_from_slice(&3u32.to_be_bytes()); // 3 instances: valid 0, bad 3, valid 1

        let mut enc = MqEncoder::new();
        let mut iadt = vec![0u8; INT_CTX_SIZE];
        let mut iafs = vec![0u8; INT_CTX_SIZE];
        let mut iads = vec![0u8; INT_CTX_SIZE];
        let mut iari = vec![0u8; INT_CTX_SIZE];
        let mut iaid = vec![0u8; 1 << 3]; // sym_code_len = 2

        encode_int(&mut enc, &mut iadt, Some(0)); // STRIPT = 0
        encode_int(&mut enc, &mut iadt, Some(0)); // strip DT = 0
        encode_int(&mut enc, &mut iafs, Some(0)); // first S = 0
                                                  // Instance 0: valid symbol 0 at S = 0 (width 2 -> curs becomes 1), RI = 0.
        encode_iaid(&mut enc, &mut iaid, 2, 0);
        encode_int(&mut enc, &mut iari, Some(0));
        // Instance 1: out-of-range symbol ID 3 (skipped, curs stays 1 + 1 = 2), RI = 0.
        encode_int(&mut enc, &mut iads, Some(1));
        encode_iaid(&mut enc, &mut iaid, 2, 3);
        encode_int(&mut enc, &mut iari, Some(0));
        // Instance 2: valid symbol 1 at S = 2 + 2 = 4, RI = 0.
        encode_int(&mut enc, &mut iads, Some(2));
        encode_iaid(&mut enc, &mut iaid, 2, 1);
        encode_int(&mut enc, &mut iari, Some(0));
        encode_int(&mut enc, &mut iads, None); // end strip
        payload.extend_from_slice(&enc.finish());

        let mut stream = segment(0, 48, &[], 1, &page_info_payload(8, 2, 0));
        stream.extend_from_slice(&segment(
            1,
            0,
            &[],
            1,
            &symbol_dict_payload(&[&left, &right, &mid]),
        ));
        stream.extend_from_slice(&segment(2, 6, &[1], 1, &payload));
        let out = decode_test(&stream, &Jbig2Params { globals: None }).unwrap();
        assert_eq!(out, packed_from(&["##..#...", "##...#.."]));
        assert_matches_hayro_oracle(&stream, &out);
    }

    #[test]
    fn generic_region_fast_path_matches_across_word_boundaries_and_mps_runs() {
        // Exercise widths spanning 1..4 64-bit words (including odd tails) with
        // long all-white runs, long all-black runs, and transitions across word
        // and byte boundaries for all 4 nominal templates.
        for width in [63usize, 64, 65, 127, 128, 129, 257] {
            let height = 10usize;
            let mut bm = Bitmap::new(width, height, 0).unwrap();
            for y in 0..height {
                for x in 0..width {
                    let black = match y {
                        0..=2 => false, // all-white MPS runs
                        3..=5 => true,  // all-black MPS runs
                        6 => (70..width - 5).contains(&x) || x == 0,
                        7 => (x % 17) < 3,            // dense transitions
                        8 => (60..=132).contains(&x), // straddles word 0/1/2
                        _ => (x % 2) == 1,            // alternating pixels
                    };
                    if black {
                        bm.set(x, y, 1);
                    }
                }
            }
            for template in 0..4u8 {
                for tpgdon in [false, true] {
                    let p = GenericParams {
                        template,
                        tpgdon,
                        at: nominal_at(template),
                        ext_at: None,
                    };
                    let mut enc = MqEncoder::new();
                    let mut cx = vec![0u8; 1 << 16];
                    encode_generic(&mut enc, &mut cx, &bm, &p);
                    let data = enc.finish();
                    let mut dec = MqDecoder::new(&data, 1_000_000);
                    let mut cx = vec![0u8; 1 << 16];
                    let out =
                        decode_generic(&mut dec, &mut cx, width, height, &p, 1_000_000).unwrap();
                    assert_eq!(
                        out, bm,
                        "mismatch for width={width} template={template} tpgdon={tpgdon}"
                    );
                }
            }
        }
    }

    #[test]
    fn packed_bitmap_compose_and_draw_clipped_across_word_boundaries() {
        let mut seed = 0xCAFE_BABEu64;
        let mut next = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let mut dst = Bitmap::new(200, 12, 0).unwrap();
        let mut src = Bitmap::new(137, 9, 0).unwrap();
        for y in 0..dst.height {
            for x in 0..dst.width {
                dst.set(x, y, next(2) as u8);
            }
        }
        for y in 0..src.height {
            for x in 0..src.width {
                src.set(x, y, next(2) as u8);
            }
        }
        for x0 in [-70i64, -1, 0, 1, 7, 31, 63, 64, 65, 128, 130] {
            for op in 0..5u8 {
                let mut want = dst.clone();
                for sy in 0..src.height as i64 {
                    for sx in 0..src.width as i64 {
                        let (px, py) = (x0 + sx, 2 + sy);
                        if px < 0 || py < 0 || px >= dst.width as i64 || py >= dst.height as i64 {
                            continue;
                        }
                        let s = src.get(sx, sy);
                        let d = want.get(px, py);
                        let v = match op {
                            0 => d | s,
                            1 => d & s,
                            2 => d ^ s,
                            3 => 1 ^ (d ^ s),
                            _ => s,
                        };
                        want.set(px as usize, py as usize, v);
                    }
                }
                let mut got = dst.clone();
                let mut limits = PixelLimits::new(u64::MAX);
                draw_clipped(&mut got, &src, x0, 2, op, &mut limits).unwrap();
                assert_eq!(got, want, "draw_clipped x0={x0} op={op}");
                if x0 >= 0 {
                    let mut got_c = dst.clone();
                    compose_bitmap(&mut got_c, &src, x0 as usize, 2, op);
                    assert_eq!(got_c, want, "compose_bitmap x0={x0} op={op}");
                }
            }
        }
    }

    /// Regression test for GitHub Actions `fuzz (filters)` timeouts on tiny
    /// adversarial JBIG2 payloads (run 52716056154 `timeout-fef0ded4...` and
    /// historical Dec 22-26 slow units). All must finish well within <500ms
    /// under `ParseLimits::default()`.
    #[test]
    fn fuzz_filters_jbig2_timeout_regressions_finish_fast() {
        use std::time::{Duration, Instant};
        use zpdf_core::{ParseLimits, PdfDict, PdfName, PdfObject};

        // Exact 116-byte input from run 52716056154 (first 2 bytes [12, 0] were
        // the old fuzz harness selector for JBIG2Decode with no DecodeParms).
        const TIMEOUT_52716056154: &[u8] = &[
            12, 0, 0, 0, 0, 0, 48, 0, 247, 0, 0, 0, 19, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 64, 58, 0, 0, 0, 0, 0, 0, 45, 0, 0, 0, 40, 0, 1, 0, 0, 1, 0, 0,
            0, 1, 0, 0, 5, 0, 0, 0, 0, 0, 0, 0, 0, 0, 65, 1, 255, 255, 128, 67, 66, 0, 255, 255,
            48, 113, 214, 70, 230, 230, 230, 230, 230, 230, 230, 230, 230, 230, 230, 45, 230, 230,
            230, 230, 230, 230, 230, 230, 230, 230, 230, 230, 230, 230, 230, 230, 230, 230, 230,
            230, 4,
        ];
        // Dec 26 slow units (run 51934084699).
        const SLOW_DEC26_1: &[u8] = &[
            12, 0, 0, 0, 8, 0, 38, 0, 0, 2, 0, 0, 0, 0, 0, 1, 1, 0, 1, 9, 0, 0, 0, 0, 0, 0, 0, 0,
            1, 0, 0, 0, 0, 17, 1, 0, 0, 99, 0, 35, 8, 35, 0, 1, 220, 254, 220, 220, 220, 220, 220,
            220, 220, 220, 220, 220, 0, 0, 0, 1, 186, 254, 0, 24, 60, 255, 64, 0, 0, 0, 2, 6, 32,
            1, 0, 0, 184,
        ];
        const SLOW_DEC26_2: &[u8] = &[
            12, 0, 0, 0, 0, 0, 48, 0, 1, 0, 0, 0, 19, 0, 0, 0, 8, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 1, 38, 33, 1, 0, 0, 0, 20, 0, 0, 0, 248, 253, 0, 0, 2, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 48, 248,
        ];
        const SLOW_DEC26_3: &[u8] = &[
            12, 0, 0, 0, 0, 0, 1, 0, 48, 0, 0, 0, 19, 0, 0, 0, 8, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 1, 38, 0, 65, 72, 120, 1, 0, 0, 0, 20, 0, 0, 0, 8, 0, 0, 0, 2, 0,
            0, 0, 249, 0, 0, 0, 1, 54, 2, 0, 0, 0, 0, 0, 0, 0, 248,
        ];
        // Dec 25 / Dec 24 / Dec 22 slow units (runs 51773356184, 51568125403, 51034825409).
        const SLOW_DEC25_3: &[u8] = &[
            12, 0, 0, 0, 8, 0, 38, 0, 0, 2, 0, 0, 0, 0, 0, 5, 0, 0, 1, 0, 1, 0, 9, 0, 0, 0, 0, 0,
            0, 0, 92, 0, 8, 65, 0, 0, 0, 254, 220, 220, 220, 220, 220, 220, 220, 220, 220, 220,
            220, 220, 220, 220, 220, 220, 220, 247, 220, 220, 220, 220, 220, 58, 1, 0, 0, 184,
        ];
        const SLOW_DEC24_3: &[u8] = &[
            12, 0, 0, 0, 0, 0, 48, 0, 1, 0, 0, 0, 19, 0, 0, 0, 8, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 1, 38, 33, 1, 0, 0, 0, 20, 1, 0, 0, 213, 108, 0, 0, 2, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 255, 255, 255, 255, 255, 255, 255, 255,
            255, 255, 255, 255, 255, 255, 255, 255, 255, 255, 0, 1, 53, 248,
        ];
        const SLOW_DEC22_1: &[u8] = &[
            12, 0, 0, 0, 0, 0, 48, 0, 1, 0, 0, 0, 19, 0, 0, 0, 8, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 1, 38, 0, 76, 90, 87, 1, 0, 0, 0, 20, 0, 0, 0, 65, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 74, 19, 0, 0, 56, 106, 113, 30, 30, 30, 30, 1, 52, 248,
        ];
        const SLOW_DEC22_2: &[u8] = &[
            12, 0, 0, 0, 0, 0, 48, 0, 1, 0, 0, 0, 19, 0, 0, 0, 8, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0,
            0, 0, 0, 0, 0, 0, 0, 1, 38, 0, 76, 90, 87, 1, 0, 0, 0, 20, 0, 0, 0, 8, 0, 0, 0, 2, 0,
            0, 0, 1, 0, 0, 0, 19, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 49, 248,
        ];

        let mut dict = PdfDict::new();
        dict.insert(
            PdfName::new("Filter"),
            PdfObject::Name(PdfName::new("JBIG2Decode")),
        );
        let limits = ParseLimits::default();

        for (label, raw) in [
            ("timeout-52716056154", TIMEOUT_52716056154),
            ("slow-dec26-1", SLOW_DEC26_1),
            ("slow-dec26-2", SLOW_DEC26_2),
            ("slow-dec26-3", SLOW_DEC26_3),
            ("slow-dec25-3", SLOW_DEC25_3),
            ("slow-dec24-3", SLOW_DEC24_3),
            ("slow-dec22-1", SLOW_DEC22_1),
            ("slow-dec22-2", SLOW_DEC22_2),
        ] {
            let start = Instant::now();
            let _ = crate::filters::decode_stream_with_limits(&raw[2..], &dict, &limits);
            let elapsed = start.elapsed();
            assert!(
                elapsed < Duration::from_millis(500),
                "{label} took {elapsed:?} (limit 500ms)"
            );
        }

        // Red-team adversarial variants that pass causal AT validation and use
        // huge (~84M pixel) regions with tiny payloads:
        // 1. Refinement region over a non-empty 256x327680 page with custom
        //    causal AT1 (template 0, tpgron=0) and tiny payload + post-marker
        //    padding.
        let mut ref_custom_at = segment(0, 48, &[], 1, &page_info_payload(256, 327_680, 0));
        let mut ref_body = region_info(256, 327_680, 0, 0, 0);
        ref_body.push(0x00); // template 0, tpgron=0
        ref_body.extend_from_slice(&[(-2i8) as u8, (-1i8) as u8, (-1i8) as u8, (-1i8) as u8]);
        ref_body.extend_from_slice(&[0x55, 0xAA, 0xFF, 0xAC]);
        ref_body.extend(std::iter::repeat_n(0x42u8, 8192)); // unreachable post-marker padding
        ref_custom_at.extend_from_slice(&segment(1, 40, &[], 1, &ref_body));

        // 2. Refinement region over a 256x327680 all-black page with tpgron=1.
        let mut ref_tpgron_black = segment(0, 48, &[], 1, &page_info_payload(256, 327_680, 1));
        let mut ref_body2 = region_info(256, 327_680, 0, 0, 0);
        ref_body2.push(0x03); // template 1, tpgron=1
        ref_body2.extend_from_slice(&[0x80, 0x43, 0x42, 0x00, 0xFF, 0xAC]);
        ref_tpgron_black.extend_from_slice(&segment(1, 40, &[], 1, &ref_body2));

        // 3. Generic region 63741x512 with valid causal non-default AT and
        //    1-byte noisy MQ payload.
        let mut gen_causal_custom = segment(0, 48, &[], 1, &page_info_payload(8, 2, 0));
        let mut gen_body = region_info(63_741, 512, 0, 0, 0);
        gen_body.push(0x00); // template 0, tpgdon=0, mmr=0
        gen_body.extend_from_slice(&[
            (-1i8) as u8,
            (-1i8) as u8,
            (-2i8) as u8,
            (-1i8) as u8,
            (-3i8) as u8,
            (-1i8) as u8,
            (-4i8) as u8,
            (-1i8) as u8,
        ]);
        gen_body.push(0x00); // causes non-zero pixels so white-row fast path cannot run
        gen_causal_custom.extend_from_slice(&segment(1, 38, &[], 1, &gen_body));

        for (label, payload) in [
            ("ref-custom-at-post-marker", ref_custom_at.as_slice()),
            ("ref-tpgron-black", ref_tpgron_black.as_slice()),
            ("gen-causal-custom-at", gen_causal_custom.as_slice()),
        ] {
            let start = Instant::now();
            let _ = crate::filters::decode_stream_with_limits(payload, &dict, &limits);
            let elapsed = start.elapsed();
            assert!(
                elapsed < Duration::from_millis(500),
                "{label} took {elapsed:?} (limit 500ms)"
            );
        }
    }

    #[test]
    fn refinement_fast_path_matches_across_word_boundaries_offsets_and_tpgron() {
        for width in [63usize, 64, 65, 127, 128, 129, 200] {
            let height = 12usize;
            let mut refr = Bitmap::new(width, height, 0).unwrap();
            let mut target = Bitmap::new(width, height, 0).unwrap();
            for y in 0..height {
                for x in 0..width {
                    let r = match y {
                        0..=2 => false, // all-white 3x3 region
                        3..=6 => true,  // all-black 3x3 region
                        7 => (x % 2) == 0,
                        8 => (60..=132).contains(&x),
                        _ => (x % 19) < 4,
                    };
                    if r {
                        refr.set(x, y, 1);
                    }
                    let t = if y == 8 && x == 64 { !r } else { r };
                    if t {
                        target.set(x, y, 1);
                    }
                }
            }
            for template in [0u8, 1] {
                for tpgron in [false, true] {
                    for (dx, dy) in [(0, 0), (1, -1), (-3, 2)] {
                        let p = RefinementParams {
                            template,
                            tpgron,
                            at: nominal_refine_at(),
                            dx,
                            dy,
                        };
                        let mut enc = MqEncoder::new();
                        let mut cx = vec![0u8; 1 << gr_context_bits(template)];
                        encode_refinement(&mut enc, &mut cx, &target, &refr, &p);
                        let data = enc.finish();
                        let mut dec = MqDecoder::new(&data, 1_000_000);
                        let mut cx = vec![0u8; 1 << gr_context_bits(template)];
                        let out = decode_refinement(
                            &mut dec, &mut cx, width, height, &refr, &p, 1_000_000,
                        )
                        .unwrap();
                        assert_eq!(
                            out, target,
                            "refinement mismatch width={width} template={template} tpgron={tpgron} d=({dx},{dy})"
                        );
                    }
                }
            }
        }
    }
}
