//! Built-in metrics for the 14 standard PDF fonts (PDF spec, Appendix D).
//!
//! Width tables indexed by WinAnsiEncoding (or native Symbol and Zapf
//! Dingbats codes), supplemented by name for other encodings.
//! Values are in 1/1000 of a text space unit.

pub struct StandardFontMetrics {
    pub widths: &'static [u16; 256],
    pub ascent: f64,
    pub descent: f64,
    pub bbox: [f64; 4],
}

pub fn lookup(name: &str) -> Option<&'static StandardFontMetrics> {
    let canonical = normalize_name(name);
    STANDARD_FONTS
        .iter()
        .find(|(n, _)| *n == canonical)
        .map(|(_, m)| m)
}

/// Rebuild missing simple-font widths in source-code order after applying
/// the font's effective encoding (ISO 32000-1 §9.6.2 and §9.6.6). Unknown
/// glyph names stay unset so the drawing face can supply its own advance.
pub fn encoded_widths(
    name: &str,
    encoding: Option<&crate::encoding::Encoding>,
    default_width: f64,
) -> Option<crate::CidWidths> {
    use crate::encoding::{SYMBOL_ENCODING, WIN_ANSI_ENCODING, ZAPF_DINGBATS_ENCODING};

    let name = normalize_name(name);
    let metrics = lookup(name)?;
    let slots = match name {
        "Symbol" => &SYMBOL_ENCODING,
        "ZapfDingbats" => &ZAPF_DINGBATS_ENCODING,
        _ => &WIN_ANSI_ENCODING,
    };
    let by_name = glyph_widths(name, slots, metrics);
    let mut widths = crate::CidWidths::new(default_width);
    for code in 0..=u8::MAX {
        let glyph = match encoding {
            Some(encoding) => encoding.glyph_name(code),
            None => slots[code as usize],
        };
        if let Some(&width) = glyph.and_then(|g| by_name.get(g)) {
            widths.set(u16::from(code), f64::from(width));
        }
    }
    Some(widths)
}

fn glyph_widths(
    name: &str,
    slots: &crate::encoding::EncodingTable,
    metrics: &StandardFontMetrics,
) -> std::collections::HashMap<&'static str, u16> {
    let mut by_name = std::collections::HashMap::with_capacity(315);
    for (&glyph, &width) in slots.iter().zip(metrics.widths) {
        if let Some(glyph) = glyph {
            by_name.insert(glyph, width);
        }
    }
    // AFM names available to /Differences even when the native PDF
    // encoding has no slot for them.
    match name {
        "Symbol" => {
            by_name.insert("apple", 790);
        }
        "ZapfDingbats" => by_name.extend([
            ("a89", 390),
            ("a90", 390),
            ("a93", 317),
            ("a94", 317),
            ("a91", 276),
            ("a92", 276),
            ("a205", 509),
            ("a85", 509),
            ("a206", 410),
            ("a86", 410),
            ("a87", 234),
            ("a88", 234),
            ("a95", 334),
            ("a96", 334),
        ]),
        _ => {
            let column = match name {
                "Helvetica" | "Helvetica-Oblique" => 0,
                "Helvetica-Bold" | "Helvetica-BoldOblique" => 1,
                "Times-Roman" => 2,
                "Times-Bold" => 3,
                "Times-Italic" => 4,
                "Times-BoldItalic" => 5,
                _ => 6, // All Courier faces are monospaced.
            };
            for &(names, widths) in EXTRA_LATIN_WIDTHS {
                for &glyph in names {
                    by_name.insert(glyph, widths[column]);
                }
            }
        }
    }
    by_name
}

