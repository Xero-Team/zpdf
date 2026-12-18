//! Damaged-xref recovery: rebuild a synthetic xref table by linearly scanning
//! the file for `<int> <int> obj` headers, then recover or synthesize a trailer.
//!
//! Best-effort only. Limitations:
//!  * Occurrences of the literal bytes `N G obj` inside binary stream data or
//!    strings can be mis-detected. We mitigate this by requiring the `obj`
//!    keyword to sit at a token boundary preceded by two integers, and by
//!    LATER-wins semantics (the real object header, parsed last in file order
//!    for that id, usually wins). We do NOT attempt to skip over stream bodies
//!    by length because /Length itself may be unreliable in a corrupt file.
//!  * Objects that live only inside an /ObjStm are found via an optional second
//!    pass (`index_objstm_members`) once the direct objects are located.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::Arc;

use zpdf_core::{Error, ObjectId, ParseLimits, PdfDict, PdfName, PdfObject, Result};

use crate::filters;
use crate::lexer::Lexer;
use crate::object_parser::{EndstreamIndex, ObjectParser, ParsedIndirectHeader};
use crate::xref::{XrefEntry, XrefTable};

/// Maximum ratio of cumulative recovery raw bytes (lexed + scanned + raw ObjStm
/// payloads) to input file size. Legitimate damaged PDFs touch each byte ~1-2x;
/// adversarial overlapping constructs (unclosed strings, single-line comments,
/// overlapping streams) blow past 4x immediately instead of scaling as O(n²).
const RECOVERY_FILE_SIZE_MULTIPLIER: u64 = 4;

/// Floor for tiny test PDFs so small synthetic fixtures never trip the linear
/// multiplier.
const MIN_RECOVERY_RAW_BUDGET: u64 = 64 * 1024;

/// Cumulative byte budget shared across a recovery or whole-file scan pass.
pub(crate) struct RecoveryBudget {
    raw_limit: u64,
    raw_used: u64,
    decoded_limit: u64,
    decoded_used: u64,
}

impl RecoveryBudget {
    pub(crate) fn new(data_len: usize, limits: &ParseLimits) -> Self {
        let raw_limit = (data_len as u64)
            .saturating_mul(RECOVERY_FILE_SIZE_MULTIPLIER)
            .max(MIN_RECOVERY_RAW_BUDGET);
        Self {
            raw_limit,
            raw_used: 0,
            decoded_limit: limits.max_decoded_stream_bytes,
            decoded_used: 0,
        }
    }

    pub(crate) fn remaining_raw(&self) -> usize {
        usize::try_from(self.raw_limit.saturating_sub(self.raw_used)).unwrap_or(usize::MAX)
    }

    pub(crate) fn charge_raw(&mut self, bytes: u64) -> Result<()> {
        self.raw_used = self.raw_used.saturating_add(bytes);
        if self.raw_used > self.raw_limit {
            return Err(Error::StreamSizeLimit(self.raw_limit));
        }
        Ok(())
    }

    pub(crate) fn decoded_limit(&self) -> u64 {
        self.decoded_limit
    }

    pub(crate) fn remaining_decoded(&self) -> u64 {
        self.decoded_limit.saturating_sub(self.decoded_used)
    }

    pub(crate) fn charge_decoded(&mut self, bytes: u64) -> Result<()> {
        self.decoded_used = self.decoded_used.saturating_add(bytes);
        if self.decoded_used > self.decoded_limit {
            return Err(Error::StreamSizeLimit(self.decoded_limit));
        }
        Ok(())
    }
}

/// Deferred encrypted-root metadata preserved when `/ObjStm` indexing is
/// postponed until after authentication.
pub(crate) struct DeferredEncryptedRoot {
    /// Explicit `/Root` reference from the trailer when present (needs
    /// validation against decrypted `/ObjStm` members).
    pub(crate) explicit_root: Option<ObjectId>,
    /// Direct catalog discovered during header scan, used as fallback if
    /// `explicit_root` does not resolve to a catalog.
    pub(crate) fallback_catalog: Option<ObjectId>,
}

/// Outcome of open-time recovery returned to `PdfFile::parse_with_password_and_limits`.
pub(crate) struct OpenRecovery {
    pub(crate) table: XrefTable,
    pub(crate) trailer: PdfDict,
    /// Present when `/ObjStm` indexing was deferred for `/Encrypt` and `/Root`
    /// still needs validation or compressed-catalog discovery after authentication.
    pub(crate) deferred_encrypted_root: Option<DeferredEncryptedRoot>,
}

/// Entry point for recovery. Single linear pass + trailer recovery.
#[cfg(test)]
pub fn scan_all_objects(data: &Arc<[u8]>, limits: &ParseLimits) -> Result<(XrefTable, PdfDict)> {
    let outcome = scan_all_objects_for_open(data, limits)?;
    Ok((outcome.table, outcome.trailer))
}

/// Internal open-time recovery entry point that preserves deferred encrypted
/// `/Root` validation until `PdfFile::encrypted_objstm_members` runs.
pub(crate) fn scan_all_objects_for_open(
    data: &Arc<[u8]>,
    limits: &ParseLimits,
) -> Result<OpenRecovery> {
    let mut budget = RecoveryBudget::new(data.len(), limits);
    let endstream_index = EndstreamIndex::new();
    let parser = ObjectParser::new_shared(data, limits).with_endstream_index(&endstream_index);

    let recovered = recover_objects(data, limits, &parser, &mut budget, true, true)?;
    let mut table = recovered.table;

    // When the catalog is a direct object shadowed by a later same-id object,
    // re-point the table entry at its true offset so resolve(/Root) lands on
    // the catalog rather than the shadow.
    if let Some((id, Some(offset))) = recovered.catalog {
        table.insert_overwrite(id, XrefEntry::InUse { offset, gen: id.1 });
    }

    // Once a bounded object table is built, a missing catalog is not fatal:
    // return a (possibly Root-less) trailer so the file opens, and
    // the document layer then scans for /Type /Page objects to build the page
    // list. This is what lets headerless / catalog-less fragments render.
    let (trailer, deferred_encrypted_root) = recover_trailer(
        &table,
        &parser,
        recovered.catalog.map(|(id, _)| id),
        recovered.explicit_trailer,
        recovered.explicit_compressed_root_is_catalog,
        recovered.deferred_encrypted_objstms,
        &mut budget,
    )?;
    Ok(OpenRecovery {
        table,
        trailer,
        deferred_encrypted_root,
    })
}

