//! Function-based, axial, radial, and mesh shading evaluation
//! (ISO 32000-1 §8.7.4.5.2–§8.7.4.5.8).
//!
//! A [`ShadingDef`] is built by the interpreter (which resolves the PDF
//! objects and colorspace) and holds either a pre-sampled 256-entry RGB lookup
//! (for axial/radial shadings), a 2-input function sampler (for Type 1
//! function-based shadings), or page-space Gouraud triangles (for Types 4–7
//! meshes). [`rasterize`] renders it into an RGBA buffer covering a page-space
//! rectangle, which the backends draw through the ordinary image pipeline.

use std::sync::Arc;

use zpdf_core::{Matrix, Rect};

type SampleFn = dyn Fn(f64, f64) -> Option<[f32; 3]> + Send + Sync;

/// Evaluates a Type 1 (function-based) shading at domain coordinates `(x, y)`
/// into display RGB `[r, g, b]` in `0.0..=1.0`, or `None` if evaluation fails.
#[derive(Clone)]
pub struct FunctionShadingSampler {
    // No callback for an all-/None space. A missing shading, in contrast,
    // may trigger a solid fallback.
    sample: Option<Arc<SampleFn>>,
    max_samples: u64,
    /// Pattern-only `/Background` converted to display RGB.
    pub(crate) background: Option<[f32; 3]>,
}

impl FunctionShadingSampler {
    pub fn new(f: impl Fn(f64, f64) -> Option<[f32; 3]> + Send + Sync + 'static) -> Self {
        Self {
            sample: Some(Arc::new(f)),
            max_samples: MAX_RASTER_PIXELS,
            background: None,
        }
    }

    pub(crate) fn no_marks() -> Self {
        Self {
            sample: None,
            max_samples: MAX_RASTER_PIXELS,
            background: None,
        }
    }

    /// Charge the full function array and any tint transforms on every
    /// in-domain sample. Allow for the 4×4 preview even on the first raster.
    pub(crate) fn with_eval_work(mut self, work: u64) -> Option<Self> {
        self.max_samples = (MAX_FUNCTION_WORK / work.max(1)).checked_sub(16)?;
        (self.max_samples > 0).then_some(self)
    }

    /// Use the same pixel centres for the work check and the actual calls,
    /// including under rotation or shear. Background pixels need no function
    /// evaluation. Reject oversized buffers before scanning any coordinates.
    fn checked_inputs(
        &self,
        domain: [f64; 4],
        inv: Matrix,
        region: Rect,
        w: u32,
        h: u32,
    ) -> Option<impl Iterator<Item = Option<(f64, f64)>>> {
        let pixels = u64::from(w) * u64::from(h);
        if pixels > MAX_RASTER_PIXELS {
            return None;
        }
        let [xmin, xmax, ymin, ymax] = domain;
        let (rw, rh) = (region.width(), region.height());
        let inputs = (0..h).flat_map(move |j| {
            let py = region.y1 - (j as f64 + 0.5) / h as f64 * rh;
            (0..w).map(move |i| {
                let px = region.x0 + (i as f64 + 0.5) / w as f64 * rw;
                let dx = inv.a * px + inv.c * py + inv.e;
                let dy = inv.b * px + inv.d * py + inv.f;
                ((xmin..=xmax).contains(&dx) && (ymin..=ymax).contains(&dy)).then_some((dx, dy))
            })
        });
        // Skip the count when the entire image fits. Otherwise stop at the
        // first excess sample, without evaluating any PDF functions.
        if pixels > self.max_samples
            && inputs
                .clone()
                .flatten()
                .nth(self.max_samples as usize)
                .is_some()
        {
            return None;
        }
        Some(inputs)
    }

    pub fn eval(&self, x: f64, y: f64) -> Option<[f32; 3]> {
        self.sample.as_ref()?(x, y)
    }
}

impl std::fmt::Debug for FunctionShadingSampler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FunctionShadingSampler(..)")
    }
}