// Adobe Core 14 AFM advances for glyphs outside WinAnsi, grouped by identical
// widths. Columns are Helvetica (regular, bold), Times (roman, bold, italic,
// bold italic), Courier. Oblique Helvetica and Courier use their upright widths.
#[rustfmt::skip]
static EXTRA_LATIN_WIDTHS: &[(&[&str], [u16; 7])] = &[
    (&["Abreve", "Amacron", "Aogonek"], [667, 722, 722, 722, 611, 667, 600]),
    (&["Cacute", "Ccaron"], [722, 722, 667, 722, 667, 667, 600]),
    (&["Dcaron", "Dcroat", "Uhungarumlaut", "Umacron", "Uogonek", "Uring"], [722, 722, 722, 722, 722, 722, 600]),
    (&["Delta"], [612, 612, 612, 612, 612, 612, 600]),
    (&["Ecaron", "Edotaccent", "Emacron", "Eogonek"], [667, 667, 611, 667, 611, 667, 600]),
    (&["Gbreve", "Gcommaaccent", "Ohungarumlaut", "Omacron"], [778, 778, 722, 778, 722, 722, 600]),
    (&["Idotaccent", "Imacron", "Iogonek"], [278, 278, 333, 389, 333, 389, 600]),
    (&["Kcommaaccent"], [667, 722, 722, 778, 667, 667, 600]),
    (&["Lacute", "Lcommaaccent", "Lslash"], [556, 611, 611, 667, 556, 611, 600]),
    (&["Lcaron"], [556, 611, 611, 667, 611, 611, 600]),
    (&["Nacute", "Ncaron", "Ncommaaccent"], [722, 722, 722, 722, 667, 722, 600]),
    (&["Racute", "Rcaron", "Rcommaaccent"], [722, 722, 667, 722, 611, 667, 600]),
    (&["Sacute", "Scedilla", "Scommaaccent"], [667, 667, 556, 556, 500, 556, 600]),
    (&["Tcaron", "Tcommaaccent", "Zacute", "Zdotaccent"], [611, 611, 611, 667, 556, 611, 600]),
    (&["abreve", "amacron", "aogonek"], [556, 556, 444, 500, 500, 500, 600]),
    (&["breve", "caron", "dotaccent", "hungarumlaut", "ogonek", "ring"], [333, 333, 333, 333, 333, 333, 600]),
    (&["cacute", "ccaron"], [500, 556, 444, 444, 444, 444, 600]),
    (&["commaaccent"], [250, 250, 250, 250, 250, 250, 600]),
    (&["dcaron"], [643, 743, 588, 672, 544, 608, 600]),
    (&["dcroat"], [556, 611, 500, 556, 500, 500, 600]),
    (&["dotlessi", "imacron"], [278, 278, 278, 278, 278, 278, 600]),
    (&["ecaron", "edotaccent", "emacron", "eogonek"], [556, 556, 444, 444, 444, 444, 600]),
    (&["fi", "fl"], [500, 611, 556, 556, 500, 556, 600]),
    (&["fraction"], [167, 167, 167, 167, 167, 167, 600]),
    (&["gbreve", "gcommaaccent", "ohungarumlaut", "omacron"], [556, 611, 500, 500, 500, 500, 600]),
    (&["greaterequal", "lessequal", "notequal"], [549, 549, 549, 549, 549, 549, 600]),
    (&["iogonek", "lacute", "lcommaaccent", "lslash"], [222, 278, 278, 278, 278, 278, 600]),
    (&["kcommaaccent"], [500, 556, 500, 556, 444, 500, 600]),
    (&["lcaron"], [299, 400, 344, 394, 300, 382, 600]),
    (&["lozenge"], [471, 494, 471, 494, 471, 494, 600]),
    (&["minus"], [584, 584, 564, 570, 675, 606, 600]),
    (&["nacute", "ncaron", "ncommaaccent", "uhungarumlaut", "umacron", "uogonek", "uring"], [556, 611, 500, 556, 500, 556, 600]),
    (&["partialdiff"], [476, 494, 476, 494, 476, 494, 600]),
    (&["racute", "rcaron", "rcommaaccent"], [333, 389, 333, 444, 389, 389, 600]),
    (&["radical"], [453, 549, 453, 549, 453, 549, 600]),
    (&["sacute", "scedilla", "scommaaccent"], [500, 556, 389, 389, 389, 389, 600]),
    (&["summation"], [600, 600, 600, 600, 600, 600, 600]),
    (&["tcaron"], [317, 389, 326, 416, 300, 366, 600]),
    (&["tcommaaccent"], [278, 333, 278, 333, 278, 278, 600]),
    (&["zacute", "zdotaccent"], [500, 500, 444, 444, 389, 389, 600]),
];

fn normalize_name(name: &str) -> &str {
    match name {
        "Arial" | "ArialMT" => "Helvetica",
        "Arial,Bold" | "Arial-Bold" | "Arial-BoldMT" => "Helvetica-Bold",
        "Arial,Italic" | "Arial-Italic" | "Arial-ItalicMT" => "Helvetica-Oblique",
        "Arial,BoldItalic" | "Arial-BoldItalic" | "Arial-BoldItalicMT" => "Helvetica-BoldOblique",
        "TimesNewRoman" | "TimesNewRomanPS" | "TimesNewRomanPSMT" => "Times-Roman",
        "TimesNewRoman,Bold" | "TimesNewRomanPS-Bold" | "TimesNewRomanPS-BoldMT" => "Times-Bold",
        "TimesNewRoman,Italic" | "TimesNewRomanPS-Italic" | "TimesNewRomanPS-ItalicMT" => {
            "Times-Italic"
        }
        "TimesNewRoman,BoldItalic"
        | "TimesNewRomanPS-BoldItalic"
        | "TimesNewRomanPS-BoldItalicMT" => "Times-BoldItalic",
        "CourierNew" | "CourierNewPSMT" => "Courier",
        "CourierNew,Bold" | "CourierNew-Bold" | "CourierNewPS-BoldMT" => "Courier-Bold",
        "CourierNew,Italic" | "CourierNew-Italic" | "CourierNewPS-ItalicMT" => "Courier-Oblique",
        "CourierNew,BoldItalic" | "CourierNew-BoldItalic" | "CourierNewPS-BoldItalicMT" => {
            "Courier-BoldOblique"
        }
        "ZaDb" => "ZapfDingbats",
        other => other,
    }
}

/// Bundled Foxit/PDFium Standard-14 raw CFF bytes when the
/// `embed-standard-14-fonts` feature is enabled.
#[cfg(feature = "embed-standard-14-fonts")]
pub fn bundled_cff(name: &str) -> Option<&'static [u8]> {
    bundled_slot(name).map(|slot| BUNDLED_CFFS[slot])
}

#[cfg(feature = "embed-standard-14-fonts")]
pub(crate) struct BundledOtf {
    pub font_data: std::sync::Arc<[u8]>,
    pub builtin_encoding_gids: Option<std::collections::HashMap<u16, u16>>,
    pub units_per_em: f64,
}

