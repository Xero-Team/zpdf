//! `/ToUnicode` CMap serialization for the writer.
//!
//! The read side parses ToUnicode CMaps (`zpdf_font::cmap::ToUnicodeMap`); this
//! is the inverse — build the CMap stream bytes that map a font's 2-byte codes
//! (GIDs, under Identity-H) back to UTF-16BE Unicode so viewers can extract
//! text. Output is a conformant CMap with `begincodespacerange` /
//! `beginbfrange` / `beginbfchar`, packed 100 entries per block (the CMap
//! spec's per-block ceiling) and with run-encoded ranges where GID and
//! Unicode advance together (the common CJK case, where consecutive CJK code
//! points map to consecutive GIDs in a cmap subtable).

/// Build a `/ToUnicode` CMap stream body from `gid → Unicode scalar` pairs.
///
/// `mappings` is `(code, char)` where `code` is the 2-byte value emitted in
/// the content stream (the GID under Identity-H). Surrogate pairs are emitted
/// for scalars outside the BMP so the result is correct for any plane.
#[cfg(test)]
pub(crate) fn build_tounicode_cmap(mappings: &[(u16, char)]) -> Vec<u8> {
    let owned: Vec<(u16, String)> = mappings
        .iter()
        .map(|&(code, ch)| (code, ch.to_string()))
        .collect();
    build_tounicode_cmap_strings(&owned)
}

/// Build a `/ToUnicode` CMap stream body from `code → Unicode string` pairs,
/// supporting multi-scalar cluster mappings (such as ligatures like `"fi"` or
/// Arabic lam-alef) alongside single-scalar `beginbfrange` runs.
pub(crate) fn build_tounicode_cmap_strings(mappings: &[(u16, String)]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(
        b"/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n\
         /CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n\
         /CMapName /Adobe-Identity-UCS def\n/CMapType 2 def\n",
    );
    out.extend_from_slice(b"1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n");

    let mut sorted: Vec<(u16, &str)> = mappings
        .iter()
        .filter(|(_, s)| !s.is_empty())
        .map(|(c, s)| (*c, s.as_str()))
        .collect();
    sorted.sort_unstable_by_key(|&(c, _)| c);
    sorted.dedup_by_key(|(c, _)| *c);

    let single_char = |s: &str| -> Option<char> {
        let mut chars = s.chars();
        let ch = chars.next()?;
        chars.next().is_none().then_some(ch)
    };

    // Split into consecutive single-char runs (`beginbfrange`) and singletons /
    // multi-scalar clusters (`beginbfchar`).
    let mut ranges: Vec<(u16, u16, char)> = Vec::new();
    let mut singles: Vec<(u16, &str)> = Vec::new();
    let mut i = 0;
    while i < sorted.len() {
        let (lo, text) = sorted[i];
        if let Some(ch) = single_char(text) {
            let start_cp = ch as u32;
            // An incrementing bfrange advances the last UTF-16 unit.
            // Split before a change in length or high surrogate.
            let last_cp = if ch.len_utf16() == 1 {
                0xFFFF
            } else {
                start_cp | 0x3FF
            };
            let mut hi = lo;
            let mut j = i + 1;
            while j < sorted.len() {
                let (cj, textj) = sorted[j];
                if let Some(chj) = single_char(textj) {
                    let cp = chj as u32;
                    if cj == hi.saturating_add(1)
                        && cp <= last_cp
                        && cp == start_cp + u32::from(cj - lo)
                    {
                        hi = cj;
                        j += 1;
                        continue;
                    }
                }
                break;
            }
            if hi > lo {
                ranges.push((lo, hi, ch));
            } else {
                singles.push((lo, text));
            }
            i = j;
        } else {
            singles.push((lo, text));
            i += 1;
        }
    }

    for chunk in ranges.chunks(100) {
        out.extend_from_slice(format!("{} beginbfrange\n", chunk.len()).as_bytes());
        for &(lo, hi, ch) in chunk {
            out.extend_from_slice(format!("<{lo:04X}> <{hi:04X}> <").as_bytes());
            write_utf16_hex(&mut out, ch as u32);
            out.extend_from_slice(b">\n");
        }
        out.extend_from_slice(b"endbfrange\n");
    }

    for chunk in singles.chunks(100) {
        out.extend_from_slice(format!("{} beginbfchar\n", chunk.len()).as_bytes());
        for &(code, text) in chunk {
            out.extend_from_slice(format!("<{code:04X}> <").as_bytes());
            for ch in text.chars() {
                write_utf16_hex(&mut out, ch as u32);
            }
            out.extend_from_slice(b">\n");
        }
        out.extend_from_slice(b"endbfchar\n");
    }

    out.extend_from_slice(b"endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n");
    out
}

