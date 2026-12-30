#![no_main]
//! End-to-end fuzz of document open + page interpretation (`zpdf::interpret_page_with_cache`).
//! Reaches `PdfDocument` (page tree, forms, optional content, output intents,
//! structure tree, XMP), fonts, images (including JPX), PDF functions, colour
//! spaces, shadings, and the content interpreter in one whole-file pass.
//!
//! Invariant: never panic, never hang, never over-allocate past `ParseLimits`.

use libfuzzer_sys::fuzz_target;
use zpdf::{IccCache, PageInterpretOptions, ParseLimits, PdfDocument};

fuzz_target!(|data: &[u8]| {
    let limits = ParseLimits {
        max_stream_bytes: 4 * 1024 * 1024,
        max_decoded_stream_bytes: 4 * 1024 * 1024,
        max_image_pixels: 256 * 256,
        max_page_operators: 50_000,
        max_objects: 50_000,
        max_image_cache_bytes: 16 * 1024 * 1024,
        max_font_cache_bytes: 16 * 1024 * 1024,
        ..Default::default()
    };

    let doc = match PdfDocument::open_with_limits(data, limits) {
        Ok(d) => d,
        Err(_) => return,
    };

    let _ = doc.info();
    let _ = doc.outline();
    let _ = doc.acro_form();
    let _ = doc.xmp_metadata();
    let _ = doc.struct_tree();

    let mut icc = IccCache::new();
    let options = PageInterpretOptions::for_cpu_raster(Some(1.0), 1.0);
    let pages = doc.page_count().min(4);
    for page_idx in 0..pages {
        let _ = zpdf::interpret_page_with_cache(&doc, page_idx, options, &mut icc);
    }
});