/// Supply the mappings a bare CFF lacks, once per bundled face. Its own
/// charstring widths are in 1000-unit design space, independent of PDF
/// /Widths and of any /Differences applied by a particular document.
#[cfg(feature = "embed-standard-14-fonts")]
fn wrap_bundled_cff(data: &[u8], is_zapf: bool) -> Option<Vec<u8>> {
    let cff = crate::parse_cff_table_safe(data)?;
    let mut hmtx = Vec::with_capacity(usize::from(cff.number_of_glyphs()) * 4);
    let mut unicode = std::collections::BTreeMap::new();
    for gid in 0..cff.number_of_glyphs() {
        let id = ttf_parser::GlyphId(gid);
        hmtx.extend_from_slice(&cff.glyph_width(id)?.to_be_bytes());
        hmtx.extend_from_slice(&0i16.to_be_bytes()); // CFF positions the outline.
        let Some(text) = cff.glyph_name(id).and_then(|name| {
            if is_zapf {
                crate::glyph_list::zapf_dingbats_glyph_name_to_string(name)
            } else {
                crate::glyph_list::glyph_name_to_string(name)
            }
        }) else {
            continue;
        };
        // A ligature such as fi must not claim the Unicode slot for f.
        let mut chars = text.chars();
        if let (Some(ch), None) = (chars.next(), chars.next()) {
            unicode.entry(ch as u32).or_insert(u32::from(gid));
        }
    }

    // One Windows Unicode full-repertoire subtable (format 12), with a
    // single-codepoint group for each scalar in increasing order.
    let groups = unicode.len() as u32;
    let mut cmap = Vec::with_capacity(28 + 12 * unicode.len());
    // Version, subtable count, platform ID, encoding ID.
    for value in [0u16, 1, 3, 10] {
        cmap.extend_from_slice(&value.to_be_bytes());
    }
    cmap.extend_from_slice(&12u32.to_be_bytes()); // subtable offset
    cmap.extend_from_slice(&12u16.to_be_bytes()); // format
    cmap.extend_from_slice(&0u16.to_be_bytes()); // reserved
    cmap.extend_from_slice(&(16 + 12 * groups).to_be_bytes());
    cmap.extend_from_slice(&0u32.to_be_bytes()); // language
    cmap.extend_from_slice(&groups.to_be_bytes());
    for (scalar, gid) in unicode {
        cmap.extend_from_slice(&scalar.to_be_bytes());
        cmap.extend_from_slice(&scalar.to_be_bytes());
        cmap.extend_from_slice(&gid.to_be_bytes());
    }
    Some(crate::wrap_cff_with_tables(data, &cmap, &hmtx))
}

/// Lazily wrapped OpenType/CFF program for a bundled Standard-14 face, shared
/// across pages and documents via `Arc<[u8]>`.
#[cfg(feature = "embed-standard-14-fonts")]
pub(crate) fn bundled_otf(name: &str) -> Option<&'static BundledOtf> {
    use std::sync::{Arc, OnceLock};
    static WRAPPED: [OnceLock<Option<BundledOtf>>; 14] = [const { OnceLock::new() }; 14];

    let slot = bundled_slot(name)?;
    let is_zapf = normalize_name(name) == "ZapfDingbats";
    WRAPPED[slot]
        .get_or_init(|| {
            let otf = wrap_bundled_cff(BUNDLED_CFFS[slot], is_zapf)?;
            let face = crate::parse_ttf_face_safe(&otf, 0).ok()?;
            let units_per_em = f64::from(face.units_per_em());
            let builtin_encoding_gids = crate::build_cff_encoding_map(&otf);
            Some(BundledOtf {
                font_data: Arc::from(otf),
                builtin_encoding_gids,
                units_per_em,
            })
        })
        .as_ref()
}

#[cfg(feature = "embed-standard-14-fonts")]
fn bundled_slot(name: &str) -> Option<usize> {
    match normalize_name(name) {
        "Helvetica" => Some(0),
        "Helvetica-Bold" => Some(1),
        "Helvetica-Oblique" => Some(2),
        "Helvetica-BoldOblique" => Some(3),
        "Times-Roman" => Some(4),
        "Times-Bold" => Some(5),
        "Times-Italic" => Some(6),
        "Times-BoldItalic" => Some(7),
        "Courier" => Some(8),
        "Courier-Bold" => Some(9),
        "Courier-Oblique" => Some(10),
        "Courier-BoldOblique" => Some(11),
        "Symbol" => Some(12),
        "ZapfDingbats" => Some(13),
        _ => None,
    }
}

#[cfg(feature = "embed-standard-14-fonts")]
static BUNDLED_CFFS: [&[u8]; 14] = [
    include_bytes!("../data/standard14/FoxitSans.pfb"),
    include_bytes!("../data/standard14/FoxitSansBold.pfb"),
    include_bytes!("../data/standard14/FoxitSansItalic.pfb"),
    include_bytes!("../data/standard14/FoxitSansBoldItalic.pfb"),
    include_bytes!("../data/standard14/FoxitSerif.pfb"),
    include_bytes!("../data/standard14/FoxitSerifBold.pfb"),
    include_bytes!("../data/standard14/FoxitSerifItalic.pfb"),
    include_bytes!("../data/standard14/FoxitSerifBoldItalic.pfb"),
    include_bytes!("../data/standard14/FoxitFixed.pfb"),
    include_bytes!("../data/standard14/FoxitFixedBold.pfb"),
    include_bytes!("../data/standard14/FoxitFixedItalic.pfb"),
    include_bytes!("../data/standard14/FoxitFixedBoldItalic.pfb"),
    include_bytes!("../data/standard14/FoxitSymbol.pfb"),
    include_bytes!("../data/standard14/FoxitDingbats.pfb"),
];

