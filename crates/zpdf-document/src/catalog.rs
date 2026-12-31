use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use tracing::warn;
use zpdf_core::{Error, ObjectId, PdfObject, Result};
use zpdf_parser::PdfFile;

use crate::page::{PdfPage, MAX_PAGE_COUNT, MAX_PAGE_TREE_DEPTH};

/// Diagnostics collected while traversing or recovering the document's
/// `/Pages` tree during [`crate::PdfDocument::open`].
///
/// When a PDF has a damaged `/Pages` tree (missing or corrupt `/Kids` entries,
/// cycles, overly deep chains, or an unreachable `/Pages` root), zpdf recovers
/// the surviving pages instead of failing to open. Callers can inspect these
/// diagnostics via [`crate::PdfDocument::page_tree_diagnostics`] to detect
/// dropped page nodes or shifted page indices rather than assuming the
/// recovered page list matches the document's original numbering.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PageTreeDiagnostics {
    /// Advisory `/Count` declared on the root `/Pages` dictionary, when
    /// present and non-negative.
    pub declared_count: Option<usize>,
    /// Number of usable pages recovered into the document's page list (matches
    /// [`crate::PdfDocument::page_count`]).
    pub recovered_count: usize,
    /// Number of missing, null, corrupt, non-dictionary, cyclic, over-deep, or
    /// non-reference `/Pages`/`/Page` nodes or `/Kids` entries skipped during
    /// `/Pages` traversal.
    pub skipped_page_nodes: usize,
    /// `true` when the `/Pages` tree yielded no pages and zpdf fell back to a
    /// whole-document scan for `/Type /Page` or page-shaped dictionaries.
    pub used_fallback_scan: bool,
    /// `true` when traversal stopped because the maximum page count limit was
    /// reached.
    pub truncated_at_limit: bool,
}

impl PageTreeDiagnostics {
    /// Returns `true` when any `/Pages` tree anomaly occurred during open
    /// (skipped/broken nodes, fallback scan, limit truncation, or a mismatch
    /// between declared `/Count` and recovered pages).
    pub fn has_issues(&self) -> bool {
        self.skipped_page_nodes > 0
            || self.used_fallback_scan
            || self.truncated_at_limit
            || self
                .declared_count
                .is_some_and(|declared| declared != self.recovered_count)
    }
}

pub struct Catalog {
    pub pages_ref: ObjectId,
    pub page_count: usize,
    pub(crate) version: (u8, u8),
    page_refs: Vec<ObjectId>,
    /// Reverse index page-object id → 0-based page index, for resolving a
    /// destination's target page reference to a page number. Built once at open.
    page_index: HashMap<ObjectId, usize>,
    diagnostics: PageTreeDiagnostics,
}

