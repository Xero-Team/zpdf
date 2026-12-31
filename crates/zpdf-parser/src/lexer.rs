use zpdf_core::{Error, ObjectId, ParseLimits, PdfName, PdfObject, PdfString, Result};

pub struct Lexer<'a> {
    data: &'a [u8],
    pos: usize,
    /// Furthest byte index reached by this lexer (including speculative
    /// reference lookahead that later rewound `pos`), used to account for
    /// cumulative recovery scan work without adding per-byte overhead.
    furthest_pos: usize,
    limits: &'a ParseLimits,
    depth: u32,
}

impl<'a> Lexer<'a> {
    pub fn new(data: &'a [u8], pos: usize, limits: &'a ParseLimits) -> Self {
        Self {
            data,
            pos,
            furthest_pos: pos,
            limits,
            depth: 0,
        }
    }

    /// Increment container-nesting depth, erroring if it exceeds the limit.
    /// Call once on entry to `read_array`/`read_dict`.
    fn enter_container(&mut self) -> Result<()> {
        self.depth += 1;
        if self.depth > self.limits.max_object_depth {
            return Err(Error::RecursionLimit(self.limits.max_object_depth));
        }
        Ok(())
    }

    fn leave_container(&mut self) {
        self.depth = self.depth.saturating_sub(1);
    }

    pub fn pos(&self) -> usize {
        self.pos
    }

    pub fn set_pos(&mut self, pos: usize) {
        self.furthest_pos = self.furthest_pos.max(self.pos);
        self.pos = pos;
    }

    pub(crate) fn furthest_pos(&self) -> usize {
        self.furthest_pos.max(self.pos)
    }

    pub fn is_eof(&self) -> bool {
        self.pos >= self.data.len()
    }

    fn peek(&self) -> Option<u8> {
        self.data.get(self.pos).copied()
    }

    fn advance(&mut self) -> Option<u8> {
        let b = self.data.get(self.pos).copied()?;
        self.pos += 1;
        Some(b)
    }

    pub fn skip_whitespace_and_comments(&mut self) {
        loop {
            match self.peek() {
                Some(b' ' | b'\t' | b'\r' | b'\n' | b'\x00' | b'\x0c') => {
                    self.pos += 1;
                }
                Some(b'%') => {
                    self.pos += 1;
                    while let Some(b) = self.peek() {
                        self.pos += 1;
                        if b == b'\r' || b == b'\n' {
                            break;
                        }
                    }
                }
                _ => break,
            }
        }
    }

    pub fn next_token(&mut self) -> Result<PdfObject> {
        self.skip_whitespace_and_comments();

        if self.is_eof() {
            return Err(Error::UnexpectedEof(self.pos as u64));
        }

        match self.peek().unwrap() {
            b'/' => self.read_name(),
            b'(' => self.read_literal_string(),
            b'<' => {
                if self.data.get(self.pos + 1) == Some(&b'<') {
                    self.read_dict()
                } else {
                    self.read_hex_string()
                }
            }
            b'[' => self.read_array(),
            b'+' | b'-' | b'.' | b'0'..=b'9' => self.read_number(),
            b't' | b'f' => self.read_bool_or_keyword(),
            b'n' => self.read_null_or_keyword(),
            _ => Err(Error::InvalidObject(
                self.pos as u64,
                format!("unexpected byte: 0x{:02x}", self.peek().unwrap()),
            )),
        }
    }

    fn read_name(&mut self) -> Result<PdfObject> {
        self.advance(); // skip '/'
        let start = self.pos;
        while let Some(b) = self.peek() {
            if is_delimiter(b) || is_whitespace(b) {
                break;
            }
            self.pos += 1;
        }
        let raw = &self.data[start..self.pos];
        if raw.len() > self.limits.max_string_length as usize {
            return Err(Error::StringLengthLimit(self.limits.max_string_length));
        }
        let name = decode_name(raw);
        Ok(PdfObject::Name(PdfName::new(name)))
    }