/// The object table of [`scan_all_objects`] alone, for resolving objects the
/// xref misplaces: no catalog search or trailer recovery, which only opening a
/// file needs.
pub fn scan_object_table(data: &Arc<[u8]>, limits: &ParseLimits) -> Result<XrefTable> {
    scan_object_table_inner(data, limits, true)
}

/// Like [`scan_object_table`], but skips pre-decryption `/ObjStm` decoding when
/// the caller already has a decryptor and will index decrypted object streams
/// immediately afterward.
pub(crate) fn scan_direct_object_table(
    data: &Arc<[u8]>,
    limits: &ParseLimits,
) -> Result<XrefTable> {
    scan_object_table_inner(data, limits, false)
}

fn scan_object_table_inner(
    data: &Arc<[u8]>,
    limits: &ParseLimits,
    index_objstms: bool,
) -> Result<XrefTable> {
    let mut budget = RecoveryBudget::new(data.len(), limits);
    let endstream_index = EndstreamIndex::new();
    let parser = ObjectParser::new_shared(data, limits).with_endstream_index(&endstream_index);
    recover_objects(data, limits, &parser, &mut budget, false, index_objstms).map(|r| r.table)
}

struct RecoveryPassResult {
    table: XrefTable,
    catalog: Option<(ObjectId, Option<u64>)>,
    explicit_trailer: Option<PdfDict>,
    /// When the explicit trailer names a compressed `/Root`, records whether
    /// that winning member is a catalog — determined during the first `/ObjStm`
    /// decode so trailer validation never decodes or charges a container twice.
    explicit_compressed_root_is_catalog: Option<bool>,
    /// True when `/ObjStm` decoding was deferred because the explicit trailer
    /// carried `/Encrypt`.
    deferred_encrypted_objstms: bool,
}

/// Single-pass header scan + bounded object inspection + `/ObjStm` indexing.
///
/// Inspects every header without reading stream bodies (skipping `endstream`
/// scans for all non-`/ObjStm` objects), resolves any explicit trailer first
/// (validating `/Type /XRef` stream bodies before trusting their entries), and
/// then decodes surviving `/Type /ObjStm` containers newest-first once under
/// `budget`.
fn recover_objects(
    data: &Arc<[u8]>,
    limits: &ParseLimits,
    parser: &ObjectParser<'_>,
    budget: &mut RecoveryBudget,
    need_catalog_and_trailer: bool,
    index_objstms: bool,
) -> Result<RecoveryPassResult> {
    let headers = scan_object_headers(data, limits)?;

    let mut table = XrefTable::new();
    // LATER occurrence wins (incremental update): overwrite earlier offsets.
    for &(id, offset) in &headers {
        table.insert_overwrite(id, XrefEntry::InUse { offset, gen: id.1 });
    }

    if table.is_empty() {
        return Err(Error::InvalidXref(0));
    }

    let mut direct_catalog: Option<(ObjectId, u64)> = None;
    let mut xref_streams: Vec<(PdfDict, usize)> = Vec::new();
    let mut objstms: Vec<(ObjectId, PdfDict, usize)> = Vec::new();

    if need_catalog_and_trailer || index_objstms {
        for &(id, offset) in &headers {
            let is_surviving = matches!(
                table.get(id),
                Some(XrefEntry::InUse { offset: cur, .. }) if *cur == offset
            );
            if !need_catalog_and_trailer && !is_surviving {
                continue;
            }
            let Ok(file_offset) = usize::try_from(offset) else {
                continue;
            };
            let (parsed_res, consumed) =
                parser.parse_indirect_header_bounded(file_offset, budget.remaining_raw());
            budget.charge_raw(consumed as u64)?;
            let Ok(parsed) = parsed_res else {
                continue;
            };
            if parsed.id != id {
                continue;
            }

            if need_catalog_and_trailer {
                if dict_is_catalog(object_dict(&parsed.obj))
                    && catalog_body_readable(parser, &parsed, budget)?
                {
                    direct_catalog = Some((id, offset));
                }
                if let Some(kw_pos) = parsed.stream_kw_pos {
                    if let PdfObject::Dict(ref d) = parsed.obj {
                        if d.get_name("Type").ok() == Some("XRef") {
                            xref_streams.push((d.clone(), kw_pos));
                        }
                    }
                }
            }

            if index_objstms && is_surviving {
                if let (PdfObject::Dict(d), Some(kw_pos)) = (parsed.obj, parsed.stream_kw_pos) {
                    if d.get_name("Type").unwrap_or("") == "ObjStm" {
                        objstms.push((id, d, kw_pos));
                    }
                }
            }
        }
    }

    // Locate any explicit trailer BEFORE indexing /ObjStm containers so we know
    // whether an explicit `/Root` lives in a compressed stream and can validate
    // it during the single `/ObjStm` decode without decoding or charging twice.
    let explicit_trailer = if need_catalog_and_trailer {
        match find_trailer_dict(data, limits, budget)? {
            Some(d) => Some(d),
            None => find_valid_xref_stream_dict(xref_streams, parser, budget)?,
        }
    } else {
        None
    };
    let explicit_root = explicit_trailer
        .as_ref()
        .and_then(|d| d.get_ref("Root").ok());

    // Defer `/ObjStm` decoding when the explicit trailer carries `/Encrypt`:
    // pre-authentication ciphertext (e.g. AES IV + padding) can exceed the
    // decoded-size check on disk even when the decrypted plaintext fits. The
    // authenticated pass (`PdfFile::encrypted_objstm_members`) indexes them
    // immediately after building the decryptor.
    let is_encrypted = explicit_trailer
        .as_ref()
        .is_some_and(|d| d.get("Encrypt").is_some());

    // Invalid containers remain optional; exhausting the aggregate object or
    // recovery byte budget is fatal just as it is during the direct-header scan.
    let search_compressed_catalog = need_catalog_and_trailer && direct_catalog.is_none();
    let objstms_empty = objstms.is_empty();
    let (compressed_catalog, explicit_compressed_root_is_catalog) =
        if index_objstms && !is_encrypted {
            index_objstm_members(
                data,
                &mut table,
                objstms,
                limits,
                budget,
                search_compressed_catalog,
                explicit_root,
            )?
        } else {
            (None, None)
        };

    let catalog = direct_catalog
        .map(|(id, off)| (id, Some(off)))
        .or_else(|| compressed_catalog.map(|id| (id, None)));

    Ok(RecoveryPassResult {
        table,
        catalog,
        explicit_trailer,
        explicit_compressed_root_is_catalog,
        deferred_encrypted_objstms: index_objstms && is_encrypted && !objstms_empty,
    })
}

