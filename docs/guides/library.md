# zpdf Library Guide

zpdf is a pure-Rust PDF toolkit usable as a library. The `zpdf` facade crate
re-exports everything you need: document parsing, content interpretation, and the
CPU/GPU rendering backends.

For the command-line tool, see [user-guide.md](user-guide.md).

## Adding zpdf

```toml
[dependencies]
zpdf = { path = "crates/zpdf" }            # or a git / version dependency
```

### Feature flags

| Feature | Default | Effect |
| --- | --- | --- |
| `cpu-render` | ✅ | Exposes `zpdf::cpu` (tiny-skia renderer). |
| `gpu-render` | — | Exposes `zpdf::gpu` (wgpu renderer). Pulls in `wgpu`, `lyon`, `pollster`. |

```toml
zpdf = { path = "crates/zpdf", features = ["gpu-render"] }      # CPU + GPU
zpdf = { path = "crates/zpdf", default-features = false, features = ["gpu-render"] } # GPU only
```

Parsing and content interpretation are always available; only the rendering backends
are feature-gated.

## The rendering pipeline

For complete page semantics, prefer `interpret_page(&doc, index,
PageInterpretOptions::default())`. It returns the display list and owned
font/image caches with annotations, default layer visibility, output intents,
rotation and document limits already applied. Use `interpret_page_with_cache`
to reuse an `IccCache` across pages. Low-level `ContentInterpreter` construction
remains available for standalone streams or intentionally customized semantics.

`InterpretedPage::is_complete()` and `stats.diagnostics` report known omissions
and truncation. `convert_pdf` retains surviving content with diagnostics on each
`ConvertedPage`; `ConvertedDocument::ensure_complete()` rejects partial output.
For publication/export, check completion before writing files:

```rust
let page = zpdf::interpret_page(&doc, 0, Default::default())?;
page.ensure_complete()?;
// Render/export page.display_list with page.fonts and page.images.
```

Diagnostics have bounded counters for decode failures, missing resources,
unsupported features and malformed content, plus resource/time-limit flags.
They retain the first affected page/object when known and expose `to_json()`
for machine-readable reports without a serialization dependency.
They describe known loss, not full PDF conformance or visual fidelity. Low-level
callers can use `ContentInterpreter::interpret_with_stats` and inspect
`stats.diagnostics`. `PdfDocument::page_content_bytes` now rejects skipped
streams; `page_content_with_diagnostics` explicitly returns surviving bytes.
The CLI rejects known partial output with a nonzero exit status and diagnostic
counts; text-only conversion intentionally omits images without marking that as
an error. Exhaustive error matches and literal `PdfPage`/`ConvertedPage`
construction must account for the new fields/variants.

```
PDF bytes ─▶ PdfDocument ─▶ PdfPage ─▶ ContentInterpreter ─▶ DisplayList ─▶ RenderBackend ─▶ pixels
            (parse/xref)   (page tree)  (operator interp.)   (flat commands)  (cpu | gpu)
```

The `DisplayList` is a flat, backend-agnostic sequence of `RenderCommand`s. Both
backends consume the same display list, so switching between CPU and GPU is a one-line
change.

## Rendering a page to PNG

```rust
use zpdf::{ContentInterpreter, ImageCache, PdfDocument, RenderBackend};

fn render_first_page(path: &str, out: &str) -> zpdf::Result<()> {
    let data = std::fs::read(path).map_err(zpdf::Error::Io)?;
    let doc = PdfDocument::open(data)?;

    let page = doc.page(0)?;                          // 0-based
    let mut fonts = doc.load_page_fonts(&page);       // per-page font cache
    let mut images = ImageCache::new();               // per-page image cache
    let content = doc.page_content_bytes(&page)?;     // decoded content stream

    // Interpret operators into a DisplayList. The interpreter borrows the caches
    // mutably (it may add Form-XObject fonts / decode images) and is consumed by
    // `interpret`, releasing those borrows.
    //
    // effective_box() = CropBox ∩ MediaBox (what a viewer shows); pass
    // page.rotate so /Rotate'd pages come out upright.
    let display_list = ContentInterpreter::new(page.effective_box())
        .with_page_rotation(page.rotate)
        .with_fonts(&mut fonts)
        .with_document(doc.file(), &page.resources)
        .with_images(&mut images)
        .interpret(&content);

    // Render. scale = dpi / 72.0 — here 150 DPI.
    let scale = 150.0 / 72.0;
    let mut renderer = zpdf::cpu::CpuRenderer::new()
        .with_fonts(&fonts)
        .with_images(&images);
    let page_img = renderer.render_display_list(&display_list, scale)?;

    page_img.save_png(out)?;                           // RenderedPage::save_png
    Ok(())
}
```

