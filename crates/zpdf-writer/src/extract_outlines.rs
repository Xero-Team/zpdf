//! Prune and copy the source document's `/Outlines` bookmark tree during page
//! extraction (ISO 32000-1 §12.3.3).
//!
//! Only outline items whose destination/action survives the page selection —
//! plus their ancestor items so the hierarchy stays navigable — are copied into
//! the extracted PDF. Ancestor items whose own target pointed to an excluded
//! page have their dead `/Dest` or `/A` stripped, and `/First`, `/Last`,
//! `/Prev`, `/Next`, `/Parent`, and `/Count` (preserving open/closed state) are
//! rebuilt cleanly.

use std::collections::HashSet;

use zpdf_core::{ObjectId, PdfDict, PdfName, PdfObject, Result};
use zpdf_parser::PdfFile;

use crate::copier::{self, ObjectIdMap};
use crate::{invalid_data, IncrementalWriter};

/// Maximum nesting depth of the outline tree (matches `zpdf-document`).
const MAX_OUTLINE_DEPTH: usize = 64;
/// Global cap on visited source outline items (matches `zpdf-document`).
const MAX_OUTLINE_ITEMS: usize = 65_536;

struct PrunedOutline {
    src_id: ObjectId,
    is_closed: bool,
    visible_descendants: usize,
    children: Vec<PrunedOutline>,
}

/// Copy the surviving subset of `source`'s `/Outlines` tree into `writer`.
/// If `source` has no outline or no items survive pruning, the destination
/// catalog is left without an `/Outlines` entry.
pub(crate) fn copy_selected_outlines(
    writer: &mut IncrementalWriter,
    source: &PdfFile,
    id_map: &mut ObjectIdMap,
) -> Result<()> {
    let Ok(src_root) = source.trailer.get_ref("Root") else {
        return Ok(());
    };
    let Ok(src_catalog_obj) = source.resolve(src_root) else {
        return Ok(());
    };
    let Ok(src_catalog) = src_catalog_obj.as_dict() else {
        return Ok(());
    };
    let Some(outlines_entry) = src_catalog.get("Outlines") else {
        return Ok(());
    };

    let mut visited = HashSet::new();
    let outlines_dict = match outlines_entry {
        PdfObject::Ref(id) => {
            visited.insert(*id);
            match source.resolve(*id) {
                Ok(PdfObject::Dict(d)) => d,
                _ => return Ok(()),
            }
        }
        PdfObject::Dict(d) => d.clone(),
        _ => return Ok(()),
    };

    let Some(PdfObject::Ref(src_first)) = outlines_dict.get("First") else {
        return Ok(());
    };

    let mut remaining = MAX_OUTLINE_ITEMS;
    let roots = collect_siblings(source, *src_first, 0, id_map, &mut visited, &mut remaining)?;
    if roots.is_empty() {
        return Ok(());
    }

    let outlines_id = writer.reserve_object_number()?;
    let (first, last) = emit_siblings(writer, source, id_map, outlines_id, &roots)?;
    let root_visible: usize = roots
        .iter()
        .map(|c| {
            1 + if c.is_closed {
                0
            } else {
                c.visible_descendants
            }
        })
        .sum();
    let root_count =
        i64::try_from(root_visible).map_err(|_| invalid_data("outline count overflow"))?;

    let mut root_dict = PdfDict::new();
    root_dict.insert(
        PdfName::new("Type"),
        PdfObject::Name(PdfName::new("Outlines")),
    );
    root_dict.insert(PdfName::new("First"), PdfObject::Ref(first));
    root_dict.insert(PdfName::new("Last"), PdfObject::Ref(last));
    root_dict.insert(PdfName::new("Count"), PdfObject::Integer(root_count));
    writer.set_reserved_object(outlines_id, PdfObject::Dict(root_dict));

    let catalog_id = writer.catalog_ref();
    let mut catalog = writer.resolve_current(catalog_id)?.as_dict()?.clone();
    catalog.insert(PdfName::new("Outlines"), PdfObject::Ref(outlines_id));
    if id_map.has_uri_action {
        if let Some(base) = uri_base(source, src_catalog) {
            let mut uri = PdfDict::new();
            uri.insert(PdfName::new("Base"), base);
            catalog.insert(PdfName::new("URI"), PdfObject::Dict(uri));
        }
    }
    writer.overwrite_object(catalog_id, PdfObject::Dict(catalog));
    Ok(())
}

