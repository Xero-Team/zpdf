//! Document builder: author new PDFs from scratch with pages, text, and images.
//!
//! [`DocumentBuilder`] creates a PDF without requiring an existing file.
//! Supports pages, standard-14 fonts, and image placement.
//!
//! # Example
//! ```no_run
//! use zpdf_writer::DocumentBuilder;
//!
//! let mut builder = DocumentBuilder::new();
//! let page = builder.add_page(612.0, 792.0);
//! builder.add_text(page, "Hello, PDF!", 50.0, 700.0, "Helvetica", 24.0, (0.0, 0.0, 0.0))?;
//! let pdf_bytes = builder.build()?;
//! std::fs::write("output.pdf", pdf_bytes)?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

pub use zpdf_core::StructRole;
use zpdf_core::{encode_text_string, escape_text, ObjectId, PdfDict, PdfName, PdfObject, Result};
pub use zpdf_display_list::BlendMode;

#[path = "builder_fallback.rs"]
mod fallback;

/// Default maximum cumulative expanded Type 2 charstring byte budget (8 MiB)
/// used when preflighting dense CFF1 font subsetting in [`DocumentBuilder`].
///
/// This accommodates large CJK documents (>20,000 distinct CFF1 ideographs)
/// while still bounding CPU and memory against adversarial CFF subroutine
/// bombs. Override per builder via [`DocumentBuilder::with_cff_subset_budget`]
/// or [`DocumentBuilder::set_cff_subset_budget`].
pub const DEFAULT_CFF_SUBSET_BUDGET: usize = crate::cff::DEFAULT_MAX_EXPANDED_BYTES;

/// A handle to a page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PageHandle(u32);

/// A handle to an embedded image XObject, returned by
/// [`DocumentBuilder::embed_image`] or [`DocumentBuilder::embed_image_with_options`].
///
/// Placing the same handle multiple times (on the same page or across pages)
/// emits only a single image XObject stream (and a single `/SMask` stream for
/// RGBA images).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ImageHandle(u32);

/// Fidelity and color-management options for an embedded image XObject
/// (ISO 32000-1 §8.9.5, §8.6.5.5).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct ImageOptions {
    /// Emit `/Interpolate true` on the image dictionary (and on its `/SMask`
    /// when present). Defaults to `false`, omitting `/Interpolate` to preserve
    /// the ISO 32000-1 Table 89 default.
    pub interpolate: bool,
    /// Optional raw ICC color profile bytes. When set, the main image uses
    /// `/ColorSpace [/ICCBased <n> 0 R]` referencing a Flate-compressed ICC
    /// profile stream whose `/N` matches the image's color channel count (1
    /// for Gray, 3 for RGB, 4 for CMYK) and whose `/Alternate` matches the
    /// corresponding device color space. Identical profiles are deduplicated
    /// across images. Alpha `/SMask` streams always remain `/DeviceGray`.
    pub icc_profile: Option<Vec<u8>>,
}

impl ImageOptions {
    /// Default options (`interpolate = false`, `icc_profile = None`).
    pub const fn new() -> Self {
        Self {
            interpolate: false,
            icc_profile: None,
        }
    }

    /// Enable or disable `/Interpolate true` on the image (and its `/SMask`).
    pub const fn with_interpolate(mut self, interpolate: bool) -> Self {
        self.interpolate = interpolate;
        self
    }

    /// Attach an ICC color profile to emit `/ColorSpace [/ICCBased ...]`.
    pub fn with_icc_profile(mut self, profile: Vec<u8>) -> Self {
        self.icc_profile = Some(profile);
        self
    }
}

/// Image data for embedding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageData {
    /// JPEG stream (DCTDecode). `components` must be `1` (Gray), `3` (RGB),
    /// or `4` (CMYK).
    Jpeg {
        data: Vec<u8>,
        width: u32,
        height: u32,
        components: u8,
    },
    /// Raw 8-bit RGB pixels (FlateDecode, `/BitsPerComponent 8`).
    Rgb8 {
        width: u32,
        height: u32,
        pixels: Vec<u8>,
    },
    /// Raw 8-bit RGBA pixels (FlateDecode RGB + 8-bit `/SMask` alpha).
    Rgba8 {
        width: u32,
        height: u32,
        pixels: Vec<u8>,
    },
    /// Raw 16-bit RGB pixels (FlateDecode, `/BitsPerComponent 16`, serialized
    /// big-endian per ISO 32000-1 §8.9.3). Length must be `width * height * 3`.
    Rgb16 {
        width: u32,
        height: u32,
        pixels: Vec<u16>,
    },
    /// Raw 16-bit RGBA pixels (FlateDecode 16-bit RGB + 16-bit `/SMask` alpha,
    /// serialized big-endian per ISO 32000-1 §8.9.3). Length must be
    /// `width * height * 4`.
    Rgba16 {
        width: u32,
        height: u32,
        pixels: Vec<u16>,
    },
}

impl ImageData {
    /// Construct [`ImageData::Rgb16`] from big-endian 16-bit RGB sample bytes
    /// (such as raw 16-bit PNG scanline data).
    pub fn from_rgb16_be(width: u32, height: u32, bytes: &[u8]) -> Result<Self> {
        let expected_bytes = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(6));
        if width == 0 || height == 0 || expected_bytes != Some(bytes.len()) {
            return Err(zpdf_core::Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "16-bit RGB byte buffer size does not match dimensions",
            )));
        }
        let pixels = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_be_bytes(pair))
            .collect();
        Ok(Self::Rgb16 {
            width,
            height,
            pixels,
        })
    }

    /// Construct [`ImageData::Rgba16`] from big-endian 16-bit RGBA sample
    /// bytes (such as raw 16-bit PNG scanline data).
    pub fn from_rgba16_be(width: u32, height: u32, bytes: &[u8]) -> Result<Self> {
        let expected_bytes = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(8));
        if width == 0 || height == 0 || expected_bytes != Some(bytes.len()) {
            return Err(zpdf_core::Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "16-bit RGBA byte buffer size does not match dimensions",
            )));
        }
        let pixels = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_be_bytes(pair))
            .collect();
        Ok(Self::Rgba16 {
            width,
            height,
            pixels,
        })
    }

    /// Color channel count for this image (excluding alpha): 1 (Gray), 3 (RGB),
    /// or 4 (CMYK). Returns `None` for invalid JPEG component counts.
    fn color_components(&self) -> Option<u8> {
        match self {
            ImageData::Jpeg { components, .. } => match components {
                1 | 3 | 4 => Some(*components),
                _ => None,
            },
            ImageData::Rgb8 { .. }
            | ImageData::Rgba8 { .. }
            | ImageData::Rgb16 { .. }
            | ImageData::Rgba16 { .. } => Some(3),
        }
    }
}

/// Stored image entry inside [`DocumentBuilder`], deduplicated by content +
/// options so repeated placements share one XObject (and `/SMask`).
#[derive(PartialEq, Eq)]
struct StoredImage {
    image: ImageData,
    options: ImageOptions,
}

impl StoredImage {
    /// Deterministic 64-bit FNV-1a content hash used as a bucket key before
    /// exact equality comparison (preventing any hash-collision aliasing).
    fn content_hash(&self) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let feed = |h: &mut u64, bytes: &[u8]| {
            for &b in bytes {
                *h ^= u64::from(b);
                *h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
        };
        match &self.image {
            ImageData::Jpeg {
                data,
                width,
                height,
                components,
            } => {
                feed(&mut h, &[1, *components]);
                feed(&mut h, &width.to_le_bytes());
                feed(&mut h, &height.to_le_bytes());
                feed(&mut h, &(data.len() as u64).to_le_bytes());
                feed(&mut h, data);
            }
            ImageData::Rgb8 {
                width,
                height,
                pixels,
            } => {
                feed(&mut h, &[2]);
                feed(&mut h, &width.to_le_bytes());
                feed(&mut h, &height.to_le_bytes());
                feed(&mut h, &(pixels.len() as u64).to_le_bytes());
                feed(&mut h, pixels);
            }
            ImageData::Rgba8 {
                width,
                height,
                pixels,
            } => {
                feed(&mut h, &[3]);
                feed(&mut h, &width.to_le_bytes());
                feed(&mut h, &height.to_le_bytes());
                feed(&mut h, &(pixels.len() as u64).to_le_bytes());
                feed(&mut h, pixels);
            }
            ImageData::Rgb16 {
                width,
                height,
                pixels,
            } => {
                feed(&mut h, &[4]);
                feed(&mut h, &width.to_le_bytes());
                feed(&mut h, &height.to_le_bytes());
                feed(&mut h, &(pixels.len() as u64).to_le_bytes());
                for &sample in pixels {
                    feed(&mut h, &sample.to_be_bytes());
                }
            }
            ImageData::Rgba16 {
                width,
                height,
                pixels,
            } => {
                feed(&mut h, &[5]);
                feed(&mut h, &width.to_le_bytes());
                feed(&mut h, &height.to_le_bytes());
                feed(&mut h, &(pixels.len() as u64).to_le_bytes());
                for &sample in pixels {
                    feed(&mut h, &sample.to_be_bytes());
                }
            }
        }
        feed(&mut h, &[u8::from(self.options.interpolate)]);
        match &self.options.icc_profile {
            Some(icc) => {
                feed(&mut h, &[1]);
                feed(&mut h, &(icc.len() as u64).to_le_bytes());
                feed(&mut h, icc);
            }
            None => feed(&mut h, &[0]),
        }
        h
    }
}

/// A structure-element tag for a page item: the role (`/S`) and optional
/// accessibility text (`/Alt`, `/ActualText`). When present, the item's
/// painting operators are wrapped in a marked-content sequence
/// (`/Role << /MCID N >> BDC … EMC`) and a matching `/StructElem` is emitted
/// in the document's `/StructTreeRoot` — producing a Tagged PDF.
#[derive(Debug, Clone)]
pub struct TagSpec {
    /// The structure role (`/S`), e.g. `P`, `H1`, `Figure`.
    pub role: StructRole,
    /// `/Alt` — an alternate textual description (required for `Figure`).
    pub alt: Option<String>,
    /// `/ActualText` — the exact replacement text for the item.
    pub actual_text: Option<String>,
}

pub use fallback::{ShapedTextOptions, TextDirection};

/// One shaped glyph positioned in page coordinates for `PageItem::ShapedText`.
#[derive(Debug, Clone)]
pub(super) struct ShapedGlyph {
    pub(super) gid: u16,
    pub(super) x: f64,
    pub(super) y: f64,
    pub(super) hmtx_width_milli: u16,
    pub(super) unicode: String,
}

/// Item to place on a page.
enum PageItem {
    Text {
        text: String,
        x: f64,
        y: f64,
        font_name: String,
        size: f64,
        color: (f64, f64, f64),
        tag: Option<TagSpec>,
    },
    ShapedText {
        glyphs: Vec<ShapedGlyph>,
        font_name: String,
        size: f64,
        color: (f64, f64, f64),
        tag: Option<TagSpec>,
    },
    Image {
        handle: ImageHandle,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        tag: Option<TagSpec>,
    },
    Path {
        segments: Vec<PathSegment>,
        style: PathStyle,
        options: PathPaintOptions,
        tag: Option<TagSpec>,
    },
}

/// One segment of a vector path, in page coordinates.
#[derive(Debug, Clone, Copy)]
pub enum PathSegment {
    /// Begin a new subpath at (x, y).
    MoveTo { x: f64, y: f64 },
    /// Straight line to (x, y).
    LineTo { x: f64, y: f64 },
    /// Cubic Bézier to (x3, y3) with control points (x1, y1), (x2, y2).
    CurveTo {
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        x3: f64,
        y3: f64,
    },
    /// Axis-aligned rectangle (x, y, width, height).
    Rect {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    },
    /// Close the current subpath.
    Close,
}

/// How a path is painted.
#[derive(Debug, Clone, Copy)]
pub struct PathStyle {
    /// Stroke color; `None` disables stroking.
    pub stroke: Option<(f64, f64, f64)>,
    /// Fill color (nonzero winding); `None` disables filling.
    pub fill: Option<(f64, f64, f64)>,
    /// Stroke width in points.
    pub line_width: f64,
}

impl Default for PathStyle {
    fn default() -> Self {
        Self {
            stroke: Some((0.0, 0.0, 0.0)),
            fill: None,
            line_width: 1.0,
        }
    }
}

/// Graphics-state paint options for a vector path (ISO 32000-1 §8.4.5,
/// §11.3.5, §11.6).
///
/// Each path painted with [`DocumentBuilder::add_path_with_options`] runs
/// inside its own isolated `q … Q` graphics-state scope, so opacity and blend
/// mode never leak into subsequent text, images, or paths.
///
/// **Per-path opacity vs. transparency-group opacity:** `fill_opacity` (`/ca`)
/// and `stroke_opacity` (`/CA`) apply individually to each painted path, not
/// as a shared transparency group across multiple paths. Overlapping
/// translucent paths therefore composite on top of each other in drawing
/// order (matching individual ink or highlighter strokes).
///
/// # Example
/// ```no_run
/// use zpdf_writer::{BlendMode, DocumentBuilder, PathPaintOptions, PathSegment, PathStyle};
///
/// let mut builder = DocumentBuilder::new();
/// let page = builder.add_page(300.0, 200.0);
///
/// // 1. Normal opaque text underneath.
/// builder.add_text(page, "Highlighted text", 40.0, 120.0, "Helvetica", 18.0, (0.0, 0.0, 0.0))?;
///
/// // 2. Translucent ink path (normal blend, 50% fill opacity).
/// builder.add_path_with_options(
///     page,
///     vec![PathSegment::Rect { x: 30.0, y: 40.0, width: 120.0, height: 30.0 }],
///     PathStyle { fill: Some((0.1, 0.4, 0.9)), stroke: None, line_width: 1.0 },
///     PathPaintOptions::new().with_fill_opacity(0.5),
/// )?;
///
/// // 3. Highlighter stroke over text using Multiply blend mode.
/// builder.add_path_with_options(
///     page,
///     vec![PathSegment::Rect { x: 36.0, y: 114.0, width: 150.0, height: 24.0 }],
///     PathStyle { fill: Some((1.0, 0.95, 0.2)), stroke: None, line_width: 1.0 },
///     PathPaintOptions::new()
///         .with_fill_opacity(0.45)
///         .with_blend_mode(BlendMode::Multiply),
/// )?;
///
/// // 4. Subsequent content automatically renders opaque with Normal blending.
/// builder.add_path(
///     page,
///     vec![PathSegment::Rect { x: 200.0, y: 40.0, width: 60.0, height: 30.0 }],
///     PathStyle { fill: Some((0.0, 0.0, 0.0)), stroke: None, line_width: 1.0 },
/// )?;
/// let _pdf = builder.build()?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PathPaintOptions {
    /// Non-stroking (fill) constant opacity (`/ca`), finite and in `[0.0, 1.0]`.
    pub fill_opacity: f64,
    /// Stroking constant opacity (`/CA`), finite and in `[0.0, 1.0]`.
    pub stroke_opacity: f64,
    /// Blend mode (`/BM`). Defaults to [`BlendMode::Normal`].
    pub blend_mode: BlendMode,
}

impl Default for PathPaintOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl PathPaintOptions {
    /// Default opaque, normal-blend options (`fill_opacity = 1.0`,
    /// `stroke_opacity = 1.0`, `blend_mode = BlendMode::Normal`).
    pub const fn new() -> Self {
        Self {
            fill_opacity: 1.0,
            stroke_opacity: 1.0,
            blend_mode: BlendMode::Normal,
        }
    }

    /// Set both `fill_opacity` (`/ca`) and `stroke_opacity` (`/CA`).
    pub const fn with_opacity(mut self, opacity: f64) -> Self {
        self.fill_opacity = opacity;
        self.stroke_opacity = opacity;
        self
    }

    /// Set the non-stroking (fill) opacity (`/ca`).
    pub const fn with_fill_opacity(mut self, opacity: f64) -> Self {
        self.fill_opacity = opacity;
        self
    }

    /// Set the stroking opacity (`/CA`).
    pub const fn with_stroke_opacity(mut self, opacity: f64) -> Self {
        self.stroke_opacity = opacity;
        self
    }

    /// Set the blend mode (`/BM`).
    pub const fn with_blend_mode(mut self, blend_mode: BlendMode) -> Self {
        self.blend_mode = blend_mode;
        self
    }

    fn normalized(self) -> Result<Self> {
        let norm = |value: f64, label: &str| -> Result<f64> {
            if !value.is_finite() || !(0.0..=1.0).contains(&value) {
                return Err(zpdf_core::Error::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("{label} must be finite and within [0.0, 1.0]"),
                )));
            }
            // Canonicalize -0.0 to +0.0 so dedup keys and PDF reals are consistent.
            Ok(if value == 0.0 { 0.0 } else { value })
        };
        Ok(Self {
            fill_opacity: norm(self.fill_opacity, "fill_opacity")?,
            stroke_opacity: norm(self.stroke_opacity, "stroke_opacity")?,
            blend_mode: self.blend_mode,
        })
    }

    fn ext_gstate_key(self) -> Option<ExtGStateKey> {
        if self.fill_opacity == 1.0
            && self.stroke_opacity == 1.0
            && self.blend_mode == BlendMode::Normal
        {
            None
        } else {
            Some(ExtGStateKey {
                fill_opacity_bits: self.fill_opacity.to_bits(),
                stroke_opacity_bits: self.stroke_opacity.to_bits(),
                blend_mode: self.blend_mode,
            })
        }
    }
}

/// Canonical deduplication key for an `/ExtGState` resource dictionary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ExtGStateKey {
    fill_opacity_bits: u64,
    stroke_opacity_bits: u64,
    blend_mode: BlendMode,
}

impl ExtGStateKey {
    fn to_pdf_dict(self) -> PdfDict {
        let mut dict = PdfDict::new();
        dict.insert(
            PdfName::new("Type"),
            PdfObject::Name(PdfName::new("ExtGState")),
        );
        dict.insert(
            PdfName::new("ca"),
            PdfObject::Real(f64::from_bits(self.fill_opacity_bits)),
        );
        dict.insert(
            PdfName::new("CA"),
            PdfObject::Real(f64::from_bits(self.stroke_opacity_bits)),
        );
        dict.insert(
            PdfName::new("BM"),
            PdfObject::Name(PdfName::new(self.blend_mode.pdf_name())),
        );
        dict
    }
}

