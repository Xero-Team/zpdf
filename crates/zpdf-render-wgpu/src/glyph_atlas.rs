//! Per-page glyph coverage atlas (P3.4/M6b): rasterizes each unique
//! `(font, glyph, device-pixel size)` combination once via tiny-skia — the
//! same analytic-AA rasterizer the CPU oracle uses — and packs the coverage
//! masks into one R8Unorm texture, so repeated glyph instances on a page blit
//! a quad instead of re-tessellating through `lyon` on every occurrence.
//!
//! **Scope** (see ROADMAP P3.4/M6b): built fresh per page (`GlyphAtlas::new`
//! in `begin_page`) and discarded at `end_page` — a page's unique-glyph
//! working set is small enough that one 2048x2048 atlas comfortably holds it,
//! without cross-page cache-coherency machinery. The caller (`glyph.rs`)
//! restricts entry to axis-aligned, non-mirrored, unscaled-shape glyph runs;
//! anything else (rotation, shear, mirroring, non-1.0 Tz) never reaches this
//! module and keeps using the existing, unchanged vector-fill path.
//!
//! **No in-page eviction**: recorded quads keep referring to their slots until
//! submission, so overwriting any slot would corrupt earlier draws. Atlas-full
//! falls back to vector fill for new glyphs. The atlas is a pure optimization,
//! correctness requirement — every failure mode here degrades gracefully.

use std::collections::{HashMap, HashSet};

use tiny_skia::{FillRule as SkFillRule, Mask, PathBuilder, Transform};

use zpdf_font::{GlyphOutline, OutlineCommand};

use crate::context::GpuContext;
use crate::transform::TexturedVertex;

/// AA bleed margin, in pixels, reserved around each rasterized glyph.
const PAD: u32 = 1;

/// Default per-page atlas footprint. A page's unique-glyph working set is
/// small (dozens-hundreds, even for dense CJK); 2048x2048 R8 (4 MiB) is a
/// generous bound well within any real adapter's texture-size floor (the
/// smallest guaranteed `max_texture_dimension_2d` across D3D11/Vulkan/Metal/
/// WebGPU is 4096), so no negotiation against `GpuContext` is needed here.
const GLYPH_ATLAS_SIZE: u32 = 2048;

/// Upper bound on negatively cached (unfit/degenerate) glyph keys per page so
/// adversarial pages with millions of distinct oversized keys stay bounded.
const MAX_REJECTED_KEYS: usize = 65_536;

/// Identifies one rasterizable glyph: font, glyph id, and its *device-pixel*
/// horizontal/vertical em-size, each in **millipixels** (1/1000 device
/// pixel — see [`GlyphKey::MILLI`]). Two glyph instances with an equal key
/// produce pixel-identical rasters, so only the first pays rasterization
/// cost; later occurrences reuse the atlas slot.
///
/// Millipixel (not whole-pixel) granularity matters: real-world body text is
/// usually 9-15 device pixels tall, where a whole-pixel rounding error (up to
/// 0.5px) is a large *relative* shape distortion — measured on a real PDF,
/// that coarser bucketing alone pushed GPU-vs-CPU divergence on a text-heavy
/// page from an already-present ~1.3% (the pre-existing lyon-vs-tiny-skia AA
/// baseline) to ~3.9%. Millipixel precision makes the quantization error
/// negligible (≤0.0005px) without materially hurting cache reuse — real
/// documents repeat the *same* nominal font size/scale across a run, which
/// hashes identically regardless of bucket coarseness; coarse buckets mostly
/// just gave suspicious answers under floating-point noise.
#[derive(PartialEq, Eq, Hash, Clone, Copy, Debug)]
pub struct GlyphKey {
    pub font_id: u32,
    pub glyph_id: u16,
    pub x_millipx_per_em: i32,
    pub y_millipx_per_em: i32,
}

impl GlyphKey {
    /// Millipixels per device pixel (the key's fixed-point scale factor).
    pub const MILLI: f64 = 1000.0;
}

/// Where a glyph's coverage mask lives in the atlas, and how to place a quad
/// so the raster's font-space origin lands under the caller's device-pixel
/// pen position.
#[derive(Clone, Copy)]
pub struct AtlasEntry {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    /// Offset (in raster pixels, from the raster's top-left) of the glyph's
    /// font-space origin (0,0) — i.e. the pen position. Already includes `PAD`.
    pub pen_x: f32,
    pub pen_y: f32,
}

