#![no_main]
//! Fuzz the stream filter pipeline: `zpdf_parser::filters::decode_stream_with_limits`.
//! The leading bytes select a 1–3 stage filter chain (single `/Filter` name or
//! `/Filter [...]` array) plus per-filter `/DecodeParms` (Flate/LZW predictors,
//! varied CCITT geometry/columns, or inlined `/JBIG2Globals`); the remainder is
//! the raw stream payload.
//!
//! Note: `/JPXDecode` is intentionally omitted here because the byte-stream
//! filter layer passes JPX codestreams through unchanged; JPEG 2000 decoding is
//! fuzzed directly by the `image` target (`zpdf-image`).
//!
//! Invariant: never panic, never hang, never over-allocate past `ParseLimits`.

use libfuzzer_sys::fuzz_target;
use zpdf_core::{ParseLimits, PdfDict, PdfName, PdfObject, PdfString};

/// The byte-stream filters `decode_stream_with_limits` decodes (excluding
/// `/JPXDecode`, which is a passthrough at this layer). Includes abbreviated
/// inline names so both spellings are covered.
const FILTERS: &[&str] = &[
    "FlateDecode",
    "Fl",
    "LZWDecode",
    "LZW",
    "ASCIIHexDecode",
    "AHx",
    "ASCII85Decode",
    "A85",
    "RunLengthDecode",
    "RL",
    "CCITTFaxDecode",
    "CCF",
    "JBIG2Decode",
    "DCTDecode",
];

const CCITT_COLUMNS: &[i64] = &[0, 1, 7, 16, 64, 256, 1728, 2550, 4096];

fn build_parms(filter: &str, parms_sel: u8, payload: &mut &[u8]) -> Option<PdfDict> {
    if matches!(filter, "FlateDecode" | "Fl" | "LZWDecode" | "LZW") && parms_sel & 0x80 != 0 {
        let predictor = match parms_sel & 0b11 {
            0 => 1,
            1 => 2,  // TIFF
            2 => 12, // PNG Up
            _ => 15, // PNG optimum
        };
        let columns = match (parms_sel >> 2) & 0b11 {
            0 => 1,
            1 => 8,
            2 => 256,
            _ => 65536, // at the MAX_COLUMNS clamp boundary
        };
        let colors = if (parms_sel >> 4) & 0b1 == 0 { 1 } else { 4 };
        let bpc = match (parms_sel >> 5) & 0b11 {
            0 => 1,
            1 => 8,
            2 => 16,
            _ => 32, // at the MAX_BPC clamp boundary
        };

        let mut parms = PdfDict::new();
        parms.insert(PdfName::new("Predictor"), PdfObject::Integer(predictor));
        parms.insert(PdfName::new("Columns"), PdfObject::Integer(columns));
        parms.insert(PdfName::new("Colors"), PdfObject::Integer(colors));
        parms.insert(PdfName::new("BitsPerComponent"), PdfObject::Integer(bpc));
        if matches!(filter, "LZWDecode" | "LZW") {
            parms.insert(
                PdfName::new("EarlyChange"),
                PdfObject::Integer(i64::from(parms_sel & 1)),
            );
        }
        return Some(parms);
    }

    if matches!(filter, "CCITTFaxDecode" | "CCF") {
        let mut parms = PdfDict::new();
        let k = match parms_sel & 0b11 {
            0 => 0,
            1 => -1,
            2 => 1,
            _ => 4,
        };
        let cols = CCITT_COLUMNS[((parms_sel >> 2) as usize) % CCITT_COLUMNS.len()];
        parms.insert(PdfName::new("K"), PdfObject::Integer(k));
        parms.insert(PdfName::new("Columns"), PdfObject::Integer(cols));
        if parms_sel & 0x20 != 0 {
            parms.insert(PdfName::new("EndOfLine"), PdfObject::Bool(true));
        }
        if parms_sel & 0x40 != 0 {
            parms.insert(PdfName::new("EncodedByteAlign"), PdfObject::Bool(true));
        }
        if parms_sel & 0x80 != 0 {
            parms.insert(PdfName::new("BlackIs1"), PdfObject::Bool(true));
        }
        return Some(parms);
    }

    if filter == "JBIG2Decode" && parms_sel & 0x80 != 0 && !payload.is_empty() {
        let split = ((parms_sel & 0x7f) as usize * 4).min(payload.len());
        let (globals, rest) = payload.split_at(split);
        *payload = rest;
        let mut parms = PdfDict::new();
        parms.insert(
            PdfName::new("JBIG2Globals"),
            PdfObject::String(PdfString(globals.to_vec())),
        );
        return Some(parms);
    }

    None
}

fuzz_target!(|data: &[u8]| {
    let (&hdr, mut rest) = match data.split_first() {
        Some(x) => x,
        None => return,
    };

    // 1–3 stages in the filter chain; also test single-element `/Filter [...]` arrays.
    let chain_len = match hdr & 0b11 {
        0 | 1 => 1,
        2 => 2,
        _ => 3,
    };
    let force_array = (hdr & 0x04) != 0;

    let mut selectors = [(0u8, 0u8); 3];
    for slot in selectors.iter_mut().take(chain_len) {
        let (sel, next) = match rest.split_first() {
            Some((&b, r)) => (b, r),
            None => (0, rest),
        };
        let (parms_sel, next2) = match next.split_first() {
            Some((&b, r)) => (b, r),
            None => (0, next),
        };
        *slot = (sel, parms_sel);
        rest = next2;
    }

    let mut payload = rest;
    let mut dict = PdfDict::new();
    if chain_len == 1 && !force_array {
        let (sel, parms_sel) = selectors[0];
        let filter = FILTERS[sel as usize % FILTERS.len()];
        dict.insert(
            PdfName::new("Filter"),
            PdfObject::Name(PdfName::new(filter)),
        );
        if let Some(parms) = build_parms(filter, parms_sel, &mut payload) {
            dict.insert(PdfName::new("DecodeParms"), PdfObject::Dict(parms));
        }
    } else {
        let mut filter_arr = Vec::with_capacity(chain_len);
        let mut parms_arr = Vec::with_capacity(chain_len);
        let mut any_parms = false;
        for &(sel, parms_sel) in selectors.iter().take(chain_len) {
            let filter = FILTERS[sel as usize % FILTERS.len()];
            filter_arr.push(PdfObject::Name(PdfName::new(filter)));
            match build_parms(filter, parms_sel, &mut payload) {
                Some(p) => {
                    any_parms = true;
                    parms_arr.push(PdfObject::Dict(p));
                }
                None => parms_arr.push(PdfObject::Null),
            }
        }
        dict.insert(PdfName::new("Filter"), PdfObject::Array(filter_arr));
        if any_parms {
            dict.insert(PdfName::new("DecodeParms"), PdfObject::Array(parms_arr));
        }
    }

    let limits = ParseLimits {
        max_stream_bytes: 1024 * 1024,
        max_decoded_stream_bytes: 1024 * 1024,
        max_image_pixels: 256 * 256,
        ..Default::default()
    };

    let _ = zpdf_parser::filters::decode_stream_with_limits(payload, &dict, &limits);
});
