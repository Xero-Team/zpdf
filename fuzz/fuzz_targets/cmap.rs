#![no_main]
//! Fuzz CMap parsers (`ToUnicodeMap::parse` and `CidCMap::parse`) and query
//! their decoded code tables on input slices.
//!
//! Invariant: never panic, never hang, never over-allocate.

use libfuzzer_sys::fuzz_target;
use zpdf_font::cmap::{CidCMap, ToUnicodeMap};

fuzz_target!(|data: &[u8]| {
    let to_unicode = ToUnicodeMap::parse(data);
    if !to_unicode.is_empty() {
        let probe = &data[..data.len().min(32)];
        let mut buf = String::new();
        to_unicode.append_fixed_width(probe, &mut buf);
        for &b in probe.iter().take(8) {
            let _ = to_unicode.lookup(u32::from(b));
        }
    }

    let cid_cmap = CidCMap::parse(data);
    let mut pos = 0usize;
    let probe = &data[..data.len().min(64)];
    let mut steps = 0usize;
    while pos < probe.len() && steps < 64 {
        let (code, len) = cid_cmap.next_code(&probe[pos..]);
        let _ = cid_cmap.exact_code(&probe[pos..]);
        let len_u8 = len.min(4) as u8;
        let _ = cid_cmap.code_to_cid(code, len_u8);
        let _ = cid_cmap.decode_text(code, len_u8);
        pos += len.max(1);
        steps += 1;
    }
});
