mod ccitt;
mod crypt;
pub use crypt::Decryptor;
mod decoded_stream;
pub use decoded_stream::DecodedStreamData;
pub mod filters;
mod header;
mod jbig2;
mod lexer;
mod object_parser;
mod recovery;
mod xref;

pub use header::PdfHeader;
pub use lexer::Lexer;
pub use object_parser::ObjectParser;
pub use xref::{XrefEntry, XrefTable};

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::sync::Arc;
use zpdf_core::{ObjectId, ParseLimits, PdfDict, PdfName, PdfObject, PdfStream, Result};

/// One fully-decoded /Type /ObjStm: decoded bytes + parsed offset table, shared
/// via Arc so a cache hit is a refcount bump, not a copy of the decoded buffer.
struct DecodedObjStm {
    /// Decoded stream bytes (after the filter pipeline).
    data: Arc<[u8]>,
    /// `/First`: byte offset within `data` where object bodies begin.
    first: usize,
    /// Parsed header: (obj_num, offset_within_data) per contained object,
    /// in stream order (index == `index_in_stream`).
    entries: Vec<(u32, usize)>,
    /// First-match `obj_num -> index` map for O(1) fallback lookup when a
    /// damaged xref lists a stale `index_in_stream`.
    entry_index: HashMap<u32, usize>,
}

/// Cached per-container failure reason so repeated requests against a broken
/// or oversized `/ObjStm` do not re-inflate it and still preserve a fixed
/// `StreamSizeLimit` error.
#[derive(Clone, Copy)]
enum ObjStmFailure {
    Decode,
    SizeLimit(u64),
}

/// Result of lazily building the full-file repair table.
/// Distinguishes recovery-budget exhaustion (which must surface as
/// `Error::StreamSizeLimit` instead of turning missing objects into `Null`)
/// from an ordinary empty/failed scan.
enum RepairTableState {
    Ready(XrefTable),
    Unavailable,
    BudgetExceeded(u64),
}

impl RepairTableState {
    fn as_ready(&self) -> Option<&XrefTable> {
        match self {
            Self::Ready(table) => Some(table),
            Self::Unavailable | Self::BudgetExceeded(_) => None,
        }
    }
}

/// Outcome of inspecting one object during whole-file dictionary scans.
/// Distinguishes a successfully resolved non-null non-dictionary (e.g. an
/// integer, array, or stream — which is a definitive non-match and must not
/// fall back to the repair table) from a missing, free, null, or unparseable
/// entry (which may be recovered from the repair table).
enum ScanDictLookup {
    Dict(PdfDict),
    NonDict,
    MissingOrNull,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DictScanMode {
    /// Only dictionary objects listed in the active xref, without aliases.
    Live,
    /// Allow repair, respecting explicit nulls and dangling live references.
    Resolved,
    /// Also look for repaired versions of null objects.
    Repair,
}

/// Shared cumulative work state for whole-file dictionary scans
/// (`find_objects_matching_dict`).
struct DictScanState {
    mode: DictScanMode,
    budget: RefCell<recovery::RecoveryBudget>,
    budget_err: Cell<Option<u64>>,
    length_cache: RefCell<HashMap<ObjectId, Option<i64>>>,
    /// Decoded containers reused across members within this scan even when the
    /// persistent `objstm_cache` is full or disabled. Retained size is bounded
    /// by `budget` (`max_decoded_stream_bytes`) and dropped when the scan ends.
    scan_objstms: HashMap<u32, Option<Arc<DecodedObjStm>>>,
    charged_objstms: std::collections::HashSet<u32>,
    objstm_lex: HashMap<u32, (u64, u64)>,
}

impl DictScanState {
    fn new(data_len: usize, limits: &ParseLimits, mode: DictScanMode) -> Self {
        Self {
            mode,
            budget: RefCell::new(recovery::RecoveryBudget::new(data_len, limits)),
            budget_err: Cell::new(None),
            length_cache: RefCell::new(HashMap::new()),
            scan_objstms: HashMap::new(),
            charged_objstms: std::collections::HashSet::new(),
            objstm_lex: HashMap::new(),
        }
    }

    fn take_budget_err(&self) -> Result<()> {
        if let Some(limit) = self.budget_err.get() {
            return Err(zpdf_core::Error::StreamSizeLimit(limit));
        }
        Ok(())
    }
}

/// Result returned by `PdfFile::encrypted_objstm_members`.
struct EncryptedObjStmMembers {
    members: Vec<(ObjectId, u32, u32)>,
    explicit_root_is_catalog: Option<bool>,
    compressed_catalog: Option<ObjectId>,
}

pub struct PdfFile {
    data: Arc<[u8]>,
    pub header: PdfHeader,
    pub xref: XrefTable,
    pub trailer: zpdf_core::PdfDict,
    limits: ParseLimits,
    /// Standard-security-handler decryptor, built once at open time from the
    /// trailer `/Encrypt` dict. `None` for unencrypted
    /// documents, in which case `resolve`/object-stream decoding are unchanged.
    decryptor: Option<crypt::Decryptor>,
    /// Cache of resolved top-level indirect objects, keyed by ObjectId.
    /// `RefCell` suffices: `PdfFile` is never shared across threads in this
    /// workspace (swap to `Mutex` if that ever changes).
    /// Entries are shared so [`Self::resolve_shared`] can hand them out
    /// without cloning.
    object_cache: RefCell<HashMap<ObjectId, Arc<PdfObject>>>,
    /// Estimated retained bytes in `object_cache`. Cache admission stops at the
    /// caller's limit; resolution still succeeds without retaining the object.
    object_cache_bytes: Cell<u64>,
    /// Cache of decoded object streams, keyed by the ObjStm object number.
    /// Avoids re-decoding the whole stream for every compressed object it holds.
    objstm_cache: RefCell<HashMap<u32, Arc<DecodedObjStm>>>,
    /// Retained decoded-object-stream bytes, including parsed header entries.
    objstm_cache_bytes: Cell<u64>,
    /// Object streams that failed to decode, so the members of a broken or
    /// oversized one do not each inflate it again while preserving
    /// `StreamSizeLimit` errors across repeated resolutions.
    objstm_failed: RefCell<HashMap<u32, ObjStmFailure>>,
    /// Lazily-built repair table: populated at most once by a full-file object
    /// scan, the first time an xref offset turns out to hold the wrong object
    /// (or no parseable object at all). Budget exhaustion is preserved so
    /// callers observe `StreamSizeLimit` instead of silently receiving `Null`.
    /// Open-time recovery is independent of this.
    repair_table: OnceCell<RepairTableState>,
    /// Amortized `endstream` offset index shared across parses on this file so
    /// repeated unsized-stream lookups stay O(log k) after one linear pass.
    endstream_index: object_parser::EndstreamIndex,
}

impl PdfFile {
    pub fn parse(data: impl Into<Arc<[u8]>>) -> Result<Self> {
        Self::parse_with_limits(data, ParseLimits::default())
    }

    pub fn parse_with_limits(data: impl Into<Arc<[u8]>>, limits: ParseLimits) -> Result<Self> {
        Self::parse_with_password_and_limits(data, b"", limits)
    }

    /// Open with a user/owner password (for documents the empty password cannot
    /// decrypt). Returns [`zpdf_core::Error::WrongPassword`] if it authenticates
    /// as neither.
    pub fn parse_with_password(data: impl Into<Arc<[u8]>>, password: &[u8]) -> Result<Self> {
        Self::parse_with_password_and_limits(data, password, ParseLimits::default())
    }

    pub fn parse_with_password_and_limits(
        data: impl Into<Arc<[u8]>>,
        password: &[u8],
        limits: ParseLimits,
    ) -> Result<Self> {
        let data: Arc<[u8]> = data.into();
        // A missing `%PDF` marker is not fatal on its own: a sliced/headerless
        // fragment that begins directly with `N G obj` can still be opened by the
        // object-scan recovery below. Defer the NotAPdf verdict until recovery
        // has also come up empty.
        let header_res = header::parse_header(&data);

        // Try the normal xref pipeline first. Fall back to tail-scan recovery if
        // it fails structurally OR yields a trailer whose /Root doesn't resolve.
        let normal = xref::parse_xref_and_trailer(&data, &limits);
        let mut recovered = false;
        let mut deferred_encrypted_root: Option<recovery::DeferredEncryptedRoot> = None;
        let (xref, trailer) = match normal {
            Ok((xref, trailer)) if root_resolves(&data, &xref, &trailer, &limits) => {
                (xref, trailer)
            }
            other => {
                match &other {
                    Err(e) => {
                        tracing::warn!("xref parse failed ({e}); attempting tail-scan recovery")
                    }
                    Ok(_) => {
                        tracing::warn!("xref /Root did not resolve; attempting tail-scan recovery")
                    }
                }
                match recovery::scan_all_objects_for_open(&data, &limits) {
                    Ok(outcome) => {
                        recovered = true;
                        deferred_encrypted_root = outcome.deferred_encrypted_root;
                        (outcome.table, outcome.trailer)
                    }
                    // Resource-budget exhaustion during recovery must surface
                    // immediately rather than silently returning an unusable
                    // xref table.
                    Err(rec_err @ zpdf_core::Error::StreamSizeLimit(_)) => return Err(rec_err),
                    // Recovery failed: fall back to the normal parse if it at
                    // least produced a table, else surface the most useful error.
                    // For a file that never carried a `%PDF` marker, NotAPdf is
                    // more accurate than the recovery layer's InvalidXref.
                    Err(rec_err) => match other {
                        Ok(parsed) => parsed,
                        Err(_) if header_res.is_err() => return Err(zpdf_core::Error::NotAPdf),
                        Err(_) => return Err(rec_err),
                    },
                }
            }
        };
        // Past this point the document is structurally usable; if the version
        // header was absent entirely, assume a modern default (matching
        // header::parse_header's malformed-version fallback) rather than failing.
        let header = header_res.unwrap_or(PdfHeader { major: 1, minor: 7 });

        let mut file = Self {
            data,
            header,
            xref,
            trailer,
            limits,
            decryptor: None,
            object_cache: RefCell::new(HashMap::new()),
            object_cache_bytes: Cell::new(0),
            objstm_cache: RefCell::new(HashMap::new()),
            objstm_cache_bytes: Cell::new(0),
            objstm_failed: RefCell::new(Default::default()),
            repair_table: OnceCell::new(),
            endstream_index: object_parser::EndstreamIndex::new(),
        };
        // Build the decryptor *after* construction so it can use `resolve` to
        // fetch the (never-encrypted) /Encrypt dict; `decryptor` is still `None`
        // at this point, so that resolve does not try to decrypt it.
        file.decryptor = file.build_decryptor(password)?;
        if file.decryptor.is_some() {
            if recovered {
                let explicit_root = deferred_encrypted_root
                    .as_ref()
                    .and_then(|d| d.explicit_root);
                let search_compressed_catalog = deferred_encrypted_root
                    .as_ref()
                    .is_some_and(|d| d.fallback_catalog.is_none());
                let indexed = file.encrypted_objstm_members(
                    &file.xref,
                    explicit_root,
                    search_compressed_catalog,
                )?;
                insert_compressed_members(&mut file.xref, indexed.members);
                if let Some(deferred) = deferred_encrypted_root {
                    if indexed.explicit_root_is_catalog != Some(true) {
                        if let Some(fallback) =
                            deferred.fallback_catalog.or(indexed.compressed_catalog)
                        {
                            file.trailer
                                .insert(PdfName::new("Root"), PdfObject::Ref(fallback));
                        }
                    }
                }
            }
            // Resolving a missing/stale /Encrypt reference can build the lazy
            // repair scan before authentication. Upgrade that existing table
            // now too, or missing encrypted members stay invisible forever.
            // Preserve a memoized failed/budget-exhausted scan rather than retrying it.
            if let Some(repair) = file.repair_table.take() {
                let repair = match repair {
                    RepairTableState::Ready(mut table) => {
                        let indexed = file.encrypted_objstm_members(&table, None, false)?;
                        insert_compressed_members(&mut table, indexed.members);
                        file.objstm_failed.borrow_mut().clear();
                        RepairTableState::Ready(table)
                    }
                    other => other,
                };
                file.repair_table = OnceCell::from(repair);
            }
        }
        Ok(file)
    }

    /// Recovery indexes `/ObjStm` members before the decryptor exists, so in an
    /// encrypted file every compressed object (often the whole page tree) is
    /// missing from a rebuilt table. List the members of `table`'s object
    /// streams now that the containers decrypt, as `(member, container, index)`.
    ///
    /// Processes containers newest-first by file offset. When `explicit_root`
    /// is provided, validates whether that winning compressed member is a
    /// catalog during this single decode so the caller never decodes or charges
    /// the container twice.
    fn encrypted_objstm_members(
        &self,
        table: &XrefTable,
        explicit_root: Option<ObjectId>,
        search_compressed_catalog: bool,
    ) -> Result<EncryptedObjStmMembers> {
        // Keep only one candidate per object, bounded before insertion. Process
        // containers newest-first by file offset so the winning compressed
        // revision is visited first; scanned direct objects keep precedence.
        let mut members: HashMap<ObjectId, (u64, u32, u32)> = HashMap::new();
        let mut explicit_root_is_catalog: Option<bool> = None;
        let mut compressed_catalog: Option<ObjectId> = None;
        let mut total = table.len();
        if total > self.limits.max_objects as usize {
            return Err(zpdf_core::Error::InvalidXref(0));
        }
        let mut direct_containers: Vec<(ObjectId, u64)> = table
            .object_ids()
            .filter_map(|id| match (id.1, table.get(id)) {
                (0, Some(XrefEntry::InUse { offset, .. })) => Some((id, *offset)),
                _ => None,
            })
            .collect();
        direct_containers.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.0 .0.cmp(&a.0 .0)));

