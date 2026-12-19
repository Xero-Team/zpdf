//! Axial / radial shading evaluation (ISO 32000-1 §8.7.4.5.3–4).
//!
//! A [`ShadingDef`] is built by the interpreter (which resolves the PDF
//! objects and colorspace) and holds a pre-sampled 256-entry RGB lookup of the
//! shading function over its /Domain. [`rasterize`] renders it into an RGBA
//! buffer covering a page-space rectangle, which the backends draw through the
//! ordinary image pipeline.

use zpdf_core::{Matrix, Rect};

/// Public `rasterize` callers may supply dimensions directly. Keep a single
/// shading allocation within the core page-pixel budget and reject arithmetic
/// overflow before constructing the RGBA buffer.
pub(crate) const MAX_RASTER_PIXELS: u64 = 64_000_000;

#[derive(Debug, Clone)]
pub struct ShadingDef {
    pub kind: ShadingKind,
    /// 256 RGB samples of the color function over /Domain.
    pub lut: Vec<[f32; 3]>,
    pub extend_start: bool,
    pub extend_end: bool,
    /// Maps shading space to page space (CTM for `sh`, pattern /Matrix for
    /// shading patterns).
    pub to_page: Matrix,
    /// Optional `/BBox` from the shading dictionary (ISO 32000-1 Table 78),
    /// in the shading's own coordinate space (mapped by `to_page` when
    /// painted as a temporary clipping boundary).
    pub bbox: Option<Rect>,
}

#[derive(Debug, Clone)]
pub enum ShadingKind {
    Axial {
        x0: f64,
        y0: f64,
        x1: f64,
        y1: f64,
    },
    Radial {
        x0: f64,
        y0: f64,
        r0: f64,
        x1: f64,
        y1: f64,
        r1: f64,
    },
    /// Types 4–7 (free-form/lattice Gouraud meshes, Coons/tensor patches):
    /// pre-tessellated triangles already transformed into **page space**, each
    /// vertex carrying its resolved RGB. Rasterized by Gouraud interpolation
    /// rather than the LUT path (`lut` holds the mean colour for the
    /// pattern-stroke fallback; `to_page`/`extend_*` are unused).
    Mesh {
        triangles: Vec<MeshTriangle>,
    },
}

/// A mesh-shading vertex: page-space position with resolved RGB.
#[derive(Debug, Clone, Copy)]
pub struct MeshVertex {
    pub x: f32,
    pub y: f32,
    pub rgb: [f32; 3],
}

/// A mesh-shading triangle (three Gouraud-shaded vertices).
#[derive(Debug, Clone, Copy)]
pub struct MeshTriangle {
    pub v: [MeshVertex; 3],
}

impl ShadingDef {
    /// Approximate heap bytes held: the colour LUT plus any mesh triangles.
    pub fn heap_bytes(&self) -> usize {
        let triangles = match &self.kind {
            ShadingKind::Mesh { triangles } => triangles.len(),
            _ => 0,
        };
        std::mem::size_of::<Self>()
            + self.lut.len() * std::mem::size_of::<[f32; 3]>()
            + triangles * std::mem::size_of::<MeshTriangle>()
    }

    fn transform_rect_bounds(r: Rect, m: &Matrix) -> Option<Rect> {
        let r = r.normalize();
        let corners = [
            zpdf_core::Point::new(r.x0, r.y0).transform(m),
            zpdf_core::Point::new(r.x1, r.y0).transform(m),
            zpdf_core::Point::new(r.x0, r.y1).transform(m),
            zpdf_core::Point::new(r.x1, r.y1).transform(m),
        ];
        let (mut x0, mut y0) = (f64::INFINITY, f64::INFINITY);
        let (mut x1, mut y1) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
        for c in corners {
            if !c.x.is_finite() || !c.y.is_finite() {
                return None;
            }
            x0 = x0.min(c.x);
            y0 = y0.min(c.y);
            x1 = x1.max(c.x);
            y1 = y1.max(c.y);
        }
        (x1 > x0 && y1 > y0).then(|| Rect::new(x0, y0, x1, y1))
    }