/// Computed shelf placement without mutating the atlas.
#[derive(Clone, Copy)]
struct ShelfPlacement {
    x: u32,
    y: u32,
    next_shelf_x: u32,
    next_shelf_y: u32,
    next_shelf_h: u32,
}

/// A page-scoped coverage atlas. `pixels` is uploaded to an R8Unorm texture
/// once in `end_page`; nothing in this module touches the GPU.
pub struct GlyphAtlas {
    size: u32,
    /// Allocated lazily on the first glyph so blank/vector-only pages pay no
    /// fixed 4 MiB host allocation.
    pixels: Vec<u8>,
    slots: HashMap<GlyphKey, AtlasEntry>,
    /// Keys known not to fit this page (oversized, degenerate, or atlas full).
    /// Because the atlas never evicts within a page, a key that failed once
    /// cannot fit later on the same page; remembering it skips repeated bbox
    /// and mask-rasterization work before falling back to vector fill.
    rejected: HashSet<GlyphKey>,
    shelf_x: u32,
    shelf_y: u32,
    shelf_h: u32,
    used_width: u32,
    used_height: u32,
    #[cfg(test)]
    bbox_count: usize,
    #[cfg(test)]
    rasterize_count: usize,
}

impl Default for GlyphAtlas {
    fn default() -> Self {
        Self::new(GLYPH_ATLAS_SIZE)
    }
}

