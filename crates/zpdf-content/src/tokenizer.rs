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

/// Tokenizer for PDF content streams.
/// Content streams contain sequences of: operand* operator
pub struct ContentTokenizer<'a> {
    data: &'a [u8],
    pos: usize,
    /// Current array/dict nesting depth (see `MAX_CONTENT_DEPTH`).
    depth: u32,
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
        loop {
            let before = self.pos;
            if let Some(token) = self.next_borrowed() {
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
                if op == "BI" {
                    return Some(self.read_inline_image());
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
        let mut has_dot = false;
        let mut stray_minus = false;
        if matches!(self.peek(), Some(b'+' | b'-')) {
            self.pos += 1;
        }
        while let Some(b) = self.peek() {
            match b {
                b'0'..=b'9' => self.pos += 1,
                b'.' if !has_dot => {
                    has_dot = true;
                    self.pos += 1;
                }
                // A minus sign inside a number (`12.5-`) is ignored, as Adobe
                // Reader and pdf.js do, rather than starting a new operand.
                b'-' => {
                    stray_minus = true;
                    self.pos += 1;
                }
                _ => break,
            }
        }
        let raw = &self.data[start..self.pos];
        let raw: std::borrow::Cow<[u8]> = if stray_minus {
            self.malformed();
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
        let s = std::str::from_utf8(&raw).unwrap_or("0");
        if has_dot {
            PdfObject::Real(
                s.parse::<f64>()
                    .ok()
                    .filter(|n| n.is_finite())
                    .unwrap_or_else(|| {
                        self.malformed();
                        0.0
                    }),
            )
        } else {
            PdfObject::Integer(s.parse().unwrap_or_else(|_| {
                self.malformed();
                0
            }))
        }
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
            if let Some(BorrowedContentToken::Operand(obj)) = self.next_borrowed() {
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
                let _ = self.next_borrowed();
                if self.pos == before {
                    self.pos += 1;
                }
                continue;
            }
            let key = self.read_name();
            if let Some(BorrowedContentToken::Operand(val)) = self.next_borrowed() {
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
                if let Some(BorrowedContentToken::Operand(val)) = self.next_borrowed() {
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
    /// `EI` byte collisions); otherwise we scan for a whitespace-delimited `EI`.
    fn inline_image_data_end(&self, dict: &zpdf_core::PdfDict, start: usize) -> usize {
        let has_filter = dict.get("Filter").or_else(|| dict.get("F")).is_some();
        if !has_filter {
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
                    if tail_looks_like_content(tail) && !has_binary_or_stray_ei_before_next_bi(tail)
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

/// Bounded look-ahead verifying that `tail` (immediately after a candidate `EI`)
/// begins with syntactically valid PDF content stream operators rather than
/// remaining filtered inline-image data.
fn tail_looks_like_content(tail: &[u8]) -> bool {
    const MAX_CHECK_BYTES: usize = 4096;
    const MAX_CHECK_OPS: usize = 20;
    const MAX_CHECK_TOKENS: usize = 128;

    let mut tok = ContentTokenizer::new(tail);
    let mut ops = 0usize;
    let mut tokens = 0usize;
    let mut pending_operands = 0usize;
    let mut compat_depth = 0usize;

    while ops < MAX_CHECK_OPS && tokens < MAX_CHECK_TOKENS && tok.pos < MAX_CHECK_BYTES {
        tok.skip_whitespace();
        if tok.is_eof() {
            return tok.diagnostics().malformed_content == 0 && (pending_operands == 0 || ops > 0);
        }
        if looks_like_inline_image_start(tail, tok.pos) {
            return tok.diagnostics().malformed_content == 0 && pending_operands == 0;
        }
        let before_malformed = tok.diagnostics().malformed_content;
        let Some(token) = tok.next_borrowed_recovering() else {
            return false;
        };
        if tok.diagnostics().malformed_content > before_malformed {
            return false;
        }
        tokens += 1;
        match token {
            BorrowedContentToken::Operand(_) => {
                pending_operands += 1;
            }
            BorrowedContentToken::Operator(op) => {
                let op_str = op.as_ref();
                if op_str == "BX" {
                    compat_depth += 1;
                } else if op_str == "EX" {
                    if compat_depth == 0 {
                        return false;
                    }
                    compat_depth -= 1;
                } else if compat_depth == 0 && !is_standard_pdf_operator(op_str) {
                    return false;
                }
                ops += 1;
                pending_operands = 0;
            }
            BorrowedContentToken::InlineImage { .. } => {
                // Handled above without recursion via `looks_like_inline_image_start`.
                return false;
            }
        }
    }

    tok.diagnostics().malformed_content == 0 && (ops > 0 || tokens > 0)
}

/// Bounded scan after a candidate `EI` checking whether non-ASCII binary bytes
/// or another standalone `EI` appear outside literal strings, comments, and
/// names before EOF or the start of another inline image (`BI`).
fn has_binary_or_stray_ei_before_next_bi(tail: &[u8]) -> bool {
    const MAX_LOOKAHEAD_BYTES: usize = 64 * 1024;
    let limit = tail.len().min(MAX_LOOKAHEAD_BYTES);

    let mut pos = 0usize;
    let mut string_depth = 0usize;
    let mut escaped = false;
    let mut in_comment = false;
    let mut in_name = false;

    while pos < limit {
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
                && looks_like_inline_image_start(tail, pos) =>
            {
                // Reached a legitimate subsequent inline image before any
                // binary data or stray `EI`.
                return false;
            }
            b'E' if pos + 2 <= tail.len()
                && tail[pos + 1] == b'I'
                && (pos == 0 || is_whitespace(tail[pos - 1]))
                && (pos + 2 >= tail.len()
                    || is_whitespace(tail[pos + 2])
                    || is_delimiter(tail[pos + 2])) =>
            {
                // A standalone `EI` outside strings/comments and before any `BI`
                // indicates our earlier candidate was inside the image payload.
                return true;
            }
            _ => pos += 1,
        }
    }

    false
}

/// Returns `true` if `data[pos..]` starts with a token-delimited `BI` followed
/// by the beginning of an inline-image dictionary (`/Key` or `ID`).
fn looks_like_inline_image_start(data: &[u8], pos: usize) -> bool {
    let mut tok = ContentTokenizer::new(&data[pos..]);
    if !tok.starts_keyword(b"BI") {
        return false;
    }
    tok.pos += 2;
    tok.skip_whitespace();
    matches!(tok.peek(), Some(b'/')) || tok.starts_keyword(b"ID")
}

/// Standard PDF content-stream operators (ISO 32000-1 Table 51 / Table A.1),
/// excluding `ID` and `EI` which are only valid inside an inline image.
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
            | "BI"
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
}
