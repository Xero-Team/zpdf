use zpdf_core::{PdfName, PdfObject, PdfString};

/// A token from a PDF content stream: either an operand or an operator.
#[derive(Debug, Clone)]
pub enum ContentToken {
    Operand(PdfObject),
    Operator(String),
    /// An inline image (`BI … ID <binary> EI`) with its raw parameter dict
    /// (abbreviated keys/values not yet normalized) and the raw sample bytes.
    InlineImage {
        dict: zpdf_core::PdfDict,
        data: Vec<u8>,
    },
}

/// Internal tokens borrow ordinary ASCII operators from the input. The owned
/// public token API remains available for callers that retain tokens.
pub(crate) enum BorrowedContentToken<'a> {
    Operand(PdfObject),
    Operator(std::borrow::Cow<'a, str>),
    InlineImage {
        dict: zpdf_core::PdfDict,
        data: Vec<u8>,
    },
}

impl BorrowedContentToken<'_> {
    fn into_owned(self) -> ContentToken {
        match self {
            Self::Operand(obj) => ContentToken::Operand(obj),
            Self::Operator(op) => ContentToken::Operator(op.into_owned()),
            Self::InlineImage { dict, data } => ContentToken::InlineImage { dict, data },
        }
    }
}

/// Maximum array/dict nesting depth in a content stream. Real content is shallow;
/// this only exists to bound recursion so adversarial deeply-nested input cannot
/// overflow the native stack.
const MAX_CONTENT_DEPTH: u32 = 200;
/// Aggregate number of objects retained inside array/dictionary operands. This
/// closes the gap left by an operand-count limit: one operand can otherwise be
/// an array containing millions of heap-allocated objects.
const MAX_RETAINED_OBJECTS: usize = 100_000;
/// Names and operators are identifiers, not bulk data. Bound their owned copy
/// while still scanning the full token so malformed input always advances.
const MAX_CONTENT_NAME_BYTES: usize = 64 * 1024;
const MAX_CONTENT_OPERATOR_BYTES: usize = 256;
const MAX_CONTENT_STRING_BYTES: usize = 16 * 1024 * 1024;
const EI_TOKEN_BYTES: usize = 4 * 1024;
const EI_BINARY_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum TokenMode {
    /// Only top-level operators in the actual stream can start an image
    /// or change the enclosing compatibility section.
    Content,
    /// Look-ahead and nested operands read `BI` as an ordinary operator.
    Lexical,
}

/// Exact powers of 10 in IEEE-754 `f64` (`10^0` through `10^22`, since
/// `5^22 < 2^53`). Used by `ContentTokenizer::read_number` for a 0-ULP
/// allocation-free fast path.
#[rustfmt::skip]
const POW10_F64: [f64; 23] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11,
    1e12, 1e13, 1e14, 1e15, 1e16, 1e17, 1e18, 1e19, 1e20, 1e21, 1e22,
];

/// Tokenizer for PDF content streams.
/// Content streams contain sequences of: operand* operator
pub struct ContentTokenizer<'a> {
    data: &'a [u8],
    pos: usize,
    /// Current array/dict nesting depth (see `MAX_CONTENT_DEPTH`).
    depth: u32,
    compatibility_depth: u32,
    /// Objects retained by nested arrays/dicts over this tokenizer's lifetime.
    retained_objects: usize,
    diagnostics: zpdf_core::ProcessingDiagnostics,
}