static STANDARD_FONTS: &[(&str, StandardFontMetrics)] = &[
    (
        "Helvetica",
        StandardFontMetrics {
            widths: &HELVETICA_WIDTHS,
            ascent: 718.0,
            descent: -207.0,
            bbox: [-166.0, -225.0, 1000.0, 931.0],
        },
    ),
    (
        "Helvetica-Bold",
        StandardFontMetrics {
            widths: &HELVETICA_BOLD_WIDTHS,
            ascent: 718.0,
            descent: -207.0,
            bbox: [-170.0, -228.0, 1003.0, 962.0],
        },
    ),
    (
        "Helvetica-Oblique",
        StandardFontMetrics {
            widths: &HELVETICA_WIDTHS, // same widths as Helvetica
            ascent: 718.0,
            descent: -207.0,
            bbox: [-170.0, -225.0, 1116.0, 931.0],
        },
    ),
    (
        "Helvetica-BoldOblique",
        StandardFontMetrics {
            widths: &HELVETICA_BOLD_WIDTHS,
            ascent: 718.0,
            descent: -207.0,
            bbox: [-174.0, -228.0, 1114.0, 962.0],
        },
    ),
    (
        "Times-Roman",
        StandardFontMetrics {
            widths: &TIMES_ROMAN_WIDTHS,
            ascent: 683.0,
            descent: -217.0,
            bbox: [-168.0, -218.0, 1000.0, 898.0],
        },
    ),
    (
        "Times-Bold",
        StandardFontMetrics {
            widths: &TIMES_BOLD_WIDTHS,
            ascent: 683.0,
            descent: -217.0,
            bbox: [-168.0, -218.0, 1000.0, 935.0],
        },
    ),
    (
        "Times-Italic",
        StandardFontMetrics {
            widths: &TIMES_ITALIC_WIDTHS,
            ascent: 683.0,
            descent: -217.0,
            bbox: [-169.0, -217.0, 1010.0, 883.0],
        },
    ),
    (
        "Times-BoldItalic",
        StandardFontMetrics {
            widths: &TIMES_BOLD_ITALIC_WIDTHS,
            ascent: 683.0,
            descent: -217.0,
            bbox: [-200.0, -218.0, 996.0, 921.0],
        },
    ),
    (
        "Courier",
        StandardFontMetrics {
            widths: &COURIER_WIDTHS,
            ascent: 629.0,
            descent: -157.0,
            bbox: [-23.0, -250.0, 715.0, 805.0],
        },
    ),
    (
        "Courier-Bold",
        StandardFontMetrics {
            widths: &COURIER_WIDTHS, // all Courier variants are monospaced 600
            ascent: 629.0,
            descent: -157.0,
            bbox: [-113.0, -250.0, 749.0, 801.0],
        },
    ),
    (
        "Courier-Oblique",
        StandardFontMetrics {
            widths: &COURIER_WIDTHS,
            ascent: 629.0,
            descent: -157.0,
            bbox: [-27.0, -250.0, 849.0, 805.0],
        },
    ),
    (
        "Courier-BoldOblique",
        StandardFontMetrics {
            widths: &COURIER_WIDTHS,
            ascent: 629.0,
            descent: -157.0,
            bbox: [-57.0, -250.0, 869.0, 801.0],
        },
    ),
    (
        "Symbol",
        StandardFontMetrics {
            widths: &SYMBOL_WIDTHS,
            ascent: 800.0,
            descent: -200.0,
            bbox: [-180.0, -293.0, 1090.0, 1010.0],
        },
    ),
    (
        "ZapfDingbats",
        StandardFontMetrics {
            widths: &ZAPF_DINGBATS_WIDTHS,
            ascent: 800.0,
            descent: -200.0,
            bbox: [-1.0, -143.0, 981.0, 820.0],
        },
    ),
];

// Helvetica — WinAnsiEncoding widths (char codes 0-255)
#[rustfmt::skip]
static HELVETICA_WIDTHS: [u16; 256] = [
    0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0, // 0-15
    0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0, // 16-31
//  sp  !   "   #   $   %   &   '   (   )   *   +   ,   -   .   /
    278,278,355,556,556,889,667,191,333,333,389,584,278,333,278,278,
//  0   1   2   3   4   5   6   7   8   9   :   ;   <   =   >   ?
    556,556,556,556,556,556,556,556,556,556,278,278,584,584,584,556,
//  @   A   B   C   D   E   F   G   H   I   J   K   L   M   N   O
    1015,667,667,722,722,667,611,778,722,278,500,667,556,833,722,778,
//  P   Q   R   S   T   U   V   W   X   Y   Z   [   \   ]   ^   _
    667,778,722,667,611,722,667,944,667,667,611,278,278,278,469,556,
//  `   a   b   c   d   e   f   g   h   i   j   k   l   m   n   o
    333,556,556,500,556,556,278,556,556,222,222,500,222,833,556,556,
//  p   q   r   s   t   u   v   w   x   y   z   {   |   }   ~ DEL
    556,556,333,500,278,556,500,722,500,500,500,334,260,334,584,0,
//  128-143: Euro,x,quotesinglbase,florin,quotedblbase,ellipsis,dagger,daggerdbl,
//           circumflex,perthousand,Scaron,guilsinglleft,OE,x,Zcaron,x
    556,0,222,556,333,1000,556,556,333,1000,667,333,1000,0,611,0,
//  144-159: x,quoteleft,quoteright,quotedblleft,quotedblright,bullet,endash,emdash,
//           tilde,trademark,scaron,guilsinglright,oe,x,zcaron,Ydieresis
    0,222,222,333,333,350,556,1000,333,1000,500,333,944,0,500,667,
//  160-175: nbspace,exclamdown,cent,sterling,currency,yen,brokenbar,section,
//           dieresis,copyright,ordfeminine,guillemotleft,logicalnot,sfthyphen,registered,macron
    278,333,556,556,556,556,260,556,333,737,370,556,584,333,737,333,
//  176-191: degree,plusminus,twosuperior,threesuperior,acute,mu,paragraph,periodcentered,
//           cedilla,onesuperior,ordmasculine,guillemotright,onequarter,onehalf,threequarters,questiondown
    400,584,333,333,333,556,537,278,333,333,365,556,834,834,834,611,
//  192-207: Agrave,Aacute,Acircumflex,Atilde,Adieresis,Aring,AE,Ccedilla,
//           Egrave,Eacute,Ecircumflex,Edieresis,Igrave,Iacute,Icircumflex,Idieresis
    667,667,667,667,667,667,1000,722,667,667,667,667,278,278,278,278,
//  208-223: Eth,Ntilde,Ograve,Oacute,Ocircumflex,Otilde,Odieresis,multiply,
//           Oslash,Ugrave,Uacute,Ucircumflex,Udieresis,Yacute,Thorn,germandbls
    722,722,778,778,778,778,778,584,778,722,722,722,722,667,667,611,
//  224-239: agrave,aacute,acircumflex,atilde,adieresis,aring,ae,ccedilla,
//           egrave,eacute,ecircumflex,edieresis,igrave,iacute,icircumflex,idieresis
    556,556,556,556,556,556,889,500,556,556,556,556,278,278,278,278,
//  240-255: eth,ntilde,ograve,oacute,ocircumflex,otilde,odieresis,divide,
//           oslash,ugrave,uacute,ucircumflex,udieresis,yacute,thorn,ydieresis
    556,556,556,556,556,556,556,584,611,556,556,556,556,500,556,500,
];

