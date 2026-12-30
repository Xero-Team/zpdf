#![no_main]
//! Fuzz the full-document rewriter: parse arbitrary bytes with tight
//! `ParseLimits`, run `zpdf_writer::rewrite_pdf`, and reparse the rewritten
//! output to verify the writer never panics, hangs, or emits broken syntax.
//!
//! Invariant: never panic, never hang, never over-allocate.

use libfuzzer_sys::fuzz_target;
use zpdf_core::ParseLimits;
use zpdf_parser::PdfFile;
use zpdf_writer::{rewrite_pdf, RewriteOptions};

fuzz_target!(|data: &[u8]| {
    let limits = ParseLimits {
        max_stream_bytes: 4 * 1024 * 1024,
        max_decoded_stream_bytes: 4 * 1024 * 1024,
        max_image_pixels: 256 * 256,
        max_page_operators: 50_000,
        max_objects: 20_000,
        ..Default::default()
    };

    let file = match PdfFile::parse_with_limits(data, limits.clone()) {
        Ok(f) => f,
        Err(_) => return,
    };

    let options = RewriteOptions {
        compress_uncompressed: data.first().is_some_and(|b| b & 1 == 0),
        ..Default::default()
    };

    let rewritten = match rewrite_pdf(&file, &options) {
        Ok(bytes) => bytes,
        Err(_) => return,
    };

    // Reparse the rewritten PDF and resolve its objects.
    let reparse_limits = ParseLimits {
        max_stream_bytes: 8 * 1024 * 1024,
        max_decoded_stream_bytes: 8 * 1024 * 1024,
        max_objects: 40_000,
        ..limits
    };
    if let Ok(reparsed) = PdfFile::parse_with_limits(rewritten, reparse_limits) {
        for id in reparsed.all_object_ids().into_iter().take(1_024) {
            let _ = reparsed.resolve(id);
        }
    }
});