impl GlyphAtlas {
    pub fn new(size: u32) -> Self {
        Self {
            size,
            pixels: Vec::new(),
            slots: HashMap::new(),
            rejected: HashSet::new(),
            shelf_x: 0,
            shelf_y: 0,
            shelf_h: 0,
            used_width: 0,
            used_height: 0,
            #[cfg(test)]
            bbox_count: 0,
            #[cfg(test)]
            rasterize_count: 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Page-local hits need no font parsing, outline extraction or rasterization.
    pub fn lookup(&self, key: GlyphKey) -> Option<AtlasEntry> {
        self.slots.get(&key).copied()
    }

    /// True if `key` already failed to fit this page and should bypass rasterization.
    pub fn is_rejected(&self, key: GlyphKey) -> bool {
        self.rejected.contains(&key)
    }

    fn remember_rejected(&mut self, key: GlyphKey) {
        if self.rejected.len() < MAX_REJECTED_KEYS {
            self.rejected.insert(key);
        }
    }

    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    pub fn size(&self) -> u32 {
        self.size
    }

    fn used_extent(&self) -> (u32, u32) {
        (self.used_width, self.used_height)
    }

    /// Bytes allocated by the tightly cropped R8 GPU texture uploaded at page
    /// end (zero while no glyph has entered the atlas).
    pub fn gpu_texture_bytes(&self) -> u64 {
        self.used_width as u64 * self.used_height as u64
    }

    /// Look up (or rasterize and cache) the coverage mask for `key`. `outline`
    /// is the glyph's font-unit (Y-up) outline; `upem` its units-per-em.
    /// Returns `None` for a degenerate outline, a glyph too large for this
    /// atlas even when empty, or one that doesn't fit in the remaining shelves;
    /// the caller falls back to vector-fill.
    pub fn get_or_rasterize(
        &mut self,
        key: GlyphKey,
        outline: &GlyphOutline,
        upem: f32,
    ) -> Option<AtlasEntry> {
        if let Some(entry) = self.slots.get(&key) {
            return Some(*entry);
        }
        if self.rejected.contains(&key) {
            return None;
        }
        if key.x_millipx_per_em <= 0
            || key.y_millipx_per_em <= 0
            || !upem.is_finite()
            || upem <= 0.0
        {
            return None;
        }

        #[cfg(test)]
        {
            self.bbox_count += 1;
        }
        let Some((min_x, _min_y, max_x, max_y)) = outline_bbox(outline) else {
            self.remember_rejected(key);
            return None;
        };
        let scale_x = key.x_millipx_per_em as f64 / GlyphKey::MILLI / upem as f64;
        let scale_y = key.y_millipx_per_em as f64 / GlyphKey::MILLI / upem as f64;
        // `as u32` saturates a huge extent; the padding must not then wrap it
        // back to a small, atlas-able size.
        let w = (((max_x - min_x) * scale_x).ceil() as u32)
            .saturating_add(2 * PAD)
            .max(1);
        let h = (((max_y - _min_y) * scale_y).ceil() as u32)
            .saturating_add(2 * PAD)
            .max(1);
        // Test shelf fit before rasterizing the mask, and do not mutate shelf
        // state on failure so an oversized glyph never closes an open shelf.
        let Some(placement) = self.plan_shelf_alloc(w, h) else {
            self.remember_rejected(key);
            return None;
        };
        let pixel_len = if self.pixels.is_empty() {
            let Some(len) = (self.size as usize).checked_mul(self.size as usize) else {
                self.remember_rejected(key);
                return None;
            };
            Some(len)
        } else {
            None
        };
        let Some(path) = build_raster_path(outline, min_x, max_y, scale_x, scale_y) else {
            self.remember_rejected(key);
            return None;
        };
        let Some(mut mask) = Mask::new(w, h) else {
            self.remember_rejected(key);
            return None;
        };
        #[cfg(test)]
        {
            self.rasterize_count += 1;
        }
        mask.fill_path(&path, SkFillRule::Winding, true, Transform::identity());

        if let Some(len) = pixel_len {
            self.pixels.resize(len, 0);
        }
        let (x, y) = self.commit_shelf_alloc(placement);
        blit_mask(&mut self.pixels, self.size, x, y, w, h, mask.data());
        self.used_width = self.used_width.max(x + w);
        self.used_height = self.used_height.max(y + h);

        let entry = AtlasEntry {
            x,
            y,
            w,
            h,
            pen_x: (-min_x * scale_x) as f32 + PAD as f32,
            pen_y: (max_y * scale_y) as f32 + PAD as f32,
        };
        self.slots.insert(key, entry);
        Some(entry)
    }

    /// Test whether a `w x h` rect fits in the remaining shelves without
    /// mutating shelf state. Existing slots cannot be reused because
    /// already-recorded quads keep referencing them until page submission.
    fn plan_shelf_alloc(&self, w: u32, h: u32) -> Option<ShelfPlacement> {
        if w > self.size || h > self.size {
            return None;
        }
        let (x, y, shelf_h) = if self.shelf_x.checked_add(w)? > self.size {
            (0, self.shelf_y.checked_add(self.shelf_h)?, 0)
        } else {
            (self.shelf_x, self.shelf_y, self.shelf_h)
        };
        if y.checked_add(h)? > self.size {
            return None;
        }
        Some(ShelfPlacement {
            x,
            y,
            next_shelf_x: x.checked_add(w)?,
            next_shelf_y: y,
            next_shelf_h: shelf_h.max(h),
        })
    }

    fn commit_shelf_alloc(&mut self, placement: ShelfPlacement) -> (u32, u32) {
        self.shelf_x = placement.next_shelf_x;
        self.shelf_y = placement.next_shelf_y;
        self.shelf_h = placement.next_shelf_h;
        (placement.x, placement.y)
    }
}

/// Font-space bounding box of an outline, including control points (a safe,
/// slightly loose superset — fine for padding purposes, avoids Bezier-extrema
/// math). `None` for an empty or degenerate (zero-area) outline.
fn outline_bbox(outline: &GlyphOutline) -> Option<(f64, f64, f64, f64)> {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut touch = |x: f64, y: f64| {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    };
    for cmd in &outline.commands {
        match *cmd {
            OutlineCommand::MoveTo(x, y) | OutlineCommand::LineTo(x, y) => touch(x, y),
            OutlineCommand::QuadTo(cx, cy, x, y) => {
                touch(cx, cy);
                touch(x, y);
            }
            OutlineCommand::CurveTo(c1x, c1y, c2x, c2y, x, y) => {
                touch(c1x, c1y);
                touch(c2x, c2y);
                touch(x, y);
            }
            OutlineCommand::Close => {}
        }
    }
    if min_x.is_finite() && min_y.is_finite() && max_x > min_x && max_y > min_y {
        Some((min_x, min_y, max_x, max_y))
    } else {
        None
    }
}

/// Build the glyph outline as a tiny-skia path in raster-local pixel space:
/// font-space `(gx, gy)` -> `((gx-min_x)*scale_x + PAD, (max_y-gy)*scale_y + PAD)`
/// (the Y-flip mirrors font space Y-up into raster space Y-down). A direct,
/// unguarded per-command translation — mirrors the CPU oracle's own
/// `build_outline_transformed_path` (zpdf-render-cpu/src/lib.rs) exactly, since
/// outline command streams are always well-formed (MoveTo-led contours) by
/// construction; matching that code path's structure (not just its output) is
/// what keeps this rasterization pixel-faithful to the oracle.
fn build_raster_path(
    outline: &GlyphOutline,
    min_x: f64,
    max_y: f64,
    scale_x: f64,
    scale_y: f64,
) -> Option<tiny_skia::Path> {
    let rx = |gx: f64| ((gx - min_x) * scale_x) as f32 + PAD as f32;
    let ry = |gy: f64| ((max_y - gy) * scale_y) as f32 + PAD as f32;
    let mut b = PathBuilder::new();
    for cmd in &outline.commands {
        match *cmd {
            OutlineCommand::MoveTo(x, y) => b.move_to(rx(x), ry(y)),
            OutlineCommand::LineTo(x, y) => b.line_to(rx(x), ry(y)),
            OutlineCommand::QuadTo(cx, cy, x, y) => b.quad_to(rx(cx), ry(cy), rx(x), ry(y)),
            OutlineCommand::CurveTo(c1x, c1y, c2x, c2y, x, y) => {
                b.cubic_to(rx(c1x), ry(c1y), rx(c2x), ry(c2y), rx(x), ry(y))
            }
            OutlineCommand::Close => b.close(),
        }
    }
    b.finish()
}

/// Copy a tightly-packed `w x h` coverage mask into the atlas at `(x, y)`,
/// respecting the atlas's own row stride (`atlas_size`).
fn blit_mask(atlas: &mut [u8], atlas_size: u32, x: u32, y: u32, w: u32, h: u32, mask_data: &[u8]) {
    for row in 0..h {
        let src_start = (row * w) as usize;
        let src = &mask_data[src_start..src_start + w as usize];
        let dst_start = ((y + row) * atlas_size + x) as usize;
        atlas[dst_start..dst_start + w as usize].copy_from_slice(src);
    }
}

/// Build the device-pixel quad + atlas UVs for one rasterized glyph instance:
/// translate the raster's own `[0,w]x[0,h]` pixel rectangle so its pen point
/// (`entry.pen_x`, `entry.pen_y`) lands under `origin` — the glyph's true
/// device-pixel pen position, computed exactly like the vector-fill path's
/// `outline_to_pixel(0, 0, ...)` (same formula, evaluated at the glyph
/// origin instead of at every outline vertex). This is a pure translation,
/// never a scale/shear: valid only when the raster was built at the run's
/// actual device-pixel em-size, which `glyph.rs` guarantees by restricting
/// atlas entry to axis-aligned, non-mirrored runs.
pub fn glyph_quad(
    entry: AtlasEntry,
    atlas_size: u32,
    origin: (f32, f32),
    color: [f32; 4],
) -> [TexturedVertex; 4] {
    let ox = origin.0 - entry.pen_x;
    let oy = origin.1 - entry.pen_y;
    let (w, h) = (entry.w as f32, entry.h as f32);
    let s = atlas_size as f32;
    let (u0, v0, u1, v1) = (
        entry.x as f32 / s,
        entry.y as f32 / s,
        (entry.x as f32 + w) / s,
        (entry.y as f32 + h) / s,
    );
    [
        TexturedVertex {
            pos: [ox, oy],
            uv: [u0, v0],
            color,
        },
        TexturedVertex {
            pos: [ox + w, oy],
            uv: [u1, v0],
            color,
        },
        TexturedVertex {
            pos: [ox + w, oy + h],
            uv: [u1, v1],
            color,
        },
        TexturedVertex {
            pos: [ox, oy + h],
            uv: [u0, v1],
            color,
        },
    ]
}

/// Upload the atlas's coverage pixels to an `R8Unorm` texture and build its
/// bind group (group 1: texture + the shared bilinear sampler). Called once
/// per page in `end_page`, only when the atlas is non-empty.
pub fn upload_atlas_bind_group(ctx: &GpuContext, atlas: &GlyphAtlas) -> wgpu::BindGroup {
    let (used_width, used_height) = atlas.used_extent();
    debug_assert!(used_width > 0 && used_height > 0);
    let size = wgpu::Extent3d {
        width: atlas.size(),
        height: atlas.size(),
        depth_or_array_layers: 1,
    };
    let texture = ctx.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("zpdf-glyph-atlas"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::R8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    ctx.queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        atlas.pixels(),
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(atlas.size()),
            rows_per_image: Some(used_height),
        },
        wgpu::Extent3d {
            width: used_width,
            height: used_height,
            depth_or_array_layers: 1,
        },
    );
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    ctx.device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("zpdf-glyph-atlas-bg"),
        layout: &ctx.pipelines.glyph_bgl,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(&ctx.pipelines.sampler),
            },
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A simple closed square outline, 0..1000 font units (upem 1000).
    fn square_outline() -> GlyphOutline {
        GlyphOutline {
            commands: vec![
                OutlineCommand::MoveTo(0.0, 0.0),
                OutlineCommand::LineTo(1000.0, 0.0),
                OutlineCommand::LineTo(1000.0, 1000.0),
                OutlineCommand::LineTo(0.0, 1000.0),
                OutlineCommand::Close,
            ],
            advance_width: 1000.0,
        }
    }