impl Catalog {
    pub fn from_trailer(file: &PdfFile) -> Result<Self> {
        // /Count is advisory only; the guarded kid walk determines the real
        // page list (broken kids are skipped, cycles and over-deep chains pruned).
        let (pages_ref, version) = Self::resolve_root_entries(file);
        let mut diagnostics = PageTreeDiagnostics {
            declared_count: pages_ref.and_then(|id| Self::declared_page_count(file, id)),
            ..PageTreeDiagnostics::default()
        };
        let mut page_refs = Vec::new();
        let mut visited = HashSet::new();
        if let Some(pages_ref) = pages_ref {
            Self::collect_page_refs(
                file,
                pages_ref,
                &mut page_refs,
                &mut visited,
                0,
                &mut diagnostics,
            )?;
        }

        if page_refs.is_empty() {
            let is_page = |d: &zpdf_core::PdfDict| d.get_name("Type").ok() == Some("Page");
            if pages_ref.is_some_and(|id| Self::is_explicit_empty_pages_tree(file, id)) {
                // Only real orphan pages contradict an explicitly empty tree.
                // A raw repair scan can mistake text inside /Title for an object.
                page_refs = file.find_live_objects_matching_dict(MAX_PAGE_COUNT, is_page)?;
                if !page_refs.is_empty() {
                    diagnostics.used_fallback_scan = true;
                }
            } else {
                // A broken tree may still have pages missing from the xref, or
                // pages whose /Type was itself damaged.
                warn!("page tree unreachable via /Pages; scanning all objects for /Type /Page");
                diagnostics.used_fallback_scan = true;
                page_refs = file.find_resolved_objects_matching_dict(MAX_PAGE_COUNT, is_page)?;
                if page_refs.is_empty() {
                    warn!("no /Type /Page objects; scanning for page-shaped dicts");
                    page_refs = Self::scan_page_like(file)?;
                }
                if page_refs.is_empty() {
                    return Err(Error::InvalidObject(
                        0,
                        "page tree contains no usable pages".into(),
                    ));
                }
            }
        }

        diagnostics.recovered_count = page_refs.len();

        // Reverse index for destination resolution. First occurrence wins, so a
        // page object reused in two slots (malformed) maps to its earliest index.
        let mut page_index = HashMap::with_capacity(page_refs.len());
        for (i, &id) in page_refs.iter().enumerate() {
            page_index.entry(id).or_insert(i);
        }

        Ok(Self {
            pages_ref: pages_ref.unwrap_or(ObjectId(0, 0)),
            page_count: page_refs.len(),
            version,
            page_refs,
            page_index,
            diagnostics,
        })
    }

    /// Diagnostics collected while walking or recovering the `/Pages` tree.
    pub fn diagnostics(&self) -> PageTreeDiagnostics {
        self.diagnostics
    }

    /// Read the advisory non-negative `/Count` from the root `/Pages` dict,
    /// following a single indirect reference when needed.
    fn declared_page_count(file: &PdfFile, pages_ref: ObjectId) -> Option<usize> {
        let obj = file.resolve_shared(pages_ref).ok()?;
        let dict = obj.as_dict().ok()?;
        let count = match dict.get("Count")? {
            PdfObject::Integer(n) => *n,
            PdfObject::Ref(r) => match file.resolve(*r).ok()? {
                PdfObject::Integer(n) => n,
                _ => return None,
            },
            _ => return None,
        };
        usize::try_from(count).ok()
    }

    /// The 0-based page index of a page object, or `None` when the reference is
    /// not a page in this document's page tree. Used to turn a destination's
    /// target page reference into a page number.
    pub fn page_index_of(&self, id: ObjectId) -> Option<usize> {
        self.page_index.get(&id).copied()
    }

    /// Whole-document scan for "page-shaped" dicts: a leaf carries `/MediaBox`
    /// or `/Contents`, is not an interior page-tree node (`/Kids`) and not the
    /// catalog (`/Pages`). Used only when `/Type /Page` matching already came up
    /// empty, to recover pages whose `/Type` was corrupted or dropped.
    fn scan_page_like(file: &PdfFile) -> Result<Vec<ObjectId>> {
        file.find_resolved_objects_matching_dict(MAX_PAGE_COUNT, |dict| {
            dict.get("Kids").is_none()
                && dict.get("Pages").is_none()
                && (dict.get("MediaBox").is_some() || dict.get("Contents").is_some())
        })
    }

    /// Read the page-tree reference and effective version together. A missing
    /// catalog still allows page recovery using the original header version.
    fn resolve_root_entries(file: &PdfFile) -> (Option<ObjectId>, (u8, u8)) {
        let header = (file.header.major, file.header.minor);
        let root = file
            .trailer
            .get_ref("Root")
            .ok()
            .and_then(|id| file.resolve_shared(id).ok());
        let Some(dict) = root.as_deref().and_then(|obj| obj.as_dict().ok()) else {
            return (None, header);
        };
        // ISO 32000-1 Table 28: /Version is a name and can only raise
        // the version, e.g. after an incremental update.
        let name = crate::obj_util::name_value(file, dict, "Version");
        let version = match name.as_deref().map(str::as_bytes) {
            Some([b'1', b'.', minor @ b'0'..=b'7']) => (1, minor - b'0'),
            Some(b"2.0") => (2, 0),
            _ => header,
        };
        (dict.get_ref("Pages").ok(), header.max(version))
    }

