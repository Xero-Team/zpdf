//! Complete page semantics shared by library consumers and export frontends.
use crate::{
    ContentInterpreter, DisplayList, FontCache, IccCache, ImageCache, InterpretStats, PdfDocument,
    Result,
};

#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub struct PageInterpretOptions {
    /// Include stored and synthesized annotation/form appearances.
    pub include_annotations: bool,
    /// Optional destination raster scale for decoded-image downsampling.
    pub image_downscale: Option<f32>,
    /// Optional destination raster scale for scale-exact covering-rectangle
    /// clip elision (pass `CpuRenderer::raster_scale`). Output is byte-identical
    /// while within the CPU backend's clip mask-memory and pixel-work budgets;
    /// avoiding redundant masks lets later genuine clips stay within budget.
    pub clip_elision_scale: Option<f32>,
    /// Optional destination render scale (device pixels per page-space point)
    /// for DPI-aware shading rasterization (`sh` and `PatternType 2` shading
    /// patterns). `None` preserves the legacy scale-independent 768 px cap.
    pub shading_scale: Option<f32>,
    /// Optional destination render scale (device pixels per page-space point)
    /// for capping finer `/SMask` and `/Mask` colour-layer upsampling at the
    /// draw's device-pixel size. This can change pixels near colour edges.
    /// `None` keeps full mask resolution even when `image_downscale` is set.
    pub mask_upsample_scale: Option<f32>,
    /// Enable per-category interpreter work-timing clocks (`InterpretStats`).
    /// Off by default so hot rendering and timed benchmarks do not pay the
    /// per-operator clock overhead.
    pub work_timing: bool,
}
impl Default for PageInterpretOptions {
    fn default() -> Self {
        Self {
            include_annotations: true,
            image_downscale: None,
            clip_elision_scale: None,
            shading_scale: None,
            mask_upsample_scale: None,
            work_timing: false,
        }
    }
}

impl PageInterpretOptions {
    /// Build options matching the production CPU rasterization pipeline
    /// (shared by `zpdf-cli`, `zpdf-wasm`, and `zpdf-benches`).
    ///
    /// Pass `raster_scale` from `CpuRenderer::raster_scale(page_box, scale)`
    /// for CPU rasterization, or `None` when targeting a non-CPU backend
    /// (such as wgpu) where image pre-downscaling and CPU clip elision are
    /// disabled while DPI-aware shading and mask upsampling caps still track
    /// `scale`.
    pub fn for_cpu_raster(raster_scale: Option<f32>, scale: f32) -> Self {
        Self {
            include_annotations: true,
            image_downscale: raster_scale,
            clip_elision_scale: raster_scale,
            shading_scale: raster_scale.or(Some(scale)),
            mask_upsample_scale: raster_scale.or(Some(scale)),
            work_timing: false,
        }
    }
}

/// Owned drawing resources. Keep these alive with the display list.
#[non_exhaustive]
pub struct InterpretedPage {
    pub display_list: DisplayList,
    pub fonts: FontCache,
    pub images: ImageCache,
    pub stats: InterpretStats,
    pub content_bytes: usize,
}

impl InterpretedPage {
    /// Reject a known partial result before publishing or exporting it.
    pub fn ensure_complete(&self) -> Result<()> {
        self.stats.diagnostics.ensure_complete()
    }
    pub fn is_complete(&self) -> bool {
        self.stats.diagnostics.is_complete()
    }
}

/// Interpret a page with rotation, annotations, default layer visibility,
/// output intents, font fallback and the document's limits applied.
pub fn interpret_page(
    doc: &PdfDocument,
    index: usize,
    options: PageInterpretOptions,
) -> Result<InterpretedPage> {
    interpret_page_with_cache(doc, index, options, &mut IccCache::new())
}

/// Like [`interpret_page`], reusing ICC transforms across pages.
pub fn interpret_page_with_cache(
    doc: &PdfDocument,
    index: usize,
    options: PageInterpretOptions,
    colors: &mut IccCache,
) -> Result<InterpretedPage> {
    let page = doc.page(index)?;
    let (content, mut diagnostics) = doc.page_content_with_diagnostics(&page)?;
    let mut fonts = doc.load_page_fonts(&page);
    let mut images = ImageCache::new();
    let annotations = if options.include_annotations {
        let annotations = doc.page_annotations(&page);
        diagnostics.malformed_content = diagnostics.malformed_content.saturating_add(
            page.annots
                .len()
                .saturating_sub(annotations.len())
                .min(u32::MAX as usize) as u32,
        );
        annotations
    } else {
        Vec::new()
    };
    let layers = doc.oc_config();
    let output_intent = crate::output_intent_cmyk_profile(
        doc.file(),
        doc.page_output_intents(&page),
        &doc.output_intents(),
        colors,
    );
    let mut interpreter = ContentInterpreter::new(page.effective_box())
        .with_page_rotation(page.rotate)
        .with_page_user_unit(page.user_unit)
        .with_document(doc.file(), &page.resources)
        .with_fonts(&mut fonts)
        .with_shared_fonts(doc)
        .with_images(&mut images)
        .with_colors(colors)
        .with_annotations(&annotations)
        .with_work_timing(options.work_timing);
    if let Some(layers) = &layers {
        interpreter = interpreter.with_optional_content(layers);
    }
    if let Some(profile) = output_intent {
        interpreter = interpreter.with_output_intent_cmyk(profile);
    }
    if let Some(scale) = options.image_downscale {
        interpreter = interpreter.with_image_downscale(scale);
    }
    if let Some(scale) = options.clip_elision_scale {
        interpreter = interpreter.with_clip_elision_scale(scale);
    }
    if let Some(scale) = options.shading_scale {
        interpreter = interpreter.with_shading_scale(scale);
    }
    if let Some(scale) = options.mask_upsample_scale {
        interpreter = interpreter.with_mask_upsample_scale(scale);
    }
    let (display_list, mut stats) = interpreter.interpret_with_stats(&content);
    stats.diagnostics.merge(diagnostics);
    stats.diagnostics.set_page(index);
    Ok(InterpretedPage {
        display_list,
        fonts,
        images,
        stats,
        content_bytes: content.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn for_cpu_raster_with_raster_scale_matches_cli_and_wasm() {
        let opts = PageInterpretOptions::for_cpu_raster(Some(1.5), 2.0);
        assert!(opts.include_annotations);
        assert_eq!(opts.image_downscale, Some(1.5));
        assert_eq!(opts.clip_elision_scale, Some(1.5));
        assert_eq!(opts.shading_scale, Some(1.5));
        assert_eq!(opts.mask_upsample_scale, Some(1.5));
        assert!(!opts.work_timing);
    }

    #[test]
    fn for_cpu_raster_without_raster_scale_falls_back_to_scale_for_shading_and_masks() {
        let opts = PageInterpretOptions::for_cpu_raster(None, 2.0);
        assert!(opts.include_annotations);
        assert_eq!(opts.image_downscale, None);
        assert_eq!(opts.clip_elision_scale, None);
        assert_eq!(opts.shading_scale, Some(2.0));
        assert_eq!(opts.mask_upsample_scale, Some(2.0));
        assert!(!opts.work_timing);
    }
}