/// For a catalog-shaped indirect object, verify its stream body is readable
/// when a `stream` keyword follows the dict. Prevents a later unterminated
/// stream header from overwriting an earlier valid catalog, while keeping
/// readable stream-shaped catalogs accepted.
fn catalog_body_readable(
    parser: &ObjectParser<'_>,
    parsed: &ParsedIndirectHeader,
    budget: &mut RecoveryBudget,
) -> Result<bool> {
    let (PdfObject::Dict(dict), Some(kw_pos)) = (&parsed.obj, parsed.stream_kw_pos) else {
        return Ok(true);
    };
    let (res, charged) = parser.read_stream_bounded(dict.clone(), kw_pos, budget.remaining_raw());
    budget.charge_raw(charged as u64)?;
    Ok(res.is_ok())
}

/// Linear scanner. Returns `(id, offset)` for every `<int> <int> obj` header,
/// in file order, where `offset` is the byte position of the first digit of the
/// object number (exactly what `ObjectParser::parse_indirect_at` expects).
fn scan_object_headers(data: &[u8], limits: &ParseLimits) -> Result<Vec<(ObjectId, u64)>> {
    let n = data.len();
    let mut out: Vec<(ObjectId, u64)> = Vec::new();
    let mut i = 0usize;

    while i + 3 <= n {
        if &data[i..i + 3] != b"obj" {
            i += 1;
            continue;
        }
        // "obj" must sit at a token boundary on the right (ws/delim/EOF), so we
        // do not match the "obj" inside "endobj" via its trailing bytes.
        let right_ok = match data.get(i + 3).copied() {
            None => true,
            Some(b) => is_whitespace(b) || is_delimiter(b),
        };
        if !right_ok {
            i += 1;
            continue;
        }

        if let Some((obj_num, gen, start)) = parse_header_backwards(data, i) {
            if out.len() as u32 >= limits.max_objects {
                return Err(Error::InvalidXref(0));
            }
            out.push((ObjectId(obj_num, gen), start as u64));
        }
        // Advance past this keyword regardless, keeping the scan single-pass.
        i += 3;
    }
    Ok(out)
}

/// Given the index of an `obj` keyword, parse the preceding `<int> <int>`.
/// Returns (obj_num, gen, start_offset_of_first_int) or None.
fn parse_header_backwards(data: &[u8], obj_kw: usize) -> Option<(u32, u16, usize)> {
    // require whitespace between gen and "obj"
    let p = skip_ws_back(data, obj_kw)?;
    let (gen_end, gen_start) = take_int_back(data, p)?;
    let gen: u16 = parse_uint(&data[gen_start..gen_end])?.try_into().ok()?;

    let q = skip_ws_back(data, gen_start)?;
    let (num_end, num_start) = take_int_back(data, q)?;
    let obj_num: u32 = parse_uint(&data[num_start..num_end])?;

    // Left boundary: start-of-file or a whitespace/delimiter before the number.
    if num_start > 0 {
        let prev = data[num_start - 1];
        if !(is_whitespace(prev) || is_delimiter(prev)) {
            return None;
        }
    }
    Some((obj_num, gen, num_start))
}

/// Skip a run of whitespace ending at `end` (exclusive). Returns the index of
/// the first whitespace byte of the run, or None if there was no whitespace.
fn skip_ws_back(data: &[u8], end: usize) -> Option<usize> {
    let mut p = end;
    let mut saw = false;
    while p > 0 && is_whitespace(data[p - 1]) {
        p -= 1;
        saw = true;
    }
    if saw {
        Some(p)
    } else {
        None
    }
}

/// Given an index `end` one-past a digit run, return (end, start) covering the
/// contiguous ascii-digit run ending at `end`. None if no digit precedes `end`.
fn take_int_back(data: &[u8], end: usize) -> Option<(usize, usize)> {
    let mut p = end;
    while p > 0 && data[p - 1].is_ascii_digit() {
        p -= 1;
    }
    if p == end {
        None
    } else {
        Some((end, p))
    }
}