/// A page being built.
struct PageState {
    width: f64,
    height: f64,
    items: Vec<PageItem>,
}

/// The embedding kind — a simple WinAnsi TrueType font (the original path)
/// or a composite Type0 font (CJK-capable, TrueType- or CFF-flavored).
#[allow(clippy::large_enum_variant)] // WinAnsi carries a 256-entry width table; fonts are few.
enum EmbeddedKind {
    /// Simple-font TrueType with a WinAnsiEncoding byte width table.
    WinAnsi { widths: [u16; 256] },
    /// Composite (Type0) font. The 2-byte code emitted in the content stream
    /// is interpreted per `encoding`; `vertical` selects horizontal vs.
    /// vertical writing mode (Identity-H vs Identity-V, or a predefined CMap's
    /// horizontal vs vertical variant).
    Composite {
        program: FontProgram,
        encoding: CidEncoding,
        vertical: bool,
    },
}

/// The font-program flavor, which decides `/FontFile2` vs `/FontFile3` and
/// the descendant `/Subtype` (`CIDFontType2` vs `CIDFontType0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FontProgram {
    /// TrueType outlines (`glyf`/`loca`) — `/FontFile2`, `CIDFontType2`.
    TrueType,
    /// CFF outlines (an OTF `CFF ` table or raw CFF) — `/FontFile3 /OpenType`,
    /// `CIDFontType0`.
    OpenTypeCff,
}

/// One font program and one mapping per code across the entire document.
/// All codes refer to the final subset, including glyphs produced by GSUB.
#[derive(Default)]
struct PreparedCompositeFont {
    scalars: HashMap<char, u16>,
    shaped: HashMap<u16, ShapedCode>,
    unicode: HashMap<u16, String>,
    has_shared_codes: bool,
    remapped_subset: Option<crate::cff::RemappedCffSubset>,
}

/// The same code and width drive /W, /ToUnicode and TJ positioning.
struct ShapedCode {
    code: u16,
    width_milli: u16,
}

/// The 2-byte CID encoding a composite (Type0) font uses, selecting the Type0
/// `/Encoding` name, the meaning of the 2-byte content-stream code, and the
/// `/CIDToGIDMap` strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CidEncoding {
    /// `Identity-H` (and `Identity-V` when vertical): the 2-byte code is the
    /// CID. TrueType uses GID identity; CID-keyed CFF uses its retained charset.
    /// Any character the font's Unicode cmap maps is encodable.
    Identity,
    /// A predefined Adobe Unicode CMap (`UniGB-UCS2`, `UniJIS-UCS2`,
    /// `UniKS-UCS2`, `UniCNS-UCS2`, or their `-V` vertical variants): the
    /// 2-byte code is the Unicode scalar, and `/CIDToGIDMap` is an explicit
    /// table mapping collection CIDs to GIDs via the font's cmap. CID-keyed CFF
    /// must already match that collection. Unsupported characters are rejected.
    Predefined(PredefinedOrdering),
}

/// The Adobe CJK collection a predefined CMap targets (ISO 32000-1 Annex C).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PredefinedOrdering {
    /// GB / Simplified Chinese — `UniGB-UCS2` / `UniGB-UCS2-V`.
    Gb,
    /// JIS / Japanese — `UniJIS-UCS2` / `UniJIS-UCS2-V`.
    Jis,
    /// KS / Korean — `UniKS-UCS2` / `UniKS-UCS2-V`.
    Ks,
    /// CNS / Traditional Chinese — `UniCNS-UCS2` / `UniCNS-UCS2-V`.
    Cns,
}

impl PredefinedOrdering {
    /// The horizontal CMap name (`/Encoding` on the Type0 font).
    fn cmap_name(self, vertical: bool) -> &'static str {
        match (self, vertical) {
            (PredefinedOrdering::Gb, false) => "UniGB-UCS2-H",
            (PredefinedOrdering::Gb, true) => "UniGB-UCS2-V",
            (PredefinedOrdering::Jis, false) => "UniJIS-UCS2-H",
            (PredefinedOrdering::Jis, true) => "UniJIS-UCS2-V",
            (PredefinedOrdering::Ks, false) => "UniKS-UCS2-H",
            (PredefinedOrdering::Ks, true) => "UniKS-UCS2-V",
            (PredefinedOrdering::Cns, false) => "UniCNS-UCS2-H",
            (PredefinedOrdering::Cns, true) => "UniCNS-UCS2-V",
        }
    }

    /// The `/CIDSystemInfo` ordering string for this collection.
    fn ordering(self) -> &'static str {
        match self {
            PredefinedOrdering::Gb => "GB1",
            PredefinedOrdering::Jis => "Japan1",
            PredefinedOrdering::Ks => "Korea1",
            PredefinedOrdering::Cns => "CNS1",
        }
    }

    /// The `/CIDSystemInfo` supplement for this collection (a stable, common
    /// value; supplements vary by renderer but the writer does not embed the
    /// predefined CMap bytes themselves, only the name, so this is advisory).
    fn supplement(self) -> i64 {
        match self {
            PredefinedOrdering::Gb => 5,
            PredefinedOrdering::Jis => 6,
            PredefinedOrdering::Ks => 2,
            PredefinedOrdering::Cns => 4,
        }
    }
}

/// An embedded font, parsed once at `embed_font` / `embed_composite_font`
/// time. The `kind` selects the emission path; `data` is the raw font bytes.
struct EmbeddedFont {
    /// PostScript-style name used as /BaseFont.
    ps_name: String,
    /// The raw font file (embedded, optionally subset, as FontFile2/3).
    data: Vec<u8>,
    ascent: f64,
    descent: f64,
    cap_height: f64,
    bbox: [f64; 4],
    italic_angle: f64,
    kind: EmbeddedKind,
}

/// A handle to an embedded font, returned by [`DocumentBuilder::embed_font`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EmbeddedFontHandle(u32);

/// Document information (`/Info`) metadata written when building a PDF with
/// [`DocumentBuilder`] (ISO 32000-1 §14.3.3).
///
/// All fields are optional. When every field is `None`, [`DocumentBuilder::build`]
/// omits the `/Info` object and trailer entry entirely so default output stays
/// byte-for-byte deterministic. Dates (`/CreationDate`, `/ModDate`) are never
/// synthesized from wall-clock time automatically; supply explicit ISO 32000-1
/// §7.9.4 PDF date strings (`D:YYYY[MM[DD[HH[mm[SS[OHH'mm']]]]]]`) when needed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DocumentMetadata {
    /// `/Title` — the document's title.
    pub title: Option<String>,
    /// `/Author` — the name of the person who created the document.
    pub author: Option<String>,
    /// `/Subject` — the subject of the document.
    pub subject: Option<String>,
    /// `/Keywords` — keywords associated with the document.
    pub keywords: Option<String>,
    /// `/Creator` — the application that created the original document.
    pub creator: Option<String>,
    /// `/Producer` — the application that produced the PDF.
    pub producer: Option<String>,
    /// `/CreationDate` — PDF date string (`D:YYYY...`, ISO 32000-1 §7.9.4).
    pub creation_date: Option<String>,
    /// `/ModDate` — PDF date string (`D:YYYY...`, ISO 32000-1 §7.9.4).
    pub mod_date: Option<String>,
}

impl DocumentMetadata {
    /// Create an empty metadata record (all fields `None`).
    pub fn new() -> Self {
        Self::default()
    }

    /// True when no metadata fields are set.
    pub fn is_empty(&self) -> bool {
        self.title.is_none()
            && self.author.is_none()
            && self.subject.is_none()
            && self.keywords.is_none()
            && self.creator.is_none()
            && self.producer.is_none()
            && self.creation_date.is_none()
            && self.mod_date.is_none()
    }

    /// Set `/Title`.
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Set `/Author`.
    pub fn with_author(mut self, author: impl Into<String>) -> Self {
        self.author = Some(author.into());
        self
    }

    /// Set `/Subject`.
    pub fn with_subject(mut self, subject: impl Into<String>) -> Self {
        self.subject = Some(subject.into());
        self
    }

    /// Set `/Keywords`.
    pub fn with_keywords(mut self, keywords: impl Into<String>) -> Self {
        self.keywords = Some(keywords.into());
        self
    }

    /// Set `/Creator`.
    pub fn with_creator(mut self, creator: impl Into<String>) -> Self {
        self.creator = Some(creator.into());
        self
    }

    /// Set `/Producer`.
    pub fn with_producer(mut self, producer: impl Into<String>) -> Self {
        self.producer = Some(producer.into());
        self
    }

    /// Set `/CreationDate` (ISO 32000-1 §7.9.4 PDF date string, e.g. `"D:20261219120000Z"`).
    pub fn with_creation_date(mut self, date: impl Into<String>) -> Self {
        self.creation_date = Some(date.into());
        self
    }

    /// Set `/ModDate` (ISO 32000-1 §7.9.4 PDF date string, e.g. `"D:20261219120000Z"`).
    pub fn with_mod_date(mut self, date: impl Into<String>) -> Self {
        self.mod_date = Some(date.into());
        self
    }

    /// Build the PDF `/Info` dictionary, validating any date fields per
    /// ISO 32000-1 §7.9.4 and encoding text strings per §7.9.2.2.
    fn to_pdf_dict(&self) -> Result<PdfDict> {
        let mut dict = PdfDict::new();
        for (key, value) in [
            ("Title", &self.title),
            ("Author", &self.author),
            ("Subject", &self.subject),
            ("Keywords", &self.keywords),
            ("Creator", &self.creator),
            ("Producer", &self.producer),
        ] {
            if let Some(v) = value {
                dict.insert(PdfName::new(key), PdfObject::String(encode_text_string(v)));
            }
        }
        for (key, date) in [
            ("CreationDate", &self.creation_date),
            ("ModDate", &self.mod_date),
        ] {
            if let Some(d) = date {
                validate_pdf_date(d, key)?;
                dict.insert(
                    PdfName::new(key),
                    PdfObject::String(zpdf_core::PdfString::new(d.as_bytes().to_vec())),
                );
            }
        }
        Ok(dict)
    }
}

/// Validate an ISO 32000-1 §7.9.4 PDF date string:
/// `D:YYYY[MM[DD[HH[mm[SS[Z|(+|-)HH'mm[']]]]]]]`.
fn validate_pdf_date(date: &str, field: &str) -> Result<()> {
    let invalid = |reason: &str| {
        zpdf_core::Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid PDF date for /{field}: {reason}"),
        ))
    };
    let bytes = date.as_bytes();
    if bytes.len() < 6 || &bytes[..2] != b"D:" {
        return Err(invalid("must start with \"D:YYYY\""));
    }
    let parse_digits = |slice: &[u8]| -> Option<u32> {
        let mut val = 0u32;
        for &b in slice {
            if !b.is_ascii_digit() {
                return None;
            }
            val = val * 10 + (b - b'0') as u32;
        }
        Some(val)
    };

    let year = parse_digits(&bytes[2..6]).ok_or_else(|| invalid("year must be 4 ASCII digits"))?;
    let mut pos = 6usize;
    if pos == bytes.len() {
        return Ok(());
    }

    // Optional MM (01..=12)
    if bytes.len() < pos + 2 {
        return Err(invalid("incomplete month"));
    }
    let month = parse_digits(&bytes[pos..pos + 2]).ok_or_else(|| invalid("invalid month"))?;
    if !(1..=12).contains(&month) {
        return Err(invalid("month out of range 01..=12"));
    }
    pos += 2;
    if pos == bytes.len() {
        return Ok(());
    }

    // Optional DD (01..=days_in_month)
    if bytes.len() < pos + 2 {
        return Err(invalid("incomplete day"));
    }
    let day = parse_digits(&bytes[pos..pos + 2]).ok_or_else(|| invalid("invalid day"))?;
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if leap {
                29
            } else {
                28
            }
        }
        _ => unreachable!(),
    };
    if !(1..=max_day).contains(&day) {
        return Err(invalid("day out of range for month"));
    }
    pos += 2;
    if pos == bytes.len() {
        return Ok(());
    }

    // Optional HH (00..=23)
    if bytes.len() < pos + 2 {
        return Err(invalid("incomplete hour"));
    }
    let hour = parse_digits(&bytes[pos..pos + 2]).ok_or_else(|| invalid("invalid hour"))?;
    if hour > 23 {
        return Err(invalid("hour out of range 00..=23"));
    }
    pos += 2;
    if pos == bytes.len() {
        return Ok(());
    }

    // Optional mm (00..=59)
    if bytes.len() < pos + 2 {
        return Err(invalid("incomplete minute"));
    }
    let minute = parse_digits(&bytes[pos..pos + 2]).ok_or_else(|| invalid("invalid minute"))?;
    if minute > 59 {
        return Err(invalid("minute out of range 00..=59"));
    }
    pos += 2;
    if pos == bytes.len() {
        return Ok(());
    }

    // Optional SS (00..=59)
    if bytes.len() < pos + 2 {
        return Err(invalid("incomplete second"));
    }
    let second = parse_digits(&bytes[pos..pos + 2]).ok_or_else(|| invalid("invalid second"))?;
    if second > 59 {
        return Err(invalid("second out of range 00..=59"));
    }
    pos += 2;
    if pos == bytes.len() {
        return Ok(());
    }

    // Optional timezone: bare `Z`, or `(+|-)HH'mm` / `(+|-)HH'mm'`.
    let tz = &bytes[pos..];
    match tz[0] {
        b'Z' => {
            if tz == b"Z" {
                Ok(())
            } else {
                Err(invalid(
                    "UTC timezone 'Z' must not be followed by offset fields",
                ))
            }
        }
        b'+' | b'-' => {
            if tz.len() < 4 || tz[3] != b'\'' {
                return Err(invalid("timezone offset must follow (+|-)HH'mm[']"));
            }
            let tz_h = parse_digits(&tz[1..3]).ok_or_else(|| invalid("invalid timezone hour"))?;
            if tz_h > 23 {
                return Err(invalid("timezone hour out of range 00..=23"));
            }
            let rest = &tz[4..];
            if rest.len() == 2 || (rest.len() == 3 && rest[2] == b'\'') {
                let tz_m =
                    parse_digits(&rest[..2]).ok_or_else(|| invalid("invalid timezone minute"))?;
                if tz_m > 59 {
                    return Err(invalid("timezone minute out of range 00..=59"));
                }
                Ok(())
            } else {
                Err(invalid("timezone offset must include two-digit minutes"))
            }
        }
        _ => Err(invalid("unexpected trailing characters")),
    }
}

/// Build new PDFs from scratch.
pub struct DocumentBuilder {
    pages: Vec<PageState>,
    embedded_fonts: Vec<EmbeddedFont>,
    provider_faces: Vec<(std::sync::Arc<[u8]>, u32, EmbeddedFontHandle)>,
    images: Vec<StoredImage>,
    image_dedup: HashMap<u64, Vec<usize>>,
    /// Catalog `/Lang` (BCP 47), written when the document is tagged.
    lang: Option<String>,
    /// Document information dictionary (`/Info`) metadata.
    metadata: DocumentMetadata,
    /// Whether `build()` emits a valid 0-page PDF when no pages were added.
    allow_empty: bool,
    /// Maximum cumulative expanded Type 2 charstring byte budget for dense CFF1
    /// subsetting.
    cff_subset_budget: usize,
}

impl DocumentBuilder {
    /// Create a new document builder.
    pub fn new() -> Self {
        Self {
            pages: Vec::new(),
            embedded_fonts: Vec::new(),
            provider_faces: Vec::new(),
            images: Vec::new(),
            image_dedup: HashMap::new(),
            lang: None,
            metadata: DocumentMetadata::default(),
            allow_empty: false,
            cff_subset_budget: DEFAULT_CFF_SUBSET_BUDGET,
        }
    }

    /// Configure the cumulative expanded Type 2 charstring byte budget used
    /// when preflighting dense CFF1 subsetting (defaults to
    /// [`DEFAULT_CFF_SUBSET_BUDGET`], 8 MiB).
    ///
    /// Raising this budget allows very large multilingual/CJK CFF1 fonts to
    /// stay densely subsetted; setting it to `0` disables dense CFF1 remapping
    /// and falls back to sparse CFF charstring blanking.
    ///
    /// Callers handling untrusted fonts should keep this budget bounded to
    /// prevent excessive memory or CPU use from deeply nested CFF subroutines.
    pub fn set_cff_subset_budget(&mut self, max_expanded_bytes: usize) {
        self.cff_subset_budget = max_expanded_bytes;
    }

    /// Builder-style variant of [`Self::set_cff_subset_budget`].
    ///
    /// Callers handling untrusted fonts should keep `max_expanded_bytes`
    /// bounded to avoid unbounded memory or CPU work from adversarial CFF
    /// subroutines.
    pub fn with_cff_subset_budget(mut self, max_expanded_bytes: usize) -> Self {
        self.cff_subset_budget = max_expanded_bytes;
        self
    }

    /// Return the configured CFF1 dense-subsetting expansion byte budget.
    pub fn cff_subset_budget(&self) -> usize {
        self.cff_subset_budget
    }

    /// Control whether [`Self::build`] allows building a 0-page document
    /// (`<< /Type /Pages /Kids [] /Count 0 >>`, ISO 32000-1 §7.7.3.2).
    ///
    /// Defaults to `false`, preserving the existing `InvalidInput` error when
    /// no pages have been added.
    pub fn set_allow_empty(&mut self, allow: bool) {
        self.allow_empty = allow;
    }

    /// Builder-style variant of [`Self::set_allow_empty`].
    pub fn with_allow_empty(mut self, allow: bool) -> Self {
        self.allow_empty = allow;
        self
    }

    /// Return whether building a 0-page document is currently allowed.
    pub fn allow_empty(&self) -> bool {
        self.allow_empty
    }

    /// Set the document metadata written to the PDF `/Info` dictionary
    /// (ISO 32000-1 §14.3.3). Replacing with an empty [`DocumentMetadata`]
    /// omits `/Info` from the trailer.
    pub fn set_metadata(&mut self, metadata: DocumentMetadata) {
        self.metadata = metadata;
    }

    /// Borrow the configured [`DocumentMetadata`].
    pub fn metadata(&self) -> &DocumentMetadata {
        &self.metadata
    }

    /// Mutably borrow the configured [`DocumentMetadata`].
    pub fn metadata_mut(&mut self) -> &mut DocumentMetadata {
        &mut self.metadata
    }