    fn read_literal_string(&mut self) -> Result<PdfObject> {
        self.advance(); // skip '('
        let mut buf = Vec::new();
        let mut depth = 1u32;
        let max = self.limits.max_string_length as usize;

        while let Some(b) = self.advance() {
            match b {
                b'(' => {
                    depth += 1;
                    buf.push(b'(');
                }
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    buf.push(b')');
                }
                b'\\' => {
                    if let Some(esc) = self.advance() {
                        match esc {
                            b'n' => buf.push(b'\n'),
                            b'r' => buf.push(b'\r'),
                            b't' => buf.push(b'\t'),
                            b'b' => buf.push(0x08),
                            b'f' => buf.push(0x0c),
                            b'(' => buf.push(b'('),
                            b')' => buf.push(b')'),
                            b'\\' => buf.push(b'\\'),
                            b'0'..=b'7' => {
                                let mut octal = (esc - b'0') as u16;
                                for _ in 0..2 {
                                    match self.peek() {
                                        Some(c @ b'0'..=b'7') => {
                                            octal = octal * 8 + (c - b'0') as u16;
                                            self.pos += 1;
                                        }
                                        _ => break,
                                    }
                                }
                                buf.push(octal as u8);
                            }
                            b'\r' => {
                                if self.peek() == Some(b'\n') {
                                    self.pos += 1;
                                }
                            }
                            b'\n' => {}
                            _ => buf.push(esc),
                        }
                    }
                }
                // ISO 32000-1 §7.3.4.2: an unescaped CR or CRLF represents
                // one LF. Escapes above, including octal bytes, stay literal.
                b'\r' => {
                    if self.peek() == Some(b'\n') {
                        self.pos += 1;
                    }
                    buf.push(b'\n');
                }
                _ => buf.push(b),
            }
            // Each iteration pushes at most one byte, so a single post-match
            // check is sufficient to bound total string growth.
            if buf.len() > max {
                return Err(Error::StringLengthLimit(self.limits.max_string_length));
            }
        }