    /// Return `true` when `/Root` is a valid `/Catalog` pointing to a well-formed
    /// empty `/Pages` root (`<< /Type /Pages /Kids [] /Count 0 >>`, ISO 32000-1
    /// §7.7.3.2). Broken trees (dangling kids, non-zero `/Count`, missing `/Kids`,
    /// or non-Catalog root) still return `false` and fail to open when no pages
    /// can be recovered.
    fn is_explicit_empty_pages_tree(file: &PdfFile, pages_ref: ObjectId) -> bool {
        let Ok(root_ref) = file.trailer.get_ref("Root") else {
            return false;
        };
        let Ok(root_obj) = file.resolve_shared(root_ref) else {
            return false;
        };
        let Ok(root_dict) = root_obj.as_dict() else {
            return false;
        };
        if root_dict.get_name("Type").ok() != Some("Catalog") {
            return false;
        }
        let Ok(pages_obj) = file.resolve_shared(pages_ref) else {
            return false;
        };
        let Ok(pages_dict) = pages_obj.as_dict() else {
            return false;
        };
        if pages_dict.get_name("Type").ok() != Some("Pages") {
            return false;
        }
        if pages_dict.get_i64("Count").ok() != Some(0) {
            return false;
        }
        match pages_dict.get("Kids") {
            Some(PdfObject::Array(kids)) => kids.is_empty(),
            Some(PdfObject::Ref(kids_ref)) => file
                .resolve_shared(*kids_ref)
                .ok()
                .and_then(|obj| obj.as_array().ok().map(|a| a.is_empty()))
                .unwrap_or(false),
            _ => false,
        }
    }