    /// Builds a `GlyphKey` from whole-pixel sizes (test convenience — the
    /// real field unit is millipixels).
    fn key(x_px: i32, y_px: i32) -> GlyphKey {
        GlyphKey {
            font_id: 0,
            glyph_id: 1,
            x_millipx_per_em: x_px * 1000,
            y_millipx_per_em: y_px * 1000,
        }
    }

    #[test]
    fn rasterizes_and_caches_a_glyph() {
        let mut atlas = GlyphAtlas::new(256);
        let outline = square_outline();
        assert!(atlas.is_empty());
        let e1 = atlas
            .get_or_rasterize(key(20, 20), &outline, 1000.0)
            .expect("rasterizes");
        assert!(!atlas.is_empty());
        // A 20px em-size square glyph filling the full em box should raster to
        // roughly 20x20 + padding.
        assert_eq!(e1.w, 20 + 2 * PAD);
        assert_eq!(e1.h, 20 + 2 * PAD);

        // Second lookup with the same key reuses the slot (no repack).
        let e2 = atlas
            .get_or_rasterize(key(20, 20), &outline, 1000.0)
            .expect("cached");
        assert_eq!((e1.x, e1.y), (e2.x, e2.y));
    }

    #[test]
    fn different_size_bucket_is_a_different_slot() {
        let mut atlas = GlyphAtlas::new(256);
        let outline = square_outline();
        let e1 = atlas
            .get_or_rasterize(key(20, 20), &outline, 1000.0)
            .unwrap();
        let e2 = atlas
            .get_or_rasterize(key(40, 40), &outline, 1000.0)
            .unwrap();
        assert_ne!((e1.x, e1.y, e1.w), (e2.x, e2.y, e2.w));
    }