    /// Set the `/Title` entry of the `/Info` dictionary.
    pub fn set_title(&mut self, title: impl Into<String>) {
        self.metadata.title = Some(title.into());
    }

    /// Set the `/Author` entry of the `/Info` dictionary.
    pub fn set_author(&mut self, author: impl Into<String>) {
        self.metadata.author = Some(author.into());
    }

    /// Set the `/Subject` entry of the `/Info` dictionary.
    pub fn set_subject(&mut self, subject: impl Into<String>) {
        self.metadata.subject = Some(subject.into());
    }

    /// Set the `/Keywords` entry of the `/Info` dictionary.
    pub fn set_keywords(&mut self, keywords: impl Into<String>) {
        self.metadata.keywords = Some(keywords.into());
    }

    /// Set the `/Creator` entry of the `/Info` dictionary.
    pub fn set_creator(&mut self, creator: impl Into<String>) {
        self.metadata.creator = Some(creator.into());
    }

    /// Set the `/Producer` entry of the `/Info` dictionary.
    pub fn set_producer(&mut self, producer: impl Into<String>) {
        self.metadata.producer = Some(producer.into());
    }

    /// Set the `/CreationDate` entry of the `/Info` dictionary (ISO 32000-1 §7.9.4).
    pub fn set_creation_date(&mut self, date: impl Into<String>) {
        self.metadata.creation_date = Some(date.into());
    }

    /// Set the `/ModDate` entry of the `/Info` dictionary (ISO 32000-1 §7.9.4).
    pub fn set_mod_date(&mut self, date: impl Into<String>) {
        self.metadata.mod_date = Some(date.into());
    }

    /// Set the catalog `/Lang` (a BCP 47 language tag), emitted when the
    /// document is built. Required for PDF/UA and good practice for Tagged
    /// PDFs (it scopes the document's natural language for screen readers).
    pub fn set_lang(&mut self, lang: impl Into<String>) {
        self.lang = Some(lang.into());
    }

    /// Embed a TrueType font. The returned handle is used with
    /// [`Self::add_text_embedded`]. The full font file is embedded (no
    /// subsetting yet); text is limited to WinAnsi-encodable characters.
    pub fn embed_font(&mut self, font_bytes: Vec<u8>) -> Result<EmbeddedFontHandle> {
        // Parse in an inner scope so the borrow of `font_bytes` ends before we
        // move it into the stored EmbeddedFont.
        let (ps_name, widths, ascent, descent, cap_height, bbox, italic_angle) = {
            let face = zpdf_font::parse_ttf_face_safe(&font_bytes, 0).map_err(|e| {
                zpdf_core::Error::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("cannot parse font: {e}"),
                ))
            })?;

