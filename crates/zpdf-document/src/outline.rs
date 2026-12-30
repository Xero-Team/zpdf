//! Document outline / bookmarks (ISO 32000-1 §12.3.3). The catalog's
//! `/Outlines` dictionary roots a tree of outline items, each a `/Title` plus a
//! navigation target — a destination (`/Dest`) or an action (`/A`, typically a
//! go-to or a URI). Items are linked as a doubly-linked sibling list (`/First`,
//! `/Last`, `/Next`, `/Prev`) with `/First`/`/Count` descending into children.
//!
//! This reads the tree into a nested [`OutlineItem`] structure, resolving each
//! item's target through [`crate::destinations`]. Bounded by depth, a visited
//! set, and a global item cap so a malformed/cyclic tree cannot loop.

use std::collections::{HashMap, HashSet, VecDeque};

use zpdf_core::{ObjectId, PdfDict, PdfObject};
use zpdf_parser::PdfFile;

use crate::destinations::{collect_named_dests, resolve_link_target, Destination};
use crate::obj_util::{catalog_dict, resolve_dict, resolve_number, text};
use crate::Catalog;

/// Default maximum nesting depth of the outline tree before a subtree is pruned
/// (0 = top-level bookmarks only).
const MAX_OUTLINE_DEPTH: usize = 64;
/// Default global cap on outline items collected from one document.
const MAX_OUTLINE_ITEMS: usize = 65_536;
/// Default cap on siblings collected at any single level.
const MAX_OUTLINE_SIBLINGS: usize = 65_536;

/// Traversal bounds for [`crate::PdfDocument::outline_with_limits`].
///
/// Outline items are visited in breadth-first (level-by-level) order so a
/// pathological subtree under an earlier bookmark cannot exhaust `max_items`
/// before later top-level siblings are reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutlineLimits {
    /// Maximum nesting depth to descend (0 = top-level bookmarks only;
    /// default: 64).
    pub max_depth: usize,
    /// Maximum total outline items collected across the entire tree
    /// (default: 65,536).
    pub max_items: usize,
    /// Maximum siblings collected at any single parent level, including the
    /// top level (default: 65,536).
    pub max_siblings: usize,
}

impl Default for OutlineLimits {
    fn default() -> Self {
        Self {
            max_depth: MAX_OUTLINE_DEPTH,
            max_items: MAX_OUTLINE_ITEMS,
            max_siblings: MAX_OUTLINE_SIBLINGS,
        }
    }
}

/// One bookmark: a title, an optional navigation target, and nested children.
#[derive(Debug, Clone, PartialEq)]
pub struct OutlineItem {
    /// `/Title` — the bookmark label (text string; UTF-16BE/PDFDoc decoded).
    pub title: String,
    /// The resolved navigation destination (`/Dest`, or a go-to action's `/D`),
    /// when this item carries one.
    pub dest: Option<Destination>,
    /// A URI target (`/A` with `/S /URI`), or a remote go-to file path
    /// (`/S /GoToR` `/F`), when this item links outside the page model.
    pub uri: Option<String>,
    /// `/Count` > 0: the item is *open* (its children shown by default).
    pub open: bool,
    /// Nested child bookmarks (from `/First` … `/Next`).
    pub children: Vec<OutlineItem>,
}

/// Parse the document outline (bookmarks) using [`OutlineLimits::default`].
/// Empty when the document has none.
pub fn parse_outlines(file: &PdfFile, catalog: &Catalog) -> Vec<OutlineItem> {
    parse_outlines_with_limits(file, catalog, OutlineLimits::default())
}

