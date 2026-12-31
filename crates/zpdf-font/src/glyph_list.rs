//! Adobe Glyph List (AGL) semantics: map a PostScript/PDF glyph name to its
//! Unicode value(s).
//!
//! This module implements the standard glyph-name-to-Unicode resolution used
//! during text extraction. It follows the algorithm described by Adobe's
//! "Unicode and Glyph Names" specification:
//!
//! 1. Strip any suffix after the first `.` (e.g. `"a.sc"` -> `"a"`).
//! 2. Look the (stripped) name up in a curated AGL table.
//! 3. Decode `uniXXXX[YYYY...]` names (each group is exactly 4 uppercase hex
//!    digits, a BMP code point; surrogate halves D800..DFFF are skipped).
//! 4. Decode `uXXXX`..`uXXXXXX` names (4 to 6 uppercase hex digits) into a
//!    single scalar value.
//! 5. Otherwise return `None`.
//!
//! The curated table covers every glyph name in the Latin text encodings
//! (StandardEncoding, WinAnsiEncoding, MacRomanEncoding, PDFDocEncoding), common
//! typographic punctuation and ligatures, the full Latin-1 letter set, the
//! Greek alphabet, and all names in the built-in Symbol encoding. The complete
//! Adobe ITC ZapfDingbats Glyph List (ZDGL, `a1`..`a206`) is exposed via
//! [`zapf_dingbats_glyph_name_to_string`] and [`zapf_dingbats_glyph_name_to_char`]
//! so ZapfDingbats fonts resolve all 201 dingbat names without colliding with
//! custom `a<N>` glyph names in non-ZapfDingbats fonts (ISO 32000-1 §9.10.2).

/// Glyph name -> Unicode string (usually 1 char; ligatures may be >1).
pub fn glyph_name_to_string(name: &str) -> Option<String> {
    // Step 1: strip suffix after the first '.'.
    // A leading '.' (e.g. ".notdef") has no base name; the part before the
    // first '.' is empty, which will fail every subsequent lookup -> None.
    let base = match name.find('.') {
        Some(idx) => &name[..idx],
        None => name,
    };

    if base.is_empty() {
        return None;
    }

    // Step 2: curated AGL table lookup.
    if let Some(s) = lookup_agl(base) {
        return Some(s.to_string());
    }

    // Step 3: "uniXXXX" (one or more 4-hex-digit groups).
    if let Some(rest) = base.strip_prefix("uni") {
        if !rest.is_empty() && rest.len() % 4 == 0 && is_all_upper_hex(rest) {
            let mut out = String::new();
            let mut ok = true;
            let mut any = false;
            let bytes = rest.as_bytes();
            let mut i = 0;
            while i < bytes.len() {
                let group = &rest[i..i + 4];
                let Ok(cp) = u32::from_str_radix(group, 16) else {
                    return None;
                };
                // Skip surrogate halves per the AGL algorithm.
                if (0xD800..=0xDFFF).contains(&cp) {
                    i += 4;
                    continue;
                }
                match char::from_u32(cp) {
                    Some(c) => {
                        out.push(c);
                        any = true;
                    }
                    None => {
                        ok = false;
                        break;
                    }
                }
                i += 4;
            }
            if ok && any {
                return Some(out);
            }
            // If every group was a surrogate (nothing produced) or a group was
            // invalid, fall through to None for this branch. Since the prefix
            // was "uni" with valid hex grouping, no other rule applies.
            return None;
        }
    }

    // Step 4: "uXXXX".."uXXXXXX" (4 to 6 uppercase hex digits -> one scalar).
    if let Some(rest) = base.strip_prefix('u') {
        let len = rest.len();
        if (4..=6).contains(&len) && is_all_upper_hex(rest) {
            let cp = u32::from_str_radix(rest, 16).ok()?;
            if (0xD800..=0xDFFF).contains(&cp) {
                return None;
            }
            if let Some(c) = char::from_u32(cp) {
                return Some(c.to_string());
            }
            return None;
        }
    }

    None
}

/// Glyph name -> first Unicode scalar (for cmap lookup convenience).
pub fn glyph_name_to_char(name: &str) -> Option<char> {
    // This helper sits on the glyph-resolution hot path. Resolve the first
    // scalar directly instead of allocating a temporary `String` per glyph.
    let base = name.split('.').next()?;
    if base.is_empty() {
        return None;
    }
    if let Some(value) = lookup_agl(base) {
        return value.chars().next();
    }
    if let Some(rest) = base.strip_prefix("uni") {
        if !rest.is_empty() && rest.len() % 4 == 0 && is_all_upper_hex(rest) {
            for group in rest.as_bytes().as_chunks::<4>().0 {
                let group = std::str::from_utf8(group).ok()?;
                let cp = u32::from_str_radix(group, 16).ok()?;
                if !(0xD800..=0xDFFF).contains(&cp) {
                    return char::from_u32(cp);
                }
            }
            return None;
        }
    }
    if let Some(rest) = base.strip_prefix('u') {
        if (4..=6).contains(&rest.len()) && is_all_upper_hex(rest) {
            let cp = u32::from_str_radix(rest, 16).ok()?;
            if !(0xD800..=0xDFFF).contains(&cp) {
                return char::from_u32(cp);
            }
        }
    }
    None
}