            let units_per_em = face.units_per_em() as f64;
            if units_per_em <= 0.0 {
                return Err(zpdf_core::Error::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "font has invalid unitsPerEm",
                )));
            }
            let to_milli = 1000.0 / units_per_em;

            let ps_name = face
                .names()
                .into_iter()
                .find(|n| n.name_id == ttf_parser::name_id::POST_SCRIPT_NAME)
                .and_then(|n| n.to_string())
                .or_else(|| {
                    face.names()
                        .into_iter()
                        .find(|n| n.name_id == ttf_parser::name_id::FULL_NAME)
                        .and_then(|n| n.to_string())
                })
                .unwrap_or_else(|| format!("ZPDFEmbedded{}", self.embedded_fonts.len()))
                .replace(' ', "");

            // WinAnsi code → glyph advance, via the font's cmap.
            let mut widths = [0u16; 256];
            for code in 32u16..=255 {
                let Some(ch) = winansi_code_to_char(code as u8) else {
                    continue;
                };
                if let Some(gid) = face.glyph_index(ch) {
                    if let Some(adv) = face.glyph_hor_advance(gid) {
                        widths[code as usize] = (adv as f64 * to_milli).round() as u16;
                    }
                }
            }

            let bbox = face.global_bounding_box();
            (
                ps_name,
                widths,
                face.ascender() as f64 * to_milli,
                face.descender() as f64 * to_milli,
                face.capital_height()
                    .map(|h| h as f64 * to_milli)
                    .unwrap_or(700.0),
                [
                    bbox.x_min as f64 * to_milli,
                    bbox.y_min as f64 * to_milli,
                    bbox.x_max as f64 * to_milli,
                    bbox.y_max as f64 * to_milli,
                ],
                face.italic_angle() as f64,
            )
        };

        self.embedded_fonts.push(EmbeddedFont {
            ps_name,
            data: font_bytes,
            ascent,
            descent,
            cap_height,
            bbox,
            italic_angle,
            kind: EmbeddedKind::WinAnsi { widths },
        });
        Ok(EmbeddedFontHandle((self.embedded_fonts.len() - 1) as u32))
    }

    /// Embed a composite (Type0) font for CJK and other large glyph sets,
    /// using **Identity-H**: the 2-byte code emitted in the content stream is
    /// the CID (the GID for TrueType, the charset CID for CID-keyed CFF). Text is
    /// not limited to WinAnsi — any character the font's cmap can map is
    /// encodable, including tens of thousands of CJK ideographs.
    ///
    /// Both TrueType-flavored (`glyf`, embedded as `/FontFile2` /
    /// `CIDFontType2`) and CFF-flavored (OTF `CFF ` table or raw CFF,
    /// embedded as `/FontFile3 /OpenType` / `CIDFontType0`) fonts are
    /// supported. Raw CFF is wrapped in a minimal OTF container on embed.
    /// Glyphs are subset at `build()` time (sparse glyf / sparse charstrings).
    pub fn embed_composite_font(&mut self, font_bytes: Vec<u8>) -> Result<EmbeddedFontHandle> {
        self.push_composite(font_bytes, CidEncoding::Identity, false)
    }

    /// Embed a composite (Type0) font in **vertical writing mode** — the Type0
    /// `/Encoding` is `Identity-V`, the descendant CIDFont carries `/DW2`/`/W2`
    /// vertical metrics (read from the font's `vhea`/`vmtx` when present, else
    /// the PDF default `[880 −1000]` advance with centred glyph origin), and the
    /// content stream advances glyphs top-to-bottom. The 2-byte code is still the
    /// CID (Identity mapping); only the writing direction changes. Use for
    /// traditional vertical CJK (tategaki) layout.
    pub fn embed_composite_font_vertical(
        &mut self,
        font_bytes: Vec<u8>,
    ) -> Result<EmbeddedFontHandle> {
        self.push_composite(font_bytes, CidEncoding::Identity, true)
    }

    /// Embed a composite (Type0) font using a **predefined Adobe Unicode CMap**
    /// (`UniGB-UCS2`, `UniJIS-UCS2`, `UniKS-UCS2`, or `UniCNS-UCS2`) rather than
    /// Identity-H. The 2-byte code emitted in the content stream is the Unicode
    /// scalar (big-endian), and `/CIDToGIDMap` is an explicit table mapping each
    /// collection CID to its GID via the font's cmap. CID-keyed CFF must match
    /// the collection and charset; otherwise `build()` returns an error.
    /// Set `vertical` for the `-V`
    /// (vertical) CMap variant. This is the legacy / non-embedded-CJK-font
    /// convention; for most new CJK authoring, [`Self::embed_composite_font`]
    /// (Identity-H) is simpler and covers every cmap-mappable character.
    pub fn embed_composite_font_predefined(
        &mut self,
        font_bytes: Vec<u8>,
        ordering: PredefinedOrdering,
        vertical: bool,
    ) -> Result<EmbeddedFontHandle> {
        self.push_composite(font_bytes, CidEncoding::Predefined(ordering), vertical)
    }

    /// Shared composite-font embed: parse the font program, extract metrics,
    /// and store it with the given CID encoding and writing mode.
    fn push_composite(
        &mut self,
        font_bytes: Vec<u8>,
        encoding: CidEncoding,
        vertical: bool,
    ) -> Result<EmbeddedFontHandle> {
        let (program, data) = if crate::cff::is_raw_cff(&font_bytes) {
            let otf = crate::cff::wrap_cff_in_otf(&font_bytes);
            if otf.is_empty() {
                return Err(zpdf_core::Error::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "cannot wrap raw CFF font into an OTF container",
                )));
            }
            (FontProgram::OpenTypeCff, otf)
        } else if crate::cff::is_cff_flavored(&font_bytes) {
            (FontProgram::OpenTypeCff, font_bytes)
        } else {
            (FontProgram::TrueType, font_bytes)
        };

        let (ps_name, ascent, descent, cap_height, bbox, italic_angle) = {
            let face = zpdf_font::parse_ttf_face_safe(&data, 0).map_err(|e| {
                zpdf_core::Error::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("cannot parse composite font: {e}"),
                ))
            })?;
            let units_per_em = face.units_per_em() as f64;
            if units_per_em <= 0.0 {
                return Err(zpdf_core::Error::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "composite font has invalid unitsPerEm",
                )));
            }
            let to_milli = 1000.0 / units_per_em;
            let ps_name = face
                .names()
                .into_iter()
                .find(|n| n.name_id == ttf_parser::name_id::POST_SCRIPT_NAME)
                .and_then(|n| n.to_string())
                .or_else(|| {
                    face.names()
                        .into_iter()
                        .find(|n| n.name_id == ttf_parser::name_id::FULL_NAME)
                        .and_then(|n| n.to_string())
                })
                .unwrap_or_else(|| format!("ZPDFComposite{}", self.embedded_fonts.len()))
                .replace(' ', "");
            let bbox = face.global_bounding_box();
            (
                ps_name,
                face.ascender() as f64 * to_milli,
                face.descender() as f64 * to_milli,
                face.capital_height()
                    .map(|h| h as f64 * to_milli)
                    .unwrap_or(700.0),
                [
                    bbox.x_min as f64 * to_milli,
                    bbox.y_min as f64 * to_milli,
                    bbox.x_max as f64 * to_milli,
                    bbox.y_max as f64 * to_milli,
                ],
                face.italic_angle() as f64,
            )
        };

        self.embedded_fonts.push(EmbeddedFont {
            ps_name,
            data,
            ascent,
            descent,
            cap_height,
            bbox,
            italic_angle,
            kind: EmbeddedKind::Composite {
                program,
                encoding,
                vertical,
            },
        });
        Ok(EmbeddedFontHandle((self.embedded_fonts.len() - 1) as u32))
    }

    /// Internal helper used by [`Self::add_shaped_text_with_fonts`] to enqueue
    /// a pre-shaped glyph run for an embedded composite font.
    pub(super) fn push_shaped_text_run(
        &mut self,
        page: PageHandle,
        font: EmbeddedFontHandle,
        glyphs: Vec<ShapedGlyph>,
        size: f64,
        color: (f64, f64, f64),
    ) -> Result<()> {
        if (page.0 as usize) >= self.pages.len() {
            return Err(zpdf_core::Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("invalid page handle {}", page.0),
            )));
        }
        if (font.0 as usize) >= self.embedded_fonts.len() {
            return Err(zpdf_core::Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("invalid embedded font handle {}", font.0),
            )));
        }
        if glyphs.is_empty() {
            return Ok(());
        }
        let marker = format!("\u{0}EMB{}", font.0);
        if let Some(page_state) = self.pages.get_mut(page.0 as usize) {
            page_state.items.push(PageItem::ShapedText {
                glyphs,
                font_name: marker,
                size,
                color,
                tag: None,
            });
        }
        Ok(())
    }

    /// Add text using a previously embedded font.
    #[allow(clippy::too_many_arguments)]
    pub fn add_text_embedded(
        &mut self,
        page: PageHandle,
        text: &str,
        x: f64,
        y: f64,
        font: EmbeddedFontHandle,
        size: f64,
        color: (f64, f64, f64),
    ) -> Result<()> {
        if font.0 as usize >= self.embedded_fonts.len() {
            return Err(zpdf_core::Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "embedded font handle not found",
            )));
        }
        // Embedded fonts are referenced by a reserved name that cannot clash
        // with the standard-14 set.
        let marker = format!("\u{0}EMB{}", font.0);
        if let Some(page_state) = self.pages.get_mut(page.0 as usize) {
            page_state.items.push(PageItem::Text {
                text: text.to_string(),
                x,
                y,
                font_name: marker,
                size,
                color,
                tag: None,
            });
            Ok(())
        } else {
            Err(zpdf_core::Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "page handle not found",
            )))
        }
    }

    /// Add a page with given width and height in points.
    pub fn add_page(&mut self, width: f64, height: f64) -> PageHandle {
        let handle = PageHandle(self.pages.len() as u32);
        self.pages.push(PageState {
            width,
            height,
            items: Vec::new(),
        });
        handle
    }

    /// Add text to a page using a standard-14 font.
    #[allow(clippy::too_many_arguments)]
    pub fn add_text(
        &mut self,
        page: PageHandle,
        text: &str,
        x: f64,
        y: f64,
        font_name: &str,
        size: f64,
        color: (f64, f64, f64),
    ) -> Result<()> {
        // Validate font name
        let normalized = match font_name {
            "Helvetica"
            | "Helvetica-Bold"
            | "Helvetica-Oblique"
            | "Helvetica-BoldOblique"
            | "Times-Roman"
            | "Times-Bold"
            | "Times-Italic"
            | "Times-BoldItalic"
            | "Courier"
            | "Courier-Bold"
            | "Courier-Oblique"
            | "Courier-BoldOblique"
            | "Symbol"
            | "ZapfDingbats" => font_name.to_string(),
            // Aliases
            "Arial" => "Helvetica".to_string(),
            "Arial-Bold" => "Helvetica-Bold".to_string(),
            "Times" => "Times-Roman".to_string(),
            "CourierNew" => "Courier".to_string(),
            _ => {
                return Err(zpdf_core::Error::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("unsupported font: {}", font_name),
                )))
            }
        };

        if let Some(page_state) = self.pages.get_mut(page.0 as usize) {
            page_state.items.push(PageItem::Text {
                text: text.to_string(),
                x,
                y,
                font_name: normalized,
                size,
                color,
                tag: None,
            });
            Ok(())
        } else {
            Err(zpdf_core::Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "page handle not found",
            )))
        }
    }

    /// Intern an image + options into `self.images` with content-hash
    /// deduplication (verified by exact byte/option equality).
    fn intern_image_unchecked(&mut self, image: ImageData, options: ImageOptions) -> ImageHandle {
        let candidate = StoredImage { image, options };
        let hash = candidate.content_hash();
        if let Some(bucket) = self.image_dedup.get(&hash) {
            for &idx in bucket {
                if self.images[idx] == candidate {
                    return ImageHandle(idx as u32);
                }
            }
        }
        let idx = self.images.len();
        self.images.push(candidate);
        self.image_dedup.entry(hash).or_default().push(idx);
        ImageHandle(idx as u32)
    }

    /// Embed an image once and return a reusable [`ImageHandle`] for placement
    /// via [`Self::add_image_handle`] or [`Self::add_tagged_image_handle`].
    ///
    /// Identical image payloads are deduplicated by content hash + equality,
    /// so embedding or placing the same image multiple times reuses a single
    /// PDF image XObject (and `/SMask` for RGBA). Validates dimensions, buffer
    /// size, and JPEG component count eagerly without mutating builder state on
    /// error.
    pub fn embed_image(&mut self, image: ImageData) -> Result<ImageHandle> {
        self.embed_image_with_options(image, ImageOptions::default())
    }

    /// Embed an image with explicit fidelity and color-management
    /// [`ImageOptions`] (`/Interpolate`, `/ICCBased`), returning a reusable
    /// [`ImageHandle`].
    ///
    /// Validates image dimensions, buffer size, JPEG component count, and ICC
    /// profile header / channel-count compatibility eagerly without mutating
    /// builder state on error.
    pub fn embed_image_with_options(
        &mut self,
        image: ImageData,
        options: ImageOptions,
    ) -> Result<ImageHandle> {
        validate_stored_image(&image, &options)?;
        Ok(self.intern_image_unchecked(image, options))
    }

    /// Place a previously embedded [`ImageHandle`] onto `page`.
    ///
    /// Validates `page`, `image` handle, finite coordinates, and positive
    /// `width`/`height` without mutating builder state on error.
    pub fn add_image_handle(
        &mut self,
        page: PageHandle,
        image: ImageHandle,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    ) -> Result<()> {
        validate_image_rect(x, y, width, height)?;
        if (image.0 as usize) >= self.images.len() {
            return Err(zpdf_core::Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "image handle not found",
            )));
        }
        if let Some(page_state) = self.pages.get_mut(page.0 as usize) {
            page_state.items.push(PageItem::Image {
                handle: image,
                x,
                y,
                width,
                height,
                tag: None,
            });
            Ok(())
        } else {
            Err(zpdf_core::Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "page handle not found",
            )))
        }
    }

    /// Place a previously embedded [`ImageHandle`] onto `page` wrapped in a
    /// structure tag. See [`Self::add_image_handle`] and
    /// [`Self::add_tagged_text_embedded`].
    #[allow(clippy::too_many_arguments)]
    pub fn add_tagged_image_handle(
        &mut self,
        page: PageHandle,
        image: ImageHandle,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        tag: TagSpec,
    ) -> Result<()> {
        validate_tag_role(&tag)?;
        self.add_image_handle(page, image, x, y, width, height)?;
        if let Some(page_state) = self.pages.get_mut(page.0 as usize) {
            if let Some(PageItem::Image { tag: slot, .. }) = page_state.items.last_mut() {
                *slot = Some(tag);
            }
        }
        Ok(())
    }

    /// Add an image to a page.
    ///
    /// Identical images placed multiple times (on the same page or across
    /// pages) are automatically deduplicated into a single PDF image XObject
    /// (and a single `/SMask` for RGBA).
    ///
    /// Validates `page`, finite coordinates, and positive `width`/`height`
    /// eagerly without mutating builder state on error. Pixel buffer length
    /// and image payload validation occurs at [`Self::build`] time (unlike
    /// [`Self::embed_image`] and [`Self::add_image_with_options`], which
    /// validate image payloads eagerly).
    pub fn add_image(
        &mut self,
        page: PageHandle,
        image: ImageData,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    ) -> Result<()> {
        validate_image_rect(x, y, width, height)?;
        if (page.0 as usize) >= self.pages.len() {
            return Err(zpdf_core::Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "page handle not found",
            )));
        }
        let handle = self.intern_image_unchecked(image, ImageOptions::default());
        self.pages[page.0 as usize].items.push(PageItem::Image {
            handle,
            x,
            y,
            width,
            height,
            tag: None,
        });
        Ok(())
    }

    /// Add an image to a page with explicit [`ImageOptions`] (`/Interpolate`,
    /// `/ICCBased`).
    ///
    /// Validates `page`, placement geometry, image data, and options eagerly
    /// without mutating builder state on error. Identical `(image, options)`
    /// pairs are deduplicated across the document.
    #[allow(clippy::too_many_arguments)]
    pub fn add_image_with_options(
        &mut self,
        page: PageHandle,
        image: ImageData,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        options: ImageOptions,
    ) -> Result<()> {
        validate_image_rect(x, y, width, height)?;
        if (page.0 as usize) >= self.pages.len() {
            return Err(zpdf_core::Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "page handle not found",
            )));
        }
        let handle = self.embed_image_with_options(image, options)?;
        self.pages[page.0 as usize].items.push(PageItem::Image {
            handle,
            x,
            y,
            width,
            height,
            tag: None,
        });
        Ok(())
    }

    /// Add a vector path to a page with default opaque, normal-blend paint options.
    pub fn add_path(
        &mut self,
        page: PageHandle,
        segments: Vec<PathSegment>,
        style: PathStyle,
    ) -> Result<()> {
        self.add_path_with_options(page, segments, style, PathPaintOptions::default())
    }

    /// Add a vector path to a page with explicit opacity and blend-mode options.
    ///
    /// Opacity values must be finite and within `[0.0, 1.0]`; invalid values
    /// return an error without modifying builder state. Each path is isolated
    /// in its own `q … Q` scope so its graphics state cannot leak to subsequent
    /// items.
    pub fn add_path_with_options(
        &mut self,
        page: PageHandle,
        segments: Vec<PathSegment>,
        style: PathStyle,
        options: PathPaintOptions,
    ) -> Result<()> {
        let all_finite = segments.iter().all(|seg| match *seg {
            PathSegment::MoveTo { x, y } | PathSegment::LineTo { x, y } => {
                x.is_finite() && y.is_finite()
            }
            PathSegment::CurveTo {
                x1,
                y1,
                x2,
                y2,
                x3,
                y3,
            } => [x1, y1, x2, y2, x3, y3].iter().all(|v| v.is_finite()),
            PathSegment::Rect {
                x,
                y,
                width,
                height,
            } => [x, y, width, height].iter().all(|v| v.is_finite()),
            PathSegment::Close => true,
        });
        if !all_finite || !style.line_width.is_finite() || style.line_width < 0.0 {
            return Err(zpdf_core::Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path coordinates and line width must be finite",
            )));
        }
        let options = options.normalized()?;
        if let Some(page_state) = self.pages.get_mut(page.0 as usize) {
            page_state.items.push(PageItem::Path {
                segments,
                style,
                options,
                tag: None,
            });
            Ok(())
        } else {
            Err(zpdf_core::Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "page handle not found",
            )))
        }
    }

    /// Add tagged text using a previously embedded font. The text is wrapped
    /// in a marked-content sequence carrying `tag.role` and an MCID, and a
    /// matching `/StructElem` is emitted in the `/StructTreeRoot` at build
    /// time — producing Tagged PDF content.
    #[allow(clippy::too_many_arguments)]
    pub fn add_tagged_text_embedded(
        &mut self,
        page: PageHandle,
        text: &str,
        x: f64,
        y: f64,
        font: EmbeddedFontHandle,
        size: f64,
        color: (f64, f64, f64),
        tag: TagSpec,
    ) -> Result<()> {
        validate_tag_role(&tag)?;
        if font.0 as usize >= self.embedded_fonts.len() {
            return Err(zpdf_core::Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "embedded font handle not found",
            )));
        }
        let marker = format!("\u{0}EMB{}", font.0);
        if let Some(page_state) = self.pages.get_mut(page.0 as usize) {
            page_state.items.push(PageItem::Text {
                text: text.to_string(),
                x,
                y,
                font_name: marker,
                size,
                color,
                tag: Some(tag),
            });
            Ok(())
        } else {
            Err(zpdf_core::Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "page handle not found",
            )))
        }
    }

    /// Add tagged text using a standard-14 font. See
    /// [`Self::add_tagged_text_embedded`].
    #[allow(clippy::too_many_arguments)]
    pub fn add_tagged_text(
        &mut self,
        page: PageHandle,
        text: &str,
        x: f64,
        y: f64,
        font_name: &str,
        size: f64,
        color: (f64, f64, f64),
        tag: TagSpec,
    ) -> Result<()> {
        validate_tag_role(&tag)?;
        // Reuse the standard-14 validation in add_text by calling it, then
        // patch in the tag.
        self.add_text(page, text, x, y, font_name, size, color)?;
        if let Some(page_state) = self.pages.get_mut(page.0 as usize) {
            if let Some(PageItem::Text { tag: slot, .. }) = page_state.items.last_mut() {
                *slot = Some(tag);
            }
        }
        Ok(())
    }

    /// Add a tagged image. See [`Self::add_tagged_text_embedded`].
    #[allow(clippy::too_many_arguments)]
    pub fn add_tagged_image(
        &mut self,
        page: PageHandle,
        image: ImageData,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        tag: TagSpec,
    ) -> Result<()> {
        validate_tag_role(&tag)?;
        self.add_image(page, image, x, y, width, height)?;
        if let Some(page_state) = self.pages.get_mut(page.0 as usize) {
            if let Some(PageItem::Image { tag: slot, .. }) = page_state.items.last_mut() {
                *slot = Some(tag);
            }
        }
        Ok(())
    }

    /// Add a tagged image with explicit [`ImageOptions`] (`/Interpolate`,
    /// `/ICCBased`). See [`Self::add_image_with_options`] and
    /// [`Self::add_tagged_text_embedded`].
    #[allow(clippy::too_many_arguments)]
    pub fn add_tagged_image_with_options(
        &mut self,
        page: PageHandle,
        image: ImageData,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
        options: ImageOptions,
        tag: TagSpec,
    ) -> Result<()> {
        validate_tag_role(&tag)?;
        self.add_image_with_options(page, image, x, y, width, height, options)?;
        if let Some(page_state) = self.pages.get_mut(page.0 as usize) {
            if let Some(PageItem::Image { tag: slot, .. }) = page_state.items.last_mut() {
                *slot = Some(tag);
            }
        }
        Ok(())
    }

    /// Add a tagged vector path. See [`Self::add_tagged_text_embedded`].
    pub fn add_tagged_path(
        &mut self,
        page: PageHandle,
        segments: Vec<PathSegment>,
        style: PathStyle,
        tag: TagSpec,
    ) -> Result<()> {
        self.add_tagged_path_with_options(page, segments, style, PathPaintOptions::default(), tag)
    }

    /// Add a tagged vector path with explicit opacity and blend-mode options.
    /// See [`Self::add_path_with_options`] and [`Self::add_tagged_text_embedded`].
    pub fn add_tagged_path_with_options(
        &mut self,
        page: PageHandle,
        segments: Vec<PathSegment>,
        style: PathStyle,
        options: PathPaintOptions,
        tag: TagSpec,
    ) -> Result<()> {
        validate_tag_role(&tag)?;
        self.add_path_with_options(page, segments, style, options)?;
        if let Some(page_state) = self.pages.get_mut(page.0 as usize) {
            if let Some(PageItem::Path { tag: slot, .. }) = page_state.items.last_mut() {
                *slot = Some(tag);
            }
        }
        Ok(())
    }

    /// Build the PDF and return its bytes.
    pub fn build(&self) -> Result<Vec<u8>> {
        let num_pages = self.pages.len();
        if num_pages == 0 && !self.allow_empty {
            return Err(zpdf_core::Error::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "no pages added",
            )));
        }

        // Object numbers: 1 = catalog, 2 = pages tree, 3..2+pages = pages, rest = images + contents
        let mut obj_num = 3u32;
        let page_obj_nums: Vec<u32> = (0..num_pages as u32)
            .map(|_| {
                let n = obj_num;
                obj_num += 1;
                n
            })
            .collect();

        // Build page content streams and track deduplicated image XObjects
        // across the whole document (first-seen order for byte determinism).
        let mut page_contents: Vec<BuiltPageContent> = Vec::new();
        let mut image_obj_by_handle: HashMap<ImageHandle, u32> = HashMap::new();
        let mut used_doc_images: Vec<(ImageHandle, u32)> = Vec::new();

        // Choose a single ToUnicode mapping per font code before writing
        // any page so earlier occurrences can also emit ActualText.
        let mut composite_glyph_maps = self.build_composite_glyph_maps()?;

        for (page_idx, page_state) in self.pages.iter().enumerate() {
            let (content_bytes, font_names, image_refs, ext_gstates, tagged) = self
                .build_page_content(
                    page_state,
                    &mut obj_num,
                    &mut image_obj_by_handle,
                    &mut used_doc_images,
                    &composite_glyph_maps,
                )?;

            let content_obj = obj_num;
            obj_num += 1;

            page_contents.push(BuiltPageContent {
                page_num: page_obj_nums[page_idx],
                content_num: content_obj,
                content_bytes,
                font_names,
                image_refs,
                ext_gstates,
                tagged,
            });
        }

        // Font dicts are emitted as indirect objects (many parsers, including
        // zpdf's own resource loader, only follow /Font entries that are
        // references). Dedup per document by BaseFont name.
        let mut font_obj_by_name: HashMap<String, u32> = HashMap::new();
        for page_data in &page_contents {
            for name in &page_data.font_names {
                if !font_obj_by_name.contains_key(name) {
                    font_obj_by_name.insert(name.clone(), obj_num);
                    obj_num += 1;
                }
            }
        }

        // ExtGState dicts are deduplicated per document in first-seen order
        // across all pages so repeated opacity/blend configurations share a
        // single indirect object.
        let mut ext_gstate_obj_by_key: HashMap<ExtGStateKey, u32> = HashMap::new();
        let mut ext_gstate_objects: Vec<(ExtGStateKey, u32)> = Vec::new();
        for page_data in &page_contents {
            for &key in &page_data.ext_gstates {
                if let std::collections::hash_map::Entry::Vacant(entry) =
                    ext_gstate_obj_by_key.entry(key)
                {
                    entry.insert(obj_num);
                    ext_gstate_objects.push((key, obj_num));
                    obj_num += 1;
                }
            }
        }

        // Build all objects
        let mut objects = Vec::new();
        let mut streams: Vec<(u32, PdfDict, Cow<'_, [u8]>)> = Vec::new();

        for &(key, num) in &ext_gstate_objects {
            objects.push((num, PdfObject::Dict(key.to_pdf_dict())));
        }

        for (name, num) in &font_obj_by_name {
            // Embedded fonts use the reserved "\0EMB<idx>" marker; everything
            // else is a standard-14 Type1 dict.
            if let Some(idx) = name
                .strip_prefix("\u{0}EMB")
                .and_then(|s| s.parse::<usize>().ok())
            {
                let font = &self.embedded_fonts[idx];

                match &font.kind {
                    EmbeddedKind::WinAnsi { widths } => {
                        // Collect the characters shown with this font across all pages.
                        let used: HashSet<char> = self
                            .pages
                            .iter()
                            .flat_map(|p| &p.items)
                            .filter_map(|item| match item {
                                PageItem::Text {
                                    text, font_name, ..
                                } if font_name == name => Some(text.chars()),
                                _ => None,
                            })
                            .flatten()
                            .collect();
                        // Sparse-glyf subset: unused outlines dropped, metrics
                        // preserved. Fall back to the full file when subsetting
                        // isn't possible.
                        let subset = crate::subset::subset_truetype(&font.data, &used);
                        let file_bytes: &[u8] = subset.as_deref().unwrap_or(&font.data);

                        // FontFile2 stream.
                        let file_num = obj_num;
                        obj_num += 1;
                        let mut file_dict = PdfDict::new();
                        file_dict.insert(
                            PdfName::new("Filter"),
                            PdfObject::Name(PdfName::new("FlateDecode")),
                        );
                        file_dict.insert(
                            PdfName::new("Length1"),
                            PdfObject::Integer(file_bytes.len() as i64),
                        );
                        streams.push((
                            file_num,
                            file_dict,
                            Cow::Owned(flate_compress(file_bytes)?),
                        ));

                        // FontDescriptor.
                        let desc_num = obj_num;
                        obj_num += 1;
                        let mut desc = PdfDict::new();
                        desc.insert(
                            PdfName::new("Type"),
                            PdfObject::Name(PdfName::new("FontDescriptor")),
                        );
                        desc.insert(
                            PdfName::new("FontName"),
                            PdfObject::Name(PdfName::new(&font.ps_name)),
                        );
                        // Flags: bit 6 (Nonsymbolic).
                        desc.insert(PdfName::new("Flags"), PdfObject::Integer(32));
                        desc.insert(
                            PdfName::new("FontBBox"),
                            PdfObject::Array(
                                font.bbox.iter().map(|&v| PdfObject::Real(v)).collect(),
                            ),
                        );
                        desc.insert(
                            PdfName::new("ItalicAngle"),
                            PdfObject::Real(font.italic_angle),
                        );
                        desc.insert(PdfName::new("Ascent"), PdfObject::Real(font.ascent));
                        desc.insert(PdfName::new("Descent"), PdfObject::Real(font.descent));
                        desc.insert(PdfName::new("CapHeight"), PdfObject::Real(font.cap_height));
                        desc.insert(PdfName::new("StemV"), PdfObject::Integer(80));
                        desc.insert(
                            PdfName::new("FontFile2"),
                            PdfObject::Ref(ObjectId(file_num, 0)),
                        );
                        objects.push((desc_num, PdfObject::Dict(desc)));

                        // Font dict (simple TrueType, WinAnsi).
                        let mut font_dict = PdfDict::new();
                        font_dict
                            .insert(PdfName::new("Type"), PdfObject::Name(PdfName::new("Font")));
                        font_dict.insert(
                            PdfName::new("Subtype"),
                            PdfObject::Name(PdfName::new("TrueType")),
                        );
                        font_dict.insert(
                            PdfName::new("BaseFont"),
                            PdfObject::Name(PdfName::new(&font.ps_name)),
                        );
                        font_dict.insert(
                            PdfName::new("Encoding"),
                            PdfObject::Name(PdfName::new("WinAnsiEncoding")),
                        );
                        font_dict.insert(PdfName::new("FirstChar"), PdfObject::Integer(32));
                        font_dict.insert(PdfName::new("LastChar"), PdfObject::Integer(255));
                        font_dict.insert(
                            PdfName::new("Widths"),
                            PdfObject::Array(
                                widths[32..=255]
                                    .iter()
                                    .map(|&w| PdfObject::Integer(w as i64))
                                    .collect(),
                            ),
                        );
                        font_dict.insert(
                            PdfName::new("FontDescriptor"),
                            PdfObject::Ref(ObjectId(desc_num, 0)),
                        );
                        objects.push((*num, PdfObject::Dict(font_dict)));
                    }
                    EmbeddedKind::Composite {
                        program,
                        encoding,
                        vertical,
                    } => {
                        let vertical = *vertical;
                        // Type0 composite font. Resolve GIDs and advance widths
                        // for the used characters, build the sparse /W array and
                        // /ToUnicode pairs, and subset. The 2-byte content-stream
                        // code is the GID (Identity) or the Unicode scalar
                        // (Predefined). /W and /W2 use collection CIDs; those
                        // differ from both source codes and physical GIDs.
                        let face = zpdf_font::parse_ttf_face_safe(&font.data, 0).map_err(|e| {
                            zpdf_core::Error::Io(std::io::Error::new(
                                std::io::ErrorKind::InvalidInput,
                                format!("cannot parse composite font for emission: {e}"),
                            ))
                        })?;
                        let upem = face.units_per_em() as f64;
                        let to_milli = if upem > 0.0 { 1000.0 / upem } else { 1.0 };
                        let glyph_map = composite_glyph_maps
                            .remove(&(idx as u32))
                            .expect("every parsed composite font has a glyph map");
                        let remapped_subset = glyph_map.remapped_subset.as_ref();
                        let effective_program = remapped_subset
                            .map(|r| r.output_program)
                            .unwrap_or(*program);
                        // When `subsetter` remapped a CFF1 font, it converted it
                        // to CID-keyed `Adobe-Identity-0`; when it instantiated
                        // a CFF2 font, the output is TrueType (`CIDFontType2`).
                        let cff_ros = if remapped_subset.is_some() {
                            None
                        } else if face
                            .tables()
                            .cff
                            .is_some_and(|cff| cff.glyph_cid(ttf_parser::GlyphId(0)).is_some())
                        {
                            Some(crate::cff::cid_system_info(&font.data).ok_or_else(|| {
                                zpdf_core::Error::Io(std::io::Error::new(
                                    std::io::ErrorKind::InvalidInput,
                                    "unsupported CFF Registry/Ordering/Supplement",
                                ))
                            })?)
                        } else {
                            None
                        };
                        if let (Some((registry, ordering, _)), CidEncoding::Predefined(required)) =
                            (&cff_ros, encoding)
                        {
                            if registry != "Adobe" || ordering != required.ordering() {
                                return Err(zpdf_core::Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput,
                                    "CFF collection does not match the predefined CMap; use Identity encoding")));
                            }
                        }

                        let mut keep_gids: HashSet<u16> = HashSet::new();
                        keep_gids.insert(0); // .notdef
                                             // /W entries indexed by CID.
                        let mut cid_width_entries: Vec<(u16, u16)> = Vec::new();
                        // TrueType predefined CMaps require an explicit CID → GID map.
                        let mut cid_to_gid: Vec<(u16, u16)> = Vec::new();
                        let cmap = match encoding {
                            CidEncoding::Identity => None,
                            CidEncoding::Predefined(ordering) => {
                                zpdf_font::cmap::CidCMap::predefined(ordering.cmap_name(vertical))
                            }
                        };
                        // Vertical /W2 entries (cid, w1y, vx, vy), built only for
                        // vertical writing mode. w1y is the top-to-bottom advance;
                        // (vx, vy) is the glyph origin offset from the CID origin.
                        let mut w2_entries: Vec<(u16, i64, i64, i64)> = Vec::new();
                        for (&ch, &code) in &glyph_map.scalars {
                            let old_gid = face.glyph_index(ch).map(|g| g.0).unwrap_or(0);
                            keep_gids.insert(old_gid);
                            let w = face
                                .glyph_hor_advance(ttf_parser::GlyphId(old_gid))
                                .map(|a| (a as f64 * to_milli).round().max(0.0) as u16)
                                .unwrap_or(1000);
                            let cid = cmap
                                .as_ref()
                                .map_or(code, |map| map.code_to_cid(code as u32, 2) as u16);
                            if cmap.is_some() && (code == 0 || cid == 0) {
                                return Err(zpdf_core::Error::Io(std::io::Error::new(
                                    std::io::ErrorKind::InvalidInput,
                                    "character is outside the predefined CMap; use Identity encoding",
                                )));
                            }
                            if remapped_subset.is_none() {
                                if let Some(cff_cid) = face
                                    .tables()
                                    .cff
                                    .and_then(|cff| cff.glyph_cid(ttf_parser::GlyphId(old_gid)))
                                {
                                    if cid != cff_cid {
                                        return Err(zpdf_core::Error::Io(std::io::Error::new(
                                            std::io::ErrorKind::InvalidInput,
                                            "predefined CMap CID does not match the CFF charset; use Identity encoding",
                                        )));
                                    }
                                }
                            }
                            cid_width_entries.push((cid, w));
                            if matches!(encoding, CidEncoding::Predefined(_)) {
                                let emitted_gid = remapped_subset
                                    .map(|r| r.old_to_new.get(&old_gid).copied().unwrap_or(0))
                                    .unwrap_or(old_gid);
                                cid_to_gid.push((cid, emitted_gid));
                            }
                            if vertical {
                                // Missing vmtx/VORG metrics use the PDF DW2
                                // defaults; zero is a real advance, not a sentinel.
                                if let Some((w1y, vx, vy)) = vertical_glyph_metric(
                                    &face,
                                    ttf_parser::GlyphId(old_gid),
                                    to_milli,
                                ) {
                                    w2_entries.push((cid, w1y, vx, vy));
                                }
                            }
                        }
                        // Retain even GSUB glyphs with no direct cmap entry.
                        for (&gid, entry) in &glyph_map.shaped {
                            keep_gids.insert(gid);
                            cid_width_entries.push((entry.code, entry.width_milli));
                        }
                        cid_width_entries.sort_unstable_by_key(|(c, _)| *c);
                        cid_width_entries.dedup_by_key(|(c, _)| *c);
                        let w_array = build_w_array(&cid_width_entries);

                        // /DW2 default vertical metrics + sparse /W2. The PDF
                        // default is [880 −1000] (vy=880, w1y=−1000); we prefer
                        // the font's vhea ascender/descender when present.
                        let (dw2, w2_array) = if vertical {
                            let dw2 = dw2_default(&face, to_milli);
                            // Preserve origin overrides even when advances
                            // happen to match the default.
                            let mut entries = w2_entries;
                            entries.sort_unstable_by_key(|(c, _, _, _)| *c);
                            entries.dedup_by_key(|(c, _, _, _)| *c);
                            (Some(dw2), build_w2_array(&entries))
                        } else {
                            (None, PdfObject::Array(vec![]))
                        };

                        // Subset: true CFF/CFF2 remapping via `subsetter` when
                        // prepared above; sparse glyf for TrueType; sparse CFF
                        // charstring blanking fallback for predefined CMaps or
                        // synthetic minimal CFFs; full font as last resort.
                        let fallback_subset = if remapped_subset.is_some() {
                            None
                        } else {
                            match program {
                                FontProgram::TrueType => {
                                    crate::subset::subset_truetype_gids(&font.data, &keep_gids)
                                }
                                FontProgram::OpenTypeCff => {
                                    crate::cff::subset_cff(&font.data, &keep_gids)
                                }
                            }
                        };
                        let file_bytes: &[u8] = remapped_subset
                            .map(|r| r.data.as_slice())
                            .or(fallback_subset.as_deref())
                            .unwrap_or(&font.data);

                        // FontFile2 (TrueType) or FontFile3 /OpenType (CFF).
                        let file_num = obj_num;
                        obj_num += 1;
                        let mut file_dict = PdfDict::new();
                        file_dict.insert(
                            PdfName::new("Filter"),
                            PdfObject::Name(PdfName::new("FlateDecode")),
                        );
                        match effective_program {
                            FontProgram::TrueType => {
                                file_dict.insert(
                                    PdfName::new("Length1"),
                                    PdfObject::Integer(file_bytes.len() as i64),
                                );
                            }
                            FontProgram::OpenTypeCff => {
                                file_dict.insert(
                                    PdfName::new("Subtype"),
                                    PdfObject::Name(PdfName::new("OpenType")),
                                );
                            }
                        }
                        streams.push((
                            file_num,
                            file_dict,
                            Cow::Owned(flate_compress(file_bytes)?),
                        ));

                        // FontDescriptor.
                        let desc_num = obj_num;
                        obj_num += 1;
                        let mut desc = PdfDict::new();
                        desc.insert(
                            PdfName::new("Type"),
                            PdfObject::Name(PdfName::new("FontDescriptor")),
                        );
                        desc.insert(
                            PdfName::new("FontName"),
                            PdfObject::Name(PdfName::new(&font.ps_name)),
                        );
                        // Flags: bit 3 (Symbolic) — typical for Identity-H CJK.
                        desc.insert(PdfName::new("Flags"), PdfObject::Integer(4));
                        desc.insert(
                            PdfName::new("FontBBox"),
                            PdfObject::Array(
                                font.bbox.iter().map(|&v| PdfObject::Real(v)).collect(),
                            ),
                        );
                        desc.insert(
                            PdfName::new("ItalicAngle"),
                            PdfObject::Real(font.italic_angle),
                        );
                        desc.insert(PdfName::new("Ascent"), PdfObject::Real(font.ascent));
                        desc.insert(PdfName::new("Descent"), PdfObject::Real(font.descent));
                        desc.insert(PdfName::new("CapHeight"), PdfObject::Real(font.cap_height));
                        desc.insert(PdfName::new("StemV"), PdfObject::Integer(80));
                        match effective_program {
                            FontProgram::TrueType => desc.insert(
                                PdfName::new("FontFile2"),
                                PdfObject::Ref(ObjectId(file_num, 0)),
                            ),
                            FontProgram::OpenTypeCff => desc.insert(
                                PdfName::new("FontFile3"),
                                PdfObject::Ref(ObjectId(file_num, 0)),
                            ),
                        }
                        objects.push((desc_num, PdfObject::Dict(desc)));

                        // CIDFont descendant dict.
                        let cid_num = obj_num;
                        obj_num += 1;
                        let mut cid = PdfDict::new();
                        cid.insert(PdfName::new("Type"), PdfObject::Name(PdfName::new("Font")));
                        cid.insert(
                            PdfName::new("Subtype"),
                            PdfObject::Name(PdfName::new(match effective_program {
                                FontProgram::TrueType => "CIDFontType2",
                                FontProgram::OpenTypeCff => "CIDFontType0",
                            })),
                        );
                        cid.insert(
                            PdfName::new("BaseFont"),
                            PdfObject::Name(PdfName::new(&font.ps_name)),
                        );
                        // /CIDSystemInfo: Identity for Identity-H/V, or the
                        // predefined collection's registry/ordering/supplement.
                        let mut sysinfo = PdfDict::new();
                        sysinfo.insert(
                            PdfName::new("Registry"),
                            PdfObject::String(zpdf_core::PdfString(
                                cff_ros
                                    .as_ref()
                                    .map_or("Adobe", |ros| ros.0.as_str())
                                    .as_bytes()
                                    .to_vec(),
                            )),
                        );
                        let (ordering, supplement) = match encoding {
                            CidEncoding::Identity => cff_ros
                                .as_ref()
                                .map_or(("Identity".to_string(), 0i64), |ros| {
                                    (ros.1.clone(), ros.2)
                                }),
                            CidEncoding::Predefined(ord) => {
                                (ord.ordering().to_string(), ord.supplement())
                            }
                        };
                        sysinfo.insert(
                            PdfName::new("Ordering"),
                            PdfObject::String(zpdf_core::PdfString(ordering.into_bytes())),
                        );
                        sysinfo.insert(PdfName::new("Supplement"), PdfObject::Integer(supplement));
                        cid.insert(PdfName::new("CIDSystemInfo"), PdfObject::Dict(sysinfo));
                        cid.insert(
                            PdfName::new("FontDescriptor"),
                            PdfObject::Ref(ObjectId(desc_num, 0)),
                        );
                        cid.insert(PdfName::new("DW"), PdfObject::Integer(1000));
                        cid.insert(PdfName::new("W"), w_array);
                        // Vertical metrics on the descendant CIDFont.
                        if let Some(dw2) = &dw2 {
                            cid.insert(
                                PdfName::new("DW2"),
                                PdfObject::Array(
                                    dw2.iter().map(|&v| PdfObject::Integer(v)).collect(),
                                ),
                            );
                            if let PdfObject::Array(ref w2) = w2_array {
                                if !w2.is_empty() {
                                    cid.insert(PdfName::new("W2"), w2_array.clone());
                                }
                            }
                        }
                        // CIDFontType0 uses its CFF charset; CIDToGIDMap is only
                        // legal for the TrueType CIDFontType2 descendant.
                        if effective_program == FontProgram::TrueType {
                            match encoding {
                                CidEncoding::Identity => {
                                    cid.insert(
                                        PdfName::new("CIDToGIDMap"),
                                        PdfObject::Name(PdfName::new("Identity")),
                                    );
                                }
                                CidEncoding::Predefined(_) => {
                                    let c2g_num = obj_num;
                                    obj_num += 1;
                                    let c2g_bytes = build_cid_to_gid_map(&cid_to_gid);
                                    let mut c2g_dict = PdfDict::new();
                                    c2g_dict.insert(
                                        PdfName::new("Filter"),
                                        PdfObject::Name(PdfName::new("FlateDecode")),
                                    );
                                    streams.push((
                                        c2g_num,
                                        c2g_dict,
                                        Cow::Owned(flate_compress(&c2g_bytes)?),
                                    ));
                                    cid.insert(
                                        PdfName::new("CIDToGIDMap"),
                                        PdfObject::Ref(ObjectId(c2g_num, 0)),
                                    );
                                }
                            }
                        }
                        objects.push((cid_num, PdfObject::Dict(cid)));

                        // ToUnicode CMap stream.
                        let tounicode_num = obj_num;
                        obj_num += 1;
                        let tounicode_pairs: Vec<_> = glyph_map.unicode.into_iter().collect();
                        let tounicode_bytes =
                            crate::tounicode::build_tounicode_cmap_strings(&tounicode_pairs);
                        let mut tu_dict = PdfDict::new();
                        tu_dict.insert(
                            PdfName::new("Filter"),
                            PdfObject::Name(PdfName::new("FlateDecode")),
                        );
                        streams.push((
                            tounicode_num,
                            tu_dict,
                            Cow::Owned(flate_compress(&tounicode_bytes)?),
                        ));

                        // Type0 font dict (the font object itself).
                        let mut font_dict = PdfDict::new();
                        font_dict
                            .insert(PdfName::new("Type"), PdfObject::Name(PdfName::new("Font")));
                        font_dict.insert(
                            PdfName::new("Subtype"),
                            PdfObject::Name(PdfName::new("Type0")),
                        );
                        font_dict.insert(
                            PdfName::new("BaseFont"),
                            PdfObject::Name(PdfName::new(&font.ps_name)),
                        );
                        let encoding_name = match encoding {
                            CidEncoding::Identity => {
                                if vertical {
                                    "Identity-V"
                                } else {
                                    "Identity-H"
                                }
                            }
                            CidEncoding::Predefined(ord) => ord.cmap_name(vertical),
                        };
                        font_dict.insert(
                            PdfName::new("Encoding"),
                            PdfObject::Name(PdfName::new(encoding_name)),
                        );
                        font_dict.insert(
                            PdfName::new("DescendantFonts"),
                            PdfObject::Array(vec![PdfObject::Ref(ObjectId(cid_num, 0))]),
                        );
                        font_dict.insert(
                            PdfName::new("ToUnicode"),
                            PdfObject::Ref(ObjectId(tounicode_num, 0)),
                        );
                        objects.push((*num, PdfObject::Dict(font_dict)));
                    }
                }
            } else {
                let mut font_dict = PdfDict::new();
                font_dict.insert(PdfName::new("Type"), PdfObject::Name(PdfName::new("Font")));
                font_dict.insert(
                    PdfName::new("Subtype"),
                    PdfObject::Name(PdfName::new("Type1")),
                );
                font_dict.insert(
                    PdfName::new("BaseFont"),
                    PdfObject::Name(PdfName::new(name)),
                );
                objects.push((*num, PdfObject::Dict(font_dict)));
            }
        }

        // --- Tagged PDF: when any page carries tagged items, emit a
        // /StructTreeRoot + /MarkInfo (and /Lang when set). Each tagged item
        // becomes a /StructElem with /K = its MCID; the root /ParentTree maps
        // each page's /StructParents key to that page's elem-ref array (in
        // MCID order), so the read side can resolve MCID → element.
        let any_tagged = page_contents
            .iter()
            .any(|page_data| !page_data.tagged.is_empty());
        let tree_root_num: Option<u32> = if any_tagged {
            // Reserve the StructTreeRoot number first so every /StructElem's
            // /P can point back at it.
            let tree_root_num = obj_num;
            obj_num += 1;

            let mut top_level_elems: Vec<PdfObject> = Vec::new();
            let mut parent_nums: Vec<PdfObject> = Vec::new();
            for (page_idx, page_data) in page_contents.iter().enumerate() {
                if page_data.tagged.is_empty() {
                    continue;
                }
                let mut elem_refs: Vec<PdfObject> = Vec::with_capacity(page_data.tagged.len());
                for (mcid, spec) in &page_data.tagged {
                    let elem_num = obj_num;
                    obj_num += 1;
                    elem_refs.push(PdfObject::Ref(ObjectId(elem_num, 0)));
                    let mut elem = PdfDict::new();
                    elem.insert(
                        PdfName::new("Type"),
                        PdfObject::Name(PdfName::new("StructElem")),
                    );
                    elem.insert(
                        PdfName::new("S"),
                        PdfObject::Name(PdfName::new(spec.role.as_str())),
                    );
                    elem.insert(
                        PdfName::new("P"),
                        PdfObject::Ref(ObjectId(tree_root_num, 0)),
                    );
                    elem.insert(
                        PdfName::new("Pg"),
                        PdfObject::Ref(ObjectId(page_data.page_num, 0)),
                    );
                    elem.insert(PdfName::new("K"), PdfObject::Integer(*mcid as i64));
                    if let Some(alt) = &spec.alt {
                        elem.insert(
                            PdfName::new("Alt"),
                            PdfObject::String(encode_text_string(alt)),
                        );
                    }
                    if let Some(actual) = &spec.actual_text {
                        elem.insert(
                            PdfName::new("ActualText"),
                            PdfObject::String(encode_text_string(actual)),
                        );
                    }
                    objects.push((elem_num, PdfObject::Dict(elem)));
                }
                top_level_elems.extend(elem_refs.iter().cloned());

                // The parent-tree array for this page (elem refs in MCID order).
                let arr_num = obj_num;
                obj_num += 1;
                objects.push((arr_num, PdfObject::Array(elem_refs)));
                parent_nums.push(PdfObject::Integer(page_idx as i64));
                parent_nums.push(PdfObject::Ref(ObjectId(arr_num, 0)));
            }

            // /ParentTree number tree: /Nums [ key0 arr0 key1 arr1 … ].
            let parent_tree_num = obj_num;
            obj_num += 1;
            let mut parent_tree = PdfDict::new();
            parent_tree.insert(PdfName::new("Nums"), PdfObject::Array(parent_nums));
            objects.push((parent_tree_num, PdfObject::Dict(parent_tree)));

            // StructTreeRoot.
            let mut root = PdfDict::new();
            root.insert(
                PdfName::new("Type"),
                PdfObject::Name(PdfName::new("StructTreeRoot")),
            );
            root.insert(PdfName::new("K"), PdfObject::Array(top_level_elems));
            root.insert(
                PdfName::new("ParentTree"),
                PdfObject::Ref(ObjectId(parent_tree_num, 0)),
            );
            root.insert(
                PdfName::new("ParentTreeNextKey"),
                PdfObject::Integer(num_pages as i64),
            );
            objects.push((tree_root_num, PdfObject::Dict(root)));
            Some(tree_root_num)
        } else {
            None
        };

        // Object 1: Catalog
        let mut catalog = PdfDict::new();
        catalog.insert(
            PdfName::new("Type"),
            PdfObject::Name(PdfName::new("Catalog")),
        );
        catalog.insert(PdfName::new("Pages"), PdfObject::Ref(ObjectId(2, 0)));
        if let Some(tree_num) = tree_root_num {
            catalog.insert(
                PdfName::new("StructTreeRoot"),
                PdfObject::Ref(ObjectId(tree_num, 0)),
            );
            let mut mark_info = PdfDict::new();
            mark_info.insert(PdfName::new("Marked"), PdfObject::Bool(true));
            catalog.insert(PdfName::new("MarkInfo"), PdfObject::Dict(mark_info));
        }
        if let Some(lang) = &self.lang {
            catalog.insert(
                PdfName::new("Lang"),
                PdfObject::String(encode_text_string(lang)),
            );
        }
        objects.push((1u32, PdfObject::Dict(catalog)));

        // Object 2: Pages tree
        let mut pages_tree = PdfDict::new();
        pages_tree.insert(PdfName::new("Type"), PdfObject::Name(PdfName::new("Pages")));
        pages_tree.insert(PdfName::new("Count"), PdfObject::Integer(num_pages as i64));
        let kids: Vec<PdfObject> = page_obj_nums
            .iter()
            .map(|&n| PdfObject::Ref(ObjectId(n, 0)))
            .collect();
        pages_tree.insert(PdfName::new("Kids"), PdfObject::Array(kids));
        objects.push((2u32, PdfObject::Dict(pages_tree)));

        // Pages and their content streams
        for page_data in &page_contents {
            let page_num = page_data.page_num;
            let content_num = page_data.content_num;
            let page_state = &self.pages[(page_num - 3) as usize];

            // Page dict
            let mut page = PdfDict::new();
            page.insert(PdfName::new("Type"), PdfObject::Name(PdfName::new("Page")));
            page.insert(PdfName::new("Parent"), PdfObject::Ref(ObjectId(2, 0)));
            page.insert(
                PdfName::new("MediaBox"),
                PdfObject::Array(vec![
                    PdfObject::Integer(0),
                    PdfObject::Integer(0),
                    PdfObject::Real(page_state.width),
                    PdfObject::Real(page_state.height),
                ]),
            );
            page.insert(
                PdfName::new("Contents"),
                PdfObject::Ref(ObjectId(content_num, 0)),
            );
            if !page_data.tagged.is_empty() {
                // The page's key into the /ParentTree /Nums is its 0-based index.
                page.insert(
                    PdfName::new("StructParents"),
                    PdfObject::Integer((page_num - 3) as i64),
                );
            }

            // Resources dict: ISO 32000-1 §7.7.3.3 (Table 30) requires every
            // page to carry `/Resources` (or inherit it from `/Pages`); emit
            // `/Resources << >>` even on resource-less pages.
            let mut resources = PdfDict::new();

            if !page_data.font_names.is_empty() {
                let mut fonts = PdfDict::new();
                for (i, font_name) in page_data.font_names.iter().enumerate() {
                    let font_num = font_obj_by_name[font_name];
                    fonts.insert(
                        PdfName::new(format!("F{}", i + 1)),
                        PdfObject::Ref(ObjectId(font_num, 0)),
                    );
                }
                resources.insert(PdfName::new("Font"), PdfObject::Dict(fonts));
            }

            if !page_data.image_refs.is_empty() {
                let mut xobjects = PdfDict::new();
                for (i, img_ref) in page_data.image_refs.iter().enumerate() {
                    xobjects.insert(
                        PdfName::new(format!("Im{}", i + 1)),
                        PdfObject::Ref(ObjectId(*img_ref, 0)),
                    );
                }
                resources.insert(PdfName::new("XObject"), PdfObject::Dict(xobjects));
            }

            if !page_data.ext_gstates.is_empty() {
                let mut gs_dict = PdfDict::new();
                for (i, key) in page_data.ext_gstates.iter().enumerate() {
                    let gs_num = ext_gstate_obj_by_key[key];
                    gs_dict.insert(
                        PdfName::new(format!("GS{}", i + 1)),
                        PdfObject::Ref(ObjectId(gs_num, 0)),
                    );
                }
                resources.insert(PdfName::new("ExtGState"), PdfObject::Dict(gs_dict));
            }

            page.insert(PdfName::new("Resources"), PdfObject::Dict(resources));

            objects.push((page_num, PdfObject::Dict(page)));

            // Content stream (compressed)
            let mut content_dict = PdfDict::new();
            content_dict.insert(
                PdfName::new("Filter"),
                PdfObject::Name(PdfName::new("FlateDecode")),
            );
            let compressed = flate_compress(&page_data.content_bytes)?;
            streams.push((content_num, content_dict, Cow::Owned(compressed)));
        }

        // Image XObject streams (deduplicated across the document). RGBA images
        // allocate a single `/SMask` object; ICC profiles are deduplicated into
        // shared `/ICCBased` streams.
        struct IccStreamEntry<'a> {
            components: u8,
            profile: &'a [u8],
            obj_num: u32,
        }
        let mut icc_streams_by_hash: HashMap<u64, Vec<IccStreamEntry<'_>>> = HashMap::new();
        for &(handle, num) in &used_doc_images {
            let stored = &self.images[handle.0 as usize];
            validate_stored_image(&stored.image, &stored.options)?;
            let interpolate = stored.options.interpolate;

            // Resolve `/ColorSpace` for the main image: either `/ICCBased` (with
            // deduplicated ICC profile stream) or the matching device space.
            let components = stored.image.color_components().expect("validated above");
            let color_space = if let Some(profile) = stored.options.icc_profile.as_deref() {
                let hash = fnv1a64_icc(components, profile);
                let icc_num = if let Some(existing) =
                    icc_streams_by_hash.get(&hash).and_then(|bucket| {
                        bucket
                            .iter()
                            .find(|e| e.components == components && e.profile == profile)
                            .map(|e| e.obj_num)
                    }) {
                    existing
                } else {
                    let id = obj_num;
                    obj_num += 1;
                    let mut icc_dict = PdfDict::new();
                    icc_dict.insert(PdfName::new("N"), PdfObject::Integer(i64::from(components)));
                    icc_dict.insert(
                        PdfName::new("Alternate"),
                        PdfObject::Name(PdfName::new(device_color_space_name(components))),
                    );
                    icc_dict.insert(
                        PdfName::new("Filter"),
                        PdfObject::Name(PdfName::new("FlateDecode")),
                    );
                    streams.push((id, icc_dict, Cow::Owned(flate_compress(profile)?)));
                    icc_streams_by_hash
                        .entry(hash)
                        .or_default()
                        .push(IccStreamEntry {
                            components,
                            profile,
                            obj_num: id,
                        });
                    id
                };
                PdfObject::Array(vec![
                    PdfObject::Name(PdfName::new("ICCBased")),
                    PdfObject::Ref(ObjectId(icc_num, 0)),
                ])
            } else {
                PdfObject::Name(PdfName::new(device_color_space_name(components)))
            };

            match &stored.image {
                ImageData::Jpeg {
                    data,
                    width,
                    height,
                    components,
                } => {
                    let mut dict = image_xobject_dict(*width, *height, color_space, 8, interpolate);
                    dict.insert(
                        PdfName::new("Filter"),
                        PdfObject::Name(PdfName::new("DCTDecode")),
                    );
                    // Adobe-encoded 4-component CMYK/YCCK JPEGs (carrying an
                    // Adobe APP14 marker) store inverted samples (0 = full ink,
                    // 255 = no ink). Emitting `/Decode [1 0 1 0 1 0 1 0]`
                    // restores standard PDF CMYK polarity across Acrobat,
                    // PDFium, Poppler, and zpdf (ISO 32000-1 §8.9.5.2).
                    if *components == 4 && has_adobe_app14(data) {
                        dict.insert(
                            PdfName::new("Decode"),
                            PdfObject::Array(vec![
                                PdfObject::Integer(1),
                                PdfObject::Integer(0),
                                PdfObject::Integer(1),
                                PdfObject::Integer(0),
                                PdfObject::Integer(1),
                                PdfObject::Integer(0),
                                PdfObject::Integer(1),
                                PdfObject::Integer(0),
                            ]),
                        );
                    }
                    streams.push((num, dict, Cow::Borrowed(data.as_slice())));
                }
                ImageData::Rgb8 {
                    width,
                    height,
                    pixels,
                } => {
                    let mut dict = image_xobject_dict(*width, *height, color_space, 8, interpolate);
                    dict.insert(
                        PdfName::new("Filter"),
                        PdfObject::Name(PdfName::new("FlateDecode")),
                    );
                    streams.push((num, dict, Cow::Owned(flate_compress(pixels)?)));
                }
                ImageData::Rgba8 {
                    width,
                    height,
                    pixels,
                } => {
                    let mut rgb = Vec::with_capacity(pixels.len() / 4 * 3);
                    let mut alpha = Vec::with_capacity(pixels.len() / 4);
                    for chunk in pixels.as_chunks::<4>().0 {
                        rgb.extend_from_slice(&chunk[..3]);
                        alpha.push(chunk[3]);
                    }
                    let smask_num = obj_num;
                    obj_num += 1;
                    let mut mask_dict = image_xobject_dict(
                        *width,
                        *height,
                        PdfObject::Name(PdfName::new("DeviceGray")),
                        8,
                        interpolate,
                    );
                    mask_dict.insert(
                        PdfName::new("Filter"),
                        PdfObject::Name(PdfName::new("FlateDecode")),
                    );
                    streams.push((smask_num, mask_dict, Cow::Owned(flate_compress(&alpha)?)));

                    let mut dict = image_xobject_dict(*width, *height, color_space, 8, interpolate);
                    dict.insert(
                        PdfName::new("Filter"),
                        PdfObject::Name(PdfName::new("FlateDecode")),
                    );
                    dict.insert(
                        PdfName::new("SMask"),
                        PdfObject::Ref(ObjectId(smask_num, 0)),
                    );
                    streams.push((num, dict, Cow::Owned(flate_compress(&rgb)?)));
                }
                ImageData::Rgb16 {
                    width,
                    height,
                    pixels,
                } => {
                    let mut raw = Vec::with_capacity(pixels.len() * 2);
                    for &sample in pixels {
                        raw.extend_from_slice(&sample.to_be_bytes());
                    }
                    let mut dict =
                        image_xobject_dict(*width, *height, color_space, 16, interpolate);
                    dict.insert(
                        PdfName::new("Filter"),
                        PdfObject::Name(PdfName::new("FlateDecode")),
                    );
                    streams.push((num, dict, Cow::Owned(flate_compress(&raw)?)));
                }
                ImageData::Rgba16 {
                    width,
                    height,
                    pixels,
                } => {
                    let pixel_count = pixels.len() / 4;
                    let mut rgb = Vec::with_capacity(pixel_count * 6);
                    let mut alpha = Vec::with_capacity(pixel_count * 2);
                    for chunk in pixels.as_chunks::<4>().0 {
                        rgb.extend_from_slice(&chunk[0].to_be_bytes());
                        rgb.extend_from_slice(&chunk[1].to_be_bytes());
                        rgb.extend_from_slice(&chunk[2].to_be_bytes());
                        alpha.extend_from_slice(&chunk[3].to_be_bytes());
                    }
                    let smask_num = obj_num;
                    obj_num += 1;
                    let mut mask_dict = image_xobject_dict(
                        *width,
                        *height,
                        PdfObject::Name(PdfName::new("DeviceGray")),
                        16,
                        interpolate,
                    );
                    mask_dict.insert(
                        PdfName::new("Filter"),
                        PdfObject::Name(PdfName::new("FlateDecode")),
                    );
                    streams.push((smask_num, mask_dict, Cow::Owned(flate_compress(&alpha)?)));

                    let mut dict =
                        image_xobject_dict(*width, *height, color_space, 16, interpolate);
                    dict.insert(
                        PdfName::new("Filter"),
                        PdfObject::Name(PdfName::new("FlateDecode")),
                    );
                    dict.insert(
                        PdfName::new("SMask"),
                        PdfObject::Ref(ObjectId(smask_num, 0)),
                    );
                    streams.push((num, dict, Cow::Owned(flate_compress(&rgb)?)));
                }
            }
        }

        let info_obj_num = if !self.metadata.is_empty() {
            let info_dict = self.metadata.to_pdf_dict()?;
            let n = obj_num;
            obj_num += 1;
            objects.push((n, PdfObject::Dict(info_dict)));
            Some(n)
        } else {
            None
        };

        // Serialize to PDF
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n");

        let mut offsets = vec![0u64; (obj_num + 1) as usize];

        // Write all objects
        for (num, obj) in &objects {
            offsets[*num as usize] = out.len() as u64;
            crate::serialize::write_object(&mut out, *num, 0, obj).map_err(zpdf_core::Error::Io)?;
        }

        // Write all streams
        for (num, dict, data) in &streams {
            offsets[*num as usize] = out.len() as u64;
            crate::serialize::write_stream(&mut out, *num, 0, dict, data)
                .map_err(zpdf_core::Error::Io)?;
        }

        // Write xref and trailer. `obj_num` is the next unused number, so the
        // table covers objects 0..obj_num-1.
        let xref_pos = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n", obj_num).as_bytes());
        out.extend_from_slice(b"0000000000 65535 f \n");
        for i in 1..obj_num {
            let offset = offsets[i as usize];
            if offset > 9_999_999_999 {
                return Err(zpdf_core::Error::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "xref offset too large",
                )));
            }
            out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }

        let mut trailer = PdfDict::new();
        trailer.insert(PdfName::new("Size"), PdfObject::Integer(obj_num as i64));
        trailer.insert(PdfName::new("Root"), PdfObject::Ref(ObjectId(1, 0)));
        if let Some(info_num) = info_obj_num {
            trailer.insert(PdfName::new("Info"), PdfObject::Ref(ObjectId(info_num, 0)));
        }
        out.extend_from_slice(b"trailer\n");
        crate::serialize::serialize_dict(&mut out, &trailer).map_err(zpdf_core::Error::Io)?;
        out.extend_from_slice(format!("\nstartxref\n{xref_pos}\n%%EOF\n").as_bytes());

        Ok(out)
    }

    /// Plan page codes and /ToUnicode across all pages of each composite
    /// font. Prefer scalar mappings to shaped clusters. Both paths supply
    /// /ActualText when the chosen mapping differs from the source.
    fn build_composite_glyph_maps(&self) -> Result<HashMap<u32, PreparedCompositeFont>> {
        let mut out = HashMap::new();
        for (idx, font) in self.embedded_fonts.iter().enumerate() {
            let EmbeddedKind::Composite {
                program, encoding, ..
            } = &font.kind
            else {
                continue;
            };
            let Ok(face) = zpdf_font::parse_ttf_face_safe(&font.data, 0) else {
                continue;
            };
            let marker = format!("\u{0}EMB{idx}");
            let items = self.pages.iter().flat_map(|p| &p.items);
            let mut map = PreparedCompositeFont::default();

            // CFF1 can use dense Identity codes. CFF2 becomes TrueType,
            // which also supports a predefined CMap through CIDToGIDMap.
            if *program == FontProgram::OpenTypeCff
                && (matches!(encoding, CidEncoding::Identity)
                    || crate::cff::cff_version(&font.data) == Some(crate::cff::CffVersion::Cff2))
            {
                // A ligature may have no cmap entry. Collect the actual shaped
                // GIDs alongside scalar text before assigning any PDF codes.
                let mut keep = HashSet::new();
                for item in items.clone() {
                    match item {
                        PageItem::Text {
                            text, font_name, ..
                        } if font_name == &marker => {
                            keep.extend(
                                text.chars()
                                    .map(|ch| face.glyph_index(ch).map_or(0, |g| g.0)),
                            );
                        }
                        PageItem::ShapedText {
                            glyphs, font_name, ..
                        } if font_name == &marker => {
                            keep.extend(glyphs.iter().map(|g| g.gid));
                        }
                        _ => {}
                    }
                }
                if !keep.is_empty() {
                    keep.insert(0);
                    map.remapped_subset =
                        crate::cff::subset_cff_remapped(&font.data, &keep, self.cff_subset_budget);
                    // An unchanged CFF2 has neither a CID charset nor a
                    // CIDToGIDMap to preserve a predefined CMap.
                    if map.remapped_subset.is_none()
                        && matches!(encoding, CidEncoding::Predefined(_))
                    {
                        return Err(zpdf_core::Error::Io(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            "cannot convert CFF2 to TrueType for a predefined CMap",
                        )));
                    }
                }
            }

            let identity_code = |gid| match &map.remapped_subset {
                Some(subset) => subset.old_to_new.get(&gid).copied().unwrap_or(0),
                None => composite_cid(&face, gid),
            };
            for item in items {
                match item {
                    PageItem::Text {
                        text, font_name, ..
                    } if font_name == &marker => {
                        for ch in text.chars() {
                            if map.scalars.contains_key(&ch) {
                                continue;
                            }
                            let code = match encoding {
                                CidEncoding::Identity => face
                                    .glyph_index(ch)
                                    .map(|g| identity_code(g.0))
                                    .unwrap_or(0),
                                // Predefined Unicode CMaps address only the BMP.
                                CidEncoding::Predefined(_) => u16::try_from(ch as u32).unwrap_or(0),
                            };
                            map.scalars.insert(ch, code);
                            let previous = map.unicode.insert(code, ch.to_string());
                            map.has_shared_codes |= previous.is_some();
                        }
                    }
                    PageItem::ShapedText {
                        glyphs, font_name, ..
                    } if font_name == &marker => {
                        for glyph in glyphs {
                            let entry = map.shaped.entry(glyph.gid).or_insert_with(|| ShapedCode {
                                code: identity_code(glyph.gid),
                                width_milli: glyph.hmtx_width_milli,
                            });
                            if !glyph.unicode.is_empty() {
                                map.unicode
                                    .entry(entry.code)
                                    .or_insert_with(|| glyph.unicode.clone());
                            }
                        }
                    }
                    _ => {}
                }
            }
            out.insert(idx as u32, map);
        }
        Ok(out)
    }

    #[allow(clippy::type_complexity)] // flat build tuple; factoring a type alias would obscure it
    fn build_page_content(
        &self,
        page_state: &PageState,
        next_obj: &mut u32,
        image_obj_by_handle: &mut HashMap<ImageHandle, u32>,
        used_doc_images: &mut Vec<(ImageHandle, u32)>,
        composite_glyph_maps: &HashMap<u32, PreparedCompositeFont>,
    ) -> Result<(
        Vec<u8>,
        Vec<String>,
        Vec<u32>,
        Vec<ExtGStateKey>,
        Vec<(i32, TagSpec)>,
    )> {
        let mut ops = Vec::new();
        let mut font_names = Vec::new();
        let mut image_refs = Vec::new();
        let mut ext_gstates = Vec::new();
        let mut used_fonts = HashMap::new();
        let mut used_images: HashMap<ImageHandle, usize> = HashMap::new();
        let mut used_ext_gstates = HashMap::new();
        // Per-page marked-content identifiers for tagged items, assigned in
        // item order (0, 1, 2, …). The /StructTreeRoot's /ParentTree maps each
        // page's /StructParents key to an array of /StructElem refs indexed by
        // MCID, so the order here must match the order the struct elements are
        // emitted in build().
        let mut next_mcid: i32 = 0;
        let mut tagged: Vec<(i32, TagSpec)> = Vec::new();

        ops.extend_from_slice(b"BT\n");

        for item in &page_state.items {
            match item {
                PageItem::Text {
                    text,
                    x,
                    y,
                    font_name,
                    size,
                    color,
                    tag,
                } => {
                    // Ensure font is in the resources
                    let font_idx = if let Some(&idx) = used_fonts.get(font_name) {
                        idx
                    } else {
                        let idx = used_fonts.len() + 1;
                        used_fonts.insert(font_name.clone(), idx);
                        font_names.push(font_name.clone());
                        idx
                    };

                    if let Some(spec) = tag {
                        let mcid = next_mcid;
                        next_mcid += 1;
                        tagged.push((mcid, spec.clone()));
                        write_bdc(&mut ops, spec.role.as_str(), mcid)?;
                    }

                    // Emit text ops
                    let r = color.0.clamp(0.0, 1.0);
                    let g = color.1.clamp(0.0, 1.0);
                    let b = color.2.clamp(0.0, 1.0);
                    ops.extend_from_slice(format!("{} {} {} rg\n", r, g, b).as_bytes());
                    ops.extend_from_slice(format!("/F{} {} Tf\n", font_idx, size).as_bytes());
                    // Composite (Type0) fonts emit 2-byte codes as a hex string;
                    // simple/standard-14 fonts use a WinAnsi literal string.
                    let composite = font_name
                        .strip_prefix("\u{0}EMB")
                        .and_then(|s| s.parse::<u32>().ok())
                        .and_then(|idx| composite_glyph_maps.get(&idx));
                    if let Some(gmap) = composite {
                        // WMode already selects the advance axis. Keep glyphs
                        // upright in both horizontal and vertical writing.
                        ops.extend_from_slice(format!("1 0 0 1 {} {} Tm\n", x, y).as_bytes());
                        write_scalar_text(&mut ops, text, gmap)?;
                    } else {
                        ops.extend_from_slice(format!("1 0 0 1 {} {} Tm\n", x, y).as_bytes());
                        ops.extend_from_slice(b"(");
                        escape_text(text, &mut ops);
                        ops.extend_from_slice(b") Tj\n");
                    }

                    if tag.is_some() {
                        ops.extend_from_slice(b"EMC\n");
                    }
                }
                PageItem::ShapedText {
                    glyphs,
                    font_name,
                    size,
                    color,
                    tag,
                } => {
                    if glyphs.is_empty() {
                        continue;
                    }
                    let font_idx = if let Some(&idx) = used_fonts.get(font_name) {
                        idx
                    } else {
                        let idx = used_fonts.len() + 1;
                        used_fonts.insert(font_name.clone(), idx);
                        font_names.push(font_name.clone());
                        idx
                    };

                    if let Some(spec) = tag {
                        let mcid = next_mcid;
                        next_mcid += 1;
                        tagged.push((mcid, spec.clone()));
                        write_bdc(&mut ops, spec.role.as_str(), mcid)?;
                    }

                    let r = color.0.clamp(0.0, 1.0);
                    let g = color.1.clamp(0.0, 1.0);
                    let b = color.2.clamp(0.0, 1.0);
                    ops.extend_from_slice(format!("{} {} {} rg\n", r, g, b).as_bytes());
                    ops.extend_from_slice(format!("/F{} {} Tf\n", font_idx, size).as_bytes());

                    let glyph_map = font_name
                        .strip_prefix("\u{0}EMB")
                        .and_then(|s| s.parse::<u32>().ok())
                        .and_then(|idx| composite_glyph_maps.get(&idx))
                        .expect("shaped runs use an embedded composite font");
                    write_shaped_text(&mut ops, glyphs, *size, glyph_map)?;

                    if tag.is_some() {
                        ops.extend_from_slice(b"EMC\n");
                    }
                }
                PageItem::Image {
                    handle,
                    x,
                    y,
                    width,
                    height,
                    tag,
                } => {
                    // End text mode
                    ops.extend_from_slice(b"ET\n");

                    // Allocate one indirect XObject per distinct ImageHandle
                    // across the document, and one `/ImN` resource name per
                    // distinct ImageHandle on this page.
                    let img_obj = match image_obj_by_handle.entry(*handle) {
                        std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                        std::collections::hash_map::Entry::Vacant(entry) => {
                            let id = *next_obj;
                            *next_obj += 1;
                            entry.insert(id);
                            used_doc_images.push((*handle, id));
                            id
                        }
                    };
                    let im_idx = if let Some(&idx) = used_images.get(handle) {
                        idx
                    } else {
                        let idx = used_images.len() + 1;
                        used_images.insert(*handle, idx);
                        image_refs.push(img_obj);
                        idx
                    };

                    ops.extend_from_slice(b"q\n");
                    if let Some(spec) = tag {
                        let mcid = next_mcid;
                        next_mcid += 1;
                        tagged.push((mcid, spec.clone()));
                        write_bdc(&mut ops, spec.role.as_str(), mcid)?;
                    }
                    ops.extend_from_slice(
                        format!("{} 0 0 {} {} {} cm\n", width, height, x, y).as_bytes(),
                    );
                    ops.extend_from_slice(format!("/Im{} Do\n", im_idx).as_bytes());
                    if tag.is_some() {
                        ops.extend_from_slice(b"EMC\n");
                    }
                    ops.extend_from_slice(b"Q\n");

                    // Restart text mode
                    ops.extend_from_slice(b"BT\n");
                }
                PageItem::Path {
                    segments,
                    style,
                    options,
                    tag,
                } => {
                    // Paths are painted outside the text block inside an isolated
                    // q … Q scope so colors, line width, opacity, and blend mode
                    // never leak into subsequent text, images, or paths.
                    ops.extend_from_slice(b"ET\nq\n");
                    if let Some(key) = options.ext_gstate_key() {
                        let gs_idx = if let Some(&idx) = used_ext_gstates.get(&key) {
                            idx
                        } else {
                            let idx = used_ext_gstates.len() + 1;
                            used_ext_gstates.insert(key, idx);
                            ext_gstates.push(key);
                            idx
                        };
                        ops.extend_from_slice(format!("/GS{gs_idx} gs\n").as_bytes());
                    }
                    if let Some(spec) = tag {
                        let mcid = next_mcid;
                        next_mcid += 1;
                        tagged.push((mcid, spec.clone()));
                        write_bdc(&mut ops, spec.role.as_str(), mcid)?;
                    }
                    if let Some((r, g, b)) = style.stroke {
                        ops.extend_from_slice(format!("{} {} {} RG\n", r, g, b).as_bytes());
                        ops.extend_from_slice(format!("{} w\n", style.line_width).as_bytes());
                    }
                    if let Some((r, g, b)) = style.fill {
                        ops.extend_from_slice(format!("{} {} {} rg\n", r, g, b).as_bytes());
                    }
                    for seg in segments {
                        match seg {
                            PathSegment::MoveTo { x, y } => {
                                ops.extend_from_slice(format!("{} {} m\n", x, y).as_bytes());
                            }
                            PathSegment::LineTo { x, y } => {
                                ops.extend_from_slice(format!("{} {} l\n", x, y).as_bytes());
                            }
                            PathSegment::CurveTo {
                                x1,
                                y1,
                                x2,
                                y2,
                                x3,
                                y3,
                            } => {
                                ops.extend_from_slice(
                                    format!("{} {} {} {} {} {} c\n", x1, y1, x2, y2, x3, y3)
                                        .as_bytes(),
                                );
                            }
                            PathSegment::Rect {
                                x,
                                y,
                                width,
                                height,
                            } => {
                                ops.extend_from_slice(
                                    format!("{} {} {} {} re\n", x, y, width, height).as_bytes(),
                                );
                            }
                            PathSegment::Close => ops.extend_from_slice(b"h\n"),
                        }
                    }
                    let paint_op: &[u8] = match (style.fill.is_some(), style.stroke.is_some()) {
                        (true, true) => b"B\n",
                        (true, false) => b"f\n",
                        (false, true) => b"S\n",
                        (false, false) => b"n\n",
                    };
                    ops.extend_from_slice(paint_op);
                    if tag.is_some() {
                        ops.extend_from_slice(b"EMC\n");
                    }
                    ops.extend_from_slice(b"Q\nBT\n");
                }
            }
        }

        ops.extend_from_slice(b"ET\n");

        Ok((ops, font_names, image_refs, ext_gstates, tagged))
    }
}