impl<'a> ContentTokenizer<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            depth: 0,
            compatibility_depth: 0,
            retained_objects: 0,
            diagnostics: Default::default(),
        }
    }

    /// Known token damage or bounded truncation encountered so far.
    pub fn diagnostics(&self) -> zpdf_core::ProcessingDiagnostics {
        self.diagnostics
    }

    fn malformed(&mut self) {
        self.diagnostics.malformed_content = self.diagnostics.malformed_content.saturating_add(1);
    }

    fn peek(&self) -> Option<u8> {
        self.data.get(self.pos).copied()
    }

    fn is_eof(&self) -> bool {
        self.pos >= self.data.len()
    }

    fn starts_keyword(&self, keyword: &[u8]) -> bool {
        let Some(rest) = self.data.get(self.pos..) else {
            return false;
        };
        rest.starts_with(keyword)
            && rest
                .get(keyword.len())
                .is_none_or(|&b| is_whitespace(b) || is_delimiter(b))
    }

    /// Probe just the first parameter or `ID` after a lexical `BI`.
    /// A clipped prefix of `ID` (including its missing delimiter) is undecided.
    fn inline_image_header_follows(&mut self, clipped: bool) -> Option<bool> {
        self.skip_whitespace();
        if clipped && b"ID".starts_with(&self.data[self.pos..]) {
            return None;
        }
        Some(self.peek() == Some(b'/') || self.starts_keyword(b"ID"))
    }

    fn retain_slot(&mut self) -> bool {
        if self.retained_objects >= MAX_RETAINED_OBJECTS {
            self.diagnostics.resource_limit_reached = true;
            return false;
        }
        self.retained_objects += 1;
        true
    }

    fn skip_whitespace(&mut self) {
        while let Some(b) = self.peek() {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b'\x00' | b'\x0c') {
                self.pos += 1;
            } else if b == b'%' {
                self.pos += 1;
                while let Some(c) = self.peek() {
                    self.pos += 1;
                    if c == b'\r' || c == b'\n' {
                        break;
                    }
                }
            } else {
                break;
            }
        }
    }

    pub fn next_token(&mut self) -> Option<ContentToken> {
        self.next_borrowed().map(BorrowedContentToken::into_owned)
    }

    /// Iterator recovery semantics, also used by the interpreter's borrowed path.
    pub(crate) fn next_borrowed_recovering(&mut self) -> Option<BorrowedContentToken<'a>> {
        self.read_recovering(TokenMode::Content)
    }

    fn read_recovering(&mut self, mode: TokenMode) -> Option<BorrowedContentToken<'a>> {
        loop {
            let before = self.pos;
            if let Some(token) = self.read_token(mode) {
                return Some(token);
            }
            if self.is_eof() {
                return None;
            }
            if self.pos == before {
                self.pos += 1;
            }
        }
    }

    pub(crate) fn next_borrowed(&mut self) -> Option<BorrowedContentToken<'a>> {
        self.read_token(TokenMode::Content)
    }

    fn read_token(&mut self, mode: TokenMode) -> Option<BorrowedContentToken<'a>> {
        self.skip_whitespace();

        if self.is_eof() {
            return None;
        }

        let b = self.peek().unwrap();

        match b {
            b'0'..=b'9' | b'+' | b'-' | b'.' => {
                let obj = self.read_number();
                Some(BorrowedContentToken::Operand(obj))
            }
            b'/' => {
                let name = self.read_name();
                Some(BorrowedContentToken::Operand(PdfObject::Name(name)))
            }
            b'(' => {
                let s = self.read_literal_string();
                Some(BorrowedContentToken::Operand(PdfObject::String(s)))
            }
            b'<' => {
                if self.data.get(self.pos + 1) == Some(&b'<') {
                    Some(BorrowedContentToken::Operand(self.read_dict()))
                } else {
                    let s = self.read_hex_string();
                    Some(BorrowedContentToken::Operand(PdfObject::String(s)))
                }
            }
            b'[' => {
                let arr = self.read_array();
                Some(BorrowedContentToken::Operand(PdfObject::Array(arr)))
            }
            b't' if self.starts_keyword(b"true") => {
                self.pos += 4;
                Some(BorrowedContentToken::Operand(PdfObject::Bool(true)))
            }
            b'f' if self.starts_keyword(b"false") => {
                self.pos += 5;
                Some(BorrowedContentToken::Operand(PdfObject::Bool(false)))
            }
            b'n' if self.starts_keyword(b"null") => {
                self.pos += 4;
                Some(BorrowedContentToken::Operand(PdfObject::Null))
            }
            _ if b.is_ascii_alphabetic() || b == b'\'' || b == b'"' || b == b'*' => {
                let op = self.read_operator();
                if mode == TokenMode::Content {
                    match op.as_ref() {
                        "BI" => return Some(self.read_inline_image()),
                        "BX" => {
                            self.compatibility_depth = self.compatibility_depth.saturating_add(1)
                        }
                        "EX" => {
                            self.compatibility_depth = self.compatibility_depth.saturating_sub(1)
                        }
                        _ => {}
                    }
                } else if self.depth > 0 && op == "BI" {
                    // An image cannot be an operand of an array or dictionary.
                    self.malformed();
                }
                Some(BorrowedContentToken::Operator(op))
            }
            _ => {
                self.malformed();
                self.pos += 1;
                None
            }
        }
    }

    fn read_number(&mut self) -> PdfObject {
        let start = self.pos;
        let bytes = self.data;
        let len = bytes.len();
        let mut pos = start;

        let negative = if pos < len {
            match bytes[pos] {
                b'-' => {
                    pos += 1;
                    true
                }
                b'+' => {
                    pos += 1;
                    false
                }
                _ => false,
            }
        } else {
            false
        };

        let mut mantissa: u64 = 0;
        let mut sig_digits: u32 = 0;
        let mut frac_digits: u32 = 0;
        let mut any_digit = false;
        let mut has_dot = false;
        let mut stray_minus = false;
        let mut u64_overflow = false;

        while pos < len {
            let b = bytes[pos];
            if b.is_ascii_digit() {
                any_digit = true;
                if has_dot {
                    frac_digits = frac_digits.saturating_add(1);
                }
                let d = (b - b'0') as u64;
                if sig_digits != 0 || d != 0 {
                    if sig_digits < 19 {
                        mantissa = mantissa * 10 + d;
                        sig_digits += 1;
                    } else if !u64_overflow {
                        match mantissa.checked_mul(10).and_then(|v| v.checked_add(d)) {
                            Some(v) => {
                                mantissa = v;
                                sig_digits += 1;
                            }
                            None => u64_overflow = true,
                        }
                    }
                }
                pos += 1;
            } else if b == b'.' && !has_dot {
                has_dot = true;
                pos += 1;
            } else if b == b'-' {
                // A minus sign inside a number (`12.5-`) is ignored, as Adobe
                // Reader and pdf.js do, rather than starting a new operand.
                stray_minus = true;
                pos += 1;
            } else {
                break;
            }
        }

        self.pos = pos;
        if stray_minus {
            self.malformed();
        }
        if !any_digit {
            self.malformed();
            return if has_dot {
                PdfObject::Real(0.0)
            } else {
                PdfObject::Integer(0)
            };
        }

        if !has_dot {
            if !u64_overflow {
                if !negative && mantissa <= i64::MAX as u64 {
                    return PdfObject::Integer(mantissa as i64);
                }
                if negative && mantissa <= i64::MIN.unsigned_abs() {
                    return PdfObject::Integer(mantissa.wrapping_neg() as i64);
                }
            }
            // Integer overflow falls back to f64 (ISO 32000-1 §7.3.3).
            return self.parse_real_fallback(&bytes[start..pos], stray_minus);
        }

        // Exact IEEE-754 fast path: every <= 15-digit mantissa (< 2^53) and
        // every power of ten up to 10^22 are exact in f64, so a single division
        // produces the exact correctly rounded f64 bit-for-bit identical to
        // `str::parse::<f64>()` (covers <= 9 fractional digits and beyond).
        if !u64_overflow && sig_digits <= 15 && (frac_digits as usize) < POW10_F64.len() {
            let v = (mantissa as f64) / POW10_F64[frac_digits as usize];
            return PdfObject::Real(if negative { -v } else { v });
        }

        self.parse_real_fallback(&bytes[start..pos], stray_minus)
    }

    #[cold]
    #[inline(never)]
    fn parse_real_fallback(&mut self, raw: &[u8], stray_minus: bool) -> PdfObject {
        let filtered: std::borrow::Cow<[u8]> = if stray_minus {
            let (sign, digits) = raw.split_at(1);
            let digits = digits.iter().filter(|&&b| b != b'-');
            sign.iter()
                .chain(digits)
                .copied()
                .collect::<Vec<u8>>()
                .into()
        } else {
            raw.into()
        };
        let s = std::str::from_utf8(&filtered).unwrap_or("0");
        PdfObject::Real(
            s.parse::<f64>()
                .ok()
                .filter(|n| n.is_finite())
                .unwrap_or_else(|| {
                    self.malformed();
                    0.0
                }),
        )
    }

    fn read_name(&mut self) -> PdfName {
        self.pos += 1; // skip '/'
        let start = self.pos;
        while let Some(b) = self.peek() {
            if is_delimiter(b) || is_whitespace(b) {
                break;
            }
            self.pos += 1;
        }
        let raw = &self.data[start..self.pos];
        if raw.len() > MAX_CONTENT_NAME_BYTES {
            self.diagnostics.resource_limit_reached = true;
        }
        PdfName::new(decode_name(&raw[..raw.len().min(MAX_CONTENT_NAME_BYTES)]))
    }

    fn read_literal_string(&mut self) -> PdfString {
        self.pos += 1; // skip '('
        let mut buf = Vec::new();
        let mut depth = 1u32;
        while let Some(b) = self.data.get(self.pos).copied() {
            self.pos += 1;
            match b {
                b'(' => {
                    depth += 1;
                    push_string_byte(&mut buf, &mut self.diagnostics, b'(');
                }
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    push_string_byte(&mut buf, &mut self.diagnostics, b')');
                }
                b'\\' => {
                    if let Some(&esc) = self.data.get(self.pos) {
                        self.pos += 1;
                        match esc {
                            b'n' => push_string_byte(&mut buf, &mut self.diagnostics, b'\n'),
                            b'r' => push_string_byte(&mut buf, &mut self.diagnostics, b'\r'),
                            b't' => push_string_byte(&mut buf, &mut self.diagnostics, b'\t'),
                            b'b' => push_string_byte(&mut buf, &mut self.diagnostics, 0x08),
                            b'f' => push_string_byte(&mut buf, &mut self.diagnostics, 0x0c),
                            b'(' => push_string_byte(&mut buf, &mut self.diagnostics, b'('),
                            b')' => push_string_byte(&mut buf, &mut self.diagnostics, b')'),
                            b'\\' => push_string_byte(&mut buf, &mut self.diagnostics, b'\\'),
                            // Line continuation: a backslash before an EOL is elided.
                            b'\n' => {}
                            b'\r' => {
                                if self.data.get(self.pos) == Some(&b'\n') {
                                    self.pos += 1;
                                }
                            }
                            // Octal escape: \ddd (1-3 octal digits).
                            b'0'..=b'7' => {
                                let mut val = (esc - b'0') as u16;
                                for _ in 0..2 {
                                    match self.data.get(self.pos) {
                                        Some(&d @ b'0'..=b'7') => {
                                            val = val * 8 + (d - b'0') as u16;
                                            self.pos += 1;
                                        }
                                        _ => break,
                                    }
                                }
                                push_string_byte(&mut buf, &mut self.diagnostics, val as u8);
                            }
                            _ => push_string_byte(&mut buf, &mut self.diagnostics, esc),
                        }
                    }
                }
                // ISO 32000-1 §7.3.4.2: a raw CR or CRLF represents one LF.
                b'\r' => {
                    if self.peek() == Some(b'\n') {
                        self.pos += 1;
                    }
                    push_string_byte(&mut buf, &mut self.diagnostics, b'\n');
                }
                _ => push_string_byte(&mut buf, &mut self.diagnostics, b),
            }
        }
        if depth != 0 {
            self.malformed();
        }
        PdfString::new(buf)
    }

    fn read_hex_string(&mut self) -> PdfString {
        self.pos += 1; // skip '<'
        let mut buf = Vec::new();
        let mut high: Option<u8> = None;
        let mut closed = false;
        while let Some(&b) = self.data.get(self.pos) {
            self.pos += 1;
            if b == b'>' {
                closed = true;
                break;
            }
            if is_whitespace(b) {
                continue;
            }
            let nibble = match b {
                b'0'..=b'9' => b - b'0',
                b'a'..=b'f' => b - b'a' + 10,
                b'A'..=b'F' => b - b'A' + 10,
                _ => {
                    self.malformed();
                    continue;
                }
            };
            match high {
                None => high = Some(nibble),
                Some(h) => {
                    push_string_byte(&mut buf, &mut self.diagnostics, (h << 4) | nibble);
                    high = None;
                }
            }
        }
        if !closed {
            self.malformed();
        }
        if let Some(h) = high {
            push_string_byte(&mut buf, &mut self.diagnostics, h << 4);
        }
        PdfString::new(buf)
    }

    fn read_array(&mut self) -> Vec<PdfObject> {
        self.pos += 1; // skip '['
        self.depth += 1;
        // Bail out (without recursing) on pathologically deep nesting. `pos` has
        // already advanced past '[', so forward progress is guaranteed.
        if self.depth > MAX_CONTENT_DEPTH {
            self.diagnostics.resource_limit_reached = true;
            self.depth -= 1;
            return Vec::new();
        }
        let mut items = Vec::new();
        loop {
            self.skip_whitespace();
            if self.peek() == Some(b']') {
                self.pos += 1;
                break;
            }
            if self.is_eof() {
                self.malformed();
                break;
            }
            if let Some(BorrowedContentToken::Operand(obj)) = self.read_token(TokenMode::Lexical) {
                if self.retain_slot() {
                    items.push(obj);
                }
            }
        }
        self.depth -= 1;
        items
    }

    fn read_dict(&mut self) -> PdfObject {
        self.pos += 2; // skip '<<'
        self.depth += 1;
        if self.depth > MAX_CONTENT_DEPTH {
            self.diagnostics.resource_limit_reached = true;
            self.depth -= 1;
            return PdfObject::Dict(zpdf_core::PdfDict::new());
        }
        let mut dict = zpdf_core::PdfDict::new();
        loop {
            self.skip_whitespace();
            if self.data.get(self.pos..self.pos + 2) == Some(b">>") {
                self.pos += 2;
                break;
            }
            if self.is_eof() {
                self.malformed();
                break;
            }
            if self.peek() != Some(b'/') {
                self.malformed();
                // A dictionary key must be a name. Consume one malformed token
                // and keep looking instead of manufacturing a key from it.
                let before = self.pos;
                let _ = self.read_token(TokenMode::Lexical);
                if self.pos == before {
                    self.pos += 1;
                }
                continue;
            }
            let key = self.read_name();
            if let Some(BorrowedContentToken::Operand(val)) = self.read_token(TokenMode::Lexical) {
                if self.retain_slot() {
                    dict.insert(key, val);
                }
            }
        }
        self.depth -= 1;
        PdfObject::Dict(dict)
    }

    fn read_operator(&mut self) -> std::borrow::Cow<'a, str> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if is_whitespace(b) || is_delimiter(b) {
                break;
            }
            self.pos += 1;
        }
        if self.pos - start > MAX_CONTENT_OPERATOR_BYTES {
            self.diagnostics.resource_limit_reached = true;
        }
        let end = start
            .saturating_add(MAX_CONTENT_OPERATOR_BYTES)
            .min(self.pos);
        String::from_utf8_lossy(&self.data[start..end])
    }

    /// Parse the body of an inline image after the `BI` operator: the parameter
    /// pairs up to `ID`, then the raw sample bytes up to `EI`.
    fn read_inline_image(&mut self) -> BorrowedContentToken<'a> {
        let mut dict = zpdf_core::PdfDict::new();

        // Parameter key/value pairs, terminated by the `ID` operator.
        loop {
            self.skip_whitespace();
            if self.is_eof() {
                self.malformed();
                return BorrowedContentToken::InlineImage {
                    dict,
                    data: Vec::new(),
                };
            }
            if self.peek() == Some(b'/') {
                let key = self.read_name();
                self.skip_whitespace();
                if let Some(BorrowedContentToken::Operand(val)) =
                    self.read_token(TokenMode::Lexical)
                {
                    if self.retain_slot() {
                        dict.insert(key, val);
                    }
                }
            } else {
                let op = self.read_operator();
                if op == "ID" {
                    break;
                }
                if op.is_empty() {
                    self.pos += 1; // guard against stalling on stray bytes
                } else {
                    self.malformed();
                    // Malformed parameters (no `ID`): recover by skipping past the
                    // `EI` terminator so the binary section is never re-tokenized.
                    let end = self.scan_for_ei(self.pos);
                    self.pos = end;
                    self.skip_whitespace();
                    if self.data[self.pos..].starts_with(b"EI") {
                        self.pos += 2;
                    }
                    return BorrowedContentToken::InlineImage {
                        dict,
                        data: Vec::new(),
                    };
                }
            }
        }

        // A single EOL separates `ID` from the binary data; accept CRLF as one unit.
        if self.data[self.pos..].starts_with(b"\r\n") {
            self.pos += 2;
        } else if matches!(self.peek(), Some(b) if is_whitespace(b)) {
            self.pos += 1;
        }

        let data_start = self.pos;
        let data_end = self.inline_image_data_end(&dict, data_start);
        let data = self.data[data_start..data_end.min(self.data.len())].to_vec();
        self.pos = data_end.min(self.data.len());

        // Consume the trailing `EI` marker.
        self.skip_whitespace();
        if self.data[self.pos..].starts_with(b"EI") {
            self.pos += 2;
        } else {
            self.malformed();
        }

        BorrowedContentToken::InlineImage { dict, data }
    }

    /// Determine where the inline-image sample data ends. For uncompressed data
    /// the exact byte length is computed from W·H·components·bpc (robust against
    /// `EI` byte collisions). Prefer explicit ASCII filter ends to a heuristic scan.
    fn inline_image_data_end(&self, dict: &zpdf_core::PdfDict, start: usize) -> usize {
        if let Some(filter) = dict.get("Filter").or_else(|| dict.get("F")) {
            if let Some(end) = ascii_inline_image_end(&self.data[start..], filter) {
                return start + end;
            }
        } else {
            let w = dict.get_i64("Width").or_else(|_| dict.get_i64("W"));
            let h = dict.get_i64("Height").or_else(|_| dict.get_i64("H"));
            if let (Ok(w), Ok(h), Some(comps)) = (w, h, inline_image_components(dict)) {
                let is_mask = matches!(
                    dict.get("ImageMask").or_else(|| dict.get("IM")),
                    Some(PdfObject::Bool(true))
                );
                // Image masks are always 1 bit per component regardless of /BPC.
                let bpc = if is_mask {
                    1usize
                } else {
                    dict.get_i64("BitsPerComponent")
                        .or_else(|_| dict.get_i64("BPC"))
                        .unwrap_or(8)
                        .clamp(1, 16) as usize
                };
                // Checked arithmetic: dimensions are attacker-controlled and must
                // not overflow (debug panic / release wrap).
                let len = (w.max(0) as usize)
                    .checked_mul(comps)
                    .and_then(|x| x.checked_mul(bpc))
                    .map(|bits| bits.saturating_add(7) / 8)
                    .and_then(|row| row.checked_mul(h.max(0) as usize));
                if let Some(len) = len {
                    if let Some(end) = start.checked_add(len) {
                        if end <= self.data.len() {
                            return end;
                        }
                    }
                }
            }
        }
        self.scan_for_ei(start)
    }

    fn scan_for_ei(&self, start: usize) -> usize {
        let data = self.data;
        let mut i = start;
        let mut fallback: Option<usize> = None;
        // First ambiguous image end and the next competing literal to probe.
        let mut deferred_literal: Option<(usize, usize)> = None;

        while i + 2 <= data.len() {
            if &data[i..i + 2] == b"EI" {
                let prev_ws = i == start || is_whitespace(data[i - 1]);
                let next_ok =
                    i + 2 >= data.len() || is_whitespace(data[i + 2]) || is_delimiter(data[i + 2]);
                if prev_ws && next_ok {
                    let mut end = i;
                    if end > start && is_whitespace(data[end - 1]) {
                        end -= 1;
                    }
                    fallback = Some(end);

                    // Validate that bytes following this candidate `EI` look
                    // like a real PDF content stream rather than remaining
                    // filtered inline-image payload (Issue #178; reference:
                    // hayro-syntax `src/content/mod.rs`).
                    let tail = &data[i + 2..];
                    let opens_literal = starts_literal(tail);
                    // Any intervening EI can be text inside the deferred
                    // literal, even when followed by a comment or operator.
                    // At true EOF no opener can close, so only skip openers.
                    if deferred_literal
                        .is_some_and(|(_, next)| i < next && (next < data.len() || opens_literal))
                    {
                        i += 2;
                        continue;
                    }
                    if opens_literal {
                        if let Some(offset) = deferred_literal_range(tail) {
                            let first = deferred_literal.map_or(end, |(first, _)| first);
                            deferred_literal = Some((first, i + 2 + offset));
                            i += 2;
                            continue;
                        }
                        if let Some((first, _)) = deferred_literal {
                            // No proof of an unterminated string. The later
                            // opener may be nested inside valid long text.
                            return first;
                        }
                    }
                    if tail_looks_like_content(tail, self.compatibility_depth) != Some(false)
                        && !has_binary_or_stray_ei_before_next_bi(tail)
                    {
                        return end;
                    }
                }
            }
            i += 1;
        }
        fallback.unwrap_or(data.len())
    }
}

