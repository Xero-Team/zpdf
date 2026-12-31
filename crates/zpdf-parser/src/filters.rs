use zpdf_core::{Error, ParseLimits, PdfDict, PdfName, PdfObject, Result};

/// Tracks cumulative decoded bytes across a filter chain to prevent decompression bombs.
/// Each filter in the chain consumes budget; once exhausted, decoding fails.
pub(crate) struct DecodeBudget {
    remaining: u64,
    total_consumed: u64,
    exhausted: bool,
}

impl DecodeBudget {
    pub(crate) fn new(limit: u64) -> Self {
        Self {
            remaining: limit,
            total_consumed: 0,
            exhausted: false,
        }
    }

    pub(crate) fn is_exhausted(&self) -> bool {
        self.exhausted
    }

    pub(crate) fn total_consumed(&self) -> u64 {
        self.total_consumed
    }

    /// Reserve bytes for output. Returns error if budget exhausted.
    pub(crate) fn reserve(&mut self, bytes: u64) -> Result<()> {
        if bytes > self.remaining {
            self.exhausted = true;
            return Err(Error::StreamDecode(format!(
                "decoded stream exceeds budget: {} bytes already consumed, {} more requested, {} limit",
                self.total_consumed, bytes, self.total_consumed.saturating_add(self.remaining)
            )));
        }
        self.remaining = self.remaining.saturating_sub(bytes);
        self.total_consumed = self.total_consumed.saturating_add(bytes);
        Ok(())
    }
}

/// Decode a PDF stream through its filter chain with explicit limits.
///
/// This is the primary implementation that enforces cumulative budget tracking
/// to prevent decompression bombs (H1 security fix).
pub fn decode_stream_with_limits(
    data: &[u8],
    dict: &PdfDict,
    limits: &ParseLimits,
) -> Result<Vec<u8>> {
    decode_stream_borrowed_with_limits(data, dict, limits).map(std::borrow::Cow::into_owned)
}

/// Like [`decode_stream_with_limits`], but reports [`DecodeBudget`] exhaustion
/// anywhere in the filter chain as [`Error::StreamSizeLimit`] and returns
/// `(result, bytes_charged)` so recovery and scan paths charge intermediate
/// filter output reservations on both success and normal decode failures.
/// Unfiltered streams charge their output length once.
pub(crate) fn decode_stream_with_budget_error(
    data: &[u8],
    dict: &PdfDict,
    limits: &ParseLimits,
) -> (Result<Vec<u8>>, u64) {
    let (res, charged) = decode_stream_borrowed_inner(data, dict, limits, true);
    (res.map(std::borrow::Cow::into_owned), charged)
}

/// Decode while borrowing unchanged input (no filters, Crypt-only, or JPX
/// passthrough). All filter and cumulative-output limits still apply. A caller
/// retaining the result must also retain its input, or call `into_owned()`.
pub fn decode_stream_borrowed_with_limits<'a>(
    data: &'a [u8],
    dict: &PdfDict,
    limits: &ParseLimits,
) -> Result<std::borrow::Cow<'a, [u8]>> {
    decode_stream_borrowed_inner(data, dict, limits, false).0
}

fn decode_stream_borrowed_inner<'a>(
    data: &'a [u8],
    dict: &PdfDict,
    limits: &ParseLimits,
    budget_as_size_limit: bool,
) -> (Result<std::borrow::Cow<'a, [u8]>>, u64) {
    let filters = match dict.get("Filter") {
        Some(PdfObject::Name(n)) => vec![n.clone()],
        Some(PdfObject::Array(arr)) => {
            let parsed = arr
                .iter()
                .map(|obj| match obj {
                    PdfObject::Name(n) => Ok(n.clone()),
                    _ => Err(Error::TypeMismatch {
                        expected: "Name",
                        actual: obj.type_name(),
                    }),
                })
                .collect::<Result<Vec<_>>>();
            match parsed {
                Ok(v) => v,
                Err(e) => return (Err(e), 0),
            }
        }
        Some(_) => {
            return (
                Err(Error::TypeMismatch {
                    expected: "Name or Array",
                    actual: "other",
                }),
                0,
            )
        }
        None => {
            let len = data.len() as u64;
            if len > limits.max_decoded_stream_bytes {
                return (
                    Err(Error::StreamSizeLimit(limits.max_decoded_stream_bytes)),
                    0,
                );
            }
            return (Ok(std::borrow::Cow::Borrowed(data)), len);
        }
    };

    let decode_parms = extract_decode_parms(dict, filters.len());

    // H1 Fix: Use cumulative budget from ParseLimits instead of per-filter 1 GiB cap
    let mut budget = DecodeBudget::new(limits.max_decoded_stream_bytes);

    // H1 Fix: Process filter chain properly, using previous output as next input.
    // The first filter reads the raw bytes in place.
    let mut current: std::borrow::Cow<'_, [u8]> = std::borrow::Cow::Borrowed(data);
    let mut applied = false;
    for (i, filter) in filters.iter().enumerate() {
        // A `/Crypt` filter selects the stream's cipher; the decryption it
        // names was applied when the object was resolved.
        if filter.as_str() == "Crypt" {
            continue;
        }
        applied = true;
        let params = decode_parms[i].as_ref();

        // Apply filter to current data
        let map_err = |err: Error, budget: &DecodeBudget| {
            if budget_as_size_limit && budget.is_exhausted() {
                Error::StreamSizeLimit(limits.max_decoded_stream_bytes)
            } else {
                err
            }
        };
        let decoded = if filter.as_str() == "JPXDecode" {
            // The image decoder, not this byte pipeline, decodes JPX. Keep its
            // codestream in place, but charge the same filter-chain budget.
            if let Err(e) = budget.reserve(current.len() as u64) {
                return (Err(map_err(e, &budget)), budget.total_consumed());
            }
            current
        } else {
            let out = match apply_filter(filter, &current, params, limits, &mut budget) {
                Ok(out) => out,
                Err(e) => return (Err(map_err(e, &budget)), budget.total_consumed()),
            };
            std::borrow::Cow::Owned(out)
        };

        // Apply predictor if specified
        current = if let Some(p) = params {
            let predictor = p.get_i64("Predictor").unwrap_or(1);
            if predictor == 2 || predictor >= 10 {
                let out = match apply_predictor(decoded.into_owned(), p, &mut budget) {
                    Ok(out) => out,
                    Err(e) => return (Err(map_err(e, &budget)), budget.total_consumed()),
                };
                std::borrow::Cow::Owned(out)
            } else {
                // Predictor 1 (and unknown values) is a no-op. Keep ownership of
                // the filter output instead of cloning the entire stream.
                decoded
            }
        } else {
            decoded
        };
    }

    // An empty /Filter array or a chain containing only /Crypt applies no
    // decoding, so the output is the raw stream and must still respect the
    // decoded-size limit (the None branch above does the same).
    if !applied {
        let len = current.len() as u64;
        if len > limits.max_decoded_stream_bytes {
            return (
                Err(Error::StreamSizeLimit(limits.max_decoded_stream_bytes)),
                0,
            );
        }
        return (Ok(current), len);
    }

    let charged = budget.total_consumed().max(current.len() as u64);
    (Ok(current), charged)
}

/// Decode a PDF stream through its filter chain using default limits.
///
/// **Temporary backward compatibility wrapper** - allows existing code to compile
/// while we migrate call sites to pass explicit ParseLimits. This uses default
/// limits (2 GiB decoded budget), which provides DoS protection but isn't customizable.
///
/// New code should use `decode_stream_with_limits` and pass the active ParseLimits.
/// This wrapper will be removed once all call sites are migrated.
pub fn decode_stream(data: &[u8], dict: &PdfDict) -> Result<Vec<u8>> {
    decode_stream_with_limits(data, dict, &ParseLimits::default())
}

fn extract_decode_parms(dict: &PdfDict, filter_count: usize) -> Vec<Option<PdfDict>> {
    match dict.get("DecodeParms").or_else(|| dict.get("DP")) {
        Some(PdfObject::Dict(d)) => {
            let mut v = vec![None; filter_count];
            if !v.is_empty() {
                v[0] = Some(d.clone());
            }
            v
        }
        Some(PdfObject::Array(arr)) => arr
            .iter()
            .map(|obj| match obj {
                PdfObject::Dict(d) => Some(d.clone()),
                _ => None,
            })
            .chain(std::iter::repeat(None))
            .take(filter_count)
            .collect(),
        _ => vec![None; filter_count],
    }
}

/// Undo a TIFF or PNG predictor. The output replaces the filter output it is
/// computed from, which the filter already charged to `budget`; only growth
/// beyond it (a padded partial PNG row) is charged again.
fn apply_predictor(data: Vec<u8>, params: &PdfDict, budget: &mut DecodeBudget) -> Result<Vec<u8>> {
    let predictor = params.get_i64("Predictor").unwrap_or(1) as u32;
    if predictor == 1 {
        return Ok(compact_predictor_output(data));
    }

    // Validate parameters with reasonable PDF limits to prevent overflow attacks.
    // PDF spec typically uses modest values, but we allow generous bounds.
    const MAX_COLORS: usize = 256; // PDF spec typically ≤32
    const MAX_BPC: usize = 32; // PDF spec: 1,2,4,8,12,16,24,32
    const MAX_COLUMNS: usize = 1 << 16; // 64K columns is generous

    let colors = params
        .get_i64("Colors")
        .unwrap_or(1)
        .clamp(1, MAX_COLORS as i64) as usize;
    let bpc = params
        .get_i64("BitsPerComponent")
        .unwrap_or(8)
        .clamp(1, MAX_BPC as i64) as usize;
    let columns = params
        .get_i64("Columns")
        .unwrap_or(1)
        .clamp(1, MAX_COLUMNS as i64) as usize;

    if predictor == 2 {
        decode_tiff_predictor(data, colors, bpc, columns)
    } else if predictor >= 10 {
        decode_png_predictor(&data, colors, bpc, columns, budget)
    } else {
        Ok(compact_predictor_output(data))
    }
}

fn compact_predictor_output(data: Vec<u8>) -> Vec<u8> {
    // Reuse compact output. If the decoder overallocated, retain the previous
    // compact-copy path: keeping slack raises retained memory, while shrinking
    // the original allocation regressed the large partial-row benchmark.
    if data.capacity() == data.len() {
        data
    } else {
        data.to_vec()
    }
}