// Helvetica-Bold — WinAnsiEncoding widths
#[rustfmt::skip]
static HELVETICA_BOLD_WIDTHS: [u16; 256] = [
    0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,
    0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,
//  sp  !   "   #   $   %   &   '   (   )   *   +   ,   -   .   /
    278,333,474,556,556,889,722,238,333,333,389,584,278,333,278,278,
//  0   1   2   3   4   5   6   7   8   9   :   ;   <   =   >   ?
    556,556,556,556,556,556,556,556,556,556,333,333,584,584,584,611,
//  @   A   B   C   D   E   F   G   H   I   J   K   L   M   N   O
    975,722,722,722,722,667,611,778,722,278,556,722,611,833,722,778,
//  P   Q   R   S   T   U   V   W   X   Y   Z   [   \   ]   ^   _
    667,778,722,667,611,722,667,944,667,667,611,333,278,333,584,556,
//  `   a   b   c   d   e   f   g   h   i   j   k   l   m   n   o
    333,556,611,556,611,556,333,611,611,278,278,556,278,889,611,611,
//  p   q   r   s   t   u   v   w   x   y   z   {   |   }   ~ DEL
    611,611,389,556,333,611,556,778,556,556,500,389,280,389,584,0,
//  128-143
    556,0,278,556,500,1000,556,556,333,1000,667,333,1000,0,611,0,
//  144-159
    0,278,278,500,500,350,556,1000,333,1000,556,333,944,0,500,667,
//  160-175
    278,333,556,556,556,556,280,556,333,737,370,556,584,333,737,333,
//  176-191
    400,584,333,333,333,611,556,278,333,333,365,556,834,834,834,611,
//  192-207
    722,722,722,722,722,722,1000,722,667,667,667,667,278,278,278,278,
//  208-223
    722,722,778,778,778,778,778,584,778,722,722,722,722,667,667,611,
//  224-239
    556,556,556,556,556,556,889,556,556,556,556,556,278,278,278,278,
//  240-255
    611,611,611,611,611,611,611,584,611,611,611,611,611,556,611,556,
];

// Times-Roman — WinAnsiEncoding widths
#[rustfmt::skip]
static TIMES_ROMAN_WIDTHS: [u16; 256] = [
    0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,
    0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,
//  sp  !   "   #   $   %   &   '   (   )   *   +   ,   -   .   /
    250,333,408,500,500,833,778,180,333,333,500,564,250,333,250,278,
//  0   1   2   3   4   5   6   7   8   9   :   ;   <   =   >   ?
    500,500,500,500,500,500,500,500,500,500,278,278,564,564,564,444,
//  @   A   B   C   D   E   F   G   H   I   J   K   L   M   N   O
    921,722,667,667,722,611,556,722,722,333,389,722,611,889,722,722,
//  P   Q   R   S   T   U   V   W   X   Y   Z   [   \   ]   ^   _
    556,722,667,556,611,722,722,944,722,722,611,333,278,333,469,500,
//  `   a   b   c   d   e   f   g   h   i   j   k   l   m   n   o
    333,444,500,444,500,444,333,500,500,278,278,500,278,778,500,500,
//  p   q   r   s   t   u   v   w   x   y   z   {   |   }   ~ DEL
    500,500,333,389,278,500,500,722,500,500,444,480,200,480,541,0,
//  128-143
    500,0,333,500,444,1000,500,500,333,1000,556,333,889,0,611,0,
//  144-159
    0,333,333,444,444,350,500,1000,333,980,389,333,722,0,444,722,
//  160-175
    250,333,500,500,500,500,200,500,333,760,276,500,564,333,760,333,
//  176-191
    400,564,300,300,333,500,453,250,333,300,310,500,750,750,750,444,
//  192-207
    722,722,722,722,722,722,889,667,611,611,611,611,333,333,333,333,
//  208-223
    722,722,722,722,722,722,722,564,722,722,722,722,722,722,556,500,
//  224-239
    444,444,444,444,444,444,667,444,444,444,444,444,278,278,278,278,
//  240-255
    500,500,500,500,500,500,500,564,500,500,500,500,500,500,500,500,
];

