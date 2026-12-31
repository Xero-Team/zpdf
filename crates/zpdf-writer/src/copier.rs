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

use crate::{invalid_data, IncrementalWriter};

const MAX_DEST_STEPS: usize = 4096;
const MAX_ACTION_DEPTH: usize = 64;
const MAX_EXCLUDED_ACTION_EXPANSIONS: usize = 256;

/// Source-page boundary enforced during page extraction and selective append.
#[derive(Debug, Clone)]
struct PageFilter {
    /// Keyed by both page-tree IDs and the objects they resolve to. Store
    /// ordinary references here too, since checking an alias bypasses the
    /// parser's resolved-object cache.
    classes: HashMap<ObjectId, PageRefKind>,
    /// Indirect /Next arrays share one filtered copy per selection. An empty
    /// result removes the key from each action referencing the array.
    next_arrays: HashMap<ObjectId, Option<ObjectId>>,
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
        source: &PdfFile,
        selected_pages: impl IntoIterator<Item = ObjectId>,
        tree_nodes: impl IntoIterator<Item = ObjectId>,
    ) {
        let mut classes = HashMap::new();
        // Preserve the raw /Kids ID used to reserve each destination page.
        // A direct selection takes precedence over an alias of the same leaf.
        for id in selected_pages {
            let kind = PageRefKind::SelectedPage(id);
            classes.insert(id, kind);
            if let Some((target, _)) = resolve_alias(source, id) {
                classes.entry(target).or_insert(kind);
            }
        }
        for id in tree_nodes {
            if classes.contains_key(&id) {
                continue;
            }
            classes.insert(id, PageRefKind::ExcludedPage);
            if let Some((target, _)) = resolve_alias(source, id) {
                classes.entry(target).or_insert(PageRefKind::ExcludedPage);
            }
        }
        self.page_filter = Some(PageFilter {
            classes,
            next_arrays: HashMap::new(),
        });
    }

    /// The page tree identifies leaves even if /Type is missing or invalid.
    /// Use /Type only to catch orphaned page dictionaries outside that tree.
    fn classify_page_ref(&mut self, source: &PdfFile, id: ObjectId) -> PageRefKind {
        let Some(filter) = self.page_filter.as_mut() else {
            return PageRefKind::Normal;
        };
        if let Some(&kind) = filter.classes.get(&id) {
            return kind;
        }
        let kind = match resolve_alias(source, id) {
            Some((target, PdfObject::Dict(dict))) => {
                *filter.classes.entry(target).or_insert_with(|| {
                    if is_page_or_pages_type(source, &dict) {
                        PageRefKind::ExcludedPage
                    } else {
                        PageRefKind::Normal
                    }
                })
            }
            _ => PageRefKind::Normal,
        };
        filter.classes.insert(id, kind);
        kind
    }

    /// Whether `id` resolves to an unselected source page or page-tree node
    /// that must not be copied into the destination.
    pub(crate) fn is_excluded_page(&mut self, source: &PdfFile, id: ObjectId) -> bool {
        matches!(
            self.classify_page_ref(source, id),
            PageRefKind::ExcludedPage
        )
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PageRefKind {
    Normal,
    SelectedPage(ObjectId),
    ExcludedPage,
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

fn is_navigation_dict(source: &PdfFile, dict: &PdfDict) -> bool {
    if resolve_name_value(source, dict.get("Subtype")).as_deref() == Some("Link") {
        return true;
    }
    // Outline items have a parent and a text string title. A resource
    // dictionary can legally contain keys called /Title and /Parent too.
    dict.get_ref("Parent").is_ok()
        && match dict.get("Title") {
            Some(PdfObject::String(_)) => true,
            Some(PdfObject::Ref(id)) => matches!(
                source.resolve_shared(*id).ok().as_deref(),
                Some(PdfObject::String(_))
            ),
            _ => false,
        }
}

fn is_action_dict(source: &PdfFile, dict: &PdfDict) -> bool {
    dict.get("S").is_some()
        || resolve_name_value(source, dict.get("Type")).as_deref() == Some("Action")
}

#[cfg(test)]
std::thread_local!(static ALIAS_PROBES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) });