/// Parse the document outline (bookmarks) subject to explicit depth, sibling,
/// and global item limits.
///
/// Uses an iterative breadth-first traversal so top-level bookmarks (and each
/// shallower level) are collected before descending into deeper subtrees,
/// preventing a bloated earlier subtree from starving later siblings.
pub fn parse_outlines_with_limits(
    file: &PdfFile,
    catalog: &Catalog,
    limits: OutlineLimits,
) -> Vec<OutlineItem> {
    if limits.max_items == 0 || limits.max_siblings == 0 {
        return Vec::new();
    }
    let Some(root) = catalog_dict(file) else {
        return Vec::new();
    };
    let Some(outlines) = resolve_dict(file, root.get("Outlines")) else {
        return Vec::new();
    };
    let Some(first_ref) = outlines.get("First").and_then(as_ref) else {
        return Vec::new();
    };

    let mut visited = HashSet::new();
    // Seed the cycle guard with the outline-root reference, so a malicious item
    // whose /Next or /First points back at the root cannot spawn a spurious pass
    // (parity with embedded_files / destinations tree-root seeding).
    if let Some(PdfObject::Ref(id)) = root.get("Outlines") {
        visited.insert(*id);
    }
    // Flatten the named-destination registries once, so each bookmark's named
    // destination resolves in O(1) against this map rather than re-walking the
    // name tree per item (which a crafted file could turn into a DoS).
    let named = collect_named_dests(file);
    let mut walk = OutlineWalk {
        file,
        catalog,
        named: &named,
        visited,
        limits,
        count: 0,
        nodes: Vec::new(),
        roots: Vec::new(),
    };

    walk.traverse_bfs(first_ref);
    walk.into_tree()
}

struct ArenaNode {
    title: String,
    dest: Option<Destination>,
    uri: Option<String>,
    open: bool,
    children: Vec<usize>,
}

/// Shared state for one breadth-first outline traversal: the ambient object
/// graph, cycle guard, limits, and flat node arena (reconstructed bottom-up
/// into nested [`OutlineItem`] trees without recursion).
struct OutlineWalk<'a> {
    file: &'a PdfFile,
    catalog: &'a Catalog,
    /// Pre-collected named destinations (see [`collect_named_dests`]).
    named: &'a HashMap<Vec<u8>, PdfObject>,
    /// Every outline item reference seen so far — a `/Next`/`/First` back-edge
    /// to any of them terminates that chain.
    visited: HashSet<ObjectId>,
    limits: OutlineLimits,
    /// Total items visited/collected, capped at `limits.max_items`.
    count: usize,
    nodes: Vec<ArenaNode>,
    roots: Vec<usize>,
}