fn decode_tiff_predictor(
    data: Vec<u8>,
    colors: usize,
    bpc: usize,
    columns: usize,
) -> Result<Vec<u8>> {
    // ISO 32000-1 §7.4.4. Keep the lenient pass-through for other depths.
    if !matches!(bpc, 1 | 2 | 4 | 8 | 16) {
        return Ok(compact_predictor_output(data));
    }

    if colors == 0 || columns == 0 {
        return Err(Error::StreamDecode(
            "TIFF predictor: colors and columns must be non-zero".into(),
        ));
    }

    let row_samples = columns
        .checked_mul(colors)
        .ok_or_else(|| Error::StreamDecode("TIFF predictor: columns * colors overflow".into()))?;
    let row_bytes = row_samples
        .checked_mul(bpc)
        .ok_or_else(|| Error::StreamDecode("TIFF predictor: row bit count overflow".into()))?
        .div_ceil(8);

    // Invalid row sizes must fail before allocating another sample buffer.
    let mut data = compact_predictor_output(data);

    // Each difference is relative to the same component of the preceding
    // pixel. Only complete samples in the current row participate.
    for row in data.chunks_mut(row_bytes) {
        match bpc {
            8 => {
                for i in colors..row.len() {
                    row[i] = row[i].wrapping_add(row[i - colors]);
                }
            }
            16 => {
                let (samples, _) = row.as_chunks_mut::<2>();
                for i in colors..samples.len() {
                    let left = u16::from_be_bytes(samples[i - colors]);
                    samples[i] = u16::from_be_bytes(samples[i])
                        .wrapping_add(left)
                        .to_be_bytes();
                }
            }
            _ => {
                // Packed samples are MSB first. Leave the low padding bits
                // of the last byte untouched, even when they fit a sample.
                let per_byte = 8 / bpc;
                let mask = (1u8 << bpc) - 1;
                let shift = |i: usize| 8 - (i % per_byte + 1) * bpc;
                let count = row_samples.min(row.len().saturating_mul(per_byte));
                for i in colors..count {
                    let prev = i - colors;
                    let left = (row[prev / per_byte] >> shift(prev)) & mask;
                    let byte = &mut row[i / per_byte];
                    let bit = shift(i);
                    let delta = (*byte >> bit) & mask;
                    *byte = (*byte & !(mask << bit)) | (((delta + left) & mask) << bit);
                }
            }
        }
    }
    Ok(data)
}

fn decode_png_predictor(
    data: &[u8],
    colors: usize,
    bpc: usize,
    columns: usize,
    budget: &mut DecodeBudget,
) -> Result<Vec<u8>> {
    // L1 Fix: Explicit validation of parameters before processing
    if colors == 0 || columns == 0 {
        return Err(Error::StreamDecode(
            "PNG predictor: colors and columns must be non-zero".into(),
        ));
    }
    if bpc == 0 || bpc > 16 {
        return Err(Error::StreamDecode(
            "PNG predictor: bits per component must be 1-16".into(),
        ));
    }

    // Check all multiplications for overflow to prevent allocation bombs
    let bits_per_row = colors
        .checked_mul(bpc)
        .and_then(|v| v.checked_mul(columns))
        .ok_or_else(|| Error::StreamDecode("PNG predictor: row computation overflow".into()))?;
    let row_bytes = bits_per_row.div_ceil(8);

    let bits_per_pixel = colors
        .checked_mul(bpc)
        .ok_or_else(|| Error::StreamDecode("PNG predictor: pixel computation overflow".into()))?;
    let bpp = bits_per_pixel.div_ceil(8); // bytes per pixel for Sub/Paeth

    let stride = row_bytes
        .checked_add(1)
        .ok_or_else(|| Error::StreamDecode("PNG predictor: stride overflow".into()))?; // filter byte + row data

    // L1 Fix: Validate stride is reasonable (not zero, not absurdly large)
    if stride == 0 {
        return Err(Error::StreamDecode(
            "PNG predictor: stride cannot be zero".into(),
        ));
    }

    if !data.len().is_multiple_of(stride) && !data.is_empty() {
        // Try to process what we can
        tracing::debug!(
            "PNG predictor: data length {} not multiple of stride {stride}",
            data.len()
        );
    }

    let num_rows = data.len().div_ceil(stride);
    let output_size = num_rows
        .checked_mul(row_bytes)
        .ok_or_else(|| Error::StreamDecode("PNG predictor: output size overflow".into()))?;
    // Rows lose their filter byte, but a partial last row is padded to a full
    // one, which can outgrow the input.
    budget.reserve(output_size.saturating_sub(data.len()) as u64)?;
    let mut output = Vec::with_capacity(output_size);
    let first_row = vec![0u8; row_bytes];

    let mut pos = 0;
    while pos < data.len() {
        let filter_type = data[pos];
        pos += 1;

        let available = (data.len() - pos).min(row_bytes);
        let cur = &data[pos..pos + available];

        // Reconstruct directly in the final output. The preceding output row
        // is already decoded, so no per-row allocation or history copy is needed.
        let start = output.len();
        output.resize(start + row_bytes, 0);
        let (previous, row) = output.split_at_mut(start);
        let prev_row = if previous.is_empty() {
            &first_row[..]
        } else {
            &previous[start - row_bytes..]
        };
        row[..available].copy_from_slice(cur);

        match filter_type {
            0 => {} // None
            1 => {
                // Sub
                for i in bpp..row_bytes {
                    row[i] = row[i].wrapping_add(row[i - bpp]);
                }
            }
            2 => {
                // Up
                for i in 0..row_bytes {
                    row[i] = row[i].wrapping_add(prev_row[i]);
                }
            }
            3 => {
                // Average
                for i in 0..row_bytes {
                    let left = if i >= bpp { row[i - bpp] as u16 } else { 0 };
                    let above = prev_row[i] as u16;
                    row[i] = row[i].wrapping_add(((left + above) / 2) as u8);
                }
            }
            4 => {
                // Paeth
                for i in 0..row_bytes {
                    let left = if i >= bpp { row[i - bpp] as i32 } else { 0 };
                    let above = prev_row[i] as i32;
                    let upper_left = if i >= bpp {
                        prev_row[i - bpp] as i32
                    } else {
                        0
                    };
                    row[i] = row[i].wrapping_add(paeth(left, above, upper_left));
                }
            }
            _ => {
                tracing::debug!("PNG predictor: unknown filter type {filter_type}");
            }
        }

        pos += available;
    }

    Ok(output)
}

fn paeth(a: i32, b: i32, c: i32) -> u8 {
    let p = a + b - c;
    let pa = (p - a).abs();
    let pb = (p - b).abs();
    let pc = (p - c).abs();
    if pa <= pb && pa <= pc {
        a as u8
    } else if pb <= pc {
        b as u8
    } else {
        c as u8
    }
}

fn apply_filter(
    filter: &PdfName,
    data: &[u8],
    params: Option<&PdfDict>,
    limits: &ParseLimits,
    budget: &mut DecodeBudget,
) -> Result<Vec<u8>> {
    match filter.as_str() {
        "FlateDecode" | "Fl" => decode_flate(data, budget),
        "LZWDecode" | "LZW" => {
            // EarlyChange lives in DecodeParms; default 1 per ISO 32000.
            let early_change = params
                .and_then(|p| p.get_i64("EarlyChange").ok())
                .unwrap_or(1);
            lzw_decode(data, early_change, budget)
        }
        "ASCIIHexDecode" | "AHx" => decode_ascii_hex(data, budget),
        "ASCII85Decode" | "A85" => decode_ascii85(data, budget),
        "RunLengthDecode" | "RL" => decode_run_length(data, budget),
        "DCTDecode" | "DCT" => decode_dct(data, params, limits.max_image_pixels, budget),
        "CCITTFaxDecode" | "CCF" => {
            let ccitt_params = crate::ccitt::CcittParams::from_dict(params);
            // M1 Fix: Thread budget through to prevent decompression bombs
            crate::ccitt::decode(data, &ccitt_params, budget)
        }
        "JBIG2Decode" => {
            let jbig2_params = crate::jbig2::Jbig2Params::from_dict(params);
            // M2 Fix: Thread budget through to prevent decompression bombs
            crate::jbig2::decode(data, &jbig2_params, limits.max_image_pixels, budget)
        }
        // JPXDecode output is decoded *pixels*, not raw samples, and JPEG 2000
        // carries its own colour-space/alpha metadata that a bytes-only filter
        // cannot return. Pass the codestream through unchanged; zpdf-image
        // sniffs it (filter name + JP2/SOC magic) and runs the real decode.
        "JPXDecode" => {
            budget.reserve(data.len() as u64)?;
            Ok(data.to_vec())
        }
        other => Err(Error::UnsupportedFilter(other.to_string())),
    }
}