// Times-Bold — WinAnsiEncoding widths
#[rustfmt::skip]
static TIMES_BOLD_WIDTHS: [u16; 256] = [
    0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,
    0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,
//  sp  !   "   #   $   %   &   '   (   )   *   +   ,   -   .   /
    250,333,555,500,500,1000,833,278,333,333,500,570,250,333,250,278,
//  0   1   2   3   4   5   6   7   8   9   :   ;   <   =   >   ?
    500,500,500,500,500,500,500,500,500,500,333,333,570,570,570,500,
//  @   A   B   C   D   E   F   G   H   I   J   K   L   M   N   O
    930,722,667,722,722,667,611,778,778,389,500,778,667,944,722,778,
//  P   Q   R   S   T   U   V   W   X   Y   Z   [   \   ]   ^   _
    611,778,722,556,667,722,722,1000,722,722,667,333,278,333,581,500,
//  `   a   b   c   d   e   f   g   h   i   j   k   l   m   n   o
    333,500,556,444,556,444,333,500,556,278,333,556,278,833,556,500,
//  p   q   r   s   t   u   v   w   x   y   z   {   |   }   ~ DEL
    556,556,444,389,333,556,500,722,500,500,444,394,220,394,520,0,
//  128-143
    500,0,333,500,500,1000,500,500,333,1000,556,333,1000,0,667,0,
//  144-159
    0,333,333,500,500,350,500,1000,333,1000,389,333,722,0,444,722,
//  160-175
    250,333,500,500,500,500,220,500,333,747,300,500,570,333,747,333,
//  176-191
    400,570,300,300,333,556,540,250,333,300,330,500,750,750,750,500,
//  192-207
    722,722,722,722,722,722,1000,722,667,667,667,667,389,389,389,389,
//  208-223
    722,722,778,778,778,778,778,570,778,722,722,722,722,722,611,556,
//  224-239
    500,500,500,500,500,500,722,444,444,444,444,444,278,278,278,278,
//  240-255
    500,556,500,500,500,500,500,570,500,556,556,556,556,500,556,500,
];

// Times-Italic — WinAnsiEncoding widths
#[rustfmt::skip]
static TIMES_ITALIC_WIDTHS: [u16; 256] = [
    0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,
    0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,
//  sp  !   "   #   $   %   &   '   (   )   *   +   ,   -   .   /
    250,333,420,500,500,833,778,214,333,333,500,675,250,333,250,278,
//  0   1   2   3   4   5   6   7   8   9   :   ;   <   =   >   ?
    500,500,500,500,500,500,500,500,500,500,333,333,675,675,675,500,
//  @   A   B   C   D   E   F   G   H   I   J   K   L   M   N   O
    920,611,611,667,722,611,611,722,722,333,444,667,556,833,667,722,
//  P   Q   R   S   T   U   V   W   X   Y   Z   [   \   ]   ^   _
    611,722,611,500,556,722,611,833,611,556,556,389,278,389,422,500,
//  `   a   b   c   d   e   f   g   h   i   j   k   l   m   n   o
    333,500,500,444,500,444,278,500,500,278,278,444,278,722,500,500,
//  p   q   r   s   t   u   v   w   x   y   z   {   |   }   ~ DEL
    500,500,389,389,278,500,444,667,444,444,389,400,275,400,541,0,
//  128-143
    500,0,333,500,556,889,500,500,333,1000,500,333,944,0,556,0,
//  144-159
    0,333,333,556,556,350,500,889,333,980,389,333,667,0,389,556,
//  160-175
    250,389,500,500,500,500,275,500,333,760,276,500,675,333,760,333,
//  176-191
    400,675,300,300,333,500,523,250,333,300,310,500,750,750,750,500,
//  192-207
    611,611,611,611,611,611,889,667,611,611,611,611,333,333,333,333,
//  208-223
    722,667,722,722,722,722,722,675,722,722,722,722,722,556,611,500,
//  224-239
    500,500,500,500,500,500,667,444,444,444,444,444,278,278,278,278,
//  240-255
    500,500,500,500,500,500,500,675,500,500,500,500,500,444,500,444,
];

// Times-BoldItalic — WinAnsiEncoding widths
#[rustfmt::skip]
static TIMES_BOLD_ITALIC_WIDTHS: [u16; 256] = [
    0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,
    0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,
//  sp  !   "   #   $   %   &   '   (   )   *   +   ,   -   .   /
    250,389,555,500,500,833,778,278,333,333,500,570,250,333,250,278,
//  0   1   2   3   4   5   6   7   8   9   :   ;   <   =   >   ?
    500,500,500,500,500,500,500,500,500,500,333,333,570,570,570,500,
//  @   A   B   C   D   E   F   G   H   I   J   K   L   M   N   O
    832,667,667,667,722,667,667,722,778,389,500,667,611,889,722,722,
//  P   Q   R   S   T   U   V   W   X   Y   Z   [   \   ]   ^   _
    611,722,667,556,611,722,667,889,667,611,611,333,278,333,570,500,
//  `   a   b   c   d   e   f   g   h   i   j   k   l   m   n   o
    333,500,500,444,500,444,333,500,556,278,278,500,278,778,556,500,
//  p   q   r   s   t   u   v   w   x   y   z   {   |   }   ~ DEL
    500,500,389,389,278,556,444,667,500,444,389,348,220,348,570,0,
//  128-143
    500,0,333,500,500,1000,500,500,333,1000,556,333,944,0,611,0,
//  144-159
    0,333,333,500,500,350,500,1000,333,1000,389,333,722,0,389,611,
//  160-175
    250,389,500,500,500,500,220,500,333,747,266,500,606,333,747,333,
//  176-191
    400,570,300,300,333,576,500,250,333,300,300,500,750,750,750,500,
//  192-207
    667,667,667,667,667,667,944,667,667,667,667,667,389,389,389,389,
//  208-223
    722,722,722,722,722,722,722,570,722,722,722,722,722,611,611,500,
//  224-239
    500,500,500,500,500,500,722,444,444,444,444,444,278,278,278,278,
//  240-255
    500,556,500,500,500,500,500,570,500,556,556,556,556,444,500,444,
];