/// Write `code_point` as UTF-16BE **hex digits** into `out` (4 hex digits for
/// BMP, 8 for a supplementary-plane surrogate pair). CMap `<bfchar>`/`<bfrange>`
/// values are hex strings, so this emits ASCII hex, not the raw bytes.
fn write_utf16_hex(out: &mut Vec<u8>, code_point: u32) {
    let mut buf = [0u16; 2];
    let s: &[u16] = match char::from_u32(code_point) {
        Some(c) => c.encode_utf16(&mut buf),
        None => &buf[..0],
    };
    for &u in s {
        out.extend_from_slice(format!("{u:04X}").as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bmp_singleton_round_trips_through_parser() {
        let cmap = build_tounicode_cmap(&[(65, 'A')]);
        let parsed = zpdf_font::cmap::ToUnicodeMap::parse(&cmap);
        assert_eq!(parsed.lookup(65), Some("A"));
    }

    #[test]
    fn cjk_range_packs_into_bfrange() {
        // Consecutive GIDs 100..103 mapping to consecutive CJK code points.
        let mappings = vec![
            (100, '\u{4E00}'),
            (101, '\u{4E01}'),
            (102, '\u{4E02}'),
            (103, '\u{4E03}'),
        ];
        let cmap = build_tounicode_cmap(&mappings);
        let body = String::from_utf8_lossy(&cmap);
        assert!(body.contains("beginbfrange"), "body: {body}");
        assert!(
            !body.contains("beginbfchar"),
            "expected no singletons: {body}"
        );
        let parsed = zpdf_font::cmap::ToUnicodeMap::parse(&cmap);
        for (gid, ch) in &mappings {
            assert_eq!(parsed.lookup(*gid as u32), Some(ch.to_string().as_str()));
        }
    }

    #[test]
    fn supplementary_plane_emits_surrogate_pair() {
        // U+1F600 (emoji) — outside the BMP, must serialize as a surrogate pair.
        let cmap = build_tounicode_cmap(&[(1, '\u{1F600}')]);
        let body = String::from_utf8_lossy(&cmap);
        assert!(body.contains("<D83DDE00>"), "body: {body}");
        let parsed = zpdf_font::cmap::ToUnicodeMap::parse(&cmap);
        assert_eq!(parsed.lookup(1), Some("\u{1F600}"));
    }

    #[test]
    fn incrementing_ranges_stop_at_utf16_boundaries() {
        for start in [0x1F3FE, 0xFFFE] {
            // Two consecutive pairs straddling a low-surrogate wrap or
            // the boundary between one and two UTF-16 code units.
            let mappings: Vec<_> = (0..4u16)
                .map(|i| (i + 1, char::from_u32(start + u32::from(i)).unwrap()))
                .collect();
            let cmap = build_tounicode_cmap(&mappings);
            let parsed = zpdf_font::cmap::ToUnicodeMap::parse(&cmap);
            for (code, ch) in mappings {
                assert_eq!(
                    parsed.lookup(u32::from(code)),
                    Some(ch.to_string().as_str())
                );
            }
            assert!(String::from_utf8_lossy(&cmap).contains("2 beginbfrange"));
        }
    }

    #[test]
    fn multi_scalar_ligature_cluster_round_trips_through_parser() {
        let cmap = build_tounicode_cmap_strings(&[
            (10, "fi".to_string()),
            (11, "A".to_string()),
            (12, "B".to_string()),
            (20, "\u{0644}\u{0627}".to_string()),
        ]);
        let parsed = zpdf_font::cmap::ToUnicodeMap::parse(&cmap);
        assert_eq!(parsed.lookup(10), Some("fi"));
        assert_eq!(parsed.lookup(11), Some("A"));
        assert_eq!(parsed.lookup(12), Some("B"));
        assert_eq!(parsed.lookup(20), Some("\u{0644}\u{0627}"));
    }

    #[test]
    fn ranges_stop_when_the_utf16_prefix_changes() {
        let mappings = [
            (1, '\u{FFFF}'),
            (2, '\u{10000}'),
            (3, '\u{203FE}'),
            (4, '\u{203FF}'),
            (5, '\u{20400}'),
            (6, '\u{20401}'),
        ];
        let cmap = build_tounicode_cmap(&mappings);
        let parsed = zpdf_font::cmap::ToUnicodeMap::parse(&cmap);
        for (code, ch) in mappings {
            assert_eq!(parsed.lookup(code.into()), Some(ch.to_string().as_str()));
        }
        let body = String::from_utf8(cmap).unwrap();
        assert!(body.contains("<0003> <0004> <D840DFFE>"));
        assert!(body.contains("<0005> <0006> <D841DC00>"));
    }
}