`RenderedPage` exposes `width: u32`, `height: u32`, and `data: Vec<u8>` (tight RGBA8,
top-left origin) in addition to `save_png`.

## Rendering on the GPU

With `features = ["gpu-render"]`, swap the backend — everything upstream is identical:

```rust
let mut renderer = zpdf::gpu::WgpuRenderer::new()
    .with_fonts(&fonts)
    .with_images(&images);
let tex = renderer.render_display_list(&display_list, scale)?; // GpuTexture { width, height, data }
// tex.data is tight RGBA8, identical layout to RenderedPage.
```

`WgpuRenderer::new()` lazily creates a headless GPU context on first render and reuses
it across pages. `render_display_list` returns an error (`WgpuRenderError::NoAdapter`)
if no GPU adapter is available — handle it to fall back to the CPU backend.

## Extracting text

Provide a text sink to the interpreter, then reflow the collected spans:

```rust
use zpdf::{ContentInterpreter, ImageCache, PdfDocument, TextSpan, spans_to_text};

let doc = PdfDocument::open(std::fs::read("doc.pdf").map_err(zpdf::Error::Io)?)?;
let page = doc.page(0)?;
let mut fonts = doc.load_page_fonts(&page);
let mut images = ImageCache::new();
let content = doc.page_content_bytes(&page)?;

let mut spans: Vec<TextSpan> = Vec::new();
{
    let interp = ContentInterpreter::new(page.effective_box())
        .with_fonts(&mut fonts)
        .with_document(doc.file(), &page.resources)
        .with_images(&mut images)
        .with_text_sink(&mut spans);
    let _ = interp.interpret(&content);
}
let text = spans_to_text(spans, 2.0); // line-merge tolerance (pt-relative)
println!("{text}");
```

Each `TextSpan` carries the decoded text, position, size and a `glyphs` list.
The list is empty unless the interpreter is also asked for glyph geometry:
plain text extraction reads only the string and the span metrics, and a glyph
record takes about 100 bytes. To implement selection or search, add
`.with_text_geometry(true)` after `.with_text_sink(&mut spans)` and keep the
spans before consuming them with `spans_to_text`:

```rust
// `point` is in PDF user space (y-up), after undoing the viewer's page transform.
let point = zpdf::Point::new(100.0, 200.0);
for span in &spans {
    if let Some(glyph) = span.glyph_at(point) {
        let selected = &span.text[glyph.text_range.clone()];
        println!("{selected}: {:?}", glyph.quad);
    }
}
for hit in zpdf::search_spans(&spans, "search text", false) {
    // `None`: the match has text but no rectangle to highlight or scroll to.
    if let Some(bounds) = hit.bounds() {
        println!("{}: {bounds:?}", hit.line);
    }
}
```

Each `TextGlyph` has a UTF-8 **byte range** into its span, a page-space origin,
an advance vector, and a four-corner selection cell (`quad`). `bounds()` gives
its axis-aligned rectangle; `contains(point)` tests the actual cell, including
rotation, shear and reflection. Positions include character/word spacing,
`TJ` adjustments, horizontal scaling, text rise and vertical-writing metrics.
The advance vector excludes spacing. Cell widths come from the PDF glyph
advances; heights use the font's ascent/descent (or an em-based fallback),
not tight outline ink bounds. This also makes spaces selectable. A cell
reaches at most 1 em above and half an em below the baseline: some fonts,
math faces among them, declare line metrics of several em, which would
otherwise cover the neighbouring lines.

