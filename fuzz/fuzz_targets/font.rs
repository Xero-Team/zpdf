#![no_main]
//! Fuzz embedded font program parsing and glyph outline extraction via
//! `LoadedFont::new_with_data` (TrueType, OpenType/CFF, raw CFF, Type 1
//! PFB/PFA) and `LoadedFont::glyph_outline`.
//!
//! Invariant: never panic, never hang, never over-allocate.

use libfuzzer_sys::fuzz_target;
use zpdf_font::{CidWidths, LoadedFont, PdfFontType};

fuzz_target!(|data: &[u8]| {
    let (&sel, payload) = match data.split_first() {
        Some(pair) => pair,
        None => return,
    };

    let font_type = match sel % 3 {
        0 => PdfFontType::TrueType,
        1 => PdfFontType::Type1,
        _ => PdfFontType::Type0CidType2,
    };

    let font = LoadedFont::new_with_data(
        font_type,
        "FuzzFont".to_string(),
        payload.to_vec(),
        CidWidths::new(500.0),
    );
    let _ = font.estimated_cache_bytes();

    // Probe a bounded range of glyph IDs plus a few derived from input bytes.
    for gid in 0..32u16 {
        let _ = font.glyph_outline(gid);
    }
    for chunk in payload.chunks_exact(2).take(16) {
        let gid = u16::from_be_bytes([chunk[0], chunk[1]]);
        let _ = font.glyph_outline(gid);
    }
});
