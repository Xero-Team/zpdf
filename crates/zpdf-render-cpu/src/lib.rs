use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use zpdf_core::{ParseLimits, Point, Rect};
use zpdf_display_list::*;
use zpdf_font::{FontCache, GlyphOutline, OutlineCommand};
use zpdf_image::ImageCache;
use zpdf_render::{PageRenderInfo, RenderBackend};

pub struct CpuRenderer<'a> {
    pixmap: Option<tiny_skia::Pixmap>,
    /// Device region the current target surface has been painted in since it
    /// became the target — see [`PaintedBounds`]. `None` == painted nothing.
    ///
    /// A blend group installs a fresh surface (region reset to nothing) and
    /// claims its region back at pop, which is what confines the group's
    /// composite and mask fold to the part of the page the group used.
    dirty: Option<PaintedBounds>,
    scale: f32,
    /// Vertical device scale; matches `scale` on page surfaces and allows
    /// anisotropic tile-pixel snapping when rasterizing a [`TilingPattern`] cell.
    scale_y: f32,
    /// Page rect bounds (supports CropBox / nonzero MediaBox origins):
    /// device x = (x - rect_x0) * scale - dev_origin_x,
    /// device y = (rect_y1 - y) * scale_y - dev_origin_y.
    rect_x0: f32,
    rect_y0: f32,
    rect_y1: f32,
    /// Integer device-pixel origin of the active target surface relative to the
    /// page raster (`(0, 0)` on the page itself; non-zero while rendering into a
    /// sub-region or horizontal/vertical band in `with_backdrop_shape_coverage`).
    dev_origin_x: u32,
    dev_origin_y: u32,
    /// Longest dimension of the root page raster (`begin_page`), used by
    /// `check_path_limits` so sub-region offscreen surfaces never reject a path
    /// that the full page would accept.
    root_pixmap_span: f32,
    font_cache: Option<&'a FontCache>,
    image_cache: Option<&'a ImageCache>,
    /// Maximum pixels in one output raster. Oversized pages are uniformly
    /// downscaled before allocation so the complete page still renders.
    max_page_pixels: u64,
    /// Maximum live transparency-group nesting, including groups inside masks.
    max_blend_group_depth: usize,
    /// Maximum retained one-byte soft-mask coverage planes per page.
    max_soft_mask_cache_bytes: u64,
    /// Security budgets used while interpreting nested Type3 glyph streams.
    parse_limits: ParseLimits,
    clip_stack: Vec<ClipFrame>,
    current_clip: Option<tiny_skia::Mask>,
    /// Device region of the active clip, tracking `current_clip` frame for
    /// frame. Intersecting a draw's extent with it keeps the painted region of a
    /// surface inside the clip that constrains it, without having to inspect the
    /// mask's pixels. `None` while no clip is active.
    clip_bounds: Option<PaintedBounds>,
    /// Intersection of clips parked by isolated groups in this device space.
    /// Used only to reject invisible draws. A partially visible draw can still
    /// write outside these bounds, so its full dirty extent must be recycled.
    deferred_clip_bounds: Option<PaintedBounds>,
    /// Cumulative full-raster clip-mask work (Σ width·height over built clip
    /// masks). Bounds the O(clips × raster) cost of the raster-mask clip model:
    /// pathological pages (100k+ tiny W clips on a large raster) would otherwise
    /// allocate/zero gigabytes of mask memory and hang. Past the budget, further
    /// clips are skipped (the page renders complete but slightly over-painted).
    clip_pixel_spent: u64,
    /// Bytes retained by clip masks: the active one, those saved on the clip
    /// and blend stacks and the zeroed ones in `mask_pool`.
    clip_mask_bytes: u64,
    /// Zeroed clip masks of each target size left by popped clips. A popped mask is
    /// cleared over its own `clip_bounds` — the only pixels it can be non-zero
    /// in — so the next clip reuses it instead of allocating and zeroing a full
    /// raster.
    mask_pool: ClipMaskPool,
    blend_stack: Vec<BlendEntry>,
    /// Active non-isolated non-`Normal` transparency group currently recording
    /// its inner commands so `PopBlendGroup` can evaluate both live-backdrop
    /// color `(C_n, α_n)` and transparent group alpha `α_g` for exact
    /// ISO 32000-1 §11.4.5 backdrop removal before compositing with its outer
    /// blend mode.
    recording_non_isolated: Option<RecordedNonIsolatedGroup>,
    /// Number of enclosing recorded non-isolated non-`Normal` groups currently
    /// being replayed (counted against `max_blend_group_depth`).
    non_isolated_depth: usize,
    /// Number of enclosing elided `Normal` blend-group wrappers currently
    /// active in `execute_commands` (counted against `max_blend_group_depth`
    /// so elision never changes depth-limit passthrough behavior).
    elided_blend_depth: usize,
    /// Replay groups exactly through the backend, including in nested masks
    /// and tiling cells. A soft-mask transfer LUT can magnify a one-byte
    /// difference in intermediate coverage into a full opacity change.
    direct_blend_replay: bool,
    /// True while replaying Pass 2 of a recorded non-isolated non-`Normal`
    /// group over a transparent surface to compute accumulated group alpha
    /// `α_g`. In this mode, nested non-isolated non-`Normal` groups contribute
    /// identical Porter-Duff alpha when evaluated as single-pass isolated
    /// `Normal` groups, avoiding `2^depth` recursive replays.
    alpha_only_pass: bool,
    /// True while replaying Pass 3 of a recorded non-isolated child group
    /// inside a knockout parent to capture its ISO 32000-1 §11.4.6 geometric
    /// shape `f_G` at full opacity.
    shape_only_pass: bool,
    /// Bytes retained by the live page/group pixmap plus parked blend parents.
    blend_surface_bytes: u64,
    /// Transparent page-sized surfaces left by finished blend groups and
    /// overprint/knockout scratch passes, cleared over their painted region
    /// (see [`PaintedBounds`]). Reusing one replaces a full-raster allocation
    /// per group — pages wrap every element in its own blend group.
    surface_pool: Vec<tiny_skia::Pixmap>,
    /// Bytes of `surface_pool`. They count against [`MAX_BLEND_SURFACE_BYTES`]
    /// beside `blend_surface_bytes`, and are released when room is needed.
    pooled_surface_bytes: u64,
    /// Peak live + pooled blend-surface bytes reached during the current page
    /// (diagnostic/test metric).
    peak_blend_surface_bytes: u64,
    /// Blend pushes skipped after reaching a configured depth limit or the
    /// render deadline. Keeping a separate depth lets matching pops unwind
    /// without accidentally popping a real outer group.
    skipped_blend_depth: usize,
    /// Wall-clock ceiling per page, an anti-hang backstop for adversarial pages
    /// that emit hundreds of thousands of expensive primitives (strokes, large
    /// fills, glyphs) — too many to render in bounded time yet individually
    /// cheap, so neither the command nor clip-pixel budget catches them. `None`
    /// disables it. Legit pages finish in well under the default and never hit it.
    render_budget: Option<std::time::Duration>,
    /// Absolute deadline for the current page (set in `begin_page`).
    deadline: Option<zpdf_core::time::Instant>,
    /// Set once the page deadline passes; further draws are skipped so the
    /// command loop drains quickly and the page returns partially rendered.
    over_budget: bool,
    /// Soft-mask coverage planes rasterized at build position (offset 0),
    /// keyed by mask identity. Retains the source mask `Arc<DisplayList>` and
    /// optional `/TR` LUT alongside the coverage bytes so pointer keys stay
    /// unique for as long as the entry lives. Cleared per page.
    soft_mask_planes: HashMap<SoftMaskPlaneKey, SoftMaskPlaneEntry>,
    /// Distinct `Arc<DisplayList>`, `Arc<TilingPattern>`, `Arc<InlineImage>`,
    /// and transfer-LUT allocations currently retained by `soft_mask_planes` so
    /// shared structures are charged once against `max_soft_mask_cache_bytes`
    /// across arbitrarily deep DAGs.
    soft_mask_accounting: RetainedMaskAccounting,
    soft_mask_cache_bytes: u64,
    /// Current recursive soft-mask depth (guards malicious/cyclic mask graphs).
    soft_mask_depth: usize,
    /// Rasterized [`TilingPattern`] cell pixmaps reused across fills/strokes
    /// sharing the same pattern cell and tile pixel dimensions. Stores the cell
    /// `Arc<DisplayList>` alongside the pixmap so the pointer key stays unique
    /// for as long as the entry lives, plus a cached uniform-opaque color flag.
    /// Cleared per page.
    tiling_cache: HashMap<TilingCacheKey, CachedTilingPixmap>,
    tiling_cache_bytes: u64,
    /// Per-page memo of `TilingPattern::is_backdrop_dependent()`, keeping each
    /// cell `Arc<DisplayList>` alive so pointer keys never alias freed memory.
    tiling_backdrop_cache: HashMap<usize, (Arc<DisplayList>, bool)>,
    /// Current recursive tiling-pattern rasterization depth.
    tiling_depth: usize,
    /// Box-filtered image variants reused by repeated draws at the same device
    /// footprint (common for patterns and repeated XObjects).
    downscaled_images: HashMap<(ImageId, u32, u32), Arc<[u8]>>,
    /// Outlines extracted from font programs this page, by font and glyph id
    /// (`None` for a glyph without one), so a glyph drawn many times is parsed
    /// once. Cleared per page: font ids are only stable within one font cache.
    glyph_outlines: HashMap<(FontId, u16), Option<Arc<GlyphOutline>>>,
    /// Outline commands held by `glyph_outlines` (see
    /// [`MAX_CACHED_OUTLINE_COMMANDS`]).
    glyph_outline_commands: usize,
    /// Interpreted Type 3 glyph programs this page, by font and glyph id
    /// (`None` for a code without one), so a glyph drawn many times is
    /// interpreted once. Cleared per page like `glyph_outlines`.
    type3_glyphs: HashMap<(FontId, u16), Option<Arc<Type3Glyph>>>,
    /// Commands and image bytes held by `type3_glyphs` (see
    /// [`MAX_CACHED_TYPE3_COMMANDS`], [`MAX_CACHED_TYPE3_IMAGE_BYTES`]).
    type3_glyph_commands: usize,
    type3_glyph_image_bytes: u64,
    /// Optional anti-aliasing coverage threshold (inspired by `hayro`'s
    /// `RenderSettings::aliasing_threshold`): `None` keeps analytical
    /// anti-aliasing; `Some(t)` paints pixels whose coverage exceeds `t`.
    aliasing_threshold: Option<u8>,
    /// A thresholded draw could not fit its coverage scratch or clip mask.
    /// Nested replays propagate this to the page's fallible backend interface.
    aliasing_limit_hit: bool,
    /// The enclosing mask explicitly designates the image as shape coverage.
    stencil_coverage: bool,
    /// Opt-in per-stage timings. `None` means "not collecting": every [`Self::tick`]
    /// then returns `None` and the hot path pays one branch, no clock read.
    /// See [`zpdf_render::StageStats`] for why collection is opt-in, and for the
    /// caveat that it makes the measured path slightly slower than production.
    stage_stats: Option<zpdf_render::StageStats>,
    /// Page start, read only while collecting, for `StageStats::total_ns`.
    page_start: Option<zpdf_core::time::Instant>,
}

/// Cached rasterized tiling cell pixmap with its owning command list (keeping
/// `Arc::as_ptr` cache keys unique) and precomputed uniform-opaque color.
struct CachedTilingPixmap {
    _commands: Arc<DisplayList>,
    pixmap: Arc<tiny_skia::Pixmap>,
    uniform_opaque: Option<[u8; 4]>,
}

type PreparedTilingPaint = (
    Arc<tiny_skia::Pixmap>,
    tiny_skia::Transform,
    tiny_skia::FilterQuality,
    f32,
    Option<[u8; 4]>,
);

fn pixmap_uniform_opaque(pixmap: &tiny_skia::Pixmap) -> Option<[u8; 4]> {
    let (pxs, _) = pixmap.data().as_chunks::<4>();
    let first = *pxs.first()?;
    (first[3] == 255 && pxs.iter().all(|&p| p == first)).then_some(first)
}

/// Identity of a [`SoftMask`] up to its offset: command list and transfer
/// LUT by Arc pointer, plus the scalar parameters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct SoftMaskPlaneKey {
    commands: usize,
    kind: SoftMaskKind,
    backdrop_luma_bits: u32,
    transfer: usize,
    origin: (u32, u32),
    size: (u32, u32),
    /// Only restricted or unproven subtrees need a depth-specific key.
    remaining_depth: Option<usize>,
}

impl SoftMaskPlaneKey {
    fn new(mask: &SoftMask, renderer: &CpuRenderer<'_>, size: (u32, u32)) -> Self {
        Self {
            commands: std::sync::Arc::as_ptr(&mask.commands) as *const () as usize,
            kind: mask.kind,
            backdrop_luma_bits: mask.backdrop_luma.to_bits(),
            transfer: mask
                .transfer
                .as_ref()
                .map(|lut| std::sync::Arc::as_ptr(lut) as *const () as usize)
                .unwrap_or(0),
            origin: (renderer.dev_origin_x, renderer.dev_origin_y),
            size,
            remaining_depth: None,
        }
    }
}

/// Cached soft-mask coverage plane plus strong references to the `Arc`s whose
/// addresses form [`SoftMaskPlaneKey`], preventing freed-address aliasing.
struct SoftMaskPlaneEntry {
    _commands: Arc<DisplayList>,
    _transfer: Option<Arc<[u8; 256]>>,
    plane: Arc<[u8]>,
    required_depth: usize,
}

/// Whether a mask needs its parent window, keyed by list and scan depth.
/// The borrowed command slice keeps every reachable list alive for this pass.
type MaskBoundsCache = HashMap<(*const DisplayList, usize), bool>;

/// Identity of a rasterized [`TilingPattern`] cell pixmap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct TilingCacheKey {
    commands: usize,
    segment_index: usize,
    overlap_shift: Option<(i64, i64)>,
    copy_blend_mode: u8,
    bbox: [u64; 4],
    steps: [u64; 2],
    tile_w: u32,
    tile_h: u32,
    blend_depth: usize,
}

impl TilingCacheKey {
    #[allow(clippy::too_many_arguments)]
    fn new(
        tiling: &TilingPattern,
        segment_index: usize,
        overlap_shift: Option<(i64, i64)>,
        copy_blend_mode: BlendMode,
        tile_w: u32,
        tile_h: u32,
        blend_depth: usize,
    ) -> Self {
        Self {
            commands: Arc::as_ptr(&tiling.commands) as *const () as usize,
            segment_index,
            overlap_shift,
            copy_blend_mode: copy_blend_mode as u8,
            bbox: [
                tiling.bbox.x0.to_bits(),
                tiling.bbox.y0.to_bits(),
                tiling.bbox.x1.to_bits(),
                tiling.bbox.y1.to_bits(),
            ],
            steps: [tiling.x_step.to_bits(), tiling.y_step.to_bits()],
            tile_w,
            tile_h,
            blend_depth,
        }
    }
}

/// Guard limits for [`TilingPattern`] cell rasterization in the CPU backend.
const MAX_TILING_DEPTH: usize = 16;
const MAX_TILING_TILE_DIM: u32 = 4096;
const MAX_TILING_TILE_PIXELS: u64 = 4_194_304; // 2048×2048 = 16 MiB RGBA
const MAX_TILING_CACHE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_DIRECT_TILING_TILES: i64 = 4096;
const MAX_DENSE_TILING_BLEND_PASSES: usize = 1024;

struct PreparedAffineTiles {
    trans: Arc<tiny_skia::Pixmap>,
    k: Arc<tiny_skia::Pixmap>,
    f1: Arc<tiny_skia::Pixmap>,
    transform: tiny_skia::Transform,
    quality: tiny_skia::FilterQuality,
}

fn unit(v: f32) -> f32 {
    if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// `round(v * a / 255)` for two 8-bit factors, matching zpdf-image.
#[inline]
fn mul255(v: u8, a: u8) -> u8 {
    ((v as u32 * a as u32 + 127) / 255) as u8
}

/// Coverage where the mask group painted nothing — what a fresh raster
/// produces outside the group, used to fill strips vacated by a plane shift.
fn unpainted_value(mask: &SoftMask) -> u8 {
    let v = match mask.kind {
        SoftMaskKind::Luminosity => (unit(mask.backdrop_luma) * 255.0).round() as u8,
        SoftMaskKind::Alpha => 0,
    };
    match &mask.transfer {
        Some(lut) => lut[v as usize],
        None => v,
    }
}

/// One mask pixel's coverage: the kind's reduction followed by the `/TR` LUT.
///
/// Shared by the scoped reduce and — under stats — by the leak check that
/// verifies the reduced region was enough, so the two definitions cannot drift
/// apart. `#[inline]` because the reduce calls it once per plane pixel, where a
/// call would otherwise cost more than the arithmetic.
#[inline]
fn mask_plane_value(px: tiny_skia::PremultipliedColorU8, mask: &SoftMask) -> u8 {
    let v = match mask.kind {
        SoftMaskKind::Luminosity => {
            let a = px.alpha();
            if a == 0 {
                (unit(mask.backdrop_luma) * 255.0).round() as u8
            } else {
                let d = px.demultiply();
                // Rec. 601 luma.
                (0.299 * d.red() as f32 + 0.587 * d.green() as f32 + 0.114 * d.blue() as f32)
                    .round()
                    .min(255.0) as u8
            }
        }
        SoftMaskKind::Alpha => px.alpha(),
    };
    match &mask.transfer {
        Some(lut) => lut[v as usize],
        None => v,
    }
}

/// Translate a `w`×`h` coverage plane by whole device pixels, filling vacated
/// areas with `fill`. Offsets at or beyond the plane size yield all-`fill`.
fn shift_plane(base: &[u8], w: u32, h: u32, dx: i64, dy: i64, fill: u8) -> Vec<u8> {
    let (w, h) = (w as usize, h as usize);
    let mut out = vec![fill; w * h];
    if base.len() != w * h {
        return out;
    }
    if dx.unsigned_abs() as usize >= w || dy.unsigned_abs() as usize >= h {
        return out;
    }
    let copy_w = w - dx.unsigned_abs() as usize;
    let copy_h = h - dy.unsigned_abs() as usize;
    let (src_x, dst_x) = if dx >= 0 {
        (0, dx as usize)
    } else {
        ((-dx) as usize, 0)
    };
    let (src_y, dst_y) = if dy >= 0 {
        (0, dy as usize)
    } else {
        ((-dy) as usize, 0)
    };
    for row in 0..copy_h {
        let src = (src_y + row) * w + src_x;
        let dst = (dst_y + row) * w + dst_x;
        out[dst..dst + copy_w].copy_from_slice(&base[src..src + copy_w]);
    }
    out
}

/// A half-open device-pixel region `[x0, x1) × [y0, y1)` of the current target
/// surface: the union of everything painted onto it since it became the target.
///
/// This is what lets a blend group's composite be confined to the part of the
/// page the group actually used. The region must always be a **superset** of
/// the painted pixels: outside it a group is fully transparent, and a blend of
/// zero source alpha leaves the backdrop pixel-identical for every blend mode
/// (PDF 11.4.7 Porter-Duff semantics), so skipping those pixels is exact. Every
/// draw site therefore grows its own extent conservatively — anti-aliased edges,
/// stroke miter overshoot, the transformed corners of an image — and any extent
/// that cannot be established with certainty degrades to the whole surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PaintedBounds {
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
}

impl PaintedBounds {
    fn whole(width: u32, height: u32) -> Self {
        Self {
            x0: 0,
            y0: 0,
            x1: width,
            y1: height,
        }
    }

    fn union(self, other: Self) -> Self {
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }

    /// Intersection; may be empty (inverted), which [`Self::is_empty`] reports.
    fn intersect(self, other: Self) -> Self {
        Self {
            x0: self.x0.max(other.x0),
            y0: self.y0.max(other.y0),
            x1: self.x1.min(other.x1),
            y1: self.y1.min(other.y1),
        }
    }

    fn is_empty(self) -> bool {
        self.x1 <= self.x0 || self.y1 <= self.y0
    }

    fn area(self) -> u64 {
        self.x1.saturating_sub(self.x0) as u64 * self.y1.saturating_sub(self.y0) as u64
    }

    /// Clip masks are reusable only at exactly matching dimensions. Choose
    /// each axis from the parent size and its successive halves, so a run of
    /// slightly different crops shares a mask and pays for zeroing it once.
    fn expand_for_clip_reuse(self, width: u32, height: u32) -> Self {
        if self.is_empty() {
            return self;
        }
        fn axis(start: u32, end: u32, limit: u32) -> (u32, u32) {
            let mut size = limit;
            while size / 2 >= end - start {
                size /= 2;
            }
            let start = start.min(limit - size);
            (start, start + size)
        }
        let (x0, x1) = axis(self.x0, self.x1, width);
        let (y0, y1) = axis(self.y0, self.y1, height);
        Self { x0, y0, x1, y1 }
    }

    /// The region as a device-space rectangle, or `None` when it is empty.
    ///
    /// Axes above the exact-integer range of `f32` can round here. Integer
    /// pixel ranges must still be clamped to the original surface dimensions.
    fn to_rect(self) -> Option<tiny_skia::Rect> {
        if self.is_empty() {
            return None;
        }
        tiny_skia::Rect::from_ltrb(
            self.x0 as f32,
            self.y0 as f32,
            self.x1 as f32,
            self.y1 as f32,
        )
    }
}

/// One pass over a finished group raster, returning its non-transparent
/// bounding box and the number of painted pixels that fall *outside* `region`.
///
/// The second number is what makes the scoped composite trustworthy: if any
/// painted pixel lies outside the region the composite is confined to, the
/// region is not the superset the "zero alpha changes nothing" argument needs,
/// and the page would come out wrong. It is expected to be 0 on every page, and
/// being a deterministic integer it is assertable in tests rather than trusted.
///
/// Costs a full pass, so callers gate it on stats collection being enabled —
/// in production neither number is computed.
fn group_coverage(
    pixmap: &tiny_skia::Pixmap,
    region: Option<PaintedBounds>,
) -> (Option<PaintedBounds>, u64) {
    let (w, h) = (pixmap.width(), pixmap.height());
    let data = pixmap.data();
    let mut content: Option<PaintedBounds> = None;
    let mut leak = 0u64;
    for y in 0..h {
        let row = (y as usize) * (w as usize) * 4;
        for x in 0..w {
            // Premultiplied RGBA; alpha is the fourth byte.
            if data[row + (x as usize) * 4 + 3] == 0 {
                continue;
            }
            let inside = region.is_some_and(|r| x >= r.x0 && x < r.x1 && y >= r.y0 && y < r.y1);
            if !inside {
                leak += 1;
            }
            let pixel = PaintedBounds {
                x0: x,
                y0: y,
                x1: x + 1,
                y1: y + 1,
            };
            content = Some(match content {
                Some(c) => c.union(pixel),
                None => pixel,
            });
        }
    }
    (content, leak)
}

/// How far a stroke's ink can reach beyond its centerline's bounding box: a
/// miter join is the worst case, at `miter_limit/2 × width` from the vertex
/// (PDF's default limit is 10, so this is not the `width/2` a round join needs),
/// plus one device pixel for the anti-aliased edge.
///
/// `width` and `miter_limit` come from the built [`tiny_skia::Stroke`], whose
/// width is already floored to one device pixel and finite.
fn stroke_overshoot(width: f32, miter_limit: f32) -> f32 {
    width * miter_limit.max(2.0) * 0.5 + 1.0
}

/// Default [`CpuRenderer::render_budget`]. Generous enough that no realistic page
/// approaches it (complex pages render in well under a second) while bounding
/// pathological inputs to a few seconds.
pub const DEFAULT_RENDER_BUDGET: std::time::Duration = std::time::Duration::from_secs(8);

/// Outline commands [`CpuRenderer`] keeps per page for reuse (about 28 MiB);
/// glyphs past it are extracted from the font program on every draw.
const MAX_CACHED_OUTLINE_COMMANDS: usize = 512 * 1024;

/// Display commands and decoded image bytes of interpreted Type 3 glyphs
/// [`CpuRenderer`] keeps per page; glyphs past either are interpreted on every
/// draw.
const MAX_CACHED_TYPE3_COMMANDS: usize = 256 * 1024;
const MAX_CACHED_TYPE3_IMAGE_BYTES: u64 = 64 * 1024 * 1024;

/// A Type 3 glyph program interpreted in glyph space.
struct Type3Glyph {
    list: DisplayList,
    /// Images its `DrawImage` commands reference.
    images: ImageCache,
    /// Shared `Arc<InlineImage>` wrappers for glyph-local `ImageId`s referenced
    /// inside soft masks so repeated glyph placements reuse one pixel buffer.
    inline_images: HashMap<ImageId, Arc<zpdf_display_list::InlineImage>>,
    font_matrix: [f64; 6],
}

enum StrokeGeometry {
    Empty,
    Outline(tiny_skia::Path),
    Hairline(tiny_skia::Path),
}

/// Sampling is chosen after filtering the minified axes. Images and
/// stencils must sample the same texels, including in coverage bands.
#[derive(Clone, Copy)]
struct ImageSampler<'a> {
    src: tiny_skia::PixmapRef<'a>,
    transform: tiny_skia::Transform,
    quality: tiny_skia::FilterQuality,
}

impl<'a> ImageSampler<'a> {
    fn new(
        src: tiny_skia::PixmapRef<'a>,
        transform: tiny_skia::Transform,
        interpolate: bool,
    ) -> Self {
        let magnified = (transform.sx.hypot(transform.ky) - 1.0) * src.width() as f32 > 1e-3
            || (transform.kx.hypot(transform.sy) - 1.0) * src.height() as f32 > 1e-3;
        let quality = if !interpolate && magnified {
            tiny_skia::FilterQuality::Nearest
        } else {
            tiny_skia::FilterQuality::Bilinear
        };
        Self {
            src,
            transform,
            quality,
        }
    }

    fn draw(
        self,
        target: &mut tiny_skia::Pixmap,
        shift: tiny_skia::Transform,
        opacity: f32,
        clip: Option<&tiny_skia::Mask>,
        anti_alias: bool,
    ) {
        let transform = self.transform.post_concat(shift);
        let mut shader_transform = tiny_skia::Transform::identity();
        if self.quality == tiny_skia::FilterQuality::Bilinear
            && transform.is_translate()
            && (transform.tx.fract() != 0.0 || transform.ty.fract() != 0.0)
        {
            // tiny-skia 0.12 forces nearest for *all* pure translations,
            // including a half-pixel placement after box filtering. Keep
            // its affine sampler active with the smallest normal f32 shear
            // on the shader only. Even across u32::MAX rows this is below
            // 1e-28 pixels. The destination geometry stays exact.
            shader_transform.kx = f32::MIN_POSITIVE;
        }
        let paint = tiny_skia::Paint {
            shader: tiny_skia::Pattern::new(
                self.src,
                tiny_skia::SpreadMode::Pad,
                self.quality,
                opacity,
                shader_transform,
            ),
            anti_alias,
            ..Default::default()
        };
        if let Some(bounds) =
            tiny_skia::Rect::from_xywh(0.0, 0.0, self.src.width() as f32, self.src.height() as f32)
        {
            target.fill_rect(bounds, &paint, transform, clip);
        }
    }
}

/// Geometry is sampled at unit opacity. Paint and clipping are applied only
/// to the runs that pass the coverage test.
enum CoverageSource<'a> {
    Fill(&'a tiny_skia::Path, tiny_skia::FillRule),
    Stroke(&'a tiny_skia::Path, &'a tiny_skia::Stroke),
    Stencil(ImageSampler<'a>),
}

impl CoverageSource<'_> {
    fn draw_rgba(&self, surface: &mut tiny_skia::Pixmap, shift: tiny_skia::Transform) {
        let white = CpuRenderer::color_to_paint(&Color::white(), 1.0);
        match *self {
            Self::Fill(path, rule) => surface.fill_path(path, &white, rule, shift, None),
            Self::Stroke(path, stroke) => surface.stroke_path(path, &white, stroke, shift, None),
            // Outer rectangle coverage is independent of texel interpolation.
            Self::Stencil(image) => image.draw(surface, shift, 1.0, None, true),
        }
    }
}

/// Fills can use either budget. Strokes and sampled stencils need RGBA.
enum CoverageBand<'a> {
    Alpha(tiny_skia::Mask, &'a tiny_skia::Path, tiny_skia::FillRule),
    Rgba(tiny_skia::Pixmap, CoverageSource<'a>),
}

impl CoverageBand<'_> {
    /// Return the raster bytes and byte stride, with alpha last in each pixel.
    fn samples(&mut self, x: f32, y: f32) -> (&[u8], usize) {
        let shift = tiny_skia::Transform::from_translate(-x, -y);
        match self {
            Self::Alpha(mask, path, rule) => {
                mask.clear();
                mask.fill_path(path, *rule, true, shift);
                (mask.data(), 1)
            }
            Self::Rgba(surface, source) => {
                surface.data_mut().fill(0);
                source.draw_rgba(surface, shift);
                (surface.data(), 4)
            }
        }
    }
}

/// A saved clip state for the clip stack. `Skipped` records a budget-dropped
/// `PushClip` so its matching `PopClip` leaves `current_clip` untouched.
///
/// A `Mask` frame carries the device region of the clip it restores, so
/// `clip_bounds` can be unwound in lockstep with `current_clip`.
enum ClipFrame {
    Empty,
    Mask(tiny_skia::Mask, Option<PaintedBounds>),
    Skipped,
}

type MaskSize = (u32, u32);
type MaskBuckets = BTreeMap<MaskSize, Vec<tiny_skia::Mask>>;

/// Index by size so a small band never searches a deep page clip stack.
/// Both sets of idle masks remain evictable under the same byte budget.
#[derive(Default)]
struct ClipMaskPool {
    reusable: MaskBuckets,
    bands: MaskBuckets,
    band_parent: Option<MaskSize>,
    last_band: Option<MaskSize>,
    #[cfg(test)]
    trimmed_sizes: usize,
}

impl ClipMaskPool {
    fn pop(buckets: &mut MaskBuckets, size: MaskSize) -> Option<tiny_skia::Mask> {
        let bucket = buckets.get_mut(&size)?;
        let mask = bucket.pop();
        if bucket.is_empty() {
            buckets.remove(&size);
        }
        mask
    }

    fn take(&mut self, size: MaskSize) -> Option<tiny_skia::Mask> {
        Self::pop(&mut self.bands, size).or_else(|| Self::pop(&mut self.reusable, size))
    }

    fn evict(&mut self) -> Option<tiny_skia::Mask> {
        let size = self
            .bands
            .keys()
            .next()
            .or_else(|| self.reusable.keys().next())?;
        self.take(*size)
    }

    fn push(&mut self, mask: tiny_skia::Mask) {
        let size = (mask.width(), mask.height());
        if let Some((w, h)) = self.band_parent {
            let bounds = PaintedBounds::whole(size.0, size.1);
            if bounds.expand_for_clip_reuse(w, h) != bounds {
                self.last_band = Some(size);
                self.bands.entry(size).or_default().push(mask);
                return;
            }
        }
        self.reusable.entry(size).or_default().push(mask);
    }

    /// Nested replays share the outermost band's pool until it finishes.
    fn begin_band(&mut self, w: u32, h: u32) -> bool {
        let outermost = self.band_parent.is_none();
        self.band_parent.get_or_insert((w, h));
        outermost
    }

    /// Keep up to one band of the last scratch size. No work is needed
    /// when the replay recycled no scratch masks, regardless of page depth.
    fn finish_band(&mut self, outermost: bool) -> u64 {
        if !outermost {
            return 0;
        }
        let Some((w, h)) = self.band_parent.take() else {
            return 0;
        };
        let Some(last) = self.last_band.take() else {
            return 0;
        };
        let budget = (u64::from(w) * u64::from(h)).min(MAX_COVERAGE_BAND_BYTES / 8);
        let mut freed = 0;
        self.bands.retain(|&size, bucket| {
            #[cfg(test)]
            {
                self.trimmed_sizes += 1;
            }
            let bytes = u64::from(size.0) * u64::from(size.1);
            let keep = if size == last {
                (budget / bytes) as usize
            } else {
                0
            };
            freed += bucket.len().saturating_sub(keep) as u64 * bytes;
            bucket.truncate(keep);
            !bucket.is_empty()
        });
        freed
    }

    #[cfg(test)]
    fn iter(&self) -> impl Iterator<Item = &tiny_skia::Mask> {
        self.reusable.values().chain(self.bands.values()).flatten()
    }
}

/// Ceiling on cumulative clip-mask pixel-work per page (see `clip_pixel_spent`).
/// ~2 Gpx keeps every realistic clip-heavy page intact while bounding adversarial
/// ones to roughly a second of mask work.
const MAX_CLIP_PIXEL_WORK: u64 = 2_000_000_000;
const MAX_CLIP_MASK_BYTES: u64 = 128 * 1024 * 1024;

const MAX_DOWNSCALED_IMAGE_CACHE_BYTES: usize = 64 * 1024 * 1024;
const MAX_BLEND_SURFACE_BYTES: u64 = 512 * 1024 * 1024;
/// Maximum combined byte size of the `(shape_buf, scratch)` band pair in
/// [`CpuRenderer::with_backdrop_shape_coverage`] (32 MiB = 4M pixels per band).
/// Small marks allocate only their clipped extent; huge marks on large rasters
/// process in bands so they stay well inside [`MAX_BLEND_SURFACE_BYTES`].
const MAX_COVERAGE_BAND_BYTES: u64 = 32 * 1024 * 1024;
/// Surfaces [`CpuRenderer::surface_pool`] keeps at most.
const MAX_POOLED_SURFACES: usize = 4;

/// Uniformly reduce `scale` until ceil-rounded dimensions fit an exact pixel
/// budget. Recomputing after every reduction matters for very thin pages: one
/// dimension bottoms out at one pixel, so a single square-root estimate can
/// otherwise remain well above the requested total.
fn fit_raster_to_pixel_limit(
    width_points: f64,
    height_points: f64,
    requested_scale: f32,
    max_pixels: u64,
) -> Option<(f32, u32, u32)> {
    if max_pixels == 0 {
        return None;
    }
    let dimensions = |scale: f32| {
        let width = (width_points * scale as f64).ceil().max(1.0) as u32;
        let height = (height_points * scale as f64).ceil().max(1.0) as u32;
        (width, height, width as u64 * height as u64)
    };

    let mut scale = requested_scale;
    for _ in 0..96 {
        let (width, height, pixels) = dimensions(scale);
        if pixels <= max_pixels {
            return Some((scale, width, height));
        }
        let shrink = (max_pixels as f64 / pixels as f64).sqrt() * (1.0 - f64::EPSILON);
        let candidate = (scale as f64 * shrink) as f32;
        scale = if candidate > 0.0 && candidate < scale {
            candidate
        } else if scale.to_bits() > 1 {
            f32::from_bits(scale.to_bits() - 1)
        } else {
            return None;
        };
    }
    None
}

/// The clip inherited by an isolated group belongs to its composite. Local
/// clips (including a shading's `/BBox`) operate on the group surface alone.
struct OuterClip {
    mask: tiny_skia::Mask,
    bounds: Option<PaintedBounds>,
    prev_deferred_bounds: Option<PaintedBounds>,
    stack: Vec<ClipFrame>,
}

struct BlendEntry {
    /// The parked parent raster (the group's backdrop), restored and composited
    /// onto at `pop`. A 1×1 placeholder for a `passthrough` entry.
    pixmap: tiny_skia::Pixmap,
    /// The backdrop surface's painted region, carried across the group so `pop`
    /// can put it back and extend it by what the composite touches. `None` for
    /// a `passthrough` entry, which never leaves the backdrop surface.
    dirty: Option<PaintedBounds>,
    blend_mode: BlendMode,
    /// Group constant alpha applied at composite time.
    alpha: f32,
    /// Rasterized soft-mask coverage (one byte per pixel), multiplied into the
    /// group before compositing.
    mask: Option<Arc<[u8]>>,
    /// A patterned image stencil defines shape even inside a knockout group.
    mask_is_stencil: bool,
    outer_clip: Option<OuterClip>,
    /// Knockout group: each element composites against the group's initial
    /// backdrop rather than the accumulation of preceding elements.
    knockout: bool,
    /// The group's initial backdrop (`b0`) for per-element knockout compositing
    /// (`Some` only for knockout groups).
    backdrop: Option<tiny_skia::Pixmap>,
    /// A non-isolated group with no group-level effect (Normal blend, alpha 1,
    /// no mask, no knockout): its elements draw straight onto the canvas, so no
    /// buffer is parked and `pop` is a no-op.
    passthrough: bool,
    /// Non-isolated Normal group with constant alpha and/or soft mask: the
    /// group surface was seeded with a copy of `pixmap` so blend modes inside
    /// see the live backdrop, and `pop` applies `alpha * mask` once via
    /// `mix(backdrop, group, alpha * mask)` (ISO 32000-1 §11.4.5 / §11.6.7).
    non_isolated: bool,
    /// Present when this group's offscreen surface is bounded to a strict
    /// sub-rectangle of its parent surface rather than full parent dimensions.
    subrect: Option<Box<SubrectBlendState>>,
}

/// Parent state parked while rendering a retained blend group into a
/// region-bounded sub-rectangle offscreen surface.
struct SubrectBlendState {
    origin_x: u32,
    origin_y: u32,
    saved_dev_origin_x: u32,
    saved_dev_origin_y: u32,
    saved_clip: Option<tiny_skia::Mask>,
    saved_clip_bounds: Option<PaintedBounds>,
    saved_deferred_bounds: Option<PaintedBounds>,
    saved_clip_stack: Vec<ClipFrame>,
}

/// Command-level plan for a single display-list pass: associative `Normal`
/// blend groups to elide, per-command alpha multipliers folded from single-draw
/// semi-transparent `Normal` groups, and matched spans for retained groups that
/// can allocate region-bounded offscreen surfaces.
struct BlendGroupPlan {
    skip: Vec<bool>,
    alpha_scale: HashMap<usize, f32>,
    retained_groups: HashMap<usize, RetainedGroupSpan>,
    mask_bounds: MaskBoundsCache,
}

#[derive(Clone, Copy)]
struct RetainedGroupSpan {
    pop_idx: usize,
    clips_balanced: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PushBlendOutcome {
    Pushed,
    /// The group's bounded sub-rect was completely clipped out by the active
    /// outer clip mask; nothing inside can paint, so the caller may skip
    /// directly past the matching `PopBlendGroup`.
    SkippedEmpty,
}

struct RecordedNonIsolatedGroup {
    blend_mode: BlendMode,
    alpha: f32,
    mask: Option<Arc<[u8]>>,
    nesting: usize,
    cmds: Vec<RenderCommand>,
}

#[derive(Debug, thiserror::Error)]
pub enum CpuRenderError {
    #[error("not initialized")]
    NotInitialized,
    #[error("failed to create pixmap")]
    PixmapCreation,
    #[error("invalid page render info: {0}")]
    InvalidPage(#[from] zpdf_render::PageGeometryError),
    #[error("render limit exceeded: {0}")]
    LimitExceeded(String),
    #[error("png encode error: {0}")]
    PngEncode(String),
}

impl<'a> CpuRenderer<'a> {
    pub fn new() -> Self {
        let limits = ParseLimits::default();
        Self {
            pixmap: None,
            dirty: None,
            scale: 1.0,
            scale_y: 1.0,
            rect_x0: 0.0,
            rect_y0: 0.0,
            rect_y1: 0.0,
            dev_origin_x: 0,
            dev_origin_y: 0,
            root_pixmap_span: 0.0,
            font_cache: None,
            image_cache: None,
            max_page_pixels: limits.max_page_pixels,
            max_blend_group_depth: limits.max_blend_group_depth as usize,
            max_soft_mask_cache_bytes: limits.max_softmask_cache_bytes,
            parse_limits: limits,
            clip_stack: Vec::new(),
            current_clip: None,
            clip_bounds: None,
            deferred_clip_bounds: None,
            clip_pixel_spent: 0,
            clip_mask_bytes: 0,
            mask_pool: ClipMaskPool::default(),
            blend_stack: Vec::new(),
            recording_non_isolated: None,
            non_isolated_depth: 0,
            elided_blend_depth: 0,
            direct_blend_replay: false,
            alpha_only_pass: false,
            shape_only_pass: false,
            blend_surface_bytes: 0,
            surface_pool: Vec::new(),
            pooled_surface_bytes: 0,
            peak_blend_surface_bytes: 0,
            skipped_blend_depth: 0,
            render_budget: Some(DEFAULT_RENDER_BUDGET),
            deadline: None,
            over_budget: false,
            soft_mask_planes: HashMap::new(),
            soft_mask_accounting: RetainedMaskAccounting::default(),
            soft_mask_cache_bytes: 0,
            soft_mask_depth: 0,
            tiling_cache: HashMap::new(),
            tiling_cache_bytes: 0,
            tiling_backdrop_cache: HashMap::new(),
            tiling_depth: 0,
            downscaled_images: HashMap::new(),
            glyph_outlines: HashMap::new(),
            glyph_outline_commands: 0,
            type3_glyphs: HashMap::new(),
            type3_glyph_commands: 0,
            type3_glyph_image_bytes: 0,
            aliasing_threshold: None,
            aliasing_limit_hit: false,
            stencil_coverage: false,
            stage_stats: None,
            page_start: None,
        }
    }

    /// Control anti-aliasing for fills, strokes, glyphs, clip/soft masks, and
    /// pattern tiles (modeled after `hayro`'s `aliasing_threshold`).
    ///
    /// `None` (the default) preserves analytical anti-aliasing. `Some(threshold)`
    /// converts anti-aliased geometry coverage `c` (`0..=255`) into bilevel
    /// coverage: pixels with `c > threshold` paint at full coverage (`255`) and
    /// pixels with `c <= threshold` are omitted (`0`). Pattern tiles also switch
    /// to nearest-neighbor sampling when a threshold is set. If even the
    /// smallest coverage band or a required clip mask exceeds the remaining
    /// memory budget, rendering returns [`CpuRenderError::LimitExceeded`].
    pub fn with_aliasing_threshold(mut self, threshold: Option<u8>) -> Self {
        if self.aliasing_threshold != threshold {
            self.aliasing_threshold = threshold;
            self.clear_soft_mask_cache();
            self.tiling_cache.clear();
            self.tiling_cache_bytes = 0;
        }
        self
    }

    /// Configured anti-aliasing coverage threshold (`None` means anti-aliased).
    pub fn aliasing_threshold(&self) -> Option<u8> {
        self.aliasing_threshold
    }

    /// Enable per-stage timing collection (off by default).
    ///
    /// Collection adds clock reads to the render hot path, so a measurement with
    /// it enabled is a slightly slower path than a consumer runs. Benches report
    /// the timing-off run as the headline number and this as a labelled
    /// diagnostic. Retrieve with [`RenderBackend::stage_stats`].
    pub fn with_stage_timing(mut self, enabled: bool) -> Self {
        self.stage_stats = enabled.then(zpdf_render::StageStats::default);
        self
    }

    /// Borrow the in-progress root page surface `(width, height, premultiplied_rgba)`
    /// while a page is open (between `begin_page` and `end_page`) and no
    /// non-passthrough blend group is currently parked on `blend_stack`.
    pub fn current_surface(&self) -> Option<(u32, u32, &[u8])> {
        if self.blend_stack.iter().any(|entry| !entry.passthrough) {
            return None;
        }
        let pixmap = self.pixmap.as_ref()?;
        Some((pixmap.width(), pixmap.height(), pixmap.data()))
    }

    /// Effective device pixel scale currently installed by `begin_page`.
    pub fn current_scale(&self) -> f32 {
        self.scale
    }

    /// Whether the current page exceeded its configured wall-clock
    /// `render_budget` and skipped subsequent paint commands.
    pub fn is_over_budget(&self) -> bool {
        self.over_budget
    }

    /// Update the active page's wall-clock deadline (or `None` to pause
    /// budget tracking while the caller performs unrelated work between
    /// command batches on a long-lived page surface).
    pub fn set_deadline(&mut self, deadline: Option<zpdf_core::time::Instant>) {
        self.deadline = deadline;
    }

    /// Drop all cached soft-mask coverage planes on the current page. Callers
    /// that pass temporary rebased `Arc<DisplayList>` masks to a long-lived
    /// renderer should clear this cache before dropping those temporary `Arc`s
    /// so subsequent allocations cannot reuse an old `Arc::as_ptr` key.
    pub fn clear_soft_mask_cache(&mut self) {
        self.soft_mask_planes.clear();
        self.soft_mask_accounting.clear();
        self.soft_mask_cache_bytes = 0;
    }

    /// Start a stopwatch, or `None` when not collecting. Pair with [`Self::tock`].
    fn tick(&self) -> Option<zpdf_core::time::Instant> {
        self.stage_stats
            .as_ref()
            .map(|_| zpdf_core::time::Instant::now())
    }

    /// Add `start..now` to one bucket. A no-op when `start` is `None` (timing
    /// off), so instrumentation never branches per call site.
    fn tock(
        &mut self,
        start: Option<zpdf_core::time::Instant>,
        bucket: impl FnOnce(&mut zpdf_render::StageStats) -> &mut u64,
    ) {
        if let (Some(start), Some(stats)) = (start, self.stage_stats.as_mut()) {
            *bucket(stats) += start.elapsed().as_nanos() as u64;
        }
    }

    /// Add `n` to one counter, or nothing when not collecting.
    fn count(&mut self, n: u64, counter: impl FnOnce(&mut zpdf_render::StageStats) -> &mut u64) {
        if let Some(stats) = self.stage_stats.as_mut() {
            *counter(stats) += n;
        }
    }

    /// Override the per-page wall-clock render budget (`None` disables it).
    pub fn with_render_budget(mut self, budget: Option<std::time::Duration>) -> Self {
        self.render_budget = budget;
        self
    }

    /// Apply the render-time security budgets from the document being rendered.
    /// The values are copied, so the renderer does not borrow the limits object.
    pub fn with_limits(mut self, limits: &ParseLimits) -> Self {
        self.parse_limits = limits.clone();
        self.max_page_pixels = limits.max_page_pixels;
        self.max_blend_group_depth = limits.max_blend_group_depth as usize;
        self.max_soft_mask_cache_bytes = limits.max_softmask_cache_bytes;
        self
    }

    pub fn with_fonts(mut self, cache: &'a FontCache) -> Self {
        self.font_cache = Some(cache);
        self
    }

    pub fn with_images(mut self, cache: &'a ImageCache) -> Self {
        self.image_cache = Some(cache);
        self
    }

    /// Pixel dimensions of the active page raster (`None` before `begin_page`
    /// or after `end_page`).
    pub fn pixmap_dimensions(&self) -> Option<(u32, u32)> {
        self.pixmap.as_ref().map(|p| (p.width(), p.height()))
    }

    /// Actual raster scale chosen by `begin_page` (after any page-pixel clamp).
    pub fn actual_scale(&self) -> f32 {
        self.scale
    }

    /// True while the renderer is deferring commands inside a recorded
    /// non-isolated non-`Normal` transparency group until its matching
    /// `PopBlendGroup` replays them.
    pub fn is_recording_non_isolated(&self) -> bool {
        self.recording_non_isolated.is_some()
    }

    /// Copy premultiplied RGBA8 pixels from `[x0..x0+width] × [y0..y0+height]`
    /// of the active page raster without ending the page.
    pub fn copy_subrect(&self, x0: u32, y0: u32, width: u32, height: u32) -> Option<Vec<u8>> {
        let pixmap = self.pixmap.as_ref()?;
        let (pw, ph) = (pixmap.width(), pixmap.height());
        if width == 0 || height == 0 || x0.checked_add(width)? > pw || y0.checked_add(height)? > ph
        {
            return None;
        }
        let row_bytes = (width as usize).checked_mul(4)?;
        let total = row_bytes.checked_mul(height as usize)?;
        let stride = (pw as usize).checked_mul(4)?;
        let x_off = (x0 as usize).checked_mul(4)?;
        let src = pixmap.data();
        let mut out = vec![0u8; total];
        for row in 0..height as usize {
            let src_start = (y0 as usize + row) * stride + x_off;
            let dst_start = row * row_bytes;
            out[dst_start..dst_start + row_bytes]
                .copy_from_slice(&src[src_start..src_start + row_bytes]);
        }
        Some(out)
    }

    /// Replace the active page raster's pixels with `premul_rgba` (exact
    /// dimensions required) and mark the whole raster dirty so subsequent blend
    /// groups composite against the seeded backdrop.
    pub fn seed_pixmap(&mut self, width: u32, height: u32, premul_rgba: &[u8]) -> bool {
        let Some(pixmap) = self.pixmap.as_mut() else {
            return false;
        };
        if pixmap.width() != width
            || pixmap.height() != height
            || premul_rgba.len() != pixmap.data().len()
        {
            return false;
        }
        pixmap.data_mut().copy_from_slice(premul_rgba);
        self.dirty = Some(PaintedBounds::whole(width, height));
        true
    }

    /// The scale [`RenderBackend::render_display_list`] rasterizes a page of
    /// `page_rect` at when asked for `scale`: the request itself, or the
    /// reduced scale that fits this renderer's page-pixel budget. `None` when
    /// the page cannot be rendered at all.
    ///
    /// Pass it to `ContentInterpreter::with_image_downscale` when the display
    /// list is interpreted for this renderer: images then arrive already
    /// box-filtered to the size this renderer would filter them to on draw.
    pub fn raster_scale(&self, page_rect: zpdf_core::Rect, scale: f32) -> Option<f32> {
        let info = PageRenderInfo {
            page_rect,
            scale,
            background: Color::white(),
        };
        self.fit_raster(&info).ok().map(|(scale, _, _)| scale)
    }

    /// Raster scale and dimensions for `info` within the page-pixel budget.
    ///
    /// A pathological MediaBox (or a high DPI on a huge page) otherwise demands
    /// a multi-gigabyte Pixmap that aborts the process on the allocation alone,
    /// or makes per-pixel work (fills, blits, per-clip masks) hang. Scaling BOTH
    /// the dimensions and the scale by the same factor keeps geometry
    /// consistent, so the output is a smaller-but-complete render instead of a
    /// crash/timeout.
    fn fit_raster(&self, info: &PageRenderInfo) -> Result<(f32, u32, u32), CpuRenderError> {
        // ceil(), not truncation: a 595x842pt page at 110 DPI is 909.03x1286.6px
        // and must produce a 910x1287 raster (pdfium semantics) so no content is
        // sliced off the right/bottom edges.
        let (w, h) = info.raster_dimensions()?;
        let pixels = w as u64 * h as u64;
        if pixels <= self.max_page_pixels {
            return Ok((info.scale, w, h));
        }
        fit_raster_to_pixel_limit(
            info.page_rect.width(),
            info.page_rect.height(),
            info.scale,
            self.max_page_pixels,
        )
        .ok_or_else(|| {
            CpuRenderError::LimitExceeded(format!(
                "page raster {w}x{h} cannot fit max_page_pixels={}",
                self.max_page_pixels
            ))
        })
    }

    /// Convert PDF Y coordinate (origin bottom-left) to pixel Y (origin top-left),
    /// relative to the active surface's top edge.
    fn flip_y(&self, y: f32) -> f32 {
        (self.rect_y1 - y) * self.scale_y - self.dev_origin_y as f32
    }

    fn to_pixel_x(&self, x: f32) -> f32 {
        (x - self.rect_x0) * self.scale - self.dev_origin_x as f32
    }

    fn stroke_scale(&self) -> f32 {
        if self.scale == self.scale_y {
            self.scale
        } else {
            (self.scale * self.scale_y).sqrt()
        }
    }

    /// Finish a built path, rejecting it (caller then skips the draw) when its
    /// bounds are non-finite or astronomically larger than the target pixmap.
    /// Such geometry — from a degenerate text/CTM matrix or a corrupt coordinate
    /// — overflows tiny-skia's AA blitter row-offset arithmetic and panics with
    /// an out-of-range slice index instead of being clipped. A generous overscan
    /// (64× the longest pixmap side, min 1e6 px) keeps all legitimately
    /// off-page-but-clipped content while dropping only crash-inducing extents.
    fn finish_within_limits(&self, pb: tiny_skia::PathBuilder) -> Option<tiny_skia::Path> {
        let path = pb.finish()?;
        self.check_path_limits(path)
    }

    fn check_path_limits(&self, path: tiny_skia::Path) -> Option<tiny_skia::Path> {
        let b = path.bounds();
        let vals = [b.left(), b.top(), b.right(), b.bottom()];
        if vals.iter().any(|v| !v.is_finite()) {
            tracing::warn!("skipping non-finite path");
            return None;
        }
        let ox = self.dev_origin_x as f32;
        let oy = self.dev_origin_y as f32;
        let root_vals = [b.left() + ox, b.top() + oy, b.right() + ox, b.bottom() + oy];
        let span = self
            .pixmap
            .as_ref()
            .map(|p| p.width().max(p.height()) as f32)
            .unwrap_or(0.0)
            .max(self.root_pixmap_span);
        let limit = (span * 64.0).max(1_000_000.0);
        if root_vals.iter().any(|v| !v.is_finite() || v.abs() > limit) {
            tracing::warn!("skipping out-of-range path bounds={b:?}");
            return None;
        }
        Some(path)
    }

    /// Map `path` into anchored pre-stroke local coordinates `L⁻¹ * (p - origin)`
    /// in `f64` so large page coordinates do not lose `f32` precision or trip
    /// coordinate limits when expanding a non-uniformly transformed stroke.
    fn build_prestroke_skia_path(
        path: &Path,
        linear: [f64; 4],
    ) -> Option<(tiny_skia::Path, f64, f64)> {
        let [a, b, c, d] = linear;
        let det = a * d - b * c;
        if !det.is_finite() || det.abs() <= 1e-18 {
            return None;
        }
        let first = path.points().first()?;
        let (ox, oy) = (first.x, first.y);
        if !ox.is_finite() || !oy.is_finite() {
            return None;
        }
        let inv_det = 1.0 / det;
        let (ia, ib, ic, id) = (d * inv_det, -b * inv_det, -c * inv_det, a * inv_det);
        let map_pt = |p: Point| -> (f32, f32) {
            let dx = p.x - ox;
            let dy = p.y - oy;
            ((ia * dx + ic * dy) as f32, (ib * dx + id * dy) as f32)
        };
        let mut pb = tiny_skia::PathBuilder::new();
        for elem in path {
            match elem {
                PathElement::MoveTo(p) => {
                    let (ux, uy) = map_pt(p);
                    pb.move_to(ux, uy);
                }
                PathElement::LineTo(p) => {
                    let (ux, uy) = map_pt(p);
                    pb.line_to(ux, uy);
                }
                PathElement::CurveTo(c1, c2, end) => {
                    let (x1, y1) = map_pt(c1);
                    let (x2, y2) = map_pt(c2);
                    let (ex, ey) = map_pt(end);
                    pb.cubic_to(x1, y1, x2, y2, ex, ey);
                }
                PathElement::Close => pb.close(),
            }
        }
        Some((pb.finish()?, ox, oy))
    }

    /// Dash and expand in the pen's own coordinate system, then apply the
    /// inner stroke transform, optional Type 3 placement and device mapping.
    /// A dash gap or a zero-length butt-capped stroke yields empty coverage.
    /// Rejected paths return None so clip pushes retain their budget semantics.
    fn transformed_stroke_geometry(
        &self,
        path: &Path,
        style: &StrokeStyle,
        glyph_to_page: Option<&zpdf_core::Matrix>,
    ) -> Option<StrokeGeometry> {
        if style.width == 0.0 && style.dash.is_some() {
            let dashed = Self::dash_path_in_viewport(
                path,
                style,
                &glyph_to_page.copied().unwrap_or_default(),
                self.current_page_bounds(),
                self.scale.max(self.scale_y),
            )?;
            if dashed.is_empty() {
                return Some(StrokeGeometry::Empty);
            }
            return self.build_skia_path(&dashed).map(StrokeGeometry::Hairline);
        }
        let pen = style.normalized_pen();
        let (linear, local_style) = match &pen {
            Some((linear, local)) => (*linear, local),
            None => ([1.0, 0.0, 0.0, 1.0], style),
        };
        let origin = path.points().first()?;
        let [a, b, c, d] = linear;
        let inner = zpdf_core::Matrix::new(a, b, c, d, origin.x, origin.y);
        let to_page = glyph_to_page.map_or(inner, |m| m.concat(&inner));
        let xf = self.stroke_to_device(&to_page)?;
        let max_scale =
            StrokeStyle::max_linear_scale(xf.sx as f64, xf.ky as f64, xf.kx as f64, xf.sy as f64)
                as f32;
        if !max_scale.is_finite() || max_scale <= 1e-9 {
            return None;
        }
        let res_scale = max_scale.clamp(0.01, 1024.0);
        let min_width = (if glyph_to_page.is_some() { 0.5 } else { 1.0 }) / max_scale;
        let placement = glyph_to_page.copied().unwrap_or_default();
        if let Some(view) =
            Self::dash_clip_view(path, style, &placement, self.current_page_bounds())
        {
            let outline = Self::clipped_outline(
                path,
                style,
                &placement,
                view,
                min_width,
                self.scale.max(self.scale_y),
            )?;
            if outline.is_empty() {
                return Some(StrokeGeometry::Empty);
            }
            return self.build_skia_path(&outline).map(StrokeGeometry::Outline);
        }
        let (local, _, _) = Self::build_prestroke_skia_path(path, linear)?;
        let style = local_style;
        let mut stroke = Self::skia_stroke(style, 1.0, min_width);
        let centerline = if let Some(dash) = stroke.dash.take() {
            let Some(dashed) = local.dash(&dash, res_scale) else {
                return Self::dash_within_limit(&local, style.dash.as_ref()?)
                    .then_some(StrokeGeometry::Empty);
            };
            dashed
        } else {
            local
        };
        if style.width.is_finite() && style.width > 0.0 {
            let Some(outline) = centerline.stroke(&stroke, res_scale) else {
                // tiny-skia drops zero-length butt-capped segments. Each dash
                // can be a point even when their combined bounds span the page.
                return (style.cap == LineCap::Butt
                    && Self::control_polygon_within(&centerline, 0.0))
                .then_some(StrokeGeometry::Empty);
            };
            self.check_path_limits(outline.transform(xf)?)
                .map(StrokeGeometry::Outline)
        } else {
            self.check_path_limits(centerline.transform(xf)?)
                .map(StrokeGeometry::Hairline)
        }
    }

    /// tiny-skia returns None both for a gap and when it rejects more than
    /// one million dashes. Only on failure, bound the same count using the
    /// control polygon length. Doubling odd arrays leaves the ratio unchanged.
    fn dash_within_limit(path: &tiny_skia::Path, dash: &DashPattern) -> bool {
        let period = dash.array.iter().map(|&v| f64::from(v)).sum::<f64>();
        Self::control_polygon_within(path, 1_000_000.0 * period * 2.0 / dash.array.len() as f64)
    }

    /// Bound the total length of the control polygons, excluding pen-up moves.
    fn control_polygon_within(path: &tiny_skia::Path, mut remaining: f64) -> bool {
        use tiny_skia::PathSegment::*;
        let mut first = tiny_skia::Point::zero();
        let mut prev = first;
        for segment in path.segments() {
            let (length, end) = match segment {
                MoveTo(p) => {
                    first = p;
                    (0.0, p)
                }
                LineTo(p) => (prev.distance(p), p),
                QuadTo(c, p) => (prev.distance(c) + c.distance(p), p),
                CubicTo(c1, c2, p) => (prev.distance(c1) + c1.distance(c2) + c2.distance(p), p),
                Close => (prev.distance(first), first),
            };
            remaining -= f64::from(length);
            if remaining < 0.0 {
                return false;
            }
            prev = end;
        }
        remaining.is_finite()
    }

    /// Record that the current target surface may have been painted inside
    /// `bounds` (device space), grown by `grow` device pixels to cover what the
    /// rasterizer legitimately overshoots the geometry by.
    ///
    /// Called after every successful draw onto the target, never for drawing
    /// into a scratch raster (whose extent the caller re-establishes itself).
    fn mark_painted(&mut self, bounds: tiny_skia::Rect, grow: f32) {
        let Some((width, height)) = self.pixmap.as_ref().map(|p| (p.width(), p.height())) else {
            return;
        };
        let mut region = Self::drawn_extent(bounds, grow, width, height);
        if let Some(clip) = self.clip_bounds {
            region = region.intersect(clip);
        }
        if region.is_empty() {
            // Provably nothing: entirely off-surface, or entirely outside the clip.
            return;
        }
        self.dirty = Some(match self.dirty {
            Some(dirty) => dirty.union(region),
            None => region,
        });
    }

    fn cull_bounds(&self) -> Option<PaintedBounds> {
        match (self.clip_bounds, self.deferred_clip_bounds) {
            (Some(local), Some(outer)) => Some(local.intersect(outer)),
            (local, outer) => local.or(outer),
        }
    }

    /// Whether a draw with this geometry can change any pixel of the target:
    /// false when its extent ([`Self::drawn_extent`]) lies entirely off the
    /// surface or outside the active clip, whose mask is zero there.
    fn reaches_target(&self, bounds: tiny_skia::Rect, grow: f32) -> bool {
        let Some((width, height)) = self.pixmap.as_ref().map(|p| (p.width(), p.height())) else {
            return false;
        };
        let mut region = Self::drawn_extent(bounds, grow, width, height);
        if let Some(clip) = self.cull_bounds() {
            region = region.intersect(clip);
        }
        !region.is_empty()
    }

    /// Record that the whole target surface may have been painted — for a draw
    /// whose extent cannot be established, or one that merges over the full
    /// raster by construction. Still narrowed by the active clip, which is the
    /// only bound that is known to hold.
    fn mark_all_painted(&mut self) {
        let Some((width, height)) = self.pixmap.as_ref().map(|p| (p.width(), p.height())) else {
            return;
        };
        let mut region = PaintedBounds::whole(width, height);
        if let Some(clip) = self.clip_bounds {
            region = region.intersect(clip);
        }
        if region.is_empty() {
            return;
        }
        self.dirty = Some(match self.dirty {
            Some(dirty) => dirty.union(region),
            None => region,
        });
    }

    /// The conservative device extent of a draw with this geometry: `bounds`
    /// grown by `grow`, clamped to the surface.
    ///
    /// Anything that cannot be bounded — a non-finite coordinate or grow, an
    /// inverted rectangle — degrades to the whole surface, because an extent
    /// that is too small silently drops pixels while one that is too large only
    /// costs time.
    fn drawn_extent(bounds: tiny_skia::Rect, grow: f32, width: u32, height: u32) -> PaintedBounds {
        let (left, top, right, bottom) =
            (bounds.left(), bounds.top(), bounds.right(), bounds.bottom());
        let bounded = left.is_finite()
            && top.is_finite()
            && right.is_finite()
            && bottom.is_finite()
            && grow.is_finite()
            && right >= left
            && bottom >= top;
        if !bounded {
            return PaintedBounds::whole(width, height);
        }
        // Floor/ceil, not round: a pixel whose *cell* the geometry touches
        // receives coverage even when the path's edge lies inside it.
        let grow = grow.max(0.0);
        // Float-to-integer casts saturate at zero and u32::MAX. Apply the
        // surface limit afterwards: converting an integer axis to f32 first
        // can round it either above or below the actual allocated dimension.
        PaintedBounds {
            x0: ((left - grow).floor() as u32).min(width),
            y0: ((top - grow).floor() as u32).min(height),
            x1: ((right + grow).ceil() as u32).min(width),
            y1: ((bottom + grow).ceil() as u32).min(height),
        }
    }

    fn build_skia_path(&self, path: &Path) -> Option<tiny_skia::Path> {
        let mut pb = tiny_skia::PathBuilder::new();
        for elem in path {
            match elem {
                PathElement::MoveTo(p) => {
                    pb.move_to(self.to_pixel_x(p.x as f32), self.flip_y(p.y as f32));
                }
                PathElement::LineTo(p) => {
                    pb.line_to(self.to_pixel_x(p.x as f32), self.flip_y(p.y as f32));
                }
                PathElement::CurveTo(c1, c2, end) => {
                    pb.cubic_to(
                        self.to_pixel_x(c1.x as f32),
                        self.flip_y(c1.y as f32),
                        self.to_pixel_x(c2.x as f32),
                        self.flip_y(c2.y as f32),
                        self.to_pixel_x(end.x as f32),
                        self.flip_y(end.y as f32),
                    );
                }
                PathElement::Close => {
                    pb.close();
                }
            }
        }
        self.finish_within_limits(pb)
    }

    fn prepare_gradient_paint(
        &self,
        gradient: &GradientPaint,
        alpha: f32,
    ) -> Option<tiny_skia::Paint<'static>> {
        let opacity = unit(alpha);
        if opacity <= 0.0 || gradient.stops.is_empty() {
            return None;
        }
        let page_to_dev = zpdf_core::Matrix::new(
            self.scale as f64,
            0.0,
            0.0,
            -(self.scale_y as f64),
            -(self.rect_x0 as f64) * self.scale as f64 - self.dev_origin_x as f64,
            (self.rect_y1 as f64) * self.scale_y as f64 - self.dev_origin_y as f64,
        );
        let m = page_to_dev.concat(&gradient.transform);
        let transform = tiny_skia::Transform::from_row(
            m.a as f32, m.b as f32, m.c as f32, m.d as f32, m.e as f32, m.f as f32,
        );
        if !transform.is_finite() || transform.invert().is_none() {
            return None;
        }
        let stops: Vec<tiny_skia::GradientStop> = gradient
            .stops
            .iter()
            .filter_map(|s| {
                let pos = if s.offset.is_finite() {
                    s.offset.clamp(0.0, 1.0)
                } else {
                    return None;
                };
                let c = tiny_skia::Color::from_rgba(
                    unit(s.color.r),
                    unit(s.color.g),
                    unit(s.color.b),
                    unit(s.color.a) * opacity,
                )?;
                Some(tiny_skia::GradientStop::new(pos, c))
            })
            .collect();
        if stops.is_empty() {
            return None;
        }
        let shader = match gradient.kind {
            GradientKind::Linear { x0, y0, x1, y1 } => tiny_skia::LinearGradient::new(
                tiny_skia::Point::from_xy(x0 as f32, y0 as f32),
                tiny_skia::Point::from_xy(x1 as f32, y1 as f32),
                stops,
                tiny_skia::SpreadMode::Pad,
                transform,
            )?,
            GradientKind::Radial {
                x0,
                y0,
                r0,
                x1,
                y1,
                r1,
            } => tiny_skia::RadialGradient::new(
                tiny_skia::Point::from_xy(x0 as f32, y0 as f32),
                r0 as f32,
                tiny_skia::Point::from_xy(x1 as f32, y1 as f32),
                r1 as f32,
                stops,
                tiny_skia::SpreadMode::Pad,
                transform,
            )?,
        };
        Some(tiny_skia::Paint {
            shader,
            anti_alias: true,
            ..Default::default()
        })
    }

    #[inline]
    fn threshold_coverage(cov: u8, threshold: u8) -> u8 {
        if cov > threshold {
            255
        } else {
            0
        }
    }

    /// The direct backdrop callbacks paint opaque white into a cleared band.
    /// Threshold here, before any per-command opacity can enter the buffer.
    fn threshold_white_shape(target: &mut tiny_skia::Pixmap, threshold: Option<u8>) {
        if let Some(t) = threshold {
            for px in target.data_mut().as_chunks_mut::<4>().0 {
                *px = [Self::threshold_coverage(px[3], t); 4];
            }
        }
    }

    fn check_aliasing_limit(&self) -> Result<(), CpuRenderError> {
        if self.aliasing_limit_hit {
            return Err(CpuRenderError::LimitExceeded(
                "insufficient scratch space for the requested aliasing threshold".into(),
            ));
        }
        Ok(())
    }

    fn nested_clip_bytes(&self) -> u64 {
        if self.aliasing_threshold.is_some() {
            self.clip_mask_bytes
        } else {
            0
        }
    }

    /// Paint passing pixel runs in target coordinates so shaders, object
    /// opacity and the active clip need no band-local copies or transforms.
    fn paint_thresholded(
        &mut self,
        source: CoverageSource<'_>,
        bounds: tiny_skia::Rect,
        grow: f32,
        paint: &tiny_skia::Paint<'_>,
        threshold: u8,
    ) -> bool {
        let Some(target) = self.pixmap.as_ref() else {
            return false;
        };
        let extent = Self::drawn_extent(bounds, grow, target.width(), target.height());
        let mut ink = paint.clone();
        ink.anti_alias = false;
        self.thresholded_runs(source, extent, threshold, |target, clip, x, y, len| {
            if let Some(rect) = tiny_skia::Rect::from_xywh(x as f32, y as f32, len as f32, 1.0) {
                target.fill_rect(rect, &ink, tiny_skia::Transform::identity(), clip);
            }
        })
    }

    /// Visit passing spans in target coordinates, keeping just one band alive.
    /// When even a scanline won't fit, split horizontally as well.
    fn thresholded_runs(
        &mut self,
        source: CoverageSource<'_>,
        mut region: PaintedBounds,
        threshold: u8,
        mut emit: impl FnMut(&mut tiny_skia::Pixmap, Option<&tiny_skia::Mask>, u32, u32, u32),
    ) -> bool {
        if let Some(clip) = self.clip_bounds {
            region = region.intersect(clip);
        }
        if threshold == 255 || region.is_empty() {
            return false;
        }

        let mask_room = MAX_CLIP_MASK_BYTES.saturating_sub(self.clip_mask_bytes);
        let use_mask = matches!(source, CoverageSource::Fill(..)) && mask_room > 0;
        let room = if use_mask {
            mask_room
        } else {
            MAX_BLEND_SURFACE_BYTES.saturating_sub(self.blend_surface_bytes) / 4
        };
        let capacity = room.min(MAX_COVERAGE_BAND_BYTES / 4) as u32;
        // tiny-skia insets the clip by one pixel on every side when
        // rasterizing a clipped hairline. An empty inset drops the stroke.
        let hairline = matches!(&source, CoverageSource::Stroke(_, stroke) if stroke.width <= 1.0);
        let min_side = if hairline { 3 } else { 1 };
        if capacity < min_side * min_side {
            self.aliasing_limit_hit = true;
            return false;
        }
        let width = region.x1 - region.x0;
        let height = region.y1 - region.y0;
        let bw = width.max(min_side).min(capacity / min_side);
        let bh = height.max(min_side).min(capacity / bw);
        // Keep the hairline filter's neighbours at internal band boundaries.
        // Only the inner pixels are emitted, so no coverage is painted twice.
        let pad_x = u32::from(hairline && bw < width);
        let pad_y = u32::from(hairline && bh < height);
        let step_x = bw - 2 * pad_x;
        let step_y = bh - 2 * pad_y;
        let pixels = u64::from(bw) * u64::from(bh);
        if !use_mask && !self.surface_room(pixels * 4) {
            self.aliasing_limit_hit = true;
            return false;
        }
        let Some(target) = self.pixmap.as_mut() else {
            return false;
        };
        let mut band = match source {
            CoverageSource::Fill(path, rule) if use_mask => {
                let Some(mask) = tiny_skia::Mask::new(bw, bh) else {
                    self.aliasing_limit_hit = true;
                    return false;
                };
                self.clip_mask_bytes += pixels;
                CoverageBand::Alpha(mask, path, rule)
            }
            _ => {
                let Some(surface) = tiny_skia::Pixmap::new(bw, bh) else {
                    self.aliasing_limit_hit = true;
                    return false;
                };
                self.blend_surface_bytes += pixels * 4;
                CoverageBand::Rgba(surface, source)
            }
        };

        let mut painted = false;
        'bands: for y in (region.y0..region.y1).step_by(step_y as usize) {
            for x in (region.x0..region.x1).step_by(step_x as usize) {
                if self
                    .deadline
                    .is_some_and(|end| zpdf_core::time::Instant::now() >= end)
                {
                    self.over_budget = true;
                    break 'bands;
                }
                let (samples, stride) =
                    band.samples(x as f32 - pad_x as f32, y as f32 - pad_y as f32);
                let w = step_x.min(region.x1 - x) as usize;
                let h = step_y.min(region.y1 - y) as usize;
                for (dy, row) in samples
                    .chunks_exact(bw as usize * stride)
                    .skip(pad_y as usize)
                    .take(h)
                    .enumerate()
                {
                    let alpha = &row[(pad_x as usize + 1) * stride - 1..];
                    let mut i = 0;
                    while i < w {
                        while i < w && alpha[i * stride] <= threshold {
                            i += 1;
                        }
                        let start = i;
                        while i < w && alpha[i * stride] > threshold {
                            i += 1;
                        }
                        if i > start {
                            emit(
                                target,
                                self.current_clip.as_ref(),
                                x + start as u32,
                                y + dy as u32,
                                (i - start) as u32,
                            );
                            painted = true;
                        }
                    }
                }
            }
        }
        match band {
            CoverageBand::Alpha(..) => self.clip_mask_bytes -= pixels,
            CoverageBand::Rgba(..) => self.blend_surface_bytes -= pixels * 4,
        }
        painted
    }

    fn fill_path_with_threshold(
        &mut self,
        path: &tiny_skia::Path,
        paint: &tiny_skia::Paint<'_>,
        rule: tiny_skia::FillRule,
    ) -> bool {
        if let Some(t) = self.aliasing_threshold {
            return self.paint_thresholded(
                CoverageSource::Fill(path, rule),
                path.bounds(),
                1.0,
                paint,
                t,
            );
        }
        let Some(pixmap) = self.pixmap.as_mut() else {
            return false;
        };
        pixmap.fill_path(
            path,
            paint,
            rule,
            tiny_skia::Transform::identity(),
            self.current_clip.as_ref(),
        );
        true
    }

    fn stroke_path_with_threshold(
        &mut self,
        path: &tiny_skia::Path,
        paint: &tiny_skia::Paint<'_>,
        stroke: &tiny_skia::Stroke,
        grow: f32,
    ) -> bool {
        if let Some(t) = self.aliasing_threshold {
            return self.paint_thresholded(
                CoverageSource::Stroke(path, stroke),
                path.bounds(),
                grow,
                paint,
                t,
            );
        }
        let Some(pixmap) = self.pixmap.as_mut() else {
            return false;
        };
        pixmap.stroke_path(
            path,
            paint,
            stroke,
            tiny_skia::Transform::identity(),
            self.current_clip.as_ref(),
        );
        true
    }

    fn skia_color(color: &Color, alpha: f32) -> tiny_skia::Color {
        tiny_skia::Color::from_rgba8(
            (color.r * 255.0).round() as u8,
            (color.g * 255.0).round() as u8,
            (color.b * 255.0).round() as u8,
            (color.a * alpha * 255.0).round() as u8,
        )
    }

    fn color_to_paint(color: &Color, alpha: f32) -> tiny_skia::Paint<'static> {
        tiny_skia::Paint {
            shader: tiny_skia::Shader::SolidColor(Self::skia_color(color, alpha)),
            anti_alias: true,
            ..Default::default()
        }
    }

    fn fill_rule_to_skia(rule: &FillRule) -> tiny_skia::FillRule {
        match rule {
            FillRule::NonZero => tiny_skia::FillRule::Winding,
            FillRule::EvenOdd => tiny_skia::FillRule::EvenOdd,
        }
    }

    /// Cached per-page check of `tiling.is_backdrop_dependent()`, keyed by
    /// `Arc::as_ptr(&tiling.commands)` while keeping the `Arc` alive.
    fn tiling_is_backdrop_dependent(&mut self, tiling: &TilingPattern) -> bool {
        let ptr = Arc::as_ptr(&tiling.commands) as *const () as usize;
        if let Some(&(_, dep)) = self.tiling_backdrop_cache.get(&ptr) {
            return dep;
        }
        let dep = tiling.is_backdrop_dependent();
        if self.tiling_backdrop_cache.len() >= 256 {
            self.tiling_backdrop_cache.clear();
        }
        self.tiling_backdrop_cache
            .insert(ptr, (Arc::clone(&tiling.commands), dep));
        dep
    }

    /// Rasterize (or look up in `tiling_cache`) the single cell of `tiling`
    /// into a tile pixmap snapped to whole device pixels, and return the
    /// pattern shader parameters (`pixmap`, `transform`, `quality`, `opacity`).
    fn prepare_tiling_paint(
        &mut self,
        tiling: &TilingPattern,
        alpha: f32,
    ) -> Option<(
        Arc<tiny_skia::Pixmap>,
        tiny_skia::Transform,
        tiny_skia::FilterQuality,
        f32,
    )> {
        self.prepare_tiling_paint_for(
            tiling,
            &tiling.commands,
            0,
            None,
            BlendMode::Normal,
            None,
            alpha,
        )
        .map(|(pixmap, transform, quality, opacity, _)| (pixmap, transform, quality, opacity))
    }

    /// Rasterize (or look up in `tiling_cache`) either the whole cell
    /// (`segment_index == 0`) or one blend-mode slice (`segment_index == i + 1`)
    /// of `tiling` into a tile pixmap snapped to whole device pixels. When
    /// `overlap_shift` is `Some((di, dj))`, only that single neighbor copy is
    /// rasterized so overlapping backdrop-dependent cells can composite each
    /// neighbor copy separately in painter's order. When `overlap_shift` is
    /// `None` and `copy_blend_mode` is an associative per-copy mode
    /// (`Multiply`/`Screen`/`Darken`/`Lighten`), overlapping copies are
    /// composited into the tile with `copy_blend_mode` so repeated per-copy
    /// blending is preserved even when flattening past the pass budget.
    #[allow(clippy::too_many_arguments)]
    fn prepare_tiling_paint_for(
        &mut self,
        tiling: &TilingPattern,
        commands: &DisplayList,
        segment_index: usize,
        overlap_shift: Option<(i64, i64)>,
        copy_blend_mode: BlendMode,
        copy_filter_bounds: Option<zpdf_core::Rect>,
        alpha: f32,
    ) -> Option<PreparedTilingPaint> {
        if self.tiling_depth >= MAX_TILING_DEPTH || commands.commands.is_empty() {
            return None;
        }
        let opacity = unit(alpha);
        if opacity <= 0.0 {
            return None;
        }
        let bbox = tiling.bbox.normalize();
        let (bx0, by0) = (bbox.x0, bbox.y0);
        let (bw, bh) = (bbox.width(), bbox.height());
        let (x_step, y_step) = (tiling.x_step, tiling.y_step);
        if ![bx0, by0, bw, bh, x_step, y_step]
            .iter()
            .all(|v| v.is_finite())
            || bw <= 0.0
            || bh <= 0.0
            || x_step == 0.0
            || y_step == 0.0
        {
            return None;
        }
        let abs_x = x_step.abs();
        let abs_y = y_step.abs();

        // Compose page→device (PDF Y-up → device Y-down) with pattern→page.
        let page_to_dev = zpdf_core::Matrix::new(
            self.scale as f64,
            0.0,
            0.0,
            -(self.scale_y as f64),
            -(self.rect_x0 as f64) * self.scale as f64 - self.dev_origin_x as f64,
            (self.rect_y1 as f64) * self.scale_y as f64 - self.dev_origin_y as f64,
        );
        let pat_to_dev = page_to_dev.concat(&tiling.matrix);
        if ![
            pat_to_dev.a,
            pat_to_dev.b,
            pat_to_dev.c,
            pat_to_dev.d,
            pat_to_dev.e,
            pat_to_dev.f,
        ]
        .iter()
        .all(|v| v.is_finite())
        {
            return None;
        }
        let det = pat_to_dev.a * pat_to_dev.d - pat_to_dev.b * pat_to_dev.c;
        if !det.is_finite() || det.abs() < 1e-12 {
            return None;
        }

        let len_x = (pat_to_dev.a * abs_x).hypot(pat_to_dev.b * abs_x);
        let len_y = (pat_to_dev.c * abs_y).hypot(pat_to_dev.d * abs_y);
        if !len_x.is_finite() || !len_y.is_finite() || len_x <= 0.0 || len_y <= 0.0 {
            return None;
        }

        // Snap the repeating period to whole device pixels within safety caps.
        let mut tw_f = len_x.round().max(1.0);
        let mut th_f = len_y.round().max(1.0);
        let max_dim = tw_f.max(th_f);
        if max_dim > MAX_TILING_TILE_DIM as f64 {
            let s = MAX_TILING_TILE_DIM as f64 / max_dim;
            tw_f = (tw_f * s).floor().max(1.0);
            th_f = (th_f * s).floor().max(1.0);
        }
        if tw_f * th_f > MAX_TILING_TILE_PIXELS as f64 {
            let s = (MAX_TILING_TILE_PIXELS as f64 / (tw_f * th_f)).sqrt();
            tw_f = (tw_f * s).floor().max(1.0);
            th_f = (th_f * s).floor().max(1.0);
        }
        let tile_w = tw_f as u32;
        let tile_h = th_f as u32;

        // Map tile-pixel space [0, tile_w] × [0, tile_h] back to the fundamental
        // pattern-space period [bx0, bx0 + abs_x] × [by0, by0 + abs_y], then to
        // device pixels. Keeps the exact PDF repeat period across huge pages
        // (zero cumulative phase drift) while filling the snapped tile edge-to-edge.
        let tile_to_pat = zpdf_core::Matrix::new(
            abs_x / tile_w as f64,
            0.0,
            0.0,
            -abs_y / tile_h as f64,
            bx0,
            by0 + abs_y,
        );
        let m = pat_to_dev.concat(&tile_to_pat);
        let transform = tiny_skia::Transform::from_row(
            m.a as f32, m.b as f32, m.c as f32, m.d as f32, m.e as f32, m.f as f32,
        );
        if !transform.is_finite() || transform.invert().is_none() {
            return None;
        }
        let exact_1to1 = (m.a - 1.0).abs() < 1e-4
            && m.b.abs() < 1e-4
            && m.c.abs() < 1e-4
            && (m.d - 1.0).abs() < 1e-4
            && (m.e - m.e.round()).abs() < 1e-4
            && (m.f - m.f.round()).abs() < 1e-4;
        let quality = if exact_1to1 || self.aliasing_threshold.is_some() {
            tiny_skia::FilterQuality::Nearest
        } else {
            tiny_skia::FilterQuality::Bilinear
        };

        let combine_copies = overlap_shift.is_none()
            && matches!(
                copy_blend_mode,
                BlendMode::Multiply | BlendMode::Screen | BlendMode::Darken | BlendMode::Lighten
            );
        let key_mode = if combine_copies {
            copy_blend_mode
        } else {
            BlendMode::Normal
        };
        let blend_depth = self.logical_blend_depth();
        let key = TilingCacheKey::new(
            tiling,
            segment_index,
            overlap_shift,
            key_mode,
            tile_w,
            tile_h,
            blend_depth,
        );
        let (tile_pixmap, uniform_opaque) = if let Some(cached) = self.tiling_cache.get(&key) {
            (Arc::clone(&cached.pixmap), cached.uniform_opaque)
        } else {
            let tile_bytes = tile_w as u64 * tile_h as u64 * 4;
            if !self.surface_room(tile_bytes) {
                tracing::warn!("tiling pattern cell {tile_w}x{tile_h} exceeds memory budget");
                return None;
            }
            let target = tiny_skia::Pixmap::new(tile_w, tile_h)?;
            let cell_scale_x = (tile_w as f64 / abs_x) as f32;
            let cell_scale_y = (tile_h as f64 / abs_y) as f32;
            if !cell_scale_x.is_finite()
                || !cell_scale_y.is_finite()
                || cell_scale_x <= 0.0
                || cell_scale_y <= 0.0
            {
                return None;
            }

            // When `/BBox` exceeds `|XStep|` or `|YStep|`, draw every neighbor
            // copy whose painted ink overlaps the fundamental period (or just
            // `overlap_shift` when compositing overlapping blend copies).
            let (di_range, dj_range) = match overlap_shift {
                Some((di, dj)) => (di..=di, dj..=dj),
                None => {
                    let overlap = tiling.overlap_copy_ranges();
                    if overlap.truncated {
                        tracing::warn!(
                            "tiling pattern overlapping cell copies exceed {}; clamping",
                            zpdf_display_list::MAX_TILING_OVERLAP_COPIES
                        );
                    }
                    (overlap.di, overlap.dj)
                }
            };

            let mut sub = CpuRenderer {
                pixmap: Some(target),
                dirty: None,
                scale: cell_scale_x,
                scale_y: cell_scale_y,
                rect_x0: bx0 as f32,
                rect_y0: by0 as f32,
                rect_y1: (by0 + abs_y) as f32,
                dev_origin_x: 0,
                dev_origin_y: 0,
                root_pixmap_span: 0.0,
                font_cache: self.font_cache,
                image_cache: self.image_cache,
                max_page_pixels: self.max_page_pixels,
                max_blend_group_depth: self.max_blend_group_depth,
                max_soft_mask_cache_bytes: self.max_soft_mask_cache_bytes,
                parse_limits: self.parse_limits.clone(),
                clip_stack: Vec::new(),
                current_clip: None,
                clip_bounds: None,
                deferred_clip_bounds: None,
                clip_pixel_spent: 0,
                clip_mask_bytes: self.nested_clip_bytes(),
                mask_pool: ClipMaskPool::default(),
                blend_stack: Vec::new(),
                recording_non_isolated: None,
                non_isolated_depth: 0,
                elided_blend_depth: 0,
                direct_blend_replay: self.direct_blend_replay,
                alpha_only_pass: false,
                shape_only_pass: false,
                blend_surface_bytes: self
                    .blend_surface_bytes
                    .saturating_add(self.pooled_surface_bytes)
                    .saturating_add(tile_bytes),
                surface_pool: Vec::new(),
                pooled_surface_bytes: 0,
                peak_blend_surface_bytes: 0,
                skipped_blend_depth: 0,
                render_budget: self.render_budget,
                deadline: self.deadline,
                over_budget: self.over_budget,
                soft_mask_planes: HashMap::new(),
                soft_mask_accounting: RetainedMaskAccounting::default(),
                soft_mask_cache_bytes: 0,
                soft_mask_depth: blend_depth,
                tiling_cache: HashMap::new(),
                tiling_cache_bytes: 0,
                tiling_backdrop_cache: HashMap::new(),
                tiling_depth: self.tiling_depth.saturating_add(1),
                downscaled_images: HashMap::new(),
                glyph_outlines: HashMap::new(),
                glyph_outline_commands: 0,
                type3_glyphs: HashMap::new(),
                type3_glyph_commands: 0,
                type3_glyph_image_bytes: 0,
                aliasing_threshold: self.aliasing_threshold,
                aliasing_limit_hit: false,
                stencil_coverage: false,
                stage_stats: None,
                page_start: None,
            };

            let mut drew_any = false;
            for dj in dj_range {
                for di in di_range.clone() {
                    if sub.over_budget {
                        break;
                    }
                    if let Some(b) = copy_filter_bounds {
                        let dx = di as f64 * x_step;
                        let dy = dj as f64 * y_step;
                        if b.x1 + dx <= bx0 + 1e-9
                            || b.x0 + dx >= bx0 + abs_x - 1e-9
                            || b.y1 + dy <= by0 + 1e-9
                            || b.y0 + dy >= by0 + abs_y - 1e-9
                        {
                            continue;
                        }
                    }
                    // Soft-mask planes are rasterized in `sub`'s device coordinates
                    // (`rect_x0`, `rect_y1`); invalidate before shifting the origin.
                    if !sub.soft_mask_planes.is_empty() {
                        sub.clear_soft_mask_cache();
                    }
                    sub.rect_x0 = (bx0 - di as f64 * x_step) as f32;
                    sub.rect_y0 = (by0 - dj as f64 * y_step) as f32;
                    sub.rect_y1 = (by0 + abs_y - dj as f64 * y_step) as f32;
                    let wrapped = combine_copies && drew_any;
                    if wrapped {
                        sub.push_blend_group(copy_blend_mode, true, false, 1.0, None);
                    }
                    let base_blends = sub.blend_stack.len();
                    let _ = sub.execute_commands(&commands.commands);
                    while !sub.clip_stack.is_empty() {
                        sub.pop_clip();
                    }
                    while sub.blend_stack.len() > base_blends {
                        sub.pop_blend_group();
                    }
                    if wrapped {
                        if sub.skipped_blend_depth > 0 {
                            sub.skipped_blend_depth -= 1;
                        } else {
                            sub.pop_blend_group();
                        }
                    }
                    drew_any = true;
                }
            }
            self.aliasing_limit_hit |= sub.aliasing_limit_hit;
            if sub.over_budget {
                self.over_budget = true;
            }
            let rendered = Arc::new(sub.pixmap.take()?);
            let uniform_opaque = pixmap_uniform_opaque(&rendered);
            if !sub.over_budget && tile_bytes <= MAX_TILING_CACHE_BYTES {
                if self.tiling_cache_bytes.saturating_add(tile_bytes) > MAX_TILING_CACHE_BYTES {
                    self.tiling_cache.clear();
                    self.tiling_cache_bytes = 0;
                }
                self.tiling_cache.insert(
                    key,
                    CachedTilingPixmap {
                        _commands: Arc::clone(&tiling.commands),
                        pixmap: Arc::clone(&rendered),
                        uniform_opaque,
                    },
                );
                self.tiling_cache_bytes = self.tiling_cache_bytes.saturating_add(tile_bytes);
            }
            (rendered, uniform_opaque)
        };

        Some((tile_pixmap, transform, quality, opacity, uniform_opaque))
    }

    /// Collapse an affine overlapping dense backdrop-dependent tiling pattern
    /// whose per-copy pass count exceeds [`MAX_DENSE_TILING_BLEND_PASSES`] into
    /// three repeating sample tiles `(tile_trans, tile0, tile1)` evaluated in
    /// **exact per-copy draw order** onto transparent (`(T, a_t)`), opaque black
    /// (`K`), and opaque white (`K + M`). Applying:
    ///
    /// - `out_a = a_t + (1 - a_t) * B_a`
    /// - `out_rgb = (1 - B_a) * T + B_a * K + M * B_rgb`
    ///
    /// reproduces any sequence of `Normal` / `Multiply` / `Screen` /
    /// `OpacityGroup` steps in a single pass across arbitrary target alpha
    /// (transparent, translucent, and opaque) without reordering copies.
    /// Returns `None` without caching if pass or wall-clock budgets are
    /// exhausted so partial tiles are never cached as complete.
    fn prepare_tiling_affine_tiles(
        &mut self,
        tiling: &TilingPattern,
        steps: &[TilingBlendStep],
    ) -> Option<PreparedAffineTiles> {
        const MAX_AFFINE_TILE_PASSES: usize = 65_536;
        if self.tiling_depth >= MAX_TILING_DEPTH || steps.is_empty() {
            return None;
        }
        let bbox = tiling.bbox.normalize();
        let (bx0, by0) = (bbox.x0, bbox.y0);
        let (bw, bh) = (bbox.width(), bbox.height());
        let (x_step, y_step) = (tiling.x_step, tiling.y_step);
        if ![bx0, by0, bw, bh, x_step, y_step]
            .iter()
            .all(|v| v.is_finite())
            || bw <= 0.0
            || bh <= 0.0
            || x_step == 0.0
            || y_step == 0.0
        {
            return None;
        }
        let abs_x = x_step.abs();
        let abs_y = y_step.abs();
        let page_to_dev = zpdf_core::Matrix::new(
            self.scale as f64,
            0.0,
            0.0,
            -(self.scale_y as f64),
            -(self.rect_x0 as f64) * self.scale as f64 - self.dev_origin_x as f64,
            (self.rect_y1 as f64) * self.scale_y as f64 - self.dev_origin_y as f64,
        );
        let pat_to_dev = page_to_dev.concat(&tiling.matrix);
        if ![
            pat_to_dev.a,
            pat_to_dev.b,
            pat_to_dev.c,
            pat_to_dev.d,
            pat_to_dev.e,
            pat_to_dev.f,
        ]
        .iter()
        .all(|v| v.is_finite())
        {
            return None;
        }
        let det = pat_to_dev.a * pat_to_dev.d - pat_to_dev.b * pat_to_dev.c;
        if !det.is_finite() || det.abs() < 1e-12 {
            return None;
        }
        let len_x = (pat_to_dev.a * abs_x).hypot(pat_to_dev.b * abs_x);
        let len_y = (pat_to_dev.c * abs_y).hypot(pat_to_dev.d * abs_y);
        if !len_x.is_finite() || !len_y.is_finite() || len_x <= 0.0 || len_y <= 0.0 {
            return None;
        }
        let mut tw_f = len_x.round().max(1.0);
        let mut th_f = len_y.round().max(1.0);
        let max_dim = tw_f.max(th_f);
        if max_dim > MAX_TILING_TILE_DIM as f64 {
            let s = MAX_TILING_TILE_DIM as f64 / max_dim;
            tw_f = (tw_f * s).floor().max(1.0);
            th_f = (th_f * s).floor().max(1.0);
        }
        if tw_f * th_f > MAX_TILING_TILE_PIXELS as f64 {
            let s = (MAX_TILING_TILE_PIXELS as f64 / (tw_f * th_f)).sqrt();
            tw_f = (tw_f * s).floor().max(1.0);
            th_f = (th_f * s).floor().max(1.0);
        }
        let tile_w = tw_f as u32;
        let tile_h = th_f as u32;

        let tile_to_pat = zpdf_core::Matrix::new(
            abs_x / tile_w as f64,
            0.0,
            0.0,
            -abs_y / tile_h as f64,
            bx0,
            by0 + abs_y,
        );
        let m = pat_to_dev.concat(&tile_to_pat);
        let transform = tiny_skia::Transform::from_row(
            m.a as f32, m.b as f32, m.c as f32, m.d as f32, m.e as f32, m.f as f32,
        );
        if !transform.is_finite() || transform.invert().is_none() {
            return None;
        }
        let exact_1to1 = (m.a - 1.0).abs() < 1e-4
            && m.b.abs() < 1e-4
            && m.c.abs() < 1e-4
            && (m.d - 1.0).abs() < 1e-4
            && (m.e - m.e.round()).abs() < 1e-4
            && (m.f - m.f.round()).abs() < 1e-4;
        let quality = if exact_1to1 || self.aliasing_threshold.is_some() {
            tiny_skia::FilterQuality::Nearest
        } else {
            tiny_skia::FilterQuality::Bilinear
        };

        let blend_depth = self.logical_blend_depth();
        let trans_key = TilingCacheKey::new(
            tiling,
            usize::MAX - 2,
            None,
            BlendMode::Normal,
            tile_w,
            tile_h,
            blend_depth,
        );
        let k_key = TilingCacheKey::new(
            tiling,
            usize::MAX - 1,
            None,
            BlendMode::Multiply,
            tile_w,
            tile_h,
            blend_depth,
        );
        let f1_key = TilingCacheKey::new(
            tiling,
            usize::MAX,
            None,
            BlendMode::Screen,
            tile_w,
            tile_h,
            blend_depth,
        );
        if let (Some(trans_entry), Some(k_entry), Some(f1_entry)) = (
            self.tiling_cache.get(&trans_key),
            self.tiling_cache.get(&k_key),
            self.tiling_cache.get(&f1_key),
        ) {
            return Some(PreparedAffineTiles {
                trans: Arc::clone(&trans_entry.pixmap),
                k: Arc::clone(&k_entry.pixmap),
                f1: Arc::clone(&f1_entry.pixmap),
                transform,
                quality,
            });
        }

        let tile_bytes = tile_w as u64 * tile_h as u64 * 4;
        if !self.surface_room(tile_bytes.saturating_mul(3)) {
            return None;
        }
        let cell_scale_x = (tile_w as f64 / abs_x) as f32;
        let cell_scale_y = (tile_h as f64 / abs_y) as f32;
        if !cell_scale_x.is_finite()
            || !cell_scale_y.is_finite()
            || cell_scale_x <= 0.0
            || cell_scale_y <= 0.0
        {
            return None;
        }

        let overlap = tiling.overlap_copy_ranges();
        let nested_clip_bytes = self.nested_clip_bytes();
        let make_sub = |target: tiny_skia::Pixmap| CpuRenderer {
            pixmap: Some(target),
            dirty: None,
            scale: cell_scale_x,
            scale_y: cell_scale_y,
            rect_x0: bx0 as f32,
            rect_y0: by0 as f32,
            rect_y1: (by0 + abs_y) as f32,
            dev_origin_x: 0,
            dev_origin_y: 0,
            root_pixmap_span: 0.0,
            font_cache: self.font_cache,
            image_cache: self.image_cache,
            max_page_pixels: self.max_page_pixels,
            max_blend_group_depth: self.max_blend_group_depth,
            max_soft_mask_cache_bytes: self.max_soft_mask_cache_bytes,
            parse_limits: self.parse_limits.clone(),
            clip_stack: Vec::new(),
            current_clip: None,
            clip_bounds: None,
            deferred_clip_bounds: None,
            clip_pixel_spent: 0,
            clip_mask_bytes: nested_clip_bytes,
            mask_pool: ClipMaskPool::default(),
            blend_stack: Vec::new(),
            recording_non_isolated: None,
            non_isolated_depth: 0,
            elided_blend_depth: 0,
            direct_blend_replay: self.direct_blend_replay,
            alpha_only_pass: false,
            shape_only_pass: false,
            blend_surface_bytes: self
                .blend_surface_bytes
                .saturating_add(self.pooled_surface_bytes)
                .saturating_add(tile_bytes.saturating_mul(3)),
            surface_pool: Vec::new(),
            pooled_surface_bytes: 0,
            peak_blend_surface_bytes: 0,
            skipped_blend_depth: 0,
            render_budget: self.render_budget,
            deadline: self.deadline,
            over_budget: self.over_budget,
            soft_mask_planes: HashMap::new(),
            soft_mask_accounting: RetainedMaskAccounting::default(),
            soft_mask_cache_bytes: 0,
            soft_mask_depth: blend_depth,
            tiling_cache: HashMap::new(),
            tiling_cache_bytes: 0,
            tiling_backdrop_cache: HashMap::new(),
            tiling_depth: self.tiling_depth.saturating_add(1),
            downscaled_images: HashMap::new(),
            glyph_outlines: HashMap::new(),
            glyph_outline_commands: 0,
            type3_glyphs: HashMap::new(),
            type3_glyph_commands: 0,
            type3_glyph_image_bytes: 0,
            aliasing_threshold: self.aliasing_threshold,
            aliasing_limit_hit: false,
            stencil_coverage: false,
            stage_stats: None,
            page_start: None,
        };

        #[allow(clippy::too_many_arguments)]
        fn exec_steps_on_tile(
            sub: &mut CpuRenderer,
            tiling: &TilingPattern,
            steps: &[TilingBlendStep],
            di: i64,
            dj: i64,
            seed_is_opaque: bool,
            remaining: &mut usize,
            exhausted: &mut bool,
        ) {
            for step in steps {
                if sub.over_budget || *exhausted {
                    return;
                }
                match step {
                    TilingBlendStep::Segment(seg) => {
                        if !seg.intersects_period(tiling, di, dj) {
                            continue;
                        }
                        if seed_is_opaque && seg.is_identity_on_opaque() {
                            continue;
                        }
                        if *remaining == 0 {
                            *exhausted = true;
                            return;
                        }
                        *remaining -= 1;
                        let wrap = seg.blend_mode != BlendMode::Normal;
                        if wrap {
                            sub.push_blend_group(seg.blend_mode, true, false, 1.0, None);
                        }
                        let base_blends = sub.blend_stack.len();
                        let base_clips = sub.clip_stack.len();
                        let _ = sub.execute_commands(&seg.commands.commands);
                        while sub.clip_stack.len() > base_clips {
                            sub.pop_clip();
                        }
                        while sub.blend_stack.len() > base_blends {
                            sub.pop_blend_group();
                        }
                        if wrap {
                            if sub.skipped_blend_depth > 0 {
                                sub.skipped_blend_depth -= 1;
                            } else {
                                sub.pop_blend_group();
                            }
                        }
                    }
                    TilingBlendStep::OpacityGroup {
                        alpha,
                        mask,
                        steps: inner,
                    } => {
                        if mask
                            .as_ref()
                            .is_some_and(|m| !m.intersects_period(tiling, di, dj))
                            || !TilingBlendStep::any_intersects_period(inner, tiling, di, dj)
                        {
                            continue;
                        }
                        let a = unit(*alpha);
                        if a <= 0.0 {
                            continue;
                        }
                        let whole = sub
                            .pixmap
                            .as_ref()
                            .map(|p| PaintedBounds::whole(p.width(), p.height()));
                        if let Some(m_seg) = mask {
                            let _ = sub.with_backdrop_shape_coverage(
                                a,
                                whole,
                                |r, _| {
                                    let _ = r.execute_commands(&m_seg.commands.commands);
                                },
                                |r, _| {
                                    exec_steps_on_tile(
                                        r,
                                        tiling,
                                        inner,
                                        di,
                                        dj,
                                        seed_is_opaque,
                                        remaining,
                                        exhausted,
                                    );
                                    true
                                },
                            );
                        } else {
                            let _ = sub.with_backdrop_opacity(a, whole, |r| {
                                exec_steps_on_tile(
                                    r,
                                    tiling,
                                    inner,
                                    di,
                                    dj,
                                    seed_is_opaque,
                                    remaining,
                                    exhausted,
                                );
                                true
                            });
                        }
                    }
                }
            }
        }

        let mut run_sample =
            |seed: Option<tiny_skia::Color>| -> Option<(tiny_skia::Pixmap, bool, bool)> {
                let mut target = tiny_skia::Pixmap::new(tile_w, tile_h)?;
                let seed_is_opaque = if let Some(c) = seed {
                    target.fill(c);
                    true
                } else {
                    false
                };
                let mut sub = make_sub(target);
                let mut rem = MAX_AFFINE_TILE_PASSES;
                let mut exhausted = false;
                'copies: for dj in overlap.dj.clone() {
                    for di in overlap.di.clone() {
                        if sub.over_budget || exhausted {
                            break 'copies;
                        }
                        if !sub.soft_mask_planes.is_empty() {
                            sub.clear_soft_mask_cache();
                        }
                        sub.rect_x0 = (bx0 - di as f64 * x_step) as f32;
                        sub.rect_y0 = (by0 - dj as f64 * y_step) as f32;
                        sub.rect_y1 = (by0 + abs_y - dj as f64 * y_step) as f32;
                        exec_steps_on_tile(
                            &mut sub,
                            tiling,
                            steps,
                            di,
                            dj,
                            seed_is_opaque,
                            &mut rem,
                            &mut exhausted,
                        );
                    }
                }
                self.aliasing_limit_hit |= sub.aliasing_limit_hit;
                let ob = sub.over_budget;
                Some((sub.pixmap.take()?, ob, exhausted))
            };

        let (tile_trans, obt, ext) = run_sample(None)?;
        let (tile0, ob0, ex0) = run_sample(Some(tiny_skia::Color::BLACK))?;
        let (tile1, ob1, ex1) = run_sample(Some(tiny_skia::Color::WHITE))?;
        if obt || ob0 || ob1 {
            self.over_budget = true;
            return None;
        }
        if ext || ex0 || ex1 {
            tracing::warn!(
                limit = MAX_AFFINE_TILE_PASSES,
                "dense CPU affine tiling sample exceeded pass budget; declining partial tile"
            );
            return None;
        }

        let trans_arc = Arc::new(tile_trans);
        let k_arc = Arc::new(tile0);
        let f1_arc = Arc::new(tile1);
        let cache_bytes = tile_bytes.saturating_mul(3);
        if cache_bytes <= MAX_TILING_CACHE_BYTES {
            if self.tiling_cache_bytes.saturating_add(cache_bytes) > MAX_TILING_CACHE_BYTES {
                self.tiling_cache.clear();
                self.tiling_cache_bytes = 0;
            }
            self.tiling_cache.insert(
                trans_key,
                CachedTilingPixmap {
                    _commands: Arc::clone(&tiling.commands),
                    pixmap: Arc::clone(&trans_arc),
                    uniform_opaque: None,
                },
            );
            self.tiling_cache.insert(
                k_key,
                CachedTilingPixmap {
                    _commands: Arc::clone(&tiling.commands),
                    pixmap: Arc::clone(&k_arc),
                    uniform_opaque: None,
                },
            );
            self.tiling_cache.insert(
                f1_key,
                CachedTilingPixmap {
                    _commands: Arc::clone(&tiling.commands),
                    pixmap: Arc::clone(&f1_arc),
                    uniform_opaque: None,
                },
            );
            self.tiling_cache_bytes = self.tiling_cache_bytes.saturating_add(cache_bytes);
        }
        Some(PreparedAffineTiles {
            trans: trans_arc,
            k: k_arc,
            f1: f1_arc,
            transform,
            quality,
        })
    }

    fn tiling_is_non_overlapping(tiling: &TilingPattern) -> bool {
        let bbox = tiling.bbox.normalize();
        bbox.width() <= tiling.x_step.abs() + 1e-9 && bbox.height() <= tiling.y_step.abs() + 1e-9
    }

    /// Conservative page-space bounds of `path`.
    fn page_path_bounds(path: &Path) -> Option<zpdf_core::Rect> {
        let (mut x0, mut y0, mut x1, mut y1) = (
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        );
        for p in path.points() {
            if !p.x.is_finite() || !p.y.is_finite() {
                return None;
            }
            x0 = x0.min(p.x);
            y0 = y0.min(p.y);
            x1 = x1.max(p.x);
            y1 = y1.max(p.y);
        }
        (x0.is_finite() && y0.is_finite() && x1.is_finite() && y1.is_finite())
            .then(|| zpdf_core::Rect::new(x0, y0, x1, y1))
    }

    /// Evaluate a backdrop-dependent pattern draw at full outer opacity (`1.0`)
    /// against a copy of the live destination backdrop, then apply the object's
    /// constant `alpha` ONCE via the exact premultiplied non-isolated group
    /// identity `dst = (1 - opacity) * backdrop + opacity * result`
    /// (ISO 32000-1 §11.4.5 / §11.6.7). When `opacity >= 1.0`, evaluates
    /// directly onto `self.pixmap` with zero extra copies.
    fn with_backdrop_opacity(
        &mut self,
        alpha: f32,
        scope_region: Option<PaintedBounds>,
        draw: impl FnOnce(&mut Self) -> bool,
    ) -> bool {
        let opacity = unit(alpha);
        if opacity <= 0.0 {
            return false;
        }
        if opacity >= 1.0 {
            return draw(self);
        }
        let Some(mut backdrop) = self.pixmap.take() else {
            return false;
        };
        let (w, h) = (backdrop.width(), backdrop.height());
        let copy_region = match (scope_region, self.clip_bounds) {
            (Some(r), Some(c)) => r.intersect(c),
            (Some(r), None) => r,
            (None, Some(c)) => c,
            (None, None) => PaintedBounds::whole(w, h),
        };
        if copy_region.is_empty() {
            self.pixmap = Some(backdrop);
            return false;
        }
        let surface_bytes = w as u64 * h as u64 * 4;
        let pooled = self
            .surface_pool
            .iter()
            .any(|p| (p.width(), p.height()) == (w, h));
        if !pooled && !self.surface_room(surface_bytes) {
            self.pixmap = Some(backdrop);
            tracing::warn!("tiling backdrop scratch exceeds memory budget; drawing directly");
            return draw(self);
        }
        let Some(mut scratch) = self.take_surface(w, h) else {
            self.pixmap = Some(backdrop);
            return draw(self);
        };

        // Seed `scratch` with the live backdrop across `copy_region` so
        // non-Normal blend modes / overprint inside the cell see the exact
        // destination pixels while evaluating at opacity 1.0.
        for_region_rows(copy_region, w, |range| {
            scratch.data_mut()[range.clone()].copy_from_slice(&backdrop.data()[range]);
        });

        let backdrop_dirty = self.dirty.take();
        self.pixmap = Some(scratch);
        self.blend_surface_bytes = self.blend_surface_bytes.saturating_add(surface_bytes);

        let painted = draw(self);

        let scratch = self.pixmap.take();
        let draw_dirty = self.dirty.take();
        self.blend_surface_bytes = self.blend_surface_bytes.saturating_sub(surface_bytes);

        if let Some(scratch) = scratch {
            let merge_region = draw_dirty
                .map(|r| r.intersect(copy_region))
                .filter(|r| !r.is_empty());
            if let Some(region) = merge_region {
                let inv = 1.0 - opacity;
                for_region_rows(region, w, |range| {
                    let dst = &mut backdrop.data_mut()[range.clone()];
                    let src = &scratch.data()[range];
                    for (d, s) in dst.iter_mut().zip(src.iter()) {
                        *d = (*d as f32 * inv + *s as f32 * opacity)
                            .round()
                            .clamp(0.0, 255.0) as u8;
                    }
                });
                self.dirty = Some(match backdrop_dirty {
                    Some(b) => b.union(region),
                    None => region,
                });
            } else {
                self.dirty = backdrop_dirty;
            }
            let recycle_region = match draw_dirty {
                Some(d) if !d.is_empty() => copy_region.union(d),
                _ => copy_region,
            };
            self.recycle_surface(scratch, Some(recycle_region));
        } else {
            self.dirty = backdrop_dirty;
        }
        self.pixmap = Some(backdrop);
        painted
    }

    /// Evaluate a backdrop-dependent tiling pattern at full coverage (`1.0`)
    /// onto a backdrop-seeded scratch surface, while rasterizing the outer
    /// shape (fill path, stroke outline, or glyph run) ONCE into a coverage
    /// surface, then merge the completed pattern back into `self.pixmap` ONCE
    /// with `w = opacity * shape_coverage * clip_coverage`
    /// (ISO 32000-1 §11.4.5 / §11.6.7). Prevents anti-aliased outer edges from
    /// double-blending across multiple segments, overlapping copies, or tiles.
    ///
    /// Scratch surfaces are sized to the clipped affected region (and split
    /// into bands when large) so even a small patterned mark or a full-page
    /// mark on a large raster (e.g. 7,000 × 7,000) stays well inside
    /// [`MAX_BLEND_SURFACE_BYTES`].
    fn with_backdrop_shape_coverage(
        &mut self,
        alpha: f32,
        scope_region: Option<PaintedBounds>,
        rasterize_shape: impl FnMut(&mut Self, tiny_skia::Transform),
        draw_pattern: impl FnMut(&mut Self, PaintedBounds) -> bool,
    ) -> bool {
        self.with_backdrop_shape_coverage_budgeted(
            alpha,
            scope_region,
            MAX_COVERAGE_BAND_BYTES,
            rasterize_shape,
            draw_pattern,
        )
    }

    fn with_backdrop_shape_coverage_budgeted(
        &mut self,
        alpha: f32,
        scope_region: Option<PaintedBounds>,
        max_band_bytes: u64,
        mut rasterize_shape: impl FnMut(&mut Self, tiny_skia::Transform),
        mut draw_pattern: impl FnMut(&mut Self, PaintedBounds) -> bool,
    ) -> bool {
        let opacity = unit(alpha);
        if opacity <= 0.0 {
            return false;
        }
        let Some(mut backdrop) = self.pixmap.take() else {
            return false;
        };
        let (w, h) = (backdrop.width(), backdrop.height());
        let initial_region = match (scope_region, self.clip_bounds) {
            (Some(r), Some(c)) => r.intersect(c),
            (Some(r), None) => r,
            (None, Some(c)) => c,
            (None, None) => PaintedBounds::whole(w, h),
        };
        if initial_region.is_empty() {
            self.pixmap = Some(backdrop);
            return false;
        }

        let rw = initial_region.x1 - initial_region.x0;
        let rh = initial_region.y1 - initial_region.y0;
        let max_live_avail = MAX_BLEND_SURFACE_BYTES.saturating_sub(self.blend_surface_bytes);
        if max_live_avail < 8 {
            self.pixmap = Some(backdrop);
            tracing::warn!("tiling shape coverage scratch exceeds memory budget");
            return false;
        }
        // Leave headroom inside `MAX_BLEND_SURFACE_BYTES` for nested opacity
        // groups and cell tiles drawn inside the band.
        let cap = max_band_bytes.max(8);
        let preferred = (max_live_avail / 2).min(cap);
        let band_budget = if preferred >= 8 {
            preferred
        } else {
            max_live_avail.min(cap)
        };
        let max_band_pixels = (band_budget / 8).max(1);
        let (band_w, band_h) = if (rw as u64) <= max_band_pixels {
            (rw, (max_band_pixels / rw as u64).clamp(1, rh as u64) as u32)
        } else {
            (max_band_pixels.min(rw as u64) as u32, 1)
        };

        let backdrop_dirty = self.dirty.take();
        let saved_clip = self.current_clip.take();
        let saved_clip_bounds = self.clip_bounds.take();
        let saved_deferred_bounds = self.deferred_clip_bounds.take();
        let saved_clip_stack = std::mem::take(&mut self.clip_stack);
        let outermost_band = self.mask_pool.begin_band(w, h);
        let saved_soft_masks = std::mem::take(&mut self.soft_mask_planes);
        let saved_soft_mask_accounting = std::mem::take(&mut self.soft_mask_accounting);
        let saved_soft_mask_bytes = std::mem::replace(&mut self.soft_mask_cache_bytes, 0);
        let saved_ox = self.dev_origin_x;
        let saved_oy = self.dev_origin_y;

        let mut shape_buf: Option<tiny_skia::Pixmap> = None;
        let mut scratch: Option<tiny_skia::Pixmap> = None;
        let mut live_bytes: u64 = 0;
        let mut any_painted = false;
        let mut merged_dirty: Option<PaintedBounds> = None;

        'bands: for by0 in (initial_region.y0..initial_region.y1).step_by(band_h as usize) {
            let by1 = (by0 + band_h).min(initial_region.y1);
            let cur_h = by1 - by0;
            for bx0 in (initial_region.x0..initial_region.x1).step_by(band_w as usize) {
                if self.over_budget {
                    break 'bands;
                }
                let bx1 = (bx0 + band_w).min(initial_region.x1);
                let cur_w = bx1 - bx0;

                // Reuse the band pair across equal-sized bands; reallocate only
                // on the first band or a narrower/shorter trailing edge band.
                let dims_match = shape_buf
                    .as_ref()
                    .is_some_and(|p| p.width() == cur_w && p.height() == cur_h)
                    && scratch
                        .as_ref()
                        .is_some_and(|p| p.width() == cur_w && p.height() == cur_h);
                if dims_match {
                    if let Some(ref mut sb) = shape_buf {
                        sb.data_mut().fill(0);
                    }
                    if let Some(ref mut sc) = scratch {
                        sc.data_mut().fill(0);
                    }
                } else {
                    shape_buf = None;
                    scratch = None;
                    self.blend_surface_bytes = self.blend_surface_bytes.saturating_sub(live_bytes);
                    live_bytes = 0;
                    let pair_bytes = cur_w as u64 * cur_h as u64 * 8;
                    if !self.surface_room(pair_bytes) {
                        tracing::warn!("tiling shape coverage band exceeds memory budget");
                        break 'bands;
                    }
                    let Some(sb) = tiny_skia::Pixmap::new(cur_w, cur_h) else {
                        break 'bands;
                    };
                    let Some(sc) = tiny_skia::Pixmap::new(cur_w, cur_h) else {
                        break 'bands;
                    };
                    self.blend_surface_bytes = self.blend_surface_bytes.saturating_add(pair_bytes);
                    live_bytes = pair_bytes;
                    shape_buf = Some(sb);
                    scratch = Some(sc);
                }

                let Some(sbuf) = shape_buf.take() else {
                    break 'bands;
                };
                let Some(mut sc) = scratch.take() else {
                    shape_buf = Some(sbuf);
                    break 'bands;
                };

                self.dev_origin_x = saved_ox.saturating_add(bx0);
                self.dev_origin_y = saved_oy.saturating_add(by0);
                // Band-local soft-mask planes are origin-dependent.
                if !self.soft_mask_planes.is_empty() {
                    self.clear_soft_mask_cache();
                }

                // 1. Rasterize the outer shape into `shape_buf` (unclipped;
                //    `saved_clip` is folded once in step 5 with zero extra mask copy).
                self.pixmap = Some(sbuf);
                self.dirty = None;
                let band_offset =
                    tiny_skia::Transform::from_translate(-(bx0 as f32), -(by0 as f32));
                rasterize_shape(self, band_offset);
                let Some(sbuf) = self.pixmap.take() else {
                    scratch = Some(sc);
                    break 'bands;
                };
                let _ = self.dirty.take();

                // 2. Locate exact tight bounds in band coordinates where both
                //    outer shape coverage and active clip coverage are non-zero.
                let s_data = sbuf.data();
                let mut min_x = cur_w;
                let mut min_y = cur_h;
                let mut max_x = 0u32;
                let mut max_y = 0u32;
                let mut found = false;
                let page_w = w as usize;
                let bw_usize = cur_w as usize;
                for ly in 0..cur_h {
                    let s_row = ly as usize * bw_usize;
                    let c_row = (by0 + ly) as usize * page_w;
                    for lx in 0..cur_w {
                        // Shape replay can already include Type 3 command
                        // opacity or a soft mask. Only raw geometry is binary.
                        let s_a = s_data[(s_row + lx as usize) * 4 + 3];
                        if s_a == 0 {
                            continue;
                        }
                        if let Some(ref cm) = saved_clip {
                            if cm.data()[c_row + (bx0 + lx) as usize] == 0 {
                                continue;
                            }
                        }
                        found = true;
                        min_x = min_x.min(lx);
                        min_y = min_y.min(ly);
                        max_x = max_x.max(lx);
                        max_y = max_y.max(ly);
                    }
                }
                if !found {
                    shape_buf = Some(sbuf);
                    scratch = Some(sc);
                    continue;
                }
                let active_local = PaintedBounds {
                    x0: min_x,
                    y0: min_y,
                    x1: max_x + 1,
                    y1: max_y + 1,
                };

                // 3. Seed `scratch` from `backdrop` over `active_local`.
                let row_bytes = (active_local.x1 - active_local.x0) as usize * 4;
                let backdrop_data = backdrop.data();
                let sc_data = sc.data_mut();
                for ly in active_local.y0..active_local.y1 {
                    let dst_off = (ly as usize * bw_usize + active_local.x0 as usize) * 4;
                    let src_off =
                        ((by0 + ly) as usize * page_w + (bx0 + active_local.x0) as usize) * 4;
                    sc_data[dst_off..dst_off + row_bytes]
                        .copy_from_slice(&backdrop_data[src_off..src_off + row_bytes]);
                }

                // 4. Evaluate the full pattern onto `scratch` at 1.0 coverage.
                self.pixmap = Some(sc);
                self.dirty = None;
                let band_painted = draw_pattern(self, active_local);
                let Some(sc) = self.pixmap.take() else {
                    shape_buf = Some(sbuf);
                    break 'bands;
                };
                let _ = self.dirty.take();

                // 5. Merge `scratch` back into `backdrop` ONCE with
                //    `w_eff = opacity * mul255(shape_alpha, clip_alpha) / 255`.
                if band_painted {
                    any_painted = true;
                    let src_data = sc.data();
                    let dst_data = backdrop.data_mut();
                    for ly in active_local.y0..active_local.y1 {
                        let s_row = ly as usize * bw_usize;
                        let d_row = (by0 + ly) as usize * page_w;
                        for lx in active_local.x0..active_local.x1 {
                            let s_base = (s_row + lx as usize) * 4;
                            let s_a = s_data[s_base + 3];
                            if s_a == 0 {
                                continue;
                            }
                            let page_x = (bx0 + lx) as usize;
                            let cov = match saved_clip.as_ref() {
                                Some(cm) => mul255(s_a, cm.data()[d_row + page_x]),
                                None => s_a,
                            };
                            if cov == 0 {
                                continue;
                            }
                            let w_eff = opacity * (cov as f32 / 255.0);
                            let d_base = (d_row + page_x) * 4;
                            if w_eff >= 1.0 {
                                dst_data[d_base..d_base + 4]
                                    .copy_from_slice(&src_data[s_base..s_base + 4]);
                            } else {
                                let inv = 1.0 - w_eff;
                                for ch in 0..4 {
                                    dst_data[d_base + ch] = (dst_data[d_base + ch] as f32 * inv
                                        + src_data[s_base + ch] as f32 * w_eff)
                                        .round()
                                        .clamp(0.0, 255.0)
                                        as u8;
                                }
                            }
                        }
                    }
                    let page_active = PaintedBounds {
                        x0: bx0 + active_local.x0,
                        y0: by0 + active_local.y0,
                        x1: bx0 + active_local.x1,
                        y1: by0 + active_local.y1,
                    };
                    merged_dirty = Some(match merged_dirty {
                        Some(m) => m.union(page_active),
                        None => page_active,
                    });
                }

                shape_buf = Some(sbuf);
                scratch = Some(sc);
            }
        }

        drop(shape_buf);
        drop(scratch);
        self.blend_surface_bytes = self.blend_surface_bytes.saturating_sub(live_bytes);

        // Drop any band-sized surfaces left in `surface_pool` by nested
        // `with_backdrop_opacity` calls so they do not occupy page pool slots.
        let mut kept_bytes = 0u64;
        self.surface_pool.retain(|p| {
            let keep = p.width() == w && p.height() == h;
            if keep {
                kept_bytes = kept_bytes.saturating_add(surface_bytes(p));
            }
            keep
        });
        self.pooled_surface_bytes = kept_bytes;
        self.clip_mask_bytes -= self.mask_pool.finish_band(outermost_band);

        self.clip_stack = saved_clip_stack;
        self.current_clip = saved_clip;
        self.clip_bounds = saved_clip_bounds;
        self.deferred_clip_bounds = saved_deferred_bounds;
        self.soft_mask_planes = saved_soft_masks;
        self.soft_mask_accounting = saved_soft_mask_accounting;
        self.soft_mask_cache_bytes = saved_soft_mask_bytes;
        self.dev_origin_x = saved_ox;
        self.dev_origin_y = saved_oy;

        self.dirty = match (backdrop_dirty, merged_dirty) {
            (Some(b), Some(m)) => Some(b.union(m)),
            (b, m) => b.or(m),
        };
        self.pixmap = Some(backdrop);
        any_painted
    }

    /// Execute a [`TilingBlendStep`] tree onto `self.pixmap` across `region`
    /// at full coverage (no outer anti-aliasing), respecting per-copy overlap
    /// shifts, `intersects_period` culling, and nested `OpacityGroup`s.
    #[allow(clippy::too_many_arguments)]
    fn paint_tiling_steps_in_region(
        &mut self,
        tiling: &TilingPattern,
        steps: &[TilingBlendStep],
        overlap_shift: Option<(i64, i64)>,
        region: PaintedBounds,
        region_opaque: bool,
        remaining_passes: &mut usize,
    ) -> bool {
        let Some(rect) = region.to_rect() else {
            return false;
        };
        let mut painted = false;
        for step in steps {
            if self.over_budget || *remaining_passes == 0 {
                break;
            }
            match step {
                TilingBlendStep::Segment(seg) => {
                    if let Some((di, dj)) = overlap_shift {
                        if !seg.intersects_period(tiling, di, dj) {
                            continue;
                        }
                    }
                    if region_opaque && seg.is_identity_on_opaque() {
                        continue;
                    }
                    *remaining_passes = remaining_passes.saturating_sub(1);
                    let Some((pixmap, transform, quality, opacity, tile_uniform_opaque)) = self
                        .prepare_tiling_paint_for(
                            tiling,
                            &seg.commands,
                            seg.segment_id,
                            overlap_shift,
                            if overlap_shift.is_none() {
                                seg.blend_mode
                            } else {
                                BlendMode::Normal
                            },
                            seg.bounds,
                            1.0,
                        )
                    else {
                        continue;
                    };
                    let uniform_opaque = (opacity >= 1.0).then_some(tile_uniform_opaque).flatten();
                    if let (Some(c), Some(ref mut target)) = (uniform_opaque, self.pixmap.as_mut())
                    {
                        if region_opaque
                            && matches!(seg.blend_mode, BlendMode::Darken | BlendMode::Lighten)
                        {
                            let stride = target.width() as usize;
                            let data = target.data_mut();
                            let x0 = region.x0 as usize;
                            let x1 = region.x1 as usize;
                            let is_darken = seg.blend_mode == BlendMode::Darken;
                            for y in region.y0 as usize..region.y1 as usize {
                                let row = &mut data[(y * stride + x0) * 4..(y * stride + x1) * 4];
                                let (dst_pxs, _) = row.as_chunks_mut::<4>();
                                if is_darken {
                                    for p in dst_pxs {
                                        p[0] = p[0].min(c[0]);
                                        p[1] = p[1].min(c[1]);
                                        p[2] = p[2].min(c[2]);
                                    }
                                } else {
                                    for p in dst_pxs {
                                        p[0] = p[0].max(c[0]);
                                        p[1] = p[1].max(c[1]);
                                        p[2] = p[2].max(c[2]);
                                    }
                                }
                            }
                            painted = true;
                            continue;
                        }
                        let solid = tiny_skia::Paint {
                            shader: tiny_skia::Shader::SolidColor(tiny_skia::Color::from_rgba8(
                                c[0], c[1], c[2], 255,
                            )),
                            blend_mode: Self::blend_mode_to_skia(seg.blend_mode),
                            anti_alias: false,
                            ..Default::default()
                        };
                        target.fill_rect(rect, &solid, tiny_skia::Transform::identity(), None);
                        painted = true;
                        continue;
                    }
                    let paint = tiny_skia::Paint {
                        shader: tiny_skia::Pattern::new(
                            (*pixmap).as_ref(),
                            tiny_skia::SpreadMode::Repeat,
                            quality,
                            opacity,
                            transform,
                        ),
                        blend_mode: Self::blend_mode_to_skia(seg.blend_mode),
                        anti_alias: false,
                        ..Default::default()
                    };
                    if let Some(ref mut target) = self.pixmap {
                        target.fill_rect(rect, &paint, tiny_skia::Transform::identity(), None);
                        painted = true;
                    }
                }
                TilingBlendStep::OpacityGroup {
                    alpha: inner_alpha,
                    mask: inner_mask,
                    steps: inner_steps,
                } => {
                    if let Some((di, dj)) = overlap_shift {
                        if inner_mask
                            .as_ref()
                            .is_some_and(|m| !m.intersects_period(tiling, di, dj))
                            || !TilingBlendStep::any_intersects_period(inner_steps, tiling, di, dj)
                        {
                            continue;
                        }
                    }
                    if let Some(m_seg) = inner_mask {
                        let ok = self.with_backdrop_shape_coverage(
                            *inner_alpha,
                            Some(region),
                            |r, _band_offset| {
                                if let Some((pixmap, transform, quality, tile_opacity, _)) = r
                                    .prepare_tiling_paint_for(
                                        tiling,
                                        &m_seg.commands,
                                        m_seg.segment_id,
                                        overlap_shift,
                                        BlendMode::Normal,
                                        m_seg.bounds,
                                        1.0,
                                    )
                                {
                                    let paint = tiny_skia::Paint {
                                        shader: tiny_skia::Pattern::new(
                                            (*pixmap).as_ref(),
                                            tiny_skia::SpreadMode::Repeat,
                                            quality,
                                            tile_opacity,
                                            transform,
                                        ),
                                        blend_mode: tiny_skia::BlendMode::SourceOver,
                                        anti_alias: false,
                                        ..Default::default()
                                    };
                                    if let Some(ref mut target) = r.pixmap {
                                        if let Some(r_rect) =
                                            PaintedBounds::whole(target.width(), target.height())
                                                .to_rect()
                                        {
                                            target.fill_rect(
                                                r_rect,
                                                &paint,
                                                tiny_skia::Transform::identity(),
                                                None,
                                            );
                                        }
                                    }
                                }
                            },
                            |r, local_region| {
                                r.paint_tiling_steps_in_region(
                                    tiling,
                                    inner_steps,
                                    overlap_shift,
                                    local_region,
                                    region_opaque,
                                    remaining_passes,
                                )
                            },
                        );
                        if ok {
                            painted = true;
                        }
                    } else if self.with_backdrop_opacity(*inner_alpha, Some(region), |r| {
                        let ok = r.paint_tiling_steps_in_region(
                            tiling,
                            inner_steps,
                            overlap_shift,
                            region,
                            region_opaque,
                            remaining_passes,
                        );
                        if ok {
                            r.dirty = Some(match r.dirty {
                                Some(d) => d.union(region),
                                None => region,
                            });
                        }
                        ok
                    }) {
                        painted = true;
                    }
                }
            }
        }
        painted
    }

    fn paint_tiling_plan_in_region(
        &mut self,
        tiling: &TilingPattern,
        steps: &[TilingBlendStep],
        region: PaintedBounds,
    ) -> bool {
        let overlap = tiling.overlap_copy_ranges();
        let overlap_nx = overlap
            .di
            .end()
            .saturating_sub(*overlap.di.start())
            .saturating_add(1)
            .max(0) as usize;
        let overlap_ny = overlap
            .dj
            .end()
            .saturating_sub(*overlap.dj.start())
            .saturating_add(1)
            .max(0) as usize;
        let overlap_count = overlap_nx.saturating_mul(overlap_ny);
        let mut remaining_passes = if overlap_count > 1 {
            MAX_DENSE_TILING_BLEND_PASSES
        } else {
            65_536
        };
        let separate_copies = if overlap_count > 1 {
            let mut total_passes = 0usize;
            'count: for dj in overlap.dj.clone() {
                for di in overlap.di.clone() {
                    total_passes = total_passes.saturating_add(
                        TilingBlendStep::count_intersecting_passes(steps, tiling, di, dj),
                    );
                    if total_passes > MAX_DENSE_TILING_BLEND_PASSES {
                        break 'count;
                    }
                }
            }
            if total_passes > MAX_DENSE_TILING_BLEND_PASSES {
                if TilingBlendStep::is_affine_in_backdrop(steps) {
                    tracing::warn!(
                        total_passes,
                        limit = MAX_DENSE_TILING_BLEND_PASSES,
                        "dense CPU tiling blend plan exceeds pass budget; collapsing affine overlapping copies into 3-seed tiles"
                    );
                    if let Some(PreparedAffineTiles {
                        trans: trans_pm,
                        k: k_pm,
                        f1: f1_pm,
                        transform,
                        quality,
                    }) = self.prepare_tiling_affine_tiles(tiling, steps)
                    {
                        if let (Some(inv), Some(ref mut target)) =
                            (transform.invert(), self.pixmap.as_mut())
                        {
                            let tw = trans_pm.width() as usize;
                            let th = trans_pm.height() as usize;
                            let td = trans_pm.data();
                            let kd = k_pm.data();
                            let f1d = f1_pm.data();
                            let dst_w = target.width() as usize;
                            let dst = target.data_mut();
                            let sample_bilinear = |data: &[u8], tx: f32, ty: f32| -> [f32; 4] {
                                let u = tx - 0.5;
                                let v = ty - 0.5;
                                let x0f = u.floor();
                                let y0f = v.floor();
                                let fx = u - x0f;
                                let fy = v - y0f;
                                let x0 = (x0f as i64).rem_euclid(tw as i64) as usize;
                                let y0 = (y0f as i64).rem_euclid(th as i64) as usize;
                                let x1 = (x0 + 1) % tw;
                                let y1 = (y0 + 1) % th;
                                let o00 = (y0 * tw + x0) * 4;
                                let o10 = (y0 * tw + x1) * 4;
                                let o01 = (y1 * tw + x0) * 4;
                                let o11 = (y1 * tw + x1) * 4;
                                let w00 = (1.0 - fx) * (1.0 - fy);
                                let w10 = fx * (1.0 - fy);
                                let w01 = (1.0 - fx) * fy;
                                let w11 = fx * fy;
                                let mut out = [0.0f32; 4];
                                for ch in 0..4 {
                                    out[ch] = (data[o00 + ch] as f32 * w00
                                        + data[o10 + ch] as f32 * w10
                                        + data[o01 + ch] as f32 * w01
                                        + data[o11 + ch] as f32 * w11)
                                        / 255.0;
                                }
                                out
                            };
                            let nearest = quality == tiny_skia::FilterQuality::Nearest;
                            for y in region.y0..region.y1 {
                                let py = y as f32 + 0.5;
                                let row = y as usize * dst_w;
                                for x in region.x0..region.x1 {
                                    let px = x as f32 + 0.5;
                                    let tx = inv.sx * px + inv.kx * py + inv.tx;
                                    let ty = inv.ky * px + inv.sy * py + inv.ty;
                                    let (t, k, f1) = if nearest {
                                        let ix = (tx.floor() as i64).rem_euclid(tw as i64) as usize;
                                        let iy = (ty.floor() as i64).rem_euclid(th as i64) as usize;
                                        let o = (iy * tw + ix) * 4;
                                        (
                                            [
                                                td[o] as f32 / 255.0,
                                                td[o + 1] as f32 / 255.0,
                                                td[o + 2] as f32 / 255.0,
                                                td[o + 3] as f32 / 255.0,
                                            ],
                                            [
                                                kd[o] as f32 / 255.0,
                                                kd[o + 1] as f32 / 255.0,
                                                kd[o + 2] as f32 / 255.0,
                                                kd[o + 3] as f32 / 255.0,
                                            ],
                                            [
                                                f1d[o] as f32 / 255.0,
                                                f1d[o + 1] as f32 / 255.0,
                                                f1d[o + 2] as f32 / 255.0,
                                                f1d[o + 3] as f32 / 255.0,
                                            ],
                                        )
                                    } else {
                                        (
                                            sample_bilinear(td, tx, ty),
                                            sample_bilinear(kd, tx, ty),
                                            sample_bilinear(f1d, tx, ty),
                                        )
                                    };
                                    let p = (row + x as usize) * 4;
                                    let ba = dst[p + 3] as f32 / 255.0;
                                    let ta = t[3].clamp(0.0, 1.0);
                                    let out_a = (ta + (1.0 - ta) * ba).clamp(0.0, 1.0);
                                    let inv_ba = 1.0 - ba;
                                    for ch in 0..3 {
                                        let m = (f1[ch] - k[ch]).clamp(0.0, 1.0 - k[ch]);
                                        let br = dst[p + ch] as f32 / 255.0;
                                        let out_c = (inv_ba * t[ch] + ba * k[ch] + m * br)
                                            .clamp(0.0, out_a);
                                        dst[p + ch] =
                                            (out_c * 255.0).round().clamp(0.0, 255.0) as u8;
                                    }
                                    dst[p + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
                                }
                            }
                            self.dirty = Some(match self.dirty {
                                Some(d) => d.union(region),
                                None => region,
                            });
                            return true;
                        }
                    }
                    if self.over_budget {
                        return false;
                    }
                }
                // Non-affine blend modes (e.g. Darken/Lighten) cannot be
                // interpolated from black/white samples: preserve exact per-copy
                // draw order against the actual backdrop up to the bounded
                // `MAX_TILING_OVERLAP_COPIES × MAX_SEGMENTS` ceiling.
                remaining_passes = 65_536;
                true
            } else {
                true
            }
        } else {
            false
        };
        let region_opaque = !self.alpha_only_pass
            && self.pixmap.as_ref().is_some_and(|p| {
                let stride = p.width() as usize;
                let data = p.data();
                for y in region.y0 as usize..region.y1 as usize {
                    let row = y * stride;
                    for x in region.x0 as usize..region.x1 as usize {
                        if data[(row + x) * 4 + 3] != 255 {
                            return false;
                        }
                    }
                }
                true
            });
        let mut painted = false;
        if separate_copies {
            'copies: for dj in overlap.dj.clone() {
                for di in overlap.di.clone() {
                    if self.over_budget || remaining_passes == 0 {
                        break 'copies;
                    }
                    if self.paint_tiling_steps_in_region(
                        tiling,
                        steps,
                        Some((di, dj)),
                        region,
                        region_opaque,
                        &mut remaining_passes,
                    ) {
                        painted = true;
                    }
                }
            }
        } else {
            painted = self.paint_tiling_steps_in_region(
                tiling,
                steps,
                None,
                region,
                region_opaque,
                &mut remaining_passes,
            );
        }
        if painted {
            self.dirty = Some(match self.dirty {
                Some(d) => d.union(region),
                None => region,
            });
        }
        painted
    }

    /// Replay a backdrop-dependent [`TilingPattern`] directly onto `self`'s live
    /// destination surface (already clipped to the painted shape) at full outer
    /// opacity, up to [`MAX_DIRECT_TILING_TILES`]. Returns `true` if handled
    /// directly, or `false` if the visible grid exceeded the direct-replay cap.
    fn render_tiling_direct(
        &mut self,
        tiling: &TilingPattern,
        mut page_bounds: zpdf_core::Rect,
    ) -> bool {
        if self.tiling_depth >= MAX_TILING_DEPTH || tiling.commands.commands.is_empty() {
            return true;
        }
        if let Some(p) = self.pixmap.as_ref() {
            let surf_x0 =
                self.rect_x0 as f64 + self.dev_origin_x as f64 / self.scale.max(1e-6) as f64;
            let surf_x1 = surf_x0 + p.width() as f64 / self.scale.max(1e-6) as f64;
            let surf_y1 =
                self.rect_y1 as f64 - self.dev_origin_y as f64 / self.scale_y.max(1e-6) as f64;
            let surf_y0 = surf_y1 - p.height() as f64 / self.scale_y.max(1e-6) as f64;
            let pad = 1.0 / self.scale.min(self.scale_y).max(1.0) as f64;
            let x0 = page_bounds.x0.max(surf_x0 - pad);
            let y0 = page_bounds.y0.max(surf_y0 - pad);
            let x1 = page_bounds.x1.min(surf_x1 + pad);
            let y1 = page_bounds.y1.min(surf_y1 + pad);
            if x1 <= x0 || y1 <= y0 {
                return true;
            }
            page_bounds = zpdf_core::Rect::new(x0, y0, x1, y1);
        }
        let Some(from_page) = tiling.matrix.inverse() else {
            return true;
        };
        let corners = [
            zpdf_core::Point::new(page_bounds.x0, page_bounds.y0),
            zpdf_core::Point::new(page_bounds.x1, page_bounds.y0),
            zpdf_core::Point::new(page_bounds.x0, page_bounds.y1),
            zpdf_core::Point::new(page_bounds.x1, page_bounds.y1),
        ];
        let (mut px0, mut py0) = (f64::INFINITY, f64::INFINITY);
        let (mut px1, mut py1) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
        for c in &corners {
            let p = c.transform(&from_page);
            px0 = px0.min(p.x);
            py0 = py0.min(p.y);
            px1 = px1.max(p.x);
            py1 = py1.max(p.y);
        }
        if ![px0, py0, px1, py1].iter().all(|v| v.is_finite()) {
            return true;
        }
        let bbox = tiling.bbox.normalize();
        if ![
            bbox.x0,
            bbox.y0,
            bbox.x1,
            bbox.y1,
            tiling.x_step,
            tiling.y_step,
        ]
        .iter()
        .all(|v| v.is_finite())
            || tiling.x_step == 0.0
            || tiling.y_step == 0.0
        {
            return true;
        }
        let range = |lo: f64, hi: f64, cell_lo: f64, cell_hi: f64, step: f64| -> (i64, i64) {
            let t0 = (lo - cell_hi) / step;
            let t1 = (hi - cell_lo) / step;
            let (a, b) = if t0 <= t1 { (t0, t1) } else { (t1, t0) };
            (
                (a.floor() as i64).saturating_add(1),
                (b.ceil() as i64).saturating_sub(1),
            )
        };
        let (i0, i1) = range(px0, px1, bbox.x0, bbox.x1, tiling.x_step);
        let (j0, j1) = range(py0, py1, bbox.y0, bbox.y1, tiling.y_step);
        let nx = i1.saturating_sub(i0).saturating_add(1);
        let ny = j1.saturating_sub(j0).saturating_add(1);
        if nx <= 0 || ny <= 0 {
            return true;
        }
        if nx.saturating_mul(ny) > MAX_DIRECT_TILING_TILES {
            return false;
        }

        self.tiling_depth = self.tiling_depth.saturating_add(1);
        let base_clips = self.clip_stack.len();
        let base_blends = self.blend_stack.len();
        let base_skipped = self.skipped_blend_depth;
        // Scope soft-mask plane caching to each tile's live transformed
        // command list so per-tile transformed mask Arcs never alias freed
        // heap addresses across translated tiles or pollute the page cache.
        let saved_mask_planes = std::mem::take(&mut self.soft_mask_planes);
        let saved_mask_accounting = std::mem::take(&mut self.soft_mask_accounting);
        let saved_mask_bytes = std::mem::replace(&mut self.soft_mask_cache_bytes, 0);

        'tiles: for j in j0..=j1 {
            for i in i0..=i1 {
                if self.over_budget {
                    break 'tiles;
                }
                let tile_ctm = tiling.matrix.concat(&zpdf_core::Matrix::translate(
                    i as f64 * tiling.x_step,
                    j as f64 * tiling.y_step,
                ));
                let mut mask_memo = HashMap::new();
                let transformed = transform_display_list_for_cpu(
                    &tiling.commands,
                    &tile_ctm,
                    self.scale.max(self.scale_y),
                    &mut mask_memo,
                );
                for cmd in &transformed.commands {
                    if self.over_budget {
                        break;
                    }
                    let _ = self.execute(cmd);
                }
                while self.skipped_blend_depth > base_skipped {
                    self.skipped_blend_depth -= 1;
                }
                while self.blend_stack.len() > base_blends {
                    self.pop_blend_group();
                }
                while self.clip_stack.len() > base_clips {
                    self.pop_clip();
                }
                // Evict tile-local mask planes before `transformed` drops.
                self.clear_soft_mask_cache();
            }
        }
        self.soft_mask_planes = saved_mask_planes;
        self.soft_mask_accounting = saved_mask_accounting;
        self.soft_mask_cache_bytes = saved_mask_bytes;
        self.tiling_depth = self.tiling_depth.saturating_sub(1);
        true
    }

    fn render_tiling_fill_backdrop_dependent(
        &mut self,
        path: &Path,
        skia_path: &tiny_skia::Path,
        rule: &FillRule,
        tiling: &TilingPattern,
        alpha: f32,
    ) -> bool {
        let opacity = unit(alpha);
        if opacity <= 0.0 {
            return false;
        }
        let fill_rule = Self::fill_rule_to_skia(rule);
        let steps = tiling.blend_steps();

        // Fast path: a single non-overlapping segment at full opacity applies
        // outer shape coverage once directly in a single `fill_path` call.
        if opacity >= 1.0 && Self::tiling_is_non_overlapping(tiling) {
            if let Some([TilingBlendStep::Segment(seg)]) = steps.as_deref() {
                if let Some((pixmap, transform, quality, tile_opacity, _)) = self
                    .prepare_tiling_paint_for(
                        tiling,
                        &seg.commands,
                        seg.segment_id,
                        None,
                        BlendMode::Normal,
                        seg.bounds,
                        1.0,
                    )
                {
                    let paint = tiny_skia::Paint {
                        shader: tiny_skia::Pattern::new(
                            (*pixmap).as_ref(),
                            tiny_skia::SpreadMode::Repeat,
                            quality,
                            tile_opacity,
                            transform,
                        ),
                        blend_mode: Self::blend_mode_to_skia(seg.blend_mode),
                        anti_alias: true,
                        ..Default::default()
                    };
                    if self.fill_path_with_threshold(skia_path, &paint, fill_rule) {
                        self.mark_painted(skia_path.bounds(), 1.0);
                        return true;
                    }
                    if self.pixmap.is_some() {
                        return false;
                    }
                }
            }
        }

        let scope = self
            .pixmap
            .as_ref()
            .map(|p| Self::drawn_extent(skia_path.bounds(), 1.0, p.width(), p.height()));
        let white = Self::color_to_paint(&Color::white(), 1.0);
        self.with_backdrop_shape_coverage(
            opacity,
            scope,
            |renderer, band_offset| {
                if let Some(ref mut target) = renderer.pixmap {
                    target.fill_path(skia_path, &white, fill_rule, band_offset, None);
                    Self::threshold_white_shape(target, renderer.aliasing_threshold);
                }
            },
            |renderer, region| {
                if Self::tiling_is_non_overlapping(tiling) {
                    if let Some(ref steps) = steps {
                        if renderer.paint_tiling_plan_in_region(tiling, steps, region) {
                            return true;
                        }
                    }
                }
                if let Some(bounds) = Self::page_path_bounds(path) {
                    if renderer.render_tiling_direct(tiling, bounds) {
                        return true;
                    }
                }
                if let Some(ref steps) = steps {
                    if renderer.paint_tiling_plan_in_region(tiling, steps, region) {
                        return true;
                    }
                }
                // Bounded backstop when both direct replay (>4,096 tiles) and
                // blend_steps() decline (e.g., active overprint inside a dense
                // cell): paint the single rasterized cell rather than dropping blank.
                if let (Some(rect), Some((pixmap, transform, quality, tile_opacity, _))) = (
                    region.to_rect(),
                    renderer.prepare_tiling_paint_for(
                        tiling,
                        &tiling.commands,
                        0,
                        None,
                        BlendMode::Normal,
                        None,
                        1.0,
                    ),
                ) {
                    let paint = tiny_skia::Paint {
                        shader: tiny_skia::Pattern::new(
                            (*pixmap).as_ref(),
                            tiny_skia::SpreadMode::Repeat,
                            quality,
                            tile_opacity,
                            transform,
                        ),
                        blend_mode: tiny_skia::BlendMode::SourceOver,
                        anti_alias: false,
                        ..Default::default()
                    };
                    if let Some(ref mut target) = renderer.pixmap {
                        target.fill_rect(rect, &paint, tiny_skia::Transform::identity(), None);
                        renderer.dirty = Some(match renderer.dirty {
                            Some(d) => d.union(region),
                            None => region,
                        });
                        return true;
                    }
                }
                false
            },
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_tiling_stroke_backdrop_dependent(
        &mut self,
        path: &Path,
        skia_path: &tiny_skia::Path,
        style: &StrokeStyle,
        stroke: &tiny_skia::Stroke,
        grow: f32,
        anisotropic_outline: Option<&tiny_skia::Path>,
        anisotropic_hairline: Option<&tiny_skia::Path>,
        tiling: &TilingPattern,
        alpha: f32,
    ) -> bool {
        let opacity = unit(alpha);
        if opacity <= 0.0 {
            return false;
        }
        let steps = tiling.blend_steps();

        let draw_stroke_shape = |target: &mut tiny_skia::Pixmap,
                                 paint: &tiny_skia::Paint<'_>,
                                 xf: tiny_skia::Transform,
                                 clip: Option<&tiny_skia::Mask>| {
            if let Some(outline) = anisotropic_outline {
                target.fill_path(outline, paint, tiny_skia::FillRule::Winding, xf, clip);
            } else if let Some(hairline) = anisotropic_hairline {
                let mut hairline_stroke = Self::skia_stroke(style, 1.0, 1.0);
                hairline_stroke.dash = None;
                target.stroke_path(hairline, paint, &hairline_stroke, xf, clip);
            } else {
                target.stroke_path(skia_path, paint, stroke, xf, clip);
            }
        };

        // Fast path: single non-overlapping segment at full opacity.
        if opacity >= 1.0 && Self::tiling_is_non_overlapping(tiling) {
            if let Some([TilingBlendStep::Segment(seg)]) = steps.as_deref() {
                if let Some((pixmap, transform, quality, tile_opacity, _)) = self
                    .prepare_tiling_paint_for(
                        tiling,
                        &seg.commands,
                        seg.segment_id,
                        None,
                        BlendMode::Normal,
                        seg.bounds,
                        1.0,
                    )
                {
                    let paint = tiny_skia::Paint {
                        shader: tiny_skia::Pattern::new(
                            (*pixmap).as_ref(),
                            tiny_skia::SpreadMode::Repeat,
                            quality,
                            tile_opacity,
                            transform,
                        ),
                        blend_mode: Self::blend_mode_to_skia(seg.blend_mode),
                        anti_alias: true,
                        ..Default::default()
                    };
                    let painted = if let Some(outline) = anisotropic_outline {
                        self.fill_path_with_threshold(outline, &paint, tiny_skia::FillRule::Winding)
                    } else if let Some(hairline) = anisotropic_hairline {
                        let mut hairline_stroke = Self::skia_stroke(style, 1.0, 1.0);
                        hairline_stroke.dash = None;
                        self.stroke_path_with_threshold(hairline, &paint, &hairline_stroke, grow)
                    } else {
                        self.stroke_path_with_threshold(skia_path, &paint, stroke, grow)
                    };
                    if painted {
                        if let Some(outline) = anisotropic_outline {
                            self.mark_painted(outline.bounds(), 1.0);
                        } else {
                            self.mark_painted(skia_path.bounds(), grow);
                        }
                        return true;
                    }
                    if self.pixmap.is_some() {
                        return false;
                    }
                }
            }
        }

        let scope = self.pixmap.as_ref().map(|p| {
            if let Some(outline) = anisotropic_outline {
                Self::drawn_extent(outline.bounds(), 1.0, p.width(), p.height())
            } else {
                Self::drawn_extent(skia_path.bounds(), grow, p.width(), p.height())
            }
        });
        let white = Self::color_to_paint(&Color::white(), 1.0);
        self.with_backdrop_shape_coverage(
            opacity,
            scope,
            |renderer, band_offset| {
                if let Some(ref mut target) = renderer.pixmap {
                    draw_stroke_shape(target, &white, band_offset, None);
                    Self::threshold_white_shape(target, renderer.aliasing_threshold);
                }
            },
            |renderer, region| {
                if Self::tiling_is_non_overlapping(tiling) {
                    if let Some(ref steps) = steps {
                        if renderer.paint_tiling_plan_in_region(tiling, steps, region) {
                            return true;
                        }
                    }
                }
                if let Some(b) = Self::page_path_bounds(path) {
                    let reach = match style.join {
                        LineJoin::Miter => {
                            if style.miter_limit.is_finite() {
                                (style.miter_limit as f64).max(std::f64::consts::SQRT_2)
                            } else {
                                f64::INFINITY
                            }
                        }
                        _ => std::f64::consts::SQRT_2,
                    };
                    let width = if style.width.is_finite() {
                        style.page_space_width_bound().max(1.0) as f64
                    } else {
                        f64::INFINITY
                    };
                    let pad = (width * 0.5 * reach).max(0.5);
                    let region_rect = zpdf_core::Rect::new(
                        renderer.rect_x0 as f64
                            + (region.x0 as f64 + renderer.dev_origin_x as f64)
                                / renderer.scale as f64,
                        renderer.rect_y1 as f64
                            - (region.y1 as f64 + renderer.dev_origin_y as f64)
                                / renderer.scale_y as f64,
                        renderer.rect_x0 as f64
                            + (region.x1 as f64 + renderer.dev_origin_x as f64)
                                / renderer.scale as f64,
                        renderer.rect_y1 as f64
                            - (region.y0 as f64 + renderer.dev_origin_y as f64)
                                / renderer.scale_y as f64,
                    );
                    let bounds = if pad.is_finite() {
                        zpdf_core::Rect::new(
                            (b.x0 - pad).max(region_rect.x0),
                            (b.y0 - pad).max(region_rect.y0),
                            (b.x1 + pad).min(region_rect.x1),
                            (b.y1 + pad).min(region_rect.y1),
                        )
                    } else {
                        region_rect
                    };
                    if bounds.x1 > bounds.x0
                        && bounds.y1 > bounds.y0
                        && renderer.render_tiling_direct(tiling, bounds)
                    {
                        return true;
                    }
                }
                if let Some(ref steps) = steps {
                    if renderer.paint_tiling_plan_in_region(tiling, steps, region) {
                        return true;
                    }
                }
                // Bounded backstop when both direct replay (>4,096 tiles) and
                // blend_steps() decline: paint the single rasterized cell.
                if let (Some(rect), Some((pixmap, transform, quality, tile_opacity, _))) = (
                    region.to_rect(),
                    renderer.prepare_tiling_paint_for(
                        tiling,
                        &tiling.commands,
                        0,
                        None,
                        BlendMode::Normal,
                        None,
                        1.0,
                    ),
                ) {
                    let paint = tiny_skia::Paint {
                        shader: tiny_skia::Pattern::new(
                            (*pixmap).as_ref(),
                            tiny_skia::SpreadMode::Repeat,
                            quality,
                            tile_opacity,
                            transform,
                        ),
                        blend_mode: tiny_skia::BlendMode::SourceOver,
                        anti_alias: false,
                        ..Default::default()
                    };
                    if let Some(ref mut target) = renderer.pixmap {
                        target.fill_rect(rect, &paint, tiny_skia::Transform::identity(), None);
                        renderer.dirty = Some(match renderer.dirty {
                            Some(d) => d.union(region),
                            None => region,
                        });
                        return true;
                    }
                }
                false
            },
        )
    }

    fn render_fill(&mut self, path: &Path, rule: &FillRule, paint_spec: &Paint, alpha: f32) {
        let t = self.tick();
        let Some(skia_path) = self.build_skia_path(path) else {
            return self.tock(t, |s| &mut s.fill_ns);
        };
        // One device pixel of slack: a pixel the path only clips the corner of
        // still receives anti-aliased coverage. Check reachability before
        // rasterizing any tiling cell.
        if !self.reaches_target(skia_path.bounds(), 1.0) {
            return self.tock(t, |s| &mut s.fill_ns);
        }
        if let Paint::Tiling(tiling) = paint_spec {
            if self.tiling_is_backdrop_dependent(tiling) {
                let painted = self
                    .render_tiling_fill_backdrop_dependent(path, &skia_path, rule, tiling, alpha);
                self.tock(t, |s| &mut s.fill_ns);
                self.count(painted as u64, |s| &mut s.fills);
                return;
            }
        }
        let tile_guard: Arc<tiny_skia::Pixmap>;
        let paint = match paint_spec {
            Paint::Solid(c) => Self::color_to_paint(c, alpha),
            Paint::Gradient(grad) => {
                let Some(paint) = self.prepare_gradient_paint(grad, alpha) else {
                    return self.tock(t, |s| &mut s.fill_ns);
                };
                paint
            }
            Paint::Tiling(tiling) => {
                let Some((pixmap, transform, quality, opacity)) =
                    self.prepare_tiling_paint(tiling, alpha)
                else {
                    return self.tock(t, |s| &mut s.fill_ns);
                };
                tile_guard = pixmap;
                tiny_skia::Paint {
                    shader: tiny_skia::Pattern::new(
                        (*tile_guard).as_ref(),
                        tiny_skia::SpreadMode::Repeat,
                        quality,
                        opacity,
                        transform,
                    ),
                    anti_alias: true,
                    ..Default::default()
                }
            }
            // The interpreter resolves other shadings to images.
            _ => return self.tock(t, |s| &mut s.fill_ns),
        };
        let fill_rule = Self::fill_rule_to_skia(rule);
        let painted = self.fill_path_with_threshold(&skia_path, &paint, fill_rule);
        if painted {
            self.mark_painted(skia_path.bounds(), 1.0);
        }
        self.tock(t, |s| &mut s.fill_ns);
        self.count(painted as u64, |s| &mut s.fills);
    }

    fn render_stroke(&mut self, path: &Path, style: &StrokeStyle, paint_spec: &Paint, alpha: f32) {
        let t = self.tick();
        let anisotropic = self.scale != self.scale_y || style.linear_transform().is_some();
        let stroke = if anisotropic {
            // Conservative upper-bound stroke width for reachability culling.
            Self::skia_stroke_bound(style, self.scale.max(self.scale_y), 1.0)
        } else {
            self.build_skia_stroke(style)
        };
        // The *centerline's* bounds say nothing about how far the ink reaches:
        // joins, caps and miters all extend past it.
        let grow = stroke_overshoot(stroke.width, stroke.miter_limit);
        // A dashed stroke can have endpoints far beyond the device limits.
        // Limit and cull its visible runs instead of the uncut centerline.
        let raw_path = if anisotropic && style.dash.is_some() {
            None
        } else {
            let Some(line) = self.build_skia_path(path) else {
                return self.tock(t, |s| &mut s.stroke_ns);
            };
            if !self.reaches_target(line.bounds(), grow) {
                return self.tock(t, |s| &mut s.stroke_ns);
            }
            Some(line)
        };
        let (anisotropic_outline, anisotropic_hairline) = if anisotropic {
            match self.transformed_stroke_geometry(path, style, None) {
                Some(StrokeGeometry::Outline(outline)) => (Some(outline), None),
                Some(StrokeGeometry::Hairline(line)) => (None, Some(line)),
                Some(StrokeGeometry::Empty) | None => return self.tock(t, |s| &mut s.stroke_ns),
            }
        } else {
            (None, None)
        };
        let Some(skia_path) = raw_path
            .as_ref()
            .or(anisotropic_hairline.as_ref())
            .or(anisotropic_outline.as_ref())
        else {
            return self.tock(t, |s| &mut s.stroke_ns);
        };
        if let Paint::Tiling(tiling) = paint_spec {
            if self.tiling_is_backdrop_dependent(tiling) {
                let painted = self.render_tiling_stroke_backdrop_dependent(
                    path,
                    skia_path,
                    style,
                    &stroke,
                    grow,
                    anisotropic_outline.as_ref(),
                    anisotropic_hairline.as_ref(),
                    tiling,
                    alpha,
                );
                self.tock(t, |s| &mut s.stroke_ns);
                self.count(painted as u64, |s| &mut s.strokes);
                return;
            }
        }
        let tile_guard: Arc<tiny_skia::Pixmap>;
        let paint = match paint_spec {
            Paint::Solid(c) => Self::color_to_paint(c, alpha),
            Paint::Gradient(grad) => {
                let Some(paint) = self.prepare_gradient_paint(grad, alpha) else {
                    return self.tock(t, |s| &mut s.stroke_ns);
                };
                paint
            }
            Paint::Tiling(tiling) => {
                let Some((pixmap, transform, quality, opacity)) =
                    self.prepare_tiling_paint(tiling, alpha)
                else {
                    return self.tock(t, |s| &mut s.stroke_ns);
                };
                tile_guard = pixmap;
                tiny_skia::Paint {
                    shader: tiny_skia::Pattern::new(
                        (*tile_guard).as_ref(),
                        tiny_skia::SpreadMode::Repeat,
                        quality,
                        opacity,
                        transform,
                    ),
                    anti_alias: true,
                    ..Default::default()
                }
            }
            _ => return self.tock(t, |s| &mut s.stroke_ns),
        };
        let painted = if let Some(ref outline) = anisotropic_outline {
            self.fill_path_with_threshold(outline, &paint, tiny_skia::FillRule::Winding)
        } else if let Some(ref hairline) = anisotropic_hairline {
            let mut hairline_stroke = Self::skia_stroke(style, 1.0, 1.0);
            hairline_stroke.dash = None;
            self.stroke_path_with_threshold(hairline, &paint, &hairline_stroke, grow)
        } else {
            self.stroke_path_with_threshold(skia_path, &paint, &stroke, grow)
        };
        if painted {
            if let Some(ref outline) = anisotropic_outline {
                self.mark_painted(outline.bounds(), 1.0);
            } else {
                self.mark_painted(skia_path.bounds(), grow);
            }
        }
        self.tock(t, |s| &mut s.stroke_ns);
        self.count(painted as u64, |s| &mut s.strokes);
    }

    /// Device-space tiny-skia stroke parameters for `style`.
    fn build_skia_stroke(&self, style: &StrokeStyle) -> tiny_skia::Stroke {
        // Hairline boost: never let a stroke fall below one device pixel
        // (matches pdfium; keeps thin diagram strokes legible at low DPI, and
        // renders PDF zero-width strokes as 1px hairlines).
        Self::skia_stroke(style, self.stroke_scale(), 1.0)
    }

    /// Conservative upper-bound tiny-skia stroke parameters for reachability
    /// and dirty-bounds estimation, honoring `style.page_space_width_bound()`.
    fn skia_stroke_bound(style: &StrokeStyle, scale: f32, min_width: f32) -> tiny_skia::Stroke {
        let mut s = Self::skia_stroke(style, scale, min_width);
        s.width = (style.page_space_width_bound() * scale).max(min_width);
        s
    }

    /// tiny-skia stroke parameters for `style` with lengths scaled by `scale`
    /// and the width at least `min_width`.
    fn skia_stroke(style: &StrokeStyle, scale: f32, min_width: f32) -> tiny_skia::Stroke {
        tiny_skia::Stroke {
            width: (style.width * scale).max(min_width),
            line_cap: match style.cap {
                LineCap::Butt => tiny_skia::LineCap::Butt,
                LineCap::Round => tiny_skia::LineCap::Round,
                LineCap::Square => tiny_skia::LineCap::Square,
            },
            line_join: match style.join {
                LineJoin::Miter => tiny_skia::LineJoin::Miter,
                LineJoin::Round => tiny_skia::LineJoin::Round,
                LineJoin::Bevel => tiny_skia::LineJoin::Bevel,
            },
            miter_limit: style.miter_limit,
            dash: Self::stroke_dash(style, scale),
        }
    }

    /// Build a device-space tiny-skia dash from the stroke style. Degenerate
    /// patterns (empty/all-zero/negative entries) return `None` → solid stroke.
    /// PDF allows odd-length dash arrays (the pattern repeats, so `[3]` means
    /// 3 on / 3 off); tiny-skia requires an even count, so odd arrays are doubled.
    fn stroke_dash(style: &StrokeStyle, scale: f32) -> Option<tiny_skia::StrokeDash> {
        let dash = style.dash.as_ref()?;
        if zpdf_render::dash::is_degenerate(&dash.array) {
            return None;
        }
        let mut array: Vec<f32> = dash.array.iter().map(|v| v * scale).collect();
        if array.len() % 2 == 1 {
            // Avoid clone: reserve and extend from within the same vec
            array.reserve(array.len());
            let len = array.len();
            for i in 0..len {
                array.push(array[i]);
            }
        }
        tiny_skia::StrokeDash::new(array, dash.phase * scale)
    }

    fn path_to_skia_user_space(path: &Path) -> Option<tiny_skia::Path> {
        let mut pb = tiny_skia::PathBuilder::new();
        for elem in path {
            match elem {
                PathElement::MoveTo(p) => pb.move_to(p.x as f32, p.y as f32),
                PathElement::LineTo(p) => pb.line_to(p.x as f32, p.y as f32),
                PathElement::CurveTo(c1, c2, end) => pb.cubic_to(
                    c1.x as f32,
                    c1.y as f32,
                    c2.x as f32,
                    c2.y as f32,
                    end.x as f32,
                    end.y as f32,
                ),
                PathElement::Close => pb.close(),
            }
        }
        pb.finish()
    }

    fn skia_path_to_display_list(skia_path: &tiny_skia::Path) -> Path {
        let mut out = Path::new();
        let mut cur = zpdf_core::Point::new(0.0, 0.0);
        let mut subpath_start = cur;
        for seg in skia_path.segments() {
            match seg {
                tiny_skia::PathSegment::MoveTo(p) => {
                    let pt = zpdf_core::Point::new(p.x as f64, p.y as f64);
                    out.move_to(pt);
                    cur = pt;
                    subpath_start = pt;
                }
                tiny_skia::PathSegment::LineTo(p) => {
                    let pt = zpdf_core::Point::new(p.x as f64, p.y as f64);
                    out.line_to(pt);
                    cur = pt;
                }
                tiny_skia::PathSegment::QuadTo(c, end) => {
                    let q = zpdf_core::Point::new(c.x as f64, c.y as f64);
                    let p2 = zpdf_core::Point::new(end.x as f64, end.y as f64);
                    let c1 = zpdf_core::Point::new(
                        cur.x + (2.0 / 3.0) * (q.x - cur.x),
                        cur.y + (2.0 / 3.0) * (q.y - cur.y),
                    );
                    let c2 = zpdf_core::Point::new(
                        p2.x + (2.0 / 3.0) * (q.x - p2.x),
                        p2.y + (2.0 / 3.0) * (q.y - p2.y),
                    );
                    out.curve_to(c1, c2, p2);
                    cur = p2;
                }
                tiny_skia::PathSegment::CubicTo(c1, c2, end) => {
                    let p2 = zpdf_core::Point::new(end.x as f64, end.y as f64);
                    out.curve_to(
                        zpdf_core::Point::new(c1.x as f64, c1.y as f64),
                        zpdf_core::Point::new(c2.x as f64, c2.y as f64),
                        p2,
                    );
                    cur = p2;
                }
                tiny_skia::PathSegment::Close => {
                    out.close();
                    cur = subpath_start;
                }
            }
        }
        out
    }

    /// Bake hairline dashes into destination coordinates, clipping long paths
    /// before expansion. Over-budget hairlines retain a solid centerline for
    /// the remaining subpaths. A gap yields an empty path, a rejection None.
    #[doc(hidden)]
    pub fn dash_path_in_viewport(
        path: &Path,
        style: &StrokeStyle,
        placement: &zpdf_core::Matrix,
        viewport: Option<Rect>,
        device_scale: f32,
    ) -> Option<Path> {
        if !placement.is_finite()
            || path
                .points()
                .iter()
                .any(|p| !p.x.is_finite() || !p.y.is_finite())
        {
            return None;
        }
        if style.dash.is_none() {
            return Some(path.map_points(|p| p.transform(placement)));
        }
        let hairline = StrokeStyle {
            width: 0.0,
            ..style.clone()
        };
        match transform_stroke_to_page(path, &hairline, placement, None, viewport, device_scale) {
            TransformedStroke::Stroked(line, solid) if solid.dash.is_none() => Some(line),
            TransformedStroke::Empty => Some(Path::new()),
            _ => None,
        }
    }

    /// Apply `style`'s dash pattern to `path` in its own user coordinate space.
    ///
    /// Returns a clone of `path` unchanged when `style` has no active dash
    /// pattern, or an empty [`Path`] if dashing yields no visible segments.
    #[doc(hidden)]
    pub fn dash_path(path: &Path, style: &StrokeStyle, resolution_scale: f32) -> Path {
        let pen = style.normalized_pen();
        let style = pen.as_ref().map_or(style, |(_, local)| local);
        let Some(dash) = Self::stroke_dash(style, 1.0) else {
            return path.clone();
        };
        if let Some(([a, b, c, d], _)) = pen {
            let Some((local, ox, oy)) = Self::build_prestroke_skia_path(path, [a, b, c, d]) else {
                return Path::new();
            };
            let res = resolution_scale.clamp(0.25, 1024.0);
            let Some(dashed) = local.dash(&dash, res) else {
                return Path::new();
            };
            let back = zpdf_core::Matrix::new(a, b, c, d, ox, oy);
            return skia_path_to_dl_transformed(&dashed, &back);
        }
        let Some(skia_path) = Self::path_to_skia_user_space(path) else {
            return Path::new();
        };
        let res = resolution_scale.max(0.25);
        let Some(dashed) = skia_path.dash(&dash, res) else {
            return Path::new();
        };
        Self::skia_path_to_display_list(&dashed)
    }

    // Keep ordinary in-view strokes on the direct tiny-skia path. For long
    // dashes, bound the work before narrowing coordinates or expanding runs.
    fn dash_clip_view(
        path: &Path,
        style: &StrokeStyle,
        placement: &zpdf_core::Matrix,
        viewport: Option<Rect>,
    ) -> Option<Rect> {
        let view = viewport?.normalize();
        (style.width > 0.0
            && style.dash.is_some()
            && path.points().iter().any(|p| {
                let p = p.transform(placement);
                p.x < view.x0 || p.x > view.x1 || p.y < view.y0 || p.y > view.y1
            }))
        .then_some(view)
    }

    fn clipped_outline(
        path: &Path,
        style: &StrokeStyle,
        placement: &zpdf_core::Matrix,
        view: Rect,
        min_width: f32,
        resolution_scale: f32,
    ) -> Option<Path> {
        if path
            .points()
            .iter()
            .any(|p| !p.x.is_finite() || !p.y.is_finite())
        {
            return None;
        }
        match transform_stroke_impl(
            path,
            style,
            placement,
            None,
            Some(view),
            resolution_scale,
            Some(min_width),
        ) {
            TransformedStroke::Filled(outline) => Some(outline),
            TransformedStroke::Empty => Some(Path::new()),
            TransformedStroke::Stroked(..) => None,
        }
    }

    /// Expand a stroke for a bounded destination, preserving the dash phase
    /// over invisible prefixes and padding the viewport for caps and joins.
    #[doc(hidden)]
    pub fn stroke_path_to_outline_in_viewport(
        path: &Path,
        style: &StrokeStyle,
        min_width: f32,
        resolution_scale: f32,
        viewport: Rect,
    ) -> Option<Path> {
        let identity = zpdf_core::Matrix::identity();
        if let Some(view) = Self::dash_clip_view(path, style, &identity, Some(viewport)) {
            return Self::clipped_outline(
                path,
                style,
                &identity,
                view,
                min_width,
                resolution_scale,
            )
            .filter(|outline| !outline.is_empty());
        }
        Self::stroke_path_to_outline(path, style, min_width, resolution_scale)
    }

    /// Expand a display-list path stroke (including caps, joins, miter limit,
    /// and dashes) into a filled outline in the path's own user coordinate
    /// space.
    ///
    /// `min_width` specifies the minimum user-space stroke width independently
    /// of `resolution_scale` (which only controls curve flattening).
    #[doc(hidden)]
    pub fn stroke_path_to_outline(
        path: &Path,
        style: &StrokeStyle,
        min_width: f32,
        resolution_scale: f32,
    ) -> Option<Path> {
        if let Some((normalized, local_style)) = style.normalized_pen() {
            let (local, ox, oy) = Self::build_prestroke_skia_path(path, normalized)?;
            let [a, b, c, d] = normalized;
            let res = resolution_scale.clamp(0.25, 1024.0);
            let skia_stroke = Self::skia_stroke(&local_style, 1.0, min_width.max(0.0));
            let dashed_path;
            let path_to_stroke = if let Some(ref dash) = skia_stroke.dash {
                dashed_path = local.dash(dash, res)?;
                &dashed_path
            } else {
                &local
            };
            let outlined = path_to_stroke.stroke(&skia_stroke, res)?;
            let back = zpdf_core::Matrix::new(a, b, c, d, ox, oy);
            let out = skia_path_to_dl_transformed(&outlined, &back);
            return (!out.is_empty()).then_some(out);
        }
        let skia_path = Self::path_to_skia_user_space(path)?;
        let res = resolution_scale.max(0.25);
        let skia_stroke = Self::skia_stroke(style, 1.0, min_width.max(0.0));
        // `tiny_skia::Path::stroke` does not apply `stroke.dash`; dash first
        // identically to `Pixmap::stroke_path`.
        let dashed_path;
        let path_to_stroke = if let Some(ref dash) = skia_stroke.dash {
            dashed_path = skia_path.dash(dash, res)?;
            &dashed_path
        } else {
            &skia_path
        };
        let outlined = path_to_stroke.stroke(&skia_stroke, res)?;
        let out = Self::skia_path_to_display_list(&outlined);
        (!out.is_empty()).then_some(out)
    }

    /// Render a glyph run with a specific alpha override (used by knockout groups).
    fn render_glyph_run_with_alpha(&mut self, run: &GlyphRun, alpha_override: f32) {
        let font_cache = match self.font_cache {
            Some(fc) => fc,
            None => return,
        };
        let font = match font_cache.get(run.font_id) {
            Some(f) => f,
            None => return,
        };
        if !font.has_font_data() {
            if !run.glyphs.is_empty() {
                tracing::debug!(
                    "skipping glyph run ({} glyphs) for font '{}' with no font program",
                    run.glyphs.len(),
                    font.base_font
                );
            }
            return;
        }

        if let Paint::Tiling(tiling) = &run.paint {
            if self.tiling_is_backdrop_dependent(tiling) {
                if let Some(steps) = tiling.blend_steps() {
                    let opacity = unit(alpha_override);
                    if opacity <= 0.0 {
                        return;
                    }
                    self.count(run.glyphs.len() as u64, |s| &mut s.glyphs);
                    // Fast path: single non-overlapping segment at full opacity
                    // for outline glyphs. Type 3 glyphs route through
                    // `render_type3_backdrop_tiling` so explicit `d0` colors,
                    // overlapping sub-shapes, and glyph-local clips composite
                    // in exact painter's order.
                    if !font.is_type3() && opacity >= 1.0 && Self::tiling_is_non_overlapping(tiling)
                    {
                        if let [TilingBlendStep::Segment(seg)] = steps.as_slice() {
                            if let Some((pixmap, transform, quality, tile_opacity, _)) = self
                                .prepare_tiling_paint_for(
                                    tiling,
                                    &seg.commands,
                                    seg.segment_id,
                                    None,
                                    BlendMode::Normal,
                                    seg.bounds,
                                    1.0,
                                )
                            {
                                let paint = tiny_skia::Paint {
                                    shader: tiny_skia::Pattern::new(
                                        (*pixmap).as_ref(),
                                        tiny_skia::SpreadMode::Repeat,
                                        quality,
                                        tile_opacity,
                                        transform,
                                    ),
                                    blend_mode: Self::blend_mode_to_skia(seg.blend_mode),
                                    anti_alias: true,
                                    ..Default::default()
                                };
                                self.render_outline_glyphs(run, font, &paint);
                                return;
                            }
                        }
                    }

                    // Multi-pass / overlapping / translucent glyph run: rasterize
                    // glyph coverage ONCE into a region-sized scratch alpha
                    // surface, evaluate the full pattern plan at 1.0 coverage,
                    // and apply glyph AA coverage × object opacity ONCE.
                    // For Type 3 fonts, preserve intrinsic colored (`d0`) non-mask
                    // images instead of feeding them into the tiling coverage mask.
                    if font.is_type3() {
                        self.render_type3_backdrop_tiling(run, font, tiling, &steps, opacity);
                        return;
                    }
                    let scope = self.outline_glyph_run_scope(run, font);
                    let white = Self::color_to_paint(&Color::white(), 1.0);
                    self.with_backdrop_shape_coverage(
                        opacity,
                        scope,
                        |renderer, _band_offset| {
                            renderer.render_outline_glyphs(run, font, &white);
                        },
                        |renderer, region| {
                            renderer.paint_tiling_plan_in_region(tiling, &steps, region)
                        },
                    );
                    return;
                }
            }
        }

        let tile_guard: Arc<tiny_skia::Pixmap>;
        let paint = match &run.paint {
            Paint::Solid(c) => Self::color_to_paint(c, alpha_override),
            Paint::Gradient(grad) => {
                let Some(paint) = self.prepare_gradient_paint(grad, alpha_override) else {
                    return;
                };
                paint
            }
            Paint::Tiling(tiling) => {
                let Some((pixmap, transform, quality, opacity)) =
                    self.prepare_tiling_paint(tiling, alpha_override)
                else {
                    return;
                };
                tile_guard = pixmap;
                tiny_skia::Paint {
                    shader: tiny_skia::Pattern::new(
                        (*tile_guard).as_ref(),
                        tiny_skia::SpreadMode::Repeat,
                        quality,
                        opacity,
                        transform,
                    ),
                    anti_alias: true,
                    ..Default::default()
                }
            }
            _ => return,
        };

        // Counted once the run is known to actually paint, so the counter means
        // "glyph instances drawn" rather than "glyph runs seen".
        self.count(run.glyphs.len() as u64, |s| &mut s.glyphs);
        if font.is_type3() {
            // Type3 glyphs are content streams interpreted per glyph (see
            // `render_type3_glyphs`). Their cost lands in `glyph_raster_ns`:
            // they *are* glyph rasterization, just not outline-based.
            let t = self.tick();
            self.render_type3_glyphs(run, font, &paint, alpha_override);
            self.tock(t, |s| &mut s.glyph_raster_ns);
        } else {
            self.render_outline_glyphs(run, font, &paint);
        }
    }

    fn render_glyph_run(&mut self, run: &GlyphRun) {
        self.render_glyph_run_with_alpha(run, run.alpha)
    }

    // A path made only of open, single-point subpaths covers nothing,
    // even with round caps (ISO 32000-1 §§8.5.3.2–8.5.4). tiny-skia
    // returns no path for these moves, just as it does for invalid input.
    fn clip_has_only_moves(path: &Path) -> bool {
        path.iter()
            .all(|e| matches!(e, PathElement::MoveTo(p) if p.x.is_finite() && p.y.is_finite()))
    }

    fn push_clip(&mut self, path: &Path, rule: &FillRule) {
        let t = self.tick();
        let Some(pixmap) = self.pixmap.as_ref() else {
            return self.tock(t, |s| &mut s.clip_ns);
        };
        let (pw, ph) = (pixmap.width(), pixmap.height());

        // Budget guard: once the page has spent its clip-mask pixel-work, stop
        // building new masks (which would hang on 100k-clip pages). The
        // matching PopClip pops a `Skipped` frame and the previously-active
        // clip stays in force — strictly tighter than dropping clipping entirely.
        if self.clip_pixel_spent >= MAX_CLIP_PIXEL_WORK {
            self.clip_stack.push(ClipFrame::Skipped);
            return self.tock(t, |s| &mut s.clip_ns);
        }

        let skia_path = self.build_skia_path(path);
        if skia_path.is_none() && !Self::clip_has_only_moves(path) {
            // A non-finite/out-of-range clip path: keep push/pop balanced.
            self.clip_stack.push(ClipFrame::Skipped);
            return self.tock(t, |s| &mut s.clip_ns);
        }

        let Some(mut mask) = self.take_mask(pw, ph) else {
            self.aliasing_limit_hit |= self.aliasing_threshold.is_some();
            self.clip_stack.push(ClipFrame::Skipped);
            return self.tock(t, |s| &mut s.clip_ns);
        };
        // The fill and the intersection below only touch the path's extent.
        let extent = skia_path.as_ref().map_or(0, |path| {
            Self::drawn_extent(path.bounds(), 1.0, pw, ph).area()
        });
        self.clip_pixel_spent = self.clip_pixel_spent.saturating_add(extent);

        if let Some(skia_path) = &skia_path {
            mask.fill_path(
                skia_path,
                Self::fill_rule_to_skia(rule),
                true, // anti-alias clip edges (thresholded below when `aliasing_threshold` is set)
                tiny_skia::Transform::identity(),
            );
            let clip_extent = Self::drawn_extent(skia_path.bounds(), 1.0, pw, ph);
            let w = pw as usize;
            let (x0, x1) = (clip_extent.x0 as usize, clip_extent.x1 as usize);
            let current_data = self.current_clip.as_ref().map(|c| c.data());
            let mask_data = mask.data_mut();
            if let Some(threshold) = self.aliasing_threshold {
                for y in clip_extent.y0 as usize..clip_extent.y1 as usize {
                    let row = y * w;
                    for x in x0..x1 {
                        let i = row + x;
                        let cov = Self::threshold_coverage(mask_data[i], threshold);
                        mask_data[i] = match current_data {
                            Some(current) => mul255(cov, current[i]),
                            None => cov,
                        };
                    }
                }
            } else if let Some(current) = current_data {
                for y in clip_extent.y0 as usize..clip_extent.y1 as usize {
                    let row = y * w;
                    for x in x0..x1 {
                        let i = row + x;
                        mask_data[i] = mul255(mask_data[i], current[i]);
                    }
                }
            }
        }

        let frame = match self.current_clip.take() {
            Some(old) => ClipFrame::Mask(old, self.clip_bounds),
            None => ClipFrame::Empty,
        };
        self.clip_stack.push(frame);
        self.current_clip = Some(mask);
        // The new clip's device extent: its path's bbox plus the anti-aliased
        // edge. It is deliberately *not* intersected with the outgoing clip.
        // The mask is only combined with that clip across a bbox-restricted
        // loop, so outside the loop the mask keeps the new path's own coverage;
        // a region that must contain every pixel the active mask can be
        // non-zero in therefore has to come from the new clip alone.
        self.clip_bounds = Some(skia_path.as_ref().map_or(
            PaintedBounds {
                x0: 0,
                y0: 0,
                x1: 0,
                y1: 0,
            },
            |path| Self::drawn_extent(path.bounds(), 1.0, pw, ph),
        ));
        self.tock(t, |s| &mut s.clip_ns);
        self.count(1, |s| &mut s.clips_pushed);
    }

    fn pop_clip(&mut self) {
        let t = self.tick();
        match self.clip_stack.pop() {
            // Budget-skipped push: leave the active clip untouched.
            Some(ClipFrame::Skipped) => {}
            Some(ClipFrame::Mask(prev, prev_bounds)) => {
                if let Some(removed) = self.current_clip.replace(prev) {
                    self.recycle_mask(removed, self.clip_bounds);
                }
                self.clip_bounds = prev_bounds;
            }
            Some(ClipFrame::Empty) => {
                if let Some(mask) = self.current_clip.take() {
                    self.recycle_mask(mask, self.clip_bounds);
                }
                self.clip_bounds = None;
            }
            None => {}
        }
        self.tock(t, |s| &mut s.clip_ns);
    }

    /// A zeroed `width`×`height` clip mask: a pooled one, else a new one
    /// within [`MAX_CLIP_MASK_BYTES`] (charged as full-raster clip work, since
    /// the allocation zeroes it all).
    fn take_mask(&mut self, width: u32, height: u32) -> Option<tiny_skia::Mask> {
        if let Some(mask) = self.mask_pool.take((width, height)) {
            return Some(mask);
        }
        let bytes = width as u64 * height as u64;
        // A differently sized idle crop mask must never displace a clip
        // that fits alongside the live masks.
        while self.clip_mask_bytes.saturating_add(bytes) > MAX_CLIP_MASK_BYTES {
            let idle = self.mask_pool.evict()?;
            self.clip_mask_bytes -= u64::from(idle.width()) * u64::from(idle.height());
        }
        let mask = tiny_skia::Mask::new(width, height)?;
        self.clip_mask_bytes += bytes;
        self.clip_pixel_spent = self.clip_pixel_spent.saturating_add(bytes);
        Some(mask)
    }

    /// Zero a retired clip mask over `bounds`, which holds every pixel it can
    /// be non-zero in (the clip's `clip_bounds`), and keep it for reuse.
    fn recycle_mask(&mut self, mut mask: tiny_skia::Mask, bounds: Option<PaintedBounds>) {
        let width = mask.width() as usize;
        let height = mask.height() as usize;
        let data = mask.data_mut();
        match bounds {
            Some(b) => {
                let (x0, x1) = ((b.x0 as usize).min(width), (b.x1 as usize).min(width));
                for y in (b.y0 as usize).min(height)..(b.y1 as usize).min(height) {
                    if x0 < x1 {
                        data[y * width + x0..y * width + x1].fill(0);
                    }
                }
            }
            None => data.fill(0),
        }
        self.mask_pool.push(mask);
    }

    /// A fully transparent `width`×`height` surface: a pooled one, or a new
    /// allocation (`None` when that fails).
    fn take_surface(&mut self, width: u32, height: u32) -> Option<tiny_skia::Pixmap> {
        if let Some(at) = self
            .surface_pool
            .iter()
            .rposition(|p| (p.width(), p.height()) == (width, height))
        {
            let surface = self.surface_pool.remove(at);
            self.pooled_surface_bytes = self
                .pooled_surface_bytes
                .saturating_sub(surface_bytes(&surface));
            return Some(surface);
        }
        tiny_skia::Pixmap::new(width, height)
    }

    /// Evict the oldest entries first, before allocating a new surface.
    fn trim_surface_pool(&mut self, max_bytes: u64, max_count: usize) {
        while self.pooled_surface_bytes > max_bytes || self.surface_pool.len() > max_count {
            let surface = self.surface_pool.remove(0);
            self.pooled_surface_bytes = self
                .pooled_surface_bytes
                .saturating_sub(surface_bytes(&surface));
        }
    }

    /// Whether `bytes` more surface memory fit [`MAX_BLEND_SURFACE_BYTES`]
    /// beside the live surfaces, releasing pooled ones to make room.
    fn surface_room(&mut self, bytes: u64) -> bool {
        let needed = self.blend_surface_bytes.saturating_add(bytes);
        self.trim_surface_pool(
            MAX_BLEND_SURFACE_BYTES.saturating_sub(needed),
            MAX_POOLED_SURFACES,
        );
        needed <= MAX_BLEND_SURFACE_BYTES
    }

    /// Clear a retired surface over `painted`, which holds every pixel it
    /// painted (see [`PaintedBounds`]), and pool it when the budget has room.
    fn recycle_surface(&mut self, mut surface: tiny_skia::Pixmap, painted: Option<PaintedBounds>) {
        let bytes = surface_bytes(&surface);
        let needed = self.blend_surface_bytes.saturating_add(bytes);
        if needed > MAX_BLEND_SURFACE_BYTES {
            return;
        }
        self.trim_surface_pool(MAX_BLEND_SURFACE_BYTES - needed, MAX_POOLED_SURFACES - 1);
        if let Some(region) = painted.filter(|r| !r.is_empty()) {
            let stride = surface.width() as usize * 4;
            let (x0, x1) = (region.x0 as usize * 4, region.x1 as usize * 4);
            let data = surface.data_mut();
            for y in region.y0 as usize..region.y1 as usize {
                if let Some(row) = data.get_mut(y * stride + x0..y * stride + x1) {
                    row.fill(0);
                }
            }
        }
        self.pooled_surface_bytes += bytes;
        self.surface_pool.push(surface);
        self.record_blend_surface_peak();
    }

    /// Intersect the clip with a stroked path's outline. tiny-skia masks cannot
    /// stroke directly, so the stroke is rasterized into a scratch pixmap and
    /// its alpha lifted into a coverage mask. Used to clip pattern/shading
    /// paints to a stroke.
    fn push_clip_stroke(&mut self, path: &Path, style: &StrokeStyle) {
        self.push_transformed_clip_stroke(path, style, None);
    }

    fn push_transformed_clip_stroke(
        &mut self,
        path: &Path,
        style: &StrokeStyle,
        glyph_to_page: Option<&zpdf_core::Matrix>,
    ) {
        let Some(pixmap) = self.pixmap.as_ref() else {
            return;
        };
        let (pw, ph) = (pixmap.width(), pixmap.height());

        if self.clip_pixel_spent >= MAX_CLIP_PIXEL_WORK {
            self.clip_stack.push(ClipFrame::Skipped);
            return;
        }
        if Self::clip_has_only_moves(path) {
            self.push_clip(&Path::new(), &FillRule::NonZero);
            return;
        }
        let anisotropic = glyph_to_page.is_some()
            || self.scale != self.scale_y
            || style.linear_transform().is_some();
        let raw_path = if anisotropic && style.dash.is_some() {
            None
        } else {
            let page_path = glyph_to_page.map(|m| Self::type3_path_to_page(path, m));
            let Some(line) = self.build_skia_path(page_path.as_ref().unwrap_or(path)) else {
                self.clip_stack.push(ClipFrame::Skipped);
                return;
            };
            Some(line)
        };
        let (anisotropic_outline, anisotropic_hairline) = if anisotropic {
            match self.transformed_stroke_geometry(path, style, glyph_to_page) {
                Some(StrokeGeometry::Outline(outline)) => (Some(outline), None),
                Some(StrokeGeometry::Hairline(line)) => (None, Some(line)),
                Some(StrokeGeometry::Empty) => {
                    self.push_clip(&Path::new(), &FillRule::NonZero);
                    return;
                }
                None => {
                    self.clip_stack.push(ClipFrame::Skipped);
                    return;
                }
            }
        } else {
            (None, None)
        };
        let Some(skia_path) = raw_path
            .as_ref()
            .or(anisotropic_hairline.as_ref())
            .or(anisotropic_outline.as_ref())
        else {
            self.clip_stack.push(ClipFrame::Skipped);
            return;
        };
        let stroke = if anisotropic {
            Self::skia_stroke_bound(style, self.scale.max(self.scale_y), 1.0)
        } else {
            self.build_skia_stroke(style)
        };
        // Where the stroked outline can reach: the centerline bbox says nothing
        // about joins, caps and miters (see `stroke_overshoot`).
        let extent = if let Some(ref outline) = anisotropic_outline {
            Self::drawn_extent(outline.bounds(), 1.0, pw, ph)
        } else {
            let grow = stroke_overshoot(stroke.width, stroke.miter_limit);
            Self::drawn_extent(skia_path.bounds(), grow, pw, ph)
        };
        let hairline_stroke;
        let source = if let Some(ref outline) = anisotropic_outline {
            CoverageSource::Fill(outline, tiny_skia::FillRule::Winding)
        } else if let Some(ref hairline) = anisotropic_hairline {
            let mut pen = Self::skia_stroke(style, 1.0, 1.0);
            pen.dash = None;
            hairline_stroke = pen;
            CoverageSource::Stroke(hairline, &hairline_stroke)
        } else {
            CoverageSource::Stroke(skia_path, &stroke)
        };
        let mask = if let Some(threshold) = self.aliasing_threshold {
            let Some(mut mask) = self.take_mask(pw, ph) else {
                self.aliasing_limit_hit = true;
                self.clip_stack.push(ClipFrame::Skipped);
                return;
            };
            self.thresholded_runs(source, extent, threshold, |_, clip, x, y, len| {
                let start = y as usize * pw as usize + x as usize;
                let span = start..start + len as usize;
                if let Some(clip) = clip {
                    mask.data_mut()[span.clone()].copy_from_slice(&clip.data()[span]);
                } else {
                    mask.data_mut()[span].fill(255);
                }
            });
            mask
        } else {
            let scratch_bytes = pw as u64 * ph as u64 * 4;
            if !self
                .surface_pool
                .iter()
                .any(|p| (p.width(), p.height()) == (pw, ph))
                && !self.surface_room(scratch_bytes)
            {
                self.clip_stack.push(ClipFrame::Skipped);
                return;
            }
            let Some(mut scratch) = self.take_surface(pw, ph) else {
                self.clip_stack.push(ClipFrame::Skipped);
                return;
            };
            let Some(mut mask) = self.take_mask(pw, ph) else {
                self.recycle_surface(scratch, None);
                self.clip_stack.push(ClipFrame::Skipped);
                return;
            };
            source.draw_rgba(&mut scratch, tiny_skia::Transform::identity());
            // Intersect the antialiased stroke with the active clip over its extent.
            let current_data = self.current_clip.as_ref().map(|current| current.data());
            let pixels = scratch.pixels();
            let mask_data = mask.data_mut();
            for y in extent.y0 as usize..extent.y1 as usize {
                let row = y * pw as usize;
                for x in extent.x0 as usize..extent.x1 as usize {
                    let i = row + x;
                    let coverage = pixels[i].alpha();
                    mask_data[i] = match current_data {
                        Some(current) => mul255(coverage, current[i]),
                        None => coverage,
                    };
                }
            }
            self.recycle_surface(scratch, Some(extent));
            mask
        };
        self.clip_pixel_spent = self.clip_pixel_spent.saturating_add(extent.area());

        let frame = match self.current_clip.take() {
            Some(old) => ClipFrame::Mask(old, self.clip_bounds),
            None => ClipFrame::Empty,
        };
        self.clip_stack.push(frame);
        self.current_clip = Some(mask);
        self.clip_bounds = Some(extent);
    }

    fn push_blend_group(
        &mut self,
        blend_mode: BlendMode,
        isolated: bool,
        knockout: bool,
        alpha: f32,
        mask: Option<&SoftMask>,
    ) {
        let _ = self.push_blend_group_scoped(blend_mode, isolated, knockout, alpha, mask, None);
    }

    fn record_blend_surface_peak(&mut self) {
        let total = self
            .blend_surface_bytes
            .saturating_add(self.pooled_surface_bytes);
        if total > self.peak_blend_surface_bytes {
            self.peak_blend_surface_bytes = total;
        }
    }

    fn logical_blend_depth(&self) -> usize {
        self.soft_mask_depth
            .saturating_add(self.blend_stack.len())
            .saturating_add(self.non_isolated_depth)
            .saturating_add(self.elided_blend_depth)
    }

    fn push_blend_group_scoped(
        &mut self,
        blend_mode: BlendMode,
        isolated: bool,
        knockout: bool,
        alpha: f32,
        mask: Option<&SoftMask>,
        scoped_region: Option<PaintedBounds>,
    ) -> PushBlendOutcome {
        // Once a group is skipped, all of its nested groups must also be
        // structural no-ops until the matching pops drain the skipped depth.
        // Otherwise a nested pop could accidentally close the real outer group.
        if self.skipped_blend_depth > 0 {
            self.skipped_blend_depth = self.skipped_blend_depth.saturating_add(1);
            return PushBlendOutcome::Pushed;
        }
        let depth = self.logical_blend_depth();
        if depth >= self.max_blend_group_depth {
            self.skipped_blend_depth = 1;
            tracing::warn!(
                limit = self.max_blend_group_depth,
                "blend-group nesting exceeds configured limit; using passthrough"
            );
            return PushBlendOutcome::Pushed;
        }

        // Rasterize the soft mask before parking the base pixmap (needs dims).
        let mask_plane = mask.and_then(|m| self.soft_mask_plane(m));

        // During Pass 2/3 of an enclosing non-isolated non-`Normal` group we
        // only need accumulated Porter-Duff alpha `α_g` (or geometric shape
        // `f_G` at full opacity) over transparent. Because every PDF blend mode
        // shares `α_out = α_b + α_s * (1 - α_b)`, a nested non-isolated
        // non-`Normal` group contributes the exact same alpha/shape when
        // evaluated in a single pass as an isolated `Normal` group — avoiding
        // exponential `2^depth` recursive replays.
        let (blend_mode, isolated, alpha) = if self.shape_only_pass {
            (
                BlendMode::Normal,
                true,
                if unit(alpha) > 0.0 { 1.0 } else { 0.0 },
            )
        } else if self.alpha_only_pass && !isolated && !knockout && blend_mode != BlendMode::Normal
        {
            (BlendMode::Normal, true, alpha)
        } else {
            (blend_mode, isolated, alpha)
        };

        // A non-isolated group with no group-as-a-unit operation (Normal blend,
        // full alpha, no soft mask, not knockout) is exactly equivalent to
        // drawing its elements straight onto the backdrop — and that is the only
        // way element-level blend modes inside it correctly see the backdrop.
        // Park nothing; a 1×1 sentinel keeps push/pop balanced.
        let passthrough = !isolated
            && !knockout
            && blend_mode == BlendMode::Normal
            && alpha >= 1.0
            && mask_plane.is_none();
        if passthrough {
            if let Some(sentinel) = tiny_skia::Pixmap::new(1, 1) {
                self.blend_stack.push(BlendEntry {
                    pixmap: sentinel,
                    dirty: None,
                    blend_mode,
                    alpha,
                    mask: None,
                    mask_is_stencil: false,
                    outer_clip: None,
                    knockout: false,
                    backdrop: None,
                    passthrough: true,
                    non_isolated: false,
                    subrect: None,
                });
            }
            return PushBlendOutcome::Pushed;
        }

        // A non-isolated group with a non-Normal outer blend mode (e.g. a
        // backdrop-dependent tiling pattern painted under `/BM /Screen`,
        // ISO 32000-1 §11.4.5 / §11.6.7) must evaluate its elements against
        // the live backdrop before applying the outer blend mode, while
        // tracking accumulated group alpha α_g over transparent so untouched
        // pixels and cell gaps are left undisturbed. Record its inner commands
        // until the matching `PopBlendGroup`.
        if !isolated && !knockout && blend_mode != BlendMode::Normal {
            self.recording_non_isolated = Some(RecordedNonIsolatedGroup {
                blend_mode,
                alpha,
                mask: mask_plane,
                nesting: 0,
                cmds: Vec::new(),
            });
            return PushBlendOutcome::Pushed;
        }

        let pixmap = match self.pixmap.take() {
            Some(p) => p,
            None => return PushBlendOutcome::Pushed,
        };
        let parent_w = pixmap.width();
        let parent_h = pixmap.height();

        // When the caller proved a strict sub-rectangle of the parent surface
        // covers every draw inside this group (with balanced clips), size the
        // offscreen surface to that bounding box instead of the whole page.
        let subrect_region = scoped_region.and_then(|r| {
            let clamped = r.intersect(PaintedBounds::whole(parent_w, parent_h));
            if clamped.is_empty() {
                return None;
            }
            if clamped.x0 == 0
                && clamped.y0 == 0
                && clamped.x1 == parent_w
                && clamped.y1 == parent_h
            {
                return None;
            }
            Some(clamped)
        });

        // An isolated group applies its inherited clip once at composite
        // time, in parent coordinates. Only clips used during local painting
        // need a slice of their mask.
        let defer_clip = isolated && !knockout;
        let mut prepared_subrect: Option<(u32, u32, u32, u32, Option<tiny_skia::Mask>)> = None;
        if let Some(region) = subrect_region {
            let rw = region.x1 - region.x0;
            let rh = region.y1 - region.y0;
            let mask_ok = if defer_clip {
                Some(None)
            } else if let Some(ref cm) = self.current_clip {
                let mask_bytes = rw as u64 * rh as u64;
                if self.clip_mask_bytes.saturating_add(mask_bytes) <= MAX_CLIP_MASK_BYTES {
                    if let Some(mut m) = tiny_skia::Mask::new(rw, rh) {
                        let pw = parent_w as usize;
                        let rw_usize = rw as usize;
                        let src = cm.data();
                        let dst = m.data_mut();
                        let mut any_nonzero = false;
                        for ly in 0..rh as usize {
                            let s_off = (region.y0 as usize + ly) * pw + region.x0 as usize;
                            let d_off = ly * rw_usize;
                            let row_src = &src[s_off..s_off + rw_usize];
                            dst[d_off..d_off + rw_usize].copy_from_slice(row_src);
                            if !any_nonzero && row_src.iter().any(|&v| v != 0) {
                                any_nonzero = true;
                            }
                        }
                        if !any_nonzero {
                            self.pixmap = Some(pixmap);
                            return PushBlendOutcome::SkippedEmpty;
                        }
                        Some(Some(m))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                Some(None)
            };
            if let Some(sliced_clip) = mask_ok {
                prepared_subrect = Some((region.x0, region.y0, rw, rh, sliced_clip));
            }
        }

        let (w, h) = match &prepared_subrect {
            Some((_, _, rw, rh, _)) => (*rw, *rh),
            None => (parent_w, parent_h),
        };
        let surface_bytes = w as u64 * h as u64 * 4;

        let pooled = self
            .surface_pool
            .iter()
            .any(|p| (p.width(), p.height()) == (w, h));
        if !pooled {
            // Slightly different large crops never hit the exact-size pool.
            // Keep the new allocation plus any idle buffers within the cost
            // of one parent-sized surface, even before the group is popped.
            let parent_bytes = u64::from(parent_w) * u64::from(parent_h) * 4;
            self.trim_surface_pool(
                parent_bytes.saturating_sub(surface_bytes),
                MAX_POOLED_SURFACES,
            );
        }
        if !pooled && !self.surface_room(surface_bytes) {
            self.pixmap = Some(pixmap);
            tracing::warn!("blend-group surfaces exceed memory budget; using passthrough");
            if let Some(sentinel) = tiny_skia::Pixmap::new(1, 1) {
                self.blend_stack.push(BlendEntry {
                    pixmap: sentinel,
                    dirty: None,
                    blend_mode,
                    alpha,
                    mask: None,
                    mask_is_stencil: false,
                    outer_clip: None,
                    knockout: false,
                    backdrop: None,
                    passthrough: true,
                    non_isolated: false,
                    subrect: None,
                });
            }
            return PushBlendOutcome::Pushed;
        }

        // Non-isolated Normal groups carrying constant alpha and/or a soft mask
        // (e.g. a masked backdrop-dependent tiling pattern, ISO 32000-1 §11.6.7)
        // start from a copy of the live backdrop so inner blend modes evaluate
        // against the real destination, and `pop_blend_group` applies
        // `alpha * mask` once via `mix(backdrop, group, alpha * mask)`.
        let non_isolated = !isolated && !knockout && blend_mode == BlendMode::Normal;
        let mut group = self.take_surface(w, h);
        if non_isolated {
            if let Some(ref mut g) = group {
                if let Some((ox, oy, rw, rh, _)) = &prepared_subrect {
                    let parent_stride = parent_w as usize * 4;
                    let row_bytes = *rw as usize * 4;
                    let src = pixmap.data();
                    let dst = g.data_mut();
                    for ly in 0..*rh as usize {
                        let s_off = (*oy as usize + ly) * parent_stride + *ox as usize * 4;
                        let d_off = ly * row_bytes;
                        dst[d_off..d_off + row_bytes]
                            .copy_from_slice(&src[s_off..s_off + row_bytes]);
                    }
                } else {
                    g.data_mut().copy_from_slice(pixmap.data());
                }
            }
        }
        let backdrop = None;

        // Park the original mask before changing the device window. Applying
        // fractional coverage to every layer would expose the background
        // through an opaque foreground.
        let outer_clip = if defer_clip {
            self.current_clip.take().map(|mask| {
                let prev_deferred_bounds = self.deferred_clip_bounds;
                self.deferred_clip_bounds = self.cull_bounds();
                OuterClip {
                    mask,
                    bounds: self.clip_bounds.take(),
                    prev_deferred_bounds,
                    stack: std::mem::take(&mut self.clip_stack),
                }
            })
        } else {
            None
        };
        let subrect = if group.is_some() {
            prepared_subrect.map(|(ox, oy, rw, rh, sliced_clip)| {
                let saved_dev_origin_x = self.dev_origin_x;
                let saved_dev_origin_y = self.dev_origin_y;
                let saved_clip = self.current_clip.take();
                let saved_clip_bounds = self.clip_bounds.take();
                let saved_deferred_bounds = self.deferred_clip_bounds;
                self.deferred_clip_bounds = saved_deferred_bounds.map(|bounds| PaintedBounds {
                    x0: bounds.x0.saturating_sub(ox).min(rw),
                    x1: bounds.x1.saturating_sub(ox).min(rw),
                    y0: bounds.y0.saturating_sub(oy).min(rh),
                    y1: bounds.y1.saturating_sub(oy).min(rh),
                });
                let saved_clip_stack = std::mem::take(&mut self.clip_stack);

                // Keep both budgeted caches across sibling crops. Cleared clip
                // masks match by size and coverage planes by full device window.
                self.dev_origin_x = saved_dev_origin_x.saturating_add(ox);
                self.dev_origin_y = saved_dev_origin_y.saturating_add(oy);
                if let Some(m) = sliced_clip {
                    self.clip_mask_bytes =
                        self.clip_mask_bytes.saturating_add(rw as u64 * rh as u64);
                    self.current_clip = Some(m);
                    self.clip_bounds = Some(PaintedBounds::whole(rw, rh));
                }

                Box::new(SubrectBlendState {
                    origin_x: ox,
                    origin_y: oy,
                    saved_dev_origin_x,
                    saved_dev_origin_y,
                    saved_clip,
                    saved_clip_bounds,
                    saved_deferred_bounds,
                    saved_clip_stack,
                })
            })
        } else {
            None
        };

        // The backdrop's painted region is parked with it; the group gets a
        // fresh surface of its own.
        let backdrop_dirty = self.dirty.take();

        self.blend_stack.push(BlendEntry {
            pixmap,
            dirty: backdrop_dirty,
            blend_mode,
            alpha,
            mask: mask_plane,
            mask_is_stencil: mask.is_some_and(SoftMask::is_stencil),
            outer_clip,
            knockout,
            backdrop,
            passthrough: false,
            non_isolated,
            subrect,
        });

        self.pixmap = group;
        if self.pixmap.is_some() {
            self.blend_surface_bytes += surface_bytes;
            self.record_blend_surface_peak();
        }
        PushBlendOutcome::Pushed
    }

    fn check_deadline(&mut self) -> bool {
        if self.over_budget {
            return true;
        }
        if let Some(deadline) = self.deadline {
            if zpdf_core::time::Instant::now() >= deadline {
                self.over_budget = true;
                tracing::warn!("render exceeded time budget; truncating page");
                return true;
            }
        }
        false
    }

    /// At an integer translation tiny-skia samples existing bytes directly.
    fn image_is_pixel_copy(&self, cmd: &RenderCommand) -> bool {
        let (tm, width, height) = match cmd {
            RenderCommand::DrawImage(draw) => {
                let Some(img) = self.image_cache.and_then(|c| c.get(draw.image_id)) else {
                    return false;
                };
                (&draw.transform, img.width, img.height)
            }
            RenderCommand::DrawInlineImage(draw) => {
                (&draw.transform, draw.image.width, draw.image.height)
            }
            _ => return false,
        };
        let ts = self.image_device_transform(tm, width as f32, height as f32);
        ts.is_identity() || (ts.is_translate() && ts.tx.fract() == 0.0 && ts.ty.fract() == 0.0)
    }

    /// Only bypass the surface when we can supply its exact premultiplied
    /// bytes to the group compositor, with no fractional edge coverage.
    fn alpha_fold_preserves_bytes(&self, cmd: &RenderCommand) -> bool {
        match cmd {
            RenderCommand::FillPath {
                path,
                paint: Paint::Solid(_),
                ..
            } => {
                use PathElement::{Close, LineTo, MoveTo};
                let [a, b, c, d] = path.points() else {
                    return false;
                };
                path.iter()
                    .eq([MoveTo(*a), LineTo(*b), LineTo(*c), LineTo(*d), Close])
                    && a.y == b.y
                    && b.x == c.x
                    && c.y == d.y
                    && d.x == a.x
                    && [a, c].iter().all(|p| {
                        self.to_pixel_x(p.x as f32).fract() == 0.0
                            && self.flip_y(p.y as f32).fract() == 0.0
                    })
            }
            RenderCommand::DrawImage(draw) => {
                unit(draw.alpha) == 1.0 && self.image_is_pixel_copy(cmd)
            }
            RenderCommand::DrawInlineImage(draw) => {
                unit(draw.alpha) == 1.0 && self.image_is_pixel_copy(cmd)
            }
            _ => false,
        }
    }

    /// Analyze a command slice in one pass to identify:
    /// 1. Full-opacity isolated/non-isolated `Normal` groups that are strictly
    ///    associative with the backdrop (ISO 32000-1 §11.4.3 / §11.4.6) and can
    ///    be elided without allocating an offscreen surface.
    /// 2. Empty or single-paint isolated `Normal` groups whose opacity can be
    ///    folded without losing intermediate byte rounding.
    /// 3. Matched `(push_idx, pop_idx)` spans and clip-balance flags for
    ///    retained groups so they can allocate region-bounded offscreen
    ///    surfaces instead of full-page rasters.
    fn plan_blend_groups(&mut self, cmds: &[RenderCommand]) -> Option<BlendGroupPlan> {
        if self.direct_blend_replay || self.check_deadline() {
            return None;
        }
        if !cmds
            .iter()
            .any(|c| matches!(c, RenderCommand::PushBlendGroup { .. }))
        {
            return None;
        }

        struct Frame {
            push_idx: usize,
            blend_mode: BlendMode,
            isolated: bool,
            knockout: bool,
            alpha: f32,
            has_mask: bool,
            exceeds_depth_limit: bool,
            needs_isolated_boundary: bool,
            paint_count: u8,
            single_foldable_paint: Option<usize>,
            has_retained_child_group: bool,
            clip_depth: i32,
            clip_dipped_below_zero: bool,
        }

        if self.skipped_blend_depth > 0 {
            return None;
        }

        let mut skip = vec![false; cmds.len()];
        let mut alpha_scale: HashMap<usize, f32> = HashMap::new();
        let mut retained_groups: HashMap<usize, RetainedGroupSpan> = HashMap::new();
        let mut seen_masks = HashSet::new();
        let mut mask_bounds = MaskBoundsCache::new();
        let mut stack: Vec<Frame> = Vec::new();
        let mut enclosing_knockout: usize = 0;
        let mut enclosing_non_isolated_non_normal: usize = 0;
        let base_in_knockout = self.in_knockout();
        let base_recording_non_isolated = self.recording_non_isolated.is_some();
        let base_shape_only = self.shape_only_pass;
        let base_depth = self.logical_blend_depth();
        // A clip multiplies coverage by another byte before group opacity.
        // Include clips from outside the group as well as local ones.
        let mut active_clips = self
            .clip_stack
            .len()
            .max(usize::from(self.current_clip.is_some()));

        for (idx, cmd) in cmds.iter().enumerate() {
            if idx & 63 == 0 && self.check_deadline() {
                return None;
            }
            match cmd {
                RenderCommand::PushBlendGroup {
                    blend_mode,
                    isolated,
                    knockout,
                    alpha,
                    mask,
                    ..
                } => {
                    let entry_depth = base_depth.saturating_add(stack.len());
                    let exceeds_depth_limit = entry_depth >= self.max_blend_group_depth;
                    if !exceeds_depth_limit {
                        if let Some(mask) = mask {
                            let list = Arc::as_ptr(&mask.commands);
                            if !seen_masks.insert(list) {
                                // Keep all enclosing groups at the same origin
                                // and size before the first use. Otherwise each
                                // distinct crop renders this entire mask graph
                                // again in a fresh subrenderer. The masked group
                                // itself can still crop after obtaining its plane.
                                mask_bounds.insert((list, 0), true);
                            }
                        }
                        if *knockout {
                            enclosing_knockout += 1;
                        }
                        if !*isolated && !*knockout && *blend_mode != BlendMode::Normal {
                            enclosing_non_isolated_non_normal += 1;
                        }
                    }
                    stack.push(Frame {
                        push_idx: idx,
                        blend_mode: *blend_mode,
                        isolated: *isolated,
                        knockout: *knockout,
                        alpha: *alpha,
                        has_mask: mask.is_some(),
                        exceeds_depth_limit,
                        needs_isolated_boundary: false,
                        paint_count: 0,
                        single_foldable_paint: None,
                        has_retained_child_group: false,
                        clip_depth: 0,
                        clip_dipped_below_zero: false,
                    });
                }
                RenderCommand::PopBlendGroup => {
                    let Some(frame) = stack.pop() else {
                        continue;
                    };
                    if !frame.exceeds_depth_limit {
                        if frame.knockout {
                            enclosing_knockout = enclosing_knockout.saturating_sub(1);
                        }
                        if !frame.isolated
                            && !frame.knockout
                            && frame.blend_mode != BlendMode::Normal
                        {
                            enclosing_non_isolated_non_normal =
                                enclosing_non_isolated_non_normal.saturating_sub(1);
                        }
                    }

                    if frame.exceeds_depth_limit {
                        // Direct execution treats this group as depth-limited
                        // passthrough (no surface, opacity, mask, or blend mode).
                        // Never elide, fold, or scope it, and prevent enclosing
                        // semi-transparent groups from folding across it.
                        if let Some(parent) = stack.last_mut() {
                            if frame.clip_dipped_below_zero
                                || parent.clip_depth + frame.clip_depth < 0
                            {
                                parent.clip_dipped_below_zero = true;
                            }
                            parent.clip_depth += frame.clip_depth;
                            parent.has_retained_child_group = true;
                            parent.paint_count =
                                parent.paint_count.saturating_add(frame.paint_count).min(2);
                            parent.single_foldable_paint = None;
                            parent.needs_isolated_boundary |= frame.needs_isolated_boundary;
                        }
                        continue;
                    }

                    let clips_balanced = !frame.clip_dipped_below_zero && frame.clip_depth == 0;
                    let can_consider_elide = frame.blend_mode == BlendMode::Normal
                        // The inherited clip belongs to the final composite.
                        && (!frame.isolated || (clips_balanced && active_clips == 0))
                        && !frame.knockout
                        && !frame.has_mask
                        && enclosing_knockout == 0
                        && !base_in_knockout
                        && enclosing_non_isolated_non_normal == 0
                        && !base_recording_non_isolated
                        && !base_shape_only;

                    let full_opaque = frame.alpha.is_finite() && frame.alpha >= 1.0;
                    // Source-over is associative in real arithmetic. With an
                    // 8-bit target, rounding against the backdrop after every
                    // draw can accumulate large errors. Even opaque paints
                    // can overlap at antialiased edges. A retained child
                    // already provides its own premultiplied surface.
                    let passthrough = full_opaque && !frame.isolated;
                    let empty = frame.paint_count == 0 && !frame.has_retained_child_group;
                    let single_composite =
                        full_opaque && frame.has_retained_child_group && frame.paint_count == 1;
                    // Non-isolated groups round the draw against the
                    // backdrop before interpolating with it at pop.
                    let single_paint = frame.isolated
                        && !frame.has_retained_child_group
                        && frame.paint_count == 1
                        && frame
                            .single_foldable_paint
                            .is_some_and(|i| self.alpha_fold_preserves_bytes(&cmds[i]));

                    if can_consider_elide
                        && (passthrough
                            || (!frame.needs_isolated_boundary
                                && (empty || single_composite || single_paint)))
                    {
                        skip[frame.push_idx] = true;
                        skip[idx] = true;
                        if single_paint {
                            if let Some(paint_idx) = frame.single_foldable_paint {
                                alpha_scale.insert(paint_idx, unit(frame.alpha));
                            }
                        }
                        if let Some(parent) = stack.last_mut() {
                            if frame.clip_dipped_below_zero
                                || parent.clip_depth + frame.clip_depth < 0
                            {
                                parent.clip_dipped_below_zero = true;
                            }
                            parent.clip_depth += frame.clip_depth;
                            parent.needs_isolated_boundary |= frame.needs_isolated_boundary;
                            parent.has_retained_child_group |= frame.has_retained_child_group;
                            if frame.paint_count > 0 {
                                let prev = parent.paint_count;
                                parent.paint_count =
                                    parent.paint_count.saturating_add(frame.paint_count).min(2);
                                if prev == 0
                                    && frame.paint_count == 1
                                    && !parent.has_retained_child_group
                                    // Preserve a separate rounding step for
                                    // every additional group opacity.
                                    && full_opaque
                                {
                                    parent.single_foldable_paint = frame.single_foldable_paint;
                                } else {
                                    parent.single_foldable_paint = None;
                                }
                            }
                        }
                    } else {
                        retained_groups.insert(
                            frame.push_idx,
                            RetainedGroupSpan {
                                pop_idx: idx,
                                clips_balanced,
                            },
                        );
                        if let Some(parent) = stack.last_mut() {
                            if frame.clip_dipped_below_zero
                                || parent.clip_depth + frame.clip_depth < 0
                            {
                                parent.clip_dipped_below_zero = true;
                            }
                            parent.clip_depth += frame.clip_depth;
                            parent.has_retained_child_group = true;
                            // A retained isolated Normal child contributes one
                            // composite, even if it contains many paints.
                            parent.paint_count = parent.paint_count.saturating_add(1).min(2);
                            parent.single_foldable_paint = None;
                            // Keep the parent if the child depends on its
                            // backdrop or its opacity must round against
                            // transparent pixels before the next composite.
                            if !frame.isolated
                                || frame.blend_mode != BlendMode::Normal
                                || frame.knockout
                                || !full_opaque
                            {
                                parent.needs_isolated_boundary = true;
                            }
                        }
                    }
                }
                RenderCommand::PushClip { .. } | RenderCommand::PushClipStroke { .. } => {
                    active_clips += 1;
                    if let Some(frame) = stack.last_mut() {
                        frame.clip_depth += 1;
                    }
                }
                RenderCommand::PopClip => {
                    active_clips = active_clips.saturating_sub(1);
                    if let Some(frame) = stack.last_mut() {
                        frame.clip_depth -= 1;
                        if frame.clip_depth < 0 {
                            frame.clip_dipped_below_zero = true;
                        }
                    }
                }
                RenderCommand::FillPath {
                    paint, overprint, ..
                }
                | RenderCommand::StrokePath {
                    paint, overprint, ..
                } => {
                    if stack.is_empty() {
                        continue;
                    }
                    let backdrop_dep = overprint.is_some()
                        || matches!(paint, Paint::Tiling(t) if self.tiling_is_backdrop_dependent(t));
                    // tiny-skia blits a hairline one segment at a time. A
                    // retraced pixel must receive the group's opacity once.
                    // Positive anisotropic strokes use a filled outline.
                    let hairline = matches!(cmd, RenderCommand::StrokePath { style, .. }
                        if !style.width.is_finite() || style.width <= 0.0
                            || (self.scale == self.scale_y && style.width * self.scale <= 1.0));
                    let foldable = matches!(cmd, RenderCommand::FillPath { .. });
                    if let Some(frame) = stack.last_mut() {
                        if backdrop_dep || hairline {
                            frame.needs_isolated_boundary = true;
                        }
                        let prev = frame.paint_count;
                        frame.paint_count = frame.paint_count.saturating_add(1).min(2);
                        if prev == 0
                            && active_clips == 0
                            && foldable
                            && !frame.has_retained_child_group
                        {
                            frame.single_foldable_paint = Some(idx);
                        } else {
                            frame.single_foldable_paint = None;
                        }
                    }
                }
                RenderCommand::DrawGlyphRun(run) => {
                    if stack.is_empty() {
                        continue;
                    }
                    let font = self.font_cache.and_then(|fc| fc.get(run.font_id));
                    let is_type3 = font.is_some_and(|f| f.is_type3());
                    let backdrop_dep = run.overprint.is_some()
                        || is_type3
                        || matches!(&run.paint, Paint::Tiling(t) if self.tiling_is_backdrop_dependent(t));
                    if let Some(frame) = stack.last_mut() {
                        if backdrop_dep || run.glyphs.len() > 1 {
                            frame.needs_isolated_boundary = true;
                        }
                        // Even a single outline may have fractional coverage.
                        frame.paint_count = frame.paint_count.saturating_add(1).min(2);
                        frame.single_foldable_paint = None;
                    }
                }
                RenderCommand::DrawImage(_) | RenderCommand::DrawInlineImage(_) => {
                    if let Some(frame) = stack.last_mut() {
                        let prev = frame.paint_count;
                        frame.paint_count = frame.paint_count.saturating_add(1).min(2);
                        if prev == 0 && active_clips == 0 && !frame.has_retained_child_group {
                            frame.single_foldable_paint = Some(idx);
                        } else {
                            frame.single_foldable_paint = None;
                        }
                    }
                }
            }
        }

        Some(BlendGroupPlan {
            skip,
            alpha_scale,
            retained_groups,
            mask_bounds,
        })
    }

    /// Page draws use the interpreter's exact footprint arithmetic. Tile
    /// renderers can have independent x and y scales, so apply both to
    /// the basis vectors before measuring either image axis.
    fn image_filter_size(
        &self,
        tm: &zpdf_core::Matrix,
        width: u32,
        height: u32,
    ) -> Option<(u32, u32)> {
        if self.scale == self.scale_y {
            zpdf_image::box_filter_size(tm, self.scale, width, height)
        } else {
            let device =
                zpdf_core::Matrix::scale(self.scale.into(), self.scale_y.into()).concat(tm);
            zpdf_image::box_filter_size(&device, 1.0, width, height)
        }
    }

    /// Device-space affine transform mapping `[0, iw] × [0, ih]` image samples
    /// to current target pixmap coordinates, matching `render_rgba_image`.
    fn image_device_transform(
        &self,
        tm: &zpdf_core::Matrix,
        iw: f32,
        ih: f32,
    ) -> tiny_skia::Transform {
        let sx = self.scale;
        let sy = self.scale_y;
        let (a, b, c, d, e, f) = (
            tm.a as f32,
            tm.b as f32,
            tm.c as f32,
            tm.d as f32,
            tm.e as f32,
            tm.f as f32,
        );
        // tiny-skia `Transform::from_row(sx, ky, kx, sy, tx, ty)` maps
        // (x,y) → (sx*x + kx*y + tx, ky*x + sy*y + ty).
        tiny_skia::Transform::from_row(
            a * sx / iw,                                            // sx: screen_x per ix
            -b * sy / iw,                                           // ky: screen_y per ix
            -c * sx / ih,                                           // kx: screen_x per iy
            d * sy / ih,                                            // sy: screen_y per iy
            (c + e - self.rect_x0) * sx - self.dev_origin_x as f32, // tx
            (self.rect_y1 - d - f) * sy - self.dev_origin_y as f32, // ty
        )
    }

    /// Conservative device-space footprint of an image drawn with `tm` using the
    /// exact same `Transform::from_row` arithmetic as `render_rgba_image`.
    fn image_device_bounds(&self, tm: &zpdf_core::Matrix, w: u32, h: u32) -> PaintedBounds {
        let transform = self.image_device_transform(tm, 1.0, 1.0);
        match tiny_skia::Rect::from_ltrb(0.0, 0.0, 1.0, 1.0).and_then(|u| u.transform(transform)) {
            Some(footprint) => Self::drawn_extent(footprint, 1.0, w, h),
            None => PaintedBounds::whole(w, h),
        }
    }

    fn soft_mask_needs_parent_bounds(
        &mut self,
        mask: &SoftMask,
        depth: usize,
        cache: &mut MaskBoundsCache,
    ) -> bool {
        // Offsets belong to individual uses, even when their command lists
        // are shared. Only the scan of the list itself can be reused.
        if mask.offset != (0.0, 0.0) || depth >= 8 {
            return true;
        }
        let key = (Arc::as_ptr(&mask.commands), depth);
        if let Some(&needs_parent) = cache.get(&key) {
            return needs_parent;
        }
        for (idx, cmd) in mask.commands.commands.iter().enumerate() {
            if idx & 63 == 0 && self.check_deadline() {
                return true;
            }
            if let RenderCommand::PushBlendGroup { mask: Some(m), .. } = cmd {
                if self.soft_mask_needs_parent_bounds(m, depth + 1, cache) {
                    if !self.over_budget {
                        cache.insert(key, true);
                    }
                    return true;
                }
            }
        }
        cache.insert(key, false);
        false
    }

    // Transformed dashes are clipped to the viewport before device limits
    // are checked. An out-of-range centerline can still have visible runs.
    fn viewport_dependent_dashes(&self, style: &StrokeStyle) -> bool {
        style.dash.is_some() && (self.scale != self.scale_y || style.linear_transform().is_some())
    }

    /// Clip-aware conservative device-space bounding box of `cmds` (in current
    /// `self.pixmap` coordinates `0..w, 0..h`). Tracks balanced inner clips so a
    /// full-page fill clipped to a small box produces a small bounded offscreen
    /// surface. Returns `None` if clips inside `cmds` are unbalanced or if an
    /// enclosing crop would change the device window of a shared or shifted mask.
    fn scoped_commands_bounds(
        &mut self,
        cmds: &[RenderCommand],
        w: u32,
        h: u32,
        mask_bounds: &mut MaskBoundsCache,
    ) -> Option<PaintedBounds> {
        let mut scope: Option<PaintedBounds> = None;
        let mask_bytes = w as u64 * h as u64;
        let mut preserve_image_origin = false;
        let stroke_scratch_bytes = mask_bytes.saturating_mul(4);
        // Simulate clip-mask budget conservatively at full parent dimensions so
        // we only narrow `active_clip` for inner clips guaranteed not to be
        // skipped by `MAX_CLIP_PIXEL_WORK` / `MAX_CLIP_MASK_BYTES` /
        // `MAX_BLEND_SURFACE_BYTES`.
        let mut sim_pixel_spent = self.clip_pixel_spent;
        let mut sim_mask_bytes =
            self.clip_mask_bytes
                .saturating_add(if self.current_clip.is_some() {
                    mask_bytes
                } else {
                    0
                });
        let mut sim_pooled_masks: usize = 0;
        let mut max_inner_clips = 0;
        // The group being scoped is not on the live stack yet. Budget its
        // target and every nested target before trusting a stroke clip.
        let mut group_surfaces = 1u64;
        let mut enclosing_surfaces = Vec::new();
        // Each stack entry stores `(previous_active_clip, mask_was_installed)`.
        let mut clip_stack: Vec<(Option<PaintedBounds>, bool)> = Vec::new();
        let mut active_clip = self.cull_bounds();
        let mut extend = |b: PaintedBounds, clip: Option<PaintedBounds>| {
            let clipped = match clip {
                Some(c) => b.intersect(c),
                None => b,
            };
            if !clipped.is_empty() {
                scope = Some(match scope {
                    Some(cur) => cur.union(clipped),
                    None => clipped,
                });
            }
        };
        let intersect_clip = |cur: Option<PaintedBounds>, next: PaintedBounds| -> PaintedBounds {
            match cur {
                Some(c) => c.intersect(next),
                None => next,
            }
        };

        for (idx, cmd) in cmds.iter().enumerate() {
            if idx & 63 == 0 && self.check_deadline() {
                return None;
            }
            match cmd {
                RenderCommand::PushClip { path, .. } => {
                    let next_extent = if let Some(sp) = self.build_skia_path(path) {
                        Some(Self::drawn_extent(sp.bounds(), 1.0, w, h))
                    } else if Self::clip_has_only_moves(path) {
                        Some(PaintedBounds {
                            x0: 0,
                            y0: 0,
                            x1: 0,
                            y1: 0,
                        })
                    } else {
                        None
                    };
                    let mut installed = false;
                    if let Some(b) = next_extent {
                        if sim_pixel_spent < MAX_CLIP_PIXEL_WORK {
                            if sim_pooled_masks > 0 {
                                sim_pooled_masks -= 1;
                                sim_pixel_spent = sim_pixel_spent.saturating_add(b.area());
                                installed = true;
                            } else if sim_mask_bytes.saturating_add(mask_bytes)
                                <= MAX_CLIP_MASK_BYTES
                            {
                                sim_mask_bytes = sim_mask_bytes.saturating_add(mask_bytes);
                                sim_pixel_spent = sim_pixel_spent
                                    .saturating_add(mask_bytes)
                                    .saturating_add(b.area());
                                installed = true;
                            }
                        }
                        clip_stack.push((active_clip, installed));
                        if installed {
                            active_clip = Some(intersect_clip(active_clip, b));
                        }
                    } else {
                        clip_stack.push((active_clip, false));
                    }
                }
                RenderCommand::PushClipStroke { path, style } => {
                    // Transformed clips can fail independently of the centerline.
                    // Move-only clips use a fill mask without stroke scratch.
                    // Keep the original window for both budget decisions.
                    if style.linear_transform().is_some() || Self::clip_has_only_moves(path) {
                        return None;
                    }
                    let mut installed = false;
                    if self.scale == self.scale_y {
                        if let Some(sp) = self.build_skia_path(path) {
                            let max_scale = self.scale.max(self.scale_y).max(1.0);
                            let stroke = Self::skia_stroke(style, max_scale, 1.0);
                            let grow = stroke_overshoot(stroke.width, stroke.miter_limit) + 2.0;
                            let b = Self::drawn_extent(sp.bounds(), grow, w, h);
                            let has_surface_room = self.blend_surface_bytes.saturating_add(
                                stroke_scratch_bytes.saturating_mul(group_surfaces + 1),
                            ) <= MAX_BLEND_SURFACE_BYTES;
                            if sim_pixel_spent < MAX_CLIP_PIXEL_WORK && has_surface_room {
                                if sim_pooled_masks > 0 {
                                    sim_pooled_masks -= 1;
                                    sim_pixel_spent = sim_pixel_spent.saturating_add(b.area());
                                    installed = true;
                                } else if sim_mask_bytes.saturating_add(mask_bytes)
                                    <= MAX_CLIP_MASK_BYTES
                                {
                                    sim_mask_bytes = sim_mask_bytes.saturating_add(mask_bytes);
                                    sim_pixel_spent = sim_pixel_spent
                                        .saturating_add(mask_bytes)
                                        .saturating_add(b.area());
                                    installed = true;
                                }
                            }
                            clip_stack.push((active_clip, installed));
                            if installed {
                                active_clip = Some(intersect_clip(active_clip, b));
                            }
                        } else {
                            clip_stack.push((active_clip, false));
                        }
                    } else {
                        clip_stack.push((active_clip, false));
                    }
                }
                RenderCommand::PopClip => {
                    let (prev_clip, was_installed) = clip_stack.pop()?;
                    active_clip = prev_clip;
                    if was_installed {
                        sim_pooled_masks = sim_pooled_masks.saturating_add(1);
                    }
                }
                RenderCommand::FillPath { path, .. } => {
                    if let Some(sp) = self.build_skia_path(path) {
                        extend(Self::drawn_extent(sp.bounds(), 1.0, w, h), active_clip);
                    }
                }
                RenderCommand::StrokePath { path, style, .. } => {
                    if self.viewport_dependent_dashes(style) {
                        return None;
                    }
                    if self.scale != self.scale_y {
                        extend(PaintedBounds::whole(w, h), active_clip);
                    } else if let Some(sp) = self.build_skia_path(path) {
                        let max_scale = self.scale.max(self.scale_y).max(1.0);
                        let stroke = Self::skia_stroke_bound(style, max_scale, 1.0);
                        let grow = stroke_overshoot(stroke.width, stroke.miter_limit) + 2.0;
                        extend(Self::drawn_extent(sp.bounds(), grow, w, h), active_clip);
                    }
                }
                RenderCommand::DrawImage(draw) => {
                    preserve_image_origin |= !self.image_is_pixel_copy(cmd);
                    extend(self.image_device_bounds(&draw.transform, w, h), active_clip);
                }
                RenderCommand::DrawInlineImage(draw) => {
                    preserve_image_origin |= !self.image_is_pixel_copy(cmd);
                    extend(self.image_device_bounds(&draw.transform, w, h), active_clip);
                }
                RenderCommand::DrawGlyphRun(run) => {
                    let Some(font) = self.font_cache.and_then(|fc| fc.get(run.font_id)) else {
                        continue;
                    };
                    if font.is_type3() {
                        // CharProcs can push clips that are invisible to this
                        // scan. A slice could consume their mask budget.
                        return None;
                    }
                    if !font.has_font_data() {
                        continue;
                    }
                    let b = self.outline_glyph_run_scope(run, font);
                    extend(b.unwrap_or_else(|| PaintedBounds::whole(w, h)), active_clip);
                }
                RenderCommand::PushBlendGroup {
                    mask,
                    isolated,
                    knockout,
                    blend_mode,
                    ..
                } => {
                    enclosing_surfaces.push(group_surfaces);
                    // Recorded non-isolated groups may hold color, alpha and
                    // knockout shape buffers throughout a replay.
                    group_surfaces += if !isolated && !knockout && *blend_mode != BlendMode::Normal
                    {
                        3
                    } else {
                        1
                    };
                    // A nested crop may need a different mask size.
                    sim_pooled_masks = 0;
                    if active_clip.is_some() {
                        sim_mask_bytes = sim_mask_bytes.saturating_add(mask_bytes);
                    }
                    if let Some(m) = mask {
                        if self.soft_mask_needs_parent_bounds(m, 0, mask_bounds) {
                            return None;
                        }
                    }
                }
                RenderCommand::PopBlendGroup => {
                    group_surfaces = enclosing_surfaces.pop()?;
                    sim_pooled_masks = 0;
                }
            }
            max_inner_clips = max_inner_clips.max(clip_stack.len());
        }
        if !clip_stack.is_empty() || !enclosing_surfaces.is_empty() {
            return None;
        }
        let mut bounds = scope.unwrap_or(PaintedBounds::whole(0, 0));
        if preserve_image_origin && !bounds.is_empty() {
            // Changing the translation before tiny-skia inverts the image
            // transform can round a bilinear sample to a different byte.
            bounds.x0 = 0;
            bounds.y0 = 0;
        }
        if max_inner_clips > 0 {
            bounds = bounds.expand_for_clip_reuse(w, h);
        }
        // A crop parks the parent's active masks. Count even clips ignored
        // by the conservative scan: they may still fit at parent dimensions.
        // Keep those dimensions if a slice would displace an inner clip.
        let masks = max_inner_clips as u64 + u64::from(self.current_clip.is_some());
        if self
            .clip_mask_bytes
            .saturating_add(bounds.area().saturating_mul(masks))
            > MAX_CLIP_MASK_BYTES
        {
            return None;
        }
        Some(bounds)
    }

    /// Composite the bytes of a single paint with the enclosing group's opacity.
    fn execute_scaled_paint_cmd(&mut self, cmd: &RenderCommand, alpha_scale: f32) {
        match cmd {
            RenderCommand::FillPath {
                path,
                paint: Paint::Solid(c),
                alpha,
                ..
            } => {
                // Foldable rectangles have coverage 255 everywhere inside.
                // Test that coverage before applying the group's opacity.
                if self.aliasing_threshold == Some(255) {
                    return;
                }
                let t = self.tick();
                let Some(rect) = self.build_skia_path(path).map(|p| p.bounds()) else {
                    return self.tock(t, |s| &mut s.fill_ns);
                };
                // Every covered pixel in an aligned solid rectangle is the
                // same. Extend one premultiplied pixel with SpreadMode::Pad.
                // A solid shader with scaled alpha rounds differently from
                // the pattern shader used when the group is popped.
                let pixel = Self::skia_color(c, *alpha).premultiply().to_color_u8();
                let rgba = [pixel.red(), pixel.green(), pixel.blue(), pixel.alpha()];
                let src = tiny_skia::PixmapRef::from_bytes(&rgba, 1, 1).expect("one RGBA pixel");
                let paint = tiny_skia::PixmapPaint {
                    opacity: alpha_scale,
                    ..Default::default()
                };
                if let Some(dst) = &mut self.pixmap {
                    composite_group_region(dst, src, &paint, rect, None);
                    self.mark_painted(rect, 1.0);
                    self.count(1, |s| &mut s.fills);
                }
                self.tock(t, |s| &mut s.fill_ns);
            }
            RenderCommand::DrawImage(draw) => self.render_image_with_alpha(draw, alpha_scale),
            RenderCommand::DrawInlineImage(draw) => {
                self.render_inline_image_with_alpha(draw, alpha_scale)
            }
            _ => unreachable!("only byte-exact fills and image copies fold group opacity"),
        }
    }

    /// Execute a complete slice of display-list commands, eliding associative
    /// `Normal` blend groups and sizing retained offscreen group surfaces to
    /// their bounded device-space regions.
    fn execute_commands(&mut self, cmds: &[RenderCommand]) -> Result<(), CpuRenderError> {
        if self.pixmap.is_none() {
            return Err(CpuRenderError::NotInitialized);
        }
        let Some(mut plan) = self.plan_blend_groups(cmds) else {
            for cmd in cmds {
                self.execute(cmd)?;
            }
            return Ok(());
        };

        let saved_elided_depth = self.elided_blend_depth;
        let mut idx = 0usize;
        while idx < cmds.len() {
            if plan.skip[idx] {
                match &cmds[idx] {
                    RenderCommand::PushBlendGroup { .. } => {
                        self.elided_blend_depth = self.elided_blend_depth.saturating_add(1);
                    }
                    RenderCommand::PopBlendGroup => {
                        self.elided_blend_depth = self.elided_blend_depth.saturating_sub(1);
                    }
                    _ => {}
                }
                let _ = self.check_deadline();
                idx += 1;
                continue;
            }
            if let Some(&scale) = plan.alpha_scale.get(&idx) {
                if self.pixmap.is_none() {
                    self.elided_blend_depth = saved_elided_depth;
                    return Err(CpuRenderError::NotInitialized);
                }
                if !self.check_deadline() {
                    self.execute_scaled_paint_cmd(&cmds[idx], scale);
                }
                idx += 1;
                continue;
            }
            if let Some(&span) = plan.retained_groups.get(&idx) {
                if !self.over_budget
                    && self.recording_non_isolated.is_none()
                    && self.skipped_blend_depth == 0
                    && span.clips_balanced
                {
                    if let RenderCommand::PushBlendGroup {
                        blend_mode,
                        isolated,
                        knockout,
                        alpha,
                        mask,
                        ..
                    } = &cmds[idx]
                    {
                        let will_record_non_isolated =
                            !*isolated && !*knockout && *blend_mode != BlendMode::Normal;
                        if !will_record_non_isolated && !self.check_deadline() {
                            if let Some((pw, ph)) =
                                self.pixmap.as_ref().map(|p| (p.width(), p.height()))
                            {
                                let scoped = self.scoped_commands_bounds(
                                    &cmds[idx + 1..span.pop_idx],
                                    pw,
                                    ph,
                                    &mut plan.mask_bounds,
                                );
                                if !self.over_budget {
                                    if let Some(region) = scoped {
                                        if region.is_empty() {
                                            idx = span.pop_idx + 1;
                                            continue;
                                        }
                                    }
                                    match self.push_blend_group_scoped(
                                        *blend_mode,
                                        *isolated,
                                        *knockout,
                                        *alpha,
                                        mask.as_ref(),
                                        scoped,
                                    ) {
                                        PushBlendOutcome::SkippedEmpty => {
                                            idx = span.pop_idx + 1;
                                            continue;
                                        }
                                        PushBlendOutcome::Pushed => {
                                            idx += 1;
                                            continue;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if let Err(err) = self.execute(&cmds[idx]) {
                self.elided_blend_depth = saved_elided_depth;
                return Err(err);
            }
            idx += 1;
        }
        self.elided_blend_depth = saved_elided_depth;
        Ok(())
    }

    /// Conservative device-space bounding box (in current `self.pixmap`
    /// coordinates) of all drawing commands in `cmds`, intersected with
    /// `self.clip_bounds`. Falls back to `PaintedBounds::whole(w, h)` for
    /// commands whose bounds cannot be bounded cheaply (e.g. Type 3 glyphs).
    fn commands_device_scope(&mut self, cmds: &[RenderCommand], w: u32, h: u32) -> PaintedBounds {
        let mut scope: Option<PaintedBounds> = None;
        let mut extend = |b: PaintedBounds| {
            if !b.is_empty() {
                scope = Some(match scope {
                    Some(cur) => cur.union(b),
                    None => b,
                });
            }
        };
        for cmd in cmds {
            match cmd {
                RenderCommand::FillPath { path, .. } => {
                    if let Some(sp) = self.build_skia_path(path) {
                        extend(Self::drawn_extent(sp.bounds(), 1.0, w, h));
                    }
                }
                RenderCommand::StrokePath { path, style, .. } => {
                    if self.viewport_dependent_dashes(style) {
                        extend(PaintedBounds::whole(w, h));
                        break;
                    }
                    if let Some(sp) = self.build_skia_path(path) {
                        let max_scale = self.scale.max(self.scale_y).max(1.0);
                        let stroke = Self::skia_stroke_bound(style, max_scale, 1.0);
                        let grow = stroke_overshoot(stroke.width, stroke.miter_limit) + 2.0;
                        extend(Self::drawn_extent(sp.bounds(), grow, w, h));
                    }
                }
                RenderCommand::DrawImage(draw) => {
                    extend(self.image_device_bounds(&draw.transform, w, h));
                }
                RenderCommand::DrawInlineImage(draw) => {
                    extend(self.image_device_bounds(&draw.transform, w, h));
                }
                RenderCommand::DrawGlyphRun(run) => {
                    let font = self.font_cache.and_then(|fc| fc.get(run.font_id));
                    let b = font.and_then(|f| self.outline_glyph_run_scope(run, f));
                    extend(b.unwrap_or_else(|| PaintedBounds::whole(w, h)));
                }
                RenderCommand::PushClip { .. }
                | RenderCommand::PushClipStroke { .. }
                | RenderCommand::PopClip
                | RenderCommand::PushBlendGroup { .. }
                | RenderCommand::PopBlendGroup => {}
            }
        }
        let region = scope.unwrap_or(PaintedBounds {
            x0: 0,
            y0: 0,
            x1: 0,
            y1: 0,
        });
        match self.clip_bounds {
            Some(clip) => region.intersect(clip),
            None => region,
        }
    }

    /// Replay a recorded non-isolated non-`Normal` group against both the live
    /// backdrop (producing `(C_n, α_n)`) and a transparent surface (producing
    /// accumulated group alpha `α_g`), perform exact ISO 32000-1 §11.4.5
    /// backdrop removal, fold any soft mask, and composite onto `backdrop` with
    /// `rec.blend_mode` and `rec.alpha`.
    ///
    /// Scopes and bands the `(group_color, group_alpha)` scratch pair to the
    /// affected region so small (and full-page) groups on large rasters (e.g.
    /// 7,000 × 7,000) preserve the live backdrop within [`MAX_BLEND_SURFACE_BYTES`].
    fn finish_recorded_non_isolated_group(&mut self, rec: RecordedNonIsolatedGroup) {
        self.finish_recorded_non_isolated_group_budgeted(rec, MAX_COVERAGE_BAND_BYTES);
    }

    fn finish_recorded_non_isolated_group_budgeted(
        &mut self,
        rec: RecordedNonIsolatedGroup,
        max_band_bytes: u64,
    ) {
        if self.over_budget || rec.cmds.is_empty() {
            return;
        }
        // Compute affected region BEFORE taking `self.pixmap` so
        // `outline_glyph_run_scope` and `build_skia_path`'s extent guard see
        // the real target dimensions (e.g. 20,000 × 16 rasters).
        let Some((w, h)) = self.pixmap.as_ref().map(|p| (p.width(), p.height())) else {
            return;
        };
        let initial_region = self.commands_device_scope(&rec.cmds, w, h);
        if initial_region.is_empty() {
            return;
        }
        let Some(mut backdrop) = self.pixmap.take() else {
            return;
        };
        let parent_knockout = self.in_knockout();
        let rec_alpha = unit(rec.alpha);
        let rec_alpha_u8 = (rec_alpha * 255.0).round().clamp(0.0, 255.0) as u8;

        // Helper: push a non-knockout sentinel frame onto `blend_stack` while
        // replaying `rec.cmds` so: (a) a knockout parent never erases paint
        // accumulating inside this non-knockout child, (b) nested knockout
        // grandchildren still see `in_knockout() == true`, and (c) `blend_stack.len()`
        // accurately counts this group toward `max_blend_group_depth`.
        let run_recorded_pass = |this: &mut Self, target: tiny_skia::Pixmap| {
            let sentinel_pushed = if let Some(sentinel) = tiny_skia::Pixmap::new(1, 1) {
                this.blend_stack.push(BlendEntry {
                    pixmap: sentinel,
                    dirty: None,
                    blend_mode: rec.blend_mode,
                    alpha: rec.alpha,
                    mask: None,
                    mask_is_stencil: false,
                    outer_clip: None,
                    knockout: false,
                    backdrop: None,
                    passthrough: true,
                    non_isolated: false,
                    subrect: None,
                });
                true
            } else {
                this.non_isolated_depth = this.non_isolated_depth.saturating_add(1);
                false
            };
            let base_clips = this.clip_stack.len();
            let base_blends = this.blend_stack.len();
            let base_skipped = this.skipped_blend_depth;
            this.pixmap = Some(target);
            this.dirty = None;
            for cmd in &rec.cmds {
                if this.over_budget {
                    break;
                }
                let _ = this.execute(cmd);
            }
            while this.skipped_blend_depth > base_skipped {
                this.skipped_blend_depth -= 1;
            }
            while this.blend_stack.len() > base_blends {
                this.pop_blend_group();
            }
            while this.clip_stack.len() > base_clips {
                this.pop_clip();
            }
            if sentinel_pushed {
                let _ = this.blend_stack.pop();
            } else {
                this.non_isolated_depth = this.non_isolated_depth.saturating_sub(1);
            }
            (this.pixmap.take(), this.dirty.take())
        };

        let page_surface_bytes = w as u64 * h as u64 * 4;
        let needed_surfaces = if parent_knockout { 3u64 } else { 2u64 };
        let full_scratch_bytes = page_surface_bytes.saturating_mul(needed_surfaces);
        let use_full_page =
            initial_region == PaintedBounds::whole(w, h) && full_scratch_bytes <= max_band_bytes;

        if use_full_page {
            let pooled_count = self
                .surface_pool
                .iter()
                .filter(|p| (p.width(), p.height()) == (w, h))
                .count();
            let needed_new_bytes =
                (needed_surfaces as usize).saturating_sub(pooled_count) as u64 * page_surface_bytes;
            if needed_new_bytes == 0 || self.surface_room(needed_new_bytes) {
                if let Some(mut group_color) = self.take_surface(w, h) {
                    if let Some(group_alpha) = self.take_surface(w, h) {
                        let group_shape_opt = if parent_knockout {
                            self.take_surface(w, h)
                        } else {
                            None
                        };
                        if !parent_knockout || group_shape_opt.is_some() {
                            let backdrop_dirty = self.dirty.take();
                            self.blend_surface_bytes =
                                self.blend_surface_bytes.saturating_add(full_scratch_bytes);

                            if parent_knockout {
                                if let Some(b0) =
                                    self.blend_stack.last().and_then(|e| e.backdrop.as_ref())
                                {
                                    group_color.data_mut().copy_from_slice(b0.data());
                                }
                            } else {
                                group_color.data_mut().copy_from_slice(backdrop.data());
                            }
                            let (group_color, _color_dirty) = run_recorded_pass(self, group_color);

                            let prev_alpha_only =
                                std::mem::replace(&mut self.alpha_only_pass, true);
                            let (group_alpha, alpha_dirty) = run_recorded_pass(self, group_alpha);
                            let (group_shape, shape_dirty) = if let Some(gs) = group_shape_opt {
                                let prev_shape_only =
                                    std::mem::replace(&mut self.shape_only_pass, true);
                                let res = run_recorded_pass(self, gs);
                                self.shape_only_pass = prev_shape_only;
                                res
                            } else {
                                (None, None)
                            };
                            self.alpha_only_pass = prev_alpha_only;

                            self.blend_surface_bytes =
                                self.blend_surface_bytes.saturating_sub(full_scratch_bytes);

                            let (mut group_color, group_alpha) = match (group_color, group_alpha) {
                                (Some(gc), Some(ga)) => (gc, ga),
                                (gc_opt, ga_opt) => {
                                    if let Some(gc) = gc_opt {
                                        let whole = PaintedBounds::whole(gc.width(), gc.height());
                                        self.recycle_surface(gc, Some(whole));
                                    }
                                    if let Some(ga) = ga_opt {
                                        self.recycle_surface(ga, alpha_dirty);
                                    }
                                    if let Some(gs) = group_shape {
                                        self.recycle_surface(gs, shape_dirty);
                                    }
                                    self.dirty = backdrop_dirty;
                                    self.pixmap = Some(backdrop);
                                    return;
                                }
                            };

                            let region = match (alpha_dirty, shape_dirty) {
                                (Some(a), Some(b)) => Some(a.union(b)),
                                (a, b) => a.or(b),
                            }
                            .filter(|r| !r.is_empty());
                            if let Some(region) = region {
                                let stride = w as usize;
                                let parent_b0_data = if parent_knockout {
                                    self.blend_stack
                                        .last()
                                        .and_then(|e| e.backdrop.as_ref())
                                        .map(|p| p.data())
                                } else {
                                    Some(backdrop.data())
                                };
                                let alpha_data = group_alpha.data();
                                let col_data = group_color.data_mut();
                                let (x0, x1) = (region.x0 as usize, region.x1 as usize);
                                for y in region.y0 as usize..region.y1 as usize {
                                    let row = y * stride;
                                    let m_row = rec
                                        .mask
                                        .as_ref()
                                        .and_then(|plane| plane.get(row + x0..row + x1));
                                    for (dx, x) in (x0..x1).enumerate() {
                                        let p = (row + x) * 4;
                                        let ga_u8 = alpha_data[p + 3];
                                        if ga_u8 == 0 {
                                            col_data[p..p + 4].fill(0);
                                            continue;
                                        }
                                        let m_u8 = m_row.map_or(255, |r| r[dx]);
                                        let eff_m = if parent_knockout {
                                            mul255(m_u8, rec_alpha_u8)
                                        } else {
                                            m_u8
                                        };
                                        if eff_m == 0 {
                                            col_data[p..p + 4].fill(0);
                                            continue;
                                        }
                                        let a_g = ga_u8 as f32 / 255.0;
                                        let a_n = col_data[p + 3] as f32 / 255.0;
                                        let a_0 =
                                            parent_b0_data.map_or(0.0, |b| b[p + 3] as f32 / 255.0);
                                        let factor = a_0 / a_g - a_0;
                                        for ch in 0..3 {
                                            let c_n = if a_n > 0.0 {
                                                (col_data[p + ch] as f32 / 255.0) / a_n
                                            } else {
                                                0.0
                                            };
                                            let c_0 = if a_0 > 0.0 {
                                                parent_b0_data.map_or(0.0, |b| {
                                                    (b[p + ch] as f32 / 255.0) / a_0
                                                })
                                            } else {
                                                0.0
                                            };
                                            let c_g = (c_n + (c_n - c_0) * factor).clamp(0.0, 1.0);
                                            let premul =
                                                (c_g * a_g * 255.0).round().clamp(0.0, 255.0) as u8;
                                            col_data[p + ch] = if eff_m == 255 {
                                                premul
                                            } else {
                                                mul255(premul, eff_m)
                                            };
                                        }
                                        col_data[p + 3] = if eff_m == 255 {
                                            ga_u8
                                        } else {
                                            mul255(ga_u8, eff_m)
                                        };
                                    }
                                }

                                if parent_knockout {
                                    if let Some(ref gs) = group_shape {
                                        let paint = tiny_skia::PixmapPaint {
                                            blend_mode: Self::blend_mode_to_skia(rec.blend_mode),
                                            opacity: 1.0,
                                            ..Default::default()
                                        };
                                        let b0_ref = self
                                            .blend_stack
                                            .last()
                                            .and_then(|e| e.backdrop.as_ref());
                                        if let Some(b0_pix) = b0_ref {
                                            if let Some(mut x_pix) = tiny_skia::Pixmap::new(w, h) {
                                                x_pix.data_mut().copy_from_slice(b0_pix.data());
                                                if let Some(rect) = region.to_rect() {
                                                    composite_group_region(
                                                        &mut x_pix,
                                                        group_color.as_ref(),
                                                        &paint,
                                                        rect,
                                                        None,
                                                    );
                                                }
                                                for_region_rows(region, w, |range| {
                                                    knockout_merge_premultiplied(
                                                        &mut backdrop.data_mut()[range.clone()],
                                                        &x_pix.data()[range.clone()],
                                                        &gs.data()[range.clone()],
                                                        Some(&b0_pix.data()[range]),
                                                    );
                                                });
                                            }
                                        } else {
                                            for_region_rows(region, w, |range| {
                                                knockout_merge_premultiplied(
                                                    &mut backdrop.data_mut()[range.clone()],
                                                    &group_color.data()[range.clone()],
                                                    &gs.data()[range],
                                                    None,
                                                );
                                            });
                                        }
                                    }
                                } else {
                                    let paint = tiny_skia::PixmapPaint {
                                        blend_mode: Self::blend_mode_to_skia(rec.blend_mode),
                                        opacity: rec_alpha,
                                        ..Default::default()
                                    };
                                    if let Some(rect) = region.to_rect() {
                                        composite_group_region(
                                            &mut backdrop,
                                            group_color.as_ref(),
                                            &paint,
                                            rect,
                                            None,
                                        );
                                    }
                                }
                                self.dirty = Some(match backdrop_dirty {
                                    Some(b) => b.union(region),
                                    None => region,
                                });
                            } else {
                                self.dirty = backdrop_dirty;
                            }

                            let whole =
                                PaintedBounds::whole(group_color.width(), group_color.height());
                            self.recycle_surface(group_color, Some(whole));
                            self.recycle_surface(group_alpha, alpha_dirty);
                            if let Some(gs) = group_shape {
                                self.recycle_surface(gs, shape_dirty);
                            }
                            self.pixmap = Some(backdrop);
                            return;
                        }
                        self.recycle_surface(group_alpha, None);
                    }
                    self.recycle_surface(group_color, None);
                }
            }
        }

        // Region-scoped / banded path: size the scratch surfaces to
        // `initial_region` (and split into bands when large) so small or large
        // non-isolated groups on 7,000 × 7,000 rasters stay well within
        // `MAX_BLEND_SURFACE_BYTES` while preserving the live backdrop.
        while !self.surface_pool.is_empty()
            && self
                .blend_surface_bytes
                .saturating_add(self.pooled_surface_bytes)
                .saturating_add(max_band_bytes)
                > MAX_BLEND_SURFACE_BYTES
        {
            if let Some(s) = self.surface_pool.pop() {
                self.pooled_surface_bytes =
                    self.pooled_surface_bytes.saturating_sub(surface_bytes(&s));
            }
        }
        let avail_bytes = MAX_BLEND_SURFACE_BYTES.saturating_sub(self.blend_surface_bytes);
        let budget_bytes = avail_bytes.min(max_band_bytes);
        let bytes_per_pixel = needed_surfaces * 4;
        if budget_bytes < bytes_per_pixel {
            tracing::warn!(
                "non-isolated blend group scratch exceeds memory budget; falling back to isolated group"
            );
            self.pixmap = Some(backdrop);
            self.push_blend_group(rec.blend_mode, true, false, rec.alpha, None);
            if let Some(last) = self.blend_stack.last_mut() {
                last.mask = rec.mask;
            }
            for cmd in &rec.cmds {
                let _ = self.execute(cmd);
            }
            self.pop_blend_group();
            return;
        }

        let reg_w = initial_region.x1 - initial_region.x0;
        let reg_h = initial_region.y1 - initial_region.y0;
        let max_band_pixels = (budget_bytes / bytes_per_pixel).max(1);
        let (band_w, band_h) = if reg_w as u64 * reg_h as u64 <= max_band_pixels {
            (reg_w, reg_h)
        } else {
            let bw = (reg_w as u64).min(max_band_pixels) as u32;
            let bh = (max_band_pixels / bw as u64).clamp(1, reg_h as u64) as u32;
            (bw, bh)
        };

        let backdrop_dirty = self.dirty.take();
        let saved_ox = self.dev_origin_x;
        let saved_oy = self.dev_origin_y;
        let saved_clip = self.current_clip.take();
        let saved_clip_bounds = self.clip_bounds.take();
        let saved_deferred_bounds = self.deferred_clip_bounds.take();
        let saved_clip_stack = std::mem::take(&mut self.clip_stack);
        let outermost_band = self.mask_pool.begin_band(w, h);
        let saved_soft_masks = std::mem::take(&mut self.soft_mask_planes);
        let saved_soft_mask_accounting = std::mem::take(&mut self.soft_mask_accounting);
        let saved_soft_mask_bytes = std::mem::replace(&mut self.soft_mask_cache_bytes, 0);

        let mut merged_dirty: Option<PaintedBounds> = None;
        let mut color_buf: Option<tiny_skia::Pixmap> = None;
        let mut alpha_buf: Option<tiny_skia::Pixmap> = None;
        let mut shape_buf: Option<tiny_skia::Pixmap> = None;
        let mut live_bytes = 0u64;
        let page_w = w as usize;
        let paint = tiny_skia::PixmapPaint {
            blend_mode: Self::blend_mode_to_skia(rec.blend_mode),
            opacity: if parent_knockout { 1.0 } else { rec_alpha },
            ..Default::default()
        };

        'bands: for by0 in (initial_region.y0..initial_region.y1).step_by(band_h as usize) {
            let cur_h = (initial_region.y1 - by0).min(band_h);
            for bx0 in (initial_region.x0..initial_region.x1).step_by(band_w as usize) {
                if self.over_budget {
                    break 'bands;
                }
                let cur_w = (initial_region.x1 - bx0).min(band_w);
                let bw_usize = cur_w as usize;

                // Slice outer clip mask into band coordinates (skip band if completely clipped out).
                let band_clip = if let Some(ref cm) = saved_clip {
                    let mut m = match tiny_skia::Mask::new(cur_w, cur_h) {
                        Some(m) => m,
                        None => break 'bands,
                    };
                    let src = cm.data();
                    let dst = m.data_mut();
                    let mut any_nonzero = false;
                    for ly in 0..cur_h as usize {
                        let s_off = (by0 as usize + ly) * page_w + bx0 as usize;
                        let d_off = ly * bw_usize;
                        let row_src = &src[s_off..s_off + bw_usize];
                        dst[d_off..d_off + bw_usize].copy_from_slice(row_src);
                        if !any_nonzero && row_src.iter().any(|&v| v != 0) {
                            any_nonzero = true;
                        }
                    }
                    if !any_nonzero {
                        continue;
                    }
                    Some(m)
                } else {
                    None
                };

                let reuse = color_buf
                    .as_ref()
                    .is_some_and(|p| p.width() == cur_w && p.height() == cur_h);
                if reuse {
                    if let Some(ref mut a) = alpha_buf {
                        a.data_mut().fill(0);
                    }
                    if let Some(ref mut s) = shape_buf {
                        s.data_mut().fill(0);
                    }
                } else {
                    color_buf = None;
                    alpha_buf = None;
                    shape_buf = None;
                    self.blend_surface_bytes = self.blend_surface_bytes.saturating_sub(live_bytes);
                    live_bytes = 0;
                    let band_bytes = cur_w as u64 * cur_h as u64 * bytes_per_pixel;
                    if !self.surface_room(band_bytes) {
                        break 'bands;
                    }
                    let Some(gc) = tiny_skia::Pixmap::new(cur_w, cur_h) else {
                        break 'bands;
                    };
                    let Some(ga) = tiny_skia::Pixmap::new(cur_w, cur_h) else {
                        break 'bands;
                    };
                    let gs = if parent_knockout {
                        match tiny_skia::Pixmap::new(cur_w, cur_h) {
                            Some(s) => Some(s),
                            None => break 'bands,
                        }
                    } else {
                        None
                    };
                    self.blend_surface_bytes = self.blend_surface_bytes.saturating_add(band_bytes);
                    live_bytes = band_bytes;
                    color_buf = Some(gc);
                    alpha_buf = Some(ga);
                    shape_buf = gs;
                }

                let Some(mut gc) = color_buf.take() else {
                    break 'bands;
                };
                let Some(ga) = alpha_buf.take() else {
                    color_buf = Some(gc);
                    break 'bands;
                };
                let gs_in = shape_buf.take();

                self.dev_origin_x = saved_ox.saturating_add(bx0);
                self.dev_origin_y = saved_oy.saturating_add(by0);
                if !self.soft_mask_planes.is_empty() {
                    self.clear_soft_mask_cache();
                }
                self.current_clip = band_clip;
                self.clip_bounds = self
                    .current_clip
                    .as_ref()
                    .map(|_| PaintedBounds::whole(cur_w, cur_h));

                // Seed `gc` from the active initial backdrop (`parent_b0` if inside
                // a knockout parent, else `backdrop`) over this band.
                let row_bytes = bw_usize * 4;
                if parent_knockout {
                    if let Some(b0_pix) = self.blend_stack.last().and_then(|e| e.backdrop.as_ref())
                    {
                        let b0_data = b0_pix.data();
                        let gc_data = gc.data_mut();
                        for ly in 0..cur_h as usize {
                            let dst_off = ly * row_bytes;
                            let src_off = ((by0 as usize + ly) * page_w + bx0 as usize) * 4;
                            gc_data[dst_off..dst_off + row_bytes]
                                .copy_from_slice(&b0_data[src_off..src_off + row_bytes]);
                        }
                    } else {
                        gc.data_mut().fill(0);
                    }
                } else {
                    let base_data = backdrop.data();
                    let gc_data = gc.data_mut();
                    for ly in 0..cur_h as usize {
                        let dst_off = ly * row_bytes;
                        let src_off = ((by0 as usize + ly) * page_w + bx0 as usize) * 4;
                        gc_data[dst_off..dst_off + row_bytes]
                            .copy_from_slice(&base_data[src_off..src_off + row_bytes]);
                    }
                }

                let (gc_opt, _color_dirty) = run_recorded_pass(self, gc);
                let prev_alpha_only = std::mem::replace(&mut self.alpha_only_pass, true);
                let (ga_opt, alpha_dirty) = run_recorded_pass(self, ga);
                let (gs_opt, shape_dirty) = if let Some(gs) = gs_in {
                    let prev_shape_only = std::mem::replace(&mut self.shape_only_pass, true);
                    let res = run_recorded_pass(self, gs);
                    self.shape_only_pass = prev_shape_only;
                    res
                } else {
                    (None, None)
                };
                self.alpha_only_pass = prev_alpha_only;

                self.current_clip = None;
                self.clip_bounds = None;
                self.clip_stack.clear();

                let (Some(mut gc), Some(ga)) = (gc_opt, ga_opt) else {
                    break 'bands;
                };

                let band_region = match (alpha_dirty, shape_dirty) {
                    (Some(a), Some(b)) => Some(a.union(b)),
                    (a, b) => a.or(b),
                }
                .filter(|r| !r.is_empty());

                if let Some(local_region) = band_region {
                    let parent_b0_data = if parent_knockout {
                        self.blend_stack
                            .last()
                            .and_then(|e| e.backdrop.as_ref())
                            .map(|p| p.data())
                    } else {
                        Some(backdrop.data())
                    };
                    let alpha_data = ga.data();
                    let col_data = gc.data_mut();
                    let (lx0, lx1) = (local_region.x0 as usize, local_region.x1 as usize);
                    let (ly0, ly1) = (local_region.y0 as usize, local_region.y1 as usize);

                    for ly in 0..cur_h as usize {
                        let row_start = ly * bw_usize;
                        if ly < ly0 || ly >= ly1 {
                            col_data[row_start * 4..(row_start + bw_usize) * 4].fill(0);
                            continue;
                        }
                        if lx0 > 0 {
                            col_data[row_start * 4..(row_start + lx0) * 4].fill(0);
                        }
                        if lx1 < bw_usize {
                            col_data[(row_start + lx1) * 4..(row_start + bw_usize) * 4].fill(0);
                        }
                        let page_row = (by0 as usize + ly) * page_w + bx0 as usize;
                        let m_row = rec
                            .mask
                            .as_ref()
                            .and_then(|plane| plane.get(page_row + lx0..page_row + lx1));
                        for (dx, lx) in (lx0..lx1).enumerate() {
                            let lp = (row_start + lx) * 4;
                            let ga_u8 = alpha_data[lp + 3];
                            if ga_u8 == 0 {
                                col_data[lp..lp + 4].fill(0);
                                continue;
                            }
                            let m_u8 = m_row.map_or(255, |r| r[dx]);
                            let eff_m = if parent_knockout {
                                mul255(m_u8, rec_alpha_u8)
                            } else {
                                m_u8
                            };
                            if eff_m == 0 {
                                col_data[lp..lp + 4].fill(0);
                                continue;
                            }
                            let bp = (page_row + lx) * 4;
                            let a_g = ga_u8 as f32 / 255.0;
                            let a_n = col_data[lp + 3] as f32 / 255.0;
                            let a_0 = parent_b0_data.map_or(0.0, |b| b[bp + 3] as f32 / 255.0);
                            let factor = a_0 / a_g - a_0;
                            for ch in 0..3 {
                                let c_n = if a_n > 0.0 {
                                    (col_data[lp + ch] as f32 / 255.0) / a_n
                                } else {
                                    0.0
                                };
                                let c_0 = if a_0 > 0.0 {
                                    parent_b0_data
                                        .map_or(0.0, |b| (b[bp + ch] as f32 / 255.0) / a_0)
                                } else {
                                    0.0
                                };
                                let c_g = (c_n + (c_n - c_0) * factor).clamp(0.0, 1.0);
                                let premul = (c_g * a_g * 255.0).round().clamp(0.0, 255.0) as u8;
                                col_data[lp + ch] = if eff_m == 255 {
                                    premul
                                } else {
                                    mul255(premul, eff_m)
                                };
                            }
                            col_data[lp + 3] = if eff_m == 255 {
                                ga_u8
                            } else {
                                mul255(ga_u8, eff_m)
                            };
                        }
                    }

                    if parent_knockout {
                        if let Some(ref gs) = gs_opt {
                            let b0_ref = self.blend_stack.last().and_then(|e| e.backdrop.as_ref());
                            let x_band = if let Some(b0_pix) = b0_ref {
                                if let Some(mut xb) = tiny_skia::Pixmap::new(cur_w, cur_h) {
                                    let b0_data = b0_pix.data();
                                    let xb_data = xb.data_mut();
                                    for ly in 0..cur_h as usize {
                                        let dst_off = ly * row_bytes;
                                        let src_off =
                                            ((by0 as usize + ly) * page_w + bx0 as usize) * 4;
                                        xb_data[dst_off..dst_off + row_bytes].copy_from_slice(
                                            &b0_data[src_off..src_off + row_bytes],
                                        );
                                    }
                                    xb.draw_pixmap(
                                        0,
                                        0,
                                        gc.as_ref(),
                                        &paint,
                                        tiny_skia::Transform::identity(),
                                        None,
                                    );
                                    Some(xb)
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                            let elem_data = x_band.as_ref().map_or(gc.data(), |xb| xb.data());
                            let b0_data = x_band.as_ref().and(b0_ref).map(|p| p.data());
                            let shape_data = gs.data();
                            let dst_data = backdrop.data_mut();
                            for ly in ly0..ly1 {
                                let d_start =
                                    ((by0 as usize + ly) * page_w + bx0 as usize + lx0) * 4;
                                let d_end = ((by0 as usize + ly) * page_w + bx0 as usize + lx1) * 4;
                                let s_start = (ly * bw_usize + lx0) * 4;
                                let s_end = (ly * bw_usize + lx1) * 4;
                                knockout_merge_premultiplied(
                                    &mut dst_data[d_start..d_end],
                                    &elem_data[s_start..s_end],
                                    &shape_data[s_start..s_end],
                                    b0_data.map(|b| &b[d_start..d_end]),
                                );
                            }
                        }
                    } else {
                        backdrop.draw_pixmap(
                            bx0 as i32,
                            by0 as i32,
                            gc.as_ref(),
                            &paint,
                            tiny_skia::Transform::identity(),
                            None,
                        );
                    }
                    let page_active = PaintedBounds {
                        x0: bx0 + local_region.x0,
                        y0: by0 + local_region.y0,
                        x1: bx0 + local_region.x1,
                        y1: by0 + local_region.y1,
                    };
                    merged_dirty = Some(match merged_dirty {
                        Some(m) => m.union(page_active),
                        None => page_active,
                    });
                }

                color_buf = Some(gc);
                alpha_buf = Some(ga);
                shape_buf = gs_opt;
            }
        }

        drop(color_buf);
        drop(alpha_buf);
        drop(shape_buf);
        self.blend_surface_bytes = self.blend_surface_bytes.saturating_sub(live_bytes);

        let mut kept_bytes = 0u64;
        self.surface_pool.retain(|p| {
            let keep = p.width() == w && p.height() == h;
            if keep {
                kept_bytes = kept_bytes.saturating_add(surface_bytes(p));
            }
            keep
        });
        self.pooled_surface_bytes = kept_bytes;
        self.clip_mask_bytes -= self.mask_pool.finish_band(outermost_band);

        self.clip_stack = saved_clip_stack;
        self.current_clip = saved_clip;
        self.clip_bounds = saved_clip_bounds;
        self.deferred_clip_bounds = saved_deferred_bounds;
        self.soft_mask_planes = saved_soft_masks;
        self.soft_mask_accounting = saved_soft_mask_accounting;
        self.soft_mask_cache_bytes = saved_soft_mask_bytes;
        self.dev_origin_x = saved_ox;
        self.dev_origin_y = saved_oy;

        self.dirty = match (backdrop_dirty, merged_dirty) {
            (Some(b), Some(m)) => Some(b.union(m)),
            (b, m) => b.or(m),
        };
        self.pixmap = Some(backdrop);
    }

    fn pop_blend_group(&mut self) {
        let entry = match self.blend_stack.pop() {
            Some(e) => e,
            None => return,
        };

        // Passthrough group: elements already drew onto the live canvas.
        if entry.passthrough {
            return;
        }

        // A truncated group can leave local clips open. Release these
        // before restoring the parent's coordinates and mask.
        if entry.subrect.is_some() || entry.outer_clip.is_some() {
            while !self.clip_stack.is_empty() {
                self.pop_clip();
            }
        }
        // Restore any parked sub-rect clip/mask/origin state unconditionally
        // (even if the group surface allocation had failed).
        let (origin_x, origin_y) = if let Some(sub) = entry.subrect {
            // Balanced inner clips have returned their masks to the shared
            // pool. Only the temporary slice of the outer clip goes away.
            if let Some(slice) = self.current_clip.take() {
                self.clip_mask_bytes -= u64::from(slice.width()) * u64::from(slice.height());
            }
            self.current_clip = sub.saved_clip;
            self.clip_bounds = sub.saved_clip_bounds;
            self.deferred_clip_bounds = sub.saved_deferred_bounds;
            self.clip_stack = sub.saved_clip_stack;
            self.dev_origin_x = sub.saved_dev_origin_x;
            self.dev_origin_y = sub.saved_dev_origin_y;
            (sub.origin_x, sub.origin_y)
        } else {
            (0, 0)
        };
        let clipped = entry.outer_clip.is_some();
        if let Some(outer) = entry.outer_clip {
            self.current_clip = Some(outer.mask);
            self.clip_bounds = outer.bounds;
            self.deferred_clip_bounds = outer.prev_deferred_bounds;
            self.clip_stack = outer.stack;
        }

        // Timed from here: folding the mask and compositing the group is the
        // actual blend-group cost, while the guards above do no work.
        let t = self.tick();

        let mut group_pixmap = match self.pixmap.take() {
            Some(p) => p,
            None => {
                self.pixmap = Some(entry.pixmap);
                // Nothing was composited, so the backdrop's painted region is
                // exactly what it was before the group opened.
                self.dirty = entry.dirty;
                self.tock(t, |s| &mut s.soft_mask_ns);
                return;
            }
        };

        // The group's painted region, claimed from the surface being retired
        // (in `group_pixmap` local coordinates). `None` (or an empty region)
        // means it painted nothing, which makes the fold and the composite
        // below no-ops: the backdrop is left untouched and cannot have been
        // affected.
        let group_dirty = self.dirty.take();
        let region = group_dirty.filter(|r| !r.is_empty());
        let parent_dirty = region.map(|r| PaintedBounds {
            x0: origin_x + r.x0,
            y0: origin_y + r.y0,
            x1: origin_x + r.x1,
            y1: origin_y + r.y1,
        });

        if entry.non_isolated {
            let mut base = entry.pixmap;
            if let Some(region) = region {
                let alpha = unit(entry.alpha);
                let base_stride = base.width() as usize;
                let group_stride = group_pixmap.width() as usize;
                let dst_data = base.data_mut();
                let src_data = group_pixmap.data();
                let ox = origin_x as usize;
                let oy = origin_y as usize;
                for ly in region.y0 as usize..region.y1 as usize {
                    let base_row = (oy + ly) * base_stride;
                    let group_row = ly * group_stride;
                    let m_row = entry.mask.as_ref().and_then(|plane| {
                        plane.get(
                            base_row + ox + region.x0 as usize..base_row + ox + region.x1 as usize,
                        )
                    });
                    for (dx, lx) in (region.x0 as usize..region.x1 as usize).enumerate() {
                        let m = m_row.map_or(1.0, |r| r[dx] as f32 / 255.0);
                        let w_eff = (alpha * m).clamp(0.0, 1.0);
                        if w_eff <= 0.0 {
                            continue;
                        }
                        let dp = (base_row + ox + lx) * 4;
                        let sp = (group_row + lx) * 4;
                        if w_eff >= 1.0 {
                            dst_data[dp..dp + 4].copy_from_slice(&src_data[sp..sp + 4]);
                        } else {
                            let inv = 1.0 - w_eff;
                            for ch in 0..4 {
                                dst_data[dp + ch] = (dst_data[dp + ch] as f32 * inv
                                    + src_data[sp + ch] as f32 * w_eff)
                                    .round()
                                    .clamp(0.0, 255.0)
                                    as u8;
                            }
                        }
                    }
                }
            }
            self.pixmap = Some(base);
            self.dirty = match (entry.dirty, parent_dirty) {
                (Some(backdrop), Some(group)) => Some(backdrop.union(group)),
                (backdrop, group) => backdrop.or(group),
            };
            self.blend_surface_bytes = self
                .blend_surface_bytes
                .saturating_sub(surface_bytes(&group_pixmap));
            // The entire group surface was seeded with `base`, so clear all of
            // it when returning it to `surface_pool`.
            let whole = PaintedBounds::whole(group_pixmap.width(), group_pixmap.height());
            self.recycle_surface(group_pixmap, Some(whole));
            self.tock(t, |s| &mut s.soft_mask_ns);
            return;
        }

        let mut base = entry.pixmap;

        // Fold stencil coverage before deriving knockout shape from the
        // child's alpha. An ordinary /SMask attenuates only the source.
        let knockout_parent = self.in_knockout();
        let (fold_mask, opacity_mask) = if knockout_parent && !entry.mask_is_stencil {
            (None, entry.mask.as_deref())
        } else {
            (entry.mask.as_deref(), None)
        };
        // Fold the soft mask into the group: premultiplied RGBA scales
        // uniformly by the per-pixel mask coverage. Confined to the composite
        // region — outside it the group is transparent, and a transparent pixel
        // stays transparent under any fold, so the composite (confined to the
        // same region) cannot observe the difference.
        if let (Some(plane), Some(region)) = (fold_mask, region) {
            let t_fold = self.tick();
            let base_stride = base.width() as usize;
            let group_stride = group_pixmap.width() as usize;
            debug_assert_eq!(
                plane.len(),
                base_stride * base.height() as usize,
                "a mask plane has parent surface dimensions"
            );
            let ox = origin_x as usize;
            let oy = origin_y as usize;
            let (x0, x1) = (region.x0 as usize, region.x1 as usize);
            let data = group_pixmap.data_mut();
            for ly in region.y0 as usize..region.y1 as usize {
                let mask_row = (oy + ly) * base_stride;
                let Some(m_row) = plane.get(mask_row + ox + x0..mask_row + ox + x1) else {
                    continue;
                };
                let group_row = ly * group_stride;
                let px_row = &mut data[(group_row + x0) * 4..(group_row + x1) * 4];
                for (px, &m) in px_row.as_chunks_mut::<4>().0.iter_mut().zip(m_row.iter()) {
                    if m == 255 {
                        continue;
                    }
                    px[0] = mul255(px[0], m);
                    px[1] = mul255(px[1], m);
                    px[2] = mul255(px[2], m);
                    px[3] = mul255(px[3], m);
                }
            }
            self.tock(t_fold, |s| &mut s.mask_fold_ns);
        }

        let blend = Self::blend_mode_to_skia(entry.blend_mode);

        let paint = tiny_skia::PixmapPaint {
            blend_mode: blend,
            opacity: unit(entry.alpha),
            ..Default::default()
        };

        // Diagnostics, and a full pass — so only while collecting stats, and
        // written before the composite timer starts so they cannot inflate that
        // bucket. `content` is the ideal scope, `region` what was actually
        // processed, and `leak` must be zero: any painted pixel outside the
        // region would mean the region is not the superset the composite's
        // correctness rests on.
        if self.stage_stats.is_some() {
            let (content, leak) = group_coverage(&group_pixmap, region);
            self.count(content.map_or(0, PaintedBounds::area), |s| {
                &mut s.mask_composite_px
            });
            self.count(region.map_or(0, PaintedBounds::area), |s| {
                &mut s.mask_composite_region_px
            });
            self.count(leak, |s| &mut s.mask_composite_leak_px);
        }

        let t_composite = self.tick();
        if let Some(region) = region {
            let clip = if clipped {
                self.current_clip.as_ref()
            } else {
                None
            };
            if knockout_parent {
                composite_knockout_group(
                    &mut base,
                    &group_pixmap,
                    (origin_x, origin_y),
                    region,
                    clip,
                    opacity_mask,
                    paint.opacity,
                );
            } else {
                composite_group_region_at(
                    &mut base,
                    &group_pixmap,
                    &paint,
                    origin_x,
                    origin_y,
                    region,
                    clip,
                );
            }
        }
        self.tock(t_composite, |s| &mut s.mask_composite_ns);

        self.pixmap = Some(base);
        // The composite can only have touched the group's region, so the
        // backdrop's region is its own plus that.
        self.dirty = match (entry.dirty, parent_dirty) {
            (Some(backdrop), Some(group)) => Some(backdrop.union(group)),
            (backdrop, group) => backdrop.or(group),
        };
        self.blend_surface_bytes = self
            .blend_surface_bytes
            .saturating_sub(surface_bytes(&group_pixmap));
        self.recycle_surface(group_pixmap, group_dirty);
        self.tock(t, |s| &mut s.soft_mask_ns);
    }

    /// Dispatch the four painting commands to their renderers (shared by the
    /// normal path and the knockout path).
    fn render_paint_cmd(&mut self, cmd: &RenderCommand) {
        if self.shape_only_pass {
            self.render_shape_cmd(cmd);
            return;
        }
        // Overprint is intercepted in `execute` before this; the plain
        // renderers below ignore it (so do the scratch passes that reuse them).
        match cmd {
            RenderCommand::FillPath {
                path,
                rule,
                paint,
                alpha,
                ..
            } => self.render_fill(path, rule, paint, *alpha),
            RenderCommand::StrokePath {
                path,
                style,
                paint,
                alpha,
                ..
            } => self.render_stroke(path, style, paint, *alpha),
            RenderCommand::DrawGlyphRun(run) => self.render_glyph_run(run),
            RenderCommand::DrawImage(draw) => self.render_image(draw),
            RenderCommand::DrawInlineImage(draw) => self.render_inline_image(draw),
            _ => {}
        }
    }

    /// True while the innermost open transparency group is a knockout group.
    fn in_knockout(&self) -> bool {
        self.blend_stack.last().map(|e| e.knockout).unwrap_or(false)
    }

    /// Render a painting command at full opacity to capture its *shape* (the
    /// geometric/anti-aliased coverage), independent of its opacity.
    fn render_shape_cmd(&mut self, cmd: &RenderCommand) {
        let opaque_paint = |paint: &Paint| -> Paint {
            match paint {
                Paint::Solid(c) if c.a > 0.0 => Paint::Solid(Color::rgba(c.r, c.g, c.b, 1.0)),
                other => other.clone(),
            }
        };
        match cmd {
            RenderCommand::FillPath {
                path, rule, paint, ..
            } => {
                let p = opaque_paint(paint);
                self.render_fill(path, rule, &p, 1.0);
            }
            RenderCommand::StrokePath {
                path, style, paint, ..
            } => {
                let p = opaque_paint(paint);
                self.render_stroke(path, style, &p, 1.0);
            }
            RenderCommand::DrawGlyphRun(run) => {
                if let Paint::Solid(c) = &run.paint {
                    if c.a > 0.0 && c.a < 1.0 {
                        let mut opaque_run = run.clone();
                        opaque_run.paint = Paint::Solid(Color::rgba(c.r, c.g, c.b, 1.0));
                        self.render_glyph_run_with_alpha(&opaque_run, 1.0);
                        return;
                    }
                }
                self.render_glyph_run_with_alpha(run, 1.0);
            }
            RenderCommand::DrawImage(draw) => self.render_image_with_alpha(draw, 1.0),
            RenderCommand::DrawInlineImage(draw) => self.render_inline_image_with_alpha(draw, 1.0),
            _ => {}
        }
    }

    /// Paint one element inside a knockout group: render it alone, composite it
    /// over the group's initial backdrop, and replace the group buffer in
    /// proportion to the element's *shape* (so it knocks out preceding elements
    /// rather than accumulating over them). The shape — captured by a full-
    /// opacity pass — is what PDF 11.4.9 uses, so a semi-transparent solid fill
    /// still fully knocks out (it shows the backdrop through itself, not the
    /// elements beneath).
    fn knockout_paint(&mut self, cmd: &RenderCommand) {
        let (w, h) = match self.pixmap.as_ref() {
            Some(p) => (p.width(), p.height()),
            None => return,
        };
        let scratch_bytes = w as u64 * h as u64 * 4 * 2;
        if !self.surface_room(scratch_bytes) {
            tracing::warn!("knockout scratch surfaces exceed memory budget; using accumulation");
            self.render_paint_cmd(cmd);
            return;
        }

        // Pass 1: the element as painted (real colour and opacity).
        // The scratch passes below draw into throwaway surfaces, so the region
        // the *canvas* has been painted in is put aside and restored after them;
        // each pass starts from an empty region so it reports its own extent.
        let canvas_dirty = self.dirty.take();
        let group = self.pixmap.take();
        self.pixmap = self.take_surface(w, h);
        if self.pixmap.is_none() {
            self.pixmap = group;
            self.dirty = canvas_dirty;
            self.render_paint_cmd(cmd); // OOM: fall back to accumulation
            return;
        }
        // Reserve both passes together. Nested paints (including coverage
        // bands) must leave room for the shape while the element is live.
        self.blend_surface_bytes += scratch_bytes;
        self.render_paint_cmd(cmd);
        let elem = self.pixmap.take();
        let elem_dirty = self.dirty.take();

        // Pass 2: the element at full opacity → its shape (alpha = coverage).
        self.pixmap = self.take_surface(w, h);
        if self.pixmap.is_none() {
            self.blend_surface_bytes -= scratch_bytes;
            self.pixmap = group;
            self.dirty = canvas_dirty;
            if let Some(elem) = elem {
                self.recycle_surface(elem, elem_dirty);
            }
            return;
        }
        self.render_shape_cmd(cmd);
        self.blend_surface_bytes -= scratch_bytes;
        let shape = self.pixmap.take();
        let shape_dirty = self.dirty.take();

        self.pixmap = group;
        self.dirty = canvas_dirty;
        let (elem, shape) = match (elem, shape) {
            (Some(e), Some(s)) => (e, s),
            _ => return,
        };
        // The merge changes only pixels the shape covers, all inside the
        // passes' regions.
        let region = match (elem_dirty, shape_dirty) {
            (Some(a), Some(b)) => Some(a.union(b)),
            (a, b) => a.or(b),
        };
        if let (Some(region), Some(g), Some(entry)) =
            (region, self.pixmap.as_mut(), self.blend_stack.last())
        {
            let b0 = entry.backdrop.as_ref().map(|p| p.data());
            for_region_rows(region, w, |range| {
                knockout_merge(
                    &mut g.data_mut()[range.clone()],
                    &elem.data()[range.clone()],
                    &shape.data()[range.clone()],
                    b0.map(|b| &b[range]),
                );
            });
            self.dirty = Some(match self.dirty {
                Some(dirty) => dirty.union(region),
                None => region,
            });
        }
        self.recycle_surface(elem, elem_dirty);
        self.recycle_surface(shape, shape_dirty);
    }

    /// Paint an overprinting element (PDF 8.6.7): render it alone to capture
    /// per-pixel coverage·alpha, then merge it onto the canvas in naïve
    /// subtractive CMYK — painting only the `active` colorants and reading the
    /// rest from the backdrop, so it never disturbs colorants it does not name.
    fn overprint_paint(&mut self, cmd: &RenderCommand, op: &Overprint) {
        // No colorants painted → the op leaves every channel as the backdrop, a
        // pure no-op. Skip it (also avoids spuriously raising a non-opaque
        // backdrop's alpha and the full-page scratch work).
        if op.active == 0 {
            return;
        }
        let (w, h) = match self.pixmap.as_ref() {
            Some(p) => (p.width(), p.height()),
            None => return,
        };
        let scratch_bytes = w as u64 * h as u64 * 4;
        if !self.surface_room(scratch_bytes) {
            tracing::warn!("overprint scratch surface exceeds memory budget; using source-over");
            self.render_paint_cmd(cmd);
            return;
        }
        // Render the element (real colour/opacity, current clip) into a scratch
        // buffer; only its alpha channel — the covered fraction — is consumed.
        // As in `knockout_paint`, the canvas's painted region is put aside while
        // the scratch surface is the target, which reports the element's extent.
        let canvas_dirty = self.dirty.take();
        let canvas = self.pixmap.take();
        self.pixmap = self.take_surface(w, h);
        if self.pixmap.is_none() {
            // OOM: fall back to a normal paint so content still appears.
            self.pixmap = canvas;
            self.dirty = canvas_dirty;
            self.render_paint_cmd(cmd);
            return;
        }
        self.blend_surface_bytes += scratch_bytes;
        self.render_paint_cmd(cmd);
        self.blend_surface_bytes -= scratch_bytes;
        let elem = self.pixmap.take();
        let elem_dirty = self.dirty.take();
        self.pixmap = canvas;
        self.dirty = canvas_dirty;
        let Some(elem) = elem else {
            return;
        };
        // The merge changes only pixels the element covers.
        if let (Some(region), Some(canvas)) = (elem_dirty, self.pixmap.as_mut()) {
            for_region_rows(region, w, |range| {
                overprint_merge(
                    &mut canvas.data_mut()[range.clone()],
                    &elem.data()[range],
                    op,
                );
            });
            self.dirty = Some(match self.dirty {
                Some(dirty) => dirty.union(region),
                None => region,
            });
        }
        self.recycle_surface(elem, elem_dirty);
    }

    /// Maximum number of simultaneously open groups inside a mask, including
    /// groups in child masks and independent tiles. Only memoize complete
    /// answers as siblings can reach a list with different remaining depths.
    fn mask_group_depth(
        &mut self,
        list: &DisplayList,
        remaining: usize,
        tile_depth: usize,
        memo: &mut HashMap<*const DisplayList, usize>,
    ) -> Option<usize> {
        let id = std::ptr::from_ref(list);
        if let Some(&depth) = memo.get(&id) {
            return (depth <= remaining).then_some(depth);
        }
        let mut open = 0usize;
        let mut required = 0;
        for (idx, cmd) in list.commands.iter().enumerate() {
            if idx & 63 == 0 && self.check_deadline() {
                return None;
            }
            let paint = match cmd {
                RenderCommand::PushBlendGroup { mask, .. } => {
                    open += 1;
                    let available = remaining.checked_sub(open)?;
                    let nested = match mask {
                        Some(child) => {
                            self.mask_group_depth(&child.commands, available, tile_depth, memo)?
                        }
                        None => 0,
                    };
                    required = required.max(open + nested);
                    continue;
                }
                RenderCommand::PopBlendGroup => {
                    open = open.checked_sub(1)?;
                    continue;
                }
                RenderCommand::FillPath { paint, .. } | RenderCommand::StrokePath { paint, .. } => {
                    paint
                }
                RenderCommand::DrawGlyphRun(run) => {
                    if self
                        .font_cache
                        .and_then(|fc| fc.get(run.font_id))
                        .is_some_and(|font| font.is_type3())
                    {
                        return None;
                    }
                    &run.paint
                }
                _ => continue,
            };
            if let Paint::Tiling(tile) = paint {
                // Independent cells inherit the current group depth without
                // opening a group. Backdrop replay can add synthetic groups.
                if tile_depth >= MAX_TILING_DEPTH || self.tiling_is_backdrop_dependent(tile) {
                    return None;
                }
                let nested = self.mask_group_depth(
                    &tile.commands,
                    remaining.checked_sub(open)?,
                    tile_depth + 1,
                    memo,
                )?;
                required = required.max(open + nested);
            }
        }
        if open != 0 {
            return None;
        }
        memo.insert(id, required);
        Some(required)
    }

    /// Coverage plane for `mask`, honoring its page-space offset. The base
    /// raster (at build position) is cached per mask identity; offset uses are
    /// derived by shifting it — exact wherever the base raster painted, and
    /// vacated strips take the mask's unpainted value, which is what a fresh
    /// raster yields outside the group too.
    fn soft_mask_plane(&mut self, mask: &SoftMask) -> Option<Arc<[u8]>> {
        if self.soft_mask_depth >= self.max_blend_group_depth {
            tracing::warn!(
                limit = self.max_blend_group_depth,
                "soft-mask nesting exceeds configured blend-group limit; skipping mask"
            );
            return None;
        }
        let (w, h) = {
            let p = self.pixmap.as_ref()?;
            (p.width(), p.height())
        };
        let mask_work_bytes = w as u64 * h as u64 * 5; // RGBA scratch + 1-byte plane
        if !self.surface_room(mask_work_bytes) {
            tracing::warn!("soft-mask scratch exceeds memory budget; skipping mask");
            return None;
        }

        // Timed from here: the guards above do no real work, while everything
        // below is either a plane shift or a full mask-group sub-render.
        let t = self.tick();

        // Page-space offset → device pixels (device y grows downward).
        let dx = (mask.offset.0 * self.scale).round() as i64;
        let dy = (-mask.offset.1 * self.scale_y).round() as i64;

        // Rasterization starts one level below the group being pushed.
        let remaining = self
            .max_blend_group_depth
            .saturating_sub(self.logical_blend_depth().saturating_add(1));
        let shared = SoftMaskPlaneKey::new(mask, self, (w, h));
        let restricted = SoftMaskPlaneKey {
            remaining_depth: Some(remaining),
            ..shared
        };
        if let Some(entry) = self
            .soft_mask_planes
            .get(&shared)
            .filter(|entry| entry.required_depth <= remaining)
            .or_else(|| self.soft_mask_planes.get(&restricted))
        {
            // Clone out of the map before any `&mut self` accounting call.
            let base = Arc::clone(&entry.plane);
            if dx == 0 && dy == 0 {
                self.tock(t, |s| &mut s.soft_mask_ns);
                return Some(base);
            }
            let shifted = Arc::from(shift_plane(&base, w, h, dx, dy, unpainted_value(mask)));
            self.tock(t, |s| &mut s.soft_mask_ns);
            return Some(shifted);
        }

        let base: Arc<[u8]> = match self.rasterize_soft_mask(mask) {
            Some(plane) => {
                self.count(1, |s| &mut s.soft_mask_planes);
                Arc::from(plane)
            }
            None => {
                self.tock(t, |s| &mut s.soft_mask_ns);
                return None;
            }
        };
        let base_bytes = base.len() as u64;
        let mut delta = self.soft_mask_accounting.delta_for_soft_mask(mask);
        let mut entry_bytes = base_bytes.saturating_add(delta.added_bytes);
        if entry_bytes <= self.max_soft_mask_cache_bytes {
            if self.soft_mask_cache_bytes.saturating_add(entry_bytes)
                > self.max_soft_mask_cache_bytes
            {
                self.clear_soft_mask_cache();
                delta = self.soft_mask_accounting.delta_for_soft_mask(mask);
                entry_bytes = base_bytes.saturating_add(delta.added_bytes);
            }
            if entry_bytes <= self.max_soft_mask_cache_bytes {
                // Bound the recursive proof even with a custom depth limit.
                // An incomplete proof only permits same-depth reuse.
                let (key, required_depth) = match self.mask_group_depth(
                    &mask.commands,
                    remaining.min(64),
                    0,
                    &mut HashMap::new(),
                ) {
                    Some(depth) => (shared, depth),
                    None => (restricted, remaining),
                };
                self.soft_mask_planes.insert(
                    key,
                    SoftMaskPlaneEntry {
                        _commands: Arc::clone(&mask.commands),
                        _transfer: mask.transfer.clone(),
                        plane: Arc::clone(&base),
                        required_depth,
                    },
                );
                self.soft_mask_accounting.commit(delta);
                self.soft_mask_cache_bytes = self.soft_mask_cache_bytes.saturating_add(entry_bytes);
            }
        }
        let plane = if dx == 0 && dy == 0 {
            base
        } else {
            Arc::from(shift_plane(&base, w, h, dx, dy, unpainted_value(mask)))
        };
        self.tock(t, |s| &mut s.soft_mask_ns);
        Some(plane)
    }

    fn current_page_bounds(&self) -> Option<Rect> {
        let p = self.pixmap.as_ref()?;
        if !self.scale.is_finite()
            || !self.scale_y.is_finite()
            || self.scale <= 0.0
            || self.scale_y <= 0.0
        {
            return None;
        }
        let x0 = self.rect_x0 as f64 + self.dev_origin_x as f64 / self.scale as f64;
        let x1 = x0 + p.width() as f64 / self.scale as f64;
        let y1 = self.rect_y1 as f64 - self.dev_origin_y as f64 / self.scale_y as f64;
        let y0 = y1 - p.height() as f64 / self.scale_y as f64;
        (x0.is_finite() && y0.is_finite() && x1.is_finite() && y1.is_finite())
            .then(|| Rect::new(x0, y0, x1, y1))
    }

    /// Render a soft mask's group commands offscreen (same page geometry as
    /// the current target) and reduce to a per-pixel coverage plane, ignoring
    /// the offset (callers shift the result).
    fn rasterize_soft_mask(&mut self, mask: &SoftMask) -> Option<Vec<u8>> {
        // Everything up to `rendered` — the full-page scratch allocation, its
        // backdrop fill, the group's sub-render, and the blend drain — is one
        // sub-bucket. The per-pixel reduction is the other.
        let t_render = self.tick();
        let (w, h) = {
            let p = self.pixmap.as_ref()?;
            (p.width(), p.height())
        };

        let mut target = tiny_skia::Pixmap::new(w, h)?;
        match mask.kind {
            // Luminosity masks composite the group over the /BC backdrop; the
            // result stays opaque, so luminance reads are exact.
            SoftMaskKind::Luminosity => {
                let l = unit(mask.backdrop_luma);
                target.fill(tiny_skia::Color::from_rgba(l, l, l, 1.0)?);
            }
            // Alpha masks read group coverage; start fully transparent.
            SoftMaskKind::Alpha => {}
        }

        let mut sub = CpuRenderer {
            pixmap: Some(target),
            // The sub-renderer's own target starts as the mask group's backdrop
            // and is composited nowhere, so only its nested groups' regions
            // matter — and those start empty.
            dirty: None,
            scale: self.scale,
            scale_y: self.scale_y,
            rect_x0: self.rect_x0,
            rect_y0: self.rect_y0,
            rect_y1: self.rect_y1,
            dev_origin_x: self.dev_origin_x,
            dev_origin_y: self.dev_origin_y,
            root_pixmap_span: self.root_pixmap_span,
            font_cache: self.font_cache,
            image_cache: self.image_cache,
            max_page_pixels: self.max_page_pixels,
            max_blend_group_depth: self.max_blend_group_depth,
            max_soft_mask_cache_bytes: self.max_soft_mask_cache_bytes,
            parse_limits: self.parse_limits.clone(),
            clip_stack: Vec::new(),
            current_clip: None,
            clip_bounds: None,
            deferred_clip_bounds: None,
            clip_pixel_spent: 0,
            clip_mask_bytes: self.nested_clip_bytes(),
            mask_pool: ClipMaskPool::default(),
            blend_stack: Vec::new(),
            recording_non_isolated: None,
            non_isolated_depth: 0,
            elided_blend_depth: 0,
            direct_blend_replay: self.direct_blend_replay || mask.transfer.is_some(),
            alpha_only_pass: false,
            shape_only_pass: false,
            // Everything the page holds stays allocated while the mask group
            // renders, so its groups share the page's budget rather than
            // starting a fresh one per nesting level.
            blend_surface_bytes: self
                .blend_surface_bytes
                .saturating_add(self.pooled_surface_bytes)
                .saturating_add(w as u64 * h as u64 * 5),
            surface_pool: Vec::new(),
            pooled_surface_bytes: 0,
            peak_blend_surface_bytes: 0,
            skipped_blend_depth: 0,
            // Share the parent page's deadline so a soft-mask group cannot hang
            // past the budget the top-level render already started counting.
            render_budget: self.render_budget,
            deadline: self.deadline,
            over_budget: self.over_budget,
            soft_mask_planes: HashMap::new(),
            soft_mask_accounting: RetainedMaskAccounting::default(),
            soft_mask_cache_bytes: 0,
            // The mask belongs to the group currently being pushed, so carry
            // both enclosing mask depth and live page-group depth into the
            // sub-renderer. Nested groups inside the mask then share one exact
            // max_blend_group_depth budget with the outer page.
            soft_mask_depth: self.logical_blend_depth().saturating_add(1),
            tiling_cache: HashMap::new(),
            tiling_cache_bytes: 0,
            tiling_backdrop_cache: HashMap::new(),
            tiling_depth: self.tiling_depth,
            downscaled_images: HashMap::new(),
            glyph_outlines: HashMap::new(),
            glyph_outline_commands: 0,
            type3_glyphs: HashMap::new(),
            type3_glyph_commands: 0,
            type3_glyph_image_bytes: 0,
            aliasing_threshold: self.aliasing_threshold,
            aliasing_limit_hit: false,
            stencil_coverage: mask.is_stencil(),
            // The sub-renderer's work is attributed to the *parent's*
            // `soft_mask_ns` bucket (the parent times this whole call), so
            // collecting here too would double-count it.
            stage_stats: None,
            page_start: None,
        };
        let _ = sub.execute_commands(&mask.commands.commands);
        while !sub.blend_stack.is_empty() {
            sub.pop_blend_group();
        }
        self.aliasing_limit_hit |= sub.aliasing_limit_hit;
        let rendered = sub.pixmap.take();
        self.tock(t_render, |s| &mut s.mask_render_ns);
        let rendered = rendered?;

        let t_reduce = self.tick();
        // Only the region the mask's own group painted can hold anything but the
        // value a fresh raster carries there (`/BC` luminance for a luminosity
        // mask, transparency for an alpha one) — which is exactly what the
        // transfer LUT maps `unpainted_value` to. So the plane is filled with
        // that value and only the painted region is paid for pixel by pixel.
        // `sub.dirty` is the same conservative superset the blend-group
        // composite relies on, tracked by the sub-renderer as it drew.
        let fill = unpainted_value(mask);
        let painted = sub.dirty.filter(|r| !r.is_empty());
        let mut plane = vec![fill; (w * h) as usize];
        if let Some(region) = painted {
            let width = rendered.width() as usize;
            let pixels = rendered.pixels();
            for y in region.y0 as usize..region.y1 as usize {
                let row = y * width;
                let (x0, x1) = (region.x0 as usize, region.x1 as usize);
                let (Some(src), Some(out)) = (
                    pixels.get(row + x0..row + x1),
                    plane.get_mut(row + x0..row + x1),
                ) else {
                    continue;
                };
                for (px, out) in src.iter().zip(out.iter_mut()) {
                    *out = mask_plane_value(*px, mask);
                }
            }
        }
        self.tock(t_reduce, |s| &mut s.mask_reduce_ns);

        // Diagnostics, and a full pass — so only while collecting stats, and
        // after the reduce's timer has closed so they cannot inflate the bucket
        // they explain (their cost lands in `soft_mask_ns`, like the composite's
        // coverage scan). The leak count is the invariant this shortcut rests
        // on, and it has to be tested on the *value*, not on the raster's alpha:
        // a luminosity mask's target starts out opaque, so every pixel there has
        // non-zero alpha and an alpha-based check would report the whole page as
        // leaking. What matters is whether a pixel *outside* the region would
        // have reduced to something other than what the fill put there.
        if self.stage_stats.is_some() {
            let width = rendered.width() as usize;
            let pixels = rendered.pixels();
            let mut leak = 0u64;
            for y in 0..h as usize {
                let row = y * width;
                for x in 0..width {
                    let inside = painted.is_some_and(|r| {
                        (r.x0 as usize..r.x1 as usize).contains(&x)
                            && (r.y0 as usize..r.y1 as usize).contains(&y)
                    });
                    if inside {
                        continue;
                    }
                    if pixels
                        .get(row + x)
                        .is_some_and(|px| mask_plane_value(*px, mask) != fill)
                    {
                        leak += 1;
                    }
                }
            }
            self.count(painted.map_or(0, PaintedBounds::area), |s| {
                &mut s.mask_reduce_px
            });
            self.count(leak, |s| &mut s.mask_reduce_leak_px);
        }
        Some(plane)
    }

    fn blend_mode_to_skia(mode: BlendMode) -> tiny_skia::BlendMode {
        match mode {
            BlendMode::Normal => tiny_skia::BlendMode::SourceOver,
            BlendMode::Multiply => tiny_skia::BlendMode::Multiply,
            BlendMode::Screen => tiny_skia::BlendMode::Screen,
            BlendMode::Overlay => tiny_skia::BlendMode::Overlay,
            BlendMode::Darken => tiny_skia::BlendMode::Darken,
            BlendMode::Lighten => tiny_skia::BlendMode::Lighten,
            BlendMode::ColorDodge => tiny_skia::BlendMode::ColorDodge,
            BlendMode::ColorBurn => tiny_skia::BlendMode::ColorBurn,
            BlendMode::HardLight => tiny_skia::BlendMode::HardLight,
            BlendMode::SoftLight => tiny_skia::BlendMode::SoftLight,
            BlendMode::Difference => tiny_skia::BlendMode::Difference,
            BlendMode::Exclusion => tiny_skia::BlendMode::Exclusion,
            BlendMode::Hue => tiny_skia::BlendMode::Hue,
            BlendMode::Saturation => tiny_skia::BlendMode::Saturation,
            BlendMode::Color => tiny_skia::BlendMode::Color,
            BlendMode::Luminosity => tiny_skia::BlendMode::Luminosity,
        }
    }

    fn render_image_with_alpha(&mut self, draw: &ImageDraw, alpha_override: f32) {
        let Some(image_cache) = self.image_cache else {
            return;
        };
        self.render_image_from_cache(image_cache, draw, alpha_override, true);
    }

    fn render_inline_image(&mut self, draw: &InlineImageDraw) {
        self.render_inline_image_with_alpha(draw, draw.alpha);
    }

    fn render_inline_image_with_alpha(&mut self, draw: &InlineImageDraw, alpha_override: f32) {
        if !draw.image.premultiplied
            && draw
                .image
                .data
                .as_chunks::<4>()
                .0
                .iter()
                .any(|px| px[3] < 255)
        {
            let mut premul = draw.image.data.clone();
            Self::premultiply_rgba(&mut premul);
            self.render_rgba_image(
                draw.image.width,
                draw.image.height,
                &premul,
                &draw.transform,
                alpha_override,
                draw.image.is_image_mask,
                draw.interpolate,
                None,
                None,
            );
            return;
        }
        self.render_rgba_image(
            draw.image.width,
            draw.image.height,
            &draw.image.data,
            &draw.transform,
            alpha_override,
            draw.image.is_image_mask,
            draw.interpolate,
            None,
            None,
        );
    }

    fn premultiply_rgba(data: &mut [u8]) {
        for px in data.as_chunks_mut::<4>().0 {
            let a = px[3] as u32;
            if a == 0 {
                px[0] = 0;
                px[1] = 0;
                px[2] = 0;
            } else if a < 255 {
                for c in &mut px[..3] {
                    *c = ((*c as u32 * a + 127) / 255) as u8;
                }
            }
        }
    }

    fn render_image_from_cache(
        &mut self,
        image_cache: &ImageCache,
        draw: &ImageDraw,
        alpha_override: f32,
        cache_downscaled: bool,
    ) {
        let (image, stencil_ink) = match image_cache.get_with_stencil_ink(draw.image_id) {
            Some(img) => img,
            None => return,
        };
        self.render_rgba_image(
            image.width,
            image.height,
            &image.data,
            &draw.transform,
            alpha_override,
            // A Type 3 d0 glyph can disable retinting on the draw while
            // retaining the stencil's explicit ink and coverage in the cache.
            draw.is_image_mask || image.is_image_mask,
            draw.interpolate,
            stencil_ink,
            cache_downscaled.then_some(draw.image_id),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn render_rgba_image(
        &mut self,
        width: u32,
        height: u32,
        data: &[u8],
        draw_transform: &zpdf_core::Matrix,
        alpha_override: f32,
        is_image_mask: bool,
        interpolate: bool,
        stencil_ink: Option<[u8; 3]>,
        downscale_cache_id: Option<ImageId>,
    ) {
        let Some(expected_len) = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
        else {
            tracing::warn!(
                image_id = ?downscale_cache_id,
                "skipping overflowing image dimensions"
            );
            return;
        };
        if width == 0 || height == 0 || data.len() != expected_len {
            tracing::warn!(
                image_id = ?downscale_cache_id,
                width,
                height,
                bytes = data.len(),
                "skipping malformed decoded image"
            );
            return;
        }

        // Stencils have one ink colour. Keep it separate from the coverage
        // before box filtering and bilinear sampling attenuate the RGB bytes.
        let stencil = self
            .aliasing_threshold
            .filter(|_| is_image_mask || self.stencil_coverage);
        let ink = if let Some(threshold) = stencil {
            if threshold == 255 {
                return;
            }
            let [r, g, b] = if let Some(rgb) = stencil_ink {
                rgb
            } else {
                // A standalone stencil still has its original painted samples.
                let Some(first) = tiny_skia::PixmapRef::from_bytes(data, width, height)
                    .and_then(|p| p.pixels().iter().copied().find(|px| px.alpha() != 0))
                else {
                    return;
                };
                let c = first.demultiply();
                [c.red(), c.green(), c.blue()]
            };
            let mut ink = tiny_skia::Paint::default();
            ink.set_color_rgba8(r, g, b, (unit(alpha_override) * 255.0).round() as u8);
            Some((threshold, ink))
        } else {
            None
        };

        // Image work is the largest single measured CPU cost on the image-bound
        // page (three full-page bilinear upsamples, ~5.4 s), so it gets its own
        // bucket. Started after validation, so trivial rejections are not
        // counted as image work.
        let t = self.tick();
        // PDF images occupy the unit square [0,1]×[0,1] in user space, mapped by
        // the CTM. Image sample space has its origin at the TOP-left with y
        // pointing DOWN (PDF spec §8.9.5.2), so sample row 0 maps to the top
        // edge of the unit square (v = 1). The renderer then applies its fixed
        // page Y-flip — the same one used for every path and glyph — so the
        // CTM's own orientation (including a negative `d`, common in scanned
        // PDFs that store the JPEG upside down) is honored as ordinary geometry.
        //
        // Full chain for image pixel (ix, iy):
        //   ux = ix/iw,  uy = 1 - iy/ih              (sample → unit square)
        //   px = a*ux + c*uy + e                     (unit square → user space)
        //   py = b*ux + d*uy + f
        //   screen_x = (px - x0) * s                 (user space → screen px)
        //   screen_y = (y1 - py) * s                 (fixed page flip)
        //
        // Composed into a single affine in image-pixel coordinates:
        //   screen_x = (a*s/iw)*ix + (-c*s/ih)*iy + (c + e - x0)*s
        //   screen_y = (-b*s/iw)*ix + (d*s/ih)*iy + (y1 - d - f)*s
        // Below 1x per axis, point/bilinear sampling skips source pixels (thin
        // strokes in downscaled scans break up). Pre-downscale with an exact
        // fractional area-averaging box filter to the target device scale first.
        // An interpreter given `with_image_downscale` at this scale has already
        // applied the same rule, so its images arrive at their target size.
        let mut downscaled: Option<(Arc<[u8]>, u32, u32)> = None;
        if let Some((tw, th)) = self.image_filter_size(draw_transform, width, height) {
            let scaled = if let Some(image_id) = downscale_cache_id {
                let key = (image_id, tw, th);
                if let Some(cached) = self.downscaled_images.get(&key) {
                    Arc::clone(cached)
                } else {
                    let scaled: Arc<[u8]> =
                        Arc::from(zpdf_image::box_downscale_rgba(data, width, height, tw, th));
                    let retained: usize = self.downscaled_images.values().map(|d| d.len()).sum();
                    if scaled.len() <= MAX_DOWNSCALED_IMAGE_CACHE_BYTES {
                        if retained.saturating_add(scaled.len()) > MAX_DOWNSCALED_IMAGE_CACHE_BYTES
                        {
                            self.downscaled_images.clear();
                        }
                        self.downscaled_images.insert(key, Arc::clone(&scaled));
                    }
                    scaled
                }
            } else {
                Arc::from(zpdf_image::box_downscale_rgba(data, width, height, tw, th))
            };
            downscaled = Some((scaled, tw, th));
        }
        let (data, w, h) = match &downscaled {
            Some((scaled, w, h)) => (scaled.as_ref(), *w, *h),
            None => (data, width, height),
        };
        let src = match tiny_skia::PixmapRef::from_bytes(data, w, h) {
            Some(p) => p,
            None => {
                self.tock(t, |s| &mut s.image_ns);
                return;
            }
        };
        let iw = w as f32;
        let ih = h as f32;

        let transform = self.image_device_transform(draw_transform, iw, ih);
        let image = ImageSampler::new(src, transform, interpolate);
        let footprint =
            tiny_skia::Rect::from_ltrb(0.0, 0.0, iw, ih).and_then(|unit| unit.transform(transform));
        let drawn = if let Some((threshold, ink)) = ink {
            footprint.is_some_and(|bounds| {
                self.paint_thresholded(CoverageSource::Stencil(image), bounds, 1.0, &ink, threshold)
            })
        } else if let Some(pixmap) = self.pixmap.as_mut() {
            image.draw(
                pixmap,
                tiny_skia::Transform::identity(),
                unit(alpha_override),
                self.current_clip.as_ref(),
                false,
            );
            true
        } else {
            false
        };
        if drawn {
            // The image occupies the unit square in its own space, so its device
            // footprint is that square's transformed corners — the same thing the
            // CTM above maps the samples through, not the source rectangle.
            match footprint {
                Some(footprint) => self.mark_painted(footprint, 1.0),
                // A non-finite transform: the footprint cannot be established.
                None => self.mark_all_painted(),
            }
        }
        self.tock(t, |s| &mut s.image_ns);
        self.count(drawn as u64, |s| &mut s.images);
    }

    fn render_image(&mut self, draw: &ImageDraw) {
        self.render_image_with_alpha(draw, draw.alpha)
    }

    /// Conservative device-space bounding box of an outline [`GlyphRun`] on the
    /// active target surface, so `with_backdrop_shape_coverage` sizes its scratch
    /// buffers to the run rather than the whole page. Returns `None` for Type 3
    /// fonts (whose arbitrary glyph streams fall back to clipped/banded bounds).
    fn outline_glyph_run_scope(
        &mut self,
        run: &GlyphRun,
        font: &zpdf_font::LoadedFont,
    ) -> Option<PaintedBounds> {
        if font.is_type3() {
            return None;
        }
        let (pw, ph) = self.pixmap.as_ref().map(|p| (p.width(), p.height()))?;
        let upem = font.units_per_em as f32;
        let mut x0 = f32::INFINITY;
        let mut y0 = f32::INFINITY;
        let mut x1 = f32::NEG_INFINITY;
        let mut y1 = f32::NEG_INFINITY;
        let mut any = false;
        for glyph in &run.glyphs {
            let Some(outline) = self.glyph_outline(run.font_id, font, glyph.glyph_id) else {
                continue;
            };
            if let Some(path) = self.build_outline_transformed_path(
                &outline,
                upem,
                run.font_size,
                run.h_scale * glyph.effective_x_scale(),
                &run.transform,
                glyph.x,
                glyph.y,
            ) {
                let b = path.bounds();
                x0 = x0.min(b.left());
                y0 = y0.min(b.top());
                x1 = x1.max(b.right());
                y1 = y1.max(b.bottom());
                any = true;
            }
        }
        if !any {
            return Some(PaintedBounds {
                x0: 0,
                y0: 0,
                x1: 0,
                y1: 0,
            });
        }
        let rect = tiny_skia::Rect::from_ltrb(x0, y0, x1, y1)?;
        Some(Self::drawn_extent(rect, 1.0, pw, ph))
    }

    fn render_outline_glyphs(
        &mut self,
        run: &GlyphRun,
        font: &zpdf_font::LoadedFont,
        paint: &tiny_skia::Paint<'_>,
    ) {
        let tm = &run.transform;
        let font_size = run.font_size;
        let h_scale = run.h_scale;
        let upem = font.units_per_em as f32;

        for glyph in &run.glyphs {
            // The split that §10.1/§10.2 of the performance notes could only
            // infer: outline *extraction* (font charstring/glyf work) versus
            // turning that outline into a device path and rasterizing it. Cold
            // rendering measured 20x warm without this boundary, so the two are
            // timed separately.
            let t_parse = self.tick();
            let outline = self.glyph_outline(run.font_id, font, glyph.glyph_id);
            self.tock(t_parse, |s| &mut s.outline_parse_ns);
            let Some(outline) = outline else {
                continue;
            };

            let t_raster = self.tick();
            // Transform each glyph outline point:
            // glyph_coord (font units) → text space → user space → page space → pixel space
            let skia_path = self.build_outline_transformed_path(
                &outline,
                upem,
                font_size,
                h_scale * glyph.effective_x_scale(),
                tm,
                glyph.x,
                glyph.y,
            );
            if let Some(path) = skia_path {
                let painted =
                    self.fill_path_with_threshold(&path, paint, tiny_skia::FillRule::Winding);
                if painted {
                    // Marked from the *transformed* outline's own bounds rather
                    // than an em-box estimate: advance widths, italic overshoot
                    // and a rotated text matrix all move the ink off the box.
                    self.mark_painted(path.bounds(), 1.0);
                }
            }
            self.tock(t_raster, |s| &mut s.glyph_raster_ns);
        }
    }

    /// The outline of `glyph_id` in `font` (the font cache's `font_id`),
    /// extracted from the font program once per page.
    fn glyph_outline(
        &mut self,
        font_id: FontId,
        font: &zpdf_font::LoadedFont,
        glyph_id: u16,
    ) -> Option<Arc<GlyphOutline>> {
        if let Some(outline) = self.glyph_outlines.get(&(font_id, glyph_id)) {
            return outline.clone();
        }
        let outline = font.glyph_outline(glyph_id).map(Arc::new);
        self.count(outline.is_some() as u64, |s| &mut s.glyph_outlines_parsed);
        let commands = outline.as_ref().map_or(1, |o| o.commands.len().max(1));
        let total = self.glyph_outline_commands.saturating_add(commands);
        if total <= MAX_CACHED_OUTLINE_COMMANDS {
            self.glyph_outline_commands = total;
            self.glyph_outlines
                .insert((font_id, glyph_id), outline.clone());
        }
        outline
    }

    #[allow(clippy::too_many_arguments)]
    fn build_outline_transformed_path(
        &self,
        outline: &GlyphOutline,
        upem: f32,
        font_size: f32,
        h_scale: f32,
        tm: &zpdf_core::Matrix,
        glyph_x_offset: f32,
        glyph_y_offset: f32,
    ) -> Option<tiny_skia::Path> {
        let mut pb = tiny_skia::PathBuilder::new();
        let off = (glyph_x_offset, glyph_y_offset);

        for cmd in &outline.commands {
            match *cmd {
                OutlineCommand::MoveTo(x, y) => {
                    let (px, py) = self.outline_to_pixel(x, y, upem, font_size, h_scale, tm, off);
                    pb.move_to(px, py);
                }
                OutlineCommand::LineTo(x, y) => {
                    let (px, py) = self.outline_to_pixel(x, y, upem, font_size, h_scale, tm, off);
                    pb.line_to(px, py);
                }
                OutlineCommand::QuadTo(x1, y1, x, y) => {
                    let (px1, py1) =
                        self.outline_to_pixel(x1, y1, upem, font_size, h_scale, tm, off);
                    let (px, py) = self.outline_to_pixel(x, y, upem, font_size, h_scale, tm, off);
                    pb.quad_to(px1, py1, px, py);
                }
                OutlineCommand::CurveTo(x1, y1, x2, y2, x, y) => {
                    let (px1, py1) =
                        self.outline_to_pixel(x1, y1, upem, font_size, h_scale, tm, off);
                    let (px2, py2) =
                        self.outline_to_pixel(x2, y2, upem, font_size, h_scale, tm, off);
                    let (px, py) = self.outline_to_pixel(x, y, upem, font_size, h_scale, tm, off);
                    pb.cubic_to(px1, py1, px2, py2, px, py);
                }
                OutlineCommand::Close => pb.close(),
            }
        }
        self.finish_within_limits(pb)
    }

    #[allow(clippy::too_many_arguments)]
    fn outline_to_pixel(
        &self,
        gx: f64,
        gy: f64,
        upem: f32,
        font_size: f32,
        h_scale: f32,
        tm: &zpdf_core::Matrix,
        glyph_offset: (f32, f32),
    ) -> (f32, f32) {
        // font units → text space. The shape x carries the horizontal-scaling
        // factor (Th = Tz/100); the offset already includes it (accumulated
        // advance), so Th multiplies only the outline term.
        let tx = (gx as f32 / upem * font_size * h_scale + glyph_offset.0) as f64;
        let ty = (gy as f32 / upem * font_size + glyph_offset.1) as f64;

        // text space → page space via combined CTM*Tm*rise
        let page_x = tm.a * tx + tm.c * ty + tm.e;
        let page_y = tm.b * tx + tm.d * ty + tm.f;

        // page space → pixel space. The CTM's own orientation (including a
        // negative `d`) is honored as ordinary geometry, then the one fixed page
        // Y-flip is applied — the same affine used for paths and images.
        let px = (page_x as f32 - self.rect_x0) * self.scale - self.dev_origin_x as f32;
        let py = (self.rect_y1 - page_y as f32) * self.scale_y - self.dev_origin_y as f32;
        (px, py)
    }

    /// True when a Type 3 CharProc command paints an explicit (`d0`) color or
    /// RGB image rather than inheriting the enclosing text paint.
    fn is_type3_explicit_colored(cmd: &RenderCommand) -> bool {
        matches!(cmd, RenderCommand::DrawImage(d) if !d.is_image_mask)
            || matches!(
                cmd,
                RenderCommand::FillPath {
                    paint: Paint::Solid(_),
                    ..
                } | RenderCommand::StrokePath {
                    paint: Paint::Solid(_),
                    ..
                }
            )
    }

    fn type3_glyph_to_page(
        tm: &zpdf_core::Matrix,
        glyph: &PositionedGlyph,
        font_size: f32,
        h_scale: f32,
        font_matrix: &[f64; 6],
    ) -> zpdf_core::Matrix {
        tm.concat(&zpdf_core::Matrix::translate(
            glyph.x as f64,
            glyph.y as f64,
        ))
        .concat(&zpdf_core::Matrix::scale(
            font_size as f64 * h_scale as f64,
            font_size as f64,
        ))
        .concat(&zpdf_core::Matrix::new(
            font_matrix[0],
            font_matrix[1],
            font_matrix[2],
            font_matrix[3],
            font_matrix[4],
            font_matrix[5],
        ))
    }

    fn type3_path_to_page(path: &Path, glyph_to_page: &zpdf_core::Matrix) -> Path {
        let mut out = Path::new();
        for elem in path {
            match elem {
                PathElement::MoveTo(p) => out.move_to(p.transform(glyph_to_page)),
                PathElement::LineTo(p) => out.line_to(p.transform(glyph_to_page)),
                PathElement::CurveTo(c1, c2, end) => out.curve_to(
                    c1.transform(glyph_to_page),
                    c2.transform(glyph_to_page),
                    end.transform(glyph_to_page),
                ),
                PathElement::Close => out.close(),
            }
        }
        out
    }

    fn max_linear_scale_2x2(a: f64, b: f64, c: f64, d: f64) -> f64 {
        let sum_sq = a * a + b * b + c * c + d * d;
        let det = a * d - b * c;
        let disc = (sum_sq * sum_sq - 4.0 * det * det).max(0.0).sqrt();
        (0.5 * (sum_sq + disc)).sqrt()
    }

    fn stroke_to_device(&self, glyph_to_page: &zpdf_core::Matrix) -> Option<tiny_skia::Transform> {
        let sx = self.scale as f64;
        let sy = self.scale_y as f64;
        let a = glyph_to_page.a * sx;
        let ky = -glyph_to_page.b * sy;
        let kx = glyph_to_page.c * sx;
        let d = -glyph_to_page.d * sy;
        let tx = (glyph_to_page.e - self.rect_x0 as f64) * sx - self.dev_origin_x as f64;
        let ty = (self.rect_y1 as f64 - glyph_to_page.f) * sy - self.dev_origin_y as f64;
        if ![a, ky, kx, d, tx, ty].iter().all(|v| v.is_finite()) {
            return None;
        }
        Some(tiny_skia::Transform::from_row(
            a as f32, ky as f32, kx as f32, d as f32, tx as f32, ty as f32,
        ))
    }

    /// Render a Type 3 glyph run with a backdrop-dependent tiling pattern,
    /// keeping explicit (`d0`) colored vectors and non-mask images in their own
    /// colors while compositing inherited fills, strokes, and `/ImageMask true`
    /// stencils through `tiling`, honoring glyph-local clips in painter's order.
    fn render_type3_backdrop_tiling(
        &mut self,
        run: &GlyphRun,
        font: &zpdf_font::LoadedFont,
        tiling: &TilingPattern,
        steps: &[TilingBlendStep],
        opacity: f32,
    ) {
        let mut has_explicit_colored = false;
        for glyph in &run.glyphs {
            let dest_bounds = self.type3_dest_bounds(run, glyph, font);
            if let Some(program) = self.type3_glyph(run.font_id, font, glyph.glyph_id, dest_bounds)
            {
                if program
                    .list
                    .commands
                    .iter()
                    .any(Self::is_type3_explicit_colored)
                {
                    has_explicit_colored = true;
                    break;
                }
            }
        }
        let white = Self::color_to_paint(&Color::white(), 1.0);
        if !has_explicit_colored {
            self.with_backdrop_shape_coverage(
                opacity,
                None,
                |renderer, _band_offset| {
                    let t = renderer.tick();
                    renderer.render_type3_glyphs(run, font, &white, 1.0);
                    renderer.tock(t, |s| &mut s.glyph_raster_ns);
                },
                |renderer, region| renderer.paint_tiling_plan_in_region(tiling, steps, region),
            );
            return;
        }
        for glyph in &run.glyphs {
            if self
                .deadline
                .is_some_and(|deadline| zpdf_core::time::Instant::now() >= deadline)
            {
                self.over_budget = true;
                return;
            }
            let dest_bounds = self.type3_dest_bounds(run, glyph, font);
            let Some(program) = self.type3_glyph(run.font_id, font, glyph.glyph_id, dest_bounds)
            else {
                continue;
            };
            let cmds = &program.list.commands;
            if !cmds.iter().any(Self::is_type3_explicit_colored) {
                self.with_backdrop_shape_coverage(
                    opacity,
                    None,
                    |renderer, _band_offset| {
                        let t = renderer.tick();
                        renderer
                            .render_type3_glyph_commands(glyph, &program, cmds, run, &white, 1.0);
                        renderer.tock(t, |s| &mut s.glyph_raster_ns);
                    },
                    |renderer, region| renderer.paint_tiling_plan_in_region(tiling, steps, region),
                );
                continue;
            }
            let glyph_to_page = Self::type3_glyph_to_page(
                &run.transform,
                glyph,
                run.font_size,
                run.h_scale,
                &program.font_matrix,
            );
            let resolve_glyph_img = |id: ImageId| program.inline_images.get(&id).cloned();
            let device_scale = self.scale.max(self.scale_y);
            let page_bounds = self.current_page_bounds();
            let transform_mask_stroke =
                |path: &Path, style: &StrokeStyle, m: &zpdf_core::Matrix, clip: Option<Rect>| {
                    transform_stroke_to_page(path, style, m, clip, page_bounds, device_scale)
                };
            let mut seg_start = 0usize;
            let mut glyph_clip_depth = 0usize;
            let mut glyph_blend_depth = 0usize;
            let flush_inherited = |r: &mut Self, start: usize, end: usize| {
                if start >= end {
                    return;
                }
                r.with_backdrop_shape_coverage(
                    opacity,
                    None,
                    |renderer, _band_offset| {
                        let t = renderer.tick();
                        renderer.render_type3_glyph_commands(
                            glyph,
                            &program,
                            &cmds[start..end],
                            run,
                            &white,
                            1.0,
                        );
                        renderer.tock(t, |s| &mut s.glyph_raster_ns);
                    },
                    |renderer, region| renderer.paint_tiling_plan_in_region(tiling, steps, region),
                );
            };
            for (i, cmd) in cmds.iter().enumerate() {
                match cmd {
                    RenderCommand::PushClip { path, rule } => {
                        flush_inherited(self, seg_start, i);
                        let page_path = Self::type3_path_to_page(path, &glyph_to_page);
                        self.push_clip(&page_path, rule);
                        glyph_clip_depth += 1;
                        seg_start = i + 1;
                    }
                    RenderCommand::PushClipStroke { path, style } => {
                        flush_inherited(self, seg_start, i);
                        self.push_transformed_clip_stroke(path, style, Some(&glyph_to_page));
                        glyph_clip_depth += 1;
                        seg_start = i + 1;
                    }
                    RenderCommand::PopClip => {
                        flush_inherited(self, seg_start, i);
                        if glyph_clip_depth > 0 {
                            self.pop_clip();
                            glyph_clip_depth -= 1;
                        }
                        seg_start = i + 1;
                    }
                    RenderCommand::PushBlendGroup {
                        blend_mode,
                        isolated,
                        knockout,
                        alpha,
                        mask,
                        ..
                    } => {
                        flush_inherited(self, seg_start, i);
                        let page_mask = mask.as_ref().map(|m| {
                            m.transform_with_images(
                                &glyph_to_page,
                                &resolve_glyph_img,
                                &transform_mask_stroke,
                            )
                        });
                        self.push_blend_group(
                            *blend_mode,
                            *isolated,
                            *knockout,
                            *alpha,
                            page_mask.as_ref(),
                        );
                        glyph_blend_depth += 1;
                        seg_start = i + 1;
                    }
                    RenderCommand::PopBlendGroup => {
                        flush_inherited(self, seg_start, i);
                        if glyph_blend_depth > 0 {
                            self.pop_blend_group();
                            glyph_blend_depth -= 1;
                        }
                        seg_start = i + 1;
                    }
                    _ if Self::is_type3_explicit_colored(cmd) => {
                        flush_inherited(self, seg_start, i);
                        let t = self.tick();
                        self.render_type3_glyph_commands(
                            glyph,
                            &program,
                            &cmds[i..=i],
                            run,
                            &white,
                            opacity,
                        );
                        self.tock(t, |s| &mut s.glyph_raster_ns);
                        seg_start = i + 1;
                    }
                    _ => {}
                }
            }
            flush_inherited(self, seg_start, cmds.len());
            while glyph_blend_depth > 0 {
                self.pop_blend_group();
                glyph_blend_depth -= 1;
            }
            while glyph_clip_depth > 0 {
                self.pop_clip();
                glyph_clip_depth -= 1;
            }
        }
    }

    fn render_type3_glyph_commands(
        &mut self,
        glyph: &PositionedGlyph,
        program: &Type3Glyph,
        commands: &[RenderCommand],
        run: &GlyphRun,
        paint: &tiny_skia::Paint<'_>,
        alpha_override: f32,
    ) {
        let tm = &run.transform;
        let font_size = run.font_size;
        let h_scale = run.h_scale;
        let font_matrix = program.font_matrix;
        let glyph_images = &program.images;
        let resolve_glyph_img = |id: ImageId| program.inline_images.get(&id).cloned();
        let device_scale = self.scale.max(self.scale_y);
        let page_bounds = self.current_page_bounds();
        let transform_mask_stroke =
            |path: &Path, style: &StrokeStyle, m: &zpdf_core::Matrix, clip: Option<Rect>| {
                transform_stroke_to_page(path, style, m, clip, page_bounds, device_scale)
            };
        let glyph_to_page = Self::type3_glyph_to_page(tm, glyph, font_size, h_scale, &font_matrix);
        let mut glyph_clip_depth = 0usize;
        let mut glyph_blend_depth = 0usize;

        for cmd in commands {
            match cmd {
                RenderCommand::PushClip { path, rule } => {
                    let page_path = Self::type3_path_to_page(path, &glyph_to_page);
                    self.push_clip(&page_path, rule);
                    glyph_clip_depth += 1;
                }
                RenderCommand::PushClipStroke { path, style } => {
                    self.push_transformed_clip_stroke(path, style, Some(&glyph_to_page));
                    glyph_clip_depth += 1;
                }
                RenderCommand::PopClip => {
                    if glyph_clip_depth > 0 {
                        self.pop_clip();
                        glyph_clip_depth -= 1;
                    }
                }
                RenderCommand::PushBlendGroup {
                    blend_mode,
                    isolated,
                    knockout,
                    alpha,
                    mask,
                    ..
                } => {
                    let page_mask = mask.as_ref().map(|m| {
                        m.transform_with_images(
                            &glyph_to_page,
                            &resolve_glyph_img,
                            &transform_mask_stroke,
                        )
                    });
                    self.push_blend_group(
                        *blend_mode,
                        *isolated,
                        *knockout,
                        *alpha,
                        page_mask.as_ref(),
                    );
                    glyph_blend_depth += 1;
                }
                RenderCommand::PopBlendGroup => {
                    if glyph_blend_depth > 0 {
                        self.pop_blend_group();
                        glyph_blend_depth -= 1;
                    }
                }
                RenderCommand::FillPath {
                    path,
                    rule,
                    paint: cmd_paint,
                    alpha,
                    ..
                } => {
                    let cmd_alpha = if alpha.is_finite() {
                        alpha.clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    if cmd_alpha <= 0.0 {
                        continue;
                    }
                    let explicit_paint;
                    let draw_paint = match cmd_paint {
                        Paint::Solid(c) => {
                            explicit_paint = Self::color_to_paint(c, alpha_override * cmd_alpha);
                            &explicit_paint
                        }
                        Paint::Inherited if cmd_alpha < 1.0 => {
                            let mut p = paint.clone();
                            p.shader.apply_opacity(cmd_alpha);
                            explicit_paint = p;
                            &explicit_paint
                        }
                        Paint::Inherited => paint,
                        _ => continue,
                    };
                    if let Some(skia_path) = self.build_type3_transformed_path(
                        path,
                        &font_matrix,
                        font_size,
                        h_scale,
                        tm,
                        (glyph.x, glyph.y),
                    ) {
                        if self.fill_path_with_threshold(
                            &skia_path,
                            draw_paint,
                            Self::fill_rule_to_skia(rule),
                        ) {
                            self.mark_painted(skia_path.bounds(), 1.0);
                        }
                    }
                }
                RenderCommand::StrokePath {
                    path,
                    style,
                    paint: cmd_paint,
                    alpha,
                    ..
                } => {
                    let cmd_alpha = if alpha.is_finite() {
                        alpha.clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    if cmd_alpha <= 0.0 {
                        continue;
                    }
                    let explicit_paint;
                    let draw_paint = match cmd_paint {
                        Paint::Solid(c) => {
                            explicit_paint = Self::color_to_paint(c, alpha_override * cmd_alpha);
                            &explicit_paint
                        }
                        Paint::Inherited if cmd_alpha < 1.0 => {
                            let mut p = paint.clone();
                            p.shader.apply_opacity(cmd_alpha);
                            explicit_paint = p;
                            &explicit_paint
                        }
                        Paint::Inherited => paint,
                        _ => continue,
                    };
                    match self.transformed_stroke_geometry(path, style, Some(&glyph_to_page)) {
                        Some(StrokeGeometry::Empty) | None => {}
                        Some(StrokeGeometry::Outline(skia_path)) => {
                            if self.fill_path_with_threshold(
                                &skia_path,
                                draw_paint,
                                tiny_skia::FillRule::Winding,
                            ) {
                                self.mark_painted(skia_path.bounds(), 1.0);
                            }
                        }
                        Some(StrokeGeometry::Hairline(skia_path)) => {
                            let mut hairline = Self::skia_stroke(style, 0.0, 0.5);
                            hairline.dash = None;
                            let grow = stroke_overshoot(hairline.width, hairline.miter_limit);
                            if self
                                .stroke_path_with_threshold(&skia_path, draw_paint, &hairline, grow)
                            {
                                self.mark_painted(skia_path.bounds(), grow);
                            }
                        }
                    }
                }
                RenderCommand::DrawImage(draw) => {
                    let img_to_page = glyph_to_page.concat(&draw.transform);
                    let draw = ImageDraw {
                        image_id: draw.image_id,
                        transform: img_to_page,
                        alpha: draw.alpha,
                        is_image_mask: draw.is_image_mask,
                        interpolate: draw.interpolate,
                    };
                    self.render_type3_image(glyph_images, &draw, paint, alpha_override);
                }
                _ => {}
            }
        }
        while glyph_blend_depth > 0 {
            self.pop_blend_group();
            glyph_blend_depth -= 1;
        }
        while glyph_clip_depth > 0 {
            self.pop_clip();
            glyph_clip_depth -= 1;
        }
    }

    fn render_type3_glyphs(
        &mut self,
        run: &GlyphRun,
        font: &zpdf_font::LoadedFont,
        paint: &tiny_skia::Paint<'_>,
        alpha_override: f32,
    ) {
        for glyph in &run.glyphs {
            // One run can hold many glyphs, each a whole content program, so
            // the page deadline is checked per glyph, not just per command.
            if self
                .deadline
                .is_some_and(|deadline| zpdf_core::time::Instant::now() >= deadline)
            {
                self.over_budget = true;
                tracing::warn!("render exceeded time budget inside a Type 3 run; truncating page");
                return;
            }
            let dest_bounds = self.type3_dest_bounds(run, glyph, font);
            let Some(program) = self.type3_glyph(run.font_id, font, glyph.glyph_id, dest_bounds)
            else {
                continue;
            };
            self.render_type3_glyph_commands(
                glyph,
                &program,
                &program.list.commands,
                run,
                paint,
                alpha_override,
            );
        }
    }

    fn type3_dest_bounds(
        &self,
        run: &GlyphRun,
        glyph: &zpdf_display_list::PositionedGlyph,
        font: &zpdf_font::LoadedFont,
    ) -> Option<Rect> {
        if font.type3_font_bbox().is_some() {
            return None;
        }
        let (_, fm) = font.type3_glyph_stream(glyph.glyph_id)?;
        let dest_page = match self.clip_bounds {
            Some(cb)
                if !cb.is_empty()
                    && self.scale.is_finite()
                    && self.scale_y.is_finite()
                    && self.scale > 0.0
                    && self.scale_y > 0.0 =>
            {
                let x0 =
                    self.rect_x0 as f64 + (self.dev_origin_x + cb.x0) as f64 / self.scale as f64;
                let x1 =
                    self.rect_x0 as f64 + (self.dev_origin_x + cb.x1) as f64 / self.scale as f64;
                let y1 =
                    self.rect_y1 as f64 - (self.dev_origin_y + cb.y0) as f64 / self.scale_y as f64;
                let y0 =
                    self.rect_y1 as f64 - (self.dev_origin_y + cb.y1) as f64 / self.scale_y as f64;
                (x0.is_finite() && y0.is_finite() && x1.is_finite() && y1.is_finite())
                    .then(|| Rect::new(x0, y0, x1, y1))
            }
            _ => self.current_page_bounds(),
        }?;
        let glyph_to_page = run
            .transform
            .concat(&zpdf_core::Matrix::translate(
                glyph.x as f64,
                glyph.y as f64,
            ))
            .concat(&zpdf_core::Matrix::scale(
                run.font_size as f64 * run.h_scale as f64,
                run.font_size as f64,
            ))
            .concat(&zpdf_core::Matrix::new(
                fm[0], fm[1], fm[2], fm[3], fm[4], fm[5],
            ));
        zpdf_content::interpreter::ContentInterpreter::inverse_map_rect(dest_page, &glyph_to_page)
    }

    /// The interpreted program of Type 3 glyph `glyph_id` of `font` (the font
    /// cache's `font_id`), interpreted once per page unless the glyph fell back
    /// to placement-dependent destination bounds.
    fn type3_glyph(
        &mut self,
        font_id: FontId,
        font: &zpdf_font::LoadedFont,
        glyph_id: u16,
        dest_bounds: Option<Rect>,
    ) -> Option<Arc<Type3Glyph>> {
        use zpdf_content::interpreter::ContentInterpreter;
        if let Some(glyph) = self.type3_glyphs.get(&(font_id, glyph_id)) {
            return glyph.clone();
        }
        let mut skip_cache = false;
        let glyph = font
            .type3_glyph_stream(glyph_id)
            .map(|(stream, font_matrix)| {
                let glyph_rect = zpdf_core::Rect::new(-1000.0, -1000.0, 1000.0, 1000.0);
                let mut images = ImageCache::new();
                let mut interp = ContentInterpreter::new(glyph_rect)
                    .for_type3_glyph()
                    .with_type3_resources(font.type3_resources())
                    .with_type3_glyph_bbox(font.type3_font_bbox())
                    .with_type3_fallback_bounds(dest_bounds)
                    .with_images(&mut images)
                    .with_limits(&self.parse_limits);
                if let Some(deadline) = self.deadline {
                    interp = interp.with_deadline(deadline);
                }
                let (list, stats) = interp.interpret_with_stats(stream);
                if stats.diagnostics.resource_limit_reached || stats.diagnostics.time_limit_reached
                {
                    images.mark_partial();
                }
                skip_cache = stats.type3_used_dest_bounds || images.is_partial();
                let inline_images = collect_type3_mask_inline_images(&list, &images);
                Arc::new(Type3Glyph {
                    list,
                    images,
                    inline_images,
                    font_matrix,
                })
            });
        if skip_cache {
            return glyph;
        }
        let (commands, image_bytes) = glyph.as_ref().map_or((1, 0), |g| {
            let inline_bytes: u64 = g
                .inline_images
                .values()
                .map(|img| img.data.len() as u64)
                .sum();
            (
                g.list.commands.len().max(1),
                g.images.bytes_used().saturating_add(inline_bytes),
            )
        });
        let total_commands = self.type3_glyph_commands.saturating_add(commands);
        let total_image_bytes = self.type3_glyph_image_bytes.saturating_add(image_bytes);
        if total_commands <= MAX_CACHED_TYPE3_COMMANDS
            && total_image_bytes <= MAX_CACHED_TYPE3_IMAGE_BYTES
        {
            self.type3_glyph_commands = total_commands;
            self.type3_glyph_image_bytes = total_image_bytes;
            self.type3_glyphs.insert((font_id, glyph_id), glyph.clone());
        }
        glyph
    }

    /// Type 3 glyphs in Beamer PDFs commonly use `/ImageMask true` inline
    /// images as glyph stencils. The nested interpreter decodes those images
    /// with its default black fill colour, so recolour their opaque samples
    /// with the text paint (or mask a tiling pattern shader through the
    /// stencil's alpha coverage) before compositing onto the page.
    fn render_type3_image(
        &mut self,
        image_cache: &ImageCache,
        draw: &ImageDraw,
        paint: &tiny_skia::Paint<'_>,
        alpha: f32,
    ) {
        let Some(source) = image_cache.get(draw.image_id) else {
            return;
        };
        let eff_alpha = alpha * draw.alpha;
        if !draw.is_image_mask {
            self.render_image_from_cache(image_cache, draw, eff_alpha, false);
            return;
        }

        match &paint.shader {
            tiny_skia::Shader::SolidColor(tint) => {
                let mut tinted = source.clone();
                let (pixels, _) = tinted.data.as_chunks_mut::<4>();
                for pixel in pixels {
                    let pixel_alpha = pixel[3];
                    if pixel_alpha == 0 {
                        continue;
                    }
                    // ImageCache pixels are premultiplied RGBA. Type 3 masks currently
                    // have binary alpha, but multiplying here also keeps this correct
                    // for anti-aliased mask decoders.
                    pixel[0] = (tint.red() * pixel_alpha as f32).round() as u8;
                    pixel[1] = (tint.green() * pixel_alpha as f32).round() as u8;
                    pixel[2] = (tint.blue() * pixel_alpha as f32).round() as u8;
                }

                let mut tinted_cache = ImageCache::new();
                let image_id = tinted_cache.insert(tinted);
                let draw = ImageDraw {
                    image_id,
                    transform: draw.transform,
                    alpha: draw.alpha,
                    is_image_mask: true,
                    interpolate: draw.interpolate,
                };
                self.render_image_from_cache(&tinted_cache, &draw, eff_alpha, false);
            }
            tiny_skia::Shader::Pattern(_) => {
                let Some(expected_len) = (source.width as usize)
                    .checked_mul(source.height as usize)
                    .and_then(|n| n.checked_mul(4))
                else {
                    return;
                };
                if source.width == 0 || source.height == 0 || source.data.len() != expected_len {
                    return;
                }
                let Some((pw, ph)) = self.pixmap.as_ref().map(|p| (p.width(), p.height())) else {
                    return;
                };
                let (w, h) = self
                    .image_filter_size(&draw.transform, source.width, source.height)
                    .unwrap_or((source.width, source.height));
                let (iw, ih) = (w as f32, h as f32);
                let transform = self.image_device_transform(&draw.transform, iw, ih);
                let Some(footprint) = tiny_skia::Rect::from_ltrb(0.0, 0.0, iw, ih)
                    .and_then(|unit_r| unit_r.transform(transform))
                else {
                    return;
                };
                let rx0 = (footprint.left().floor().max(0.0) as u32).min(pw);
                let ry0 = (footprint.top().floor().max(0.0) as u32).min(ph);
                let rx1 = (footprint.right().ceil().max(0.0) as u32).min(pw);
                let ry1 = (footprint.bottom().ceil().max(0.0) as u32).min(ph);
                if rx1 <= rx0 || ry1 <= ry0 {
                    return;
                }
                let stencil_alpha = if draw.alpha.is_finite() {
                    draw.alpha.clamp(0.0, 1.0)
                } else {
                    0.0
                };
                if stencil_alpha <= 0.0 {
                    return;
                }
                let filtered;
                let data = if (w, h) == (source.width, source.height) {
                    &source.data
                } else {
                    filtered = zpdf_image::box_downscale_rgba(
                        &source.data,
                        source.width,
                        source.height,
                        w,
                        h,
                    );
                    &filtered
                };
                let Some(src) = tiny_skia::PixmapRef::from_bytes(data, w, h) else {
                    return;
                };
                let image = ImageSampler::new(src, transform, draw.interpolate);
                if let Some(threshold) = self.aliasing_threshold {
                    let mut ink = paint.clone();
                    ink.shader.apply_opacity(stencil_alpha);
                    if self.paint_thresholded(
                        CoverageSource::Stencil(image),
                        footprint,
                        1.0,
                        &ink,
                        threshold,
                    ) {
                        self.mark_painted(footprint, 1.0);
                    }
                    return;
                }
                self.render_type3_pattern_stencil_budgeted(
                    image,
                    footprint,
                    rx0,
                    ry0,
                    rx1,
                    ry1,
                    stencil_alpha,
                    paint,
                    MAX_COVERAGE_BAND_BYTES,
                );
            }
            _ => {}
        }
    }

    /// Rasterize a Type 3 bitmap stencil masked through a `Shader::Pattern`
    /// in horizontal/vertical bands sized to fit the remaining live surface
    /// budget (`MAX_BLEND_SURFACE_BYTES - self.blend_surface_bytes`) so a
    /// page-sized stencil on a large raster (e.g. 7,000 × 7,000) never exceeds
    /// the 512 MiB ceiling.
    #[allow(clippy::too_many_arguments)]
    fn render_type3_pattern_stencil_budgeted(
        &mut self,
        image: ImageSampler<'_>,
        footprint: tiny_skia::Rect,
        rx0: u32,
        ry0: u32,
        rx1: u32,
        ry1: u32,
        stencil_alpha: f32,
        paint: &tiny_skia::Paint<'_>,
        max_band_bytes: u64,
    ) {
        let Some((pw, _ph)) = self.pixmap.as_ref().map(|p| (p.width(), p.height())) else {
            return;
        };
        let rw = rx1 - rx0;
        let rh = ry1 - ry0;
        if rw == 0 || rh == 0 {
            return;
        }
        let max_live_avail = MAX_BLEND_SURFACE_BYTES.saturating_sub(self.blend_surface_bytes);
        if max_live_avail < 8 {
            tracing::warn!("type3 stencil scratch exceeds live surface memory budget");
            return;
        }
        let band_budget = max_live_avail.min(max_band_bytes.max(8));
        let max_band_pixels = (band_budget / 8).max(1);
        let (band_w, band_h) = if (rw as u64) <= max_band_pixels {
            (rw, (max_band_pixels / rw as u64).clamp(1, rh as u64) as u32)
        } else {
            (max_band_pixels.min(rw as u64) as u32, 1)
        };

        let mut src_paint = paint.clone();
        src_paint.blend_mode = tiny_skia::BlendMode::Source;
        src_paint.anti_alias = false;
        let pw_usize = pw as usize;

        let mut mask_pix: Option<tiny_skia::Pixmap> = None;
        let mut pat_pix: Option<tiny_skia::Pixmap> = None;
        let mut live_bytes: u64 = 0;
        let mut any_painted = false;

        'bands: for by0 in (ry0..ry1).step_by(band_h as usize) {
            let by1 = (by0 + band_h).min(ry1);
            let cur_h = by1 - by0;
            for bx0 in (rx0..rx1).step_by(band_w as usize) {
                if self.over_budget {
                    break 'bands;
                }
                let bx1 = (bx0 + band_w).min(rx1);
                let cur_w = bx1 - bx0;

                let dims_match = mask_pix
                    .as_ref()
                    .is_some_and(|p| p.width() == cur_w && p.height() == cur_h)
                    && pat_pix
                        .as_ref()
                        .is_some_and(|p| p.width() == cur_w && p.height() == cur_h);
                if dims_match {
                    if let Some(ref mut mp) = mask_pix {
                        mp.data_mut().fill(0);
                    }
                    if let Some(ref mut pp) = pat_pix {
                        pp.data_mut().fill(0);
                    }
                } else {
                    mask_pix = None;
                    pat_pix = None;
                    self.blend_surface_bytes = self.blend_surface_bytes.saturating_sub(live_bytes);
                    live_bytes = 0;
                    let pair_bytes = cur_w as u64 * cur_h as u64 * 8;
                    if !self.surface_room(pair_bytes) {
                        tracing::warn!("type3 stencil band exceeds live surface memory budget");
                        break 'bands;
                    }
                    let Some(mp) = tiny_skia::Pixmap::new(cur_w, cur_h) else {
                        break 'bands;
                    };
                    let Some(pp) = tiny_skia::Pixmap::new(cur_w, cur_h) else {
                        break 'bands;
                    };
                    self.blend_surface_bytes = self.blend_surface_bytes.saturating_add(pair_bytes);
                    live_bytes = pair_bytes;
                    mask_pix = Some(mp);
                    pat_pix = Some(pp);
                }

                let (Some(ref mut mp), Some(ref mut pp)) = (mask_pix.as_mut(), pat_pix.as_mut())
                else {
                    break 'bands;
                };

                // Rasterize stencil coverage into `mp` shifted by (-bx0, -by0).
                // Note: `paint.shader` (Pattern) already carries `alpha_override`,
                // so only `draw.alpha` modulates the stencil here.
                let shift = tiny_skia::Transform::from_translate(-(bx0 as f32), -(by0 as f32));
                image.draw(mp, shift, stencil_alpha, None, false);

                // Sample the pattern shader across [bx0..bx1]×[by0..by1].
                if let Some(fill_rect) =
                    tiny_skia::Rect::from_ltrb(bx0 as f32, by0 as f32, bx1 as f32, by1 as f32)
                {
                    pp.fill_rect(fill_rect, &src_paint, shift, None);
                }

                // Modulate premultiplied pattern samples by stencil alpha (and active clip).
                let clip_ref = self.current_clip.as_ref();
                let clip_data = clip_ref.map(|m| m.data());
                let cw_usize = cur_w as usize;
                let (pat_px, _) = pp.data_mut().as_chunks_mut::<4>();
                let (mask_px, _) = mp.data().as_chunks::<4>();
                for y in 0..cur_h as usize {
                    let row_off = y * cw_usize;
                    let clip_row = (by0 as usize + y) * pw_usize + bx0 as usize;
                    for x in 0..cw_usize {
                        let i = row_off + x;
                        let mut cov = mask_px[i][3];
                        if let Some(cd) = clip_data {
                            cov = mul255(cov, cd[clip_row + x]);
                        }
                        if cov == 0 {
                            pat_px[i] = [0, 0, 0, 0];
                        } else if cov < 255 {
                            pat_px[i][0] = mul255(pat_px[i][0], cov);
                            pat_px[i][1] = mul255(pat_px[i][1], cov);
                            pat_px[i][2] = mul255(pat_px[i][2], cov);
                            pat_px[i][3] = mul255(pat_px[i][3], cov);
                        }
                    }
                }

                if let Some(pixmap) = self.pixmap.as_mut() {
                    pixmap.draw_pixmap(
                        bx0 as i32,
                        by0 as i32,
                        pp.as_ref(),
                        &tiny_skia::PixmapPaint {
                            opacity: 1.0,
                            blend_mode: paint.blend_mode,
                            quality: tiny_skia::FilterQuality::Nearest,
                        },
                        tiny_skia::Transform::identity(),
                        None,
                    );
                    any_painted = true;
                }
            }
        }

        drop(mask_pix);
        drop(pat_pix);
        self.blend_surface_bytes = self.blend_surface_bytes.saturating_sub(live_bytes);
        if any_painted {
            self.mark_painted(footprint, 1.0);
        }
    }

    /// Transform a Type3 glyph path through: FontMatrix → text position → CTM → pixels.
    #[allow(clippy::too_many_arguments)]
    fn build_type3_transformed_path(
        &self,
        path: &Path,
        font_matrix: &[f64; 6],
        font_size: f32,
        h_scale: f32,
        tm: &zpdf_core::Matrix,
        glyph_offset: (f32, f32),
    ) -> Option<tiny_skia::Path> {
        let mut pb = tiny_skia::PathBuilder::new();

        for elem in path {
            match elem {
                PathElement::MoveTo(p) => {
                    let (px, py) = self.type3_to_pixel(
                        p.x,
                        p.y,
                        font_matrix,
                        font_size,
                        h_scale,
                        tm,
                        glyph_offset,
                    );
                    pb.move_to(px, py);
                }
                PathElement::LineTo(p) => {
                    let (px, py) = self.type3_to_pixel(
                        p.x,
                        p.y,
                        font_matrix,
                        font_size,
                        h_scale,
                        tm,
                        glyph_offset,
                    );
                    pb.line_to(px, py);
                }
                PathElement::CurveTo(c1, c2, end) => {
                    let (x1, y1) = self.type3_to_pixel(
                        c1.x,
                        c1.y,
                        font_matrix,
                        font_size,
                        h_scale,
                        tm,
                        glyph_offset,
                    );
                    let (x2, y2) = self.type3_to_pixel(
                        c2.x,
                        c2.y,
                        font_matrix,
                        font_size,
                        h_scale,
                        tm,
                        glyph_offset,
                    );
                    let (x, y) = self.type3_to_pixel(
                        end.x,
                        end.y,
                        font_matrix,
                        font_size,
                        h_scale,
                        tm,
                        glyph_offset,
                    );
                    pb.cubic_to(x1, y1, x2, y2, x, y);
                }
                PathElement::Close => pb.close(),
            }
        }
        self.finish_within_limits(pb)
    }

    /// Transform a point from Type3 glyph space all the way to pixel space.
    #[allow(clippy::too_many_arguments)]
    fn type3_to_pixel(
        &self,
        gx: f64,
        gy: f64,
        font_matrix: &[f64; 6],
        font_size: f32,
        h_scale: f32,
        tm: &zpdf_core::Matrix,
        glyph_offset: (f32, f32),
    ) -> (f32, f32) {
        // Step 1: FontMatrix * glyph_coord → text space
        let tx = font_matrix[0] * gx + font_matrix[2] * gy + font_matrix[4];
        let ty = font_matrix[1] * gx + font_matrix[3] * gy + font_matrix[5];

        // Step 2: scale by font_size; the shape x also carries Th (Tz/100).
        let tx = tx * font_size as f64 * h_scale as f64;
        let ty = ty * font_size as f64;

        // Step 3: add glyph offset (text space, advance already incl. Th)
        let tx = tx + glyph_offset.0 as f64;
        let ty = ty + glyph_offset.1 as f64;

        // Step 4: apply text matrix (= CTM * Tm) to get page-space coords
        let page_x = tm.a * tx + tm.c * ty + tm.e;
        let page_y = tm.b * tx + tm.d * ty + tm.f;

        // Step 5: page space → pixel space. The CTM's orientation is ordinary
        // geometry; the one fixed page Y-flip then maps to device pixels.
        let px = (page_x as f32 - self.rect_x0) * self.scale - self.dev_origin_x as f32;
        let py = (self.rect_y1 - page_y as f32) * self.scale_y - self.dev_origin_y as f32;

        (px, py)
    }
}

impl<'a> Default for CpuRenderer<'a> {
    fn default() -> Self {
        Self::new()
    }
}

/// Build shared `Arc<InlineImage>` wrappers once per Type 3 glyph program for
/// every glyph-local `ImageId` referenced inside its soft masks so repeated
/// glyph placements share one decoded pixel buffer instead of cloning per draw.
/// Shared nested mask `Arc<DisplayList>` references already visited at an equal
/// or shallower depth are skipped to avoid redundant traversal of mask DAGs.
pub fn collect_type3_mask_inline_images(
    list: &DisplayList,
    images: &ImageCache,
) -> HashMap<ImageId, Arc<zpdf_display_list::InlineImage>> {
    fn visit(
        commands: &[RenderCommand],
        in_mask: bool,
        depth: u8,
        min_depth: &mut HashMap<*const DisplayList, u8>,
        ids: &mut std::collections::HashSet<ImageId>,
    ) {
        if depth > 8 {
            return;
        }
        for cmd in commands {
            match cmd {
                RenderCommand::DrawImage(draw) if in_mask => {
                    ids.insert(draw.image_id);
                }
                RenderCommand::PushBlendGroup { mask: Some(m), .. } => {
                    let next_depth = depth + 1;
                    let ptr = Arc::as_ptr(&m.commands);
                    if min_depth.get(&ptr).is_some_and(|&d| d <= next_depth) {
                        continue;
                    }
                    min_depth.insert(ptr, next_depth);
                    visit(&m.commands.commands, true, next_depth, min_depth, ids);
                }
                _ => {}
            }
        }
    }

    let mut ids = std::collections::HashSet::new();
    let mut min_depth = HashMap::new();
    visit(&list.commands, false, 0, &mut min_depth, &mut ids);
    let mut out = HashMap::with_capacity(ids.len());
    for id in ids {
        if let Some(img) = images.get(id) {
            out.insert(
                id,
                Arc::new(zpdf_display_list::InlineImage {
                    width: img.width,
                    height: img.height,
                    data: img.data.clone(),
                    has_alpha: img.has_alpha,
                    is_image_mask: img.is_image_mask,
                    premultiplied: img.premultiplied,
                }),
            );
        }
    }
    out
}

fn map_clip_bounds(r: Rect, matrix: &zpdf_core::Matrix) -> Option<Rect> {
    if r.width() == 0.0 || r.height() == 0.0 {
        return Some(Rect::new(0.0, 0.0, 0.0, 0.0));
    }
    let mut bounds = Rect::new(
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    );
    for x in [r.x0, r.x1] {
        for y in [r.y0, r.y1] {
            let p = Point::new(x, y).transform(matrix);
            if !p.x.is_finite() || !p.y.is_finite() {
                return None;
            }
            bounds.x0 = bounds.x0.min(p.x);
            bounds.y0 = bounds.y0.min(p.y);
            bounds.x1 = bounds.x1.max(p.x);
            bounds.y1 = bounds.y1.max(p.y);
        }
    }
    Some(bounds)
}

fn clip_segment_to_rect(a: Point, b: Point, r: Rect) -> Option<(f64, f64)> {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let mut t0 = 0.0f64;
    let mut t1 = 1.0f64;
    for (p, q) in [
        (-dx, a.x - r.x0),
        (dx, r.x1 - a.x),
        (-dy, a.y - r.y0),
        (dy, r.y1 - a.y),
    ] {
        if p == 0.0 {
            if q < 0.0 {
                return None;
            }
        } else {
            let t = q / p;
            if p < 0.0 {
                if t > t1 {
                    return None;
                }
                if t > t0 {
                    t0 = t;
                }
            } else {
                if t < t0 {
                    return None;
                }
                if t < t1 {
                    t1 = t;
                }
            }
        }
    }
    (t0 <= t1).then_some((t0, t1))
}

fn split_cubic_half(p0: Point, c1: Point, c2: Point, p3: Point) -> ([Point; 4], [Point; 4]) {
    let mid = |a: Point, b: Point| Point::new(0.5 * (a.x + b.x), 0.5 * (a.y + b.y));
    let m01 = mid(p0, c1);
    let m12 = mid(c1, c2);
    let m23 = mid(c2, p3);
    let m012 = mid(m01, m12);
    let m123 = mid(m12, m23);
    let m = mid(m012, m123);
    ([p0, m01, m012, m], [m, m123, m23, p3])
}

fn cubic_arc_length(p0: Point, c1: Point, c2: Point, p3: Point, tol: f64) -> Option<f64> {
    fn gl5(p0: Point, c1: Point, c2: Point, p3: Point) -> f64 {
        const T: [f64; 5] = [
            0.04691007703066802,
            0.23076534494715845,
            0.5,
            0.7692346550528415,
            0.9530899229693319,
        ];
        const W: [f64; 5] = [
            0.11846344252809454,
            0.23931433524968324,
            0.28444444444444444,
            0.23931433524968324,
            0.11846344252809454,
        ];
        let mut sum = 0.0;
        for (&t, &w) in T.iter().zip(W.iter()) {
            let u = 1.0 - t;
            let dx =
                3.0 * (u * u * (c1.x - p0.x) + 2.0 * u * t * (c2.x - c1.x) + t * t * (p3.x - c2.x));
            let dy =
                3.0 * (u * u * (c1.y - p0.y) + 2.0 * u * t * (c2.y - c1.y) + t * t * (p3.y - c2.y));
            sum += w * dx.hypot(dy);
        }
        sum
    }
    fn rec(
        p0: Point,
        c1: Point,
        c2: Point,
        p3: Point,
        tol: f64,
        depth: u8,
        budget: &mut usize,
    ) -> Option<f64> {
        let chord = (p3.x - p0.x).hypot(p3.y - p0.y);
        let poly = (c1.x - p0.x).hypot(c1.y - p0.y)
            + (c2.x - c1.x).hypot(c2.y - c1.y)
            + (p3.x - c2.x).hypot(p3.y - c2.y);
        if !poly.is_finite() {
            return None;
        }
        if poly - chord <= tol || depth >= 16 || *budget == 0 {
            return Some(gl5(p0, c1, c2, p3));
        }
        *budget -= 1;
        let (l, r) = split_cubic_half(p0, c1, c2, p3);
        let half_tol = tol * 0.5;
        Some(
            rec(l[0], l[1], l[2], l[3], half_tol, depth + 1, budget)?
                + rec(r[0], r[1], r[2], r[3], half_tol, depth + 1, budget)?,
        )
    }
    let mut budget = 1024usize;
    rec(p0, c1, c2, p3, tol.max(1e-9), 0, &mut budget)
}

/// Join a dashed closed subpath's final and initial open contours when both
/// meet at the subpath start corner `(0, 0)` so a dash straddling the closing
/// corner keeps its join instead of splitting into two end caps.
fn join_dashed_closing_contours_skia(dashed: &tiny_skia::Path) -> Option<tiny_skia::Path> {
    #[derive(Clone, Copy)]
    enum Seg {
        Line(tiny_skia::Point),
        Quad(tiny_skia::Point, tiny_skia::Point),
        Cubic(tiny_skia::Point, tiny_skia::Point, tiny_skia::Point),
    }
    struct Contour {
        start: tiny_skia::Point,
        end: tiny_skia::Point,
        segs: Vec<Seg>,
        closed: bool,
    }
    let mut contours: Vec<Contour> = Vec::new();
    let mut cur: Option<Contour> = None;
    for seg in dashed.segments() {
        match seg {
            tiny_skia::PathSegment::MoveTo(p) => {
                if let Some(c) = cur.take() {
                    if !c.segs.is_empty() || c.closed {
                        contours.push(c);
                    }
                }
                cur = Some(Contour {
                    start: p,
                    end: p,
                    segs: Vec::new(),
                    closed: false,
                });
            }
            tiny_skia::PathSegment::LineTo(p) => {
                if let Some(ref mut c) = cur {
                    c.segs.push(Seg::Line(p));
                    c.end = p;
                }
            }
            tiny_skia::PathSegment::QuadTo(p1, p2) => {
                if let Some(ref mut c) = cur {
                    c.segs.push(Seg::Quad(p1, p2));
                    c.end = p2;
                }
            }
            tiny_skia::PathSegment::CubicTo(p1, p2, p3) => {
                if let Some(ref mut c) = cur {
                    c.segs.push(Seg::Cubic(p1, p2, p3));
                    c.end = p3;
                }
            }
            tiny_skia::PathSegment::Close => {
                if let Some(mut c) = cur.take() {
                    c.closed = true;
                    c.end = c.start;
                    contours.push(c);
                }
            }
        }
    }
    if let Some(c) = cur.take() {
        if !c.segs.is_empty() || c.closed {
            contours.push(c);
        }
    }
    if contours.len() < 2 {
        return None;
    }
    let tol = 1e-2f32;
    let at_origin = |p: tiny_skia::Point| p.x.abs() <= tol && p.y.abs() <= tol;
    let first = &contours[0];
    let last = contours.last()?;
    if first.closed || last.closed || !at_origin(first.start) || !at_origin(last.end) {
        return None;
    }
    let mut pb = tiny_skia::PathBuilder::new();
    let emit_segs = |pb: &mut tiny_skia::PathBuilder, segs: &[Seg]| {
        for &s in segs {
            match s {
                Seg::Line(p) => pb.line_to(p.x, p.y),
                Seg::Quad(p1, p2) => pb.quad_to(p1.x, p1.y, p2.x, p2.y),
                Seg::Cubic(p1, p2, p3) => pb.cubic_to(p1.x, p1.y, p2.x, p2.y, p3.x, p3.y),
            }
        }
    };
    pb.move_to(last.start.x, last.start.y);
    emit_segs(&mut pb, &last.segs);
    emit_segs(&mut pb, &first.segs);
    for c in &contours[1..contours.len() - 1] {
        pb.move_to(c.start.x, c.start.y);
        emit_segs(&mut pb, &c.segs);
        if c.closed {
            pb.close();
        }
    }
    pb.finish()
}

/// Map a local-space stroke (`StrokePath` or `PushClipStroke`) through `matrix`
/// into destination coordinates while preserving directional stroke widths,
/// elliptical caps/joins, and clipped dash patterns (carrying dash phase
/// through clipped-off spans) under nonuniform scales and shears.
pub fn transform_stroke_to_page(
    path: &Path,
    style: &StrokeStyle,
    matrix: &zpdf_core::Matrix,
    local_clip: Option<Rect>,
    page_rect: Option<Rect>,
    device_scale: f32,
) -> zpdf_display_list::TransformedStroke {
    transform_stroke_impl(
        path,
        style,
        matrix,
        local_clip,
        page_rect,
        device_scale,
        None,
    )
}

// Some(min_width) requests an explicit outline with a width floor measured
// in normalized pen coordinates, even when glyph placement cancels the pen.
fn transform_stroke_impl(
    path: &Path,
    style: &StrokeStyle,
    matrix: &zpdf_core::Matrix,
    local_clip: Option<Rect>,
    page_rect: Option<Rect>,
    device_scale: f32,
    min_width: Option<f32>,
) -> TransformedStroke {
    const MAX_NORM_COORD: f32 = 1e7;
    const MAX_DASH_REPEATS: f64 = 100_000.0;

    let fallback_stroked = || {
        zpdf_display_list::TransformedStroke::Stroked(
            path.map_points(|p| p.transform(matrix)),
            style.transformed(matrix),
        )
    };
    // Measure clipped prefixes and dash intervals in the same space. A glyph
    // placement can cancel the pen's anisotropy, but the Form clip is still
    // in the original glyph coordinates.
    let pen_path;
    let pen_to_page;
    let normalized = style.normalized_pen();
    let (path, style, matrix, local_clip) = if let Some(([a, b, c, d], ref pen_style)) = normalized
    {
        let Some(&origin) = path.points().first() else {
            return TransformedStroke::Empty;
        };
        let pen = zpdf_core::Matrix::new(a, b, c, d, origin.x, origin.y);
        let Some(inv) = pen.inverse() else {
            return fallback_stroked();
        };
        pen_to_page = matrix.concat(&pen);
        pen_path = path.map_points(|p| p.transform(&inv));
        let clip = local_clip.and_then(|r| map_clip_bounds(r, &inv));
        (&pen_path, pen_style, &pen_to_page, clip)
    } else {
        (path, style, matrix, local_clip)
    };

    let sx = matrix.a.hypot(matrix.b);
    let sy = matrix.c.hypot(matrix.d);
    let max_scale = CpuRenderer::max_linear_scale_2x2(matrix.a, matrix.b, matrix.c, matrix.d);
    if !sx.is_finite() || !sy.is_finite() || !max_scale.is_finite() || max_scale <= 1e-9 {
        return zpdf_display_list::TransformedStroke::Empty;
    }
    let dot = matrix.a * matrix.c + matrix.b * matrix.d;
    let is_uniform = (sx - sy).abs() <= 1e-5 * sx.max(sy).max(1.0) && dot.abs() <= 1e-5 * sx * sy;
    if min_width.is_none()
        && is_uniform
        && normalized.is_none()
        && !(style.width == 0.0 && style.dash.is_some())
    {
        return fallback_stroked();
    }

    #[derive(Clone, Copy)]
    enum UserSeg {
        Line(Point),
        Cubic(Point, Point, Point),
    }
    struct UserSubpath {
        start: Point,
        segments: Vec<UserSeg>,
        closed: bool,
    }
    struct ClippedRun {
        start: Point,
        segments: Vec<UserSeg>,
        start_phase_user: f64,
        starts_at_subpath_start: bool,
        ends_at_subpath_start: bool,
        closed: bool,
    }

    let mut subpaths: Vec<UserSubpath> = Vec::new();
    let mut cur_sp: Option<UserSubpath> = None;
    let mut after_close_start: Option<Point> = None;
    for elem in path {
        match elem {
            PathElement::MoveTo(p) => {
                if !p.x.is_finite() || !p.y.is_finite() {
                    return zpdf_display_list::TransformedStroke::Empty;
                }
                if let Some(sp) = cur_sp.take() {
                    if !sp.segments.is_empty() || sp.closed {
                        subpaths.push(sp);
                    }
                }
                cur_sp = Some(UserSubpath {
                    start: p,
                    segments: Vec::new(),
                    closed: false,
                });
                after_close_start = None;
            }
            PathElement::LineTo(p) => {
                if !p.x.is_finite() || !p.y.is_finite() {
                    return zpdf_display_list::TransformedStroke::Empty;
                }
                if cur_sp.is_none() {
                    if let Some(s) = after_close_start.take() {
                        cur_sp = Some(UserSubpath {
                            start: s,
                            segments: Vec::new(),
                            closed: false,
                        });
                    }
                }
                if let Some(ref mut sp) = cur_sp {
                    sp.segments.push(UserSeg::Line(p));
                }
            }
            PathElement::CurveTo(c1, c2, end) => {
                if ![c1.x, c1.y, c2.x, c2.y, end.x, end.y]
                    .iter()
                    .all(|v| v.is_finite())
                {
                    return zpdf_display_list::TransformedStroke::Empty;
                }
                if cur_sp.is_none() {
                    if let Some(s) = after_close_start.take() {
                        cur_sp = Some(UserSubpath {
                            start: s,
                            segments: Vec::new(),
                            closed: false,
                        });
                    }
                }
                if let Some(ref mut sp) = cur_sp {
                    sp.segments.push(UserSeg::Cubic(c1, c2, end));
                }
            }
            PathElement::Close => {
                if let Some(mut sp) = cur_sp.take() {
                    sp.closed = true;
                    after_close_start = Some(sp.start);
                    subpaths.push(sp);
                }
            }
        }
    }
    if let Some(sp) = cur_sp.take() {
        if !sp.segments.is_empty() || sp.closed {
            subpaths.push(sp);
        }
    }
    if subpaths.is_empty() {
        return zpdf_display_list::TransformedStroke::Empty;
    }

    let is_positive_width = style.width.is_finite() && style.width > 0.0;
    let width = style.width.max(min_width.unwrap_or(0.0));
    let dash_user = style
        .dash
        .as_ref()
        .filter(|d| {
            !d.array.is_empty()
                && d.phase.is_finite()
                && d.array.iter().all(|v| v.is_finite() && *v >= 0.0)
                && d.array.iter().any(|&v| v > 0.0)
        })
        .map(|d| {
            let mut arr: Vec<f64> = d.array.iter().map(|&v| v as f64).collect();
            if arr.len() % 2 == 1 {
                let len = arr.len();
                arr.reserve(len);
                for i in 0..len {
                    arr.push(arr[i]);
                }
            }
            let period_user: f64 = arr.iter().sum();
            let phase_user = if period_user.is_finite() && period_user > 0.0 {
                (d.phase as f64).rem_euclid(period_user)
            } else {
                0.0
            };
            (arr, period_user, phase_user)
        });

    let mut norm_scale = max_scale;
    if let Some((ref array, period_user, _)) = dash_user {
        // Zero-length on-runs have no ink with butt caps. Do not turn them
        // into a solid stroke or a nonempty clip when the budget runs out.
        if style.cap == LineCap::Butt && array.iter().step_by(2).all(|&v| v == 0.0) {
            return TransformedStroke::Empty;
        }
        if period_user.is_finite() && period_user > 0.0 && period_user * norm_scale < 1e-2 {
            let max_for_width = if is_positive_width {
                (MAX_NORM_COORD as f64) / (width as f64).max(1e-12)
            } else {
                MAX_NORM_COORD as f64
            };
            let boosted = (1.0 / period_user).min(max_for_width);
            if boosted.is_finite() && boosted > norm_scale {
                norm_scale = boosted;
            }
        }
    }
    if is_positive_width {
        let w_norm = (width as f64 * norm_scale) as f32;
        if !w_norm.is_finite() || w_norm <= 0.0 || w_norm > MAX_NORM_COORD {
            return fallback_stroked();
        }
    }
    let dash_spec = match dash_user {
        Some((user_array, period_user, phase_user)) => {
            if !period_user.is_finite() || period_user <= 0.0 {
                return fallback_stroked();
            }
            let norm_array: Vec<f32> = user_array
                .iter()
                .map(|&v| (v * norm_scale) as f32)
                .collect();
            let period_norm: f64 = norm_array.iter().map(|&v| v as f64).sum();
            if !period_norm.is_finite()
                || period_norm <= 1e-4
                || !norm_array.iter().all(|v| v.is_finite())
            {
                return fallback_stroked();
            }
            Some((norm_array, period_norm, period_user, phase_user))
        }
        None => None,
    };

    let dev = if device_scale.is_finite() && device_scale > 0.0 {
        device_scale
    } else {
        1.0
    };
    let res_scale = ((max_scale / norm_scale) as f32 * dev).clamp(1.0, 1024.0);
    let inv_norm = 1.0 / norm_scale;
    if !inv_norm.is_finite() {
        return fallback_stroked();
    }
    let mut glyph_stroke =
        CpuRenderer::skia_stroke(style, norm_scale as f32, (width as f64 * norm_scale) as f32);
    glyph_stroke.dash = None;
    let make_post = |origin: Point| -> zpdf_core::Matrix {
        zpdf_core::Matrix::new(
            matrix.a * inv_norm,
            matrix.b * inv_norm,
            matrix.c * inv_norm,
            matrix.d * inv_norm,
            matrix.a * origin.x + matrix.c * origin.y + matrix.e,
            matrix.b * origin.x + matrix.d * origin.y + matrix.f,
        )
    };
    let to_norm = |p: Point, origin: Point| -> Option<(f32, f32)> {
        let nx = ((p.x - origin.x) * norm_scale) as f32;
        let ny = ((p.y - origin.y) * norm_scale) as f32;
        if !nx.is_finite()
            || !ny.is_finite()
            || nx.abs() > MAX_NORM_COORD
            || ny.abs() > MAX_NORM_COORD
        {
            return None;
        }
        Some((nx, ny))
    };
    let build_skia_path = |origin: Point,
                           start: Point,
                           segs: &[UserSeg],
                           closed: bool|
     -> Result<Option<tiny_skia::Path>, ()> {
        let Some((sx0, sy0)) = to_norm(start, origin) else {
            return Err(());
        };
        let mut pb = tiny_skia::PathBuilder::new();
        pb.move_to(sx0, sy0);
        for &seg in segs {
            match seg {
                UserSeg::Line(p) => {
                    let Some((nx, ny)) = to_norm(p, origin) else {
                        return Err(());
                    };
                    pb.line_to(nx, ny);
                }
                UserSeg::Cubic(c1, c2, end) => {
                    let (Some((x1, y1)), Some((x2, y2)), Some((xe, ye))) = (
                        to_norm(c1, origin),
                        to_norm(c2, origin),
                        to_norm(end, origin),
                    ) else {
                        return Err(());
                    };
                    pb.cubic_to(x1, y1, x2, y2, xe, ye);
                }
            }
        }
        if closed {
            pb.close();
        }
        Ok(pb.finish())
    };
    let make_skia_dash = |phase_user: f64| -> Option<tiny_skia::StrokeDash> {
        let (ref norm_array, period_norm, _, _) = dash_spec.as_ref()?;
        let mut phase = (phase_user * norm_scale).rem_euclid(*period_norm) as f32;
        if !phase.is_finite() || phase >= *period_norm as f32 {
            phase = 0.0;
        }
        tiny_skia::StrokeDash::new(norm_array.clone(), phase)
    };
    let emit_norm_path = |src: &tiny_skia::Path, origin: Point, out: &mut Path| {
        let post = make_post(origin);
        if is_positive_width {
            if let Some(stroked) = src.stroke(&glyph_stroke, res_scale) {
                append_skia_path_transformed(&stroked, &post, out);
            }
        } else {
            append_skia_path_transformed(src, &post, out);
        }
    };

    // Visible local-space window combining active local clip (e.g. mask Form
    // /BBox) and inverse-mapped page rect, padded for stroke half-width & joins.
    let reach = match style.join {
        LineJoin::Miter => style.miter_limit.clamp(1.0, 100.0) as f64,
        _ => std::f64::consts::SQRT_2,
    };
    let width_local = if is_positive_width {
        width as f64
    } else {
        1.0 / max_scale.max(1e-9)
    };
    let pad_local = width_local * 0.5 * reach.max(std::f64::consts::SQRT_2) + 2.0 / max_scale;
    let vis_local: Option<Rect> = {
        let page_local = page_rect.and_then(|pr| {
            let inv = matrix.inverse()?;
            let pr = pr.normalize();
            let page_pad =
                width_local * max_scale * 0.5 * reach.max(std::f64::consts::SQRT_2) + 2.0;
            let padded = Rect::new(
                pr.x0 - page_pad,
                pr.y0 - page_pad,
                pr.x1 + page_pad,
                pr.y1 + page_pad,
            );
            map_clip_bounds(padded, &inv)
        });
        let clip_local = local_clip.map(|c| {
            let c = c.normalize();
            if c.x1 <= c.x0 || c.y1 <= c.y0 {
                Rect::new(0.0, 0.0, 0.0, 0.0)
            } else {
                Rect::new(
                    c.x0 - pad_local,
                    c.y0 - pad_local,
                    c.x1 + pad_local,
                    c.y1 + pad_local,
                )
            }
        });
        match (clip_local, page_local) {
            (Some(a), Some(b)) => {
                if a.x1 <= a.x0 || a.y1 <= a.y0 {
                    return zpdf_display_list::TransformedStroke::Empty;
                }
                let x0 = a.x0.max(b.x0);
                let y0 = a.y0.max(b.y0);
                let x1 = a.x1.min(b.x1);
                let y1 = a.y1.min(b.y1);
                if x1 <= x0 || y1 <= y0 {
                    return zpdf_display_list::TransformedStroke::Empty;
                }
                Some(Rect::new(x0, y0, x1, y1))
            }
            (Some(a), None) => {
                if a.x1 <= a.x0 || a.y1 <= a.y0 {
                    return zpdf_display_list::TransformedStroke::Empty;
                }
                Some(a)
            }
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    };

    let mut out = Path::new();
    let mut cumulative_dashes = 0.0f64;
    // Count each on/off pair in a period, including odd arrays doubled above.
    let max_repeats =
        MAX_DASH_REPEATS / dash_spec.as_ref().map_or(1, |(array, ..)| array.len() / 2) as f64;

    for sp in &subpaths {
        let mut pb = tiny_skia::PathBuilder::new();
        pb.move_to(0.0, 0.0);
        let mut cur = sp.start;
        let mut upper_len = 0.0f64;
        let mut exceeded_norm = false;
        for &seg in &sp.segments {
            match seg {
                UserSeg::Line(p) => {
                    let Some((nx, ny)) = to_norm(p, sp.start) else {
                        exceeded_norm = true;
                        break;
                    };
                    upper_len += (p.x - cur.x).hypot(p.y - cur.y);
                    pb.line_to(nx, ny);
                    cur = p;
                }
                UserSeg::Cubic(c1, c2, end) => {
                    let (Some((x1, y1)), Some((x2, y2)), Some((xe, ye))) = (
                        to_norm(c1, sp.start),
                        to_norm(c2, sp.start),
                        to_norm(end, sp.start),
                    ) else {
                        exceeded_norm = true;
                        break;
                    };
                    upper_len += (c1.x - cur.x).hypot(c1.y - cur.y)
                        + (c2.x - c1.x).hypot(c2.y - c1.y)
                        + (end.x - c2.x).hypot(end.y - c2.y);
                    pb.cubic_to(x1, y1, x2, y2, xe, ye);
                    cur = end;
                }
            }
        }
        if !exceeded_norm && sp.closed {
            upper_len += (sp.start.x - cur.x).hypot(sp.start.y - cur.y);
            pb.close();
        }
        let sp_dashes = dash_spec
            .as_ref()
            .map(|&(_, _, pu, _)| upper_len / pu)
            .unwrap_or(0.0);
        let fits_fast = !exceeded_norm
            && upper_len.is_finite()
            && (dash_spec.is_none()
                || (sp_dashes.is_finite() && cumulative_dashes + sp_dashes <= max_repeats));
        // Even a handful of very long dashes can exceed device-coordinate
        // limits. Keep the fast path for centerlines inside the padded view.
        let crosses_view = || {
            vis_local.is_some_and(|r| {
                let outside = |p: Point| p.x < r.x0 || p.x > r.x1 || p.y < r.y0 || p.y > r.y1;
                outside(sp.start)
                    || sp.segments.iter().any(|seg| match *seg {
                        UserSeg::Line(p) => outside(p),
                        UserSeg::Cubic(a, b, p) => outside(a) || outside(b) || outside(p),
                    })
            })
        };
        let try_clip =
            !fits_fast || (dash_spec.is_some() && (sp_dashes > 1024.0 || crosses_view()));

        let vis_for_sp = if try_clip {
            match vis_local {
                Some(r) => Some(r),
                None if fits_fast
                    || (!is_positive_width && !exceeded_norm && upper_len.is_finite()) =>
                {
                    None
                }
                None => return fallback_stroked(),
            }
        } else {
            None
        };

        let Some(vis_rect) = vis_for_sp else {
            cumulative_dashes += sp_dashes;
            let Some(norm_path) = pb.finish() else {
                continue;
            };
            if !fits_fast {
                // No viewport was supplied. Keep this hairline at input
                // complexity once the dash budget has been exhausted.
                emit_norm_path(&norm_path, sp.start, &mut out);
            } else if let Some((_, _, _, phase_user)) = dash_spec {
                let Some(skia_dash) = make_skia_dash(phase_user) else {
                    return fallback_stroked();
                };
                let Some(dashed) = norm_path.dash(&skia_dash, res_scale) else {
                    continue;
                };
                emit_norm_path(&dashed, sp.start, &mut out);
            } else {
                emit_norm_path(&norm_path, sp.start, &mut out);
            }
            continue;
        };

        // Whole-subpath convex-hull culling.
        let (mut bx0, mut by0, mut bx1, mut by1) = (sp.start.x, sp.start.y, sp.start.x, sp.start.y);
        for &seg in &sp.segments {
            match seg {
                UserSeg::Line(p) => {
                    bx0 = bx0.min(p.x);
                    by0 = by0.min(p.y);
                    bx1 = bx1.max(p.x);
                    by1 = by1.max(p.y);
                }
                UserSeg::Cubic(c1, c2, end) => {
                    for p in [c1, c2, end] {
                        bx0 = bx0.min(p.x);
                        by0 = by0.min(p.y);
                        bx1 = bx1.max(p.x);
                        by1 = by1.max(p.y);
                    }
                }
            }
        }
        if bx1 < vis_rect.x0 || bx0 > vis_rect.x1 || by1 < vis_rect.y0 || by0 > vis_rect.y1 {
            continue;
        }

        let period_user = dash_spec
            .as_ref()
            .map(|&(_, _, pu, _)| pu)
            .filter(|_| cumulative_dashes <= max_repeats);
        let initial_phase = dash_spec.as_ref().map(|&(_, _, _, ph)| ph).unwrap_or(0.0);
        let phase_tol = period_user.map_or(1.0, |p| (p * 1e-4).max(1e-9));

        struct ClipCtx {
            vis: Rect,
            period_user: Option<f64>,
            phase_tol: f64,
            phase: f64,
            visible_dashes: f64,
            any_clipped: bool,
            at_subpath_start: bool,
            active_run: Option<ClippedRun>,
            visible_runs: Vec<ClippedRun>,
        }
        impl ClipCtx {
            fn push_line(&mut self, a: Point, b: Point) -> Result<(), ()> {
                let seg_len = (b.x - a.x).hypot(b.y - a.y);
                if !seg_len.is_finite() {
                    return Err(());
                }
                if let Some((t0, t1)) = clip_segment_to_rect(a, b, self.vis) {
                    if t0 > 0.0 || t1 < 1.0 {
                        self.any_clipped = true;
                    }
                    let p0 = Point::new(a.x + t0 * (b.x - a.x), a.y + t0 * (b.y - a.y));
                    let p1 = Point::new(a.x + t1 * (b.x - a.x), a.y + t1 * (b.y - a.y));
                    if let Some(pu) = self.period_user {
                        self.visible_dashes += ((t1 - t0) * seg_len) / pu;
                    }
                    if t0 > 0.0 || self.active_run.is_none() {
                        if let Some(prev) = self.active_run.take() {
                            self.visible_runs.push(prev);
                        }
                        let start_phase = match self.period_user {
                            Some(pu) => (self.phase + t0 * seg_len).rem_euclid(pu),
                            None => 0.0,
                        };
                        self.active_run = Some(ClippedRun {
                            start: p0,
                            segments: vec![UserSeg::Line(p1)],
                            start_phase_user: start_phase,
                            starts_at_subpath_start: self.at_subpath_start && t0 == 0.0,
                            ends_at_subpath_start: false,
                            closed: false,
                        });
                    } else if let Some(ref mut run) = self.active_run {
                        run.segments.push(UserSeg::Line(p1));
                    }
                    if t1 < 1.0 {
                        if let Some(prev) = self.active_run.take() {
                            self.visible_runs.push(prev);
                        }
                    }
                } else {
                    self.any_clipped = true;
                    if let Some(prev) = self.active_run.take() {
                        self.visible_runs.push(prev);
                    }
                }
                self.at_subpath_start = false;
                if let Some(pu) = self.period_user {
                    self.phase = (self.phase + seg_len).rem_euclid(pu);
                }
                Ok(())
            }

            fn push_cubic(
                &mut self,
                p0: Point,
                c1: Point,
                c2: Point,
                p3: Point,
                depth: u8,
                nodes_left: &mut usize,
            ) -> Result<(), ()> {
                let min_x = p0.x.min(c1.x).min(c2.x).min(p3.x);
                let max_x = p0.x.max(c1.x).max(c2.x).max(p3.x);
                let min_y = p0.y.min(c1.y).min(c2.y).min(p3.y);
                let max_y = p0.y.max(c1.y).max(c2.y).max(p3.y);
                if max_x < self.vis.x0
                    || min_x > self.vis.x1
                    || max_y < self.vis.y0
                    || min_y > self.vis.y1
                {
                    self.any_clipped = true;
                    if let Some(prev) = self.active_run.take() {
                        self.visible_runs.push(prev);
                    }
                    self.at_subpath_start = false;
                    if let Some(pu) = self.period_user {
                        let len = cubic_arc_length(p0, c1, c2, p3, self.phase_tol).ok_or(())?;
                        self.phase = (self.phase + len).rem_euclid(pu);
                    }
                    return Ok(());
                }
                if min_x >= self.vis.x0
                    && max_x <= self.vis.x1
                    && min_y >= self.vis.y0
                    && max_y <= self.vis.y1
                {
                    let len = if let Some(pu) = self.period_user {
                        let l = cubic_arc_length(p0, c1, c2, p3, self.phase_tol).ok_or(())?;
                        self.visible_dashes += l / pu;
                        Some((l, pu))
                    } else {
                        None
                    };
                    if let Some(ref mut run) = self.active_run {
                        run.segments.push(UserSeg::Cubic(c1, c2, p3));
                    } else {
                        self.active_run = Some(ClippedRun {
                            start: p0,
                            segments: vec![UserSeg::Cubic(c1, c2, p3)],
                            start_phase_user: self.phase,
                            starts_at_subpath_start: self.at_subpath_start,
                            ends_at_subpath_start: false,
                            closed: false,
                        });
                    }
                    self.at_subpath_start = false;
                    if let Some((l, pu)) = len {
                        self.phase = (self.phase + l).rem_euclid(pu);
                    }
                    return Ok(());
                }
                if depth < 20 && *nodes_left > 0 {
                    *nodes_left -= 1;
                    let (l, r) = split_cubic_half(p0, c1, c2, p3);
                    self.push_cubic(l[0], l[1], l[2], l[3], depth + 1, nodes_left)?;
                    self.push_cubic(r[0], r[1], r[2], r[3], depth + 1, nodes_left)
                } else {
                    self.push_line(p0, p3)
                }
            }
        }

        let mut ctx = ClipCtx {
            vis: vis_rect,
            period_user,
            phase_tol,
            phase: initial_phase,
            visible_dashes: 0.0,
            any_clipped: false,
            at_subpath_start: true,
            active_run: None,
            visible_runs: Vec::new(),
        };
        let mut cur_pt = sp.start;
        for &seg in &sp.segments {
            match seg {
                UserSeg::Line(p) => {
                    if ctx.push_line(cur_pt, p).is_err() {
                        return fallback_stroked();
                    }
                    cur_pt = p;
                }
                UserSeg::Cubic(c1, c2, end) => {
                    let mut nodes_left = 2048usize;
                    if ctx
                        .push_cubic(cur_pt, c1, c2, end, 0, &mut nodes_left)
                        .is_err()
                    {
                        return fallback_stroked();
                    }
                    cur_pt = end;
                }
            }
        }
        if sp.closed {
            let needs_closing = cur_pt.x != sp.start.x || cur_pt.y != sp.start.y;
            if needs_closing && ctx.push_line(cur_pt, sp.start).is_err() {
                return fallback_stroked();
            }
            if let Some(ref mut run) = ctx.active_run {
                if !ctx.any_clipped && run.starts_at_subpath_start {
                    run.closed = true;
                } else {
                    run.ends_at_subpath_start = true;
                }
            }
        }
        if let Some(last) = ctx.active_run.take() {
            ctx.visible_runs.push(last);
        }

        // Charge only visible runs. Never discard earlier hairlines or skip
        // their clip when the next subpath would exceed the expansion budget.
        cumulative_dashes += ctx.visible_dashes;
        if !cumulative_dashes.is_finite() || (is_positive_width && cumulative_dashes > max_repeats)
        {
            return fallback_stroked();
        }
        let dash_runs = dash_spec.is_some() && cumulative_dashes <= max_repeats;

        // If a partially clipped closed contour ends at `sp.start` AND its first
        // run starts at `sp.start`, merge the tail run into the head run when
        // undashed or join the dashed contours around the corner so the closing
        // join stays intact.
        let mut runs = ctx.visible_runs;
        if sp.closed && runs.len() >= 2 && runs[0].starts_at_subpath_start {
            if let Some(tail) = runs.pop_if(|last| last.ends_at_subpath_start) {
                if !dash_runs {
                    let head = runs.remove(0);
                    let mut merged = tail.segments;
                    merged.extend(head.segments);
                    runs.insert(
                        0,
                        ClippedRun {
                            start: tail.start,
                            segments: merged,
                            start_phase_user: tail.start_phase_user,
                            starts_at_subpath_start: false,
                            ends_at_subpath_start: false,
                            closed: false,
                        },
                    );
                } else {
                    let head = runs.remove(0);
                    let Ok(Some(tail_sk)) =
                        build_skia_path(sp.start, tail.start, &tail.segments, false)
                    else {
                        return fallback_stroked();
                    };
                    let Ok(Some(head_sk)) =
                        build_skia_path(sp.start, head.start, &head.segments, false)
                    else {
                        return fallback_stroked();
                    };
                    let (Some(d_tail), Some(d_head)) = (
                        make_skia_dash(tail.start_phase_user),
                        make_skia_dash(head.start_phase_user),
                    ) else {
                        return fallback_stroked();
                    };
                    let dashed_tail = tail_sk.dash(&d_tail, res_scale);
                    let dashed_head = head_sk.dash(&d_head, res_scale);
                    match (dashed_head, dashed_tail) {
                        (Some(dh), Some(dt)) => {
                            let mut combined = tiny_skia::PathBuilder::new();
                            for src in [&dh, &dt] {
                                for s in src.segments() {
                                    match s {
                                        tiny_skia::PathSegment::MoveTo(p) => {
                                            combined.move_to(p.x, p.y)
                                        }
                                        tiny_skia::PathSegment::LineTo(p) => {
                                            combined.line_to(p.x, p.y)
                                        }
                                        tiny_skia::PathSegment::QuadTo(p1, p2) => {
                                            combined.quad_to(p1.x, p1.y, p2.x, p2.y)
                                        }
                                        tiny_skia::PathSegment::CubicTo(p1, p2, p3) => {
                                            combined.cubic_to(p1.x, p1.y, p2.x, p2.y, p3.x, p3.y)
                                        }
                                        tiny_skia::PathSegment::Close => combined.close(),
                                    }
                                }
                            }
                            if let Some(merged_sk) = combined.finish() {
                                let joined = join_dashed_closing_contours_skia(&merged_sk);
                                emit_norm_path(
                                    joined.as_ref().unwrap_or(&merged_sk),
                                    sp.start,
                                    &mut out,
                                );
                            }
                        }
                        (Some(dh), None) => emit_norm_path(&dh, sp.start, &mut out),
                        (None, Some(dt)) => emit_norm_path(&dt, sp.start, &mut out),
                        (None, None) => {}
                    }
                }
            }
        }

        for run in &runs {
            if !dash_runs && !is_positive_width {
                // Map directly in f64. The normalization used to distinguish
                // tiny dash intervals can itself exceed tiny-skia's limits.
                out.move_to(run.start.transform(matrix));
                for &seg in &run.segments {
                    match seg {
                        UserSeg::Line(p) => out.line_to(p.transform(matrix)),
                        UserSeg::Cubic(a, b, p) => out.curve_to(
                            a.transform(matrix),
                            b.transform(matrix),
                            p.transform(matrix),
                        ),
                    }
                }
                if run.closed {
                    out.close();
                }
                continue;
            }
            let Ok(maybe_sk) = build_skia_path(run.start, run.start, &run.segments, run.closed)
            else {
                return fallback_stroked();
            };
            let Some(sk) = maybe_sk else {
                continue;
            };
            if dash_runs {
                let Some(skia_dash) = make_skia_dash(run.start_phase_user) else {
                    return fallback_stroked();
                };
                let Some(dashed) = sk.dash(&skia_dash, res_scale) else {
                    continue;
                };
                let joined = if run.closed {
                    join_dashed_closing_contours_skia(&dashed)
                } else {
                    None
                };
                emit_norm_path(joined.as_ref().unwrap_or(&dashed), run.start, &mut out);
            } else {
                emit_norm_path(&sk, run.start, &mut out);
            }
        }
    }

    if out.is_empty() {
        return zpdf_display_list::TransformedStroke::Empty;
    }
    if is_positive_width {
        zpdf_display_list::TransformedStroke::Filled(out)
    } else {
        zpdf_display_list::TransformedStroke::Stroked(
            out,
            StrokeStyle {
                width: 0.0,
                cap: style.cap,
                join: style.join,
                miter_limit: style.miter_limit,
                dash: None,
                transform: None,
            },
        )
    }
}

fn append_skia_path_transformed(src: &tiny_skia::Path, ctm: &zpdf_core::Matrix, out: &mut Path) {
    let mut cur = zpdf_core::Point::new(0.0, 0.0);
    for seg in src.segments() {
        match seg {
            tiny_skia::PathSegment::MoveTo(p) => {
                cur = zpdf_core::Point::new(p.x as f64, p.y as f64);
                out.move_to(cur.transform(ctm));
            }
            tiny_skia::PathSegment::LineTo(p) => {
                cur = zpdf_core::Point::new(p.x as f64, p.y as f64);
                out.line_to(cur.transform(ctm));
            }
            tiny_skia::PathSegment::QuadTo(p1, p2) => {
                let q1 = zpdf_core::Point::new(p1.x as f64, p1.y as f64);
                let q2 = zpdf_core::Point::new(p2.x as f64, p2.y as f64);
                let c1 = zpdf_core::Point::new(
                    cur.x + (2.0 / 3.0) * (q1.x - cur.x),
                    cur.y + (2.0 / 3.0) * (q1.y - cur.y),
                );
                let c2 = zpdf_core::Point::new(
                    q2.x + (2.0 / 3.0) * (q1.x - q2.x),
                    q2.y + (2.0 / 3.0) * (q1.y - q2.y),
                );
                out.curve_to(c1.transform(ctm), c2.transform(ctm), q2.transform(ctm));
                cur = q2;
            }
            tiny_skia::PathSegment::CubicTo(p1, p2, p3) => {
                let c1 = zpdf_core::Point::new(p1.x as f64, p1.y as f64);
                let c2 = zpdf_core::Point::new(p2.x as f64, p2.y as f64);
                let end = zpdf_core::Point::new(p3.x as f64, p3.y as f64);
                out.curve_to(c1.transform(ctm), c2.transform(ctm), end.transform(ctm));
                cur = end;
            }
            tiny_skia::PathSegment::Close => out.close(),
        }
    }
}

/// Convert a `tiny_skia::Path` (e.g. a pattern-space stroked outline) into a
/// [`Path`] transformed by `ctm` into page space.
fn skia_path_to_dl_transformed(src: &tiny_skia::Path, ctm: &zpdf_core::Matrix) -> Path {
    let mut out = Path::new();
    append_skia_path_transformed(src, ctm, &mut out);
    out
}

/// Expand a positive-width stroke in pattern space and transform its outline by
/// `ctm` into page space so anisotropic direct-replay tiles preserve exact
/// directional stroke widths.
fn expand_anisotropic_stroke_to_page_path(
    path: &Path,
    style: &StrokeStyle,
    ctm: &zpdf_core::Matrix,
    device_scale: f32,
) -> Option<Path> {
    if style.linear_transform().is_some() {
        let composed = style.transformed(ctm);
        let mapped = path.map_points(|p| p.transform(ctm));
        let min_w = if device_scale.is_finite() && device_scale > 0.0 {
            1.0 / device_scale
        } else {
            0.0
        };
        return CpuRenderer::stroke_path_to_outline(&mapped, &composed, min_w, device_scale);
    }
    let mut pb = tiny_skia::PathBuilder::new();
    for elem in path {
        match elem {
            PathElement::MoveTo(p) => pb.move_to(p.x as f32, p.y as f32),
            PathElement::LineTo(p) => pb.line_to(p.x as f32, p.y as f32),
            PathElement::CurveTo(c1, c2, end) => pb.cubic_to(
                c1.x as f32,
                c1.y as f32,
                c2.x as f32,
                c2.y as f32,
                end.x as f32,
                end.y as f32,
            ),
            PathElement::Close => pb.close(),
        }
    }
    let unscaled = pb.finish()?;
    let s = device_scale.max(1e-4) as f64;
    let (a, b, c, d) = (ctm.a * s, ctm.b * s, ctm.c * s, ctm.d * s);
    let sum_sq = a * a + b * b + c * c + d * d;
    let det = a * d - b * c;
    let disc = (sum_sq * sum_sq - 4.0 * det * det).max(0.0).sqrt();
    let max_dev_scale = (0.5 * (sum_sq + disc)).sqrt() as f32;
    if !max_dev_scale.is_finite() || max_dev_scale <= 1e-6 {
        return None;
    }
    let res_scale = max_dev_scale.clamp(0.01, 1024.0);
    let pat_stroke = CpuRenderer::skia_stroke(style, 1.0, 1.0 / max_dev_scale);
    let dashed;
    let source = if let Some(ref dash) = pat_stroke.dash {
        dashed = unscaled.dash(dash, res_scale)?;
        &dashed
    } else {
        &unscaled
    };
    let stroked = source.stroke(&pat_stroke, res_scale)?;
    Some(skia_path_to_dl_transformed(&stroked, ctm))
}

/// Transform a tiling cell's [`DisplayList`] into page space under `ctm` for
/// direct per-tile replay against the live CPU destination surface (used only
/// for overlapping backdrop-dependent cells or cells with active overprint).
/// Reuses `mask_memo` within one tile so multiple marks referencing the same
/// source soft-mask `Arc<DisplayList>` share one transformed copy.
fn transform_display_list_for_cpu(
    dl: &DisplayList,
    ctm: &zpdf_core::Matrix,
    device_scale: f32,
    mask_memo: &mut HashMap<usize, Arc<DisplayList>>,
) -> DisplayList {
    let col_x_sq = ctm.a * ctm.a + ctm.b * ctm.b;
    let col_y_sq = ctm.c * ctm.c + ctm.d * ctm.d;
    let dot = ctm.a * ctm.c + ctm.b * ctm.d;
    let ref_sq = col_x_sq.max(col_y_sq).max(1.0);
    let anisotropic = (col_x_sq - col_y_sq).abs() > 1e-4 * ref_sq || dot.abs() > 1e-4 * ref_sq;

    // Both the geometry and any paint defined in cell coordinates move
    // with each placement, including strokes expanded into filled outlines.
    let map_paint = |paint: &Paint| match paint {
        Paint::Tiling(inner) => {
            let mut nested = (**inner).clone();
            nested.matrix = ctm.concat(&nested.matrix);
            Paint::Tiling(Arc::new(nested))
        }
        Paint::Gradient(gradient) => {
            let mut mapped = (**gradient).clone();
            mapped.transform = ctm.concat(&mapped.transform);
            Paint::Gradient(Arc::new(mapped))
        }
        other => other.clone(),
    };

    let mut out = DisplayList::new(dl.page_rect);
    out.commands.reserve(dl.commands.len());
    for cmd in &dl.commands {
        let mapped = match cmd {
            RenderCommand::FillPath {
                path,
                rule,
                paint,
                alpha,
                overprint,
            } => RenderCommand::FillPath {
                path: path.map_points(|p| p.transform(ctm)),
                rule: *rule,
                paint: map_paint(paint),
                alpha: *alpha,
                overprint: *overprint,
            },
            RenderCommand::StrokePath {
                path,
                style,
                paint,
                alpha,
                overprint,
            } => {
                let mapped_paint = map_paint(paint);
                if anisotropic && style.width.is_finite() && style.width > 0.0 {
                    if let Some(expanded) =
                        expand_anisotropic_stroke_to_page_path(path, style, ctm, device_scale)
                    {
                        RenderCommand::FillPath {
                            path: expanded,
                            rule: FillRule::NonZero,
                            paint: mapped_paint,
                            alpha: *alpha,
                            overprint: *overprint,
                        }
                    } else {
                        continue;
                    }
                } else {
                    RenderCommand::StrokePath {
                        path: path.map_points(|p| p.transform(ctm)),
                        style: style.transformed(ctm),
                        paint: mapped_paint,
                        alpha: *alpha,
                        overprint: *overprint,
                    }
                }
            }
            RenderCommand::DrawGlyphRun(run) => {
                let mut cloned = run.clone();
                cloned.transform = ctm.concat(&cloned.transform);
                cloned.paint = map_paint(&run.paint);
                RenderCommand::DrawGlyphRun(cloned)
            }
            RenderCommand::DrawImage(draw) => {
                let mut cloned = draw.clone();
                cloned.transform = ctm.concat(&cloned.transform);
                RenderCommand::DrawImage(cloned)
            }
            RenderCommand::DrawInlineImage(draw) => {
                let mut cloned = draw.clone();
                cloned.transform = ctm.concat(&cloned.transform);
                RenderCommand::DrawInlineImage(cloned)
            }
            RenderCommand::PushClip { path, rule } => RenderCommand::PushClip {
                path: path.map_points(|p| p.transform(ctm)),
                rule: *rule,
            },
            RenderCommand::PushClipStroke { path, style } => {
                if anisotropic && style.width.is_finite() && style.width > 0.0 {
                    let expanded =
                        expand_anisotropic_stroke_to_page_path(path, style, ctm, device_scale)
                            .unwrap_or_default();
                    RenderCommand::PushClip {
                        path: expanded,
                        rule: FillRule::NonZero,
                    }
                } else {
                    RenderCommand::PushClipStroke {
                        path: path.map_points(|p| p.transform(ctm)),
                        style: style.transformed(ctm),
                    }
                }
            }
            RenderCommand::PopClip => RenderCommand::PopClip,
            RenderCommand::PushBlendGroup {
                blend_mode,
                isolated,
                knockout,
                bounds,
                alpha,
                mask,
            } => RenderCommand::PushBlendGroup {
                blend_mode: *blend_mode,
                isolated: *isolated,
                knockout: *knockout,
                bounds: *bounds,
                alpha: *alpha,
                mask: mask.as_ref().map(|m| {
                    let mut mm = m.clone();
                    let (ox, oy) = (m.offset.0 as f64, m.offset.1 as f64);
                    mm.offset = (
                        (ctm.a * ox + ctm.c * oy) as f32,
                        (ctm.b * ox + ctm.d * oy) as f32,
                    );
                    let src_ptr = Arc::as_ptr(&m.commands) as *const () as usize;
                    mm.commands = if let Some(cached) = mask_memo.get(&src_ptr) {
                        Arc::clone(cached)
                    } else {
                        let transformed = Arc::new(transform_display_list_for_cpu(
                            &m.commands,
                            ctm,
                            device_scale,
                            mask_memo,
                        ));
                        mask_memo.insert(src_ptr, Arc::clone(&transformed));
                        transformed
                    };
                    mm
                }),
            },
            RenderCommand::PopBlendGroup => RenderCommand::PopBlendGroup,
        };
        out.commands.push(mapped);
    }
    out
}

/// Composite a finished blend group onto its backdrop, confined to `region`
/// (device pixels, half-open) instead of the whole raster.
///
/// Composite `group` (whose top-left corner sits at `(origin_x, origin_y)` on
/// `base`) over `local_region` (in `group` coordinates). Equivalent to
/// `composite_group_region` when `(origin_x, origin_y) == (0, 0)`.
fn composite_group_region_at(
    base: &mut tiny_skia::Pixmap,
    group: &tiny_skia::Pixmap,
    paint: &tiny_skia::PixmapPaint,
    origin_x: u32,
    origin_y: u32,
    local_region: PaintedBounds,
    clip: Option<&tiny_skia::Mask>,
) {
    let dst = PaintedBounds {
        x0: origin_x + local_region.x0,
        y0: origin_y + local_region.y0,
        x1: origin_x + local_region.x1,
        y1: origin_y + local_region.y1,
    };
    let Some(dst_rect) = dst.to_rect() else {
        return;
    };
    let transform = if origin_x == 0 && origin_y == 0 {
        tiny_skia::Transform::identity()
    } else {
        tiny_skia::Transform::from_translate(origin_x as f32, origin_y as f32)
    };
    let scoped = tiny_skia::Paint {
        shader: tiny_skia::Pattern::new(
            group.as_ref(),
            tiny_skia::SpreadMode::Pad,
            paint.quality,
            paint.opacity,
            transform,
        ),
        blend_mode: paint.blend_mode,
        anti_alias: false,
        ..Default::default()
    };
    base.fill_rect(dst_rect, &scoped, tiny_skia::Transform::identity(), clip);
}

/// A single solid pixel extends over the region via `SpreadMode::Pad`.
/// For a full-sized group this is equivalent to
/// `base.draw_pixmap(0, 0, group, paint, identity, clip)` and
/// pixel-identical to it inside the region: same pattern shader, same filter
/// quality, same blend pipeline, same integer alignment. The only difference is
/// that the blit stops at the region, which is exact wherever the group is
/// transparent — a zero source alpha leaves the backdrop unchanged under every
/// blend mode, since the general Porter-Duff form `s·(1−da) + d·(1−sa) +
/// B(s,d)·sa·da` with `sa = 0` reduces to `d`. `region` must therefore contain
/// every pixel the group painted (see [`PaintedBounds`]).
fn composite_group_region(
    base: &mut tiny_skia::Pixmap,
    group: tiny_skia::PixmapRef<'_>,
    paint: &tiny_skia::PixmapPaint,
    region: tiny_skia::Rect,
    clip: Option<&tiny_skia::Mask>,
) {
    let scoped = tiny_skia::Paint {
        shader: tiny_skia::Pattern::new(
            group,
            tiny_skia::SpreadMode::Pad,
            paint.quality,
            paint.opacity,
            tiny_skia::Transform::identity(),
        ),
        blend_mode: paint.blend_mode,
        // A pixmap blit is not anti-aliased in Skia either, and the region is
        // aligned to whole pixels, so there is nothing to anti-alias.
        anti_alias: false,
        ..Default::default()
    };
    base.fill_rect(region, &scoped, tiny_skia::Transform::identity(), clip);
}

/// Bytes of an RGBA surface.
fn surface_bytes(surface: &tiny_skia::Pixmap) -> u64 {
    surface.width() as u64 * surface.height() as u64 * 4
}

/// Call `f` with the byte range of each row of `region` in an RGBA surface
/// `width` pixels wide.
fn for_region_rows(region: PaintedBounds, width: u32, mut f: impl FnMut(std::ops::Range<usize>)) {
    let stride = width as usize * 4;
    let (x0, x1) = (region.x0 as usize * 4, region.x1 as usize * 4);
    for y in region.y0 as usize..region.y1 as usize {
        f(y * stride + x0..y * stride + x1);
    }
}

/// Merge an isolated child into a knockout parent with a transparent initial
/// backdrop. The child already contains premultiplied coverage. For a shading
/// pattern the opaque background fills the shape, and the inherited clip
/// supplies its antialiased outline. Only the source receives group opacity.
fn composite_knockout_group(
    parent: &mut tiny_skia::Pixmap,
    child: &tiny_skia::Pixmap,
    (ox, oy): (u32, u32),
    region: PaintedBounds,
    clip: Option<&tiny_skia::Mask>,
    mask: Option<&[u8]>,
    alpha: f32,
) {
    let alpha = (alpha * 255.0).round() as u8;
    let clip = clip.map(tiny_skia::Mask::data);
    let width = (region.x1 - region.x0) as usize;
    for y in region.y0..region.y1 {
        let start = (oy + y) as usize * parent.width() as usize + (ox + region.x0) as usize;
        let local = y as usize * child.width() as usize + region.x0 as usize;
        let src = &child.data().as_chunks::<4>().0[local..local + width];
        let dst = &mut parent.data_mut().as_chunks_mut::<4>().0[start..start + width];
        for (i, (s, d)) in src.iter().zip(dst).enumerate() {
            let coverage = clip.map_or(255, |c| c[start + i]);
            let shape = mul255(s[3], coverage);
            if shape == 0 {
                continue;
            }
            let opacity = mask.map_or(alpha, |m| mul255(alpha, m[start + i]));
            let weight = mul255(coverage, opacity);
            for k in 0..4 {
                d[k] = mul255(d[k], 255 - shape).saturating_add(mul255(s[k], weight));
            }
        }
    }
}

/// Merge a single paint into a knockout group (ISO 32000-1 §11.4.6).
/// The scratch render already includes geometric coverage in both colour
/// and alpha. Keep the previous group outside the shape and reveal the
/// initial backdrop only through the translucent part of the covered area.
fn knockout_merge(group: &mut [u8], elem: &[u8], shape: &[u8], b0: Option<&[u8]>) {
    for o in (0..group.len()).step_by(4) {
        let coverage = u32::from(shape[o + 3]);
        if coverage == 0 {
            continue;
        }
        let reveal = coverage.saturating_sub(u32::from(elem[o + 3]));
        for k in o..o + 4 {
            let previous = u32::from(group[k]) * (255 - coverage);
            let initial = b0.map_or(0, |b| u32::from(b[k]) * reveal);
            group[k] = elem[k].saturating_add(((previous + initial + 127) / 255) as u8);
        }
    }
}

/// Knockout merge for a child whose premultiplied `x_covered` ALREADY carries
/// the element's antialiased geometric coverage `f_k` inside its premultiplied
/// color and alpha (ISO 32000-1 §11.4.6):
///
/// `out = x_covered + (group - b0) * (1 - f_k)`
///
/// where `x_covered` is `composite(b0, child_premul)` (or `child_premul` when
/// `b0` is `None` / transparent). Uses `shape` (`f_k`) ONLY to attenuate
/// preceding siblings (and remove the uncovered `(1 - f_k) * b0` portion
/// baked into `x_covered`) without double-multiplying the child's antialiased
/// edge coverage.
fn knockout_merge_premultiplied(
    group: &mut [u8],
    x_covered: &[u8],
    shape: &[u8],
    b0: Option<&[u8]>,
) {
    let n = group.len() / 4;
    for i in 0..n {
        let o = i * 4;
        let f = shape[o + 3];
        if f == 0 {
            continue;
        }
        let inv_f = (255 - f) as f32 / 255.0;
        for c in 0..4 {
            let g = group[o + c] as f32;
            let x = x_covered[o + c] as f32;
            let b = b0.map_or(0.0, |b0| b0[o + c] as f32);
            let v = (x + (g - b) * inv_f).round().clamp(0.0, 255.0) as u8;
            group[o + c] = v;
        }
    }
}

/// The overprint descriptor of a painting command, if any (`None` for images
/// and non-overprinting paints).
fn paint_overprint(cmd: &RenderCommand) -> Option<Overprint> {
    match cmd {
        RenderCommand::FillPath { overprint, .. } | RenderCommand::StrokePath { overprint, .. } => {
            *overprint
        }
        RenderCommand::DrawGlyphRun(run) => run.overprint,
        _ => None,
    }
}

/// Merge an overprinting element onto the canvas in naïve subtractive CMYK.
/// `canvas`/`elem` are premultiplied RGBA8; `elem`'s alpha is the element's
/// coverage·opacity. For each covered pixel the backdrop is decomposed into
/// colorants, the `active` channels are taken from `op.cmyk` (others kept), the
/// result recomposed to RGB, and written back premultiplied. A colorant the
/// element does not paint round-trips exactly (rgb→cmyk→rgb is the identity for
/// the naïve model), so the backdrop is undisturbed where the element is silent.
fn overprint_merge(canvas: &mut [u8], elem: &[u8], op: &Overprint) {
    for (c, e) in canvas
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(elem.as_chunks::<4>().0)
    {
        let a = e[3] as f64 / 255.0; // coverage · opacity
        if a <= 0.0 {
            continue;
        }
        let ba = c[3] as f64 / 255.0;
        // Decompose the backdrop into colorants. A transparent backdrop carries
        // no ink (white paper), so retained colorants stay 0.
        let (br, bg, bb) = if ba > 0.0 {
            (
                c[0] as f64 / 255.0 / ba,
                c[1] as f64 / 255.0 / ba,
                c[2] as f64 / 255.0 / ba,
            )
        } else {
            (1.0, 1.0, 1.0)
        };
        let (bc, bm, by, bk) = zpdf_core::rgb_to_cmyk_naive(br, bg, bb);
        let bd = [bc, bm, by, bk];
        let mut res = [0f64; 4];
        for i in 0..4 {
            let tgt = if op.active & (1 << i) != 0 {
                unit(op.cmyk[i]) as f64
            } else {
                bd[i]
            };
            res[i] = bd[i] + a * (tgt - bd[i]);
        }
        let (rr, rg, rb) = zpdf_core::cmyk_to_rgb_naive(res[0], res[1], res[2], res[3]);
        let out_a = ba + a * (1.0 - ba);
        let enc = |v: f64| (v * out_a * 255.0).round().clamp(0.0, 255.0) as u8;
        c[0] = enc(rr);
        c[1] = enc(rg);
        c[2] = enc(rb);
        c[3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
    }
}

/// RGBA pixel buffer output.
pub struct RenderedPage {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

impl RenderedPage {
    /// Save the rendered page to a PNG file. Consumes the page to avoid cloning
    /// the pixel buffer (eliminates 512MB copy on 64Mpx pages).
    pub fn save_png(self, path: &str) -> Result<(), CpuRenderError> {
        let img = image::RgbaImage::from_raw(self.width, self.height, self.data)
            .ok_or(CpuRenderError::PixmapCreation)?;
        img.save(path)
            .map_err(|e| CpuRenderError::PngEncode(e.to_string()))
    }
}

impl<'a> RenderBackend for CpuRenderer<'a> {
    type Target = RenderedPage;
    type Error = CpuRenderError;

    fn begin_page(&mut self, info: &PageRenderInfo) -> Result<(), Self::Error> {
        // Start the page clock and clear the previous page's buckets first, so
        // `total_ns` spans allocation through `end_page` — per-page raster
        // allocation is real cost on a multi-page run, not just the drawing.
        self.page_start = self
            .stage_stats
            .as_ref()
            .map(|_| zpdf_core::time::Instant::now());
        if self.stage_stats.is_some() {
            self.stage_stats = Some(zpdf_render::StageStats::default());
        }
        // A failed replacement must not leave the previous page available to a
        // later `end_page` call.
        self.pixmap = None;
        self.dirty = None;
        self.rect_x0 = info.page_rect.x0 as f32;
        self.rect_y0 = info.page_rect.y0 as f32;
        self.rect_y1 = info.page_rect.y1 as f32;
        self.dev_origin_x = 0;
        self.dev_origin_y = 0;
        self.root_pixmap_span = 0.0;
        // Fresh clip + blend state + budget for each page (a renderer may be
        // reused). An unbalanced group from a prior page must not leak through.
        self.clip_stack.clear();
        self.current_clip = None;
        self.clip_bounds = None;
        self.deferred_clip_bounds = None;
        self.blend_stack.clear();
        self.recording_non_isolated = None;
        self.non_isolated_depth = 0;
        self.elided_blend_depth = 0;
        self.alpha_only_pass = false;
        self.shape_only_pass = false;
        self.blend_surface_bytes = 0;
        self.surface_pool.clear();
        self.pooled_surface_bytes = 0;
        self.peak_blend_surface_bytes = 0;
        self.skipped_blend_depth = 0;
        self.clip_pixel_spent = 0;
        self.clip_mask_bytes = 0;
        self.mask_pool = ClipMaskPool::default();
        self.aliasing_limit_hit = false;
        self.over_budget = false;
        self.soft_mask_depth = 0;
        self.clear_soft_mask_cache();
        self.tiling_depth = 0;
        self.tiling_cache.clear();
        self.tiling_cache_bytes = 0;
        self.tiling_backdrop_cache.clear();
        self.downscaled_images.clear();
        self.glyph_outlines.clear();
        self.glyph_outline_commands = 0;
        self.type3_glyphs.clear();
        self.type3_glyph_commands = 0;
        self.type3_glyph_image_bytes = 0;
        self.deadline = self
            .render_budget
            .map(|d| zpdf_core::time::Instant::now() + d);

        let (scale, w, h) = self.fit_raster(info)?;
        if scale != info.scale {
            tracing::warn!(
                limit = self.max_page_pixels,
                "raster exceeds configured budget; clamped to {w}x{h} (scale {:.4} -> {:.4})",
                info.scale,
                scale
            );
        }
        self.scale = scale;
        self.scale_y = scale;

        let mut pixmap = tiny_skia::Pixmap::new(w, h).ok_or(CpuRenderError::PixmapCreation)?;

        let bg = &info.background;
        pixmap.fill(
            tiny_skia::Color::from_rgba(
                bg.r.clamp(0.0, 1.0),
                bg.g.clamp(0.0, 1.0),
                bg.b.clamp(0.0, 1.0),
                bg.a.clamp(0.0, 1.0),
            )
            .unwrap_or(tiny_skia::Color::WHITE),
        );

        self.pixmap = Some(pixmap);
        self.root_pixmap_span = w.max(h) as f32;
        self.blend_surface_bytes = w as u64 * h as u64 * 4;
        self.peak_blend_surface_bytes = self.blend_surface_bytes;
        Ok(())
    }

    fn render_display_list(
        &mut self,
        dl: &DisplayList,
        scale: f32,
    ) -> Result<Self::Target, Self::Error> {
        self.begin_page(&PageRenderInfo {
            page_rect: dl.page_rect,
            scale,
            background: Color::white(),
        })?;
        self.execute_commands(&dl.commands)?;
        self.end_page()
    }

    fn execute(&mut self, cmd: &RenderCommand) -> Result<(), Self::Error> {
        self.check_aliasing_limit()?;
        if self.pixmap.is_none() {
            return Err(CpuRenderError::NotInitialized);
        }
        // Anti-hang backstop: once the page's wall-clock budget is spent, skip
        // remaining draws so the command loop drains and the page returns
        // partially rendered instead of hanging. Checked before EVERY command:
        // a page may have only a handful of commands that are each individually
        // very expensive (e.g. dozens of large images scaled across a huge
        // raster), so a coarse stride would never sample the clock in time.
        // Instant::now is cheap enough to call per command.
        if let Some(deadline) = self.deadline {
            if zpdf_core::time::Instant::now() >= deadline {
                self.over_budget = true;
                tracing::warn!("render exceeded time budget; truncating page");
            }
        }

        if let Some(ref mut rec) = self.recording_non_isolated {
            if self.over_budget && !rec.cmds.is_empty() {
                rec.cmds.clear();
                rec.cmds.shrink_to_fit();
            }
            match cmd {
                RenderCommand::PushBlendGroup { .. } => {
                    rec.nesting += 1;
                    if !self.over_budget {
                        rec.cmds.push(cmd.clone());
                    }
                }
                RenderCommand::PopBlendGroup if rec.nesting > 0 => {
                    rec.nesting -= 1;
                    if !self.over_budget {
                        rec.cmds.push(cmd.clone());
                    }
                }
                RenderCommand::PopBlendGroup => {
                    if let Some(finished) = self.recording_non_isolated.take() {
                        self.finish_recorded_non_isolated_group(finished);
                    }
                }
                _ => {
                    if !self.over_budget {
                        rec.cmds.push(cmd.clone());
                    }
                }
            }
            return self.check_aliasing_limit();
        }

        if self.over_budget {
            // Continue only structural commands so a deadline reached inside a
            // clip/blend group cannot leak that group's offscreen target into
            // `end_page` or accidentally pop an outer group.
            match cmd {
                RenderCommand::PushClip { .. } | RenderCommand::PushClipStroke { .. } => {
                    self.clip_stack.push(ClipFrame::Skipped);
                }
                RenderCommand::PopClip => self.pop_clip(),
                RenderCommand::PushBlendGroup { .. } => self.skipped_blend_depth += 1,
                RenderCommand::PopBlendGroup if self.skipped_blend_depth > 0 => {
                    self.skipped_blend_depth -= 1;
                }
                RenderCommand::PopBlendGroup => self.pop_blend_group(),
                _ => {}
            }
            return Ok(());
        }

        // Inside a knockout group each painting element composites against the
        // group's initial backdrop rather than the accumulation of preceding
        // elements: route paints through the per-element knockout path.
        if self.in_knockout()
            && matches!(
                cmd,
                RenderCommand::FillPath { .. }
                    | RenderCommand::StrokePath { .. }
                    | RenderCommand::DrawGlyphRun(_)
                    | RenderCommand::DrawImage(_)
                    | RenderCommand::DrawInlineImage(_)
            )
        {
            self.knockout_paint(cmd);
            return self.check_aliasing_limit();
        }

        // Overprint (PDF 8.6.7): composite the element in subtractive CMYK so it
        // leaves the colorants it does not paint untouched. (Inside a knockout
        // group the knockout path above takes precedence — a rare combination.)
        if let Some(op) = paint_overprint(cmd) {
            self.overprint_paint(cmd, &op);
            return self.check_aliasing_limit();
        }

        match cmd {
            RenderCommand::FillPath { .. }
            | RenderCommand::StrokePath { .. }
            | RenderCommand::DrawGlyphRun(_)
            | RenderCommand::DrawImage(_)
            | RenderCommand::DrawInlineImage(_) => {
                self.render_paint_cmd(cmd);
            }
            RenderCommand::PushClip { path, rule } => {
                self.push_clip(path, rule);
            }
            RenderCommand::PushClipStroke { path, style } => {
                self.push_clip_stroke(path, style);
            }
            RenderCommand::PopClip => {
                self.pop_clip();
            }
            RenderCommand::PushBlendGroup {
                blend_mode,
                isolated,
                knockout,
                alpha,
                mask,
                ..
            } => {
                self.push_blend_group(*blend_mode, *isolated, *knockout, *alpha, mask.as_ref());
            }
            RenderCommand::PopBlendGroup if self.skipped_blend_depth > 0 => {
                self.skipped_blend_depth -= 1;
            }
            RenderCommand::PopBlendGroup => self.pop_blend_group(),
        }
        self.check_aliasing_limit()
    }

    fn end_page(&mut self) -> Result<Self::Target, Self::Error> {
        // Gracefully close a malformed/truncated display list. This also restores
        // the real page target if the deadline fired inside an open blend group.
        self.recording_non_isolated = None;
        self.non_isolated_depth = 0;
        self.elided_blend_depth = 0;
        self.alpha_only_pass = false;
        self.shape_only_pass = false;
        while !self.blend_stack.is_empty() {
            self.pop_blend_group();
        }
        let pixmap = self.pixmap.take().ok_or(CpuRenderError::NotInitialized)?;
        let width = pixmap.width();
        let height = pixmap.height();
        let data = pixmap.take();
        self.clip_stack.clear();
        self.current_clip = None;
        self.clip_bounds = None;
        self.deferred_clip_bounds = None;
        self.clip_mask_bytes = 0;
        self.mask_pool = ClipMaskPool::default();
        self.clear_soft_mask_cache();
        self.tiling_cache.clear();
        self.tiling_cache_bytes = 0;
        self.tiling_backdrop_cache.clear();
        self.downscaled_images.clear();
        self.deadline = None;
        self.skipped_blend_depth = 0;
        self.blend_surface_bytes = 0;
        self.surface_pool.clear();
        self.pooled_surface_bytes = 0;
        // Close the page clock last, so `total_ns` includes any blend groups
        // drained above and any over-budget unwinding.
        if let (Some(start), Some(stats)) = (self.page_start.take(), self.stage_stats.as_mut()) {
            stats.total_ns = start.elapsed().as_nanos() as u64;
        }
        self.check_aliasing_limit()?;
        Ok(RenderedPage {
            width,
            height,
            data,
        })
    }

    fn stage_stats(&self) -> Option<zpdf_render::StageStats> {
        self.stage_stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zpdf_core::{Matrix, Point, Rect};
    use zpdf_image::DecodedImage;

    fn px(page: &RenderedPage, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * page.width + x) * 4) as usize;
        [
            page.data[i],
            page.data[i + 1],
            page.data[i + 2],
            page.data[i + 3],
        ]
    }

    fn line_path(x0: f64, y0: f64, x1: f64, y1: f64) -> Path {
        let mut p = Path::new();
        p.move_to(Point::new(x0, y0));
        p.line_to(Point::new(x1, y1));
        p
    }

    #[test]
    fn paint_rounds_colour_and_alpha_to_nearest_byte() {
        for (value, expected) in [
            (-1.0, 0),
            (0.0, 0),
            (0.49 / 255.0, 0),
            (0.5 / 255.0, 1),
            (0.499, 127),
            (0.5, 128),
            (254.49 / 255.0, 254),
            (254.5 / 255.0, 255),
            (1.0, 255),
            (2.0, 255),
            (f32::NAN, 0),
            (f32::NEG_INFINITY, 0),
            (f32::INFINITY, 255),
        ] {
            let paint = CpuRenderer::color_to_paint(&Color::rgba(value, value, value, value), 1.0);
            let tiny_skia::Shader::SolidColor(color) = paint.shader else {
                panic!("expected solid paint");
            };
            assert_eq!(
                color.to_color_u8(),
                tiny_skia::ColorU8::from_rgba(expected, expected, expected, expected),
                "component {value}"
            );
        }
        let paint = CpuRenderer::color_to_paint(&Color::rgba(0.0, 0.5, 1.0, 0.5), 0.5);
        let tiny_skia::Shader::SolidColor(color) = paint.shader else {
            panic!("expected solid paint");
        };
        assert_eq!(
            color.to_color_u8(),
            tiny_skia::ColorU8::from_rgba(0, 128, 255, 64)
        );
    }

    #[test]
    fn half_gray_pdf_fill_rounds_to_128() {
        let list =
            zpdf_content::interpreter::ContentInterpreter::new(Rect::new(0.0, 0.0, 2.0, 2.0))
                .interpret(b"0.5 g 0 0 2 2 re f");
        let page = CpuRenderer::new().render_display_list(&list, 1.0).unwrap();
        assert!(page
            .data
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| *p == [128, 128, 128, 255]));
    }

    #[test]
    fn mask_products_round_for_every_byte_pair() {
        for v in 0..=255 {
            for a in 0..=255 {
                let expected = (f64::from(v) * f64::from(a) / 255.0).round() as u8;
                assert_eq!(mul255(v, a), expected, "{v} * {a} / 255");
            }
        }
    }

    #[test]
    fn clip_intersections_round_mask_products() {
        for stroked in [false, true] {
            let coverage = |current: u8| {
                let mut renderer = CpuRenderer::new();
                renderer
                    .begin_page(&PageRenderInfo {
                        page_rect: Rect::new(0.0, 0.0, 3.0, 3.0),
                        scale: 1.0,
                        background: Color::white(),
                    })
                    .unwrap();
                renderer.push_clip(&rect_path(0.0, 0.0, 3.0, 3.0), &FillRule::NonZero);
                renderer
                    .current_clip
                    .as_mut()
                    .unwrap()
                    .data_mut()
                    .fill(current);
                if stroked {
                    renderer
                        .push_clip_stroke(&line_path(0.5, 1.5, 2.5, 1.5), &StrokeStyle::default());
                } else {
                    renderer.push_clip(&rect_path(0.5, 0.5, 2.5, 2.5), &FillRule::NonZero);
                }
                renderer.current_clip.unwrap().data().to_vec()
            };
            let unmasked = coverage(255);
            assert!(unmasked.iter().any(|&v| v > 0 && v < 255));
            for current in [0, 1, 127, 128, 254, 255] {
                let expected: Vec<u8> = unmasked
                    .iter()
                    .map(|&v| (f64::from(v) * f64::from(current) / 255.0).round() as u8)
                    .collect();
                assert_eq!(
                    coverage(current),
                    expected,
                    "stroked={stroked}, current={current}"
                );
            }
        }
    }

    fn transparent_pixel_renderer() -> CpuRenderer<'static> {
        let mut renderer = CpuRenderer::new();
        renderer
            .begin_page(&PageRenderInfo {
                page_rect: Rect::new(0.0, 0.0, 1.0, 1.0),
                scale: 1.0,
                background: Color::rgba(0.0, 0.0, 0.0, 0.0),
            })
            .unwrap();
        renderer
    }

    #[test]
    fn soft_mask_rounds_premultiplied_colour_and_alpha_products() {
        for (coverage, expected) in [(0, 0), (127, 64), (128, 65), (255, 129)] {
            let mask = SoftMask {
                kind: SoftMaskKind::Alpha,
                commands: Arc::new(DisplayList::new(Rect::new(0.0, 0.0, 1.0, 1.0))),
                offset: (0.0, 0.0),
                backdrop_luma: 0.0,
                transfer: Some(Arc::new([coverage; 256])),
            };
            let mut renderer = transparent_pixel_renderer();
            renderer.push_blend_group(BlendMode::Normal, true, false, 1.0, Some(&mask));
            renderer
                .execute(&solid_rect(
                    Color::rgba(1.0, 1.0, 1.0, 129.0 / 255.0),
                    0.0,
                    0.0,
                    1.0,
                    1.0,
                ))
                .unwrap();
            renderer.pop_blend_group();
            assert_eq!(
                px(&renderer.end_page().unwrap(), 0, 0),
                [expected; 4],
                "coverage {coverage}"
            );
        }
    }

    #[test]
    fn type3_image_mask_rounds_tinted_channels() {
        let mut images = ImageCache::new();
        let image_id = images.insert(DecodedImage {
            width: 1,
            height: 1,
            data: vec![0, 0, 0, 128],
            has_alpha: true,
            is_image_mask: true,
            premultiplied: true,
        });
        let draw = ImageDraw {
            image_id,
            transform: Matrix::identity(),
            alpha: 1.0,
            is_image_mask: true,
            interpolate: false,
        };
        let mut paint = tiny_skia::Paint::default();
        paint.set_color_rgba8(1, 127, 254, 255);
        let mut renderer = transparent_pixel_renderer();
        renderer.render_type3_image(&images, &draw, &paint, 1.0);
        assert_eq!(px(&renderer.end_page().unwrap(), 0, 0), [1, 64, 127, 128]);
    }

    #[test]
    fn execute_requires_an_active_page() {
        let mut renderer = CpuRenderer::new();
        assert!(matches!(
            renderer.execute(&RenderCommand::PopClip),
            Err(CpuRenderError::NotInitialized)
        ));
    }

    #[test]
    fn invalid_begin_drops_the_previous_page() {
        let mut renderer = CpuRenderer::new();
        renderer
            .begin_page(&PageRenderInfo {
                page_rect: Rect::new(0.0, 0.0, 2.0, 2.0),
                scale: 1.0,
                background: Color::white(),
            })
            .unwrap();
        assert!(matches!(
            renderer.begin_page(&PageRenderInfo {
                page_rect: Rect::new(0.0, 0.0, f64::INFINITY, 2.0),
                scale: 1.0,
                background: Color::white(),
            }),
            Err(CpuRenderError::InvalidPage(_))
        ));
        assert!(matches!(
            renderer.end_page(),
            Err(CpuRenderError::NotInitialized)
        ));
    }

    #[test]
    fn document_page_pixel_limit_uniformly_downscales_before_allocation() {
        let limits = ParseLimits {
            max_page_pixels: 25,
            ..ParseLimits::default()
        };
        let mut renderer = CpuRenderer::new().with_limits(&limits);
        renderer
            .begin_page(&PageRenderInfo {
                page_rect: Rect::new(0.0, 0.0, 10.0, 10.0),
                scale: 1.0,
                background: Color::white(),
            })
            .unwrap();
        let page = renderer.end_page().unwrap();
        assert_eq!((page.width, page.height), (5, 5));
        assert!(page.width as u64 * page.height as u64 <= limits.max_page_pixels);
    }

    #[test]
    fn page_pixel_limit_is_exact_for_extreme_aspect_ratios() {
        let (scale, width, height) = fit_raster_to_pixel_limit(1.0, 1000.0, 1.0, 100).unwrap();
        assert!(scale > 0.0);
        assert_eq!(width, 1);
        assert!(width as u64 * height as u64 <= 100);
    }

    #[test]
    fn drawn_extent_clamps_to_integer_axes_above_f32_precision() {
        // Exercise both rounding directions without allocating a large raster.
        for long_axis in [16_777_217, 16_777_219, 33_554_431, 63_999_999] {
            for (width, height) in [(long_axis, 1), (1, long_axis)] {
                let right = width as f32 + 16.0;
                let bottom = height as f32 + 16.0;
                let covering = tiny_skia::Rect::from_ltrb(0.0, 0.0, right, bottom).unwrap();
                assert_eq!(
                    CpuRenderer::drawn_extent(covering, 0.0, width, height),
                    PaintedBounds::whole(width, height),
                );

                let outside =
                    tiny_skia::Rect::from_ltrb(right, bottom, right + 16.0, bottom + 16.0).unwrap();
                assert_eq!(
                    CpuRenderer::drawn_extent(outside, 0.0, width, height),
                    PaintedBounds {
                        x0: width,
                        y0: height,
                        x1: width,
                        y1: height,
                    },
                );
            }
        }
    }

    #[test]
    fn drawn_extent_keeps_conservative_small_raster_rounding() {
        let bounds = tiny_skia::Rect::from_ltrb(2.25, 3.75, 7.25, 8.25).unwrap();
        assert_eq!(
            CpuRenderer::drawn_extent(bounds, 0.5, 10, 10),
            PaintedBounds {
                x0: 1,
                y0: 3,
                x1: 8,
                y1: 9,
            },
        );
        assert_eq!(
            CpuRenderer::drawn_extent(bounds, f32::INFINITY, 10, 10),
            PaintedBounds::whole(10, 10),
        );
    }

    #[test]
    fn zero_page_pixel_limit_rejects_before_allocation() {
        let limits = ParseLimits {
            max_page_pixels: 0,
            ..ParseLimits::default()
        };
        let mut renderer = CpuRenderer::new().with_limits(&limits);
        let err = renderer
            .begin_page(&PageRenderInfo {
                page_rect: Rect::new(0.0, 0.0, 1.0, 1.0),
                scale: 1.0,
                background: Color::white(),
            })
            .unwrap_err();
        assert!(matches!(err, CpuRenderError::LimitExceeded(_)));
        assert!(renderer.pixmap.is_none());
    }

    #[test]
    fn document_blend_depth_limit_keeps_structural_pops_balanced() {
        let limits = ParseLimits {
            max_blend_group_depth: 1,
            ..ParseLimits::default()
        };
        let mut renderer = CpuRenderer::new().with_limits(&limits);
        renderer
            .begin_page(&PageRenderInfo {
                page_rect: Rect::new(0.0, 0.0, 4.0, 4.0),
                scale: 1.0,
                background: Color::white(),
            })
            .unwrap();
        let push = RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Normal,
            isolated: true,
            knockout: false,
            bounds: Rect::new(0.0, 0.0, 4.0, 4.0),
            alpha: 1.0,
            mask: None,
        };
        renderer.execute(&push).unwrap();
        renderer.execute(&push).unwrap();
        assert_eq!(renderer.blend_stack.len(), 1);
        assert_eq!(renderer.skipped_blend_depth, 1);
        renderer.execute(&RenderCommand::PopBlendGroup).unwrap();
        assert_eq!(renderer.blend_stack.len(), 1);
        assert_eq!(renderer.skipped_blend_depth, 0);
        renderer.execute(&RenderCommand::PopBlendGroup).unwrap();
        assert!(renderer.blend_stack.is_empty());

        // A recorded non-isolated Screen parent also occupies depth 1, so with
        // max_blend_group_depth = 1 a nested child group inside it must be
        // skipped to passthrough rather than allocating/compositing a second
        // blend group (verified by alpha = 0.0 on the child: if not skipped it
        // would hide the inner red fill; when skipped the red fill draws through).
        let mut full = Path::new();
        full.rect(Rect::new(0.0, 0.0, 4.0, 4.0));
        renderer
            .execute(&RenderCommand::FillPath {
                path: full.clone(),
                rule: FillRule::NonZero,
                paint: Paint::Solid(Color::black()),
                alpha: 1.0,
                overprint: None,
            })
            .unwrap();
        renderer
            .execute(&RenderCommand::PushBlendGroup {
                blend_mode: BlendMode::Screen,
                isolated: false,
                knockout: false,
                bounds: Rect::new(0.0, 0.0, 4.0, 4.0),
                alpha: 1.0,
                mask: None,
            })
            .unwrap();
        renderer
            .execute(&RenderCommand::PushBlendGroup {
                blend_mode: BlendMode::Normal,
                isolated: true,
                knockout: false,
                bounds: Rect::new(0.0, 0.0, 4.0, 4.0),
                alpha: 0.0,
                mask: None,
            })
            .unwrap();
        renderer
            .execute(&RenderCommand::FillPath {
                path: full,
                rule: FillRule::NonZero,
                paint: Paint::Solid(Color::rgb(1.0, 0.0, 0.0)),
                alpha: 1.0,
                overprint: None,
            })
            .unwrap();
        renderer.execute(&RenderCommand::PopBlendGroup).unwrap();
        renderer.execute(&RenderCommand::PopBlendGroup).unwrap();
        assert!(renderer.blend_stack.is_empty());
        assert_eq!(renderer.skipped_blend_depth, 0);
        assert_eq!(renderer.non_isolated_depth, 0);
        let page = renderer.end_page().unwrap();
        let px = &page.data[0..3];
        assert!(
            px[0] > 240 && px[1] < 10 && px[2] < 10,
            "nested child group inside recorded non-isolated Screen parent at depth limit 1 must be skipped to passthrough, got {px:?}"
        );
    }

    #[test]
    fn recording_non_isolated_group_drops_saved_draws_after_timeout() {
        let mut renderer = CpuRenderer::new();
        renderer
            .begin_page(&PageRenderInfo {
                page_rect: Rect::new(0.0, 0.0, 16.0, 16.0),
                scale: 1.0,
                background: Color::white(),
            })
            .unwrap();
        renderer
            .execute(&RenderCommand::PushBlendGroup {
                blend_mode: BlendMode::Screen,
                isolated: false,
                knockout: false,
                bounds: Rect::new(0.0, 0.0, 16.0, 16.0),
                alpha: 1.0,
                mask: None,
            })
            .unwrap();
        let mut rect = Path::new();
        rect.rect(Rect::new(0.0, 0.0, 8.0, 8.0));
        renderer
            .execute(&RenderCommand::FillPath {
                path: rect,
                rule: FillRule::NonZero,
                paint: Paint::Solid(Color::black()),
                alpha: 1.0,
                overprint: None,
            })
            .unwrap();
        assert_eq!(
            renderer
                .recording_non_isolated
                .as_ref()
                .expect("recording active")
                .cmds
                .len(),
            1
        );

        // Expire the page deadline and execute a glyph run; previously saved
        // draws must be released and the glyph run must not be cloned into cmds.
        renderer.deadline = Some(zpdf_core::time::Instant::now());
        renderer.over_budget = true;
        let glyph_run = GlyphRun {
            font_id: 0,
            font_size: 12.0,
            glyphs: vec![zpdf_display_list::PositionedGlyph {
                glyph_id: 1,
                code_len: 1,
                code: 65,
                x: 1.0,
                y: 1.0,
                advance: 6.0,
                x_scale: 1.0,
            }],
            transform: zpdf_core::Matrix::identity(),
            paint: Paint::Solid(Color::black()),
            alpha: 1.0,
            overprint: None,
            h_scale: 1.0,
        };
        renderer
            .execute(&RenderCommand::DrawGlyphRun(glyph_run))
            .unwrap();
        let rec = renderer
            .recording_non_isolated
            .as_ref()
            .expect("still tracking nesting until matching pop");
        assert!(
            rec.cmds.is_empty() && rec.cmds.capacity() == 0,
            "saved draws must be released once deadline fires (len={}, cap={})",
            rec.cmds.len(),
            rec.cmds.capacity()
        );
        renderer.execute(&RenderCommand::PopBlendGroup).unwrap();
        assert!(renderer.recording_non_isolated.is_none());
        assert!(renderer.end_page().is_ok());
    }

    #[test]
    fn document_soft_mask_cache_limit_is_enforced() {
        let limits = ParseLimits {
            max_softmask_cache_bytes: 3,
            ..ParseLimits::default()
        };
        let mut renderer = CpuRenderer::new().with_limits(&limits);
        renderer
            .begin_page(&PageRenderInfo {
                page_rect: Rect::new(0.0, 0.0, 2.0, 2.0),
                scale: 1.0,
                background: Color::white(),
            })
            .unwrap();
        let mask = SoftMask {
            kind: SoftMaskKind::Alpha,
            commands: Arc::new(DisplayList::new(Rect::new(0.0, 0.0, 2.0, 2.0))),
            offset: (0.0, 0.0),
            backdrop_luma: 0.0,
            transfer: None,
        };
        assert_eq!(renderer.soft_mask_plane(&mask).unwrap().len(), 4);
        assert!(renderer.soft_mask_planes.is_empty());
        assert_eq!(renderer.soft_mask_cache_bytes, 0);
    }

    #[test]
    fn end_page_transfers_pixels_without_a_full_raster_copy() {
        let mut renderer = CpuRenderer::new();
        renderer
            .begin_page(&PageRenderInfo {
                page_rect: Rect::new(0.0, 0.0, 8.0, 8.0),
                scale: 1.0,
                background: Color::white(),
            })
            .unwrap();
        let before = renderer.pixmap.as_ref().unwrap().data().as_ptr();
        let page = renderer.end_page().unwrap();
        assert_eq!(
            before,
            page.data.as_ptr(),
            "Pixmap allocation should be moved"
        );
    }

    #[test]
    fn malformed_image_is_ignored_without_panicking() {
        let mut images = ImageCache::new();
        let image_id = images.insert(DecodedImage {
            width: 10,
            height: 10,
            data: vec![0; 3],
            has_alpha: false,
            is_image_mask: false,
            premultiplied: false,
        });
        let mut renderer = CpuRenderer::new().with_images(&images);
        renderer
            .begin_page(&PageRenderInfo {
                page_rect: Rect::new(0.0, 0.0, 10.0, 10.0),
                scale: 1.0,
                background: Color::white(),
            })
            .unwrap();
        renderer
            .execute(&RenderCommand::DrawImage(ImageDraw {
                image_id,
                transform: Matrix::identity(),
                alpha: 1.0,
                is_image_mask: false,
                interpolate: false,
            }))
            .unwrap();
        let page = renderer.end_page().unwrap();
        assert_eq!(px(&page, 5, 5), [255, 255, 255, 255]);
    }

    #[test]
    fn repeated_image_minification_reuses_box_filter_result() {
        let mut images = ImageCache::new();
        let image_id = images.insert(DecodedImage {
            width: 100,
            height: 100,
            data: vec![255; 100 * 100 * 4],
            has_alpha: false,
            is_image_mask: false,
            premultiplied: false,
        });
        let mut renderer = CpuRenderer::new().with_images(&images);
        renderer
            .begin_page(&PageRenderInfo {
                page_rect: Rect::new(0.0, 0.0, 10.0, 10.0),
                scale: 1.0,
                background: Color::white(),
            })
            .unwrap();
        let draw = RenderCommand::DrawImage(ImageDraw {
            image_id,
            transform: Matrix::identity(),
            alpha: 1.0,
            is_image_mask: false,
            interpolate: false,
        });
        renderer.execute(&draw).unwrap();
        renderer.execute(&draw).unwrap();
        assert_eq!(renderer.downscaled_images.len(), 1);
    }

    #[test]
    fn clip_memory_budget_degrades_to_a_skipped_frame() {
        let mut renderer = CpuRenderer::new();
        renderer
            .begin_page(&PageRenderInfo {
                page_rect: Rect::new(0.0, 0.0, 10.0, 10.0),
                scale: 1.0,
                background: Color::white(),
            })
            .unwrap();
        renderer.clip_mask_bytes = MAX_CLIP_MASK_BYTES;
        let mut path = Path::new();
        path.rect(Rect::new(0.0, 0.0, 5.0, 5.0));
        renderer.push_clip(&path, &FillRule::NonZero);
        assert!(matches!(
            renderer.clip_stack.last(),
            Some(ClipFrame::Skipped)
        ));
    }

    fn render_with_clip_budget(
        dl: &DisplayList,
        scale: f32,
        initial_clip_mask_bytes: u64,
        initial_clip_pixel_spent: u64,
    ) -> RenderedPage {
        let mut renderer = CpuRenderer::new();
        renderer
            .begin_page(&PageRenderInfo {
                page_rect: dl.page_rect,
                scale,
                background: Color::white(),
            })
            .expect("begin_page");
        renderer.clip_mask_bytes = initial_clip_mask_bytes;
        renderer.clip_pixel_spent = initial_clip_pixel_spent;
        for cmd in &dl.commands {
            renderer.execute(cmd).expect("execute");
        }
        renderer.end_page().expect("end_page")
    }

    #[test]
    fn clip_elision_preserves_clip_memory_and_pixel_work_budgets_for_later_clips() {
        use zpdf_content::interpreter::ContentInterpreter;

        let page = Rect::new(0.0, 0.0, 100.0, 100.0);
        // Outer full-page clip + redundant covering full-page clip + genuine
        // half-page clip (x = 0..50) + full-page red fill.
        let content =
            b"q 0 0 100 100 re W n 0 0 100 100 re W n 0 0 50 100 re W n 1 0 0 rg 0 0 100 100 re f Q";
        let retained_dl = ContentInterpreter::new(page).interpret(content);
        let elided_dl = ContentInterpreter::new(page)
            .with_clip_elision_scale(1.0)
            .interpret(content);

        let retained_clips = retained_dl
            .commands
            .iter()
            .filter(|c| matches!(c, RenderCommand::PushClip { .. }))
            .count();
        let elided_clips = elided_dl
            .commands
            .iter()
            .filter(|c| matches!(c, RenderCommand::PushClip { .. }))
            .count();
        assert_eq!(retained_clips, 3);
        assert_eq!(elided_clips, 2);

        // Within full budgets, retained and elided renders are byte-identical
        // and both enforce the half-page clip (left red, right white).
        let unconstrained_retained = render_with_clip_budget(&retained_dl, 1.0, 0, 0);
        let unconstrained_elided = render_with_clip_budget(&elided_dl, 1.0, 0, 0);
        assert_eq!(unconstrained_elided.data, unconstrained_retained.data);
        assert_eq!(px(&unconstrained_elided, 25, 50), [255, 0, 0, 255]);
        assert_eq!(px(&unconstrained_elided, 75, 50), [255, 255, 255, 255]);

        // Mask-memory budget boundary (analogous to 8000x8000 where 2 live
        // masks fit in MAX_CLIP_MASK_BYTES and a 3rd does not): 100x100 =
        // 10_000 bytes/mask, so leaving 20_000 bytes lets 2 live masks succeed.
        // Retained spends both on clips 1 & 2 and skips clip 3 (overdrawing
        // the right half); elided avoids allocating clip 2, enforces clip 3,
        // and matches the unconstrained PDF-spec render byte-for-byte.
        let mask_bytes = 100 * 100;
        let mem_retained =
            render_with_clip_budget(&retained_dl, 1.0, MAX_CLIP_MASK_BYTES - 2 * mask_bytes, 0);
        let mem_elided =
            render_with_clip_budget(&elided_dl, 1.0, MAX_CLIP_MASK_BYTES - 2 * mask_bytes, 0);
        assert_eq!(px(&mem_retained, 75, 50), [255, 0, 0, 255]);
        assert_eq!(px(&mem_elided, 25, 50), [255, 0, 0, 255]);
        assert_eq!(px(&mem_elided, 75, 50), [255, 255, 255, 255]);
        assert_eq!(mem_elided.data, unconstrained_retained.data);

        // Cumulative pixel-work budget boundary: each new full-page clip
        // charges 10_000 (mask zero/alloc) + 10_000 (fill extent) = 20_000 px.
        // Leaving 40_000 px exhausts MAX_CLIP_PIXEL_WORK after clips 1 & 2 in
        // the retained stream so clip 3 is skipped, while eliding clip 2 leaves
        // room for clip 3 and matches the unconstrained render byte-for-byte.
        let full_clip_work = 2 * mask_bytes;
        let work_retained = render_with_clip_budget(
            &retained_dl,
            1.0,
            0,
            MAX_CLIP_PIXEL_WORK - 2 * full_clip_work,
        );
        let work_elided =
            render_with_clip_budget(&elided_dl, 1.0, 0, MAX_CLIP_PIXEL_WORK - 2 * full_clip_work);
        assert_eq!(px(&work_retained, 75, 50), [255, 0, 0, 255]);
        assert_eq!(px(&work_elided, 25, 50), [255, 0, 0, 255]);
        assert_eq!(px(&work_elided, 75, 50), [255, 255, 255, 255]);
        assert_eq!(work_elided.data, unconstrained_retained.data);

        // Once the elided stream itself exhausts either budget on clip 2
        // (`0 0 50 100`), a later nested clip covering clip 2 (`0 0 60 100`)
        // would also be skipped in the retained stream, so both streams stay
        // byte-identical (elision never drops a clip that retained enforces).
        let post_budget_content =
            b"q 0 0 100 100 re W n 0 0 50 100 re W n 0 0 60 100 re W n 1 0 0 rg 0 0 100 100 re f Q";
        let post_retained_dl = ContentInterpreter::new(page).interpret(post_budget_content);
        let post_elided_dl = ContentInterpreter::new(page)
            .with_clip_elision_scale(1.0)
            .interpret(post_budget_content);

        let post_mem_retained =
            render_with_clip_budget(&post_retained_dl, 1.0, MAX_CLIP_MASK_BYTES - mask_bytes, 0);
        let post_mem_elided =
            render_with_clip_budget(&post_elided_dl, 1.0, MAX_CLIP_MASK_BYTES - mask_bytes, 0);
        assert_eq!(post_mem_elided.data, post_mem_retained.data);

        let post_work_retained = render_with_clip_budget(
            &post_retained_dl,
            1.0,
            0,
            MAX_CLIP_PIXEL_WORK - full_clip_work,
        );
        let post_work_elided = render_with_clip_budget(
            &post_elided_dl,
            1.0,
            0,
            MAX_CLIP_PIXEL_WORK - full_clip_work,
        );
        assert_eq!(post_work_elided.data, post_work_retained.data);
    }

    #[test]
    fn budgeted_renderer_still_unwinds_an_open_blend_group() {
        let mut renderer = CpuRenderer::new();
        renderer
            .begin_page(&PageRenderInfo {
                page_rect: Rect::new(0.0, 0.0, 10.0, 10.0),
                scale: 1.0,
                background: Color::white(),
            })
            .unwrap();
        renderer
            .execute(&RenderCommand::PushBlendGroup {
                blend_mode: BlendMode::Normal,
                isolated: true,
                knockout: false,
                bounds: Rect::new(0.0, 0.0, 10.0, 10.0),
                alpha: 1.0,
                mask: None,
            })
            .unwrap();
        renderer.over_budget = true;
        renderer.execute(&RenderCommand::PopBlendGroup).unwrap();
        assert!(renderer.blend_stack.is_empty());
        assert!(renderer.end_page().is_ok());
    }

    fn stroke_cmd(path: Path, style: StrokeStyle) -> RenderCommand {
        RenderCommand::StrokePath {
            path,
            style,
            paint: Paint::Solid(Color::rgb(0.0, 0.0, 0.0)),
            alpha: 1.0,
            overprint: None,
        }
    }

    fn render(dl: &DisplayList, scale: f32) -> RenderedPage {
        CpuRenderer::new()
            .render_display_list(dl, scale)
            .expect("render")
    }

    #[test]
    fn transformed_dash_gap_clips_everything_until_pop() {
        for width in [0.0, 4.0] {
            let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 32.0, 32.0));
            dl.push(RenderCommand::PushClip {
                path: rect_path(0.0, 0.0, 16.0, 32.0),
                rule: FillRule::NonZero,
            });
            dl.push(RenderCommand::PushClipStroke {
                path: line_path(10.0, 16.0, 11.0, 16.0),
                style: StrokeStyle {
                    width,
                    transform: Some([1.0, 0.0, 0.0, 0.25]),
                    dash: Some(DashPattern {
                        array: vec![20.0, 20.0],
                        phase: 25.0,
                    }),
                    ..Default::default()
                },
            });
            dl.push(fill_cmd(0.0, 0.0, 32.0, 32.0));
            dl.push(RenderCommand::PopClip);
            dl.push(fill_cmd(0.0, 0.0, 32.0, 4.0));
            dl.push(RenderCommand::PopClip);
            let page = render(&dl, 1.0);
            assert_eq!(px(&page, 8, 16), [255; 4], "width={width}");
            assert_eq!(px(&page, 8, 30), [0, 0, 0, 255]);
            assert_eq!(px(&page, 24, 30), [255; 4]);
        }
    }

    #[test]
    fn hairline_dash_budget_preserves_earlier_runs_and_limits_the_clip() {
        let mut path = Path::new();
        for i in 0..201 {
            let x = 2.5 + 4.0 * i as f64;
            path.move_to(Point::new(x, 0.0));
            path.line_to(Point::new(x, 1000.0));
        }
        let style = StrokeStyle {
            width: 0.0,
            transform: Some([1.0, 0.0, 0.0, 0.25]),
            dash: Some(DashPattern {
                array: vec![4.0, 4.0],
                phase: 0.0,
            }),
            ..Default::default()
        };
        for clip in [false, true] {
            let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 1000.0, 1000.0));
            if clip {
                dl.push(RenderCommand::PushClipStroke {
                    path: path.clone(),
                    style: style.clone(),
                });
                dl.push(fill_cmd(0.0, 0.0, 1000.0, 1000.0));
                dl.push(RenderCommand::PopClip);
            } else {
                dl.push(stroke_cmd(path.clone(), style.clone()));
            }
            let page = render(&dl, 1.0);
            for x in [2, 798] {
                assert_eq!(px(&page, x, 999)[0], 0, "clip={clip} x={x}");
                assert_eq!(px(&page, x, 998)[0], 255, "clip={clip} x={x}");
            }
            assert_eq!(px(&page, 802, 999)[0], 0, "last line must survive");
            assert_eq!(px(&page, 801, 999)[0], 255, "must not leak between lines");
            assert_eq!(px(&page, 900, 500)[0], 255, "must not leak across the page");
        }
    }

    #[test]
    fn hairline_dash_budget_keeps_zero_length_butt_runs_empty() {
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        dl.push(RenderCommand::PushClipStroke {
            path: line_path(20.5, 0.0, 20.5, 100.0),
            style: StrokeStyle {
                width: 0.0,
                cap: LineCap::Butt,
                transform: Some([1.0, 0.0, 0.0, 0.25]),
                dash: Some(DashPattern {
                    array: vec![0.0, 0.001],
                    phase: 0.0,
                }),
                ..Default::default()
            },
        });
        dl.push(fill_cmd(0.0, 0.0, 100.0, 100.0));
        dl.push(RenderCommand::PopClip);
        let page = render(&dl, 1.0);
        assert_eq!(px(&page, 20, 50), [255; 4]);
        assert_eq!(px(&page, 50, 50), [255; 4]);
    }

    #[test]
    fn deferred_positive_dashes_clip_before_outlining() {
        for (start, first) in [(-1_200_000, true), (-1_200_001, false)] {
            let content = format!("2 0 0 .5 0 0 cm 2 w [1 1] 0 d 10 {start} m 10 1200000 l S");
            let dl = zpdf_content::interpreter::ContentInterpreter::new(Rect::new(
                0.0, 0.0, 100.0, 100.0,
            ))
            .with_anisotropic_stroke_point_limit(0)
            .interpret(content.as_bytes());
            let [RenderCommand::StrokePath { path, style, .. }] = dl.commands.as_slice() else {
                panic!("expected a deferred stroke");
            };
            let mut clipped = DisplayList::new(dl.page_rect);
            clipped.push(RenderCommand::PushClipStroke {
                path: path.clone(),
                style: style.clone(),
            });
            clipped.push(fill_cmd(0.0, 0.0, 100.0, 100.0));
            clipped.push(RenderCommand::PopClip);
            for list in [&dl, &clipped] {
                let page = render(list, 2.0);
                for y in 0..200 {
                    assert_eq!(
                        px(&page, 40, 199 - y)[0] < 128,
                        (y % 2 == 0) == first,
                        "start={start} y={y}"
                    );
                    assert_eq!(px(&page, 45, 199 - y), [255; 4]);
                }
            }
        }
    }

    #[test]
    fn long_transformed_hairlines_keep_visible_dashes_and_phase() {
        for clip in [false, true] {
            for (start, first) in [(-600_000.0, true), (-600_000.5, false)] {
                let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
                let path = line_path(20.25, start, 20.25, 600_000.0);
                let style = StrokeStyle {
                    width: 0.0,
                    transform: Some([1.0, 0.0, 0.0, 0.25]),
                    dash: Some(DashPattern {
                        array: vec![2.0, 2.0],
                        phase: 0.0,
                    }),
                    ..Default::default()
                };
                if clip {
                    dl.push(RenderCommand::PushClipStroke { path, style });
                    dl.push(fill_cmd(0.0, 0.0, 100.0, 100.0));
                    dl.push(RenderCommand::PopClip);
                } else {
                    dl.push(stroke_cmd(path, style));
                }
                // At 2x zoom both endpoints exceed the device coordinate limit.
                let page = render(&dl, 2.0);
                for y in 0..200 {
                    assert_eq!(
                        px(&page, 40, 199 - y)[0] < 128,
                        (y % 2 == 0) == first,
                        "clip={clip}, start={start}, y={y}"
                    );
                }
            }
        }
    }

    #[test]
    fn sparse_hairline_dashes_also_clip_before_device_limits() {
        let path = line_path(20.5, -2_000_000.0, 20.5, 2_000_000.0);
        let style = StrokeStyle {
            width: 0.0,
            transform: Some([1.0, 0.0, 0.0, 0.25]),
            dash: Some(DashPattern {
                array: vec![8_000_000.0, 8_000_000.0],
                phase: 0.0,
            }),
            ..Default::default()
        };
        let mut dl = DisplayList::new(Rect::new(0.0, -50.0, 100.0, 50.0));
        dl.push(stroke_cmd(path, style));
        let page = render(&dl, 1.0);
        assert_eq!(px(&page, 20, 75), [0, 0, 0, 255]);
        assert_eq!(px(&page, 20, 25), [255; 4]);
    }

    #[test]
    fn transformed_zero_length_butt_clip_is_empty() {
        assert_empty_butt_clip(&line_path(10.0, 10.0, 10.0, 10.0), None);
    }

    #[test]
    fn transformed_zero_length_butt_dashes_clip_to_nothing() {
        assert_empty_butt_clip(
            &line_path(2.0, 10.0, 30.0, 10.0),
            Some(DashPattern {
                array: vec![0.0, 4.0],
                phase: 0.0,
            }),
        );
    }

    fn assert_empty_butt_clip(path: &Path, dash: Option<DashPattern>) {
        let style = StrokeStyle {
            width: 4.0,
            cap: LineCap::Butt,
            transform: Some([1.0, 0.0, 0.0, 0.25]),
            dash,
            ..Default::default()
        };
        for glyph in [None, Some(Matrix::scale(0.5, 1.5))] {
            let mut renderer = CpuRenderer::new();
            renderer
                .begin_page(&PageRenderInfo {
                    page_rect: Rect::new(0.0, 0.0, 32.0, 32.0),
                    scale: 1.0,
                    background: Color::white(),
                })
                .unwrap();
            renderer.push_clip(&rect_path(0.0, 0.0, 16.0, 32.0), &FillRule::NonZero);
            renderer.push_transformed_clip_stroke(path, &style, glyph.as_ref());
            assert!(renderer
                .current_clip
                .as_ref()
                .unwrap()
                .data()
                .iter()
                .all(|&a| a == 0));
            renderer.execute(&fill_cmd(0.0, 0.0, 32.0, 32.0)).unwrap();
            renderer.pop_clip();
            renderer.execute(&fill_cmd(0.0, 0.0, 32.0, 4.0)).unwrap();
            renderer.pop_clip();
            let page = renderer.end_page().unwrap();
            assert_eq!(px(&page, 8, 16), [255; 4], "glyph={glyph:?}");
            assert_eq!(px(&page, 8, 30), [0, 0, 0, 255]);
            assert_eq!(px(&page, 24, 30), [255; 4]);
        }
        let round = StrokeStyle {
            cap: LineCap::Round,
            ..style
        };
        assert!(matches!(
            CpuRenderer::new().transformed_stroke_geometry(path, &round, None),
            Some(StrokeGeometry::Outline(_))
        ));
    }

    #[test]
    fn rejected_stroke_geometry_keeps_the_previous_clip() {
        let mut renderer = CpuRenderer::new();
        renderer
            .begin_page(&PageRenderInfo {
                page_rect: Rect::new(0.0, 0.0, 32.0, 32.0),
                scale: 1.0,
                background: Color::white(),
            })
            .unwrap();
        renderer.push_clip(&rect_path(0.0, 0.0, 16.0, 32.0), &FillRule::NonZero);
        // A drawable centerline with an out-of-range outline must be skipped.
        renderer.push_clip_stroke(
            &line_path(0.0, 16.0, 32.0, 16.0),
            &StrokeStyle {
                width: 1e8,
                transform: Some([1.0, 0.0, 0.0, 0.25]),
                ..Default::default()
            },
        );
        assert!(matches!(
            renderer.clip_stack.last(),
            Some(ClipFrame::Skipped)
        ));
        renderer.pop_clip();
        renderer.push_clip_stroke(
            &line_path(0.0, 16.0, 32.0, 16.0),
            &StrokeStyle {
                width: 4.0,
                transform: Some([1.0, 0.0, 0.0, 0.25]),
                dash: Some(DashPattern {
                    array: vec![0.000001],
                    phase: 0.0,
                }),
                ..Default::default()
            },
        );
        assert!(matches!(
            renderer.clip_stack.last(),
            Some(ClipFrame::Skipped)
        ));
        renderer.execute(&fill_cmd(0.0, 0.0, 32.0, 32.0)).unwrap();
        renderer.pop_clip();
        renderer.pop_clip();
        let page = renderer.end_page().unwrap();
        assert_eq!(px(&page, 8, 16), [0, 0, 0, 255]);
        assert_eq!(px(&page, 24, 16), [255; 4]);
    }

    #[test]
    fn rotated_tile_composes_pen_for_strokes_and_stroke_clips() {
        let rect = Rect::new(0.0, 0.0, 100.0, 100.0);
        let rotation = Matrix::new(0.0, 1.0, -1.0, 0.0, 100.0, 0.0);
        for clip in [false, true] {
            let mut cell = DisplayList::new(rect);
            let path = line_path(10.0, 50.0, 90.0, 50.0);
            let style = StrokeStyle {
                width: 20.0,
                transform: Some([1.0, 0.0, 0.0, 0.25]),
                dash: Some(DashPattern {
                    array: vec![20.0, 20.0],
                    phase: 0.0,
                }),
                ..Default::default()
            };
            if clip {
                cell.push(RenderCommand::PushClipStroke { path, style });
                cell.push(fill_cmd(0.0, 0.0, 100.0, 100.0));
                cell.push(RenderCommand::PopClip);
            } else {
                cell.push(stroke_cmd(path, style));
            }
            let mapped = transform_display_list_for_cpu(&cell, &rotation, 1.0, &mut HashMap::new());
            let page = render(&mapped, 1.0);
            assert_eq!(px(&page, 50, 82), [0, 0, 0, 255], "clip={clip}");
            assert_eq!(px(&page, 55, 82), [255; 4], "clip={clip}");
            assert_eq!(px(&page, 50, 62), [255; 4], "clip={clip}");
        }
    }

    #[test]
    fn type3_pen_and_dashes_are_applied_before_glyph_placement() {
        let mut renderer = CpuRenderer::new();
        renderer
            .begin_page(&PageRenderInfo {
                page_rect: Rect::new(0.0, 0.0, 100.0, 100.0),
                scale: 1.0,
                background: Color::white(),
            })
            .unwrap();
        let glyph = Matrix::scale(1e-6, 1e-6);
        let style = StrokeStyle {
            width: 2e7,
            transform: Some([1.0, 0.0, 0.0, 0.25]),
            ..Default::default()
        };
        let path = line_path(2e7, 2.5e7, 8e7, 2.5e7);
        let Some(StrokeGeometry::Outline(outline)) =
            renderer.transformed_stroke_geometry(&path, &style, Some(&glyph))
        else {
            panic!("expected deferred Type 3 outline")
        };
        assert!((outline.bounds().height() - 5.0).abs() < 0.01);
        renderer.push_transformed_clip_stroke(&path, &style, Some(&glyph));
        renderer.execute(&fill_cmd(0.0, 0.0, 100.0, 100.0)).unwrap();
        renderer.pop_clip();

        let dashed = StrokeStyle {
            width: 0.0,
            dash: Some(DashPattern {
                array: vec![20.0, 20.0],
                phase: 0.0,
            }),
            ..style
        };
        let vertical = line_path(10.5, 10.0, 10.5, 90.0);
        renderer.push_transformed_clip_stroke(&vertical, &dashed, Some(&Matrix::identity()));
        renderer.execute(&fill_cmd(0.0, 0.0, 100.0, 100.0)).unwrap();
        renderer.pop_clip();
        let page = renderer.end_page().unwrap();
        assert_eq!(px(&page, 50, 75), [0, 0, 0, 255]);
        assert_eq!(px(&page, 50, 80), [255; 4]);
        assert_eq!(px(&page, 10, 87), [0, 0, 0, 255]);
        assert_eq!(px(&page, 10, 82), [255; 4]);
    }

    #[test]
    fn hairline_stroke_clamps_to_one_device_pixel() {
        // 0.05pt stroke at scale 1 → clamped to 1px. Centered at device y=10.5,
        // it covers row 10 fully; without the clamp the row stays ~95% white.
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 20.0, 20.0));
        let style = StrokeStyle {
            width: 0.05,
            ..Default::default()
        };
        dl.push(stroke_cmd(line_path(2.0, 9.5, 18.0, 9.5), style));
        let page = render(&dl, 1.0);
        let p = px(&page, 10, 10);
        assert!(p[0] < 60, "hairline row should be dark, got {p:?}");
    }

    #[test]
    fn dash_pattern_produces_gaps() {
        // [4 on, 4 off] along y=9.5 (device row 10): on [0,4), [8,12), [16,20).
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 20.0, 20.0));
        let style = StrokeStyle {
            width: 2.0,
            dash: Some(DashPattern {
                array: vec![4.0, 4.0],
                phase: 0.0,
            }),
            ..Default::default()
        };
        dl.push(stroke_cmd(line_path(0.0, 9.5, 20.0, 9.5), style));
        let page = render(&dl, 1.0);
        let on = px(&page, 2, 10);
        let off = px(&page, 6, 10);
        assert!(on[0] < 60, "dash 'on' segment should be dark, got {on:?}");
        assert!(
            off[0] > 200,
            "dash 'off' gap should stay white, got {off:?}"
        );
    }

    #[test]
    fn odd_dash_array_repeats_like_doubled() {
        // PDF [4] == 4 on / 4 off (tiny-skia needs the doubled even array).
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 20.0, 20.0));
        let style = StrokeStyle {
            width: 2.0,
            dash: Some(DashPattern {
                array: vec![4.0],
                phase: 0.0,
            }),
            ..Default::default()
        };
        dl.push(stroke_cmd(line_path(0.0, 9.5, 20.0, 9.5), style));
        let page = render(&dl, 1.0);
        assert!(px(&page, 2, 10)[0] < 60);
        assert!(px(&page, 6, 10)[0] > 200);
    }

    #[test]
    fn degenerate_dash_strokes_solid() {
        // All-zero array is invalid → solid stroke, no gaps.
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 20.0, 20.0));
        let style = StrokeStyle {
            width: 2.0,
            dash: Some(DashPattern {
                array: vec![0.0, 0.0],
                phase: 0.0,
            }),
            ..Default::default()
        };
        dl.push(stroke_cmd(line_path(0.0, 9.5, 20.0, 9.5), style));
        let page = render(&dl, 1.0);
        assert!(px(&page, 6, 10)[0] < 60, "degenerate dash must draw solid");
    }

    #[test]
    fn raster_dims_use_ceil() {
        // 595x842pt (A4) at 110 DPI: 909.03x1286.6 → 910x1287 (pdfium parity).
        let dl = DisplayList::new(Rect::new(0.0, 0.0, 595.0, 842.0));
        let page = render(&dl, 110.0 / 72.0);
        assert_eq!((page.width, page.height), (910, 1287));

        // Exact integer sizes are unchanged by ceil().
        let dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 50.0));
        let page = render(&dl, 2.0);
        assert_eq!((page.width, page.height), (200, 100));
    }

    #[test]
    fn page_rect_origin_offsets_geometry() {
        // CropBox-style rect (100,50)-(120,70): raster is 20x20 and content is
        // positioned relative to the rect origin.
        let mut dl = DisplayList::new(Rect::new(100.0, 50.0, 120.0, 70.0));
        let mut path = Path::new();
        path.rect(Rect::new(105.0, 55.0, 115.0, 65.0));
        dl.push(RenderCommand::FillPath {
            path,
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::rgb(1.0, 0.0, 0.0)),
            alpha: 1.0,
            overprint: None,
        });
        let page = render(&dl, 1.0);
        assert_eq!((page.width, page.height), (20, 20));
        let center = px(&page, 10, 10);
        assert!(
            center[0] > 200 && center[1] < 60,
            "center red, got {center:?}"
        );
        let corner = px(&page, 2, 2);
        assert!(
            corner[0] > 200 && corner[1] > 200,
            "corner white, got {corner:?}"
        );
    }

    #[test]
    fn move_only_clip_hides_paint_until_restore() {
        for clip in ["4 4 m W", "1 1 m 4 4 m W*"] {
            let content = format!(
                "q 0 0 8 16 re W n q {clip} n 0 0 16 16 re f Q \
                 1 0 0 rg 0 0 16 4 re f Q"
            );
            let dl =
                zpdf_content::interpreter::ContentInterpreter::new(Rect::new(0.0, 0.0, 16.0, 16.0))
                    .interpret(content.as_bytes());
            let page = render(&dl, 1.0);
            assert_eq!(px(&page, 4, 8), [255; 4], "{clip}");
            assert_eq!(px(&page, 4, 14), [255, 0, 0, 255], "{clip}");
            assert_eq!(px(&page, 12, 14), [255; 4], "{clip}");
        }
    }

    #[test]
    fn move_only_stroke_clip_has_no_round_cap() {
        let mut path = Path::new();
        path.move_to(Point::new(4.0, 4.0));
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 8.0, 8.0));
        dl.push(RenderCommand::PushClipStroke {
            path,
            style: StrokeStyle {
                width: 4.0,
                cap: LineCap::Round,
                ..Default::default()
            },
        });
        dl.push(fill_cmd(0.0, 0.0, 8.0, 8.0));
        dl.push(RenderCommand::PopClip);
        assert!(render(&dl, 1.0).data.iter().all(|&byte| byte == 255));
    }

    #[test]
    fn clip_mask_is_antialiased() {
        // Clip to the lower-left triangle, fill black: the diagonal edge passes
        // through pixel (10,10) at 50% coverage — AA must leave it mid-gray.
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 20.0, 20.0));
        let mut tri = Path::new();
        tri.move_to(Point::new(0.0, 0.0));
        tri.line_to(Point::new(20.0, 0.0));
        tri.line_to(Point::new(0.0, 20.0));
        tri.close();
        dl.push(RenderCommand::PushClip {
            path: tri,
            rule: FillRule::NonZero,
        });
        let mut full = Path::new();
        full.rect(Rect::new(0.0, 0.0, 20.0, 20.0));
        dl.push(RenderCommand::FillPath {
            path: full,
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::rgb(0.0, 0.0, 0.0)),
            alpha: 1.0,
            overprint: None,
        });
        dl.push(RenderCommand::PopClip);
        let page = render(&dl, 1.0);
        let edge = px(&page, 10, 10);
        assert!(
            edge[0] > 30 && edge[0] < 225,
            "clip edge should be AA gray, got {edge:?}"
        );
    }

    #[test]
    fn image_upscale_respects_interpolate_flag() {
        // 2x2 black/white checker scaled to 20x20:
        // - `/Interpolate false` (default) uses nearest-neighbour so every
        //   pixel stays crisp pure black or pure white.
        // - `/Interpolate true` uses bilinear so the center interpolates to
        //   mid-gray.
        let mut images = ImageCache::new();
        #[rustfmt::skip]
        let data = vec![
            0, 0, 0, 255,        255, 255, 255, 255,
            255, 255, 255, 255,  0, 0, 0, 255,
        ];
        let id = images.insert(DecodedImage {
            width: 2,
            height: 2,
            data,
            has_alpha: false,
            is_image_mask: false,
            premultiplied: true,
        });

        let mut nearest_dl = DisplayList::new(Rect::new(0.0, 0.0, 20.0, 20.0));
        nearest_dl.push(RenderCommand::DrawImage(ImageDraw {
            image_id: id,
            transform: Matrix::new(20.0, 0.0, 0.0, 20.0, 0.0, 0.0),
            alpha: 1.0,
            is_image_mask: false,
            interpolate: false,
        }));
        let nearest_page = CpuRenderer::new()
            .with_images(&images)
            .render_display_list(&nearest_dl, 1.0)
            .expect("render nearest");
        for y in 0..20 {
            for x in 0..20 {
                let p = px(&nearest_page, x, y);
                assert!(
                    p[0] == 0 || p[0] == 255,
                    "nearest magnification must stay crisp at ({x},{y}), got {p:?}"
                );
            }
        }
        assert_eq!(px(&nearest_page, 2, 2), [0, 0, 0, 255]);
        assert_eq!(px(&nearest_page, 17, 2), [255, 255, 255, 255]);

        let mut bilinear_dl = DisplayList::new(Rect::new(0.0, 0.0, 20.0, 20.0));
        bilinear_dl.push(RenderCommand::DrawImage(ImageDraw {
            image_id: id,
            transform: Matrix::new(20.0, 0.0, 0.0, 20.0, 0.0, 0.0),
            alpha: 1.0,
            is_image_mask: false,
            interpolate: true,
        }));
        let bilinear_page = CpuRenderer::new()
            .with_images(&images)
            .render_display_list(&bilinear_dl, 1.0)
            .expect("render bilinear");
        let center = px(&bilinear_page, 10, 10);
        assert!(
            center[0] > 60 && center[0] < 200,
            "interpolated center should blend to gray, got {center:?}"
        );
    }

    #[test]
    fn fractional_minification_below_unit_scale_box_filters() {
        // 8x8 image of alternating 1px black/white columns drawn into 6x6
        // device pixels (0.75x — between 0.5x and 1.0x): the fractional box
        // filter averages overlapping source columns so interior pixels blend
        // smoothly instead of skipping columns.
        let mut images = ImageCache::new();
        let mut data = Vec::with_capacity(8 * 8 * 4);
        for _y in 0..8 {
            for x in 0..8u32 {
                let v = if x % 2 == 0 { 0u8 } else { 255u8 };
                data.extend_from_slice(&[v, v, v, 255]);
            }
        }
        let id = images.insert(DecodedImage {
            width: 8,
            height: 8,
            data,
            has_alpha: false,
            is_image_mask: false,
            premultiplied: true,
        });
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 8.0, 8.0));
        dl.push(RenderCommand::DrawImage(ImageDraw {
            image_id: id,
            transform: Matrix::new(6.0, 0.0, 0.0, 6.0, 1.0, 1.0),
            alpha: 1.0,
            is_image_mask: false,
            interpolate: false,
        }));
        let page = CpuRenderer::new()
            .with_images(&images)
            .render_display_list(&dl, 1.0)
            .expect("render");
        // Each destination pixel covers 4/3 source columns (1 full column + 1/3
        // of the adjacent opposite-color column), so no pixel can be pure black
        // or pure white.
        for x in 1..7 {
            let p = px(&page, x, 4);
            assert!(
                p[0] > 40 && p[0] < 215,
                "0.75x box-filtered column {x} should average to gray, got {p:?}"
            );
        }
    }

    #[test]
    fn strong_minification_box_filters() {
        // 16x16 image of alternating 1px black/white columns drawn into 4x4
        // device pixels (0.25x): the box pre-downscale averages every column to
        // ~50% gray; nearest/bilinear at that ratio would skip columns entirely.
        let mut images = ImageCache::new();
        let mut data = Vec::with_capacity(16 * 16 * 4);
        for _y in 0..16 {
            for x in 0..16u32 {
                let v = if x % 2 == 0 { 0u8 } else { 255u8 };
                data.extend_from_slice(&[v, v, v, 255]);
            }
        }
        let id = images.insert(DecodedImage {
            width: 16,
            height: 16,
            data,
            has_alpha: false,
            is_image_mask: false,
            premultiplied: true,
        });
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 8.0, 8.0));
        dl.push(RenderCommand::DrawImage(ImageDraw {
            image_id: id,
            transform: Matrix::new(4.0, 0.0, 0.0, 4.0, 2.0, 2.0),
            alpha: 1.0,
            is_image_mask: false,
            interpolate: false,
        }));
        let page = CpuRenderer::new()
            .with_images(&images)
            .render_display_list(&dl, 1.0)
            .expect("render");
        let inside = px(&page, 4, 4);
        assert!(
            inside[0] > 60 && inside[0] < 200,
            "minified stripes should average to gray, got {inside:?}"
        );
    }

    #[test]
    fn box_downscale_averages_blocks() {
        // 4x2 → 2x1: each output pixel averages a 2x2 block.
        let data = vec![
            0, 0, 0, 255, 255, 255, 255, 255, 100, 100, 100, 255, 200, 200, 200, 255, //
            0, 0, 0, 255, 255, 255, 255, 255, 100, 100, 100, 255, 200, 200, 200, 255,
        ];
        let out = zpdf_image::box_downscale_rgba(&data, 4, 2, 2, 1);
        assert_eq!(out.len(), 8);
        assert_eq!(out[0], 128); // round((0+255+0+255)/4)
        assert_eq!(out[4], 150); // (100+200+100+200)/4
        assert_eq!(out[3], 255);
    }

    #[test]
    fn shift_plane_right_down() {
        // 3x3 with a marker at (0,0); shift +1,+1 moves it to (1,1).
        let mut base = vec![10u8; 9];
        base[0] = 200;
        let out = shift_plane(&base, 3, 3, 1, 1, 7);
        assert_eq!(out[3 + 1], 200);
        // Vacated top row and left column take the fill value.
        assert_eq!(&out[0..3], &[7, 7, 7]);
        assert_eq!(out[3], 7);
        assert_eq!(out[6], 7);
        // Copied region keeps base values.
        assert_eq!(out[5], 10);
    }

    #[test]
    fn shift_plane_left_up() {
        let mut base = vec![10u8; 9];
        base[2 * 3 + 2] = 200; // marker at (2,2)
        let out = shift_plane(&base, 3, 3, -1, -1, 7);
        assert_eq!(out[3 + 1], 200);
        // Vacated bottom row and right column take the fill value.
        assert_eq!(&out[6..9], &[7, 7, 7]);
        assert_eq!(out[2], 7);
        assert_eq!(out[5], 7);
    }

    #[test]
    fn shift_plane_out_of_range_is_all_fill() {
        let base = vec![10u8; 9];
        assert_eq!(shift_plane(&base, 3, 3, 3, 0, 7), vec![7u8; 9]);
        assert_eq!(shift_plane(&base, 3, 3, 0, -3, 7), vec![7u8; 9]);
    }

    #[test]
    fn unpainted_value_modes() {
        let mask = |kind, backdrop_luma, transfer| SoftMask {
            kind,
            commands: std::sync::Arc::new(DisplayList::new(Rect::new(0.0, 0.0, 1.0, 1.0))),
            offset: (0.0, 0.0),
            backdrop_luma,
            transfer,
        };
        assert_eq!(unpainted_value(&mask(SoftMaskKind::Alpha, 0.5, None)), 0);
        assert_eq!(
            unpainted_value(&mask(SoftMaskKind::Luminosity, 0.5, None)),
            128
        );
        let inverting = std::sync::Arc::new(std::array::from_fn(|i| 255 - i as u8));
        assert_eq!(
            unpainted_value(&mask(SoftMaskKind::Alpha, 0.0, Some(inverting))),
            255
        );
    }

    // -- Opt-in stage timing (`StageStats`) --------------------------------
    //
    // The point of these tests is that stage timing cannot silently rot the way
    // the previous round's env-var probes did (they were deleted after the
    // investigation, so nothing caught their drift). Counters are asserted
    // exactly; wall-clock buckets are asserted non-zero on targets that have a
    // clock.

    /// zpdf-font's own fixture: glyph 1 is a rectangle, so it always yields a
    /// real outline to extract and rasterize.
    const VAR_TTF: &[u8] = include_bytes!("../../zpdf-font/tests/fixtures/var.ttf");

    fn var_fonts() -> (FontCache, zpdf_font::FontId) {
        let mut fonts = FontCache::new();
        let font = zpdf_font::LoadedFont::new_with_data(
            zpdf_font::PdfFontType::TrueType,
            "ZpdfVar".into(),
            VAR_TTF.to_vec(),
            zpdf_font::CidWidths::new(1000.0),
        );
        let id = fonts.insert("ZpdfVar".into(), font);
        (fonts, id)
    }

    /// A Type3 font whose glyph 1 is a single filled square, drawn by a content
    /// stream. Type3 glyph streams are interpreted *inside* the renderer, so they
    /// are the one content family whose painted extent is not obvious from the
    /// display list.
    fn type3_fonts() -> (FontCache, zpdf_font::FontId) {
        let mut char_procs: HashMap<String, Arc<[u8]>> = HashMap::new();
        // A 600×600 square in glyph space (the FontMatrix scales by 1/1000).
        char_procs.insert("g1".to_string(), Arc::from(&b"100 100 600 600 re f\n"[..]));
        let font = zpdf_font::LoadedFont::new_with_data(
            zpdf_font::PdfFontType::Type3 {
                font_matrix: [0.001, 0.0, 0.0, 0.001, 0.0, 0.0],
                char_procs,
                encoding: vec!["g0".into(), "g1".into()],
                widths: vec![1000.0, 1000.0],
                first_char: 0,
            },
            "ZpdfType3".into(),
            Vec::new(),
            zpdf_font::CidWidths::new(1000.0),
        );
        assert!(font.is_type3(), "the fixture must reach the Type3 path");
        let mut fonts = FontCache::new();
        let id = fonts.insert("ZpdfType3".into(), font);
        (fonts, id)
    }

    fn type3_image_fonts(stream: &[u8]) -> (FontCache, zpdf_font::FontId) {
        let mut char_procs: HashMap<String, Arc<[u8]>> = HashMap::new();
        char_procs.insert("g1".to_string(), Arc::from(stream));
        let font = zpdf_font::LoadedFont::new_with_data(
            zpdf_font::PdfFontType::Type3 {
                font_matrix: [0.001, 0.0, 0.0, 0.001, 0.0, 0.0],
                char_procs,
                encoding: vec!["g0".into(), "g1".into()],
                widths: vec![1000.0, 1000.0],
                first_char: 0,
            },
            "ZpdfType3Image".into(),
            Vec::new(),
            zpdf_font::CidWidths::new(1000.0),
        );
        let mut fonts = FontCache::new();
        let id = fonts.insert("ZpdfType3Image".into(), font);
        (fonts, id)
    }

    /// A Type 3 glyph run of `count` glyphs 1 under text matrix `tm`, 12pt.
    fn type3_run(font_id: zpdf_font::FontId, count: usize, tm: Matrix) -> RenderCommand {
        RenderCommand::DrawGlyphRun(GlyphRun {
            font_id,
            font_size: 12.0,
            glyphs: (0..count)
                .map(|k| PositionedGlyph {
                    glyph_id: 1,
                    code_len: 0,
                    code: 0,
                    x: k as f32 * 12.0,
                    y: 0.0,
                    advance: 12.0,
                    x_scale: 1.0,
                })
                .collect(),
            paint: Paint::Solid(Color::rgb(0.0, 0.0, 0.0)),
            alpha: 1.0,
            overprint: None,
            transform: tm,
            h_scale: 1.0,
        })
    }

    #[test]
    fn repeated_type3_glyphs_are_interpreted_once_per_page() {
        let (fonts, font_id) = type3_fonts();
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 20.0));
        dl.push(type3_run(
            font_id,
            5,
            Matrix::new(1.0, 0.0, 0.0, 1.0, 2.0, 2.0),
        ));
        let mut renderer = CpuRenderer::new().with_fonts(&fonts);
        let page = renderer.render_display_list(&dl, 1.0).expect("render");
        assert_eq!(renderer.type3_glyphs.len(), 1);
        // Every instance still paints: the last glyph's square at x ≈ 50..57.
        let ink = |x: u32| page.data[((14 * page.width + x) * 4) as usize] < 128;
        assert!(ink(4) && ink(53));
    }

    #[test]
    fn type3_stroke_width_follows_the_text_matrix() {
        // A 100-unit stroke in glyph space: 1.2 user units at 12pt, 12 under a
        // 10x text matrix.
        let (fonts, font_id) = type3_image_fonts(b"100 w 0 500 m 1000 500 l S");
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 200.0, 200.0));
        dl.push(type3_run(
            font_id,
            1,
            Matrix::new(10.0, 0.0, 0.0, 10.0, 20.0, 20.0),
        ));
        let page = render_backend(&dl, 1.0, Some(&fonts), None, false).0;
        // The stroke runs along page y = 20 + 60, device row 120; count its rows.
        let rows = (0..page.height)
            .filter(|&y| page.data[((y * page.width + 80) * 4) as usize] < 128)
            .count();
        assert!((11..=14).contains(&rows), "stroke covers {rows} rows");
    }

    fn rect_path(x0: f64, y0: f64, x1: f64, y1: f64) -> Path {
        let mut p = Path::new();
        p.move_to(Point::new(x0, y0));
        p.line_to(Point::new(x1, y0));
        p.line_to(Point::new(x1, y1));
        p.line_to(Point::new(x0, y1));
        p.close();
        p
    }

    fn fill_cmd(x0: f64, y0: f64, x1: f64, y1: f64) -> RenderCommand {
        RenderCommand::FillPath {
            path: rect_path(x0, y0, x1, y1),
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::rgb(0.0, 0.0, 0.0)),
            alpha: 1.0,
            overprint: None,
        }
    }

    fn glyph_run_cmd(font_id: zpdf_font::FontId) -> RenderCommand {
        RenderCommand::DrawGlyphRun(GlyphRun {
            font_id,
            font_size: 12.0,
            glyphs: vec![PositionedGlyph {
                glyph_id: 1,
                code_len: 0,
                code: 0,
                x: 0.0,
                y: 0.0,
                advance: 12.0,
                x_scale: 1.0,
            }],
            paint: Paint::Solid(Color::rgb(0.0, 0.0, 0.0)),
            alpha: 1.0,
            overprint: None,
            transform: Matrix::new(1.0, 0.0, 0.0, 1.0, 2.0, 2.0),
            h_scale: 1.0,
        })
    }

    #[test]
    fn direct_tile_replay_transforms_gradient_fills_strokes_and_glyphs() {
        let mut cell = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        let local = Matrix::new(80.0, 0.0, 0.0, 1.0, 10.0, 0.0);
        let gradient = Paint::Gradient(Arc::new(GradientPaint {
            kind: GradientKind::Linear {
                x0: 0.0,
                y0: 0.0,
                x1: 1.0,
                y1: 0.0,
            },
            transform: local,
            stops: vec![],
        }));
        for mut cmd in [
            fill_cmd(0.0, 0.0, 100.0, 100.0),
            stroke_cmd(line_path(0.0, 0.0, 100.0, 100.0), StrokeStyle::default()),
            glyph_run_cmd(0),
        ] {
            let paint = match &mut cmd {
                RenderCommand::FillPath { paint, .. } | RenderCommand::StrokePath { paint, .. } => {
                    paint
                }
                RenderCommand::DrawGlyphRun(run) => &mut run.paint,
                _ => unreachable!(),
            };
            *paint = gradient.clone();
            cell.push(cmd);
        }
        for tile in [
            Matrix::translate(100.0, 90.0),
            Matrix::new(2.0, 0.0, 0.5, 1.0, 10.0, 20.0),
        ] {
            let mapped = transform_display_list_for_cpu(&cell, &tile, 1.0, &mut HashMap::new());
            assert_eq!(mapped.commands.len(), 3);
            for cmd in &mapped.commands {
                let paint = match cmd {
                    RenderCommand::FillPath { paint, .. }
                    | RenderCommand::StrokePath { paint, .. } => paint,
                    RenderCommand::DrawGlyphRun(run) => &run.paint,
                    _ => panic!("unexpected tile command"),
                };
                let Paint::Gradient(g) = paint else {
                    panic!("lost gradient")
                };
                assert_eq!(g.transform, tile.concat(&local));
            }
        }
    }

    #[test]
    fn type3_glyph_images_use_document_pixel_limits() {
        let glyph_stream = b"BI /W 8 /H 8 /BPC 1 /IM true ID \0\0\0\0\0\0\0\0 EI";
        let (fonts, font_id) = type3_image_fonts(glyph_stream);
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 20.0, 20.0));
        dl.push(glyph_run_cmd(font_id));

        let limits = ParseLimits {
            max_image_pixels: 1,
            ..ParseLimits::default()
        };
        let page = CpuRenderer::new()
            .with_fonts(&fonts)
            .with_limits(&limits)
            .render_display_list(&dl, 1.0)
            .expect("render");
        let (pixels, remainder) = page.data.as_chunks::<4>();
        assert!(
            remainder.is_empty() && pixels.iter().all(|pixel| *pixel == [255, 255, 255, 255]),
            "the nested Type3 image must honor max_image_pixels"
        );
    }

    #[test]
    fn type3_bitmap_glyph_renders_under_normal_and_multiply_tiling_patterns() {
        // 8×8 checkerboard/solid 1-bit `/ImageMask true` glyph: top 4 rows ink (0x00 in
        // 1-bit image mask means painted sample; 0xFF means transparent), bottom 4 rows empty.
        let glyph_stream =
            b"q 1000 0 0 1000 0 0 cm BI /W 8 /H 8 /BPC 1 /IM true ID \x00\x00\x00\x00\xff\xff\xff\xff EI Q";
        let (fonts, font_id) = type3_image_fonts(glyph_stream);

        let make_tiling = |color: Color, mode: BlendMode| {
            let mut cell = DisplayList::new(Rect::new(0.0, 0.0, 4.0, 4.0));
            let mut sq = Path::new();
            sq.rect(Rect::new(0.0, 0.0, 4.0, 4.0));
            if mode != BlendMode::Normal {
                cell.push(RenderCommand::PushBlendGroup {
                    blend_mode: mode,
                    isolated: true,
                    knockout: false,
                    bounds: Rect::new(0.0, 0.0, 4.0, 4.0),
                    alpha: 1.0,
                    mask: None,
                });
            }
            cell.push(RenderCommand::FillPath {
                path: sq,
                rule: FillRule::NonZero,
                paint: Paint::Solid(color),
                alpha: 1.0,
                overprint: None,
            });
            if mode != BlendMode::Normal {
                cell.push(RenderCommand::PopBlendGroup);
            }
            Arc::new(TilingPattern {
                commands: Arc::new(cell),
                bbox: Rect::new(0.0, 0.0, 4.0, 4.0),
                x_step: 4.0,
                y_step: 4.0,
                matrix: Matrix::identity(),
                tiling_type: 1,
            })
        };

        // 1) Single-segment black Multiply tile at full opacity (fast single-pass path).
        let mul_tile = make_tiling(Color::black(), BlendMode::Multiply);
        let mut dl_mul = DisplayList::new(Rect::new(0.0, 0.0, 20.0, 20.0));
        dl_mul.push(RenderCommand::DrawGlyphRun(GlyphRun {
            font_id,
            font_size: 12.0,
            glyphs: vec![PositionedGlyph {
                glyph_id: 1,
                code_len: 1,
                code: b'A' as u32,
                x: 0.0,
                y: 0.0,
                advance: 12.0,
                x_scale: 1.0,
            }],
            paint: Paint::Tiling(mul_tile),
            alpha: 1.0,
            overprint: None,
            transform: Matrix::new(1.0, 0.0, 0.0, 1.0, 2.0, 2.0),
            h_scale: 1.0,
        }));
        let mul_page = CpuRenderer::new()
            .with_fonts(&fonts)
            .render_display_list(&dl_mul, 1.0)
            .expect("render multiply bitmap Type3");
        // Glyph spans PDF x=[2..14], y=[2..14] -> pixel x=[2..14], y=[6..18].
        // Top half of the 8×8 mask (pixel y=[6..12]) must be painted black;
        // bottom half (pixel y=[13..18]) must stay white.
        let top_mul = px(&mul_page, 8, 8);
        let bot_mul = px(&mul_page, 8, 15);
        assert!(
            top_mul[0] < 10 && top_mul[1] < 10 && top_mul[2] < 10,
            "full-opacity Multiply tiling on bitmap Type 3 glyph must paint black silhouette, got {top_mul:?}"
        );
        assert_eq!(
            bot_mul,
            [255, 255, 255, 255],
            "unmasked bottom half of bitmap Type 3 glyph must remain white"
        );

        // 2) Plain Normal red tile at full opacity (regular pattern shader path).
        let norm_tile = make_tiling(Color::rgb(1.0, 0.0, 0.0), BlendMode::Normal);
        let mut dl_norm = DisplayList::new(Rect::new(0.0, 0.0, 20.0, 20.0));
        dl_norm.push(RenderCommand::DrawGlyphRun(GlyphRun {
            font_id,
            font_size: 12.0,
            glyphs: vec![PositionedGlyph {
                glyph_id: 1,
                code_len: 1,
                code: b'A' as u32,
                x: 0.0,
                y: 0.0,
                advance: 12.0,
                x_scale: 1.0,
            }],
            paint: Paint::Tiling(norm_tile),
            alpha: 1.0,
            overprint: None,
            transform: Matrix::new(1.0, 0.0, 0.0, 1.0, 2.0, 2.0),
            h_scale: 1.0,
        }));
        let norm_page = CpuRenderer::new()
            .with_fonts(&fonts)
            .render_display_list(&dl_norm, 1.0)
            .expect("render normal bitmap Type3");
        let top_norm = px(&norm_page, 8, 8);
        let bot_norm = px(&norm_page, 8, 15);
        assert!(
            top_norm[0] > 245 && top_norm[1] < 10 && top_norm[2] < 10,
            "Normal red tiling on bitmap Type 3 glyph must paint red silhouette, got {top_norm:?}"
        );
        assert_eq!(
            bot_norm,
            [255, 255, 255, 255],
            "unmasked bottom half under Normal tiling must remain white"
        );
    }

    #[test]
    fn type3_non_mask_transparency_keeps_source_colour() {
        let mut images = ImageCache::new();
        let image_id = images.insert(DecodedImage {
            width: 1,
            height: 1,
            data: vec![0, 128, 0, 128],
            has_alpha: true,
            is_image_mask: false,
            premultiplied: true,
        });
        let draw = ImageDraw {
            image_id,
            transform: Matrix::identity(),
            alpha: 1.0,
            is_image_mask: false,
            interpolate: false,
        };
        let paint = CpuRenderer::color_to_paint(&Color::rgb(1.0, 0.0, 0.0), 1.0);
        let mut renderer = CpuRenderer::new().with_images(&images);
        renderer
            .begin_page(&PageRenderInfo {
                page_rect: Rect::new(0.0, 0.0, 1.0, 1.0),
                scale: 1.0,
                background: Color::white(),
            })
            .unwrap();
        renderer.render_type3_image(&images, &draw, &paint, 1.0);
        let pixel = px(&renderer.end_page().unwrap(), 0, 0);
        assert!(
            pixel[1] > pixel[0],
            "source green must not be tinted red: {pixel:?}"
        );
    }

    #[test]
    fn type3_mask_combines_image_and_outer_alpha() {
        let mut images = ImageCache::new();
        let image_id = images.insert(DecodedImage {
            width: 1,
            height: 1,
            data: vec![0, 0, 0, 255],
            has_alpha: true,
            is_image_mask: true,
            premultiplied: true,
        });
        let draw = ImageDraw {
            image_id,
            transform: Matrix::identity(),
            alpha: 0.5,
            is_image_mask: true,
            interpolate: false,
        };
        let paint = CpuRenderer::color_to_paint(&Color::rgb(1.0, 0.0, 0.0), 1.0);
        let mut renderer = CpuRenderer::new().with_images(&images);
        renderer
            .begin_page(&PageRenderInfo {
                page_rect: Rect::new(0.0, 0.0, 1.0, 1.0),
                scale: 1.0,
                background: Color::white(),
            })
            .unwrap();
        renderer.render_type3_image(&images, &draw, &paint, 0.5);
        let pixel = px(&renderer.end_page().unwrap(), 0, 0);
        assert!(
            (180..=205).contains(&pixel[1]),
            "both alpha values must be applied: {pixel:?}"
        );
    }

    /// One page exercising every command family, rendered with timing enabled.
    fn mixed_page_stats() -> zpdf_render::StageStats {
        let (fonts, font_id) = var_fonts();
        let mut images = ImageCache::new();
        let image_id = images.insert(DecodedImage {
            width: 4,
            height: 4,
            data: vec![128; 4 * 4 * 4],
            has_alpha: false,
            is_image_mask: false,
            premultiplied: true,
        });

        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 40.0, 40.0));
        dl.push(fill_cmd(2.0, 2.0, 12.0, 12.0));
        dl.push(fill_cmd(14.0, 2.0, 24.0, 12.0));
        dl.push(stroke_cmd(
            line_path(2.0, 20.0, 30.0, 20.0),
            StrokeStyle {
                width: 1.0,
                ..Default::default()
            },
        ));
        dl.push(RenderCommand::PushClip {
            path: rect_path(0.0, 0.0, 30.0, 30.0),
            rule: FillRule::NonZero,
        });
        dl.push(glyph_run_cmd(font_id));
        dl.push(RenderCommand::DrawImage(ImageDraw {
            image_id,
            transform: Matrix::new(10.0, 0.0, 0.0, 10.0, 2.0, 30.0),
            alpha: 1.0,
            is_image_mask: false,
            interpolate: false,
        }));
        dl.push(RenderCommand::PopClip);

        let mut renderer = CpuRenderer::new()
            .with_fonts(&fonts)
            .with_images(&images)
            .with_stage_timing(true);
        renderer.render_display_list(&dl, 1.0).expect("render");
        renderer.stage_stats().expect("timing was enabled")
    }

    #[test]
    fn stage_timing_is_off_by_default() {
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 20.0, 20.0));
        dl.push(fill_cmd(2.0, 2.0, 10.0, 10.0));
        let mut renderer = CpuRenderer::new();
        renderer.render_display_list(&dl, 1.0).expect("render");
        assert_eq!(
            renderer.stage_stats(),
            None,
            "collection must be opt-in; the production path pays nothing"
        );
    }

    #[test]
    fn stage_timing_counts_each_command_family() {
        let s = mixed_page_stats();
        assert_eq!(s.fills, 2, "two fills");
        assert_eq!(s.strokes, 1, "one stroke");
        assert_eq!(s.images, 1, "one image");
        assert_eq!(s.clips_pushed, 1, "one clip push");
        assert_eq!(s.glyphs, 1, "one glyph instance");
        assert_eq!(
            s.glyph_outlines_parsed, 1,
            "an outline font extracts one outline per glyph instance"
        );
        assert!(s.total_ns > 0, "end_page must stamp total_ns");
        assert!(!s.is_empty());
    }

    /// The split the performance notes could only infer: extracting an outline
    /// from the font program vs rasterizing it. Both must land in their own
    /// bucket, and neither may swallow the other.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn stage_timing_buckets_are_non_zero() {
        let s = mixed_page_stats();
        assert!(s.fill_ns > 0, "fill bucket: {s:?}");
        assert!(s.stroke_ns > 0, "stroke bucket: {s:?}");
        assert!(s.image_ns > 0, "image bucket: {s:?}");
        assert!(s.clip_ns > 0, "clip bucket: {s:?}");
        assert!(s.outline_parse_ns > 0, "outline-parse bucket: {s:?}");
        assert!(s.glyph_raster_ns > 0, "glyph-raster bucket: {s:?}");
        assert_eq!(s.glyph_ns(), s.outline_parse_ns + s.glyph_raster_ns);
        // Buckets are attribution, not a partition: they may overlap and need
        // not sum to the page total, but each must be smaller than it.
        for (name, ns) in [
            ("fill", s.fill_ns),
            ("stroke", s.stroke_ns),
            ("image", s.image_ns),
            ("clip", s.clip_ns),
            ("glyph", s.glyph_ns()),
            ("soft_mask", s.soft_mask_ns),
        ] {
            assert!(
                ns <= s.total_ns,
                "{name} bucket {ns}ns exceeds total {}ns",
                s.total_ns
            );
        }
    }

    /// A page with no soft mask or blend group must report zero there — the
    /// negative control, so a non-zero bucket means real work rather than a
    /// mis-attributed neighbour.
    #[test]
    fn stage_timing_soft_mask_is_zero_without_transparency() {
        let s = mixed_page_stats();
        assert_eq!(s.soft_mask_ns, 0, "no transparency on this page");
        assert_eq!(s.soft_mask_planes, 0, "no masks rasterized");
    }

    #[test]
    fn repeated_glyphs_extract_their_outline_once_per_page() {
        let (fonts, font_id) = var_fonts();
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 40.0, 40.0));
        dl.push(glyph_run_cmd(font_id));
        dl.push(glyph_run_cmd(font_id));
        dl.push(glyph_run_cmd(font_id));
        let mut renderer = CpuRenderer::new()
            .with_fonts(&fonts)
            .with_stage_timing(true);
        let first = renderer.render_display_list(&dl, 1.0).expect("first page");
        let s = renderer.stage_stats().unwrap();
        assert_eq!(s.glyphs, 3);
        assert_eq!(s.glyph_outlines_parsed, 1);

        // The next page extracts it again, and draws the same pixels.
        let second = renderer.render_display_list(&dl, 1.0).expect("second page");
        assert_eq!(renderer.stage_stats().unwrap().glyph_outlines_parsed, 1);
        assert_eq!(first.data, second.data);
    }

    /// Stats describe exactly one page: a second page must not inherit the
    /// first page's counters.
    #[test]
    fn stage_timing_resets_between_pages() {
        let (fonts, font_id) = var_fonts();
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 40.0, 40.0));
        dl.push(glyph_run_cmd(font_id));
        let mut renderer = CpuRenderer::new()
            .with_fonts(&fonts)
            .with_stage_timing(true);

        renderer.render_display_list(&dl, 1.0).expect("first page");
        assert_eq!(renderer.stage_stats().unwrap().glyphs, 1);

        // A page with only a fill: the glyph counter must come back to zero.
        let mut dl2 = DisplayList::new(Rect::new(0.0, 0.0, 40.0, 40.0));
        dl2.push(fill_cmd(2.0, 2.0, 10.0, 10.0));
        renderer
            .render_display_list(&dl2, 1.0)
            .expect("second page");
        let s = renderer.stage_stats().unwrap();
        assert_eq!(
            s.glyphs, 0,
            "second page must not inherit page one's glyphs"
        );
        assert_eq!(s.fills, 1);
        assert_eq!(s.glyph_outlines_parsed, 0);
    }

    // --- scoped blend-group composites (performance notes §14.3) -------------

    /// Device pixels of a display list's page raster.
    fn raster_pixels(dl: &DisplayList, scale: f32) -> u64 {
        let w = (dl.page_rect.width() * scale as f64).ceil().max(1.0) as u64;
        let h = (dl.page_rect.height() * scale as f64).ceil().max(1.0) as u64;
        w * h
    }

    /// How many blend groups the display list opens.
    fn group_count(dl: &DisplayList) -> u64 {
        dl.commands
            .iter()
            .filter(|c| matches!(c, RenderCommand::PushBlendGroup { .. }))
            .count() as u64
    }

    fn solid_rect(color: Color, x0: f64, y0: f64, x1: f64, y1: f64) -> RenderCommand {
        RenderCommand::FillPath {
            path: rect_path(x0, y0, x1, y1),
            rule: FillRule::NonZero,
            paint: Paint::Solid(color),
            alpha: 1.0,
            overprint: None,
        }
    }

    fn group_cmd(
        mode: BlendMode,
        isolated: bool,
        alpha: f32,
        mask: Option<SoftMask>,
    ) -> RenderCommand {
        RenderCommand::PushBlendGroup {
            blend_mode: mode,
            isolated,
            knockout: false,
            bounds: Rect::new(0.0, 0.0, 100.0, 100.0),
            alpha,
            mask,
        }
    }

    /// A fully transparent fill of the whole page.
    ///
    /// It paints nothing — a zero-alpha source leaves the destination unchanged
    /// under every blend mode — but it *is* a real draw, so a correct
    /// painted-region tracker has to widen the group's region to the whole
    /// surface. That is the lever the equivalence tests below turn: the same
    /// scene with and without this command composites the group over the whole
    /// raster and over its content alone, and the two must agree byte for byte.
    fn invisible_page_fill(dl: &DisplayList) -> RenderCommand {
        solid_rect(
            Color::rgba(0.0, 0.0, 0.0, 0.0),
            dl.page_rect.x0,
            dl.page_rect.y0,
            dl.page_rect.x1,
            dl.page_rect.y1,
        )
    }

    fn render_backend(
        dl: &DisplayList,
        scale: f32,
        fonts: Option<&FontCache>,
        images: Option<&ImageCache>,
        timing: bool,
    ) -> (RenderedPage, Option<zpdf_render::StageStats>) {
        let mut renderer = CpuRenderer::new().with_stage_timing(timing);
        if let Some(fonts) = fonts {
            renderer = renderer.with_fonts(fonts);
        }
        if let Some(images) = images {
            renderer = renderer.with_images(images);
        }
        let page = renderer.render_display_list(dl, scale).expect("render");
        (page, renderer.stage_stats())
    }

    /// Render `build(false)` and `build(true)` — one scene, with and without an
    /// invisible full-page fill inside its blend groups — and require
    /// byte-identical rasters.
    ///
    /// The fill widens every group's tracked region to the whole surface, so the
    /// `true` render composites each group the *unscoped* way (a full-raster
    /// blit: exactly the path the backend took before the region existed) while
    /// `false` takes the scoped one. If a group's tracked region ever excludes a
    /// pixel that group painted, that pixel is dropped and the rasters differ —
    /// which is what pins scoping to pixel identity rather than to "the
    /// difference is small".
    ///
    /// Also the two invariants that make such a comparison worth anything: the
    /// leak counter is zero (no painted pixel outside the composited region) and
    /// the composited region is smaller than the full raster the reference used
    /// (so the two renders really did take different paths).
    fn assert_scoped_is_pixel_identical(
        build: impl Fn(bool) -> DisplayList,
        scale: f32,
        fonts: Option<&FontCache>,
        images: Option<&ImageCache>,
    ) -> zpdf_render::StageStats {
        let scoped_dl = build(false);
        let (scoped, stats) = render_backend(&scoped_dl, scale, fonts, images, true);
        let (reference, _) = render_backend(&build(true), scale, fonts, images, false);
        assert_eq!(
            (scoped.width, scoped.height),
            (reference.width, reference.height),
            "the two renders produced different raster sizes"
        );
        if scoped.data != reference.data {
            let byte = scoped
                .data
                .iter()
                .zip(reference.data.iter())
                .position(|(a, b)| a != b)
                .unwrap_or(0);
            let pixel = byte as u32 / 4;
            panic!(
                "scoped composite differs from the full-raster composite at ({}, {}) — \
                 a painted pixel fell outside the tracked region",
                pixel % scoped.width,
                pixel / scoped.width
            );
        }

        let stats = stats.expect("timing was enabled");
        assert_eq!(
            stats.mask_composite_leak_px, 0,
            "painted pixels outside the region the composite was confined to"
        );
        // A scene where nothing composites reports a region of 0, which satisfies
        // this too — harmlessly, since there is no region to get wrong. Where the
        // scene *does* composite, this is what proves the scoping engaged.
        assert!(
            stats.mask_composite_region_px
                < raster_pixels(&scoped_dl, scale) * group_count(&scoped_dl),
            "no group was scoped (region {} px) — the comparison above is vacuous",
            stats.mask_composite_region_px
        );
        stats
    }

    /// An opaque backdrop, one transparency group, and two disjoint small rects
    /// inside it — so the region is a union, not a single draw's bounds.
    fn two_rect_group_scene(
        mode: BlendMode,
        isolated: bool,
        alpha: f32,
        filler: bool,
    ) -> DisplayList {
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        dl.push(solid_rect(
            Color::rgb(0.0, 0.0, 1.0),
            0.0,
            0.0,
            100.0,
            100.0,
        ));
        dl.push(group_cmd(mode, isolated, alpha, None));
        dl.push(solid_rect(
            Color::rgb(1.0, 0.0, 0.0),
            10.0,
            60.0,
            40.0,
            90.0,
        ));
        dl.push(solid_rect(
            Color::rgb(0.0, 1.0, 0.0),
            50.0,
            20.0,
            65.0,
            35.0,
        ));
        if filler {
            dl.push(invisible_page_fill(&dl));
        }
        dl.push(RenderCommand::PopBlendGroup);
        dl
    }

    /// Every blend mode, group alpha, isolation flag and scale must come out
    /// identical whether the composite is confined to the group's content or run
    /// over the whole raster. That holds because the general Porter-Duff blend
    /// `s·(1−da) + d·(1−sa) + B(s,d)·sa·da` collapses to the destination where
    /// `sa = 0` — including the HSL family, whose blend term is not separable per
    /// channel, and which is why they are all in the list.
    #[test]
    fn scoped_composite_matches_full_raster_for_every_blend_mode() {
        for mode in [
            BlendMode::Normal,
            BlendMode::Multiply,
            BlendMode::Screen,
            BlendMode::Overlay,
            BlendMode::Darken,
            BlendMode::Lighten,
            BlendMode::ColorDodge,
            BlendMode::ColorBurn,
            BlendMode::HardLight,
            BlendMode::SoftLight,
            BlendMode::Difference,
            BlendMode::Exclusion,
            BlendMode::Hue,
            BlendMode::Saturation,
            BlendMode::Color,
            BlendMode::Luminosity,
        ] {
            for isolated in [true, false] {
                for alpha in [0.25, 1.0] {
                    for scale in [1.0, 2.0] {
                        assert_scoped_is_pixel_identical(
                            |filler| two_rect_group_scene(mode, isolated, alpha, filler),
                            scale,
                            None,
                            None,
                        );
                    }
                }
            }
        }
    }

    /// A page-wide fill *clipped* to a corner, inside the group: the group's ink
    /// is a 40×40 square, so the region has to follow the clip rather than the
    /// path. The invisible fill sits outside the clip, which is what makes the
    /// reference render unscoped.
    fn clip_group_scene(filler: bool) -> DisplayList {
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        dl.push(solid_rect(
            Color::rgb(0.0, 0.0, 1.0),
            0.0,
            0.0,
            100.0,
            100.0,
        ));
        dl.push(group_cmd(BlendMode::Multiply, true, 1.0, None));
        dl.push(RenderCommand::PushClip {
            path: rect_path(0.0, 0.0, 40.0, 40.0),
            rule: FillRule::NonZero,
        });
        dl.push(solid_rect(
            Color::rgb(1.0, 1.0, 0.0),
            0.0,
            0.0,
            100.0,
            100.0,
        ));
        dl.push(RenderCommand::PopClip);
        if filler {
            dl.push(invisible_page_fill(&dl));
        }
        dl.push(RenderCommand::PopBlendGroup);
        dl
    }

    #[test]
    fn scoped_composite_is_intersected_with_the_clip() {
        let stats = assert_scoped_is_pixel_identical(clip_group_scene, 1.0, None, None);
        assert!(
            (40 * 40..=41 * 41).contains(&stats.mask_composite_region_px),
            "the region must be the clip's 40×40 corner — give or take the one pixel \
             its anti-aliased edge can reach — and not the 100×100 path, got {}",
            stats.mask_composite_region_px
        );
    }

    /// A hairpin stroke inside a group: the join throws a miter spike well past
    /// the centerline's bounding box, so a region grown only by the stroke width
    /// would cut the tip off.
    fn miter_group_scene(filler: bool) -> DisplayList {
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        dl.push(solid_rect(
            Color::rgb(0.0, 0.0, 1.0),
            0.0,
            0.0,
            100.0,
            100.0,
        ));
        dl.push(group_cmd(BlendMode::Multiply, true, 1.0, None));
        let mut path = Path::new();
        path.move_to(Point::new(10.0, 24.0));
        path.line_to(Point::new(30.0, 20.0));
        path.line_to(Point::new(10.0, 16.0));
        dl.push(stroke_cmd(
            path,
            StrokeStyle {
                width: 2.0,
                miter_limit: 10.0,
                ..Default::default()
            },
        ));
        if filler {
            dl.push(invisible_page_fill(&dl));
        }
        dl.push(RenderCommand::PopBlendGroup);
        dl
    }

    #[test]
    fn scoped_composite_covers_a_miter_spike_past_the_path_bounds() {
        // The spike: ~5 px past the vertex at x = 30 (page y = 20 → device y = 80).
        let page = render_backend(&miter_group_scene(false), 1.0, None, None, false).0;
        assert!(
            px(&page, 34, 80)[0] < 100,
            "expected the miter spike to reach x=34, got {:?}",
            px(&page, 34, 80)
        );
        assert_scoped_is_pixel_identical(miter_group_scene, 1.0, None, None);
    }

    /// Nested groups: the inner group's region has to flow into the outer one's,
    /// or the outer composite would drop everything the inner one contributed.
    fn nested_group_scene(filler: bool) -> DisplayList {
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        dl.push(solid_rect(
            Color::rgb(1.0, 1.0, 1.0),
            0.0,
            0.0,
            100.0,
            100.0,
        ));
        dl.push(group_cmd(BlendMode::Multiply, true, 1.0, None));
        dl.push(solid_rect(Color::rgb(1.0, 0.0, 0.0), 5.0, 5.0, 20.0, 20.0));
        dl.push(group_cmd(BlendMode::Screen, true, 0.75, None));
        dl.push(solid_rect(
            Color::rgb(0.0, 0.0, 1.0),
            60.0,
            60.0,
            90.0,
            90.0,
        ));
        if filler {
            dl.push(invisible_page_fill(&dl));
        }
        dl.push(RenderCommand::PopBlendGroup);
        if filler {
            dl.push(invisible_page_fill(&dl));
        }
        dl.push(RenderCommand::PopBlendGroup);
        dl
    }

    #[test]
    fn scoped_composite_carries_a_nested_groups_region_into_its_parent() {
        let stats = assert_scoped_is_pixel_identical(nested_group_scene, 1.0, None, None);
        // Two groups, each scoped to its own small corner (the outermost one also
        // covers the inner one's): the sum can never approach two full pages.
        assert!(
            stats.mask_composite_region_px < 2 * 100 * 100,
            "region {} px — the outer group did not stay scoped",
            stats.mask_composite_region_px
        );
    }

    /// A soft-masked group: both the scoped mask fold and the scoped composite
    /// are exercised, and the mask's coverage varies across the region.
    fn soft_mask_group_scene(filler: bool) -> DisplayList {
        let mut mask_dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        mask_dl.push(solid_rect(Color::rgb(1.0, 1.0, 1.0), 0.0, 0.0, 50.0, 100.0));
        let mask = SoftMask {
            kind: SoftMaskKind::Alpha,
            commands: Arc::new(mask_dl),
            offset: (0.0, 0.0),
            backdrop_luma: 0.0,
            transfer: None,
        };

        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        dl.push(solid_rect(
            Color::rgb(0.0, 0.0, 1.0),
            0.0,
            0.0,
            100.0,
            100.0,
        ));
        dl.push(group_cmd(BlendMode::Normal, true, 1.0, Some(mask)));
        dl.push(solid_rect(
            Color::rgb(1.0, 0.0, 0.0),
            20.0,
            20.0,
            60.0,
            60.0,
        ));
        if filler {
            dl.push(invisible_page_fill(&dl));
        }
        dl.push(RenderCommand::PopBlendGroup);
        dl
    }

    #[test]
    fn scoped_composite_matches_full_raster_with_a_soft_mask() {
        let stats = assert_scoped_is_pixel_identical(soft_mask_group_scene, 1.0, None, None);
        assert!(
            stats.mask_fold_ns > 0 || stats.soft_mask_ns > 0,
            "the mask path must have run"
        );
    }

    /// A mask whose own group paints only a small square: the mask raster is
    /// page-sized, but only that square can hold anything but "unpainted", so the
    /// reduce is confined to it. The invisible fill sits inside the *mask's*
    /// command list, which is what forces the reference render to reduce the
    /// whole plane — so the two renders differ in exactly the work under test.
    ///
    /// Both mask kinds are built because they fail differently: a luminosity
    /// mask's target starts *opaque*, so its every pixel has non-zero alpha and a
    /// paintedness test based on alpha would call the whole page painted.
    fn small_mask_group_scene(kind: SoftMaskKind, filler: bool) -> DisplayList {
        let mut mask_dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        mask_dl.push(solid_rect(
            Color::rgb(1.0, 1.0, 1.0),
            20.0,
            20.0,
            40.0,
            40.0,
        ));
        if filler {
            mask_dl.push(invisible_page_fill(&mask_dl));
        }
        let mask = SoftMask {
            kind,
            commands: Arc::new(mask_dl),
            offset: (0.0, 0.0),
            backdrop_luma: 0.0,
            transfer: None,
        };

        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        dl.push(solid_rect(
            Color::rgb(0.0, 0.0, 1.0),
            0.0,
            0.0,
            100.0,
            100.0,
        ));
        dl.push(group_cmd(BlendMode::Normal, true, 1.0, Some(mask)));
        dl.push(solid_rect(
            Color::rgb(1.0, 0.0, 0.0),
            10.0,
            10.0,
            90.0,
            90.0,
        ));
        dl.push(RenderCommand::PopBlendGroup);
        dl
    }

    #[test]
    fn mask_reduce_is_confined_to_what_the_mask_group_painted() {
        for kind in [SoftMaskKind::Alpha, SoftMaskKind::Luminosity] {
            let stats = assert_scoped_is_pixel_identical(
                |filler| small_mask_group_scene(kind, filler),
                1.0,
                None,
                None,
            );
            assert_eq!(
                stats.mask_reduce_leak_px, 0,
                "{kind:?}: no pixel outside the reduced region may differ from \
                 what the fill put there"
            );
            // The 20×20 square plus one pixel of anti-aliased edge on each side.
            assert!(
                (20 * 20..=22 * 22).contains(&stats.mask_reduce_px),
                "{kind:?}: the reduce must cover the mask group's 20×20 (± its AA \
                 edge), not the whole 100×100 plane — got {}",
                stats.mask_reduce_px
            );
        }
    }

    /// Glyph ink inside a group. Marked from each *transformed* outline's own
    /// bounds, so a group of text is scoped to the text and not to an em box.
    #[test]
    fn scoped_composite_matches_full_raster_with_glyphs_inside_the_group() {
        let (fonts, font_id) = var_fonts();
        let build = |filler: bool| {
            let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
            dl.push(solid_rect(
                Color::rgb(0.0, 0.0, 1.0),
                0.0,
                0.0,
                100.0,
                100.0,
            ));
            dl.push(group_cmd(BlendMode::Multiply, true, 1.0, None));
            dl.push(glyph_run_cmd(font_id));
            if filler {
                dl.push(invisible_page_fill(&dl));
            }
            dl.push(RenderCommand::PopBlendGroup);
            dl
        };
        assert_scoped_is_pixel_identical(build, 1.0, Some(&fonts), None);
    }

    /// Type3 ink is an ordinary device path by the time the backend sees it, so
    /// it bounds like any other fill — asserted rather than assumed, because a
    /// Type3 glyph stream is the one place content is interpreted *inside* the
    /// renderer.
    #[test]
    fn scoped_composite_matches_full_raster_with_type3_glyphs_inside_the_group() {
        let (fonts, font_id) = type3_fonts();
        let build = |filler: bool| {
            let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
            dl.push(solid_rect(
                Color::rgb(0.0, 0.0, 1.0),
                0.0,
                0.0,
                100.0,
                100.0,
            ));
            dl.push(group_cmd(BlendMode::Multiply, true, 1.0, None));
            dl.push(glyph_run_cmd(font_id));
            if filler {
                dl.push(invisible_page_fill(&dl));
            }
            dl.push(RenderCommand::PopBlendGroup);
            dl
        };
        assert_scoped_is_pixel_identical(build, 1.0, Some(&fonts), None);
    }

    /// An image inside a group: marked from the transformed unit square, which
    /// is what the CTM maps the samples through — not the source rectangle.
    #[test]
    fn scoped_composite_matches_full_raster_with_an_image_inside_the_group() {
        let mut images = ImageCache::new();
        let image_id = images.insert(DecodedImage {
            width: 4,
            height: 4,
            data: vec![200; 4 * 4 * 4],
            has_alpha: false,
            is_image_mask: false,
            premultiplied: true,
        });
        let build = |filler: bool| {
            let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
            dl.push(solid_rect(
                Color::rgb(0.0, 0.0, 1.0),
                0.0,
                0.0,
                100.0,
                100.0,
            ));
            dl.push(group_cmd(BlendMode::Multiply, true, 1.0, None));
            dl.push(RenderCommand::DrawImage(ImageDraw {
                image_id,
                transform: Matrix::new(30.0, 0.0, 0.0, 30.0, 10.0, 10.0),
                alpha: 1.0,
                is_image_mask: false,
                interpolate: false,
            }));
            if filler {
                dl.push(invisible_page_fill(&dl));
            }
            dl.push(RenderCommand::PopBlendGroup);
            dl
        };
        assert_scoped_is_pixel_identical(build, 1.0, None, Some(&images));
    }

    /// A group whose content is entirely clipped away paints nothing, so there
    /// is no composite at all. The reference (whose invisible fill sits outside
    /// the clip) instead composites a fully transparent group over the whole
    /// page — and the two must still agree, which is the "outside the region the
    /// source is transparent" argument stated the other way round.
    #[test]
    fn a_group_whose_content_is_clipped_away_composites_nothing() {
        fn build(filler: bool) -> DisplayList {
            let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
            dl.push(solid_rect(
                Color::rgb(0.0, 0.0, 1.0),
                0.0,
                0.0,
                100.0,
                100.0,
            ));
            dl.push(group_cmd(BlendMode::Multiply, true, 1.0, None));
            dl.push(RenderCommand::PushClip {
                path: rect_path(0.0, 0.0, 10.0, 10.0),
                rule: FillRule::NonZero,
            });
            // Entirely outside the clip above: nothing of this reaches the group.
            dl.push(solid_rect(
                Color::rgb(1.0, 0.0, 0.0),
                50.0,
                50.0,
                90.0,
                90.0,
            ));
            dl.push(RenderCommand::PopClip);
            if filler {
                dl.push(invisible_page_fill(&dl));
            }
            dl.push(RenderCommand::PopBlendGroup);
            dl
        }
        let stats = assert_scoped_is_pixel_identical(build, 1.0, None, None);
        assert_eq!(
            stats.mask_composite_region_px, 0,
            "a group that painted nothing owns no region, so its composite is skipped"
        );
    }

    /// Knockout and overprint elements render alone into scratch surfaces whose
    /// painted regions bound the merge, so their groups composite over just
    /// those regions — and the leak count shows the regions are still *sound*.
    #[test]
    fn knockout_and_overprint_groups_are_scoped_and_sound() {
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        dl.push(solid_rect(
            Color::rgb(0.0, 0.0, 1.0),
            0.0,
            0.0,
            100.0,
            100.0,
        ));
        dl.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Normal,
            isolated: true,
            knockout: true,
            bounds: Rect::new(0.0, 0.0, 100.0, 100.0),
            alpha: 1.0,
            mask: None,
        });
        // Two overlapping elements: the second knocks the first out where they
        // overlap, so a missed mark would show up as a wrong pixel, not just a
        // smaller region.
        dl.push(solid_rect(
            Color::rgba(1.0, 0.0, 0.0, 0.5),
            10.0,
            10.0,
            60.0,
            60.0,
        ));
        dl.push(solid_rect(
            Color::rgba(0.0, 1.0, 0.0, 0.5),
            40.0,
            40.0,
            90.0,
            90.0,
        ));
        dl.push(RenderCommand::PopBlendGroup);

        // Overprint inside a normal group.
        dl.push(group_cmd(BlendMode::Multiply, true, 1.0, None));
        let mut op = solid_rect(Color::rgb(1.0, 1.0, 0.0), 5.0, 70.0, 45.0, 95.0);
        if let RenderCommand::FillPath { overprint, .. } = &mut op {
            *overprint = Some(Overprint {
                cmyk: [1.0, 0.0, 0.0, 0.0],
                active: Overprint::C,
            });
        }
        dl.push(op);
        dl.push(RenderCommand::PopBlendGroup);

        let (page, stats) = render_backend(&dl, 1.0, None, None, true);
        assert_eq!(page.width, 100);
        let stats = stats.expect("timing was enabled");
        assert_eq!(
            stats.mask_composite_leak_px, 0,
            "the conservative marks must still cover every painted pixel"
        );
        // Each element's extent carries one pixel of anti-aliasing slack. The
        // knockout elements span x, y ∈ [9, 91); the overprinted rect (device
        // y = 100 − PDF y) spans x ∈ [4, 46), y ∈ [4, 31).
        assert_eq!(
            stats.mask_composite_region_px,
            82 * 82 + 42 * 27,
            "each group composites over its elements' extent only"
        );
    }

    /// RGBA of the device pixel at (x, y).
    fn pixel(page: &RenderedPage, x: u32, y: u32) -> [u8; 4] {
        let i = ((y * page.width + x) * 4) as usize;
        page.data[i..i + 4].try_into().unwrap()
    }

    /// Sequential clips are charged their own extent, not the raster's: at 300
    /// DPI a page with thousands of small clips still honours the last one
    /// (charged per raster, clips stopped being built after about 240).
    #[test]
    fn many_sequential_clips_all_stay_in_force() {
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 612.0, 792.0));
        for i in 0..3000 {
            let x = (i % 60) as f64 * 10.0;
            let y = (i / 60) as f64 * 10.0;
            dl.push(RenderCommand::PushClip {
                path: rect_path(x, y, x + 5.0, y + 5.0),
                rule: FillRule::NonZero,
            });
            dl.push(solid_rect(
                Color::rgb(0.0, 0.0, 1.0),
                x,
                y,
                x + 5.0,
                y + 5.0,
            ));
            dl.push(RenderCommand::PopClip);
        }
        dl.push(RenderCommand::PushClip {
            path: rect_path(600.0, 700.0, 610.0, 710.0),
            rule: FillRule::NonZero,
        });
        dl.push(solid_rect(
            Color::rgb(1.0, 0.0, 0.0),
            0.0,
            0.0,
            612.0,
            792.0,
        ));
        dl.push(RenderCommand::PopClip);

        let (page, stats) = render_backend(&dl, 300.0 / 72.0, None, None, true);
        assert_eq!(stats.expect("timing").clips_pushed, 3001);
        // Device (10, 10) is PDF (2.4, 789.6): outside every clip.
        assert_eq!(pixel(&page, 10, 10), [255; 4], "the last clip held");
        // Inside the last clip: PDF (605, 705).
        let (x, y) = (605.0 * 300.0 / 72.0, (792.0 - 705.0) * 300.0 / 72.0);
        assert_eq!(pixel(&page, x as u32, y as u32), [255, 0, 0, 255]);
    }

    #[test]
    fn isolated_groups_cull_draws_outside_the_inherited_clip() {
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        dl.push(RenderCommand::PushClip {
            path: rect_path(0.0, 0.0, 10.0, 100.0),
            rule: FillRule::NonZero,
        });
        for _ in 0..8 {
            dl.push(group_cmd(BlendMode::Multiply, true, 1.0, None));
            dl.push(solid_rect(Color::black(), 50.0, 0.0, 100.0, 100.0));
            dl.push(RenderCommand::PushClip {
                path: rect_path(20.0, 0.0, 100.0, 100.0),
                rule: FillRule::NonZero,
            });
            dl.push(group_cmd(BlendMode::Normal, true, 1.0, None));
            dl.push(solid_rect(Color::black(), 50.0, 0.0, 100.0, 100.0));
            dl.push(RenderCommand::PopBlendGroup);
            dl.push(RenderCommand::PopClip);
            dl.push(RenderCommand::PopBlendGroup);
        }
        dl.push(RenderCommand::PopClip);
        dl.push(solid_rect(Color::black(), 80.0, 20.0, 90.0, 40.0));
        let (page, stats) = render_backend(&dl, 1.0, None, None, true);
        let stats = stats.expect("timing");
        assert_eq!(
            stats.fills, 1,
            "only the final visible fill reaches the rasterizer"
        );
        assert_eq!(stats.mask_composite_region_px, 0);
        assert_eq!(px(&page, 85, 70), [0, 0, 0, 255]);
    }

    #[test]
    fn strokes_outside_the_clip_are_culled() {
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        dl.push(RenderCommand::PushClip {
            path: rect_path(0.0, 0.0, 20.0, 20.0),
            rule: FillRule::NonZero,
        });
        let mut line = Path::new();
        line.move_to(Point::new(50.0, 10.0));
        line.line_to(Point::new(90.0, 10.0));
        dl.push(stroke_cmd(line, StrokeStyle::default()));
        dl.push(RenderCommand::PopClip);
        let (page, stats) = render_backend(&dl, 1.0, None, None, true);
        assert_eq!(stats.expect("timing").strokes, 0);
        assert!(page.data.iter().all(|&b| b == 255), "page stays white");
    }

    #[test]
    fn recycled_surfaces_and_masks_come_back_clear() {
        let mut renderer = CpuRenderer::new();
        renderer
            .begin_page(&PageRenderInfo {
                page_rect: Rect::new(0.0, 0.0, 40.0, 40.0),
                scale: 1.0,
                background: Color::white(),
            })
            .expect("page");
        let mut surface = renderer.take_surface(40, 40).expect("surface");
        surface.fill(tiny_skia::Color::BLACK);
        let mut mask = renderer.take_mask(40, 40).expect("mask");
        mask.data_mut().fill(255);
        // Both claim the whole raster as their painted region.
        renderer.recycle_surface(surface, Some(PaintedBounds::whole(40, 40)));
        renderer.recycle_mask(mask, None);
        let surface = renderer.take_surface(40, 40).expect("pooled surface");
        assert!(surface.data().iter().all(|&b| b == 0));
        let mask = renderer.take_mask(40, 40).expect("pooled mask");
        assert!(mask.data().iter().all(|&b| b == 0));
        assert_eq!(renderer.pooled_surface_bytes, 0);
    }

    /// The leak counter is the assertion the whole optimization rests on, so it
    /// must be able to fail: a checker that cannot fire is not a check. Feed the
    /// coverage scan a region deliberately smaller than the content and require
    /// it to name the pixels left outside.
    #[test]
    fn leak_counter_reports_painted_pixels_outside_the_region() {
        let mut pixmap = tiny_skia::Pixmap::new(4, 4).unwrap();
        for y in 2..4u32 {
            for x in 2..4u32 {
                let i = ((y * 4 + x) * 4) as usize;
                pixmap.data_mut()[i..i + 4].copy_from_slice(&[255, 0, 0, 255]);
            }
        }
        let content = PaintedBounds {
            x0: 2,
            y0: 2,
            x1: 4,
            y1: 4,
        };
        assert_eq!(group_coverage(&pixmap, Some(content)), (Some(content), 0));

        let too_small = PaintedBounds {
            x0: 2,
            y0: 2,
            x1: 3,
            y1: 3,
        };
        assert_eq!(
            group_coverage(&pixmap, Some(too_small)),
            (Some(content), 3),
            "three of the four painted pixels lie outside the region"
        );
        assert_eq!(
            group_coverage(&pixmap, None),
            (Some(content), 4),
            "no region at all leaves every painted pixel unaccounted for"
        );

        let empty = tiny_skia::Pixmap::new(4, 4).unwrap();
        assert_eq!(
            group_coverage(&empty, None),
            (None, 0),
            "an untouched raster has no content and nothing to leak"
        );
    }

    /// Banding `with_backdrop_shape_coverage_budgeted` into tiny horizontal and
    /// vertical tiles (under an active anti-aliased clip and a half-pixel shape
    /// edge) must produce pixel-for-pixel identical RGBA output to a single band.
    #[test]
    fn with_backdrop_shape_coverage_banded_matches_single_band_pixel_for_pixel() {
        let mut cell = DisplayList::new(Rect::new(0.0, 0.0, 8.0, 8.0));
        let mut r1 = Path::new();
        r1.move_to(Point::new(0.0, 0.0));
        r1.line_to(Point::new(8.0, 0.0));
        r1.line_to(Point::new(8.0, 8.0));
        r1.line_to(Point::new(0.0, 8.0));
        r1.close();
        cell.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Multiply,
            isolated: false,
            knockout: false,
            alpha: 1.0,
            mask: None,
            bounds: Rect::new(0.0, 0.0, 8.0, 8.0),
        });
        cell.push(RenderCommand::FillPath {
            path: r1.clone(),
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::rgb(0.5, 0.8, 0.2)),
            alpha: 1.0,
            overprint: None,
        });
        cell.push(RenderCommand::PopBlendGroup);
        cell.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Multiply,
            isolated: false,
            knockout: false,
            alpha: 1.0,
            mask: None,
            bounds: Rect::new(0.0, 0.0, 8.0, 8.0),
        });
        cell.push(RenderCommand::FillPath {
            path: r1,
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::rgb(0.4, 0.6, 0.9)),
            alpha: 1.0,
            overprint: None,
        });
        cell.push(RenderCommand::PopBlendGroup);

        let tiling = TilingPattern {
            bbox: Rect::new(0.0, 0.0, 8.0, 8.0),
            x_step: 8.0,
            y_step: 8.0,
            matrix: zpdf_core::Matrix::identity(),
            commands: Arc::new(cell),
            tiling_type: 1,
        };
        let steps = tiling.blend_steps().expect("blend steps");

        let mut clip_path = Path::new();
        clip_path.move_to(Point::new(12.5, 10.5));
        clip_path.line_to(Point::new(56.5, 14.5));
        clip_path.line_to(Point::new(52.5, 58.5));
        clip_path.line_to(Point::new(8.5, 54.5));
        clip_path.close();

        let mut shape_path = Path::new();
        shape_path.move_to(Point::new(10.5, 12.5));
        shape_path.line_to(Point::new(54.5, 12.5));
        shape_path.line_to(Point::new(54.5, 56.5));
        shape_path.line_to(Point::new(10.5, 56.5));
        shape_path.close();

        let render_with_budget = |max_band_bytes: u64| -> Vec<u8> {
            let mut renderer = CpuRenderer::new();
            renderer
                .begin_page(&PageRenderInfo {
                    page_rect: Rect::new(0.0, 0.0, 64.0, 64.0),
                    scale: 1.0,
                    background: Color::rgb(0.9, 0.7, 0.5),
                })
                .expect("page");
            renderer.push_clip(&clip_path, &FillRule::NonZero);
            let skia_path = renderer.build_skia_path(&shape_path).expect("path");
            let scope = renderer
                .pixmap
                .as_ref()
                .map(|p| CpuRenderer::drawn_extent(skia_path.bounds(), 1.0, p.width(), p.height()));
            let white = CpuRenderer::color_to_paint(&Color::white(), 1.0);
            let painted = renderer.with_backdrop_shape_coverage_budgeted(
                0.5,
                scope,
                max_band_bytes,
                |r, band_offset| {
                    if let Some(ref mut target) = r.pixmap {
                        target.fill_path(
                            &skia_path,
                            &white,
                            tiny_skia::FillRule::Winding,
                            band_offset,
                            None,
                        );
                    }
                },
                |r, region| r.paint_tiling_plan_in_region(&tiling, &steps, region),
            );
            assert!(painted, "expected banded coverage pass to paint");
            renderer.pop_clip();
            renderer.end_page().expect("end").data
        };

        let single = render_with_budget(MAX_COVERAGE_BAND_BYTES);
        // 512 bytes = 64 pixels per band → forces horizontal strips (width 46, height 1).
        let horizontal_bands = render_with_budget(512);
        // 128 bytes = 16 pixels per band → forces both X and Y tiling (16×1 tiles).
        let xy_tiles = render_with_budget(128);

        assert_eq!(single, horizontal_bands);
        assert_eq!(single, xy_tiles);
        // Confirm the pattern actually modified pixels inside the clipped region.
        let sample = ((32 * 64 + 32) * 4) as usize;
        assert_ne!(&single[sample..sample + 3], &[230, 179, 128]);
    }

    #[test]
    fn nested_non_isolated_blend_groups_avoid_exponential_replay_and_match_spec() {
        // 15 nested non-isolated Screen groups + 1 inner Multiply white fill
        // over opaque blue must complete quickly (no 2^15 replay blowup) and
        // preserve exact blue.
        let page_rect = Rect::new(0.0, 0.0, 32.0, 32.0);
        let mut dl = DisplayList::new(page_rect);
        let mut full = Path::new();
        full.rect(page_rect);
        dl.push(RenderCommand::FillPath {
            path: full.clone(),
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::rgb(0.0, 0.0, 1.0)),
            alpha: 1.0,
            overprint: None,
        });
        for _ in 0..15 {
            dl.push(RenderCommand::PushBlendGroup {
                blend_mode: BlendMode::Screen,
                isolated: false,
                knockout: false,
                bounds: page_rect,
                alpha: 1.0,
                mask: None,
            });
        }
        dl.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Multiply,
            isolated: true,
            knockout: false,
            bounds: page_rect,
            alpha: 1.0,
            mask: None,
        });
        dl.push(RenderCommand::FillPath {
            path: full.clone(),
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::white()),
            alpha: 1.0,
            overprint: None,
        });
        dl.push(RenderCommand::PopBlendGroup);
        for _ in 0..15 {
            dl.push(RenderCommand::PopBlendGroup);
        }

        let mut renderer = CpuRenderer::new();
        let page = renderer.render_display_list(&dl, 1.0).expect("cpu render");
        assert!(
            !renderer.over_budget,
            "nested non-isolated groups must not hit time budget"
        );
        let off = ((16 * page.width + 16) * 4) as usize;
        let px = &page.data[off..off + 4];
        assert!(
            px[0] < 10 && px[1] < 10 && px[2] > 245 && px[3] > 245,
            "15 nested non-isolated Screen groups over blue with white Multiply must stay blue, got {px:?}"
        );

        // Analytical ISO 32000-1 §11.4.5 check:
        // Backdrop = opaque gray (0.5, 0.5, 0.5).
        // Outer non-isolated Multiply (alpha 1.0) wraps inner non-isolated
        // Screen (alpha 0.5) containing opaque red (1, 0, 0).
        // Inner Screen onto gray at 0.5 -> (0.75, 0.5, 0.5), α_g = 0.5.
        // Backdrop removal of outer against gray -> c_g = (1.0, 0.5, 0.5), α_g = 0.5.
        // Outer Multiply onto gray -> 0.5*(0.5,0.5,0.5) + 0.5*(0.5,0.25,0.25)
        //                           = (0.5, 0.375, 0.375) ≈ (128, 96, 96).
        let mut dl2 = DisplayList::new(page_rect);
        dl2.push(RenderCommand::FillPath {
            path: full.clone(),
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::rgb(0.5, 0.5, 0.5)),
            alpha: 1.0,
            overprint: None,
        });
        dl2.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Multiply,
            isolated: false,
            knockout: false,
            bounds: page_rect,
            alpha: 1.0,
            mask: None,
        });
        dl2.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Screen,
            isolated: false,
            knockout: false,
            bounds: page_rect,
            alpha: 0.5,
            mask: None,
        });
        dl2.push(RenderCommand::FillPath {
            path: full,
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::rgb(1.0, 0.0, 0.0)),
            alpha: 1.0,
            overprint: None,
        });
        dl2.push(RenderCommand::PopBlendGroup);
        dl2.push(RenderCommand::PopBlendGroup);

        let page2 = renderer
            .render_display_list(&dl2, 1.0)
            .expect("cpu render 2");
        let px2 = &page2.data[off..off + 3];
        assert!(
            (px2[0] as i32 - 128).abs() <= 2
                && (px2[1] as i32 - 96).abs() <= 2
                && (px2[2] as i32 - 96).abs() <= 2,
            "nested non-isolated Multiply(Screen(0.5, red)) over gray must be ~(128, 96, 96), got {px2:?}"
        );
    }

    #[test]
    fn banded_replay_can_evict_idle_page_and_crop_masks() {
        let rect = Rect::new(0.0, 0.0, 64.0, 64.0);
        let clip = |width| RenderCommand::PushClip {
            path: rect_path(0.0, 0.0, width, 64.0),
            rule: FillRule::NonZero,
        };
        let mut r = CpuRenderer::new().with_render_budget(None);
        r.begin_page(&PageRenderInfo {
            page_rect: rect,
            scale: 1.0,
            background: Color::white(),
        })
        .unwrap();
        // Two full masks and a half-width mask fit, leaving less room than
        // a single 64 x 8 band. All three masks are idle at the next group.
        let reserved = MAX_CLIP_MASK_BYTES - 2 * 64 * 64 - 32 * 64 - 128;
        r.clip_mask_bytes = reserved;
        r.execute_commands(&[
            clip(64.0),
            clip(64.0),
            RenderCommand::PopClip,
            RenderCommand::PopClip,
            group_cmd(BlendMode::Multiply, true, 1.0, None),
            clip(64.0),
            solid_rect(Color::white(), 0.0, 0.0, 31.0, 64.0),
            RenderCommand::PopClip,
            RenderCommand::PopBlendGroup,
        ])
        .unwrap();
        assert_eq!(r.clip_mask_bytes, MAX_CLIP_MASK_BYTES - 128);
        let rec = RecordedNonIsolatedGroup {
            blend_mode: BlendMode::Multiply,
            alpha: 1.0,
            mask: None,
            nesting: 0,
            cmds: vec![
                clip(8.0),
                solid_rect(Color::rgb(1.0, 0.0, 0.0), 0.0, 0.0, 64.0, 64.0),
                RenderCommand::PopClip,
            ],
        };
        r.finish_recorded_non_isolated_group_budgeted(rec, 64 * 8 * 8);
        let pooled: u64 = r.mask_pool.iter().map(|m| m.data().len() as u64).sum();
        assert_eq!(r.clip_mask_bytes, reserved + pooled);
        assert!(r.clip_mask_bytes <= MAX_CLIP_MASK_BYTES);
        let page = r.end_page().unwrap();
        for y in 0..64 {
            assert_eq!(px(&page, 7, y), [255, 0, 0, 255]);
            assert_eq!(px(&page, 8, y), [255; 4]);
        }
    }

    #[test]
    fn clip_free_bands_leave_deep_page_mask_pools_untouched() {
        let mut r = CpuRenderer::new().with_render_budget(None);
        r.begin_page(&PageRenderInfo {
            page_rect: Rect::new(0.0, 0.0, 32.0, 32.0),
            scale: 1.0,
            background: Color::white(),
        })
        .unwrap();
        let mut triangle = Path::new();
        triangle.move_to(Point::new(0.0, 0.0));
        triangle.line_to(Point::new(32.0, 0.0));
        triangle.line_to(Point::new(0.0, 32.0));
        triangle.close();
        let clip = RenderCommand::PushClip {
            path: triangle,
            rule: FillRule::NonZero,
        };
        for _ in 0..512 {
            r.execute(&clip).unwrap();
        }
        for _ in 0..512 {
            r.execute(&RenderCommand::PopClip).unwrap();
        }
        assert_eq!(r.mask_pool.reusable[&(32, 32)].len(), 512);
        // Leave a separate band bucket present as well.
        let group = group_cmd(BlendMode::Multiply, false, 1.0, None);
        let fill = solid_rect(Color::black(), 0.0, 0.0, 2.0, 2.0);
        r.execute_commands(&[
            group.clone(),
            clip,
            fill.clone(),
            RenderCommand::PopClip,
            RenderCommand::PopBlendGroup,
        ])
        .unwrap();
        assert_eq!(r.mask_pool.trimmed_sizes, 1);
        let spent = r.clip_pixel_spent;
        let bytes = r.clip_mask_bytes;
        let commands = [group, fill, RenderCommand::PopBlendGroup];
        for _ in 0..512 {
            r.execute_commands(&commands).unwrap();
        }
        assert_eq!(r.mask_pool.trimmed_sizes, 1);
        assert_eq!(r.mask_pool.reusable[&(32, 32)].len(), 512);
        assert_eq!(r.clip_mask_bytes, bytes);
        assert_eq!(r.clip_pixel_spent, spent);
        let page = r.end_page().unwrap();
        assert_eq!(px(&page, 1, 31), [0, 0, 0, 255]);
        assert_eq!(px(&page, 2, 31), [255; 4]);
    }

    #[test]
    fn nested_band_masks_are_trimmed_only_after_the_outer_replay() {
        let mut r = CpuRenderer::new();
        let outer = r.mask_pool.begin_band(32, 32);
        let first = r.take_mask(31, 32).unwrap();
        r.recycle_mask(first, None);
        let inner = r.mask_pool.begin_band(31, 32);
        let second = r.take_mask(30, 32).unwrap();
        r.recycle_mask(second, None);
        assert_eq!(r.mask_pool.finish_band(inner), 0);
        let spent = r.clip_pixel_spent;
        let reused = r.take_mask(31, 32).unwrap();
        assert_eq!(r.clip_pixel_spent, spent);
        r.recycle_mask(reused, None);
        r.clip_mask_bytes -= r.mask_pool.finish_band(outer);
        assert_eq!(r.clip_mask_bytes, 31 * 32);
        assert_eq!(r.mask_pool.iter().count(), 1);
    }

    #[test]
    fn banded_replay_bounds_idle_masks_across_varying_widths() {
        let mut r = CpuRenderer::new().with_render_budget(None);
        r.begin_page(&PageRenderInfo {
            page_rect: Rect::new(0.0, 0.0, 128.0, 128.0),
            scale: 1.0,
            background: Color::white(),
        })
        .unwrap();
        let clip = RenderCommand::PushClip {
            path: rect_path(0.0, 0.0, 64.0, 128.0),
            rule: FillRule::NonZero,
        };
        r.execute_commands(&[clip.clone(), RenderCommand::PopClip])
            .unwrap();
        let crop = r.take_mask(64, 128).unwrap();
        r.recycle_mask(crop, None);
        for width in 111..=126 {
            r.execute_commands(&[
                group_cmd(BlendMode::Multiply, false, 1.0, None),
                clip.clone(),
                solid_rect(Color::rgb(1.0, 0.0, 0.0), 0.0, 0.0, f64::from(width), 128.0),
                RenderCommand::PopClip,
                RenderCommand::PopBlendGroup,
            ])
            .unwrap();
        }
        let pooled: u64 = r.mask_pool.iter().map(|m| m.data().len() as u64).sum();
        assert_eq!(r.clip_mask_bytes, pooled);
        assert!(
            pooled <= 2 * 128 * 128 + 64 * 128,
            "retained {pooled} mask bytes"
        );
        let spent = r.clip_pixel_spent;
        for width in [128, 64, 127] {
            let mask = r.take_mask(width, 128).unwrap();
            r.recycle_mask(mask, None);
        }
        assert_eq!(r.clip_pixel_spent, spent);
        let page = r.end_page().unwrap();
        assert_eq!(px(&page, 63, 64), [255, 0, 0, 255]);
        assert_eq!(px(&page, 64, 64), [255; 4]);
    }

    #[test]
    fn banded_non_isolated_screen_group_matches_single_pass() {
        // Verify multi-band slicing in `finish_recorded_non_isolated_group_budgeted`
        // (including active clip mask and soft mask) matches a single full pass
        // bit-for-bit.
        let page_rect = Rect::new(0.0, 0.0, 48.0, 48.0);
        let mut clip_path = Path::new();
        clip_path.rect(Rect::new(4.0, 4.0, 44.0, 44.0));
        let mut fill_path = Path::new();
        fill_path.rect(Rect::new(8.0, 8.0, 40.0, 40.0));

        let run = |max_band_bytes: u64| -> Vec<u8> {
            let mut r = CpuRenderer::new();
            r.begin_page(&PageRenderInfo {
                page_rect,
                scale: 1.0,
                background: Color::rgb(0.0, 0.0, 1.0),
            })
            .unwrap();
            // Right half gray so Screen(gray, gray) = ~191 while left stays blue.
            let mut right = Path::new();
            right.rect(Rect::new(24.0, 0.0, 48.0, 48.0));
            r.execute(&RenderCommand::FillPath {
                path: right,
                rule: FillRule::NonZero,
                paint: Paint::Solid(Color::rgb(0.5, 0.5, 0.5)),
                alpha: 1.0,
                overprint: None,
            })
            .unwrap();
            r.push_clip(&clip_path, &FillRule::NonZero);
            let rec = RecordedNonIsolatedGroup {
                blend_mode: BlendMode::Screen,
                alpha: 1.0,
                mask: None,
                nesting: 0,
                cmds: vec![
                    RenderCommand::PushBlendGroup {
                        blend_mode: BlendMode::Multiply,
                        isolated: true,
                        knockout: false,
                        bounds: page_rect,
                        alpha: 1.0,
                        mask: None,
                    },
                    RenderCommand::FillPath {
                        path: fill_path.clone(),
                        rule: FillRule::NonZero,
                        paint: Paint::Solid(Color::white()),
                        alpha: 1.0,
                        overprint: None,
                    },
                    RenderCommand::PopBlendGroup,
                ],
            };
            r.finish_recorded_non_isolated_group_budgeted(rec, max_band_bytes);
            r.pop_clip();
            r.end_page().unwrap().data
        };

        let single = run(MAX_COVERAGE_BAND_BYTES);
        let banded = run(512);
        let tiled = run(128);
        assert_eq!(single, banded);
        assert_eq!(single, tiled);
        // Left half inside fill (x=16, y=24) must stay pure blue; right half (x=32, y=24) must be ~191 gray.
        let left_off = ((24 * 48 + 16) * 4) as usize;
        assert_eq!(&single[left_off..left_off + 3], &[0, 0, 255]);
        let right_off = ((24 * 48 + 32) * 4) as usize;
        assert!(single[right_off..right_off + 3]
            .iter()
            .all(|&c| (186..=197).contains(&c)));
    }

    #[test]
    fn knockout_parent_does_not_erase_inside_recorded_non_isolated_child() {
        // Isolated knockout parent whose only child is a non-knockout Screen
        // form containing two overlapping 50%-opaque red fills. The two fills
        // inside the child must accumulate to 75% alpha (NOT knock each other
        // out to 50%), and the completed child must still knock out a prior
        // sibling inside the knockout parent as one element.
        let page_rect = Rect::new(0.0, 0.0, 40.0, 20.0);
        let mut dl = DisplayList::new(page_rect);

        // Left half [0..20]: isolated knockout parent with ONLY the non-knockout
        // Screen child (two overlapping 50%-opaque red fills) over transparent
        // canvas -> exact alpha 0.75 (~191), NOT 0.5 (~128).
        let mut left = Path::new();
        left.rect(Rect::new(0.0, 0.0, 20.0, 20.0));
        dl.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Normal,
            isolated: true,
            knockout: true,
            bounds: Rect::new(0.0, 0.0, 20.0, 20.0),
            alpha: 1.0,
            mask: None,
        });
        dl.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Screen,
            isolated: false,
            knockout: false,
            bounds: Rect::new(0.0, 0.0, 20.0, 20.0),
            alpha: 1.0,
            mask: None,
        });
        for _ in 0..2 {
            dl.push(RenderCommand::FillPath {
                path: left.clone(),
                rule: FillRule::NonZero,
                paint: Paint::Solid(Color::rgb(1.0, 0.0, 0.0)),
                alpha: 0.5,
                overprint: None,
            });
        }
        dl.push(RenderCommand::PopBlendGroup);
        dl.push(RenderCommand::PopBlendGroup);

        // Right half [20..40]: isolated knockout parent with a prior opaque
        // green sibling followed by the same non-knockout Screen child. The
        // child must knock out the prior green sibling completely as ONE element
        // leaving 75%-alpha red (zero green).
        let mut right = Path::new();
        right.rect(Rect::new(20.0, 0.0, 40.0, 20.0));
        dl.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Normal,
            isolated: true,
            knockout: true,
            bounds: Rect::new(20.0, 0.0, 40.0, 20.0),
            alpha: 1.0,
            mask: None,
        });
        dl.push(RenderCommand::FillPath {
            path: right.clone(),
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::rgb(0.0, 1.0, 0.0)),
            alpha: 1.0,
            overprint: None,
        });
        dl.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Screen,
            isolated: false,
            knockout: false,
            bounds: Rect::new(20.0, 0.0, 40.0, 20.0),
            alpha: 1.0,
            mask: None,
        });
        for _ in 0..2 {
            dl.push(RenderCommand::FillPath {
                path: right.clone(),
                rule: FillRule::NonZero,
                paint: Paint::Solid(Color::rgb(1.0, 0.0, 0.0)),
                alpha: 0.5,
                overprint: None,
            });
        }
        dl.push(RenderCommand::PopBlendGroup);
        dl.push(RenderCommand::PopBlendGroup);

        let mut r = CpuRenderer::new();
        r.begin_page(&PageRenderInfo {
            page_rect,
            scale: 1.0,
            background: Color::rgba(0.0, 0.0, 0.0, 0.0),
        })
        .unwrap();
        for cmd in &dl.commands {
            r.execute(cmd).unwrap();
        }
        let page = r.end_page().unwrap();
        let left_px = &page.data[((10 * 40 + 10) * 4) as usize..((10 * 40 + 10) * 4 + 4) as usize];
        assert!(
            (188..=194).contains(&left_px[0])
                && left_px[1] == 0
                && left_px[2] == 0
                && (188..=194).contains(&left_px[3]),
            "two 50% fills inside non-knockout Screen child of isolated knockout parent must accumulate to 75% alpha (~191, NOT ~128), got {left_px:?}"
        );
        let right_px = &page.data[((10 * 40 + 30) * 4) as usize..((10 * 40 + 30) * 4 + 4) as usize];
        assert!(
            (188..=194).contains(&right_px[0])
                && right_px[1] == 0
                && right_px[2] == 0
                && (188..=194).contains(&right_px[3]),
            "completed non-knockout Screen child must knock out prior green sibling as one element (~[191,0,0,191]), got {right_px:?}"
        );
    }

    #[test]
    fn recorded_non_isolated_group_scopes_with_live_pixmap_dimensions() {
        // On a 20,000 × 16 raster, the path-extent guard is max(20_000 * 64, 1_000_000)
        // = 1,280,000. A rectangle covering the page and extending to x = 1,100,000
        // passes the normal path guard and must NOT be dropped during scoping
        // (which previously saw `self.pixmap == None` and fell back to 1,000,000).
        let page_rect = Rect::new(0.0, 0.0, 20_000.0, 16.0);
        let mut wide = Path::new();
        wide.rect(Rect::new(0.0, 0.0, 1_100_000.0, 16.0));
        let mut dl = DisplayList::new(page_rect);
        dl.push(RenderCommand::FillPath {
            path: wide.clone(),
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::rgb(0.5, 0.5, 0.5)),
            alpha: 1.0,
            overprint: None,
        });
        dl.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Screen,
            isolated: false,
            knockout: false,
            bounds: page_rect,
            alpha: 1.0,
            mask: None,
        });
        dl.push(RenderCommand::FillPath {
            path: wide,
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::rgb(0.5, 0.5, 0.5)),
            alpha: 1.0,
            overprint: None,
        });
        dl.push(RenderCommand::PopBlendGroup);

        let page = CpuRenderer::new()
            .render_display_list(&dl, 1.0)
            .expect("wide raster render");
        assert_eq!((page.width, page.height), (20_000, 16));
        let off = ((8 * 20_000 + 10_000) * 4) as usize;
        let px = &page.data[off..off + 3];
        assert!(
            px.iter().all(|&c| (186..=197).contains(&c)),
            "Screen(0.5, 0.5) with rect extending to x=1,100,000 on 20000x16 raster must paint ~191 (not be dropped as empty), got {px:?}"
        );
    }

    #[test]
    fn knockout_paint_applies_partial_coverage_once() {
        // Half-covered, half-opaque red over a previous blue sibling.
        let elem = [64, 0, 0, 64];
        let shape = [0, 0, 0, 128];
        let mut isolated = [0, 0, 255, 255];
        knockout_merge(&mut isolated, &elem, &shape, None);
        assert_eq!(isolated, [64, 0, 127, 191]);
        let mut non_isolated = [0, 0, 255, 255];
        knockout_merge(&mut non_isolated, &elem, &shape, Some(&[0, 255, 0, 255]));
        assert_eq!(non_isolated, [64, 64, 127, 255]);
    }

    #[test]
    fn knockout_parent_applies_antialiased_edge_coverage_once_for_recorded_child() {
        // On a transparent page, an isolated knockout parent containing a single
        // non-isolated Screen child with an opaque red rectangle whose left edge
        // lands at x = 10.5 (half-pixel coverage) must yield ~128 edge alpha (NOT
        // ~64 from multiplying premultiplied coverage by shape a second time), in
        // BOTH the full-page and banded paths. Also verify a preceding opaque blue
        // sibling is attenuated by (1 - f) = 0.5 at the same edge (~[128, 0, 128, 255]).
        let page_rect = Rect::new(0.0, 0.0, 32.0, 20.0);
        let mut rect_half_edge = Path::new();
        rect_half_edge.rect(Rect::new(10.5, 2.0, 22.0, 18.0));
        let mut full_bg = Path::new();
        full_bg.rect(page_rect);

        let run = |with_sibling: bool, max_band_bytes: u64| -> Vec<u8> {
            let mut r = CpuRenderer::new();
            r.begin_page(&PageRenderInfo {
                page_rect,
                scale: 1.0,
                background: Color::rgba(0.0, 0.0, 0.0, 0.0),
            })
            .unwrap();
            r.push_blend_group(BlendMode::Normal, true, true, 1.0, None);
            if with_sibling {
                r.execute(&RenderCommand::FillPath {
                    path: full_bg.clone(),
                    rule: FillRule::NonZero,
                    paint: Paint::Solid(Color::rgb(0.0, 0.0, 1.0)),
                    alpha: 1.0,
                    overprint: None,
                })
                .unwrap();
            }
            let rec = RecordedNonIsolatedGroup {
                blend_mode: BlendMode::Screen,
                alpha: 1.0,
                mask: None,
                nesting: 0,
                cmds: vec![RenderCommand::FillPath {
                    path: rect_half_edge.clone(),
                    rule: FillRule::NonZero,
                    paint: Paint::Solid(Color::rgb(1.0, 0.0, 0.0)),
                    alpha: 1.0,
                    overprint: None,
                }],
            };
            r.finish_recorded_non_isolated_group_budgeted(rec, max_band_bytes);
            r.pop_blend_group();
            r.end_page().unwrap().data
        };

        let edge_off = ((10 * 32 + 10) * 4) as usize;
        let interior_off = ((10 * 32 + 15) * 4) as usize;

        for (label, budget) in [
            ("full-page", MAX_COVERAGE_BAND_BYTES),
            ("banded-512", 512),
            ("banded-128", 128),
        ] {
            let solo = run(false, budget);
            let edge = &solo[edge_off..edge_off + 4];
            assert!(
                (122..=134).contains(&edge[0])
                    && edge[1] == 0
                    && edge[2] == 0
                    && (122..=134).contains(&edge[3]),
                "{label}: half-pixel edge on transparent knockout parent must have alpha ~128 (NOT ~64), got {edge:?}"
            );
            assert_eq!(
                &solo[interior_off..interior_off + 4],
                &[255, 0, 0, 255],
                "{label}: interior must be opaque red"
            );

            let over_blue = run(true, budget);
            let edge_b = &over_blue[edge_off..edge_off + 4];
            assert!(
                (122..=134).contains(&edge_b[0])
                    && edge_b[1] == 0
                    && (122..=134).contains(&edge_b[2])
                    && edge_b[3] >= 253,
                "{label}: half-pixel edge over prior blue sibling must be ~[128,0,128,255], got {edge_b:?}"
            );
            assert_eq!(
                &over_blue[interior_off..interior_off + 4],
                &[255, 0, 0, 255],
                "{label}: interior must fully knock out prior blue sibling"
            );
        }
    }

    #[test]
    fn type3_bitmap_pattern_stencil_bands_within_live_surface_budget() {
        // 8×8 stencil: top half opaque, bottom half transparent.
        let mut stencil = tiny_skia::Pixmap::new(8, 8).unwrap();
        for y in 0..4 {
            for x in 0..8 {
                let off = ((y * 8 + x) * 4) as usize;
                stencil.data_mut()[off..off + 4].copy_from_slice(&[0, 0, 0, 255]);
            }
        }
        // Two-color 4×4 repeating tile: left red, right blue.
        let mut tile = tiny_skia::Pixmap::new(4, 4).unwrap();
        for y in 0..4 {
            for x in 0..4 {
                let off = ((y * 4 + x) * 4) as usize;
                let px = if x < 2 {
                    [255, 0, 0, 255]
                } else {
                    [0, 0, 255, 255]
                };
                tile.data_mut()[off..off + 4].copy_from_slice(&px);
            }
        }
        let paint = tiny_skia::Paint {
            shader: tiny_skia::Pattern::new(
                tile.as_ref(),
                tiny_skia::SpreadMode::Repeat,
                tiny_skia::FilterQuality::Nearest,
                1.0,
                tiny_skia::Transform::identity(),
            ),
            ..Default::default()
        };
        let page_rect = Rect::new(0.0, 0.0, 32.0, 32.0);
        let footprint = tiny_skia::Rect::from_ltrb(4.0, 4.0, 28.0, 28.0).unwrap();
        let transform = tiny_skia::Transform::from_scale(3.0, 3.0).post_translate(4.0, 4.0);

        let run = |extra_live_bytes: u64, max_band_bytes: u64| -> (Vec<u8>, u64) {
            let mut r = CpuRenderer::new();
            r.begin_page(&PageRenderInfo {
                page_rect,
                scale: 1.0,
                background: Color::white(),
            })
            .unwrap();
            // Active clip to exercise clip indexing across vertical and horizontal bands.
            let mut clip = Path::new();
            clip.rect(Rect::new(6.0, 6.0, 26.0, 26.0));
            r.execute(&RenderCommand::PushClip {
                path: clip,
                rule: FillRule::NonZero,
            })
            .unwrap();
            let base_bytes = r.blend_surface_bytes;
            r.blend_surface_bytes = base_bytes.saturating_add(extra_live_bytes);
            let before = r.blend_surface_bytes;
            r.render_type3_pattern_stencil_budgeted(
                ImageSampler::new(stencil.as_ref(), transform, true),
                footprint,
                4,
                4,
                28,
                28,
                0.75,
                &paint,
                max_band_bytes,
            );
            let after = r.blend_surface_bytes;
            assert_eq!(
                after, before,
                "live blend_surface_bytes must be released after stencil banding"
            );
            r.blend_surface_bytes = base_bytes;
            (r.end_page().unwrap().data, after)
        };

        let (full, _) = run(0, MAX_COVERAGE_BAND_BYTES);
        // Tight vertical + horizontal banding via `max_band_bytes = 64` (8 px/band).
        let (tight_band, _) = run(0, 64);
        assert_eq!(
            tight_band, full,
            "banded Type 3 pattern stencil must match unbanded output pixel-for-pixel"
        );

        // Simulate a 7000×7000 page where remaining live surface budget is only
        // 512 bytes (< full 24×24×8 = 4608 bytes): must still band and match!
        let remaining = 512u64;
        let page_bytes = 32u64 * 32 * 4;
        let extra = MAX_BLEND_SURFACE_BYTES - page_bytes - remaining;
        let (tight_live, _) = run(extra, MAX_COVERAGE_BAND_BYTES);
        assert_eq!(
            tight_live, full,
            "stencil near MAX_BLEND_SURFACE_BYTES must band against remaining live room and match pixel-for-pixel"
        );

        // Sanity-check that the stencil actually painted the clipped top half and left
        // the bottom half white.
        let top_red = &full[((8 * 32 + 8) * 4) as usize..((8 * 32 + 8) * 4 + 4) as usize];
        let top_blue = &full[((8 * 32 + 10) * 4) as usize..((8 * 32 + 10) * 4 + 4) as usize];
        let bot_white = &full[((20 * 32 + 8) * 4) as usize..((20 * 32 + 8) * 4 + 4) as usize];
        assert!(
            top_red[0] > 240 && top_red[1] < 80 && top_red[2] < 80,
            "{top_red:?}"
        );
        assert!(
            top_blue[0] < 80 && top_blue[1] < 80 && top_blue[2] > 240,
            "{top_blue:?}"
        );
        assert_eq!(bot_white, &[255, 255, 255, 255]);
    }

    #[test]
    fn tiling_cache_stores_uniform_opaque_color_once_and_reuses_it() {
        let mut cell = DisplayList::new(Rect::new(0.0, 0.0, 16.0, 16.0));
        let mut r = Path::new();
        r.rect(Rect::new(0.0, 0.0, 16.0, 16.0));
        cell.push(RenderCommand::FillPath {
            path: r,
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::rgb(0.2, 0.4, 0.8)),
            alpha: 1.0,
            overprint: None,
        });
        let tiling = Arc::new(TilingPattern {
            commands: Arc::new(cell),
            bbox: Rect::new(0.0, 0.0, 16.0, 16.0),
            x_step: 16.0,
            y_step: 16.0,
            matrix: zpdf_core::Matrix::identity(),
            tiling_type: 1,
        });

        let mut renderer = CpuRenderer::new();
        renderer
            .begin_page(&PageRenderInfo {
                page_rect: Rect::new(0.0, 0.0, 32.0, 32.0),
                scale: 1.0,
                background: Color::white(),
            })
            .unwrap();
        let (_, _, _, _, u1) = renderer
            .prepare_tiling_paint_for(
                &tiling,
                &tiling.commands,
                0,
                None,
                BlendMode::Normal,
                None,
                1.0,
            )
            .expect("first prepare");
        assert!(u1.is_some(), "uniform opaque tile must cache Some(rgba)");
        assert_eq!(renderer.tiling_cache.len(), 1);
        let cached_entry = renderer.tiling_cache.values().next().unwrap();
        assert_eq!(cached_entry.uniform_opaque, u1);
        let (_, _, _, _, u2) = renderer
            .prepare_tiling_paint_for(
                &tiling,
                &tiling.commands,
                0,
                None,
                BlendMode::Normal,
                None,
                1.0,
            )
            .expect("cached prepare");
        assert_eq!(u2, u1, "cache hit must reuse stored uniform_opaque color");
    }

    #[test]
    fn type3_d0_colored_image_preserves_rgb_under_backdrop_dependent_tiling() {
        let d0_stream =
            b"1 0 d0 BI /W 2 /H 2 /CS /RGB /BPC 8 ID \xff\x00\x00\xff\x00\x00\xff\x00\x00\xff\x00\x00 EI";
        let d1_stream =
            b"1 0 0 0 1 1 d1 BI /W 8 /H 8 /BPC 1 /IM true ID \x00\x00\x00\x00\x00\x00\x00\x00 EI";
        let font = zpdf_font::LoadedFont::new_with_data(
            zpdf_font::PdfFontType::Type3 {
                font_matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                char_procs: HashMap::from([
                    ("A".into(), Arc::<[u8]>::from(&d0_stream[..])),
                    ("B".into(), Arc::<[u8]>::from(&d1_stream[..])),
                ]),
                encoding: vec!["A".into(), "B".into()],
                widths: vec![1.0, 1.0],
                first_char: 0,
            },
            "Type3MixedBackdrop".into(),
            Vec::new(),
            zpdf_font::CidWidths::new(1.0),
        );
        let mut fonts = FontCache::new();
        let font_id = fonts.insert("F1".into(), font);

        // Backdrop-dependent Multiply blue tiling pattern with 0.5 glyph opacity
        // so it enters the multi-pass coverage branch.
        let mut cell = DisplayList::new(Rect::new(0.0, 0.0, 8.0, 8.0));
        cell.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Multiply,
            isolated: false,
            knockout: false,
            bounds: Rect::new(0.0, 0.0, 8.0, 8.0),
            alpha: 1.0,
            mask: None,
        });
        let mut r = Path::new();
        r.rect(Rect::new(0.0, 0.0, 8.0, 8.0));
        cell.push(RenderCommand::FillPath {
            path: r,
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::rgb(0.0, 0.0, 1.0)),
            alpha: 1.0,
            overprint: None,
        });
        cell.push(RenderCommand::PopBlendGroup);
        let tiling = Arc::new(TilingPattern {
            commands: Arc::new(cell),
            bbox: Rect::new(0.0, 0.0, 8.0, 8.0),
            x_step: 8.0,
            y_step: 8.0,
            matrix: zpdf_core::Matrix::identity(),
            tiling_type: 1,
        });

        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 60.0, 40.0));
        dl.push(RenderCommand::DrawGlyphRun(GlyphRun {
            font_id,
            font_size: 20.0,
            glyphs: vec![
                PositionedGlyph {
                    glyph_id: 0,
                    code_len: 1,
                    code: b'A' as u32,
                    x: 0.0,
                    y: 0.0,
                    advance: 20.0,
                    x_scale: 1.0,
                },
                PositionedGlyph {
                    glyph_id: 1,
                    code_len: 1,
                    code: b'B' as u32,
                    x: 20.0,
                    y: 0.0,
                    advance: 20.0,
                    x_scale: 1.0,
                },
            ],
            paint: Paint::Tiling(tiling),
            alpha: 0.5,
            overprint: None,
            transform: zpdf_core::Matrix::translate(8.0, 10.0),
            h_scale: 1.0,
        }));

        let rendered = CpuRenderer::new()
            .with_fonts(&fonts)
            .render_display_list(&dl, 1.0)
            .expect("cpu render");
        let px = |x: u32, y: u32| -> [u8; 3] {
            let off = ((y * rendered.width + x) * 4) as usize;
            [
                rendered.data[off],
                rendered.data[off + 1],
                rendered.data[off + 2],
            ]
        };
        // 'A' (d0 opaque red image at alpha 0.5 over white) = pink [255, ~128, ~128].
        let a_px = px(18, 20);
        assert!(
            a_px[0] > 245 && (118..=138).contains(&a_px[1]) && (118..=138).contains(&a_px[2]),
            "d0 red image at 0.5 alpha under backdrop-dependent blue tiling must stay pink, got {a_px:?}"
        );
        // 'B' (d1 stencil with Multiply blue at alpha 0.5 over white) = light blue [~128, ~128, 255].
        let b_px = px(38, 20);
        assert!(
            (118..=138).contains(&b_px[0]) && (118..=138).contains(&b_px[1]) && b_px[2] > 245,
            "d1 stencil with backdrop-dependent blue tiling at 0.5 alpha must be light blue, got {b_px:?}"
        );
    }

    #[test]
    fn type3_d0_explicit_vector_colors_and_glyph_clips_under_backdrop_tiling() {
        // 'A' (`d0`): explicit red fill + explicit green stroke under backdrop-dependent blue tiling.
        let d0_vec = b"1 0 d0 1 0 0 rg 0 0 0.5 1 re f 0 1 0 RG 0.3 w 0.75 0.1 m 0.75 0.9 l S";
        // 'B' (`d1`): glyph-local clip on full-width image mask, restored with Q before second draw.
        let d1_clip = b"1 0 0 0 1 1 d1 \
            q 0 0 0.4 1 re W n \
            BI /W 8 /H 8 /BPC 1 /IM true ID \x00\x00\x00\x00\x00\x00\x00\x00 EI \
            Q 0.7 0 0.3 1 re f";
        let font = zpdf_font::LoadedFont::new_with_data(
            zpdf_font::PdfFontType::Type3 {
                font_matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                char_procs: HashMap::from([
                    ("A".into(), Arc::<[u8]>::from(&d0_vec[..])),
                    ("B".into(), Arc::<[u8]>::from(&d1_clip[..])),
                ]),
                encoding: vec!["A".into(), "B".into()],
                widths: vec![1.0, 1.0],
                first_char: 0,
            },
            "Type3VecAndClip".into(),
            Vec::new(),
            zpdf_font::CidWidths::new(1.0),
        );
        let mut fonts = FontCache::new();
        let font_id = fonts.insert("F1".into(), font);

        let mut cell = DisplayList::new(Rect::new(0.0, 0.0, 8.0, 8.0));
        cell.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Multiply,
            isolated: false,
            knockout: false,
            bounds: Rect::new(0.0, 0.0, 8.0, 8.0),
            alpha: 1.0,
            mask: None,
        });
        let mut r = Path::new();
        r.rect(Rect::new(0.0, 0.0, 8.0, 8.0));
        cell.push(RenderCommand::FillPath {
            path: r,
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::rgb(0.0, 0.0, 1.0)),
            alpha: 1.0,
            overprint: None,
        });
        cell.push(RenderCommand::PopBlendGroup);
        let tiling = Arc::new(TilingPattern {
            commands: Arc::new(cell),
            bbox: Rect::new(0.0, 0.0, 8.0, 8.0),
            x_step: 8.0,
            y_step: 8.0,
            matrix: zpdf_core::Matrix::identity(),
            tiling_type: 1,
        });

        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 40.0));
        dl.push(RenderCommand::DrawGlyphRun(GlyphRun {
            font_id,
            font_size: 40.0,
            glyphs: vec![
                PositionedGlyph {
                    glyph_id: 0,
                    code_len: 1,
                    code: b'A' as u32,
                    x: 0.0,
                    y: 0.0,
                    advance: 40.0,
                    x_scale: 1.0,
                },
                PositionedGlyph {
                    glyph_id: 1,
                    code_len: 1,
                    code: b'B' as u32,
                    x: 40.0,
                    y: 0.0,
                    advance: 40.0,
                    x_scale: 1.0,
                },
            ],
            paint: Paint::Tiling(tiling),
            alpha: 1.0,
            overprint: None,
            transform: zpdf_core::Matrix::translate(10.0, 0.0),
            h_scale: 1.0,
        }));

        let rendered = CpuRenderer::new()
            .with_fonts(&fonts)
            .render_display_list(&dl, 1.0)
            .expect("cpu render");
        let px = |x: u32, y: u32| -> [u8; 3] {
            let off = ((y * rendered.width + x) * 4) as usize;
            [
                rendered.data[off],
                rendered.data[off + 1],
                rendered.data[off + 2],
            ]
        };
        // 'A' at x=[10..50]: red fill at x=20, green stroke at x=40.
        assert!(
            px(20, 20)[0] > 240 && px(20, 20)[2] < 15,
            "{:?}",
            px(20, 20)
        );
        assert!(
            px(40, 20)[1] > 240 && px(40, 20)[2] < 15,
            "{:?}",
            px(40, 20)
        );
        // 'B' at x=[50..90]: clipped left=[50..66] blue, gap=[66..78] white, restored right=[78..90] blue.
        assert!(
            px(58, 20)[2] > 240 && px(58, 20)[0] < 15,
            "{:?}",
            px(58, 20)
        );
        assert_eq!(px(72, 20), [255, 255, 255]);
        assert!(
            px(84, 20)[2] > 240 && px(84, 20)[0] < 15,
            "{:?}",
            px(84, 20)
        );
    }

    #[test]
    fn inline_image_straight_alpha_matches_premultiplied_on_white() {
        let render_inline = |data: Vec<u8>, premultiplied: bool| -> [u8; 4] {
            let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 8.0, 8.0));
            dl.push(RenderCommand::DrawInlineImage(
                zpdf_display_list::InlineImageDraw {
                    image: Arc::new(zpdf_display_list::InlineImage {
                        width: 1,
                        height: 1,
                        data,
                        has_alpha: true,
                        is_image_mask: false,
                        premultiplied,
                    }),
                    transform: zpdf_core::Matrix::new(8.0, 0.0, 0.0, 8.0, 0.0, 0.0),
                    alpha: 1.0,
                    interpolate: false,
                },
            ));
            let page = CpuRenderer::new()
                .render_display_list(&dl, 1.0)
                .expect("render");
            let idx = ((4 * page.width + 4) * 4) as usize;
            page.data[idx..idx + 4].try_into().unwrap()
        };

        let straight = render_inline(vec![128, 0, 0, 128], false);
        let premul = render_inline(vec![64, 0, 0, 128], true);
        assert_eq!(
            straight, premul,
            "straight-alpha [128,0,0,128] must composite identically to premultiplied [64,0,0,128]"
        );
        assert!(
            (187..=195).contains(&straight[0])
                && (123..=131).contains(&straight[1])
                && (123..=131).contains(&straight[2])
                && straight[3] == 255,
            "expected ~[191, 127, 127, 255] on white, got {straight:?}"
        );
    }

    #[test]
    fn type3_soft_mask_shares_decoded_inline_images_across_placements() {
        use zpdf_font::{LoadedFont, PdfFontType, Type3FormXObject, Type3Resources, Type3SoftMask};

        // 2x1 mask image: left pixel white (visible), right pixel black (masked).
        let mask_img_stream = b"q 20 0 0 20 0 0 cm BI /W 2 /H 1 /BPC 8 /CS /G ID \xff\x00 EI Q";
        let mut form_dict = zpdf_core::PdfDict::new();
        form_dict.insert(
            zpdf_core::PdfName::new("BBox"),
            zpdf_core::PdfObject::Array(vec![
                zpdf_core::PdfObject::Real(0.0),
                zpdf_core::PdfObject::Real(0.0),
                zpdf_core::PdfObject::Real(20.0),
                zpdf_core::PdfObject::Real(20.0),
            ]),
        );
        let group = Arc::new(Type3FormXObject {
            dict: form_dict,
            data: Arc::from(&mask_img_stream[..]),
            resources: None,
        });
        let mut t3_res = Type3Resources::default();
        t3_res.ext_g_state_smasks.insert(
            "GSImgMask".into(),
            Type3SoftMask::Dict {
                is_alpha: false,
                group,
                backdrop_luma: 0.0,
                transfer: None,
            },
        );
        // Include both an explicit colored fill and an inherited fill so
        // `render_type3_backdrop_tiling` exercises its explicit-colored branch too.
        let charproc = b"20 0 d0 /GSImgMask gs 0 0 20 20 re f 1 0 0 rg 0 0 20 20 re f";
        let font = LoadedFont::new_with_data(
            PdfFontType::Type3 {
                font_matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                char_procs: HashMap::from([("A".into(), Arc::<[u8]>::from(&charproc[..]))]),
                encoding: vec!["A".into()],
                widths: vec![20.0],
                first_char: 0,
            },
            "Type3SharedMaskImg".into(),
            Vec::new(),
            zpdf_font::CidWidths::new(20.0),
        )
        .with_type3_resources(Arc::new(t3_res));
        let mut fonts = FontCache::new();
        let font_id = fonts.insert("F1".into(), font);

        let glyph_at = |x: f32| PositionedGlyph {
            glyph_id: 0,
            code_len: 1,
            code: b'A' as u32,
            x,
            y: 0.0,
            advance: 20.0,
            x_scale: 1.0,
        };
        let extract_mask_inline_arcs = |renderer: &CpuRenderer<'_>| {
            let mut arcs: Vec<Arc<zpdf_display_list::InlineImage>> = Vec::new();
            for entry in renderer.soft_mask_planes.values() {
                for cmd in &entry._commands.commands {
                    if let RenderCommand::DrawInlineImage(draw) = cmd {
                        arcs.push(Arc::clone(&draw.image));
                    }
                }
            }
            arcs
        };

        // 1. Solid Type 3 path (`render_type3_glyph_commands`).
        let mut solid_renderer = CpuRenderer::new().with_fonts(&fonts);
        solid_renderer
            .begin_page(&PageRenderInfo {
                page_rect: Rect::new(0.0, 0.0, 60.0, 20.0),
                scale: 1.0,
                background: Color::white(),
            })
            .expect("begin solid");
        solid_renderer
            .execute(&RenderCommand::DrawGlyphRun(GlyphRun {
                font_id,
                font_size: 1.0,
                glyphs: vec![glyph_at(0.0), glyph_at(30.0)],
                paint: Paint::Solid(Color::black()),
                alpha: 1.0,
                overprint: None,
                transform: zpdf_core::Matrix::identity(),
                h_scale: 1.0,
            }))
            .expect("execute solid");
        let solid_arcs = extract_mask_inline_arcs(&solid_renderer);
        assert_eq!(
            solid_arcs.len(),
            4,
            "two separated placements × two masked fills should retain four mask entries"
        );
        assert!(
            solid_arcs.iter().all(|a| Arc::ptr_eq(&solid_arcs[0], a)),
            "solid Type 3 replay must share one Arc<InlineImage> across all placements"
        );
        let solid_page = solid_renderer.end_page().expect("end solid");
        for bx in [0u32, 30] {
            let left_idx = ((10 * solid_page.width + bx + 5) * 4) as usize;
            let right_idx = ((10 * solid_page.width + bx + 15) * 4) as usize;
            assert!(solid_page.data[left_idx] > 240 && solid_page.data[left_idx + 1] < 15);
            assert!(solid_page.data[right_idx] > 240 && solid_page.data[right_idx + 1] > 240);
        }

        // 2. Backdrop-dependent tiling Type 3 path (`render_type3_backdrop_tiling`).
        let mut tile_dl = DisplayList::new(Rect::new(0.0, 0.0, 10.0, 10.0));
        tile_dl.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Multiply,
            isolated: false,
            knockout: false,
            bounds: Rect::new(0.0, 0.0, 10.0, 10.0),
            alpha: 1.0,
            mask: None,
        });
        tile_dl.push(RenderCommand::FillPath {
            path: rect_path(0.0, 0.0, 10.0, 10.0),
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::rgb(0.0, 0.0, 1.0)),
            alpha: 1.0,
            overprint: None,
        });
        tile_dl.push(RenderCommand::PopBlendGroup);
        let tiling = Arc::new(TilingPattern {
            commands: Arc::new(tile_dl),
            bbox: Rect::new(0.0, 0.0, 10.0, 10.0),
            x_step: 10.0,
            y_step: 10.0,
            matrix: zpdf_core::Matrix::identity(),
            tiling_type: 1,
        });
        let mut tiling_renderer = CpuRenderer::new().with_fonts(&fonts);
        tiling_renderer
            .begin_page(&PageRenderInfo {
                page_rect: Rect::new(0.0, 0.0, 60.0, 20.0),
                scale: 1.0,
                background: Color::white(),
            })
            .expect("begin tiling");
        tiling_renderer
            .execute(&RenderCommand::DrawGlyphRun(GlyphRun {
                font_id,
                font_size: 1.0,
                glyphs: vec![glyph_at(0.0), glyph_at(30.0)],
                paint: Paint::Tiling(tiling),
                alpha: 1.0,
                overprint: None,
                transform: zpdf_core::Matrix::identity(),
                h_scale: 1.0,
            }))
            .expect("execute tiling");
        let tiling_arcs = extract_mask_inline_arcs(&tiling_renderer);
        assert!(
            tiling_arcs.len() >= 2,
            "expected at least 2 retained mask entries across separated placements, got {}",
            tiling_arcs.len()
        );
        assert!(
            tiling_arcs.iter().all(|a| Arc::ptr_eq(&tiling_arcs[0], a)),
            "tiling Type 3 replay must share one Arc<InlineImage> across all placements"
        );
        let _ = tiling_renderer.end_page().expect("end tiling");
    }

    #[test]
    fn type3_soft_mask_nonuniform_text_scale_preserves_directional_stroke_and_clip_stroke() {
        use zpdf_font::{LoadedFont, PdfFontType, Type3FormXObject, Type3Resources, Type3SoftMask};

        // Mask draws a 12-unit-wide white cross centered at glyph (40, 40):
        //   vertical bar x=40, y=[10..70] -> under 0.5x H-scale, becomes x=20 with width 6 (x=[17..23])
        //   horizontal bar y=40, x=[10..70] -> under 1.0x V-scale, stays y=40 with thickness 12 (y=[34..46])
        let mask_stream = b"1 G 12 w 40 10 m 40 70 l S 10 40 m 70 40 l S";
        let mut form_dict = zpdf_core::PdfDict::new();
        form_dict.insert(
            zpdf_core::PdfName::new("BBox"),
            zpdf_core::PdfObject::Array(vec![
                zpdf_core::PdfObject::Real(0.0),
                zpdf_core::PdfObject::Real(0.0),
                zpdf_core::PdfObject::Real(80.0),
                zpdf_core::PdfObject::Real(80.0),
            ]),
        );
        let group = Arc::new(Type3FormXObject {
            dict: form_dict,
            data: Arc::from(&mask_stream[..]),
            resources: None,
        });
        let mut t3_res = Type3Resources::default();
        t3_res.ext_g_state_smasks.insert(
            "GSStroke".into(),
            Type3SoftMask::Dict {
                is_alpha: false,
                group,
                backdrop_luma: 0.0,
                transfer: None,
            },
        );
        let charproc = b"80 0 d0 /GSStroke gs 1 0 0 rg 0 0 80 80 re f";
        let font = LoadedFont::new_with_data(
            PdfFontType::Type3 {
                font_matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                char_procs: HashMap::from([("A".into(), Arc::<[u8]>::from(&charproc[..]))]),
                encoding: vec!["A".into()],
                widths: vec![80.0],
                first_char: 0,
            },
            "Type3NonUniformMask".into(),
            Vec::new(),
            zpdf_font::CidWidths::new(80.0),
        )
        .with_type3_resources(Arc::new(t3_res));
        let mut fonts = FontCache::new();
        let font_id = fonts.insert("F1".into(), font);

        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 60.0, 80.0));
        dl.push(RenderCommand::DrawGlyphRun(GlyphRun {
            font_id,
            font_size: 1.0,
            glyphs: vec![PositionedGlyph {
                glyph_id: 0,
                code_len: 1,
                code: b'A' as u32,
                x: 0.0,
                y: 0.0,
                advance: 80.0,
                x_scale: 1.0,
            }],
            paint: Paint::Solid(Color::black()),
            alpha: 1.0,
            overprint: None,
            transform: zpdf_core::Matrix::identity(),
            h_scale: 0.5,
        }));
        let page = CpuRenderer::new()
            .with_fonts(&fonts)
            .render_display_list(&dl, 1.0)
            .expect("render");
        let px = |x: u32, pdf_y: u32| -> [u8; 3] {
            let py = page.height - 1 - pdf_y;
            let idx = ((py * page.width + x) * 4) as usize;
            [page.data[idx], page.data[idx + 1], page.data[idx + 2]]
        };
        // Vertical stroke at x=20, width 6 -> x=[17..23] at y=60:
        // x=22 is inside (red), x=24 is outside (white; averaged 75% width=9 would reach 24.5!).
        let v_in = px(22, 60);
        let v_out = px(24, 60);
        assert!(
            v_in[0] > 240 && v_in[1] < 15 && v_in[2] < 15,
            "vertical mask stroke at x=22 must be red (width=6), got {v_in:?}"
        );
        assert!(
            v_out[0] > 240 && v_out[1] > 240 && v_out[2] > 240,
            "vertical mask stroke at x=24 must be white (not averaged width=9), got {v_out:?}"
        );
        // Horizontal stroke at y=40, thickness 12 -> y=[34..46] at x=10:
        // y=45 is inside (red; averaged 75% thickness=9 would stop at 44.5!), y=47 is outside (white).
        let h_in = px(10, 45);
        let h_out = px(10, 47);
        assert!(
            h_in[0] > 240 && h_in[1] < 15 && h_in[2] < 15,
            "horizontal mask stroke at y=45 must be red (thickness=12), got {h_in:?}"
        );
        assert!(
            h_out[0] > 240 && h_out[1] > 240 && h_out[2] > 240,
            "horizontal mask stroke at y=47 must be white, got {h_out:?}"
        );

        // Also verify `PushClipStroke` preserves directional widths under 0.5x H-scale.
        let mut cross = Path::new();
        cross.move_to(Point::new(40.0, 10.0));
        cross.line_to(Point::new(40.0, 70.0));
        cross.move_to(Point::new(10.0, 40.0));
        cross.line_to(Point::new(70.0, 40.0));
        let mut clip_mask_dl = DisplayList::new(Rect::new(0.0, 0.0, 80.0, 80.0));
        clip_mask_dl.push(RenderCommand::PushClipStroke {
            path: cross,
            style: StrokeStyle {
                width: 12.0,
                ..StrokeStyle::default()
            },
        });
        clip_mask_dl.push(RenderCommand::FillPath {
            path: rect_path(0.0, 0.0, 80.0, 80.0),
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::white()),
            alpha: 1.0,
            overprint: None,
        });
        clip_mask_dl.push(RenderCommand::PopClip);
        let src_mask = SoftMask {
            kind: SoftMaskKind::Luminosity,
            commands: Arc::new(clip_mask_dl),
            offset: (0.0, 0.0),
            backdrop_luma: 0.0,
            transfer: None,
        };
        let mapped = src_mask.transform_with_images(
            &zpdf_core::Matrix::scale(0.5, 1.0),
            &|_| None,
            &|p, s, m, c| {
                transform_stroke_to_page(p, s, m, c, Some(Rect::new(0.0, 0.0, 60.0, 80.0)), 1.0)
            },
        );
        let mut clip_dl = DisplayList::new(Rect::new(0.0, 0.0, 60.0, 80.0));
        clip_dl.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Normal,
            isolated: true,
            knockout: false,
            bounds: Rect::new(0.0, 0.0, 60.0, 80.0),
            alpha: 1.0,
            mask: Some(mapped),
        });
        clip_dl.push(RenderCommand::FillPath {
            path: rect_path(0.0, 0.0, 60.0, 80.0),
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::rgb(1.0, 0.0, 0.0)),
            alpha: 1.0,
            overprint: None,
        });
        clip_dl.push(RenderCommand::PopBlendGroup);
        let clip_page = CpuRenderer::new()
            .render_display_list(&clip_dl, 1.0)
            .expect("render clip stroke mask");
        let cpx = |x: u32, pdf_y: u32| -> [u8; 3] {
            let py = clip_page.height - 1 - pdf_y;
            let idx = ((py * clip_page.width + x) * 4) as usize;
            [
                clip_page.data[idx],
                clip_page.data[idx + 1],
                clip_page.data[idx + 2],
            ]
        };
        assert!(cpx(22, 60)[0] > 240 && cpx(22, 60)[1] < 15);
        assert!(cpx(24, 60)[0] > 240 && cpx(24, 60)[1] > 240);
        assert!(cpx(10, 45)[0] > 240 && cpx(10, 45)[1] < 15);
        assert!(cpx(10, 47)[0] > 240 && cpx(10, 47)[1] > 240);
    }

    #[test]
    fn collect_type3_mask_inline_images_deduplicates_shared_nested_mask_dag() {
        let mut images = ImageCache::new();
        let img_id = images.insert(zpdf_image::DecodedImage {
            width: 2,
            height: 2,
            data: vec![255; 16],
            has_alpha: true,
            is_image_mask: false,
            premultiplied: true,
        });
        let mut leaf = DisplayList::new(Rect::new(0.0, 0.0, 10.0, 10.0));
        leaf.push(RenderCommand::DrawImage(ImageDraw {
            image_id: img_id,
            transform: zpdf_core::Matrix::identity(),
            alpha: 1.0,
            is_image_mask: false,
            interpolate: false,
        }));
        let mut level = Arc::new(leaf);
        for _ in 0..6 {
            let mut parent = DisplayList::new(Rect::new(0.0, 0.0, 10.0, 10.0));
            for _ in 0..2 {
                parent.push(RenderCommand::PushBlendGroup {
                    blend_mode: BlendMode::Normal,
                    isolated: true,
                    knockout: false,
                    bounds: Rect::new(0.0, 0.0, 10.0, 10.0),
                    alpha: 1.0,
                    mask: Some(SoftMask {
                        kind: SoftMaskKind::Luminosity,
                        commands: Arc::clone(&level),
                        offset: (0.0, 0.0),
                        backdrop_luma: 0.0,
                        transfer: None,
                    }),
                });
                parent.push(RenderCommand::PopBlendGroup);
            }
            level = Arc::new(parent);
        }
        let collected = collect_type3_mask_inline_images(&level, &images);
        assert_eq!(collected.len(), 1);
        assert_eq!(collected[&img_id].data.len(), 16);
    }

    #[test]
    fn cpu_uncached_type3_mask_images_stay_within_soft_mask_cache_budget() {
        use zpdf_font::{
            LoadedFont, PdfFontType, Type3FormXObject, Type3ImageXObject, Type3Resources,
            Type3SoftMask, Type3XObject,
        };

        // 32x32 grayscale bitmap mask: left half white (255), right half black (0).
        // Decoded RGBA size is 32*32*4 = 4096 bytes per uncached glyph interpretation.
        let mut gray = vec![0u8; 32 * 32];
        for y in 0..32 {
            for x in 0..16 {
                gray[y * 32 + x] = 255;
            }
        }
        let mut img_dict = zpdf_core::PdfDict::new();
        img_dict.insert(
            zpdf_core::PdfName::new("Width"),
            zpdf_core::PdfObject::Integer(32),
        );
        img_dict.insert(
            zpdf_core::PdfName::new("Height"),
            zpdf_core::PdfObject::Integer(32),
        );
        img_dict.insert(
            zpdf_core::PdfName::new("BitsPerComponent"),
            zpdf_core::PdfObject::Integer(8),
        );
        img_dict.insert(
            zpdf_core::PdfName::new("ColorSpace"),
            zpdf_core::PdfObject::Name(zpdf_core::PdfName::new("DeviceGray")),
        );
        let mask_img = Arc::new(Type3ImageXObject {
            dict: img_dict,
            data: Arc::from(gray),
            smask: None,
            mask_stream: None,
        });
        let mut form_res = Type3Resources::default();
        form_res
            .xobjects
            .insert("MImg".into(), Type3XObject::Image(mask_img));
        let mut form_dict = zpdf_core::PdfDict::new();
        form_dict.insert(
            zpdf_core::PdfName::new("BBox"),
            zpdf_core::PdfObject::Array(vec![
                zpdf_core::PdfObject::Real(0.0),
                zpdf_core::PdfObject::Real(0.0),
                zpdf_core::PdfObject::Real(20.0),
                zpdf_core::PdfObject::Real(20.0),
            ]),
        );
        let group = Arc::new(Type3FormXObject {
            dict: form_dict,
            data: Arc::from(&b"q 20 0 0 20 0 0 cm /MImg Do Q"[..]),
            resources: Some(Arc::new(form_res)),
        });
        let mut t3_res = Type3Resources::default();
        t3_res.ext_g_state_smasks.insert(
            "GSImg".into(),
            Type3SoftMask::Dict {
                is_alpha: false,
                group,
                backdrop_luma: 0.0,
                transfer: None,
            },
        );
        let charproc = b"20 0 d0 /GSImg gs 1 0 0 rg 0 0 20 20 re f";
        let font = LoadedFont::new_with_data(
            PdfFontType::Type3 {
                font_matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                char_procs: HashMap::from([("A".into(), Arc::<[u8]>::from(&charproc[..]))]),
                encoding: vec!["A".into()],
                widths: vec![20.0],
                first_char: 0,
            },
            "UncachedMaskImgCpu".into(),
            Vec::new(),
            zpdf_font::CidWidths::new(20.0),
        )
        .with_type3_resources(Arc::new(t3_res));
        let mut fonts = FontCache::new();
        let font_id = fonts.insert("F1".into(), font);

        let glyphs: Vec<PositionedGlyph> = (0..10)
            .map(|i| PositionedGlyph {
                glyph_id: 0,
                code_len: 1,
                code: b'A' as u32,
                x: (i * 20) as f32,
                y: 0.0,
                advance: 20.0,
                x_scale: 1.0,
            })
            .collect();
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 200.0, 20.0));
        dl.push(RenderCommand::DrawGlyphRun(GlyphRun {
            font_id,
            font_size: 1.0,
            glyphs,
            paint: Paint::Solid(Color::black()),
            alpha: 1.0,
            overprint: None,
            transform: zpdf_core::Matrix::identity(),
            h_scale: 1.0,
        }));

        // Budget smaller than 3 uncached placements' combined planes + 4096-byte
        // InlineImage payloads (10 placements would retain >80 KB if unaccounted).
        let budget = 20_000u64;
        let mut renderer = CpuRenderer::new().with_fonts(&fonts);
        renderer.max_soft_mask_cache_bytes = budget;

        let info = PageRenderInfo {
            page_rect: dl.page_rect,
            scale: 1.0,
            background: Color::white(),
        };
        renderer.begin_page(&info).expect("begin_page");
        // Simulate full glyph cache after `begin_page` resets page-scoped caches
        // so every placement re-interprets the glyph.
        renderer.type3_glyph_commands = MAX_CACHED_TYPE3_COMMANDS;
        for cmd in &dl.commands {
            renderer.execute(cmd).expect("execute");
        }
        assert!(
            renderer.type3_glyphs.is_empty(),
            "glyph cache admission must remain denied"
        );
        assert!(
            renderer.soft_mask_cache_bytes <= budget,
            "accounted soft-mask cache bytes {} exceeded budget {budget}",
            renderer.soft_mask_cache_bytes
        );
        // Independently sum actual coverage-plane bytes + distinct retained
        // InlineImage pixel buffers reachable from `soft_mask_planes`.
        let mut seen_inlines = std::collections::HashSet::new();
        let mut actual_retained: u64 = 0;
        for entry in renderer.soft_mask_planes.values() {
            actual_retained += entry.plane.len() as u64;
            for cmd in &entry._commands.commands {
                if let RenderCommand::DrawInlineImage(d) = cmd {
                    if seen_inlines.insert(Arc::as_ptr(&d.image) as usize) {
                        actual_retained += d.image.data.len() as u64;
                    }
                }
            }
        }
        assert!(
            actual_retained <= budget,
            "actual retained mask plane + inline-image bytes {actual_retained} exceeded budget {budget}"
        );

        let page = renderer.end_page().expect("end_page");
        let px = |x: u32, y: u32| -> [u8; 3] {
            let idx = ((y * page.width + x) * 4) as usize;
            [page.data[idx], page.data[idx + 1], page.data[idx + 2]]
        };
        for i in 0..10u32 {
            let left = px(i * 20 + 4, 10);
            let right = px(i * 20 + 16, 10);
            assert!(
                left[0] > 240 && left[1] < 15 && left[2] < 15,
                "placement {i} left half must be red, got {left:?}"
            );
            assert!(
                right[0] > 240 && right[1] > 240 && right[2] > 240,
                "placement {i} right half must be white, got {right:?}"
            );
        }
    }

    #[test]
    fn cpu_type3_soft_mask_long_clipped_dashed_stroke_preserves_dash_gaps() {
        use zpdf_font::{LoadedFont, PdfFontType, Type3FormXObject, Type3Resources, Type3SoftMask};

        // 4,000,000-unit dashed line with period 32 -> 125,000 dash repeats,
        // exceeding the naive full-path MAX_DASH_REPEATS (100,000) guard,
        // clipped to a small [0 0 80 20] mask Form BBox.
        // Under h_scale=0.5:
        //   glyph 'A' (-2,000,000..2,000,000): dashes at glyph [0..16], [32..48], [64..80]
        //     -> page x=[0..8], [16..24], [32..40]; gaps at page x=[8..16], [24..32].
        //   glyph 'B' (-2,000,016..2,000,000): shifted by half period (16) -> swapped!
        let make_mask = |start_x: i64, hairline: bool| -> Type3SoftMask {
            let stream = if hairline {
                format!("1 G 2 0 0 1 0 0 cm 0 w [16 16] 0 d {start_x} 10.5 m 2000000 10.5 l S")
            } else {
                format!("1 G 10 w [16 16] 0 d {start_x} 10 m 2000000 10 l S")
            };
            let mut form_dict = zpdf_core::PdfDict::new();
            form_dict.insert(
                zpdf_core::PdfName::new("BBox"),
                zpdf_core::PdfObject::Array(vec![
                    zpdf_core::PdfObject::Real(0.0),
                    zpdf_core::PdfObject::Real(0.0),
                    zpdf_core::PdfObject::Real(80.0),
                    zpdf_core::PdfObject::Real(20.0),
                ]),
            );
            Type3SoftMask::Dict {
                is_alpha: false,
                group: Arc::new(Type3FormXObject {
                    dict: form_dict,
                    data: Arc::from(stream.into_bytes()),
                    resources: None,
                }),
                backdrop_luma: 0.0,
                transfer: None,
            }
        };
        let mut t3_res = Type3Resources::default();
        t3_res
            .ext_g_state_smasks
            .insert("GSDashA".into(), make_mask(-2_000_000, false));
        t3_res
            .ext_g_state_smasks
            .insert("GSDashB".into(), make_mask(-2_000_016, false));
        t3_res
            .ext_g_state_smasks
            .insert("GSDashC".into(), make_mask(-2_000_000, true));
        t3_res
            .ext_g_state_smasks
            .insert("GSDashD".into(), make_mask(-2_000_016, true));
        let charproc_a = b"80 0 d0 /GSDashA gs 1 0 0 rg 0 0 80 20 re f";
        let charproc_b = b"80 0 d0 /GSDashB gs 1 0 0 rg 0 0 80 20 re f";
        let charproc_c = b"80 0 d0 /GSDashC gs 1 0 0 rg 0 0 80 20 re f";
        let charproc_d = b"80 0 d0 /GSDashD gs 1 0 0 rg 0 0 80 20 re f";
        let font = LoadedFont::new_with_data(
            PdfFontType::Type3 {
                font_matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
                char_procs: HashMap::from([
                    ("A".into(), Arc::<[u8]>::from(&charproc_a[..])),
                    ("B".into(), Arc::<[u8]>::from(&charproc_b[..])),
                    ("C".into(), Arc::<[u8]>::from(&charproc_c[..])),
                    ("D".into(), Arc::<[u8]>::from(&charproc_d[..])),
                ]),
                encoding: vec!["A".into(), "B".into(), "C".into(), "D".into()],
                widths: vec![80.0; 4],
                first_char: 0,
            },
            "LongClippedDashMaskCpu".into(),
            Vec::new(),
            zpdf_font::CidWidths::new(80.0),
        )
        .with_type3_resources(Arc::new(t3_res));
        let mut fonts = FontCache::new();
        let font_id = fonts.insert("F1".into(), font);

        let render_glyph = |glyph_id: u16| {
            let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 40.0, 20.0));
            dl.push(RenderCommand::DrawGlyphRun(GlyphRun {
                font_id,
                font_size: 1.0,
                glyphs: vec![PositionedGlyph {
                    glyph_id,
                    code_len: 1,
                    code: b'A' as u32 + glyph_id as u32,
                    x: 0.0,
                    y: 0.0,
                    advance: 80.0,
                    x_scale: 1.0,
                }],
                paint: Paint::Solid(Color::black()),
                alpha: 1.0,
                overprint: None,
                transform: zpdf_core::Matrix::identity(),
                h_scale: 0.5,
            }));
            CpuRenderer::new()
                .with_fonts(&fonts)
                .render_display_list(&dl, 1.0)
                .expect("render")
        };

        let page_a = render_glyph(0);
        let page_b = render_glyph(1);
        // For C and D, the inner 2x scale cancels h_scale. Each on-run
        // should span 16 page units, with a half-period shift for D.
        let page_c = render_glyph(2);
        let page_d = render_glyph(3);
        for x in [4, 12, 20, 28, 36] {
            assert_eq!(px(&page_c, x, 9)[1] < 15, x % 32 < 16, "C x={x}");
            assert_eq!(px(&page_d, x, 9)[1] < 15, x % 32 >= 16, "D x={x}");
        }
        let is_red = |page: &crate::RenderedPage, x: u32| {
            let idx = ((10 * page.width + x) * 4) as usize;
            page.data[idx] > 240 && page.data[idx + 1] < 15 && page.data[idx + 2] < 15
        };
        let is_white = |page: &crate::RenderedPage, x: u32| {
            let idx = ((10 * page.width + x) * 4) as usize;
            page.data[idx] > 240 && page.data[idx + 1] > 240 && page.data[idx + 2] > 240
        };

        for x in [4u32, 20, 36] {
            assert!(is_red(&page_a, x), "glyph A x={x} must be red dash");
            assert!(
                is_white(&page_b, x),
                "glyph B (shifted half period) x={x} must be white gap"
            );
        }
        for x in [12u32, 28] {
            assert!(
                is_white(&page_a, x),
                "glyph A x={x} must be white dash gap (not solid)"
            );
            assert!(
                is_red(&page_b, x),
                "glyph B (shifted half period) x={x} must be red dash"
            );
        }
    }

    #[test]
    fn cpu_soft_mask_cache_skips_one_command_mask_whose_path_exceeds_budget() {
        // Build a single FillPath command covering [0..20, 0..20] with 500
        // vertices (>8 KB of owned Path slot storage) on a tiny 20x20 canvas
        // whose coverage plane is only 400 bytes.
        let mut big_path = Path::new();
        big_path.move_to(Point::new(0.0, 0.0));
        for i in 1..=250 {
            let x = 20.0 * (i as f64) / 250.0;
            big_path.line_to(Point::new(x, 0.0));
        }
        for i in 1..=250 {
            let x = 20.0 * (1.0 - (i as f64) / 250.0);
            big_path.line_to(Point::new(x, 20.0));
        }
        big_path.close();
        assert!(
            big_path.heap_bytes() > 4096,
            "expected large path allocation, got {}",
            big_path.heap_bytes()
        );

        let mut mask_dl = DisplayList::new(Rect::new(0.0, 0.0, 20.0, 20.0));
        mask_dl.push(RenderCommand::FillPath {
            path: big_path,
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::white()),
            alpha: 1.0,
            overprint: None,
        });
        assert_eq!(mask_dl.commands.len(), 1);
        let mask = SoftMask {
            kind: SoftMaskKind::Luminosity,
            commands: Arc::new(mask_dl),
            offset: (0.0, 0.0),
            backdrop_luma: 0.0,
            transfer: None,
        };

        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 20.0, 20.0));
        dl.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Normal,
            isolated: true,
            knockout: false,
            bounds: Rect::new(0.0, 0.0, 20.0, 20.0),
            alpha: 1.0,
            mask: Some(mask),
        });
        dl.push(RenderCommand::FillPath {
            path: rect_path(0.0, 0.0, 20.0, 20.0),
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::rgb(1.0, 0.0, 0.0)),
            alpha: 1.0,
            overprint: None,
        });
        dl.push(RenderCommand::PopBlendGroup);

        // Budget easily fits the 400-byte plane + fixed command struct, but is
        // smaller than the single FillPath's owned point/verb allocation.
        let mut renderer = CpuRenderer::new();
        renderer.max_soft_mask_cache_bytes = 2_048;
        let info = PageRenderInfo {
            page_rect: dl.page_rect,
            scale: 1.0,
            background: Color::white(),
        };
        renderer.begin_page(&info).expect("begin_page");
        for cmd in &dl.commands {
            renderer.execute(cmd).expect("execute");
        }
        assert!(
            renderer.soft_mask_planes.is_empty() && renderer.soft_mask_cache_bytes == 0,
            "one-command mask whose path exceeds cache budget must be skipped by soft_mask_planes (cached {} entries, {} bytes)",
            renderer.soft_mask_planes.len(),
            renderer.soft_mask_cache_bytes
        );

        let page = renderer.end_page().expect("end_page");
        let idx = ((10 * page.width + 10) * 4) as usize;
        assert!(
            page.data[idx] > 240 && page.data[idx + 1] < 15 && page.data[idx + 2] < 15,
            "uncached mask must still render red pixels accurately"
        );
    }

    #[test]
    fn cpu_soft_mask_cache_accounts_for_tiling_cells_and_deduplicates_shared_cell() {
        let make_tiling_with_vertices = |half_verts: usize| -> Arc<TilingPattern> {
            let mut p = Path::new();
            p.move_to(Point::new(0.0, 0.0));
            for i in 1..=half_verts {
                p.line_to(Point::new(10.0 * (i as f64) / (half_verts as f64), 0.0));
            }
            for i in 1..=half_verts {
                p.line_to(Point::new(
                    10.0 * (1.0 - (i as f64) / (half_verts as f64)),
                    10.0,
                ));
            }
            p.close();
            let mut cell = DisplayList::new(Rect::new(0.0, 0.0, 10.0, 10.0));
            cell.push(RenderCommand::FillPath {
                path: p,
                rule: FillRule::NonZero,
                paint: Paint::Solid(Color::white()),
                alpha: 1.0,
                overprint: None,
            });
            Arc::new(TilingPattern {
                commands: Arc::new(cell),
                bbox: Rect::new(0.0, 0.0, 10.0, 10.0),
                x_step: 10.0,
                y_step: 10.0,
                matrix: zpdf_core::Matrix::identity(),
                tiling_type: 1,
            })
        };

        // Case 1: Single small rectangle fill carrying an oversized tiling cell
        // (>8 KB of cell geometry) must be skipped by `soft_mask_planes`.
        let oversized_tiling = make_tiling_with_vertices(260);
        assert!(oversized_tiling.commands.owned_heap_bytes() > 4_096);
        let mut mask_dl_big = DisplayList::new(Rect::new(0.0, 0.0, 20.0, 20.0));
        mask_dl_big.push(RenderCommand::FillPath {
            path: rect_path(0.0, 0.0, 20.0, 20.0),
            rule: FillRule::NonZero,
            paint: Paint::Tiling(oversized_tiling),
            alpha: 1.0,
            overprint: None,
        });
        let big_mask = SoftMask {
            kind: SoftMaskKind::Luminosity,
            commands: Arc::new(mask_dl_big),
            offset: (0.0, 0.0),
            backdrop_luma: 0.0,
            transfer: None,
        };
        let mut dl_big = DisplayList::new(Rect::new(0.0, 0.0, 20.0, 20.0));
        dl_big.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Normal,
            isolated: true,
            knockout: false,
            bounds: Rect::new(0.0, 0.0, 20.0, 20.0),
            alpha: 1.0,
            mask: Some(big_mask),
        });
        dl_big.push(RenderCommand::FillPath {
            path: rect_path(0.0, 0.0, 20.0, 20.0),
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::rgb(1.0, 0.0, 0.0)),
            alpha: 1.0,
            overprint: None,
        });
        dl_big.push(RenderCommand::PopBlendGroup);

        let mut r_big = CpuRenderer::new();
        r_big.max_soft_mask_cache_bytes = 2_048;
        let info = PageRenderInfo {
            page_rect: dl_big.page_rect,
            scale: 1.0,
            background: Color::white(),
        };
        r_big.begin_page(&info).expect("begin_page");
        for cmd in &dl_big.commands {
            r_big.execute(cmd).expect("execute");
        }
        assert!(
            r_big.soft_mask_planes.is_empty() && r_big.soft_mask_cache_bytes == 0,
            "oversized tiling cell inside soft mask must be skipped by cache"
        );
        let page_big = r_big.end_page().expect("end_page");
        let idx = ((10 * page_big.width + 10) * 4) as usize;
        assert!(
            page_big.data[idx] > 240 && page_big.data[idx + 1] < 15 && page_big.data[idx + 2] < 15,
            "uncached tiling mask must still render red"
        );

        // Case 2: Fitting tiling cell referenced TWICE inside one mask must be
        // charged once and admitted when budget fits 1 copy (not 2 copies).
        let shared_tiling = make_tiling_with_vertices(130);
        let cell_bytes = shared_tiling.commands.owned_heap_bytes();
        let mut mask_dl_shared = DisplayList::new(Rect::new(0.0, 0.0, 20.0, 20.0));
        mask_dl_shared.push(RenderCommand::FillPath {
            path: rect_path(0.0, 0.0, 10.0, 20.0),
            rule: FillRule::NonZero,
            paint: Paint::Tiling(Arc::clone(&shared_tiling)),
            alpha: 1.0,
            overprint: None,
        });
        mask_dl_shared.push(RenderCommand::FillPath {
            path: rect_path(10.0, 0.0, 20.0, 20.0),
            rule: FillRule::NonZero,
            paint: Paint::Tiling(shared_tiling),
            alpha: 1.0,
            overprint: None,
        });
        let outer_bytes = mask_dl_shared.owned_heap_bytes();
        // Plane is 400 bytes; budget fits 1 copy of cell + outer + plane, but
        // strictly less than 2 copies of cell.
        let budget = cell_bytes + outer_bytes + 400 + 256;
        assert!(budget < 2 * cell_bytes);
        let shared_mask = SoftMask {
            kind: SoftMaskKind::Luminosity,
            commands: Arc::new(mask_dl_shared),
            offset: (0.0, 0.0),
            backdrop_luma: 0.0,
            transfer: None,
        };
        let mut dl_shared = DisplayList::new(Rect::new(0.0, 0.0, 20.0, 20.0));
        dl_shared.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Normal,
            isolated: true,
            knockout: false,
            bounds: Rect::new(0.0, 0.0, 20.0, 20.0),
            alpha: 1.0,
            mask: Some(shared_mask),
        });
        dl_shared.push(RenderCommand::FillPath {
            path: rect_path(0.0, 0.0, 20.0, 20.0),
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::rgb(1.0, 0.0, 0.0)),
            alpha: 1.0,
            overprint: None,
        });
        dl_shared.push(RenderCommand::PopBlendGroup);

        let mut r_shared = CpuRenderer::new();
        r_shared.max_soft_mask_cache_bytes = budget;
        r_shared.begin_page(&info).expect("begin_page");
        for cmd in &dl_shared.commands {
            r_shared.execute(cmd).expect("execute");
        }
        assert_eq!(
            r_shared.soft_mask_planes.len(),
            1,
            "fitting tiling cell referenced twice must be charged once and cached"
        );
        assert!(r_shared.soft_mask_cache_bytes <= budget);
        let _ = r_shared.end_page().expect("end_page");
    }

    #[test]
    fn cpu_soft_mask_cache_rejects_deep_oversized_descendant_and_charges_distinct_tilings() {
        // Part 1: A small parent mask whose oversized (8 KB) inline-image leaf
        // sits 20 nesting levels deep (past both the old depth-8 cutoff and the
        // default blend-group depth limit 16) must be declined by the cache.
        let leaf_img = Arc::new(zpdf_display_list::InlineImage {
            width: 32,
            height: 64,
            data: vec![255u8; 32 * 64 * 4],
            has_alpha: true,
            is_image_mask: false,
            premultiplied: true,
        });
        let mut current = DisplayList::new(Rect::new(0.0, 0.0, 20.0, 20.0));
        current.push(RenderCommand::DrawInlineImage(
            zpdf_display_list::InlineImageDraw {
                image: leaf_img,
                transform: zpdf_core::Matrix::new(20.0, 0.0, 0.0, 20.0, 0.0, 0.0),
                alpha: 1.0,
                interpolate: false,
            },
        ));
        let mut current = Arc::new(current);
        for _ in 0..20 {
            let mut parent = DisplayList::new(Rect::new(0.0, 0.0, 20.0, 20.0));
            parent.push(RenderCommand::PushBlendGroup {
                blend_mode: BlendMode::Normal,
                isolated: true,
                knockout: false,
                bounds: Rect::new(0.0, 0.0, 20.0, 20.0),
                alpha: 1.0,
                mask: Some(SoftMask {
                    kind: SoftMaskKind::Luminosity,
                    commands: Arc::clone(&current),
                    offset: (0.0, 0.0),
                    backdrop_luma: 0.0,
                    transfer: None,
                }),
            });
            parent.push(RenderCommand::FillPath {
                path: rect_path(0.0, 0.0, 20.0, 20.0),
                rule: FillRule::NonZero,
                paint: Paint::Solid(Color::white()),
                alpha: 1.0,
                overprint: None,
            });
            parent.push(RenderCommand::PopBlendGroup);
            current = Arc::new(parent);
        }
        let info = PageRenderInfo {
            page_rect: Rect::new(0.0, 0.0, 20.0, 20.0),
            scale: 1.0,
            background: Color::white(),
        };
        let mut dl_deep = DisplayList::new(Rect::new(0.0, 0.0, 20.0, 20.0));
        dl_deep.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Normal,
            isolated: true,
            knockout: false,
            bounds: Rect::new(0.0, 0.0, 20.0, 20.0),
            alpha: 1.0,
            mask: Some(SoftMask {
                kind: SoftMaskKind::Luminosity,
                commands: current,
                offset: (0.0, 0.0),
                backdrop_luma: 0.0,
                transfer: None,
            }),
        });
        dl_deep.push(RenderCommand::FillPath {
            path: rect_path(0.0, 0.0, 20.0, 20.0),
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::rgb(1.0, 0.0, 0.0)),
            alpha: 1.0,
            overprint: None,
        });
        dl_deep.push(RenderCommand::PopBlendGroup);

        let mut r_deep = CpuRenderer::new();
        r_deep.max_soft_mask_cache_bytes = 2_048;
        r_deep.begin_page(&info).expect("begin_page");
        for cmd in &dl_deep.commands {
            r_deep.execute(cmd).expect("execute");
        }
        assert!(
            r_deep.soft_mask_planes.is_empty() && r_deep.soft_mask_cache_bytes == 0,
            "mask with oversized leaf at depth 20 must not be admitted to soft_mask_planes (cached {} entries, {} bytes)",
            r_deep.soft_mask_planes.len(),
            r_deep.soft_mask_cache_bytes
        );
        let _ = r_deep.end_page().expect("end_page");

        // Part 2: Two distinct `Arc<TilingPattern>` objects (different matrices)
        // sharing one cell `Arc<DisplayList>` must charge 2x `size_of::<TilingPattern>()`
        // + 1x cell bytes, whereas two references to the SAME `Arc<TilingPattern>`
        // charge 1x `size_of::<TilingPattern>()` + 1x cell bytes.
        let mut cell = DisplayList::new(Rect::new(0.0, 0.0, 10.0, 10.0));
        cell.push(RenderCommand::FillPath {
            path: rect_path(0.0, 0.0, 10.0, 10.0),
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::white()),
            alpha: 1.0,
            overprint: None,
        });
        let cell_arc = Arc::new(cell);
        let t1 = Arc::new(TilingPattern {
            commands: Arc::clone(&cell_arc),
            bbox: Rect::new(0.0, 0.0, 10.0, 10.0),
            x_step: 10.0,
            y_step: 10.0,
            matrix: zpdf_core::Matrix::identity(),
            tiling_type: 1,
        });
        let t2 = Arc::new(TilingPattern {
            commands: Arc::clone(&cell_arc),
            bbox: Rect::new(0.0, 0.0, 10.0, 10.0),
            x_step: 10.0,
            y_step: 10.0,
            matrix: zpdf_core::Matrix::translate(5.0, 0.0),
            tiling_type: 1,
        });

        let build_mask_dl = |a: Arc<TilingPattern>, b: Arc<TilingPattern>| {
            let mut m = DisplayList::new(Rect::new(0.0, 0.0, 20.0, 20.0));
            m.push(RenderCommand::FillPath {
                path: rect_path(0.0, 0.0, 10.0, 20.0),
                rule: FillRule::NonZero,
                paint: Paint::Tiling(a),
                alpha: 1.0,
                overprint: None,
            });
            m.push(RenderCommand::FillPath {
                path: rect_path(10.0, 0.0, 20.0, 20.0),
                rule: FillRule::NonZero,
                paint: Paint::Tiling(b),
                alpha: 1.0,
                overprint: None,
            });
            let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 20.0, 20.0));
            dl.push(RenderCommand::PushBlendGroup {
                blend_mode: BlendMode::Normal,
                isolated: true,
                knockout: false,
                bounds: Rect::new(0.0, 0.0, 20.0, 20.0),
                alpha: 1.0,
                mask: Some(SoftMask {
                    kind: SoftMaskKind::Luminosity,
                    commands: Arc::new(m),
                    offset: (0.0, 0.0),
                    backdrop_luma: 0.0,
                    transfer: None,
                }),
            });
            dl.push(RenderCommand::FillPath {
                path: rect_path(0.0, 0.0, 20.0, 20.0),
                rule: FillRule::NonZero,
                paint: Paint::Solid(Color::rgb(1.0, 0.0, 0.0)),
                alpha: 1.0,
                overprint: None,
            });
            dl.push(RenderCommand::PopBlendGroup);
            dl
        };

        let dl_same = build_mask_dl(Arc::clone(&t1), Arc::clone(&t1));
        let dl_diff = build_mask_dl(Arc::clone(&t1), Arc::clone(&t2));

        let mut r_same = CpuRenderer::new();
        r_same.begin_page(&info).expect("begin_page");
        for cmd in &dl_same.commands {
            r_same.execute(cmd).expect("execute");
        }
        let same_bytes = r_same.soft_mask_cache_bytes;
        assert_eq!(r_same.soft_mask_planes.len(), 1);
        let _ = r_same.end_page().expect("end_page");

        let mut r_diff = CpuRenderer::new();
        r_diff.begin_page(&info).expect("begin_page");
        for cmd in &dl_diff.commands {
            r_diff.execute(cmd).expect("execute");
        }
        let diff_bytes = r_diff.soft_mask_cache_bytes;
        assert_eq!(r_diff.soft_mask_planes.len(), 1);
        let _ = r_diff.end_page().expect("end_page");

        assert_eq!(
            diff_bytes - same_bytes,
            std::mem::size_of::<TilingPattern>() as u64,
            "two distinct Arc<TilingPattern> objects sharing one cell must charge exactly one extra TilingPattern"
        );

        // Tight budget that fits same-pattern (1x TilingPattern) but not distinct-patterns (2x).
        let mut r_tight = CpuRenderer::new();
        r_tight.max_soft_mask_cache_bytes = same_bytes;
        r_tight.begin_page(&info).expect("begin_page");
        for cmd in &dl_diff.commands {
            r_tight.execute(cmd).expect("execute");
        }
        assert!(
            r_tight.soft_mask_planes.is_empty(),
            "distinct-pattern mask exceeding 1x-pattern budget must be declined"
        );
        let _ = r_tight.end_page().expect("end_page");
    }

    #[test]
    fn cpu_soft_mask_cache_charges_distinct_root_transfer_tables_sharing_commands() {
        let mut mask_dl = DisplayList::new(Rect::new(0.0, 0.0, 4.0, 4.0));
        mask_dl.push(RenderCommand::FillPath {
            path: rect_path(0.0, 0.0, 4.0, 4.0),
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::white()),
            alpha: 1.0,
            overprint: None,
        });
        let shared_cmds = Arc::new(mask_dl);
        let tr1 = Arc::new([255u8; 256]);
        let tr2 = Arc::new([128u8; 256]);

        let info = PageRenderInfo {
            page_rect: Rect::new(0.0, 0.0, 4.0, 4.0),
            scale: 1.0,
            background: Color::white(),
        };
        let mut dl = DisplayList::new(info.page_rect);
        for tr in [&tr1, &tr2] {
            dl.push(RenderCommand::PushBlendGroup {
                blend_mode: BlendMode::Normal,
                isolated: true,
                knockout: false,
                bounds: info.page_rect,
                alpha: 1.0,
                mask: Some(SoftMask {
                    kind: SoftMaskKind::Luminosity,
                    commands: Arc::clone(&shared_cmds),
                    offset: (0.0, 0.0),
                    backdrop_luma: 0.0,
                    transfer: Some(Arc::clone(tr)),
                }),
            });
            dl.push(RenderCommand::FillPath {
                path: rect_path(0.0, 0.0, 4.0, 4.0),
                rule: FillRule::NonZero,
                paint: Paint::Solid(Color::rgb(1.0, 0.0, 0.0)),
                alpha: 1.0,
                overprint: None,
            });
            dl.push(RenderCommand::PopBlendGroup);
        }

        // Unconstrained: first entry charges commands + plane(16) + tr1(256);
        // second entry sharing `shared_cmds` charges plane(16) + tr2(256).
        let mut r_first = CpuRenderer::new();
        r_first.begin_page(&info).expect("begin_page");
        for cmd in &dl.commands[..3] {
            r_first.execute(cmd).expect("execute");
        }
        let first_bytes = r_first.soft_mask_cache_bytes;
        assert_eq!(r_first.soft_mask_planes.len(), 1);
        let _ = r_first.end_page().expect("end_page");

        let mut r_both = CpuRenderer::new();
        r_both.begin_page(&info).expect("begin_page");
        for cmd in &dl.commands {
            r_both.execute(cmd).expect("execute");
        }
        let both_bytes = r_both.soft_mask_cache_bytes;
        assert_eq!(r_both.soft_mask_planes.len(), 2);
        assert_eq!(
            both_bytes - first_bytes,
            16 + 256,
            "second distinct root transfer table sharing commands must charge plane (16 B) + transfer LUT (256 B)"
        );
        let _ = r_both.end_page().expect("end_page");

        // Tight budget fitting first entry + second plane (16 B), but NOT the
        // second 256-byte transfer table, must evict before caching the second.
        let mut r_tight = CpuRenderer::new();
        r_tight.max_soft_mask_cache_bytes = first_bytes + 16;
        r_tight.begin_page(&info).expect("begin_page");
        for cmd in &dl.commands {
            r_tight.execute(cmd).expect("execute");
        }
        assert_eq!(
            r_tight.soft_mask_planes.len(),
            1,
            "budget without room for second root transfer LUT must not retain both entries"
        );
        assert!(r_tight.soft_mask_cache_bytes <= first_bytes + 16);
        let _ = r_tight.end_page().expect("end_page");
    }

    fn threshold_page(w: f64, h: f64) -> PageRenderInfo {
        PageRenderInfo {
            page_rect: Rect::new(0.0, 0.0, w, h),
            scale: 1.0,
            background: Color::white(),
        }
    }

    fn threshold_tile(mode: BlendMode) -> Arc<TilingPattern> {
        let bbox = Rect::new(0.0, 0.0, 4.0, 4.0);
        let mut cell = DisplayList::new(bbox);
        if mode != BlendMode::Normal {
            cell.push(RenderCommand::PushBlendGroup {
                blend_mode: mode,
                isolated: true,
                knockout: false,
                bounds: bbox,
                alpha: 1.0,
                mask: None,
            });
        }
        cell.push(fill_cmd(0.0, 0.0, 4.0, 4.0));
        if mode != BlendMode::Normal {
            cell.push(RenderCommand::PopBlendGroup);
        }
        Arc::new(TilingPattern {
            commands: Arc::new(cell),
            bbox,
            x_step: 4.0,
            y_step: 4.0,
            matrix: Matrix::identity(),
            tiling_type: 1,
        })
    }

    #[test]
    fn aliasing_threshold_survives_folding_an_aligned_fill_into_group_alpha() {
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 8.0, 8.0));
        dl.push(group_cmd(BlendMode::Normal, true, 0.5, None));
        dl.push(fill_cmd(1.0, 1.0, 7.0, 7.0));
        dl.push(RenderCommand::PopBlendGroup);
        for t in [127, 254, 255] {
            let render = |direct| {
                let mut renderer = CpuRenderer::new().with_aliasing_threshold(Some(t));
                renderer.direct_blend_replay = direct;
                renderer.render_display_list(&dl, 1.0).unwrap()
            };
            let optimized = render(false);
            let reference = render(true);
            assert_eq!(px(&reference, 4, 4)[0] == 255, t == 255);
            assert_eq!(max_channel_diff(&optimized, &reference), 0, "threshold {t}");
        }
    }

    #[test]
    fn aliasing_threshold_change_invalidates_only_dependent_rasters() {
        let mut renderer = CpuRenderer::new();
        renderer.begin_page(&threshold_page(8.0, 8.0)).unwrap();
        let tile = threshold_tile(BlendMode::Normal);
        let mask = SoftMask {
            kind: SoftMaskKind::Alpha,
            commands: tile.commands.clone(),
            backdrop_luma: 0.0,
            offset: (0.0, 0.0),
            transfer: None,
        };
        for threshold in [Some(0), Some(255), None] {
            let before = renderer.aliasing_threshold();
            let first = renderer.soft_mask_plane(&mask).unwrap();
            let cell = renderer.prepare_tiling_paint(&tile, 1.0).unwrap().0;
            assert_eq!(first[7 * 8], if before == Some(255) { 0 } else { 255 });
            assert_eq!(cell.pixels()[0].alpha(), first[7 * 8]);
            renderer = renderer.with_aliasing_threshold(before);
            assert!(Arc::ptr_eq(
                &first,
                &renderer.soft_mask_plane(&mask).unwrap()
            ));
            assert!(Arc::ptr_eq(
                &cell,
                &renderer.prepare_tiling_paint(&tile, 1.0).unwrap().0
            ));
            renderer = renderer.with_aliasing_threshold(threshold);
            assert_eq!(renderer.soft_mask_cache_bytes, 0);
            assert_eq!(renderer.tiling_cache_bytes, 0);
            assert!(renderer.soft_mask_planes.is_empty() && renderer.tiling_cache.is_empty());
        }
    }

    #[test]
    fn aliasing_threshold_bands_fit_live_and_pooled_budgets() {
        let draw = |threshold, room: u64| {
            let mut r = CpuRenderer::new().with_aliasing_threshold(Some(threshold));
            r.begin_page(&threshold_page(48.0, 48.0)).unwrap();
            r.push_blend_group(BlendMode::Normal, true, false, 1.0, None);
            r.push_clip(&rect_path(3.0, 5.0, 45.0, 44.0), &FillRule::NonZero);
            let live = MAX_BLEND_SURFACE_BYTES - room * 4;
            r.blend_surface_bytes = live;
            r.clip_mask_bytes = MAX_CLIP_MASK_BYTES - room;
            let pool = tiny_skia::Pixmap::new(1, 1).unwrap();
            r.recycle_surface(pool, None);
            r.execute(&stroke_cmd(
                line_path(0.0, 0.0, 48.0, 48.0),
                StrokeStyle {
                    width: 2.0,
                    ..Default::default()
                },
            ))
            .unwrap();
            assert_eq!(r.blend_surface_bytes, live);
            assert!(r.pooled_surface_bytes + live <= MAX_BLEND_SURFACE_BYTES);
            if room <= 48 * 3 {
                assert_eq!(
                    r.pooled_surface_bytes, 0,
                    "scratch must evict idle surfaces"
                );
            }
            r.execute(&fill_cmd(0.25, 20.25, 47.25, 23.25)).unwrap();
            assert_eq!(r.clip_mask_bytes, MAX_CLIP_MASK_BYTES - room);
            r.pop_clip();
            r.pop_blend_group();
            r.end_page().unwrap().data
        };
        for t in [0, 127, 254] {
            let expected = draw(t, 48 * 48 * 2);
            assert!(expected.contains(&0));
            for room in [44 * 3, 17] {
                assert_eq!(draw(t, room), expected, "threshold {t}, room {room}");
            }
        }
    }

    #[test]
    fn aliasing_threshold_stroke_clips_use_bands_and_keep_the_outer_clip() {
        let render = |as_clip| {
            let mut r = CpuRenderer::new().with_aliasing_threshold(Some(127));
            r.begin_page(&threshold_page(48.0, 48.0)).unwrap();
            r.push_clip(&rect_path(5.0, 6.0, 43.0, 42.0), &FillRule::NonZero);
            let path = line_path(1.0, 1.0, 47.0, 47.0);
            let style = StrokeStyle {
                width: 2.0,
                ..Default::default()
            };
            if as_clip {
                r.blend_surface_bytes = MAX_BLEND_SURFACE_BYTES - 48 * 3 * 4;
                r.execute(&RenderCommand::PushClipStroke { path, style })
                    .unwrap();
                r.execute(&fill_cmd(0.0, 0.0, 48.0, 48.0)).unwrap();
                r.execute(&RenderCommand::PopClip).unwrap();
            } else {
                r.execute(&stroke_cmd(path, style)).unwrap();
            }
            r.execute(&RenderCommand::PopClip).unwrap();
            r.end_page().unwrap().data
        };
        let expected = render(false);
        assert!(expected.contains(&0));
        assert!(render(true) == expected, "the stroke clip must stay active");
    }

    #[test]
    fn aliasing_threshold_nested_mask_uses_only_remaining_scratch() {
        let mask = SoftMask {
            kind: SoftMaskKind::Alpha,
            commands: threshold_tile(BlendMode::Normal).commands.clone(),
            backdrop_luma: 0.0,
            offset: (0.0, 0.0),
            transfer: None,
        };
        let mut r = CpuRenderer::new().with_aliasing_threshold(Some(127));
        for room in [0, 3] {
            r.begin_page(&threshold_page(8.0, 8.0)).unwrap();
            // Only the mask's own RGBA target and alpha plane fit.
            r.blend_surface_bytes = MAX_BLEND_SURFACE_BYTES - 8 * 8 * 5;
            r.clip_mask_bytes = MAX_CLIP_MASK_BYTES - room;
            let plane = r.soft_mask_plane(&mask);
            assert_eq!(r.clip_mask_bytes, MAX_CLIP_MASK_BYTES - room);
            if room == 0 {
                assert!(matches!(
                    r.end_page(),
                    Err(CpuRenderError::LimitExceeded(_))
                ));
                assert_eq!(r.blend_surface_bytes, 0);
                assert!(r.soft_mask_planes.is_empty());
            } else {
                assert_eq!(plane.unwrap().iter().filter(|&&v| v == 255).count(), 16);
                r.end_page().unwrap();
            }
        }
    }

    #[test]
    fn aliasing_threshold_counts_live_overprint_and_knockout_surfaces() {
        let mut cmd = stroke_cmd(line_path(0.0, 0.0, 16.0, 16.0), StrokeStyle::default());
        let RenderCommand::StrokePath { overprint, .. } = &mut cmd else {
            unreachable!()
        };
        *overprint = Some(Overprint {
            cmyk: [1.0, 0.0, 0.0, 0.0],
            active: Overprint::C,
        });
        for knockout in [false, true] {
            let scratch = 16 * 16 * 4 * if knockout { 2 } else { 1 };
            let draw = |room: u64| {
                let mut r = CpuRenderer::new().with_aliasing_threshold(Some(127));
                r.begin_page(&threshold_page(16.0, 16.0)).unwrap();
                if knockout {
                    r.push_blend_group(BlendMode::Normal, true, true, 1.0, None);
                }
                // Simulate a large live page, leaving room for the scratch
                // surfaces and only the specified number of band pixels.
                let live = MAX_BLEND_SURFACE_BYTES - scratch - room * 4;
                r.blend_surface_bytes = live;
                let result = r.execute(&cmd);
                assert_eq!(r.blend_surface_bytes, live);
                assert_eq!(r.pooled_surface_bytes, scratch);
                if room < 9 {
                    assert!(matches!(result, Err(CpuRenderError::LimitExceeded(_))));
                    return Vec::new();
                }
                result.unwrap();
                r.end_page().unwrap().data
            };
            draw(0);
            draw(8);
            let full = draw(16 * 16);
            assert!(full.contains(&0));
            assert_eq!(draw(9), full);
        }
    }

    #[test]
    fn aliasing_threshold_reports_no_surface_room_instead_of_ignoring_threshold() {
        let mut r = CpuRenderer::new().with_aliasing_threshold(Some(127));
        r.begin_page(&threshold_page(16.0, 16.0)).unwrap();
        r.blend_surface_bytes = MAX_BLEND_SURFACE_BYTES;
        let cmd = stroke_cmd(line_path(0.0, 0.0, 16.0, 16.0), StrokeStyle::default());
        assert!(matches!(
            r.execute(&cmd),
            Err(CpuRenderError::LimitExceeded(_))
        ));
    }

    #[test]
    fn aliasing_threshold_preserves_type3_command_opacity_in_tiles() {
        let mut resources = zpdf_font::Type3Resources::default();
        let mut state = zpdf_core::PdfDict::new();
        state.insert(
            zpdf_core::PdfName::new("ca"),
            zpdf_core::PdfObject::Real(0.25),
        );
        state.insert(
            zpdf_core::PdfName::new("CA"),
            zpdf_core::PdfObject::Real(0.5),
        );
        resources.ext_g_states.insert("GS".into(), state);
        let stream = b"1000 0 0 0 1000 1000 d1 /GS gs 0 0 400 1000 re f 300 w 750 0 m 750 1000 l S";
        let font = zpdf_font::LoadedFont::new_with_data(
            zpdf_font::PdfFontType::Type3 {
                font_matrix: [0.001, 0.0, 0.0, 0.001, 0.0, 0.0],
                char_procs: HashMap::from([("g1".into(), Arc::<[u8]>::from(&stream[..]))]),
                encoding: vec!["g0".into(), "g1".into()],
                widths: vec![1000.0, 1000.0],
                first_char: 0,
            },
            "Opacity".into(),
            Vec::new(),
            zpdf_font::CidWidths::new(1000.0),
        )
        .with_type3_resources(Arc::new(resources));
        let mut fonts = FontCache::new();
        let id = fonts.insert("Opacity".into(), font);
        let RenderCommand::DrawGlyphRun(mut run) = type3_run(id, 1, Matrix::identity()) else {
            unreachable!()
        };
        for mode in [BlendMode::Multiply, BlendMode::Normal] {
            run.paint = Paint::Tiling(threshold_tile(mode));
            let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 12.0, 12.0));
            dl.push(RenderCommand::DrawGlyphRun(run.clone()));
            for t in [None, Some(0), Some(127), Some(200)] {
                let page = CpuRenderer::new()
                    .with_fonts(&fonts)
                    .with_aliasing_threshold(t)
                    .render_display_list(&dl, 1.0)
                    .unwrap();
                assert!(
                    (190..=192).contains(&px(&page, 2, 6)[0]),
                    "{mode:?} fill {t:?}: {:?}",
                    px(&page, 2, 6)
                );
                assert!(
                    (126..=129).contains(&px(&page, 9, 6)[0]),
                    "{mode:?} stroke {t:?}: {:?}",
                    px(&page, 9, 6)
                );
            }
        }
    }

    #[test]
    fn aliasing_threshold_keeps_stencil_ink_after_interpreter_downscaling() {
        let mut content =
            b"0.6 0.6 0.6 rg 2 0 0 1 0 0 cm BI /W 32 /H 16 /IM true /BPC 1 ID ".to_vec();
        // One painted sample on the left, all painted on the right. The
        // filtered left pixel is [1, 1, 1, 1] and cannot identify the ink.
        let mut mask = [0xff, 0xff, 0, 0].repeat(16);
        mask[0] = 0x7f;
        content.extend_from_slice(&mask);
        content.extend_from_slice(b" EI");
        for scale in [0.0, 1.0] {
            let mut images = ImageCache::new();
            let list =
                zpdf_content::interpreter::ContentInterpreter::new(Rect::new(0.0, 0.0, 2.0, 1.0))
                    .with_images(&mut images)
                    .with_image_downscale(scale)
                    .interpret(&content);
            assert_eq!(
                images.bytes_used(),
                if scale == 0.0 { 32 * 16 * 4 } else { 8 }
            );
            let page = CpuRenderer::new()
                .with_images(&images)
                .with_aliasing_threshold(Some(127))
                .render_display_list(&list, 1.0)
                .unwrap();
            assert_eq!(px(&page, 0, 0), [255; 4]);
            assert_eq!(px(&page, 1, 0), [153, 153, 153, 255]);
        }
    }

    #[test]
    fn aliasing_threshold_preserves_explicit_type3_stencil_ink() {
        let (fonts, font_id) = type3_image_fonts(
            b"1000 0 d0 1 0 0 rg 1000 0 0 1000 0 0 cm BI /W 2 /H 1 /IM true /BPC 1 ID \x40 EI",
        );
        let mut list = DisplayList::new(Rect::new(0.0, 0.0, 12.0, 12.0));
        list.push(type3_run(font_id, 1, Matrix::identity()));
        for t in [127, 255] {
            let page = CpuRenderer::new()
                .with_fonts(&fonts)
                .with_aliasing_threshold(Some(t))
                .render_display_list(&list, 1.0)
                .unwrap();
            for x in 0..12 {
                let expected = if t == 127 && x < 6 {
                    [255, 0, 0, 255]
                } else {
                    [255; 4]
                };
                assert_eq!(px(&page, x, 6), expected, "x={x}, threshold={t}");
            }
        }
    }

    #[test]
    fn aliasing_threshold_samples_the_outer_stencil_edges() {
        let mut list = DisplayList::new(Rect::new(0.0, 0.0, 2.0, 1.0));
        list.push(RenderCommand::DrawInlineImage(InlineImageDraw {
            image: Arc::new(InlineImage {
                width: 1,
                height: 1,
                data: vec![0, 0, 0, 255],
                has_alpha: true,
                is_image_mask: true,
                premultiplied: true,
            }),
            transform: Matrix::new(1.0, 0.0, 0.0, 1.0, 0.25, 0.0),
            alpha: 1.0,
            interpolate: false,
        }));
        // The translated texel covers 75% of the first pixel and 25% of the next.
        for (t, expected) in [(0, [0, 0]), (127, [0, 255]), (254, [255, 255])] {
            let page = CpuRenderer::new()
                .with_aliasing_threshold(Some(t))
                .render_display_list(&list, 1.0)
                .unwrap();
            assert_eq!([px(&page, 0, 0)[0], px(&page, 1, 0)[0]], expected, "t={t}");
        }
    }

    #[test]
    fn aliasing_threshold_samples_stencils_before_paint_and_preserves_regular_alpha() {
        let info = threshold_page(16.0, 4.0);
        let image = |is_image_mask| InlineImageDraw {
            image: Arc::new(InlineImage {
                width: 2,
                height: 1,
                data: vec![0, 0, 0, 255, 0, 0, 0, 0],
                has_alpha: true,
                is_image_mask,
                premultiplied: true,
            }),
            transform: Matrix::new(16.0, 0.0, 0.0, 4.0, 0.0, 0.0),
            alpha: 0.5,
            interpolate: true,
        };
        let mask =
            SoftMask::from_stencil(info.page_rect, RenderCommand::DrawInlineImage(image(true)));
        let mut regular = DisplayList::new(info.page_rect);
        regular.push(RenderCommand::DrawInlineImage(image(false)));
        let ordinary = SoftMask {
            commands: Arc::new(regular),
            ..mask.clone()
        };
        let mut reference = CpuRenderer::new();
        reference.begin_page(&info).unwrap();
        let aa = reference.soft_mask_plane(&ordinary).unwrap();
        assert!(aa.iter().any(|&a| a > 0 && a < 120));
        let mut counts = Vec::new();
        for t in [0, 127, 254, 255] {
            let mut r = CpuRenderer::new().with_aliasing_threshold(Some(t));
            r.begin_page(&info).unwrap();
            let plane = r.soft_mask_plane(&mask).unwrap();
            assert!(
                plane.iter().all(|&a| matches!(a, 0 | 127 | 128)),
                "{t}: {plane:?}"
            );
            counts.push(plane.iter().filter(|&&a| a > 0).count());
            assert_eq!(r.soft_mask_plane(&ordinary).unwrap(), aa);
            r.push_blend_group(BlendMode::Normal, true, false, 1.0, Some(&mask));
            r.execute(&fill_cmd(0.0, 0.0, 16.0, 4.0)).unwrap();
            r.pop_blend_group();
            let page = r.end_page().unwrap();
            for (pixel, &a) in page.data.as_chunks::<4>().0.iter().zip(plane.iter()) {
                assert_eq!(pixel[0], 255 - a);
            }
        }
        assert!(counts.windows(2).all(|p| p[0] > p[1]), "{counts:?}");
        assert_eq!(counts[3], 0);
    }

    #[test]
    fn aliasing_threshold_type3_stencils_keep_opacity_for_solid_and_pattern_paints() {
        let mut images = ImageCache::new();
        let image_id = images.insert(DecodedImage {
            width: 2,
            height: 1,
            data: vec![0, 0, 0, 255, 0, 0, 0, 0],
            has_alpha: true,
            is_image_mask: true,
            premultiplied: true,
        });
        let draw = ImageDraw {
            image_id,
            transform: Matrix::new(16.0, 0.0, 0.0, 4.0, 0.0, 0.0),
            alpha: 0.5,
            is_image_mask: true,
            interpolate: false,
        };
        let mut tile = tiny_skia::Pixmap::new(1, 1).unwrap();
        tile.fill(tiny_skia::Color::BLACK);
        let pattern = tiny_skia::Paint {
            shader: tiny_skia::Pattern::new(
                tile.as_ref(),
                tiny_skia::SpreadMode::Repeat,
                tiny_skia::FilterQuality::Nearest,
                0.5,
                tiny_skia::Transform::identity(),
            ),
            ..Default::default()
        };
        let solid = CpuRenderer::color_to_paint(&Color::black(), 0.5);
        for (paint, interpolate) in [
            (&solid, false),
            (&pattern, false),
            (&solid, true),
            (&pattern, true),
        ] {
            let draw = ImageDraw {
                interpolate,
                ..draw
            };
            for t in [0, 127, 254, 255] {
                let mut r = CpuRenderer::new().with_aliasing_threshold(Some(t));
                r.begin_page(&threshold_page(16.0, 4.0)).unwrap();
                r.push_clip(&rect_path(1.0, 0.0, 16.0, 4.0), &FillRule::NonZero);
                r.render_type3_image(&images, &draw, paint, 0.5);
                r.pop_clip();
                let page = r.end_page().unwrap();
                assert_eq!(px(&page, 0, 1)[0], 255);
                assert!(
                    page.data
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .all(|p| matches!(p[0], 190..=192 | 255)),
                    "{t}"
                );
                assert_eq!(px(&page, 2, 1)[0] == 255, t == 255);
                assert_eq!(px(&page, 9, 1)[0] != 255, interpolate && t == 0);
                if !interpolate {
                    for x in 1..16 {
                        assert_eq!(px(&page, x, 1)[0] != 255, x < 8 && t < 255);
                    }
                }
            }
        }
    }

    #[test]
    fn type3_pattern_stencil_filters_rows_before_magnifying_columns() {
        let mut images = ImageCache::new();
        let image_id = images.insert(DecodedImage {
            width: 2,
            height: 2,
            data: vec![0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 0, 0, 0, 0, 0, 0],
            has_alpha: true,
            is_image_mask: true,
            premultiplied: true,
        });
        let draw = ImageDraw {
            image_id,
            transform: Matrix::new(8.0, 0.0, 0.0, 1.0, 0.0, 0.0),
            alpha: 1.0,
            is_image_mask: true,
            interpolate: false,
        };
        let mut tile = tiny_skia::Pixmap::new(1, 1).unwrap();
        tile.fill(tiny_skia::Color::BLACK);
        let pattern = tiny_skia::Paint {
            shader: tiny_skia::Pattern::new(
                tile.as_ref(),
                tiny_skia::SpreadMode::Repeat,
                tiny_skia::FilterQuality::Nearest,
                1.0,
                tiny_skia::Transform::identity(),
            ),
            ..Default::default()
        };
        for (threshold, expected) in [(None, 127), (Some(127), 0), (Some(128), 255)] {
            let mut r = CpuRenderer::new().with_aliasing_threshold(threshold);
            r.begin_page(&threshold_page(8.0, 1.0)).unwrap();
            r.render_type3_image(&images, &draw, &pattern, 1.0);
            let page = r.end_page().unwrap();
            assert_eq!(page.data, [expected, expected, expected, 255].repeat(8));
        }
    }

    #[test]
    fn aliasing_threshold_eliminates_seams_and_produces_bilevel_fills() {
        let count_grays_and_blacks = |data: &[u8]| -> (usize, usize) {
            let mut grays = 0usize;
            let mut blacks = 0usize;
            for px in data.as_chunks::<4>().0 {
                if px[0] == 0 && px[1] == 0 && px[2] == 0 {
                    blacks += 1;
                } else if !(px[0] == 255 && px[1] == 255 && px[2] == 255) {
                    grays += 1;
                }
            }
            (grays, blacks)
        };

        // Two abutting black triangles filling a 64x64 page along a slanted seam.
        let mut tri1 = Path::new();
        tri1.move_to(Point::new(0.0, 0.0));
        tri1.line_to(Point::new(64.0, 0.0));
        tri1.line_to(Point::new(50.3, 64.0));
        tri1.line_to(Point::new(0.0, 64.0));
        tri1.close();

        let mut tri2 = Path::new();
        tri2.move_to(Point::new(64.0, 0.0));
        tri2.line_to(Point::new(64.0, 64.0));
        tri2.line_to(Point::new(50.3, 64.0));
        tri2.close();

        let mut seam_dl = DisplayList::new(Rect::new(0.0, 0.0, 64.0, 64.0));
        for p in [&tri1, &tri2] {
            seam_dl.push(RenderCommand::FillPath {
                path: p.clone(),
                rule: FillRule::NonZero,
                paint: Paint::Solid(Color::black()),
                alpha: 1.0,
                overprint: None,
            });
        }

        // Default AA exposes an anti-aliased gray seam along the shared edge.
        let aa_page = CpuRenderer::new()
            .render_display_list(&seam_dl, 1.0)
            .expect("aa render");
        let (aa_grays, aa_blacks) = count_grays_and_blacks(&aa_page.data);
        assert!(
            aa_grays > 0,
            "default AA should exhibit gray seam pixels on slanted abutment"
        );
        assert!(aa_blacks < 64 * 64);

        // Threshold 0 paints every pixel with coverage > 0: zero seam, 100% black.
        let t0_page = CpuRenderer::new()
            .with_aliasing_threshold(Some(0))
            .render_display_list(&seam_dl, 1.0)
            .expect("t0 render");
        let (t0_grays, t0_blacks) = count_grays_and_blacks(&t0_page.data);
        assert_eq!(t0_grays, 0, "threshold 0 must emit no anti-aliased grays");
        assert_eq!(
            t0_blacks,
            64 * 64,
            "threshold 0 must eliminate seams between abutting fills"
        );

        // Single slanted triangle across thresholds: strictly bilevel and monotonic.
        let mut single_dl = DisplayList::new(Rect::new(0.0, 0.0, 64.0, 64.0));
        single_dl.push(RenderCommand::FillPath {
            path: tri2,
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::black()),
            alpha: 1.0,
            overprint: None,
        });
        let (g0, b0) = count_grays_and_blacks(
            &CpuRenderer::new()
                .with_aliasing_threshold(Some(0))
                .render_display_list(&single_dl, 1.0)
                .unwrap()
                .data,
        );
        let (g127, b127) = count_grays_and_blacks(
            &CpuRenderer::new()
                .with_aliasing_threshold(Some(127))
                .render_display_list(&single_dl, 1.0)
                .unwrap()
                .data,
        );
        let (g200, b200) = count_grays_and_blacks(
            &CpuRenderer::new()
                .with_aliasing_threshold(Some(200))
                .render_display_list(&single_dl, 1.0)
                .unwrap()
                .data,
        );
        let (g255, b255) = count_grays_and_blacks(
            &CpuRenderer::new()
                .with_aliasing_threshold(Some(255))
                .render_display_list(&single_dl, 1.0)
                .unwrap()
                .data,
        );
        assert_eq!((g0, g127, g200, g255), (0, 0, 0, 0));
        assert!(b0 > b127 && b127 > b200 && b200 > 0);
        assert_eq!(b255, 0, "threshold 255 paints only coverage > 255 (none)");
    }

    #[test]
    fn aliasing_threshold_applies_to_strokes_masks_glyphs_and_tiling() {
        let assert_bilevel_and_nonempty = |label: &str, data: &[u8]| {
            let mut grays = 0usize;
            let mut blacks = 0usize;
            for px in data.as_chunks::<4>().0 {
                if px[0] == 0 && px[1] == 0 && px[2] == 0 {
                    blacks += 1;
                } else if !(px[0] == 255 && px[1] == 255 && px[2] == 255) {
                    grays += 1;
                }
            }
            assert_eq!(
                grays, 0,
                "{label}: expected bilevel output, found {grays} gray pixels"
            );
            assert!(blacks > 0, "{label}: expected visible black pixels");
        };

        let mut diag_line = Path::new();
        diag_line.move_to(Point::new(4.0, 6.0));
        diag_line.line_to(Point::new(58.0, 54.0));

        let mut diag_tri = Path::new();
        diag_tri.move_to(Point::new(4.0, 4.0));
        diag_tri.line_to(Point::new(60.0, 12.0));
        diag_tri.line_to(Point::new(20.0, 58.0));
        diag_tri.close();

        // 1. Diagonal stroke.
        let mut stroke_dl = DisplayList::new(Rect::new(0.0, 0.0, 64.0, 64.0));
        stroke_dl.push(RenderCommand::StrokePath {
            path: diag_line.clone(),
            style: StrokeStyle {
                width: 3.0,
                ..StrokeStyle::default()
            },
            paint: Paint::Solid(Color::black()),
            alpha: 1.0,
            overprint: None,
        });
        assert_bilevel_and_nonempty(
            "stroke",
            &CpuRenderer::new()
                .with_aliasing_threshold(Some(127))
                .render_display_list(&stroke_dl, 1.0)
                .unwrap()
                .data,
        );

        // 2. Diagonal clip mask + subsequent unclipped fill verifying scratch mask cleanup.
        let mut clip_dl = DisplayList::new(Rect::new(0.0, 0.0, 64.0, 64.0));
        clip_dl.push(RenderCommand::PushClip {
            path: diag_tri.clone(),
            rule: FillRule::NonZero,
        });
        clip_dl.push(RenderCommand::FillPath {
            path: rect_path(0.0, 0.0, 64.0, 64.0),
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::black()),
            alpha: 1.0,
            overprint: None,
        });
        clip_dl.push(RenderCommand::PopClip);
        assert_bilevel_and_nonempty(
            "clip mask",
            &CpuRenderer::new()
                .with_aliasing_threshold(Some(127))
                .render_display_list(&clip_dl, 1.0)
                .unwrap()
                .data,
        );

        // 3. Diagonal stroke clip mask.
        let mut stroke_clip_dl = DisplayList::new(Rect::new(0.0, 0.0, 64.0, 64.0));
        stroke_clip_dl.push(RenderCommand::PushClipStroke {
            path: diag_line,
            style: StrokeStyle {
                width: 4.0,
                ..StrokeStyle::default()
            },
        });
        stroke_clip_dl.push(RenderCommand::FillPath {
            path: rect_path(0.0, 0.0, 64.0, 64.0),
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::black()),
            alpha: 1.0,
            overprint: None,
        });
        stroke_clip_dl.push(RenderCommand::PopClip);
        assert_bilevel_and_nonempty(
            "stroke clip mask",
            &CpuRenderer::new()
                .with_aliasing_threshold(Some(127))
                .render_display_list(&stroke_clip_dl, 1.0)
                .unwrap()
                .data,
        );

        // 4. Soft mask containing a diagonal shape.
        let mut mask_cmds = DisplayList::new(Rect::new(0.0, 0.0, 64.0, 64.0));
        mask_cmds.push(RenderCommand::FillPath {
            path: diag_tri.clone(),
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::white()),
            alpha: 1.0,
            overprint: None,
        });
        let mut smask_dl = DisplayList::new(Rect::new(0.0, 0.0, 64.0, 64.0));
        smask_dl.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Normal,
            isolated: true,
            knockout: false,
            alpha: 1.0,
            mask: Some(SoftMask {
                kind: SoftMaskKind::Alpha,
                commands: Arc::new(mask_cmds),
                backdrop_luma: 0.0,
                offset: (0.0, 0.0),
                transfer: None,
            }),
            bounds: Rect::new(0.0, 0.0, 64.0, 64.0),
        });
        smask_dl.push(RenderCommand::FillPath {
            path: rect_path(0.0, 0.0, 64.0, 64.0),
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::black()),
            alpha: 1.0,
            overprint: None,
        });
        smask_dl.push(RenderCommand::PopBlendGroup);
        assert_bilevel_and_nonempty(
            "soft mask",
            &CpuRenderer::new()
                .with_aliasing_threshold(Some(127))
                .render_display_list(&smask_dl, 1.0)
                .unwrap()
                .data,
        );

        // 5. Rotated tiling pattern with a diagonal bar inside each tile.
        let mut cell = DisplayList::new(Rect::new(0.0, 0.0, 16.0, 16.0));
        let mut tile_bar = Path::new();
        tile_bar.move_to(Point::new(0.0, 2.0));
        tile_bar.line_to(Point::new(14.0, 16.0));
        tile_bar.line_to(Point::new(16.0, 14.0));
        tile_bar.line_to(Point::new(2.0, 0.0));
        tile_bar.close();
        cell.push(RenderCommand::FillPath {
            path: tile_bar,
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::black()),
            alpha: 1.0,
            overprint: None,
        });
        let tiling = TilingPattern {
            bbox: Rect::new(0.0, 0.0, 16.0, 16.0),
            x_step: 16.0,
            y_step: 16.0,
            matrix: zpdf_core::Matrix::new(0.9, 0.3, -0.3, 0.9, 0.0, 0.0),
            commands: Arc::new(cell),
            tiling_type: 1,
        };
        let mut tiling_dl = DisplayList::new(Rect::new(0.0, 0.0, 64.0, 64.0));
        tiling_dl.push(RenderCommand::FillPath {
            path: diag_tri,
            rule: FillRule::NonZero,
            paint: Paint::Tiling(Arc::new(tiling)),
            alpha: 1.0,
            overprint: None,
        });
        assert_bilevel_and_nonempty(
            "tiling pattern",
            &CpuRenderer::new()
                .with_aliasing_threshold(Some(127))
                .render_display_list(&tiling_dl, 1.0)
                .unwrap()
                .data,
        );

        // 6. Outline glyph run.
        let font_bytes = include_bytes!("../../zpdf-font/tests/fixtures/coverage-primary.ttf");
        let font = zpdf_font::LoadedFont::new_substitute(
            zpdf_font::PdfFontType::TrueType,
            "ZpdfCoveragePrimary".into(),
            Arc::from(font_bytes.as_slice()),
            0,
            zpdf_font::CidWidths::new(1000.0),
        )
        .expect("substitute font");
        let gid_a = font.code_to_gid(b'A' as u16).expect("gid A");
        let mut fonts = FontCache::new();
        let font_id = fonts.insert("F1".into(), font);
        let mut glyph_dl = DisplayList::new(Rect::new(0.0, 0.0, 64.0, 64.0));
        glyph_dl.push(RenderCommand::DrawGlyphRun(GlyphRun {
            font_id,
            font_size: 48.0,
            glyphs: vec![PositionedGlyph {
                glyph_id: gid_a,
                code_len: 1,
                code: b'A' as u32,
                x: 10.0,
                y: 10.0,
                advance: 30.0,
                x_scale: 1.0,
            }],
            paint: Paint::Solid(Color::black()),
            alpha: 1.0,
            overprint: None,
            transform: zpdf_core::Matrix::identity(),
            h_scale: 1.0,
        }));
        assert_bilevel_and_nonempty(
            "glyph run",
            &CpuRenderer::new()
                .with_aliasing_threshold(Some(127))
                .with_fonts(&fonts)
                .render_display_list(&glyph_dl, 1.0)
                .unwrap()
                .data,
        );
    }

    // -------------------------------------------------------------------------
    // Issue #204: associative isolated Normal blend-group elision & bounded
    // offscreen surfaces
    // -------------------------------------------------------------------------

    /// Reference render bypassing `execute_commands` planning by feeding every
    /// command directly into `RenderBackend::execute` (allocating full-page
    /// surfaces for every non-passthrough blend group).
    fn render_unoptimized_reference(
        dl: &DisplayList,
        scale: f32,
        fonts: Option<&FontCache>,
        images: Option<&ImageCache>,
    ) -> (RenderedPage, u64) {
        let mut r = CpuRenderer::new();
        r.direct_blend_replay = true;
        if let Some(fc) = fonts {
            r = r.with_fonts(fc);
        }
        if let Some(ic) = images {
            r = r.with_images(ic);
        }
        r.begin_page(&PageRenderInfo {
            page_rect: dl.page_rect,
            scale,
            background: Color::white(),
        })
        .expect("begin_page");
        for cmd in &dl.commands {
            r.execute(cmd).expect("execute");
        }
        let peak = r.peak_blend_surface_bytes;
        let page = r.end_page().expect("end_page");
        (page, peak)
    }

    fn render_optimized_with_metrics(
        dl: &DisplayList,
        scale: f32,
        fonts: Option<&FontCache>,
        images: Option<&ImageCache>,
    ) -> (RenderedPage, zpdf_render::StageStats, u64) {
        let mut r = CpuRenderer::new().with_stage_timing(true);
        if let Some(fc) = fonts {
            r = r.with_fonts(fc);
        }
        if let Some(ic) = images {
            r = r.with_images(ic);
        }
        let page = r.render_display_list(dl, scale).expect("render");
        let stats = r.stage_stats().expect("stats");
        let peak = r.peak_blend_surface_bytes;
        (page, stats, peak)
    }

    fn max_channel_diff(a: &RenderedPage, b: &RenderedPage) -> u8 {
        assert_eq!((a.width, a.height), (b.width, b.height));
        a.data
            .iter()
            .zip(b.data.iter())
            .map(|(&x, &y)| x.abs_diff(y))
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn overlapping_opaque_isolated_groups_keep_bounded_intermediates() {
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 200.0, 200.0));
        dl.push(solid_rect(
            Color::rgb(0.9, 0.9, 0.95),
            0.0,
            0.0,
            200.0,
            200.0,
        ));

        // Nested and sequential isolated Normal alpha=1.0 groups with fills,
        // semi-transparent overlapping fills, strokes, and clips.
        for i in 0..8 {
            let x = 10.0 + i as f64 * 20.0;
            dl.push(group_cmd(BlendMode::Normal, true, 1.0, None));
            dl.push(RenderCommand::PushClip {
                path: rect_path(x, 10.0, x + 18.0, 180.0),
                rule: FillRule::NonZero,
            });
            dl.push(solid_rect(
                Color::rgba(0.8, 0.2, 0.1, 0.6),
                x,
                20.0,
                x + 15.0,
                100.0,
            ));
            // Nested isolated Normal group inside isolated Normal group.
            dl.push(group_cmd(BlendMode::Normal, true, 1.0, None));
            dl.push(solid_rect(
                Color::rgba(0.1, 0.5, 0.9, 0.5),
                x + 4.0,
                60.0,
                x + 18.0,
                140.0,
            ));
            dl.push(stroke_cmd(
                line_path(x, 15.0, x + 16.0, 175.0),
                StrokeStyle {
                    width: 2.0,
                    ..Default::default()
                },
            ));
            dl.push(RenderCommand::PopBlendGroup);
            dl.push(RenderCommand::PopClip);
            dl.push(RenderCommand::PopBlendGroup);
        }

        let (opt, stats, opt_peak) = render_optimized_with_metrics(&dl, 1.0, None, None);
        let (ref_page, ref_peak) = render_unoptimized_reference(&dl, 1.0, None, None);
        let page_bytes = (opt.width as u64) * (opt.height as u64) * 4;

        // Keep both intermediate rounding steps and limit their memory to
        // the narrow painted strips.
        assert_eq!(max_channel_diff(&opt, &ref_page), 0);
        assert!(stats.mask_composite_region_px > 0);
        assert!(opt_peak > page_bytes && opt_peak < 2 * page_bytes);
        assert!(
            ref_peak >= page_bytes * 3,
            "reference path should have allocated nested offscreen surfaces"
        );
    }

    #[test]
    fn retraced_hairlines_keep_group_opacity() {
        for (width, scale) in [(1.0, 1.0), (0.0, 1.0), (2.0, 0.5)] {
            let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 40.0));
            let mut path = line_path(10.0, 20.5, 90.0, 20.5);
            path.line_to(Point::new(10.0, 20.5));
            dl.push(group_cmd(BlendMode::Normal, true, 0.5, None));
            dl.push(stroke_cmd(
                path,
                StrokeStyle {
                    width,
                    ..Default::default()
                },
            ));
            dl.push(RenderCommand::PopBlendGroup);

            let (opt, _, peak) = render_optimized_with_metrics(&dl, scale, None, None);
            let (reference, _) = render_unoptimized_reference(&dl, scale, None, None);
            if scale == 1.0 {
                assert!((127..=128).contains(&px(&reference, 50, 19)[0]));
            }
            assert_eq!(
                max_channel_diff(&opt, &reference),
                0,
                "width={width}, scale={scale}"
            );
            assert!(peak > opt.data.len() as u64);
        }
    }

    #[test]
    fn repeated_low_alpha_paints_keep_isolated_group_rounding() {
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        let gray = 100.0 / 255.0;
        dl.push(solid_rect(
            Color::rgb(gray, gray, gray),
            0.0,
            0.0,
            100.0,
            100.0,
        ));
        dl.push(group_cmd(BlendMode::Normal, true, 1.0, None));
        for _ in 0..100 {
            dl.push(solid_rect(
                Color::rgba(0.0, 0.0, 0.0, 1.0 / 255.0),
                30.0,
                30.0,
                70.0,
                70.0,
            ));
        }
        dl.push(RenderCommand::PopBlendGroup);

        let (opt, _, peak) = render_optimized_with_metrics(&dl, 1.0, None, None);
        let (reference, ref_peak) = render_unoptimized_reference(&dl, 1.0, None, None);
        assert_eq!(px(&reference, 50, 50), [61, 61, 61, 255]);
        assert_eq!(px(&opt, 50, 50), px(&reference, 50, 50));
        assert_eq!(max_channel_diff(&opt, &reference), 0);
        assert!(peak > opt.data.len() as u64 && peak < ref_peak);
    }

    #[test]
    fn soft_mask_transfer_preserves_intermediate_rounding() {
        let rect = Rect::new(0.0, 0.0, 100.0, 100.0);
        let mut commands = DisplayList::new(rect);
        commands.push(group_cmd(BlendMode::Normal, true, 0.7, None));
        commands.push(solid_rect(
            Color::rgba(1.0, 1.0, 1.0, 0.5),
            10.0,
            10.0,
            90.0,
            90.0,
        ));
        commands.push(RenderCommand::PopBlendGroup);
        let mask = SoftMask {
            kind: SoftMaskKind::Alpha,
            commands: Arc::new(commands),
            offset: (0.0, 0.0),
            backdrop_luma: 0.0,
            transfer: None,
        };
        let masked_page = |mask: SoftMask| {
            let mut dl = DisplayList::new(rect);
            dl.push(group_cmd(BlendMode::Normal, true, 1.0, Some(mask)));
            dl.push(solid_rect(
                Color::rgb(1.0, 0.0, 0.0),
                0.0,
                0.0,
                100.0,
                100.0,
            ));
            dl.push(RenderCommand::PopBlendGroup);
            dl
        };
        // Direct replay rounds 255 * 0.5 to 128, then 128 * 0.7 to 90.
        // A folded draw produces 89, on the opposite side of the LUT step.
        let (raw, _) = render_unoptimized_reference(&masked_page(mask.clone()), 1.0, None, None);
        assert_eq!(px(&raw, 50, 50), [255, 165, 165, 255]);
        let mut lut = [0; 256];
        lut[90..].fill(255);
        for commands in [mask.commands.clone(), Arc::new(masked_page(mask.clone()))] {
            let dl = masked_page(SoftMask {
                commands,
                transfer: Some(Arc::new(lut)),
                ..mask.clone()
            });
            let (reference, _) = render_unoptimized_reference(&dl, 1.0, None, None);
            let opt = render(&dl, 1.0);
            assert_eq!(px(&reference, 50, 50), [255, 0, 0, 255]);
            assert_eq!(max_channel_diff(&opt, &reference), 0);
        }
    }

    #[test]
    fn single_and_overlapping_glyph_runs_keep_group_opacity() {
        let (fonts, font_id) = var_fonts();

        // Even a single glyph may have antialiased edges.
        let mut single_dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        single_dl.push(solid_rect(
            Color::rgb(0.9, 0.9, 1.0),
            0.0,
            0.0,
            100.0,
            100.0,
        ));
        single_dl.push(group_cmd(BlendMode::Normal, true, 0.5, None));
        single_dl.push(RenderCommand::DrawGlyphRun(GlyphRun {
            font_id,
            font_size: 40.0,
            glyphs: vec![PositionedGlyph {
                glyph_id: 1,
                x: 20.0,
                y: 20.0,
                advance: 40.0,
                ..PositionedGlyph::default()
            }],
            paint: Paint::Solid(Color::rgb(1.0, 0.0, 0.0)),
            alpha: 1.0,
            overprint: None,
            transform: Matrix::identity(),
            h_scale: 1.0,
        }));
        single_dl.push(RenderCommand::PopBlendGroup);

        let (opt, stats, opt_peak) =
            render_optimized_with_metrics(&single_dl, 1.0, Some(&fonts), None);
        let (ref_page, _) = render_unoptimized_reference(&single_dl, 1.0, Some(&fonts), None);
        let page_bytes = (opt.width as u64) * (opt.height as u64) * 4;
        assert_eq!(max_channel_diff(&opt, &ref_page), 0);
        assert!(stats.mask_composite_region_px > 0);
        assert!(page_bytes < opt_peak && opt_peak < 2 * page_bytes);

        // Two overlapping glyphs in one DrawGlyphRun inside semi-transparent Normal
        // group -> MUST NOT fold alpha (would double-blend the overlap), stays retained
        // on a region-bounded sub-surface.
        let mut multi_dl = DisplayList::new(Rect::new(0.0, 0.0, 200.0, 200.0));
        multi_dl.push(solid_rect(
            Color::rgb(0.0, 0.0, 1.0),
            0.0,
            0.0,
            200.0,
            200.0,
        ));
        multi_dl.push(group_cmd(BlendMode::Normal, true, 0.5, None));
        multi_dl.push(RenderCommand::DrawGlyphRun(GlyphRun {
            font_id,
            font_size: 40.0,
            glyphs: vec![
                PositionedGlyph {
                    glyph_id: 1,
                    x: 20.0,
                    y: 20.0,
                    advance: 10.0,
                    ..PositionedGlyph::default()
                },
                PositionedGlyph {
                    glyph_id: 1,
                    x: 25.0,
                    y: 20.0,
                    advance: 40.0,
                    ..PositionedGlyph::default()
                },
            ],
            paint: Paint::Solid(Color::rgb(1.0, 0.0, 0.0)),
            alpha: 1.0,
            overprint: None,
            transform: Matrix::identity(),
            h_scale: 1.0,
        }));
        multi_dl.push(RenderCommand::PopBlendGroup);

        let (opt_m, stats_m, peak_m) =
            render_optimized_with_metrics(&multi_dl, 1.0, Some(&fonts), None);
        let (ref_m, ref_peak_m) = render_unoptimized_reference(&multi_dl, 1.0, Some(&fonts), None);
        assert_eq!(max_channel_diff(&opt_m, &ref_m), 0);
        assert!(stats_m.mask_composite_region_px > 0);
        assert!(
            peak_m < ref_peak_m,
            "retained multi-glyph group should use bounded sub-surface ({peak_m} < {ref_peak_m})"
        );
    }

    #[test]
    fn single_paints_with_intermediate_quantization_keep_bounded_groups() {
        let mut images = ImageCache::new();
        let img_id = images.insert(DecodedImage {
            width: 2,
            height: 2,
            data: vec![
                255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 255,
            ],
            has_alpha: false,
            is_image_mask: false,
            premultiplied: false,
        });
        let inline = Arc::new(InlineImage {
            width: 2,
            height: 2,
            data: vec![
                200, 40, 10, 255, 10, 200, 40, 255, 40, 10, 200, 255, 200, 200, 10, 255,
            ],
            has_alpha: false,
            is_image_mask: false,
            premultiplied: false,
        });

        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 160.0, 160.0));
        dl.push(solid_rect(
            Color::rgb(0.2, 0.3, 0.7),
            0.0,
            0.0,
            160.0,
            160.0,
        ));

        // 1. Single solid FillPath inside isolated Normal alpha=0.4 (with elem alpha > 1 clamping).
        dl.push(group_cmd(BlendMode::Normal, true, 0.4, None));
        dl.push(RenderCommand::FillPath {
            path: rect_path(10.0, 10.0, 50.0, 50.0),
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::rgb(1.0, 0.2, 0.1)),
            alpha: 1.5,
            overprint: None,
        });
        dl.push(RenderCommand::PopBlendGroup);

        // 2. Single solid StrokePath inside nested semi-transparent Normal groups (isolated + non-isolated).
        dl.push(group_cmd(BlendMode::Normal, true, 0.5, None));
        dl.push(group_cmd(BlendMode::Normal, false, 0.6, None));
        dl.push(RenderCommand::StrokePath {
            path: line_path(60.0, 15.0, 140.0, 45.0),
            style: StrokeStyle {
                width: 6.0,
                ..Default::default()
            },
            paint: Paint::Solid(Color::rgb(0.1, 0.9, 0.2)),
            alpha: 0.8,
            overprint: None,
        });
        dl.push(RenderCommand::PopBlendGroup);
        dl.push(RenderCommand::PopBlendGroup);

        // 3. Single DrawImage inside semi-transparent Normal group.
        dl.push(group_cmd(BlendMode::Normal, true, 0.45, None));
        dl.push(RenderCommand::DrawImage(ImageDraw {
            image_id: img_id,
            transform: Matrix::new(40.0, 0.0, 0.0, 40.0, 10.0, 70.0),
            alpha: 0.8,
            is_image_mask: false,
            interpolate: false,
        }));
        dl.push(RenderCommand::PopBlendGroup);

        // 4. Single DrawInlineImage inside semi-transparent Normal group.
        dl.push(group_cmd(BlendMode::Normal, false, 0.5, None));
        dl.push(RenderCommand::DrawInlineImage(InlineImageDraw {
            image: inline,
            transform: Matrix::new(40.0, 0.0, 0.0, 40.0, 70.0, 70.0),
            alpha: 0.9,
            interpolate: false,
        }));
        dl.push(RenderCommand::PopBlendGroup);

        // 5. Empty semi-transparent group + zero-alpha single-draw group.
        dl.push(group_cmd(BlendMode::Normal, true, 0.5, None));
        dl.push(RenderCommand::PopBlendGroup);
        dl.push(group_cmd(BlendMode::Normal, true, 0.0, None));
        dl.push(solid_rect(
            Color::rgb(0.0, 0.0, 0.0),
            120.0,
            120.0,
            150.0,
            150.0,
        ));
        dl.push(RenderCommand::PopBlendGroup);

        let (opt, stats, opt_peak) = render_optimized_with_metrics(&dl, 1.0, None, Some(&images));
        let (ref_page, ref_peak) = render_unoptimized_reference(&dl, 1.0, None, Some(&images));
        let page_bytes = (opt.width as u64) * (opt.height as u64) * 4;

        assert_eq!(max_channel_diff(&opt, &ref_page), 0);
        assert!(stats.mask_composite_region_px > 0);
        assert!(page_bytes < opt_peak && opt_peak < ref_peak);
    }

    #[test]
    fn solid_rect_opacity_uses_the_group_compositor_rounding() {
        // A solid-color shader rounds 0.3 * 255 to 77. Applying the same
        // opacity to the group's pixel through a pattern can give 76.
        for (background, opacity) in [(0.0, 0.3), (0.2, 1.0)] {
            let mut list = DisplayList::new(Rect::new(0.0, 0.0, 32.0, 32.0));
            list.push(solid_rect(Color::gray(background), 0.0, 0.0, 32.0, 32.0));
            for (x, color) in [
                (0.0, Color::rgb(1.0, 0.0, 1.0)),
                (16.0, Color::rgba(0.2, 0.5, 0.8, 0.7)),
            ] {
                list.push(group_cmd(BlendMode::Normal, true, opacity, None));
                list.push(solid_rect(color, x, 4.0, x + 16.0, 28.0));
                list.push(RenderCommand::PopBlendGroup);
            }
            let (opt, _, peak) = render_optimized_with_metrics(&list, 1.0, None, None);
            let (reference, _) = render_unoptimized_reference(&list, 1.0, None, None);
            assert_eq!(max_channel_diff(&opt, &reference), 0);
            assert_eq!(peak, opt.data.len() as u64);
        }
    }

    #[test]
    fn byte_exact_single_paints_still_fold_without_surfaces() {
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 48.0, 48.0));
        dl.push(solid_rect(Color::gray(0.42), 0.0, 0.0, 48.0, 48.0));
        let image = Arc::new(InlineImage {
            width: 1,
            height: 1,
            data: vec![120, 32, 9, 160],
            has_alpha: true,
            is_image_mask: false,
            premultiplied: true,
        });
        for alpha in [0.25, 0.5, 0.7] {
            for draw in [
                solid_rect(Color::rgb(1.0, 0.0, 1.0), 4.0, 4.0, 20.0, 20.0),
                RenderCommand::DrawInlineImage(InlineImageDraw {
                    image: image.clone(),
                    transform: Matrix::translate(30.0, 15.0),
                    alpha: 1.0,
                    interpolate: false,
                }),
            ] {
                dl.push(group_cmd(BlendMode::Normal, true, alpha, None));
                dl.push(draw);
                dl.push(RenderCommand::PopBlendGroup);
            }
        }
        let (opt, _, peak) = render_optimized_with_metrics(&dl, 1.0, None, None);
        let (reference, _) = render_unoptimized_reference(&dl, 1.0, None, None);
        assert_eq!(max_channel_diff(&opt, &reference), 0);
        assert_eq!(peak, opt.data.len() as u64);
    }

    #[test]
    fn fractional_edge_coverage_rounds_before_group_opacity() {
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 48.0, 48.0));
        dl.push(solid_rect(Color::gray(0.42), 0.0, 0.0, 48.0, 48.0));
        for alpha in [0.25, 0.5, 0.7] {
            for draw in [
                solid_rect(Color::rgb(1.0, 0.0, 1.0), 4.75, 4.25, 20.0, 20.5),
                stroke_cmd(
                    line_path(3.0, 5.0, 40.0, 38.0),
                    StrokeStyle {
                        width: 3.0,
                        ..Default::default()
                    },
                ),
            ] {
                dl.push(group_cmd(BlendMode::Normal, true, alpha, None));
                dl.push(draw);
                dl.push(RenderCommand::PopBlendGroup);
            }
        }
        let (reference, _) = render_unoptimized_reference(&dl, 1.0, None, None);
        assert_eq!(max_channel_diff(&render(&dl, 1.0), &reference), 0);
    }

    #[test]
    fn preserves_non_associative_counter_examples() {
        // 1. Overlapping multi-element semi-transparent Normal group:
        //    Two opaque red/green rects overlapping at group alpha=0.5 MUST NOT
        //    fold alpha into each rect (which would produce red+green mix in overlap
        //    instead of pure green at 0.5 over blue backdrop).
        {
            let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
            dl.push(solid_rect(
                Color::rgb(0.0, 0.0, 1.0),
                0.0,
                0.0,
                100.0,
                100.0,
            ));
            dl.push(group_cmd(BlendMode::Normal, true, 0.5, None));
            dl.push(solid_rect(
                Color::rgb(1.0, 0.0, 0.0),
                10.0,
                10.0,
                70.0,
                70.0,
            ));
            dl.push(solid_rect(
                Color::rgb(0.0, 1.0, 0.0),
                30.0,
                30.0,
                90.0,
                90.0,
            ));
            dl.push(RenderCommand::PopBlendGroup);

            let (opt, stats, _) = render_optimized_with_metrics(&dl, 1.0, None, None);
            let (ref_page, _) = render_unoptimized_reference(&dl, 1.0, None, None);
            assert_eq!(max_channel_diff(&opt, &ref_page), 0);
            assert!(
                stats.mask_composite_region_px > 0,
                "multi-element semi-transparent group must remain retained"
            );
            // In overlap (50, 50): green over red inside isolated group = pure green,
            // then 0.5 over blue => R must stay 0 (naive folding would yield R ≈ 64).
            assert_eq!(px(&opt, 50, 50)[0], 0);
        }

        // 2. Isolated Normal alpha=1.0 group containing a nested Multiply group:
        //    Multiply inside isolated Normal sees transparent backdrop (so red
        //    stays red), then composites Normal over blue => pure red. If the
        //    outer isolated Normal group were falsely elided, Multiply would see
        //    the blue backdrop => black!
        {
            let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
            dl.push(solid_rect(
                Color::rgb(0.0, 0.0, 1.0),
                0.0,
                0.0,
                100.0,
                100.0,
            ));
            dl.push(group_cmd(BlendMode::Normal, true, 1.0, None));
            dl.push(group_cmd(BlendMode::Multiply, true, 1.0, None));
            dl.push(solid_rect(
                Color::rgb(1.0, 0.0, 0.0),
                20.0,
                20.0,
                80.0,
                80.0,
            ));
            dl.push(RenderCommand::PopBlendGroup);
            dl.push(RenderCommand::PopBlendGroup);

            let (opt, _, _) = render_optimized_with_metrics(&dl, 1.0, None, None);
            let (ref_page, _) = render_unoptimized_reference(&dl, 1.0, None, None);
            assert_eq!(max_channel_diff(&opt, &ref_page), 0);
            assert_eq!(
                px(&opt, 50, 50),
                [255, 0, 0, 255],
                "outer isolated group must shield inner Multiply from blue backdrop"
            );
        }

        // 3. Isolated Normal alpha=1.0 group containing overprint:
        //    Must not elide, because overprint against transparent != overprint
        //    against live cyan/blue backdrop.
        {
            let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
            dl.push(solid_rect(
                Color::rgb(0.0, 1.0, 1.0),
                0.0,
                0.0,
                100.0,
                100.0,
            ));
            dl.push(group_cmd(BlendMode::Normal, true, 1.0, None));
            dl.push(RenderCommand::FillPath {
                path: rect_path(20.0, 20.0, 80.0, 80.0),
                rule: FillRule::NonZero,
                paint: Paint::Solid(Color::rgb(1.0, 0.0, 1.0)),
                alpha: 1.0,
                overprint: Some(Overprint {
                    cmyk: [0.0, 1.0, 0.0, 0.0],
                    active: Overprint::M,
                }),
            });
            dl.push(RenderCommand::PopBlendGroup);

            let (opt, stats, _) = render_optimized_with_metrics(&dl, 1.0, None, None);
            let (ref_page, _) = render_unoptimized_reference(&dl, 1.0, None, None);
            assert_eq!(max_channel_diff(&opt, &ref_page), 0);
            assert!(
                stats.mask_composite_region_px > 0,
                "isolated group containing overprint must not be elided"
            );
        }

        // 4. Isolated Normal alpha=1.0 child inside a knockout parent:
        //    The child group is a single element of the knockout parent, so its
        //    two inner semi-transparent rects must accumulate over each other
        //    rather than knocking each other out!
        {
            let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
            dl.push(solid_rect(
                Color::rgb(0.0, 0.0, 1.0),
                0.0,
                0.0,
                100.0,
                100.0,
            ));
            dl.push(RenderCommand::PushBlendGroup {
                blend_mode: BlendMode::Normal,
                isolated: true,
                knockout: true,
                bounds: Rect::new(0.0, 0.0, 100.0, 100.0),
                alpha: 1.0,
                mask: None,
            });
            dl.push(group_cmd(BlendMode::Normal, true, 1.0, None));
            dl.push(solid_rect(
                Color::rgba(1.0, 0.0, 0.0, 0.5),
                10.0,
                10.0,
                70.0,
                70.0,
            ));
            dl.push(solid_rect(
                Color::rgba(0.0, 1.0, 0.0, 0.5),
                30.0,
                30.0,
                90.0,
                90.0,
            ));
            dl.push(RenderCommand::PopBlendGroup);
            dl.push(RenderCommand::PopBlendGroup);

            let (opt, _, _) = render_optimized_with_metrics(&dl, 1.0, None, None);
            let (ref_page, _) = render_unoptimized_reference(&dl, 1.0, None, None);
            assert_eq!(max_channel_diff(&opt, &ref_page), 0);
            // Inside the overlap (50, 50), red (0.5) under green (0.5) must
            // retain a non-zero red contribution (knockout would have erased red).
            assert!(
                px(&opt, 50, 50)[0] > 40,
                "child group inside knockout parent must not be elided: got {:?}",
                px(&opt, 50, 50)
            );
        }

        // 5. SoftMask group must not be elided.
        {
            let mut mask_dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
            mask_dl.push(solid_rect(
                Color::rgba(1.0, 1.0, 1.0, 0.5),
                0.0,
                0.0,
                50.0,
                100.0,
            ));
            let mask = SoftMask {
                kind: SoftMaskKind::Alpha,
                commands: Arc::new(mask_dl),
                offset: (0.0, 0.0),
                backdrop_luma: 0.0,
                transfer: None,
            };
            let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
            dl.push(solid_rect(
                Color::rgb(0.0, 0.0, 1.0),
                0.0,
                0.0,
                100.0,
                100.0,
            ));
            dl.push(group_cmd(BlendMode::Normal, true, 1.0, Some(mask)));
            dl.push(solid_rect(
                Color::rgb(1.0, 0.0, 0.0),
                10.0,
                10.0,
                90.0,
                90.0,
            ));
            dl.push(RenderCommand::PopBlendGroup);

            let (opt, stats, _) = render_optimized_with_metrics(&dl, 1.0, None, None);
            let (ref_page, _) = render_unoptimized_reference(&dl, 1.0, None, None);
            assert_eq!(max_channel_diff(&opt, &ref_page), 0);
            assert!(stats.mask_composite_region_px > 0);
            // Right half (x=70) is masked out -> stays pure blue.
            assert_eq!(px(&opt, 70, 50), [0, 0, 255, 255]);
        }

        // 6. Isolated Normal alpha=1.0 group wrapping a backdrop-dependent tiling
        //    pattern must not be elided.
        {
            let mut cell = DisplayList::new(Rect::new(0.0, 0.0, 10.0, 10.0));
            cell.push(RenderCommand::PushBlendGroup {
                blend_mode: BlendMode::Multiply,
                isolated: false,
                knockout: false,
                bounds: Rect::new(0.0, 0.0, 10.0, 10.0),
                alpha: 1.0,
                mask: None,
            });
            cell.push(solid_rect(Color::rgb(1.0, 0.0, 0.0), 0.0, 0.0, 10.0, 10.0));
            cell.push(RenderCommand::PopBlendGroup);
            let tiling = Arc::new(TilingPattern {
                commands: Arc::new(cell),
                bbox: Rect::new(0.0, 0.0, 10.0, 10.0),
                x_step: 10.0,
                y_step: 10.0,
                matrix: Matrix::identity(),
                tiling_type: 1,
            });

            let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
            dl.push(solid_rect(
                Color::rgb(0.0, 0.0, 1.0),
                0.0,
                0.0,
                100.0,
                100.0,
            ));
            dl.push(group_cmd(BlendMode::Normal, true, 1.0, None));
            dl.push(RenderCommand::FillPath {
                path: rect_path(20.0, 20.0, 80.0, 80.0),
                rule: FillRule::NonZero,
                paint: Paint::Tiling(tiling),
                alpha: 1.0,
                overprint: None,
            });
            dl.push(RenderCommand::PopBlendGroup);

            let (opt, stats, _) = render_optimized_with_metrics(&dl, 1.0, None, None);
            let (ref_page, _) = render_unoptimized_reference(&dl, 1.0, None, None);
            assert_eq!(max_channel_diff(&opt, &ref_page), 0);
            assert!(
                stats.mask_composite_region_px > 0,
                "isolated group wrapping backdrop-dependent tiling must not be elided"
            );
        }
    }

    #[test]
    fn retained_groups_allocate_region_bounded_offscreen_surfaces() {
        // Large page (1000×1200 = 4.8 MiB) with small retained groups covering
        // at most ~100×100 px (~40 KiB): peak surface memory must stay tiny
        // compared to full-page allocation (9.6 MiB+), while matching the
        // unoptimized full-page render pixel-for-pixel.
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 1000.0, 1200.0));
        dl.push(solid_rect(
            Color::rgb(0.8, 0.85, 0.9),
            0.0,
            0.0,
            1000.0,
            1200.0,
        ));

        // 1. Small isolated Multiply group with nested Screen group.
        dl.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Multiply,
            isolated: true,
            knockout: false,
            bounds: Rect::new(0.0, 0.0, 1000.0, 1200.0),
            alpha: 0.8,
            mask: None,
        });
        dl.push(solid_rect(
            Color::rgb(0.9, 0.3, 0.2),
            100.0,
            200.0,
            180.0,
            270.0,
        ));
        dl.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Screen,
            isolated: true,
            knockout: false,
            bounds: Rect::new(0.0, 0.0, 1000.0, 1200.0),
            alpha: 0.7,
            mask: None,
        });
        dl.push(solid_rect(
            Color::rgb(0.2, 0.7, 0.9),
            130.0,
            220.0,
            190.0,
            280.0,
        ));
        dl.push(RenderCommand::PopBlendGroup);
        dl.push(RenderCommand::PopBlendGroup);

        // 2. Small multi-rect semi-transparent non-isolated Normal group under an outer clip.
        dl.push(RenderCommand::PushClip {
            path: rect_path(400.0, 500.0, 480.0, 580.0),
            rule: FillRule::NonZero,
        });
        dl.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Normal,
            isolated: false,
            knockout: false,
            bounds: Rect::new(0.0, 0.0, 1000.0, 1200.0),
            alpha: 0.5,
            mask: None,
        });
        dl.push(solid_rect(
            Color::rgb(1.0, 0.0, 0.0),
            350.0,
            450.0,
            500.0,
            600.0,
        ));
        dl.push(solid_rect(
            Color::rgb(0.0, 1.0, 0.0),
            420.0,
            520.0,
            500.0,
            600.0,
        ));
        dl.push(RenderCommand::PopBlendGroup);
        dl.push(RenderCommand::PopClip);

        // 3. Small knockout group.
        dl.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Normal,
            isolated: true,
            knockout: true,
            bounds: Rect::new(0.0, 0.0, 1000.0, 1200.0),
            alpha: 1.0,
            mask: None,
        });
        dl.push(solid_rect(
            Color::rgba(1.0, 0.0, 0.0, 0.5),
            700.0,
            800.0,
            760.0,
            860.0,
        ));
        dl.push(solid_rect(
            Color::rgba(0.0, 0.0, 1.0, 0.5),
            730.0,
            830.0,
            790.0,
            890.0,
        ));
        dl.push(RenderCommand::PopBlendGroup);

        // 4. Retained group completely clipped out by outer clip -> zero allocation.
        dl.push(RenderCommand::PushClip {
            path: rect_path(10.0, 10.0, 30.0, 30.0),
            rule: FillRule::NonZero,
        });
        dl.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Multiply,
            isolated: true,
            knockout: false,
            bounds: Rect::new(0.0, 0.0, 1000.0, 1200.0),
            alpha: 1.0,
            mask: None,
        });
        dl.push(solid_rect(
            Color::rgb(1.0, 0.0, 0.0),
            500.0,
            500.0,
            600.0,
            600.0,
        ));
        dl.push(RenderCommand::PopBlendGroup);
        dl.push(RenderCommand::PopClip);

        let (opt, stats, opt_peak) = render_optimized_with_metrics(&dl, 1.0, None, None);
        let (ref_page, ref_peak) = render_unoptimized_reference(&dl, 1.0, None, None);
        let page_bytes = (opt.width as u64) * (opt.height as u64) * 4;

        assert_eq!(max_channel_diff(&opt, &ref_page), 0);
        assert_eq!(stats.mask_composite_leak_px, 0);
        assert!(
            opt_peak < page_bytes + 512 * 1024,
            "bounded offscreen surfaces should add < 512 KiB above the {page_bytes}-byte page, got {opt_peak} (reference was {ref_peak})"
        );
        assert!(
            ref_peak >= page_bytes * 2,
            "unoptimized reference should have allocated at least one full-page offscreen surface"
        );
    }

    #[test]
    fn cropped_isolated_groups_apply_the_parent_clip_once_at_its_original_origin() {
        let mut list = DisplayList::new(Rect::new(0.0, 0.0, 128.0, 128.0));
        list.push(RenderCommand::PushClip {
            path: rect_path(82.5, 6.5, 110.5, 32.5),
            rule: FillRule::NonZero,
        });
        list.push(group_cmd(BlendMode::Multiply, true, 1.0, None));
        list.push(group_cmd(BlendMode::Normal, true, 1.0, None));
        for color in [Color::rgb(1.0, 0.0, 0.0), Color::rgb(0.0, 1.0, 0.0)] {
            list.push(solid_rect(color, 80.0, 4.0, 116.0, 40.0));
        }
        list.push(RenderCommand::PopBlendGroup);
        list.push(RenderCommand::PopBlendGroup);
        list.push(RenderCommand::PopClip);
        list.push(solid_rect(Color::black(), 0.0, 0.0, 8.0, 8.0));

        let (page, stats, peak) = render_optimized_with_metrics(&list, 1.0, None, None);
        let (reference, _) = render_unoptimized_reference(&list, 1.0, None, None);
        assert_eq!(max_channel_diff(&page, &reference), 0);
        assert_eq!(stats.mask_composite_leak_px, 0);
        assert!(peak < 2 * 128 * 128 * 4);
        let edge = px(&page, 82, 110);
        assert!(edge[0] > 0 && edge[0] < 255);
        assert_eq!(edge, [edge[0], 255, edge[0], 255]);
        assert_eq!(px(&page, 83, 110), [0, 255, 0, 255]);
        assert_eq!(px(&page, 4, 124), [0, 0, 0, 255]);
    }

    #[test]
    fn cropped_knockout_children_read_parent_space_clips_and_masks() {
        let rect = Rect::new(0.0, 0.0, 128.0, 128.0);
        for stencil in [false, true] {
            let coverage = solid_rect(Color::white(), 90.0, 10.0, 115.0, 50.0);
            let mask = if stencil {
                SoftMask::from_stencil(rect, coverage)
            } else {
                let mut commands = DisplayList::new(rect);
                commands.push(coverage);
                SoftMask {
                    kind: SoftMaskKind::Alpha,
                    commands: Arc::new(commands),
                    offset: (0.0, 0.0),
                    backdrop_luma: 0.0,
                    transfer: None,
                }
            };
            let mut list = DisplayList::new(rect);
            list.push(RenderCommand::PushBlendGroup {
                blend_mode: BlendMode::Normal,
                isolated: true,
                knockout: true,
                bounds: rect,
                alpha: 1.0,
                mask: None,
            });
            let red = Color::rgb(1.0, 0.0, 0.0);
            list.push(solid_rect(red, 0.0, 0.0, 128.0, 128.0));
            list.push(RenderCommand::PushClip {
                path: rect_path(81.5, 12.0, 111.5, 45.0),
                rule: FillRule::NonZero,
            });
            list.push(group_cmd(BlendMode::Normal, true, 0.75, Some(mask)));
            list.push(solid_rect(
                Color::rgb(0.0, 1.0, 0.0),
                80.0,
                10.0,
                116.0,
                50.0,
            ));
            list.push(RenderCommand::PopBlendGroup);
            list.push(RenderCommand::PopClip);
            list.push(RenderCommand::PopBlendGroup);
            let (page, _, _) = render_optimized_with_metrics(&list, 1.0, None, None);
            let (reference, _) = render_unoptimized_reference(&list, 1.0, None, None);
            assert_eq!(max_channel_diff(&page, &reference), 0);
            let hole = if stencil { [255, 0, 0, 255] } else { [255; 4] };
            assert_eq!(px(&page, 85, 100), hole);
            assert_eq!(px(&page, 100, 100), [64, 255, 64, 255]);
            assert_eq!(px(&page, 112, 100), [255, 0, 0, 255]);
        }
    }

    #[test]
    fn clipped_out_retained_group_allocates_no_offscreen_surface() {
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 1000.0, 1200.0));
        dl.push(solid_rect(
            Color::rgb(0.8, 0.85, 0.9),
            0.0,
            0.0,
            1000.0,
            1200.0,
        ));
        dl.push(RenderCommand::PushClip {
            path: rect_path(10.0, 10.0, 30.0, 30.0),
            rule: FillRule::NonZero,
        });
        dl.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Multiply,
            isolated: true,
            knockout: false,
            bounds: Rect::new(0.0, 0.0, 1000.0, 1200.0),
            alpha: 1.0,
            mask: None,
        });
        dl.push(solid_rect(
            Color::rgb(1.0, 0.0, 0.0),
            500.0,
            500.0,
            600.0,
            600.0,
        ));
        dl.push(RenderCommand::PopBlendGroup);
        dl.push(RenderCommand::PopClip);

        let (opt, stats, opt_peak) = render_optimized_with_metrics(&dl, 1.0, None, None);
        let (ref_page, ref_peak) = render_unoptimized_reference(&dl, 1.0, None, None);
        let page_bytes = (opt.width as u64) * (opt.height as u64) * 4;

        assert_eq!(max_channel_diff(&opt, &ref_page), 0);
        assert_eq!(stats.mask_composite_region_px, 0);
        assert_eq!(
            opt_peak, page_bytes,
            "fully clipped-out retained group must allocate zero offscreen surface bytes (got {opt_peak} vs page {page_bytes}, ref {ref_peak})"
        );
    }

    #[test]
    fn many_isolated_normal_form_groups_elide_without_offscreen_overhead() {
        // Mirrors the arXiv:1706.03762 pp. 13–15 workload: 2,561 isolated
        // Normal transparency groups on a page.
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 612.0, 792.0));
        for i in 0..2561 {
            let x = (i % 50) as f64 * 12.0 + 4.0;
            let y = (i / 50) as f64 * 15.0 + 4.0;
            dl.push(RenderCommand::PushBlendGroup {
                blend_mode: BlendMode::Normal,
                isolated: true,
                knockout: false,
                bounds: Rect::new(x, y, x + 8.0, y + 10.0),
                alpha: 1.0,
                mask: None,
            });
            dl.push(solid_rect(
                Color::rgba(0.2, 0.4, 0.8, 0.7),
                x,
                y,
                x + 8.0,
                y + 10.0,
            ));
            dl.push(RenderCommand::PopBlendGroup);
        }

        let (opt, stats, opt_peak) = render_optimized_with_metrics(&dl, 1.0, None, None);
        let (ref_page, ref_peak) = render_unoptimized_reference(&dl, 1.0, None, None);
        let page_bytes = (opt.width as u64) * (opt.height as u64) * 4;

        assert_eq!(max_channel_diff(&opt, &ref_page), 0);
        assert_eq!(stats.mask_composite_region_px, 0);
        assert_eq!(opt_peak, page_bytes);
        assert!(ref_peak >= page_bytes * 2);
    }

    #[test]
    fn scoped_groups_cover_the_transformed_pen_and_stroke_clip() {
        for clip in [false, true] {
            let mut list = DisplayList::new(Rect::new(0.0, 0.0, 160.0, 160.0));
            list.push(group_cmd(BlendMode::Multiply, true, 1.0, None));
            let path = line_path(64.0, 65.0, 96.0, 65.0);
            let style = StrokeStyle {
                width: 2.0,
                transform: Some([1.0, 0.0, 0.0, 16.0]),
                miter_limit: 2.0,
                ..Default::default()
            };
            if clip {
                list.push(RenderCommand::PushClipStroke { path, style });
                list.push(fill_cmd(0.0, 0.0, 160.0, 160.0));
                list.push(RenderCommand::PopClip);
            } else {
                list.push(stroke_cmd(path, style));
            }
            list.push(RenderCommand::PopBlendGroup);
            let (reference, _) = render_unoptimized_reference(&list, 1.0, None, None);
            assert_eq!(px(&reference, 80, 80), [0, 0, 0, 255]);
            assert_eq!(
                max_channel_diff(&render(&list, 1.0), &reference),
                0,
                "clip={clip}"
            );
        }
    }

    #[test]
    fn scoped_groups_preserve_visible_dashes_beyond_device_limits() {
        let mut list = DisplayList::new(Rect::new(0.0, -50.0, 100.0, 50.0));
        list.push(group_cmd(BlendMode::Multiply, true, 1.0, None));
        list.push(stroke_cmd(
            line_path(20.5, -2_000_000.0, 20.5, 2_000_000.0),
            StrokeStyle {
                width: 0.0,
                transform: Some([1.0, 0.0, 0.0, 0.25]),
                dash: Some(DashPattern {
                    array: vec![8_000_000.0, 8_000_000.0],
                    phase: 0.0,
                }),
                ..Default::default()
            },
        ));
        list.push(RenderCommand::PopBlendGroup);
        let (reference, _) = render_unoptimized_reference(&list, 1.0, None, None);
        assert_eq!(px(&reference, 20, 75), [0, 0, 0, 255]);
        assert_eq!(max_channel_diff(&render(&list, 1.0), &reference), 0);
        list.commands[0] = group_cmd(BlendMode::Multiply, false, 1.0, None);
        assert_eq!(max_channel_diff(&render(&list, 1.0), &reference), 0);
    }

    #[test]
    fn scoped_group_path_limits_use_root_coordinates() {
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        dl.push(solid_rect(Color::white(), 0.0, 0.0, 100.0, 100.0));
        dl.push(RenderCommand::PushClip {
            path: rect_path(40.0, 40.0, 60.0, 60.0),
            rule: FillRule::NonZero,
        });
        dl.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Multiply,
            isolated: true,
            knockout: false,
            bounds: Rect::new(0.0, 0.0, 100.0, 100.0),
            alpha: 1.0,
            mask: None,
        });
        dl.push(solid_rect(
            Color::rgb(0.0, 0.0, 0.0),
            -999_990.0,
            0.0,
            80.0,
            100.0,
        ));
        dl.push(RenderCommand::PopBlendGroup);
        dl.push(RenderCommand::PopClip);

        let (opt, _, _) = render_optimized_with_metrics(&dl, 1.0, None, None);
        let (ref_page, _) = render_unoptimized_reference(&dl, 1.0, None, None);
        assert_eq!(max_channel_diff(&opt, &ref_page), 0);
        assert_eq!(px(&opt, 50, 50), [0, 0, 0, 255]);
    }

    #[test]
    fn folded_solid_alpha_normalizes_color_alpha_product_first() {
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 80.0, 80.0));
        dl.push(solid_rect(Color::rgb(0.0, 0.0, 1.0), 0.0, 0.0, 80.0, 80.0));
        dl.push(group_cmd(BlendMode::Normal, true, 0.5, None));
        dl.push(RenderCommand::FillPath {
            path: rect_path(10.0, 10.0, 70.0, 70.0),
            rule: FillRule::NonZero,
            paint: Paint::Solid(Color::rgba(1.0, 0.0, 0.0, 0.5)),
            alpha: 2.0,
            overprint: None,
        });
        dl.push(RenderCommand::PopBlendGroup);

        let (opt, stats, _) = render_optimized_with_metrics(&dl, 1.0, None, None);
        let (ref_page, _) = render_unoptimized_reference(&dl, 1.0, None, None);
        assert!(
            max_channel_diff(&opt, &ref_page) <= 1,
            "got {:?} vs ref {:?}",
            px(&opt, 40, 40),
            px(&ref_page, 40, 40)
        );
        assert_eq!(stats.mask_composite_region_px, 0);
        assert!(
            px(&opt, 40, 40)[0] >= 120,
            "0.5 color.a * 2.0 elem_alpha must saturate before group 0.5, got {:?}",
            px(&opt, 40, 40)
        );
    }

    #[test]
    fn elided_outer_wrapper_preserves_blend_group_depth_limit() {
        let limits = ParseLimits {
            max_blend_group_depth: 1,
            ..ParseLimits::default()
        };

        // 1. Outer elidable Normal wrapper + inner masked group that must hit
        //    max_blend_group_depth = 1 and pass through (fill remains red).
        let empty_mask = SoftMask {
            kind: SoftMaskKind::Alpha,
            commands: Arc::new(DisplayList::new(Rect::new(0.0, 0.0, 80.0, 80.0))),
            offset: (0.0, 0.0),
            backdrop_luma: 0.0,
            transfer: None,
        };
        let mut dl_mask = DisplayList::new(Rect::new(0.0, 0.0, 80.0, 80.0));
        dl_mask.push(solid_rect(Color::white(), 0.0, 0.0, 80.0, 80.0));
        dl_mask.push(group_cmd(BlendMode::Normal, true, 1.0, None));
        dl_mask.push(group_cmd(BlendMode::Normal, true, 1.0, Some(empty_mask)));
        dl_mask.push(solid_rect(
            Color::rgb(1.0, 0.0, 0.0),
            10.0,
            10.0,
            70.0,
            70.0,
        ));
        dl_mask.push(RenderCommand::PopBlendGroup);
        dl_mask.push(RenderCommand::PopBlendGroup);

        // 2. Outer elidable Normal wrapper + inner semi-transparent group that
        //    must hit max_blend_group_depth = 1 and pass through without folding.
        let mut dl_alpha = DisplayList::new(Rect::new(0.0, 0.0, 80.0, 80.0));
        dl_alpha.push(solid_rect(Color::white(), 0.0, 0.0, 80.0, 80.0));
        dl_alpha.push(group_cmd(BlendMode::Normal, true, 1.0, None));
        dl_alpha.push(group_cmd(BlendMode::Normal, true, 0.25, None));
        dl_alpha.push(solid_rect(
            Color::rgb(1.0, 0.0, 0.0),
            10.0,
            10.0,
            70.0,
            70.0,
        ));
        dl_alpha.push(RenderCommand::PopBlendGroup);
        dl_alpha.push(RenderCommand::PopBlendGroup);

        for dl in [&dl_mask, &dl_alpha] {
            let mut opt_r = CpuRenderer::new().with_limits(&limits);
            let opt = opt_r
                .render_display_list(dl, 1.0)
                .expect("optimized render");
            let mut ref_r = CpuRenderer::new().with_limits(&limits);
            ref_r
                .begin_page(&PageRenderInfo {
                    page_rect: dl.page_rect,
                    scale: 1.0,
                    background: Color::white(),
                })
                .unwrap();
            for cmd in &dl.commands {
                ref_r.execute(cmd).unwrap();
            }
            let ref_page = ref_r.end_page().unwrap();

            assert_eq!(max_channel_diff(&opt, &ref_page), 0);
            assert_eq!(px(&opt, 40, 40), [255, 0, 0, 255]);
            assert_eq!(opt_r.elided_blend_depth, 0);
        }
    }

    #[test]
    fn shared_soft_mask_bounds_scan_each_list_once_per_depth() {
        let rect = Rect::new(0.0, 0.0, 100.0, 100.0);
        let mut mask = None;
        // Only five different lists, but expanding their shared references
        // would visit 100^5 leaf paints.
        for _ in 0..5 {
            let mut dl = DisplayList::new(rect);
            for _ in 0..100 {
                dl.push(group_cmd(BlendMode::Normal, true, 1.0, mask.clone()));
                dl.push(solid_rect(Color::white(), 10.0, 10.0, 20.0, 20.0));
                dl.push(RenderCommand::PopBlendGroup);
            }
            mask = Some(SoftMask {
                kind: SoftMaskKind::Alpha,
                commands: Arc::new(dl),
                offset: (0.0, 0.0),
                backdrop_luma: 0.0,
                transfer: None,
            });
        }
        let mut mask = mask.unwrap();
        let mut r = CpuRenderer::new();
        r.begin_page(&PageRenderInfo {
            page_rect: rect,
            scale: 1.0,
            background: Color::white(),
        })
        .unwrap();
        let mut cache = MaskBoundsCache::new();
        let cmds = [
            group_cmd(BlendMode::Normal, true, 1.0, Some(mask.clone())),
            solid_rect(Color::white(), 10.0, 10.0, 20.0, 20.0),
            RenderCommand::PopBlendGroup,
        ];
        let bounds = r
            .scoped_commands_bounds(&cmds, 100, 100, &mut cache)
            .unwrap();
        assert!(!bounds.is_empty() && bounds.area() < 100 * 100);
        assert_eq!(cache.len(), 5);
        let mut depths = HashMap::new();
        assert_eq!(
            r.mask_group_depth(&mask.commands, 5, 0, &mut depths),
            Some(5)
        );
        assert_eq!(depths.len(), 5);
        assert_eq!(r.mask_group_depth(&mask.commands, 4, 0, &mut depths), None);
        // At a different depth the same list reaches the scan limit.
        assert!(r.soft_mask_needs_parent_bounds(&mask, 4, &mut cache));
        assert!(!r.soft_mask_needs_parent_bounds(&mask, 0, &mut cache));
        mask.offset = (1.0, 0.0);
        assert!(r.soft_mask_needs_parent_bounds(&mask, 0, &mut cache));
    }

    #[test]
    fn soft_mask_bounds_walk_honors_the_page_deadline() {
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 10.0, 10.0));
        dl.push(solid_rect(Color::white(), 0.0, 0.0, 10.0, 10.0));
        let mask = SoftMask {
            kind: SoftMaskKind::Alpha,
            commands: Arc::new(dl),
            offset: (0.0, 0.0),
            backdrop_luma: 0.0,
            transfer: None,
        };
        let mut r = CpuRenderer::new();
        r.deadline = Some(zpdf_core::time::Instant::now());
        let mut cache = MaskBoundsCache::new();
        assert!(r.soft_mask_needs_parent_bounds(&mask, 0, &mut cache));
        assert!(r.over_budget);
        assert!(cache.is_empty());
        let mut r = CpuRenderer::new();
        r.deadline = Some(zpdf_core::time::Instant::now());
        let mut depths = HashMap::new();
        assert_eq!(r.mask_group_depth(&mask.commands, 5, 0, &mut depths), None);
        assert!(r.over_budget);
        assert!(depths.is_empty());
    }

    #[test]
    fn nested_shifted_soft_mask_preserves_source_pixels_outside_parent_crop() {
        let mut mask_dl = DisplayList::new(Rect::new(0.0, 0.0, 200.0, 100.0));
        mask_dl.push(solid_rect(
            Color::rgba(1.0, 1.0, 1.0, 1.0),
            10.0,
            20.0,
            20.0,
            80.0,
        ));
        let shifted_mask = SoftMask {
            kind: SoftMaskKind::Alpha,
            commands: Arc::new(mask_dl),
            offset: (30.0, 0.0),
            backdrop_luma: 0.0,
            transfer: None,
        };

        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 200.0, 100.0));
        dl.push(solid_rect(Color::white(), 0.0, 0.0, 200.0, 100.0));
        dl.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Multiply,
            isolated: true,
            knockout: false,
            bounds: Rect::new(0.0, 0.0, 200.0, 100.0),
            alpha: 1.0,
            mask: None,
        });
        dl.push(group_cmd(BlendMode::Normal, true, 1.0, Some(shifted_mask)));
        dl.push(solid_rect(
            Color::rgb(1.0, 0.0, 0.0),
            40.0,
            20.0,
            50.0,
            80.0,
        ));
        dl.push(RenderCommand::PopBlendGroup);
        dl.push(RenderCommand::PopBlendGroup);

        let (opt, _, _) = render_optimized_with_metrics(&dl, 1.0, None, None);
        let (ref_page, _) = render_unoptimized_reference(&dl, 1.0, None, None);
        assert_eq!(max_channel_diff(&opt, &ref_page), 0);
        assert_eq!(px(&opt, 45, 50), [255, 0, 0, 255]);
    }

    #[test]
    fn scoped_group_image_bounds_preserve_large_origin_footprint() {
        let mut images = ImageCache::new();
        let img_id = images.insert(DecodedImage {
            width: 1,
            height: 1,
            data: vec![255, 0, 0, 255],
            has_alpha: false,
            is_image_mask: false,
            premultiplied: false,
        });

        let x0 = 1_000_000_000.0_f64;
        let mut dl = DisplayList::new(Rect::new(x0, 0.0, x0 + 200.0, 100.0));
        dl.push(solid_rect(Color::white(), x0, 0.0, x0 + 200.0, 100.0));
        dl.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Multiply,
            isolated: true,
            knockout: false,
            bounds: Rect::new(x0, 0.0, x0 + 200.0, 100.0),
            alpha: 1.0,
            mask: None,
        });
        dl.push(RenderCommand::DrawImage(ImageDraw {
            image_id: img_id,
            transform: Matrix::new(16.0, 0.0, 0.0, 16.0, x0 + 128.0, 40.0),
            alpha: 1.0,
            is_image_mask: false,
            interpolate: false,
        }));
        dl.push(RenderCommand::PopBlendGroup);

        let (opt, _, _) = render_optimized_with_metrics(&dl, 1.0, None, Some(&images));
        let (ref_page, _) = render_unoptimized_reference(&dl, 1.0, None, Some(&images));
        assert_eq!(max_channel_diff(&opt, &ref_page), 0);
        assert_eq!(px(&opt, 140, 52), [255, 0, 0, 255]);
    }

    #[test]
    fn identical_sibling_crops_reuse_soft_mask_planes_at_every_level() {
        let rect = Rect::new(0.0, 0.0, 32.0, 32.0);
        let mut list = DisplayList::new(rect);
        list.push(solid_rect(Color::white(), 14.0, 14.0, 18.0, 18.0));
        // Check the one-level case first so a cache regression fails before
        // expanding a five-level graph with 50^5 paths to the leaf.
        for level in 1..=5 {
            let mask = SoftMask {
                kind: SoftMaskKind::Alpha,
                commands: Arc::new(list),
                offset: (0.0, 0.0),
                backdrop_luma: 0.0,
                transfer: None,
            };
            list = DisplayList::new(rect);
            let edge = 14.0 - 2.0 * f64::from(level);
            for _ in 0..50 {
                list.push(group_cmd(BlendMode::Multiply, true, 1.0, None));
                list.push(group_cmd(BlendMode::Normal, true, 1.0, Some(mask.clone())));
                list.push(solid_rect(
                    Color::rgb(1.0, 0.0, 0.0),
                    edge,
                    edge,
                    32.0 - edge,
                    32.0 - edge,
                ));
                list.push(RenderCommand::PopBlendGroup);
                list.push(RenderCommand::PopBlendGroup);
            }
            let mut r = CpuRenderer::new()
                .with_stage_timing(true)
                .with_render_budget(None);
            let page = r.render_display_list(&list, 1.0).unwrap();
            assert_eq!(
                r.stage_stats().unwrap().soft_mask_planes,
                1,
                "level {level}"
            );
            assert_eq!(px(&page, 16, 16), [255, 0, 0, 255]);
            assert_eq!(px(&page, 13, 16), [255; 4]);
            assert!(r.peak_blend_surface_bytes < page.data.len() as u64 * 3);
        }
    }

    #[test]
    fn different_sibling_crops_share_one_mask_plane_per_level() {
        let rect = Rect::new(0.0, 0.0, 128.0, 128.0);
        let mut list = DisplayList::new(rect);
        list.push(solid_rect(Color::white(), 0.0, 0.0, 12.0, 128.0));
        // Grow outwards, checking reuse before attempting the next level.
        // Without it, the fifth level would reach the leaf 16^5 times.
        for level in 1..=5 {
            let mask = SoftMask {
                kind: SoftMaskKind::Alpha,
                commands: Arc::new(list),
                offset: (0.0, 0.0),
                backdrop_luma: 0.0,
                transfer: None,
            };
            list = DisplayList::new(rect);
            for width in 20 * level..20 * level + 16 {
                list.push(group_cmd(BlendMode::Multiply, true, 1.0, None));
                list.push(group_cmd(BlendMode::Normal, true, 1.0, Some(mask.clone())));
                list.push(solid_rect(
                    Color::rgb(1.0, 0.0, 0.0),
                    0.0,
                    0.0,
                    f64::from(width),
                    128.0,
                ));
                list.push(RenderCommand::PopBlendGroup);
                list.push(RenderCommand::PopBlendGroup);
            }
            let mut r = CpuRenderer::new()
                .with_stage_timing(true)
                .with_render_budget(None);
            let page = r.render_display_list(&list, 1.0).unwrap();
            assert_eq!(
                r.stage_stats().unwrap().soft_mask_planes,
                1,
                "level {level}"
            );
            assert_eq!(px(&page, 11, 64), [255, 0, 0, 255]);
            assert_eq!(px(&page, 12, 64), [255; 4]);
            // The masked paints themselves can still use smaller surfaces.
            assert!(r.peak_blend_surface_bytes < page.data.len() as u64 * 3);
        }
    }

    #[test]
    fn shared_mask_planes_ignore_unused_depth_headroom() {
        assert_shared_mask_planes(Paint::Solid(Color::white()));
    }

    #[test]
    fn shared_mask_planes_reuse_simple_tiles_at_different_depths() {
        let bbox = Rect::new(0.0, 0.0, 16.0, 16.0);
        let mut cell = DisplayList::new(bbox);
        cell.push(solid_rect(Color::rgb(0.2, 0.4, 0.8), 0.0, 0.0, 16.0, 16.0));
        assert_shared_mask_planes(mask_tile(cell));
    }

    fn mask_tile(cell: DisplayList) -> Paint {
        Paint::Tiling(Arc::new(TilingPattern {
            bbox: cell.page_rect,
            commands: Arc::new(cell),
            x_step: 16.0,
            y_step: 16.0,
            matrix: zpdf_core::Matrix::identity(),
            tiling_type: 1,
        }))
    }

    #[test]
    fn mask_depth_counts_tile_groups_and_restricts_backdrop_replay() {
        let rect = Rect::new(0.0, 0.0, 16.0, 16.0);
        let tiled = |mode| {
            let mut cell = DisplayList::new(rect);
            cell.push(group_cmd(mode, true, 0.5, None));
            cell.push(solid_rect(Color::white(), 0.0, 0.0, 16.0, 16.0));
            cell.push(RenderCommand::PopBlendGroup);
            let mut mask = DisplayList::new(rect);
            mask.push(group_cmd(BlendMode::Normal, true, 1.0, None));
            mask.push(RenderCommand::FillPath {
                path: rect_path(0.0, 0.0, 16.0, 16.0),
                rule: FillRule::NonZero,
                paint: mask_tile(cell),
                alpha: 1.0,
                overprint: None,
            });
            mask.push(RenderCommand::PopBlendGroup);
            mask
        };
        let mut r = CpuRenderer::new();
        let normal = tiled(BlendMode::Normal);
        assert_eq!(r.mask_group_depth(&normal, 1, 0, &mut HashMap::new()), None);
        assert_eq!(
            r.mask_group_depth(&normal, 2, 0, &mut HashMap::new()),
            Some(2)
        );
        assert_eq!(
            r.mask_group_depth(&normal, 2, MAX_TILING_DEPTH, &mut HashMap::new()),
            None
        );
        let multiply = tiled(BlendMode::Multiply);
        assert_eq!(
            r.mask_group_depth(&multiply, 2, 0, &mut HashMap::new()),
            None
        );
    }

    fn assert_shared_mask_planes(leaf: Paint) {
        let rect = Rect::new(0.0, 0.0, 32.0, 32.0);
        let mut list = DisplayList::new(rect);
        list.push(RenderCommand::FillPath {
            path: rect_path(0.0, 0.0, 16.0, 32.0),
            rule: FillRule::NonZero,
            paint: leaf,
            alpha: 1.0,
            overprint: None,
        });
        for level in 1..=5 {
            let mask = SoftMask {
                kind: SoftMaskKind::Alpha,
                commands: Arc::new(list),
                offset: (0.0, 0.0),
                backdrop_luma: 0.0,
                transfer: None,
            };
            list = DisplayList::new(rect);
            for wrappers in 0..=2 {
                for _ in 0..wrappers {
                    list.push(group_cmd(BlendMode::Normal, false, 1.0, None));
                }
                list.push(group_cmd(BlendMode::Normal, true, 1.0, Some(mask.clone())));
                list.push(solid_rect(Color::rgb(1.0, 0.0, 0.0), 0.0, 0.0, 32.0, 32.0));
                for _ in 0..=wrappers {
                    list.push(RenderCommand::PopBlendGroup);
                }
            }
            let mut r = CpuRenderer::new()
                .with_stage_timing(true)
                .with_render_budget(None);
            // The deepest path uses exactly three groups per level.
            r.max_blend_group_depth = level * 3;
            let page = r.render_display_list(&list, 1.0).unwrap();
            assert_eq!(
                r.stage_stats().unwrap().soft_mask_planes,
                1,
                "level {level}"
            );
            assert_eq!(px(&page, 15, 16), [255, 0, 0, 255]);
            assert_eq!(px(&page, 16, 16), [255; 4]);
        }
    }

    #[test]
    fn cropped_mask_planes_match_origin_size_and_logical_depth() {
        let rect = Rect::new(0.0, 0.0, 16.0, 16.0);
        let mut commands = DisplayList::new(rect);
        commands.push(group_cmd(BlendMode::Normal, true, 0.5, None));
        commands.push(solid_rect(Color::white(), 0.0, 0.0, 8.0, 16.0));
        commands.push(RenderCommand::PopBlendGroup);
        let mask = SoftMask {
            kind: SoftMaskKind::Alpha,
            commands: Arc::new(commands),
            offset: (0.0, 0.0),
            backdrop_luma: 0.0,
            transfer: None,
        };
        let mut r = CpuRenderer::new();
        r.max_blend_group_depth = 3;
        r.begin_page(&PageRenderInfo {
            page_rect: rect,
            scale: 1.0,
            background: Color::white(),
        })
        .unwrap();
        let sample = |r: &mut CpuRenderer<'_>, x0, w, h| {
            let region = PaintedBounds {
                x0,
                x1: x0 + w,
                y0: 0,
                y1: h,
            };
            r.push_blend_group_scoped(BlendMode::Multiply, true, false, 1.0, None, Some(region));
            let plane = r.soft_mask_plane(&mask).unwrap();
            r.pop_blend_group();
            plane
        };
        let left = sample(&mut r, 0, 4, 4);
        assert_eq!(left[0], 128);
        let first_bytes = r.soft_mask_cache_bytes;
        assert!(Arc::ptr_eq(&left, &sample(&mut r, 0, 4, 4)));
        assert_eq!(r.soft_mask_cache_bytes, first_bytes);
        assert_eq!(sample(&mut r, 8, 4, 4)[0], 0);
        assert_eq!(sample(&mut r, 0, 4, 5).len(), 20);
        // A passthrough wrapper changes the depth limit in the mask without
        // changing the device window. The inner 0.5 group now passes through.
        r.push_blend_group(BlendMode::Normal, false, false, 1.0, None);
        let limited = sample(&mut r, 0, 4, 4);
        assert_eq!(limited[0], 255);
        assert!(Arc::ptr_eq(&limited, &sample(&mut r, 0, 4, 4)));
        r.pop_blend_group();
        assert!(Arc::ptr_eq(&left, &sample(&mut r, 0, 4, 4)));
        assert_eq!(r.soft_mask_cache_bytes, first_bytes + 16 + 20 + 16);
        r.max_soft_mask_cache_bytes = first_bytes;
        assert_eq!(sample(&mut r, 4, 4, 4)[0], 128);
        assert_eq!(r.soft_mask_cache_bytes, first_bytes);
        assert_eq!(r.soft_mask_planes.len(), 1);
    }

    #[test]
    fn idle_crop_masks_yield_to_a_larger_parent_clip() {
        let mut r = CpuRenderer::new();
        r.clip_mask_bytes = MAX_CLIP_MASK_BYTES - 100;
        let small = r.take_mask(8, 8).unwrap();
        r.recycle_mask(small, None);
        let parent = r.take_mask(10, 10).unwrap();
        assert_eq!(parent.data().len(), 100);
        assert_eq!(r.clip_mask_bytes, MAX_CLIP_MASK_BYTES);
        assert_eq!(r.mask_pool.iter().count(), 0);
        assert!(r.take_mask(1, 1).is_none());
    }

    #[test]
    fn group_opacity_keeps_each_intermediate_byte() {
        for isolated in [false, true] {
            let mut list = DisplayList::new(Rect::new(0.0, 0.0, 24.0, 24.0));
            list.push(group_cmd(BlendMode::Normal, true, 1.0, None));
            for _ in 0..100 {
                list.push(group_cmd(BlendMode::Normal, isolated, 0.75, None));
                list.push(solid_rect(
                    Color::rgba(0.0, 0.0, 0.0, 0.002),
                    4.0,
                    4.0,
                    20.0,
                    20.0,
                ));
                list.push(RenderCommand::PopBlendGroup);
            }
            list.push(RenderCommand::PopBlendGroup);
            let (reference, _) = render_unoptimized_reference(&list, 1.0, None, None);
            let opt = render(&list, 1.0);
            if !isolated {
                assert_eq!(px(&reference, 12, 12), [155, 155, 155, 255]);
            }
            assert_eq!(max_channel_diff(&opt, &reference), 0, "isolated={isolated}");
        }

        // Applying 0.5 at every pop retains a nonzero byte even when the
        // floating-point product of the enclosing opacities rounds to zero.
        let mut nested = DisplayList::new(Rect::new(0.0, 0.0, 24.0, 24.0));
        for _ in 0..10 {
            nested.push(group_cmd(BlendMode::Normal, true, 0.5, None));
        }
        nested.push(solid_rect(Color::rgb(0.0, 0.0, 0.0), 4.0, 4.0, 20.0, 20.0));
        for _ in 0..10 {
            nested.push(RenderCommand::PopBlendGroup);
        }
        let (reference, _) = render_unoptimized_reference(&nested, 1.0, None, None);
        assert_eq!(max_channel_diff(&render(&nested, 1.0), &reference), 0);
    }

    #[test]
    fn type3_glyph_clips_keep_the_parent_mask_budget() {
        let (fonts, id) = type3_image_fonts(b"0 0 500 1000 re W n 0 0 1000 1000 re f");
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        dl.push(RenderCommand::PushClip {
            path: rect_path(0.0, 0.0, 75.0, 100.0),
            rule: FillRule::NonZero,
        });
        dl.push(group_cmd(BlendMode::Multiply, true, 1.0, None));
        dl.push(type3_run(id, 1, Matrix::new(5.0, 0.0, 0.0, 5.0, 5.0, 20.0)));
        dl.push(RenderCommand::PopBlendGroup);
        dl.push(RenderCommand::PopClip);
        let run = |direct| {
            let mut r = CpuRenderer::new().with_fonts(&fonts);
            r.direct_blend_replay = direct;
            r.begin_page(&PageRenderInfo {
                page_rect: dl.page_rect,
                scale: 1.0,
                background: Color::white(),
            })
            .unwrap();
            r.clip_mask_bytes = MAX_CLIP_MASK_BYTES - 2 * 100 * 100;
            r.execute_commands(&dl.commands).unwrap();
            r.end_page().unwrap()
        };
        let reference = run(true);
        assert_eq!(px(&reference, 15, 50), [0, 0, 0, 255]);
        assert_eq!(px(&reference, 50, 50), [255; 4]);
        assert_eq!(max_channel_diff(&run(false), &reference), 0);
    }

    #[test]
    fn sibling_crops_reuse_cleared_masks_without_exhausting_clip_work() {
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 32.0, 32.0));
        for _ in 0..10 {
            dl.push(group_cmd(BlendMode::Multiply, true, 1.0, None));
            dl.push(RenderCommand::PushClip {
                path: rect_path(2.0, 2.0, 4.0, 4.0),
                rule: FillRule::NonZero,
            });
            dl.push(RenderCommand::PopClip);
            dl.push(solid_rect(Color::white(), 2.0, 2.0, 16.0, 16.0));
            dl.push(RenderCommand::PopBlendGroup);
        }
        dl.push(RenderCommand::PushClip {
            path: rect_path(0.0, 0.0, 8.0, 32.0),
            rule: FillRule::NonZero,
        });
        dl.push(solid_rect(Color::rgb(1.0, 0.0, 0.0), 0.0, 0.0, 32.0, 32.0));
        dl.push(RenderCommand::PopClip);

        let mut r = CpuRenderer::new().with_render_budget(None);
        r.begin_page(&PageRenderInfo {
            page_rect: dl.page_rect,
            scale: 1.0,
            background: Color::white(),
        })
        .unwrap();
        let initial = MAX_CLIP_PIXEL_WORK - 10 * 16 * 16;
        r.clip_pixel_spent = initial;
        r.execute_commands(&dl.commands).unwrap();
        assert!(r.clip_pixel_spent - initial < 2 * 32 * 32);
        assert_eq!(r.clip_mask_bytes, 16 * 16 + 32 * 32);
        let page = r.end_page().unwrap();
        assert_eq!(px(&page, 4, 16), [255, 0, 0, 255]);
        assert_eq!(px(&page, 16, 16), [255; 4]);
    }

    #[test]
    fn different_sibling_crops_leave_clip_work_for_a_later_page_fill() {
        let rect = Rect::new(0.0, 0.0, 128.0, 128.0);
        let clip = |x0, x1| RenderCommand::PushClip {
            path: rect_path(x0, 0.0, x1, 128.0),
            rule: FillRule::NonZero,
        };
        for (min_width, mask_width) in [(111, 128), (16, 32)] {
            let mut list = DisplayList::new(rect);
            for width in min_width..min_width + 16 {
                list.push(group_cmd(BlendMode::Multiply, true, 1.0, None));
                list.push(clip(128.0 - f64::from(width), 128.0));
                list.push(solid_rect(
                    Color::rgb(0.0, 0.0, 1.0),
                    0.0,
                    0.0,
                    128.0,
                    128.0,
                ));
                list.push(RenderCommand::PopClip);
                list.push(RenderCommand::PopBlendGroup);
            }
            let split = list.commands.len();
            list.push(clip(0.0, 32.0));
            list.push(solid_rect(
                Color::rgb(1.0, 0.0, 0.0),
                0.0,
                0.0,
                128.0,
                128.0,
            ));
            list.push(RenderCommand::PopClip);
            let mut r = CpuRenderer::new().with_render_budget(None);
            r.begin_page(&PageRenderInfo {
                page_rect: rect,
                scale: 1.0,
                background: Color::white(),
            })
            .unwrap();
            // Leave room for 16 clip extents, one mask and a final clip.
            r.clip_pixel_spent = MAX_CLIP_PIXEL_WORK - 18 * 128 * 128;
            r.execute_commands(&list.commands[..split]).unwrap();
            let pooled = r.clip_mask_bytes;
            r.execute_commands(&list.commands[split..]).unwrap();
            let page = r.end_page().unwrap();
            let (reference, _) = render_unoptimized_reference(&list, 1.0, None, None);
            assert_eq!(px(&page, 16, 64), [255, 0, 0, 255]);
            assert_eq!(px(&page, 127, 64), [0, 0, 255, 255]);
            assert_eq!(max_channel_diff(&page, &reference), 0);
            assert_eq!(pooled, mask_width * 128);
        }
    }

    #[test]
    fn slicing_an_outer_mask_leaves_room_for_inner_clips() {
        for inner_depth in [1, 2] {
            // As on an 8000 x 8000 page, the parent masks fit exactly, but
            // parking one and keeping a 75% slice displaces the last clip.
            let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
            let clip = |width| RenderCommand::PushClip {
                path: rect_path(0.0, 0.0, width, 100.0),
                rule: FillRule::NonZero,
            };
            dl.push(clip(75.0));
            dl.push(group_cmd(BlendMode::Multiply, true, 1.0, None));
            for _ in 1..inner_depth {
                dl.push(clip(100.0));
            }
            dl.push(clip(25.0));
            dl.push(solid_rect(
                Color::rgb(1.0, 0.0, 0.0),
                0.0,
                0.0,
                100.0,
                100.0,
            ));
            for _ in 0..inner_depth {
                dl.push(RenderCommand::PopClip);
            }
            dl.push(RenderCommand::PopBlendGroup);
            dl.push(RenderCommand::PopClip);

            let initial = MAX_CLIP_MASK_BYTES - (1 + inner_depth) * 100 * 100;
            let reference = render_with_clip_budget(&dl, 1.0, initial, 0);
            let mut r = CpuRenderer::new();
            r.begin_page(&PageRenderInfo {
                page_rect: dl.page_rect,
                scale: 1.0,
                background: Color::white(),
            })
            .unwrap();
            r.clip_mask_bytes = initial;
            r.execute_commands(&dl.commands).unwrap();
            let opt = r.end_page().unwrap();
            assert_eq!(px(&opt, 10, 50), [255, 0, 0, 255]);
            assert_eq!(px(&opt, 50, 50), [255; 4]);
            assert_eq!(max_channel_diff(&opt, &reference), 0);
        }
    }

    #[test]
    fn nested_stroke_clip_bounds_include_all_live_group_surfaces() {
        // The page, two Multiply surfaces and a stroke scratch need four
        // RGBA rasters. Check the real sizes without allocating those rasters.
        for size in [6000_u32, 4096] {
            let mut r = CpuRenderer::new();
            r.rect_y1 = size as f32;
            r.blend_surface_bytes = u64::from(size).pow(2) * 4;
            let side = f64::from(size);
            let cmds = [
                group_cmd(BlendMode::Multiply, true, 1.0, None),
                // With the edge pixel included, this fits a half-width crop.
                solid_rect(Color::white(), 0.0, 0.0, side / 2.0 - 1.0, side),
                RenderCommand::PushClipStroke {
                    path: line_path(10.0, 0.0, 10.0, side),
                    style: StrokeStyle::default(),
                },
                solid_rect(Color::white(), 0.0, 0.0, side, side),
                RenderCommand::PopClip,
                RenderCommand::PopBlendGroup,
            ];
            let bounds = r
                .scoped_commands_bounds(&cmds, size, size, &mut MaskBoundsCache::new())
                .unwrap();
            if size == 6000 {
                assert_eq!(bounds, PaintedBounds::whole(size, size));
            } else {
                assert_eq!(bounds.x1, size / 2, "scratch fits at the smaller size");
            }
        }
    }

    #[test]
    fn near_full_group_crops_do_not_accumulate_in_the_surface_pool() {
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 128.0, 128.0));
        for width in 122..=126 {
            dl.push(group_cmd(BlendMode::Multiply, true, 1.0, None));
            dl.push(solid_rect(
                Color::rgb(0.9, 0.7, 0.8),
                0.0,
                0.0,
                width as f64,
                128.0,
            ));
            dl.push(RenderCommand::PopBlendGroup);
        }
        let (opt, _, peak) = render_optimized_with_metrics(&dl, 1.0, None, None);
        let (reference, ref_peak) = render_unoptimized_reference(&dl, 1.0, None, None);
        assert_eq!(max_channel_diff(&opt, &reference), 0);
        assert_eq!(ref_peak, 2 * opt.data.len() as u64);
        assert!(
            peak <= ref_peak,
            "peak {peak} exceeded page + scratch {ref_peak}"
        );
    }

    #[test]
    fn scoped_group_does_not_cull_against_budget_skipped_inner_clip() {
        // 1. Direct planner test on a 4096×4096 raster (16 MiB per clip mask,
        //    so 8 nested masks fit in MAX_CLIP_MASK_BYTES = 128 MiB and a 9th
        //    cannot be guaranteed). Starting from an empty mask cache, the 9th
        //    disjoint clip must NOT cull the fill from `scoped_commands_bounds`.
        let mut r = CpuRenderer::new();
        r.scale = 1.0;
        r.scale_y = 1.0;
        r.rect_x0 = 0.0;
        r.rect_y0 = 0.0;
        r.rect_y1 = 4096.0;

        let mut cmds = Vec::new();
        for _ in 0..8 {
            cmds.push(RenderCommand::PushClip {
                path: rect_path(0.0, 0.0, 4096.0, 4096.0),
                rule: FillRule::NonZero,
            });
        }
        // 9th clip is disjoint from the fill at (1000..1100, 1000..1100).
        cmds.push(RenderCommand::PushClip {
            path: rect_path(0.0, 0.0, 100.0, 100.0),
            rule: FillRule::NonZero,
        });
        cmds.push(solid_rect(
            Color::rgb(1.0, 0.0, 0.0),
            1000.0,
            1000.0,
            1100.0,
            1100.0,
        ));
        for _ in 0..9 {
            cmds.push(RenderCommand::PopClip);
        }

        let bounds = r
            .scoped_commands_bounds(&cmds, 4096, 4096, &mut MaskBoundsCache::new())
            .expect("balanced clips");
        assert!(
            !bounds.is_empty(),
            "9th clip exceeding MAX_CLIP_MASK_BYTES must not cull the fill"
        );
        assert!(bounds.x0 <= 1000 && bounds.x1 >= 1100);

        // 2. Full render parity when a full-page group exhausts clip budget on
        //    the second inner clip.
        let mut dl = DisplayList::new(Rect::new(0.0, 0.0, 100.0, 100.0));
        dl.push(solid_rect(Color::white(), 0.0, 0.0, 100.0, 100.0));
        dl.push(RenderCommand::PushBlendGroup {
            blend_mode: BlendMode::Multiply,
            isolated: true,
            knockout: false,
            bounds: Rect::new(0.0, 0.0, 100.0, 100.0),
            alpha: 1.0,
            mask: None,
        });
        dl.push(RenderCommand::PushClip {
            path: rect_path(0.0, 0.0, 100.0, 100.0),
            rule: FillRule::NonZero,
        });
        dl.push(RenderCommand::PushClip {
            path: rect_path(0.0, 0.0, 10.0, 10.0),
            rule: FillRule::NonZero,
        });
        dl.push(solid_rect(
            Color::rgb(1.0, 0.0, 0.0),
            0.0,
            0.0,
            100.0,
            100.0,
        ));
        dl.push(RenderCommand::PopClip);
        dl.push(RenderCommand::PopClip);
        dl.push(RenderCommand::PopBlendGroup);

        let mask_bytes = 100u64 * 100u64;
        let starting_bytes = MAX_CLIP_MASK_BYTES - mask_bytes;

        let mut opt_r = CpuRenderer::new();
        opt_r
            .begin_page(&PageRenderInfo {
                page_rect: dl.page_rect,
                scale: 1.0,
                background: Color::white(),
            })
            .unwrap();
        opt_r.clip_mask_bytes = starting_bytes;
        opt_r.execute_commands(&dl.commands).unwrap();
        let opt = opt_r.end_page().unwrap();

        let mut ref_r = CpuRenderer::new();
        ref_r
            .begin_page(&PageRenderInfo {
                page_rect: dl.page_rect,
                scale: 1.0,
                background: Color::white(),
            })
            .unwrap();
        ref_r.clip_mask_bytes = starting_bytes;
        for cmd in &dl.commands {
            ref_r.execute(cmd).unwrap();
        }
        let ref_page = ref_r.end_page().unwrap();

        assert_eq!(max_channel_diff(&opt, &ref_page), 0);
        assert_eq!(px(&opt, 65, 35), [255, 0, 0, 255]);
    }
}