struct BuiltPageContent {
    page_num: u32,
    content_num: u32,
    content_bytes: Vec<u8>,
    font_names: Vec<String>,
    image_refs: Vec<u32>,
    ext_gstates: Vec<ExtGStateKey>,
    tagged: Vec<(i32, TagSpec)>,
}

/// Validate a marked-content structure role name (ISO 32000-1 §7.3.5 forbids
/// NUL bytes in PDF name objects, and an empty tag name is invalid).
fn validate_tag_role(tag: &TagSpec) -> Result<()> {
    let role = tag.role.as_str();
    if role.is_empty() || role.as_bytes().contains(&0) {
        return Err(zpdf_core::Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "structure tag role must be non-empty and contain no NUL bytes",
        )));
    }
    Ok(())
}

fn begin_actual_text(ops: &mut Vec<u8>, text: &str) -> Result<()> {
    ops.extend_from_slice(b"/Span << /ActualText ");
    crate::serialize::serialize_object_body(ops, &PdfObject::String(encode_text_string(text)))
        .map_err(zpdf_core::Error::Io)?;
    ops.extend_from_slice(b" >> BDC\n");
    Ok(())
}

/// A single /ToUnicode entry cannot distinguish scalars sharing one glyph.
/// Keep ordinary codes together and supply replacement text only for the
/// conflicting occurrences (ISO 32000-1 §§9.10.3, 14.9.4).
fn write_scalar_text(ops: &mut Vec<u8>, text: &str, map: &PreparedCompositeFont) -> Result<()> {
    let mut open = false;
    for ch in text.chars() {
        let code = map.scalars[&ch];
        if map.has_shared_codes && !map.unicode[&code].chars().eq([ch]) {
            if open {
                ops.extend_from_slice(b"> Tj\n");
                open = false;
            }
            begin_actual_text(ops, ch.encode_utf8(&mut [0; 4]))?;
            ops.extend_from_slice(format!("<{code:04X}> Tj\nEMC\n").as_bytes());
            continue;
        }
        if !open {
            ops.push(b'<');
            open = true;
        }
        ops.extend_from_slice(format!("{code:04X}").as_bytes());
    }
    if open {
        ops.extend_from_slice(b"> Tj\n");
    }
    Ok(())
}

