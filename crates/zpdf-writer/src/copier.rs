//! Deep copy of object graphs between PDF documents with renumbering.
//!
//! The copier is the primitive behind document merging: it walks the object
//! graph reachable from a source object (in another parsed [`PdfFile`]),
//! assigns each visited object a fresh number in the destination writer, and
//! rewrites all indirect references through that mapping.
//!
//! Cycles (e.g. page ↔ parent) are handled by reserving the destination
//! number **before** the object body is remapped, so a back-reference simply
//! resolves to the already-reserved number. Traversal is an explicit
//! work-list, not call recursion, so deep reference chains cannot overflow
//! the stack.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use zpdf_core::{ObjectId, PdfDict, PdfName, PdfObject, PdfStream, Result};
use zpdf_parser::PdfFile;

use crate::IncrementalWriter;

const MAX_DEST_DEPTH: usize = 32;
const MAX_ACTION_DEPTH: usize = 64;
const MAX_ACTION_VISITS: usize = 256;

/// Source-page boundary enforced during page extraction and selective append.
#[derive(Debug, Clone)]
struct PageFilter {
    /// Source page objects explicitly selected for copying.
    selected_pages: HashSet<ObjectId>,
    /// Source page objects and interior `/Pages` nodes that must never be
    /// copied, plus any orphaned `/Type /Page` or `/Type /Pages` objects
    /// discovered during traversal.
    excluded_pages: HashSet<ObjectId>,
}

/// Mapping from source-document object IDs to destination object IDs,
/// built up while copying. Reusable across multiple [`copy_object_graph`]
/// calls against the same (source, destination) pair so shared resources
/// (fonts, images) are copied once.
#[derive(Debug, Default, Clone)]
pub struct ObjectIdMap {
    mapping: HashMap<ObjectId, ObjectId>,
    named_dests: Option<Arc<HashMap<Vec<u8>, PdfObject>>>,
    page_filter: Option<PageFilter>,
}

impl ObjectIdMap {
    pub fn new() -> Self {
        Self::default()
    }

    /// The destination ID a source object was copied to, if it has been.
    pub fn get(&self, source: ObjectId) -> Option<ObjectId> {
        self.mapping.get(&source).copied()
    }

    /// Number of objects copied so far.
    pub fn len(&self) -> usize {
        self.mapping.len()
    }

    pub fn is_empty(&self) -> bool {
        self.mapping.is_empty()
    }

    /// Restrict object-graph traversal so only `selected_pages` may be copied
    /// as page objects. Any unselected page, interior `/Pages` node, or
    /// orphaned `/Type /Page` object is blocked and links/actions targeting it
    /// are pruned.
    pub(crate) fn set_page_filter(
        &mut self,
        selected_pages: HashSet<ObjectId>,
        excluded_pages: HashSet<ObjectId>,
    ) {
        self.page_filter = Some(PageFilter {
            selected_pages,
            excluded_pages,
        });
    }

    /// Whether `id` resolves to an unselected source page or page-tree node
    /// that must not be copied into the destination.
    pub(crate) fn is_excluded_page(&mut self, source: &PdfFile, id: ObjectId) -> bool {
        let Some(filter) = self.page_filter.as_mut() else {
            return false;
        };
        if filter.selected_pages.contains(&id) {
            return false;
        }
        if filter.excluded_pages.contains(&id) {
            return true;
        }
        let Ok(obj) = source.resolve_shared(id) else {
            return false;
        };
        let PdfObject::Dict(dict) = obj.as_ref() else {
            return false;
        };
        if is_page_or_pages_type(source, dict) {
            if let Some(target) = follow_alias_id(source, id) {
                if filter.selected_pages.contains(&target) {
                    return false;
                }
            }
            filter.excluded_pages.insert(id);
            return true;
        }
        // A typeless dict could be reached via an indirect alias chain
        // pointing at a typeless excluded page in the source page tree.
        if dict.get("Type").is_none() && !filter.excluded_pages.is_empty() {
            if let Some(target) = follow_alias_id(source, id) {
                if filter.excluded_pages.contains(&target) {
                    filter.excluded_pages.insert(id);
                    return true;
                }
            }
        }
        false
    }