/// PDF/TIFF variable-width LZW decoder (ISO 32000-1, 7.4.4.2).
///
/// 8-bit input symbols; code width starts at 9 and grows to a max of 12.
/// Code 256 = ClearTable (reset dictionary, width back to 9),
/// code 257 = EOD. Codes 258+ are dictionary strings. `early_change` is the
/// DecodeParms EarlyChange value (default 1); when 1 the code width is increased
/// one code earlier than the natural boundary.
fn lzw_decode(data: &[u8], early_change: i64, budget: &mut DecodeBudget) -> Result<Vec<u8>> {
    const CLEAR: usize = 256;
    const EOD: usize = 257;
    const NO_PREFIX: u16 = u16::MAX;

    /// A dictionary string: its last byte appended to the string of code
    /// `prefix`. Strings are written out by walking the prefix chain from the
    /// end, so no entry owns a copy of its bytes.
    #[derive(Clone, Copy)]
    struct Entry {
        prefix: u16,
        byte: u8,
        first: u8,
        len: u16,
    }

    /// Write the string of `code` into `buf`, which is exactly its length.
    fn write_string(table: &[Entry], mut code: usize, buf: &mut [u8]) {
        for slot in buf.iter_mut().rev() {
            let entry = table[code];
            *slot = entry.byte;
            code = entry.prefix as usize;
        }
    }

    // EarlyChange is effectively a flag: any nonzero -> 1, explicit 0 -> 0.
    let early: u32 = if early_change == 0 { 0 } else { 1 };

    // Dictionary: index = code. Slots 0..=255 are single bytes; 256/257 are
    // placeholders so the first dynamic code is 258.
    let mut table: Vec<Entry> = Vec::with_capacity(4096);
    let reset = |t: &mut Vec<Entry>| {
        t.clear();
        t.extend((0..=255u8).map(|b| Entry {
            prefix: NO_PREFIX,
            byte: b,
            first: b,
            len: 1,
        }));
        let placeholder = Entry {
            prefix: NO_PREFIX,
            byte: 0,
            first: 0,
            len: 0,
        };
        t.push(placeholder); // 256 CLEAR (unused as a string)
        t.push(placeholder); // 257 EOD   (unused as a string)
    };
    reset(&mut table);

    let mut width: u32 = 9;
    // MSB-first reader over a small bit accumulator; returns None when fewer
    // than `width` bits remain.
    let mut acc: u32 = 0;
    let mut acc_bits: u32 = 0;
    let mut bytes = data.iter();
    let mut read_code = |width: u32| -> Option<usize> {
        while acc_bits < width {
            acc = (acc << 8) | *bytes.next()? as u32;
            acc_bits += 8;
        }
        acc_bits -= width;
        let code = acc >> acc_bits;
        acc &= (1 << acc_bits) - 1;
        Some(code as usize)
    };

    let mut out: Vec<u8> = Vec::new();
    let mut prev: Option<usize> = None;

    // Stop when input is exhausted (some streams omit the EOD marker).
    while let Some(code) = read_code(width) {
        if code == EOD {
            break;
        }
        if code == CLEAR {
            reset(&mut table);
            width = 9;
            prev = None;
            continue;
        }

        // Resolve the output string for this code: its length and first byte.
        let (len, first) = if code < table.len() {
            (table[code].len as usize, table[code].first)
        } else if code == table.len() {
            // KwKwK: code refers to the entry we are about to define, the
            // previous string plus its own first byte.
            match prev {
                Some(p) => (table[p].len as usize + 1, table[p].first),
                None => {
                    return Err(Error::StreamDecode(format!(
                        "LZWDecode: code {code} before any literal"
                    )))
                }
            }
        } else {
            return Err(Error::StreamDecode(format!(
                "LZWDecode: invalid code {code} (table size {})",
                table.len()
            )));
        };

        // H1 Fix: Reserve budget before extending output
        budget.reserve(len as u64)?;
        let start = out.len();
        out.resize(start + len, 0);
        match prev {
            Some(p) if code == table.len() => {
                write_string(&table, p, &mut out[start..start + len - 1]);
                out[start + len - 1] = first;
            }
            _ => write_string(&table, code, &mut out[start..]),
        }

        // Add new dictionary entry = previous string + first byte of this entry.
        // (Skipped for the first code after a clear, when prev is None.)
        if let Some(p) = prev {
            // M5 Fix: Enforce the LZW table size limit of 4096 entries (codes 0-4095).
            // The spec dictates max code width is 12 bits (2^12 = 4096), so adding
            // beyond this would violate the protocol. Once full, no entries are
            // added until a CLEAR resets it (standard LZW behavior).
            if table.len() < 4096 {
                let base = table[p];
                table.push(Entry {
                    prefix: p as u16,
                    byte: first,
                    first: base.first,
                    len: base.len + 1,
                });
            }
        }
        prev = Some(code);

        // Width growth. After the push above, `table.len()` is the index that
        // will be assigned to the NEXT dictionary entry, which is exactly the
        // value to test against the current width's capacity. EarlyChange (=1)
        // bumps the width one code earlier. Grow when `table.len() + early >=
        // 2^width`. (Validated against weezl/TIFF LZW across the 9->10->11->12
        // and 4096 boundaries; an earlier `+ 1` here desynced real streams.)
        let next_code = table.len() as u32;
        if width < 12 && next_code + early >= (1u32 << width) {
            width += 1;
        }
    }

    Ok(out)
}

/// Outcome of one chunked inflate attempt: either the reader ran to a clean
/// EOF, or it failed partway with whatever bytes were recovered first.
enum InflateOutcome {
    Complete(Vec<u8>),
    Failed(Vec<u8>, String),
}

/// Inflate `data` in fixed-size output chunks so that a mid-stream error still
/// yields every byte decoded before it (pdf.js and hayro do the same). The
/// zlib Adler-32 trailer is not verified: a stream whose only fault is a bad
/// checksum decodes in full. Output is capped by the budget; hitting the cap
/// is a hard error (a decompression bomb is not salvageable data).
fn inflate_chunked(
    data: &[u8],
    format: miniz_oxide::DataFormat,
    budget: &mut DecodeBudget,
) -> Result<InflateOutcome> {
    use miniz_oxide::inflate::stream::{inflate, InflateState};
    use miniz_oxide::{MZError, MZFlush, MZStatus};

    let mut state = InflateState::new_boxed(format);
    let mut out = Vec::new();
    // A Data error makes the streaming adapter undrainable. Accommodate its
    // entire dictionary so bytes already decoded before that error survive.
    let mut buf = [0u8; miniz_oxide::inflate::core::TINFL_LZ_DICT_SIZE];
    let mut input = data;
    loop {
        let res = inflate(&mut state, input, &mut buf, MZFlush::None);
        input = &input[res.bytes_consumed..];
        if res.bytes_written > 0 {
            budget.reserve(res.bytes_written as u64)?;
            out.extend_from_slice(&buf[..res.bytes_written]);
        }
        match res.status {
            Ok(MZStatus::StreamEnd) => return Ok(InflateOutcome::Complete(out)),
            Ok(MZStatus::Ok) if res.bytes_consumed > 0 || res.bytes_written > 0 => {}
            Ok(MZStatus::Ok) | Err(MZError::Buf) => {
                return Ok(InflateOutcome::Failed(
                    out,
                    "incomplete deflate stream".into(),
                ))
            }
            Ok(MZStatus::NeedDict) => {
                return Ok(InflateOutcome::Failed(
                    out,
                    "deflate stream needs a preset dictionary".into(),
                ))
            }
            Err(_) => return Ok(InflateOutcome::Failed(out, "corrupt deflate stream".into())),
        }
    }
}

/// FlateDecode with real-world tolerance: salvages partial output from
/// truncated/corrupt zlib streams, retries headerless data as raw deflate,
/// and skips a bounded run of leading garbage before a plausible zlib header.
fn decode_flate(data: &[u8], budget: &mut DecodeBudget) -> Result<Vec<u8>> {
    use miniz_oxide::DataFormat;

    // Lenient: an empty stream decodes to nothing.
    if data.is_empty() {
        return Ok(Vec::new());
    }

    // Plausible zlib header at `i`: CM (low nibble of CMF) is 8 (deflate) and
    // the FCHECK property holds (CMF<<8 | FLG divisible by 31).
    let plausible_zlib = |i: usize| {
        data.len() >= i + 2
            && data[i] & 0x0f == 8
            && ((data[i] as u32) << 8 | data[i + 1] as u32).is_multiple_of(31)
    };

    let mut zlib_err: Option<String> = None;
    if plausible_zlib(0) {
        match inflate_chunked(data, DataFormat::ZLibIgnoreChecksum, budget)? {
            InflateOutcome::Complete(out) => return Ok(out),
            InflateOutcome::Failed(partial, err) if !partial.is_empty() => {
                tracing::warn!(
                    "FlateDecode: zlib stream failed after {} bytes ({err}); keeping partial output",
                    partial.len()
                );
                return Ok(partial);
            }
            InflateOutcome::Failed(_, err) => zlib_err = Some(err),
        }
    }

    // The header was implausible (or decoded to nothing): look for a plausible
    // CMF/FLG pair after a bounded garbage/whitespace prefix.
    const MAX_HEADER_SCAN: usize = 64;
    if let Some(k) = (1..data.len().min(MAX_HEADER_SCAN)).find(|&k| plausible_zlib(k)) {
        match inflate_chunked(&data[k..], DataFormat::ZLibIgnoreChecksum, budget)? {
            InflateOutcome::Complete(out) => {
                tracing::warn!("FlateDecode: skipped {k} bytes of leading garbage");
                return Ok(out);
            }
            InflateOutcome::Failed(partial, err) if !partial.is_empty() => {
                tracing::warn!(
                    "FlateDecode: zlib stream at offset {k} failed ({err}); keeping {} partial bytes",
                    partial.len()
                );
                return Ok(partial);
            }
            InflateOutcome::Failed(..) => {}
        }
    }

    // Last resort: some writers emit raw deflate with no zlib wrapper.
    match inflate_chunked(data, DataFormat::Raw, budget)? {
        InflateOutcome::Complete(out) => {
            tracing::warn!("FlateDecode: decoded as raw deflate (missing zlib header)");
            Ok(out)
        }
        InflateOutcome::Failed(partial, err) if !partial.is_empty() => {
            tracing::warn!(
                "FlateDecode: raw deflate failed ({err}); keeping {} partial bytes",
                partial.len()
            );
            Ok(partial)
        }
        InflateOutcome::Failed(_, err) => Err(Error::StreamDecode(format!(
            "FlateDecode: {}",
            zlib_err.unwrap_or(err)
        ))),
    }
}

/// Lenient ASCIIHexDecode: whitespace is ignored anywhere, stray non-hex bytes
/// are skipped (warned, not fatal), and anything after the `>` EOD marker is
/// ignored, so partial/dirty streams still decode.
fn decode_ascii_hex(data: &[u8], budget: &mut DecodeBudget) -> Result<Vec<u8>> {
    // M7 Fix: Reserve budget upfront for worst-case output size (one byte per two input chars)
    let max_output = data.len().saturating_add(1) / 2;
    budget.reserve(max_output as u64)?;

    let mut output = Vec::with_capacity(data.len() / 2);
    let mut high: Option<u8> = None;
    let mut stray = 0usize;

    for &b in data {
        if b == b'>' {
            break; // EOD; bytes after it are ignored
        }
        if b.is_ascii_whitespace() || b == 0 {
            continue;
        }
        let nibble = match b {
            b'0'..=b'9' => b - b'0',
            b'a'..=b'f' => b - b'a' + 10,
            b'A'..=b'F' => b - b'A' + 10,
            _ => {
                stray += 1;
                continue;
            }
        };

        match high {
            None => high = Some(nibble),
            Some(h) => {
                output.push((h << 4) | nibble);
                high = None;
            }
        }
    }

    if let Some(h) = high {
        output.push(h << 4);
    }
    if stray > 0 {
        tracing::warn!("ASCIIHexDecode: ignored {stray} invalid byte(s)");
    }

    Ok(output)
}

