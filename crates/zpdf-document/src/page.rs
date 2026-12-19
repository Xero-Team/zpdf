use std::collections::{HashMap, HashSet};

use tracing::warn;
use zpdf_core::{ObjectId, PdfDict, PdfObject, Rect, Result};
use zpdf_parser::PdfFile;

/// Hard cap on page-tree walks (`/Parent` chains and `/Kids` recursion) — far
/// deeper than any sane document, it bounds malformed or adversarial trees in
/// concert with the visited-set cycle checks.
pub(crate) const MAX_PAGE_TREE_DEPTH: usize = 64;

/// L8 Fix: Maximum number of pages to collect from the page tree. Protects
/// against adversarial PDFs with massive /Kids arrays or deeply nested trees
/// that could exhaust memory. Real-world PDFs rarely exceed 100k pages.
pub(crate) const MAX_PAGE_COUNT: usize = 1_000_000;

const MAX_PAGE_CONTENT_STREAMS: usize = 65_536;
const MAX_PAGE_ANNOTATIONS: usize = 65_536;
const MAX_RESOURCE_ENTRIES: usize = 65_536;

/// US Letter, used when a page has no usable `/MediaBox` (missing, degenerate,
/// or non-finite). Matches the fallback mainstream PDF readers apply.
const DEFAULT_MEDIA_BOX: Rect = Rect {
    x0: 0.0,
    y0: 0.0,
    x1: 612.0,
    y1: 792.0,
};

/// A box is usable only if all four corners are finite and it encloses a
/// non-empty area once normalized. Rejects NaN/∞ (which would poison the raster
/// dimension math downstream) and zero/negative-area rectangles.
pub(crate) fn is_usable_box(r: &Rect) -> bool {
    if ![r.x0, r.y0, r.x1, r.y1].iter().all(|v| v.is_finite()) {
        return false;
    }
    let n = r.normalize();
    n.width() > 0.0 && n.height() > 0.0
}

#[derive(Debug)]
pub struct PdfPage {
    pub id: ObjectId,
    pub media_box: Rect,
    pub crop_box: Rect,
    pub rotate: i32,
    /// Size of one default user-space unit in points (1/72 inch). `/UserUnit`
    /// is not inherited. Boxes and editing coordinates remain in user space.
    pub user_unit: f64,
    pub resources: ResourceDict,
    pub contents: Vec<ObjectId>,
    /// Malformed or truncated content references encountered while reading the page.
    pub content_diagnostics: zpdf_core::ProcessingDiagnostics,
    /// Annotation object ids from `/Annots`, parsed but not yet rendered.
    pub annots: Vec<ObjectId>,
    /// PDF 2.0 page-level `/OutputIntents`. Overrides the document-level intents
    /// for this page; empty for pre-2.0 / most documents. Not an inheritable
    /// attribute — read off the leaf page dictionary only.
    pub output_intents: Vec<crate::output_intents::OutputIntent>,
}

#[derive(Debug, Default)]
pub struct ResourceDict {
    pub fonts: HashMap<String, ObjectId>,
    pub xobjects: HashMap<String, ObjectId>,
    pub ext_g_state: HashMap<String, ObjectId>,
    pub ext_g_state_inline: HashMap<String, zpdf_core::PdfDict>,
    pub color_spaces: HashMap<String, ObjectId>,
    /// Colorspace resources whose value is a direct array/name rather than a
    /// reference (common from Quartz and Ghostscript).
    pub color_spaces_inline: HashMap<String, PdfObject>,
    pub patterns: HashMap<String, ObjectId>,
    pub shadings: HashMap<String, ObjectId>,
    pub shadings_inline: HashMap<String, PdfObject>,
    /// /Properties (marked-content property lists, e.g. BDC /OC lookups).
    pub properties: HashMap<String, ObjectId>,
    pub properties_inline: HashMap<String, zpdf_core::PdfDict>,
}