    /// Normalize local named destinations before detaching pages from their
    /// catalog (ISO 32000-1, 12.3.2.3). Explicit destinations avoid collisions
    /// with an identically named destination in the receiving document.
    pub(crate) fn prepare_named_dests(&mut self, source: &PdfFile, pages: &[ObjectId]) {
        let names = zpdf_document::destinations::collect_named_dests(source);
        let mut resolved = HashMap::new();
        for (name, value) in &names {
            if let Some(dest) = resolve_named_target(source, &names, pages, value) {
                resolved.insert(name.clone(), dest);
            }
        }
        self.named_dests = Some(Arc::new(resolved));
    }
}

fn resolve_name_value(source: &PdfFile, obj: Option<&PdfObject>) -> Option<String> {
    match obj? {
        PdfObject::Name(n) => Some(n.as_str().to_owned()),
        PdfObject::Ref(id) => match source.resolve_shared(*id).ok()?.as_ref() {
            PdfObject::Name(n) => Some(n.as_str().to_owned()),
            _ => None,
        },
        _ => None,
    }
}

fn is_page_or_pages_type(source: &PdfFile, dict: &PdfDict) -> bool {
    matches!(
        resolve_name_value(source, dict.get("Type")).as_deref(),
        Some("Page" | "Pages")
    )
}

fn is_action_dict(source: &PdfFile, dict: &PdfDict) -> bool {
    dict.get("S").is_some()
        || resolve_name_value(source, dict.get("Type")).as_deref() == Some("Action")
}

fn follow_alias_id(source: &PdfFile, mut id: ObjectId) -> Option<ObjectId> {
    for _ in 0..MAX_DEST_DEPTH {
        match source.resolve_unfollowed(id).ok()? {
            PdfObject::Ref(next) => id = next,
            _ => return Some(id),
        }
    }
    None
}

enum LocalDestOutcome {
    KeepOriginal,
    Replace(PdfObject),
    Excluded,
}

fn classify_local_dest(
    source: &PdfFile,
    obj: &PdfObject,
    id_map: &mut ObjectIdMap,
) -> LocalDestOutcome {
    classify_local_dest_depth(source, obj, id_map, 0)
}

fn classify_local_dest_depth(
    source: &PdfFile,
    obj: &PdfObject,
    id_map: &mut ObjectIdMap,
    depth: usize,
) -> LocalDestOutcome {
    if depth > MAX_DEST_DEPTH {
        return LocalDestOutcome::KeepOriginal;
    }
    match obj {
        PdfObject::Name(n) => classify_named_dest(source, n.as_str().as_bytes(), id_map),
        PdfObject::String(s) => classify_named_dest(source, s.as_bytes(), id_map),
        PdfObject::Array(arr) => {
            if explicit_dest_targets_excluded(source, arr, id_map) {
                LocalDestOutcome::Excluded
            } else {
                LocalDestOutcome::KeepOriginal
            }
        }
        PdfObject::Dict(d) => match d.get("D") {
            Some(inner) => classify_local_dest_depth(source, inner, id_map, depth + 1),
            None => LocalDestOutcome::KeepOriginal,
        },
        PdfObject::Ref(id) => {
            let Ok(resolved) = source.resolve_shared(*id) else {
                return LocalDestOutcome::KeepOriginal;
            };
            classify_local_dest_depth(source, resolved.as_ref(), id_map, depth + 1)
        }
        _ => LocalDestOutcome::KeepOriginal,
    }
}

fn classify_named_dest(
    source: &PdfFile,
    name: &[u8],
    id_map: &mut ObjectIdMap,
) -> LocalDestOutcome {
    let Some(names) = id_map.named_dests.as_ref() else {
        return LocalDestOutcome::KeepOriginal;
    };
    let Some(resolved) = names.get(name).cloned() else {
        // An invalid source destination must not accidentally bind to a
        // same-named destination in the receiving catalog.
        return LocalDestOutcome::Replace(PdfObject::Null);
    };
    if let PdfObject::Array(arr) = &resolved {
        if explicit_dest_targets_excluded(source, arr, id_map) {
            return LocalDestOutcome::Excluded;
        }
    }
    LocalDestOutcome::Replace(resolved)
}

fn explicit_dest_targets_excluded(
    source: &PdfFile,
    arr: &[PdfObject],
    id_map: &mut ObjectIdMap,
) -> bool {
    matches!(arr.first(), Some(PdfObject::Ref(page_id)) if id_map.is_excluded_page(source, *page_id))
}