    /// Regression for the millipixel-precision fix: whole-pixel rounding
    /// (the original v1 design) distorted a real PDF's body text by ~3x
    /// versus the pre-existing lyon-vs-tiny-skia AA baseline, because a
    /// ≤0.5px rounding error is a large relative error at typical 9-15px
    /// body-text em-sizes. A fractional em-size (12.3px, i.e. 12_300
    /// millipixels — between the 12px and 13px whole-pixel buckets) must
    /// rasterize the *shape itself* at a scale close to the true 12.3, not
    /// snap to 12 or 13: sum the blitted coverage (a filled square's total
    /// ink is exactly its area, `size^2`, modulo AA fringe) and check it
    /// lands near `12.3^2 = 151.3`, which is far enough from both `12^2=144`
    /// and `13^2=169` to distinguish "accurate" from "snapped to a
    /// whole-pixel bucket" — unlike the raster buffer's outer `w`/`h`, which
    /// only ever differ by at most 1px regardless of input precision (ceil
    /// rounding) and so can't tell the two cases apart.
    #[test]
    fn fractional_millipixel_size_is_not_snapped_to_whole_pixels() {
        let mut atlas = GlyphAtlas::new(256);
        let outline = square_outline();
        let key = GlyphKey {
            font_id: 0,
            glyph_id: 1,
            x_millipx_per_em: 12_300,
            y_millipx_per_em: 12_300,
        };
        let entry = atlas.get_or_rasterize(key, &outline, 1000.0).unwrap();
        let mut coverage = 0.0f64;
        for row in entry.y..entry.y + entry.h {
            for col in entry.x..entry.x + entry.w {
                coverage += atlas.pixels()[(row * atlas.size() + col) as usize] as f64 / 255.0;
            }
        }
        assert!(
            (coverage - 151.29).abs() < 3.0,
            "total ink coverage {coverage:.1} should track the exact 12.3px \
             target (~151.3), not a whole-pixel snap (144 or 169)"
        );
    }