/// Write one compact TJ array per baseline. Only clusters whose source
/// cannot be represented by the font's ToUnicode mapping need ActualText.
fn write_shaped_text(
    ops: &mut Vec<u8>,
    glyphs: &[ShapedGlyph],
    size: f64,
    map: &PreparedCompositeFont,
) -> Result<()> {
    // A cursor is present while a TJ array is open. It tracks the position
    // the reader will use, including the adjustment actually serialized.
    let mut cursor: Option<(f64, f64)> = None;
    for cluster in glyphs.chunk_by(|_, next| next.unicode.is_empty()) {
        let first = &cluster[0];
        let code = map.shaped[&first.gid].code;
        let actual = cluster.len() > 1
            || map
                .unicode
                .get(&code)
                .is_some_and(|text| *text != first.unicode);
        if actual {
            if cursor.take().is_some() {
                ops.extend_from_slice(b">] TJ\n");
            }
            begin_actual_text(ops, &first.unicode)?;
        }
        for glyph in cluster {
            let (x, y) = match cursor {
                Some((x, y)) if (glyph.y - y).abs() <= 1e-4 => {
                    let adjustment = (x - glyph.x) / size * 1000.0;
                    if adjustment.abs() < 0.05 {
                        (x, y)
                    } else {
                        let written = (adjustment * 100.0).round() / 100.0;
                        ops.extend_from_slice(format!("> {written} <").as_bytes());
                        (x - written / 1000.0 * size, y)
                    }
                }
                _ => {
                    if cursor.is_some() {
                        ops.extend_from_slice(b">] TJ\n");
                    }
                    ops.extend_from_slice(
                        format!("1 0 0 1 {} {} Tm\n[<", glyph.x, glyph.y).as_bytes(),
                    );
                    (glyph.x, glyph.y)
                }
            };
            let entry = &map.shaped[&glyph.gid];
            ops.extend_from_slice(format!("{:04X}", entry.code).as_bytes());
            cursor = Some((x + f64::from(entry.width_milli) / 1000.0 * size, y));
        }
        if actual {
            ops.extend_from_slice(b">] TJ\nEMC\n");
            cursor = None;
        }
    }
    if cursor.is_some() {
        ops.extend_from_slice(b">] TJ\n");
    }
    Ok(())
}