/// ASCIIHex and ASCII85 delimit the encoded bytes themselves (ISO 32000-1
/// §7.4.2–3). Only the first decoding filter describes the bytes after ID.
fn ascii_inline_image_end(data: &[u8], filter: &PdfObject) -> Option<usize> {
    let outer = match filter {
        PdfObject::Array(filters) => filters.first()?,
        other => other,
    };
    let ascii85 = match outer.as_name().ok()? {
        "ASCIIHexDecode" | "AHx" => false,
        "ASCII85Decode" | "A85" => true,
        _ => return None,
    };

    let mut scan = ContentTokenizer::new(data);
    let mut saw_ei = false;
    while let Some(b) = scan.peek() {
        if (!ascii85 && b == b'>') || (ascii85 && data[scan.pos..].starts_with(b"~>")) {
            let end = scan.pos + if ascii85 { 2 } else { 1 };
            scan.pos = end;
            // Only consume separator bytes here. A comment could span
            // subsequent images in a malformed stream.
            while scan.peek().is_some_and(is_whitespace) {
                scan.pos += 1;
            }
            return (scan.pos > end && scan.starts_keyword(b"EI")).then_some(end);
        }
        // EI can itself be ASCII85 data. If the marker is missing, do
        // not borrow one from a subsequent inline image.
        if ascii85 && (scan.pos == 0 || is_whitespace(data[scan.pos - 1])) {
            if b == b'E' && scan.starts_keyword(b"EI") {
                saw_ei = true;
            } else if saw_ei && b == b'B' {
                let tail = &data[scan.pos..];
                let window = &tail[..tail.len().min(EI_TOKEN_BYTES)];
                if looks_like_inline_image_start(window, 0, window.len() < tail.len()) {
                    return None;
                }
            }
        }
        let encoded = if ascii85 {
            matches!(b, b'!'..=b'u' | b'z')
        } else {
            b.is_ascii_hexdigit()
        };
        if !encoded && !is_whitespace(b) {
            return None;
        }
        scan.pos += 1;
    }
    None
}