Unicode characters are not always individual glyphs: a ligature's characters
share one cell; an unmapped glyph has an empty range. `/ActualText` maps all
replaced glyphs to the entire replacement string, since it does not specify
individual character placement. When a Type0 font lacks an encoding CMap, text
uses the code width declared by ToUnicode. Characters sharing a drawn cell can
be selected together. Search uses the bounds of the selectable cells in each
match. A match with only collapsed or non-finite cells has an empty
`SearchHit::rects`, so `SearchHit::bounds()` is `None`; it still carries its
text and character offsets. A query for an inserted word space alone returns
the baseline extent of the gap.

`with_text_geometry` admits up to 16 MiB of glyph records per page, including
its forms. A smaller `ParseLimits::max_decoded_stream_bytes` lowers that
allowance. Only records that reach a span count against it. If a run exceeds
the remaining allowance, extraction keeps its text and span metrics and sets
`InterpretStats::text_geometry_omitted`. Strict text and search callers can
still consume the complete text.
Search interpolates the whole run, or the whole replacement for `/ActualText`.
The decoded UTF-8 text has its own cumulative allowance of
`max_decoded_stream_bytes` per page. On overflow the sink keeps completed
spans, the diagnostics report `resource_limit_reached`, and rendering
continues through the rest of the page.
When a time or resource limit ends a page inside an `/ActualText` sequence,
the replacement text is kept without glyph records, since its source glyphs
are incomplete.
For manually constructed spans, `glyphs: Vec::new()` or `..TextSpan::default()`
selects the same approximate search behavior.

## Converting a document

The facade also provides a high-level conversion API. Text-only mode deliberately
omits image decoding; rich mode returns document/page metadata and owned RGBA image
buffers for the caller to serialize as PNG, Markdown, HTML, or another format.

```rust
use zpdf::{convert_pdf, ConversionMode, ConversionOptions, PdfDocument};

let bytes = std::fs::read("document.pdf").map_err(zpdf::Error::Io)?;
let doc = PdfDocument::open(bytes)?;
let pages: Vec<usize> = (0..doc.page_count()).collect();
let converted = convert_pdf(
    &doc,
    &pages,
    ConversionOptions {
        mode: ConversionMode::Rich,
        use_structure: true,
    },
)?;

for page in converted.pages {
    println!("page {}: {}", page.index + 1, page.text);
    for image in page.images {
        println!(
            "  image {}x{}, drawn {} time(s)",
            image.image.width,
            image.image.height,
            image.placements.len()
        );
        // image.image.data is tight RGBA8. When `premultiplied` is true,
        // unpremultiply RGB before encoding it with a straight-alpha PNG API.
    }
}
```

Malformed, unsupported, hidden, or resource-limit-rejected images are absent from
`page.images`; they do not turn a successful text extraction into an error. The CLI
implements ready-made TXT, Markdown, and HTML serializers on top of this API.
Across all selected pages, retained images share `max_image_cache_bytes` and
extracted text is bounded by `max_decoded_stream_bytes` from the document's active
`ParseLimits`.

## Inspecting documents

```rust
let doc = PdfDocument::open(bytes)?;       // decrypts RC4/AES (empty password) transparently
let (major, minor) = doc.version();        // e.g. (1, 7)
let n = doc.page_count();
let page = doc.page(i)?;
let (w, h) = (page.width(), page.height()); // MediaBox, points
let visible = page.effective_box();         // CropBox ∩ MediaBox (render rect)
let rot = page.rotate;                      // inherited /Rotate (degrees)
let annots = &page.annots;                  // /Annots object ids (not yet rendered)
let obj = doc.file().resolve(zpdf::ObjectId(4, 0))?;          // a PdfObject
let stream = doc.file().resolve_stream_data(zpdf::ObjectId(7, 0))?; // decoded bytes
```