impl PdfPage {
    pub fn from_object(file: &PdfFile, page_id: ObjectId) -> Result<Self> {
        let obj = file.resolve_shared(page_id)?;
        let dict = obj.as_dict()?;

        // MediaBox, CropBox, Rotate and Resources are all inheritable page
        // attributes (PDF 32000-1 Table 31): one guarded walk up /Parent
        // gathers whichever values the leaf doesn't carry itself.
        let inherited = InheritedAttrs::gather(file, dict);

        // /MediaBox is required and inheritable, but real-world files routinely
        // omit it or carry a degenerate/non-finite one. Mainstream readers fall
        // back to US Letter rather than refusing the page; do the same so a
        // single bad page never sinks the whole document.
        let media_box = inherited
            .media_box
            .filter(is_usable_box)
            .unwrap_or(DEFAULT_MEDIA_BOX);
        let crop_box = inherited
            .crop_box
            .filter(is_usable_box)
            .unwrap_or(media_box);
        let rotate = inherited.rotate.unwrap_or(0);
        let unit_val = dict.get("UserUnit").and_then(|obj| match obj {
            PdfObject::Ref(id) => file.resolve_shared(*id).ok()?.as_f64().ok(),
            other => other.as_f64().ok(),
        });
        // ISO 32000-1 Table 30 and Annex C: positive, at most 75,000.
        let user_unit = unit_val
            .filter(|u| u.is_finite() && *u > 0.0 && *u <= 75_000.0)
            .unwrap_or(1.0);
        let resources = inherited.resources.unwrap_or_default();

        let (contents, content_diagnostics) =
            Self::collect_content_refs_and_diagnostics(file, dict.get("Contents"));
        let annots = Self::collect_annot_refs(file, dict.get("Annots"));
        // PDF 2.0 page-level output intents (off the leaf dict, not inherited).
        let output_intents = crate::output_intents::parse_page_output_intents(file, dict);

        Ok(Self {
            id: page_id,
            media_box,
            crop_box,
            rotate,
            user_unit,
            resources,
            contents,
            content_diagnostics,
            annots,
            output_intents,
        })
    }

    /// Collect the page's content-stream object ids from `/Contents`, which may
    /// be: a single stream ref; a direct array of stream refs; or — as some
    /// scanners emit — an indirect ref *to* an array of stream refs (double
    /// indirection). Uses `resolve_shared` once so cached content streams are
    /// never deep-cloned during page open.
    fn collect_content_refs_and_diagnostics(
        file: &PdfFile,
        contents: Option<&PdfObject>,
    ) -> (Vec<ObjectId>, zpdf_core::ProcessingDiagnostics) {
        fn refs_from_array(arr: &[PdfObject]) -> (Vec<ObjectId>, zpdf_core::ProcessingDiagnostics) {
            let mut diag = zpdf_core::ProcessingDiagnostics::default();
            diag.resource_limit_reached = arr.len() > MAX_PAGE_CONTENT_STREAMS;
            if arr.iter().any(|o| !matches!(o, PdfObject::Ref(_))) {
                diag.malformed_content = 1;
            }
            let refs = arr
                .iter()
                .take(MAX_PAGE_CONTENT_STREAMS)
                .filter_map(|o| match o {
                    PdfObject::Ref(r) => Some(*r),
                    _ => None,
                })
                .collect();
            (refs, diag)
        }
        fn malformed_diag() -> zpdf_core::ProcessingDiagnostics {
            let mut diag = zpdf_core::ProcessingDiagnostics::default();
            diag.malformed_content = 1;
            diag
        }
        match contents {
            Some(PdfObject::Array(arr)) => refs_from_array(arr),
            Some(PdfObject::Ref(r)) => match file.resolve_shared(*r) {
                Ok(obj) => match &*obj {
                    // Ref → array of stream refs: flatten it.
                    PdfObject::Array(arr) => refs_from_array(arr),
                    // Ref → a single content stream, nested ref, or null: keep the ref.
                    PdfObject::Stream(_) | PdfObject::Ref(_) | PdfObject::Null => {
                        (vec![*r], zpdf_core::ProcessingDiagnostics::default())
                    }
                    _ => (vec![*r], malformed_diag()),
                },
                // Resolve failure: keep the ref so a later resolve attempt
                // surfaces the real error.
                Err(_) => (vec![*r], zpdf_core::ProcessingDiagnostics::default()),
            },
            Some(PdfObject::Stream(_) | PdfObject::Null) | None => {
                (Vec::new(), zpdf_core::ProcessingDiagnostics::default())
            }
            Some(_) => (Vec::new(), malformed_diag()),
        }
    }