    /// Finite page/glyph-space bounding box of this shading when its geometry
    /// alone is strictly bounded (non-extended radial shading or mesh), padded
    /// slightly so texture edge clamping keeps a transparent outer border.
    /// Returns `None` for unbounded shadings (axial or extended radial).
    pub fn finite_geometry_bounds(&self) -> Option<Rect> {
        let raw = match &self.kind {
            ShadingKind::Radial {
                x0,
                y0,
                r0,
                x1,
                y1,
                r1,
            } if !self.extend_start && !self.extend_end => {
                if ![*x0, *y0, *r0, *x1, *y1, *r1].iter().all(|v| v.is_finite())
                    || *r0 < 0.0
                    || *r1 < 0.0
                {
                    return None;
                }
                let local = Rect::new(
                    (x0 - r0).min(x1 - r1),
                    (y0 - r0).min(y1 - r1),
                    (x0 + r0).max(x1 + r1),
                    (y0 + r0).max(y1 + r1),
                );
                Self::transform_rect_bounds(local, &self.to_page)?
            }
            ShadingKind::Mesh { triangles } => {
                let (mut x0, mut y0) = (f64::INFINITY, f64::INFINITY);
                let (mut x1, mut y1) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
                for tri in triangles {
                    for v in &tri.v {
                        let (vx, vy) = (v.x as f64, v.y as f64);
                        if vx.is_finite() && vy.is_finite() {
                            x0 = x0.min(vx);
                            y0 = y0.min(vy);
                            x1 = x1.max(vx);
                            y1 = y1.max(vy);
                        }
                    }
                }
                (x0.is_finite() && y0.is_finite() && x1 > x0 && y1 > y0)
                    .then(|| Rect::new(x0, y0, x1, y1))?
            }
            _ => return None,
        };
        let pad = (raw.width().max(raw.height()) * 0.02).max(1e-3);
        Some(Rect::new(
            raw.x0 - pad,
            raw.y0 - pad,
            raw.x1 + pad,
            raw.y1 + pad,
        ))
    }

    /// Bounding box of the shading's declared control coordinates mapped by
    /// `to_page` (useful to expand fallback extents when an unclipped extended
    /// shading has unknown glyph bounds).
    pub fn coords_bounds(&self) -> Option<Rect> {
        match &self.kind {
            ShadingKind::Axial { x0, y0, x1, y1 } => {
                if ![*x0, *y0, *x1, *y1].iter().all(|v| v.is_finite()) {
                    return None;
                }
                let p0 = zpdf_core::Point::new(*x0, *y0).transform(&self.to_page);
                let p1 = zpdf_core::Point::new(*x1, *y1).transform(&self.to_page);
                if !(p0.x.is_finite() && p0.y.is_finite() && p1.x.is_finite() && p1.y.is_finite()) {
                    return None;
                }
                Some(Rect::new(
                    p0.x.min(p1.x),
                    p0.y.min(p1.y),
                    p0.x.max(p1.x),
                    p0.y.max(p1.y),
                ))
            }
            ShadingKind::Radial {
                x0,
                y0,
                r0,
                x1,
                y1,
                r1,
            } => {
                let r0 = r0.abs();
                let r1 = r1.abs();
                let local = Rect::new(
                    (x0 - r0).min(x1 - r1),
                    (y0 - r0).min(y1 - r1),
                    (x0 + r0).max(x1 + r1),
                    (y0 + r0).max(y1 + r1),
                );
                Self::transform_rect_bounds(local, &self.to_page)
            }
            ShadingKind::Mesh { .. } => self.finite_geometry_bounds(),
        }
    }

    /// Mean LUT color — used as the solid approximation for shading-pattern
    /// strokes and as a last-resort fill.
    pub fn average_rgb(&self) -> [f32; 3] {
        let n = self.lut.len().max(1) as f32;
        let mut acc = [0.0f32; 3];
        for c in &self.lut {
            acc[0] += c[0];
            acc[1] += c[1];
            acc[2] += c[2];
        }
        [acc[0] / n, acc[1] / n, acc[2] / n]
    }

    fn sample(&self, s: f64) -> [f32; 3] {
        if self.lut.is_empty() {
            return [0.0; 3];
        }
        let idx = (s.clamp(0.0, 1.0) * 255.0).round() as usize;
        self.lut[idx.min(self.lut.len() - 1)]
    }