/// Lenient ASCII85Decode: whitespace is ignored anywhere, stray bytes outside
/// the alphabet are skipped (warned, not fatal), and everything from the `~`
/// of the `~>` EOD marker on is ignored, salvaging partial output.
fn decode_ascii85(data: &[u8], budget: &mut DecodeBudget) -> Result<Vec<u8>> {
    // M6 Fix: charge the budget per decoded group, i.e. exactly the output.
    // A 'z' expands one byte to four, so reserving the 4x worst case up front
    // rejected ordinary streams (about 0.8x) beyond a quarter of the budget.
    let mut output = Vec::with_capacity(data.len() / 5 * 4);
    // u64 accumulator: a 5-char group of bytes near 'u' encodes a value just
    // above u32::MAX; the spec calls it invalid, but it must not overflow.
    let mut tuple: u64 = 0;
    let mut count = 0usize;
    let mut stray = 0usize;

    for &b in data {
        if b == b'~' {
            break; // start of the "~>" EOD marker; ignore it and the rest
        }
        if b.is_ascii_whitespace() || b == 0 {
            continue;
        }

        if b == b'z' && count == 0 {
            budget.reserve(4)?;
            output.extend_from_slice(&[0, 0, 0, 0]);
            continue;
        }

        if !(b'!'..=b'u').contains(&b) {
            stray += 1;
            continue;
        }

        tuple = tuple * 85 + (b - b'!') as u64;
        count += 1;

        if count == 5 {
            budget.reserve(4)?;
            let t = (tuple & 0xFFFF_FFFF) as u32;
            output.extend_from_slice(&t.to_be_bytes());
            tuple = 0;
            count = 0;
        }
    }

    // Handle remaining bytes
    if count > 1 {
        budget.reserve(count as u64 - 1)?;
        for _ in count..5 {
            tuple = tuple * 85 + 84; // pad with 'u'
        }
        let t = (tuple & 0xFFFF_FFFF) as u32;
        for i in 0..(count - 1) {
            output.push((t >> (24 - i * 8)) as u8);
        }
    }
    if stray > 0 {
        tracing::warn!("ASCII85Decode: ignored {stray} invalid byte(s)");
    }

    Ok(output)
}

/// H2 Fix: Validate JPEG dimensions before zune-jpeg allocates the output buffer.
/// A malformed JPEG header claiming 65535×65535×4 would trigger a ~16 GiB allocation
/// in `decode()`, bypassing all limits. Pre-validate against the active
/// `ParseLimits` pixel limit and reserve the decoded size from the budget before
/// calling decode.
fn validate_jpeg_dimensions(
    width: u16,
    height: u16,
    components: u8,
    max_image_pixels: u64,
    budget: &mut DecodeBudget,
) -> Result<()> {
    let w = width as u64;
    let h = height as u64;
    let c = components as u64;

    // The JPEG header is authoritative; the PDF image dictionary may disagree.
    let pixel_count = w.saturating_mul(h);
    if pixel_count > max_image_pixels {
        return Err(Error::StreamDecode(format!(
            "JPEG dimensions {w}×{h} exceed the {max_image_pixels}-pixel limit"
        )));
    }

    // Check decoded byte size (width × height × channels) against budget
    let decoded_size = pixel_count.saturating_mul(c);
    if decoded_size > budget.remaining {
        budget.exhausted = true;
        return Err(Error::StreamDecode(format!(
            "JPEG output {w}×{h}×{c} = {decoded_size} bytes exceeds remaining budget {}",
            budget.remaining
        )));
    }

    // Reserve budget before zune-jpeg allocates
    budget.reserve(decoded_size)?;
    Ok(())
}

fn decode_dct(
    data: &[u8],
    params: Option<&PdfDict>,
    max_image_pixels: u64,
    budget: &mut DecodeBudget,
) -> Result<Vec<u8>> {
    use zune_jpeg::zune_core::colorspace::ColorSpace;
    use zune_jpeg::zune_core::options::DecoderOptions;
    use zune_jpeg::JpegDecoder;

    let mut decoder = JpegDecoder::new(std::io::Cursor::new(data));

    // H2 Fix: Validate JPEG dimensions before decode to prevent allocation bomb
    decoder
        .decode_headers()
        .map_err(|e| Error::StreamDecode(format!("DCTDecode header parse failed: {e}")))?;
    let components = decoder.info().map_or(0, |info| info.components);
    if let Some(info) = decoder.info() {
        validate_jpeg_dimensions(
            info.width,
            info.height,
            info.components,
            max_image_pixels,
            budget,
        )?;
    }

    // ISO 32000-1 §7.4.8, Table 13: an Adobe APP14 marker records the
    // transform the encoder applied and overrides `/ColorTransform`, so the
    // entry only matters for a JPEG without one. Only the two defined values
    // change the default (pdf.js does the same).
    let color_transform = match adobe_color_transform(data) {
        Some(_) => None,
        None => params.and_then(|p| p.get_i64("ColorTransform").ok()),
    };

    // The components to emit untouched instead of zune-jpeg's RGB output,
    // and whether they are YCCK still to be turned into CMYK.
    let raw = match (components, decoder.input_colorspace()) {
        // Four-component JPEGs (plain CMYK, or YCCK — Adobe APP14 transform 2
        // or, without a marker, `/ColorTransform 1`) are emitted as raw CMYK,
        // 4 bytes/pixel, never colour-converted here: zune-jpeg's
        // CMYK/YCCK→RGB is the naïve `C·K/255` product (with a spurious
        // inversion on YCCK), which would bypass the DeviceCMYK conversion —
        // SWOP polynomial, ICCBased profile or output intent — and a
        // 4-component /Decode that the image decoder applies to CMYK samples.
        // The samples keep their stored polarity, as libjpeg delivers them: in
        // PDF an Adobe-inverted CMYK JPEG carries `/Decode [1 0 1 0 1 0 1 0]`
        // (the pdf.js/MuPDF convention).
        (4, Some(ColorSpace::YCCK)) => Some((ColorSpace::YCCK, true)),
        (4, Some(ColorSpace::CMYK)) => Some((ColorSpace::CMYK, color_transform == Some(1))),
        // `/ColorTransform 0` on a three-component JPEG without an Adobe
        // marker: the components were stored as RGB, not converted to YCbCr,
        // so they must not be converted back (zune-jpeg would, as it does for
        // any unmarked three-component JPEG not labelled R, G, B).
        // (Adobe APP14 transform 0 on three components needs nothing here:
        // zune-jpeg itself decodes those as stored RGB.)
        (3, Some(ColorSpace::YCbCr)) if color_transform == Some(0) => {
            Some((ColorSpace::YCbCr, false))
        }
        _ => None,
    };
    if let Some((cs, ycck)) = raw {
        let opts = DecoderOptions::default().jpeg_set_out_colorspace(cs);
        let mut raw = JpegDecoder::new_with_options(std::io::Cursor::new(data), opts);
        match raw.decode() {
            Ok(mut samples)
                if raw.output_colorspace() == Some(cs)
                    && samples.len().is_multiple_of(components as usize) =>
            {
                if ycck {
                    ycck_to_cmyk(&mut samples);
                }
                return Ok(samples);
            }
            // Unexpected output: fall back to the default decode rather than
            // mangle the data.
            Ok(_) => tracing::warn!("DCTDecode: unexpected raw {cs:?} output; decoding as RGB"),
            Err(e) => tracing::warn!("DCTDecode: raw {cs:?} decode failed ({e}); decoding as RGB"),
        }
    }

    decoder
        .decode()
        .map_err(|e| Error::StreamDecode(format!("DCTDecode: {e}")))
}

/// The colour transform recorded by a JPEG's Adobe APP14 marker
/// (0 = none, 1 = YCbCr, 2 = YCCK), if it carries one before its first scan.
///
/// Walks the marker segments the way zune-jpeg reads them (the last APP14
/// wins). Every step advances by at least one byte, so the scan is linear in
/// the header length and stops at a truncated segment.
fn adobe_color_transform(data: &[u8]) -> Option<u8> {
    if !data.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let mut transform = None;
    let mut i = 2;
    while i + 1 < data.len() {
        if data[i] != 0xFF {
            i += 1;
            continue;
        }
        match data[i + 1] {
            // Fill bytes before a marker.
            0xFF => i += 1,
            // Start of scan or end of image: the header is over.
            0xDA | 0xD9 => break,
            // Markers without a length field.
            0x00 | 0x01 | 0xD0..=0xD8 => i += 2,
            marker => {
                let (Some(&hi), Some(&lo)) = (data.get(i + 2), data.get(i + 3)) else {
                    break;
                };
                let len = usize::from(u16::from_be_bytes([hi, lo])).max(2);
                let Some(segment) = data.get(i + 4..i + 2 + len) else {
                    break;
                };
                // "Adobe", version (2), flags0 (2), flags1 (2), transform (1).
                if marker == 0xEE && segment.len() >= 12 && segment.starts_with(b"Adobe") {
                    transform = Some(segment[11]);
                }
                i += 2 + len;
            }
        }
    }
    transform
}

/// Convert raw upsampled Adobe YCCK samples (`Y, Cb, Cr, K` per pixel) to
/// CMYK in place, as libjpeg's YCCK→CMYK does.
///
/// In Adobe YCCK the chroma channels encode the *complement* of C/M/Y, so the
/// JFIF YCbCr→RGB output is the transmitted light: `C = 255 − R'`,
/// `M = 255 − G'`, `Y = 255 − B'`. The 4th channel is the black-ink amount
/// and passes through unchanged (`K_raw = 255` ⇒ full black).
fn ycck_to_cmyk(samples: &mut [u8]) {
    for px in samples.as_chunks_mut::<4>().0 {
        let (y, cb, cr) = (px[0] as f64, px[1] as f64, px[2] as f64);
        // JFIF YCbCr -> R'G'B' (transmitted light = complement of C/M/Y ink).
        let rp = (y + 1.402 * (cr - 128.0)).clamp(0.0, 255.0);
        let gp = (y - 0.344_136 * (cb - 128.0) - 0.714_136 * (cr - 128.0)).clamp(0.0, 255.0);
        let bp = (y + 1.772 * (cb - 128.0)).clamp(0.0, 255.0);
        px[0] = (255.0 - rp).round() as u8;
        px[1] = (255.0 - gp).round() as u8;
        px[2] = (255.0 - bp).round() as u8;
    }
}

fn decode_run_length(data: &[u8], budget: &mut DecodeBudget) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    let mut i = 0;

    while i < data.len() {
        let length_byte = data[i];
        i += 1;

        if length_byte == 128 {
            break; // EOD
        } else if length_byte < 128 {
            // Copy next (length_byte + 1) bytes literally
            let count = length_byte as usize + 1;
            if i + count > data.len() {
                return run_length_truncated(output);
            }
            // H1 Fix: Reserve budget before extending
            budget.reserve(count as u64)?;
            output.extend_from_slice(&data[i..i + count]);
            i += count;
        } else {
            // Repeat next byte (257 - length_byte) times
            let count = 257 - length_byte as usize;
            if i >= data.len() {
                return run_length_truncated(output);
            }
            // H1 Fix: Reserve budget before resizing
            budget.reserve(count as u64)?;
            let byte = data[i];
            i += 1;
            output.resize(output.len() + count, byte);
        }
    }

    Ok(output)
}