fn is_excluded_goto_action(source: &PdfFile, dict: &PdfDict, id_map: &mut ObjectIdMap) -> bool {
    if resolve_name_value(source, dict.get("S")).as_deref() != Some("GoTo") {
        return false;
    }
    dict.get("D").is_some_and(|d| {
        matches!(
            classify_local_dest(source, d, id_map),
            LocalDestOutcome::Excluded
        )
    })
}

enum ActionOutcome {
    KeepOriginal,
    Replace(PdfObject),
    Pruned,
}

fn sanitize_single_action(
    source: &PdfFile,
    obj: &PdfObject,
    id_map: &mut ObjectIdMap,
    visited: &mut HashSet<ObjectId>,
    budget: &mut usize,
    depth: usize,
) -> ActionOutcome {
    if depth > MAX_ACTION_DEPTH || *budget == 0 {
        return ActionOutcome::KeepOriginal;
    }
    *budget -= 1;

    let dict_arc;
    let (dict, pushed_id) = match obj {
        PdfObject::Dict(d) => (d, None),
        PdfObject::Ref(id) => {
            if visited.contains(id) {
                return ActionOutcome::Pruned;
            }
            let Ok(resolved) = source.resolve_shared(*id) else {
                return ActionOutcome::KeepOriginal;
            };
            dict_arc = resolved;
            match dict_arc.as_ref() {
                PdfObject::Dict(d) => (d, Some(*id)),
                _ => return ActionOutcome::KeepOriginal,
            }
        }
        _ => return ActionOutcome::KeepOriginal,
    };

    if !is_excluded_goto_action(source, dict, id_map) {
        return ActionOutcome::KeepOriginal;
    }

    let Some(next) = dict.get("Next") else {
        return ActionOutcome::Pruned;
    };

    if let Some(id) = pushed_id {
        visited.insert(id);
    }
    let mut surviving = collect_surviving_next(source, next, id_map, visited, budget, depth + 1);
    let outcome = match surviving.len() {
        0 => ActionOutcome::Pruned,
        1 => ActionOutcome::Replace(surviving.pop().unwrap()),
        _ => {
            let head = surviving.remove(0);
            ActionOutcome::Replace(promote_action_with_tail(
                source,
                head,
                surviving,
                id_map,
                visited,
                budget,
                depth + 1,
            ))
        }
    };
    if let Some(id) = pushed_id {
        visited.remove(&id);
    }
    outcome
}

fn collect_surviving_next(
    source: &PdfFile,
    next_val: &PdfObject,
    id_map: &mut ObjectIdMap,
    visited: &mut HashSet<ObjectId>,
    budget: &mut usize,
    depth: usize,
) -> Vec<PdfObject> {
    if depth > MAX_ACTION_DEPTH || *budget == 0 {
        return Vec::new();
    }
    match next_val {
        PdfObject::Array(items) => {
            let mut out = Vec::new();
            for item in items {
                collect_surviving_action_into(
                    source,
                    item,
                    id_map,
                    visited,
                    budget,
                    depth + 1,
                    &mut out,
                );
            }
            out
        }
        PdfObject::Ref(id) => {
            if let Ok(resolved) = source.resolve_shared(*id) {
                if let PdfObject::Array(items) = resolved.as_ref() {
                    let mut out = Vec::new();
                    for item in items {
                        collect_surviving_action_into(
                            source,
                            item,
                            id_map,
                            visited,
                            budget,
                            depth + 1,
                            &mut out,
                        );
                    }
                    return out;
                }
            }
            let mut out = Vec::new();
            collect_surviving_action_into(
                source,
                next_val,
                id_map,
                visited,
                budget,
                depth + 1,
                &mut out,
            );
            out
        }
        other => {
            let mut out = Vec::new();
            collect_surviving_action_into(
                source,
                other,
                id_map,
                visited,
                budget,
                depth + 1,
                &mut out,
            );
            out
        }
    }
}