Encrypted documents with an empty user password open and decrypt transparently
in `PdfDocument::open`. Other protected documents return `PasswordRequired`;
use `open_with_password` to authenticate. Incorrect passwords return
`WrongPassword`, and unsupported encryption returns `UnsupportedEncryption`.

## Writing PDFs

Incremental writer page operations use stable editing indices. Original pages
keep their original indices after deletion or reordering; appended pages receive
new indices. Use `writer.page_indices()` for the current order,
`writer.page_count()` for the surviving count, and `writer.page_index_at(position)`
to translate a current page position. Repeated deletion of a stable index is a
no-op. The read-only `writer.document()` remains the original snapshot. WASM's
`PdfEditor` translates its page arguments from current positions automatically.
`append_pages` and `extract_pages` require distinct source indices; repeated
indices return an error before changing the writer's page tree. Unselected
source pages are never copied: internal links and `/GoTo` actions pointing to
other selected pages are preserved, while links and actions pointing to
excluded pages are pruned without pulling in the target page or its content.
Shared resource dictionaries are copied in full and may retain images used
only by excluded pages.

`extract_pages` preserves the AcroForm branches owning Widgets on selected
pages, including inherited field attributes and default appearance resources.
Widgets belonging only to excluded pages are removed. Document-wide XFA
packets and calculation-order arrays are not copied into an extracted subset.
It also preserves the surviving subset of `/Outlines` bookmarks (items whose
destinations or actions survive the page selection plus their ancestor items
with exact `/Count` values, stripping dead targets and `/SE` structure
references). Children of unreadable headings move up one level. Broken
local actions are skipped in favor of valid successors, and URI actions
retain the document's base address for relative links.

For Unicode form filling and stamps, register suitable TTF/OTF faces with a
`FontProvider` and call `writer.set_font_provider(Arc::new(provider))`.
The output embeds subset fonts and ToUnicode mappings. A memory-only provider
is deterministic; without an explicit provider, native authoring attempts
installed substitutes. Missing coverage returns an error before changing PDF
objects. This scalar text path does not add shaping or bidi layout.
Filling selected fields preserves the stored appearances of untouched widgets,
including their embedded fonts and custom artwork.

The `zpdf-writer` crate (re-exported through the facade) covers three writing
models:

**Creation from scratch** — `DocumentBuilder`:

```rust
use zpdf::DocumentBuilder;

let mut b = DocumentBuilder::new();
let page = b.add_page(612.0, 792.0);
b.add_text(page, "Hello", 72.0, 700.0, "Helvetica", 24.0, (0.0, 0.0, 0.0))?;
let font = b.embed_font(std::fs::read("font.ttf")?)?;   // subset automatically
b.add_text_embedded(page, "Embedded", 72.0, 650.0, font, 14.0, (0.0, 0.0, 0.0))?;
std::fs::write("out.pdf", b.build()?)?;
```

**Incremental updates** — `IncrementalWriter` appends a §7.5.6 update to the
original bytes (annotations with baked `/AP`, form filling via `FormFiller`,
`stamp_page`, `redact_page`, page operations, `set_info`, `sign`, and
`append_document` for full merges). `IncrementalWriter::new_with_password`
updates **encrypted** documents — new objects are encrypted with the
document's existing key.

**Full rewrite** — `rewrite_pdf(&file, &RewriteOptions)` garbage-collects and
re-serializes; options: `compress_uncompressed`, `max_image_dimension`
(box-filter downsampling), and `encrypt` (`EncryptionConfig::aes256` /
`::rc4_128` with `Permissions`). `linearize_pdf(&file)` produces Annex F
"fast web view" output instead.

## Validating and trusting

```rust
// PDF/A conformance (best-effort rule engine)
let report = zpdf::pdfa::validate(doc.file(), zpdf::pdfa::Profile::A2b);
if !report.conforms() {
    for v in &report.violations { println!("[{}] {}", v.rule, v.message); }
}

// Signature certificate chains against your own trust anchors
let anchors = zpdf::trust::parse_trust_anchors(&std::fs::read("roots.pem")?);
for sig in doc.signatures() {
    if let Some(blob) = &sig.cms_blob {
        let status = zpdf::trust::verify_certificate_chain(blob, &anchors, now_unix_secs);
        println!("{}: {}", sig.field_name, status.as_str());
    }
}
```