/// A run cut off by the end of the data: keep the runs decoded before it
/// (as pdf.js and hayro do, PDFBOX-3990), unless there are none.
fn run_length_truncated(output: Vec<u8>) -> Result<Vec<u8>> {
    if output.is_empty() {
        return Err(Error::StreamDecode("RunLengthDecode: truncated".into()));
    }
    tracing::warn!(
        "RunLengthDecode: truncated run; keeping {} decoded bytes",
        output.len()
    );
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    const LARGE_ALLOCATION: usize = 1024 * 1024;
    thread_local! {
        static LARGE_ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
    }
    struct Counting;
    fn record_allocation(size: usize) {
        if size >= LARGE_ALLOCATION {
            let _ = LARGE_ALLOCATIONS.try_with(|n| n.set(n.get().wrapping_add(1)));
        }
    }
    // SAFETY: all allocation operations forward pointers and layouts unchanged.
    // Const-initialized, non-dropping TLS does not allocate and isolates tests.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            record_allocation(layout.size());
            unsafe { System.alloc(layout) }
        }
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            record_allocation(layout.size());
            unsafe { System.alloc_zeroed(layout) }
        }
        unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
            unsafe { System.dealloc(p, layout) };
        }
        unsafe fn realloc(&self, p: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            record_allocation(size);
            unsafe { System.realloc(p, layout, size) }
        }
    }
    #[global_allocator]
    static ALLOCATOR: Counting = Counting;

    #[test]
    fn ycck_white_decodes_to_no_ink() {
        // Adobe white: Y=255, Cb=Cr=128 (neutral), K_raw=0 → CMYK all 0.
        let mut px = [255, 128, 128, 0];
        ycck_to_cmyk(&mut px);
        assert_eq!(px, [0, 0, 0, 0], "Adobe YCCK white must stay white");
    }

    #[test]
    fn ycck_black_channel_passes_through() {
        // K_raw is the black-ink amount, unchanged by the conversion.
        let mut px = [255, 128, 128, 255, 255, 128, 128, 128];
        ycck_to_cmyk(&mut px);
        assert_eq!(px, [0, 0, 0, 255, 0, 0, 0, 128]);
    }

    #[test]
    fn ycck_colored_pixel_recovers_cmy() {
        // Non-neutral chroma exercises the C/M/Y recovery:
        // R' = 200 + 1.402·22 ≈ 230.8, G' ≈ 200 + 9.6 − 15.7 ≈ 193.9,
        // B' = 200 − 49.6 ≈ 150.4.
        let mut px = [200, 100, 150, 50];
        ycck_to_cmyk(&mut px);
        assert_eq!(px, [24, 61, 105, 50]);
    }

    /// Smallest 4-component baseline JPEG (8x8, every coefficient 0 → each
    /// channel decodes to 128), optionally tagged with an Adobe APP14 marker.
    fn tiny_four_component_jpeg(adobe_transform: Option<u8>) -> Vec<u8> {
        let mut j = vec![0xFF, 0xD8];
        if let Some(transform) = adobe_transform {
            j.extend_from_slice(&[0xFF, 0xEE, 0x00, 0x0E]);
            j.extend_from_slice(b"Adobe");
            j.extend_from_slice(&[0x00, 0x64, 0x00, 0x00, 0x00, 0x00, transform]);
        }
        // DQT: table 0, all ones.
        j.extend_from_slice(&[0xFF, 0xDB, 0x00, 0x43, 0x00]);
        j.extend_from_slice(&[1; 64]);
        // SOF0: 8-bit, 8x8, 4 components, 1x1 sampling, quant table 0.
        j.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x14, 0x08, 0x00, 0x08, 0x00, 0x08, 0x04]);
        j.extend_from_slice(&[1, 0x11, 0, 2, 0x11, 0, 3, 0x11, 0, 4, 0x11, 0]);
        // DHT DC table 0: a single 1-bit code for category 0.
        j.extend_from_slice(&[0xFF, 0xC4, 0x00, 0x14, 0x00, 1]);
        j.extend_from_slice(&[0; 15]);
        j.push(0);
        // DHT AC table 0: a single 1-bit code for EOB (0x00).
        j.extend_from_slice(&[0xFF, 0xC4, 0x00, 0x14, 0x10, 1]);
        j.extend_from_slice(&[0; 15]);
        j.push(0);
        // SOS over all four components, then the entropy data: per component
        // DC "0" + AC EOB "0" = 8 zero bits in all, padded to one byte.
        j.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x0E, 0x04]);
        j.extend_from_slice(&[1, 0x00, 2, 0x00, 3, 0x00, 4, 0x00, 0x00, 0x3F, 0x00]);
        j.push(0x00);
        j.extend_from_slice(&[0xFF, 0xD9]);
        j
    }

    #[test]
    fn four_component_jpegs_decode_to_raw_cmyk() {
        // Plain CMYK (no marker, or Adobe transform 0): raw samples, 4 bytes
        // per pixel, no naïve CMYK→RGB product and no inversion.
        for transform in [None, Some(0)] {
            let jpeg = tiny_four_component_jpeg(transform);
            let out = decode_dct(&jpeg, None, u64::MAX, &mut DecodeBudget::new(1 << 20)).unwrap();
            assert_eq!(out.len(), 8 * 8 * 4, "{transform:?}");
            assert!(
                out.iter().all(|&v| v == 128),
                "{transform:?}: {:?}",
                &out[..4]
            );
        }
        // Adobe YCCK: neutral chroma at Y=128 → C=M=Y=127, K unchanged.
        let jpeg = tiny_four_component_jpeg(Some(2));
        let out = decode_dct(&jpeg, None, u64::MAX, &mut DecodeBudget::new(1 << 20)).unwrap();
        assert_eq!(out.len(), 8 * 8 * 4);
        assert_eq!(&out[..4], &[127, 127, 127, 128]);
    }

    /// An 8x8 three-component baseline JPEG (component ids 1, 2, 3, so not
    /// labelled R, G, B) whose stored samples are flat [`RAW_RGB`]: each
    /// component has only a DC coefficient of ±1 scaled by its own
    /// quantisation table. Optionally tagged with an Adobe APP14 marker.
    fn tiny_three_component_jpeg(adobe_transform: Option<u8>) -> Vec<u8> {
        let mut j = vec![0xFF, 0xD8];
        if let Some(transform) = adobe_transform {
            j.extend_from_slice(&[0xFF, 0xEE, 0x00, 0x0E]);
            j.extend_from_slice(b"Adobe");
            j.extend_from_slice(&[0x00, 0x64, 0x00, 0x00, 0x00, 0x00, transform]);
        }
        // DQT: tables 0–2, DC steps 240, 240, 80, every AC step 1.
        j.extend_from_slice(&[0xFF, 0xDB, 0x00, 0xC5]);
        for (table, dc_step) in [(0, 240), (1, 240), (2, 80)] {
            j.push(table);
            j.push(dc_step);
            j.extend_from_slice(&[1; 63]);
        }
        // SOF0: 8-bit, 8x8, 3 components, 1x1 sampling, one table each.
        j.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08, 0x00, 0x08, 0x00, 0x08, 0x03]);
        j.extend_from_slice(&[1, 0x11, 0, 2, 0x11, 1, 3, 0x11, 2]);
        // DHT DC table 0: a single 1-bit code for category 1 (a diff of ±1).
        j.extend_from_slice(&[0xFF, 0xC4, 0x00, 0x14, 0x00, 1]);
        j.extend_from_slice(&[0; 15]);
        j.push(1);
        // DHT AC table 0: a single 1-bit code for EOB (0x00).
        j.extend_from_slice(&[0xFF, 0xC4, 0x00, 0x14, 0x10, 1]);
        j.extend_from_slice(&[0; 15]);
        j.push(0);
        // SOS over the three components. Per component: DC code "0", the
        // diff bit (1 → +1, 0 → −1), AC EOB "0". DC +1, −1, +1 gives
        // 010 000 010, padded with 1s: 0100_0001 0111_1111.
        j.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x0C, 0x03]);
        j.extend_from_slice(&[1, 0x00, 2, 0x00, 3, 0x00, 0x00, 0x3F, 0x00]);
        j.extend_from_slice(&[0x41, 0x7F]);
        j.extend_from_slice(&[0xFF, 0xD9]);
        j
    }

    /// The stored samples of [`tiny_three_component_jpeg`]: 128 + DC/8.
    const RAW_RGB: [u8; 3] = [158, 98, 138];

    /// Decode `jpeg` as a `/DCTDecode` stream with optional `/ColorTransform`.
    fn decode_dct_stream(jpeg: &[u8], color_transform: Option<i64>) -> Vec<u8> {
        let mut dict = PdfDict::new();
        dict.insert(
            PdfName::new("Filter"),
            PdfObject::Name(PdfName::new("DCTDecode")),
        );
        if let Some(value) = color_transform {
            let mut parms = PdfDict::new();
            parms.insert(PdfName::new("ColorTransform"), PdfObject::Integer(value));
            dict.insert(PdfName::new("DecodeParms"), PdfObject::Dict(parms));
        }
        decode_stream(jpeg, &dict).unwrap()
    }

    fn assert_flat(out: &[u8], components: usize, expected: &[u8], what: &str) {
        assert_eq!(out.len(), 8 * 8 * components, "{what}");
        for px in out.chunks_exact(components) {
            assert_eq!(px, expected, "{what}");
        }
    }

    /// JFIF YCbCr → RGB of [`RAW_RGB`] read as Y, Cb, Cr: what a decoder
    /// that ignores `/ColorTransform 0` produces.
    fn converted_raw_rgb() -> [u8; 3] {
        let [y, cb, cr] = RAW_RGB.map(f64::from);
        [
            y + 1.402 * (cr - 128.0),
            y - 0.344_136 * (cb - 128.0) - 0.714_136 * (cr - 128.0),
            y + 1.772 * (cb - 128.0),
        ]
        .map(|v| v.round().clamp(0.0, 255.0) as u8)
    }

    fn assert_converted(out: &[u8], what: &str) {
        assert_eq!(out.len(), 8 * 8 * 3, "{what}");
        let expected = converted_raw_rgb();
        for px in out.as_chunks::<3>().0 {
            for (a, e) in px.iter().zip(expected) {
                assert!(a.abs_diff(e) <= 2, "{what}: {px:?} vs {expected:?}");
            }
        }
    }

    #[test]
    fn color_transform_0_keeps_stored_rgb() {
        // ISO 32000-1 Table 13: no YCbCr→RGB conversion, so the raw RGB
        // samples come out as stored rather than converted a second time.
        let out = decode_dct_stream(&tiny_three_component_jpeg(None), Some(0));
        assert_flat(&out, 3, &RAW_RGB, "/ColorTransform 0");
    }

    #[test]
    fn three_component_jpeg_converts_by_default() {
        // Default for three components is 1: YCbCr→RGB.
        let jpeg = tiny_three_component_jpeg(None);
        assert_converted(&decode_dct_stream(&jpeg, None), "no /ColorTransform");
        assert_converted(&decode_dct_stream(&jpeg, Some(1)), "/ColorTransform 1");
    }

    #[test]
    fn adobe_marker_overrides_color_transform() {
        // The marker records what the encoder did; /ColorTransform loses.
        let ycbcr = tiny_three_component_jpeg(Some(1));
        assert_converted(&decode_dct_stream(&ycbcr, Some(0)), "Adobe 1, /CT 0");
        let rgb = tiny_three_component_jpeg(Some(0));
        assert_flat(&decode_dct_stream(&rgb, None), 3, &RAW_RGB, "Adobe 0");
        assert_flat(
            &decode_dct_stream(&rgb, Some(1)),
            3,
            &RAW_RGB,
            "Adobe 0, /CT 1",
        );

        let cmyk = tiny_four_component_jpeg(Some(0));
        assert_flat(
            &decode_dct_stream(&cmyk, Some(1)),
            4,
            &[128; 4],
            "Adobe 0, /CT 1",
        );
    }

    #[test]
    fn color_transform_1_marks_unmarked_four_components_as_ycck() {
        // Without an Adobe marker four components default to plain CMYK; an
        // explicit /ColorTransform 1 says they were stored as YCCK.
        let jpeg = tiny_four_component_jpeg(None);
        assert_flat(&decode_dct_stream(&jpeg, None), 4, &[128; 4], "no /CT");
        assert_flat(&decode_dct_stream(&jpeg, Some(0)), 4, &[128; 4], "/CT 0");
        let ycck = [127, 127, 127, 128];
        assert_flat(&decode_dct_stream(&jpeg, Some(1)), 4, &ycck, "/CT 1");
    }

    #[test]
    fn adobe_transform_scan_handles_malformed_headers() {
        let marked = tiny_three_component_jpeg(Some(1));
        assert_eq!(adobe_color_transform(&marked), Some(1));
        assert_eq!(
            adobe_color_transform(&tiny_three_component_jpeg(None)),
            None
        );
        // Every truncation, a zero segment length and a missing SOI end the
        // scan without panicking.
        for end in 0..marked.len() {
            let _ = adobe_color_transform(&marked[..end]);
        }
        assert_eq!(adobe_color_transform(&[0xFF, 0xD8, 0xFF, 0xE0, 0, 0]), None);
        assert_eq!(adobe_color_transform(&marked[2..]), None);
    }

    #[test]
    fn flate_roundtrip() {
        use flate2::write::ZlibEncoder;
        use flate2::Compression;
        use std::io::Write;

        let original = b"Hello, zpdf! This is a test of FlateDecode.";
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(original).unwrap();
        let compressed = encoder.finish().unwrap();

        let decoded = {
            let mut budget = DecodeBudget::new(ParseLimits::default().max_decoded_stream_bytes);
            decode_flate(&compressed, &mut budget).unwrap()
        };
        assert_eq!(decoded, original);
    }

    /// Only the Adler-32 trailer is wrong: every byte must still decode, at
    /// sizes below, at and well above the 32 KiB inflate chunk.
    #[test]
    fn flate_ignores_bad_adler32() {
        use flate2::write::ZlibEncoder;
        use flate2::Compression;
        use std::io::Write;

        for len in [2_010usize, 32 * 1024, 100_032] {
            let original: Vec<u8> = (0..len).map(|i| (i * 7 % 251) as u8).collect();
            let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(&original).unwrap();
            let mut compressed = encoder.finish().unwrap();
            let n = compressed.len();
            for b in &mut compressed[n - 4..] {
                *b ^= 0xff;
            }
            let mut budget = DecodeBudget::new(ParseLimits::default().max_decoded_stream_bytes);
            assert_eq!(
                decode_flate(&compressed, &mut budget).unwrap(),
                original,
                "len {len}"
            );
        }
    }

    #[test]
    fn flate_keeps_all_output_before_corrupt_block() {
        // RFC 1951: a nonfinal stored block followed by reserved BTYPE=3.
        // The inflater can produce its whole 32 KiB dictionary before it
        // returns Data, so a smaller caller buffer loses the undrained tail.
        for len in [20_000u16, 32_768, 50_000] {
            let original: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let mut data = vec![0x78, 0x01, 0x00];
            data.extend_from_slice(&len.to_le_bytes());
            data.extend_from_slice(&(!len).to_le_bytes());
            data.extend_from_slice(&original);
            data.push(0x07);
            let mut budget = DecodeBudget::new(u64::from(len));
            let decoded = decode_flate(&data, &mut budget).unwrap();
            assert!(
                decoded == original,
                "decoded {} of {len} bytes",
                decoded.len()
            );
            let mut short = DecodeBudget::new(u64::from(len) - 1);
            assert!(decode_flate(&data, &mut short).is_err());
        }
    }

    #[test]
    fn flate_partial_salvage_on_truncation() {
        use flate2::write::ZlibEncoder;
        use flate2::Compression;
        use std::io::Write;

        // Deterministic, mostly-incompressible data so the compressed stream
        // is long and a truncation still leaves plenty of decodable input.
        let mut state = 0x2545F491u64;
        let original: Vec<u8> = (0..64 * 1024)
            .map(|_| {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (state >> 33) as u8
            })
            .collect();
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&original).unwrap();
        let compressed = encoder.finish().unwrap();

        let truncated = &compressed[..compressed.len() / 2];
        let decoded = {
            let mut budget = DecodeBudget::new(ParseLimits::default().max_decoded_stream_bytes);
            decode_flate(truncated, &mut budget).unwrap()
        };
        assert!(!decoded.is_empty(), "partial output must be salvaged");
        assert!(decoded.len() < original.len());
        assert_eq!(
            &original[..decoded.len()],
            &decoded[..],
            "salvaged bytes are a prefix"
        );
    }

    #[test]
    fn flate_raw_deflate_fallback() {
        use flate2::write::DeflateEncoder;
        use flate2::Compression;
        use std::io::Write;

        let original = b"raw deflate stream without a zlib wrapper".to_vec();
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&original).unwrap();
        let compressed = encoder.finish().unwrap();

        let decoded = {
            let mut budget = DecodeBudget::new(ParseLimits::default().max_decoded_stream_bytes);
            decode_flate(&compressed, &mut budget).unwrap()
        };
        assert_eq!(decoded, original);
    }

    #[test]
    fn flate_skips_leading_garbage() {
        use flate2::write::ZlibEncoder;
        use flate2::Compression;
        use std::io::Write;

        let original = b"zlib data behind a garbage prefix".to_vec();
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&original).unwrap();
        let compressed = encoder.finish().unwrap();

        // \r\n\xff: no byte pair in the prefix forms a plausible zlib header.
        let mut data = b"\r\n\xff".to_vec();
        data.extend_from_slice(&compressed);
        let decoded = {
            let mut budget = DecodeBudget::new(ParseLimits::default().max_decoded_stream_bytes);
            decode_flate(&data, &mut budget).unwrap()
        };
        assert_eq!(decoded, original);
    }

    #[test]
    fn flate_empty_input_is_empty_output() {
        assert_eq!(
            {
                let mut budget = DecodeBudget::new(ParseLimits::default().max_decoded_stream_bytes);
                decode_flate(&[], &mut budget).unwrap()
            },
            Vec::<u8>::new()
        );
    }

    #[test]
    fn flate_garbage_still_errors() {
        // Pure ASCII text: implausible zlib header, invalid deflate.
        assert!({
            let mut budget = DecodeBudget::new(ParseLimits::default().max_decoded_stream_bytes);
            decode_flate(b"this is not compressed data at all....", &mut budget).is_err()
        });
    }

    #[test]
    fn ascii_hex() {
        let decoded = {
            let mut budget = DecodeBudget::new(ParseLimits::default().max_decoded_stream_bytes);
            decode_ascii_hex(b"48 65 6C 6C 6F>", &mut budget).unwrap()
        };
        assert_eq!(decoded, b"Hello");
    }

    #[test]
    fn ascii_hex_tolerates_stray_bytes_and_data_after_eod() {
        // 'x'/'!' are not hex digits (skipped); '>' is EOD (rest ignored).
        let decoded = {
            let mut budget = DecodeBudget::new(ParseLimits::default().max_decoded_stream_bytes);
            decode_ascii_hex(b"48 65 x6C!6C 6F> trailing garbage \xff", &mut budget).unwrap()
        };
        assert_eq!(decoded, b"Hello");
    }

    fn limits_with_budget(bytes: u64) -> ParseLimits {
        ParseLimits {
            max_decoded_stream_bytes: bytes,
            ..ParseLimits::default()
        }
    }

    fn zlib(data: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(data).unwrap();
        enc.finish().unwrap()
    }

    /// The budget is charged with what a stream actually decodes to: ASCII85
    /// per decoded group (not 4x its input), a predictor only for growth.
    #[test]
    fn empty_filter_array_still_obeys_decoded_limit() {
        let mut dict = PdfDict::new();
        dict.insert(
            PdfName::new("Filter"),
            PdfObject::Array(vec![PdfObject::Name(PdfName::new("Crypt"))]),
        );
        let data = vec![0u8; 64];
        assert!(decode_stream_with_limits(&data, &dict, &limits_with_budget(32)).is_err());
        assert!(decode_stream_with_limits(&data, &dict, &limits_with_budget(64)).is_ok());

        dict.insert(PdfName::new("Filter"), PdfObject::Array(Vec::new()));
        assert!(decode_stream_with_limits(&data, &dict, &limits_with_budget(32)).is_err());
        assert!(decode_stream_with_limits(&data, &dict, &limits_with_budget(64)).is_ok());
    }

    #[test]
    fn decode_budget_charges_actual_output() {
        let mut dict = PdfDict::new();
        dict.insert(
            PdfName::new("Filter"),
            PdfObject::Name(PdfName::new("ASCII85Decode")),
        );
        let a85 = [b"9jqo^".repeat(60), b"~>".to_vec()].concat(); // 302 bytes -> 240
        let out = decode_stream_with_limits(&a85, &dict, &limits_with_budget(1000)).unwrap();
        assert_eq!(out.len(), 240);
        assert!(decode_stream_with_limits(&a85, &dict, &limits_with_budget(239)).is_err());

        // 100 rows of (filter byte + 9 samples): 1000 inflated bytes, 900 out.
        let rows: Vec<u8> = (0..100).flat_map(|_| [0u8; 10]).collect();
        let mut parms = PdfDict::new();
        parms.insert(PdfName::new("Predictor"), PdfObject::Integer(12));
        parms.insert(PdfName::new("Columns"), PdfObject::Integer(9));
        let mut dict = PdfDict::new();
        dict.insert(
            PdfName::new("Filter"),
            PdfObject::Name(PdfName::new("FlateDecode")),
        );
        dict.insert(PdfName::new("DecodeParms"), PdfObject::Dict(parms));
        let out =
            decode_stream_with_limits(&zlib(&rows), &dict, &limits_with_budget(1500)).unwrap();
        assert_eq!(out.len(), 900);
    }

    /// A partial last PNG row is padded to a full row; that growth is charged.
    #[test]
    fn padded_predictor_row_is_charged() {
        let mut parms = PdfDict::new();
        parms.insert(PdfName::new("Predictor"), PdfObject::Integer(12));
        parms.insert(PdfName::new("Columns"), PdfObject::Integer(65_536));
        parms.insert(PdfName::new("Colors"), PdfObject::Integer(4));
        let mut dict = PdfDict::new();
        dict.insert(
            PdfName::new("Filter"),
            PdfObject::Name(PdfName::new("FlateDecode")),
        );
        dict.insert(PdfName::new("DecodeParms"), PdfObject::Dict(parms));
        let data = zlib(&[0]);
        assert!(decode_stream_with_limits(&data, &dict, &limits_with_budget(100_000)).is_err());
        let out = decode_stream_with_limits(&data, &dict, &limits_with_budget(1 << 20)).unwrap();
        assert_eq!(out.len(), 65_536 * 4);
    }

    #[test]
    fn ascii85_basic() {
        // "Man " encodes to "9jqo^" in ASCII85
        let decoded = {
            let mut budget = DecodeBudget::new(ParseLimits::default().max_decoded_stream_bytes);
            decode_ascii85(b"9jqo^~>", &mut budget).unwrap()
        };
        assert_eq!(decoded, b"Man ");
    }

    #[test]
    fn ascii85_ignores_bytes_after_eod() {
        let decoded = {
            let mut budget = DecodeBudget::new(ParseLimits::default().max_decoded_stream_bytes);
            decode_ascii85(b"9jqo^~> stray bytes \xff\xfe after EOD", &mut budget).unwrap()
        };
        assert_eq!(decoded, b"Man ");
    }

    #[test]
    fn ascii85_skips_stray_bytes_and_whitespace() {
        // NUL and 0xFF are outside the alphabet: skipped, not fatal.
        // Whitespace inside a group is ignored.
        let decoded = {
            let mut budget = DecodeBudget::new(ParseLimits::default().max_decoded_stream_bytes);
            decode_ascii85(b"9j\x00qo\xff ^~>", &mut budget).unwrap()
        };
        assert_eq!(decoded, b"Man ");
    }

    #[test]
    fn ascii85_overflowing_group_does_not_panic() {
        // "uuuuu" encodes a value above u32::MAX — invalid per spec, but must
        // decode leniently (truncated) instead of overflowing.
        assert!({
            let mut budget = DecodeBudget::new(ParseLimits::default().max_decoded_stream_bytes);
            decode_ascii85(b"uuuuu~>", &mut budget).is_ok()
        });
    }

    #[test]
    fn run_length_literal_and_repeat() {
        // 2 literal bytes [0x41, 0x42], then repeat 0x43 three times, then EOD
        let data = [1, 0x41, 0x42, 254, 0x43, 128];
        let decoded = {
            let mut budget = DecodeBudget::new(ParseLimits::default().max_decoded_stream_bytes);
            decode_run_length(&data, &mut budget).unwrap()
        };
        assert_eq!(decoded, vec![0x41, 0x42, 0x43, 0x43, 0x43]);
    }

    #[test]
    fn run_length_truncated_keeps_decoded_prefix() {
        let mut budget = DecodeBudget::new(ParseLimits::default().max_decoded_stream_bytes);
        // A whole literal run, then a literal run promising 5 bytes but holding 2.
        assert_eq!(
            decode_run_length(&[1, 0x41, 0x42, 4, 0x43, 0x44], &mut budget).unwrap(),
            vec![0x41, 0x42]
        );
        // A repeat run with its byte missing.
        assert_eq!(
            decode_run_length(&[254, 0x43, 254], &mut budget).unwrap(),
            vec![0x43; 3]
        );
        // Nothing decodable at all is still an error.
        assert!(decode_run_length(&[4, 0x41], &mut budget).is_err());
    }

    #[test]
    fn png_predictor_none() {
        // 2 columns, 1 color, 8 bpc → row_bytes = 2, stride = 3
        // filter=0 (None): [0, 0x41, 0x42]
        let data = [0, 0x41, 0x42];
        let result =
            decode_png_predictor(&data, 1, 8, 2, &mut DecodeBudget::new(u64::MAX)).unwrap();
        assert_eq!(result, vec![0x41, 0x42]);
    }

    #[test]
    fn png_predictor_sub() {
        // filter=1 (Sub), bpp=1: each byte += left
        // row: [1, 10, 5, 3] → decoded: [10, 15, 18]
        let data = [1, 10, 5, 3];
        let result =
            decode_png_predictor(&data, 1, 8, 3, &mut DecodeBudget::new(u64::MAX)).unwrap();
        assert_eq!(result, vec![10, 15, 18]);
    }

    #[test]
    fn png_predictor_up() {
        // filter=2 (Up): each byte += above
        // row1: [0, 10, 20] → [10, 20]
        // row2: [2, 5, 3]   → [15, 23]
        let data = [0, 10, 20, 2, 5, 3];
        let result =
            decode_png_predictor(&data, 1, 8, 2, &mut DecodeBudget::new(u64::MAX)).unwrap();
        assert_eq!(result, vec![10, 20, 15, 23]);
    }

    #[test]
    fn png_predictor_paeth() {
        // filter=4 (Paeth), 1 color 8bpc 3 columns, bpp=1
        // row1: [0, 10, 20, 30]  → None: [10, 20, 30]
        // row2: [4, 5, 7, 3]     → Paeth reconstruction
        //   i=0: paeth(0, 10, 0)=10, 5+10=15
        //   i=1: paeth(15, 20, 10)=20, 7+20=27
        //   i=2: paeth(27, 30, 20)=30, 3+30=33
        let data = [0, 10, 20, 30, 4, 5, 7, 3];
        let result =
            decode_png_predictor(&data, 1, 8, 3, &mut DecodeBudget::new(u64::MAX)).unwrap();
        assert_eq!(result, vec![10, 20, 30, 15, 27, 33]);
    }

    #[test]
    fn tiff_predictor_reconstructs_packed_and_16_bit_samples() {
        // Each row restarts prediction. Low padding bits are not samples.
        let check = |bpc, colors, columns, encoded: &[u8], expected: &[u8]| {
            let mut params = PdfDict::new();
            for (key, value) in [
                ("Predictor", 2),
                ("BitsPerComponent", bpc),
                ("Colors", colors),
                ("Columns", columns),
            ] {
                params.insert(PdfName::new(key), PdfObject::Integer(value));
            }
            for (filter, data) in [
                ("FlateDecode", zlib(encoded)),
                ("LZWDecode", weezl_encode(encoded, 1)),
            ] {
                let mut dict = PdfDict::new();
                dict.insert(
                    PdfName::new("Filter"),
                    PdfObject::Name(PdfName::new(filter)),
                );
                dict.insert(PdfName::new("DecodeParms"), PdfObject::Dict(params.clone()));
                let limit = encoded.len() as u64;
                assert_eq!(
                    decode_stream_with_limits(&data, &dict, &limits_with_budget(limit)).unwrap(),
                    expected,
                    "{filter}, {bpc} bits"
                );
                assert!(
                    decode_stream_with_limits(&data, &dict, &limits_with_budget(limit - 1))
                        .is_err()
                );
            }
        };
        check(1, 1, 5, &[0xdd, 0x63], &[0x95, 0x43]);
        check(2, 2, 3, &[0xdb, 0x6f], &[0xd4, 0xaf]);
        check(
            4,
            3,
            3,
            &[0xf0, 0x72, 0xfa, 0xf2, 0xe5],
            &[0xf0, 0x71, 0xf1, 0x01, 0xf5],
        );
        // Carry across the low byte, wrap at 65536, and retain a partial final row.
        check(
            16,
            2,
            2,
            &[0, 255, 255, 254, 0, 2, 0, 3, 0, 1, 0, 2, 0, 3, 7],
            &[0, 255, 255, 254, 1, 1, 0, 1, 0, 1, 0, 2, 0, 4, 7],
        );
    }

    #[test]
    fn tiff_predictor_basic() {
        // 3 colors (RGB), 8bpc, 2 columns → row = 6 bytes
        // [R0,G0,B0, dR1,dG1,dB1] → [R0,G0,B0, R0+dR1, G0+dG1, B0+dB1]
        let data = [100, 150, 200, 10, 20, 30];
        let result = decode_tiff_predictor(data.to_vec(), 3, 8, 2).unwrap();
        assert_eq!(result, vec![100, 150, 200, 110, 170, 230]);
    }

    #[test]
    fn tiff_predictor_reuses_compact_samples_and_preserves_partial_rows() {
        let data = vec![250, 10, 20, 10, 250, 240, 1, 2, 3, 4];
        let pointer = data.as_ptr();
        let output = decode_tiff_predictor(data, 3, 8, 2).unwrap();
        assert_eq!(output.as_ptr(), pointer, "must reuse the filter output");
        assert_eq!(output, [250, 10, 20, 4, 4, 4, 1, 2, 3, 5]);
        for (bpc, expected) in [
            (1, [0xe6, 0x0a, 0x14]),
            (2, [0xf9, 0xea, 0x14]),
            (4, [0xfa, 0x09, 0xb4]),
            (16, [250, 10, 20]),
        ] {
            let data = vec![250, 10, 20];
            let pointer = data.as_ptr();
            let output = decode_tiff_predictor(data, 3, bpc, 2).unwrap();
            assert_eq!(output.as_ptr(), pointer);
            assert_eq!(output, expected);
        }
        assert!(decode_tiff_predictor(Vec::new(), 1, 8, 1)
            .unwrap()
            .is_empty());
        assert!(decode_tiff_predictor(vec![1], 0, 8, 1).is_err());
        assert!(decode_tiff_predictor(vec![1], 1, 8, 0).is_err());
        assert!(decode_tiff_predictor(vec![1], usize::MAX, 8, 2).is_err());
        assert!(decode_tiff_predictor(vec![1], 1, 16, usize::MAX).is_err());
    }

    #[test]
    fn tiff_predictor_keeps_filter_budget_and_chain_semantics() {
        let mut params = PdfDict::new();
        params.insert(PdfName::new("Predictor"), PdfObject::Integer(2));
        params.insert(PdfName::new("Columns"), PdfObject::Integer(3));
        let mut dict = PdfDict::new();
        dict.insert(
            PdfName::new("Filter"),
            PdfObject::Name(PdfName::new("FlateDecode")),
        );
        dict.insert(PdfName::new("DecodeParms"), PdfObject::Dict(params));
        let encoded = zlib(&[250, 10, 5, 1, 2]);
        assert_eq!(
            decode_stream_with_limits(&encoded, &dict, &limits_with_budget(5)).unwrap(),
            [250, 4, 9, 1, 3]
        );
        assert!(decode_stream_with_limits(&encoded, &dict, &limits_with_budget(4)).is_err());
        // The following filter must see reconstructed ASCIIHex samples, not
        // the original differenced bytes: [52, 253, 13] -> "41>" -> "A".
        dict.insert(
            PdfName::new("Filter"),
            PdfObject::Array(vec![
                PdfObject::Name(PdfName::new("FlateDecode")),
                PdfObject::Name(PdfName::new("ASCIIHexDecode")),
            ]),
        );
        let params = dict.get("DecodeParms").unwrap().clone();
        dict.insert(
            PdfName::new("DecodeParms"),
            PdfObject::Array(vec![params, PdfObject::Null]),
        );
        // ASCIIHex reserves its conservative two-byte output allowance.
        assert_eq!(
            decode_stream_with_limits(&zlib(&[52, 253, 13]), &dict, &limits_with_budget(5))
                .unwrap(),
            b"A"
        );
        assert!(
            decode_stream_with_limits(&zlib(&[52, 253, 13]), &dict, &limits_with_budget(4))
                .is_err()
        );
    }

    #[test]
    fn tiff_predictor_rejects_invalid_parameters_before_copying_samples() {
        for (colors, columns) in [(0, 1), (1, 0), (usize::MAX, 2)] {
            let mut data = Vec::with_capacity(2 * LARGE_ALLOCATION);
            data.resize(LARGE_ALLOCATION, 1);
            let before = LARGE_ALLOCATIONS.with(Cell::get);
            let output = decode_tiff_predictor(data, colors, 8, columns);
            let copies = LARGE_ALLOCATIONS.with(Cell::get).wrapping_sub(before);
            assert!(output.is_err());
            assert_eq!(copies, 0, "invalid parameters must not copy the samples");
        }
    }

    #[test]
    fn tiff_predictor_compacts_overallocated_samples_including_noop_paths() {
        for (bpc, expected) in [
            (1, [0xba, 0x0a, 0x14]),
            (2, [0xe2, 0x0a, 0x18]),
            (4, [0xf9, 0x9a, 0x15]),
            (8, [250, 4, 24]),
            (12, [250, 10, 20]),
            (16, [250, 10, 20]),
        ] {
            let mut data = Vec::with_capacity(64);
            data.extend_from_slice(&[250, 10, 20]);
            let output = decode_tiff_predictor(data, 1, bpc, 3).unwrap();
            assert_eq!(output, expected);
            assert_eq!(output.capacity(), output.len());
        }
        // Unsupported bit depths remain no-ops even with invalid row sizes.
        let output = decode_tiff_predictor(vec![1], 0, 12, 0).unwrap();
        assert_eq!(output, [1]);
        let empty = decode_tiff_predictor(Vec::with_capacity(64), 1, 8, 1).unwrap();
        assert_eq!(empty.capacity(), 0);
    }

    #[test]
    fn predictor_noop_paths_preserve_compact_output_for_wrapped_values() {
        for predictor in [1, (1_i64 << 32) + 1, (1_i64 << 32) + 3] {
            let mut params = PdfDict::new();
            params.insert(PdfName::new("Predictor"), PdfObject::Integer(predictor));
            let mut data = Vec::with_capacity(64);
            data.extend_from_slice(&[1, 2, 3]);
            let output = apply_predictor(data, &params, &mut DecodeBudget::new(0)).unwrap();
            assert_eq!(output, [1, 2, 3]);
            assert_eq!(output.capacity(), output.len());
        }
    }

    // --- LZWDecode ---

    #[test]
    fn lzw_canonical_vector() {
        // Classic ISO 32000 / Adobe LZW example. 9-bit codes, MSB-first:
        //   256 (Clear), 45 ('-'), 258 (KwKwK -> "--"), 259 ("---"),
        //   65 ('A'), 259 ("---"), 66 ('B'), 257 (EOD)
        let data = [0x80, 0x0B, 0x60, 0x50, 0x22, 0x0C, 0x0C, 0x85, 0x01];
        let mut budget = DecodeBudget::new(ParseLimits::default().max_decoded_stream_bytes);
        let decoded = lzw_decode(&data, 1, &mut budget).unwrap();
        assert_eq!(decoded, b"-----A---B");
    }

    #[test]
    fn lzw_via_apply_filter_default_early_change() {
        let data = [0x80, 0x0B, 0x60, 0x50, 0x22, 0x0C, 0x0C, 0x85, 0x01];
        let name = PdfName::new("LZWDecode");
        let mut budget = DecodeBudget::new(ParseLimits::default().max_decoded_stream_bytes);
        let out = apply_filter(&name, &data, None, &ParseLimits::default(), &mut budget).unwrap();
        assert_eq!(out, b"-----A---B");
    }

    #[test]
    fn lzw_stops_at_end_without_eod() {
        // Truncated before EOD; should decode the leading symbols and stop cleanly.
        let data = [0x80, 0x0B, 0x60, 0x50];
        let mut budget = DecodeBudget::new(ParseLimits::default().max_decoded_stream_bytes);
        let out = lzw_decode(&data, 1, &mut budget).unwrap();
        assert!(out.starts_with(b"-"));
    }

    #[test]
    fn lzw_empty_input() {
        let mut budget = DecodeBudget::new(ParseLimits::default().max_decoded_stream_bytes);
        assert_eq!(lzw_decode(&[], 1, &mut budget).unwrap(), Vec::<u8>::new());
    }

    /// Encode with weezl (an independent, spec-conformant LZW producer) so the
    /// decoder is validated against an EXTERNAL reference rather than its own
    /// paired encoder. weezl's TIFF size-switch == PDF EarlyChange=1; its plain
    /// MSB encoder == EarlyChange=0. Verified: weezl(tiff) output of the canonical
    /// vector decodes to "-----A---B" here.
    fn weezl_encode(data: &[u8], early_change: i64) -> Vec<u8> {
        use weezl::{encode::Encoder, BitOrder};
        let mut enc = if early_change == 0 {
            Encoder::new(BitOrder::Msb, 8)
        } else {
            Encoder::with_tiff_size_switch(BitOrder::Msb, 8)
        };
        enc.encode(data).expect("weezl encode")
    }

    #[test]
    fn lzw_roundtrip_against_weezl() {
        // Cross every width boundary (9->10->11->12) and the 4096 auto-clear,
        // for both EarlyChange settings, against an external reference encoder.
        let mut budget = DecodeBudget::new(ParseLimits::default().max_decoded_stream_bytes);
        for ec in [1i64, 0] {
            for &len in &[0usize, 1, 300, 600, 1200, 3000, 5000, 9000] {
                // Mix of low- and high-entropy bytes to grow the dictionary.
                let input: Vec<u8> = (0..len).map(|i| ((i * 7 + i / 11) % 251) as u8).collect();
                let encoded = weezl_encode(&input, ec);
                let decoded = lzw_decode(&encoded, ec, &mut budget).unwrap();
                assert_eq!(decoded, input, "ec={ec} len={len}");
            }
        }
    }

    #[test]
    fn lzw_single_byte_run_roundtrip_against_weezl() {
        // A long single-symbol run exercises the KwKwK path heavily.
        let input = vec![b'A'; 5000];
        let mut budget = DecodeBudget::new(ParseLimits::default().max_decoded_stream_bytes);
        for ec in [1i64, 0] {
            let encoded = weezl_encode(&input, ec);
            assert_eq!(
                lzw_decode(&encoded, ec, &mut budget).unwrap(),
                input,
                "ec={ec}"
            );
        }
    }

    #[test]
    fn decoded_limit_applies_without_filters() {
        let limits = ParseLimits {
            max_decoded_stream_bytes: 3,
            ..ParseLimits::default()
        };
        let err = decode_stream_with_limits(b"four", &PdfDict::new(), &limits).unwrap_err();
        assert!(matches!(err, Error::StreamSizeLimit(3)));
    }

    #[test]
    fn jpeg_dimensions_honor_custom_pixel_limit() {
        let mut budget = DecodeBudget::new(1024);
        let err = validate_jpeg_dimensions(2, 2, 3, 3, &mut budget).unwrap_err();
        assert!(err.to_string().contains("3-pixel limit"));

        let mut budget = DecodeBudget::new(1024);
        validate_jpeg_dimensions(2, 2, 3, 4, &mut budget).unwrap();
    }

    #[test]
    fn jpx_passthrough_consumes_decode_budget() {
        let mut dict = PdfDict::new();
        dict.insert(
            PdfName::new("Filter"),
            PdfObject::Name(PdfName::new("JPXDecode")),
        );
        let limits = ParseLimits {
            max_decoded_stream_bytes: 3,
            ..ParseLimits::default()
        };
        assert!(decode_stream_with_limits(b"four", &dict, &limits).is_err());
    }
}