        let budget = RefCell::new(recovery::RecoveryBudget::new(self.data.len(), &self.limits));
        let budget_err = Cell::new(None);
        let length_cache = RefCell::new(HashMap::new());
        let resolve_length = |len_id| {
            self.indirect_length_budgeted(len_id, table, &budget, &budget_err, &length_cache)
        };
        let parser = ObjectParser::new_shared(&self.data, &self.limits)
            .with_length_resolver(&resolve_length)
            .with_endstream_index(&self.endstream_index);

        for (id, offset) in direct_containers {
            let Ok(file_offset) = usize::try_from(offset) else {
                continue;
            };
            let remaining_raw = budget.borrow().remaining_raw();
            let (parsed_res, consumed) =
                parser.parse_indirect_header_bounded(file_offset, remaining_raw);
            budget.borrow_mut().charge_raw(consumed as u64)?;
            let Ok(parsed) = parsed_res else {
                continue;
            };
            let (PdfObject::Dict(dict), Some(kw_pos)) = (parsed.obj, parsed.stream_kw_pos) else {
                continue;
            };
            if dict.get_name("Type").unwrap_or("") != "ObjStm" {
                continue;
            }
            let (Ok(n_raw), Ok(first_raw)) = (dict.get_i64("N"), dict.get_i64("First")) else {
                continue;
            };
            if usize::try_from(n_raw).map_or(true, |n| n > self.limits.max_objects as usize)
                || usize::try_from(first_raw).is_err()
            {
                continue;
            }
            let remaining_raw = budget.borrow().remaining_raw();
            let (stream_res, charged) = parser.read_stream_bounded(dict, kw_pos, remaining_raw);
            if let Some(limit) = budget_err.get() {
                return Err(zpdf_core::Error::StreamSizeLimit(limit));
            }
            budget.borrow_mut().charge_raw(charged as u64)?;
            let Ok(stream) = stream_res else {
                continue;
            };
            let remaining_decoded = budget.borrow().remaining_decoded();
            let decoded_limit = budget.borrow().decoded_limit();
            let (decoded_res, decode_charged) =
                self.decode_objstm_stream_with_limit(id.0, &stream, remaining_decoded);
            let decoded = match decoded_res {
                Ok(decoded) => {
                    budget.borrow_mut().charge_decoded(decode_charged)?;
                    decoded
                }
                Err(zpdf_core::Error::StreamSizeLimit(_)) => {
                    return Err(zpdf_core::Error::StreamSizeLimit(decoded_limit));
                }
                Err(_) => {
                    budget.borrow_mut().charge_decoded(decode_charged)?;
                    continue;
                }
            };
            let mut to_inspect: Vec<(ObjectId, usize)> = Vec::new();
            for (index, (num, _)) in decoded.entries.iter().enumerate() {
                let member = ObjectId(*num, 0);
                match table.get(member) {
                    Some(XrefEntry::Compressed { stream_obj, .. }) => {
                        if matches!(table.get(ObjectId(*stream_obj, 0)),
                            Some(XrefEntry::InUse { offset: old, .. }) if *old >= offset)
                        {
                            continue;
                        }
                    }
                    Some(_) => continue,
                    None => {}
                }
                if let Some((old, _, _)) = members.get(&member) {
                    if *old >= offset {
                        continue;
                    }
                } else if table.get(member).is_none() {
                    if total >= self.limits.max_objects as usize {
                        return Err(zpdf_core::Error::InvalidXref(0));
                    }
                    total += 1;
                }
                members.insert(member, (offset, id.0, index as u32));
                let need_explicit =
                    explicit_root == Some(member) && explicit_root_is_catalog.is_none();
                let need_catalog = search_compressed_catalog && compressed_catalog.is_none();
                if need_explicit || need_catalog {
                    to_inspect.push((member, index));
                }
            }
            if !to_inspect.is_empty() {
                let lex_limit = (decoded.data.len() as u64).saturating_mul(4).max(64 * 1024);
                let mut lex_used = 0u64;
                let mut container_catalog: Option<ObjectId> = None;
                for (member, index) in to_inspect {
                    let slice = decoded.entries.get(index).and_then(|&(_, obj_off)| {
                        let start = decoded.first.checked_add(obj_off)?;
                        let end = match decoded.entries.get(index + 1) {
                            Some(&(_, next)) => decoded.first.checked_add(next)?,
                            None => decoded.data.len(),
                        }
                        .min(decoded.data.len());
                        (start <= end).then(|| &decoded.data[start..end])
                    });
                    let Some(slice) = slice else {
                        if explicit_root == Some(member) {
                            explicit_root_is_catalog = Some(false);
                        }
                        continue;
                    };
                    let rem =
                        usize::try_from(lex_limit.saturating_sub(lex_used)).unwrap_or(usize::MAX);
                    let end = rem.saturating_add(1).min(slice.len());
                    let mut lex = Lexer::new(&slice[..end], 0, &self.limits);
                    let res = lex.next_token();
                    lex_used = lex_used.saturating_add(lex.furthest_pos() as u64);
                    if lex_used > lex_limit {
                        return Err(zpdf_core::Error::StreamSizeLimit(lex_limit));
                    }
                    let is_cat = res
                        .ok()
                        .is_some_and(|obj| recovery::dict_is_catalog(recovery::object_dict(&obj)));
                    if explicit_root == Some(member) {
                        explicit_root_is_catalog = Some(is_cat);
                    }
                    if search_compressed_catalog && compressed_catalog.is_none() && is_cat {
                        container_catalog = Some(member);
                    }
                }
                if compressed_catalog.is_none() {
                    compressed_catalog = container_catalog;
                }
            }
        }
        Ok(EncryptedObjStmMembers {
            members: members
                .into_iter()
                .map(|(id, (_, stream, index))| (id, stream, index))
                .collect(),
            explicit_root_is_catalog,
            compressed_catalog,
        })
    }

    /// Build the full-file repair-scan table; in an encrypted file, skip
    /// pre-decryption `/ObjStm` decoding (even while `decryptor` is still `None`
    /// during `build_decryptor`) and let the authenticated pass index them.
    fn build_repair_table(&self) -> RepairTableState {
        let base = if self.is_encrypted() {
            recovery::scan_direct_object_table(&self.data, &self.limits)
        } else {
            recovery::scan_object_table(&self.data, &self.limits)
        };
        let result = base.and_then(|mut table| {
            if self.decryptor.is_some() {
                let indexed = self.encrypted_objstm_members(&table, None, false)?;
                insert_compressed_members(&mut table, indexed.members);
            }
            Ok(table)
        });
        match result {
            Ok(table) => {
                // Containers that failed at their xref offset get one retry at
                // the offset this scan found (see `decode_objstm`).
                self.objstm_failed.borrow_mut().clear();
                RepairTableState::Ready(table)
            }
            Err(zpdf_core::Error::StreamSizeLimit(limit)) => {
                tracing::warn!("repair object scan exceeded recovery budget ({limit} bytes)");
                RepairTableState::BudgetExceeded(limit)
            }
            Err(e) => {
                tracing::warn!("repair object scan failed: {e}");
                RepairTableState::Unavailable
            }
        }
    }

    fn repair_table_checked(&self) -> Result<Option<&XrefTable>> {
        match self.repair_table.get_or_init(|| self.build_repair_table()) {
            RepairTableState::Ready(table) => Ok(Some(table)),
            RepairTableState::Unavailable => Ok(None),
            RepairTableState::BudgetExceeded(limit) => {
                Err(zpdf_core::Error::StreamSizeLimit(*limit))
            }
        }
    }

    /// True when this successfully opened document is encrypted.
    pub fn is_encrypted(&self) -> bool {
        self.trailer.get("Encrypt").is_some()
    }

    /// The document's decryptor, when one was built at open time. Writers use
    /// it to encrypt objects added to an encrypted document with its key.
    pub fn decryptor(&self) -> Option<&crypt::Decryptor> {
        self.decryptor.as_ref()
    }

    /// Construct the Standard-security-handler decryptor from the trailer
    /// `/Encrypt` dictionary, the first element of `/ID`, and the password.
    /// `Ok(None)` only for unencrypted documents. Authentication failures,
    /// unsupported handlers and malformed dictionaries return distinct errors.
    fn build_decryptor(&self, password: &[u8]) -> Result<Option<crypt::Decryptor>> {
        // /Encrypt is normally an indirect reference, but a direct dict is
        // legal too (a direct dict has no object id to exempt from decryption).
        // The /Encrypt dict is itself never encrypted; resolve it directly.
        let Some(enc) = self.trailer.get("Encrypt") else {
            return Ok(None);
        };
        let (enc_obj, encrypt_ref) = match enc {
            PdfObject::Ref(r) => (self.resolve(*r)?, Some(*r)),
            direct => (direct.clone(), None),
        };
        let enc_dict = enc_obj.as_dict()?;
        let id_first = self.first_id_bytes();
        match crypt::Decryptor::from_encrypt_dict(enc_dict, &id_first, encrypt_ref, password) {
            crypt::BuildResult::Decryptor(d) => Ok(Some(d)),
            crypt::BuildResult::Degrade => Err(zpdf_core::Error::UnsupportedEncryption),
            crypt::BuildResult::WrongPassword => Err(zpdf_core::Error::WrongPassword),
            crypt::BuildResult::PasswordRequired => Err(zpdf_core::Error::PasswordRequired),
            crypt::BuildResult::InvalidEncryption(message) => {
                Err(zpdf_core::Error::InvalidObject(0, message.into()))
            }
        }
    }

    /// Raw bytes of the first element of the trailer `/ID` array (used in the
    /// encryption key derivation). `/ID` is normally a direct array but may be an
    /// indirect reference; resolve it (safe — `decryptor` is still `None` here,
    /// and `/ID` is never encrypted). Empty if absent or malformed.
    fn first_id_bytes(&self) -> Vec<u8> {
        let arr = match self.trailer.get("ID") {
            Some(PdfObject::Array(a)) => Some(std::borrow::Cow::Borrowed(a.as_slice())),
            Some(PdfObject::Ref(r)) => self.resolve(*r).ok().and_then(|o| {
                o.as_array()
                    .ok()
                    .map(|a| std::borrow::Cow::Owned(a.to_vec()))
            }),
            _ => None,
        };
        match arr.as_deref().and_then(|a| a.first()) {
            Some(PdfObject::String(s)) => s.0.clone(),
            _ => Vec::new(),
        }
    }

    #[inline]
    pub fn resolve(&self, id: zpdf_core::ObjectId) -> Result<PdfObject> {
        self.resolve_depth(id, 0)
    }

    /// Like [`Self::resolve`], but shares a cached object instead of cloning
    /// it — for callers that only read a large object, such as a page-tree
    /// node's `/Kids`, once per page.
    pub fn resolve_shared(&self, id: zpdf_core::ObjectId) -> Result<Arc<PdfObject>> {
        self.resolve_shared_depth(id, 0)
    }

    fn resolve_shared_depth(&self, id: ObjectId, depth: u32) -> Result<Arc<PdfObject>> {
        // Same bound and null result as owned resolution, including ref cycles.
        if depth > 32 {
            tracing::warn!("indirect reference chain longer than 32 at {id}; treating as null");
            return Ok(Arc::new(PdfObject::Null));
        }
        if let Some(obj) = self.object_cache.borrow().get(&id) {
            return Ok(Arc::clone(obj));
        }
        let mut obj = match self.resolve_unfollowed(id)? {
            PdfObject::Ref(next) => self.resolve_shared_depth(next, depth + 1)?,
            obj => Arc::new(obj),
        };
        // Move the parsed tree into its Arc once. Owned resolve retains its
        // existing fast path and callers can still mutate their independent copy.
        let cost = estimate_cached_object_bytes(&obj);
        let used = self.object_cache_bytes.get();
        if cost <= self.limits.max_object_cache_bytes.saturating_sub(used)
            && !self.object_cache.borrow().contains_key(&id)
        {
            // Compact only admitted cold objects, as the former cached clone
            // did. Uncached reads keep their original allocation behavior.
            if let Some(parsed) = Arc::get_mut(&mut obj) {
                compact_shared_object(parsed);
            }
            self.object_cache.borrow_mut().insert(id, Arc::clone(&obj));
            self.object_cache_bytes.set(used.saturating_add(cost));
        }
        Ok(obj)
    }

    /// Resolve one indirect object without following a reference stored as its
    /// body. Strings and streams are decrypted, and object-stream members and
    /// repaired xref entries use the same parsing rules as [`Self::resolve`].
    ///
    /// This preserves every graph edge for editors that must consult pending
    /// replacements while following a reference chain. The resolved-object
    /// cache deliberately cannot serve this operation: its values have already
    /// followed those edges.
    pub fn resolve_unfollowed(&self, id: ObjectId) -> Result<PdfObject> {
        // ISO 32000-1, 7.3.10: a reference to an object that is missing from
        // the xref, or marked free, is a reference to the null object — not an
        // error. BUT a damaged xref frequently just omits (or wrongly frees)
        // objects that physically exist in the file, which would silently empty
        // the page tree. So before treating a missing/free entry as null, give
        // the lazy repair table (one memoized full-file scan) a chance to locate
        // the real object. Normal resolution caches Null too, so repeated
        // dangling references remain cheap for ordinary resolving callers.
        let obj = match self.xref.get(id) {
            Some(XrefEntry::InUse { offset, .. }) => self.parse_at_offset_checked(*offset, id)?,
            Some(XrefEntry::Compressed {
                stream_obj,
                index_in_stream,
            }) => match self.extract_from_object_stream(*stream_obj, *index_in_stream, id) {
                Ok(obj) => obj,
                // A damaged or oversized older container: let lazy repair try
                // a distinct replacement revision while still propagating
                // repair-budget exhaustion and keeping `e` if no replacement
                // succeeds.
                Err(e) => self.repaired_object(id)?.ok_or(e)?,
            },
            // Deleted by an incremental update: the stale bytes the repair
            // scan would find are exactly what the update removed.
            None if self.xref.is_superseded(id) => PdfObject::Null,
            Some(XrefEntry::Free { .. }) => match self.repaired_object(id)? {
                Some(obj) => obj,
                None => {
                    tracing::warn!("reference to free object {id}; treating as null");
                    PdfObject::Null
                }
            },
            None => match self.repaired_object(id)? {
                Some(obj) => obj,
                None => {
                    tracing::warn!("reference to missing object {id}; treating as null");
                    PdfObject::Null
                }
            },
        };

        Ok(obj)
    }

    #[inline]
    fn resolve_depth(&self, id: ObjectId, depth: u32) -> Result<PdfObject> {
        /// Maximum length of a ref-to-ref chain (`1 0 obj 2 0 R endobj` ...)
        /// followed before the reference is treated as null. Guards against
        /// reference cycles (`A -> B -> A`) without a per-call visited set.
        const MAX_REF_CHAIN: u32 = 32;
        if depth > MAX_REF_CHAIN {
            tracing::warn!(
                "indirect reference chain longer than {MAX_REF_CHAIN} at {id}; treating as null"
            );
            return Ok(PdfObject::Null);
        }

        // Fast path: already resolved. The borrow ends with this block.
        if let Some(obj) = self.object_cache.borrow().get(&id) {
            return Ok(PdfObject::clone(obj));
        }

        let obj = self.resolve_unfollowed(id)?;

        // A top-level object body may itself be an indirect reference; follow
        // the chain (depth-limited) so callers always get a direct value.
        let obj = match obj {
            PdfObject::Ref(next) => self.resolve_depth(next, depth + 1)?,
            other => other,
        };

        self.cache_object(id, &obj);
        Ok(obj)
    }

    /// Admit a resolved object only while the configured retained-memory budget
    /// has room. A full cache degrades to reparsing instead of retaining an
    /// attacker-controlled number of objects for the document's lifetime.
    fn cache_object(&self, id: ObjectId, obj: &PdfObject) {
        if self.object_cache.borrow().contains_key(&id) {
            return;
        }
        let cost = estimate_cached_object_bytes(obj);
        let used = self.object_cache_bytes.get();
        if cost > self.limits.max_object_cache_bytes.saturating_sub(used) {
            return;
        }
        self.object_cache
            .borrow_mut()
            .insert(id, Arc::new(obj.clone()));
        self.object_cache_bytes.set(used.saturating_add(cost));
    }

    /// Parse the indirect object at `offset`, validating that the header's
    /// `(num, gen)` matches the id the xref claimed lives there. On mismatch or
    /// parse failure, consult the lazily-built repair table (full-file object
    /// scan, run at most once) before giving up.
    fn parse_at_offset_checked(&self, offset: u64, id: ObjectId) -> Result<PdfObject> {
        let resolve_length = |id| self.indirect_length(id);
        let parser = ObjectParser::new_shared(&self.data, &self.limits)
            .with_length_resolver(&resolve_length)
            .with_endstream_index(&self.endstream_index);
        let file_offset = usize::try_from(offset).map_err(|_| {
            zpdf_core::Error::InvalidObject(offset, "xref offset exceeds address space".into())
        })?;
        match parser.parse_indirect_with_id(file_offset) {
            Ok((pid, mut obj)) if pid == id => {
                // Top-level objects parsed straight from the file are encrypted;
                // RC4-decrypt their strings and stream bytes in place (the
                // decryptor skips the /Encrypt object itself). Objects pulled
                // from an ObjStm take the Compressed arm and are already
                // plaintext (the container was decrypted in get_or_decode_objstm).
                if let Some(dec) = &self.decryptor {
                    dec.decrypt_object(&mut obj, id);
                }
                Ok(obj)
            }
            Ok((pid, _)) => {
                tracing::warn!("xref offset {offset} for {id} holds object {pid}; trying repair");
                self.repaired_object(id)?.ok_or_else(|| {
                    zpdf_core::Error::InvalidObject(
                        offset,
                        format!("xref entry for {id} points at object {pid}"),
                    )
                })
            }
            Err(e) => {
                tracing::warn!("failed to parse {id} at xref offset {offset} ({e}); trying repair");
                match self.repaired_object(id)? {
                    Some(obj) => Ok(obj),
                    None => Err(e),
                }
            }
        }
    }

    /// The integer value of object `id`, for an indirect stream `/Length`:
    /// from the object cache, or parsed straight from its xref offset. A
    /// compressed or non-integer object yields `None` (the caller then scans
    /// for `endstream`): decoding an object stream here could recurse through
    /// that stream's own `/Length`.
    fn indirect_length(&self, id: ObjectId) -> Option<i64> {
        if let Some(obj) = self.object_cache.borrow().get(&id) {
            return obj.as_i64().ok();
        }
        let try_offset = |offset: u64| -> Option<Option<i64>> {
            let offset = usize::try_from(offset).ok()?;
            match ObjectParser::new_shared(&self.data, &self.limits)
                .with_endstream_index(&self.endstream_index)
                .parse_indirect_header(offset)
            {
                Ok(parsed) if parsed.id == id => Some(if parsed.stream_kw_pos.is_none() {
                    parsed.obj.as_i64().ok()
                } else {
                    None
                }),
                _ => None,
            }
        };
        let mut tried_offset = None;
        match self.xref.get(id) {
            Some(XrefEntry::InUse { offset, .. }) => {
                tried_offset = Some(*offset);
                if let Some(val) = try_offset(*offset) {
                    return val;
                }
            }
            Some(XrefEntry::Compressed { .. }) => return None,
            None if self.xref.is_superseded(id) => return None,
            Some(XrefEntry::Free { .. }) | None => {}
        }
        if let Some(XrefEntry::InUse { offset, .. }) = self
            .repair_table
            .get()
            .and_then(RepairTableState::as_ready)
            .and_then(|t| t.get(id))
        {
            if Some(*offset) != tried_offset {
                if let Some(val) = try_offset(*offset) {
                    return val;
                }
            }
        }
        None
    }

    /// Budget-aware, memoized variant of [`Self::indirect_length`] for recovery
    /// and whole-file scans. Reuses resolved results so repeated streams citing
    /// the same `/Length` object do not rescan it, and bounds header lexing
    /// against `budget` so a length followed by a huge comment cannot bypass
    /// the recovery cap.
    fn indirect_length_budgeted(
        &self,
        id: ObjectId,
        table: &XrefTable,
        budget: &RefCell<recovery::RecoveryBudget>,
        budget_err: &Cell<Option<u64>>,
        cache: &RefCell<HashMap<ObjectId, Option<i64>>>,
    ) -> Option<i64> {
        if budget_err.get().is_some() {
            return None;
        }
        if let Some(&cached) = cache.borrow().get(&id) {
            return cached;
        }
        if let Some(obj) = self.object_cache.borrow().get(&id) {
            let val = obj.as_i64().ok();
            cache.borrow_mut().insert(id, val);
            return val;
        }
        if matches!(table.get(id), Some(XrefEntry::Compressed { .. }))
            || (table.get(id).is_none()
                && (matches!(self.xref.get(id), Some(XrefEntry::Compressed { .. }))
                    || (self.xref.get(id).is_none() && self.xref.is_superseded(id))))
        {
            cache.borrow_mut().insert(id, None);
            return None;
        }
        // Try in-use offsets in precedence order (`table`, then live `self.xref`,
        // then an already-ready `repair_table`), skipping Free entries and
        // falling back when an offset fails to parse or fails ID validation.
        let mut offsets: [Option<u64>; 3] = [None; 3];
        let mut n_offsets = 0;
        let mut push_offset = |entry: Option<&XrefEntry>| {
            if let Some(XrefEntry::InUse { offset, .. }) = entry {
                if !offsets[..n_offsets].contains(&Some(*offset)) {
                    offsets[n_offsets] = Some(*offset);
                    n_offsets += 1;
                }
            }
        };
        push_offset(table.get(id));
        push_offset(self.xref.get(id));
        if !self.xref.is_superseded(id) {
            push_offset(
                self.repair_table
                    .get()
                    .and_then(RepairTableState::as_ready)
                    .and_then(|t| t.get(id)),
            );
        }

        let mut val = None;
        for offset in offsets[..n_offsets].iter().flatten().copied() {
            let Ok(file_offset) = usize::try_from(offset) else {
                continue;
            };
            let remaining = budget.borrow().remaining_raw();
            let (res, consumed) = ObjectParser::new_shared(&self.data, &self.limits)
                .with_endstream_index(&self.endstream_index)
                .parse_indirect_header_bounded(file_offset, remaining);
            if let Err(zpdf_core::Error::StreamSizeLimit(limit)) =
                budget.borrow_mut().charge_raw(consumed as u64)
            {
                budget_err.set(Some(limit));
                return None;
            }
            if let Ok(parsed) = res {
                if parsed.id == id {
                    val = if parsed.stream_kw_pos.is_none() {
                        parsed.obj.as_i64().ok()
                    } else {
                        None
                    };
                    break;
                }
            }
        }
        cache.borrow_mut().insert(id, val);
        val
    }

    /// Look up `id` in the repair table, building the table on first use by
    /// running tail-scan recovery over the whole file (memoized; the scan runs
    /// at most once per `PdfFile`). Propagates `Error::StreamSizeLimit` if the
    /// repair scan exhausted its recovery budget; otherwise returns `Ok(None)`
    /// if the scan found nothing or the repaired entry does not hold `id`.
    fn repaired_object(&self, id: ObjectId) -> Result<Option<PdfObject>> {
        let Some(table) = self.repair_table_checked()? else {
            return Ok(None);
        };
        let Some(entry) = table.get(id) else {
            return Ok(None);
        };
        match entry {
            XrefEntry::InUse { offset, .. } => {
                let parser = ObjectParser::new_shared(&self.data, &self.limits)
                    .with_endstream_index(&self.endstream_index);
                let Ok(file_offset) = usize::try_from(*offset) else {
                    return Ok(None);
                };
                let Ok((pid, mut obj)) = parser.parse_indirect_with_id(file_offset) else {
                    return Ok(None);
                };
                if pid != id {
                    return Ok(None);
                }
                if let Some(dec) = &self.decryptor {
                    dec.decrypt_object(&mut obj, id);
                }
                Ok(Some(obj))
            }
            XrefEntry::Compressed {
                stream_obj,
                index_in_stream,
            } => match self.extract_from_object_stream(*stream_obj, *index_in_stream, id) {
                Ok(obj) => Ok(Some(obj)),
                Err(e @ zpdf_core::Error::StreamSizeLimit(_)) => Err(e),
                Err(_) => Ok(None),
            },
            XrefEntry::Free { .. } => Ok(None),
        }
    }

    /// Resolve a stream object and decode its data through the filter pipeline.
    /// `/Filter` and `/DecodeParms` may be indirect references (or arrays
    /// containing them); resolve those before handing the dict to the filter
    /// layer, which has no access to the file.
    pub fn resolve_stream_data(&self, id: zpdf_core::ObjectId) -> Result<Vec<u8>> {
        self.resolve_stream_data_inner(id, true, &self.limits)
    }

    /// Decode a stream, sharing unchanged bytes and moving decoded output.
    /// Shared views may retain this PDF's backing storage after it is dropped.
    pub fn resolve_stream_data_shared(&self, id: ObjectId) -> Result<DecodedStreamData> {
        self.resolve_stream_data_shared_with_limit(id, self.limits.max_decoded_stream_bytes)
    }

    /// Like [`Self::resolve_stream_data_shared`], with a tightened decoded limit.
    pub fn resolve_stream_data_shared_with_limit(
        &self,
        id: ObjectId,
        max_decoded_bytes: u64,
    ) -> Result<DecodedStreamData> {
        let mut limits = self.limits.clone();
        limits.max_decoded_stream_bytes = limits.max_decoded_stream_bytes.min(max_decoded_bytes);
        let obj = self.resolve_shared(id)?;
        let stream = obj.as_stream()?;
        let resolved = self.dict_with_resolved_filters(&stream.dict, true, &limits)?;
        let dict = resolved.as_ref().unwrap_or(&stream.dict);
        Ok(
            match filters::decode_stream_borrowed_with_limits(&stream.data, dict, &limits)? {
                std::borrow::Cow::Borrowed(_) => DecodedStreamData::Shared(stream.data.clone()),
                std::borrow::Cow::Owned(bytes) => DecodedStreamData::Owned(bytes),
            },
        )
    }

    /// Decode with an additional output allowance, for callers accumulating
    /// several decoded streams. This can only tighten the document's existing
    /// filter-chain budget; raw-stream and other parser limits are unchanged.
    pub fn resolve_stream_data_with_limit(
        &self,
        id: ObjectId,
        max_decoded_bytes: u64,
    ) -> Result<Vec<u8>> {
        let mut limits = self.limits.clone();
        limits.max_decoded_stream_bytes = limits.max_decoded_stream_bytes.min(max_decoded_bytes);
        self.resolve_stream_data_inner(id, true, &limits)
    }

    fn resolve_stream_data_inner(
        &self,
        id: zpdf_core::ObjectId,
        inline_globals: bool,
        limits: &ParseLimits,
    ) -> Result<Vec<u8>> {
        let obj = self.resolve_shared(id)?;
        self.decode_resolved_stream(obj.as_stream()?, inline_globals, limits)
    }

    fn decode_resolved_stream(
        &self,
        stream: &PdfStream,
        inline_globals: bool,
        limits: &ParseLimits,
    ) -> Result<Vec<u8>> {
        match self.dict_with_resolved_filters(&stream.dict, inline_globals, limits)? {
            Some(resolved) => filters::decode_stream_with_limits(&stream.data, &resolved, limits),
            None => filters::decode_stream_with_limits(&stream.data, &stream.dict, limits),
        }
    }

    /// Resolve filter names, parameter dictionaries and their scalar options.
    /// Direct values need no dictionary clone. When `inline_globals` is set,
    /// a `/JBIG2Globals` stream reference is also inlined (see
    /// [`Self::inline_jbig2_globals`]).
    fn dict_with_resolved_filters(
        &self,
        dict: &PdfDict,
        inline_globals: bool,
        limits: &ParseLimits,
    ) -> Result<Option<PdfDict>> {
        // Match extract_decode_parms, including an explicitly present null:
        // an ignored DP must not cause resolution or globals decoding errors.
        let parameters_key = if dict.get("DecodeParms").is_some() {
            "DecodeParms"
        } else {
            "DP"
        };
        let keys = ["Filter", parameters_key];
        let slot_needs_resolution = |obj: &PdfObject| {
            matches!(obj, PdfObject::Ref(_))
                || matches!(obj, PdfObject::Dict(d)
                    if d.0.values().any(|v| matches!(v, PdfObject::Ref(_))))
        };
        let needs_resolve = |obj: &PdfObject| match obj {
            PdfObject::Array(a) => a.iter().any(slot_needs_resolution),
            other => slot_needs_resolution(other),
        };
        if !keys.iter().any(|k| dict.get(k).is_some_and(needs_resolve)) {
            return Ok(None);
        }

        let resolve_shallow = |obj: &PdfObject| match obj {
            PdfObject::Ref(r) => self.resolve(*r).unwrap_or(PdfObject::Null),
            other => other.clone(),
        };
        let inline = |obj: PdfObject| {
            if inline_globals {
                self.inline_jbig2_globals(obj, limits)
            } else {
                Ok(obj)
            }
        };
        let mut out = dict.clone();
        for key in keys {
            let Some(value) = dict.get(key) else { continue };
            let mut resolved = match resolve_shallow(value) {
                // Also resolve refs *inside* a (possibly itself indirect) array.
                PdfObject::Array(a) => PdfObject::Array(
                    a.iter()
                        .map(resolve_shallow)
                        .map(inline)
                        .collect::<Result<Vec<_>>>()?,
                ),
                other => inline(other)?,
            };
            // The filter names have already been resolved in the first pass.
            if key == parameters_key {
                if let Some(filters) = out.get("Filter") {
                    self.resolve_decode_parm_scalars(filters, &mut resolved)?;
                }
            }
            out.insert(PdfName::new(key), resolved);
        }
        Ok(Some(out))
    }

    /// Match each parameter dictionary to its filter (ISO 32000-1 §7.3.8.2).
    /// Only follow scalar options consumed by that filter, never arbitrary
    /// descendants or a stream referenced by an unrelated extension key.
    fn resolve_decode_parm_scalars(
        &self,
        filters: &PdfObject,
        params: &mut PdfObject,
    ) -> Result<()> {
        let filters = match filters {
            PdfObject::Array(items) => items.as_slice(),
            one => std::slice::from_ref(one),
        };
        let params = match params {
            PdfObject::Array(items) => items.as_mut_slice(),
            one => std::slice::from_mut(one),
        };
        for (filter, param) in filters.iter().zip(params) {
            let (PdfObject::Name(name), PdfObject::Dict(dict)) = (filter, param) else {
                continue;
            };
            let keys: &[&str] = match name.as_str() {
                "FlateDecode" | "Fl" => &["Predictor", "Colors", "BitsPerComponent", "Columns"],
                "LZWDecode" | "LZW" => &[
                    "Predictor",
                    "Colors",
                    "BitsPerComponent",
                    "Columns",
                    "EarlyChange",
                ],
                "CCITTFaxDecode" | "CCF" => &[
                    "K",
                    "Columns",
                    "Rows",
                    "BlackIs1",
                    "EncodedByteAlign",
                    "EndOfLine",
                    "EndOfBlock",
                    "DamagedRowsBeforeError",
                ],
                "DCTDecode" | "DCT" => &["ColorTransform"],
                _ => continue,
            };
            for &key in keys {
                if let Some(PdfObject::Ref(id)) = dict.get(key) {
                    let value = self.resolve_shared(*id)?;
                    if matches!(&*value, PdfObject::Integer(_) | PdfObject::Bool(_)) {
                        dict.insert(PdfName::new(key), (*value).clone());
                    }
                }
            }
        }
        Ok(())
    }

    /// If `obj` is a DecodeParms dict whose `/JBIG2Globals` is an indirect
    /// stream reference, replace the reference with an inline string holding
    /// the globals stream's *decoded* bytes — the filter layer has no file
    /// access to chase references itself. The globals stream is decoded
    /// without globals inlining of its own, so a crafted reference cycle
    /// cannot recurse. Anything else passes through unchanged.
    fn inline_jbig2_globals(&self, obj: PdfObject, limits: &ParseLimits) -> Result<PdfObject> {
        let PdfObject::Dict(mut d) = obj else {
            return Ok(obj);
        };
        if let Some(PdfObject::Ref(r)) = d.get("JBIG2Globals") {
            let r = *r;
            // Preserve lenient decoding only for an absent or non-stream
            // object. Resolution errors and every actual stream decoding error
            // remain fatal: StreamDecode also carries filter budget exhaustion.
            let globals = match self.resolve(r)? {
                PdfObject::Stream(stream) => PdfObject::String(zpdf_core::PdfString(
                    self.decode_resolved_stream(&stream, false, limits)?,
                )),
                other => {
                    tracing::warn!(
                        "JBIG2Globals {r} resolves to {}; ignoring non-stream globals",
                        other.type_name()
                    );
                    PdfObject::Null
                }
            };
            d.insert(PdfName::new("JBIG2Globals"), globals);
        }
        Ok(PdfObject::Dict(d))
    }

    /// Extract an object from a compressed object stream (/Type /ObjStm).
    /// Extract object `id`, listed at `index_in_stream` of object stream
    /// `stream_obj_num`. A member at that index with another object number
    /// means a wrong xref entry; the header is then searched for `id` instead
    /// of returning an unrelated object (the listed index still serves a
    /// header whose numbers are wrong).
    fn extract_from_object_stream(
        &self,
        stream_obj_num: u32,
        index_in_stream: u32,
        id: ObjectId,
    ) -> Result<PdfObject> {
        let objstm = self.get_or_decode_objstm(stream_obj_num)?;

        let listed = index_in_stream as usize;
        let idx = match objstm.entries.get(listed) {
            Some(&(num, _)) if num == id.0 => listed,
            _ => objstm
                .entry_index
                .get(&id.0)
                .copied()
                .or((listed < objstm.entries.len()).then_some(listed))
                .ok_or_else(|| {
                    zpdf_core::Error::InvalidObject(
                        0,
                        format!(
                            "object stream {stream_obj_num} has no object {} (index {listed}, n={})",
                            id.0,
                            objstm.entries.len()
                        ),
                    )
                })?,
        };

        let (_, obj_offset) = objstm.entries[idx];
        let oob = || {
            zpdf_core::Error::InvalidObject(0, "object stream member offset out of range".into())
        };
        let data_start = objstm.first.checked_add(obj_offset).ok_or_else(oob)?;
        let data_end = if idx + 1 < objstm.entries.len() {
            objstm
                .first
                .checked_add(objstm.entries[idx + 1].1)
                .ok_or_else(oob)?
        } else {
            objstm.data.len()
        };

        // Member offsets are attacker-controlled and need not be monotonic, so
        // guard against start > end and out-of-bounds before slicing (would
        // otherwise panic).
        let data_end = data_end.min(objstm.data.len());
        if data_start > data_end {
            return Err(zpdf_core::Error::InvalidObject(
                0,
                "object stream member offsets out of order".into(),
            ));
        }

        let obj_data = &objstm.data[data_start..data_end];
        let mut lexer = Lexer::new(obj_data, 0, &self.limits);
        lexer.next_token()
    }

    /// Get a decoded object stream from cache, decoding+parsing it once on miss.
    /// Resolves the ObjStm container directly from the xref (it cannot itself
    /// live in another ObjStm) WITHOUT going through `self.resolve`, so it never
    /// re-enters the `object_cache` borrow.
    fn get_or_decode_objstm(&self, stream_obj_num: u32) -> Result<Arc<DecodedObjStm>> {
        if let Some(hit) = self.objstm_cache.borrow().get(&stream_obj_num) {
            return Ok(Arc::clone(hit));
        }
        if let Some(failure) = self.objstm_failed.borrow().get(&stream_obj_num).copied() {
            return match failure {
                ObjStmFailure::SizeLimit(limit) => Err(zpdf_core::Error::StreamSizeLimit(limit)),
                ObjStmFailure::Decode => Err(zpdf_core::Error::StreamDecode(format!(
                    "object stream {stream_obj_num} failed to decode"
                ))),
            };
        }
        let decoded = self.decode_objstm(stream_obj_num);
        if let Err(ref e) = decoded {
            let reason = match e {
                zpdf_core::Error::StreamSizeLimit(limit) => ObjStmFailure::SizeLimit(*limit),
                _ => ObjStmFailure::Decode,
            };
            self.objstm_failed
                .borrow_mut()
                .insert(stream_obj_num, reason);
        }
        decoded
    }

    fn decode_objstm(&self, stream_obj_num: u32) -> Result<Arc<DecodedObjStm>> {
        let stream_id = zpdf_core::ObjectId(stream_obj_num, 0);
        let offset = match self.xref.get(stream_id) {
            Some(XrefEntry::InUse { offset, .. }) => Some(*offset),
            _ => None,
        };
        let decoded = match offset {
            Some(offset) => self.decode_objstm_at(stream_obj_num, offset),
            None => Err(zpdf_core::Error::ObjectNotFound(stream_id)),
        };
        // A damaged xref often points a container at stale bytes; an already
        // built repair scan knows where the container really is.
        let decoded = match decoded {
            Err(e) => match self.repair_table.get().and_then(RepairTableState::as_ready) {
                Some(table) => match table.get(stream_id) {
                    Some(XrefEntry::InUse {
                        offset: repaired, ..
                    }) if Some(*repaired) != offset => {
                        self.decode_objstm_at(stream_obj_num, *repaired)
                    }
                    _ => Err(e),
                },
                None => Err(e),
            },
            ok => ok,
        }?;

        let decoded_arc = Arc::new(decoded);
        let cost = estimate_objstm_bytes(&decoded_arc);
        let used = self.objstm_cache_bytes.get();
        if cost <= self.limits.max_objstm_cache_bytes.saturating_sub(used) {
            self.objstm_cache
                .borrow_mut()
                .insert(stream_obj_num, Arc::clone(&decoded_arc));
            self.objstm_cache_bytes.set(used.saturating_add(cost));
        }
        Ok(decoded_arc)
    }

    /// Decrypt, decode and index the object stream `stream_obj_num` whose
    /// container object starts at `offset`. Uncached.
    fn decode_objstm_at(&self, stream_obj_num: u32, offset: u64) -> Result<DecodedObjStm> {
        let container = self.parse_container_at(offset)?;
        self.decode_objstm_stream(stream_obj_num, container.as_stream()?)
    }

    /// Parse the indirect object at `offset` (an object-stream container),
    /// resolving an indirect `/Length` through the xref.
    fn parse_container_at(&self, offset: u64) -> Result<PdfObject> {
        let resolve_length = |id| self.indirect_length(id);
        let parser = ObjectParser::new_shared(&self.data, &self.limits)
            .with_length_resolver(&resolve_length)
            .with_endstream_index(&self.endstream_index);
        let file_offset = usize::try_from(offset).map_err(|_| {
            zpdf_core::Error::InvalidObject(
                offset,
                "object-stream offset exceeds address space".into(),
            )
        })?;
        parser.parse_indirect_at(file_offset)
    }

    /// Decrypt, decode and index the parsed object-stream container
    /// `stream_obj_num`. Uncached.
    fn decode_objstm_stream(
        &self,
        stream_obj_num: u32,
        stream: &PdfStream,
    ) -> Result<DecodedObjStm> {
        self.decode_objstm_stream_with_limit(
            stream_obj_num,
            stream,
            self.limits.max_decoded_stream_bytes,
        )
        .0
    }

    fn decode_objstm_stream_with_limit(
        &self,
        stream_obj_num: u32,
        stream: &PdfStream,
        max_decoded_bytes: u64,
    ) -> (Result<DecodedObjStm>, u64) {
        // Reject negative /N and /First (attacker-controlled): a negative i64 cast
        // straight to usize becomes a near-usize::MAX value that overflows the
        // offset arithmetic later.
        let neg =
            |what: &str| zpdf_core::Error::InvalidObject(0, format!("ObjStm {what} is negative"));
        let n = match stream
            .dict
            .get_i64("N")
            .and_then(|v| usize::try_from(v).map_err(|_| neg("/N")))
        {
            Ok(n) => n,
            Err(e) => return (Err(e), 0),
        };
        let first = match stream
            .dict
            .get_i64("First")
            .and_then(|v| usize::try_from(v).map_err(|_| neg("/First")))
        {
            Ok(first) => first,
            Err(e) => return (Err(e), 0),
        };
        if n > self.limits.max_objects as usize {
            return (
                Err(zpdf_core::Error::StreamDecode(format!(
                    "ObjStm /N {n} exceeds object limit {}",
                    self.limits.max_objects
                ))),
                0,
            );
        }

        // Decrypt the ObjStm container once, honoring its own crypt filter and
        // Identity exemption just like ordinary streams. Member strings are
        // already plaintext; do not decrypt them again under their object ids.
        let raw: std::borrow::Cow<[u8]> = match &self.decryptor {
            Some(dec) => dec.decrypt_stream_with_dict(
                zpdf_core::ObjectId(stream_obj_num, 0),
                &stream.dict,
                &stream.data,
            ),
            None => std::borrow::Cow::Borrowed(&stream.data),
        };
        let mut decode_limits = self.limits.clone();
        decode_limits.max_decoded_stream_bytes = decode_limits
            .max_decoded_stream_bytes
            .min(max_decoded_bytes);
        let (decoded_res, charged) =
            filters::decode_stream_with_budget_error(&raw, &stream.dict, &decode_limits);
        let decoded = match decoded_res {
            Ok(decoded) => decoded,
            Err(e) => return (Err(e), charged),
        };

        // Parse the header: N pairs of (obj_num, offset_within_data). Capacity is
        // bounded by the header length to avoid a huge allocation on a bogus /N,
        // and compacted before retention so an overstated /N that stops early
        // cannot undercut `max_objstm_cache_bytes`.
        let header = &decoded[..first.min(decoded.len())];
        let mut header_lexer = Lexer::new(header, 0, &self.limits);
        // A malformed pair (or a /N larger than the pairs present, a common
        // writer off-by-one) ends the header; the members before it stay usable.
        let mut entries = Vec::with_capacity(n.min(header.len()));
        for _ in 0..n {
            let pair = (header_lexer.next_token(), header_lexer.next_token());
            let (Ok(obj_num_tok), Ok(offset_tok)) = pair else {
                break;
            };
            let num = obj_num_tok
                .as_i64()
                .ok()
                .and_then(|n| u32::try_from(n).ok());
            let offset = offset_tok
                .as_i64()
                .ok()
                .and_then(|o| usize::try_from(o).ok());
            let (Some(obj_num), Some(offset)) = (num, offset) else {
                break;
            };
            entries.push((obj_num, offset));
        }
        entries.shrink_to_fit();
        let mut entry_index = HashMap::with_capacity(entries.len());
        for (idx, &(obj_num, _)) in entries.iter().enumerate() {
            entry_index.entry(obj_num).or_insert(idx);
        }
        if entries.len() < n {
            tracing::warn!(
                "object stream {stream_obj_num}: header lists {} of /N {n} members",
                entries.len()
            );
        }

        (
            Ok(DecodedObjStm {
                data: Arc::<[u8]>::from(decoded),
                first,
                entries,
                entry_index,
            }),
            charged,
        )
    }

    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Return the active parse limits (M3 security fix).
    pub fn limits(&self) -> &ParseLimits {
        &self.limits
    }

    /// Force-build (once) and return the full-file repair-scan table, or `None`
    /// if the scan found nothing or exceeded its recovery budget. Shares the
    /// `OnceCell` the lazy per-object repair uses, so the scan runs at most
    /// once per `PdfFile`.
    pub fn force_repair_scan(&self) -> Option<&XrefTable> {
        self.repair_table
            .get_or_init(|| self.build_repair_table())
            .as_ready()
    }

    /// Every object id known to this file: the live xref unioned with the
    /// repair-scan table (built on demand). Deduped and sorted by `(num, gen)`.
    pub fn all_object_ids(&self) -> Vec<ObjectId> {
        let mut ids: Vec<ObjectId> = self.xref.object_ids().collect();
        if let Some(table) = self.force_repair_scan() {
            ids.extend(table.object_ids());
        }
        ids.sort_by_key(|id| (id.0, id.1));
        ids.dedup();
        ids
    }

    /// All objects whose dict `/Type` equals `ty`, in `(num, gen)` order.
    /// Skips stream bodies and bounds cumulative lexing work so damaged files
    /// with unsized streams or unclosed tokens cannot turn whole-file page
    /// recovery into O(n²) work. Bounded by `limits.max_objects`.
    ///
    /// Callers that need to distinguish budget exhaustion from an empty scan
    /// should use [`Self::find_objects_matching_dict`].
    pub fn find_objects_by_type(&self, ty: &str) -> Vec<ObjectId> {
        self.find_objects_matching_dict(self.limits.max_objects as usize, |d| {
            d.get_name("Type").map(|t| t == ty).unwrap_or(false)
        })
        .unwrap_or_default()
    }

    /// All non-stream dictionary objects matching `predicate`, in `(num, gen)`
    /// order, up to `max_results`. Skips stream bodies on direct objects,
    /// decrypts uncached direct dictionaries before running `predicate`, and
    /// propagates `Error::StreamSizeLimit` if cumulative scan or decode work
    /// exceeds the recovery budget instead of returning a truncated list.
    pub fn find_objects_matching_dict(
        &self,
        max_results: usize,
        predicate: impl FnMut(&PdfDict) -> bool,
    ) -> Result<Vec<ObjectId>> {
        self.find_objects_matching_dict_inner(max_results, DictScanMode::Repair, predicate)
    }

    /// Like [`Self::find_objects_matching_dict`], but matches [`Self::resolve`]
    /// semantics on explicit live `null` objects and dangling live references
    /// (treating them as non-matches rather than substituting a repaired
    /// dictionary that `resolve()` will not return). Used by catalog page
    /// fallback scans whose results are passed directly to `PdfPage::from_object`.
    pub fn find_resolved_objects_matching_dict(
        &self,
        max_results: usize,
        predicate: impl FnMut(&PdfDict) -> bool,
    ) -> Result<Vec<ObjectId>> {
        self.find_objects_matching_dict_inner(max_results, DictScanMode::Resolved, predicate)
    }

    /// Scan non-stream dictionaries in the live xref, including compressed
    /// objects. Do not follow aliases or use repair candidates. Uses the same
    /// cumulative work limits as [`Self::find_objects_matching_dict`].
    pub fn find_live_objects_matching_dict(
        &self,
        max_results: usize,
        predicate: impl FnMut(&PdfDict) -> bool,
    ) -> Result<Vec<ObjectId>> {
        self.find_objects_matching_dict_inner(max_results, DictScanMode::Live, predicate)
    }

    fn find_objects_matching_dict_inner(
        &self,
        max_results: usize,
        mode: DictScanMode,
        mut predicate: impl FnMut(&PdfDict) -> bool,
    ) -> Result<Vec<ObjectId>> {
        let mut out = Vec::new();
        let cap = max_results.min(self.limits.max_objects as usize);
        if cap == 0 {
            return Ok(out);
        }
        let mut ids: Vec<ObjectId> = self.xref.object_ids().collect();
        if mode != DictScanMode::Live {
            if let Some(table) = self.repair_table_checked()? {
                ids.extend(table.object_ids());
            }
        }
        ids.sort_by_key(|id| (id.0, id.1));
        ids.dedup();

        let mut state = DictScanState::new(self.data.len(), &self.limits, mode);
        for id in ids {
            if out.len() >= cap {
                break;
            }
            if let ScanDictLookup::Dict(dict) =
                self.resolve_dict_for_scan_depth(id, 0, &mut state)?
            {
                if predicate(&dict) {
                    out.push(id);
                }
            }
        }
        Ok(out)
    }

    /// Best-effort non-stream dictionary lookup for whole-document scans
    /// (`find_objects_by_type`, `scan_page_like`). Direct `InUse` entries,
    /// indirect-reference hops, and compressed `/ObjStm` decodes/member lexes
    /// are all charged against `state`; `Err` signals budget exhaustion.
    fn resolve_dict_for_scan_depth(
        &self,
        id: ObjectId,
        depth: u32,
        state: &mut DictScanState,
    ) -> Result<ScanDictLookup> {
        const MAX_REF_CHAIN: u32 = 32;
        if depth > MAX_REF_CHAIN {
            return Ok(ScanDictLookup::MissingOrNull);
        }
        let mut cached_null = false;
        // Cached results can come from repair or indirect references. For a
        // live scan require the dictionary itself at its listed location.
        if state.mode == DictScanMode::Live {
            if depth != 0 {
                return Ok(ScanDictLookup::NonDict);
            }
        } else if let Some(cached) = self.object_cache.borrow().get(&id) {
            match cached.as_ref() {
                PdfObject::Dict(d) => return Ok(ScanDictLookup::Dict(d.clone())),
                PdfObject::Null if state.mode == DictScanMode::Repair => cached_null = true,
                _ => return Ok(ScanDictLookup::NonDict),
            }
        }

        let mut tried_offset: Option<u64> = None;
        let mut tried_compressed: Option<(u32, u32)> = None;
        let primary = if cached_null {
            // Preserve repair lookup for cached Null objects (e.g. a page-tree
            // walk that cached Null on a broken xref entry before falling back
            // to whole-document page scan), while keeping superseded deletions
            // suppressed.
            if self.xref.is_superseded(id) {
                return Ok(ScanDictLookup::NonDict);
            }
            match self.xref.get(id) {
                Some(XrefEntry::InUse { offset, .. }) => tried_offset = Some(*offset),
                Some(XrefEntry::Compressed {
                    stream_obj,
                    index_in_stream,
                }) => tried_compressed = Some((*stream_obj, *index_in_stream)),
                _ => {}
            }
            ScanDictLookup::MissingOrNull
        } else {
            match self.xref.get(id) {
                Some(XrefEntry::InUse { offset, .. }) => {
                    tried_offset = Some(*offset);
                    let has_distinct_repair = state.mode != DictScanMode::Live
                        && self
                            .repair_table
                            .get()
                            .and_then(RepairTableState::as_ready)
                            .and_then(|t| t.get(id))
                            .is_some_and(|entry| match entry {
                                XrefEntry::InUse { offset: rep, .. } => *rep != *offset,
                                XrefEntry::Compressed { .. } => true,
                                XrefEntry::Free { .. } => false,
                            });
                    self.parse_direct_dict_for_scan(id, *offset, depth, has_distinct_repair, state)?
                }
                Some(XrefEntry::Compressed {
                    stream_obj,
                    index_in_stream,
                }) => {
                    tried_compressed = Some((*stream_obj, *index_in_stream));
                    self.extract_compressed_dict_for_scan(
                        *stream_obj,
                        *index_in_stream,
                        id,
                        depth,
                        state,
                    )?
                }
                None if self.xref.is_superseded(id) => return Ok(ScanDictLookup::NonDict),
                Some(XrefEntry::Free { .. }) | None => ScanDictLookup::MissingOrNull,
            }
        };
        if state.mode == DictScanMode::Live || !matches!(primary, ScanDictLookup::MissingOrNull) {
            return Ok(primary);
        }

        // Fall back to the memoized repair table only when the live xref entry
        // was absent, free, null (in repair mode), or unparseable
        // (skipping duplicate offset).
        let Some(table) = self.repair_table_checked()? else {
            return Ok(ScanDictLookup::MissingOrNull);
        };
        match table.get(id) {
            Some(XrefEntry::InUse { offset, .. }) if Some(*offset) != tried_offset => {
                self.parse_direct_dict_for_scan(id, *offset, depth, false, state)
            }
            Some(XrefEntry::Compressed {
                stream_obj,
                index_in_stream,
            }) if Some((*stream_obj, *index_in_stream)) != tried_compressed => self
                .extract_compressed_dict_for_scan(*stream_obj, *index_in_stream, id, depth, state),
            _ => Ok(ScanDictLookup::MissingOrNull),
        }
    }

    fn parse_direct_dict_for_scan(
        &self,
        id: ObjectId,
        offset: u64,
        depth: u32,
        validate_stream_on_distinct_repair: bool,
        state: &mut DictScanState,
    ) -> Result<ScanDictLookup> {
        let Ok(file_offset) = usize::try_from(offset) else {
            return Ok(ScanDictLookup::MissingOrNull);
        };
        let resolve_length = |len_id| {
            self.indirect_length_budgeted(
                len_id,
                &self.xref,
                &state.budget,
                &state.budget_err,
                &state.length_cache,
            )
        };
        let parser = ObjectParser::new_shared(&self.data, &self.limits)
            .with_length_resolver(&resolve_length)
            .with_endstream_index(&self.endstream_index);
        let remaining_raw = state.budget.borrow().remaining_raw();
        let (res, consumed) = parser.parse_indirect_header_bounded(file_offset, remaining_raw);
        state.budget.borrow_mut().charge_raw(consumed as u64)?;
        let Ok(parsed) = res else {
            return Ok(ScanDictLookup::MissingOrNull);
        };
        if parsed.id != id {
            return Ok(ScanDictLookup::MissingOrNull);
        }
        if let Some(kw_pos) = parsed.stream_kw_pos {
            // Only validate the primary stream boundary when repair has a
            // distinct candidate for `id`: ordinary unsized-stream files still
            // skip all stream bodies in O(1), while an unterminated live stream
            // shadowed by an appended page falls back to repair just as
            // `resolve(id)` does.
            if validate_stream_on_distinct_repair {
                if let PdfObject::Dict(dict) = parsed.obj {
                    let remaining_raw = state.budget.borrow().remaining_raw();
                    let (stream_res, charged) =
                        parser.read_stream_bounded(dict, kw_pos, remaining_raw);
                    state.take_budget_err()?;
                    state.budget.borrow_mut().charge_raw(charged as u64)?;
                    if stream_res.is_err() {
                        return Ok(ScanDictLookup::MissingOrNull);
                    }
                }
            }
            return Ok(ScanDictLookup::NonDict);
        }
        let mut obj = parsed.obj;
        match obj {
            PdfObject::Dict(_) => {
                if let Some(dec) = &self.decryptor {
                    dec.decrypt_object(&mut obj, id);
                }
                let PdfObject::Dict(d) = obj else {
                    unreachable!("decrypt_object preserves Dict variant");
                };
                Ok(ScanDictLookup::Dict(d))
            }
            PdfObject::Ref(next) => {
                match self.resolve_dict_for_scan_depth(next, depth + 1, state)? {
                    ScanDictLookup::MissingOrNull if state.mode != DictScanMode::Repair => {
                        Ok(ScanDictLookup::NonDict)
                    }
                    other => Ok(other),
                }
            }
            PdfObject::Null => Ok(if state.mode == DictScanMode::Repair {
                ScanDictLookup::MissingOrNull
            } else {
                ScanDictLookup::NonDict
            }),
            _ => Ok(ScanDictLookup::NonDict),
        }
    }

    fn extract_compressed_dict_for_scan(
        &self,
        stream_obj_num: u32,
        index_in_stream: u32,
        id: ObjectId,
        depth: u32,
        state: &mut DictScanState,
    ) -> Result<ScanDictLookup> {
        let Some(objstm) = self.get_or_decode_objstm_budgeted(stream_obj_num, state)? else {
            return Ok(ScanDictLookup::MissingOrNull);
        };
        let listed = index_in_stream as usize;
        let Some(idx) = (match objstm.entries.get(listed) {
            Some(&(num, _)) if num == id.0 => Some(listed),
            _ if state.mode == DictScanMode::Live => None,
            _ => objstm
                .entry_index
                .get(&id.0)
                .copied()
                .or((listed < objstm.entries.len()).then_some(listed)),
        }) else {
            return Ok(ScanDictLookup::MissingOrNull);
        };

        let (_, obj_offset) = objstm.entries[idx];
        let Some(data_start) = objstm.first.checked_add(obj_offset) else {
            return Ok(ScanDictLookup::MissingOrNull);
        };
        let data_end = if idx + 1 < objstm.entries.len() {
            let Some(end) = objstm.first.checked_add(objstm.entries[idx + 1].1) else {
                return Ok(ScanDictLookup::MissingOrNull);
            };
            end
        } else {
            objstm.data.len()
        }
        .min(objstm.data.len());
        if data_start > data_end {
            return Ok(ScanDictLookup::MissingOrNull);
        }

        // Charge per-container member lexing so overlapping member offsets
        // inside a single ObjStm cannot re-lex a large token quadratically.
        let lex_entry = state.objstm_lex.entry(stream_obj_num).or_insert_with(|| {
            let limit = (objstm.data.len() as u64).saturating_mul(4).max(64 * 1024);
            (0, limit)
        });
        let rem = usize::try_from(lex_entry.1.saturating_sub(lex_entry.0)).unwrap_or(usize::MAX);
        let obj_data = &objstm.data[data_start..data_end];
        let bounded_end = rem.saturating_add(1).min(obj_data.len());
        let mut lexer = Lexer::new(&obj_data[..bounded_end], 0, &self.limits);
        let tok_res = lexer.next_token();
        lex_entry.0 = lex_entry.0.saturating_add(lexer.furthest_pos() as u64);
        if lex_entry.0 > lex_entry.1 {
            return Err(zpdf_core::Error::StreamSizeLimit(lex_entry.1));
        }

        match tok_res {
            Ok(PdfObject::Dict(d)) => Ok(ScanDictLookup::Dict(d)),
            Ok(PdfObject::Ref(next)) => {
                match self.resolve_dict_for_scan_depth(next, depth + 1, state)? {
                    ScanDictLookup::MissingOrNull if state.mode != DictScanMode::Repair => {
                        Ok(ScanDictLookup::NonDict)
                    }
                    other => Ok(other),
                }
            }
            Ok(PdfObject::Null) => Ok(if state.mode == DictScanMode::Repair {
                ScanDictLookup::MissingOrNull
            } else {
                ScanDictLookup::NonDict
            }),
            Err(_) => Ok(ScanDictLookup::MissingOrNull),
            Ok(_) => Ok(ScanDictLookup::NonDict),
        }
    }

    /// Decode (or fetch from cache) `stream_obj_num` under `state.budget`,
    /// charging each distinct container's raw read and decoded size to the
    /// scan budget. Budget exhaustion propagates as `Error::StreamSizeLimit`
    /// without poisoning `objstm_failed`; malformed containers return `Ok(None)`.
    fn get_or_decode_objstm_budgeted(
        &self,
        stream_obj_num: u32,
        state: &mut DictScanState,
    ) -> Result<Option<Arc<DecodedObjStm>>> {
        if let Some(hit) = state.scan_objstms.get(&stream_obj_num) {
            return Ok(hit.clone());
        }
        if state.mode == DictScanMode::Live {
            // A shared cache entry may have come from a repaired container.
            // Memoize even failed lookups locally, once per live container.
            let decoded = match self.xref.get(ObjectId(stream_obj_num, 0)) {
                Some(XrefEntry::InUse { offset, .. }) => self
                    .decode_objstm_at_budgeted(stream_obj_num, *offset, state)?
                    .map(Arc::new),
                _ => None,
            };
            state.scan_objstms.insert(stream_obj_num, decoded.clone());
            return Ok(decoded);
        }
        if let Some(hit) = self.objstm_cache.borrow().get(&stream_obj_num).cloned() {
            if state.charged_objstms.insert(stream_obj_num) {
                state
                    .budget
                    .borrow_mut()
                    .charge_decoded(hit.data.len() as u64)?;
            }
            state
                .scan_objstms
                .insert(stream_obj_num, Some(Arc::clone(&hit)));
            return Ok(Some(hit));
        }
        if let Some(failure) = self.objstm_failed.borrow().get(&stream_obj_num).copied() {
            return match failure {
                ObjStmFailure::SizeLimit(limit) => Err(zpdf_core::Error::StreamSizeLimit(limit)),
                ObjStmFailure::Decode => Ok(None),
            };
        }

        let stream_id = ObjectId(stream_obj_num, 0);
        let primary_offset = match self.xref.get(stream_id) {
            Some(XrefEntry::InUse { offset, .. }) => Some(*offset),
            _ => None,
        };
        let repaired_offset = self
            .repair_table
            .get()
            .and_then(RepairTableState::as_ready)
            .and_then(|table| match table.get(stream_id) {
                Some(XrefEntry::InUse { offset, .. }) if Some(*offset) != primary_offset => {
                    Some(*offset)
                }
                _ => None,
            });
        let primary_res = match primary_offset {
            Some(off) => self.decode_objstm_at_budgeted(stream_obj_num, off, state),
            None => Ok(None),
        };
        let decoded = match primary_res {
            Ok(Some(decoded)) => Some(decoded),
            Ok(None) => match repaired_offset {
                Some(repaired) => {
                    self.decode_objstm_at_budgeted(stream_obj_num, repaired, state)?
                }
                None => None,
            },
            // If the live xref points at an older oversized container while
            // repair already knows a distinct revision (and the scan still has
            // remaining budget), let the replacement try before surfacing the
            // size error.
            Err(primary_err @ zpdf_core::Error::StreamSizeLimit(_)) => {
                let can_retry = repaired_offset.is_some()
                    && state.budget_err.get().is_none()
                    && state.budget.borrow().remaining_raw() > 0
                    && state.budget.borrow().remaining_decoded() > 0;
                if can_retry {
                    match self.decode_objstm_at_budgeted(
                        stream_obj_num,
                        repaired_offset.unwrap(),
                        state,
                    )? {
                        Some(decoded) => Some(decoded),
                        None => return Err(primary_err),
                    }
                } else {
                    return Err(primary_err);
                }
            }
            Err(e) => return Err(e),
        };
        let Some(decoded) = decoded else {
            self.objstm_failed
                .borrow_mut()
                .insert(stream_obj_num, ObjStmFailure::Decode);
            return Ok(None);
        };

        state.charged_objstms.insert(stream_obj_num);
        let decoded_arc = Arc::new(decoded);
        state
            .scan_objstms
            .insert(stream_obj_num, Some(Arc::clone(&decoded_arc)));
        let cost = estimate_objstm_bytes(&decoded_arc);
        let used = self.objstm_cache_bytes.get();
        if cost <= self.limits.max_objstm_cache_bytes.saturating_sub(used) {
            self.objstm_cache
                .borrow_mut()
                .insert(stream_obj_num, Arc::clone(&decoded_arc));
            self.objstm_cache_bytes.set(used.saturating_add(cost));
        }
        Ok(Some(decoded_arc))
    }

    fn decode_objstm_at_budgeted(
        &self,
        stream_obj_num: u32,
        offset: u64,
        state: &DictScanState,
    ) -> Result<Option<DecodedObjStm>> {
        let Ok(file_offset) = usize::try_from(offset) else {
            return Ok(None);
        };
        let resolve_length = |len_id| {
            self.indirect_length_budgeted(
                len_id,
                &self.xref,
                &state.budget,
                &state.budget_err,
                &state.length_cache,
            )
        };
        let parser = ObjectParser::new_shared(&self.data, &self.limits)
            .with_length_resolver(&resolve_length)
            .with_endstream_index(&self.endstream_index);

        let remaining_raw = state.budget.borrow().remaining_raw();
        let (parsed_res, consumed) =
            parser.parse_indirect_header_bounded(file_offset, remaining_raw);
        state.budget.borrow_mut().charge_raw(consumed as u64)?;
        let Ok(parsed) = parsed_res else {
            return Ok(None);
        };
        let (PdfObject::Dict(dict), Some(kw_pos)) = (parsed.obj, parsed.stream_kw_pos) else {
            return Ok(None);
        };
        if state.mode == DictScanMode::Live
            && (parsed.id != ObjectId(stream_obj_num, 0)
                || dict.get_name("Type").ok() != Some("ObjStm"))
        {
            return Ok(None);
        }
        let remaining_raw = state.budget.borrow().remaining_raw();
        let (stream_res, charged) = parser.read_stream_bounded(dict, kw_pos, remaining_raw);
        state.take_budget_err()?;
        state.budget.borrow_mut().charge_raw(charged as u64)?;
        let Ok(stream) = stream_res else {
            return Ok(None);
        };

        let remaining_decoded = state.budget.borrow().remaining_decoded();
        let decoded_limit = state.budget.borrow().decoded_limit();
        let (decoded_res, decode_charged) =
            self.decode_objstm_stream_with_limit(stream_obj_num, &stream, remaining_decoded);
        match decoded_res {
            Ok(decoded) => {
                state.budget.borrow_mut().charge_decoded(decode_charged)?;
                Ok(Some(decoded))
            }
            Err(zpdf_core::Error::StreamSizeLimit(_)) => {
                state.budget.borrow_mut().charge_decoded(decode_charged)?;
                Err(zpdf_core::Error::StreamSizeLimit(decoded_limit))
            }
            Err(_) => {
                state.budget.borrow_mut().charge_decoded(decode_charged)?;
                Ok(None)
            }
        }
    }
}