    /// Parametric position of a shading-space point, or `None` where the
    /// shading paints nothing (outside an unextended ramp or radial cone).
    fn param_at(&self, x: f64, y: f64) -> Option<f64> {
        match &self.kind {
            ShadingKind::Axial { x0, y0, x1, y1 } => {
                let (x0, y0, x1, y1) = (*x0, *y0, *x1, *y1);
                let (dx, dy) = (x1 - x0, y1 - y0);
                let len2 = dx * dx + dy * dy;
                if len2 < f64::EPSILON {
                    return None;
                }
                let t = ((x - x0) * dx + (y - y0) * dy) / len2;
                self.clamp_extend(t)
            }
            ShadingKind::Radial {
                x0,
                y0,
                r0,
                x1,
                y1,
                r1,
            } => {
                let (x0, y0, r0, x1, y1, r1) = (*x0, *y0, *r0, *x1, *y1, *r1);
                // Solve |p - c(s)| = r(s) with c(s) = c0 + s·(c1-c0),
                // r(s) = r0 + s·(r1-r0) for the largest valid s (per spec).
                let (cdx, cdy, dr) = (x1 - x0, y1 - y0, r1 - r0);
                let (px, py) = (x - x0, y - y0);
                let a = cdx * cdx + cdy * cdy - dr * dr;
                let b = px * cdx + py * cdy + r0 * dr;
                let c = px * px + py * py - r0 * r0;
                // Per spec: the LARGEST s inside the (possibly extended)
                // domain wins — so try the larger root through the extend
                // test first, but fall back to the smaller in-domain root
                // before giving up (decentered gradients with extend off).
                let roots: [Option<f64>; 2] = if a.abs() < 1e-9 {
                    if b.abs() < 1e-12 {
                        return None;
                    }
                    [Some(c / (2.0 * b)), None]
                } else {
                    let disc = b * b - a * c;
                    if disc < 0.0 {
                        return None;
                    }
                    let sq = disc.sqrt();
                    let s1 = (b + sq) / a;
                    let s2 = (b - sq) / a;
                    [Some(s1.max(s2)), Some(s1.min(s2))]
                };
                for s in roots.into_iter().flatten() {
                    if r0 + s * dr >= 0.0 {
                        if let Some(t) = self.clamp_extend(s) {
                            return Some(t);
                        }
                    }
                }
                None
            }
            // Meshes are not parametric; `rasterize` handles them directly.
            ShadingKind::Mesh { .. } => None,
        }
    }

    fn clamp_extend(&self, t: f64) -> Option<f64> {
        if t < 0.0 {
            if self.extend_start {
                Some(0.0)
            } else {
                None
            }
        } else if t > 1.0 {
            if self.extend_end {
                Some(1.0)
            } else {
                None
            }
        } else {
            Some(t)
        }
    }
}