fn collect_surviving_action_into(
    source: &PdfFile,
    obj: &PdfObject,
    id_map: &mut ObjectIdMap,
    visited: &mut HashSet<ObjectId>,
    budget: &mut usize,
    depth: usize,
    out: &mut Vec<PdfObject>,
) {
    if depth > MAX_ACTION_DEPTH || *budget == 0 {
        return;
    }
    *budget -= 1;
    match obj {
        PdfObject::Dict(dict) => {
            if !is_excluded_goto_action(source, dict, id_map) {
                out.push(obj.clone());
            } else if let Some(next) = dict.get("Next") {
                out.extend(collect_surviving_next(
                    source,
                    next,
                    id_map,
                    visited,
                    budget,
                    depth + 1,
                ));
            }
        }
        PdfObject::Ref(id) => {
            if visited.contains(id) {
                return;
            }
            let Ok(resolved) = source.resolve_shared(*id) else {
                out.push(obj.clone());
                return;
            };
            let PdfObject::Dict(dict) = resolved.as_ref() else {
                out.push(obj.clone());
                return;
            };
            if !is_excluded_goto_action(source, dict, id_map) {
                out.push(obj.clone());
            } else if let Some(next) = dict.get("Next") {
                visited.insert(*id);
                out.extend(collect_surviving_next(
                    source,
                    next,
                    id_map,
                    visited,
                    budget,
                    depth + 1,
                ));
                visited.remove(id);
            }
        }
        _ => out.push(obj.clone()),
    }
}

/// Promote the first surviving `/Next` action to head a single-action entry
/// (such as `/A` or an `/AA` trigger) and append the remaining surviving
/// actions to its `/Next`.
fn promote_action_with_tail(
    source: &PdfFile,
    head: PdfObject,
    tail: Vec<PdfObject>,
    id_map: &mut ObjectIdMap,
    visited: &mut HashSet<ObjectId>,
    budget: &mut usize,
    depth: usize,
) -> PdfObject {
    let (mut dict, head_id) = match &head {
        PdfObject::Dict(d) => (d.clone(), None),
        PdfObject::Ref(id) => match source.resolve_shared(*id).ok().as_deref() {
            Some(PdfObject::Dict(d)) => (d.clone(), Some(*id)),
            _ => return head,
        },
        _ => return head,
    };

    let mut next_items = Vec::new();
    if let Some(existing) = dict.get("Next").cloned() {
        if let Some(id) = head_id {
            visited.insert(id);
        }
        next_items.extend(collect_surviving_next(
            source,
            &existing,
            id_map,
            visited,
            budget,
            depth + 1,
        ));
        if let Some(id) = head_id {
            visited.remove(&id);
        }
    }
    next_items.extend(tail);
    if next_items.is_empty() {
        dict.0.remove(&PdfName::new("Next"));
    } else if next_items.len() == 1 {
        dict.insert(PdfName::new("Next"), next_items.pop().unwrap());
    } else {
        dict.insert(PdfName::new("Next"), PdfObject::Array(next_items));
    }
    PdfObject::Dict(dict)
}

enum AaOutcome {
    KeepOriginal,
    Replace(PdfDict),
    PrunedEmpty,
}

