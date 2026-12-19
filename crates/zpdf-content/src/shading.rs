//! Function-based, axial, radial, and mesh shading evaluation
//! (ISO 32000-1 §8.7.4.5.2–§8.7.4.5.8).
//!
//! A [`ShadingDef`] is built by the interpreter (which resolves the PDF
//! objects and colorspace) and holds either a pre-sampled 256-entry RGB lookup
//! (for axial/radial shadings), a 2-input function sampler (for Type 1
//! function-based shadings), or mesh triangles with RGB colours or
//! function parameters (Types 4–7). [`rasterize`] renders it into an RGBA
//! buffer covering a page-space rectangle, which the backends draw through
//! the ordinary image pipeline.

use std::sync::Arc;

use zpdf_core::{Matrix, Rect};
use zpdf_display_list::{Color, GradientKind, GradientPaint, GradientStop};

/// Default per-channel sRGB tolerance when approximating a 1-D shading
/// function with piecewise-linear colour stops (matches `hayro-interpret`).
pub const GRADIENT_STOP_TOLERANCE: f32 = 0.01;
const MAX_GRADIENT_SUBDIVISION_DEPTH: u8 = 10;
const MAX_GRADIENT_STOPS: usize = 512;
const RADIAL_EPSILON: f64 = 1.0e-6;

/// Evaluates a 1-input mesh shading `/Function` + color space at an
/// interpolated parametric value `t` into display RGB `[r, g, b]` in `0.0..=1.0`.
#[derive(Clone)]
pub struct MeshParametricEval {
    func: Arc<dyn Fn(f64) -> [f32; 3] + Send + Sync>,
    heap_bytes: usize,
    work_per_eval: u64,
}

impl MeshParametricEval {
    pub fn new(f: impl Fn(f64) -> [f32; 3] + Send + Sync + 'static) -> Self {
        Self::with_accounting(f, 0, 1)
    }

    pub fn with_accounting(
        f: impl Fn(f64) -> [f32; 3] + Send + Sync + 'static,
        heap_bytes: usize,
        work_per_eval: u64,
    ) -> Self {
        Self {
            func: Arc::new(f),
            heap_bytes,
            work_per_eval: work_per_eval.max(1),
        }
    }

    pub fn eval(&self, t: f64) -> [f32; 3] {
        (self.func)(t)
    }

    pub fn heap_bytes(&self) -> usize {
        self.heap_bytes
            .saturating_add(std::mem::size_of_val(self.func.as_ref()))
    }

    pub fn work_per_eval(&self) -> u64 {
        self.work_per_eval
    }

    /// The solid fallback is only an approximation. Sample evenly across
    /// the mesh, bounding both sample count and work before rasterization.
    pub(crate) fn sampled_mean(&self, triangles: &[MeshTriangle]) -> [f32; 3] {
        const MAX_SAMPLES: u64 = 256;
        const MAX_WORK: u64 = 65_536;
        let vertices = triangles.len() as u64 * 3;
        let count = vertices.min(MAX_SAMPLES).min(MAX_WORK / self.work_per_eval);
        if count == 0 {
            return [0.5; 3];
        }
        let mut sum = [0.0f64; 3];
        for i in 0..count {
            let index = ((2 * i + 1) * triangles.len() as u64 / (2 * count)) as usize;
            // Rotate corners so a regular stride cannot always hit vertex 0.
            let MeshColor::Parameter(t) = triangles[index].v[i as usize % 3].color else {
                return [0.5; 3];
            };
            for (total, channel) in sum.iter_mut().zip(self.eval(t)) {
                *total += f64::from(channel);
            }
        }
        sum.map(|v| (v / count as f64) as f32)
    }
}

impl std::fmt::Debug for MeshParametricEval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MeshParametricEval(..)")
    }
}

type SampleFn = dyn Fn(f64, f64) -> Option<[f32; 3]> + Send + Sync;

/// Evaluates a Type 1 (function-based) shading at domain coordinates `(x, y)`
/// into display RGB `[r, g, b]` in `0.0..=1.0`, or `None` if evaluation fails.
#[derive(Clone)]
pub struct FunctionShadingSampler {
    // No callback for an all-/None space. A missing shading, in contrast,
    // may trigger a solid fallback.
    sample: Option<Arc<SampleFn>>,
    max_samples: u64,
}

impl FunctionShadingSampler {
    pub fn new(f: impl Fn(f64, f64) -> Option<[f32; 3]> + Send + Sync + 'static) -> Self {
        Self {
            sample: Some(Arc::new(f)),
            max_samples: MAX_RASTER_PIXELS,
        }
    }