/// Emit `/Role <</MCID N>> BDC\n` with `role` encoded as a valid PDF Name token
/// (`#XX`-escaped per ISO 32000-1 §7.3.5) so untrusted `StructRole::Other`
/// values cannot inject content-stream operators.
fn write_bdc(ops: &mut Vec<u8>, role: &str, mcid: i32) -> Result<()> {
    if role.is_empty() || role.as_bytes().contains(&0) {
        return Err(zpdf_core::Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "structure tag role must be non-empty and contain no NUL bytes",
        )));
    }
    crate::serialize::serialize_name(ops, role).map_err(zpdf_core::Error::Io)?;
    ops.extend_from_slice(format!(" <</MCID {mcid}>> BDC\n").as_bytes());
    Ok(())
}

impl Default for DocumentBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Classify a font file's outline flavor as [`DocumentBuilder::embed_composite_font`]
/// would: CFF (an OTF `CFF ` table or raw CFF) → [`FontProgram::OpenTypeCff`];
/// a TrueType sfnt (`\x00\x01\x00\x00` / `true`) → [`FontProgram::TrueType`].
/// Returns `None` for an unrecognized format. Useful for tests and callers
/// that want to predict the descendant `/Subtype` (`CIDFontType0` vs
/// `CIDFontType2`) before embedding.
pub fn classify_font_program(font: &[u8]) -> Option<FontProgram> {
    if crate::cff::is_cff_flavored(font) {
        Some(FontProgram::OpenTypeCff)
    } else if font.starts_with(&[0x00, 0x01, 0x00, 0x00]) || font.starts_with(b"true") {
        Some(FontProgram::TrueType)
    } else {
        None
    }
}

/// WinAnsiEncoding (CP1252) code → Unicode char. Latin-1 except 0x80–0x9F.
fn winansi_code_to_char(code: u8) -> Option<char> {
    match code {
        0x80 => Some('\u{20AC}'),
        0x82 => Some('\u{201A}'),
        0x83 => Some('\u{0192}'),
        0x84 => Some('\u{201E}'),
        0x85 => Some('\u{2026}'),
        0x86 => Some('\u{2020}'),
        0x87 => Some('\u{2021}'),
        0x88 => Some('\u{02C6}'),
        0x89 => Some('\u{2030}'),
        0x8A => Some('\u{0160}'),
        0x8B => Some('\u{2039}'),
        0x8C => Some('\u{0152}'),
        0x8E => Some('\u{017D}'),
        0x91 => Some('\u{2018}'),
        0x92 => Some('\u{2019}'),
        0x93 => Some('\u{201C}'),
        0x94 => Some('\u{201D}'),
        0x95 => Some('\u{2022}'),
        0x96 => Some('\u{2013}'),
        0x97 => Some('\u{2014}'),
        0x98 => Some('\u{02DC}'),
        0x99 => Some('\u{2122}'),
        0x9A => Some('\u{0161}'),
        0x9B => Some('\u{203A}'),
        0x9C => Some('\u{0153}'),
        0x9E => Some('\u{017E}'),
        0x9F => Some('\u{0178}'),
        0x81 | 0x8D | 0x8F | 0x90 | 0x9D => None,
        _ => Some(code as char),
    }
}

/// Build a CIDFont `/W` array from sorted `(gid, width)` entries: runs of
/// consecutive GIDs become `first [w1 w2 …]` pairs (the compact form the read
/// side parses via `parse_cid_widths`). Single entries are a one-element run.
fn build_w_array(entries: &[(u16, u16)]) -> PdfObject {
    let mut arr: Vec<PdfObject> = Vec::new();
    let mut i = 0;
    while i < entries.len() {
        let first = entries[i].0;
        let mut j = i + 1;
        while j < entries.len() && entries[j].0 == entries[j - 1].0 + 1 {
            j += 1;
        }
        let widths: Vec<PdfObject> = entries[i..j]
            .iter()
            .map(|(_, w)| PdfObject::Integer(*w as i64))
            .collect();
        arr.push(PdfObject::Integer(first as i64));
        arr.push(PdfObject::Array(widths));
        i = j;
    }
    PdfObject::Array(arr)
}

/// Build a CIDFont `/W2` array from sorted `(cid, w1y, vx, vy)` entries. Same
/// run-encoding shape as `/W`, but each width entry is a 3-element array
/// `[w1y vx vy]` (PDF spec Table 117): `w1y` is the top-to-bottom advance,
/// `(vx, vy)` the glyph origin offset from the CID origin.
fn build_w2_array(entries: &[(u16, i64, i64, i64)]) -> PdfObject {
    let mut arr: Vec<PdfObject> = Vec::new();
    let mut i = 0;
    while i < entries.len() {
        let first = entries[i].0;
        let mut j = i + 1;
        while j < entries.len() && entries[j].0 == entries[j - 1].0 + 1 {
            j += 1;
        }
        let metrics: Vec<PdfObject> = entries[i..j]
            .iter()
            .flat_map(|(_, w1y, vx, vy)| {
                [
                    PdfObject::Integer(*w1y),
                    PdfObject::Integer(*vx),
                    PdfObject::Integer(*vy),
                ]
            })
            .collect();
        arr.push(PdfObject::Integer(first as i64));
        arr.push(PdfObject::Array(metrics));
        i = j;
    }
    PdfObject::Array(arr)
}

/// Default `/DW2` vertical metrics `[vy w1y]` (PDF spec: origin shift `vy`,
/// vertical advance `w1y`), in 1000-unit space. Prefer the font's `vhea`
/// ascender/descender when the table is present (a real vertical metrics
/// table); otherwise the PDF default `[880 −1000]`. The advance is negative
/// because vertical text advances downward in PDF's bottom-left origin.
fn dw2_default(face: &ttf_parser::Face, to_milli: f64) -> [i64; 2] {
    if face.vertical_ascender().is_none() {
        return [880, -1000];
    }
    let asc = face.vertical_ascender().map(|v| v as f64).unwrap_or(880.0) * to_milli;
    let desc = face
        .vertical_descender()
        .map(|v| v as f64)
        .unwrap_or(-120.0)
        * to_milli;
    // w1y = -(asc - desc): a full em advance downward. Guard against a
    // non-positive range (degenerate vhea) by falling back to the PDF default.
    let w1y_raw = -(asc - desc);
    let w1y = if w1y_raw.abs() > 1.0 {
        w1y_raw.round() as i64
    } else {
        -1000
    };
    // vy: the vertical origin offset — half the em above the baseline, which
    // places the glyph centred on the vertical advance. Default 880 per spec.
    let vy = if asc.abs() > 1.0 {
        asc.round() as i64
    } else {
        880
    };
    [vy, w1y]
}