fn starts_literal(tail: &[u8]) -> bool {
    tail.iter()
        .take(EI_TOKEN_BYTES)
        .copied()
        .find(|&b| !is_whitespace(b))
        == Some(b'(')
}

/// A run of `EI (` markers with no closing delimiter would repeatedly scan
/// and buffer the same unterminated string. Keep these candidates as fallbacks
/// and skip duplicate probes up to the last competing opener. Only a true EOF
/// without a closing delimiter rules out every opener in the run.
fn deferred_literal_range(tail: &[u8]) -> Option<usize> {
    let window = &tail[..tail.len().min(EI_BINARY_BYTES)];
    if window.contains(&b')') {
        return None;
    }
    if window.len() == tail.len() {
        return Some(window.len());
    }
    window.windows(3).enumerate().rev().find_map(|(pos, w)| {
        (is_whitespace(w[0]) && &w[1..] == b"EI" && starts_literal(&window[pos + 3..]))
            .then_some(pos + 1)
    })
}

/// Bounded look-ahead verifying that `tail` (immediately after a candidate `EI`)
/// begins with syntactically valid PDF content stream operators rather than
/// remaining filtered inline-image data. `None` means the byte window ran
/// out mid-token. Leave that candidate to the independent binary check.
fn tail_looks_like_content(tail: &[u8], mut compat_depth: u32) -> Option<bool> {
    const MAX_CHECK_OPS: usize = 20;
    const MAX_CHECK_TOKENS: usize = 128;

    // Limit the input itself so even a single string, nested operand, or
    // comment skipped by a BI probe cannot consume the remaining stream.
    let clipped = tail.len() > EI_TOKEN_BYTES;
    let tail = &tail[..tail.len().min(EI_TOKEN_BYTES)];
    let mut tok = ContentTokenizer::new(tail);
    let mut ops = 0usize;
    let mut tokens = 0usize;
    let mut pending_operands = 0usize;

    while ops < MAX_CHECK_OPS && tokens < MAX_CHECK_TOKENS {
        tok.skip_whitespace();
        if tok.is_eof() {
            return (!clipped).then_some(pending_operands == 0 || ops > 0);
        }
        let Some(token) = tok.read_recovering(TokenMode::Lexical) else {
            return Some(false);
        };
        if clipped && tok.is_eof() {
            // The artificial EOF can split a keyword or produce a spurious
            // unterminated-string/array/dictionary diagnostic.
            return None;
        }
        if tok.diagnostics().malformed_content != 0 {
            return Some(false);
        }
        tokens += 1;
        match token {
            BorrowedContentToken::Operand(_) => {
                pending_operands += 1;
            }
            BorrowedContentToken::Operator(op) => {
                let op_str = op.as_ref();
                if op_str == "BI" {
                    if pending_operands != 0 {
                        return Some(false);
                    }
                    return tok.inline_image_header_follows(clipped);
                } else if op_str == "BX" {
                    compat_depth = compat_depth.saturating_add(1);
                } else if op_str == "EX" {
                    if compat_depth == 0 {
                        return Some(false);
                    }
                    compat_depth -= 1;
                } else if compat_depth == 0 && !is_standard_pdf_operator(op_str) {
                    return Some(false);
                }
                ops += 1;
                pending_operands = 0;
            }
            BorrowedContentToken::InlineImage { .. } => unreachable!("lexical look-ahead"),
        }
    }

    Some(true)
}

/// Bounded scan after a candidate `EI` checking whether non-ASCII binary bytes
/// or another standalone `EI` appear outside literal strings, comments, and
/// names before EOF or the start of another inline image (`BI`).
fn has_binary_or_stray_ei_before_next_bi(tail: &[u8]) -> bool {
    let clipped = tail.len() > EI_BINARY_BYTES;
    let tail = &tail[..tail.len().min(EI_BINARY_BYTES)];

    let mut pos = 0usize;
    let mut string_depth = 0usize;
    let mut escaped = false;
    let mut in_comment = false;
    let mut in_name = false;

    while pos < tail.len() {
        let b = tail[pos];
        if in_comment {
            if b == b'\r' || b == b'\n' {
                in_comment = false;
            }
            pos += 1;
            continue;
        }
        if string_depth > 0 {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'(' {
                string_depth += 1;
            } else if b == b')' {
                string_depth -= 1;
            }
            pos += 1;
            continue;
        }
        if in_name {
            if is_whitespace(b) || is_delimiter(b) {
                in_name = false;
                continue;
            }
            pos += 1;
            continue;
        }

        match b {
            b'%' => {
                in_comment = true;
                pos += 1;
            }
            b'(' => {
                string_depth = 1;
                pos += 1;
            }
            b'/' => {
                in_name = true;
                pos += 1;
            }
            b if !b.is_ascii() => return true,
            b'B' if pos + 2 <= tail.len()
                && tail[pos + 1] == b'I'
                && (pos == 0 || is_whitespace(tail[pos - 1]) || is_delimiter(tail[pos - 1]))
                && looks_like_inline_image_start(tail, pos, clipped) =>
            {
                // Reached a legitimate subsequent inline image before any
                // binary data or stray `EI`.
                return false;
            }
            b'E' if pos + 2 <= tail.len()
                && tail[pos + 1] == b'I'
                && (pos == 0 || is_whitespace(tail[pos - 1]))
                && tail
                    .get(pos + 2)
                    .map_or(!clipped, |&next| is_whitespace(next) || is_delimiter(next)) =>
            {
                // A standalone `EI` outside strings/comments and before any `BI`
                // indicates our earlier candidate was inside the image payload.
                return true;
            }
            _ => pos += 1,
        }
    }

    // A string still open at true EOF cannot hide the rest of the payload.
    // At the window boundary its closing delimiter may simply be out of view.
    !clipped && string_depth != 0
}

/// Returns `true` if `data[pos..]` starts with a token-delimited `BI` followed
/// by the beginning of an inline-image dictionary (`/Key` or `ID`).
fn looks_like_inline_image_start(data: &[u8], pos: usize, clipped: bool) -> bool {
    let mut tok = ContentTokenizer::new(&data[pos..]);
    if !tok.starts_keyword(b"BI") {
        return false;
    }
    tok.pos += 2;
    tok.inline_image_header_follows(clipped) == Some(true)
}