fn parse_uint(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() || bytes.len() > 10 {
        return None;
    }
    std::str::from_utf8(bytes).ok()?.parse::<u32>().ok()
}

/// Recover a trailer. Preference order: an explicit `trailer << ... >>` (or
/// latest valid `/Type /XRef` stream dict) whose `/Root` actually resolves to a
/// catalog; otherwise the `recovered_catalog` found during object recovery;
/// otherwise the explicit trailer's (unvalidated) `/Root` as a last resort;
/// otherwise a Root-less dict so the file still opens (the document layer scans
/// for `/Type /Page` objects to build the page list).
fn recover_trailer(
    table: &XrefTable,
    parser: &ObjectParser<'_>,
    recovered_catalog: Option<ObjectId>,
    explicit_trailer: Option<PdfDict>,
    explicit_compressed_root_is_catalog: Option<bool>,
    deferred_encrypted_objstms: bool,
    budget: &mut RecoveryBudget,
) -> Result<(PdfDict, Option<DeferredEncryptedRoot>)> {
    if let Some(mut d) = explicit_trailer {
        // Trust an explicit /Root only if it genuinely points at a catalog —
        // fuzzed files routinely carry a /Root aimed at a free/wrong object.
        if let Ok(root) = d.get_ref("Root") {
            if recovered_catalog == Some(root)
                || root_points_at_catalog(
                    table,
                    root,
                    parser,
                    explicit_compressed_root_is_catalog,
                    budget,
                )?
            {
                return Ok((d, None));
            }
            // When `/ObjStm` indexing was deferred for `/Encrypt` and `root`
            // is not already a direct object in `table`, it may live inside an
            // object stream. Preserve `root` until the authenticated pass
            // indexes those containers and validates it.
            if deferred_encrypted_objstms && table.get(root).is_none() {
                return Ok((
                    d,
                    Some(DeferredEncryptedRoot {
                        explicit_root: Some(root),
                        fallback_catalog: recovered_catalog,
                    }),
                ));
            }
        }
        if let Some(root) = recovered_catalog {
            d.insert(PdfName::new("Root"), PdfObject::Ref(root));
            return Ok((d, None));
        }
        // When `/ObjStm` indexing was deferred for `/Encrypt` and no direct
        // catalog was found, let the authenticated pass search encrypted
        // object streams for a catalog — both when `/Root` is absent and when
        // `/Root` points at a direct non-catalog (e.g. a `/Pages` node).
        if deferred_encrypted_objstms {
            return Ok((
                d,
                Some(DeferredEncryptedRoot {
                    explicit_root: None,
                    fallback_catalog: None,
                }),
            ));
        }
        if d.get_ref("Root").is_ok() {
            return Ok((d, None)); // best effort; document layer falls back to a page scan
        }
        if d.get("Encrypt").is_some() {
            return Ok((d, None));
        }
    }

    let mut trailer = PdfDict::new();
    if let Some(root) = recovered_catalog {
        trailer.insert(PdfName::new("Root"), PdfObject::Ref(root));
    }
    Ok((trailer, None))
}

/// True if `root` resolves (via the recovered table, direct or compressed) to a
/// catalog-shaped dict. Used to vet an explicit `trailer /Root` before trusting it.
fn root_points_at_catalog(
    table: &XrefTable,
    root: ObjectId,
    parser: &ObjectParser<'_>,
    explicit_compressed_root_is_catalog: Option<bool>,
    budget: &mut RecoveryBudget,
) -> Result<bool> {
    match table.get(root) {
        Some(XrefEntry::InUse { offset, .. }) => match usize::try_from(*offset) {
            Ok(file_offset) => {
                let (res, consumed) =
                    parser.parse_indirect_header_bounded(file_offset, budget.remaining_raw());
                budget.charge_raw(consumed as u64)?;
                let Ok(parsed) = res else {
                    return Ok(false);
                };
                if !dict_is_catalog(object_dict(&parsed.obj)) {
                    return Ok(false);
                }
                catalog_body_readable(parser, &parsed, budget)
            }
            Err(_) => Ok(false),
        },
        Some(XrefEntry::Compressed { .. }) => {
            Ok(explicit_compressed_root_is_catalog.unwrap_or(false))
        }
        _ => Ok(false),
    }
}

/// Validate `/Type /XRef` stream candidates from newest to oldest, returning
/// the trailer entries of the latest candidate whose stream body parses cleanly
/// under `budget`. A later malformed/truncated `/Type /XRef` header therefore
/// cannot clobber an earlier valid XRef stream's `/Root` or `/Encrypt`.
fn find_valid_xref_stream_dict(
    xref_streams: Vec<(PdfDict, usize)>,
    parser: &ObjectParser<'_>,
    budget: &mut RecoveryBudget,
) -> Result<Option<PdfDict>> {
    for (dict, kw_pos) in xref_streams.into_iter().rev() {
        let (res, charged) = parser.read_stream_bounded(dict, kw_pos, budget.remaining_raw());
        budget.charge_raw(charged as u64)?;
        if let Ok(stream) = res {
            return Ok(Some(extract_xref_trailer_entries(&stream.dict)));
        }
    }
    Ok(None)
}

fn extract_xref_trailer_entries(dict: &PdfDict) -> PdfDict {
    let mut trailer = PdfDict::new();
    for key in ["Root", "Encrypt", "ID", "Info"] {
        if let Some(value) = dict.get(key) {
            trailer.insert(PdfName::new(key), value.clone());
        }
    }
    trailer
}