impl OutlineWalk<'_> {
    /// Breadth-first walk over sibling chains queued as `(parent_idx, first_ref, depth)`.
    fn traverse_bfs(&mut self, root_first: ObjectId) {
        let mut queue: VecDeque<(Option<usize>, ObjectId, usize)> = VecDeque::new();
        queue.push_back((None, root_first, 0));

        while let Some((parent_idx, mut item_ref, depth)) = queue.pop_front() {
            if self.count >= self.limits.max_items {
                break;
            }
            if depth > self.limits.max_depth {
                continue;
            }
            let mut siblings = 0usize;
            while siblings < self.limits.max_siblings && self.count < self.limits.max_items {
                // Cycle guard: a /Next or /First that points back to a seen item stops.
                if !self.visited.insert(item_ref) {
                    break;
                }
                self.count += 1;

                let Some(dict) = self
                    .file
                    .resolve(item_ref)
                    .ok()
                    .and_then(|o| o.as_dict().ok().cloned())
                else {
                    break;
                };

                let node_idx = self.push_node(parent_idx, &dict);
                siblings += 1;

                if depth < self.limits.max_depth {
                    if let Some(first_child) = dict.get("First").and_then(as_ref) {
                        queue.push_back((Some(node_idx), first_child, depth + 1));
                    }
                }

                match dict.get("Next").and_then(as_ref) {
                    Some(next) => item_ref = next,
                    None => break,
                }
            }
        }
    }

    /// Build one arena node from its dictionary and attach it to `parent_idx`
    /// (or top-level `roots` when `parent_idx` is `None`).
    fn push_node(&mut self, parent_idx: Option<usize>, dict: &PdfDict) -> usize {
        let title = text(self.file, dict, "Title").unwrap_or_default();
        let (dest, uri) = self.resolve_target(dict);

        // /Count > 0 means the item is displayed open (children visible). The
        // magnitude is the visible-descendant count; only the sign matters here.
        // Read it through the resolving numeric accessor so an indirect or Real
        // /Count is honoured (matching the module's other numeric reads).
        let open = resolve_number(self.file, dict.get("Count")).is_some_and(|c| c > 0.0);

        let idx = self.nodes.len();
        self.nodes.push(ArenaNode {
            title,
            dest,
            uri,
            open,
            children: Vec::new(),
        });
        match parent_idx {
            Some(parent) => self.nodes[parent].children.push(idx),
            None => self.roots.push(idx),
        }
        idx
    }

    /// Reconstruct the nested [`OutlineItem`] tree iteratively in reverse arena
    /// order (every child index is strictly greater than its parent index in
    /// BFS order, so this runs in O(N) with zero recursion).
    fn into_tree(mut self) -> Vec<OutlineItem> {
        let mut built: Vec<Option<OutlineItem>> = vec![None; self.nodes.len()];
        for idx in (0..self.nodes.len()).rev() {
            let node = &mut self.nodes[idx];
            let mut children = Vec::with_capacity(node.children.len());
            for &child_idx in &node.children {
                if let Some(child) = built[child_idx].take() {
                    children.push(child);
                }
            }
            built[idx] = Some(OutlineItem {
                title: std::mem::take(&mut node.title),
                dest: node.dest.take(),
                uri: node.uri.take(),
                open: node.open,
                children,
            });
        }
        self.roots
            .into_iter()
            .filter_map(|idx| built[idx].take())
            .collect()
    }

    /// Resolve an outline item's navigation target (`/Dest` or `/A`) through the
    /// shared resolver, against the pre-collected named-destination map.
    fn resolve_target(&self, dict: &PdfDict) -> (Option<Destination>, Option<String>) {
        resolve_link_target(self.file, self.catalog, dict, Some(self.named))
    }
}