        Ok(PdfObject::String(PdfString::new(buf)))
    }

    fn read_hex_string(&mut self) -> Result<PdfObject> {
        self.advance(); // skip '<'
        let mut buf = Vec::new();
        let mut high: Option<u8> = None;
        let max = self.limits.max_string_length as usize;

        loop {
            match self.advance() {
                Some(b'>') => break,
                Some(b) if is_whitespace(b) => continue,
                Some(b) => {
                    let nibble = hex_digit(b).ok_or_else(|| {
                        Error::InvalidObject(self.pos as u64 - 1, "invalid hex digit".into())
                    })?;
                    match high {
                        None => high = Some(nibble),
                        Some(h) => {
                            buf.push((h << 4) | nibble);
                            high = None;
                            if buf.len() > max {
                                return Err(Error::StringLengthLimit(
                                    self.limits.max_string_length,
                                ));
                            }
                        }
                    }
                }
                None => return Err(Error::UnexpectedEof(self.pos as u64)),
            }
        }

        if let Some(h) = high {
            buf.push(h << 4);
        }

        Ok(PdfObject::String(PdfString::new(buf)))
    }

    fn read_number(&mut self) -> Result<PdfObject> {
        let start = self.pos;
        let mut has_dot = false;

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
                _ => break,
            }
        }

        let s = std::str::from_utf8(&self.data[start..self.pos])
            .map_err(|_| Error::InvalidObject(start as u64, "invalid number".into()))?;

        if has_dot {
            let n: f64 = s
                .parse()
                .map_err(|_| Error::InvalidObject(start as u64, format!("bad real: {s}")))?;
            if !n.is_finite() {
                return Err(Error::InvalidObject(
                    start as u64,
                    "non-finite real number".into(),
                ));
            }
            Ok(PdfObject::Real(n))
        } else {
            let n: i64 = s
                .parse()
                .map_err(|_| Error::InvalidObject(start as u64, format!("bad integer: {s}")))?;
            Ok(PdfObject::Integer(n))
        }
    }

    fn read_bool_or_keyword(&mut self) -> Result<PdfObject> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if is_delimiter(b) || is_whitespace(b) {
                break;
            }
            self.pos += 1;
        }
        let word = &self.data[start..self.pos];
        match word {
            b"true" => Ok(PdfObject::Bool(true)),
            b"false" => Ok(PdfObject::Bool(false)),
            _ => Err(Error::InvalidObject(
                start as u64,
                format!("unexpected keyword: {}", String::from_utf8_lossy(word)),
            )),
        }
    }

    fn read_null_or_keyword(&mut self) -> Result<PdfObject> {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if is_delimiter(b) || is_whitespace(b) {
                break;
            }
            self.pos += 1;
        }
        let word = &self.data[start..self.pos];
        match word {
            b"null" => Ok(PdfObject::Null),
            _ => Err(Error::InvalidObject(
                start as u64,
                format!("unexpected keyword: {}", String::from_utf8_lossy(word)),
            )),
        }
    }

    fn read_array(&mut self) -> Result<PdfObject> {
        self.enter_container()?;
        self.advance(); // skip '['
        let mut items = Vec::new();
        loop {
            self.skip_whitespace_and_comments();
            if self.peek() == Some(b']') {
                self.pos += 1;
                break;
            }
            if self.is_eof() {
                return Err(Error::UnexpectedEof(self.pos as u64));
            }
            let obj = self.next_token()?;
            items.push(self.maybe_resolve_ref(obj)?);
        }
        self.leave_container();
        Ok(PdfObject::Array(items))
    }

    fn read_dict(&mut self) -> Result<PdfObject> {
        self.enter_container()?;
        self.pos += 2; // skip '<<'
        let mut dict = zpdf_core::PdfDict::new();
        // Bound on malformed tokens skipped before we give up on this dict, so a
        // pathological body can't make us churn. Well-formed dicts never trip it.
        let mut bad = 0u32;
        const MAX_BAD_TOKENS: u32 = 64;
        loop {
            self.skip_whitespace_and_comments();
            if self.data.get(self.pos..self.pos + 2) == Some(b">>") {
                self.pos += 2;
                break;
            }
            if self.is_eof() {
                // Tolerate a dict whose closing `>>` was truncated or overwritten
                // (e.g. by the next `N 0 obj` header): return what parsed so far
                // rather than failing the whole — often critical-path — object.
                break;
            }
            // Read the key leniently: damaged files routinely corrupt one
            // key/value while the rest of the dict is intact. A non-Name key or
            // an untokenizable byte is skipped, not fatal — but a resource-limit
            // error (depth/recursion) must still propagate so the guards hold.
            let key = match self.next_token() {
                Ok(PdfObject::Name(n)) => n,
                Err(e @ Error::RecursionLimit(_)) => return Err(e),
                Ok(_non_name) => {
                    // next_token already advanced past the stray token.
                    bad += 1;
                    if bad > MAX_BAD_TOKENS {
                        break;
                    }
                    continue;
                }
                Err(_) => {
                    bad += 1;
                    if bad > MAX_BAD_TOKENS {
                        break;
                    }
                    self.pos += 1; // guarantee forward progress past the bad byte
                    continue;
                }
            };
            // A missing or garbled value ends the dict (best effort) instead of
            // aborting the object; a recursion-limit error still propagates.
            let value = match self.next_token() {
                Ok(v) => v,
                Err(e @ Error::RecursionLimit(_)) => return Err(e),
                Err(_) => break,
            };
            let value = match self.maybe_resolve_ref(value) {
                Ok(v) => v,
                Err(e @ Error::RecursionLimit(_)) => return Err(e),
                Err(_) => break,
            };
            dict.insert(key, value);
        }
        self.leave_container();
        Ok(PdfObject::Dict(dict))
    }

    pub(crate) fn maybe_resolve_ref(&mut self, obj: PdfObject) -> Result<PdfObject> {
        if let PdfObject::Integer(num) = obj {
            let saved = self.pos;
            self.skip_whitespace_and_comments();
            if let Some(gen) = self.read_reference_generation() {
                if let (Ok(num), Ok(gen)) = (u32::try_from(num), u16::try_from(gen)) {
                    return Ok(PdfObject::Ref(ObjectId(num, gen)));
                }
                return Ok(PdfObject::Null);
            }
            self.furthest_pos = self.furthest_pos.max(self.pos);
            self.pos = saved;
            Ok(PdfObject::Integer(num))
        } else {
            Ok(obj)
        }
    }

    // ISO 32000-1, 7.3.10: the generation in N G R must be an integer.
    // Scan its spelling first, and convert it only when R follows. Numeric
    // arrays otherwise parse almost every number twice. Non-reference lookahead
    // is normal; its caller restores the position without allocating an error.
    fn read_reference_generation(&mut self) -> Option<i64> {
        let start = self.pos;
        if matches!(self.peek(), Some(b'+' | b'-')) {
            self.pos += 1;
        }
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        let end = self.pos;
        self.skip_whitespace_and_comments();
        if self.peek() != Some(b'R') {
            return None;
        }
        let generation = std::str::from_utf8(self.data.get(start..end)?)
            .ok()?
            .parse::<i64>()
            .ok()?;
        self.pos += 1;
        Some(generation)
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

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_name(raw: &[u8]) -> String {
    let mut result = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        if raw[i] == b'#' && i + 2 < raw.len() {
            if let (Some(h), Some(l)) = (hex_digit(raw[i + 1]), hex_digit(raw[i + 2])) {
                result.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        result.push(raw[i]);
        i += 1;
    }
    match String::from_utf8_lossy(&result) {
        std::borrow::Cow::Borrowed(name) => name.to_owned(),
        std::borrow::Cow::Owned(mut name) => {
            // Replacement characters can leave growth slack. Dictionary keys
            // are immutable once inserted, so compact them before sharing.
            name.shrink_to_fit();
            name
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lim() -> ParseLimits {
        ParseLimits::default()
    }

    #[test]
    fn lex_name() {
        let l = lim();
        let mut lex = Lexer::new(b"/Type", 0, &l);
        let obj = lex.next_token().unwrap();
        assert_eq!(obj, PdfObject::Name(PdfName::new("Type")));
    }

    #[test]
    fn lex_name_with_hex_escape() {
        let l = lim();
        let mut lex = Lexer::new(b"/A#20B", 0, &l);
        let obj = lex.next_token().unwrap();
        assert_eq!(obj, PdfObject::Name(PdfName::new("A B")));
    }

    #[test]
    fn lex_integer() {
        let l = lim();
        let mut lex = Lexer::new(b"42 ", 0, &l);
        assert_eq!(lex.next_token().unwrap(), PdfObject::Integer(42));
    }

    #[test]
    fn lex_negative_real() {
        let l = lim();
        let mut lex = Lexer::new(b"-3.5 ", 0, &l);
        match lex.next_token().unwrap() {
            PdfObject::Real(n) => assert!((n - (-3.5)).abs() < 1e-10),
            other => panic!("expected Real, got {other:?}"),
        }
    }

    #[test]
    fn reject_real_that_overflows_to_infinity() {
        let l = lim();
        let data = format!("{}.0", "9".repeat(400));
        let mut lex = Lexer::new(data.as_bytes(), 0, &l);
        assert!(matches!(lex.next_token(), Err(Error::InvalidObject(_, _))));
    }

    #[test]
    fn lex_literal_string() {
        let l = lim();
        let mut lex = Lexer::new(b"(hello world)", 0, &l);
        let obj = lex.next_token().unwrap();
        assert_eq!(
            obj,
            PdfObject::String(PdfString::new(b"hello world".to_vec()))
        );
    }

    #[test]
    fn literal_string_normalizes_only_unescaped_line_endings() {
        let l = lim();
        let mut lex = Lexer::new(b"(a\rb\r\nc\nd(\r\r\n)\\r\\015\\\r\\\r\n\\\nZ) 42", 0, &l);
        assert_eq!(
            lex.next_token().unwrap(),
            PdfObject::String(PdfString::new(b"a\nb\nc\nd(\n\n)\r\rZ".to_vec()))
        );
        assert_eq!(lex.next_token().unwrap(), PdfObject::Integer(42));
    }

    #[test]
    fn literal_string_limit_counts_normalized_bytes() {
        let mut l = lim();
        l.max_string_length = 1;
        let mut lex = Lexer::new(b"(\r\n) (\r\nx)", 0, &l);
        assert_eq!(
            lex.next_token().unwrap(),
            PdfObject::String(PdfString::new(vec![b'\n']))
        );
        assert!(matches!(lex.next_token(), Err(Error::StringLengthLimit(1))));
    }

    #[test]
    fn lex_literal_string_nested_parens() {
        let l = lim();
        let mut lex = Lexer::new(b"(a (b) c)", 0, &l);
        let obj = lex.next_token().unwrap();
        assert_eq!(obj, PdfObject::String(PdfString::new(b"a (b) c".to_vec())));
    }

    #[test]
    fn lex_hex_string() {
        let l = lim();
        let mut lex = Lexer::new(b"<48656C6C6F>", 0, &l);
        let obj = lex.next_token().unwrap();
        assert_eq!(obj, PdfObject::String(PdfString::new(b"Hello".to_vec())));
    }

    #[test]
    fn lex_array() {
        let l = lim();
        let mut lex = Lexer::new(b"[1 2 3]", 0, &l);
        let obj = lex.next_token().unwrap();
        assert_eq!(
            obj,
            PdfObject::Array(vec![
                PdfObject::Integer(1),
                PdfObject::Integer(2),
                PdfObject::Integer(3),
            ])
        );
    }

    #[test]
    fn lex_dict() {
        let l = lim();
        let mut lex = Lexer::new(b"<< /Type /Page /Count 5 >>", 0, &l);
        let obj = lex.next_token().unwrap();
        match obj {
            PdfObject::Dict(d) => {
                assert_eq!(d.get_name("Type").unwrap(), "Page");
                assert_eq!(d.get_i64("Count").unwrap(), 5);
            }
            other => panic!("expected Dict, got {other:?}"),
        }
    }

    #[test]
    fn lex_bool_and_null() {
        let l = lim();
        let mut lex = Lexer::new(b"true", 0, &l);
        assert_eq!(lex.next_token().unwrap(), PdfObject::Bool(true));

        let mut lex = Lexer::new(b"false", 0, &l);
        assert_eq!(lex.next_token().unwrap(), PdfObject::Bool(false));

        let mut lex = Lexer::new(b"null", 0, &l);
        assert_eq!(lex.next_token().unwrap(), PdfObject::Null);
    }

    #[test]
    fn lex_indirect_ref_in_array() {
        let l = lim();
        let mut lex = Lexer::new(b"[12 0 R]", 0, &l);
        let obj = lex.next_token().unwrap();
        assert_eq!(obj, PdfObject::Array(vec![PdfObject::Ref(ObjectId(12, 0))]));
    }

    #[test]
    fn reference_lookahead_matches_previous_numeric_parser_and_position() {
        // Keep the former speculative numeric parse as an independent oracle:
        // malformed, real and overflowing generations must still rewind, while
        // a valid i64 outside the object-id range consumes R and becomes Null.
        fn previous(lex: &mut Lexer<'_>, num: i64) -> PdfObject {
            let saved = lex.pos;
            lex.skip_whitespace_and_comments();
            if matches!(lex.peek(), Some(b'0'..=b'9' | b'+' | b'-' | b'.')) {
                if let Ok(PdfObject::Integer(gen)) = lex.read_number() {
                    lex.skip_whitespace_and_comments();
                    if lex.peek() == Some(b'R') {
                        lex.pos += 1;
                        return match (u32::try_from(num), u16::try_from(gen)) {
                            (Ok(num), Ok(gen)) => PdfObject::Ref(ObjectId(num, gen)),
                            _ => PdfObject::Null,
                        };
                    }
                }
            }
            lex.pos = saved;
            PdfObject::Integer(num)
        }

        let limits = lim();
        for num in [-1, 0, 12, u32::MAX as i64, u32::MAX as i64 + 1, i64::MAX] {
            for separator in [" ", "% lookahead\r\n", "\0\t"] {
                for generation in [
                    "",
                    "0",
                    "0001",
                    "+2",
                    "-1",
                    "65535",
                    "65536",
                    "2147483648",
                    "9223372036854775807",
                    "9223372036854775808",
                    "-9223372036854775809",
                    "0.0",
                    "-.5",
                    "+",
                    "-",
                    "1..",
                    "1e2",
                    "abc",
                    "１２",
                ] {
                    for suffix in [" R", "R", "% comment\nR", " ", "]", " Rtail"] {
                        let input = format!("{separator}{generation}{suffix}");
                        let mut old = Lexer::new(input.as_bytes(), 0, &limits);
                        let expected = previous(&mut old, num);
                        let mut new = Lexer::new(input.as_bytes(), 0, &limits);
                        let actual = new.maybe_resolve_ref(PdfObject::Integer(num)).unwrap();
                        assert_eq!((actual, new.pos), (expected, old.pos), "{num}, {input:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn skip_comments() {
        let l = lim();
        let mut lex = Lexer::new(b"% comment\n42 ", 0, &l);
        assert_eq!(lex.next_token().unwrap(), PdfObject::Integer(42));
    }

    #[test]
    fn reject_deeply_nested_array() {
        let mut l = lim();
        l.max_object_depth = 10;
        let depth = 50usize;
        let mut data = vec![b'['; depth];
        data.extend(std::iter::repeat_n(b']', depth));
        let mut lex = Lexer::new(&data, 0, &l);
        let err = lex.next_token().unwrap_err();
        assert!(matches!(err, Error::RecursionLimit(10)), "got {err:?}");
    }

    #[test]
    fn reject_deeply_nested_dict() {
        let mut l = lim();
        l.max_object_depth = 5;
        let n = 20usize;
        let mut s = String::new();
        for _ in 0..n {
            s.push_str("<< /a ");
        }
        s.push('1');
        for _ in 0..n {
            s.push_str(" >>");
        }
        let data = s.into_bytes();
        let mut lex = Lexer::new(&data, 0, &l);
        let err = lex.next_token().unwrap_err();
        assert!(matches!(err, Error::RecursionLimit(5)), "got {err:?}");
    }

    #[test]
    fn nested_within_limit_ok() {
        let l = lim(); // depth limit 100
        let data = b"[[[[[1]]]]]"; // depth 5
        let mut lex = Lexer::new(data, 0, &l);
        assert!(lex.next_token().is_ok());
    }

    #[test]
    fn reject_oversized_literal_string() {
        let mut l = lim();
        l.max_string_length = 8;
        let mut data = vec![b'('];
        data.extend(std::iter::repeat_n(b'a', 100));
        data.push(b')');
        let mut lex = Lexer::new(&data, 0, &l);
        let err = lex.next_token().unwrap_err();
        assert!(matches!(err, Error::StringLengthLimit(8)), "got {err:?}");
    }

    #[test]
    fn reject_oversized_hex_string() {
        let mut l = lim();
        l.max_string_length = 4;
        // 20 hex digits => 10 raw bytes > 4
        let mut data = vec![b'<'];
        data.extend(std::iter::repeat_n(b'4', 20));
        data.push(b'>');
        let mut lex = Lexer::new(&data, 0, &l);
        let err = lex.next_token().unwrap_err();
        assert!(matches!(err, Error::StringLengthLimit(4)), "got {err:?}");
    }

    #[test]
    fn reject_oversized_name() {
        let mut l = lim();
        l.max_string_length = 4;
        let mut lex = Lexer::new(b"/abcde", 0, &l);
        assert!(matches!(lex.next_token(), Err(Error::StringLengthLimit(4))));
    }

    #[test]
    fn out_of_range_reference_does_not_wrap() {
        let l = lim();
        let mut lex = Lexer::new(b"[4294967296 0 R -1 0 R 1 65536 R]", 0, &l);
        let obj = lex.next_token().unwrap();
        let arr = obj.as_array().unwrap();
        assert!(arr.iter().all(|o| !matches!(o, PdfObject::Ref(_))));
    }

    #[test]
    fn small_string_within_limit_ok() {
        let l = lim(); // 65536
        let mut lex = Lexer::new(b"(hello)", 0, &l);
        assert_eq!(
            lex.next_token().unwrap(),
            PdfObject::String(PdfString::new(b"hello".to_vec()))
        );
    }
}