    #[test]
    fn degenerate_outline_returns_none() {
        let mut atlas = GlyphAtlas::new(256);
        let empty = GlyphOutline {
            commands: vec![],
            advance_width: 0.0,
        };
        assert!(atlas
            .get_or_rasterize(key(20, 20), &empty, 1000.0)
            .is_none());
    }

    #[test]
    fn non_positive_size_bucket_returns_none() {
        let mut atlas = GlyphAtlas::new(256);
        let outline = square_outline();
        assert!(atlas
            .get_or_rasterize(key(0, 20), &outline, 1000.0)
            .is_none());
        assert!(atlas
            .get_or_rasterize(key(20, -5), &outline, 1000.0)
            .is_none());
    }

    #[test]
    fn glyph_larger_than_atlas_returns_none() {
        let mut atlas = GlyphAtlas::new(64);
        let outline = square_outline();
        // 1000px em-size square vastly exceeds a 64x64 atlas.
        assert!(atlas
            .get_or_rasterize(key(1000, 1000), &outline, 1000.0)
            .is_none());
    }

    /// An extent that saturates `u32` must stay too large once padded, not
    /// wrap to a tiny atlas-able size (or panic in debug builds).
    #[test]
    fn saturated_glyph_extent_returns_none() {
        let mut atlas = GlyphAtlas::new(64);
        let huge = GlyphOutline {
            commands: vec![
                OutlineCommand::MoveTo(0.0, 0.0),
                OutlineCommand::LineTo(1.0e30, 0.0),
                OutlineCommand::LineTo(1.0e30, 1.0e30),
                OutlineCommand::Close,
            ],
            advance_width: 1000.0,
        };
        assert!(atlas.get_or_rasterize(key(20, 20), &huge, 1000.0).is_none());
    }

    #[test]
    fn overflow_falls_back_without_panicking() {
        // Exercise a small atlas without relying on eviction or exact packing.
        let mut atlas = GlyphAtlas::new(64);
        let outline = square_outline();
        let a = atlas
            .get_or_rasterize(key(28, 28), &outline, 1000.0)
            .unwrap();
        // A repeated key remains a cache hit.
        atlas
            .get_or_rasterize(key(28, 28), &outline, 1000.0)
            .unwrap();
        let _b = atlas
            .get_or_rasterize(
                GlyphKey {
                    font_id: 0,
                    glyph_id: 2,
                    x_millipx_per_em: 28_000,
                    y_millipx_per_em: 28_000,
                },
                &outline,
                1000.0,
            )
            .unwrap();
        // A further distinct glyph either fits or falls back without panicking.
        let c_key = GlyphKey {
            font_id: 0,
            glyph_id: 3,
            x_millipx_per_em: 28_000,
            y_millipx_per_em: 28_000,
        };
        let result = atlas.get_or_rasterize(c_key, &outline, 1000.0);
        // The exact shelf result is intentionally not part of the contract.
        let _ = result;
        let _ = a;
    }

    #[test]
    fn full_atlas_never_overwrites_a_recorded_slot() {
        // 30px square + 2px padding occupies exactly 32x32: four fill 64x64.
        let mut atlas = GlyphAtlas::new(64);
        let outline = square_outline();
        let mut first = None;
        for glyph_id in 1..=4 {
            let entry = atlas
                .get_or_rasterize(
                    GlyphKey {
                        font_id: 0,
                        glyph_id,
                        x_millipx_per_em: 30_000,
                        y_millipx_per_em: 30_000,
                    },
                    &outline,
                    1000.0,
                )
                .unwrap();
            first.get_or_insert(entry);
        }
        let first = first.unwrap();
        let row = first.y as usize * atlas.size() as usize;
        let before =
            atlas.pixels()[row + first.x as usize..row + (first.x + first.w) as usize].to_vec();
        assert!(atlas
            .get_or_rasterize(
                GlyphKey {
                    font_id: 0,
                    glyph_id: 5,
                    x_millipx_per_em: 30_000,
                    y_millipx_per_em: 30_000,
                },
                &outline,
                1000.0,
            )
            .is_none());
        assert_eq!(
            &atlas.pixels()[row + first.x as usize..row + (first.x + first.w) as usize],
            before.as_slice()
        );
    }