/// Conservative heap-size estimate for one cached object and its hash-table
/// entry. It intentionally counts inline child enum storage as well as nested
/// payloads; overestimating only reduces cache hit rate, while underestimating
/// would defeat the retention limit.
fn estimate_cached_object_bytes(obj: &PdfObject) -> u64 {
    const ENTRY_OVERHEAD: u64 = 64;

    fn dict_bytes(dict: &PdfDict) -> u64 {
        dict.0.iter().fold(0u64, |sum, (key, value)| {
            sum.saturating_add(key.0.len() as u64)
                .saturating_add(48) // conservative BTree node/link overhead
                .saturating_add(object_bytes(value))
        })
    }

    fn object_bytes(obj: &PdfObject) -> u64 {
        let base = std::mem::size_of::<PdfObject>() as u64;
        let payload = match obj {
            PdfObject::String(s) => s.0.len() as u64,
            PdfObject::Name(n) => n.0.len() as u64,
            PdfObject::Array(items) => items.iter().fold(
                (items.len() * std::mem::size_of::<PdfObject>()) as u64,
                |sum, item| sum.saturating_add(object_bytes(item)),
            ),
            PdfObject::Dict(dict) => dict_bytes(dict),
            PdfObject::Stream(stream) => stream
                .data
                .cache_bytes()
                .saturating_add(dict_bytes(&stream.dict)),
            PdfObject::Null
            | PdfObject::Bool(_)
            | PdfObject::Integer(_)
            | PdfObject::Real(_)
            | PdfObject::Ref(_) => 0,
        };
        base.saturating_add(payload)
    }

    ENTRY_OVERHEAD.saturating_add(object_bytes(obj))
}