/// Find the LAST `trailer` keyword in the buffer and lex the following dict.
fn find_trailer_dict(
    data: &[u8],
    limits: &ParseLimits,
    budget: &mut RecoveryBudget,
) -> Result<Option<PdfDict>> {
    let kw = b"trailer";
    let Some(pos) = data.windows(kw.len()).rposition(|w| w == kw) else {
        return Ok(None);
    };
    let start = pos + kw.len();
    let max_bytes = budget.remaining_raw();
    let slice_end = start
        .saturating_add(max_bytes)
        .saturating_add(1)
        .min(data.len());
    let mut lex = Lexer::new(&data[..slice_end], start, limits);
    let res = lex.next_token();
    let consumed = lex.furthest_pos().saturating_sub(start);
    budget.charge_raw(consumed as u64)?;
    Ok(match res {
        Ok(PdfObject::Dict(d)) => Some(d),
        _ => None,
    })
}

/// The dictionary backing an object, whether a bare dict or a stream's dict.
pub(crate) fn object_dict(obj: &PdfObject) -> Option<&PdfDict> {
    match obj {
        PdfObject::Dict(d) => Some(d),
        PdfObject::Stream(s) => Some(&s.dict),
        _ => None,
    }
}

/// Catalog detection tolerant of byte-flipped/absent `/Type`: a dict is a
/// catalog if `/Type` is `/Catalog`, or — when `/Type` is wrong/absent — it is
/// "catalog-shaped": carries `/Pages` and is neither a page-tree node (`/Kids`)
/// nor a page leaf (`/Parent`/`/Contents`/`/MediaBox`).
pub(crate) fn dict_is_catalog(dict: Option<&PdfDict>) -> bool {
    let Some(d) = dict else { return false };
    if d.get_name("Type").ok() == Some("Catalog") {
        return true;
    }
    d.get("Pages").is_some()
        && d.get("Kids").is_none()
        && d.get("Parent").is_none()
        && d.get("Contents").is_none()
        && d.get("MediaBox").is_none()
}

/// A decoded `/ObjStm` container and its members' `(object_num, offset)` table.
struct RecoveredObjStm {
    decoded: Vec<u8>,
    first: usize,
    entries: Vec<(u32, usize)>,
}

impl RecoveredObjStm {
    fn decode(
        dict: PdfDict,
        kw_pos: usize,
        limits: &ParseLimits,
        parser: &ObjectParser<'_>,
        budget: &RefCell<RecoveryBudget>,
        budget_err: &Cell<Option<u64>>,
    ) -> Result<Option<Self>> {
        let (Ok(n_raw), Ok(first_raw)) = (dict.get_i64("N"), dict.get_i64("First")) else {
            return Ok(None);
        };
        let (Ok(n), Ok(first)) = (usize::try_from(n_raw), usize::try_from(first_raw)) else {
            return Ok(None);
        };
        if n > limits.max_objects as usize {
            return Ok(None);
        }

        let remaining_raw = budget.borrow().remaining_raw();
        let (stream_res, charged) = parser.read_stream_bounded(dict, kw_pos, remaining_raw);
        if let Some(limit) = budget_err.get() {
            return Err(Error::StreamSizeLimit(limit));
        }
        budget.borrow_mut().charge_raw(charged as u64)?;
        let Ok(stream) = stream_res else {
            return Ok(None);
        };

        let mut decode_limits = limits.clone();
        decode_limits.max_decoded_stream_bytes = budget.borrow().remaining_decoded();
        let decoded_limit = budget.borrow().decoded_limit();
        let (decoded_res, decode_charged) =
            filters::decode_stream_with_budget_error(&stream.data, &stream.dict, &decode_limits);
        match decoded_res {
            Ok(decoded) => {
                budget.borrow_mut().charge_decoded(decode_charged)?;
                let header = &decoded[..first.min(decoded.len())];
                let mut hlex = Lexer::new(header, 0, limits);
                // A malformed pair (or a /N larger than the pairs present) ends
                // the header, as in `PdfFile::decode_objstm`; earlier members
                // stay usable.
                let mut entries = Vec::with_capacity(n.min(header.len()));
                for _ in 0..n {
                    let pair = (hlex.next_token(), hlex.next_token());
                    let (Ok(num_tok), Ok(offset_tok)) = pair else {
                        break;
                    };
                    let num = num_tok.as_i64().ok().and_then(|v| u32::try_from(v).ok());
                    let offset = offset_tok
                        .as_i64()
                        .ok()
                        .and_then(|o| usize::try_from(o).ok());
                    let (Some(member_num), Some(offset)) = (num, offset) else {
                        break;
                    };
                    entries.push((member_num, offset));
                }
                Ok(Some(Self {
                    decoded,
                    first,
                    entries,
                }))
            }
            Err(Error::StreamSizeLimit(_)) => Err(Error::StreamSizeLimit(decoded_limit)),
            Err(_) => {
                // Charge any intermediate filter work performed before the
                // stream failed normally so repeated failing multi-stage chains
                // cannot bypass the cumulative decoded budget.
                budget.borrow_mut().charge_decoded(decode_charged)?;
                Ok(None)
            }
        }
    }

    fn member_slice(&self, index_in_stream: u32) -> Option<&[u8]> {
        let idx = index_in_stream as usize;
        let start = self.first.checked_add(self.entries.get(idx)?.1)?;
        let end = match self.entries.get(idx + 1) {
            Some(&(_, next)) => self.first.checked_add(next)?,
            None => self.decoded.len(),
        }
        .min(self.decoded.len());
        if start > end {
            return None;
        }
        Some(&self.decoded[start..end])
    }
}