fn sanitize_aa_dict(
    source: &PdfFile,
    aa_obj: &PdfObject,
    id_map: &mut ObjectIdMap,
    current_id: Option<ObjectId>,
) -> AaOutcome {
    let dict_arc;
    let dict = match aa_obj {
        PdfObject::Dict(d) => d,
        PdfObject::Ref(id) => {
            let Ok(resolved) = source.resolve_shared(*id) else {
                return AaOutcome::KeepOriginal;
            };
            dict_arc = resolved;
            match dict_arc.as_ref() {
                PdfObject::Dict(d) => d,
                _ => return AaOutcome::KeepOriginal,
            }
        }
        _ => return AaOutcome::KeepOriginal,
    };

    let mut changed = false;
    let mut out = PdfDict::new();
    for (k, v) in &dict.0 {
        let mut visited = HashSet::new();
        if let Some(id) = current_id {
            visited.insert(id);
        }
        let mut budget = MAX_ACTION_VISITS;
        match sanitize_single_action(source, v, id_map, &mut visited, &mut budget, 0) {
            ActionOutcome::Pruned => changed = true,
            ActionOutcome::Replace(replacement) => {
                changed = true;
                out.insert(k.clone(), replacement);
            }
            ActionOutcome::KeepOriginal => {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    if !changed {
        AaOutcome::KeepOriginal
    } else if out.0.is_empty() {
        AaOutcome::PrunedEmpty
    } else {
        AaOutcome::Replace(out)
    }
}

/// Whether `annot_obj` is a `/Subtype /Link` annotation whose destination or
/// actions targeted excluded pages and leave no surviving navigation target.
pub(crate) fn should_drop_link_annotation(
    source: &PdfFile,
    annot_obj: &PdfObject,
    id_map: &mut ObjectIdMap,
) -> bool {
    if id_map.page_filter.is_none() {
        return false;
    }
    let dict_arc;
    let (dict, current_id) = match annot_obj {
        PdfObject::Dict(d) => (d, None),
        PdfObject::Ref(id) => {
            let Ok(resolved) = source.resolve_shared(*id) else {
                return false;
            };
            dict_arc = resolved;
            match dict_arc.as_ref() {
                PdfObject::Dict(d) => (d, Some(*id)),
                _ => return false,
            }
        }
        _ => return false,
    };
    if resolve_name_value(source, dict.get("Subtype")).as_deref() != Some("Link") {
        return false;
    }

    let mut pruned_any = false;
    let mut has_surviving_target = false;

    if let Some(dest) = dict.get("Dest") {
        match classify_local_dest(source, dest, id_map) {
            LocalDestOutcome::Excluded => pruned_any = true,
            LocalDestOutcome::KeepOriginal | LocalDestOutcome::Replace(_) => {
                has_surviving_target = true;
            }
        }
    }

    if let Some(action) = dict.get("A") {
        let mut visited = HashSet::new();
        if let Some(id) = current_id {
            visited.insert(id);
        }
        let mut budget = MAX_ACTION_VISITS;
        match sanitize_single_action(source, action, id_map, &mut visited, &mut budget, 0) {
            ActionOutcome::Pruned => pruned_any = true,
            ActionOutcome::KeepOriginal | ActionOutcome::Replace(_) => {
                has_surviving_target = true;
            }
        }
    }

    if let Some(aa) = dict.get("AA") {
        match sanitize_aa_dict(source, aa, id_map, current_id) {
            AaOutcome::PrunedEmpty => pruned_any = true,
            AaOutcome::KeepOriginal | AaOutcome::Replace(_) => {
                has_surviving_target = true;
            }
        }
    }

    pruned_any && !has_surviving_target
}

fn resolve_named_target(
    source: &PdfFile,
    names: &HashMap<Vec<u8>, PdfObject>,
    pages: &[ObjectId],
    value: &PdfObject,
) -> Option<PdfObject> {
    let mut current = value.clone();
    // Bounds aliases, reference chains and malformed cycles alike.
    for _ in 0..32 {
        current = match current {
            PdfObject::Array(mut a) if !a.is_empty() => {
                if let PdfObject::Integer(index) = a[0] {
                    let page = pages.get(usize::try_from(index).ok()?)?;
                    a[0] = PdfObject::Ref(*page);
                }
                return Some(PdfObject::Array(a));
            }
            PdfObject::Ref(id) => source.resolve(id).ok()?,
            PdfObject::Dict(d) => d.get("D")?.clone(),
            PdfObject::Name(n) => names.get(n.as_str().as_bytes())?.clone(),
            PdfObject::String(s) => names.get(s.as_bytes())?.clone(),
            _ => return None,
        };
    }
    None
}

/// Copy `source_id` and everything reachable from it out of `source_file`
/// into `writer`, renumbering references. Returns the destination ID of the
/// root. Objects already present in `id_map` are not copied again.
///
/// `skip_keys` names dictionary keys that are **not followed or emitted** on
/// any copied dictionary (e.g. `"Parent"` when copying page subtrees into a
/// different page tree — the caller re-parents afterwards). Pass `&[]` to
/// copy verbatim.
pub fn copy_object_graph(
    source_file: &PdfFile,
    source_id: ObjectId,
    writer: &mut IncrementalWriter,
    id_map: &mut ObjectIdMap,
    skip_keys: &[&str],
) -> Result<ObjectId> {
    if let Some(dest) = id_map.get(source_id) {
        return Ok(dest);
    }

    // Reserve the root's destination number up front, then process the
    // work-list. Every newly-discovered reference reserves its number when
    // first seen, so cyclic graphs terminate.
    let root_dest = reserve(writer, source_id, id_map)?;
    let mut work: Vec<ObjectId> = vec![source_id];
    drain_work(&mut work, source_file, writer, id_map, skip_keys)?;
    Ok(root_dest)
}

/// Remap a **caller-patched** object (e.g. a page dict with inherited
/// attributes materialized) as though it were copied from `source_file`,
/// copying every object it references. The patched object itself is *not*
/// written — the caller stores it (typically via a reserved number).
pub(crate) fn remap_via_copy(
    obj: &PdfObject,
    source_file: &PdfFile,
    writer: &mut IncrementalWriter,
    id_map: &mut ObjectIdMap,
    skip_keys: &[&str],
) -> Result<PdfObject> {
    let mut work: Vec<ObjectId> = Vec::new();
    let remapped = remap(obj, source_file, writer, id_map, skip_keys, None, &mut work)?;
    drain_work(&mut work, source_file, writer, id_map, skip_keys)?;
    Ok(remapped)
}

/// Copy queued source objects (and everything they newly reference) until the
/// work-list is empty.
fn drain_work(
    work: &mut Vec<ObjectId>,
    source_file: &PdfFile,
    writer: &mut IncrementalWriter,
    id_map: &mut ObjectIdMap,
    skip_keys: &[&str],
) -> Result<()> {
    while let Some(src_id) = work.pop() {
        let obj = source_file.resolve(src_id)?;
        let remapped = remap(
            &obj,
            source_file,
            writer,
            id_map,
            skip_keys,
            Some(src_id),
            work,
        )?;
        let dest = id_map
            .get(src_id)
            .expect("work-list entries are always reserved");
        writer.set_reserved_object(dest, remapped);
    }
    Ok(())
}

/// Reserve a fresh destination object number for `source_id` and record it.
pub(crate) fn reserve(
    writer: &mut IncrementalWriter,
    source_id: ObjectId,
    id_map: &mut ObjectIdMap,
) -> Result<ObjectId> {
    let dest = writer.reserve_object_number()?;
    id_map.mapping.insert(source_id, dest);
    Ok(dest)
}

/// Structurally rewrite `obj`: replace each `Ref` with its destination ref,
/// reserving numbers (and queueing the referenced object) for refs seen for
/// the first time. Streams keep their raw (still-encoded) data.
fn remap(
    obj: &PdfObject,
    source_file: &PdfFile,
    writer: &mut IncrementalWriter,
    id_map: &mut ObjectIdMap,
    skip_keys: &[&str],
    current_id: Option<ObjectId>,
    work: &mut Vec<ObjectId>,
) -> Result<PdfObject> {
    Ok(match obj {
        PdfObject::Ref(r) => {
            if id_map.is_excluded_page(source_file, *r) {
                return Ok(PdfObject::Null);
            }
            let dest = match id_map.get(*r) {
                Some(d) => d,
                None => {
                    let d = reserve(writer, *r, id_map)?;
                    work.push(*r);
                    d
                }
            };
            PdfObject::Ref(dest)
        }
        PdfObject::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for elem in arr {
                out.push(remap(
                    elem,
                    source_file,
                    writer,
                    id_map,
                    skip_keys,
                    None,
                    work,
                )?);
            }
            PdfObject::Array(out)
        }
        PdfObject::Dict(dict) => PdfObject::Dict(remap_dict(
            dict,
            source_file,
            writer,
            id_map,
            skip_keys,
            current_id,
            work,
        )?),
        PdfObject::Stream(stream) => PdfObject::Stream(PdfStream {
            dict: remap_dict(
                &stream.dict,
                source_file,
                writer,
                id_map,
                skip_keys,
                current_id,
                work,
            )?,
            // Imported objects must not keep an entire source PDF alive after
            // append/extract returns. Already-independent payloads remain shared.
            data: stream.data.to_detached(),
        }),
        // Scalars carry no references.
        other => other.clone(),
    })
}

fn remap_dict(
    dict: &PdfDict,
    source_file: &PdfFile,
    writer: &mut IncrementalWriter,
    id_map: &mut ObjectIdMap,
    skip_keys: &[&str],
    current_id: Option<ObjectId>,
    work: &mut Vec<ObjectId>,
) -> Result<PdfDict> {
    let mut out = PdfDict::new();
    let is_goto = resolve_name_value(source_file, dict.get("S")).as_deref() == Some("GoTo");
    let is_action = is_action_dict(source_file, dict);

    for (k, v) in &dict.0 {
        let key = k.as_str();
        if skip_keys.contains(&key) {
            continue;
        }

        // Local destination: /Dest on any dict, or /D on a /GoTo action.
        if key == "Dest" || (key == "D" && is_goto) {
            match classify_local_dest(source_file, v, id_map) {
                LocalDestOutcome::Excluded => continue,
                LocalDestOutcome::Replace(replacement) => {
                    out.insert(
                        k.clone(),
                        remap(
                            &replacement,
                            source_file,
                            writer,
                            id_map,
                            skip_keys,
                            None,
                            work,
                        )?,
                    );
                    continue;
                }
                LocalDestOutcome::KeepOriginal => {}
            }
        }

        // Action entry (/A): prune /GoTo actions targeting excluded pages,
        // promoting any surviving /Next actions.
        if key == "A" && id_map.page_filter.is_some() {
            let mut visited = HashSet::new();
            if let Some(id) = current_id {
                visited.insert(id);
            }
            let mut budget = MAX_ACTION_VISITS;
            match sanitize_single_action(source_file, v, id_map, &mut visited, &mut budget, 0) {
                ActionOutcome::Pruned => continue,
                ActionOutcome::Replace(replacement) => {
                    out.insert(
                        k.clone(),
                        remap(
                            &replacement,
                            source_file,
                            writer,
                            id_map,
                            skip_keys,
                            None,
                            work,
                        )?,
                    );
                    continue;
                }
                ActionOutcome::KeepOriginal => {}
            }
        }

        // Additional-actions dictionary (/AA): prune trigger entries whose
        // actions target excluded pages.
        if key == "AA" && id_map.page_filter.is_some() {
            match sanitize_aa_dict(source_file, v, id_map, current_id) {
                AaOutcome::PrunedEmpty => continue,
                AaOutcome::Replace(replacement) => {
                    out.insert(
                        k.clone(),
                        PdfObject::Dict(remap_dict(
                            &replacement,
                            source_file,
                            writer,
                            id_map,
                            skip_keys,
                            None,
                            work,
                        )?),
                    );
                    continue;
                }
                AaOutcome::KeepOriginal => {}
            }
        }

        // Action chain (/Next on an action dict, never outline sibling /Next).
        if key == "Next" && is_action && id_map.page_filter.is_some() {
            let mut visited = HashSet::new();
            if let Some(id) = current_id {
                visited.insert(id);
            }
            let mut budget = MAX_ACTION_VISITS;
            let surviving =
                collect_surviving_next(source_file, v, id_map, &mut visited, &mut budget, 0);
            match surviving.len() {
                0 => continue,
                1 => {
                    out.insert(
                        k.clone(),
                        remap(
                            &surviving[0],
                            source_file,
                            writer,
                            id_map,
                            skip_keys,
                            None,
                            work,
                        )?,
                    );
                    continue;
                }
                _ => {
                    let mut arr = Vec::with_capacity(surviving.len());
                    for elem in &surviving {
                        arr.push(remap(
                            elem,
                            source_file,
                            writer,
                            id_map,
                            skip_keys,
                            None,
                            work,
                        )?);
                    }
                    out.insert(k.clone(), PdfObject::Array(arr));
                    continue;
                }
            }
        }

        // Hard guard: never follow or retain a direct reference to an excluded
        // page or page-tree node (e.g. /P, /Pg, or custom dictionary entries).
        if let PdfObject::Ref(r) = v {
            if id_map.is_excluded_page(source_file, *r) {
                continue;
            }
        }

        out.insert(
            k.clone(),
            remap(v, source_file, writer, id_map, skip_keys, None, work)?,
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_id_map_basics() {
        let mut map = ObjectIdMap::new();
        assert!(map.get(ObjectId(1, 0)).is_none());
        assert!(map.is_empty());
        map.mapping.insert(ObjectId(1, 0), ObjectId(5, 0));
        assert_eq!(map.get(ObjectId(1, 0)), Some(ObjectId(5, 0)));
        assert_eq!(map.len(), 1);
    }
}