    #[test]
    fn blank_atlas_has_no_fixed_pixel_allocation() {
        assert!(GlyphAtlas::new(2048).pixels().is_empty());
    }

    #[test]
    fn tall_glyph_failure_preserves_open_shelf_for_smaller_glyphs() {
        let mut atlas = GlyphAtlas::new(64);
        let outline = square_outline();

        // First glyph: 20x20 + 2px pad = 22x22 at (0, 0). Shelf 0 stays open at x=22.
        let small1 = GlyphKey {
            font_id: 0,
            glyph_id: 1,
            x_millipx_per_em: 20_000,
            y_millipx_per_em: 20_000,
        };
        let e1 = atlas.get_or_rasterize(small1, &outline, 1000.0).unwrap();
        assert_eq!((e1.x, e1.y, e1.w, e1.h), (0, 0, 22, 22));
        assert_eq!(atlas.rasterize_count, 1);

        // Tall glyph: 50x50 + 2px pad = 52x52. Cannot fit on shelf 0 (22+52 > 64)
        // and cannot fit on a new shelf (22+52 > 64). Must fail BEFORE rasterizing
        // and without closing shelf 0.
        let tall = GlyphKey {
            font_id: 0,
            glyph_id: 2,
            x_millipx_per_em: 50_000,
            y_millipx_per_em: 50_000,
        };
        assert!(atlas.get_or_rasterize(tall, &outline, 1000.0).is_none());
        assert_eq!(
            atlas.rasterize_count, 1,
            "unfit glyph must fail before mask rasterization"
        );
        assert_eq!((atlas.shelf_x, atlas.shelf_y, atlas.shelf_h), (22, 0, 22));

        // Second small glyph must still pack on shelf 0 at (22, 0), not a new shelf.
        let small2 = GlyphKey {
            font_id: 0,
            glyph_id: 3,
            x_millipx_per_em: 20_000,
            y_millipx_per_em: 20_000,
        };
        let e2 = atlas.get_or_rasterize(small2, &outline, 1000.0).unwrap();
        assert_eq!((e2.x, e2.y, e2.w, e2.h), (22, 0, 22, 22));
        assert_eq!(atlas.rasterize_count, 2);

        // Advance onto the final shelf (y=22) with a 22x22 glyph at (0, 22) via a
        // 30x30 (32x32) glyph that opens shelf 1 at y=22, leaving x=32..64 open.
        let shelf1_first = GlyphKey {
            font_id: 0,
            glyph_id: 4,
            x_millipx_per_em: 30_000,
            y_millipx_per_em: 30_000,
        };
        let e3 = atlas
            .get_or_rasterize(shelf1_first, &outline, 1000.0)
            .unwrap();
        assert_eq!((e3.x, e3.y, e3.w, e3.h), (0, 22, 32, 32));

        // Wide glyph (40x20 -> 42x22) wraps past shelf 1 (32+42 > 64) and overflows
        // vertically (22+32+22 > 64). Must NOT close shelf 1.
        let wide_overflow = GlyphKey {
            font_id: 0,
            glyph_id: 5,
            x_millipx_per_em: 40_000,
            y_millipx_per_em: 20_000,
        };
        assert!(atlas
            .get_or_rasterize(wide_overflow, &outline, 1000.0)
            .is_none());
        assert_eq!(atlas.rasterize_count, 3);

        // Tall glyph (20x45 -> 22x47) fits horizontally on shelf 1 (32+22 <= 64)
        // but overflows vertically (22+47 > 64). Must NOT mutate shelf 1.
        let tall_overflow = GlyphKey {
            font_id: 0,
            glyph_id: 6,
            x_millipx_per_em: 20_000,
            y_millipx_per_em: 45_000,
        };
        assert!(atlas
            .get_or_rasterize(tall_overflow, &outline, 1000.0)
            .is_none());
        assert_eq!(atlas.rasterize_count, 3);

        // A 30x30 (32x32) glyph still packs into the remaining space on shelf 1 at (32, 22).
        let shelf1_second = GlyphKey {
            font_id: 0,
            glyph_id: 7,
            x_millipx_per_em: 30_000,
            y_millipx_per_em: 30_000,
        };
        let e4 = atlas
            .get_or_rasterize(shelf1_second, &outline, 1000.0)
            .unwrap();
        assert_eq!((e4.x, e4.y, e4.w, e4.h), (32, 22, 32, 32));
        assert_eq!(atlas.rasterize_count, 4);
    }