// The old cold shared path retained a deep clone, which compacted Vec buffers.
// Moving parsed objects directly must not retain their geometric-growth slack
// or undercut the existing length-based cache charges. Parser depth limits
// already bound this tree, just as they bound the cache estimator.
fn compact_shared_object(obj: &mut PdfObject) {
    match obj {
        PdfObject::String(s) => s.0.shrink_to_fit(),
        PdfObject::Name(n) => n.0.shrink_to_fit(),
        PdfObject::Array(items) => {
            items.shrink_to_fit();
            for item in items {
                compact_shared_object(item);
            }
        }
        PdfObject::Dict(dict) => {
            for value in dict.0.values_mut() {
                compact_shared_object(value);
            }
        }
        PdfObject::Stream(stream) => {
            for value in stream.dict.0.values_mut() {
                compact_shared_object(value);
            }
        }
        _ => {}
    }
}

fn estimate_objstm_bytes(stream: &DecodedObjStm) -> u64 {
    const ENTRY_OVERHEAD: u64 = 64;
    const INDEX_SLOT_BYTES: usize = std::mem::size_of::<(u32, usize)>() + 16;
    ENTRY_OVERHEAD
        .saturating_add(std::mem::size_of::<DecodedObjStm>() as u64)
        .saturating_add(stream.data.len() as u64)
        .saturating_add((stream.entries.capacity() * std::mem::size_of::<(u32, usize)>()) as u64)
        .saturating_add((stream.entry_index.capacity() * INDEX_SLOT_BYTES) as u64)
}