// Courier (monospaced — all 600)
#[rustfmt::skip]
static COURIER_WIDTHS: [u16; 256] = {
    let mut w = [0u16; 256];
    let mut i = 32;
    while i < 256 {
        w[i] = 600;
        i += 1;
    }
    // Also set the common extended chars (128-159 WinAnsi range)
    w[128] = 600; // Euro
    w[130] = 600; // quotesinglbase
    w[131] = 600; // florin
    w[132] = 600; // quotedblbase
    w[133] = 600; // ellipsis
    w[134] = 600; // dagger
    w[135] = 600; // daggerdbl
    w[136] = 600; // circumflex
    w[137] = 600; // perthousand
    w[138] = 600; // Scaron
    w[139] = 600; // guilsinglleft
    w[140] = 600; // OE
    w[142] = 600; // Zcaron
    w[145] = 600; // quoteleft
    w[146] = 600; // quoteright
    w[147] = 600; // quotedblleft
    w[148] = 600; // quotedblright
    w[149] = 600; // bullet
    w[150] = 600; // endash
    w[151] = 600; // emdash
    w[152] = 600; // tilde
    w[153] = 600; // trademark
    w[154] = 600; // scaron
    w[155] = 600; // guilsinglright
    w[156] = 600; // oe
    w[158] = 600; // zcaron
    w[159] = 600; // Ydieresis
    w
};

// Symbol — indexed by Symbol encoding (same char codes used in PDF)
#[rustfmt::skip]
static SYMBOL_WIDTHS: [u16; 256] = [
    0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,
    0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,
//  sp  !   ∀   #   ∃   %   &   ∍   (   )   ∗   +   ,   −   .   /
    250,333,713,500,549,833,778,439,333,333,500,549,250,549,250,278,
//  0   1   2   3   4   5   6   7   8   9   :   ;   <   =   >   ?
    500,500,500,500,500,500,500,500,500,500,278,278,549,549,549,444,
//  ≅   Α   Β   Χ   Δ   Ε   Φ   Γ   Η   Ι   ϑ   Κ   Λ   Μ   Ν   Ο
    549,722,667,722,612,611,763,603,722,333,631,722,686,889,722,722,
//  Π   Θ   Ρ   Σ   Τ   Υ   ς   Ω   Ξ   Ψ   Ζ   [   ∴   ]   ⊥   _
    768,741,556,592,611,690,439,768,645,795,611,333,863,333,658,500,
//  _   α   β   χ   δ   ε   φ   γ   η   ι   ϕ   κ   λ   μ   ν   ο
    500,631,549,549,494,439,521,411,603,329,603,549,549,576,521,549,
//  π   θ   ρ   σ   τ   υ   ϖ   ω   ξ   ψ   ζ   {   |   }   ∼  DEL
    549,521,549,603,439,576,713,686,493,686,494,480,200,480,549,0,
    0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,
    0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,
//  160-175
    750,620,247,549,167,713,500,753,753,753,753,1042,987,603,987,603,
//  176-191
    400,549,411,549,549,713,494,460,549,549,549,549,1000,603,1000,658,
//  192-207
    823,686,795,987,768,768,823,768,768,713,713,713,713,713,713,713,
//  208-223
    768,713,790,790,890,823,549,250,713,603,603,1042,987,603,987,603,
//  224-239
    494,329,790,790,786,713,384,384,384,384,384,384,494,494,494,494,
//  240-255
    0,329,274,686,686,686,384,384,384,384,384,384,494,494,494,0,
];