/// An object that is (or resolves to) an indirect reference's id.
fn as_ref(obj: &PdfObject) -> Option<ObjectId> {
    match obj {
        PdfObject::Ref(r) => Some(*r),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use crate::destinations::DestView;
    use crate::test_util::build_pdf;
    use crate::PdfDocument;

    fn open(objects: &[&str]) -> PdfDocument {
        PdfDocument::open(build_pdf(objects)).expect("open pdf")
    }

    const PAGES2: &str = "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>";
    const PAGE_A: &str = "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>";
    const PAGE_B: &str = "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] >>";

    #[test]
    fn no_outlines_is_empty() {
        let doc = open(&["<< /Type /Catalog /Pages 2 0 R >>", PAGES2, PAGE_A, PAGE_B]);
        assert!(doc.outline().is_empty());
    }

    #[test]
    fn single_item_with_explicit_dest() {
        let doc = open(&[
            "<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R >>",
            PAGES2,
            PAGE_A,
            PAGE_B,
            "<< /Type /Outlines /First 6 0 R /Last 6 0 R /Count 1 >>",
            "<< /Title (Chapter 1) /Parent 5 0 R /Dest [4 0 R /Fit] >>",
        ]);
        let outline = doc.outline();
        assert_eq!(outline.len(), 1);
        assert_eq!(outline[0].title, "Chapter 1");
        let dest = outline[0].dest.as_ref().expect("dest");
        assert_eq!(dest.page, Some(1));
        assert_eq!(dest.view, DestView::Fit);
        assert!(outline[0].children.is_empty());
    }

    #[test]
    fn sibling_chain_in_order() {
        let doc = open(&[
            "<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R >>",
            PAGES2,
            PAGE_A,
            PAGE_B,
            "<< /Type /Outlines /First 6 0 R /Last 8 0 R /Count 3 >>",
            "<< /Title (One)   /Parent 5 0 R /Next 7 0 R >>",
            "<< /Title (Two)   /Parent 5 0 R /Prev 6 0 R /Next 8 0 R >>",
            "<< /Title (Three) /Parent 5 0 R /Prev 7 0 R >>",
        ]);
        let titles: Vec<_> = doc.outline().into_iter().map(|i| i.title).collect();
        assert_eq!(titles, ["One", "Two", "Three"]);
    }

    #[test]
    fn nested_children_and_open_flag() {
        let doc = open(&[
            "<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R >>",
            PAGES2,
            PAGE_A,
            PAGE_B,
            "<< /Type /Outlines /First 6 0 R /Last 6 0 R /Count 2 >>",
            "<< /Title (Parent) /Parent 5 0 R /First 7 0 R /Last 7 0 R /Count 1 >>",
            "<< /Title (Child) /Parent 6 0 R >>",
        ]);
        let outline = doc.outline();
        assert_eq!(outline.len(), 1);
        assert!(outline[0].open, "/Count 1 (> 0) means open");
        assert_eq!(outline[0].children.len(), 1);
        assert_eq!(outline[0].children[0].title, "Child");
    }

    #[test]
    fn closed_item_negative_count() {
        let doc = open(&[
            "<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R >>",
            PAGES2,
            PAGE_A,
            PAGE_B,
            "<< /Type /Outlines /First 6 0 R /Last 6 0 R /Count 1 >>",
            "<< /Title (Collapsed) /Parent 5 0 R /First 7 0 R /Last 7 0 R /Count -1 >>",
            "<< /Title (Hidden child) /Parent 6 0 R >>",
        ]);
        let outline = doc.outline();
        assert!(!outline[0].open, "/Count -1 (< 0) means closed");
        // Children are still parsed (a viewer may expand them); only `open` differs.
        assert_eq!(outline[0].children.len(), 1);
    }

    #[test]
    fn open_flag_honors_indirect_and_real_count() {
        // /Count as an indirect ref (legal) and as a Real (lax) must still set open.
        let doc = open(&[
            "<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R >>",
            PAGES2,
            PAGE_A,
            PAGE_B,
            "<< /Type /Outlines /First 6 0 R /Last 6 0 R /Count 1 >>",
            "<< /Title (Indirect) /Parent 5 0 R /First 7 0 R /Last 7 0 R /Count 8 0 R >>",
            "<< /Title (Child) /Parent 6 0 R >>",
            "2", // object 8: the indirect /Count value
        ]);
        assert!(doc.outline()[0].open, "indirect /Count > 0 means open");

        let doc_real = open(&[
            "<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R >>",
            PAGES2,
            PAGE_A,
            PAGE_B,
            "<< /Type /Outlines /First 6 0 R /Last 6 0 R /Count 1 >>",
            "<< /Title (Real) /Parent 5 0 R /First 7 0 R /Last 7 0 R /Count 3.0 >>",
            "<< /Title (Child) /Parent 6 0 R >>",
        ]);
        assert!(doc_real.outline()[0].open, "Real /Count > 0 means open");
    }

    #[test]
    fn item_next_pointing_to_root_makes_no_spurious_item() {
        // The top-level item's /Next points back at the /Outlines root object;
        // the root is pre-seeded into the visited set, so no bogus item appears.
        let doc = open(&[
            "<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R >>",
            PAGES2,
            PAGE_A,
            PAGE_B,
            "<< /Type /Outlines /First 6 0 R /Last 6 0 R /Count 1 >>",
            "<< /Title (Only) /Parent 5 0 R /Next 5 0 R >>",
        ]);
        let titles: Vec<_> = doc.outline().into_iter().map(|i| i.title).collect();
        assert_eq!(titles, ["Only"], "root back-edge yields no spurious item");
    }

    #[test]
    fn uri_action_captured() {
        let doc = open(&[
            "<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R >>",
            PAGES2,
            PAGE_A,
            PAGE_B,
            "<< /Type /Outlines /First 6 0 R /Last 6 0 R /Count 1 >>",
            "<< /Title (Website) /Parent 5 0 R /A << /S /URI /URI (https://example.com) >> >>",
        ]);
        let outline = doc.outline();
        assert_eq!(outline[0].uri.as_deref(), Some("https://example.com"));
        assert!(outline[0].dest.is_none());
    }

    #[test]
    fn goto_action_dest_resolved() {
        let doc = open(&[
            "<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R >>",
            PAGES2,
            PAGE_A,
            PAGE_B,
            "<< /Type /Outlines /First 6 0 R /Last 6 0 R /Count 1 >>",
            "<< /Title (Go) /Parent 5 0 R /A << /S /GoTo /D [3 0 R /XYZ null 700 null] >> >>",
        ]);
        let dest = doc.outline()[0].dest.clone().expect("dest");
        assert_eq!(dest.page, Some(0));
        assert_eq!(
            dest.view,
            DestView::Xyz {
                left: None,
                top: Some(700.0),
                zoom: None,
            }
        );
    }

    #[test]
    fn gotor_remote_file_name_captured() {
        // A GoToR action records the destination *file* as the item's uri.
        let doc = open(&[
            "<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R >>",
            PAGES2,
            PAGE_A,
            PAGE_B,
            "<< /Type /Outlines /First 6 0 R /Last 6 0 R /Count 1 >>",
            "<< /Title (Manual) /Parent 5 0 R /A << /S /GoToR /F (manual.pdf) >> >>",
        ]);
        let item = &doc.outline()[0];
        assert_eq!(item.uri.as_deref(), Some("manual.pdf"));
        assert!(item.dest.is_none());
    }

    #[test]
    fn gotor_filespec_prefers_uf() {
        // A /F file-specification dictionary: /UF (Unicode) wins over /F.
        let doc = open(&[
            "<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R >>",
            PAGES2,
            PAGE_A,
            PAGE_B,
            "<< /Type /Outlines /First 6 0 R /Last 6 0 R /Count 1 >>",
            "<< /Title (Doc) /Parent 5 0 R /A << /S /GoToR /F << /F (legacy.txt) /UF (unicode.txt) >> >> >>",
        ]);
        assert_eq!(doc.outline()[0].uri.as_deref(), Some("unicode.txt"));
    }

    #[test]
    fn gotor_utf16be_filename_decoded() {
        // A bare /F carrying a UTF-16BE BOM decodes BOM-aware (consistent with
        // the filespec path), not as raw Latin-1. <FEFF 0066 0069> = "fi".
        let doc = open(&[
            "<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R >>",
            PAGES2,
            PAGE_A,
            PAGE_B,
            "<< /Type /Outlines /First 6 0 R /Last 6 0 R /Count 1 >>",
            "<< /Title (Doc) /Parent 5 0 R /A << /S /GoToR /F <FEFF00660069> >> >>",
        ]);
        assert_eq!(doc.outline()[0].uri.as_deref(), Some("fi"));
    }

    #[test]
    fn named_dest_via_legacy_root_dests() {
        // Outline item naming a destination registered in the legacy /Root /Dests
        // dict — resolved through the once-collected named-destination map.
        let doc = open(&[
            "<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R /Dests 7 0 R >>",
            PAGES2,
            PAGE_A,
            PAGE_B,
            "<< /Type /Outlines /First 6 0 R /Last 6 0 R /Count 1 >>",
            "<< /Title (Legacy) /Parent 5 0 R /Dest (intro) >>",
            "<< /intro [4 0 R /Fit] >>",
        ]);
        assert_eq!(doc.outline()[0].dest.as_ref().unwrap().page, Some(1));
    }

    #[test]
    fn many_items_share_named_dest_resolution() {
        // Several bookmarks name the same (and a missing) destination; resolution
        // goes through the once-collected name map, not a per-item tree walk.
        let doc = open(&[
            "<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R /Names << /Dests 9 0 R >> >>",
            PAGES2,
            PAGE_A,
            PAGE_B,
            "<< /Type /Outlines /First 6 0 R /Last 8 0 R /Count 3 >>",
            "<< /Title (A) /Parent 5 0 R /Next 7 0 R /Dest (sec) >>",
            "<< /Title (B) /Parent 5 0 R /Prev 6 0 R /Next 8 0 R /Dest (sec) >>",
            "<< /Title (C) /Parent 5 0 R /Prev 7 0 R /Dest (missing) >>",
            "<< /Names [ (sec) [4 0 R /Fit] ] >>",
        ]);
        let out = doc.outline();
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].dest.as_ref().unwrap().page, Some(1));
        assert_eq!(out[1].dest.as_ref().unwrap().page, Some(1));
        assert!(out[2].dest.is_none(), "an unknown name resolves to no dest");
    }

    #[test]
    fn named_dest_in_outline_resolves() {
        let doc = open(&[
            "<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R /Names << /Dests 7 0 R >> >>",
            PAGES2,
            PAGE_A,
            PAGE_B,
            "<< /Type /Outlines /First 6 0 R /Last 6 0 R /Count 1 >>",
            "<< /Title (By name) /Parent 5 0 R /Dest (sec1) >>",
            "<< /Names [ (sec1) [4 0 R /Fit] ] >>",
        ]);
        let dest = doc.outline()[0].dest.clone().expect("dest");
        assert_eq!(dest.page, Some(1));
    }

    #[test]
    fn sibling_cycle_terminates() {
        // /Next points back to the first item; the visited guard must stop it.
        let doc = open(&[
            "<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R >>",
            PAGES2,
            PAGE_A,
            PAGE_B,
            "<< /Type /Outlines /First 6 0 R /Last 7 0 R /Count 2 >>",
            "<< /Title (A) /Parent 5 0 R /Next 7 0 R >>",
            "<< /Title (B) /Parent 5 0 R /Next 6 0 R >>", // cycle back to A
        ]);
        let titles: Vec<_> = doc.outline().into_iter().map(|i| i.title).collect();
        assert_eq!(titles, ["A", "B"]); // each visited once, no hang
    }

    #[test]
    fn first_pointing_to_self_terminates() {
        // An item whose /First is itself: child recursion must not loop.
        let doc = open(&[
            "<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R >>",
            PAGES2,
            PAGE_A,
            PAGE_B,
            "<< /Type /Outlines /First 6 0 R /Last 6 0 R /Count 1 >>",
            "<< /Title (Self) /Parent 5 0 R /First 6 0 R >>",
        ]);
        let outline = doc.outline();
        assert_eq!(outline.len(), 1);
        assert_eq!(outline[0].title, "Self");
        assert!(
            outline[0].children.is_empty(),
            "self-child cut by visited set"
        );
    }

    #[test]
    fn outline_with_limits_prevents_bloated_first_subtree_from_starving_siblings() {
        // Repro from issue #256: bookmark 1 has a pathological subtree of 500
        // destinationless children (wide + nested), followed by valid top-level
        // bookmark 2 pointing to page 1.
        let mut objects: Vec<String> = vec![
            "<< /Type /Catalog /Pages 2 0 R /Outlines 5 0 R >>".into(),
            PAGES2.into(),
            PAGE_A.into(),
            PAGE_B.into(),
            "<< /Type /Outlines /First 6 0 R /Last 7 0 R /Count 2 >>".into(),
            // 6: Bookmark 1 with a huge child list starting at 8 0 R
            "<< /Title (Bloated) /Parent 5 0 R /Next 7 0 R /First 8 0 R /Count 500 >>".into(),
            // 7: Bookmark 2 with valid destination on page 1 and 1 child at 508 0 R
            "<< /Title (Valid Chapter 2) /Parent 5 0 R /Prev 6 0 R /Dest [4 0 R /Fit] /First 508 0 R /Count 1 >>".into(),
        ];
        // Objects 8..=507: 500 destinationless children under Bookmark 1.
        // Child 0 (obj 8) also has a deep nested chain starting at obj 509..=518.
        for i in 0..500usize {
            let obj_num = 8 + i;
            let next = if i + 1 < 500 {
                format!(" /Next {} 0 R", obj_num + 1)
            } else {
                String::new()
            };
            let first = if i == 0 {
                " /First 509 0 R /Count 10"
            } else {
                ""
            };
            objects.push(format!(
                "<< /Title (Noise {i}) /Parent 6 0 R{next}{first} >>"
            ));
        }
        // 508: child of Bookmark 2
        objects.push("<< /Title (Section 2.1) /Parent 7 0 R /Dest [3 0 R /Fit] >>".into());
        // 509..=518: 10-level deep chain under Noise 0
        for level in 0..10usize {
            let obj_num = 509 + level;
            let parent = if level == 0 { 8 } else { obj_num - 1 };
            let first = if level + 1 < 10 {
                format!(" /First {} 0 R /Count 1", obj_num + 1)
            } else {
                String::new()
            };
            objects.push(format!(
                "<< /Title (Deep {level}) /Parent {parent} 0 R{first} >>"
            ));
        }
        let refs: Vec<&str> = objects.iter().map(String::as_str).collect();
        let doc = open(&refs);

        // Tight limits: max_depth 2, max_items 20, max_siblings 5.
        let bounded = doc
            .outline_with_limits(super::OutlineLimits {
                max_depth: 2,
                max_items: 20,
                max_siblings: 5,
            })
            .expect("outline_with_limits");
        assert_eq!(bounded.len(), 2);
        assert_eq!(bounded[0].title, "Bloated");
        assert_eq!(bounded[0].children.len(), 5, "capped by max_siblings");
        // Depth 2 is allowed (Deep 0 is depth 2); depth 3 (Deep 1) is pruned.
        assert_eq!(bounded[0].children[0].children.len(), 1);
        assert_eq!(bounded[0].children[0].children[0].title, "Deep 0");
        assert!(bounded[0].children[0].children[0].children.is_empty());

        // Bookmark 2 and its child survived despite Bookmark 1's 500 children!
        assert_eq!(bounded[1].title, "Valid Chapter 2");
        assert_eq!(bounded[1].dest.as_ref().unwrap().page, Some(1));
        assert_eq!(bounded[1].children.len(), 1);
        assert_eq!(bounded[1].children[0].title, "Section 2.1");

        // Top-level only (max_depth: 0)
        let top_only = doc
            .outline_with_limits(super::OutlineLimits {
                max_depth: 0,
                max_items: 100,
                max_siblings: 100,
            })
            .expect("top_only");
        assert_eq!(top_only.len(), 2);
        assert!(top_only[0].children.is_empty());
        assert!(top_only[1].children.is_empty());

        // Even when max_items == 2, BFS returns BOTH top-level siblings!
        let two_items = doc
            .outline_with_limits(super::OutlineLimits {
                max_depth: 5,
                max_items: 2,
                max_siblings: 100,
            })
            .expect("two_items");
        assert_eq!(
            two_items
                .iter()
                .map(|i| i.title.as_str())
                .collect::<Vec<_>>(),
            ["Bloated", "Valid Chapter 2"]
        );
        assert!(two_items[0].children.is_empty());
        assert!(two_items[1].children.is_empty());

        // Zero item or sibling cap returns empty immediately.
        assert!(doc
            .outline_with_limits(super::OutlineLimits {
                max_depth: 5,
                max_items: 0,
                max_siblings: 10,
            })
            .unwrap()
            .is_empty());
        assert!(doc
            .outline_with_limits(super::OutlineLimits {
                max_depth: 5,
                max_items: 10,
                max_siblings: 0,
            })
            .unwrap()
            .is_empty());
    }
}