fn resolve_alias(source: &PdfFile, mut id: ObjectId) -> Option<(ObjectId, PdfObject)> {
    #[cfg(test)]
    ALIAS_PROBES.set(ALIAS_PROBES.get() + 1);
    let mut seen = HashSet::new();
    loop {
        match source.resolve_unfollowed(id).ok()? {
            PdfObject::Ref(next) if seen.insert(id) => id = next,
            PdfObject::Ref(_) => return None,
            obj => return Some((id, obj)),
        }
    }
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
    let mut visited_refs = HashSet::new();
    let mut current = obj.clone();
    for _ in 0..MAX_DEST_STEPS {
        match current {
            PdfObject::Name(n) => {
                return classify_named_dest(source, n.as_str().as_bytes(), id_map);
            }
            PdfObject::String(s) => {
                return classify_named_dest(source, s.as_bytes(), id_map);
            }
            PdfObject::Array(arr) => {
                return if explicit_dest_targets_excluded(source, &arr, id_map) {
                    LocalDestOutcome::Excluded
                } else {
                    LocalDestOutcome::KeepOriginal
                };
            }
            PdfObject::Dict(d) => match d.get("D").cloned() {
                Some(inner) => current = inner,
                None => return LocalDestOutcome::KeepOriginal,
            },
            PdfObject::Ref(id) => {
                if !visited_refs.insert(id) {
                    return LocalDestOutcome::KeepOriginal;
                }
                match source.resolve_unfollowed(id) {
                    Ok(next) => current = next,
                    Err(_) => return LocalDestOutcome::KeepOriginal,
                }
            }
            _ => return LocalDestOutcome::KeepOriginal,
        }
    }
    LocalDestOutcome::KeepOriginal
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

fn explicit_dest_targets_selected(
    source: &PdfFile,
    arr: &[PdfObject],
    id_map: &mut ObjectIdMap,
) -> bool {
    matches!(
        arr.first(),
        Some(PdfObject::Ref(page_id))
            if matches!(
                id_map.classify_page_ref(source, *page_id),
                PageRefKind::SelectedPage(_)
            )
    )
}

fn classify_outline_dest(
    source: &PdfFile,
    obj: &PdfObject,
    id_map: &mut ObjectIdMap,
) -> LocalDestOutcome {
    let mut visited_refs = HashSet::new();
    let mut current = obj.clone();
    for _ in 0..MAX_DEST_STEPS {
        match current {
            PdfObject::Name(n) => {
                return classify_outline_named_dest(source, n.as_str().as_bytes(), id_map);
            }
            PdfObject::String(s) => {
                return classify_outline_named_dest(source, s.as_bytes(), id_map);
            }
            PdfObject::Array(arr) => {
                return if explicit_dest_targets_selected(source, &arr, id_map) {
                    LocalDestOutcome::KeepOriginal
                } else {
                    LocalDestOutcome::Excluded
                };
            }
            PdfObject::Dict(d) => match d.get("D").cloned() {
                Some(inner) => current = inner,
                None => return LocalDestOutcome::Excluded,
            },
            PdfObject::Ref(id) => {
                if !visited_refs.insert(id) {
                    return LocalDestOutcome::Excluded;
                }
                match source.resolve_unfollowed(id) {
                    Ok(next) => current = next,
                    Err(_) => return LocalDestOutcome::Excluded,
                }
            }
            _ => return LocalDestOutcome::Excluded,
        }
    }
    LocalDestOutcome::Excluded
}

fn classify_outline_named_dest(
    source: &PdfFile,
    name: &[u8],
    id_map: &mut ObjectIdMap,
) -> LocalDestOutcome {
    let Some(names) = id_map.named_dests.as_ref() else {
        return LocalDestOutcome::Excluded;
    };
    let Some(resolved) = names.get(name).cloned() else {
        return LocalDestOutcome::Excluded;
    };
    if let PdfObject::Array(arr) = &resolved {
        if explicit_dest_targets_selected(source, arr, id_map) {
            return LocalDestOutcome::Replace(resolved);
        }
    }
    LocalDestOutcome::Excluded
}

fn outline_action_dict_is_usable(
    source: &PdfFile,
    action_obj: &PdfObject,
    id_map: &mut ObjectIdMap,
) -> bool {
    let dict_arc;
    let dict = match action_obj {
        PdfObject::Dict(d) => d,
        PdfObject::Ref(id) => {
            let Ok(resolved) = source.resolve_shared(*id) else {
                return false;
            };
            dict_arc = resolved;
            match dict_arc.as_ref() {
                PdfObject::Dict(d) => d,
                _ => return false,
            }
        }
        _ => return false,
    };
    if resolve_name_value(source, dict.get("S")).as_deref() == Some("GoTo") {
        return dict.get("D").is_some_and(|d| {
            !matches!(
                classify_outline_dest(source, d, id_map),
                LocalDestOutcome::Excluded
            )
        });
    }
    is_action_dict(source, dict)
}

/// Whether an outline item dictionary carries a surviving navigation target
/// (a `/Dest` resolving to a selected page, or an `/A` action whose `/GoTo`
/// targets a selected page or survives via a non-`/GoTo` / promoted `/Next`
/// action).
pub(crate) fn outline_has_surviving_target(
    source: &PdfFile,
    item_id: ObjectId,
    dict: &PdfDict,
    id_map: &mut ObjectIdMap,
) -> Result<bool> {
    if let Some(dest) = dict.get("Dest") {
        if !matches!(
            classify_outline_dest(source, dest, id_map),
            LocalDestOutcome::Excluded
        ) {
            return Ok(true);
        }
    }
    if let Some(action) = dict.get("A") {
        let mut active_guards = HashSet::from([item_id]);
        let mut budget = MAX_EXCLUDED_ACTION_EXPANSIONS;
        match sanitize_single_action(source, action, id_map, &mut active_guards, &mut budget, 0)? {
            ActionOutcome::Pruned => {}
            ActionOutcome::Replace(_) => return Ok(true),
            ActionOutcome::KeepOriginal => {
                if outline_action_dict_is_usable(source, action, id_map) {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

/// Remap a single outline item dictionary for page extraction.
///
/// Structural outline links (`/Parent`, `/Prev`, `/Next`, `/First`, `/Last`,
/// `/Count`) and `/SE` (structure element references) are stripped at the top
/// level only so nested `/A` action `/Next` chains remain intact. `/Dest` is
/// unconditionally treated as a local destination (even when `/Parent` is
/// absent in a malformed source), and excluded or unresolvable `/Dest` / `/A`
/// entries are omitted so ancestor items remain valid headings without dead
/// targets.
pub(crate) fn remap_outline_item(
    item_id: ObjectId,
    dict: &PdfDict,
    source_file: &PdfFile,
    writer: &mut IncrementalWriter,
    id_map: &mut ObjectIdMap,
) -> Result<PdfDict> {
    let mut out = PdfDict::new();
    let mut active_guards = HashSet::from([item_id]);
    let mut work = Vec::new();

    for (k, v) in &dict.0 {
        let key = k.as_str();
        if matches!(
            key,
            "Parent" | "Prev" | "Next" | "First" | "Last" | "Count" | "SE"
        ) {
            continue;
        }

        if key == "Dest" {
            match classify_outline_dest(source_file, v, id_map) {
                LocalDestOutcome::Excluded => continue,
                LocalDestOutcome::Replace(replacement) => {
                    out.insert(
                        k.clone(),
                        remap(
                            &replacement,
                            source_file,
                            writer,
                            id_map,
                            &[],
                            &mut active_guards,
                            &mut work,
                        )?,
                    );
                    continue;
                }
                LocalDestOutcome::KeepOriginal => {}
            }
        }

        if key == "A" && id_map.page_filter.is_some() {
            let mut budget = MAX_EXCLUDED_ACTION_EXPANSIONS;
            match sanitize_single_action(
                source_file,
                v,
                id_map,
                &mut active_guards,
                &mut budget,
                0,
            )? {
                ActionOutcome::Pruned => continue,
                ActionOutcome::Replace(sequence) => {
                    let action = remap_action_sequence(
                        sequence,
                        source_file,
                        writer,
                        id_map,
                        &[],
                        &mut active_guards,
                        &mut work,
                    )?;
                    out.insert(k.clone(), action);
                    continue;
                }
                ActionOutcome::KeepOriginal => {
                    if !outline_action_dict_is_usable(source_file, v, id_map) {
                        continue;
                    }
                }
            }
        }

        if let PdfObject::Ref(r) = v {
            match id_map.classify_page_ref(source_file, *r) {
                PageRefKind::ExcludedPage => continue,
                PageRefKind::SelectedPage(target) => {
                    let dest = queue_object(target, writer, id_map, &mut work)?;
                    out.insert(k.clone(), PdfObject::Ref(dest));
                    continue;
                }
                PageRefKind::Normal => {}
            }
        }

        out.insert(
            k.clone(),
            remap(
                v,
                source_file,
                writer,
                id_map,
                &[],
                &mut active_guards,
                &mut work,
            )?,
        );
    }

    drain_work(&mut work, source_file, writer, id_map, &[])?;
    Ok(out)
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

fn push_guards(active: &mut HashSet<ObjectId>, ids: &[ObjectId]) -> Vec<ObjectId> {
    let mut added = Vec::new();
    for &id in ids {
        if active.insert(id) {
            added.push(id);
        }
    }
    added
}

fn pop_guards(active: &mut HashSet<ObjectId>, added: Vec<ObjectId>) {
    for id in added {
        active.remove(&id);
    }
}

enum ActionOutcome {
    KeepOriginal,
    Replace(ActionSequence),
    Pruned,
}

/// Source actions replacing one /A or /AA entry. Keep siblings separate
/// until the promoted head's own descendants have been remapped.
struct ActionSequence {
    actions: Vec<PdfObject>,
    guards: Vec<ObjectId>,
    budget: usize,
}

fn sanitize_single_action(
    source: &PdfFile,
    obj: &PdfObject,
    id_map: &mut ObjectIdMap,
    active_guards: &mut HashSet<ObjectId>,
    budget: &mut usize,
    depth: usize,
) -> Result<ActionOutcome> {
    let dict_arc;
    let (dict, pushed_id) = match obj {
        PdfObject::Dict(d) => (d, None),
        PdfObject::Ref(id) => {
            if active_guards.contains(id) {
                return Ok(ActionOutcome::Pruned);
            }
            let Ok(resolved) = source.resolve_shared(*id) else {
                return Ok(ActionOutcome::KeepOriginal);
            };
            dict_arc = resolved;
            match dict_arc.as_ref() {
                PdfObject::Dict(d) => (d, Some(*id)),
                _ => return Ok(ActionOutcome::KeepOriginal),
            }
        }
        _ => return Ok(ActionOutcome::KeepOriginal),
    };

    if !is_excluded_goto_action(source, dict, id_map) {
        return Ok(ActionOutcome::KeepOriginal);
    }

    let Some(next) = dict.get("Next") else {
        return Ok(ActionOutcome::Pruned);
    };
    if depth >= MAX_ACTION_DEPTH || *budget == 0 {
        return Err(invalid_data("action /Next chain exceeds expansion limit").into());
    }
    *budget -= 1;

    let mut guards = Vec::new();
    if let Some(id) = pushed_id {
        active_guards.insert(id);
        guards.push(id);
    }
    let result = collect_surviving_next(
        source,
        next,
        id_map,
        active_guards,
        budget,
        depth + 1,
        &mut guards,
    );
    if let Some(id) = pushed_id {
        active_guards.remove(&id);
    }
    let actions = result?;
    Ok(if actions.is_empty() {
        ActionOutcome::Pruned
    } else {
        ActionOutcome::Replace(ActionSequence {
            actions,
            guards,
            budget: *budget,
        })
    })
}

fn collect_surviving_next(
    source: &PdfFile,
    next_val: &PdfObject,
    id_map: &mut ObjectIdMap,
    active_guards: &mut HashSet<ObjectId>,
    budget: &mut usize,
    depth: usize,
    guards: &mut Vec<ObjectId>,
) -> Result<Vec<PdfObject>> {
    // Array references are also graph edges. Guard an array during pruning
    // and retain its ID for remapping direct actions inside that array.
    let resolved;
    let (items, array_id) = match next_val {
        PdfObject::Array(items) => (items.as_slice(), None),
        PdfObject::Ref(id) => {
            if active_guards.contains(id) {
                return Ok(Vec::new());
            }
            resolved = source.resolve_shared(*id).ok();
            if let Some(PdfObject::Array(items)) = resolved.as_deref() {
                active_guards.insert(*id);
                guards.push(*id);
                (items.as_slice(), Some(*id))
            } else {
                (std::slice::from_ref(next_val), None)
            }
        }
        _ => (std::slice::from_ref(next_val), None),
    };
    let mut out = Vec::with_capacity(items.len());
    let result = items.iter().try_for_each(|item| {
        collect_surviving_action_into(
            source,
            item,
            id_map,
            active_guards,
            budget,
            depth,
            guards,
            &mut out,
        )
    });
    if let Some(id) = array_id {
        active_guards.remove(&id);
    }
    result?;
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn collect_surviving_action_into(
    source: &PdfFile,
    obj: &PdfObject,
    id_map: &mut ObjectIdMap,
    active_guards: &mut HashSet<ObjectId>,
    budget: &mut usize,
    depth: usize,
    guards: &mut Vec<ObjectId>,
    out: &mut Vec<PdfObject>,
) -> Result<()> {
    match obj {
        PdfObject::Dict(dict) => {
            if !is_excluded_goto_action(source, dict, id_map) {
                out.push(obj.clone());
            } else if let Some(next) = dict.get("Next") {
                if depth >= MAX_ACTION_DEPTH || *budget == 0 {
                    return Err(invalid_data("action /Next chain exceeds expansion limit").into());
                }
                *budget -= 1;
                out.extend(collect_surviving_next(
                    source,
                    next,
                    id_map,
                    active_guards,
                    budget,
                    depth + 1,
                    guards,
                )?);
            }
        }
        PdfObject::Ref(id) => {
            if active_guards.contains(id) {
                return Ok(());
            }
            let Ok(resolved) = source.resolve_shared(*id) else {
                out.push(obj.clone());
                return Ok(());
            };
            let PdfObject::Dict(dict) = resolved.as_ref() else {
                out.push(obj.clone());
                return Ok(());
            };
            if !is_excluded_goto_action(source, dict, id_map) {
                out.push(obj.clone());
            } else if let Some(next) = dict.get("Next") {
                if depth >= MAX_ACTION_DEPTH || *budget == 0 {
                    return Err(invalid_data("action /Next chain exceeds expansion limit").into());
                }
                *budget -= 1;
                active_guards.insert(*id);
                guards.push(*id);
                let next_items = collect_surviving_next(
                    source,
                    next,
                    id_map,
                    active_guards,
                    budget,
                    depth + 1,
                    guards,
                );
                active_guards.remove(id);
                out.extend(next_items?);
            }
        }
        _ => out.push(obj.clone()),
    }
    Ok(())
}

/// A single-action slot needs one head. Attach additional siblings after
/// remapping the head's original /Next chain under its own cycle guard.
fn remap_action_sequence(
    sequence: ActionSequence,
    source: &PdfFile,
    writer: &mut IncrementalWriter,
    id_map: &mut ObjectIdMap,
    skip_keys: &[&str],
    active: &mut HashSet<ObjectId>,
    work: &mut Vec<CopyJob>,
) -> Result<PdfObject> {
    let ActionSequence {
        actions,
        guards,
        mut budget,
    } = sequence;
    let mut actions = actions.into_iter();
    let head = actions.next().expect("nonempty replacement");
    let outer = push_guards(active, &guards);
    let head_dict = if actions.len() == 0 || skip_keys.contains(&"Next") {
        None
    } else {
        match &head {
            PdfObject::Dict(d) => Some((d.clone(), None)),
            PdfObject::Ref(id) => source
                .resolve_shared(*id)
                .ok()
                .and_then(|obj| obj.as_dict().ok().cloned())
                .map(|d| (d, Some(*id))),
            _ => None,
        }
    };
    let Some((mut dict, head_id)) = head_dict else {
        let result = remap(&head, source, writer, id_map, skip_keys, active, work);
        pop_guards(active, outer);
        return result;
    };

    let head_added = head_id.filter(|id| active.insert(*id));
    let existing = dict.0.remove("Next");
    let mut mapped = remap_dict(&dict, source, writer, id_map, skip_keys, active, work)?;
    let mut next = Vec::new();
    if let Some(existing) = existing {
        let mut guards = Vec::new();
        let children = collect_surviving_next(
            source,
            &existing,
            id_map,
            active,
            &mut budget,
            1,
            &mut guards,
        )?;
        let added = push_guards(active, &guards);
        for child in children {
            next.push(remap(
                &child, source, writer, id_map, skip_keys, active, work,
            )?);
        }
        pop_guards(active, added);
    }
    if let Some(id) = head_added {
        active.remove(&id);
    }
    // A sibling can legitimately invoke the very same indirect action again.
    for sibling in actions {
        next.push(remap(
            &sibling, source, writer, id_map, skip_keys, active, work,
        )?);
    }
    pop_guards(active, outer);
    let value = if next.len() == 1 {
        next.pop().unwrap()
    } else {
        PdfObject::Array(next)
    };
    mapped.insert(PdfName::new("Next"), value);
    Ok(PdfObject::Dict(mapped))
}

enum AaOutcome {
    KeepOriginal,
    Replace {
        entries: Vec<(PdfName, ActionSequence)>,
        aa_id: Option<ObjectId>,
    },
    PrunedEmpty,
}

fn sanitize_aa_dict(
    source: &PdfFile,
    aa_obj: &PdfObject,
    id_map: &mut ObjectIdMap,
    active_guards: &mut HashSet<ObjectId>,
) -> Result<AaOutcome> {
    let dict_arc;
    let (dict, aa_id) = match aa_obj {
        PdfObject::Dict(d) => (d, None),
        PdfObject::Ref(id) => {
            if active_guards.contains(id) {
                return Ok(AaOutcome::PrunedEmpty);
            }
            let Ok(resolved) = source.resolve_shared(*id) else {
                return Ok(AaOutcome::KeepOriginal);
            };
            dict_arc = resolved;
            match dict_arc.as_ref() {
                PdfObject::Dict(d) => (d, Some(*id)),
                _ => return Ok(AaOutcome::KeepOriginal),
            }
        }
        _ => return Ok(AaOutcome::KeepOriginal),
    };

    let added = aa_id
        .filter(|id| active_guards.insert(*id))
        .into_iter()
        .collect::<Vec<_>>();
    let mut changed = false;
    let mut entries = Vec::with_capacity(dict.0.len());
    for (k, v) in &dict.0 {
        let mut budget = MAX_EXCLUDED_ACTION_EXPANSIONS;
        let outcome = sanitize_single_action(source, v, id_map, active_guards, &mut budget, 0);
        match outcome {
            Ok(ActionOutcome::Pruned) => changed = true,
            Ok(ActionOutcome::Replace(replacement)) => {
                changed = true;
                entries.push((k.clone(), replacement));
            }
            Ok(ActionOutcome::KeepOriginal) => {
                entries.push((
                    k.clone(),
                    ActionSequence {
                        actions: vec![v.clone()],
                        guards: Vec::new(),
                        budget,
                    },
                ));
            }
            Err(e) => {
                pop_guards(active_guards, added);
                return Err(e);
            }
        }
    }
    pop_guards(active_guards, added);

    if !changed {
        Ok(AaOutcome::KeepOriginal)
    } else if entries.is_empty() {
        Ok(AaOutcome::PrunedEmpty)
    } else {
        Ok(AaOutcome::Replace { entries, aa_id })
    }
}

/// Whether `annot_obj` is a `/Subtype /Link` annotation whose destination or
/// actions targeted excluded pages and leave no surviving navigation target.
pub(crate) fn should_drop_link_annotation(
    source: &PdfFile,
    annot_obj: &PdfObject,
    id_map: &mut ObjectIdMap,
) -> Result<bool> {
    if id_map.page_filter.is_none() {
        return Ok(false);
    }
    let dict_arc;
    let (dict, current_id) = match annot_obj {
        PdfObject::Dict(d) => (d, None),
        PdfObject::Ref(id) => {
            let Ok(resolved) = source.resolve_shared(*id) else {
                return Ok(false);
            };
            dict_arc = resolved;
            match dict_arc.as_ref() {
                PdfObject::Dict(d) => (d, Some(*id)),
                _ => return Ok(false),
            }
        }
        _ => return Ok(false),
    };
    if resolve_name_value(source, dict.get("Subtype")).as_deref() != Some("Link") {
        return Ok(false);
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

    let mut active_guards = HashSet::new();
    if let Some(id) = current_id {
        active_guards.insert(id);
    }

    if let Some(action) = dict.get("A") {
        let mut budget = MAX_EXCLUDED_ACTION_EXPANSIONS;
        match sanitize_single_action(source, action, id_map, &mut active_guards, &mut budget, 0)? {
            ActionOutcome::Pruned => pruned_any = true,
            ActionOutcome::KeepOriginal | ActionOutcome::Replace(_) => {
                has_surviving_target = true;
            }
        }
    }

    if let Some(aa) = dict.get("AA") {
        match sanitize_aa_dict(source, aa, id_map, &mut active_guards)? {
            AaOutcome::PrunedEmpty => pruned_any = true,
            AaOutcome::KeepOriginal | AaOutcome::Replace { .. } => {
                has_surviving_target = true;
            }
        }
    }

    Ok(pruned_any && !has_surviving_target)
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
    let mut work = vec![CopyJob::Source(source_id)];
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
    let mut work = Vec::new();
    let mut active_guards: HashSet<ObjectId> = HashSet::new();
    let remapped = remap(
        obj,
        source_file,
        writer,
        id_map,
        skip_keys,
        &mut active_guards,
        &mut work,
    )?;
    drain_work(&mut work, source_file, writer, id_map, skip_keys)?;
    Ok(remapped)
}

enum CopyJob {
    Source(ObjectId),
    /// A pruned array is a different use of the source object from a plain
    /// array reference elsewhere in the document.
    NextArray {
        dest: ObjectId,
        items: Vec<PdfObject>,
        guards: Vec<ObjectId>,
    },
}

/// Copy queued source objects (and everything they newly reference) until the
/// work-list is empty.
fn drain_work(
    work: &mut Vec<CopyJob>,
    source_file: &PdfFile,
    writer: &mut IncrementalWriter,
    id_map: &mut ObjectIdMap,
    skip_keys: &[&str],
) -> Result<()> {
    while let Some(job) = work.pop() {
        let (dest, obj, mut active_guards) = match job {
            CopyJob::Source(src_id) => (
                id_map
                    .get(src_id)
                    .expect("work-list entries are always reserved"),
                source_file.resolve(src_id)?,
                HashSet::from([src_id]),
            ),
            CopyJob::NextArray {
                dest,
                items,
                guards,
            } => (dest, PdfObject::Array(items), guards.into_iter().collect()),
        };
        let remapped = remap(
            &obj,
            source_file,
            writer,
            id_map,
            skip_keys,
            &mut active_guards,
            work,
        )?;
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

fn queue_object(
    id: ObjectId,
    writer: &mut IncrementalWriter,
    id_map: &mut ObjectIdMap,
    work: &mut Vec<CopyJob>,
) -> Result<ObjectId> {
    if let Some(dest) = id_map.get(id) {
        return Ok(dest);
    }
    let dest = reserve(writer, id, id_map)?;
    work.push(CopyJob::Source(id));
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
    active_guards: &mut HashSet<ObjectId>,
    work: &mut Vec<CopyJob>,
) -> Result<PdfObject> {
    Ok(match obj {
        PdfObject::Ref(r) => match id_map.classify_page_ref(source_file, *r) {
            PageRefKind::ExcludedPage => PdfObject::Null,
            PageRefKind::SelectedPage(target) => {
                PdfObject::Ref(queue_object(target, writer, id_map, work)?)
            }
            PageRefKind::Normal => PdfObject::Ref(queue_object(*r, writer, id_map, work)?),
        },
        PdfObject::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for elem in arr {
                out.push(remap(
                    elem,
                    source_file,
                    writer,
                    id_map,
                    skip_keys,
                    active_guards,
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
            active_guards,
            work,
        )?),
        PdfObject::Stream(stream) => PdfObject::Stream(PdfStream {
            dict: remap_dict(
                &stream.dict,
                source_file,
                writer,
                id_map,
                skip_keys,
                active_guards,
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

/// Keep indirect arrays on the work list. Each array is filtered once, and
/// remapping a direct member cannot recursively inline the same array.
fn remap_next(
    value: &PdfObject,
    source: &PdfFile,
    writer: &mut IncrementalWriter,
    id_map: &mut ObjectIdMap,
    skip_keys: &[&str],
    active: &mut HashSet<ObjectId>,
    work: &mut Vec<CopyJob>,
) -> Result<Option<PdfObject>> {
    let array = if let PdfObject::Ref(id) = value {
        if active.contains(id) {
            return Ok(None);
        }
        if let Some(dest) = id_map
            .page_filter
            .as_ref()
            .and_then(|f| f.next_arrays.get(id))
        {
            return Ok(dest.map(PdfObject::Ref));
        }
        source
            .resolve_shared(*id)
            .ok()
            .filter(|obj| matches!(obj.as_ref(), PdfObject::Array(_)))
            .map(|obj| (*id, obj))
    } else {
        None
    };
    let mut budget = MAX_EXCLUDED_ACTION_EXPANSIONS;
    let mut guards = Vec::new();
    let mut surviving =
        collect_surviving_next(source, value, id_map, active, &mut budget, 0, &mut guards)?;
    if let Some((id, original)) = array {
        let dest = if surviving.is_empty() {
            None
        } else if original.as_array()? == surviving {
            Some(queue_object(id, writer, id_map, work)?)
        } else {
            let dest = writer.reserve_object_number()?;
            work.push(CopyJob::NextArray {
                dest,
                items: surviving,
                guards,
            });
            Some(dest)
        };
        if let Some(filter) = &mut id_map.page_filter {
            filter.next_arrays.insert(id, dest);
        }
        return Ok(dest.map(PdfObject::Ref));
    }
    let replacement = match surviving.len() {
        0 => return Ok(None),
        1 => surviving.pop().unwrap(),
        _ => PdfObject::Array(surviving),
    };
    let added = push_guards(active, &guards);
    let remapped = remap(
        &replacement,
        source,
        writer,
        id_map,
        skip_keys,
        active,
        work,
    );
    pop_guards(active, added);
    remapped.map(Some)
}

fn remap_dict(
    dict: &PdfDict,
    source_file: &PdfFile,
    writer: &mut IncrementalWriter,
    id_map: &mut ObjectIdMap,
    skip_keys: &[&str],
    active_guards: &mut HashSet<ObjectId>,
    work: &mut Vec<CopyJob>,
) -> Result<PdfDict> {
    let mut out = PdfDict::new();
    let is_goto = resolve_name_value(source_file, dict.get("S")).as_deref() == Some("GoTo");
    let is_action = is_action_dict(source_file, dict);

    for (k, v) in &dict.0 {
        let key = k.as_str();
        if skip_keys.contains(&key) {
            continue;
        }

        // /Dest is also a legal resource name. Only links and outline items
        // use it as a destination. /D is local only for /GoTo actions.
        if (key == "Dest" && is_navigation_dict(source_file, dict)) || (key == "D" && is_goto) {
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
                            active_guards,
                            work,
                        )?,
                    );
                    continue;
                }
                LocalDestOutcome::KeepOriginal => {}
            }
        }

        // Action entry (/A): prune /GoTo actions targeting excluded pages,
        // promoting any surviving /Next actions while keeping cycle guards active.
        if key == "A" && id_map.page_filter.is_some() {
            let mut budget = MAX_EXCLUDED_ACTION_EXPANSIONS;
            match sanitize_single_action(source_file, v, id_map, active_guards, &mut budget, 0)? {
                ActionOutcome::Pruned => continue,
                ActionOutcome::Replace(sequence) => {
                    let action = remap_action_sequence(
                        sequence,
                        source_file,
                        writer,
                        id_map,
                        skip_keys,
                        active_guards,
                        work,
                    )?;
                    out.insert(k.clone(), action);
                    continue;
                }
                ActionOutcome::KeepOriginal => {}
            }
        }

        // Additional-actions dictionary (/AA): prune trigger entries whose
        // actions target excluded pages, keeping cycle guards active across
        // inline replacements.
        if key == "AA" && id_map.page_filter.is_some() {
            match sanitize_aa_dict(source_file, v, id_map, active_guards)? {
                AaOutcome::PrunedEmpty => continue,
                AaOutcome::Replace { entries, aa_id } => {
                    let aa_added = aa_id
                        .filter(|id| active_guards.insert(*id))
                        .into_iter()
                        .collect::<Vec<_>>();
                    let mut aa_out = PdfDict::new();
                    for (key, sequence) in entries {
                        let action = remap_action_sequence(
                            sequence,
                            source_file,
                            writer,
                            id_map,
                            skip_keys,
                            active_guards,
                            work,
                        )?;
                        aa_out.insert(key, action);
                    }
                    pop_guards(active_guards, aa_added);
                    out.insert(k.clone(), PdfObject::Dict(aa_out));
                    continue;
                }
                AaOutcome::KeepOriginal => {}
            }
        }

        // Action chain (/Next on an action dict, never outline sibling /Next).
        if key == "Next" && is_action && id_map.page_filter.is_some() {
            if let Some(next) = remap_next(
                v,
                source_file,
                writer,
                id_map,
                skip_keys,
                active_guards,
                work,
            )? {
                out.insert(k.clone(), next);
            }
            continue;
        }

        // Hard guard: never follow or retain a direct reference to an excluded
        // page or page-tree node (e.g. /P, /Pg, or custom dictionary entries),
        // and map selected-page aliases straight to the selected page ID.
        if let PdfObject::Ref(r) = v {
            match id_map.classify_page_ref(source_file, *r) {
                PageRefKind::ExcludedPage => continue,
                PageRefKind::SelectedPage(target) => {
                    let dest = queue_object(target, writer, id_map, work)?;
                    out.insert(k.clone(), PdfObject::Ref(dest));
                    continue;
                }
                PageRefKind::Normal => {}
            }
        }

        out.insert(
            k.clone(),
            remap(
                v,
                source_file,
                writer,
                id_map,
                skip_keys,
                active_guards,
                work,
            )?,
        );
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file_with_object(obj: PdfObject) -> (PdfFile, ObjectId) {
        let base = crate::DocumentBuilder::new()
            .with_allow_empty(true)
            .build()
            .unwrap();
        let mut writer = IncrementalWriter::new(base).unwrap();
        let (num, _) = writer.add_object(&obj);
        let mut out = std::io::Cursor::new(Vec::new());
        writer.write(&mut out).unwrap();
        (PdfFile::parse(out.into_inner()).unwrap(), ObjectId(num, 0))
    }

    #[test]
    fn shared_resource_classification_is_cached_for_the_selection() {
        let (file, id) = file_with_object(PdfObject::Dict(PdfDict::new()));
        let mut map = ObjectIdMap::new();
        map.set_page_filter(&file, [], []);
        ALIAS_PROBES.set(0);
        for _ in 0..10 {
            assert!(matches!(
                map.classify_page_ref(&file, id),
                PageRefKind::Normal
            ));
        }
        assert_eq!(ALIAS_PROBES.get(), 1);
    }

    #[test]
    fn active_next_array_is_not_expanded_again() {
        let (file, id) = file_with_object(PdfObject::Array(vec![PdfObject::Dict(PdfDict::new())]));
        let mut active = HashSet::from([id]);
        let mut budget = MAX_EXCLUDED_ACTION_EXPANSIONS;
        let surviving = collect_surviving_next(
            &file,
            &PdfObject::Ref(id),
            &mut ObjectIdMap::new(),
            &mut active,
            &mut budget,
            0,
            &mut Vec::new(),
        )
        .unwrap();
        assert!(surviving.is_empty());
        assert!(active.contains(&id));
    }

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