#[cfg(test)]
mod png_reference_tests;

#[cfg(test)]
mod borrowed_tests {
    use super::*;
    use std::borrow::Cow;

    #[test]
    fn passthrough_borrows_and_still_charges_limits() {
        let data = b"opaque codestream";
        for filter in [None, Some("Crypt"), Some("JPXDecode"), Some("")] {
            let mut dict = PdfDict::new();
            if let Some(name) = filter {
                dict.insert(
                    PdfName::new("Filter"),
                    if name.is_empty() {
                        PdfObject::Array(vec![])
                    } else {
                        PdfObject::Name(PdfName::new(name))
                    },
                );
            }
            let mut limits = ParseLimits::default();
            let decoded = decode_stream_borrowed_with_limits(data, &dict, &limits).unwrap();
            assert!(matches!(decoded, Cow::Borrowed(bytes) if bytes.as_ptr() == data.as_ptr()));
            limits.max_decoded_stream_bytes = data.len() as u64 - 1;
            assert!(decode_stream_borrowed_with_limits(data, &dict, &limits).is_err());
        }
        let mut dict = PdfDict::new();
        dict.insert(
            PdfName::new("Filter"),
            PdfObject::Array(vec![
                PdfObject::Name(PdfName::new("ASCIIHexDecode")),
                PdfObject::Name(PdfName::new("JPXDecode")),
            ]),
        );
        let mut limits = ParseLimits {
            max_decoded_stream_bytes: 7,
            ..Default::default()
        };
        assert!(
            matches!(decode_stream_borrowed_with_limits(b"414243>", &dict, &limits).unwrap(), Cow::Owned(bytes) if bytes == b"ABC")
        );
        limits.max_decoded_stream_bytes = 6;
        assert!(decode_stream_borrowed_with_limits(b"414243>", &dict, &limits).is_err());
    }
}