/// For each recovered `/Type /ObjStm` candidate (processed newest-first so an
/// incremental save's replacement container wins over an older one), decode it
/// once under `budget` and add `Compressed` entries for members not already
/// present as direct objects or newer compressed revisions.
///
/// When `search_catalog` is true, also inspect newly-indexed members for the
/// newest compressed catalog. When `explicit_root` matches a newly-indexed
/// compressed member, record whether that winning member is a catalog during
/// this first decode so trailer validation never decodes the container twice.
#[allow(clippy::too_many_arguments)]
fn index_objstm_members(
    data: &Arc<[u8]>,
    table: &mut XrefTable,
    objstms: Vec<(ObjectId, PdfDict, usize)>,
    limits: &ParseLimits,
    budget: &mut RecoveryBudget,
    search_catalog: bool,
    explicit_root: Option<ObjectId>,
) -> Result<(Option<ObjectId>, Option<bool>)> {
    let mut compressed_catalog: Option<ObjectId> = None;
    let mut explicit_root_is_catalog: Option<bool> = None;

    // Snapshot direct object offsets so `/ObjStm` containers with indirect
    // `/Length N 0 R` can resolve their length against the recovered table
    // without borrowing `table` across mutable member insertions.
    let direct_offsets: HashMap<ObjectId, u64> = table
        .object_ids()
        .filter_map(|id| match table.get(id) {
            Some(XrefEntry::InUse { offset, .. }) => Some((id, *offset)),
            _ => None,
        })
        .collect();

    let budget_cell = RefCell::new(std::mem::replace(
        budget,
        RecoveryBudget::new(data.len(), limits),
    ));
    let budget_err = Cell::new(None);
    let length_cache: RefCell<HashMap<ObjectId, Option<i64>>> = RefCell::new(HashMap::new());
    let endstream_index = EndstreamIndex::new();
    let resolve_length = |len_id: ObjectId| -> Option<i64> {
        if budget_err.get().is_some() {
            return None;
        }
        if let Some(&cached) = length_cache.borrow().get(&len_id) {
            return cached;
        }
        let Some(&offset) = direct_offsets.get(&len_id) else {
            length_cache.borrow_mut().insert(len_id, None);
            return None;
        };
        let Ok(file_offset) = usize::try_from(offset) else {
            length_cache.borrow_mut().insert(len_id, None);
            return None;
        };
        let remaining = budget_cell.borrow().remaining_raw();
        let (res, consumed) = ObjectParser::new_shared(data, limits)
            .with_endstream_index(&endstream_index)
            .parse_indirect_header_bounded(file_offset, remaining);
        if let Err(Error::StreamSizeLimit(limit)) =
            budget_cell.borrow_mut().charge_raw(consumed as u64)
        {
            budget_err.set(Some(limit));
            return None;
        }
        let val = match res {
            Ok(parsed) if parsed.id == len_id && parsed.stream_kw_pos.is_none() => {
                parsed.obj.as_i64().ok()
            }
            _ => None,
        };
        length_cache.borrow_mut().insert(len_id, val);
        val
    };
    let parser = ObjectParser::new_shared(data, limits)
        .with_length_resolver(&resolve_length)
        .with_endstream_index(&endstream_index);

    let result = (|| -> Result<(Option<ObjectId>, Option<bool>)> {
        for (sid, dict, kw_pos) in objstms.into_iter().rev() {
            let Some(objstm) =
                RecoveredObjStm::decode(dict, kw_pos, limits, &parser, &budget_cell, &budget_err)?
            else {
                tracing::debug!("recovery: failed to decode ObjStm {sid}");
                continue;
            };

            let mut to_inspect: Vec<(ObjectId, u32)> = Vec::new();
            for (idx, &(member_num, _)) in objstm.entries.iter().enumerate() {
                let member_id = ObjectId(member_num, 0);
                // Direct objects and newer compressed revisions already in `table`
                // take precedence.
                if table.get(member_id).is_none() {
                    if table.len() >= limits.max_objects as usize {
                        return Err(Error::InvalidXref(0));
                    }
                    table.insert_overwrite(
                        member_id,
                        XrefEntry::Compressed {
                            stream_obj: sid.0,
                            index_in_stream: idx as u32,
                        },
                    );
                    let need_for_catalog = search_catalog && compressed_catalog.is_none();
                    let need_for_explicit =
                        explicit_root == Some(member_id) && explicit_root_is_catalog.is_none();
                    if need_for_catalog || need_for_explicit {
                        to_inspect.push((member_id, idx as u32));
                    }
                }
            }

            if !to_inspect.is_empty() {
                // Guard against overlapping member offsets (e.g. [0, N, 0, N, ...])
                // re-lexing the same decoded ObjStm buffer quadratically.
                let lex_limit = (objstm.decoded.len() as u64)
                    .saturating_mul(RECOVERY_FILE_SIZE_MULTIPLIER)
                    .max(MIN_RECOVERY_RAW_BUDGET);
                let mut lex_used = 0u64;
                let mut container_catalog: Option<ObjectId> = None;
                for (member_id, idx) in to_inspect {
                    let Some(slice) = objstm.member_slice(idx) else {
                        if explicit_root == Some(member_id) {
                            explicit_root_is_catalog = Some(false);
                        }
                        continue;
                    };
                    let rem =
                        usize::try_from(lex_limit.saturating_sub(lex_used)).unwrap_or(usize::MAX);
                    let end = rem.saturating_add(1).min(slice.len());
                    let mut lex = Lexer::new(&slice[..end], 0, limits);
                    let res = lex.next_token();
                    lex_used = lex_used.saturating_add(lex.furthest_pos() as u64);
                    if lex_used > lex_limit {
                        return Err(Error::StreamSizeLimit(lex_limit));
                    }
                    let is_cat = res
                        .ok()
                        .is_some_and(|obj| dict_is_catalog(object_dict(&obj)));
                    if explicit_root == Some(member_id) {
                        explicit_root_is_catalog = Some(is_cat);
                    }
                    if search_catalog && compressed_catalog.is_none() && is_cat {
                        container_catalog = Some(member_id);
                    }
                }
                if compressed_catalog.is_none() {
                    compressed_catalog = container_catalog;
                }
            }
        }
        Ok((compressed_catalog, explicit_root_is_catalog))
    })();
    *budget = budget_cell.into_inner();
    result
}