    fn collect_page_refs(
        file: &PdfFile,
        node_id: ObjectId,
        refs: &mut Vec<ObjectId>,
        visited: &mut HashSet<ObjectId>,
        depth: usize,
        diagnostics: &mut PageTreeDiagnostics,
    ) -> Result<()> {
        if refs.len() >= MAX_PAGE_COUNT {
            diagnostics.truncated_at_limit = true;
            return Ok(());
        }
        if depth > MAX_PAGE_TREE_DEPTH {
            warn!("page tree deeper than {MAX_PAGE_TREE_DEPTH} at {node_id}; pruning subtree");
            diagnostics.skipped_page_nodes = diagnostics.skipped_page_nodes.saturating_add(1);
            return Ok(());
        }
        if !visited.insert(node_id) {
            warn!("page tree cycle: node {node_id} already visited; pruning");
            diagnostics.skipped_page_nodes = diagnostics.skipped_page_nodes.saturating_add(1);
            return Ok(());
        }

        let node = match file.resolve(node_id) {
            Ok(PdfObject::Null) => {
                warn!("page tree node {node_id} resolves to null; skipping");
                diagnostics.skipped_page_nodes = diagnostics.skipped_page_nodes.saturating_add(1);
                return Ok(());
            }
            Ok(obj) => obj,
            Err(e) => {
                warn!("failed to resolve page tree node {node_id}: {e}; skipping");
                diagnostics.skipped_page_nodes = diagnostics.skipped_page_nodes.saturating_add(1);
                return Ok(());
            }
        };
        let Ok(dict) = node.as_dict() else {
            warn!(
                "page tree node {node_id} is {}, expected Dict; skipping",
                node.type_name()
            );
            diagnostics.skipped_page_nodes = diagnostics.skipped_page_nodes.saturating_add(1);
            return Ok(());
        };

        // /Type is formally required but missing or wrong in real-world files;
        // fall back on the presence of /Kids to tell interior nodes from leaves.
        let is_pages = match dict.get_name("Type") {
            Ok("Pages") => true,
            Ok("Page") => false,
            _ => dict.get("Kids").is_some(),
        };

        if is_pages {
            // /Kids may itself be an indirect ref to the array.
            let kids: Cow<'_, [PdfObject]> = match dict.get("Kids") {
                Some(PdfObject::Array(a)) => Cow::Borrowed(a.as_slice()),
                Some(PdfObject::Ref(r)) => match file.resolve(*r) {
                    Ok(PdfObject::Array(a)) => Cow::Owned(a),
                    _ => {
                        warn!("pages node {node_id}: /Kids ref {r} is not an array; skipping");
                        diagnostics.skipped_page_nodes =
                            diagnostics.skipped_page_nodes.saturating_add(1);
                        return Ok(());
                    }
                },
                _ => {
                    warn!("pages node {node_id} has no /Kids array; skipping");
                    diagnostics.skipped_page_nodes =
                        diagnostics.skipped_page_nodes.saturating_add(1);
                    return Ok(());
                }
            };
            for kid in kids.iter() {
                if refs.len() >= MAX_PAGE_COUNT {
                    diagnostics.truncated_at_limit = true;
                    break;
                }
                match kid {
                    PdfObject::Ref(r) => {
                        Self::collect_page_refs(file, *r, refs, visited, depth + 1, diagnostics)?;
                    }
                    PdfObject::Null => {
                        warn!("pages node {node_id}: null kid; skipping");
                        diagnostics.skipped_page_nodes =
                            diagnostics.skipped_page_nodes.saturating_add(1);
                    }
                    other => {
                        warn!(
                            "pages node {node_id}: kid is {}, expected Ref; skipping",
                            other.type_name()
                        );
                        diagnostics.skipped_page_nodes =
                            diagnostics.skipped_page_nodes.saturating_add(1);
                    }
                }
            }
        } else {
            // L8 Fix: Check page count limit before adding new page
            if refs.len() >= MAX_PAGE_COUNT {
                warn!("page tree exceeds {MAX_PAGE_COUNT} pages; stopping collection");
                diagnostics.truncated_at_limit = true;
                return Ok(());
            }
            refs.push(node_id);
        }
        Ok(())
    }

    pub fn get_page(&self, file: &PdfFile, index: usize) -> Result<PdfPage> {
        PdfPage::from_object(file, self.page_id(index)?)
    }

    pub(crate) fn page_id(&self, index: usize) -> Result<ObjectId> {
        self.page_refs
            .get(index)
            .copied()
            .ok_or_else(|| Error::InvalidObject(0, format!("page index {index} out of range")))
    }
}

#[cfg(test)]
mod tests {
    use crate::page::MAX_PAGE_TREE_DEPTH;
    use crate::test_util::build_pdf;
    use crate::PdfDocument;