/// Preserve the resolution context of relative URI actions (ISO 32000-1
/// §12.6.4.7) without importing unrelated entries from the source catalog.
fn uri_base(source: &PdfFile, catalog: &PdfDict) -> Option<PdfObject> {
    let resolved;
    let uri = match catalog.get("URI")? {
        PdfObject::Dict(dict) => dict,
        PdfObject::Ref(id) => {
            resolved = source.resolve_shared(*id).ok()?;
            resolved.as_dict().ok()?
        }
        _ => return None,
    };
    let base = match uri.get("Base")? {
        PdfObject::Ref(id) => source.resolve(*id).ok()?,
        obj => obj.clone(),
    };
    matches!(base, PdfObject::String(_)).then_some(base)
}

fn resolve_int(source: &PdfFile, obj: Option<&PdfObject>) -> Option<i64> {
    match obj? {
        PdfObject::Integer(n) => Some(*n),
        PdfObject::Ref(id) => match source.resolve_shared(*id).ok()?.as_ref() {
            PdfObject::Integer(n) => Some(*n),
            _ => None,
        },
        _ => None,
    }
}

fn collect_siblings(
    source: &PdfFile,
    first: ObjectId,
    depth: usize,
    id_map: &mut ObjectIdMap,
    visited: &mut HashSet<ObjectId>,
    remaining: &mut usize,
) -> Result<Vec<PrunedOutline>> {
    if depth > MAX_OUTLINE_DEPTH {
        return Ok(Vec::new());
    }
    let mut cur = Some(first);
    let mut out = Vec::new();
    while let Some(id) = cur {
        if *remaining == 0 || !visited.insert(id) {
            break;
        }
        *remaining -= 1;
        let dict = match source.resolve(id) {
            Ok(PdfObject::Dict(d)) => d,
            _ => break,
        };
        let next = match dict.get("Next") {
            Some(PdfObject::Ref(r)) => Some(*r),
            _ => None,
        };
        let first_child = match dict.get("First") {
            Some(PdfObject::Ref(r)) => Some(*r),
            _ => None,
        };

        let children = match first_child {
            Some(fc) if depth < MAX_OUTLINE_DEPTH => {
                collect_siblings(source, fc, depth + 1, id_map, visited, remaining)?
            }
            _ => Vec::new(),
        };

        // /Title is required. Discover parse errors before reserving output
        // IDs, and promote valid descendants of unreadable headings in order.
        if !copier::has_string_title(source, &dict) {
            out.extend(children);
            cur = next;
            continue;
        }
        let has_target = copier::outline_has_surviving_target(source, id, &dict, id_map)?;
        if has_target || !children.is_empty() {
            let is_closed = resolve_int(source, dict.get("Count")).is_some_and(|n| n < 0);
            let visible_descendants: usize = children
                .iter()
                .map(|c| {
                    1 + if c.is_closed {
                        0
                    } else {
                        c.visible_descendants
                    }
                })
                .sum();
            out.push(PrunedOutline {
                src_id: id,
                is_closed,
                visible_descendants,
                children,
            });
        }
        cur = next;
    }
    Ok(out)
}

fn emit_siblings(
    writer: &mut IncrementalWriter,
    source: &PdfFile,
    id_map: &mut ObjectIdMap,
    parent_id: ObjectId,
    nodes: &[PrunedOutline],
) -> Result<(ObjectId, ObjectId)> {
    let mut dest_ids = Vec::with_capacity(nodes.len());
    for _ in nodes {
        dest_ids.push(writer.reserve_object_number()?);
    }

    for (i, node) in nodes.iter().enumerate() {
        let dest_id = dest_ids[i];
        let src_obj = source.resolve(node.src_id)?;
        let src_dict = src_obj.as_dict()?;
        let mut dict = copier::remap_outline_item(node.src_id, src_dict, source, writer, id_map)?;
        dict.insert(PdfName::new("Parent"), PdfObject::Ref(parent_id));
        if i > 0 {
            dict.insert(PdfName::new("Prev"), PdfObject::Ref(dest_ids[i - 1]));
        }
        if i + 1 < dest_ids.len() {
            dict.insert(PdfName::new("Next"), PdfObject::Ref(dest_ids[i + 1]));
        }
        if !node.children.is_empty() {
            let (first_child, last_child) =
                emit_siblings(writer, source, id_map, dest_id, &node.children)?;
            dict.insert(PdfName::new("First"), PdfObject::Ref(first_child));
            dict.insert(PdfName::new("Last"), PdfObject::Ref(last_child));
            let count = i64::try_from(node.visible_descendants)
                .map_err(|_| invalid_data("outline count overflow"))?;
            let signed = if node.is_closed { -count } else { count };
            dict.insert(PdfName::new("Count"), PdfObject::Integer(signed));
        }
        writer.set_reserved_object(dest_id, PdfObject::Dict(dict));
    }

    Ok((dest_ids[0], *dest_ids.last().expect("non-empty siblings")))
}