/// Public `rasterize` callers may supply dimensions directly. Keep a single
/// shading allocation within the core page-pixel budget and reject arithmetic
/// overflow before constructing the RGBA buffer.
const MAX_RASTER_PIXELS: u64 = 64_000_000;
/// At the interpreter's usual 768² maximum this allows about 108 component
/// operations or calculator steps per pixel. More complex functions render
/// at a lower resolution instead of multiplying their cost by the full raster.
const MAX_FUNCTION_WORK: u64 = 64_000_000;

#[derive(Debug, Clone)]
pub struct ShadingDef {
    pub kind: ShadingKind,
    /// RGB samples used for the solid-colour approximation. Axial and radial
    /// shadings have 256 samples. Type 1 keeps up to 16 successful samples
    /// from a 4×4 grid (black if none succeed). Meshes store one mean colour.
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
    /// Type 1 (function-based) shading (ISO 32000-1 §8.7.4.5.2): maps a 2D
    /// domain `[xmin, xmax, ymin, ymax]` through `matrix` into shading target
    /// space, then `to_page` into page space. Only shading patterns with a
    /// `/Background` paint outside this domain.
    Function {
        domain: [f64; 4],
        matrix: Matrix,
        sampler: FunctionShadingSampler,
        heap_bytes: usize,
    },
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
    pub(crate) fn produces_no_marks(&self) -> bool {
        matches!(&self.kind, ShadingKind::Function { sampler, .. } if sampler.sample.is_none())
    }

    /// Approximate heap bytes held: the colour LUT plus any mesh triangles or
    /// Type 1 function data.
    pub fn heap_bytes(&self) -> usize {
        let extra = match &self.kind {
            ShadingKind::Mesh { triangles } => {
                triangles.capacity() * std::mem::size_of::<MeshTriangle>()
            }
            ShadingKind::Function { heap_bytes, .. } => *heap_bytes,
            _ => 0,
        };
        std::mem::size_of::<Self>()
            .saturating_add(self.lut.capacity() * std::mem::size_of::<[f32; 3]>())
            .saturating_add(extra)
    }