    #[cfg(test)]
    fn collect_content_refs(file: &PdfFile, contents: Option<&PdfObject>) -> Vec<ObjectId> {
        Self::collect_content_refs_and_diagnostics(file, contents).0
    }

    /// Collect annotation object ids from `/Annots` (a direct array or a ref
    /// to an array). Parse-only plumbing: appearance streams are not rendered.
    fn collect_annot_refs(file: &PdfFile, annots: Option<&PdfObject>) -> Vec<ObjectId> {
        fn refs_from_array(arr: &[PdfObject]) -> Vec<ObjectId> {
            arr.iter()
                .take(MAX_PAGE_ANNOTATIONS)
                .filter_map(|o| match o {
                    PdfObject::Ref(r) => Some(*r),
                    _ => None,
                })
                .collect()
        }
        match annots {
            Some(PdfObject::Array(arr)) => refs_from_array(arr),
            Some(PdfObject::Ref(r)) => match file.resolve_shared(*r) {
                Ok(obj) => match &*obj {
                    PdfObject::Array(arr) => refs_from_array(arr),
                    _ => Vec::new(),
                },
                _ => Vec::new(),
            },
            _ => Vec::new(),
        }
    }

    /// Unrotated MediaBox width in physical points, including `/UserUnit`.
    pub fn width(&self) -> f64 {
        self.media_box.width() * self.user_unit
    }

    /// Unrotated MediaBox height in physical points, including `/UserUnit`.
    pub fn height(&self) -> f64 {
        self.media_box.height() * self.user_unit
    }

    /// Effective box in physical points, before page rotation. Use
    /// [`Self::effective_box`] for raw PDF editing/content coordinates.
    pub fn effective_box_points(&self) -> Rect {
        let r = self.effective_box();
        let u = self.user_unit;
        Rect::new(r.x0 * u, r.y0 * u, r.x1 * u, r.y1 * u)
    }

    /// The rectangle the page is rendered into: `/CropBox` intersected with
    /// `/MediaBox`. Per spec a CropBox extending beyond the MediaBox is
    /// clamped to it; an empty or non-overlapping CropBox falls back to the
    /// full MediaBox. Coordinates are in default user space, before UserUnit
    /// scaling and rotation.
    pub fn effective_box(&self) -> Rect {
        let media = self.media_box.normalize();
        let crop = self.crop_box.normalize();
        let inter = Rect::new(
            crop.x0.max(media.x0),
            crop.y0.max(media.y0),
            crop.x1.min(media.x1),
            crop.y1.min(media.y1),
        );
        if inter.x1 > inter.x0 && inter.y1 > inter.y0 {
            inter
        } else {
            media
        }
    }
}

/// Inheritable page attributes (PDF 32000-1 Table 31), filled in leaf-first
/// while walking up the `/Parent` chain with cycle and depth guards.
#[derive(Default)]
struct InheritedAttrs {
    media_box: Option<Rect>,
    crop_box: Option<Rect>,
    rotate: Option<i32>,
    resources: Option<ResourceDict>,
}

impl InheritedAttrs {
    fn is_complete(&self) -> bool {
        self.media_box.is_some()
            && self.crop_box.is_some()
            && self.rotate.is_some()
            && self.resources.is_some()
    }