fn is_whitespace(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n' | 0x00 | 0x0c)
}

fn is_delimiter(b: u8) -> bool {
    matches!(
        b,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PdfFile;

    /// Build a minimal 3-object PDF (Catalog, Pages, Page) whose `startxref`
    /// points at a garbage offset and whose xref table is absent.
    fn broken_pdf() -> Vec<u8> {
        let mut d = Vec::new();
        d.extend_from_slice(b"%PDF-1.4\n");
        d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        d.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");
        d.extend_from_slice(
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>\nendobj\n",
        );
        d.extend_from_slice(b"startxref\n99999\n%%EOF\n");
        d
    }

    #[test]
    fn recovers_catalog_from_garbage_startxref() {
        let data = broken_pdf();
        let file = PdfFile::parse(data).expect("recovery should open the file");
        let root = file.trailer.get_ref("Root").expect("recovered /Root");
        assert_eq!(root, ObjectId(1, 0));
        let cat = file.resolve(root).unwrap();
        assert_eq!(cat.as_dict().unwrap().get_name("Type").unwrap(), "Catalog");
    }

    #[test]
    fn recovers_a_catalog_compressed_in_an_object_stream() {
        let catalog = "<< /Type /Catalog /Pages 2 0 R >>";
        let pages = "<< /Type /Pages /Kids [3 0 R] /Count 1 >>";
        let header = format!("1 0 2 {} ", catalog.len() + 1);
        let body = format!("{header}{catalog} {pages}");
        // /N 3 overstates the two header pairs (a writer off-by-one).
        for n in [2, 3] {
            let mut d = b"%PDF-1.5\n".to_vec();
            d.extend_from_slice(
                format!(
                    "4 0 obj\n<< /Type /ObjStm /N {n} /First {} /Length {} >>\nstream\n{body}\nendstream\nendobj\n",
                    header.len(),
                    body.len()
                )
                .as_bytes(),
            );
            d.extend_from_slice(
                b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] >>\nendobj\n",
            );
            d.extend_from_slice(b"startxref\n99999\n%%EOF\n");
            let limits = ParseLimits {
                max_objects: 4, // Two direct objects plus two compressed members.
                ..ParseLimits::default()
            };
            let (table, trailer) = scan_all_objects(&Arc::from(d.as_slice()), &limits).unwrap();
            assert_eq!(table.len(), 4);
            assert_eq!(
                scan_object_table(&Arc::from(d.as_slice()), &limits)
                    .unwrap()
                    .len(),
                4
            );
            let smaller = ParseLimits {
                max_objects: 3,
                ..limits
            };
            assert!(matches!(
                scan_all_objects(&Arc::from(d.as_slice()), &smaller),
                Err(Error::InvalidXref(0))
            ));
            assert!(matches!(
                scan_object_table(&Arc::from(d.as_slice()), &smaller),
                Err(Error::InvalidXref(0))
            ));
            assert!(PdfFile::parse_with_limits(d.clone(), smaller).is_err());
            assert_eq!(trailer.get_ref("Root").unwrap(), ObjectId(1, 0), "/N {n}");
            assert!(matches!(
                table.get(ObjectId(2, 0)),
                Some(XrefEntry::Compressed {
                    index_in_stream: 1,
                    ..
                })
            ));
        }
    }

    #[test]
    fn xref_stream_trailer_entries_survive_recovery() {
        let mut d = broken_pdf();
        d.truncate(d.len() - b"startxref\n99999\n%%EOF\n".len());
        d.extend_from_slice(b"4 0 obj\n<< /Producer (x) >>\nendobj\n");
        d.extend_from_slice(
            b"5 0 obj\n<< /Type /XRef /Size 6 /Root 1 0 R /Info 4 0 R /ID [<01> <02>] \
              /W [1 2 1] /Length 0 >>\nstream\n\nendstream\nendobj\n",
        );
        d.extend_from_slice(b"startxref\n99999\n%%EOF\n");
        let (_, trailer) =
            scan_all_objects(&Arc::from(d.as_slice()), &ParseLimits::default()).unwrap();
        assert_eq!(trailer.get_ref("Root").unwrap(), ObjectId(1, 0));
        assert_eq!(trailer.get_ref("Info").unwrap(), ObjectId(4, 0));
        assert!(trailer.get("ID").is_some());
    }

    #[test]
    fn scan_finds_all_three_objects() {
        let data = broken_pdf();
        let limits = ParseLimits::default();
        let (table, _trailer) = scan_all_objects(&Arc::from(data.as_slice()), &limits).unwrap();
        assert!(table.get(ObjectId(1, 0)).is_some());
        assert!(table.get(ObjectId(2, 0)).is_some());
        assert!(table.get(ObjectId(3, 0)).is_some());
    }

    #[test]
    fn later_occurrence_wins() {
        let mut d = Vec::new();
        d.extend_from_slice(b"%PDF-1.4\n");
        d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /Old true >>\nendobj\n");
        d.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
        let second_off = d.len();
        d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R /New true >>\nendobj\n");
        d.extend_from_slice(b"startxref\n0\n%%EOF\n");

        let limits = ParseLimits::default();
        let (table, _t) = scan_all_objects(&Arc::from(d.as_slice()), &limits).unwrap();
        match table.get(ObjectId(1, 0)).unwrap() {
            XrefEntry::InUse { offset, .. } => assert_eq!(*offset as usize, second_off),
            _ => panic!("expected InUse"),
        }
    }

    #[test]
    fn explicit_trailer_dict_is_preferred() {
        let mut d = Vec::new();
        d.extend_from_slice(b"%PDF-1.4\n");
        d.extend_from_slice(b"7 0 obj\n<< /Type /Catalog /Pages 8 0 R >>\nendobj\n");
        d.extend_from_slice(b"8 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
        d.extend_from_slice(b"trailer\n<< /Root 7 0 R >>\nstartxref\n88888\n%%EOF\n");
        let limits = ParseLimits::default();
        let (_table, trailer) = scan_all_objects(&Arc::from(d.as_slice()), &limits).unwrap();
        assert_eq!(trailer.get_ref("Root").unwrap(), ObjectId(7, 0));
    }

    #[test]
    fn empty_buffer_errors() {
        let data = b"%PDF-1.4\nnothing useful here\n".to_vec();
        let limits = ParseLimits::default();
        assert!(scan_all_objects(&Arc::from(data.as_slice()), &limits).is_err());
    }

    #[test]
    fn respects_max_objects_limit() {
        let mut d = Vec::from(&b"%PDF-1.4\n"[..]);
        for i in 1..=10u32 {
            d.extend_from_slice(format!("{i} 0 obj\n<< >>\nendobj\n").as_bytes());
        }
        let limits = ParseLimits {
            max_objects: 3,
            ..Default::default()
        };
        assert!(scan_all_objects(&Arc::from(d.as_slice()), &limits).is_err());
    }

    #[test]
    fn endobj_is_not_matched_as_header() {
        // "endobj" contains "obj" but must not be parsed as an object header.
        let data = b"%PDF-1.4\n1 0 obj\n<< /Type /Catalog >>\nendobj\n";
        let limits = ParseLimits::default();
        let headers = scan_object_headers(data, &limits).unwrap();
        assert_eq!(headers.len(), 1, "only the real header, not endobj");
        assert_eq!(headers[0].0, ObjectId(1, 0));
    }

    // --- Robustness regressions (adversarial xref/ObjStm inputs must not panic/hang) ---

    #[test]
    fn prev_cycle_terminates() {
        // A trailer whose /Prev points back at its own xref section must not loop
        // forever. Build a valid traditional xref with a self-referencing /Prev.
        let mut d = Vec::new();
        d.extend_from_slice(b"%PDF-1.4\n");
        let off1 = d.len();
        d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        let off2 = d.len();
        d.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
        let xref_off = d.len();
        d.extend_from_slice(b"xref\n0 3\n0000000000 65535 f \n");
        d.extend_from_slice(format!("{off1:010} 00000 n \n{off2:010} 00000 n \n").as_bytes());
        d.extend_from_slice(
            format!(
                "trailer\n<< /Size 3 /Root 1 0 R /Prev {xref_off} >>\nstartxref\n{xref_off}\n%%EOF\n"
            )
            .as_bytes(),
        );
        // Must return (not hang). Cycle is broken by the visited-set.
        let file = PdfFile::parse(d).expect("self-/Prev cycle should still open");
        let cat = file.resolve(ObjectId(1, 0)).unwrap();
        assert_eq!(cat.as_dict().unwrap().get_name("Type").unwrap(), "Catalog");
    }

    #[test]
    fn truncated_xref_subsection_does_not_panic() {
        // xref placed at EOF whose subsection claims 500 entries but only one
        // 18-byte entry fits. Must Err out of the normal path (not panic) and
        // recover via tail-scan.
        let mut head = Vec::new();
        head.extend_from_slice(b"%PDF-1.4\n");
        let off1 = head.len();
        head.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        head.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
        // Fixed-point: the xref begins right after the "startxref\n<off>\n" line.
        let mut off = head.len();
        loop {
            let new_off = head.len() + format!("startxref\n{off}\n").len();
            if new_off == off {
                break;
            }
            off = new_off;
        }
        let mut d = head;
        d.extend_from_slice(format!("startxref\n{off}\n").as_bytes());
        assert_eq!(d.len(), off);
        d.extend_from_slice(b"xref\n0 500\n");
        // One 18-byte entry, no trailing whitespace, ending exactly at EOF.
        d.extend_from_slice(format!("{off1:010} 00000 n").as_bytes());

        let file = PdfFile::parse(d).expect("recovery should open truncated-xref file");
        let cat = file.resolve(ObjectId(1, 0)).unwrap();
        assert_eq!(cat.as_dict().unwrap().get_name("Type").unwrap(), "Catalog");
    }

    #[test]
    fn objstm_descending_offsets_errors_not_panics() {
        // ObjStm with descending member offsets would make data_end < data_start.
        // resolve() must return Err, not panic on the slice.
        let mut d = Vec::new();
        d.extend_from_slice(b"%PDF-1.4\n");
        d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        d.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [] /Count 0 >>\nendobj\n");
        // N=2, First=8, header "6 5 7 0 " => member 6 @ offset 5, member 7 @ 0
        // (descending). Body fills out the 16-byte buffer.
        let body: &[u8] = b"6 5 7 0 ABCDEFGH";
        d.extend_from_slice(
            format!(
                "5 0 obj\n<< /Type /ObjStm /N 2 /First 8 /Length {} >>\nstream\n",
                body.len()
            )
            .as_bytes(),
        );
        d.extend_from_slice(body);
        d.extend_from_slice(b"\nendstream\nendobj\n");
        d.extend_from_slice(b"startxref\n99999\n%%EOF\n"); // garbage -> recovery

        let file = PdfFile::parse(d).expect("recovery opens it");
        // Member 6 lives in ObjStm 5 at a descending offset -> clean Err.
        let r = file.resolve(ObjectId(6, 0));
        assert!(r.is_err(), "expected clean Err, got {r:?}");
    }
}