/// Rasterize the shading into a `w`×`h` premultiplied-RGBA buffer covering
/// the page-space rect `region` (row 0 = top edge, i.e. `region.y1`).
/// Returns `None` for a singular transform or an excessive raster workload.
pub fn rasterize(def: &ShadingDef, region: Rect, w: u32, h: u32) -> Option<Vec<u8>> {
    rasterize_checked(def, region, w, h, || false).ok()
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RasterError {
    Singular,
    Limit,
    TimedOut,
}

/// Page interpretation can trade resolution for scan work. The public
/// `rasterize` API always returns the exact dimensions its caller requested.
pub(crate) fn rasterize_for_page(
    def: &ShadingDef,
    region: Rect,
    w: u32,
    h: u32,
    mut expired: impl FnMut() -> bool,
) -> Result<(u32, u32, Vec<u8>), RasterError> {
    let (w, h) = match &def.kind {
        ShadingKind::Mesh { triangles } => fit_mesh_size(triangles, region, w, h, &mut expired)?,
        _ => (w, h),
    };
    let buf = rasterize_checked(def, region, w, h, expired)?;
    Ok((w, h, buf))
}

/// The interpreter supplies its page deadline. Keep the clock injectable so
/// cancellation within a single large shading can be tested deterministically.
fn rasterize_checked(
    def: &ShadingDef,
    region: Rect,
    w: u32,
    h: u32,
    mut expired: impl FnMut() -> bool,
) -> Result<Vec<u8>, RasterError> {
    let mut check = || {
        if expired() {
            Err(RasterError::TimedOut)
        } else {
            Ok(())
        }
    };
    check()?;
    let len = rgba_len(w, h).ok_or(RasterError::Limit)?;
    // Mesh shadings carry their own page-space geometry — Gouraud-rasterize the
    // triangles directly instead of inverse-mapping a parametric ramp.
    let buf = if let ShadingKind::Mesh { triangles } = &def.kind {
        let mut buf = vec![0u8; len];
        rasterize_mesh(&mut buf, triangles, region, w, h, &mut check)?;
        buf
    } else {
        let inv = def.to_page.inverse().ok_or(RasterError::Singular)?;
        let mut buf = vec![0u8; len];
        rasterize_gradient(&mut buf, def, inv, region, w, h, &mut check)?;
        buf
    };
    // Include the final short batch even when this is the last page operator.
    check()?;
    Ok(buf)
}

fn rasterize_gradient(
    buf: &mut [u8],
    def: &ShadingDef,
    inv: Matrix,
    region: Rect,
    w: u32,
    h: u32,
    check: &mut impl FnMut() -> Result<(), RasterError>,
) -> Result<(), RasterError> {
    let (rw, rh) = (region.width(), region.height());
    for j in 0..h {
        if j.is_multiple_of(16) {
            check()?;
        }
        // Pixel-center page-space y, row 0 at the top.
        let py = region.y1 - (j as f64 + 0.5) / h as f64 * rh;
        for i in 0..w {
            let px = region.x0 + (i as f64 + 0.5) / w as f64 * rw;
            // page -> shading space
            let sx = inv.a * px + inv.c * py + inv.e;
            let sy = inv.b * px + inv.d * py + inv.f;
            if let Some(t) = def.param_at(sx, sy) {
                let rgb = def.sample(t);
                let o = ((j as usize) * (w as usize) + i as usize) * 4;
                buf[o] = (rgb[0].clamp(0.0, 1.0) * 255.0).round() as u8;
                buf[o + 1] = (rgb[1].clamp(0.0, 1.0) * 255.0).round() as u8;
                buf[o + 2] = (rgb[2].clamp(0.0, 1.0) * 255.0).round() as u8;
                buf[o + 3] = 255;
            }
        }
    }
    Ok(())
}

/// Gouraud-rasterize page-space `triangles` into a `w`×`h` premultiplied-RGBA
/// buffer covering page-space `region` (row 0 = top). Every covered pixel is
/// opaque, so straight RGB equals premultiplied.
fn rasterize_mesh(
    buf: &mut [u8],
    triangles: &[MeshTriangle],
    region: Rect,
    w: u32,
    h: u32,
    check: &mut impl FnMut() -> Result<(), RasterError>,
) -> Result<(), RasterError> {
    if region.width() <= 0.0 || region.height() <= 0.0 || w == 0 || h == 0 {
        return Ok(());
    }
    // Charge the actual scan widths. Large overlapping triangles cost
    // far more than their count suggests.
    let mut remaining = mesh_scan_budget(w, h);
    for (index, tri) in triangles.iter().enumerate() {
        // Even a long sequence of subpixel or degenerate triangles takes time.
        if index.is_multiple_of(256) {
            check()?;
        }
        raster_triangle(buf, w, h, tri, region, &mut remaining, check)?;
    }
    Ok(())
}

/// Times a mesh shading may scan its raster in total (see [`rasterize_mesh`]).
const MESH_COVERAGE_BUDGET: u64 = 64;

// Two triangles can tile a maximum-size rectangle, each with a full-raster
// bounding box. Cap work independently of DPI even on WASM's inert clock.
const MAX_MESH_SAMPLES: u64 = 2 * MAX_RASTER_PIXELS;

fn mesh_overlap_limit(pixels: u64) -> u64 {
    // A fan can share one pixel center across many disjoint triangle boxes.
    // Allow tiny crops the work of an 8×8 raster even on a one-pixel thumbnail.
    pixels.max(8 * 8).saturating_mul(MESH_COVERAGE_BUDGET)
}

fn mesh_scan_budget(w: u32, h: u32) -> u64 {
    mesh_overlap_limit(u64::from(w) * u64::from(h)).min(MAX_MESH_SAMPLES)
}

/// Preflight only when the absolute ceiling can bind before the overlap
/// limit. Halving both axes preserves the page footprint and bounds the
/// number of retries even for very thin or densely tessellated meshes.
fn fit_mesh_size(
    triangles: &[MeshTriangle],
    region: Rect,
    mut w: u32,
    mut h: u32,
    expired: &mut impl FnMut() -> bool,
) -> Result<(u32, u32), RasterError> {
    let passes = MESH_COVERAGE_BUDGET.min(triangles.len() as u64);
    loop {
        let pixels = u64::from(w) * u64::from(h);
        if pixels > MAX_RASTER_PIXELS {
            return Err(RasterError::Limit);
        }
        if pixels * passes <= MAX_MESH_SAMPLES {
            break;
        }
        let overlap_limit = mesh_overlap_limit(pixels);
        let mut samples = 0;
        for (index, tri) in triangles.iter().enumerate() {
            if index.is_multiple_of(256) && expired() {
                return Err(RasterError::TimedOut);
            }
            if let Some(scan) = triangle_scan(tri, region, w, h) {
                samples += scan.samples();
                if samples > overlap_limit {
                    return Err(RasterError::Limit);
                }
            }
        }
        if samples <= MAX_MESH_SAMPLES {
            break;
        }
        w = w.div_ceil(2);
        h = h.div_ceil(2);
    }
    Ok((w, h))
}

fn rgba_len(w: u32, h: u32) -> Option<usize> {
    let pixels = u64::from(w).checked_mul(u64::from(h))?;
    if pixels > MAX_RASTER_PIXELS {
        return None;
    }
    usize::try_from(pixels.checked_mul(4)?).ok()
}

struct TriangleScan {
    p: [(f32, f32); 3],
    area: f32,
    xs: std::ops::Range<u32>,
    ys: std::ops::Range<u32>,
    strip: Option<ScanStrip>,
}

/// A constant-width strip parallel to the edge with the largest y span.
/// This keeps preflight O(1) per triangle even for very tall rasters.
struct ScanStrip {
    left: f64,
    slope: f64,
    width: u32,
}

impl TriangleScan {
    fn samples(&self) -> u64 {
        let width = self
            .strip
            .as_ref()
            .map_or(self.xs.end - self.xs.start, |s| s.width);
        u64::from(width) * u64::from(self.ys.end - self.ys.start)
    }

    fn columns(&self, y: u32) -> std::ops::Range<u32> {
        let Some(strip) = &self.strip else {
            return self.xs.clone();
        };
        // Slide the whole strip inside the clipped box, keeping the number
        // of samples per row identical to the preflight charge.
        let left = strip.left + f64::from(y - self.ys.start) * strip.slope;
        let start = (left.floor() as u32).clamp(self.xs.start, self.xs.end - strip.width);
        start..start + strip.width
    }
}

/// Share projection, clipping and pixel-center rounding between sizing and
/// drawing so the preflight charges exactly what the scanlines will visit.
fn triangle_scan(tri: &MeshTriangle, region: Rect, w: u32, h: u32) -> Option<TriangleScan> {
    let p = tri.v.map(|v| {
        (
            ((v.x as f64 - region.x0) / region.width() * w as f64) as f32,
            ((region.y1 - v.y as f64) / region.height() * h as f64) as f32,
        )
    });
    // Only centers satisfying lo <= i + 0.5 <= hi can pass the edge tests.
    // Keep both endpoints inclusive for the top-left rule on shared edges.
    let centers = |a: f32, b: f32, c: f32, limit: u32| {
        let lo = f64::from(a.min(b).min(c));
        let hi = f64::from(a.max(b).max(c));
        let start = (lo - 0.5).ceil() as u32;
        let end = ((hi + 0.5).floor() as u32).min(limit);
        start..end
    };
    let xs = centers(p[0].0, p[1].0, p[2].0, w);
    let ys = centers(p[0].1, p[1].1, p[2].1, h);
    let area = edge(p[0], p[1], p[2]);
    if xs.is_empty() || ys.is_empty() || !area.is_finite() || area.abs() < 1e-7 {
        return None;
    }
    // A disjoint mesh can exceed the overlap budget if the bounding box
    // alone costs more than that many times the triangle's area.
    let box_width = xs.end - xs.start;
    let box_pixels = f64::from(box_width) * f64::from(ys.end - ys.start);
    let mut strip = None;
    if box_pixels > f64::from(area.abs()) * 0.5 * MESH_COVERAGE_BUDGET as f64 {
        let mut points = p.map(|(x, y)| (f64::from(x), f64::from(y)));
        points.sort_unstable_by(|a, b| a.1.total_cmp(&b.1));
        let [a, b, c] = points;
        // The triangle lies between the line ac and its parallel through b.
        // Their horizontal separation is constant. Include both endpoints
        // and round outwards so the edge tests still own boundary samples.
        let slope = (c.0 - a.0) / (c.1 - a.1);
        let offset = (b.0 - a.0) - (b.1 - a.1) * slope;
        let width = offset.abs().ceil() + 2.0;
        if width < f64::from(box_width) {
            let left = a.0 + (f64::from(ys.start) + 0.5 - a.1) * slope + offset.min(0.0) - 0.5;
            strip = Some(ScanStrip {
                left,
                slope,
                width: width as u32,
            });
        }
    }
    Some(TriangleScan {
        p,
        area,
        xs,
        ys,
        strip,
    })
}

/// Scanline-fill one triangle with barycentric RGB interpolation. The top-left
/// fill rule ensures pixels on a shared edge are painted by exactly one of the
/// two adjacent triangles (no seams, no double blend).
fn raster_triangle(
    buf: &mut [u8],
    w: u32,
    h: u32,
    tri: &MeshTriangle,
    region: Rect,
    remaining: &mut u64,
    check: &mut impl FnMut() -> Result<(), RasterError>,
) -> Result<(), RasterError> {
    let Some(scan) = triangle_scan(tri, region, w, h) else {
        return Ok(());
    };
    // Reject before entering the loops, including the first over-budget box.
    *remaining = remaining
        .checked_sub(scan.samples())
        .ok_or(RasterError::Limit)?;
    let TriangleScan { p, area, .. } = scan;
    let c = [tri.v[0].rgb, tri.v[1].rgb, tri.v[2].rgb];
    let inv = 1.0 / area;
    // Adjacent lattice triangles can wind in opposite directions, sharing
    // the same directed edge. Apply the top-left rule in positive winding.
    let tl =
        |a: (f32, f32), b: (f32, f32)| (a.1 > b.1 || (a.1 == b.1 && a.0 < b.0)) == (area > 0.0);
    let (tl0, tl1, tl2) = (tl(p[1], p[2]), tl(p[2], p[0]), tl(p[0], p[1]));
    for (row, y) in scan.ys.clone().enumerate() {
        if row.is_multiple_of(16) {
            check()?;
        }
        for x in scan.columns(y) {
            let s = (x as f32 + 0.5, y as f32 + 0.5);
            let w0 = edge(p[1], p[2], s);
            let w1 = edge(p[2], p[0], s);
            let w2 = edge(p[0], p[1], s);
            let inside = if area > 0.0 {
                (w0 > 0.0 || (w0 == 0.0 && tl0))
                    && (w1 > 0.0 || (w1 == 0.0 && tl1))
                    && (w2 > 0.0 || (w2 == 0.0 && tl2))
            } else {
                (w0 < 0.0 || (w0 == 0.0 && tl0))
                    && (w1 < 0.0 || (w1 == 0.0 && tl1))
                    && (w2 < 0.0 || (w2 == 0.0 && tl2))
            };
            if !inside {
                continue;
            }
            let (b0, b1, b2) = (w0 * inv, w1 * inv, w2 * inv);
            let r = b0 * c[0][0] + b1 * c[1][0] + b2 * c[2][0];
            let g = b0 * c[0][1] + b1 * c[1][1] + b2 * c[2][1];
            let bl = b0 * c[0][2] + b1 * c[1][2] + b2 * c[2][2];
            let o = ((y as usize) * (w as usize) + x as usize) * 4;
            buf[o] = (r.clamp(0.0, 1.0) * 255.0).round() as u8;
            buf[o + 1] = (g.clamp(0.0, 1.0) * 255.0).round() as u8;
            buf[o + 2] = (bl.clamp(0.0, 1.0) * 255.0).round() as u8;
            buf[o + 3] = 255;
        }
    }
    Ok(())
}

/// Signed area (×2) of triangle `a,b,c` — the edge function for `c` against `a→b`.
#[inline]
fn edge(a: (f32, f32), b: (f32, f32), c: (f32, f32)) -> f32 {
    (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ramp_def(kind: ShadingKind, extend: (bool, bool)) -> ShadingDef {
        // black -> white ramp
        let lut = (0..256)
            .map(|i| {
                let v = i as f32 / 255.0;
                [v, v, v]
            })
            .collect();
        ShadingDef {
            kind,
            lut,
            extend_start: extend.0,
            extend_end: extend.1,
            to_page: Matrix::identity(),
            bbox: None,
        }
    }

    #[test]
    fn axial_param_and_extend() {
        let d = ramp_def(
            ShadingKind::Axial {
                x0: 0.0,
                y0: 0.0,
                x1: 10.0,
                y1: 0.0,
            },
            (false, true),
        );
        assert_eq!(d.param_at(5.0, 3.0), Some(0.5)); // perpendicular offset ignored
        assert_eq!(d.param_at(-1.0, 0.0), None); // before start, unextended
        assert_eq!(d.param_at(15.0, 0.0), Some(1.0)); // extended end
    }

    #[test]
    fn radial_concentric() {
        let d = ramp_def(
            ShadingKind::Radial {
                x0: 0.0,
                y0: 0.0,
                r0: 0.0,
                x1: 0.0,
                y1: 0.0,
                r1: 10.0,
            },
            (false, false),
        );
        let t = d.param_at(5.0, 0.0).unwrap();
        assert!((t - 0.5).abs() < 1e-9);
        assert!(d.param_at(20.0, 0.0).is_none());
    }

    #[test]
    fn radial_decentered_falls_back_to_smaller_root() {
        // Two equal circles side by side, extend off. Point (11,0) lies on
        // the s=0.9 circle (center (9,0), r=2); the larger root 1.3 is out of
        // domain, so the smaller in-domain root must win — not a dropout.
        let d = ramp_def(
            ShadingKind::Radial {
                x0: 0.0,
                y0: 0.0,
                r0: 2.0,
                x1: 10.0,
                y1: 0.0,
                r1: 2.0,
            },
            (false, false),
        );
        let t = d
            .param_at(11.0, 0.0)
            .expect("point is covered by s=0.9 circle");
        assert!((t - 0.9).abs() < 1e-9, "got {t}");
        // With extend on, the larger root (clamped to 1.0) wins instead.
        let d_ext = ramp_def(
            ShadingKind::Radial {
                x0: 0.0,
                y0: 0.0,
                r0: 2.0,
                x1: 10.0,
                y1: 0.0,
                r1: 2.0,
            },
            (false, true),
        );
        assert_eq!(d_ext.param_at(11.0, 0.0), Some(1.0));
    }

    #[test]
    fn rasterize_axial_gradient() {
        let d = ramp_def(
            ShadingKind::Axial {
                x0: 0.0,
                y0: 0.0,
                x1: 100.0,
                y1: 0.0,
            },
            (true, true),
        );
        let buf = rasterize(&d, Rect::new(0.0, 0.0, 100.0, 10.0), 10, 2).unwrap();
        // Leftmost pixel near black, rightmost near white, alpha opaque.
        assert!(buf[0] < 30, "left {}", buf[0]);
        let right = ((10 - 1) * 4) as usize;
        assert!(buf[right] > 225, "right {}", buf[right]);
        assert_eq!(buf[3], 255);
    }

    fn unit_triangle() -> MeshTriangle {
        MeshTriangle {
            v: [
                MeshVertex {
                    x: 0.0,
                    y: 0.0,
                    rgb: [1.0, 0.0, 0.0],
                },
                MeshVertex {
                    x: 1.0,
                    y: 0.0,
                    rgb: [0.0, 1.0, 0.0],
                },
                MeshVertex {
                    x: 0.0,
                    y: 1.0,
                    rgb: [0.0, 0.0, 1.0],
                },
            ],
        }
    }

    #[test]
    fn shading_deadline_interrupts_a_single_gradient_or_triangle() {
        let gradient = ShadingKind::Axial {
            x0: 0.0,
            y0: 0.0,
            x1: 1.0,
            y1: 0.0,
        };
        let mesh = ShadingKind::Mesh {
            triangles: vec![unit_triangle()],
        };
        for kind in [gradient, mesh] {
            let def = ramp_def(kind, (false, false));
            // A check only on entry, at the triangle boundary and on exit
            // cannot reach the fifth poll. No reliance on wall-clock timing.
            let mut polls = 0;
            let result = rasterize_checked(&def, Rect::new(0.0, 0.0, 1.0, 1.0), 16, 128, || {
                polls += 1;
                polls >= 5
            });
            assert_eq!(result.unwrap_err(), RasterError::TimedOut);
            assert_eq!(polls, 5);
        }
    }

    #[test]
    fn adjacent_triangles_own_each_shared_center_exactly_once() {
        let [a, b, c] = unit_triangle().v;
        let d = MeshVertex {
            x: 1.0,
            y: 1.0,
            ..a
        };
        for shared in [[b, c], [c, b]] {
            let [u, v] = shared;
            let masks = [a, d].map(|corner| {
                let def = ramp_def(
                    ShadingKind::Mesh {
                        triangles: vec![MeshTriangle { v: [corner, u, v] }],
                    },
                    (false, false),
                );
                rasterize(&def, Rect::new(0.0, 0.0, 1.0, 1.0), 8, 8).unwrap()
            });
            for i in (3..masks[0].len()).step_by(4) {
                assert_ne!(masks[0][i], masks[1][i]);
            }
        }
    }

    #[test]
    fn thin_triangle_preflight_matches_clipped_scanlines() {
        let region = Rect::new(0.0, 0.0, 100.0, 100.0);
        for (left, right) in [(-25.0, 125.0), (125.0, -25.0)] {
            let mut tri = unit_triangle();
            for (v, (x, y)) in tri
                .v
                .iter_mut()
                .zip([(left, 0.0), (right, 100.0), (left, 1.0)])
            {
                (v.x, v.y) = (x, y);
            }
            let scan = triangle_scan(&tri, region, 100, 100).unwrap();
            let visited: u64 = scan.ys.clone().map(|y| scan.columns(y).len() as u64).sum();
            assert_eq!(visited, scan.samples());
            assert!(visited < 1000);
            // These long boxes would exceed both work limits at 8K.
            assert_eq!(
                fit_mesh_size(&[tri; 65], region, 8000, 8000, &mut || false),
                Ok((8000, 8000))
            );
        }
    }

    #[test]
    fn mesh_preflight_preserves_sparse_detail_and_limits_overlap() {
        let triangles = [unit_triangle(); 65];
        let sparse = Rect::new(0.0, 0.0, 32.0, 32.0);
        let full = Rect::new(0.0, 0.0, 1.0, 1.0);
        // Same triangle count but very different pixel-center footprints.
        assert_eq!(
            fit_mesh_size(&triangles, sparse, 8000, 8000, &mut || false),
            Ok((8000, 8000))
        );
        assert_eq!(
            fit_mesh_size(&triangles, full, 8000, 8000, &mut || false),
            Err(RasterError::Limit)
        );
        assert_eq!(
            fit_mesh_size(&triangles[..64], full, 8000, 8000, &mut || false),
            Ok((1000, 1000))
        );
    }

    #[test]
    fn mesh_preflight_checks_deadline_during_a_long_pass() {
        let mut polls = 0;
        let result = fit_mesh_size(
            &[unit_triangle(); 512],
            Rect::new(0.0, 0.0, 32.0, 32.0),
            8000,
            8000,
            &mut || {
                polls += 1;
                polls == 2
            },
        );
        assert_eq!(result, Err(RasterError::TimedOut));
    }

    #[test]
    fn mesh_scan_limit_is_absolute_and_checked_before_paint() {
        assert_eq!(mesh_scan_budget(8000, 8000), 128_000_000);
        assert_eq!(mesh_scan_budget(16, 16), 16 * 16 * MESH_COVERAGE_BUDGET);
        assert_eq!(mesh_scan_budget(1, 1), 8 * 8 * MESH_COVERAGE_BUDGET);
        let mut remaining = 15;
        let mut buf = [0; 4 * 4 * 4];
        let result = raster_triangle(
            &mut buf,
            4,
            4,
            &unit_triangle(),
            Rect::new(0.0, 0.0, 1.0, 1.0),
            &mut remaining,
            &mut || Ok(()),
        );
        assert_eq!(result, Err(RasterError::Limit));
        assert!(buf.iter().all(|&byte| byte == 0));
    }

    #[test]
    fn rasterize_mesh_triangle() {
        // Page-space triangle (0,0)=red, (1,0)=green, (0,1)=blue over the unit
        // square, rasterized at 4×4. Gouraud interpolation + coverage.
        let def = ShadingDef {
            kind: ShadingKind::Mesh {
                triangles: vec![unit_triangle()],
            },
            lut: vec![[0.33, 0.33, 0.33]],
            extend_start: false,
            extend_end: false,
            to_page: Matrix::identity(),
            bbox: None,
        };
        let buf = rasterize(&def, Rect::new(0.0, 0.0, 1.0, 1.0), 4, 4).unwrap();
        // Bottom-left pixel (page near (0,0)) sits by the red corner: opaque & red-dominant.
        let o = (3 * 4) * 4; // row 3, col 0
        assert_eq!(buf[o + 3], 255, "covered pixel must be opaque");
        assert!(
            buf[o] > buf[o + 2] && buf[o] > buf[o + 1],
            "near (0,0) should be red-dominant: {:?}",
            &buf[o..o + 4]
        );
    }

    #[test]
    fn mesh_rasterization_stops_at_its_coverage_budget() {
        // Every triangle covers the whole raster; the first 65 (the budget is
        // exceeded by the 65th) are red, the rest green.
        let tri = |rgb| MeshTriangle {
            v: [
                MeshVertex {
                    x: -10.0,
                    y: -10.0,
                    rgb,
                },
                MeshVertex {
                    x: 30.0,
                    y: -10.0,
                    rgb,
                },
                MeshVertex {
                    x: -10.0,
                    y: 30.0,
                    rgb,
                },
            ],
        };
        let mut triangles = vec![tri([1.0, 0.0, 0.0]); MESH_COVERAGE_BUDGET as usize + 1];
        triangles.extend(std::iter::repeat_n(tri([0.0, 1.0, 0.0]), 100_000));
        let def = ShadingDef {
            kind: ShadingKind::Mesh { triangles },
            lut: vec![[0.0, 0.0, 0.0]],
            extend_start: false,
            extend_end: false,
            to_page: Matrix::identity(),
            bbox: None,
        };
        assert!(rasterize(&def, Rect::new(0.0, 0.0, 1.0, 1.0), 16, 16).is_none());
        assert!(rasterize(&def, Rect::new(0.0, 0.0, 1.0, 1.0), 1, 1).is_none());
    }

    #[test]
    fn raster_dimensions_are_bounded_before_allocation() {
        let d = ramp_def(
            ShadingKind::Axial {
                x0: 0.0,
                y0: 0.0,
                x1: 1.0,
                y1: 0.0,
            },
            (false, false),
        );
        assert!(rasterize(&d, Rect::new(0.0, 0.0, 1.0, 1.0), u32::MAX, 2).is_none());
    }

    #[test]
    fn empty_lut_degrades_to_black() {
        let mut d = ramp_def(
            ShadingKind::Axial {
                x0: 0.0,
                y0: 0.0,
                x1: 1.0,
                y1: 0.0,
            },
            (true, true),
        );
        d.lut.clear();
        let buf = rasterize(&d, Rect::new(0.0, 0.0, 1.0, 1.0), 1, 1).unwrap();
        assert_eq!(buf, [0, 0, 0, 255]);
    }
}