    fn gather(file: &PdfFile, leaf: &PdfDict) -> Self {
        let mut attrs = Self::default();
        let mut visited: HashSet<ObjectId> = HashSet::new();
        // The ancestor being read, shared with the object cache: a page-tree
        // node is read once per page beneath it, and cloning one with many
        // `/Kids` per page made opening a flat tree quadratic.
        let mut parent: Option<std::sync::Arc<PdfObject>> = None;
        let mut depth = 0usize;

        loop {
            let current = match parent.as_deref() {
                Some(PdfObject::Dict(d)) => d,
                _ => leaf,
            };
            attrs.absorb(file, current);
            if attrs.is_complete() {
                break;
            }
            let parent_ref = match current.get("Parent") {
                Some(PdfObject::Ref(r)) => *r,
                _ => break,
            };
            depth += 1;
            if depth > MAX_PAGE_TREE_DEPTH {
                warn!("page-tree /Parent chain deeper than {MAX_PAGE_TREE_DEPTH}; stopping inheritance walk");
                break;
            }
            if !visited.insert(parent_ref) {
                warn!("page-tree /Parent cycle at {parent_ref}; stopping inheritance walk");
                break;
            }
            match file.resolve_shared(parent_ref) {
                Ok(obj) => match &*obj {
                    PdfObject::Dict(_) => parent = Some(obj),
                    PdfObject::Null => {
                        warn!(
                            "page-tree parent {parent_ref} resolves to null; stopping inheritance walk"
                        );
                        break;
                    }
                    other => {
                        warn!(
                            "page-tree parent {parent_ref} is {}, expected Dict; stopping inheritance walk",
                            other.type_name()
                        );
                        break;
                    }
                },
                Err(e) => {
                    warn!("failed to resolve page-tree parent {parent_ref}: {e}");
                    break;
                }
            }
        }
        attrs
    }

    /// Pick up any attribute the walk hasn't found yet from `dict`. Values
    /// closer to the leaf win, so only `None` slots are filled.
    fn absorb(&mut self, file: &PdfFile, dict: &PdfDict) {
        if self.media_box.is_none() {
            self.media_box = resolve_rect(file, dict, "MediaBox");
        }
        if self.crop_box.is_none() {
            self.crop_box = resolve_rect(file, dict, "CropBox");
        }
        if self.rotate.is_none() {
            self.rotate = resolve_i64(file, dict.get("Rotate")).map(normalize_rotate);
        }
        if self.resources.is_none() {
            if let Some(d) = resolve_sub_dict(dict, "Resources", file) {
                match parse_resource_dict(&d, file) {
                    Ok(r) => self.resources = Some(r),
                    Err(e) => warn!("failed to parse /Resources: {e}"),
                }
            }
        }
    }
}

/// Read a rectangle value that may be a direct array, an indirect ref to an
/// array, or an array whose elements are themselves indirect number refs.
pub(crate) fn resolve_rect(file: &PdfFile, dict: &PdfDict, key: &str) -> Option<Rect> {
    let shared: std::sync::Arc<PdfObject>;
    let arr: &[PdfObject] = match dict.get(key)? {
        PdfObject::Array(a) => a.as_slice(),
        PdfObject::Ref(r) => match file.resolve_shared(*r) {
            Ok(obj) => {
                shared = obj;
                match &*shared {
                    PdfObject::Array(a) => a.as_slice(),
                    other => {
                        warn!(
                            "/{key} ref {r} resolved to {}, expected Array",
                            other.type_name()
                        );
                        return None;
                    }
                }
            }
            Err(e) => {
                warn!("failed to resolve /{key} ref {r}: {e}");
                return None;
            }
        },
        _ => return None,
    };
    if arr.len() != 4 {
        warn!("/{key} array has {} elements, expected 4", arr.len());
        return None;
    }
    let mut v = [0f64; 4];
    for (slot, obj) in v.iter_mut().zip(arr.iter()) {
        *slot = match obj {
            PdfObject::Ref(r) => file.resolve_shared(*r).ok()?.as_f64().ok()?,
            other => other.as_f64().ok()?,
        };
    }
    Some(Rect::new(v[0], v[1], v[2], v[3]))
}

/// A /Rotate value as degrees in {0, 90, 180, 270}. The value must be a
/// multiple of 90 (PDF 32000-1 Table 30); any other is ignored, as when
/// rendering, rather than reported as a rotated page.
fn normalize_rotate(rotate: i64) -> i32 {
    match rotate.rem_euclid(360) {
        r @ (0 | 90 | 180 | 270) => r as i32,
        _ => {
            warn!("/Rotate {rotate} is not a multiple of 90; ignoring it");
            0
        }
    }
}