    /// Reduce both axes together so an expensive shading still paints the
    /// full region. Fixed-size rasterize callers are checked independently.
    pub(crate) fn limit_raster_size(&self, region: Rect, mut w: u32, mut h: u32) -> (u32, u32) {
        if let ShadingKind::Function {
            sampler,
            domain,
            matrix,
            ..
        } = &self.kind
        {
            let Some(inv) = function_inverse(&self.to_page.concat(matrix)) else {
                return (w, h);
            };
            while sampler.checked_inputs(*domain, inv, region, w, h).is_none() {
                w = w.div_ceil(2);
                h = h.div_ceil(2);
            }
        }
        (w, h)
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

    /// Finite page/glyph-space bounding box when the geometry alone bounds
    /// the paint, padded slightly to keep a transparent outer border.
    pub fn finite_geometry_bounds(&self) -> Option<Rect> {
        let raw = match &self.kind {
            ShadingKind::Function { sampler, .. } if sampler.background.is_none() => {
                self.coords_bounds()?
            }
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
            ShadingKind::Function { domain, matrix, .. } => {
                if !domain.iter().all(|v| v.is_finite())
                    || domain[1] <= domain[0]
                    || domain[3] <= domain[2]
                {
                    return None;
                }
                let local = Rect::new(domain[0], domain[2], domain[1], domain[3]);
                let domain_to_page = self.to_page.concat(matrix);
                Self::transform_rect_bounds(local, &domain_to_page)
            }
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
            // Meshes and Type 1 function shadings are rasterized directly.
            ShadingKind::Mesh { .. } | ShadingKind::Function { .. } => None,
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
/// Returns `None` for a singular transform or an exceeded pixel or work limit.
pub fn rasterize(def: &ShadingDef, region: Rect, w: u32, h: u32) -> Option<Vec<u8>> {
    // Mesh shadings carry their own page-space geometry — Gouraud-rasterize the
    // triangles directly instead of inverse-mapping a parametric ramp.
    if let ShadingKind::Mesh { triangles } = &def.kind {
        return rasterize_mesh(triangles, region, w, h);
    }
    // Function-based (Type 1) shadings map pixel centers through
    // `(to_page * matrix)^-1` into `/Domain` and evaluate the 2-input function.
    if let ShadingKind::Function {
        domain,
        matrix,
        sampler,
        ..
    } = &def.kind
    {
        return rasterize_function(*domain, &def.to_page.concat(matrix), sampler, region, w, h);
    }
    let inv = def.to_page.inverse()?;
    let mut buf = vec![0u8; rgba_len(w, h)?];
    let (rw, rh) = (region.width(), region.height());
    for j in 0..h {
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
    Some(buf)
}

/// A large /Domain can have a tiny but well-conditioned /Matrix. Test
/// singularity on unit-length columns, then undo that scaling on the rows
/// of the inverse, including its translation.
fn function_inverse(m: &Matrix) -> Option<Matrix> {
    let sx = m.a.hypot(m.b);
    let sy = m.c.hypot(m.d);
    if sx == 0.0 || sy == 0.0 {
        return None;
    }
    let inv = Matrix::new(m.a / sx, m.b / sx, m.c / sy, m.d / sy, m.e, m.f).inverse()?;
    let result = Matrix::new(
        inv.a / sx,
        inv.b / sy,
        inv.c / sx,
        inv.d / sy,
        inv.e / sx,
        inv.f / sy,
    );
    result.is_finite().then_some(result)
}

/// Rasterize a Type 1 (function-based) shading into a `w`×`h` premultiplied-RGBA
/// buffer covering page-space `region` (row 0 = top). Points whose mapped domain
/// coordinates fall outside the domain use the pattern background, if any.
fn rasterize_function(
    domain: [f64; 4],
    domain_to_page: &Matrix,
    sampler: &FunctionShadingSampler,
    region: Rect,
    w: u32,
    h: u32,
) -> Option<Vec<u8>> {
    if !domain.iter().all(|v| v.is_finite()) || domain[1] <= domain[0] || domain[3] <= domain[2] {
        return None;
    }
    let inv = function_inverse(domain_to_page)?;
    let inputs = sampler.checked_inputs(domain, inv, region, w, h)?;
    let mut buf = vec![0u8; rgba_len(w, h)?];
    let (rw, rh) = (region.width(), region.height());
    if rw <= 0.0 || rh <= 0.0 || w == 0 || h == 0 {
        return Some(buf);
    }
    let (pixels, _) = buf.as_chunks_mut::<4>();
    for (pixel, input) in pixels.iter_mut().zip(inputs) {
        let rgb = match input {
            Some((x, y)) => sampler.eval(x, y),
            None => sampler.background,
        };
        if let Some(rgb) = rgb {
            pixel[0] = (rgb[0].clamp(0.0, 1.0) * 255.0).round() as u8;
            pixel[1] = (rgb[1].clamp(0.0, 1.0) * 255.0).round() as u8;
            pixel[2] = (rgb[2].clamp(0.0, 1.0) * 255.0).round() as u8;
            pixel[3] = 255;
        }
    }
    Some(buf)
}

/// Gouraud-rasterize page-space `triangles` into a `w`×`h` premultiplied-RGBA
/// buffer covering page-space `region` (row 0 = top). Every covered pixel is
/// opaque, so straight RGB equals premultiplied.
fn rasterize_mesh(triangles: &[MeshTriangle], region: Rect, w: u32, h: u32) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; rgba_len(w, h)?];
    let (rw, rh) = (region.width(), region.height());
    if rw <= 0.0 || rh <= 0.0 || w == 0 || h == 0 {
        return Some(buf);
    }
    let to_px = |x: f32, y: f32| -> (f32, f32) {
        (
            ((x as f64 - region.x0) / rw * w as f64) as f32,
            ((region.y1 - y as f64) / rh * h as f64) as f32,
        )
    };
    // Each triangle scans its clipped bounding box, so a mesh of large
    // overlapping triangles costs far more than its triangle count suggests.
    // Real meshes cover the raster a few times over; stop past a budget.
    let budget = u64::from(w) * u64::from(h) * MESH_COVERAGE_BUDGET;
    let mut scanned = 0u64;
    for tri in triangles {
        scanned = scanned.saturating_add(raster_triangle(&mut buf, w, h, tri, &to_px));
        if scanned > budget {
            tracing::warn!(
                "mesh shading scanned over {MESH_COVERAGE_BUDGET}x its raster; dropping"
            );
            return None;
        }
    }
    Some(buf)
}

/// Times a mesh shading may scan its raster in total (see [`rasterize_mesh`]).
const MESH_COVERAGE_BUDGET: u64 = 64;

fn rgba_len(w: u32, h: u32) -> Option<usize> {
    let pixels = u64::from(w).checked_mul(u64::from(h))?;
    if pixels > MAX_RASTER_PIXELS {
        return None;
    }
    usize::try_from(pixels.checked_mul(4)?).ok()
}

/// Scanline-fill one triangle with barycentric RGB interpolation. The top-left
/// fill rule ensures pixels on a shared edge are painted by exactly one of the
/// two adjacent triangles (no seams, no double blend). Returns the number of
/// pixels scanned (the triangle's bounding box within the raster).
fn raster_triangle(
    buf: &mut [u8],
    w: u32,
    h: u32,
    tri: &MeshTriangle,
    to_px: &impl Fn(f32, f32) -> (f32, f32),
) -> u64 {
    let p = [
        to_px(tri.v[0].x, tri.v[0].y),
        to_px(tri.v[1].x, tri.v[1].y),
        to_px(tri.v[2].x, tri.v[2].y),
    ];
    let c = [tri.v[0].rgb, tri.v[1].rgb, tri.v[2].rgb];
    let minx = p
        .iter()
        .map(|q| q.0)
        .fold(f32::INFINITY, f32::min)
        .floor()
        .max(0.0) as i32;
    let maxx = p
        .iter()
        .map(|q| q.0)
        .fold(f32::NEG_INFINITY, f32::max)
        .ceil()
        .min(w as f32) as i32;
    let miny = p
        .iter()
        .map(|q| q.1)
        .fold(f32::INFINITY, f32::min)
        .floor()
        .max(0.0) as i32;
    let maxy = p
        .iter()
        .map(|q| q.1)
        .fold(f32::NEG_INFINITY, f32::max)
        .ceil()
        .min(h as f32) as i32;
    let area = edge(p[0], p[1], p[2]);
    if area.abs() < 1e-7 {
        return 0; // degenerate
    }
    let scanned = (maxx - minx).max(0) as u64 * (maxy - miny).max(0) as u64;
    let inv = 1.0 / area;
    // An edge a→b is a "top or left" edge (its zero-coverage pixels are filled).
    let tl = |a: (f32, f32), b: (f32, f32)| -> bool { a.1 > b.1 || (a.1 == b.1 && a.0 < b.0) };
    let (tl0, tl1, tl2) = (tl(p[1], p[2]), tl(p[2], p[0]), tl(p[0], p[1]));
    for y in miny..maxy {
        for x in minx..maxx {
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
    scanned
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

    #[test]
    fn rasterize_mesh_triangle() {
        // Page-space triangle (0,0)=red, (1,0)=green, (0,1)=blue over the unit
        // square, rasterized at 4×4. Gouraud interpolation + coverage.
        let tri = MeshTriangle {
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
        };
        let def = ShadingDef {
            kind: ShadingKind::Mesh {
                triangles: vec![tri],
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

    #[test]
    fn type1_small_determinant_maps_a_large_domain_and_preserves_the_work_limit() {
        let mut sampler =
            FunctionShadingSampler::new(|x, y| Some([(x / 1e8) as f32, (y / 1e8) as f32, 0.0]));
        sampler.max_samples = 4;
        let mut def = ramp_def(
            ShadingKind::Function {
                domain: [0.0, 1e8, 0.0, 1e8],
                matrix: Matrix::scale(1e-7, 1e-7),
                sampler,
                heap_bytes: 0,
            },
            (false, false),
        );
        let region = Rect::new(0.0, 0.0, 10.0, 10.0);
        assert_eq!(def.limit_raster_size(region, 8, 8), (2, 2));
        let pixels = rasterize(&def, region, 2, 2).unwrap();
        assert_eq!(&pixels[..4], &[64, 191, 0, 255]);
        def.to_page = Matrix::new(1.0, 2.0, 2.0, 4.0, 0.0, 0.0);
        assert!(rasterize(&def, region, 2, 2).is_none());
    }

    #[test]
    fn type1_work_budget_counts_only_transformed_domain_samples() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let calls = Arc::new(AtomicUsize::new(0));
        let counter = calls.clone();
        let mut sampler = FunctionShadingSampler::new(move |_, _| {
            counter.fetch_add(1, Ordering::Relaxed);
            Some([0.0, 0.0, 1.0])
        });
        sampler.max_samples = 8;
        sampler.background = Some([1.0, 0.0, 0.0]);
        // A diagonal strip covers eight pixel centres in the 8×8 grid,
        // even though its axis-aligned bounds cover the entire region.
        let mut def = ramp_def(
            ShadingKind::Function {
                domain: [0.0, 1.0, 0.0, 1.0],
                matrix: Matrix::new(8.0, 8.0, 0.0, 1.0, 0.0, -0.5),
                sampler,
                heap_bytes: 0,
            },
            (false, false),
        );
        def.to_page = Matrix::translate(2.0, 3.0);
        let region = Rect::new(2.0, 3.0, 10.0, 11.0);
        assert_eq!(def.limit_raster_size(region, 16, 16), (8, 8));
        assert!(rasterize(&def, region, 16, 16).is_none());
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        let buf = rasterize(&def, region, 8, 8).unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 8);
        let (pixels, _) = buf.as_chunks::<4>();
        assert_eq!(pixels.iter().filter(|p| p[2] == 255).count(), 8);
        assert_eq!(pixels.iter().filter(|p| p[0] == 255).count(), 56);

        let outside = Rect::new(20.0, 20.0, 28.0, 28.0);
        assert_eq!(def.limit_raster_size(outside, 16, 16), (16, 16));
        assert!(rasterize(&def, outside, u32::MAX, u32::MAX).is_none());
        assert_eq!(calls.load(Ordering::Relaxed), 8);
    }

    #[test]
    fn rasterize_type1_function_shading_respects_domain_and_matrix() {
        // Domain [0, 1] x [0, 1] mapped by Matrix [50 0 0 50 25 25] -> page [25..75] x [25..75].
        // Color(x, y) = (x, y, 0.5).
        let def = ShadingDef {
            kind: ShadingKind::Function {
                domain: [0.0, 1.0, 0.0, 1.0],
                matrix: Matrix::new(50.0, 0.0, 0.0, 50.0, 25.0, 25.0),
                sampler: FunctionShadingSampler::new(|x, y| Some([x as f32, y as f32, 0.5])),
                heap_bytes: 64,
            },
            lut: vec![[0.5, 0.5, 0.5]],
            extend_start: false,
            extend_end: false,
            to_page: Matrix::identity(),
            bbox: None,
        };
        let buf = rasterize(&def, Rect::new(0.0, 0.0, 100.0, 100.0), 100, 100).unwrap();
        let px = |x: usize, y: usize| -> [u8; 4] {
            let o = (y * 100 + x) * 4;
            [buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]
        };
        // Outside domain (10, 10) -> transparent.
        assert_eq!(px(10, 10), [0, 0, 0, 0]);
        // Center of domain (page (50, 50) -> pixel (50, 50)): (x=0.5, y=0.5) -> (~128, ~128, 128, 255).
        let center = px(50, 50);
        assert_eq!(center[3], 255);
        assert!(center[0].abs_diff(128) <= 4 && center[1].abs_diff(128) <= 4);
        // Near domain (1, 1) -> page (74.5, 74.5) -> pixel (74, 25): high R & G.
        let top_right = px(74, 25);
        assert_eq!(top_right[3], 255);
        assert!(top_right[0] > 240 && top_right[1] > 240);
    }
}