## Architecture

A 13-crate workspace with a strict one-direction dependency flow. **Render backends
never depend on the parser** — they consume only `zpdf-display-list`.

```
zpdf-core            Shared types: ObjectId, PdfObject, Matrix, Rect, Error, ParseLimits
  ├─ zpdf-parser     Lexer, xref/trailer (+ hybrid /XRefStm, lazy repair),
  │   │              object & stream decoding, filters, RC4/AES decryption
  │   └─ zpdf-document   Catalog, page tree + attribute inheritance, font loading
  │       └─ zpdf-content   Content-stream tokenizer → operator interpreter,
  │                         shading evaluation (zpdf_content::shading)
  ├─ zpdf-font       Type1 / TrueType / CID fonts, CMap, encodings, glyph outlines
  ├─ zpdf-image      JPEG / Flate / CCITT / masks / palettes → RGBA
  ├─ zpdf-color      Device/Indexed/Lab color conversion + the PDF function
  │                  evaluator (zpdf_color::function, types 0/2/3/4)
  ├─ zpdf-display-list   Flat RenderCommand sequence (the backend contract)
  ├─ zpdf-render          RenderBackend trait + PageRenderInfo + dash flattening
  │   ├─ zpdf-render-cpu   tiny-skia backend  → RenderedPage
  │   └─ zpdf-render-wgpu  wgpu backend       → GpuTexture
  ├─ zpdf-cli        Binary: info / dump / render / text / forms / compare / debug-stream
  └─ zpdf            Facade crate (re-exports; feature-gates cpu / gpu)
```

### Design constraints

- **Pure Rust, zero C/C++ dependencies.** `flate2` uses `rust_backend`; `image` uses
  only its `png` feature.
- **`ParseLimits`** (in `zpdf-core`) bounds recursion depth, stream size, image pixels,
  and operator counts at parse time.
- **PDF coordinates** are origin-bottom-left, +Y up. Renderers honor the page
  rect's origin and flip Y: `((x − rect.x0) · scale, (rect.y1 − y) · scale)`,
  where `scale = dpi / 72` — so CropBoxes and nonzero MediaBox origins render
  correctly. Raster dimensions are `ceil(rect_size · scale)`.
- **The `DisplayList` is flat** — no nesting. Clip and blend grouping use Push/Pop pairs.
- File data is shared zero-copy as `Arc<[u8]>`.

## Implementing a custom backend

Implement the `RenderBackend` trait (from `zpdf-render`); the default
`render_display_list` drives it:

```rust
use zpdf_render::{PageRenderInfo, RenderBackend};
use zpdf_display_list::RenderCommand;

pub trait RenderBackend {
    type Target;
    type Error: std::error::Error;

    fn begin_page(&mut self, info: &PageRenderInfo) -> Result<(), Self::Error>;
    fn execute(&mut self, cmd: &RenderCommand) -> Result<(), Self::Error>;
    fn end_page(&mut self) -> Result<Self::Target, Self::Error>;
    // provided: render_display_list(dl, scale) = begin_page → execute* → end_page
}
```

`RenderCommand` variants: `FillPath`, `StrokePath`, `DrawGlyphRun`, `DrawImage`,
`PushClip`/`PopClip`, `PushBlendGroup`/`PopBlendGroup`. The CPU and GPU backends are the
reference implementations; the GPU backend reproduces the CPU's pixels within <1%.

## Error handling

All fallible APIs return `zpdf::Result<T>` (alias for `Result<T, zpdf::Error>`).
`zpdf::Error` is a `thiserror` enum (`Io`, `StreamDecode`, `TypeMismatch`, `MissingKey`,
…). Rendering backends define their own error types (`CpuRenderError`,
`WgpuRenderError`) returned from `render_display_list`.