/// Read an integer value that may be direct or an indirect ref.
fn resolve_i64(file: &PdfFile, value: Option<&PdfObject>) -> Option<i64> {
    match value? {
        PdfObject::Integer(n) => Some(*n),
        PdfObject::Real(r) => Some(*r as i64),
        PdfObject::Ref(r) => match &*file.resolve_shared(*r).ok()? {
            PdfObject::Integer(n) => Some(*n),
            PdfObject::Real(r) => Some(*r as i64),
            _ => None,
        },
        _ => None,
    }
}

/// Borrowed or cache-shared view of a dictionary resolved from a direct entry
/// or an indirect reference, avoiding deep clones on cache hits.
enum ResolvedDict<'a> {
    Borrowed(&'a zpdf_core::PdfDict),
    Shared(std::sync::Arc<PdfObject>),
}

impl std::ops::Deref for ResolvedDict<'_> {
    type Target = zpdf_core::PdfDict;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Borrowed(d) => d,
            Self::Shared(obj) => match &**obj {
                PdfObject::Dict(d) => d,
                _ => unreachable!("ResolvedDict::Shared only wraps PdfObject::Dict"),
            },
        }
    }
}

fn resolve_sub_dict<'a>(
    dict: &'a zpdf_core::PdfDict,
    key: &str,
    file: &PdfFile,
) -> Option<ResolvedDict<'a>> {
    match dict.get(key) {
        Some(PdfObject::Dict(d)) => Some(ResolvedDict::Borrowed(d)),
        Some(PdfObject::Ref(r)) => file.resolve_shared(*r).ok().and_then(|o| match &*o {
            PdfObject::Dict(_) => Some(ResolvedDict::Shared(o)),
            _ => None,
        }),
        _ => None,
    }
}