    pub(crate) fn no_marks() -> Self {
        Self {
            sample: None,
            max_samples: MAX_RASTER_PIXELS,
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
    /// Adaptive sRGB colour stops for native axial/radial gradient paints
    /// (empty for Type 1 / mesh shadings or functions that exceed the stop cap).
    pub stops: Vec<GradientStop>,
    pub extend_start: bool,
    pub extend_end: bool,
    /// Maps shading space to page space (CTM for `sh`, pattern /Matrix for
    /// shading patterns).
    pub to_page: Matrix,
    /// Optional `/BBox` from the shading dictionary (ISO 32000-1 Table 78),
    /// in the shading's own coordinate space (mapped by `to_page` when
    /// painted as a temporary clipping boundary).
    pub bbox: Option<Rect>,
    /// Optional `/Background` RGB colour from the shading dictionary
    /// (ISO 32000-1 Table 78). Applied only when the shading is painted as part
    /// of a shading pattern (`PatternType 2`), never for direct `sh`.
    pub background: Option<[f32; 3]>,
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
    /// pre-tessellated triangles already transformed into **page space**.
    /// When `parametric` is `None`, each vertex carries resolved RGB and
    /// rasterization Gouraud-interpolates RGB. When `parametric` is `Some`,
    /// each vertex carries its decoded scalar parameter `t` and
    /// rasterization interpolates `t` per pixel before evaluating `/Function`
    /// (ISO 32000-1 §8.7.4.5.5–§8.7.4.5.8).
    Mesh {
        triangles: Vec<MeshTriangle>,
        parametric: Option<MeshParametricEval>,
    },
}

/// All vertices of a mesh use the same variant, selected by its `/Function`.
#[derive(Debug, Clone, Copy)]
pub enum MeshColor {
    Rgb([f32; 3]),
    /// Preserve decoded precision at discontinuities in stitching functions.
    Parameter(f64),
}

/// A mesh-shading vertex with page-space position and colour or parameter.
#[derive(Debug, Clone, Copy)]
pub struct MeshVertex {
    pub x: f32,
    pub y: f32,
    pub color: MeshColor,
}

/// A mesh-shading triangle (three Gouraud-shaded vertices).
#[derive(Debug, Clone, Copy)]
pub struct MeshTriangle {
    pub v: [MeshVertex; 3],
}

impl ShadingDef {
    /// Size the image for one full pass of a parametric mesh. Overlapping
    /// triangles still pay the per-evaluation cost during rasterization.
    pub(crate) fn fit_raster_to_budget(&self, w: u32, h: u32) -> (u32, u32) {
        let ShadingKind::Mesh {
            parametric: Some(eval),
            ..
        } = &self.kind
        else {
            return (w, h);
        };
        let samples = (MAX_MESH_PARAMETRIC_WORK / eval.work_per_eval()).max(1);
        let pixels = u64::from(w) * u64::from(h);
        if pixels <= samples {
            return (w, h);
        }
        let scale = (samples as f64 / pixels as f64).sqrt();
        // If the shorter axis rounds up to one pixel, the longer axis alone
        // must fit the sample allowance.
        let fit = |n: u32| ((f64::from(n) * scale) as u32).clamp(1, samples as u32);
        (fit(w), fit(h))
    }

    pub(crate) fn produces_no_marks(&self) -> bool {
        matches!(&self.kind, ShadingKind::Function { sampler, .. } if sampler.sample.is_none())
    }

    /// Approximate bytes retained by the LUT, mesh triangles and function samplers.
    pub fn heap_bytes(&self) -> usize {
        let extra = match &self.kind {
            ShadingKind::Mesh {
                triangles,
                parametric,
            } => triangles
                .capacity()
                .saturating_mul(std::mem::size_of::<MeshTriangle>())
                .saturating_add(
                    parametric
                        .as_ref()
                        .map_or(0, MeshParametricEval::heap_bytes),
                ),
            ShadingKind::Function { heap_bytes, .. } => *heap_bytes,
            _ => 0,
        };
        std::mem::size_of::<Self>()
            .saturating_add(
                self.lut
                    .capacity()
                    .saturating_mul(std::mem::size_of::<[f32; 3]>()),
            )
            .saturating_add(
                self.stops
                    .capacity()
                    .saturating_mul(std::mem::size_of::<GradientStop>()),
            )
            .saturating_add(extra)
    }

    /// Convert an axial (Type 2) or radial (Type 3) shading into a native
    /// [`GradientPaint`] when `self.stops` is available and `/Extend` covers
    /// the entire painted `region` (so pad spread is exact per ISO 32000-1
    /// §8.7.4.5.3–§8.7.4.5.4). Returns `None` when the exact raster path is
    /// required (unextended regions, non-nested radial cones, Type 1, meshes).
    ///
    /// Extend-coverage and concentric/nested radial rules follow
    /// `hayro-interpret`'s `gradient.rs`.
    pub fn as_gradient_paint(&self, region: Rect) -> Option<Arc<GradientPaint>> {
        if self.stops.len() < 2 {
            return None;
        }
        let inv = self.to_page.inverse()?;
        let r = region.normalize();
        if !r.x0.is_finite()
            || !r.y0.is_finite()
            || !r.x1.is_finite()
            || !r.y1.is_finite()
            || r.width() <= 0.0
            || r.height() <= 0.0
        {
            return None;
        }
        let quad = [
            zpdf_core::Point::new(r.x0, r.y0).transform(&inv),
            zpdf_core::Point::new(r.x1, r.y0).transform(&inv),
            zpdf_core::Point::new(r.x1, r.y1).transform(&inv),
            zpdf_core::Point::new(r.x0, r.y1).transform(&inv),
        ];
        if quad.iter().any(|p| !p.x.is_finite() || !p.y.is_finite()) {
            return None;
        }

        match self.kind {
            ShadingKind::Axial { x0, y0, x1, y1 } => {
                let dx = x1 - x0;
                let dy = y1 - y0;
                let length = dx.hypot(dy);
                if !length.is_finite() || length == 0.0 {
                    return None;
                }
                let mut min_t = f64::INFINITY;
                let mut max_t = f64::NEG_INFINITY;
                for p in &quad {
                    let t = ((p.x - x0) * (dx / length) + (p.y - y0) * (dy / length)) / length;
                    if !t.is_finite() {
                        return None;
                    }
                    min_t = min_t.min(t);
                    max_t = max_t.max(t);
                }
                if (!self.extend_start && min_t < 0.0) || (!self.extend_end && max_t > 1.0) {
                    return None;
                }
                // Compose in f64 before SVG formatting or f32 conversion can
                // collapse the endpoints. The second column follows a line of
                // constant colour, so its scale is arbitrary even under shear.
                let mut transform = self.to_page.concat(&Matrix::new(dx, dy, -dy, dx, x0, y0));
                let cross = transform.c.hypot(transform.d);
                transform.c /= cross;
                transform.d /= cross;
                transform.inverse()?;
                Some(Arc::new(GradientPaint {
                    kind: GradientKind::Linear {
                        x0: 0.0,
                        y0: 0.0,
                        x1: 1.0,
                        y1: 0.0,
                    },
                    transform,
                    stops: self.stops.clone(),
                }))
            }
            ShadingKind::Radial {
                x0,
                y0,
                r0,
                x1,
                y1,
                r1,
            } => {
                if ![x0, y0, r0, x1, y1, r1].iter().all(|v| v.is_finite())
                    || r0 < 0.0
                    || r1 < 0.0
                    || (r0 <= RADIAL_EPSILON && r1 <= RADIAL_EPSILON)
                {
                    return None;
                }
                let dist = (x1 - x0).hypot(y1 - y0);
                if !dist.is_finite()
                    || (dist <= RADIAL_EPSILON && (r1 - r0).abs() <= RADIAL_EPSILON)
                {
                    return None;
                }
                let quad_aabb = quad_bounds(&quad);
                if dist == 0.0 && r0 > r1 + RADIAL_EPSILON {
                    // Concentric reversed (outer -> inner): swapping radii and
                    // reversing stops is an exact identity and ensures r1' > 0
                    // for SVG `<radialGradient>` and `tiny-skia`.
                    let inner_ok = self.extend_end || circle_outside_aabb(x0, y0, r1, quad_aabb);
                    let outer_ok = self.extend_start || circle_covers_quad(x0, y0, r0, &quad);
                    if !inner_ok || !outer_ok {
                        return None;
                    }
                    let stops = self
                        .stops
                        .iter()
                        .rev()
                        .map(|s| GradientStop {
                            offset: (1.0 - s.offset).clamp(0.0, 1.0),
                            color: s.color,
                        })
                        .collect();
                    Some(Arc::new(GradientPaint {
                        kind: GradientKind::Radial {
                            x0,
                            y0,
                            r0: r1,
                            x1: x0,
                            y1: y0,
                            r1: r0,
                        },
                        transform: self.to_page,
                        stops,
                    }))
                } else if dist + r0 <= r1 - RADIAL_EPSILON && r1 > RADIAL_EPSILON {
                    // Start circle strictly inside end circle: PDF, tiny-skia,
                    // and SVG `<radialGradient>` agree identically everywhere
                    // when extends cover the painted region.
                    let start_ok = self.extend_start || circle_outside_aabb(x0, y0, r0, quad_aabb);
                    let end_ok = self.extend_end || circle_covers_quad(x1, y1, r1, &quad);
                    if !start_ok || !end_ok {
                        return None;
                    }
                    Some(Arc::new(GradientPaint {
                        kind: GradientKind::Radial {
                            x0,
                            y0,
                            r0,
                            x1,
                            y1,
                            r1,
                        },
                        transform: self.to_page,
                        stops: self.stops.clone(),
                    }))
                } else {
                    None
                }
            }
            ShadingKind::Function { .. } | ShadingKind::Mesh { .. } => None,
        }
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
        self.fit_raster_to_budget(w, h)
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
            ShadingKind::Function { .. } if self.background.is_none() => self.coords_bounds()?,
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
            ShadingKind::Mesh { triangles, .. } => {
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
/// The interpreter paints pattern backgrounds and clips the shading to its
/// `/BBox` in the display list so edges are antialiased at device resolution.
/// Returns `None` for a singular transform or an exceeded pixel or work limit.
pub fn rasterize(def: &ShadingDef, region: Rect, w: u32, h: u32) -> Option<Vec<u8>> {
    // Mesh shadings carry their own page-space geometry — rasterize the
    // triangles directly instead of inverse-mapping a parametric ramp.
    if let ShadingKind::Mesh {
        triangles,
        parametric,
    } = &def.kind
    {
        return rasterize_mesh(triangles, parametric.as_ref(), region, w, h);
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
        return rasterize_function(
            *domain,
            &def.to_page.concat(matrix),
            sampler,
            def.background,
            region,
            w,
            h,
        );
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
    background: Option<[f32; 3]>,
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
            None => background,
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

/// Gouraud- or parametric-rasterize page-space `triangles` into a `w`×`h`
/// premultiplied-RGBA buffer covering page-space `region` (row 0 = top). Every
/// covered pixel is opaque, so straight RGB equals premultiplied.
fn rasterize_mesh(
    triangles: &[MeshTriangle],
    parametric: Option<&MeshParametricEval>,
    region: Rect,
    w: u32,
    h: u32,
) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; rgba_len(w, h)?];
    let (rw, rh) = (region.width(), region.height());
    if rw <= 0.0 || rh <= 0.0 || w == 0 || h == 0 {
        return Some(buf);
    }
    let to_px = |x: f32, y: f32| {
        (
            (x as f64 - region.x0) / rw * w as f64,
            (region.y1 - y as f64) / rh * h as f64,
        )
    };
    // Each triangle scans its clipped bounding box, so a mesh of large
    // overlapping triangles costs far more than its triangle count suggests.
    // Real meshes cover the raster a few times over; stop past a budget.
    let budget = u64::from(w) * u64::from(h) * MESH_COVERAGE_BUDGET;
    let mut scanned = 0u64;
    let mut remaining_work = MAX_MESH_PARAMETRIC_WORK;
    for tri in triangles {
        let Some(tri_scanned) =
            raster_triangle(&mut buf, w, h, tri, parametric, &mut remaining_work, &to_px)
        else {
            tracing::warn!(
                "mesh shading exceeded parametric evaluation work budget ({MAX_MESH_PARAMETRIC_WORK}); dropping"
            );
            return None;
        };
        scanned = scanned.saturating_add(tri_scanned);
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
/// Aggregate weighted evaluation-work ceiling for parametric `/Function` mesh
/// shadings so adversarial Type 4 calculator functions cannot stall rasterization.
const MAX_MESH_PARAMETRIC_WORK: u64 = 16_000_000;

fn rgba_len(w: u32, h: u32) -> Option<usize> {
    let pixels = u64::from(w).checked_mul(u64::from(h))?;
    if pixels > MAX_RASTER_PIXELS {
        return None;
    }
    usize::try_from(pixels.checked_mul(4)?).ok()
}

/// Scanline-fill one triangle with barycentric RGB or parametric `/Function`
/// interpolation. The top-left fill rule ensures pixels on a shared edge are
/// painted by exactly one of the two adjacent triangles (no seams, no double
/// blend). Returns the number of pixels scanned (the triangle's bounding box
/// within the raster).
fn raster_triangle(
    buf: &mut [u8],
    w: u32,
    h: u32,
    tri: &MeshTriangle,
    parametric: Option<&MeshParametricEval>,
    remaining_work: &mut u64,
    to_px: &impl Fn(f32, f32) -> (f64, f64),
) -> Option<u64> {
    use MeshColor::{Parameter, Rgb};
    let p = tri.v.map(|v| to_px(v.x, v.y));
    let (c, parameters) = match (tri.v.map(|v| v.color), parametric) {
        ([Rgb(a), Rgb(b), Rgb(c)], None) => ([a, b, c], None),
        ([Parameter(a), Parameter(b), Parameter(c)], Some(eval)) => {
            ([[0.0; 3]; 3], Some((eval, a, b - a, c - a)))
        }
        _ => return Some(0), // Inconsistent vertex data in a caller-built mesh.
    };
    // Scan only pixels whose centres lie in the closed bounding box.
    // Rounding out to whole pixels charges every subpixel triangle at
    // least once, even when a resized raster cannot sample it at all.
    let candidates = |a: f64, b: f64, c: f64, limit: u32| {
        let first = (a.min(b).min(c) - 0.5).ceil();
        let end = (a.max(b).max(c) - 0.5).floor() + 1.0;
        (first as u32).min(limit)..(end as u32).min(limit)
    };
    let xs = candidates(p[0].0, p[1].0, p[2].0, w);
    let ys = candidates(p[0].1, p[1].1, p[2].1, h);
    let area = edge(p[0], p[1], p[2]);
    if xs.is_empty() || ys.is_empty() || !area.is_finite() || area.abs() < 1e-7 {
        return Some(0);
    }
    let scanned = xs.len() as u64 * ys.len() as u64;
    let inv = 1.0 / area;
    // Account for opposite winding so only one triangle owns a shared edge.
    let tl = |a: (f64, f64), b: (f64, f64)| -> bool {
        (a.1 > b.1 || (a.1 == b.1 && a.0 < b.0)) == (area > 0.0)
    };
    let (tl0, tl1, tl2) = (tl(p[1], p[2]), tl(p[2], p[0]), tl(p[0], p[1]));
    for y in ys {
        // One-entry per-row cache avoids re-evaluating `/Function` on constant
        // parameter spans.
        let mut row_cache: Option<(u64, [f32; 3])> = None;
        for x in xs.clone() {
            let s = (x as f64 + 0.5, y as f64 + 0.5);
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
            let [r, g, bl] = if let Some((eval, base, d1, d2)) = parameters {
                let t = base + (w1 * inv) * d1 + (w2 * inv) * d2;
                let bits = t.to_bits();
                match row_cache {
                    Some((prev_bits, rgb)) if prev_bits == bits => rgb,
                    _ => {
                        let cost = eval.work_per_eval();
                        if *remaining_work < cost {
                            return None;
                        }
                        *remaining_work -= cost;
                        let rgb = eval.eval(t);
                        row_cache = Some((bits, rgb));
                        rgb
                    }
                }
            } else {
                let [b0, b1, b2] = [w0, w1, w2].map(|w| (w * inv) as f32);
                [
                    b0 * c[0][0] + b1 * c[1][0] + b2 * c[2][0],
                    b0 * c[0][1] + b1 * c[1][1] + b2 * c[2][1],
                    b0 * c[0][2] + b1 * c[1][2] + b2 * c[2][2],
                ]
            };
            let o = ((y as usize) * (w as usize) + x as usize) * 4;
            buf[o] = (r.clamp(0.0, 1.0) * 255.0).round() as u8;
            buf[o + 1] = (g.clamp(0.0, 1.0) * 255.0).round() as u8;
            buf[o + 2] = (bl.clamp(0.0, 1.0) * 255.0).round() as u8;
            buf[o + 3] = 255;
        }
    }
    Some(scanned)
}

/// Signed area (×2) of triangle `a,b,c` — the edge function for `c` against `a→b`.
#[inline]
fn edge(a: (f64, f64), b: (f64, f64), c: (f64, f64)) -> f64 {
    (b.0 - a.0) * (c.1 - a.1) - (b.1 - a.1) * (c.0 - a.0)
}

fn quad_bounds(quad: &[zpdf_core::Point; 4]) -> Rect {
    let mut x0 = f64::INFINITY;
    let mut y0 = f64::INFINITY;
    let mut x1 = f64::NEG_INFINITY;
    let mut y1 = f64::NEG_INFINITY;
    for p in quad {
        x0 = x0.min(p.x);
        y0 = y0.min(p.y);
        x1 = x1.max(p.x);
        y1 = y1.max(p.y);
    }
    Rect::new(x0, y0, x1, y1)
}

fn circle_covers_quad(cx: f64, cy: f64, r: f64, quad: &[zpdf_core::Point; 4]) -> bool {
    if r < 0.0 {
        return false;
    }
    let r_sq = r * r;
    quad.iter().all(|p| {
        let dx = p.x - cx;
        let dy = p.y - cy;
        dx * dx + dy * dy <= r_sq
    })
}

fn circle_outside_aabb(cx: f64, cy: f64, r: f64, aabb: Rect) -> bool {
    if r <= 0.0 {
        return true;
    }
    let qx = cx.clamp(aabb.x0, aabb.x1);
    let qy = cy.clamp(aabb.y0, aabb.y1);
    let dx = qx - cx;
    let dy = qy - cy;
    dx * dx + dy * dy >= r * r
}

#[inline]
fn rgb_error(a: [f32; 3], b: [f32; 3]) -> f32 {
    (a[0] - b[0])
        .abs()
        .max((a[1] - b[1]).abs())
        .max((a[2] - b[2]).abs())
}

#[inline]
fn lerp_rgb(a: [f32; 3], b: [f32; 3], t: f32) -> [f32; 3] {
    [
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    ]
}

fn rgb_to_stop(offset: f64, rgb: [f32; 3]) -> GradientStop {
    GradientStop {
        offset: (offset as f32).clamp(0.0, 1.0),
        color: Color::rgb(
            rgb[0].clamp(0.0, 1.0),
            rgb[1].clamp(0.0, 1.0),
            rgb[2].clamp(0.0, 1.0),
        ),
    }
}

/// Approximate a 1-D shading colour function over `domain` with sRGB colour
/// stops within per-channel `tolerance`, honoring Type 3 stitching breakpoints
/// (including discontinuities across pieces). Modeled after `hayro-interpret`'s
/// `gradient.rs`.
///
/// Returns `None` if the stop count exceeds [`MAX_GRADIENT_STOPS`] before
/// converging, letting the caller fall back to exact per-pixel rasterization.
pub fn approximate_gradient_stops(
    mut sample: impl FnMut(f64) -> [f32; 3],
    domain: [f64; 2],
    stitching_bounds: &[f64],
    tolerance: f32,
) -> Option<Vec<GradientStop>> {
    let tolerance = tolerance.max(0.0);
    let [d0, d1] = domain;
    if !d0.is_finite() || !d1.is_finite() {
        return None;
    }
    let dt = d1 - d0;
    if dt.abs() < 1e-12 {
        let c = sample(d0);
        return Some(vec![rgb_to_stop(0.0, c), rgb_to_stop(1.0, c)]);
    }

    let mut normalized: Vec<f64> = stitching_bounds
        .iter()
        .filter_map(|&b| {
            let u = (b - d0) / dt;
            (u.is_finite() && u > 1e-9 && u < 1.0 - 1e-9).then_some(u)
        })
        .collect();
    normalized.sort_by(f64::total_cmp);
    normalized.dedup_by(|a, b| (*a - *b).abs() <= 1e-9);

    let mut bounds = Vec::with_capacity(normalized.len() + 2);
    bounds.push(0.0);
    bounds.extend(normalized);
    bounds.push(1.0);

    let mut stops: Vec<GradientStop> = Vec::with_capacity(bounds.len() * 2);
    let num_pieces = bounds.len() - 1;
    for (piece_idx, piece) in bounds.windows(2).enumerate() {
        let u0 = piece[0];
        let u1 = piece[1];
        let start_rgb = sample(d0 + u0 * dt);
        let end_u_sample = if piece_idx + 1 < num_pieces {
            // Sample just inside the left piece so discontinuous stitching
            // functions emit a hard step pair at `u1`.
            u1 - (u1 - u0) * 1e-6
        } else {
            u1
        };
        let end_rgb = sample(d0 + end_u_sample * dt);

        let push_start = match stops.last() {
            None => true,
            Some(prev) => rgb_error([prev.color.r, prev.color.g, prev.color.b], start_rgb) > 1e-4,
        };
        if push_start {
            if stops.len() >= MAX_GRADIENT_STOPS {
                return None;
            }
            stops.push(rgb_to_stop(u0, start_rgb));
        }

        if !subdivide_gradient_interval(
            &mut sample,
            &mut stops,
            d0,
            dt,
            (u0, start_rgb),
            (u1, end_rgb),
            tolerance,
            0,
        ) {
            return None;
        }
    }

    if stops.len() < 2 {
        let c = sample(d1);
        stops.push(rgb_to_stop(1.0, c));
    }
    Some(stops)
}

/// A periodic sampled function can agree at every subdivision probe while
/// hiding peaks between probes. Check the existing raster samples in one
/// pass, using the last stop at a discontinuity.
pub(crate) fn gradient_matches_lut(stops: &[GradientStop], lut: &[[f32; 3]]) -> bool {
    if stops.len() < 2 || lut.len() < 2 {
        return false;
    }
    let rgb = |s: &GradientStop| [s.color.r, s.color.g, s.color.b];
    let mut left = 0;
    lut.iter().enumerate().all(|(i, &expected)| {
        let t = i as f32 / (lut.len() - 1) as f32;
        while left + 1 < stops.len() && stops[left + 1].offset <= t {
            left += 1;
        }
        let a = &stops[left];
        let actual = if let Some(b) = stops.get(left + 1) {
            lerp_rgb(rgb(a), rgb(b), (t - a.offset) / (b.offset - a.offset))
        } else {
            rgb(a)
        };
        rgb_error(actual, expected) <= GRADIENT_STOP_TOLERANCE
    })
}

#[allow(clippy::too_many_arguments)]
fn subdivide_gradient_interval(
    sample: &mut impl FnMut(f64) -> [f32; 3],
    stops: &mut Vec<GradientStop>,
    d0: f64,
    dt: f64,
    start: (f64, [f32; 3]),
    end: (f64, [f32; 3]),
    tolerance: f32,
    depth: u8,
) -> bool {
    let du = end.0 - start.0;
    let u25 = start.0 + du * 0.25;
    let u50 = start.0 + du * 0.5;
    let u75 = start.0 + du * 0.75;

    let c25 = sample(d0 + u25 * dt);
    let c50 = sample(d0 + u50 * dt);
    let c75 = sample(d0 + u75 * dt);

    let within_tol = rgb_error(c25, lerp_rgb(start.1, end.1, 0.25)) <= tolerance
        && rgb_error(c50, lerp_rgb(start.1, end.1, 0.5)) <= tolerance
        && rgb_error(c75, lerp_rgb(start.1, end.1, 0.75)) <= tolerance;

    if within_tol {
        if stops.len() >= MAX_GRADIENT_STOPS {
            return false;
        }
        stops.push(rgb_to_stop(end.0, end.1));
        return true;
    }

    if depth >= MAX_GRADIENT_SUBDIVISION_DEPTH {
        return false;
    }
    subdivide_gradient_interval(
        sample,
        stops,
        d0,
        dt,
        start,
        (u50, c50),
        tolerance,
        depth + 1,
    ) && subdivide_gradient_interval(sample, stops, d0, dt, (u50, c50), end, tolerance, depth + 1)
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
            stops: vec![
                GradientStop {
                    offset: 0.0,
                    color: Color::black(),
                },
                GradientStop {
                    offset: 1.0,
                    color: Color::white(),
                },
            ],
            extend_start: extend.0,
            extend_end: extend.1,
            to_page: Matrix::identity(),
            bbox: None,
            background: None,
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
                    color: MeshColor::Rgb([1.0, 0.0, 0.0]),
                },
                MeshVertex {
                    x: 1.0,
                    y: 0.0,
                    color: MeshColor::Rgb([0.0, 1.0, 0.0]),
                },
                MeshVertex {
                    x: 0.0,
                    y: 1.0,
                    color: MeshColor::Rgb([0.0, 0.0, 1.0]),
                },
            ],
        };
        let def = ShadingDef {
            kind: ShadingKind::Mesh {
                triangles: vec![tri],
                parametric: None,
            },
            lut: vec![[0.33, 0.33, 0.33]],
            stops: Vec::new(),
            extend_start: false,
            extend_end: false,
            to_page: Matrix::identity(),
            bbox: None,
            background: None,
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
    fn mesh_fallback_samples_the_whole_mesh_with_bounded_work() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tri = |t| MeshTriangle {
            v: [MeshVertex {
                x: 0.0,
                y: 0.0,
                color: MeshColor::Parameter(t),
            }; 3],
        };
        let mut mesh = vec![tri(0.0); 1_024];
        mesh[512..].fill(tri(1.0));
        for (cost, expected_calls) in [(1, 256), (8_192, 8), (u64::MAX, 0)] {
            let calls = Arc::new(AtomicUsize::new(0));
            let counter = calls.clone();
            let eval = MeshParametricEval::with_accounting(
                move |t| {
                    counter.fetch_add(1, Ordering::Relaxed);
                    [t as f32; 3]
                },
                0,
                cost,
            );
            assert_eq!(eval.sampled_mean(&mesh), [0.5; 3]);
            assert_eq!(calls.load(Ordering::Relaxed), expected_calls);
        }

        let mut repeated = tri(0.0);
        repeated.v[0].color = MeshColor::Parameter(1.0);
        mesh.fill(repeated);
        let eval = MeshParametricEval::new(|t| [t as f32; 3]);
        assert!((eval.sampled_mean(&mesh)[0] - 1.0 / 3.0).abs() < 0.01);
    }

    #[test]
    fn thin_mesh_fits_the_work_budget_but_overdraw_still_stops() {
        let tri = MeshTriangle {
            v: [(-1.0, -1.0), (4.0, -1.0), (-1.0, 4.0)].map(|(x, y)| MeshVertex {
                x,
                y,
                color: MeshColor::Parameter(f64::from(x)),
            }),
        };
        let eval =
            MeshParametricEval::with_accounting(|_| [1.0; 3], 0, MAX_MESH_PARAMETRIC_WORK / 4);
        let mut def = ramp_def(
            ShadingKind::Mesh {
                triangles: vec![tri],
                parametric: Some(eval),
            },
            (false, false),
        );
        assert_eq!(def.fit_raster_to_budget(768, 1), (4, 1));
        assert_eq!(def.fit_raster_to_budget(1, 768), (1, 4));
        assert_eq!(def.fit_raster_to_budget(2, 2), (2, 2));
        let region = Rect::new(0.0, 0.0, 1.0, 1.0);
        assert!(rasterize(&def, region, 4, 1).is_some());
        if let ShadingKind::Mesh { triangles, .. } = &mut def.kind {
            triangles.push(tri);
        }
        assert!(rasterize(&def, region, 4, 1).is_none());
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
                    color: MeshColor::Rgb(rgb),
                },
                MeshVertex {
                    x: 30.0,
                    y: -10.0,
                    color: MeshColor::Rgb(rgb),
                },
                MeshVertex {
                    x: -10.0,
                    y: 30.0,
                    color: MeshColor::Rgb(rgb),
                },
            ],
        };
        let mut triangles = vec![tri([1.0, 0.0, 0.0]); MESH_COVERAGE_BUDGET as usize + 1];
        triangles.extend(std::iter::repeat_n(tri([0.0, 1.0, 0.0]), 100_000));
        let def = ShadingDef {
            kind: ShadingKind::Mesh {
                triangles,
                parametric: None,
            },
            lut: vec![[0.0, 0.0, 0.0]],
            stops: Vec::new(),
            extend_start: false,
            extend_end: false,
            to_page: Matrix::identity(),
            bbox: None,
            background: None,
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
        def.background = Some([1.0, 0.0, 0.0]);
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
            stops: Vec::new(),
            extend_start: false,
            extend_end: false,
            to_page: Matrix::identity(),
            bbox: None,
            background: None,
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

    #[test]
    fn approximate_gradient_stops_honors_stitching_discontinuity_and_tolerance() {
        // Non-linear ramp on [0, 0.5) (t^2 red) with a hard step at 0.5 to pure blue on [0.5, 1.0].
        let sample = |t: f64| -> [f32; 3] {
            if t < 0.5 {
                let u = (t * 2.0) as f32;
                [u * u, 0.0, 0.0]
            } else {
                [0.0, 0.0, 1.0]
            }
        };
        let stops = approximate_gradient_stops(sample, [0.0, 1.0], &[0.5], GRADIENT_STOP_TOLERANCE)
            .expect("stops");
        assert!(
            stops.len() >= 4,
            "expected subdivided curve + step stops, got {}",
            stops.len()
        );
        // Verify hard step at 0.5: red on left, blue on right.
        let at_half: Vec<_> = stops
            .iter()
            .filter(|s| (s.offset - 0.5).abs() < 1e-4)
            .collect();
        assert_eq!(
            at_half.len(),
            2,
            "discontinuous stitching bound must emit a step pair"
        );
        assert!(at_half[0].color.r > 0.99 && at_half[0].color.b < 0.01);
        assert!(at_half[1].color.r < 0.01 && at_half[1].color.b > 0.99);
        // Check approximation error <= tolerance on the curved half [0, 0.49].
        for i in 0..50 {
            let t = i as f64 * 0.01;
            let expected = sample(t);
            let pair = stops
                .windows(2)
                .find(|w| t as f32 >= w[0].offset - 1e-6 && t as f32 <= w[1].offset + 1e-6)
                .expect("interval");
            let span = (pair[1].offset - pair[0].offset).max(1e-6);
            let f = ((t as f32 - pair[0].offset) / span).clamp(0.0, 1.0);
            let approx_r = pair[0].color.r + (pair[1].color.r - pair[0].color.r) * f;
            assert!(
                (approx_r - expected[0]).abs() <= GRADIENT_STOP_TOLERANCE + 1e-3,
                "t={t}: approx={approx_r} expected={}",
                expected[0]
            );
        }
    }

    #[test]
    fn gradient_declines_unresolved_discontinuity_at_depth_limit() {
        let sample = |t: f64| if t < 1.0 / 3.0 { [0.0; 3] } else { [1.0; 3] };
        assert!(
            approximate_gradient_stops(sample, [0.0, 1.0], &[], GRADIENT_STOP_TOLERANCE).is_none()
        );
    }

    #[test]
    fn linear_gradient_composes_extreme_endpoints_before_backend_conversion() {
        for (x0, x1, scale) in [
            (0.0, 0.0004, 250_000.0),
            (16_777_216.0, 16_777_217.0, 100.0),
        ] {
            let mut def = ramp_def(
                ShadingKind::Axial {
                    x0,
                    y0: 0.0,
                    x1,
                    y1: 0.0,
                },
                (true, true),
            );
            def.to_page = Matrix::new(scale, 0.0, 0.0, 1.0, -scale * x0, 0.0);
            let grad = def
                .as_gradient_paint(Rect::new(0.0, 0.0, 100.0, 100.0))
                .unwrap();
            assert_eq!(
                grad.kind,
                GradientKind::Linear {
                    x0: 0.0,
                    y0: 0.0,
                    x1: 1.0,
                    y1: 0.0
                }
            );
            assert_eq!(grad.transform, Matrix::new(100.0, 0.0, 0.0, 1.0, 0.0, 0.0));
        }

        let mut def = ramp_def(
            ShadingKind::Axial {
                x0: 1.0,
                y0: 2.0,
                x1: 4.0,
                y1: 6.0,
            },
            (true, true),
        );
        def.to_page = Matrix::new(2.0, 0.25, -1.0, 1.0, 7.0, 8.0);
        let grad = def
            .as_gradient_paint(Rect::new(0.0, 0.0, 100.0, 100.0))
            .unwrap();
        // A displacement perpendicular to the ramp keeps the same parameter.
        let p = zpdf_core::Point::new(2.5 - 4.0, 4.0 + 3.0).transform(&def.to_page);
        assert!((p.transform(&grad.transform.inverse().unwrap()).x - 0.5).abs() < 1e-12);
    }

    #[test]
    fn radial_gradient_preserves_magnified_unextended_inner_hole() {
        for (r0, r1, extend) in [(1e-6, 1e-4, (false, true)), (1e-4, 1e-6, (true, false))] {
            let mut def = ramp_def(
                ShadingKind::Radial {
                    x0: 0.0,
                    y0: 0.0,
                    r0,
                    x1: 0.0,
                    y1: 0.0,
                    r1,
                },
                extend,
            );
            def.to_page = Matrix::new(1e7, 0.0, 0.0, 1e7, 0.0, 0.0);
            assert!(def
                .as_gradient_paint(Rect::new(-20.0, -20.0, 20.0, 20.0))
                .is_none());
            assert!(def
                .as_gradient_paint(Rect::new(11.0, 0.0, 20.0, 20.0))
                .is_some());
        }
    }

    #[test]
    fn as_gradient_paint_enforces_extend_and_normalizes_concentric_radial() {
        let region = Rect::new(0.0, 0.0, 100.0, 100.0);

        // Axial with Extend [false false] exposed outside [20, 80] must decline.
        let unextended = ramp_def(
            ShadingKind::Axial {
                x0: 20.0,
                y0: 0.0,
                x1: 80.0,
                y1: 0.0,
            },
            (false, false),
        );
        assert!(unextended.as_gradient_paint(region).is_none());
        // Inside [20, 80], the same unextended shading is covered and accepted.
        assert!(unextended
            .as_gradient_paint(Rect::new(25.0, 0.0, 75.0, 100.0))
            .is_some());

        // Concentric reversed radial (r0 = 60 -> r1 = 0) swaps radii and reverses stops.
        let rev_radial = ramp_def(
            ShadingKind::Radial {
                x0: 50.0,
                y0: 50.0,
                r0: 60.0,
                x1: 50.0,
                y1: 50.0,
                r1: 0.0,
            },
            (true, true),
        );
        let grad = rev_radial
            .as_gradient_paint(region)
            .expect("concentric reversed");
        match grad.kind {
            GradientKind::Radial { r0, r1, .. } => {
                assert_eq!(r0, 0.0);
                assert_eq!(r1, 60.0);
            }
            other => panic!("expected radial, got {other:?}"),
        }
        assert!(grad.stops[0].color.r > 0.99 && grad.stops.last().unwrap().color.r < 0.01);

        // Non-nested radial cone (start outside end) declines for exact rasterizer.
        let cone = ramp_def(
            ShadingKind::Radial {
                x0: 10.0,
                y0: 50.0,
                r0: 20.0,
                x1: 80.0,
                y1: 50.0,
                r1: 20.0,
            },
            (true, true),
        );
        assert!(cone.as_gradient_paint(region).is_none());
    }
}
