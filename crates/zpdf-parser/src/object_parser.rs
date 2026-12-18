use std::cell::{Cell, OnceCell};
use std::sync::Arc;

use zpdf_core::{
    Error, ObjectId, ParseLimits, PdfDict, PdfObject, PdfStream, PdfStreamData, Result,
};

use crate::lexer::Lexer;

// For very short streams, copying costs less than allocating a range descriptor.
// Keep this policy out of from_shared: explicitly requested views never copy.
const SMALL_STREAM_BYTES: usize = 32;

// Cumulative linear `endstream` scan bytes after which `EndstreamIndex` builds
// a sorted file-wide offset table once, turning further unsized-stream lookups
// from O(n) into O(log k).
const ENDSTREAM_INDEX_THRESHOLD: usize = 64 * 1024;

/// Amortized O(n) `endstream` locator shared across repeated parses of the same
/// file. Small or single unsized-stream files pay only a direct slice scan;
/// once cumulative scanned bytes pass [`ENDSTREAM_INDEX_THRESHOLD`], one linear
/// pass indexes every `endstream` keyword so all subsequent lookups are
/// `O(log k)`.
#[derive(Default)]
pub(crate) struct EndstreamIndex {
    scanned_bytes: Cell<usize>,
    offsets: OnceCell<Vec<usize>>,
}

impl EndstreamIndex {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Return the smallest offset `e` with `pos <= e` and
    /// `e + b"endstream".len() <= search_end` where `data[e..]` starts with
    /// `b"endstream"`.
    pub(crate) fn find_endstream(
        &self,
        data: &[u8],
        pos: usize,
        search_end: usize,
    ) -> Option<usize> {
        const NEEDLE: &[u8] = b"endstream";
        if search_end < pos.saturating_add(NEEDLE.len()) {
            return None;
        }
        if let Some(offsets) = self.offsets.get() {
            return lookup_endstream(offsets, pos, search_end);
        }
        if self.scanned_bytes.get() >= ENDSTREAM_INDEX_THRESHOLD {
            let offsets = self.offsets.get_or_init(|| scan_all_endstreams(data));
            return lookup_endstream(offsets, pos, search_end);
        }
        let hay = data.get(pos..search_end)?;
        let found = find_endstream_linear(hay);
        let scanned = match found {
            Some(rel) => rel + NEEDLE.len(),
            None => hay.len(),
        };
        self.scanned_bytes
            .set(self.scanned_bytes.get().saturating_add(scanned));
        found.map(|rel| pos + rel)
    }
}

fn lookup_endstream(offsets: &[usize], pos: usize, search_end: usize) -> Option<usize> {
    let idx = offsets.partition_point(|&off| off < pos);
    offsets
        .get(idx)
        .copied()
        .filter(|&off| off.saturating_add(b"endstream".len()) <= search_end)
}

fn scan_all_endstreams(data: &[u8]) -> Vec<usize> {
    const NEEDLE: &[u8] = b"endstream";
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + NEEDLE.len() <= data.len() {
        if data[i] == b'e' && &data[i..i + NEEDLE.len()] == NEEDLE {
            out.push(i);
            // `endstream` has no self-overlap, so advance past the whole keyword.
            i += NEEDLE.len();
        } else {
            i += 1;
        }
    }
    out
}