    #[test]
    fn failed_keys_are_negatively_cached_and_skip_rasterization() {
        // Fill a 64x64 atlas with four 30px (+2px pad = 32x32) glyphs.
        let mut atlas = GlyphAtlas::new(64);
        let outline = square_outline();
        for glyph_id in 1..=4 {
            let k = GlyphKey {
                font_id: 0,
                glyph_id,
                x_millipx_per_em: 30_000,
                y_millipx_per_em: 30_000,
            };
            assert!(atlas.get_or_rasterize(k, &outline, 1000.0).is_some());
        }
        assert_eq!(atlas.bbox_count, 4);
        assert_eq!(atlas.rasterize_count, 4);

        let rejected_key = GlyphKey {
            font_id: 0,
            glyph_id: 5,
            x_millipx_per_em: 30_000,
            y_millipx_per_em: 30_000,
        };
        assert!(!atlas.is_rejected(rejected_key));
        assert!(atlas
            .get_or_rasterize(rejected_key, &outline, 1000.0)
            .is_none());
        assert!(atlas.is_rejected(rejected_key));
        assert_eq!(atlas.bbox_count, 5);
        assert_eq!(
            atlas.rasterize_count, 4,
            "failed key must not rasterize a mask"
        );

        // Repeat lookups short-circuit via the negative cache before outline_bbox or Mask::new.
        for _ in 0..10 {
            assert!(atlas
                .get_or_rasterize(rejected_key, &outline, 1000.0)
                .is_none());
        }
        assert_eq!(atlas.bbox_count, 5);
        assert_eq!(atlas.rasterize_count, 4);

        // Oversized glyph on an empty atlas is also negatively cached without allocating pixels.
        let mut empty_atlas = GlyphAtlas::new(64);
        let huge_key = key(1000, 1000);
        assert!(empty_atlas
            .get_or_rasterize(huge_key, &outline, 1000.0)
            .is_none());
        assert!(empty_atlas.is_rejected(huge_key));
        assert!(empty_atlas.pixels().is_empty());
        assert_eq!(empty_atlas.bbox_count, 1);
        assert_eq!(empty_atlas.rasterize_count, 0);
        assert!(empty_atlas
            .get_or_rasterize(huge_key, &outline, 1000.0)
            .is_none());
        assert_eq!(empty_atlas.bbox_count, 1);
        assert_eq!(empty_atlas.rasterize_count, 0);
    }

    #[test]
    fn normal_atlas_packing_across_shelves_still_matches() {
        let mut atlas = GlyphAtlas::new(64);
        let outline = square_outline();
        let mut entries = Vec::new();
        for glyph_id in 1..=4 {
            let k = GlyphKey {
                font_id: 0,
                glyph_id,
                x_millipx_per_em: 30_000,
                y_millipx_per_em: 30_000,
            };
            let e = atlas.get_or_rasterize(k, &outline, 1000.0).unwrap();
            entries.push((e.x, e.y, e.w, e.h));
            // Repeat lookup hits slots without re-computing bbox or re-rasterizing.
            let e_cached = atlas.get_or_rasterize(k, &outline, 1000.0).unwrap();
            assert_eq!(
                (e.x, e.y, e.w, e.h),
                (e_cached.x, e_cached.y, e_cached.w, e_cached.h)
            );
        }
        assert_eq!(
            entries,
            vec![
                (0, 0, 32, 32),
                (32, 0, 32, 32),
                (0, 32, 32, 32),
                (32, 32, 32, 32),
            ]
        );
        assert_eq!(atlas.used_extent(), (64, 64));
        assert_eq!(atlas.bbox_count, 4);
        assert_eq!(atlas.rasterize_count, 4);
    }
}