/// Standard PDF content-stream operators (ISO 32000-1 Table 51 / Table A.1).
/// Inline-image operators are handled separately by the look-ahead.
fn is_standard_pdf_operator(op: &str) -> bool {
    matches!(
        op,
        "w" | "J"
            | "j"
            | "M"
            | "d"
            | "ri"
            | "i"
            | "gs"
            | "q"
            | "Q"
            | "cm"
            | "m"
            | "l"
            | "c"
            | "v"
            | "y"
            | "h"
            | "re"
            | "S"
            | "s"
            | "f"
            | "F"
            | "f*"
            | "B"
            | "B*"
            | "b"
            | "b*"
            | "n"
            | "W"
            | "W*"
            | "BT"
            | "ET"
            | "Tc"
            | "Tw"
            | "Tz"
            | "TL"
            | "Tf"
            | "Tr"
            | "Ts"
            | "Td"
            | "TD"
            | "Tm"
            | "T*"
            | "Tj"
            | "TJ"
            | "'"
            | "\""
            | "d0"
            | "d1"
            | "CS"
            | "cs"
            | "SC"
            | "SCN"
            | "sc"
            | "scn"
            | "G"
            | "g"
            | "RG"
            | "rg"
            | "K"
            | "k"
            | "sh"
            | "Do"
            | "MP"
            | "DP"
            | "BMC"
            | "BDC"
            | "EMC"
            | "BX"
            | "EX"
    )
}

/// Components per sample for an inline image, from its (raw) dict; `None` when the
/// colour space is an array/unknown (caller falls back to scanning).
fn inline_image_components(dict: &zpdf_core::PdfDict) -> Option<usize> {
    if matches!(
        dict.get("ImageMask").or_else(|| dict.get("IM")),
        Some(PdfObject::Bool(true))
    ) {
        return Some(1);
    }
    match dict.get("ColorSpace").or_else(|| dict.get("CS")) {
        Some(PdfObject::Name(n)) => Some(match n.as_str() {
            "DeviceRGB" | "RGB" | "CalRGB" => 3,
            "DeviceCMYK" | "CMYK" => 4,
            "DeviceGray" | "G" | "CalGray" | "Indexed" | "I" => 1,
            _ => return None,
        }),
        // Array color space, e.g. [/Indexed base hival lut] — one index per sample.
        Some(PdfObject::Array(arr)) => match arr.first() {
            Some(PdfObject::Name(n)) if matches!(n.as_str(), "Indexed" | "I") => Some(1),
            _ => None,
        },
        _ => None,
    }
}

impl Iterator for ContentTokenizer<'_> {
    type Item = ContentToken;
    fn next(&mut self) -> Option<Self::Item> {
        self.next_borrowed_recovering()
            .map(BorrowedContentToken::into_owned)
    }
}