// ZapfDingbats
#[rustfmt::skip]
static ZAPF_DINGBATS_WIDTHS: [u16; 256] = [
    0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,
    0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,
//  sp  ✁  ✂  ✃  ✄  ☎  ✆  ✇  ✈  ✉  ☛  ☞  ✌  ✍  ✎  ✏
    278,974,961,974,980,719,789,790,791,690,960,939,549,855,911,933,
//  ✐  ✑  ✒  ✓  ✔  ✕  ✖  ✗  ✘  ✙  ✚  ✛  ✜  ✝  ✞  ✟
    911,945,974,755,846,762,761,571,677,763,760,759,754,494,552,537,
//  ✠  ✡  ✢  ✣  ✤  ✥  ✦  ✧  ★  ✩  ✪  ✫  ✬  ✭  ✮  ✯
    577,692,786,788,788,790,793,794,816,823,789,841,823,833,816,831,
//  ✰  ✱  ✲  ✳  ✴  ✵  ✶  ✷  ✸  ✹  ✺  ✻  ✼  ✽  ✾  ✿
    923,744,723,749,790,792,695,776,768,792,759,707,708,682,701,826,
//  ❀  ❁  ❂  ❃  ❄  ❅  ❆  ❇  ❈  ❉  ❊  ❋  ●  ❍  ■  ❏
    815,789,789,707,687,696,689,786,787,713,791,785,791,873,761,762,
//  ❐  ❑  ❒  ▲  ▼  ◆  ❖  ◗  ❘  ❙  ❚  ❛  ❜  ❝  ❞  DEL
    762,759,759,892,892,788,784,438,138,277,415,392,392,668,668,0,
    0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,
    0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,0,
//  160-175
    0,732,544,544,910,667,760,760,776,595,694,626,788,788,788,788,
//  176-191
    788,788,788,788,788,788,788,788,788,788,788,788,788,788,788,788,
//  192-207
    788,788,788,788,788,788,788,788,788,788,788,788,788,788,788,788,
//  208-223
    788,788,788,788,894,838,1016,458,748,924,748,918,927,928,928,834,
//  224-239
    873,828,924,924,917,930,931,463,883,836,836,867,867,696,696,874,
//  240-255
    0,874,760,946,771,865,771,888,967,888,831,873,927,970,918,0,
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoding::{Encoding, STANDARD_ENCODING, SYMBOL_ENCODING, ZAPF_DINGBATS_ENCODING};

    #[test]
    fn standard_fonts_cover_native_encodings_and_all_afm_names() {
        for &(name, ref metrics) in STANDARD_FONTS {
            let (slots, native, count) = match name {
                "Symbol" => (&SYMBOL_ENCODING, &SYMBOL_ENCODING, 190),
                "ZapfDingbats" => (&ZAPF_DINGBATS_ENCODING, &ZAPF_DINGBATS_ENCODING, 202),
                _ => (&crate::encoding::WIN_ANSI_ENCODING, &STANDARD_ENCODING, 315),
            };
            let by_name = glyph_widths(name, slots, metrics);
            assert_eq!(by_name.len(), count, "{name}");
            assert!(by_name.values().all(|&width| width > 0), "{name}");
            let mut encoding = Encoding::from_base(native);
            let first = native.iter().flatten().next().unwrap();
            encoding.apply_difference(1, first);
            let widths = encoded_widths(name, Some(&encoding), 1000.0).unwrap();
            for code in 0..=u8::MAX {
                if let Some(glyph) = encoding.glyph_name(code) {
                    assert_eq!(
                        widths.get_opt(u16::from(code)),
                        Some(f64::from(by_name[glyph])),
                        "{name} {code} /{glyph}"
                    );
                } else {
                    assert_eq!(widths.get_opt(u16::from(code)), None, "{name} {code}");
                }
            }
        }
    }

    #[test]
    fn zadb_alias_resolves_to_zapf_dingbats_metrics_and_widths() {
        let zadb = lookup("ZaDb").expect("ZaDb must resolve to ZapfDingbats metrics");
        let zapf = lookup("ZapfDingbats").unwrap();
        assert_eq!(zadb.widths, zapf.widths);
        assert_eq!(zadb.ascent, zapf.ascent);
        assert_eq!(zadb.descent, zapf.descent);
        let widths = encoded_widths("ZaDb", None, 1000.0).unwrap();
        assert_eq!(widths.get_opt(33), Some(974.0));
        assert_eq!(widths.get_opt(51), Some(f64::from(zapf.widths[51])));
    }

    #[cfg(feature = "embed-standard-14-fonts")]
    #[test]
    fn bundled_horizontal_metrics_match_the_cff_glyph_order() {
        for &(name, _) in STANDARD_FONTS {
            let cff = ttf_parser::cff::Table::parse(bundled_cff(name).unwrap()).unwrap();
            let otf = bundled_otf(name).unwrap();
            let face = ttf_parser::Face::parse(&otf.font_data, 0).unwrap();
            assert_eq!(face.number_of_glyphs(), cff.number_of_glyphs(), "{name}");
            for gid in 0..cff.number_of_glyphs() {
                let id = ttf_parser::GlyphId(gid);
                let advance = cff.glyph_width(id).unwrap();
                assert_eq!(
                    face.glyph_hor_advance(id),
                    Some(advance),
                    "{name} gid {gid}"
                );
            }
        }
    }

    #[cfg(feature = "embed-standard-14-fonts")]
    #[test]
    fn bundled_standard_14_outlines_parse_and_render_visible_glyphs() {
        for &(name, _) in STANDARD_FONTS {
            let metrics_only =
                crate::LoadedFont::new_standard(name.to_string()).expect("new_standard");
            assert!(
                !metrics_only.has_font_data(),
                "new_standard stays metrics-only"
            );
            let mut loaded = crate::LoadedFont::new_standard_bundled(name.to_string())
                .expect("new_standard_bundled");
            assert!(loaded.has_font_data(), "{name} must report has_font_data()");
            assert!(loaded.is_substitute, "{name} bundled face is a substitute");
            let (enc, sample_codes): (Encoding, &[u8]) = match name {
                "Symbol" => (
                    Encoding::from_base(&SYMBOL_ENCODING),
                    &[65, 66, 112, 165, 229], // Alpha, Beta, pi, infinity, summation
                ),
                "ZapfDingbats" => (
                    Encoding::from_base(&ZAPF_DINGBATS_ENCODING),
                    &[33, 34, 51, 52, 65], // a1, a2, a19, a20, a35
                ),
                _ => (
                    Encoding::from_base(&crate::encoding::WIN_ANSI_ENCODING),
                    &[b'A', b'g', b'0', b'$', 0x80], // A, g, 0, $, Euro
                ),
            };
            loaded.encoding = Some(enc);
            for &code in sample_codes {
                let gid = loaded
                    .code_to_gid(u16::from(code))
                    .unwrap_or_else(|| panic!("{name}: code {code} did not resolve to a GID"));
                assert_ne!(gid, 0, "{name}: code {code} mapped to .notdef");
                let outline = loaded.glyph_outline(gid).unwrap_or_else(|| {
                    panic!("{name}: missing outline for code {code} (gid {gid})")
                });
                assert!(
                    !outline.commands.is_empty(),
                    "{name}: empty outline for code {code} (gid {gid})"
                );
            }
        }
        // Common PostScript/Acrobat aliases resolve to the same bundled faces.
        for alias in ["ArialMT", "TimesNewRomanPSMT", "CourierNewPSMT", "ZaDb"] {
            assert!(bundled_cff(alias).is_some(), "alias {alias} must resolve");
            let loaded = crate::LoadedFont::new_standard_bundled(alias.to_string()).expect("alias");
            assert!(loaded.has_font_data(), "{alias} must have bundled outlines");
        }
    }
}