pub fn parse_resource_dict(dict: &zpdf_core::PdfDict, file: &PdfFile) -> Result<ResourceDict> {
    let mut res = ResourceDict::default();
    let mut remaining = MAX_RESOURCE_ENTRIES;

    if let Some(fonts) = resolve_sub_dict(dict, "Font", file) {
        for (name, obj) in &fonts.0 {
            if remaining == 0 {
                break;
            }
            if let PdfObject::Ref(r) = obj {
                res.fonts.insert(name.0.clone(), *r);
                remaining -= 1;
            }
        }
    }

    if let Some(xobjects) = resolve_sub_dict(dict, "XObject", file) {
        for (name, obj) in &xobjects.0 {
            if remaining == 0 {
                break;
            }
            if let PdfObject::Ref(r) = obj {
                res.xobjects.insert(name.0.clone(), *r);
                remaining -= 1;
            }
        }
    }

    if let Some(gs) = resolve_sub_dict(dict, "ExtGState", file) {
        for (name, obj) in &gs.0 {
            if remaining == 0 {
                break;
            }
            match obj {
                PdfObject::Ref(r) => {
                    res.ext_g_state.insert(name.0.clone(), *r);
                    remaining -= 1;
                }
                PdfObject::Dict(d) => {
                    res.ext_g_state_inline.insert(name.0.clone(), d.clone());
                    remaining -= 1;
                }
                _ => {}
            }
        }
    }

    if let Some(cs) = resolve_sub_dict(dict, "ColorSpace", file) {
        for (name, obj) in &cs.0 {
            if remaining == 0 {
                break;
            }
            match obj {
                PdfObject::Ref(r) => {
                    res.color_spaces.insert(name.0.clone(), *r);
                    remaining -= 1;
                }
                other @ (PdfObject::Array(_) | PdfObject::Name(_)) => {
                    res.color_spaces_inline
                        .insert(name.0.clone(), other.clone());
                    remaining -= 1;
                }
                _ => {}
            }
        }
    }

    if let Some(pat) = resolve_sub_dict(dict, "Pattern", file) {
        for (name, obj) in &pat.0 {
            if remaining == 0 {
                break;
            }
            if let PdfObject::Ref(r) = obj {
                res.patterns.insert(name.0.clone(), *r);
                remaining -= 1;
            }
        }
    }

    if let Some(sh) = resolve_sub_dict(dict, "Shading", file) {
        for (name, obj) in &sh.0 {
            if remaining == 0 {
                break;
            }
            match obj {
                PdfObject::Ref(r) => {
                    res.shadings.insert(name.0.clone(), *r);
                    remaining -= 1;
                }
                other @ PdfObject::Dict(_) => {
                    res.shadings_inline.insert(name.0.clone(), other.clone());
                    remaining -= 1;
                }
                _ => {}
            }
        }
    }

    if let Some(props) = resolve_sub_dict(dict, "Properties", file) {
        for (name, obj) in &props.0 {
            if remaining == 0 {
                break;
            }
            match obj {
                PdfObject::Ref(r) => {
                    res.properties.insert(name.0.clone(), *r);
                    remaining -= 1;
                }
                PdfObject::Dict(d) => {
                    res.properties_inline.insert(name.0.clone(), d.clone());
                    remaining -= 1;
                }
                _ => {}
            }
        }
    }

    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::build_pdf;
    use crate::PdfDocument;

    /// Open a synthetic PDF and return its first page.
    fn page0(objects: &[&str]) -> PdfPage {
        let doc = PdfDocument::open(build_pdf(objects)).expect("open");
        doc.page(0).expect("page")
    }

    #[test]
    fn rotate_and_resources_inherited_from_pages_node() {
        let page = page0(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 612 792] /Rotate 90 /Resources << /Font << /F1 4 0 R >> >> >>",
            "<< /Type /Page /Parent 2 0 R >>",
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        ]);
        assert_eq!(page.rotate, 90);
        assert_eq!(page.media_box, Rect::new(0.0, 0.0, 612.0, 792.0));
        assert_eq!(page.resources.fonts.get("F1"), Some(&ObjectId(4, 0)));
    }

    #[test]
    fn leaf_attributes_override_inherited() {
        let page = page0(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 612 792] /Rotate 90 /Resources << /Font << /F1 4 0 R >> >> >>",
            "<< /Type /Page /Parent 2 0 R /Rotate 180 /Resources << /Font << /F2 4 0 R >> >> >>",
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
        ]);
        assert_eq!(page.rotate, 180);
        assert!(page.resources.fonts.contains_key("F2"));
        // The leaf's own /Resources replaces (not merges with) the parent's.
        assert!(!page.resources.fonts.contains_key("F1"));
    }

    #[test]
    fn rotate_is_normalized_to_a_quarter_turn() {
        let rotate = |value: &str| {
            let leaf = format!("<< /Type /Page /Parent 2 0 R /Rotate {value} >>");
            page0(&[
                "<< /Type /Catalog /Pages 2 0 R >>",
                "<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 612 792] >>",
                &leaf,
            ])
            .rotate
        };
        assert_eq!(rotate("-90"), 270);
        assert_eq!(rotate("450"), 90);
        assert_eq!(rotate("45"), 0);
        // Not 90 after truncation to 32 bits.
        assert_eq!(rotate("4294967386"), 0);
    }

    #[test]
    fn indirect_media_and_crop_boxes_resolve() {
        let page = page0(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox 4 0 R /CropBox [10 10 5 0 R 200] >>",
            "[0 0 300 400]",
            "100",
        ]);
        assert_eq!(page.media_box, Rect::new(0.0, 0.0, 300.0, 400.0));
        assert_eq!(page.crop_box, Rect::new(10.0, 10.0, 100.0, 200.0));
    }

    #[test]
    fn parent_cycle_terminates_and_keeps_found_values() {
        // Nodes 2 and 3 name each other as /Parent; the walk must terminate
        // and still pick up the MediaBox found before the cycle closes.
        let page = page0(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 /Parent 3 0 R /MediaBox [0 0 100 100] >>",
            "<< /Type /Page /Parent 2 0 R >>",
        ]);
        assert_eq!(page.media_box, Rect::new(0.0, 0.0, 100.0, 100.0));
        assert_eq!(page.rotate, 0);
    }

    #[test]
    fn annots_refs_collected() {
        let page = page0(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] /Annots [4 0 R 5 0 R] >>",
            "<< /Type /Annot /Subtype /Link >>",
            "<< /Type /Annot /Subtype /Square >>",
        ]);
        assert_eq!(page.annots, vec![ObjectId(4, 0), ObjectId(5, 0)]);
    }

    #[test]
    fn page_reference_arrays_are_bounded() {
        let doc = PdfDocument::open(build_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 10 10] >>",
        ]))
        .unwrap();
        let refs: Vec<PdfObject> = (0..MAX_PAGE_CONTENT_STREAMS + 10)
            .map(|n| PdfObject::Ref(ObjectId(n as u32 + 10, 0)))
            .collect();
        assert_eq!(
            PdfPage::collect_content_refs(doc.file(), Some(&PdfObject::Array(refs))).len(),
            MAX_PAGE_CONTENT_STREAMS
        );
    }

    fn page_with_boxes(media: Rect, crop: Rect) -> PdfPage {
        PdfPage {
            id: ObjectId(1, 0),
            media_box: media,
            crop_box: crop,
            rotate: 0,
            user_unit: 1.0,
            resources: ResourceDict::default(),
            contents: vec![],
            content_diagnostics: Default::default(),
            annots: vec![],
            output_intents: vec![],
        }
    }

    #[test]
    fn user_unit_is_local_bounded_and_may_be_indirect() {
        for (entry, expected) in [
            ("", 1.0),
            ("/UserUnit 0", 1.0),
            ("/UserUnit -2", 1.0),
            ("/UserUnit 75001", 1.0),
            ("/UserUnit /Bad", 1.0),
            ("/UserUnit 0.5", 0.5),
            ("/UserUnit 4 0 R", 2.0),
        ] {
            let leaf = format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 100 100] {entry} >>");
            let page = page0(&[
                "<< /Type /Catalog /Pages 2 0 R >>",
                "<< /Type /Pages /Kids [3 0 R] /Count 1 /UserUnit 3 >>",
                &leaf,
                "2",
            ]);
            assert_eq!(page.user_unit, expected, "{entry}");
        }
    }

    #[test]
    fn effective_box_intersects_crop_with_media() {
        let media = Rect::new(0.0, 0.0, 612.0, 792.0);
        // CropBox inside MediaBox: used as-is.
        let p = page_with_boxes(media, Rect::new(10.0, 20.0, 500.0, 700.0));
        assert_eq!(p.effective_box(), Rect::new(10.0, 20.0, 500.0, 700.0));
        // CropBox sticking out on every side: clamped to the MediaBox.
        let p = page_with_boxes(media, Rect::new(-50.0, -50.0, 700.0, 800.0));
        assert_eq!(p.effective_box(), media);
        // Partial overlap: the intersection.
        let p = page_with_boxes(media, Rect::new(300.0, 400.0, 900.0, 900.0));
        assert_eq!(p.effective_box(), Rect::new(300.0, 400.0, 612.0, 792.0));
    }

    #[test]
    fn effective_box_falls_back_to_media_box() {
        let media = Rect::new(0.0, 0.0, 612.0, 792.0);
        // Disjoint CropBox.
        let p = page_with_boxes(media, Rect::new(1000.0, 1000.0, 1100.0, 1100.0));
        assert_eq!(p.effective_box(), media);
        // Degenerate (zero-area) CropBox.
        let p = page_with_boxes(media, Rect::new(100.0, 100.0, 100.0, 100.0));
        assert_eq!(p.effective_box(), media);
        // Default: CropBox == MediaBox.
        let p = page_with_boxes(media, media);
        assert_eq!(p.effective_box(), media);
    }

    #[test]
    fn effective_box_normalizes_inverted_crop() {
        let media = Rect::new(0.0, 0.0, 612.0, 792.0);
        let p = page_with_boxes(media, Rect::new(500.0, 700.0, 10.0, 20.0));
        assert_eq!(p.effective_box(), Rect::new(10.0, 20.0, 500.0, 700.0));
    }
}