/// ZapfDingbats glyph name -> Unicode string using the complete Adobe ITC
/// ZapfDingbats Glyph List (ZDGL, `a1`..`a206`), falling back to the standard
/// Adobe Glyph List ([`glyph_name_to_string`]) for names such as `"space"` or
/// `/Differences` overrides.
pub fn zapf_dingbats_glyph_name_to_string(name: &str) -> Option<String> {
    if let Some(ch) = lookup_zapf_dingbats_stripped(name) {
        return Some(ch.to_string());
    }
    glyph_name_to_string(name)
}

/// ZapfDingbats glyph name -> first Unicode scalar using ZDGL (`a1`..`a206`),
/// falling back to [`glyph_name_to_char`].
pub fn zapf_dingbats_glyph_name_to_char(name: &str) -> Option<char> {
    if let Some(ch) = lookup_zapf_dingbats_stripped(name) {
        return Some(ch);
    }
    glyph_name_to_char(name)
}

fn lookup_zapf_dingbats_stripped(name: &str) -> Option<char> {
    let base = name.split('.').next()?;
    if base.is_empty() {
        return None;
    }
    lookup_zapf_dingbats(base)
}

/// Complete Adobe ITC ZapfDingbats Glyph List (ZDGL, `zapfdingbats.txt`, 201
/// entries covering `a1`..`a206`).
fn lookup_zapf_dingbats(name: &str) -> Option<char> {
    Some(match name {
        "a1" => '\u{2701}',
        "a2" => '\u{2702}',
        "a3" => '\u{2704}',
        "a4" => '\u{260E}',
        "a5" => '\u{2706}',
        "a6" => '\u{271D}',
        "a7" => '\u{271E}',
        "a8" => '\u{271F}',
        "a9" => '\u{2720}',
        "a10" => '\u{2721}',
        "a11" => '\u{261B}',
        "a12" => '\u{261E}',
        "a13" => '\u{270C}',
        "a14" => '\u{270D}',
        "a15" => '\u{270E}',
        "a16" => '\u{270F}',
        "a17" => '\u{2711}',
        "a18" => '\u{2712}',
        "a19" => '\u{2713}',
        "a20" => '\u{2714}',
        "a21" => '\u{2715}',
        "a22" => '\u{2716}',
        "a23" => '\u{2717}',
        "a24" => '\u{2718}',
        "a25" => '\u{2719}',
        "a26" => '\u{271A}',
        "a27" => '\u{271B}',
        "a28" => '\u{271C}',
        "a29" => '\u{2722}',
        "a30" => '\u{2723}',
        "a31" => '\u{2724}',
        "a32" => '\u{2725}',
        "a33" => '\u{2726}',
        "a34" => '\u{2727}',
        "a35" => '\u{2605}',
        "a36" => '\u{2729}',
        "a37" => '\u{272A}',
        "a38" => '\u{272B}',
        "a39" => '\u{272C}',
        "a40" => '\u{272D}',
        "a41" => '\u{272E}',
        "a42" => '\u{272F}',
        "a43" => '\u{2730}',
        "a44" => '\u{2731}',
        "a45" => '\u{2732}',
        "a46" => '\u{2733}',
        "a47" => '\u{2734}',
        "a48" => '\u{2735}',
        "a49" => '\u{2736}',
        "a50" => '\u{2737}',
        "a51" => '\u{2738}',
        "a52" => '\u{2739}',
        "a53" => '\u{273A}',
        "a54" => '\u{273B}',
        "a55" => '\u{273C}',
        "a56" => '\u{273D}',
        "a57" => '\u{273E}',
        "a58" => '\u{273F}',
        "a59" => '\u{2740}',
        "a60" => '\u{2741}',
        "a61" => '\u{2742}',
        "a62" => '\u{2743}',
        "a63" => '\u{2744}',
        "a64" => '\u{2745}',
        "a65" => '\u{2746}',
        "a66" => '\u{2747}',
        "a67" => '\u{2748}',
        "a68" => '\u{2749}',
        "a69" => '\u{274A}',
        "a70" => '\u{274B}',
        "a71" => '\u{25CF}',
        "a72" => '\u{274D}',
        "a73" => '\u{25A0}',
        "a74" => '\u{274F}',
        "a75" => '\u{2751}',
        "a76" => '\u{25B2}',
        "a77" => '\u{25BC}',
        "a78" => '\u{25C6}',
        "a79" => '\u{2756}',
        "a81" => '\u{25D7}',
        "a82" => '\u{2758}',
        "a83" => '\u{2759}',
        "a84" => '\u{275A}',
        "a85" => '\u{276F}',
        "a86" => '\u{2771}',
        "a87" => '\u{2772}',
        "a88" => '\u{2773}',
        "a89" => '\u{2768}',
        "a90" => '\u{2769}',
        "a91" => '\u{276C}',
        "a92" => '\u{276D}',
        "a93" => '\u{276A}',
        "a94" => '\u{276B}',
        "a95" => '\u{2774}',
        "a96" => '\u{2775}',
        "a97" => '\u{275B}',
        "a98" => '\u{275C}',
        "a99" => '\u{275D}',
        "a100" => '\u{275E}',
        "a101" => '\u{2761}',
        "a102" => '\u{2762}',
        "a103" => '\u{2763}',
        "a104" => '\u{2764}',
        "a105" => '\u{2710}',
        "a106" => '\u{2765}',
        "a107" => '\u{2766}',
        "a108" => '\u{2767}',
        "a109" => '\u{2660}',
        "a110" => '\u{2665}',
        "a111" => '\u{2666}',
        "a112" => '\u{2663}',
        "a117" => '\u{2709}',
        "a118" => '\u{2708}',
        "a119" => '\u{2707}',
        "a120" => '\u{2460}',
        "a121" => '\u{2461}',
        "a122" => '\u{2462}',
        "a123" => '\u{2463}',
        "a124" => '\u{2464}',
        "a125" => '\u{2465}',
        "a126" => '\u{2466}',
        "a127" => '\u{2467}',
        "a128" => '\u{2468}',
        "a129" => '\u{2469}',
        "a130" => '\u{2776}',
        "a131" => '\u{2777}',
        "a132" => '\u{2778}',
        "a133" => '\u{2779}',
        "a134" => '\u{277A}',
        "a135" => '\u{277B}',
        "a136" => '\u{277C}',
        "a137" => '\u{277D}',
        "a138" => '\u{277E}',
        "a139" => '\u{277F}',
        "a140" => '\u{2780}',
        "a141" => '\u{2781}',
        "a142" => '\u{2782}',
        "a143" => '\u{2783}',
        "a144" => '\u{2784}',
        "a145" => '\u{2785}',
        "a146" => '\u{2786}',
        "a147" => '\u{2787}',
        "a148" => '\u{2788}',
        "a149" => '\u{2789}',
        "a150" => '\u{278A}',
        "a151" => '\u{278B}',
        "a152" => '\u{278C}',
        "a153" => '\u{278D}',
        "a154" => '\u{278E}',
        "a155" => '\u{278F}',
        "a156" => '\u{2790}',
        "a157" => '\u{2791}',
        "a158" => '\u{2792}',
        "a159" => '\u{2793}',
        "a160" => '\u{2794}',
        "a161" => '\u{2192}',
        "a162" => '\u{27A3}',
        "a163" => '\u{2194}',
        "a164" => '\u{2195}',
        "a165" => '\u{2799}',
        "a166" => '\u{279B}',
        "a167" => '\u{279C}',
        "a168" => '\u{279D}',
        "a169" => '\u{279E}',
        "a170" => '\u{279F}',
        "a171" => '\u{27A0}',
        "a172" => '\u{27A1}',
        "a173" => '\u{27A2}',
        "a174" => '\u{27A4}',
        "a175" => '\u{27A5}',
        "a176" => '\u{27A6}',
        "a177" => '\u{27A7}',
        "a178" => '\u{27A8}',
        "a179" => '\u{27A9}',
        "a180" => '\u{27AB}',
        "a181" => '\u{27AD}',
        "a182" => '\u{27AF}',
        "a183" => '\u{27B2}',
        "a184" => '\u{27B3}',
        "a185" => '\u{27B5}',
        "a186" => '\u{27B8}',
        "a187" => '\u{27BA}',
        "a188" => '\u{27BB}',
        "a189" => '\u{27BC}',
        "a190" => '\u{27BD}',
        "a191" => '\u{27BE}',
        "a192" => '\u{279A}',
        "a193" => '\u{27AA}',
        "a194" => '\u{27B6}',
        "a195" => '\u{27B9}',
        "a196" => '\u{2798}',
        "a197" => '\u{27B4}',
        "a198" => '\u{27B7}',
        "a199" => '\u{27AC}',
        "a200" => '\u{27AE}',
        "a201" => '\u{27B1}',
        "a202" => '\u{2703}',
        "a203" => '\u{2750}',
        "a204" => '\u{2752}',
        "a205" => '\u{276E}',
        "a206" => '\u{2770}',
        _ => return None,
    })
}