    #[test]
    fn kids_cycle_is_pruned() {
        // The pages node lists itself as a kid; the walk must terminate.
        let doc = PdfDocument::open(build_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R 2 0 R] /Count 1 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
        ]))
        .expect("open");
        assert_eq!(doc.page_count(), 1);
    }

    #[test]
    fn dangling_and_null_kids_are_skipped() {
        // 99 0 R is dangling (skipped whether resolve errors or returns Null);
        // the literal null kid is skipped outright.
        let doc = PdfDocument::open(build_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [99 0 R 3 0 R null] /Count 3 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
        ]))
        .expect("open");
        assert_eq!(doc.page_count(), 1);
        assert!(doc.page(0).is_ok());
    }

    #[test]
    fn missing_type_nodes_tolerated() {
        // Neither tree node carries /Type; /Kids presence tells interior from
        // leaf, and inheritance still works through the untyped interior node.
        let doc = PdfDocument::open(build_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Kids [3 0 R] /Count 1 /MediaBox [0 0 200 200] >>",
            "<< /Parent 2 0 R >>",
        ]))
        .expect("open");
        assert_eq!(doc.page_count(), 1);
        let page = doc.page(0).expect("page");
        assert_eq!(page.media_box.width(), 200.0);
    }

    #[test]
    fn explicit_empty_page_tree_opens_with_zero_pages() {
        let doc = PdfDocument::open(build_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [] /Count 0 >>",
        ]))
        .expect("explicit 0-page tree should open");
        assert_eq!(doc.page_count(), 0);
        assert!(doc.page(0).is_err());
    }

    #[test]
    fn explicit_empty_tree_recovers_only_live_page_dictionaries() {
        let mut pdf = build_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [] /Count 0 >>",
            "<< /Type /Page /MediaBox [0 0 100 100] >>",
            "3 0 R", // An alias is not a second page dictionary.
        ]);
        pdf.extend_from_slice(b"5 0 obj\n<< /Type /Page >>\nendobj\n");
        let doc = PdfDocument::open(pdf).unwrap();
        assert_eq!(doc.page_count(), 1);
        assert!(doc.page(0).is_ok());

        let doc = PdfDocument::open(build_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [] /Count 0 >>",
            "<< /Contents (not a page) >>",
        ]))
        .unwrap();
        assert_eq!(doc.page_count(), 0);
    }

    #[test]
    fn broken_tree_still_recovers_pages_outside_the_live_xref() {
        for page in [
            "<< /Type /Page /MediaBox [0 0 10 10] >>",
            "<< /MediaBox [0 0 10 10] >>",
        ] {
            let mut pdf = build_pdf(&[
                "<< /Type /Catalog /Pages 2 0 R >>",
                "<< /Type /Pages /Kids [99 0 R] /Count 1 >>",
            ]);
            pdf.extend_from_slice(format!("3 0 obj\n{page}\nendobj\n").as_bytes());
            assert_eq!(PdfDocument::open(pdf).unwrap().page_count(), 1, "{page}");
        }
    }

    #[test]
    fn broken_empty_page_trees_remain_errors() {
        for objects in [
            vec![
                "<< /Type /Catalog /Pages 2 0 R >>",
                "<< /Type /Pages /Kids [99 0 R] /Count 1 >>",
            ],
            vec![
                "<< /Type /Catalog /Pages 2 0 R >>",
                "<< /Type /Pages /Kids [] /Count 2 >>",
            ],
            vec![
                "<< /Type /Catalog /Pages 2 0 R >>",
                "<< /Type /Pages /Count 0 >>",
            ],
            vec!["<< /Type /Catalog >>"],
        ] {
            assert!(
                PdfDocument::open(build_pdf(&objects)).is_err(),
                "broken empty tree {objects:?} must still fail to open"
            );
        }
    }

    #[test]
    fn null_root_is_a_hard_error() {
        // Object 1 (the /Root target) is the literal null object.
        assert!(PdfDocument::open(build_pdf(&["null"])).is_err());
    }

    #[test]
    fn overly_deep_page_tree_is_pruned() {
        // A single-kid Pages chain deeper than the guard: the kid walk must
        // terminate (no hang/stack overflow) with the leaf pruned. The
        // document-level fallback then recovers the orphaned /Type /Page leaf
        // via a whole-document scan, so the document still opens with that page.
        let mut objects: Vec<String> = vec!["<< /Type /Catalog /Pages 2 0 R >>".into()];
        let chain = MAX_PAGE_TREE_DEPTH + 10;
        for i in 0..chain {
            objects.push(format!("<< /Type /Pages /Kids [{} 0 R] /Count 1 >>", i + 3));
        }
        objects.push("<< /Type /Page /MediaBox [0 0 10 10] >>".into());
        let refs: Vec<&str> = objects.iter().map(|s| s.as_str()).collect();
        let doc = PdfDocument::open(build_pdf(&refs)).expect("fallback recovers the pruned leaf");
        assert_eq!(doc.page_count(), 1);
    }

    #[test]
    fn typed_page_scan_skips_explicit_live_null_with_appended_ref_to_page() {
        let mut pdf = build_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [] /Count 0 >>",
            "null",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
        ]);
        // Appended indirect ref at object 3 outside the live xref: `resolve(3)`
        // still returns Null, so the typed page scan must not record 3 alongside 4.
        pdf.extend_from_slice(b"3 0 obj\n4 0 R\nendobj\n");

        let doc = PdfDocument::open(pdf).expect("open");
        assert_eq!(doc.page_count(), 1);
        assert!(doc.page(0).is_ok());
    }

    #[test]
    fn page_tree_diagnostics_reports_skipped_missing_node_from_issue_256() {
        // Exact repro from issue #256: /Count 3 with /Kids [3 0 R 9 0 R 6 0 R]
        // where 9 0 R is missing. Surviving pages compact to length 2 while
        // diagnostics surface the dropped node and count mismatch.
        let doc = PdfDocument::open(build_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Count 3 /Kids [3 0 R 9 0 R 6 0 R] >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
            "<< >>",
            "<< >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >>",
        ]))
        .expect("open");
        assert_eq!(doc.page_count(), 2);
        let diag = doc.page_tree_diagnostics();
        assert_eq!(diag.declared_count, Some(3));
        assert_eq!(diag.recovered_count, 2);
        assert_eq!(diag.skipped_page_nodes, 1);
        assert!(!diag.used_fallback_scan);
        assert!(!diag.truncated_at_limit);
        assert!(diag.has_issues());
    }

    #[test]
    fn page_tree_diagnostics_clean_for_healthy_and_explicit_empty_trees() {
        let healthy = PdfDocument::open(build_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Count 2 /Kids [3 0 R 4 0 R] >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
        ]))
        .expect("open");
        let diag = healthy.page_tree_diagnostics();
        assert_eq!(diag.declared_count, Some(2));
        assert_eq!(diag.recovered_count, 2);
        assert_eq!(diag.skipped_page_nodes, 0);
        assert!(!diag.used_fallback_scan);
        assert!(!diag.truncated_at_limit);
        assert!(!diag.has_issues());

        let empty = PdfDocument::open(build_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [] /Count 0 >>",
        ]))
        .expect("open");
        let empty_diag = empty.page_tree_diagnostics();
        assert_eq!(empty_diag.declared_count, Some(0));
        assert_eq!(empty_diag.recovered_count, 0);
        assert_eq!(empty_diag.skipped_page_nodes, 0);
        assert!(!empty_diag.used_fallback_scan);
        assert!(!empty_diag.has_issues());
    }

    #[test]
    fn page_tree_diagnostics_tracks_cycles_non_dict_kids_and_fallback_scan() {
        let cycled = PdfDocument::open(build_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R 2 0 R 4 0 R null 42] /Count 1 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>",
            "123", // non-dict page node
        ]))
        .expect("open");
        let diag = cycled.page_tree_diagnostics();
        assert_eq!(diag.recovered_count, 1);
        // 2 0 R (cycle) + 4 0 R (non-dict) + null kid + integer 42 kid = 4 skipped
        assert_eq!(diag.skipped_page_nodes, 4);
        assert!(!diag.used_fallback_scan);
        assert!(diag.has_issues());

        let fallback = PdfDocument::open(build_pdf(&[
            "<< /Type /Catalog /Pages 99 0 R >>",
            "<< /Type /Page /MediaBox [0 0 100 100] >>",
        ]))
        .expect("open via fallback scan");
        let fb_diag = fallback.page_tree_diagnostics();
        assert_eq!(fb_diag.declared_count, None);
        assert_eq!(fb_diag.recovered_count, 1);
        assert_eq!(fb_diag.skipped_page_nodes, 1);
        assert!(fb_diag.used_fallback_scan);
        assert!(fb_diag.has_issues());
    }
}