/// Per-glyph vertical metric `(w1y, vx, vy)` for `gid` from the font's `vmtx`
/// table when present, in 1000-unit space. `w1y` is the vertical advance
/// (negative, downward); `(vx, vy)` is the origin offset — `vx` centres the
/// glyph horizontally (half the advance width), `vy` is the ascender. When the
/// font has no vertical metrics, returns `None` so `/DW2` covers the glyph.
fn vertical_glyph_metric(
    face: &ttf_parser::Face,
    gid: ttf_parser::GlyphId,
    to_milli: f64,
) -> Option<(i64, i64, i64)> {
    let advance = face.glyph_ver_advance(gid);
    let origin = face.glyph_y_origin(gid).map(f64::from).or_else(|| {
        Some(face.glyph_bounding_box(gid)?.y_max as f64 + face.glyph_ver_side_bearing(gid)? as f64)
    });
    if advance.is_none() && origin.is_none() {
        return None;
    }
    let defaults = dw2_default(face, to_milli);
    let h_adv = face
        .glyph_hor_advance(gid)
        .map(|a| a as f64 * to_milli)
        .unwrap_or(1000.0);
    let w1y = advance.map_or(defaults[1], |value| {
        -(value as f64 * to_milli).round() as i64
    });
    let vx = (h_adv / 2.0).round() as i64;
    let vy = origin.map_or(defaults[0], |value| (value * to_milli).round() as i64);
    Some((w1y, vx, vy))
}

/// Serialize an explicit `/CIDToGIDMap` table for a predefined-CMap font.
/// The map is a binary table of 2-byte big-endian GID
/// values indexed by CID; only CIDs in `entries` are populated, with GID 0 for
/// any gap (the read side reads `gid = u16::from_be_bytes(table[2*cid..])`).
/// We emit a dense table from 0..=max_cid so the indexing is a simple offset.
fn build_cid_to_gid_map(entries: &[(u16, u16)]) -> Vec<u8> {
    let max_cid = entries.iter().map(|(c, _)| *c).max().unwrap_or(0);
    let mut table = vec![0u8; (max_cid as usize + 1) * 2];
    for &(cid, gid) in entries {
        let off = cid as usize * 2;
        table[off] = (gid >> 8) as u8;
        table[off + 1] = (gid & 0xff) as u8;
    }
    table
}

/// CID-keyed CFF retains its charset during sparse subsetting. Identity
/// character codes must therefore carry those CIDs, not CharStrings indices.
fn composite_cid(face: &ttf_parser::Face<'_>, gid: u16) -> u16 {
    face.tables()
        .cff
        .and_then(|cff| cff.glyph_cid(ttf_parser::GlyphId(gid)))
        .unwrap_or(gid)
}

fn validate_image_rect(x: f64, y: f64, width: f64, height: f64) -> Result<()> {
    if ![x, y, width, height].iter().all(|v| v.is_finite()) || width <= 0.0 || height <= 0.0 {
        return Err(zpdf_core::Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "image coordinates must be finite and width/height must be positive",
        )));
    }
    Ok(())
}

fn validate_stored_image(image: &ImageData, options: &ImageOptions) -> Result<()> {
    let invalid = |msg: &str| {
        zpdf_core::Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, msg))
    };
    match image {
        ImageData::Jpeg {
            data,
            width,
            height,
            components,
        } => {
            if *width == 0 || *height == 0 {
                return Err(invalid("image dimensions must be non-zero"));
            }
            if data.is_empty() {
                return Err(invalid("JPEG image data must not be empty"));
            }
            if !matches!(components, 1 | 3 | 4) {
                return Err(invalid("JPEG must have 1, 3, or 4 components"));
            }
        }
        ImageData::Rgb8 {
            width,
            height,
            pixels,
        } => {
            if *width == 0 || *height == 0 {
                return Err(invalid("image dimensions must be non-zero"));
            }
            let expected = (*width as usize)
                .checked_mul(*height as usize)
                .and_then(|n| n.checked_mul(3));
            if expected != Some(pixels.len()) {
                return Err(invalid("RGB buffer size does not match dimensions"));
            }
        }
        ImageData::Rgba8 {
            width,
            height,
            pixels,
        } => {
            if *width == 0 || *height == 0 {
                return Err(invalid("image dimensions must be non-zero"));
            }
            let expected = (*width as usize)
                .checked_mul(*height as usize)
                .and_then(|n| n.checked_mul(4));
            if expected != Some(pixels.len()) {
                return Err(invalid("RGBA buffer size does not match dimensions"));
            }
        }
        ImageData::Rgb16 {
            width,
            height,
            pixels,
        } => {
            if *width == 0 || *height == 0 {
                return Err(invalid("image dimensions must be non-zero"));
            }
            let expected = (*width as usize)
                .checked_mul(*height as usize)
                .and_then(|n| n.checked_mul(3));
            if expected != Some(pixels.len()) {
                return Err(invalid("16-bit RGB buffer size does not match dimensions"));
            }
        }
        ImageData::Rgba16 {
            width,
            height,
            pixels,
        } => {
            if *width == 0 || *height == 0 {
                return Err(invalid("image dimensions must be non-zero"));
            }
            let expected = (*width as usize)
                .checked_mul(*height as usize)
                .and_then(|n| n.checked_mul(4));
            if expected != Some(pixels.len()) {
                return Err(invalid("16-bit RGBA buffer size does not match dimensions"));
            }
        }
    }

    if let Some(profile) = options.icc_profile.as_deref() {
        let components = image.color_components().expect("validated above");
        validate_icc_profile(profile, components)?;
    }

    Ok(())
}

/// Validate an ICC profile header (ICC.1 §7.2) and verify its data color space
/// signature matches the image's channel count (`N = 1, 3, 4`).
fn validate_icc_profile(profile: &[u8], expected_components: u8) -> Result<()> {
    let invalid = |msg: &str| {
        zpdf_core::Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, msg))
    };
    if profile.len() < 128 {
        return Err(invalid("ICC profile must be at least 128 bytes"));
    }
    let declared_size =
        u32::from_be_bytes([profile[0], profile[1], profile[2], profile[3]]) as usize;
    if declared_size < 128 || declared_size > profile.len() {
        return Err(invalid(
            "ICC profile header size does not match buffer length",
        ));
    }
    if &profile[36..40] != b"acsp" {
        return Err(invalid("ICC profile missing 'acsp' header signature"));
    }
    let expected_sig: &[u8; 4] = match expected_components {
        1 => b"GRAY",
        3 => b"RGB ",
        4 => b"CMYK",
        _ => return Err(invalid("unsupported ICC color component count")),
    };
    if &profile[16..20] != expected_sig {
        return Err(invalid(
            "ICC profile color space does not match image channel count",
        ));
    }
    Ok(())
}

fn device_color_space_name(components: u8) -> &'static str {
    match components {
        1 => "DeviceGray",
        3 => "DeviceRGB",
        4 => "DeviceCMYK",
        _ => unreachable!("validated component count"),
    }
}

fn fnv1a64_icc(components: u8, profile: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    h ^= u64::from(components);
    h = h.wrapping_mul(0x0000_0100_0000_01b3);
    for &b in profile {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Detect whether a JPEG byte stream carries an Adobe APP14 (`0xFF 0xEE`)
/// marker segment before `SOS` (`0xFF 0xDA`) or `EOI` (`0xFF 0xD9`).
///
/// Adobe-encoded 4-component CMYK/YCCK JPEGs store inverted samples (`0` =
/// full ink, `255` = no ink) and require `/Decode [1 0 1 0 1 0 1 0]` in PDF
/// image XObjects (ISO 32000-1 §8.9.5.2; Adobe Technical Note #5116).
///
/// Every step strictly advances the cursor and checks slice bounds, so
/// truncated or malformed JPEG streams never panic or loop indefinitely.
fn has_adobe_app14(data: &[u8]) -> bool {
    if !data.starts_with(&[0xFF, 0xD8]) {
        return false;
    }
    let mut i = 2;
    while i + 1 < data.len() {
        if data[i] != 0xFF {
            i += 1;
            continue;
        }
        match data[i + 1] {
            // Fill bytes before a marker (ISO/IEC 10918-1 §B.1.1.2).
            0xFF => i += 1,
            // Start of scan or end of image: header is over.
            0xDA | 0xD9 => break,
            // Standalone markers without a length field (stuffed 0x00, TEM,
            // RST0..=RST7, SOI).
            0x00 | 0x01 | 0xD0..=0xD8 => i += 2,
            marker => {
                let (Some(&hi), Some(&lo)) = (data.get(i + 2), data.get(i + 3)) else {
                    break;
                };
                let seg_len = usize::from(u16::from_be_bytes([hi, lo]));
                if seg_len < 2 {
                    break;
                }
                let Some(end) = i.checked_add(2).and_then(|base| base.checked_add(seg_len)) else {
                    break;
                };
                let Some(segment) = data.get(i + 4..end) else {
                    break;
                };
                // Adobe APP14 payload (12 bytes):
                // "Adobe" (5), version (2, e.g. 0x00 0x64), flags0 (2),
                // flags1 (2), transform (1).
                if marker == 0xEE && segment.len() >= 12 && segment.starts_with(b"Adobe") {
                    return true;
                }
                i = end;
            }
        }
    }
    false
}

fn image_xobject_dict(
    width: u32,
    height: u32,
    color_space: PdfObject,
    bits_per_component: u8,
    interpolate: bool,
) -> PdfDict {
    let mut dict = PdfDict::new();
    dict.insert(
        PdfName::new("Type"),
        PdfObject::Name(PdfName::new("XObject")),
    );
    dict.insert(
        PdfName::new("Subtype"),
        PdfObject::Name(PdfName::new("Image")),
    );
    dict.insert(PdfName::new("Width"), PdfObject::Integer(width as i64));
    dict.insert(PdfName::new("Height"), PdfObject::Integer(height as i64));
    dict.insert(PdfName::new("ColorSpace"), color_space);
    dict.insert(
        PdfName::new("BitsPerComponent"),
        PdfObject::Integer(i64::from(bits_per_component)),
    );
    if interpolate {
        dict.insert(PdfName::new("Interpolate"), PdfObject::Bool(true));
    }
    dict
}

fn flate_compress(data: &[u8]) -> Result<Vec<u8>> {
    use flate2::write::ZlibEncoder;
    use flate2::Compression;
    let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
    use std::io::Write;
    enc.write_all(data).map_err(zpdf_core::Error::Io)?;
    enc.finish().map_err(zpdf_core::Error::Io)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes_contain(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    #[test]
    fn minimal_pdf() {
        let mut builder = DocumentBuilder::new();
        let _page = builder.add_page(612.0, 792.0);
        let pdf = builder.build().unwrap();
        assert!(pdf.starts_with(b"%PDF-1.7"));
        assert!(pdf.ends_with(b"%%EOF\n"));
        assert!(pdf.len() > 200);
    }

    #[test]
    fn with_text() {
        let mut builder = DocumentBuilder::new();
        let page = builder.add_page(612.0, 792.0);
        builder
            .add_text(
                page,
                "Hello, PDF!",
                50.0,
                700.0,
                "Helvetica",
                24.0,
                (0.0, 0.0, 0.0),
            )
            .unwrap();
        let pdf = builder.build().unwrap();
        assert!(bytes_contain(&pdf, b"Helvetica"));
    }

    #[test]
    fn multi_page() {
        let mut builder = DocumentBuilder::new();
        builder.add_page(612.0, 792.0);
        builder.add_page(612.0, 792.0);
        builder.add_page(400.0, 600.0);
        let pdf = builder.build().unwrap();
        assert!(bytes_contain(&pdf, b"/Count 3"));
    }

    #[test]
    fn no_pages_error() {
        let builder = DocumentBuilder::new();
        assert!(builder.build().is_err());
    }

    #[test]
    fn invalid_page_handle() {
        let mut builder = DocumentBuilder::new();
        let page = PageHandle(999);
        let result = builder.add_text(
            page,
            "test",
            50.0,
            700.0,
            "Helvetica",
            12.0,
            (0.0, 0.0, 0.0),
        );
        assert!(result.is_err());
    }

    #[test]
    fn font_alias_normalization() {
        let mut builder = DocumentBuilder::new();
        let page = builder.add_page(612.0, 792.0);
        // Use alias "Arial" which should normalize to "Helvetica"
        builder
            .add_text(page, "test", 50.0, 700.0, "Arial", 12.0, (0.0, 0.0, 0.0))
            .unwrap();
        let pdf = builder.build().unwrap();
        // The alias should be normalized internally
        assert!(bytes_contain(&pdf, b"Helvetica"));
    }

    fn adobe_app14_jpeg(transform: u8) -> Vec<u8> {
        let mut jpeg = vec![0xFF, 0xD8];
        // Preceding APP0 segment + 0xFF fill bytes before APP14 to exercise scanning.
        jpeg.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00]);
        jpeg.extend_from_slice(&[0xFF, 0xFF, 0xEE, 0x00, 0x0E]);
        jpeg.extend_from_slice(b"Adobe");
        jpeg.extend_from_slice(&[0x00, 0x64, 0x00, 0x00, 0x00, 0x00, transform]);
        jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x02, 0xFF, 0xD9]);
        jpeg
    }

    #[test]
    fn cmyk_jpeg_with_adobe_app14_emits_inverted_decode() {
        for transform in [0u8, 2u8] {
            let mut builder = DocumentBuilder::new();
            let page = builder.add_page(200.0, 200.0);
            builder
                .add_image(
                    page,
                    ImageData::Jpeg {
                        data: adobe_app14_jpeg(transform),
                        width: 8,
                        height: 8,
                        components: 4,
                    },
                    10.0,
                    10.0,
                    80.0,
                    80.0,
                )
                .unwrap();
            let pdf = builder.build().unwrap();
            assert!(
                bytes_contain(&pdf, b"/ColorSpace /DeviceCMYK"),
                "transform {transform}: expected DeviceCMYK"
            );
            assert!(
                bytes_contain(&pdf, b"/Decode [1 0 1 0 1 0 1 0]"),
                "transform {transform}: Adobe APP14 4-component JPEG must emit inverted /Decode"
            );
        }

        // 3-component JPEG with Adobe APP14 must NOT emit a 4-component /Decode.
        let mut rgb_builder = DocumentBuilder::new();
        let page = rgb_builder.add_page(200.0, 200.0);
        rgb_builder
            .add_image(
                page,
                ImageData::Jpeg {
                    data: adobe_app14_jpeg(1),
                    width: 8,
                    height: 8,
                    components: 3,
                },
                10.0,
                10.0,
                80.0,
                80.0,
            )
            .unwrap();
        let rgb_pdf = rgb_builder.build().unwrap();
        assert!(!bytes_contain(&rgb_pdf, b"/Decode"));
    }

    #[test]
    fn cmyk_jpeg_without_adobe_app14_omits_decode() {
        // Plain 4-component JPEG with APP0 only.
        let plain_jpeg = vec![
            0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00, 0xFF, 0xDA, 0x00, 0x02, 0xFF, 0xD9,
        ];
        // APP14 bytes placed *after* SOS must be ignored (entropy-coded data).
        let mut after_sos = vec![0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02];
        after_sos.extend_from_slice(&[0xFF, 0xEE, 0x00, 0x0E]);
        after_sos.extend_from_slice(b"Adobe\0\x64\0\0\0\0\0");
        after_sos.extend_from_slice(&[0xFF, 0xD9]);

        for data in [plain_jpeg, after_sos] {
            let mut builder = DocumentBuilder::new();
            let page = builder.add_page(200.0, 200.0);
            builder
                .add_image(
                    page,
                    ImageData::Jpeg {
                        data,
                        width: 8,
                        height: 8,
                        components: 4,
                    },
                    10.0,
                    10.0,
                    80.0,
                    80.0,
                )
                .unwrap();
            let pdf = builder.build().unwrap();
            assert!(bytes_contain(&pdf, b"/ColorSpace /DeviceCMYK"));
            assert!(!bytes_contain(&pdf, b"/Decode"));
        }
    }

    #[test]
    fn adobe_app14_scanner_handles_truncated_and_malformed_jpegs() {
        let cases: &[&[u8]] = &[
            &[],
            &[0xFF],
            b"not a jpeg",
            &[0xFF, 0xD8],
            &[0xFF, 0xD8, 0xFF],
            &[0xFF, 0xD8, 0xFF, 0xEE],
            &[0xFF, 0xD8, 0xFF, 0xEE, 0x00],
            // Invalid segment length < 2 (0 and 1).
            &[
                0xFF, 0xD8, 0xFF, 0xEE, 0x00, 0x00, b'A', b'd', b'o', b'b', b'e',
            ],
            &[
                0xFF, 0xD8, 0xFF, 0xEE, 0x00, 0x01, b'A', b'd', b'o', b'b', b'e',
            ],
            // Segment length exceeds remaining buffer.
            &[
                0xFF, 0xD8, 0xFF, 0xEE, 0xFF, 0xFF, b'A', b'd', b'o', b'b', b'e',
            ],
            // Payload too short (< 12 bytes, length = 13 -> 11 payload bytes).
            &[
                0xFF, 0xD8, 0xFF, 0xEE, 0x00, 0x0D, b'A', b'd', b'o', b'b', b'e', 0, 0x64, 0, 0, 0,
                0, 0xFF, 0xD9,
            ],
            // APP14 after EOI must not match.
            &[
                0xFF, 0xD8, 0xFF, 0xD9, 0xFF, 0xEE, 0x00, 0x0E, b'A', b'd', b'o', b'b', b'e', 0,
                0x64, 0, 0, 0, 0, 0,
            ],
        ];
        for &bytes in cases {
            assert!(
                !has_adobe_app14(bytes),
                "malformed/truncated input should return false: {bytes:?}"
            );
            if !bytes.is_empty() {
                let mut builder = DocumentBuilder::new();
                let page = builder.add_page(100.0, 100.0);
                builder
                    .add_image(
                        page,
                        ImageData::Jpeg {
                            data: bytes.to_vec(),
                            width: 1,
                            height: 1,
                            components: 4,
                        },
                        0.0,
                        0.0,
                        10.0,
                        10.0,
                    )
                    .unwrap();
                let pdf = builder.build().unwrap();
                assert!(!bytes_contain(&pdf, b"/Decode"));
            }
        }
    }
}