/// Returns true iff every byte is a digit 0-9 or an uppercase hex letter A-F.
fn is_all_upper_hex(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b))
}

/// Curated Adobe Glyph List. Returns the Unicode string for a known glyph name.
///
/// The table is exhaustive enough to cover all of the standard PDF text
/// encodings plus the most common typographic glyph names.
fn lookup_agl(name: &str) -> Option<&'static str> {
    Some(match name {
        // ---- ASCII printable (U+0020..U+007E) ----
        "space" => " ",
        "exclam" => "!",
        "quotedbl" => "\"",
        "numbersign" => "#",
        "dollar" => "$",
        "percent" => "%",
        "ampersand" => "&",
        // quotesingle is the straight apostrophe U+0027; quoteright is the
        // typographic right single quote U+2019.
        "quotesingle" => "\u{0027}",
        "quoteright" => "\u{2019}",
        "quoteleft" => "\u{2018}",
        "parenleft" => "(",
        "parenright" => ")",
        "asterisk" => "*",
        "plus" => "+",
        "comma" => ",",
        "hyphen" => "-",
        "period" => ".",
        "slash" => "/",
        "zero" => "0",
        "one" => "1",
        "two" => "2",
        "three" => "3",
        "four" => "4",
        "five" => "5",
        "six" => "6",
        "seven" => "7",
        "eight" => "8",
        "nine" => "9",
        "colon" => ":",
        "semicolon" => ";",
        "less" => "<",
        "equal" => "=",
        "greater" => ">",
        "question" => "?",
        "at" => "@",
        "A" => "A",
        "B" => "B",
        "C" => "C",
        "D" => "D",
        "E" => "E",
        "F" => "F",
        "G" => "G",
        "H" => "H",
        "I" => "I",
        "J" => "J",
        "K" => "K",
        "L" => "L",
        "M" => "M",
        "N" => "N",
        "O" => "O",
        "P" => "P",
        "Q" => "Q",
        "R" => "R",
        "S" => "S",
        "T" => "T",
        "U" => "U",
        "V" => "V",
        "W" => "W",
        "X" => "X",
        "Y" => "Y",
        "Z" => "Z",
        "bracketleft" => "[",
        "backslash" => "\\",
        "bracketright" => "]",
        "asciicircum" => "^",
        "underscore" => "_",
        "grave" => "`", // spacing grave accent, U+0060
        "a" => "a",
        "b" => "b",
        "c" => "c",
        "d" => "d",
        "e" => "e",
        "f" => "f",
        "g" => "g",
        "h" => "h",
        "i" => "i",
        "j" => "j",
        "k" => "k",
        "l" => "l",
        "m" => "m",
        "n" => "n",
        "o" => "o",
        "p" => "p",
        "q" => "q",
        "r" => "r",
        "s" => "s",
        "t" => "t",
        "u" => "u",
        "v" => "v",
        "w" => "w",
        "x" => "x",
        "y" => "y",
        "z" => "z",
        "braceleft" => "{",
        "bar" => "|",
        "braceright" => "}",
        "asciitilde" => "~",

        // ---- Punctuation / symbols ----
        "quotedblleft" => "\u{201C}",
        "quotedblright" => "\u{201D}",
        "quotesinglbase" => "\u{201A}",
        "quotedblbase" => "\u{201E}",
        "bullet" => "\u{2022}",
        "endash" => "\u{2013}",
        "emdash" => "\u{2014}",
        "ellipsis" => "\u{2026}",
        "dagger" => "\u{2020}",
        "daggerdbl" => "\u{2021}",
        "perthousand" => "\u{2030}",
        "guilsinglleft" => "\u{2039}",
        "guilsinglright" => "\u{203A}",
        "guillemotleft" => "\u{00AB}",
        "guillemotright" => "\u{00BB}",
        "fraction" => "\u{2044}",
        "florin" => "\u{0192}",
        "section" => "\u{00A7}",
        "paragraph" => "\u{00B6}",
        "periodcentered" => "\u{00B7}",
        "dotlessi" => "\u{0131}",
        "dotlessj" => "\u{0237}",
        "trademark" => "\u{2122}",
        "copyright" => "\u{00A9}",
        "registered" => "\u{00AE}",
        "degree" => "\u{00B0}",
        "plusminus" => "\u{00B1}",
        "multiply" => "\u{00D7}",
        "divide" => "\u{00F7}",
        "logicalnot" => "\u{00AC}",
        "brokenbar" => "\u{00A6}",
        "currency" => "\u{00A4}",
        "cent" => "\u{00A2}",
        "sterling" => "\u{00A3}",
        "yen" => "\u{00A5}",
        "euro" => "\u{20AC}",
        "Euro" => "\u{20AC}",
        "exclamdown" => "\u{00A1}",
        "questiondown" => "\u{00BF}",
        "ordfeminine" => "\u{00AA}",
        "ordmasculine" => "\u{00BA}",
        "minus" => "\u{2212}",
        "onequarter" => "\u{00BC}",
        "onehalf" => "\u{00BD}",
        "threequarters" => "\u{00BE}",
        "onesuperior" => "\u{00B9}",
        "twosuperior" => "\u{00B2}",
        "threesuperior" => "\u{00B3}",
        "macron" => "\u{00AF}",
        "lozenge" => "\u{25CA}",
        "partialdiff" => "\u{2202}",
        "radical" => "\u{221A}",
        "infinity" => "\u{221E}",
        "integral" => "\u{222B}",
        "approxequal" => "\u{2248}",
        "notequal" => "\u{2260}",
        "lessequal" => "\u{2264}",
        "greaterequal" => "\u{2265}",
        "Delta" => "\u{0394}",
        "Omega" => "\u{03A9}",
        "summation" => "\u{2211}",
        "product" => "\u{220F}",
        "pi" => "\u{03C0}",

        // ---- Symbol (ISO 32000-1 Annex D.4): variants and operators ----
        "theta1" => "\u{03D1}",
        "Upsilon1" => "\u{03D2}",
        "phi1" => "\u{03D5}",
        "omega1" => "\u{03D6}",
        "minute" => "\u{2032}",
        "second" => "\u{2033}",
        "Ifraktur" => "\u{2111}",
        "weierstrass" => "\u{2118}",
        "Rfraktur" => "\u{211C}",
        "aleph" => "\u{2135}",
        "arrowleft" => "\u{2190}",
        "arrowup" => "\u{2191}",
        "arrowright" => "\u{2192}",
        "arrowdown" => "\u{2193}",
        "arrowboth" => "\u{2194}",
        "carriagereturn" => "\u{21B5}",
        "arrowdblleft" => "\u{21D0}",
        "arrowdblup" => "\u{21D1}",
        "arrowdblright" => "\u{21D2}",
        "arrowdbldown" => "\u{21D3}",
        "arrowdblboth" => "\u{21D4}",
        "universal" => "\u{2200}",
        "existential" => "\u{2203}",
        "emptyset" => "\u{2205}",
        "gradient" => "\u{2207}",
        "element" => "\u{2208}",
        "notelement" => "\u{2209}",
        "suchthat" => "\u{220B}",
        "asteriskmath" => "\u{2217}",
        "proportional" => "\u{221D}",
        "angle" => "\u{2220}",
        "logicaland" => "\u{2227}",
        "logicalor" => "\u{2228}",
        "intersection" => "\u{2229}",
        "union" => "\u{222A}",
        "therefore" => "\u{2234}",
        "similar" => "\u{223C}",
        "congruent" => "\u{2245}",
        "equivalence" => "\u{2261}",
        "propersubset" => "\u{2282}",
        "propersuperset" => "\u{2283}",
        "notsubset" => "\u{2284}",
        "reflexsubset" => "\u{2286}",
        "reflexsuperset" => "\u{2287}",
        "circleplus" => "\u{2295}",
        "circlemultiply" => "\u{2297}",
        "perpendicular" => "\u{22A5}",
        "dotmath" => "\u{22C5}",
        "integraltp" => "\u{2320}",
        "integralbt" => "\u{2321}",
        "angleleft" => "\u{2329}",
        "angleright" => "\u{232A}",
        "spade" => "\u{2660}",
        "club" => "\u{2663}",
        "heart" => "\u{2665}",
        "diamond" => "\u{2666}",

        // Adobe Glyph List private-use values for styled marks and pieces
        // of extensible symbols. These names do not denote whole operators.
        "copyrightserif" => "\u{F6D9}",
        "registerserif" => "\u{F6DA}",
        "trademarkserif" => "\u{F6DB}",
        "radicalex" => "\u{F8E5}",
        "arrowvertex" => "\u{F8E6}",
        "arrowhorizex" => "\u{F8E7}",
        "registersans" => "\u{F8E8}",
        "copyrightsans" => "\u{F8E9}",
        "trademarksans" => "\u{F8EA}",
        "parenlefttp" => "\u{F8EB}",
        "parenleftex" => "\u{F8EC}",
        "parenleftbt" => "\u{F8ED}",
        "bracketlefttp" => "\u{F8EE}",
        "bracketleftex" => "\u{F8EF}",
        "bracketleftbt" => "\u{F8F0}",
        "bracelefttp" => "\u{F8F1}",
        "braceleftmid" => "\u{F8F2}",
        "braceleftbt" => "\u{F8F3}",
        "braceex" => "\u{F8F4}",
        "integralex" => "\u{F8F5}",
        "parenrighttp" => "\u{F8F6}",
        "parenrightex" => "\u{F8F7}",
        "parenrightbt" => "\u{F8F8}",
        "bracketrighttp" => "\u{F8F9}",
        "bracketrightex" => "\u{F8FA}",
        "bracketrightbt" => "\u{F8FB}",
        "bracerighttp" => "\u{F8FC}",
        "bracerightmid" => "\u{F8FD}",
        "bracerightbt" => "\u{F8FE}",

        // ---- Ligatures ----
        "fi" => "fi",
        "fl" => "fl",
        "ff" => "ff",
        "ffi" => "ffi",
        "ffl" => "ffl",

        // ---- Spacing diacritic / accent glyphs ----
        // (grave handled in ASCII block as U+0060)
        "acute" => "\u{00B4}",
        "circumflex" => "\u{02C6}",
        "tilde" => "\u{02DC}",
        "breve" => "\u{02D8}",
        "dotaccent" => "\u{02D9}",
        "dieresis" => "\u{00A8}",
        "ring" => "\u{02DA}",
        "cedilla" => "\u{00B8}",
        "hungarumlaut" => "\u{02DD}",
        "ogonek" => "\u{02DB}",
        "caron" => "\u{02C7}",

        // ---- Latin-1 / Latin Extended letters: uppercase ----
        "Agrave" => "\u{00C0}",
        "Aacute" => "\u{00C1}",
        "Acircumflex" => "\u{00C2}",
        "Atilde" => "\u{00C3}",
        "Adieresis" => "\u{00C4}",
        "Aring" => "\u{00C5}",
        "AE" => "\u{00C6}",
        "Ccedilla" => "\u{00C7}",
        "Egrave" => "\u{00C8}",
        "Eacute" => "\u{00C9}",
        "Ecircumflex" => "\u{00CA}",
        "Edieresis" => "\u{00CB}",
        "Igrave" => "\u{00CC}",
        "Iacute" => "\u{00CD}",
        "Icircumflex" => "\u{00CE}",
        "Idieresis" => "\u{00CF}",
        "Eth" => "\u{00D0}",
        "Ntilde" => "\u{00D1}",
        "Ograve" => "\u{00D2}",
        "Oacute" => "\u{00D3}",
        "Ocircumflex" => "\u{00D4}",
        "Otilde" => "\u{00D5}",
        "Odieresis" => "\u{00D6}",
        "Oslash" => "\u{00D8}",
        "Ugrave" => "\u{00D9}",
        "Uacute" => "\u{00DA}",
        "Ucircumflex" => "\u{00DB}",
        "Udieresis" => "\u{00DC}",
        "Yacute" => "\u{00DD}",
        "Thorn" => "\u{00DE}",
        "Scaron" => "\u{0160}",
        "Zcaron" => "\u{017D}",
        "Ydieresis" => "\u{0178}",
        "OE" => "\u{0152}",
        "Lslash" => "\u{0141}",

        // ---- Latin-1 / Latin Extended letters: lowercase ----
        "germandbls" => "\u{00DF}",
        "agrave" => "\u{00E0}",
        "aacute" => "\u{00E1}",
        "acircumflex" => "\u{00E2}",
        "atilde" => "\u{00E3}",
        "adieresis" => "\u{00E4}",
        "aring" => "\u{00E5}",
        "ae" => "\u{00E6}",
        "ccedilla" => "\u{00E7}",
        "egrave" => "\u{00E8}",
        "eacute" => "\u{00E9}",
        "ecircumflex" => "\u{00EA}",
        "edieresis" => "\u{00EB}",
        "igrave" => "\u{00EC}",
        "iacute" => "\u{00ED}",
        "icircumflex" => "\u{00EE}",
        "idieresis" => "\u{00EF}",
        "eth" => "\u{00F0}",
        "ntilde" => "\u{00F1}",
        "ograve" => "\u{00F2}",
        "oacute" => "\u{00F3}",
        "ocircumflex" => "\u{00F4}",
        "otilde" => "\u{00F5}",
        "odieresis" => "\u{00F6}",
        "oslash" => "\u{00F8}",
        "ugrave" => "\u{00F9}",
        "uacute" => "\u{00FA}",
        "ucircumflex" => "\u{00FB}",
        "udieresis" => "\u{00FC}",
        "yacute" => "\u{00FD}",
        "thorn" => "\u{00FE}",
        "ydieresis" => "\u{00FF}",
        "scaron" => "\u{0161}",
        "zcaron" => "\u{017E}",
        "oe" => "\u{0153}",
        "lslash" => "\u{0142}",

        // ---- Greek lowercase (for the Symbol font) ----
        "alpha" => "\u{03B1}",
        "beta" => "\u{03B2}",
        "gamma" => "\u{03B3}",
        "delta" => "\u{03B4}",
        "epsilon" => "\u{03B5}",
        "zeta" => "\u{03B6}",
        "eta" => "\u{03B7}",
        "theta" => "\u{03B8}",
        "iota" => "\u{03B9}",
        "kappa" => "\u{03BA}",
        "lambda" => "\u{03BB}",
        "mu" => "\u{00B5}", // AGL maps "mu" to MICRO SIGN U+00B5
        "nu" => "\u{03BD}",
        "xi" => "\u{03BE}",
        "omicron" => "\u{03BF}",
        // "pi" is handled in the symbols block (U+03C0).
        "rho" => "\u{03C1}",
        "sigma" => "\u{03C3}",
        "sigma1" => "\u{03C2}", // final sigma
        "tau" => "\u{03C4}",
        "upsilon" => "\u{03C5}",
        "phi" => "\u{03C6}",
        "chi" => "\u{03C7}",
        "psi" => "\u{03C8}",
        "omega" => "\u{03C9}",

        // ---- Greek uppercase ----
        "Alpha" => "\u{0391}",
        "Beta" => "\u{0392}",
        "Gamma" => "\u{0393}",
        // "Delta" handled in symbols block (U+0394).
        "Epsilon" => "\u{0395}",
        "Zeta" => "\u{0396}",
        "Eta" => "\u{0397}",
        "Theta" => "\u{0398}",
        "Iota" => "\u{0399}",
        "Kappa" => "\u{039A}",
        "Lambda" => "\u{039B}",
        "Mu" => "\u{039C}",
        "Nu" => "\u{039D}",
        "Xi" => "\u{039E}",
        "Omicron" => "\u{039F}",
        "Pi" => "\u{03A0}",
        "Rho" => "\u{03A1}",
        "Sigma" => "\u{03A3}",
        "Tau" => "\u{03A4}",
        "Upsilon" => "\u{03A5}",
        "Phi" => "\u{03A6}",
        "Chi" => "\u{03A7}",
        "Psi" => "\u{03A8}",
        // "Omega" handled in symbols block (U+03A9).
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_ascii() {
        assert_eq!(glyph_name_to_string("A"), Some("A".to_string()));
        assert_eq!(glyph_name_to_string("space"), Some(" ".to_string()));
        assert_eq!(glyph_name_to_string("zero"), Some("0".to_string()));
        assert_eq!(glyph_name_to_string("asciitilde"), Some("~".to_string()));
        assert_eq!(glyph_name_to_string("at"), Some("@".to_string()));
    }

    #[test]
    fn typographic_punctuation() {
        assert_eq!(
            glyph_name_to_string("quoteleft"),
            Some("\u{2018}".to_string())
        );
        assert_eq!(
            glyph_name_to_string("quoteright"),
            Some("\u{2019}".to_string())
        );
        assert_eq!(
            glyph_name_to_string("quotesingle"),
            Some("\u{0027}".to_string())
        );
        assert_eq!(glyph_name_to_string("bullet"), Some("\u{2022}".to_string()));
        assert_eq!(glyph_name_to_string("endash"), Some("\u{2013}".to_string()));
        assert_eq!(glyph_name_to_string("emdash"), Some("\u{2014}".to_string()));
        assert_eq!(
            glyph_name_to_string("ellipsis"),
            Some("\u{2026}".to_string())
        );
        assert_eq!(
            glyph_name_to_string("trademark"),
            Some("\u{2122}".to_string())
        );
    }

    #[test]
    fn euro_both_cases() {
        assert_eq!(glyph_name_to_string("euro"), Some("\u{20AC}".to_string()));
        assert_eq!(glyph_name_to_string("Euro"), Some("\u{20AC}".to_string()));
    }

    #[test]
    fn ligatures() {
        assert_eq!(glyph_name_to_string("fi"), Some("fi".to_string()));
        assert_eq!(glyph_name_to_string("fl"), Some("fl".to_string()));
        assert_eq!(glyph_name_to_string("ff"), Some("ff".to_string()));
        assert_eq!(glyph_name_to_string("ffi"), Some("ffi".to_string()));
        assert_eq!(glyph_name_to_string("ffl"), Some("ffl".to_string()));
    }

    #[test]
    fn latin1_letters() {
        assert_eq!(glyph_name_to_string("aacute"), Some("\u{00E1}".to_string()));
        assert_eq!(
            glyph_name_to_string("Adieresis"),
            Some("\u{00C4}".to_string())
        );
        assert_eq!(
            glyph_name_to_string("germandbls"),
            Some("\u{00DF}".to_string())
        );
        assert_eq!(
            glyph_name_to_string("ydieresis"),
            Some("\u{00FF}".to_string())
        );
        assert_eq!(
            glyph_name_to_string("Ydieresis"),
            Some("\u{0178}".to_string())
        );
        assert_eq!(glyph_name_to_string("OE"), Some("\u{0152}".to_string()));
        assert_eq!(glyph_name_to_string("oe"), Some("\u{0153}".to_string()));
        assert_eq!(glyph_name_to_string("Lslash"), Some("\u{0141}".to_string()));
        assert_eq!(glyph_name_to_string("scaron"), Some("\u{0161}".to_string()));
    }

    #[test]
    fn greek() {
        assert_eq!(glyph_name_to_string("alpha"), Some("\u{03B1}".to_string()));
        assert_eq!(glyph_name_to_string("Omega"), Some("\u{03A9}".to_string()));
        assert_eq!(glyph_name_to_string("pi"), Some("\u{03C0}".to_string()));
        assert_eq!(glyph_name_to_string("Pi"), Some("\u{03A0}".to_string()));
        assert_eq!(glyph_name_to_string("Delta"), Some("\u{0394}".to_string()));
        // AGL "mu" is the micro sign, not Greek small letter mu.
        assert_eq!(glyph_name_to_string("mu"), Some("\u{00B5}".to_string()));
    }

    #[test]
    fn period_suffix_stripping() {
        assert_eq!(glyph_name_to_string("a.sc"), Some("a".to_string()));
        assert_eq!(glyph_name_to_string("A.alt01"), Some("A".to_string()));
        assert_eq!(glyph_name_to_string("space.sc"), Some(" ".to_string()));
        // Leading dot -> empty base -> None.
        assert_eq!(glyph_name_to_string(".notdef"), None);
    }

    #[test]
    fn uni_decoding() {
        // U+4E2D = 中
        assert_eq!(
            glyph_name_to_string("uni4E2D"),
            Some("\u{4E2D}".to_string())
        );
        assert_eq!(glyph_name_to_string("uni0041"), Some("A".to_string()));
        // Multiple groups concatenated.
        assert_eq!(glyph_name_to_string("uni00410042"), Some("AB".to_string()));
        // Surrogate half is skipped; with only a surrogate group the result is None.
        assert_eq!(glyph_name_to_string("uniD800"), None);
        // Mixed: valid + surrogate -> just the valid char.
        assert_eq!(glyph_name_to_string("uni0041D800"), Some("A".to_string()));
        // Wrong length (not a multiple of 4) -> None.
        assert_eq!(glyph_name_to_string("uni4E2"), None);
        // Lowercase hex is not accepted in uniXXXX form.
        assert_eq!(glyph_name_to_string("uni4e2d"), None);
    }

    #[test]
    fn u_decoding() {
        // 4 to 6 uppercase hex digits.
        assert_eq!(glyph_name_to_string("u4E2D"), Some("\u{4E2D}".to_string()));
        assert_eq!(
            glyph_name_to_string("u1F600"),
            Some("\u{1F600}".to_string())
        );
        assert_eq!(
            glyph_name_to_string("u10FFFF"),
            Some("\u{10FFFF}".to_string())
        );
        // Too short (3) and too long (7) -> None.
        assert_eq!(glyph_name_to_string("u4E2"), None);
        assert_eq!(glyph_name_to_string("u10FFFFF"), None);
        // Out of Unicode range -> None.
        assert_eq!(glyph_name_to_string("u110000"), None);
    }

    #[test]
    fn unknown_names() {
        assert!(glyph_name_to_string("bogusname123").is_none());
        assert!(glyph_name_to_string("").is_none());
        assert!(glyph_name_to_string("unihello").is_none());
    }

    #[test]
    fn char_helper() {
        assert_eq!(glyph_name_to_char("A"), Some('A'));
        assert_eq!(glyph_name_to_char("fi"), Some('f')); // first scalar of ligature
        assert_eq!(glyph_name_to_char("uni4E2D"), Some('\u{4E2D}'));
        assert_eq!(glyph_name_to_char("bogus"), None);
    }

    #[test]
    fn zapf_dingbats_glyph_list_is_complete_and_scoped() {
        // Non-ZapfDingbats AGL lookup must not collide with ZDGL `a<N>` names.
        assert_eq!(glyph_name_to_string("a19"), None);
        assert_eq!(glyph_name_to_char("a19"), None);

        // Issue #256 examples.
        assert_eq!(
            zapf_dingbats_glyph_name_to_string("a19"),
            Some("\u{2713}".to_string())
        ); // ✓
        assert_eq!(
            zapf_dingbats_glyph_name_to_string("a20"),
            Some("\u{2714}".to_string())
        ); // ✔
        assert_eq!(
            zapf_dingbats_glyph_name_to_string("a21"),
            Some("\u{2715}".to_string())
        ); // ✕
        assert_eq!(
            zapf_dingbats_glyph_name_to_string("a60"),
            Some("\u{2741}".to_string())
        ); // ❁
        assert_eq!(
            zapf_dingbats_glyph_name_to_string("a61"),
            Some("\u{2742}".to_string())
        ); // ❂
        assert_eq!(
            zapf_dingbats_glyph_name_to_string("a62"),
            Some("\u{2743}".to_string())
        ); // ❃
        assert_eq!(
            zapf_dingbats_glyph_name_to_string("a120"),
            Some("\u{2460}".to_string())
        ); // ①
        assert_eq!(
            zapf_dingbats_glyph_name_to_string("a123"),
            Some("\u{2463}".to_string())
        ); // ④

        // Every built-in ZapfDingbats encoding entry resolves to a Unicode scalar.
        for (code, name) in crate::encoding::ZAPF_DINGBATS_ENCODING.iter().enumerate() {
            if let Some(name) = name {
                assert!(
                    zapf_dingbats_glyph_name_to_char(name).is_some(),
                    "ZapfDingbats code {code:#x} ({name}) must map to Unicode"
                );
            }
        }

        // All 14 extra AFM ornamental bracket glyphs resolve too.
        for (name, expected) in [
            ("a89", '\u{2768}'),
            ("a90", '\u{2769}'),
            ("a93", '\u{276A}'),
            ("a94", '\u{276B}'),
            ("a91", '\u{276C}'),
            ("a92", '\u{276D}'),
            ("a205", '\u{276E}'),
            ("a85", '\u{276F}'),
            ("a206", '\u{2770}'),
            ("a86", '\u{2771}'),
            ("a87", '\u{2772}'),
            ("a88", '\u{2773}'),
            ("a95", '\u{2774}'),
            ("a96", '\u{2775}'),
        ] {
            assert_eq!(zapf_dingbats_glyph_name_to_char(name), Some(expected));
        }

        // Period suffix stripping and AGL fallback ("space", "uniXXXX") still work.
        assert_eq!(
            zapf_dingbats_glyph_name_to_char("a19.alt"),
            Some('\u{2713}')
        );
        assert_eq!(zapf_dingbats_glyph_name_to_char("space"), Some(' '));
        assert_eq!(
            zapf_dingbats_glyph_name_to_char("uni2702"),
            Some('\u{2702}')
        );
        // Gaps in ZDGL numbering (a80, a113..a116) remain unmapped.
        for gap in ["a80", "a113", "a114", "a115", "a116"] {
            assert_eq!(zapf_dingbats_glyph_name_to_char(gap), None);
        }
    }
}