/// Add `(member, container, index)` object-stream entries to `table`. Direct
/// objects the scan found keep precedence.
fn insert_compressed_members(table: &mut XrefTable, members: Vec<(ObjectId, u32, u32)>) {
    let mut added = 0usize;
    for (id, stream_obj, index_in_stream) in members {
        if !matches!(
            table.get(id),
            Some(XrefEntry::InUse { .. } | XrefEntry::Free { .. })
        ) {
            table.insert_overwrite(
                id,
                XrefEntry::Compressed {
                    stream_obj,
                    index_in_stream,
                },
            );
            added += 1;
        }
    }
    if added > 0 {
        tracing::debug!("recovery: indexed {added} members of encrypted object streams");
    }
}

/// Best-effort check that the trailer's /Root points at a usable Catalog. Runs
/// once at open time (before `PdfFile` exists), so it is a free function that
/// parses the Root directly rather than going through `PdfFile::resolve`.
///
/// Lenient by design: a Root that is present but compressed/free is trusted
/// (the normal pipeline handles it); only a direct InUse Root is strictly
/// checked for `/Type /Catalog`. A missing Root triggers recovery.
fn root_resolves(
    data: &Arc<[u8]>,
    xref: &XrefTable,
    trailer: &zpdf_core::PdfDict,
    limits: &ParseLimits,
) -> bool {
    let Ok(root_ref) = trailer.get_ref("Root") else {
        return false;
    };
    match xref.get(root_ref) {
        Some(XrefEntry::InUse { offset, .. }) => {
            let parser = ObjectParser::new_shared(data, limits);
            let Some(file_offset) = usize::try_from(*offset).ok() else {
                return false;
            };
            // Compare while the parsed object is alive; copying the name only
            // to discard it adds an allocation to every document open. Parse
            // only the header/value so an unsized stream at /Root never triggers
            // a full-file `endstream` scan.
            parser
                .parse_indirect_header(file_offset)
                .is_ok_and(|parsed| {
                    parsed.stream_kw_pos.is_none()
                        && parsed
                            .obj
                            .as_dict()
                            .is_ok_and(|dict| matches!(dict.get_name("Type"), Ok("Catalog")))
                })
        }
        Some(_) => true, // compressed/free-but-present: trust the normal pipeline
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Validates the object-stream header parse + body-slicing arithmetic that
    /// `get_or_decode_objstm`/`extract_from_object_stream` rely on, without
    /// needing a full xref-stream fixture.
    #[test]
    fn objstm_header_and_slicing_math() {
        let limits = ParseLimits::default();
        let o10 = b"<< /Type /Catalog /Pages 2 0 R >>";
        let o11 = b"42";
        let header = format!("10 0 11 {} ", o10.len() + 1);
        let first = header.len();
        let mut decoded = header.into_bytes();
        decoded.extend_from_slice(o10);
        decoded.push(b' ');
        decoded.extend_from_slice(o11);

        // Mirror the header parse.
        let mut hx = Lexer::new(&decoded[..first], 0, &limits);
        let mut entries = Vec::new();
        for _ in 0..2 {
            let num = hx.next_token().unwrap().as_i64().unwrap() as u32;
            let off = hx.next_token().unwrap().as_i64().unwrap() as usize;
            entries.push((num, off));
        }
        assert_eq!(entries, vec![(10, 0), (11, o10.len() + 1)]);

        // Slice + lex object index 0 (obj 10).
        let (start0, end0) = (first + entries[0].1, first + entries[1].1);
        let obj = Lexer::new(&decoded[start0..end0], 0, &limits)
            .next_token()
            .unwrap();
        assert!(obj.as_dict().is_ok(), "obj 10 should lex as a dict");

        // Slice + lex object index 1 (obj 11) — runs to end of decoded.
        let start1 = first + entries[1].1;
        let n = Lexer::new(&decoded[start1..], 0, &limits)
            .next_token()
            .unwrap();
        assert_eq!(n.as_i64().unwrap(), 42);
    }

    /// Assemble a minimal PDF: the given `(num, body)` objects at gen 0, a
    /// traditional xref covering each (one single-entry subsection apiece),
    /// and a trailer pointing /Root at `root`.
    fn build_pdf(objects: &[(u32, &str)], root: u32) -> Vec<u8> {
        let mut d = Vec::from(&b"%PDF-1.4\n"[..]);
        let mut offsets = Vec::new();
        for (num, body) in objects {
            offsets.push((*num, d.len()));
            d.extend_from_slice(format!("{num} 0 obj\n{body}\nendobj\n").as_bytes());
        }
        let xref_off = d.len();
        d.extend_from_slice(b"xref\n0 1\n0000000000 65535 f \n");
        for (num, off) in &offsets {
            d.extend_from_slice(format!("{num} 1\n{off:010} 00000 n \n").as_bytes());
        }
        let size = objects.iter().map(|(n, _)| n + 1).max().unwrap_or(1);
        d.extend_from_slice(
            format!("trailer\n<< /Size {size} /Root {root} 0 R >>\nstartxref\n{xref_off}\n%%EOF\n")
                .as_bytes(),
        );
        d
    }

    #[test]
    fn an_object_freed_by_an_incremental_update_resolves_to_null() {
        // The original section has `5 0 n`; the update frees it as `5 1 f`.
        let mut d = b"%PDF-1.4\n".to_vec();
        let o1 = d.len();
        d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog >>\nendobj\n");
        let o5 = d.len();
        d.extend_from_slice(b"5 0 obj\n<< /Deleted true >>\nendobj\n");
        let x1 = d.len();
        d.extend_from_slice(
            format!(
                "xref\n0 2\n0000000000 65535 f \n{o1:010} 00000 n \n5 1\n{o5:010} 00000 n \n\
                 trailer\n<< /Size 6 /Root 1 0 R >>\n"
            )
            .as_bytes(),
        );
        let x2 = d.len();
        d.extend_from_slice(
            format!(
                "xref\n0 1\n0000000005 65535 f \n5 1\n0000000000 00001 f \n\
                 trailer\n<< /Size 6 /Root 1 0 R /Prev {x1} >>\nstartxref\n{x2}\n%%EOF\n"
            )
            .as_bytes(),
        );
        let file = PdfFile::parse(d).unwrap();
        assert_eq!(file.resolve(ObjectId(5, 0)).unwrap(), PdfObject::Null);
        assert_eq!(
            file.resolve(ObjectId(1, 0))
                .unwrap()
                .as_dict()
                .unwrap()
                .get_name("Type")
                .unwrap(),
            "Catalog"
        );
    }

    #[test]
    fn object_stream_members_survive_an_overstated_n() {
        // /N 3 but two header pairs; members 6 and 7 at indices 0 and 1.
        let dec = b"6 0 7 3 42 43";
        let mut d = b"%PDF-1.5\n".to_vec();
        let o1 = d.len();
        d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog >>\nendobj\n");
        let o5 = d.len();
        d.extend_from_slice(
            format!(
                "5 0 obj\n<< /Type /ObjStm /N 3 /First 8 /Length {} >>\nstream\n",
                dec.len()
            )
            .as_bytes(),
        );
        d.extend_from_slice(dec);
        d.extend_from_slice(b"\nendstream\nendobj\n");
        let mut xref = Vec::new();
        for (kind, field2, field3) in [
            (1u8, o1 as u32, 0u8),
            (1, o5 as u32, 0),
            (2, 5, 0),
            (2, 5, 1),
        ] {
            xref.push(kind);
            xref.extend_from_slice(&field2.to_be_bytes());
            xref.push(field3);
        }
        let xo = d.len();
        d.extend_from_slice(
            format!(
                "9 0 obj\n<< /Type /XRef /Size 10 /W [1 4 1] /Index [1 1 5 3] /Root 1 0 R \
                 /Length {} >>\nstream\n",
                xref.len()
            )
            .as_bytes(),
        );
        d.extend_from_slice(&xref);
        d.extend_from_slice(format!("\nendstream\nendobj\nstartxref\n{xo}\n%%EOF\n").as_bytes());
        let file = PdfFile::parse(d).unwrap();
        assert_eq!(
            file.resolve(ObjectId(6, 0)).unwrap(),
            PdfObject::Integer(42)
        );
        assert_eq!(
            file.resolve(ObjectId(7, 0)).unwrap(),
            PdfObject::Integer(43)
        );
    }

    #[test]
    fn resolve_shared_hands_out_the_cached_object() {
        let pdf = build_pdf(&[(1, "<< /Type /Catalog /Kids [1 0 R 1 0 R] >>")], 1);
        let file = PdfFile::parse(pdf).unwrap();
        let a = file.resolve_shared(ObjectId(1, 0)).unwrap();
        let b = file.resolve_shared(ObjectId(1, 0)).unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(*a, file.resolve(ObjectId(1, 0)).unwrap());
    }

    #[test]
    fn shared_resolution_preserves_owned_isolation_and_alias_limits() {
        let pdf = build_pdf(
            &[
                (1, "<< /Type /Catalog >>"),
                (2, "3 0 R"),
                (3, "<< /Items [(original!) 42] /Bad#FF /Bad#FF >>"),
                (4, "5 0 R"),
                (5, "4 0 R"),
            ],
            1,
        );
        for max_object_cache_bytes in [0, 1 << 20] {
            let limits = ParseLimits {
                max_object_cache_bytes,
                ..Default::default()
            };
            let file = PdfFile::parse_with_limits(pdf.clone(), limits).unwrap();
            let shared = file.resolve_shared(ObjectId(2, 0)).unwrap();
            let items = shared
                .as_dict()
                .unwrap()
                .get("Items")
                .unwrap()
                .as_array()
                .unwrap();
            assert_eq!(items.len(), 2);
            match shared.as_dict().unwrap().get("Items").unwrap() {
                PdfObject::Array(values) if max_object_cache_bytes > 0 => {
                    assert_eq!(values.capacity(), values.len());
                    if let PdfObject::String(value) = &values[0] {
                        assert_eq!(value.0.capacity(), value.0.len());
                    }
                }
                _ => {}
            }
            for name in shared.as_dict().unwrap().0.keys() {
                assert_eq!(name.0.capacity(), name.0.len());
            }
            let mut owned = file.resolve(ObjectId(2, 0)).unwrap();
            if let PdfObject::Dict(dict) = &mut owned {
                dict.insert(PdfName::new("Items"), PdfObject::Null);
            }
            assert!(matches!(
                shared.as_dict().unwrap().get("Items"),
                Some(PdfObject::Array(_))
            ));
            assert_eq!(
                *file.resolve_shared(ObjectId(4, 0)).unwrap(),
                PdfObject::Null
            );
            assert!(file.object_cache_bytes.get() <= max_object_cache_bytes);
            assert_eq!(*shared, file.resolve(ObjectId(3, 0)).unwrap());
        }
    }

    #[test]
    fn shared_decode_lifetime_limits_and_owned_output() {
        let payload = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdef";
        let stream = format!(
            "<< /Length {} >>\nstream\n{}\nendstream",
            payload.len(),
            payload
        );
        let bytes: Arc<[u8]> = build_pdf(
            &[
                (1, "<< /Type /Catalog >>"),
                (2, &stream),
                (
                    3,
                    "<< /Length 7 /Filter /ASCIIHexDecode >>\nstream\n414243>\nendstream",
                ),
            ],
            1,
        )
        .into();
        let weak = Arc::downgrade(&bytes);
        let file = PdfFile::parse(bytes).unwrap();
        let view = file.resolve_stream_data_shared(ObjectId(2, 0)).unwrap();
        assert!(matches!(&view, DecodedStreamData::Shared(_)));
        assert_eq!(&*view, payload.as_bytes());
        let original = file.resolve_shared(ObjectId(2, 0)).unwrap();
        assert_eq!(view.as_ptr(), original.as_stream().unwrap().data.as_ptr());
        assert!(file
            .resolve_stream_data_shared_with_limit(ObjectId(2, 0), 1)
            .is_err());
        let decoded = file.resolve_stream_data_shared(ObjectId(3, 0)).unwrap();
        assert!(matches!(&decoded, DecodedStreamData::Owned(_)));
        let ptr = decoded.as_ptr();
        let moved = decoded.into_vec();
        assert_eq!(ptr, moved.as_ptr());
        assert_eq!(moved, b"ABC");
        drop(original);
        drop(file);
        assert!(weak.upgrade().is_some());
        assert_eq!(view.into_vec(), payload.as_bytes());
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn resolve_unfollowed_preserves_alias_edges_after_normal_resolution() {
        let pdf = build_pdf(
            &[
                (1, "<< /Type /Catalog >>"),
                (2, "3 0 R"),
                (3, "<< /Marker (resolved target) >>"),
            ],
            1,
        );
        let file = PdfFile::parse(pdf).unwrap();
        let target = file.resolve(ObjectId(2, 0)).unwrap();
        assert!(matches!(target, PdfObject::Dict(_)));
        assert_eq!(
            file.resolve_unfollowed(ObjectId(2, 0)).unwrap(),
            PdfObject::Ref(ObjectId(3, 0))
        );
        assert_eq!(file.resolve(ObjectId(2, 0)).unwrap(), target);
        assert_eq!(file.resolve_unfollowed(ObjectId(3, 0)).unwrap(), target);
    }

    #[test]
    fn indirect_stream_length_is_resolved() {
        let pdf = build_pdf(
            &[
                (1, "<< /Type /Catalog >>"),
                (2, "<< /Length 3 0 R >>\nstream\nABC\r\nendstream"),
                (3, "4"),
            ],
            1,
        );
        let file = PdfFile::parse(pdf).unwrap();
        let obj = file.resolve(ObjectId(2, 0)).unwrap();
        assert_eq!(&*obj.as_stream().unwrap().data, b"ABC\r");
    }

    #[test]
    fn dangling_ref_resolves_to_null() {
        // Object 9 is referenced but absent from the xref entirely: per
        // ISO 32000 7.3.10 it resolves to null, not an error.
        let pdf = build_pdf(&[(1, "<< /Type /Catalog /Pages 9 0 R >>")], 1);
        let file = PdfFile::parse(pdf).unwrap();
        assert_eq!(file.resolve(ObjectId(9, 0)).unwrap(), PdfObject::Null);
        // Second resolve hits the cache (warn fires once).
        assert_eq!(file.resolve(ObjectId(9, 0)).unwrap(), PdfObject::Null);
    }

    #[test]
    fn free_entry_resolves_to_null() {
        let mut d = Vec::from(&b"%PDF-1.4\n"[..]);
        let off1 = d.len();
        d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        let xref_off = d.len();
        d.extend_from_slice(b"xref\n0 1\n0000000000 65535 f \n1 1\n");
        d.extend_from_slice(format!("{off1:010} 00000 n \n").as_bytes());
        d.extend_from_slice(b"2 1\n0000000000 00000 f \n");
        d.extend_from_slice(
            format!("trailer\n<< /Size 3 /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n")
                .as_bytes(),
        );

        let file = PdfFile::parse(d).unwrap();
        assert!(matches!(
            file.xref.get(ObjectId(2, 0)),
            Some(XrefEntry::Free { .. })
        ));
        assert_eq!(file.resolve(ObjectId(2, 0)).unwrap(), PdfObject::Null);
    }

    #[test]
    fn header_mismatch_triggers_lazy_repair() {
        // The xref entry for object 3 points at object 2's offset; the real
        // object 3 lives elsewhere. resolve(3) must repair via the lazy scan.
        let mut d = Vec::from(&b"%PDF-1.4\n"[..]);
        let off1 = d.len();
        d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        let off2 = d.len();
        d.extend_from_slice(b"2 0 obj\n<< /Marker /Wrong >>\nendobj\n");
        // Real object 3 — its offset is deliberately NOT in the xref.
        d.extend_from_slice(b"3 0 obj\n<< /Marker /Real >>\nendobj\n");
        let xref_off = d.len();
        d.extend_from_slice(b"xref\n0 1\n0000000000 65535 f \n");
        d.extend_from_slice(format!("1 1\n{off1:010} 00000 n \n").as_bytes());
        d.extend_from_slice(format!("2 1\n{off2:010} 00000 n \n").as_bytes());
        d.extend_from_slice(format!("3 1\n{off2:010} 00000 n \n").as_bytes()); // wrong!
        d.extend_from_slice(
            format!("trailer\n<< /Size 4 /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n")
                .as_bytes(),
        );

        let file = PdfFile::parse(d).unwrap();
        let obj = file.resolve(ObjectId(3, 0)).unwrap();
        assert_eq!(obj.as_dict().unwrap().get_name("Marker").unwrap(), "Real");
        // Object 2 still resolves normally (its entry was correct).
        let obj2 = file.resolve(ObjectId(2, 0)).unwrap();
        assert_eq!(obj2.as_dict().unwrap().get_name("Marker").unwrap(), "Wrong");
    }

    #[test]
    fn ref_to_ref_chain_resolves() {
        let pdf = build_pdf(
            &[
                (1, "<< /Type /Catalog /Pages 2 0 R >>"),
                (4, "5 0 R"),
                (5, "42"),
            ],
            1,
        );
        let file = PdfFile::parse(pdf).unwrap();
        assert_eq!(
            file.resolve(ObjectId(4, 0)).unwrap(),
            PdfObject::Integer(42)
        );
    }

    #[test]
    fn ref_cycle_resolves_to_null() {
        // 4 -> 5 -> 4: the chain guard must terminate (no hang/stack overflow)
        // and degrade the value to null.
        let pdf = build_pdf(
            &[
                (1, "<< /Type /Catalog /Pages 2 0 R >>"),
                (4, "5 0 R"),
                (5, "4 0 R"),
            ],
            1,
        );
        let file = PdfFile::parse(pdf).unwrap();
        assert_eq!(file.resolve(ObjectId(4, 0)).unwrap(), PdfObject::Null);
    }

    #[test]
    fn decoded_stream_allowance_only_tightens_document_limit() {
        let pdf = build_pdf(
            &[
                (1, "<< /Type /Catalog >>"),
                (2, "<< /Length 3 >>\nstream\nq Q\nendstream"),
            ],
            1,
        );
        let file = PdfFile::parse(pdf.clone()).unwrap();
        assert!(matches!(
            file.resolve_stream_data_with_limit(ObjectId(2, 0), 2),
            Err(zpdf_core::Error::StreamSizeLimit(2))
        ));
        assert_eq!(
            file.resolve_stream_data_with_limit(ObjectId(2, 0), 3)
                .unwrap(),
            b"q Q"
        );
        let limits = ParseLimits {
            max_decoded_stream_bytes: 2,
            ..ParseLimits::default()
        };
        let file = PdfFile::parse_with_limits(pdf, limits).unwrap();
        assert!(matches!(
            file.resolve_stream_data_with_limit(ObjectId(2, 0), u64::MAX),
            Err(zpdf_core::Error::StreamSizeLimit(2))
        ));
    }

    #[test]
    fn indirect_decode_parm_values_are_resolved() {
        // ASCIIHex of Flate-compressed rows [10, 2, 3] and [6, 1, 2].
        let pdf = build_pdf(
            &[
                (1, "<< /Type /Catalog >>"),
                (
                    2,
                    "<< /Length 29 /Filter [/ASCIIHexDecode /FlateDecode] \
                     /DecodeParms [null << /Predictor 3 0 R /Columns 4 0 R >>] >>\n\
                     stream\n789ce362626663640200006e0019>\nendstream",
                ),
                (3, "2"),
                (4, "3"),
            ],
            1,
        );
        let file = PdfFile::parse(pdf).unwrap();
        let id = ObjectId(2, 0);
        let expected = [10, 12, 15, 6, 7, 9];
        assert_eq!(file.resolve_stream_data(id).unwrap(), expected);
        // ASCIIHex reserves 15 bytes, then Flate consumes six.
        assert_eq!(
            file.resolve_stream_data_shared_with_limit(id, 21)
                .unwrap()
                .as_ref(),
            expected
        );
        assert!(file.resolve_stream_data_with_limit(id, 20).is_err());
    }

    #[test]
    fn indirect_decode_parms_only_resolve_options_for_the_selected_filter() {
        // 'r' = 0111 0010: a Group 3 run of two white and six black pixels.
        // Object 5 exceeds the raw stream limit. Only its use as a CCITT
        // option should cause a resolution error.
        let pdf = build_pdf(
            &[
                (1, "<< /Type /Catalog >>"),
                (2, "<< /Length 1 /Filter /CCITTFaxDecode /DecodeParms 3 0 R >>\nstream\nr\nendstream"),
                (3, "<< /Columns 8 /Rows 1 /EndOfBlock false /BlackIs1 4 0 R /ColorTransform 5 0 R >>"),
                (4, "true"),
                (5, "<< /Length 2 >>\nstream\nxx\nendstream"),
                (6, "<< /Length 1 /Filter /CCITTFaxDecode /DecodeParms << /Columns 5 0 R >> >>\nstream\nr\nendstream"),
            ],
            1,
        );
        let limits = ParseLimits {
            max_stream_bytes: 1,
            ..ParseLimits::default()
        };
        let file = PdfFile::parse_with_limits(pdf, limits).unwrap();
        assert_eq!(file.resolve_stream_data(ObjectId(2, 0)).unwrap(), [0x3f]);
        assert!(matches!(
            file.resolve_stream_data(ObjectId(6, 0)),
            Err(zpdf_core::Error::StreamSizeLimit(1))
        ));
    }

    #[test]
    fn indirect_filter_is_resolved() {
        use flate2::write::ZlibEncoder;
        use flate2::Compression;
        use std::io::Write;

        let payload = b"indirect filter payload";
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(payload).unwrap();
        let compressed = enc.finish().unwrap();

        let mut d = Vec::from(&b"%PDF-1.4\n"[..]);
        let off1 = d.len();
        d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        let off3 = d.len();
        d.extend_from_slice(
            format!(
                "3 0 obj\n<< /Length {} /Filter 4 0 R >>\nstream\n",
                compressed.len()
            )
            .as_bytes(),
        );
        d.extend_from_slice(&compressed);
        d.extend_from_slice(b"\nendstream\nendobj\n");
        let off4 = d.len();
        d.extend_from_slice(b"4 0 obj\n/FlateDecode\nendobj\n");
        let xref_off = d.len();
        d.extend_from_slice(b"xref\n0 1\n0000000000 65535 f \n");
        d.extend_from_slice(format!("1 1\n{off1:010} 00000 n \n").as_bytes());
        d.extend_from_slice(format!("3 1\n{off3:010} 00000 n \n").as_bytes());
        d.extend_from_slice(format!("4 1\n{off4:010} 00000 n \n").as_bytes());
        d.extend_from_slice(
            format!("trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n")
                .as_bytes(),
        );

        let file = PdfFile::parse(d).unwrap();
        let data = file.resolve_stream_data(ObjectId(3, 0)).unwrap();
        assert_eq!(data, payload);
    }

    #[test]
    fn resolve_stream_uses_file_decode_limits() {
        let pdf = build_pdf(
            &[
                (1, "<< /Type /Catalog >>"),
                (3, "<< /Length 4 >>\nstream\nfour\nendstream"),
            ],
            1,
        );
        let limits = ParseLimits {
            max_decoded_stream_bytes: 3,
            ..ParseLimits::default()
        };
        let file = PdfFile::parse_with_limits(pdf, limits).unwrap();
        assert!(matches!(
            file.resolve_stream_data(ObjectId(3, 0)),
            Err(zpdf_core::Error::StreamSizeLimit(3))
        ));
    }

    #[test]
    fn zero_object_cache_budget_retains_nothing() {
        let pdf = build_pdf(&[(1, "<< /Type /Catalog /Marker (large) >>")], 1);
        let limits = ParseLimits {
            max_object_cache_bytes: 0,
            ..ParseLimits::default()
        };
        let file = PdfFile::parse_with_limits(pdf, limits).unwrap();
        assert_eq!(
            file.resolve(ObjectId(1, 0))
                .unwrap()
                .as_dict()
                .unwrap()
                .get_name("Type")
                .unwrap(),
            "Catalog"
        );
        assert!(file.object_cache.borrow().is_empty());
        assert_eq!(file.object_cache_bytes.get(), 0);
    }

    #[test]
    fn zero_objstm_cache_budget_decodes_without_retention() {
        let pdf = build_pdf(
            &[
                (1, "<< /Type /Catalog >>"),
                (
                    5,
                    "<< /Type /ObjStm /N 1 /First 4 /Length 6 >>\nstream\n6 0 42\nendstream",
                ),
            ],
            1,
        );
        let limits = ParseLimits {
            max_objstm_cache_bytes: 0,
            ..ParseLimits::default()
        };
        let mut file = PdfFile::parse_with_limits(pdf, limits).unwrap();
        file.xref.insert_overwrite(
            ObjectId(6, 0),
            XrefEntry::Compressed {
                stream_obj: 5,
                index_in_stream: 0,
            },
        );
        assert_eq!(
            file.resolve(ObjectId(6, 0)).unwrap(),
            PdfObject::Integer(42)
        );
        assert!(file.objstm_cache.borrow().is_empty());
        assert_eq!(file.objstm_cache_bytes.get(), 0);
    }

    /// An image stream with /Filter /JBIG2Decode whose /DecodeParms holds an
    /// indirect /JBIG2Globals stream: the globals reference must be resolved,
    /// decoded (here through its own FlateDecode), and inlined before the
    /// filter layer runs. The globals carry the page-info segment; the image
    /// stream carries an MMR generic region (two "WWWBBWWW" rows).
    #[test]
    fn jbig2_globals_stream_is_resolved_and_decoded() {
        use flate2::write::ZlibEncoder;
        use flate2::Compression;
        use std::io::Write;

        // Globals: segment 0, type 48 (page information), page 1, 8x2 page.
        let globals: Vec<u8> = [
            &[0, 0, 0, 0, 0x30, 0x00, 0x01, 0, 0, 0, 19][..], // header, length 19
            &[0, 0, 0, 8, 0, 0, 0, 2][..],                    // width 8, height 2
            &[0; 8][..],                                      // x/y resolution
            &[0x00, 0, 0][..],                                // flags, striping
        ]
        .concat();
        let mut gz = ZlibEncoder::new(Vec::new(), Compression::default());
        gz.write_all(&globals).unwrap();
        let globals_z = gz.finish().unwrap();

        // Image stream: segment 1, type 38 (immediate generic region), MMR
        // payload 0x31 0xF8 = T.6-coded WWWBBWWW twice.
        let image: Vec<u8> = [
            &[0, 0, 0, 1, 0x26, 0x00, 0x01, 0, 0, 0, 20][..], // header, length 20
            &[0, 0, 0, 8, 0, 0, 0, 2][..],                    // region 8x2 …
            &[0, 0, 0, 0, 0, 0, 0, 0, 0x00][..],              // … at (0,0), OR
            &[0x01, 0x31, 0xF8][..],                          // MMR flag + data
        ]
        .concat();

        let mut d = Vec::from(&b"%PDF-1.4\n"[..]);
        let off1 = d.len();
        d.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        let off3 = d.len();
        d.extend_from_slice(
            format!(
                "3 0 obj\n<< /Length {} /Filter /JBIG2Decode \
                 /DecodeParms << /JBIG2Globals 4 0 R >> >>\nstream\n",
                image.len()
            )
            .as_bytes(),
        );
        d.extend_from_slice(&image);
        d.extend_from_slice(b"\nendstream\nendobj\n");
        let off4 = d.len();
        d.extend_from_slice(
            format!(
                "4 0 obj\n<< /Length {} /Filter /FlateDecode >>\nstream\n",
                globals_z.len()
            )
            .as_bytes(),
        );
        d.extend_from_slice(&globals_z);
        d.extend_from_slice(b"\nendstream\nendobj\n");
        let xref_off = d.len();
        d.extend_from_slice(b"xref\n0 1\n0000000000 65535 f \n");
        d.extend_from_slice(format!("1 1\n{off1:010} 00000 n \n").as_bytes());
        d.extend_from_slice(format!("3 1\n{off3:010} 00000 n \n").as_bytes());
        d.extend_from_slice(format!("4 1\n{off4:010} 00000 n \n").as_bytes());
        d.extend_from_slice(
            format!("trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{xref_off}\n%%EOF\n")
                .as_bytes(),
        );

        let file = PdfFile::parse(d).unwrap();
        let data = file.resolve_stream_data(ObjectId(3, 0)).unwrap();
        // WWWBBWWW in PDF 1-bpc polarity (black = 0): 1110 0111, both rows.
        assert_eq!(data, vec![0xE7, 0xE7]);
    }
}