fn decode_name(raw: &[u8]) -> String {
    let mut decoded = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'#' && i + 2 < raw.len() {
            if let (Some(high), Some(low)) = (hex_digit(raw[i + 1]), hex_digit(raw[i + 2])) {
                decoded.push((high << 4) | low);
                i += 3;
                continue;
            }
        }
        decoded.push(raw[i]);
        i += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn push_string_byte(
    buffer: &mut Vec<u8>,
    diagnostics: &mut zpdf_core::ProcessingDiagnostics,
    byte: u8,
) {
    if buffer.len() < MAX_CONTENT_STRING_BYTES {
        buffer.push(byte);
    } else {
        diagnostics.resource_limit_reached = true;
    }
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn is_whitespace(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b'\x00' | b'\x0c')
}

fn is_delimiter(b: u8) -> bool {
    matches!(
        b,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn borrowed_iteration_recovers_past_stray_delimiters() {
        let mut tokenizer = super::ContentTokenizer::new(b"] q ) Q }");
        let mut ops = Vec::new();
        while let Some(token) = tokenizer.next_borrowed_recovering() {
            if let super::BorrowedContentToken::Operator(op) = token {
                ops.push(op.into_owned());
            }
        }
        assert_eq!(ops, ["q", "Q"]);
        assert_eq!(tokenizer.diagnostics().malformed_content, 3);
    }
    #[test]
    fn borrowed_operators_keep_input_and_lossy_diagnostics() {
        use super::*;
        let data = b"q Q Tj T* ' \" bogus\xff";
        let mut t = ContentTokenizer::new(data);
        for expected in ["q", "Q", "Tj", "T*", "'", "\""] {
            let Some(BorrowedContentToken::Operator(op)) = t.next_borrowed() else {
                panic!("operator");
            };
            assert!(matches!(&op, std::borrow::Cow::Borrowed(_)));
            assert_eq!(op, expected);
            assert!(
                (data.as_ptr() as usize..data.as_ptr() as usize + data.len())
                    .contains(&(op.as_ptr() as usize))
            );
        }
        let Some(BorrowedContentToken::Operator(op)) = t.next_borrowed() else {
            panic!("lossy operator");
        };
        assert_eq!(op, "bogus\u{fffd}");
        assert!(matches!(op, std::borrow::Cow::Owned(_)));
        let long = vec![b'x'; MAX_CONTENT_OPERATOR_BYTES + 17];
        let mut t = ContentTokenizer::new(&long);
        let Some(BorrowedContentToken::Operator(op)) = t.next_borrowed() else {
            panic!("long operator");
        };
        assert_eq!(op.len(), MAX_CONTENT_OPERATOR_BYTES);
        assert!(t.diagnostics().resource_limit_reached);
        assert!(t.next_borrowed().is_none());
    }
    use super::*;

    #[test]
    fn deeply_nested_array_does_not_overflow() {
        // 100k unbalanced '[' would blow the native stack with unguarded
        // recursion; the depth cap must keep it bounded and terminating.
        let data = vec![b'['; 100_000];
        let mut tk = ContentTokenizer::new(&data);
        let mut tokens = 0u32;
        while tk.next_token().is_some() {
            tokens += 1;
            if tokens > 200_000 {
                break; // safety: must terminate well before this
            }
        }
        // Reaching here without a stack overflow is the assertion.
    }

    #[test]
    fn deeply_nested_dict_does_not_overflow() {
        let mut data = Vec::new();
        for _ in 0..100_000 {
            data.extend_from_slice(b"<<");
        }
        let mut tk = ContentTokenizer::new(&data);
        let _ = tk.next_token();
    }

    #[test]
    fn tokenize_simple_content() {
        let data = b"BT /F1 12 Tf (Hello) Tj ET";
        let tokens: Vec<_> = ContentTokenizer::new(data).collect();
        assert!(matches!(&tokens[0], ContentToken::Operator(s) if s == "BT"));
        assert!(
            matches!(&tokens[1], ContentToken::Operand(PdfObject::Name(n)) if n.as_str() == "F1")
        );
        assert!(matches!(
            &tokens[2],
            ContentToken::Operand(PdfObject::Integer(12))
        ));
        assert!(matches!(&tokens[3], ContentToken::Operator(s) if s == "Tf"));
    }

    #[test]
    fn minus_inside_a_number_is_ignored() {
        let mut tokenizer = ContentTokenizer::new(b"12.5- 30 4-2 m");
        let tokens: Vec<_> = tokenizer.by_ref().collect();
        assert_eq!(tokenizer.diagnostics().malformed_content, 2);
        assert!(matches!(&tokens[0], ContentToken::Operand(PdfObject::Real(n)) if *n == 12.5));
        assert!(matches!(
            &tokens[1],
            ContentToken::Operand(PdfObject::Integer(30))
        ));
        assert!(matches!(
            &tokens[2],
            ContentToken::Operand(PdfObject::Integer(42))
        ));
        assert!(matches!(&tokens[3], ContentToken::Operator(s) if s == "m"));
    }

    #[test]
    fn literal_string_normalizes_unescaped_line_endings() {
        // Each string must yield the same three two-byte character codes.
        let mut tokenizer =
            ContentTokenizer::new(b"[(A\r\nBCDE)(A\rBCDE)(A\nBCDE)<410A42434445>] TJ");
        let Some(ContentToken::Operand(PdfObject::Array(strings))) = tokenizer.next_token() else {
            panic!("expected a text array");
        };
        assert_eq!(strings.len(), 4);
        for string in strings {
            assert_eq!(string.as_str().unwrap().as_bytes(), b"A\nBCDE");
        }
        assert!(matches!(tokenizer.next_token(), Some(ContentToken::Operator(op)) if op == "TJ"));
        assert_eq!(tokenizer.diagnostics().malformed_content, 0);
    }

    #[test]
    fn literal_string_keeps_escaped_bytes_and_elides_continuations() {
        let data = b"(\\r\\n\\015\\012A\\\r\nB\\\rC\\\nD) Tj";
        let mut tokenizer = ContentTokenizer::new(data);
        let Some(ContentToken::Operand(PdfObject::String(s))) = tokenizer.next_token() else {
            panic!("expected a literal string");
        };
        assert_eq!(s.as_bytes(), b"\r\n\r\nABCD");
    }

    #[test]
    fn literal_string_octal_and_continuation() {
        // \101 = octal 0o101 = 'A'; \\ -> backslash; backslash-newline elided.
        let data = b"(\\101\\\\B\\\n C) Tj";
        let tokens: Vec<_> = ContentTokenizer::new(data).collect();
        match &tokens[0] {
            ContentToken::Operand(PdfObject::String(s)) => {
                assert_eq!(s.0, b"A\\B C");
            }
            other => panic!("expected string, got {other:?}"),
        }
    }

    #[test]
    fn tokenize_inline_image() {
        // 2x2, 1-component (gray), 8bpc, uncompressed => exactly 4 data bytes.
        let data = b"q BI /W 2 /H 2 /CS /G /BPC 8 ID \x00\xFF\xFF\x00 EI Q";
        let tokens: Vec<_> = ContentTokenizer::new(data).collect();
        assert_eq!(tokens.len(), 3, "expected q, InlineImage, Q");
        match &tokens[1] {
            ContentToken::InlineImage { dict, data } => {
                assert_eq!(dict.get_i64("W").unwrap(), 2);
                assert_eq!(dict.get_i64("H").unwrap(), 2);
                assert_eq!(data.as_slice(), &[0x00, 0xFF, 0xFF, 0x00]);
            }
            other => panic!("expected inline image, got {other:?}"),
        }
        assert!(matches!(&tokens[2], ContentToken::Operator(s) if s == "Q"));
    }

    #[test]
    fn inline_image_mask_defaults_bpc_1() {
        // 8x1 image mask, no /BPC => 1 bit per sample => (8+7)/8 = 1 data byte.
        let data = b"BI /W 8 /H 1 /IM true ID \xAA EI";
        let tokens: Vec<_> = ContentTokenizer::new(data).collect();
        match &tokens[0] {
            ContentToken::InlineImage { data, .. } => assert_eq!(data.as_slice(), &[0xAA]),
            other => panic!("expected inline image, got {other:?}"),
        }
    }

    #[test]
    fn inline_image_crlf_after_id() {
        // ID terminated by CRLF: the leading \n must not bleed into the data.
        let mut data = b"BI /W 2 /H 1 /CS /G /BPC 8 ID\r\n".to_vec();
        data.extend_from_slice(&[0x11, 0x22]);
        data.extend_from_slice(b"\nEI");
        let tokens: Vec<_> = ContentTokenizer::new(&data).collect();
        match &tokens[0] {
            ContentToken::InlineImage { data, .. } => assert_eq!(data.as_slice(), &[0x11, 0x22]),
            other => panic!("expected inline image, got {other:?}"),
        }
    }

    #[test]
    fn tokenize_path() {
        let data = b"100 200 m 300 400 l S";
        let tokens: Vec<_> = ContentTokenizer::new(data).collect();
        // 100, 200, m, 300, 400, l, S = 7 tokens
        assert_eq!(tokens.len(), 7);
    }

    #[test]
    fn iterator_recovers_after_stray_bytes() {
        let tokens: Vec<_> = ContentTokenizer::new(b"q @ Q").collect();
        assert_eq!(tokens.len(), 2);
        assert!(matches!(&tokens[0], ContentToken::Operator(op) if op == "q"));
        assert!(matches!(&tokens[1], ContentToken::Operator(op) if op == "Q"));
    }

    #[test]
    fn keywords_require_token_boundaries() {
        let tokens: Vec<_> = ContentTokenizer::new(b"truecolor falsehood nullify").collect();
        assert!(tokens
            .iter()
            .all(|t| matches!(t, ContentToken::Operator(_))));
    }

    #[test]
    fn name_hex_escapes_are_decoded() {
        let tokens: Vec<_> = ContentTokenizer::new(b"/F#31 12 Tf").collect();
        assert!(matches!(
            &tokens[0],
            ContentToken::Operand(PdfObject::Name(name)) if name.as_str() == "F1"
        ));
    }

    #[test]
    fn overflowing_real_degrades_to_zero() {
        let data = format!("{}.0", "9".repeat(400));
        let token = ContentTokenizer::new(data.as_bytes()).next().unwrap();
        assert!(matches!(token, ContentToken::Operand(PdfObject::Real(0.0))));
    }

    #[test]
    fn nested_operand_retention_is_bounded() {
        let mut data = Vec::with_capacity((MAX_RETAINED_OBJECTS + 10) * 2 + 2);
        data.push(b'[');
        for _ in 0..MAX_RETAINED_OBJECTS + 10 {
            data.extend_from_slice(b"0 ");
        }
        data.push(b']');
        let token = ContentTokenizer::new(&data).next().unwrap();
        let ContentToken::Operand(PdfObject::Array(items)) = token else {
            panic!("expected array operand");
        };
        assert_eq!(items.len(), MAX_RETAINED_OBJECTS);
    }

    #[test]
    fn ei_lookahead_never_dispatches_an_image_during_recovery_or_inside_operands() {
        let mut tok = ContentTokenizer::new(b"] BI /F /Fl ID bytes EI Q");
        let Some(BorrowedContentToken::Operator(op)) = tok.read_recovering(TokenMode::Lexical)
        else {
            panic!("recovery must return the BI operator without reading the image");
        };
        assert_eq!(op, "BI");
        assert_eq!(&tok.data[tok.pos..], b" /F /Fl ID bytes EI Q");
        assert_eq!(tok.diagnostics().malformed_content, 1);
        for tail in [
            &b" ] BI /F /Fl ID bytes EI Q"[..],
            b" [ BI /F /Fl ID bytes EI ] Q",
            b" << /Value BI /F /Fl ID bytes EI >> Q",
            b" << BI /F /Fl ID bytes EI >> Q",
        ] {
            assert_eq!(tail_looks_like_content(tail, 0), Some(false));
        }

        let mut stream = b"BI /F /Fl ID x".to_vec();
        let start = stream.len() - 1;
        stream.extend_from_slice(&b" EI ] BI /F /Fl ID x".repeat(4096));
        let end = stream.len();
        stream.extend_from_slice(b" EI Q");
        let mut tok = ContentTokenizer::new(&stream);
        let Some(ContentToken::InlineImage { data, .. }) = tok.next() else {
            panic!("expected one filtered image");
        };
        assert_eq!(data, stream[start..end]);
        assert!(matches!(tok.next(), Some(ContentToken::Operator(op)) if op == "Q"));
        assert_eq!(tok.diagnostics().malformed_content, 0);
    }

    #[test]
    fn ei_token_window_is_inconclusive_for_partial_tokens_and_headers() {
        for suffix in [
            &b"("[..],
            b"<41",
            b"[ 42",
            b"<< /Key 1",
            b" T",
            b"% comment",
            b" BI % comment",
            b" BI I",
            b" BI ID",
        ] {
            let mut tail = vec![b' '; EI_TOKEN_BYTES - suffix.len()];
            tail.extend_from_slice(suffix);
            tail.extend_from_slice(b"bad\xff");
            assert_eq!(tail_looks_like_content(&tail, 0), None, "{suffix:?}");
        }
        // A genuine EOF inside a literal is still damage.
        assert_eq!(tail_looks_like_content(b" (unterminated", 0), Some(false));
        let repeated = b" EI (".repeat(EI_TOKEN_BYTES);
        assert_eq!(tail_looks_like_content(&repeated[3..], 0), None);
        assert!(has_binary_or_stray_ei_before_next_bi(&repeated[3..]));
    }

    #[test]
    fn ei_candidates_with_unterminated_strings_keep_the_actual_image_data() {
        let mut payload = b"x".to_vec();
        payload.extend_from_slice(&b" EI (".repeat(20_000));
        let mut stream = b"BI /F /Fl ID ".to_vec();
        stream.extend_from_slice(&payload);
        stream.extend_from_slice(b" EI Q");
        let mut tok = ContentTokenizer::new(&stream);
        assert!(
            matches!(tok.next(), Some(ContentToken::InlineImage { data, .. }) if data == payload)
        );
        assert!(matches!(tok.next(), Some(ContentToken::Operator(op)) if op == "Q"));
    }

    #[test]
    fn ei_before_a_long_literal_preserves_the_next_image() {
        for (size, byte) in [
            (EI_TOKEN_BYTES, 0xff),
            (EI_BINARY_BYTES + 1, 0xff),
            (EI_BINARY_BYTES + 1, b'%'),
        ] {
            // Use a filter without an ASCII end marker to exercise the probe.
            let mut stream = b"BI /F /Fl ID bytes EI ( EI ".to_vec();
            stream.push(byte);
            stream.extend_from_slice(b" EI (");
            stream.extend_from_slice(&vec![b'x'; size]);
            stream.extend_from_slice(b")) Tj BI /F /AHx ID FF> EI Q");
            let mut tok = ContentTokenizer::new(&stream);
            assert!(
                matches!(tok.next(), Some(ContentToken::InlineImage { data, .. }) if data == b"bytes"),
                "literal size {size}, byte {byte}"
            );
            assert!(
                matches!(tok.next(), Some(ContentToken::Operand(PdfObject::String(s)))
                if s.0.len() == size + b" EI \xff EI ()".len())
            );
            assert!(matches!(tok.next(), Some(ContentToken::Operator(op)) if op == "Tj"));
            assert!(
                matches!(tok.next(), Some(ContentToken::InlineImage { data, .. }) if data == b"FF>")
            );
            assert_eq!(tok.diagnostics().malformed_content, 0);
        }
    }

    #[test]
    fn ei_after_an_outer_ascii_filter_marker_takes_priority_over_the_tail_probe() {
        for (filter, payload) in [
            ("/Filter /ASCIIHexDecode", "00>"),
            ("/F [/AHx /Fl]", "00>"),
            ("/Filter [/ASCII85Decode /FlateDecode]", "!!~>"),
            ("/F /A85", "!> EI %~>"),
            ("/F /A85", "! EI BI ~>"),
        ] {
            let stream = format!(
                "BI {filter} ID {payload}\r\n  EI/Name vendor_operator BI /F /AHx ID 11> EI"
            );
            let mut tok = ContentTokenizer::new(stream.as_bytes());
            assert!(
                matches!(tok.next(), Some(ContentToken::InlineImage { data, .. }) if data == payload.as_bytes()),
                "{filter}"
            );
            assert!(
                matches!(tok.next(), Some(ContentToken::Operand(PdfObject::Name(n))) if n.as_str() == "Name")
            );
            assert!(
                matches!(tok.next(), Some(ContentToken::Operator(op)) if op == "vendor_operator")
            );
            assert!(
                matches!(tok.next(), Some(ContentToken::InlineImage { data, .. }) if data == b"11>")
            );
            assert_eq!(tok.diagnostics().malformed_content, 0);
        }
    }

    #[test]
    fn ei_heuristic_survives_missing_markers_and_unclosed_payload_literals() {
        for (filter, payload) in [
            ("/AHx", "00"),
            ("/A85", "!!"),
            ("/Fl", "x EI ("),
            ("[/Fl /AHx]", "x> EI bad"),
            ("/AHx", "00> EIextra"),
        ] {
            let stream = format!("BI /F {filter} ID {payload} EI BI /F /A85 ID !!~> EI Q");
            let mut tok = ContentTokenizer::new(stream.as_bytes());
            assert!(
                matches!(tok.next(), Some(ContentToken::InlineImage { data, .. }) if data == payload.as_bytes()),
                "{filter}, {payload}"
            );
            assert!(
                matches!(tok.next(), Some(ContentToken::InlineImage { data, .. }) if data == b"!!~>")
            );
            assert!(matches!(tok.next(), Some(ContentToken::Operator(op)) if op == "Q"));
        }
    }

    #[test]
    fn filtered_inline_images_keep_the_enclosing_compatibility_depth() {
        for (prefix, between) in [("BX", "EX"), ("BX BX", "PrivateOp EX AnotherOp EX")] {
            // Leave the first image on the heuristic path to exercise the
            // compatibility depth inherited by its content probe.
            let input = format!("{prefix} BI /F /Fl ID abc EI {between} BI /F /AHx ID 22> EI Q");
            let mut tok = ContentTokenizer::new(input.as_bytes());
            let tokens: Vec<_> = tok.by_ref().collect();
            let images: Vec<_> = tokens
                .iter()
                .filter_map(|token| match token {
                    ContentToken::InlineImage { data, .. } => Some(data.as_slice()),
                    _ => None,
                })
                .collect();
            assert_eq!(images, [b"abc", b"22>"]);
            assert!(matches!(tokens.last(), Some(ContentToken::Operator(op)) if op == "Q"));
            assert_eq!(tok.diagnostics().malformed_content, 0);
            assert_eq!(tok.compatibility_depth, 0);
        }
        assert_eq!(tail_looks_like_content(b" EX PrivateOp", 1), Some(false));
        assert_eq!(tail_looks_like_content(b" EX", 0), Some(false));
    }

    #[test]
    fn ei_binary_probe_does_not_peek_beyond_the_window() {
        let mut tail = vec![b' '; EI_BINARY_BYTES - 2];
        tail.extend_from_slice(b"EI");
        // True EOF completes the token. A byte outside the probe cannot.
        assert!(has_binary_or_stray_ei_before_next_bi(&tail));
        tail.push(b' ');
        assert!(!has_binary_or_stray_ei_before_next_bi(&tail));
        *tail.last_mut().unwrap() = b'x';
        assert!(!has_binary_or_stray_ei_before_next_bi(&tail));
    }

    #[test]
    fn filtered_inline_image_ignores_ei_inside_binary_payload() {
        // Issue #178: a Flate-filtered inline image whose binary data contains
        // ` EI ` followed by non-ASCII bytes must not truncate at the first `EI`.
        let payload: &[u8] = b"\x78\x9c\x01\x08\x00 EI \x80\xff\xfe\x12\x34";
        let mut stream = b"q BI /W 2 /H 2 /CS /G /BPC 8 /F /Fl ID ".to_vec();
        stream.extend_from_slice(payload);
        stream.extend_from_slice(b" EI Q");

        let tokens: Vec<_> = ContentTokenizer::new(&stream).collect();
        assert_eq!(tokens.len(), 3, "expected q, InlineImage, Q");
        match &tokens[1] {
            ContentToken::InlineImage { data, .. } => assert_eq!(data.as_slice(), payload),
            other => panic!("expected inline image, got {other:?}"),
        }
        assert!(matches!(&tokens[2], ContentToken::Operator(op) if op == "Q"));
    }

    #[test]
    fn filtered_inline_image_ignores_ei_followed_by_ascii_non_operators() {
        // Issue #178: ASCII-filtered payload (`/F /AHx` or `/F /A85`) containing
        // ` EI ` followed by non-content ASCII tokens (e.g. `FF>`) must continue
        // to the real `EI`.
        let payload: &[u8] = b"00 EI FF>";
        let mut stream = b"q BI /W 2 /H 1 /CS /G /BPC 8 /F /AHx ID ".to_vec();
        stream.extend_from_slice(payload);
        stream.extend_from_slice(b" EI Q");

        let tokens: Vec<_> = ContentTokenizer::new(&stream).collect();
        assert_eq!(tokens.len(), 3, "expected q, InlineImage, Q");
        match &tokens[1] {
            ContentToken::InlineImage { data, .. } => assert_eq!(data.as_slice(), payload),
            other => panic!("expected inline image, got {other:?}"),
        }
        assert!(matches!(&tokens[2], ContentToken::Operator(op) if op == "Q"));
    }

    #[test]
    fn filtered_inline_image_ignores_fake_ei_even_before_valid_looking_op_and_binary() {
        // Fake ` EI Q ` inside binary payload followed by non-ASCII bytes before
        // the real ` EI Q `.
        let payload: &[u8] = b"\x78\x9c EI Q \xfe\xed\xfa\xce";
        let mut stream = b"q BI /W 2 /H 2 /CS /G /BPC 8 /F /Fl ID ".to_vec();
        stream.extend_from_slice(payload);
        stream.extend_from_slice(b" EI Q");

        let tokens: Vec<_> = ContentTokenizer::new(&stream).collect();
        assert_eq!(tokens.len(), 3, "expected q, InlineImage, Q");
        match &tokens[1] {
            ContentToken::InlineImage { data, .. } => assert_eq!(data.as_slice(), payload),
            other => panic!("expected inline image, got {other:?}"),
        }
        assert!(matches!(&tokens[2], ContentToken::Operator(op) if op == "Q"));
    }

    #[test]
    fn back_to_back_filtered_inline_images_and_text_with_ei_tokenize_cleanly() {
        // Two consecutive filtered inline images where image 2 has non-ASCII
        // bytes and an embedded ` EI `, followed by a text string containing
        // non-ASCII bytes and ` EI `. Image 1 must end at its own `EI`, not
        // merge into image 2, and image 2 must end before `BT (...) Tj ET`.
        let payload1: &[u8] = b"\x78\x9c\x01\x02\x03";
        let payload2: &[u8] = b"\x78\x9c EI \x90\xa0\xb0";

        let mut stream = b"q BI /W 1 /H 1 /CS /G /BPC 8 /F /Fl ID ".to_vec();
        stream.extend_from_slice(payload1);
        stream.extend_from_slice(b" EI Q q BI /W 1 /H 1 /CS /G /BPC 8 /F /Fl ID ");
        stream.extend_from_slice(payload2);
        stream.extend_from_slice(b" EI Q BT (caf\xe9 EI ok) Tj ET");

        let tokens: Vec<_> = ContentTokenizer::new(&stream).collect();
        let images: Vec<&[u8]> = tokens
            .iter()
            .filter_map(|t| match t {
                ContentToken::InlineImage { data, .. } => Some(data.as_slice()),
                _ => None,
            })
            .collect();
        assert_eq!(images, vec![payload1, payload2]);
        assert!(tokens.iter().any(
            |t| matches!(t, ContentToken::Operand(PdfObject::String(s)) if s.0 == b"caf\xe9 EI ok")
        ));
    }

    #[test]
    fn fast_number_parsing_matches_str_parse_across_edge_cases_and_property_samples() {
        // Explicit edge cases: integers (including i64::MIN/MAX and overflow
        // fallback to f64), reals (including -0.0, leading zeros, trailing dot,
        // leading dot, >15 significant digits, >22 fractional digits), and
        // degenerate sign/dot inputs.
        let int_cases = [
            "0",
            "+0",
            "-0",
            "1",
            "-1",
            "+42",
            "0000000000000000000000123",
            "-0000000000000000000000123",
            "9223372036854775807",  // i64::MAX
            "-9223372036854775808", // i64::MIN
            "999999999999999999",   // 18 nines
        ];
        for s in int_cases {
            let mut tok = ContentTokenizer::new(s.as_bytes());
            let obj = tok.next().unwrap();
            assert_eq!(tok.diagnostics().malformed_content, 0, "input {s}");
            let expected: i64 = s.parse().unwrap();
            assert!(
                matches!(obj, ContentToken::Operand(PdfObject::Integer(v)) if v == expected),
                "input {s}: got {obj:?}, expected Integer({expected})"
            );
        }

        // Integer overflow promotes to Real(f64) without malformed diagnostic
        // when finite, and degrades to Real(0.0) + malformed when infinite.
        for s in [
            "9223372036854775808",
            "-9223372036854775809",
            "99999999999999999999",
        ] {
            let mut tok = ContentTokenizer::new(s.as_bytes());
            let obj = tok.next().unwrap();
            assert_eq!(tok.diagnostics().malformed_content, 0, "input {s}");
            let expected: f64 = s.parse().unwrap();
            assert!(
                matches!(obj, ContentToken::Operand(PdfObject::Real(v)) if v.to_bits() == expected.to_bits()),
                "input {s}: got {obj:?}, expected Real({expected})"
            );
        }
        let huge_int = "9".repeat(400);
        let mut tok = ContentTokenizer::new(huge_int.as_bytes());
        assert!(matches!(
            tok.next(),
            Some(ContentToken::Operand(PdfObject::Real(v))) if v == 0.0
        ));
        assert_eq!(tok.diagnostics().malformed_content, 1);

        // Degenerate sign/dot tokens record malformed and produce zero.
        for (s, expect_real) in [
            ("+", false),
            ("-", false),
            (".", true),
            ("+.", true),
            ("-.", true),
        ] {
            let mut tok = ContentTokenizer::new(s.as_bytes());
            let obj = tok.next().unwrap();
            assert_eq!(tok.diagnostics().malformed_content, 1, "input {s}");
            if expect_real {
                assert!(matches!(obj, ContentToken::Operand(PdfObject::Real(v)) if v == 0.0));
            } else {
                assert!(matches!(obj, ContentToken::Operand(PdfObject::Integer(0))));
            }
        }

        // Exact bit-for-bit f64 equality on curated real edge cases.
        let real_cases = [
            "0.0",
            "-0.0",
            "+0.0",
            ".0",
            "-.0",
            "0.",
            "-0.",
            ".5",
            "-.5",
            "123.",
            "-123.456789",
            "0.000000001",
            "0.0000000000000000000001",
            "0.000000000000000000000000001",
            "00000000000000000000.125",
            "99999999999999.9",
            "999999999999999.9",
            "123456789012345.6789",
            "1.0000000000000002",
            "3.14159265358979323846",
        ];
        for s in real_cases {
            let mut tok = ContentTokenizer::new(s.as_bytes());
            let obj = tok.next().unwrap();
            assert_eq!(tok.diagnostics().malformed_content, 0, "input {s}");
            let expected: f64 = s.parse().unwrap();
            assert!(
                matches!(obj, ContentToken::Operand(PdfObject::Real(v)) if v.to_bits() == expected.to_bits()),
                "input {s}: got {obj:?}, expected Real({expected:?})"
            );
        }

        // Deterministic property test: 5,000 generated integers and reals across
        // signs, widths, leading zeros, and 0..=24 fractional digits compared
        // bit-for-bit against `str::parse`.
        let mut seed = 0x517C_C1B7_2722_0A95u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..5000 {
            let sign = match next() % 3 {
                0 => "",
                1 => "-",
                _ => "+",
            };
            let is_real = (next() & 1) == 0;
            if is_real {
                let int_len = (next() % 18) as usize;
                let frac_len = (next() % 25) as usize;
                if int_len == 0 && frac_len == 0 {
                    continue;
                }
                let mut s = String::from(sign);
                for _ in 0..int_len {
                    s.push((b'0' + (next() % 10) as u8) as char);
                }
                s.push('.');
                for _ in 0..frac_len {
                    s.push((b'0' + (next() % 10) as u8) as char);
                }
                let expected: f64 = s.parse().unwrap();
                let mut tok = ContentTokenizer::new(s.as_bytes());
                let obj = tok.next().unwrap();
                assert_eq!(tok.diagnostics().malformed_content, 0, "real {s}");
                match obj {
                    ContentToken::Operand(PdfObject::Real(v)) => {
                        assert_eq!(
                            v.to_bits(),
                            expected.to_bits(),
                            "real {s}: fast={v:?} vs std={expected:?}"
                        );
                    }
                    other => panic!("real {s}: expected Real, got {other:?}"),
                }
            } else {
                let int_len = 1 + (next() % 22) as usize;
                let mut s = String::from(sign);
                for _ in 0..int_len {
                    s.push((b'0' + (next() % 10) as u8) as char);
                }
                let mut tok = ContentTokenizer::new(s.as_bytes());
                let obj = tok.next().unwrap();
                assert_eq!(tok.diagnostics().malformed_content, 0, "int {s}");
                match s.parse::<i64>() {
                    Ok(expected) => match obj {
                        ContentToken::Operand(PdfObject::Integer(v)) => {
                            assert_eq!(v, expected, "int {s}");
                        }
                        other => panic!("int {s}: expected Integer({expected}), got {other:?}"),
                    },
                    Err(_) => {
                        let expected: f64 = s.parse().unwrap();
                        match obj {
                            ContentToken::Operand(PdfObject::Real(v)) => {
                                assert_eq!(
                                    v.to_bits(),
                                    expected.to_bits(),
                                    "overflow int {s}: fast={v:?} vs std={expected:?}"
                                );
                            }
                            other => {
                                panic!("overflow int {s}: expected Real({expected}), got {other:?}")
                            }
                        }
                    }
                }
            }
        }
    }
}