fn find_endstream_linear(hay: &[u8]) -> Option<usize> {
    const NEEDLE: &[u8] = b"endstream";
    let mut i = 0usize;
    while i + NEEDLE.len() <= hay.len() {
        if hay[i] == b'e' && &hay[i..i + NEEDLE.len()] == NEEDLE {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Result of parsing `<num> <gen> obj <value>` without reading any following
/// `stream ... endstream` body.
pub(crate) struct ParsedIndirectHeader {
    pub(crate) id: ObjectId,
    pub(crate) obj: PdfObject,
    /// Byte offset of the `stream` keyword when `obj` is a `PdfObject::Dict`
    /// immediately followed by `stream`.
    pub(crate) stream_kw_pos: Option<usize>,
}

pub struct ObjectParser<'a> {
    data: &'a [u8],
    shared: Option<&'a Arc<[u8]>>,
    limits: &'a ParseLimits,
    /// Value of an indirect stream `/Length` (see [`Self::with_length_resolver`]).
    length_resolver: Option<&'a dyn Fn(ObjectId) -> Option<i64>>,
    /// Shared amortized `endstream` locator for unsized streams.
    endstream_index: Option<&'a EndstreamIndex>,
}

impl<'a> ObjectParser<'a> {
    pub fn new(data: &'a [u8], limits: &'a ParseLimits) -> Self {
        Self {
            data,
            shared: None,
            limits,
            length_resolver: None,
            endstream_index: None,
        }
    }

    /// Parse against shared file storage. Larger streams retain checked views
    /// of `data`; very short streams copy to avoid range-allocation overhead.
    /// The parser itself only borrows the Arc.
    /// [`Self::new`] continues to copy streams from borrowed slices.
    pub fn new_shared(data: &'a Arc<[u8]>, limits: &'a ParseLimits) -> Self {
        Self {
            data,
            shared: Some(data),
            limits,
            length_resolver: None,
            endstream_index: None,
        }
    }

    /// Look up an indirect stream `/Length` with `resolver`. Without one (or
    /// when it returns `None`) the stream's end is found by scanning for
    /// `endstream`, which cannot tell a final CR data byte from the EOL before
    /// the keyword. The resolver must not parse streams itself, so that a
    /// `/Length` cycle cannot recurse.
    pub fn with_length_resolver(mut self, resolver: &'a dyn Fn(ObjectId) -> Option<i64>) -> Self {
        self.length_resolver = Some(resolver);
        self
    }

    /// Reuse a file-wide [`EndstreamIndex`] so repeated unsized-stream parses
    /// stay linear instead of scanning to EOF on every object.
    pub(crate) fn with_endstream_index(mut self, index: &'a EndstreamIndex) -> Self {
        self.endstream_index = Some(index);
        self
    }

    /// Parse an indirect object at the given byte offset.
    /// Expected format: `<num> <gen> obj <value> endobj`
    pub fn parse_indirect_at(&self, offset: usize) -> Result<PdfObject> {
        self.parse_indirect_with_id(offset).map(|(_, obj)| obj)
    }

    /// Like [`parse_indirect_at`](Self::parse_indirect_at), but also returns
    /// the `(num, gen)` actually present in the object header. Callers that
    /// arrived here via an xref entry can compare it against the id they asked
    /// for and trigger repair on a mismatch (stale/corrupt offsets are common
    /// in damaged files).
    pub fn parse_indirect_with_id(&self, offset: usize) -> Result<(ObjectId, PdfObject)> {
        let parsed = self.parse_indirect_header_inner(self.data, offset)?;
        let obj = match (parsed.obj, parsed.stream_kw_pos) {
            (PdfObject::Dict(dict), Some(kw_pos)) => {
                PdfObject::Stream(self.read_stream(dict, kw_pos)?)
            }
            (other, _) => other,
        };
        Ok((parsed.id, obj))
    }

    /// Parse `<num> <gen> obj <value>` without reading any stream body.
    pub(crate) fn parse_indirect_header(&self, offset: usize) -> Result<ParsedIndirectHeader> {
        self.parse_indirect_header_inner(self.data, offset)
    }

    /// Parse `<num> <gen> obj <value>` without reading any stream body, capping
    /// the lexer slice to at most `max_bytes + 1` bytes from `offset` and
    /// returning `(result, bytes_touched)`. Callers enforcing a cumulative byte
    /// budget can detect overrun when `bytes_touched > max_bytes`.
    pub(crate) fn parse_indirect_header_bounded(
        &self,
        offset: usize,
        max_bytes: usize,
    ) -> (Result<ParsedIndirectHeader>, usize) {
        if offset > self.data.len() {
            return (Err(Error::UnexpectedEof(offset as u64)), 0);
        }
        let slice_end = offset
            .saturating_add(max_bytes)
            .saturating_add(1)
            .min(self.data.len());
        let bounded = &self.data[..slice_end];
        let mut lex = Lexer::new(bounded, offset, self.limits);
        let res = self.parse_indirect_header_with_lexer(&mut lex, bounded);
        let consumed = lex.furthest_pos().saturating_sub(offset);
        (res, consumed)
    }

    fn parse_indirect_header_inner(
        &self,
        slice: &[u8],
        offset: usize,
    ) -> Result<ParsedIndirectHeader> {
        let mut lex = Lexer::new(slice, offset, self.limits);
        self.parse_indirect_header_with_lexer(&mut lex, slice)
    }

    fn parse_indirect_header_with_lexer(
        &self,
        lex: &mut Lexer<'_>,
        slice: &[u8],
    ) -> Result<ParsedIndirectHeader> {
        let offset = lex.pos();
        let num_tok = lex.next_token()?;
        let gen_tok = lex.next_token()?;
        let id = match (&num_tok, &gen_tok) {
            (PdfObject::Integer(n), PdfObject::Integer(g)) => {
                match (u32::try_from(*n), u16::try_from(*g)) {
                    (Ok(n), Ok(g)) => ObjectId(n, g),
                    _ => {
                        return Err(Error::InvalidObject(
                            offset as u64,
                            format!("object header out of range: {n} {g} obj"),
                        ))
                    }
                }
            }
            _ => {
                return Err(Error::InvalidObject(
                    offset as u64,
                    "object header is not '<int> <int> obj'".into(),
                ))
            }
        };

        lex.skip_whitespace_and_comments();
        self.expect_keyword_in(slice, lex, b"obj")?;

        let obj = lex.next_token()?;
        // A top-level body may itself be an indirect reference (`N G R`), which
        // the plain tokenizer reads as a bare integer; promote it so resolve()
        // can follow ref-to-ref chains.
        let obj = lex.maybe_resolve_ref(obj)?;

        // Check whether a stream keyword immediately follows a dict without
        // scanning the stream body here.
        lex.skip_whitespace_and_comments();
        let stream_kw_pos =
            if matches!(obj, PdfObject::Dict(_)) && self.starts_with_at(lex.pos(), b"stream") {
                Some(lex.pos())
            } else {
                None
            };

        Ok(ParsedIndirectHeader {
            id,
            obj,
            stream_kw_pos,
        })
    }

    fn expect_keyword_in(&self, slice: &[u8], lex: &mut Lexer<'_>, keyword: &[u8]) -> Result<()> {
        let pos = lex.pos();
        if slice.get(pos..).is_some_and(|s| s.starts_with(keyword)) {
            lex.set_pos(pos + keyword.len());
            Ok(())
        } else {
            Err(Error::InvalidObject(
                pos as u64,
                format!(
                    "expected '{}', got '{}'",
                    String::from_utf8_lossy(keyword),
                    String::from_utf8_lossy(&slice[pos..slice.len().min(pos + keyword.len())])
                ),
            ))
        }
    }

    fn starts_with_at(&self, pos: usize, prefix: &[u8]) -> bool {
        self.data.get(pos..).is_some_and(|s| s.starts_with(prefix))
    }

    fn read_stream(&self, dict: PdfDict, keyword_pos: usize) -> Result<PdfStream> {
        self.read_stream_inner(dict, keyword_pos, None).0
    }

    /// Read a stream whose dictionary was already parsed by
    /// [`Self::parse_indirect_header_bounded`], bounding unsized `endstream`
    /// scans to at most `max_bytes + 1` bytes and returning `(result, bytes_charged)`.
    /// Sized streams charge their raw byte length so overlapping `/ObjStm`
    /// containers cannot amplify recovery work either.
    pub(crate) fn read_stream_bounded(
        &self,
        dict: PdfDict,
        keyword_pos: usize,
        max_bytes: usize,
    ) -> (Result<PdfStream>, usize) {
        self.read_stream_inner(dict, keyword_pos, Some(max_bytes))
    }

    fn read_stream_inner(
        &self,
        dict: PdfDict,
        keyword_pos: usize,
        max_scan_bytes: Option<usize>,
    ) -> (Result<PdfStream>, usize) {
        let mut pos = keyword_pos + b"stream".len();

        // Skip stream keyword EOL: \r\n or \n (a lone \r is tolerated too).
        if self.data.get(pos) == Some(&b'\r') {
            pos += 1;
        }
        if self.data.get(pos) == Some(&b'\n') {
            pos += 1;
        }

        // Determine the stream's byte length. Trust a non-negative /Length
        // (an indirect one through the length resolver) ONLY if `endstream`
        // actually follows it; otherwise (missing, unresolvable, negative, or
        // simply wrong) fall back to scanning for the `endstream` keyword, so
        // such streams (very common, e.g. Acrobat output) do not decode to
        // empty/garbage data.
        let declared = match dict.get("Length") {
            Some(PdfObject::Integer(n)) => Some(*n),
            Some(PdfObject::Ref(id)) => self.length_resolver.and_then(|resolve| resolve(*id)),
            _ => None,
        }
        .and_then(|n| usize::try_from(n).ok());

        let mut extra_charged = 0usize;
        let declared_end = declared.and_then(|len| {
            let end = pos.checked_add(len)?;
            let remaining = max_scan_bytes.map(|b| b.saturating_sub(extra_charged));
            let (follows, ws_scanned) = self.endstream_follows(end, remaining);
            extra_charged = extra_charged.saturating_add(ws_scanned);
            follows.then_some((end, len))
        });

        let (end, charged) = match declared_end {
            Some((end, len)) => (end, len.saturating_add(extra_charged)),
            None => {
                if let Some(budget) = max_scan_bytes {
                    if extra_charged > budget {
                        return (
                            Err(Error::InvalidObject(
                                pos as u64,
                                "stream: endstream whitespace exceeds recovery budget".into(),
                            )),
                            extra_charged,
                        );
                    }
                }
                let remaining = max_scan_bytes.map(|b| b.saturating_sub(extra_charged));
                match self.scan_for_endstream(pos, remaining) {
                    (Ok(end), scanned) => (end, scanned.saturating_add(extra_charged)),
                    (Err(e), scanned) => return (Err(e), scanned.saturating_add(extra_charged)),
                }
            }
        };

        let length = (end - pos) as u64;
        if length > self.limits.max_stream_bytes {
            return (
                Err(Error::StreamSizeLimit(self.limits.max_stream_bytes)),
                charged,
            );
        }

        let data = match self.shared {
            Some(bytes) if end - pos > SMALL_STREAM_BYTES => {
                match PdfStreamData::from_shared(Arc::clone(bytes), pos..end) {
                    Ok(data) => data,
                    Err(e) => return (Err(e), charged),
                }
            }
            _ => PdfStreamData::from(&self.data[pos..end]),
        };

        (Ok(PdfStream { dict, data }), charged)
    }

    /// True if (after optional whitespace) the bytes at `at` begin the
    /// `endstream` keyword, along with the number of whitespace bytes scanned.
    /// Used to validate a declared `/Length` before trusting it; when
    /// `max_ws_bytes` is `Some`, bounds the whitespace scan to `max_ws_bytes + 1`
    /// so recovery budgets still charge adversarial whitespace runs.
    fn endstream_follows(&self, at: usize, max_ws_bytes: Option<usize>) -> (bool, usize) {
        let mut p = at;
        let limit = match max_ws_bytes {
            Some(budget) => at
                .saturating_add(budget)
                .saturating_add(1)
                .min(self.data.len()),
            None => self.data.len(),
        };
        while p < limit {
            if matches!(
                self.data[p],
                b' ' | b'\t' | b'\r' | b'\n' | b'\x00' | b'\x0c'
            ) {
                p += 1;
            } else {
                break;
            }
        }
        let scanned = p.saturating_sub(at);
        let follows = self
            .data
            .get(p..)
            .is_some_and(|s| s.starts_with(b"endstream"));
        (follows, scanned)
    }

    /// Find the stream's data end by scanning for the `endstream` keyword,
    /// stripping the single EOL that precedes it (per spec, not part of the
    /// data). The search is bounded by `max_stream_bytes` (and any tighter
    /// `max_scan_bytes` recovery budget) so a stream missing its `endstream`
    /// cannot force an unbounded scan.
    fn scan_for_endstream(
        &self,
        pos: usize,
        max_scan_bytes: Option<usize>,
    ) -> (Result<usize>, usize) {
        let mut cap = usize::try_from(self.limits.max_stream_bytes)
            .unwrap_or(usize::MAX)
            .saturating_add(b"endstream".len() + 2);
        if let Some(budget) = max_scan_bytes {
            cap = cap.min(budget.saturating_add(1));
        }
        let search_end = pos.saturating_add(cap).min(self.data.len());
        let Some(hay) = self.data.get(pos..search_end) else {
            return (Err(Error::UnexpectedEof(pos as u64)), 0);
        };
        let found = match self.endstream_index {
            Some(index) => index.find_endstream(self.data, pos, search_end),
            None => find_endstream_linear(hay).map(|rel| pos + rel),
        };
        let Some(found_pos) = found else {
            return (
                Err(Error::InvalidObject(
                    pos as u64,
                    "stream: no endstream within size limit".into(),
                )),
                hay.len(),
            );
        };
        let charged = found_pos - pos + b"endstream".len();
        let mut end = found_pos;
        // Strip the EOL immediately before `endstream` (CRLF, LF, or lone CR).
        if end > pos && self.data[end - 1] == b'\n' {
            end -= 1;
            if end > pos && self.data[end - 1] == b'\r' {
                end -= 1;
            }
        } else if end > pos && self.data[end - 1] == b'\r' {
            end -= 1;
        }
        (Ok(end), charged)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_parser_preserves_borrowed_results_and_range_boundaries() {
        let inputs: &[&[u8]] = &[
            b"1 0 obj << /Length 3 >> stream\nABC\nendstream endobj",
            b"1 0 obj << /Length 99 >> stream\r\nABC\r\nendstream endobj",
            b"1 0 obj << /Length -1 >> stream\nABC\nendstream endobj",
            b"1 0 obj << /Length 2 0 R >> stream\nABC\r\nendstream endobj",
            b"1 0 obj << /Length 0 >> stream\nendstream endobj",
            b"1 0 obj << /Length 3 >> stream\nAB",
            b"1 0 obj << /Length 40 >> stream\n0123456789012345678901234567890123456789\nendstream endobj",
        ];
        for input in inputs {
            for max_stream_bytes in [0, 2, 3, 4, 128] {
                let limits = ParseLimits {
                    max_stream_bytes,
                    ..Default::default()
                };
                let bytes: Arc<[u8]> = Arc::from(*input);
                let resolve = |id: ObjectId| (id == ObjectId(2, 0)).then_some(4);
                let borrowed = ObjectParser::new(input, &limits)
                    .with_length_resolver(&resolve)
                    .parse_indirect_with_id(0);
                let shared = ObjectParser::new_shared(&bytes, &limits)
                    .with_length_resolver(&resolve)
                    .parse_indirect_with_id(0);
                match (borrowed, shared) {
                    (Ok(a), Ok(b)) => {
                        assert_eq!(a, b);
                        let data = &b.1.as_stream().unwrap().data;
                        if data.len() > SMALL_STREAM_BYTES {
                            let offset = data.as_ptr() as usize - bytes.as_ptr() as usize;
                            assert_eq!(
                                bytes.get(offset..offset + data.len()),
                                Some(data.as_slice())
                            );
                        }
                    }
                    (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string()),
                    other => panic!("borrowed/shared mismatch: {other:?}"),
                }
            }
        }
    }

    #[test]
    fn shared_stream_outlives_parser_and_detaches_from_file() {
        let bytes: Arc<[u8]> = Arc::from(
            b"1 0 obj << /Length 40 >> stream\n0123456789012345678901234567890123456789\nendstream"
                .as_slice(),
        );
        let weak = Arc::downgrade(&bytes);
        let limits = ParseLimits::default();
        let obj = ObjectParser::new_shared(&bytes, &limits)
            .parse_indirect_at(0)
            .unwrap();
        drop(bytes);
        assert!(weak.upgrade().is_some());
        let PdfObject::Stream(mut stream) = obj else {
            panic!("stream")
        };
        stream.data = stream.data.into_detached();
        assert!(weak.upgrade().is_none());
        assert_eq!(
            stream.data.as_slice(),
            b"0123456789012345678901234567890123456789"
        );
    }

    #[test]
    fn tiny_streams_do_not_retain_shared_file_storage() {
        for len in [0, 1, SMALL_STREAM_BYTES, SMALL_STREAM_BYTES + 1] {
            let payload = "A".repeat(len);
            let bytes: Arc<[u8]> =
                format!("1 0 obj << /Length {len} >> stream\n{payload}\nendstream")
                    .into_bytes()
                    .into();
            let weak = Arc::downgrade(&bytes);
            let object = ObjectParser::new_shared(&bytes, &ParseLimits::default())
                .parse_indirect_at(0)
                .unwrap();
            drop(bytes);
            assert_eq!(weak.upgrade().is_some(), len > SMALL_STREAM_BYTES);
            assert_eq!(
                object.as_stream().unwrap().data.as_slice(),
                payload.as_bytes()
            );
            drop(object);
            assert!(weak.upgrade().is_none());
        }
    }

    #[test]
    fn indirect_length_keeps_a_final_cr_data_byte() {
        let data = b"1 0 obj\n<< /Length 2 0 R >>\nstream\nABC\r\nendstream\nendobj\n";
        let limits = ParseLimits::default();
        let scanned = ObjectParser::new(data, &limits)
            .parse_indirect_at(0)
            .unwrap();
        assert_eq!(
            &*scanned.as_stream().unwrap().data,
            b"ABC",
            "scan strips CR LF"
        );

        let resolve = |id: ObjectId| (id == ObjectId(2, 0)).then_some(4);
        let parser = ObjectParser::new(data, &limits).with_length_resolver(&resolve);
        let obj = parser.parse_indirect_at(0).unwrap();
        assert_eq!(&*obj.as_stream().unwrap().data, b"ABC\r");

        // A resolved length that `endstream` does not follow is not trusted.
        let wrong = |_: ObjectId| Some(2);
        let parser = ObjectParser::new(data, &limits).with_length_resolver(&wrong);
        let obj = parser.parse_indirect_at(0).unwrap();
        assert_eq!(&*obj.as_stream().unwrap().data, b"ABC");
    }

    #[test]
    fn parse_simple_indirect() {
        let data = b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n";
        let limits = ParseLimits::default();
        let parser = ObjectParser::new(data, &limits);
        let obj = parser.parse_indirect_at(0).unwrap();
        match obj {
            PdfObject::Dict(d) => {
                assert_eq!(d.get_name("Type").unwrap(), "Catalog");
            }
            other => panic!("expected Dict, got {other:?}"),
        }
    }

    #[test]
    fn parse_stream_object() {
        let content = b"BT /F1 12 Tf (Hello) Tj ET";
        let obj_bytes = format!("5 0 obj\n<< /Length {} >>\nstream\n", content.len());
        let mut data = obj_bytes.into_bytes();
        data.extend_from_slice(content);
        data.extend_from_slice(b"\nendstream\nendobj\n");

        let limits = ParseLimits::default();
        let parser = ObjectParser::new(&data, &limits);
        let obj = parser.parse_indirect_at(0).unwrap();
        match obj {
            PdfObject::Stream(s) => {
                assert_eq!(s.data.as_ref(), content);
                assert_eq!(s.dict.get_i64("Length").unwrap(), content.len() as i64);
            }
            other => panic!("expected Stream, got {other:?}"),
        }
    }

    #[test]
    fn reject_oversized_stream_length() {
        let limits = ParseLimits {
            max_stream_bytes: 16,
            ..Default::default()
        };
        let body = b"0123456789ABCDEFGHIJ"; // 20 bytes > 16
        let obj_bytes = format!("5 0 obj\n<< /Length {} >>\nstream\n", body.len());
        let mut data = obj_bytes.into_bytes();
        data.extend_from_slice(body);
        data.extend_from_slice(b"\nendstream\nendobj\n");
        let parser = ObjectParser::new(&data, &limits);
        let err = parser.parse_indirect_at(0).unwrap_err();
        assert!(matches!(err, Error::StreamSizeLimit(16)), "got {err:?}");
    }

    /// Helper: parse a single stream object and return its decoded data bytes.
    fn stream_data(data: &[u8]) -> Vec<u8> {
        let limits = ParseLimits::default();
        let parser = ObjectParser::new(data, &limits);
        match parser.parse_indirect_at(0).unwrap() {
            PdfObject::Stream(s) => s.data.to_vec(),
            other => panic!("expected Stream, got {other:?}"),
        }
    }

    #[test]
    fn indirect_length_recovers_via_endstream_scan() {
        // `/Length 99 0 R` is an indirect ref the low-level parser cannot
        // resolve; it must fall back to scanning for `endstream`.
        let mut data = b"5 0 obj\n<< /Length 99 0 R >>\nstream\n".to_vec();
        data.extend_from_slice(b"Hello, world!");
        data.extend_from_slice(b"\nendstream\nendobj\n");
        assert_eq!(stream_data(&data), b"Hello, world!");
    }

    #[test]
    fn missing_length_recovers_via_endstream_scan() {
        let mut data = b"5 0 obj\n<< /Type /Whatever >>\nstream\n".to_vec();
        data.extend_from_slice(b"payload bytes");
        data.extend_from_slice(b"\nendstream\nendobj\n");
        assert_eq!(stream_data(&data), b"payload bytes");
    }

    #[test]
    fn wrong_length_recovers_via_endstream_scan() {
        // Declared /Length 3 but the real body is 5 bytes; `endstream` does not
        // follow at +3, so the scan recovers the true extent.
        let mut data = b"5 0 obj\n<< /Length 3 >>\nstream\n".to_vec();
        data.extend_from_slice(b"Hello");
        data.extend_from_slice(b"\nendstream\nendobj\n");
        assert_eq!(stream_data(&data), b"Hello");
    }

    #[test]
    fn negative_length_recovers_via_endstream_scan() {
        let mut data = b"5 0 obj\n<< /Length -1 >>\nstream\n".to_vec();
        data.extend_from_slice(b"abc");
        data.extend_from_slice(b"\nendstream\nendobj\n");
        assert_eq!(stream_data(&data), b"abc");
    }

    #[test]
    fn correct_length_trusted_even_if_data_contains_endstream_bytes() {
        // A correct /Length must be trusted so binary data that happens to
        // contain the bytes "endstream" is not truncated at the wrong place.
        let body: &[u8] = b"AAendstreamBB"; // 13 bytes, literal "endstream" inside
        let mut data = format!("5 0 obj\n<< /Length {} >>\nstream\n", body.len()).into_bytes();
        data.extend_from_slice(body);
        data.extend_from_slice(b"\nendstream\nendobj\n");
        assert_eq!(stream_data(&data), body);
    }

    #[test]
    fn crlf_before_endstream_is_stripped_on_scan() {
        // When scanning, a CRLF preceding `endstream` must not be included.
        let mut data = b"5 0 obj\n<< >>\nstream\n".to_vec();
        data.extend_from_slice(b"data");
        data.extend_from_slice(b"\r\nendstream\nendobj\n");
        assert_eq!(stream_data(&data), b"data");
    }

    #[test]
    fn parse_indirect_with_id_returns_header_id() {
        let data = b"7 2 obj\n<< /Type /Catalog >>\nendobj\n";
        let limits = ParseLimits::default();
        let parser = ObjectParser::new(data, &limits);
        let (id, obj) = parser.parse_indirect_with_id(0).unwrap();
        assert_eq!(id, ObjectId(7, 2));
        assert!(obj.as_dict().is_ok());
    }

    #[test]
    fn parse_indirect_with_id_rejects_non_integer_header() {
        let data = b"/Name 0 obj\n42\nendobj\n";
        let limits = ParseLimits::default();
        let parser = ObjectParser::new(data, &limits);
        assert!(parser.parse_indirect_with_id(0).is_err());
    }

    #[test]
    fn top_level_ref_body_parses_as_ref() {
        // `4 0 obj 5 0 R endobj` — the body is itself an indirect reference.
        let data = b"4 0 obj\n5 0 R\nendobj\n";
        let limits = ParseLimits::default();
        let parser = ObjectParser::new(data, &limits);
        let obj = parser.parse_indirect_at(0).unwrap();
        assert_eq!(obj, PdfObject::Ref(ObjectId(5, 0)));
    }

    #[test]
    fn deeply_nested_value_in_indirect_object_errors() {
        // The recursion guard must fire even when reached via parse_indirect_at.
        let limits = ParseLimits {
            max_object_depth: 4,
            ..Default::default()
        };
        let n = 20usize;
        let mut inner = String::new();
        for _ in 0..n {
            inner.push('[');
        }
        inner.push('1');
        for _ in 0..n {
            inner.push(']');
        }
        let data = format!("1 0 obj\n{inner}\nendobj\n").into_bytes();
        let parser = ObjectParser::new(&data, &limits);
        let err = parser.parse_indirect_at(0).unwrap_err();
        assert!(matches!(err, Error::RecursionLimit(4)), "got {err:?}");
    }

    #[test]
    fn endstream_index_matches_linear_scan_across_threshold() {
        let mut data = vec![b'x'; ENDSTREAM_INDEX_THRESHOLD + 4096];
        let positions = [10usize, 1024, ENDSTREAM_INDEX_THRESHOLD + 3000];
        for &p in &positions {
            data[p..p + b"endstream".len()].copy_from_slice(b"endstream");
        }
        let index = EndstreamIndex::new();
        // Force enough scanned bytes to cross ENDSTREAM_INDEX_THRESHOLD and build the index.
        let _ = index.find_endstream(&data, 2048, data.len());
        assert!(index.offsets.get().is_none());
        let _ = index.find_endstream(&data, 2048, data.len());
        assert!(index.offsets.get().is_some());

        for &pos in &[
            0usize,
            9,
            10,
            11,
            1024,
            1025,
            ENDSTREAM_INDEX_THRESHOLD + 3000,
            data.len(),
        ] {
            for &end in &[
                pos,
                pos.saturating_add(8),
                pos.saturating_add(9),
                data.len(),
            ] {
                let end = end.min(data.len());
                let expected = data
                    .get(pos..end)
                    .and_then(|hay| {
                        hay.windows(b"endstream".len())
                            .position(|w| w == b"endstream")
                    })
                    .map(|rel| pos + rel);
                assert_eq!(
                    index.find_endstream(&data, pos, end),
                    expected,
                    "mismatch for pos={pos}, end={end}"
                );
            }
        }
    }
}
