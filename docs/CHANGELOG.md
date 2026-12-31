# Changelog

## Unreleased

### Writer (`zpdf-writer`)

- **Preserve and prune `/Outlines` bookmarks in `extract_pages` (#272):**
  - Retain outline items whose destinations or actions target selected pages (plus external actions and surviving promoted `/Next` chains) along with their ancestor items so extracted subsets keep navigable bookmark hierarchies.
  - Promote valid children of unreadable headings and surviving actions after missing local destinations. Preserve the catalog URI base for relative links.
  - Strip excluded or unresolvable `/Dest` and `/A` entries on kept ancestor headings, drop `/SE` structure-element references, normalize named destinations to explicit destinations, and rebuild `/First`, `/Last`, `/Prev`, `/Next`, `/Parent`, and open/closed `/Count` per ISO 32000-1 §12.3.3 with bounded cycle-safe traversal.

## 0.26.0 — Production writer export parity, iOS/platform font fallback, CLI/viewer safety, and fuzz hardening

Released 2026-12-30.

### Parser & Security (`zpdf-parser`)

- **Harden JBIG2 generic/refinement decoding against tiny-payload CPU DoS timeouts (#268):**
  - Bound scalar (non-MPS-run) `MqDecoder::decode()` calls by the reachable MQ
    codestream length up to the first marker (`0xFF` followed by `> 0x8F`) and
    cap synthetic post-EOF `0xFF00` byte-ins, while keeping O(1) uniform MPS
    fast runs free so sparse 300-dpi pages still decode within milliseconds.
  - Validate adaptive template (AT) pixel causality per ITU-T T.88 §6.2.5.4 and
    §6.3.5.4 for standard generic region templates, arithmetic symbol
    dictionaries, and refinement template-0 coding pixels (`GRATX1`/`GRATY1`).
  - Accelerate generic refinement decoding (`decode_refinement`) with O(1)
    out-of-bounds row skips, 64-pixel word-level bitwise TPGRON masks,
    word-level uniform MPS fast runs, and clipped word-level page-reference
    extraction (plus borrowing referred intermediate regions without cloning);
    extend generic region uniform MPS fast runs to row tails and causal custom
    AT white-row streaks, and guard Huffman text regions against truncated
    `num_instances` EOF spins.

### Performance

- **GPU rendering (`zpdf-render-wgpu`, #245):**
  - Cache interpreted Type 3 glyph programs per page by `(font_id, glyph_id)`
    with the same 256K-command and 64 MiB decoded-image caps as
    `zpdf-render-cpu`, skipping placement-dependent (`type3_used_dest_bounds`)
    and partial results while continuing to debit the stored operator cost
    against the page-wide Type 3 work budget on every replay.
  - Test glyph-atlas shelf fit before rasterizing coverage masks, commit shelf
    state only on successful allocation so oversized glyphs do not close an
    open shelf for smaller glyphs, and negatively cache rejected `GlyphKey`s
    per page to skip repeat rasterization attempts.

### CLI (`zpdf-cli`)

- **Atomic file writes, file-identity same-file checks, and derived-output overwrite protection (#244):**
  - Route every file-writing subcommand (`render`, `convert`, `split`, `optimize`, `merge`, `fill`, `annotate`, `redact`, `sign`, `pages`, `set-meta`, `stamp`, `tag`, `compare --out`, `export-pptx`, `export-svg`) through a shared atomic temp-file writer (`create_new`, `BufWriter`, `flush`, `sync_all`, permission preservation, atomic rename/publish, and drop cleanup) so write failures never truncate or destroy an existing file.
  - Replace string-based `output == input` checks with a real file-identity check comparing `fs::canonicalize` (resolving `.`/`..`, symlinks, and case-insensitive paths) and, on Unix, `(dev, ino)` (catching hard links), enforced across all commands including `render` and inside `write_output`.
  - Refuse to overwrite existing files at derived output paths (`split`, `convert` text/markdown/HTML and rich `*_assets/page-*.png`, `export-pptx`, `export-svg`, and `render` default `output.png`) unless `--force` is passed.
- **Graceful broken-pipe handling (`zpdf-cli`, #244):**
  - Write stdout results through a locked, buffered stdout writer that propagates `io::Error` and exits cleanly (`0`) on `ErrorKind::BrokenPipe` instead of panicking (exit `101`).
  - Send progress/status lines (including per-file progress in `split` and `export-svg`) to stderr ignoring broken-pipe errors so closing stdout never aborts multi-file writes partway through.

### Export (`zpdf-svg-export`)

- Fix a panic in `display_list_to_svg` when a display list ends with an unclosed
  non-isolated `PushBlendGroup` and the SVG filter path is refused (for example
  on pages above 16M sq pt or with an exhausted filter budget). (#246)

### WebAssembly (`zpdf-wasm`)

- Clear the demo viewer's canvas, page label, and text sidebar before rendering
  a new document or page, and catch errors from `render_page`, `page_text`, and
  `page_svg` to report them via `#status` instead of leaving stale output or
  unhandled rejections. (#248)
- Avoid an extra `.to_vec()` copy of input bytes in `PdfEditor::merge` and
  `PdfEditor::register_font` by passing slices directly to `PdfFile::parse` and
  `FontProvider::register` (`impl Into<Arc<[u8]>>`). (#248)

### Viewer and writer (`zpdf-viewer-gpui`, `zpdf-writer`)

- **Save conflict protection and annotation deletion error reporting (#247):**
  - `LoadedDocument` now keeps the loaded PDF bytes (`Arc<[u8]>`) alongside a
    file snapshot (length, SHA-256 digest, and Unix device/inode identity). All
    viewer save paths (buffered annotation edits, ink annotations, and stamps)
    build incremental updates from the loaded bytes via
    `IncrementalWriter::from_shared` and verify the destination file on disk
    immediately before committing the atomic replacement, refusing with
    `File changed on disk; reload before saving` when the file changed instead
    of applying stale object IDs or overwriting external writes.
  - `reload_document` now clears pending `edit_buffer` operations (and in-progress
    ink strokes) whenever the reloaded document's content digest differs from
    the previous version, preventing stale edits from carrying across reloads
    such as stamps.
  - `IncrementalWriter::delete_annotation` now returns
    `zpdf_core::Error::ObjectNotFound` when the page has no `/Annots` array or
    the target annotation ID is not present, instead of silently succeeding.
- **Single-canvas GPUI ink overlay with stroke path caching and per-page cap (#247):**
  - Replaced per-point `div` rendering in `zpdf-viewer-gpui` ink mode with a
    single GPUI `canvas` element using `PathBuilder` and `window.paint_path`.
  - Cached tessellated paths for each finished stroke (and completed chunks of
    the active stroke), rebuilding cleanly on zoom/origin changes so mouse drag
    updates only the active tail.
  - Added a per-page total ink points cap (`MAX_INK_POINTS_PER_PAGE`) alongside
    `MAX_INK_POINTS_PER_STROKE`.

### Reader, fonts, and document (`zpdf-font`, `zpdf-document`, `zpdf-content`, `zpdf-core`, `zpdf`)

- **Harden `safe_ttf` against remaining `ttf-parser 0.25.1` `u32::MAX` overflow panics in CFF1/CFF2, `ItemVariationStore`, and AAT tables (`zpdf-font`, #269):**
  - Align `safe_ttf`'s CFF1/CFF2 DICT scanner with `ttf-parser`'s `DictionaryParser`
    (handling reserved one-byte operators `22..=27`, `31`, and `255`, BCD real
    operands `30`, CFF2's 513-operand stack, bounded `CffIndexSlice::entry`
    slicing, and every Private DICT / Local Subrs offset so both first-wins and
    last-wins callers are guarded), fixing the `fuzz (font)` panic on malformed
    raw CFF1 streams (`crash-3eb932ac05ef6a0713c9a478b6e169f2cb3ab3be`).
  - Pre-validate `ItemVariationStore` (`region_list_offset` and
    `ItemVariationData` `parse_delta` `u16`/advance bounds) across all six
    callers (`GDEF` v1.3, `HVAR`, `VVAR`, `MVAR`, `COLR` v1, and `CFF2`, plus
    `unicode_lookup`'s `Face::from_raw_tables` `HVAR` path), `COLR` v1
    `DeltaSetIndexMap`, and AAT `kern` / `kerx` / `morx` tables.

- **iOS system font discovery, platform font lookup hook, and non-embedded
  missing-outline diagnostics (#256):**
  - Added Apple mobile (`ios`, `tvos`, `watchos`, `visionos`) system font
    directory discovery (`/System/Library/Fonts/Core`, `CoreAddition`, `CoreUI`,
    `AppFonts`, `Supplemental`, `Cache`, `/System/Library/Fonts`,
    `/Library/Fonts`, and `$HOME/Library/Fonts`) in `zpdf-font` instead of
    falling through to Linux `/usr/share/fonts`, and added Apple system fallback
    families (`PingFangSC`, `PingFangTC`, `HiraginoSans`, `AppleSDGothicNeo`,
    `Menlo`, `HelveticaNeue`).
  - Added `FontProvider::with_platform_resolver` (`PlatformFontResolver`,
    `SubstituteHints`, `SystemFontMatch` re-exported from `zpdf`) so hosts can
    plug in on-demand platform font lookup (such as CoreText on iOS) without
    introducing C/Objective-C dependencies.
  - Added `ProcessingDiagnostics::non_embedded_missing_outlines` so visible
    glyph runs for non-embedded fonts that lack renderable outlines are reported
    explicitly (without false positives on `Tr 3` invisible text or whitespace
    and without failing `is_complete()` in environments lacking optional system
    fonts).
- **Complete Adobe ZapfDingbats Glyph List (ZDGL) Unicode mapping (#256):**
  - Added all 201 official Adobe ZapfDingbats glyph-name-to-Unicode mappings
    (`a1`..`a206`) scoped to ZapfDingbats fonts (and bundled Standard-14
    ZapfDingbats CFF wrapping) while preserving explicit `/ToUnicode` at highest
    priority and avoiding collisions with custom `a<N>` glyph names in
    non-ZapfDingbats fonts.
- **`/Pages` tree recovery diagnostics (#256):**
  - Added `PageTreeDiagnostics` and `PdfDocument::page_tree_diagnostics()`
    reporting `declared_count`, `recovered_count`, `skipped_page_nodes`,
    `used_fallback_scan`, `truncated_at_limit`, and `has_issues()` when `/Pages`
    recovery skips missing, corrupt, cyclic, or over-deep nodes.
- **Bounded breadth-first outline traversal (`PdfDocument::outline_with_limits`,
  #256):**
  - Added `OutlineLimits` (`max_depth`, `max_items`, `max_siblings`) and
    `PdfDocument::outline_with_limits(limits)` backed by iterative breadth-first
    traversal so a bloated subtree under an earlier bookmark cannot exhaust the
    item budget before later top-level bookmarks are collected.
- **Pre-validate untrusted TTC/SFNT/CFF font headers before `ttf-parser` (`zpdf-font`, `zpdf-writer`, #267):**
  - Added pure-Rust pre-validation wrappers (`validate_sfnt_or_ttc_header`,
    `fonts_in_collection_safe`, `parse_raw_face_safe`, `parse_ttf_face_safe`,
    `parse_cff_table_safe`) in `zpdf-font` and routed all `ttf-parser` face and
    CFF parsing call sites in `zpdf-font` and `zpdf-writer` through them.
  - Prevents `ttf-parser 0.25.1`'s `Stream::read_bytes`
    `offset + len <= u32::MAX` assertion panic (and 32-bit `usize` wrap on
    `wasm32`) on malformed TrueType Collection (`"ttcf"`) headers with huge
    `numFonts` as well as overflowing `u32` counts/offsets in `sbix`, `COLR` v1,
    `GSUB`/`GPOS` `FeatureVariations`, `cmap` formats 10/12/13/14, and CFF1/CFF2
    INDEX structures (caught by `fuzz (font)`).

### CI, fuzzing, benchmarks, and tooling

- **Harden fuzz harness, perf gate, benchmark parity, baseline comparison, and
  macOS differential harness (#243):**
  - `fuzz/`: panic instead of silently breaking on no-progress or over-budget
    livelocks in `lexer` and `content_tokenizer`; replace the `/JPXDecode`
    no-op in `filters` with multi-stage `/Filter` chains, `/JBIG2Globals`,
    varied CCITT `/Columns`, and tight `ParseLimits` via
    `decode_stream_with_limits`; add seven new fuzz targets (`image` incl.
    JPX, `interpret_page`, `cmap`, `font`, `function`, `signature`, `rewrite`);
    extend `.github/workflows/fuzz.yml` path triggers, matrix, and lower
    `-timeout` to `10`s.
  - `zpdf-benches` (`perf_gate.rs`) & GitHub Actions: time parse + interpret +
    render together, disable the 8s render cutoff (`.with_render_budget(None)`),
    assert `!renderer.is_over_budget()` and `stats.diagnostics.is_complete()`,
    run each fixture inside a `recv_timeout` worker thread, and add explicit
    `timeout-minutes` to every job in `ci.yml`, `fuzz.yml`, `publish.yml`, and
    `release.yml`.
  - `zpdf` (`PageInterpretOptions::for_cpu_raster`), `zpdf-cli`, `zpdf-wasm`,
    and `zpdf-benches`: share one CPU rasterization option helper and route
    `zpdf-benches::pipeline` through `zpdf::interpret_page` so stage benchmarks
    apply image downscaling, shared fonts, and `/UserUnit` identically to the
    CLI.
  - `zpdf-benches` (`baseline` CLI): honour `CARGO_TARGET_DIR`, reject invalid
    `--threshold` values, detect stale estimates older than `--since` or the
    newest bench binary mtime, record `dirty_tree` in baseline metadata, and
    exit non-zero on missing baseline cases unless `--allow-missing` is passed.
  - `tools/diff-hayro/run_corpus.py`: catch `subprocess.TimeoutExpired` in
    `_darwin_rss_kib`, sample every 250 ms instead of 50 ms, and tolerate
    transient failed RSS samples before failing with
    `OSError("memory monitor unavailable: ...")` so slow `ps` on macOS never
    masquerades as a renderer timeout.

### Writer (`zpdf-writer`, `zpdf-core`)

- **Selective page extraction and merge isolation (`zpdf-writer`, #251):**
  - Prevent copying unselected pages during selective extraction/merge, prune
    links and navigation actions targeting excluded pages with cycle-guarded
    action promotion, and roll back failed appends before committing the page
    tree.
- **Audit performance fixes (`zpdf-writer`, #249):**
  - Buffer `IncrementalWriter::write` through a byte-counting `BufWriter`
    (reading `stream_position()` once instead of flushing per object) and emit
    contiguous ordinary byte runs in `serialize_name` and literal string
    serialization as single slices, eliminating per-byte `write()` syscalls.
  - Stop `linearize_pdf`'s first-page reachability walk at other page object
    IDs (`page_ids[1..]`) so links from page 1 keep their annotations in the
    first-page section without pulling linked target pages and the rest of the
    document into `/E`.
  - Borrow `&ImageData` and use `Cow<'_, [u8]>` stream payloads in
    `DocumentBuilder::build` so raw pixel buffers and JPEG streams are no
    longer cloned during PDF serialization.
- **Production export parity improvements (`zpdf-writer`, #255):**
  - **Spec-compliant `/Resources` on resource-less pages:** `DocumentBuilder`
    now always emits `/Resources << >>` on every page dictionary (ISO 32000-1
    §7.7.3.3 Table 30), including blank and opaque path-only pages.
  - **Image XObject deduplication and shared handles:** Added reusable
    `ImageHandle`, `DocumentBuilder::embed_image`,
    `DocumentBuilder::embed_image_with_options`,
    `DocumentBuilder::add_image_handle`, and
    `DocumentBuilder::add_tagged_image_handle`, plus content-hash + equality
    deduplication across both `add_image` and `embed_image` so repeated images
    (within a page or across pages) share a single image XObject (and single
    `/SMask` for RGBA) without cloning pixel buffers.
  - **Image fidelity options (`/Interpolate`, `/ICCBased`, 16-bit images):**
    Added `ImageOptions` (`interpolate: bool`, `icc_profile: Option<Vec<u8>>`),
    `add_image_with_options`, `add_tagged_image_with_options`,
    `ImageData::Rgb16`, `ImageData::Rgba16`, `ImageData::from_rgb16_be`,
    `ImageData::from_rgba16_be`, and 4-component CMYK JPEG support. Opt-in
    `/Interpolate true` applies to both the main image and `/SMask`; ICC
    profiles are validated against header signature and channel count (`N` =
    1/3/4), deduplicated across images, and emitted as
    `/ColorSpace [/ICCBased ...]`; 16-bit images emit `/BitsPerComponent 16`
    big-endian streams (with 16-bit `/DeviceGray` `/SMask` for `Rgba16`).
  - **Image placement input validation:** `add_image`, `add_image_handle`,
    `add_image_with_options`, and their tagged variants now reject non-finite
    coordinates or non-positive `width`/`height` without mutating builder state.
  - **Large CJK CFF1 subsetting budget:** Raised the default CFF1 dense
    subsetting preflight budget from 1 MiB to 8 MiB
    (`DEFAULT_CFF_SUBSET_BUDGET`), scaled the metadata/FDSelect scan budget
    with it, and exposed `DocumentBuilder::set_cff_subset_budget`,
    `with_cff_subset_budget`, and `cff_subset_budget`.
  - **Granular optional Cargo features:** Split `zpdf-writer` into opt-in
    `rewrite`, `encrypt`, `sign`, and `timestamp` features (with
    `default = ["rewrite", "encrypt", "sign"]` preserving 100% backward
    compatibility) and moved `StructRole`, `escape_text`, and
    `unicode_to_winansi` into `zpdf-core` (re-exported by `zpdf-document` and
    `zpdf-writer`). Pure `DocumentBuilder` consumers using
    `default-features = false` drop signing, encryption, parser, document,
    content, and JPEG2000 transitive dependencies.

### Dependencies

- Upgrade `quick-xml` (`0.42` → `0.43`, `zpdf-pptx-export`) and pin
  `wasm-bindgen` (`=0.2.130` → `=0.2.131`, `zpdf-wasm`), rebuilding the shipped
  browser WASM package and bindings (#270, superseding #252 and #254).
- Fix `clippy::unnecessary_lazy_evaluations` in `zpdf-document` for Rust 1.101
  compatibility (#266).

## 0.25.0 — Bundled Standard-14 outlines, nearest-neighbour magnification, CFF/CFF2 subsetting, and shaped BiDi authoring

Released 2026-12-20.

### Compatibility

- **Breaking (`zpdf-display-list`, pre-1.0):** `ImageDraw` and
  `InlineImageDraw` add a public `interpolate: bool` field carrying the PDF
  image dictionary's `/Interpolate` (or inline `/I`) flag (default `false` per
  ISO 32000-1 Table 89). Exhaustive struct literals must initialize
  `interpolate`. (#168)

### Rendering

- **Nearest-neighbour image magnification and fractional box filter below 1×
  (#168):**
  - Carry the PDF `/Interpolate` (and inline `/I`) flag through
    `zpdf-content`, `zpdf-display-list`, `zpdf-render-cpu`, `zpdf-render-wgpu`,
    and `zpdf-svg-export` (synthesized shading rasters stay interpolated).
  - Magnified images without `/Interpolate true` now use nearest-neighbour
    sampling across CPU (`FilterQuality::Nearest`), GPU (`FilterMode::Nearest`
    magnification sampler), and SVG (`style="image-rendering:pixelated"`),
    keeping QR codes, barcodes, and pixel art crisp while `/Interpolate true`
    continues to sample bilinearly.
  - Upgraded `zpdf-image`'s box pre-downscaler (`box_filter_size`,
    `box_downscale_rgba`, and streaming `decode_scan_at_footprint`) to exact
    fractional area-averaging and lowered its activation threshold from `< 0.5×`
    to `< 1.0×` so thin strokes in sub-unit downscales remain continuous.

### Writer and document (`zpdf-writer`, `zpdf-document`)

- Add opt-in 0-page empty document support to `DocumentBuilder` via
  `set_allow_empty(bool)`, `with_allow_empty(bool)`, and `allow_empty()`
  (emits a valid `/Catalog`, `/Pages << /Type /Pages /Kids [] /Count 0 >>`,
  optional `/Info`/`/Lang`, xref, and trailer per ISO 32000-1 §7.7.3.2, while
  preserving `build()`'s default `InvalidInput` rejection when no pages were
  added), and update `zpdf-document` to open well-formed explicit 0-page
  `/Pages` trees with `page_count() == 0` while still rejecting broken or
  dangling empty trees. (#203)
  - Only page dictionaries in the live cross-reference table count as
    orphan pages for an explicit empty tree. Object-like text in metadata
    leaves the page count unchanged.
  - The WASM demo clears the previous page on opening an empty PDF, and
    `export-pptx --all` reports an empty selection without writing a file.

- **True CFF and CFF2 font subsetting (`zpdf-writer`, #185):**
  - Integrated the pure-Rust `subsetter` crate (`0.2`) for OpenType CFF 1.0 and
    CFF2 fonts in `DocumentBuilder::embed_composite_font*`.
  - Identity-encoded CFF 1.0 fonts are now truly subset and densely remapped
    into compact `Adobe-Identity-0` CID-keyed CFF subsets (dropping unused
    charstrings, subroutines, and index entries while keeping output
    byte-deterministic). Predefined-CMap fonts and CFF1 subsets that exceed
    the 1 MiB expansion budget retain their CID charset via sparse subsetting.
  - OpenType CFF2 variable fonts are now recognized as CFF-flavored,
    instantiated at default coordinates and densely subset via `subsetter` into
    compact `CIDFontType2` / `/FontFile2` streams, and round-trip cleanly
    through rendering and `/ToUnicode` text extraction. For predefined CMaps,
    the writer reports a conversion failure if it cannot preserve the CID
    mapping. Fonts with both CFF tables use CFF1.

- **OpenType text shaping and Unicode BiDi layout (`zpdf-writer`, #184):**
  - Added pure-Rust `rustybuzz` (`0.20`), `unicode-bidi` (`0.3`) and `unicode-script` (`0.5`)
    dependencies and the additive `DocumentBuilder::add_shaped_text_with_fonts`
    API (with `ShapedTextOptions` and `TextDirection::{Auto, Ltr, Rtl}`),
    preserving `DocumentBuilder::add_text_with_fonts` unchanged for scalar
    layout compatibility.
  - Performs Unicode BiDi (UAX #9) visual run reordering, provider-based
    font and script selection with logical joining context across font
    boundaries, and OpenType GSUB/GPOS shaping (kerning via `TJ`,
    vertical mark offsets via `Tm`, ligatures, and Arabic/Hebrew/Indic/Thai
    shaping).
  - Emits cluster-level `/ToUnicode` mappings (mapping multi-character
    ligatures like `fi` or Arabic lam-alef back to all source Unicode scalars)
    and retains shaped GSUB glyph IDs during TrueType subsetting. Preserves
    joiners and disambiguates clusters sharing a glyph with `/ActualText`.
    Horizontal positioning carries rounding errors into the next adjustment.

### Fonts & WebAssembly

- **Optional bundled Standard-14 font outlines for WASM and font-less hosts
  (#158):**
  - Added the opt-in `embed-standard-14-fonts` Cargo feature to `zpdf-font`,
    `zpdf-document`, and `zpdf` (enabled by default in `zpdf-wasm`), bundling
    the 14 compact Foxit/PDFium Standard-14 CFF outlines (~265 KiB, BSD-3-Clause
    license, `crates/zpdf-font/data/standard14/LICENSE_FOXIT`) for Helvetica,
    Times, Courier, Symbol, and ZapfDingbats (including PostScript aliases such
    as `ArialMT`, `TimesNewRomanPSMT`, and `CourierNewPSMT`).
  - Added `LoadedFont::new_standard_bundled` and
    `FontProvider::with_bundled_standard_14(bool)` /
    `FontProvider::uses_bundled_standard_14()`. System and explicitly registered
    application fonts still take priority; `FontProvider::memory_only()` stays
    strictly empty unless `.with_bundled_standard_14(true)` is enabled.
  - Bundled faces resolve Unicode glyph aliases in `/Differences` and leave
    missing glyphs available for provider fallback. Their native CFF advances
    let the renderer scale outlines to the PDF's explicit `/Widths`.
  - Non-embedded Standard-14 text now renders out of the box in `zpdf-wasm`
    without calling `register_font`.

### Dependencies

- Upgrade `hayro-jpeg2000` (`0.5.0` → `0.6.0`), `wgpu` (`30` → `31`),
  `hayro-jbig2` (`0.4` → `0.5`, test-only), and `resvg` (`0.50` → `0.51`,
  test-only), migrating call sites and rebuilding the browser WASM package.
  (#206, #207, #208, #209)

## 0.24.0 — Native gradients, full shading & transfer support, non-uniform strokes, and CPU/JBIG2/WASM speedups

Released 2026-12-20.

### Compatibility

- **Breaking (`zpdf-display-list`, pre-1.0):** exhaustive
  `zpdf_display_list::PositionedGlyph` struct literals must add `x_scale: 1.0`
  or use `..PositionedGlyph::default()`. `Default` initializes `x_scale` to
  `1.0`, and `PositionedGlyph::effective_x_scale()` normalizes
  non-positive/non-finite values to `1.0`. Struct size changes from 20 to 24
  bytes. (#159)
- **Breaking (`zpdf-display-list`, pre-1.0):** `StrokeStyle` adds a public
  `transform: Option<[f32; 4]>` field (defaulting to `None` in
  `StrokeStyle::default()`) to carry the normalized 2×2 linear part of a
  non-uniform stroking CTM (`StrokeStyle::from_ctm_linear`,
  `StrokeStyle::linear_transform`, `StrokeStyle::page_space_width_bound`,
  `StrokeStyle::transformed`). Exhaustive struct literals must add
  `transform: None` or `..Default::default()`. (#165)
- **Breaking (`zpdf-display-list`, `zpdf-content`, `zpdf-pptx-export`, pre-1.0):**
  `zpdf_display_list::Paint` adds `Paint::Gradient(Arc<GradientPaint>)`,
  `zpdf_content::shading::ShadingDef` adds
  `gradient: Option<Arc<GradientPaint>>` for shared, prepared sRGB stops and
  geometry, and `zpdf_pptx_export::SlideElement` adds the `GradientFill`
  wrapper variant. (#164)
- **Breaking (`zpdf-content`, pre-1.0):** exhaustive matches on
  `zpdf_content::shading::ShadingKind` must handle the new `Function` variant
  for Type 1 shadings. (#161)
- **Breaking (`zpdf-content`, pre-1.0):** `shading::ShadingDef` adds
  `background: Option<[f32; 3]>` and `shading::ShadingKind::Mesh` adds
  `parametric: Option<MeshParametricEval>`. Replace `MeshVertex { rgb, .. }`
  with `MeshVertex { color: MeshColor::Rgb(rgb), .. }` for Gouraud colours
  or use `MeshColor::Parameter(t)` for a decoded `f64` input. (#162)
- **Breaking (`zpdf-pptx-export`, pre-1.0):** constructors of
  `zpdf_pptx_export::SlideElement::TextBox` must set `fit_to_ink: false` for
  ordinary auto-fitting text. Exhaustive patterns must include the new field or
  use `..`. (#159)
- **Additive APIs (non-breaking):**
  - `zpdf::PageInterpretOptions` (`#[non_exhaustive]`) adds
    `shading_scale: Option<f32>` (#163) and `mask_upsample_scale: Option<f32>`
    (#170), paired with `ContentInterpreter::with_shading_scale` and
    `ContentInterpreter::with_mask_upsample_scale`.
  - `zpdf_image::decode_image_xobject_resolved_with_limits_and_target_resolution`
    accepts an optional `(u32, u32)` device-pixel target resolution hint for
    `JPXDecode` wavelet level skipping without changing existing decode
    signatures; `decode_image_xobject_for_draw` also reports native dimensions
    and `FootprintScan::is_reduced()` indicates whether decoding used fewer
    samples. (#169)
  - `zpdf_image` adds `apply_smask_image_with_max_size`,
    `apply_smask_image_with_matte_and_max_size`,
    `apply_stencil_mask_with_limits_and_max_size`, and `MaskUpsampleCap` while
    preserving existing mask helper signatures. (#170)
  - `zpdf_render_cpu::CpuRenderer` adds `with_aliasing_threshold(Option<u8>)`
    and `aliasing_threshold()`. (#182)
  - `zpdf_writer` adds `DocumentMetadata` and `DocumentBuilder` `/Info`
    metadata accessors/setters. (#202)

### Content, shading, and graphics state (`zpdf-content`, `zpdf-document`, `zpdf-color`, `zpdf`, `zpdf-cli`, `zpdf-wasm`)

- Support function-based (Type 1) shadings per ISO 32000-1 §8.7.4.5.2 (both
  via `sh` and `PatternType 2` shading patterns, as well as Type 3 glyph
  streams). Samples 2-input PDF functions (single n-output function or array of
  n 1-output functions) over `/Domain` mapped through `/Matrix` and the active
  CTM/pattern matrix into the shading raster. Outside `/Domain`, shading
  patterns use their optional `/Background` and direct `sh` leaves the page
  unchanged. The foreground uses its own sample grid within the configured
  image pixel and function evaluation limits. Pattern strokes use stroking
  opacity. Type 3 glyphs retain stream-backed tint transforms, including
  stitching functions, for standalone replay. Separation and
  DeviceN spaces with only `/None` colorants produce no marks. (#161)
  - Count cached tint tables against the page content budget, keep patterned
    text visible with a solid fill when the raster cannot be stored, and resolve
    indirect numeric arrays in sampled and calculator functions. (#217, #234)
- Interpolate the scalar `/Function` parameter `t` across mesh shadings
  (Types 4–7) and evaluate `/Function` per rasterized pixel (with a per-row
  cache) instead of pre-resolving vertex RGBs, preserving intermediate colours
  for stitching and non-linear functions per ISO 32000-1 §8.7.4.5.5–§8.7.4.5.8.
  Scale expensive meshes to fit the evaluation budget. (#162)
- Honour shading dictionary `/Background` when painted as a `PatternType 2`
  shading pattern (while keeping `sh` unaffected per ISO 32000-1 Table 78 Note
  1). For Types 2–7, apply `/BBox` as an antialiased vector clip to the
  shading layer, leaving the background visible outside the box. Apply the
  outer shape coverage and fill or stroke opacity once to the composed
  pattern. (#162)
- Size shading rasters (`sh` and `PatternType 2` shading patterns, ISO 32000-1
  §8.7.4) from the target render scale via `ContentInterpreter::with_shading_scale`
  and `PageInterpretOptions::shading_scale`, wired through `zpdf-cli`, `zpdf-wasm`,
  and `zpdf-benches`. (#163)
  - Replaces the hardcoded 768 px long-side cap with device-pixel resolution
    capped by the configured raster pixel budget (`max_page_pixels`,
    `max_image_pixels`, and `MAX_RASTER_PIXELS`), the remaining image cache
    capacity, and an 8192 px per-side ceiling. With enough capacity, hard
    colour stops at 300 DPI span at most 1 device pixel and thumbnail shadings
    shrink to their device footprint.
  - Intersects shading raster regions with the visible clip/page box and
    `ShadingDef::finite_geometry_bounds()` (meshes and non-extended radial
    shadings) so small meshes no longer rasterize across the full clip or page.
  - Aligns page shadings to the output pixel grid even under fractional
    clips. Tiling patterns sample in cell coordinates, so translating the
    pattern preserves its detail. Without a target scale, finite crops
    retain the original sampling grid.
  - Handles triangle fans in tiny thumbnails and fills shared edges
    without gaps even when adjacent triangles have different winding.
  - Narrows scanlines for thin diagonal triangles, checks the page deadline
    during rasterization and reduces mesh resolution when needed to fit
    the fixed scan budget. The separate overlap limit still applies on all
    targets including WebAssembly.
- Apply ExtGState `/TR` and `/TR2` transfer functions (ISO 32000-1 §10.5,
  Table 58) at paint time to solid fills/strokes, text, shadings, tiling
  patterns, and images. (#167)
  - Supports `/Identity`, `/Default` (on `/TR2`, which takes precedence over
    `/TR` when both are present), single 1-in functions, and 4-element
    per-channel function arrays. Indirect graphics states and inline entries
    referencing a transfer function reuse 256-entry RGB lookup tables within
    the page content cache budget. Page diagnostics identify function streams
    that failed to decode or exceeded the configured limit.
  - Preserves premultiplied alpha invariants on transparent pixels, keeps
    overprint colorants and output intents unchanged, and reuses image sources
    and Type 3 bitmaps only with matching transfers. Type 3 text replacement
    checks the final painted color.
  - Changing the page transfer reuses the same soft mask while colored tiling
    patterns keep separate cells for different transfers.
- Parse integers and reals directly from bytes in
  `ContentTokenizer::read_number` without UTF-8 conversion or `str::parse`
  (accumulating `i64` directly with `f64` overflow fallback, using an exact
  0-ULP IEEE-754 `f64` fast path for up to 15 significant digits and 22
  fractional digits, and preserving lenient mid-number minus handling). (#176)
- Validate candidate `EI` terminators for filtered inline images in
  `ContentTokenizer::scan_for_ei` with a bounded content-operator and
  non-ASCII binary look-ahead so payloads containing ` EI ` no longer truncate
  the inline image prematurely. When the outermost filter is ASCIIHex or
  ASCII85, honor its end marker followed by `EI` even if the next operator
  is unknown. Keep intervening `EI` tokens inside long literal strings
  from hiding subsequent text and images. Limit token and binary probes to
  4 KiB and 64 KiB, respectively. Preserve enclosing `BX`/`EX` sections and
  avoid parsing another image while checking a candidate. (#178)
- Move hot per-operator, per-image, per-font, and per-page indirect object
  lookups from `PdfFile::resolve` to `PdfFile::resolve_shared` to avoid
  deep-cloning cached dictionaries, arrays, and streams (including ICC profile
  streams, soft-mask `/G` groups, annotation `/AP` streams, pattern streams,
  marked-content `/Properties` and `/OC` dicts, page `/Contents` and
  `/Resources` subdictionaries, and font/encoding descriptors). (#177)

### Rendering and export (`zpdf-display-list`, `zpdf-render-cpu`, `zpdf-render-wgpu`, `zpdf-svg-export`, `zpdf-pptx-export`, `zpdf-cli`)

- Represent eligible axial (Type 2) and nested/concentric radial (Type 3)
  shadings as native `Paint::Gradient(Arc<GradientPaint>)` commands instead of
  per-pixel CPU-evaluated shading rasters when `/Extend` covers the painted
  region (honoring stitching breakpoints, discontinuities, and 0.01 per-channel
  sRGB stop tolerance modeled after `hayro-interpret`'s `gradient.rs`, while
  falling back to DPI-aware rasterization for exposed non-extended regions,
  non-nested radial cones, Type 1, mesh shadings and active transfer
  functions that must be applied after interpolation). (#164)
  - `zpdf-color`: add `PdfFunction::stitching_bounds()`.
  - `zpdf-render-cpu`: render via `tiny_skia::LinearGradient` and two-circle
    `tiny_skia::RadialGradient`.
  - `zpdf-render-wgpu`: support `Paint::Gradient` fills and strokes without
    parser dependencies.
  - `zpdf-svg-export`: emit deduplicated native `<linearGradient>` /
    `<radialGradient>` elements in `<defs>` (matching CPU via `resvg`).
  - `zpdf-pptx-export`: emit native editable DrawingML `<a:gradFill>` for
    linear gradients on shapes (preserving arbitrary affine transforms) and
    flatten radial/stroke/clipped gradients cleanly.
- Preserve directional stroke widths, caps, joins, and dash lengths under
  non-uniform (anisotropic or sheared) CTMs per ISO 32000-1 §8.4.3.2 /
  §8.4.3.6 / §8.5.3.2 instead of collapsing the CTM to an averaged scalar.
  `ContentInterpreter::stroke_style` attaches the normalized 2×2 linear CTM on
  `StrokeStyle::transform` for non-uniform transforms (leaving uniform
  similarity CTMs as `None`), and CPU, wgpu, SVG (matrix-transformed stroke
  with `vector-effect` off and page-space clips/tiling masks preserved), and
  PPTX (editable freeform geometry for standalone solid strokes, raster
  fallback for clipped or composited artwork) backends expand strokes and dashes in
  pre-transform user space before mapping to device space. (#165)
- Elide associative `Normal` transparency groups and bound retained offscreen
  blend surfaces to their device-space content extent in `CpuRenderer`
  (`render_display_list`, soft-mask rasterization, and tiling cell rendering).
  (#204)
  - Draw eligible full-opacity isolated `Normal` groups directly on the
    target when they contribute at most one paint or composite. Retain
    intermediate surfaces for repeated paints to preserve 8-bit rounding.
  - Composite pixel-aligned solid rectangles from one premultiplied pixel
    and reuse the source bytes of unfiltered image copies. Keep rounding for
    fractional coverage, nested opacity and backdrop interpolation. Soft masks
    with a transfer function preserve rounding throughout their contents.
  - Skip fully clipped groups and crop retained surfaces when the clip and
    scratch budgets allow. Account for transformed pen widths and retain
    the parent window for viewport-dependent dashes, transformed stroke
    clips and Type 3 glyph programs with unknown clip requirements.
    Keep a common parent window for repeated
    soft masks and share coverage when the remaining nesting limit can fit
    the entire mask, including backdrop-independent tiling cells. Round
    clipped crops up to reusable sizes. Index cleared clip masks by size
    so banded rendering can reuse or evict them without scanning the page
    pool. Retain at most one band of incompatible mask sizes.
  - Evict incompatible idle surfaces in FIFO order before a new blend-group
    allocation so slightly different near-page-sized crops cannot accumulate.
- Add opt-in `CpuRenderer::with_aliasing_threshold(Option<u8>)` (and
  `aliasing_threshold()` getter) modeled after `hayro`'s `aliasing_threshold`,
  plus `--aliasing-threshold <0..=255>` on `zpdf render`. `None` (default)
  preserves analytical anti-aliasing; `Some(t)` paints pixels whose geometry
  coverage exceeds `t` across fills, strokes, outline/Type 3 glyphs, clip and
  soft masks, and pattern tiles (using nearest-neighbor tile sampling). (#182)
- Deduplicate outline glyph geometry in `<defs>` as `<path id="g…"/>` in font
  units and place repeated glyph instances with `<use href="#g…"/>` (hoisting
  the shared run transform onto `<g>` when in-range so per-glyph placements
  emit compact `x`/`y` attributes or per-glyph `scale(kx 1)` for stretched
  substitute glyphs), while keeping active clips/masks in page space outside
  transformed elements. (#179)

### Fonts and WASM (`zpdf-font`, `zpdf-display-list`, `zpdf-content`, `zpdf-wasm`)

- Stretch substituted non-embedded glyphs horizontally to match declared PDF
  `/Widths` (and `/W` / `/DW` / Standard-14 metrics) instead of leaving each
  glyph at its substitute face's native outline width. (#159)
  - Add `PositionedGlyph::x_scale` (`f32`) and `effective_x_scale()`,
    `LoadedFont::substitute_advance_lookup()`,
    `LoadedFont::native_glyph_advance_em()`, and
    `zpdf_font::substitute_width_scale()`.
  - Compute `x_scale = pdf_advance_em / native_advance_em` in
    `ContentInterpreter` for substituted primary fonts and draw-time
    `FontProvider` fallback faces (horizontal writing mode only; embedded and
    Type 3 fonts remain unstretched at `1.0`), and apply it to text clipping
    and stroked text (`build_glyph_clip_path`).
  - Resolve synthesized Standard 14 metrics by glyph name after applying
    `/Encoding` and `/Differences`. Reuse one advance lookup per drawing
    font within a show, including alternating fallback faces.
  - Honour `PositionedGlyph::effective_x_scale()` consistently across CPU
    rendering, wgpu GPU rendering (including independent x/y glyph atlas keys),
    SVG export, and PPTX export. PPTX keeps uniformly scaled text editable
    with a rectangular text warp where possible and rasterizes mixed scales
    and clipped artwork using the scaled outlines.
- Shrink CJK CMap data linked into `zpdf-wasm` and native binaries. (#181)
  - Compress Adobe mapping pages and multi-character text separately at
    build time with `flate2` and inflate each on first use.
  - Preserve all six codecs' double-byte results for manually configured
    `CidCMap::legacy` with compact exceptions to the shared Adobe data.
    Named CMaps keep Adobe mappings. The original public codec tables remain
    available to direct callers without adding their full size to WASM.

### Images and masks (`zpdf-image`, `zpdf-content`, `zpdf`, `zpdf-cli`, `zpdf-wasm`)

- Decode JPEG 2000 (`JPXDecode`, ISO 32000-1 §7.4.9) images at reduced
  resolution for small draws by passing the draw's device-pixel footprint into
  `hayro-jpeg2000`'s `DecodeSettings::target_resolution` when
  `ContentInterpreter::with_image_downscale` is active. (#169)
  - Checks the native codestream against `max_image_pixels` before choosing
    a wavelet level. Strict decoding continues to reject truncated streams.
  - Keeps full resolution for JP2 `pclr` palettes, PDF `/Indexed` images,
    Separation and DeviceN tints, external masks and embedded alpha
    (`/SMaskInData 1` or `2`). Retries strict native decoding if a tile
    offers fewer wavelet levels than the main header specifies.
  - Caches a reduced image by its requested footprint, charges the actual
    buffer size and preserves the first copy when a larger draw requires
    a second, full-resolution decode. The copy can still serve nearby
    sizes if the full source does not fit in the cache.
- Cap finer `/SMask` and `/Mask` colour-layer upsampling at the draw's
  device-pixel size (`min(mask_size, device_size)`, never below the colour
  layer's native dimensions) via new additive APIs
  `apply_smask_image_with_max_size`, `apply_smask_image_with_matte_and_max_size`,
  `apply_stencil_mask_with_limits_and_max_size`,
  `ContentInterpreter::with_mask_upsample_scale`, and
  `PageInterpretOptions::mask_upsample_scale` (preserving the existing public
  `apply_smask_image` and `apply_stencil_mask` signatures). (#170)
  - Mask capping requires an explicit scale. Image downscaling alone still
    averages premultiplied pixels at full mask resolution. Draws that would
    filter a capped mask twice use the original samples. The first capped
    copy stays available for matching draws and counts against the per-image
    cache budget even after a full-resolution decode.
  - Uses integer area-averaging (`box_downscale_alpha` /
    `box_downscale_stencil_bits`) when reducing high-resolution MRC masks by 2×
    or more on either axis so thin strokes keep their coverage without
    allocating or upsampling full-resolution RGBA buffers at low DPI.
  - Wired through `zpdf-cli`, `zpdf-wasm`, and `zpdf-benches::pipeline`; output
    at high DPI (device size >= mask size) is unchanged.

### Parser and filters (`zpdf-parser`, `zpdf-benches`)

- Accelerate JBIG2 generic-region decoding with bit-packed MSB-first `u64`
  `Bitmap` rows, batched MQ renormalization, incremental sliding-window
  context updates for nominal templates 0–3, and 64-pixel word-level plus
  8-pixel byte-level MPS fast-run decoding (modeled after `hayro-jbig2`'s
  `bitmap.rs` and `decode/generic.rs`) while keeping all existing pixel/memory
  budgets and byte-identical output (3.25× faster on dense 512×512 regions and
  204× faster on sparse 2550×3300 pages in the new `jbig2_generic` Criterion
  benchmark in `zpdf-benches`). (#172)
- Close four JBIG2 conformance gaps in the pure-Rust `JBIG2Decode` decoder
  (ITU-T T.88 / ISO/IEC 14492): (#171)
  - Support unknown-length (`0xFFFFFFFF`) immediate generic region segments
    (types 38/39) by scanning for the `0xFF 0xAC` (arithmetic) or `0x00 0x00`
    (MMR) terminator and applying the trailing 4-byte actual row count (T.88
    §7.2.7, §7.4.6.4).
  - Support generic-region `EXTTEMPLATE` (flags bit 4 with `GBTEMPLATE = 0`),
    parsing 12 causal adaptive template pixels and building the extended 16-bit
    context (T.88 §6.2.5.4, §7.4.6.2–§7.4.6.3).
  - Support symbol-dictionary `SDCTXUSED` (bit 8) and `SDCTXRETAINED` (bit 9)
    coding-context retention and reuse across referred symbol dictionaries with
    template validation and memory-budget accounting (T.88 §7.4.2.1.1, §7.4.2.2).
    Huffman dictionaries carry the arithmetic refinement state through both
    single-symbol refinements and multi-symbol aggregates.
  - Skip only the offending instance when a text region decodes an out-of-range
    symbol ID (keeping arithmetic `IARI` / Huffman refinement bits synchronized)
    and report the skipped count once per region.
- Improve `CCITTFaxDecode` Group 3 and Group 4 conformance (ITU-T T.4/T.6,
  ISO 32000-1 §7.4.6 Table 11): (#174)
  - Parse and honour `/EndOfLine`, `/EndOfBlock` (default `true`), and
    `/DamagedRowsBeforeError` in `CcittParams`.
  - Resync Group 3 (`K >= 0`) decoding at the next EOL after damaged rows or
    trailing overrun bits, stopping cleanly at 6×EOL RTC (1-D) and
    `6 × (EOL + 1)` RTC (2-D) as well as Group 4 (`K < 0`) 2×EOL EOFB.
  - Preserve byte-aligned Group 3 rows when padding and the next run resemble
    an optional EOL. Check for a complete row and a complete RTC before
    discarding data. Count empty tagged lines as damaged and keep completed
    black runs when a horizontal pair is truncated.

### Writer (`zpdf-writer`)

- Add `/Info` document metadata support to `DocumentBuilder` via the new
  `DocumentMetadata` struct (`title`, `author`, `subject`, `keywords`,
  `creator`, `producer`, `creation_date`, `mod_date`), `set_metadata` /
  `metadata` / `metadata_mut`, and per-field convenience setters (`set_title`,
  `set_author`, `set_subject`, `set_keywords`, `set_creator`, `set_producer`,
  `set_creation_date`, `set_mod_date`). (#202)
  - Text fields reuse `encode_text_string` (PDFDocEncoding / UTF-16BE + BOM,
    ISO 32000-1 §7.9.2.2) so ASCII, Latin-1, CJK, and supplementary Unicode
    strings round-trip through `PdfDocument::info()`.
  - `/CreationDate` and `/ModDate` are validated against ISO 32000-1 §7.9.4 and
    are only emitted when explicitly supplied so `DocumentBuilder::build()`
    stays deterministic.
  - When no metadata fields are set, no `/Info` object or trailer entry is
    written, keeping existing builder output byte-for-byte unchanged.

### Tooling and distribution (`tools/diff-hayro`, `zpdf-wasm`)

- Check in the detached `zpdf`-vs-`hayro` differential render harness under
  `tools/diff-hayro/` (excluded from the Cargo workspace so `hayro` never
  enters normal dependencies): `render <engine> <pdf> <out.png> <dpi>`,
  `diff <a.png> <b.png>` (composite-on-white largest-channel delta > 48 with
  optional `[zpdf | hayro | diff]` montage), and `run_corpus.py` with per-file
  timeouts, memory caps, TSV reports, and triage montages. (#186)
- Rebuild the shipped browser WASM/JS package and source/artifact fingerprint
  for version 0.24.0.

## 0.23.1 — Bounded O(n) damaged-file recovery (DoS fix)

Released 2026-12-18.

### Compatibility

- No breaking changes; `0.23.1` is a drop-in security and bug-fix release for
  `0.23.0`.
- **Additive APIs (non-breaking):**
  - `zpdf_parser::PdfFile::find_objects_matching_dict(max_results, predicate)`
    provides a bounded whole-file dictionary scan that returns
    `Result<Vec<ObjectId>>`, propagating `Error::StreamSizeLimit` when the
    recovery scan or decode budget is exhausted instead of silently returning a
    truncated list. (#210, #211)
  - `zpdf_parser::PdfFile::find_resolved_objects_matching_dict(max_results,
    predicate)` matches `PdfFile::resolve` semantics on explicit live `null`
    objects and dangling live references so catalog page fallback scans never
    count unloadable pages. (#210, #211)

### Security and parser (`zpdf-parser`, `zpdf-document`)

- Eliminate O(n²) CPU denial-of-service in damaged-file recovery and
  whole-file page/dictionary fallback scans triggered by repeated unsized
  streams, unclosed literal strings, long `%` comments, overlapping `/ObjStm`
  containers or member offsets, repeated uncached reference chains, or
  repeated indirect `/Length` lookups. (#210, #211)
  - Enforce a per-pass `RecoveryBudget` (raw-byte cap
    `max(64 KiB, 4 × file_len)` and decoded-byte cap
    `limits.max_decoded_stream_bytes`, including intermediate multi-stage filter
    output) in open-time recovery, lazy repair-table builds, encrypted `/ObjStm`
    indexing, and whole-file dictionary scans.
  - Add a lazy `EndstreamIndex` (switching to amortized O(n) binary search after
    64 KiB of linear unsized-stream scanning) and bounded indirect header/stream
    parsing (`parse_indirect_header_bounded`, `read_stream_bounded`) so valid
    large streams with indirect `/Length` continue to open while adversarial
    unsized streams remain linear.
  - Propagate `Error::StreamSizeLimit` when recovery or decode budgets are
    exhausted during open-time recovery, lazy repair-table builds (and
    compressed `repaired_object` lookups), encrypted `/ObjStm` indexing, and
    dictionary scans instead of silently dropping members or turning objects
    into `Null`.
  - Preserve recovery semantics for valid damaged and encrypted PDFs:
    newest-first `/ObjStm` indexing with direct-object precedence, deferred
    encrypted `/ObjStm` decoding and compressed `/Root`/catalog discovery after
    authentication, plaintext decryption before dictionary scan predicates, and
    repaired fallback for free, missing, or mispointed indirect `/Length`
    entries.

### Dependencies and distribution

- Bump `taiki-e/install-action` in `.github/workflows/fuzz.yml`. (#205)
- Rebuild the shipped browser WASM/JS package and source/artifact fingerprint
  for version 0.23.1.

## 0.23.0 — First-class tiling patterns, Type 3 glyphs, CFF FontMatrix, and path transparency

Released 2026-11-25.

### Compatibility

- **Breaking:** `zpdf_display_list::DisplayList` now stores expanded semantic
  glyph runs, pattern command ranges, and Type 3 glyph command ranges in private
  fields accessed via `DisplayList::expanded_glyph_runs`,
  `push_expanded_glyph_run`, `clear_expanded_glyph_runs`, `pattern_ranges`,
  `push_pattern_range`, `clear_pattern_ranges`, `is_in_pattern_range`,
  `type3_glyph_ranges`, `push_type3_glyph_range`, `clear_type3_glyph_ranges`,
  `is_in_type3_glyph_range`, `clear_command_ranges`, `truncate_commands`, and
  `owned_heap_bytes` (alongside the new `ExpandedGlyphRun`,
  `RetainedMaskAccounting`, `RetainedMaskDelta`,
  `RenderCommand::owned_heap_bytes`, and `Path::heap_bytes`). Construct display
  lists with `DisplayList::new` rather than struct literals. Callers editing the
  public `DisplayList::commands` vector after upgrading must treat `commands` as
  append-only while recorded ranges are live — inserting, removing, or
  reordering commands before a recorded range leaves its saved indices pointing
  at different commands (for example, causing `display_list_to_slide` to skip
  unrelated artwork instead of an expanded Type 3 glyph run). Use
  `DisplayList::truncate_commands` to drop a suffix while keeping surviving
  ranges consistent, and call `DisplayList::clear_command_ranges` before any
  in-place edit that invalidates existing indices. (#156, #199, #155, #200)
- **Breaking (enum variants):** `zpdf_display_list::Paint` adds
  `Paint::Tiling(Arc<TilingPattern>)` (alongside the new `TilingPattern`,
  `TilingOverlapRanges`, `TilingBlendSegment`, `TilingBlendStep`, and
  `MAX_TILING_OVERLAP_COPIES` items carrying a single pre-interpreted cell
  `DisplayList`, `/BBox`, `/XStep`, `/YStep`, pattern-to-page matrix, and
  `/TilingType`) and `Paint::Inherited`. During normal page interpretation,
  Type 3 glyphs expand with the page graphics state so `d1` fills and strokes
  inherit the enclosing nonstroking paint directly (for example emitting
  `Paint::Solid` or `Paint::Tiling`); during standalone glyph replay with
  `ContentInterpreter::for_type3_glyph()`, `Paint::Inherited` is emitted
  whenever that enclosing paint still needs to be supplied — `d0` only sets the
  glyph advance (so a fill emits `Paint::Inherited` until the glyph explicitly
  sets a fill colour such as `rg`, and stroke colour is tracked independently
  until an explicit stroking colour such as `RG` runs), while `d1` suppresses
  colour operators so all fills and strokes emit `Paint::Inherited`. Downstream
  exhaustive matches on `Paint` must handle both `Paint::Tiling` and
  `Paint::Inherited` (applying the enclosing text paint for
  `Paint::Inherited`). (#155, #200)
- **Breaking (enum variant):** `zpdf_display_list::RenderCommand` adds
  `RenderCommand::DrawInlineImage(InlineImageDraw)` alongside the new
  `InlineImage` and `InlineImageDraw` structs carrying a self-contained decoded
  RGBA8 bitmap directly on the command. Downstream exhaustive matches on
  `RenderCommand` must handle `RenderCommand::DrawInlineImage`. (#156, #199,
  #155, #200)
- **Breaking:** exhaustive `zpdf_font::LoadedFont` struct literals must add
  `type3_resources: None` and `type3_font_bbox: None` (matching the font
  constructors and the new `with_type3_resources`, `type3_resources`,
  `with_type3_font_bbox`, and `type3_font_bbox` methods, alongside the new
  `Type3Resources`, `Type3XObject`, `Type3ImageXObject`, `Type3FormXObject`,
  `Type3SoftMask`, `Type3Function`, `Type3Shading` types and
  `estimated_pdf_{dict,object}_bytes[_within]` helpers). (#155, #200)
- **Breaking:** exhaustive `zpdf_content::shading::ShadingDef` struct literals
  must add `bbox: None` (or `Some(rect)` for shadings with an explicit `/BBox`),
  alongside the new `ShadingDef::finite_geometry_bounds` and
  `ShadingDef::coords_bounds` methods. (#155, #200)
- **Breaking (enum variant):** `zpdf_pptx_export::SlideElement` adds the
  `Opacity { element, alpha }` wrapper variant (alongside `Transformed`) to
  preserve paint opacity on native editable shapes and text via DrawingML
  `<a:alpha val="..."/>`. Downstream exhaustive matches on `SlideElement` must
  handle `SlideElement::Opacity` (unwrapping `element` and multiplying its
  `alpha` onto inner paints); existing opaque variant constructors are
  unchanged. (#156, #199, #155, #200)
- **Additive APIs (non-breaking):**
  - `zpdf_content::InterpretStats` (already `#[non_exhaustive]`) adds
    `pub type3_used_dest_bounds: bool`. (#155, #200)
  - `zpdf_content::interpreter::ContentInterpreter` adds `for_type3_glyph`,
    `with_type3_resources`, `with_type3_glyph_bbox`,
    `with_type3_fallback_bounds`, `inverse_map_rect`,
    `with_anisotropic_stroke_point_limit`, `with_skip_images`, and
    `with_skip_type3_painting`. (#156, #199, #155, #200)
  - `zpdf_display_list::SoftMask` adds `SoftMask::transform_with_images`
    alongside the new `TransformedStroke` enum (`Filled`, `Stroked`, `Empty`);
    `zpdf_display_list::BlendMode` derives `Hash` and adds
    `BlendMode::pdf_name`. (#196, #197, #155, #200)
  - `zpdf_image::ImageCache` adds `mark_placement_dependent`,
    `is_placement_dependent`, `mark_partial`, `is_partial`, and
    `type3_image_slot`. (#155, #200)
  - `zpdf_render_cpu` adds `DEFAULT_RENDER_BUDGET`, `CpuRenderer` methods
    (`current_surface`, `current_scale`, `is_over_budget`, `set_deadline`,
    `clear_soft_mask_cache`, `pixmap_dimensions`, `actual_scale`,
    `is_recording_non_isolated`, `copy_subrect`, `seed_pixmap`), and free
    functions `collect_type3_mask_inline_images` and `transform_stroke_to_page`.
    (#156, #199, #155, #200)
  - `zpdf_writer` adds `PathPaintOptions`, re-exports `BlendMode`, and adds
    `DocumentBuilder::add_path_with_options` and
    `DocumentBuilder::add_tagged_path_with_options`. Existing `PathStyle`,
    `add_path`, and `add_tagged_path` signatures are unchanged, though
    `add_tagged_path` (like the other `DocumentBuilder::add_tagged_*` methods)
    now returns `InvalidInput` before mutating page state when passed an empty
    or NUL-containing custom structure role that succeeded in `0.22.0` (see
    `### Authoring`). (#196, #197)

### Rendering and performance

- Represent PDF tiling patterns (both coloured `/PaintType 1` and uncoloured
  `/PaintType 2`) as `Paint::Tiling` instead of expanding per-tile geometry
  into the flat display list, removing the 4,096-tile solid fallback and
  command-budget truncation on pattern-heavy pages (e.g. `MOZILLA-1244729-0.pdf`,
  `PDFBOX-1094-5.pdf`). The CPU backend reuses each rasterized cell while it
  remains in the bounded per-page tile cache and paints via
  `tiny_skia::Pattern` with `SpreadMode::Repeat`, handling negative steps,
  overlapping `/BBox > step`, and arbitrary pattern matrices; SVG export emits
  deduplicated `<pattern>` definitions, wgpu replays tiles up to 4,096 cells and
  repeats a GPU-rasterized cell texture above that cap, PowerPoint export
  rasterizes clipped pattern fills/strokes into slide images, and rich
  conversion extracts tiling-cell images with bounded transformed placements.
  (#155, #200)

### Rendering and Type 3 fonts (`zpdf-content`, `zpdf-display-list`, `zpdf-pptx-export`, `zpdf-font`, `zpdf-document`)

- Interpret Type 3 CharProc content streams directly in `ContentInterpreter`
  with full resource resolution ordered glyph → font → parent (checking both
  direct and indirect entries within each scope before advancing to parents,
  preserving explicit inner font rebindings back to page fonts, and resolving
  Form/Image XObjects, ExtGState, shadings, patterns, colour spaces,
  properties, and nested fonts), honour `d0` (coloured glyph) vs `d1`
  (uncoloured glyph locking colours to the enclosing text paint per ISO 32000-1
  §9.6.5.4), emit the complete command set (including clips, blend groups,
  shadings, and nested text) across all backends, deduplicate repeated Type 3
  inline images keyed by colour/resource/intent/footprint, suspend table rule
  capture during CharProcs, preserve semantic Type 3 runs on `DisplayList` so
  `zpdf-pptx-export` keeps editable text without double-painting, and support
  `/BaseEncoding` / named `/Encoding` on Type 3 fonts. (#156, #199)

### Fonts (`zpdf-font`)

- Honour CFF 1.0 top-level and per-FD `FontMatrix` entries (including
  nibble-encoded real operands and `FDSelect` formats 0 and 3, plus `ttcf`
  OpenType Collection table lookup) when extracting CFF glyph outlines,
  transforming coordinates by the effective `FontMatrix` normalized into
  `units_per_em` space (using the per-FD matrix directly when the Top DICT omits
  `FontMatrix`, and guarding against extreme floating-point overflow) so
  non-0.001, anisotropic, and sheared CFF/`CIDFontType0C` fonts render at the
  correct scale and slant. (#160, #198)

### Authoring (`zpdf-writer`)

- Add `PathPaintOptions`, re-exported `BlendMode`,
  `DocumentBuilder::add_path_with_options`, and
  `DocumentBuilder::add_tagged_path_with_options` to support per-path fill
  opacity (`/ca`), stroke opacity (`/CA`), and standard PDF blend modes (`/BM`,
  including `BlendMode::Multiply`) via deduplicated `/ExtGState` resources
  isolated inside per-path `q … Q` scopes, while keeping `PathStyle` and
  `add_path` fully backward-compatible. (#196, #197)
- Escape marked-content structure role names as PDF Name tokens (`#XX` escaping
  per ISO 32000-1 §7.3.5) and validate tag roles (rejecting empty or
  NUL-containing roles) before mutating page state in
  `DocumentBuilder::add_tagged_*`. (#196, #197)

### Dependencies and distribution

- Rebuild the shipped browser WASM/JS package and source/artifact fingerprint
  for version 0.23.0.

## 0.22.0 — Embedded font recovery, rendering precision, and JBIG2 oracle

Released 2026-11-23.

### Compatibility

- **Breaking:** exhaustive `PositionedGlyph` literals must add `code_len: 0`
  (or an explicit PDF source byte width `1..=4`) or use the new
  `..PositionedGlyph::default()`. Setting `code_len: 0` on synthetic glyphs
  infers the width from the logical font's encoding CMap or `/ToUnicode` table,
  while `ContentInterpreter` records the exact source byte width (`1..=4`)
  alongside packed big-endian source bytes in `code`. Struct size stays 20 bytes
  (reusing padding after `glyph_id`); under pre-1.0 semver this ships in the
  `0.22.0` minor release. (#157, #193)
- **Breaking:** exhaustive `zpdf_font::LoadedFont` literals must add
  `direct_composite_gids: false` (matching the font constructors and preserving
  previous glyph mapping behavior). Setting `direct_composite_gids: true` (via
  `LoadedFont::enable_direct_composite_gids`) resolves drawing GIDs per source
  code on substituted Type 0 fonts via `/ToUnicode` and `/Encoding` CMaps while
  keeping original CID advances. (#157, #193)

### Rendering and font recovery

- Round CPU, GPU and SVG 8-bit colours to the nearest value (`0.5 g` now gives
  128 rather than 127), including GPU page-clear colours and luminosity
  soft-mask `/BC` backdrop clears, and round CPU clip and soft-mask products
  and Type 3 image-mask tints to avoid darkening colours and eroding mask edges.
  (#183, #191)
- Fall back to the descriptor-based substitute font path when an embedded font
  program (`FontFile`, `FontFile2`, or `FontFile3`) fails to decode, fails to
  parse, or has unreadable glyph outlines — for simple fonts and for Type 0 /
  CID fonts with a usable Unicode or legacy CMap, known CJK collection, or
  `/ToUnicode` mapping — keeping PDF glyph placement (`/Widths`,
  `/MissingWidth`, `/W`, `/DW`, `/W2`, `/DW2`) instead of rendering invisible
  text. Unmapped composite fonts without such a mapping keep their original or
  metrics-only entry and may still render invisible text while recording the
  failure. Honour `/FontWeight` and `/ItalicAngle` alongside `/Flags` and
  `/StemV` when selecting substitutes, and record fallbacks in
  `ProcessingDiagnostics::embedded_font_fallbacks` (leaving valid embedded and
  normal non-embedded fonts unaffected). Successfully recovered pages stay
  `is_complete()` while retaining `embedded_font_fallbacks`; unrecovered missing
  visible glyphs record `missing_glyph_outlines` (rejecting visual exports while
  allowing text-only exports when every character decoded, and incrementing
  `decode_failures` if decoding also failed). (#157, #193)

### Performance

- Add `ContentInterpreter::with_clip_elision_scale` and
  `PageInterpretOptions::clip_elision_scale` (wired into CPU rendering in
  `zpdf-cli`, `zpdf-wasm`, and `zpdf-benches`) to elide axis-aligned rectangle
  clips (`W`/`W*`, Form XObject `/BBox`, and pattern clips) that cover every
  affected device pixel of an active clip mask, avoiding redundant
  `PushClip`/`PopClip` pairs and CPU clip-mask allocations while keeping
  rendered pixels identical within CPU clip budgets. (#166, #192)

### Testing and JBIG2 conformance

- Add `hayro-jbig2` (pure Rust, `default-features = false`) as a test-only
  dev-dependency and differential oracle suite (`zpdf-parser/tests/jbig2_oracle.rs`)
  covering generic/MMR/refinement/text/halftone regions, symbol/pattern
  dictionaries, `/JBIG2Globals`, checked-in corpus/fuzz seeds, `ParseLimits`
  budgets, and per-region fault isolation. (#173, #194)
- Fix five ITU-T T.88 JBIG2 decoding bugs uncovered by the differential oracle:
  byte-align after Huffman text-region symbol-ID tables (§7.4.3.1.7), skip MQ
  decoding on `HSKIP` cells in halftone bitplanes while budgeting coded cells
  for MQ and charging full-grid traversal to the shared region pixel-work
  allowance (Annex C.5), use `ceil(log2(SBNUMSYMS))` (`0` for 1-symbol
  dictionaries) for arithmetic `IAID` (§7.4.3.1 / Annex A.3), decode
  `BMSIZE == 0` Huffman symbol-dictionary collective bitmaps as uncompressed
  rows charged to `DecodeBudget` while rejecting positive `BMSIZE` extending
  past the segment (§6.5.9), and slice Huffman text-region refinement payloads
  to `RSIZE` while reusing refinement contexts across instances (§6.4.11).
  (#173, #194)

### Dependencies and distribution

- Pin `wasm-bindgen` to `=0.2.130` in `crates/zpdf-wasm/Cargo.toml` and align
  `crates/zpdf-wasm/README.md` and `build-web.sh` with the shipped package
  toolchain. (#191, #193)
- Rebuild the shipped browser WASM/JS package and source/artifact fingerprint
  for version 0.22.0.

## 0.21.0 — Glyph-level selection and rendering compatibility

Released 2026-11-21.

### Compatibility

- **Breaking:** exhaustive `TextSpan` literals must add `glyphs: Vec::new()`
  or use the new `..TextSpan::default()`. Empty glyph lists retain the existing
  approximate search geometry. `SearchHit::bounds()` now returns `Option<Rect>`:
  `None` for a match with no rectangle, instead of a rectangle that could be
  mistaken for one at the page origin. (#152)
- **Breaking:** `SigningKey::Rsa` now carries `rsa::PrivateKey` from RSA 0.10;
  callers constructing that variant directly must upgrade their RSA dependency.
  RSA public-key decoding follows upstream's 1024-bit minimum and 8192-bit
  maximum. (#147)

### Signature correctness

- Upgrade RSA signing and verification to RustCrypto RSA 0.10, with matching
  SHA-1/SHA-2 digest APIs and explicit PKCS#1 v1.5 compatibility. Preserve
  encoded PSS salt lengths (including RFC 4055 EXPLICIT fields) and return
  RSA signing failures as errors. Malformed or duplicate salt-length fields
  are rejected instead of falling back to the default. (#147)

### Text selection and APIs

- Re-export `InkAnnotDict` and `InkAnnotationBuilder` from the `zpdf` facade.
- Add `TextSpan::glyphs` and public `TextGlyph` selection cells, UTF-8 cluster
  ranges, origins and advance vectors, captured alongside rendering positions.
  Search uses glyph bounds for unequal widths, spacing, transformed text and
  vertical metrics; ligatures and `/ActualText` retain whole-cluster geometry.
  `TextSpan::glyph_at` supports point selection against transformed cells.
- Glyph cells are collected on request, with the new
  `ContentInterpreter::with_text_geometry(true)` next to `with_text_sink`.
  Plain text extraction (`zpdf text`, `tables`, `convert_pdf`, WASM
  `page_text`) allocates none, and `struct_ordered_text` no longer copies the
  spans the structure tree leaves unplaced. `zpdf search` requests the cells.
- Cell heights use the font's ascent and descent within 1 em above and half
  an em below the baseline, so fonts that declare line metrics of several em
  (math faces) or a positive descender cannot cover neighbouring lines.
- Bound page text extraction by the decoded-byte limit and check the page
  deadline inside long text shows and `TJ` arrays. Glyph records have a
  separate 16 MiB ceiling that counts only records reaching a span.
  Runs over the geometry ceiling retain searchable text and approximate bounds.
  Exhausting the text byte allowance preserves completed spans and allows
  rendering to finish. An `/ActualText` sequence interrupted by any time or
  resource limit keeps its replacement text without glyph cells. Matches
  whose cells are all degenerate or non-finite have an empty highlight.

### Rendering fixes from a differential comparison with hayro

See the [differential review](https://github.com/Xero-Team/zpdf/blob/v0.21.0/docs/review/HAYRO_MINIPDF_GAP_ANALYSIS_2026_11_19.md)
for the corpus, measurements and remaining gaps. (#154, #187, #188)

- Recover encrypted files with a damaged xref: object-stream members are
  re-indexed once the decryptor exists, and a container with a stale xref
  offset is decoded at the offset the repair scan found. Page trees stored in
  encrypted object streams no longer render blank or fail to open.
- Honour `/lenIV -1` in embedded Type 1 fonts (charstrings stored
  unencrypted) instead of scrambling every outline.
- Bundle the predefined Adobe-Japan1 `H` and `V` CMaps (JIS X 0208 codes).
  Type 0 fonts with `/Encoding /H` or `/V` no longer fall back to Identity
  with wrong CIDs, and `V` keeps vertical writing mode. (#180)
- JPEG 2000: keep raw indices for a PDF `/Indexed` space instead of applying
  the JP2 palette first; read an unlabelled extra channel as a colorant when
  the PDF `/ColorSpace` has a component for it; accept up to 32 colour
  channels for DeviceN.
- FlateDecode ignores a bad Adler-32 checksum and keeps every byte decoded
  before a mid-stream error (miniz_oxide used directly).
- RunLengthDecode keeps the runs decoded before a truncated run.
- DCTDecode honours `/DecodeParms /ColorTransform` when the JPEG has no Adobe
  APP14 marker: `0` keeps a three-component JPEG's stored RGB instead of
  converting it as if it were YCbCr, and `1` decodes four components as YCCK.
  The marker, when present, still decides. (#175)
- JBIG2 immediate generic and refinement regions are budgeted by their
  declared area, so sparse 300 dpi pages are no longer left blank.
- Content streams ignore a minus sign inside a number (`12.5-`), and path
  operators short of operands are skipped instead of drawing to the origin.
- A form XObject that draws itself (directly or through a tiling-pattern
  cell) is refused on re-entry instead of expanding to the command budget.
- A soft mask or stencil mask finer than its image keeps its own resolution
  (MRC scans keep their text shapes).
- Bound encrypted recovery by the total number of direct and unique compressed
  objects, and prefer the latest container offset for duplicate members.
- Refresh repair tables built while resolving `/Encrypt` after authentication,
  so missing encrypted page-tree entries can be recovered on that path too.
- Share a cumulative generic/refinement region-work budget across JBIG2 globals
  and page segments; exhausted work budgets are decode errors.
- Preserve low-bit-depth JPX palette indices and all Flate output produced before
  corrupt blocks. Recovered stray minus signs now record malformed content.
- Compute mask resize coordinates on demand and reject incomplete masks before
  upsampling, avoiding large scratch allocations for extreme aspect ratios.
- Apply the decoded-stream byte ceiling to JPX component samples before full
  decompression, including multi-colorant images.

### Dependencies and distribution

- Update the SVG export test oracle to resvg 0.50. (#146)
- Update the fuzz tool installer and FreeBSD VM action. (#189)
- Rebuild the shipped browser WASM/JS package and source/artifact fingerprint
  for version 0.21.0 and the updated library dependencies.

## 0.20.0 — Shared stream storage and lower pipeline memory

Released 2026-11-16.

### Compatibility

- **Breaking:** replace `PdfStream.data: Arc<[u8]>` with `PdfStreamData`.
  Parse raw streams as checked views of immutable file storage; detach payloads
  at cross-document copy boundaries. See the
  [migration guide](https://github.com/Xero-Team/zpdf/blob/v0.20.0/docs/guides/shared-stream-migration.md)
  for conversions and source lifetime rules. Keep conservative stream-cache
  admission charges. (#144, #145)

### Performance and APIs

- Reduce read-path allocations: reconstruct PNG predictor rows in final output,
  borrow content operators internally, reuse cached object trees on read paths,
  and add shared decoded-stream access while retaining the owned APIs. (#148, #149)
- Convert eligible opaque Gray/RGB scans by row when minifying to the requested
  footprint, preserving exact box-filter pixels and existing cache budgets. (#148, #149)
- Open WASM readers/editors without an intermediate Rust file buffer; add native
  `IncrementalWriter::from_shared` constructors for existing `Arc<[u8]>` input. (#148, #149)
- Reuse compact page-content buffers and reconstruct TIFF predictor samples in
  place, reducing transient copies without changing output or decode limits. (#143)
- Add `PageBitmap.into_rgba()` to transfer WASM raster pixels without cloning
  them inside Rust; retain `rgba()` and update the browser demo and package. (#143)

### Correctness and validation

- Serialize stream replacements through the stream writer, including encryption,
  when using `IncrementalWriter::overwrite_object`. Honor explicit crypt filters,
  attachment filters and unencrypted metadata/xref payloads on write. (#144, #145)
- Honor object-stream containers' own crypt filters when reopening encrypted
  updates. Share ordinary-stream decryption policy, borrow Identity payloads and
  avoid decrypting compressed member strings twice. (#144, #145)
- Reap completed macOS ACL test children before retrying a zombie-group signal;
  retain failures for live-process signal denials and always close output pipes.
- Preserve reproducible allocation and memory measurements, including the
  archived historical pipeline probe and its build/run instructions. (#149)
- Rebuild the shipped WASM/JS package and source/artifact fingerprint for 0.20.0.

## 0.19.0 — Redaction hardening and native save validation

Released 2026-11-15.

### Security and correctness

- Rewrite browser redaction saves to remove superseded content and resource
  payloads while preserving composed edits and resources still used by surviving
  content. Clean up aliased form/annotation references before saving. (#137)
- Enforce shared processing deadlines and parser, font, content and GPU geometry
  budgets; preserve decoding failures rather than silently accepting incomplete
  output. Bound private tagging snapshots and encrypt signature metadata. (#137)
- Preserve supported destination permissions, ownership and ACLs during desktop
  saves, rejecting locations whose access policy cannot be preserved. (#137, #139)

### Compatibility

- `ParseLimits` adds `max_gpu_geometry_bytes`. Callers using exhaustive struct
  literals must supply this field or use `..Default::default()`. This source
  compatibility change requires a pre-1.0 minor release. The non-exhaustive
  `InterpretStats` also exposes `operators_executed` for shared replay budgets.
- Update the JPEG 2000 decoder to hayro-jpeg2000 0.5 with strict decoding.
  Truncated headers and tile data remain errors, so recovered image buffers
  cannot silently bypass incomplete-output checks in exports. (#135, #141)
- Rebuild the shipped browser WASM/JS package and its source/artifact fingerprint
  for the current library and dependency versions.

### Validation and tooling

- Run native save/ACL checks on Apple Silicon and Intel macOS, and FreeBSD 14.4
  and 15.1, with bounded test runners and regression coverage. (#139)
- Isolate allocation accounting per thread so background test-harness activity
  cannot fail Ubuntu's exact path-allocation assertions; add a synchronized
  concurrent-allocation regression. (#140)
- Update resvg to 0.49 for SVG export validation and taiki-e/install-action to
  2.88.0 for fuzz tooling. Retain the sha2 0.10 pins required by RSA 0.9.
  (#129, #132, #125)
- Add the Forgejo collaboration bridge, repair Forgejo validation and isolate
  Windows preview fixtures. (#133, #134)

## 0.18.0 — Signature trust hardening and audited PDF workflows

Released 2026-10-26.

### Security

- Fix certificate-chain trust validation in `zpdf-document`: require issuer CA
  authorization and certificate-signing key usage, enforce path-length limits,
  and reject malformed or unsupported critical constraints. The issue affects
  published versions 0.11.0 through 0.17.0. Upgrade to 0.18.0.
  ([GHSA-vjj5-mgj6-4cwm](https://github.com/Xero-Team/zpdf/security/advisories/GHSA-vjj5-mgj6-4cwm))
- Reject malformed, unsupported or oversized CMS certificate sets instead of
  assessing only a parsed prefix. Preserve explicit signer pins and bounded
  certificate/extension traversal. Include the SignerInfo.sid selection fix so
  chain and cryptographic verification use the same actual signer certificate.

### Audited fixes and APIs

- Decode current indirect Filter/DecodeParms/DP and JBIG2Globals for content
  edits, enforce encoded-stream limits, charge separators only between streams,
  and reject undecodable source content before stamping. (#88)
- Prefer native GPU backends during headless initialization; probe GLES only
  when no native adapter is available and honor `WGPU_BACKEND`. Avoid EGL
  context races when independent renderers request adapters concurrently.
- Preserve untouched form appearances during partial fills, reject duplicate
  source pages before appending/extracting, and reject annotation regeneration
  when required geometry is damaged. (#87, #89, #94, #101)
- Keep disabled layers out of CLI text/search/table extraction. Use the shared
  page pipeline for desktop previews, including annotations, physical UserUnit
  dimensions and incomplete-output rejection. (#92, #96, #104)
- Exclude soft-mask text and ActualText from logical extraction; report malformed
  visible XObjects while skipping resource lookup in hidden draws. (#100, #104)
- Include embedded data outside Rust source directories in the shipped WASM
  fingerprint, and retain intentional sha2/libc compatibility constraints in
  automated dependency updates. (#105)

- Rebuild the shipped WASM/JS package with current editing and font APIs; add
  source/artifact fingerprints and real packaged-runtime smoke tests in CI. (#105)

- Expose bounded processing diagnostics for partial page decoding, interpretation
  and conversion. Report resource/time limits, missing resources, unsupported
  operations and malformed tokens. CLI/WASM exports reject known partial output;
  library callers can inspect surviving content or require completion. (#104)

- Select CMS signer certificates by issuer/serial or subject key identifier,
  independent of certificate order. Use that certificate for crypto, identity,
  chain and offline CRL checks; reject missing or ambiguous matches. (#103)

- Fail opening encrypted PDFs when authentication is missing, incorrect or
  unverifiable. Add PasswordRequired/UnsupportedEncryption errors, retain valid
  empty-password opening, and reject unknown security/crypt filters. (#102)

- Rebuild stored annotation appearances after color, border and FreeText edits,
  including embedded Unicode text. Move geometry with rectangles so subsequent
  edits keep their location; reject unsupported custom appearance edits. (#101)

- Honor marked-content ActualText during extraction, including property
  resources, nested/empty replacements, forms and optional content. Bound
  replacement text and isolate painting resources from extraction. (#100)

- Share exact PDFDocEncoding and BOM-aware UTF-16BE/PDF 2.0 UTF-8 text-string
  decoding. Encode metadata/form/annotation strings losslessly and preserve
  Unicode field names when merging colliding forms. (#99)

- Apply CalGray/CalRGB white point, gamma, matrix and relative black-point
  compensation in vectors and images, including Indexed/tint bases. Share
  calibrated conversion and bound indirect parameter resolution. (#98)

- Render text modes 1/2/5/6 with actual glyph-outline strokes, separate fill
  and stroke paints/alpha, graphics-state line styles and text clipping. (#97)

- Honor page UserUnit in physical sizes, interpretation, CLI rendering/exports
  and WASM. Raw page boxes/editing coordinates stay in default user space;
  PdfPage gains user_unit and effective_box_points. (#96)

- Resolve copied local named destinations to explicit page references when
  merging or extracting pages, preserving links and bookmarks despite name
  collisions. Keep inherited attributes on pages reached through links. (#95)

- Embed registered or discovered Unicode fonts for text stamps and form
  appearances, including multiline and comb fields. Missing coverage is an
  error before PDF mutation. Add writer/editor font registration and CLI
  fill/stamp --font-file. (#94)

- Reject invalid redaction page numbers, coordinates, missing output paths and
  unknown arguments before creating an output file. (#93)

- Add a shared high-level page interpretation API and use it for CLI raster,
  SVG/PPTX export and WASM rendering, keeping annotations, default layers and
  output intents consistent across these entry points. (#92)

- Apply text transforms, scaled font sizes and basic font styles in PPTX
  export; preserve text/image rotation and reflection with a new
  SlideElement::Transformed variant (exhaustive matches need updating).
  Emit valid run property nesting. (#91)

- Preserve selected AcroForm field branches, Widget parent links, values and
  default font resources when splitting or extracting pages. (#90)

- Track surviving page identities across repeated deletions, reordering and
  appending. Expose current page count/order and map WASM page positions to
  stable writer indices. (#89)

- Preserve indirect content arrays and pending stream edits when stamping or
  redacting pages; abort on undecodable content instead of replacing it with
  an empty stream. (#88)

- Preserve filled values and clear stale choice indices when an AcroForm field
  shares its dictionary with its Widget annotation. (#87)

## 0.17.0 — Decoder hardening, writer fixes and export fidelity

Released 2026-10-24.

### Security and bounded processing

- Add `redact_pdf`, which rewrites the document after region redaction so
  superseded revisions are removed. Scrub replacement text associated with
  removed content, unused page XObjects and property lists, thumbnails and
  removed widget values. Form placements use their `/BBox` and `/Matrix`.
  `IncrementalWriter::redact_page` alone still leaves the original file prefix.
  Text extents remain approximate, and shared resources reachable elsewhere,
  metadata, attachments and other pages are retained; see the user guide's
  scope and verification requirements. Encrypted input is rewritten decrypted.
  (#66, #75)
- Bound CCITT transitions, retained JBIG2 bitmap and dictionary storage, mesh
  coverage work, font/function/structure/form traversal, signature byte ranges
  and image downsampling inflation. Avoid oversized raw-image padding and
  enforce decoded-size limits for empty or Crypt-only filter arrays. Drop a
  mesh when its coverage budget is exceeded instead of emitting a partial
  raster. (#67, #73, #76, #82, #85)
- Use OS randomness for incremental AES-CBC IVs and emit the certificate's
  actual issuer and serial in CMS SignerInfo. Fallible encryption helpers
  propagate entropy failures through writer paths. Standalone parser WASM
  builds enable the browser entropy backend. (#70, #79)
- Reject malformed, overlapping and backward signature ranges. Whole-document
  coverage requires the sole unsigned gap to contain exactly the `/Contents`
  string; merely spanning byte zero to EOF is insufficient. Hash spans in
  place, without concatenating file-sized buffers. (#85)

### Parsing and rendering

- Respect deleted objects across incremental xref generations; resolve
  indirect stream lengths; recover partial object-stream headers and compressed
  catalogs; retain encryption metadata during recovery. Honor stream `/Crypt`
  and attachment `/EFF` selection, using the file key unchanged for explicit
  Crypt filters. (#85)
- Correct Separation, DeviceN, Lab, Indexed and CMYK/YCCK image conversion,
  soft-mask matte handling, JPEG dimension recovery and JPX dictionary colour
  space overrides. JPEG 2000 codestream geometry takes precedence over stale
  or absent dictionary dimensions; stencil images retain their mask semantics.
  (#69, #78, #85)
- Rotate pages about the effective page-box origin and distinguish inline
  fonts across Forms and interpreters while reusing repeated pattern fonts.
  Apply pending clips after painting and keep them inside their originating
  content stream. Handle empty stitching-function intervals at both domain
  endpoints. (#68, #77, #85)
- Cache repeated Form content, fonts, masks, patterns and glyph work; reuse CPU
  surfaces and deduplicate SVG image/mask definitions. Soft-mask keys include
  clip bounds and SVG nesting depth. These changes make no new quantified
  performance claim. (#85)
- Share one native headless wgpu Instance across default GPU contexts to avoid
  concurrent instance teardown racing device creation in the system Vulkan
  loader. Devices and per-renderer resources remain independently owned.

### Writing and export

- Honor `--password` in writer commands and across merge inputs; support
  `--password=<value>` for empty or dash-prefixed passwords. Existing `/P`
  permission flags remain informational rather than enforced. (#71, #80)
- Preserve typeless interior page-tree nodes and restore copied field/widget
  parent links, including deep and cyclic field trees. (#72, #81)
- Apply PDF/A-1b cleanup across reachable objects, including Form transparency,
  soft masks, graphics states, actions and associated-file entries. Conversion
  is best-effort and still requires independent conformance validation. (#73, #82)
- Export presentation-wide unique image parts, map text with source character
  codes rather than glyph IDs, and serialize freeform DrawingML geometry with
  visible hairlines and correct connector orientation. (#74, #83)

### Compatibility and maintenance

- **Source-breaking API change:** `PositionedGlyph` has a new `code: u32` field.
  Update struct literals with the original PDF character code before CID/GID
  mapping; `/ToUnicode` is keyed by this code, not `glyph_id`. This is why the
  release increments the minor version to 0.17.0.
- Upgrade general hashing to sha2 0.11 while retaining explicit sha2 0.10
  dependencies for rsa 0.9 signing, verification and RSA oracle tests. (#65)
- Retain the Linux viewer's libc 0.2.189 pin: xattr 0.2.3 still needs the removed
  `ENOATTR` constant, so #64 remains deferred until the upstream chain changes.
- Align agent-submission wording, human responsibility, issue note fields and
  repository guidance. (#84)
- Correct stale user-guide limitations and package the roadmap from its actual
  location instead of silently ignoring missing release documentation.

## 0.16.0 — Compact paths, CPU image footprints and CAD font recovery

### Display list

- Store `Path` as compact verb and point arrays sharing one allocation (#16).
  A line segment takes 17 bytes and a cubic 49, instead of 56 bytes for every
  element; a two-segment `m l S` stroke still allocates once, and the
  interpreter reuses its user-space path buffer. Line-heavy pages retain about
  half the display-list heap with fewer allocations, and rendering output is
  unchanged; see `docs/performance/paths.md` and the `path_memory` example.
  (#63)

### Rendering performance

- Add `ContentInterpreter::with_image_downscale(scale)`: an image the CPU
  backend would box-filter on draw (an axis below 0.5x of its samples) is
  stored already filtered to that draw's footprint. A filtered copy is used
  only if the backend samples it directly, it is always filtered from the
  decoded source and cached per image and size, and an image's copies never
  exceed its source size; other draws use the cached source. While no image
  is dropped for the image byte limit, CPU rendering at that scale is
  byte-identical. Near that limit the two modes can drop different images.
  `CpuRenderer::raster_scale` returns the scale to pass, including the
  page-pixel budget. `zpdf render --backend cpu` and the WASM `render_page`
  enable it; GPU, SVG, PPTX and image extraction keep source pixels. A page of
  eight 3000×3000 scans drawn small peaks at 81 MiB instead of 320 MiB. An
  image drawn at two minified sizes is decoded twice; filtering and that
  decode count against the interpreter's time budget. (#17)
- The CPU backend and the interpreter share one footprint rule and box filter,
  `zpdf_image::box_filter_size` and `zpdf_image::box_downscale`.

### CAD font recovery

- Recover text from malformed CAD (AutoCAD/nanoCAD) fonts (#15) from evidence
  gathered while the page is interpreted, without a pre-scan. Recovery is
  bounded per operator and by a per-page validation cap, after which it is
  disabled for the page.
- A broken embedded TrueType subset whose shown glyphs have zero-length
  `loca` entries draws each such letter from another font of the page or
  enclosing Form only when that font maps the code to the identical
  `/ToUnicode` text, draws a glyph for it and declares the same width;
  positions and advances stay the original font's. Registered coverage
  stands in when no font validates.
- A show whose bytes were typeset for a Type0 font but inherit a simple font
  is shown with that Type0 font for the operator only when the bytes have the
  shape of such a leak: the Type0 font's CMap decodes every string exactly
  and every multi-byte code starts with a non-whitespace byte the simple
  font cannot draw. At least half of the codes must have been shown with
  that font under its own `Tf`, and it must draw every code (a blank glyph
  only where the code means whitespace). A show its Type0 font cannot decode
  even leniently (a trailing fragment, or no code with a CID and glyph) uses
  a simple font of the same base name shown on the page that draws every
  byte. Shows under such an override are never evidence.
- `CidCMap::exact_code` and `CidCMap::decodes_exactly` judge codespace
  membership without the lenient recovery of `next_code`.
- `InterpretStats` gains deterministic `font_repairs` and
  `font_repair_probes` counters, also reported by `describe()`.

### Behavior changes

- With a `FontProvider`, a blank glyph shown for visible `/ToUnicode` text in
  an embedded font is treated as missing and resolved through registered
  coverage. Whitespace, controls, format characters and private-use text keep
  their blank glyphs.

### Breaking changes

- `Path::elements` is no longer a public `Vec<PathElement>`. Iterating a path
  (`path.iter()`, `&path` or an owned `path`) yields segments by value. Paths
  are built with `push`, `extend`, `extend_from_path`, `From<Vec<PathElement>>`
  or `collect`; the last two store the result at its exact size. `PathElement`
  is unchanged and now also implements `PartialEq`.

  | Before | After |
  |---|---|
  | `Path { elements }` | `Path::from(elements)` or `elements.into_iter().collect::<Path>()` |
  | `for e in &path.elements { match *e { .. } }` | `for e in &path { match e { .. } }` |
  | `for e in path.elements { .. }` | `for e in path { .. }` |
  | `path.elements.len()`, `path.elements.is_empty()` | `path.len()`, `path.is_empty()` |
  | `path.elements.push(e)`, `path.elements.extend(..)` | `path.push(e)`, `path.extend(..)` (elements or `&PathElement`s) |
  | `path.elements.extend_from_slice(&other.elements)` | `path.extend_from_path(&other)` |
  | Visiting every point (bounds, transforms) | `path.points()`, `path.points_mut()`, `path.map_points(f)` |
- `InterpretStats` is `#[non_exhaustive]` and has new fields: build it with
  `InterpretStats::default()` and assign fields instead of a struct literal.

## 0.15.1 — Installable CLI and PPTX export again

### Dependencies

- Require `zip` 9.0 in `zpdf-pptx-export` (#62). Every `zip` release before
  9.0.3 has been yanked from crates.io, so 0.15.0's `zpdf-pptx-export` and
  `zpdf-cli` no longer resolve without an existing lockfile, and
  `cargo install zpdf-cli` failed. zip 9 builds unchanged with
  `deflate-flate2` only; `flate2` keeps its pure-Rust `miniz_oxide` backend and
  exported `.pptx` files are byte-identical.

### Build

- Bump `taiki-e/install-action` in the fuzz workflow (#45).

## 0.15.0 — Application fonts, glyph fallback and complete CJK CMaps

### Application fonts

- Add an optional shared `FontProvider` for validated in-memory TTF/OTF/TTC
  faces, bounded registration, PDF font aliases and memory-only substitution.
  Page and nested Form font loading share the provider; late registration
  refreshes substituted fonts without invalidating existing page caches.
- Add bounded lazy raw/zlib font packs, native and WASM registration, optional
  host download caches with pinned SHA-256 identities and offline reuse, and
  real licensed CJK rendering fixtures. Re-registering identical pack bytes
  reuses the existing pack and its decoded-byte reservation.
- One provider can be shared across rendering threads: original-glyph checks
  use read-mostly locks sharded by font identity, so parallel page
  interpretation scales as with one provider per thread.

### Glyph fallback and CJK CMaps

- Resolve missing glyphs through registered coverage while preserving PDF
  advances, vertical origins and extraction; split drawing faces and combine
  text clipping outlines. Bound page/provider decisions and refresh misses on
  registration. Honor positioned glyph y offsets in GPU rendering.
- Complete the predefined CJK CMaps from pinned Adobe resources: 84 named
  CMaps and five canonical collections with GBK2K four-byte codes, HKSCS,
  supplementary UTF-16 and canonical strings. Character codes, CIDs, Unicode
  and glyph ids stay distinct namespaces, and known Adobe collections recover
  text without `/ToUnicode`.

### Behavior changes

- An empty clip path (`W n` without a current path, or clip-mode text whose
  glyphs are all blank) now clips out later painting in the CPU and SVG
  backends, as it already did on the GPU. Clip-mode text with no outline source
  (Type 3 glyphs, no usable font program) leaves the clip unchanged.
- `LoadedFont::code_to_gid` no longer returns an unresolved character code as
  a glyph id, so an unmapped code cannot draw an unrelated glyph. Type 3 fonts
  and embedded TrueType programs without any cmap still address glyphs by code.
- For vertical writing, `TextSpan::x` is the left edge of the glyph column and
  `TextSpan::advance` its width, instead of a zero-width pen origin.

### Benchmarks

- Add `fonts`, `font_fallback` and opt-in `font_gpu` benchmarks whose workloads
  validate glyphs, placement and text before timing, and the `font_parallel`
  example for shared-provider scaling; see `docs/performance/fonts.md`.

### Build

- Pin `libc` to 0.2.189 for the Linux `zpdf-viewer-gpui` dependency chain until
  `xattr`/`async-tar` stop using the `ENOATTR` alias removed in libc 0.2.190.
  The pin does not reach published crates.

## 0.14.0 — Type 3 rendering fixes and render-performance tooling

### Type 3 rendering

- Fixed Type 3 glyph rendering used by Beamer/LaTeX slide decks. Type 3
  `/Widths` now honor the glyph `/FontMatrix`, and nested glyph streams inherit
  the document parse limits. Image-based glyphs now distinguish `/ImageMask`
  stencils from ordinary transparent images, preserve source colour, combine
  image and outer text alpha, and tint masks with the current fill colour. (#42)
- `DecodedImage` and `ImageDraw` expose an `is_image_mask` flag so backends can
  make that distinction without treating every alpha-bearing image as a stencil.

### Rendering performance

- Parsed fonts are now shared across pages that reference the same font object
  through a bounded document-level cache. Whole-document font loading dropped by
  49–92% on the large multi-page fixtures, without changing the page-level font
  API.
- Added byte-identical fast paths for 8-bit image sample decoding and `/SMask`
  alpha folding.
- Blend-group compositing and soft-mask reduction are now scoped to the region
  actually painted by the group instead of the full page, preserving pixels
  while removing redundant work.

### Render diagnostics and benchmarks

- Added opt-in `zpdf_render::StageStats` and `zpdf_content::InterpretStats`,
  GPU adapter identity, and a submitted-render path that avoids readback when
  measuring viewer-style GPU rendering.
- Fixed repeated submit-only renders so they drain the GPU queue instead of
  accumulating submissions until device memory is exhausted.
- Rebuilt the benchmark harness with checked-in corpus manifests, measured page
  classification, a versioned baseline, and CI gates for deterministic counters.

### Dependencies

- `quick-xml` 0.41 → 0.42 for `zpdf-pptx-export`. The dependency's UTF-8/string
  API transition required no call-site changes; OOXML generation is unchanged.

## 0.13.0 — PDF/X + PDF/A-3b + PDF/UA-2 validation, dependency refresh

### PDF/X-1a/3/4/6 conformance validation

- `zpdf validate` gained four PDF/X profiles (ISO 15930, best-effort rule
  engine mirroring the PDF/A validator):
  - `--profile pdfx-1a` — PDF/X-1a: PDF 1.3, CMYK/Gray/spot only (no RGB of any
    kind), no transparency, `/Trapped` required, all annotations print.
  - `--profile pdfx-3` — PDF/X-3: PDF 1.3, CMYK plus calibrated colour
    (`CalRGB`/`CalGray`/`ICCBased`), no transparency.
  - `--profile pdfx-4` — PDF/X-4: PDF 1.4–1.7, CMYK plus calibrated colour,
    transparency and layers allowed.
  - `--profile pdfx-6` — PDF/X-6: PDF 2.0-based.
  Rules: a `/GTS_PDFX` output intent with an embedded **CMYK** (`/N` = 4) ICC
  profile; all fonts embedded; every page has a `/TrimBox` or `/ArtBox` with
  `MediaBox ⊇ BleedBox ⊇ TrimBox ⊇ ArtBox` containment; no encryption;
  trailer `/ID`; no JavaScript/Launch actions; forbidden annotation subtypes
  (`3D`/`Sound`/`Movie`/`FileAttachment`); RGB colour restrictions; and
  `/Trapped` (required for X-1a/X-3, `/Unknown` disallowed for X-4). The
  report's `claimed` field carries the XMP `pdfxid:GTS_PDFXVersion` (or legacy
  `pdfx:`) identification. Read-side only — no `--pdfx` conversion yet.

### PDF/A-3b and PDF/UA-2 conformance levels

- `zpdf validate` gained two new profiles:
  - `--profile pdfa-3b` — PDF/A-3b (ISO 19005-3). All PDF/A-2b checks plus the
    associated-files rules: a document with `/Names /EmbeddedFiles` must
    reference those files from a catalog/page `/AF` array (`embedded-files-af`
    rule), and every `/AF` file specification that embeds a stream must carry
    an `/AFRelationship` (`af-relationship` rule). A PDF 2.0 header is
    non-conformant (A-3 is a PDF 1.7 family standard). Permits embedded files,
    transparency, and `FileAttachment` annotations (unlike A-1b).
  - `--profile pdfua-2` — PDF/UA-2 (ISO 14289-2). All PDF/UA-1 structural
    checks (tagged, structure tree, `/Lang`, figure alt-text, headings, role
    mapping, table structure, annotation `/OBJR`, `/StructParents`) plus a
    PDF 2.0 header requirement.
- `zpdf optimize --pdfa pdfa-3b` converts to PDF/A-3b: injects the `GTS_PDFA1`
  output intent + ICC profile, writes a `pdfaid:part=3` XMP packet, and
  **synthesizes the catalog `/AF` array** for existing `/Names /EmbeddedFiles`
  entries that lack one — patching each filespec with
  `/AFRelationship /Unspecified` — so the output passes `validate --profile
  pdfa-3b` (roundtrip parity with the A-1b/A-2b converters). A catalog that
  already carries `/AF` is left untouched.

### Dependencies

- `p256` 0.13 → 0.14, now aligned with `p384` (both on `ecdsa` 0.17 + `pkcs8`
  0.11). The bump is otherwise blocked by `rsa` 0.9 (still on `pkcs8` 0.10), so
  the PKCS#8 key loader in `zpdf-writer` now imports `DecodePrivateKey` per crate
  (`rsa::pkcs8` vs `p256::pkcs8`), and tests use `p256::Sec1Point` (0.14 dropped
  the crate-root `EncodedPoint` re-export). No behaviour change — ECDSA P-256
  sign/verify round-trips unchanged.
- `tiny-skia` 0.11 → 0.12. No call-site changes needed (the breaking
  `RadialGradient::new` signature is unused here).
- `criterion` 0.5 → 0.8 (dev-dependency, `zpdf-benches` only).
- `sha1`/`sha2` 0.11 **deferred**: they move to `digest` 0.11, but `rsa 0.9`
  (latest stable) still uses `digest` 0.10, so `Pkcs1v15Sign::new::<Sha256>`
  fails the trait bound. Revisit when `rsa 0.10` ships stable.

## 0.12.1 — Prebuilt binaries via `cargo-binstall`

### Prebuilt CLI binaries

- `zpdf-cli` now carries `[package.metadata.binstall]` so `cargo binstall
  zpdf-cli` downloads a **prebuilt binary** from the GitHub Release instead of
  compiling from source (`cargo install zpdf-cli` still compiles — crates.io
  is source-only; binstall is the binary channel).
- The `release.yml` workflow now builds for **six targets**: Windows
  x86_64-msvc, Linux x86_64-gnu + x86_64-musl + aarch64-gnu, macOS aarch64
  (Apple Silicon) + x86_64 (Intel). Linux musl is a static build (portable to
  any distro); macOS Intel cross-builds on the ARM runner via the macOS SDK.
- Archive layout matches the binstall manifest exactly: each target ships
  `zpdf-v<version>-<target>/zpdf[.exe]` inside a `.zip` (Windows) or `.tar.gz`
  (unix), attached to the Release for the tag.

## 0.12.0 — Writer-toolkit Deferred sweep + first publishable release

This is the first release whose full crate chain is publishable to crates.io
end-to-end (`cargo install zpdf-cli` works once the publish workflow runs). The
0.11.0 tag's `zpdf-writer` failed `cargo publish` verification because its
default PDF/A output-intent ICC profile was `include_bytes!`'d from a sibling
crate's test-data directory (outside the published crate); 0.12.0 bundles the
profile inside `zpdf-writer` and bumps the workspace to a self-contained,
publishable state.

### Tagged PDF: coarse retagging + PDF/UA table/OBJR checks

- `IncrementalWriter::tag_pdf` adds a coarse-grained tag structure to an
  existing **untagged** PDF: each page's `/Contents` is wrapped in a single
  `/Part <</MCID 0>> BDC … EMC` sequence, with a `/StructTreeRoot` + `/ParentTree`
  + `/MarkInfo /Marked true`, and one `/Part` element per page carrying the
  page's extracted text as `/Alt`. No-op when the document is already tagged.
  The tags are page-level only — this cannot infer paragraph/heading/table
  semantics from existing layout; use `DocumentBuilder`'s tagged APIs for
  fine-grained tags. CLI `zpdf tag <in> -o <out>`.
- The PDF/UA-1 validator gained two rules: `table-structure` (a `Table`'s
  element children must be `TR`; a `TR`'s must be `TH`/`TD`) and `annotation-objr`
  (content-bearing annotations — Widget/Link/marked-up — should be
  structure-reachable via `/OBJR`; flagged when the tree has none).

### CJK vertical writing + predefined CMap authoring

- `DocumentBuilder::embed_composite_font_vertical`: composite (Type0) fonts in
  **vertical writing mode** — `/Encoding /Identity-V`, descendant CIDFont
  `/DW2` vertical metrics (read from the font's `vhea`, default `[880 −1000]`)
  plus sparse `/W2`, and a vertical text matrix (`0 1 -1 0 x y`) in the content
  stream so glyphs advance top-to-bottom (tategaki).
- `DocumentBuilder::embed_composite_font_predefined(bytes, ordering, vertical)`:
  composite fonts using a **predefined Adobe Unicode CMap**
  (`UniGB-UCS2`/`UniJIS-UCS2`/`UniKS-UCS2`/`UniCNS-UCS2`, `-H`/`-V` variants)
  instead of Identity-H. The 2-byte content-stream code is the Unicode scalar,
  `/CIDToGIDMap` is an explicit table (not `/Identity`), and `/CIDSystemInfo`
  carries the collection's registry/ordering/supplement.
- New public types `CidEncoding` and `PredefinedOrdering` (re-exported from
  `zpdf_writer`). Identity-H authoring is unchanged. Predefined CMaps encode
  the BMP only; supplementary-plane characters fall back to `.notdef` (use
  Identity-H/V for full-plane coverage).

### PDF/A: Type0 font fallback + forbidden-annotation removal

- `rewrite_pdf --pdfa` now embeds a fallback font program on **non-embedded
  Type0/CID fonts** (previously skipped): the descendant CIDFont's
  `/FontDescriptor` gains `/FontFile2`, and the CIDFont dict gets
  `/CIDToGIDMap /Identity` + a default `/DW`. Best-effort — the program's glyphs
  need not match the original (same semantics as the simple-font fallback).
- PDF/A conversion now **strips forbidden annotations** from each page's
  `/Annots`: `3D`/`Sound`/`Movie` (all profiles), `FileAttachment` (A-1b only;
  A-2b permits embedded files), and any annotation whose `/A` action is
  JavaScript or Launch. Widget annotations (form fields) are preserved.
- The PDF/A validator gained matching rules: `annotation-subtype` and
  `annotation-action` flag forbidden subtypes and JS/Launch annotation actions,
  so a non-conforming source PDF is now correctly reported (not just fixed by
  conversion).

### RSA-PSS signature verification (RFC 4055)

- RSASSA-PSS signatures are now cryptographically verified (previously
  recognised but reported `Unsupported`). The `RSASSA-PSS-params` in the CMS
  `signatureAlgorithm` (hash / MGF1 hash / salt length) are parsed with both
  EXPLICIT and IMPLICIT context tags, then verified with `rsa`'s PSS scheme.
  Mismatched declared hash or salt length yields `Unsupported`/`Invalid` rather
  than silent coercion.

### PDF creation from scratch (`DocumentBuilder`)

- New `zpdf_writer::DocumentBuilder`: author complete PDFs without an existing
  file — pages of any size, text in standard-14 fonts, embedded TrueType fonts
  (`embed_font` / `add_text_embedded`, WinAnsi encoding), JPEG/RGB/RGBA images
  (RGBA alpha becomes an `/SMask`), and vector paths
  (`PathSegment`/`PathStyle`: move/line/curve/rect, stroke/fill/both).
- Embedded fonts are **subset automatically** at `build()` time (sparse-glyf:
  unused outlines emptied, metrics and cmap preserved — text extraction is
  unaffected). A demo embedding Arial shrank from 549 KB to 135 KB.

### Encryption on save + encrypted-document editing

- `RewriteOptions::encrypt` with `EncryptionConfig::aes256(user, owner)`
  (V5/R6, Algorithm 2.B hardened hash, `/Perms`) or `::rc4_128(user, owner)`
  (V2/R3), plus a `Permissions` bit-field. CLI:
  `zpdf optimize --encrypt aes256|rc4 --user-password … --owner-password …`.
- `IncrementalWriter::new_with_password` now updates **encrypted** documents:
  new/modified objects are encrypted with the document's existing key and the
  update trailer carries `/Encrypt` forward (previously refused).
- The parser's `Decryptor` gained the encrypt direction
  (`encrypt_stream_bytes`, `encrypt_object_strings`) and is exposed via
  `PdfFile::decryptor()`.

### True redaction

- `IncrementalWriter::redact_page(page, rects, options)`: walks the content
  stream with the tokenizer and **removes** text shows whose extent intersects
  a redaction rect, XObject/inline-image draws whose placement intersects, and
  downgrades intersecting path paints to no-ops — then drops overlapping
  annotations and (optionally) paints an opaque box. CLI `zpdf redact`.

### Annotation appearance streams

- `IncrementalWriter::add_annotation` now bakes an `/AP /N` Form-XObject
  appearance (via the same synthesizer both render backends use), so authored
  highlights/notes/shapes/free-text render in viewers that never synthesize
  appearances from geometry.

### Full document merge

- New `IncrementalWriter::append_document`: appends pages **and** merges
  document-level structures — outlines (source items spliced after the
  destination's, destinations remapped), AcroForm fields (fully-qualified name
  collisions renamed `name_2`, `name_3`, …; `/DR`/`/DA` carried when absent),
  and `/OCProperties` (OCGs + default ON/OFF visibility). `zpdf merge` uses it.

### Text extraction quality

- **Dehyphenation**: a line ending in a hyphen after a letter joins the next
  line when it starts lowercase (`coopera-\ntion` → `cooperation`; `UTF-\n8`
  and `Smith-\nJones` are left alone).
- **RTL repair**: PDF paints glyphs in visual order; maximal Hebrew/Arabic
  runs are now reversed to logical order in `spans_to_text`.

### Optimize: image downsampling

- `RewriteOptions::max_image_dimension`: box-filter halving of 8-bit
  Flate/raw DeviceRGB/DeviceGray images above the cap (predictors, palettes,
  masks, and DCT/JPX are left untouched). CLI `--max-image-dim N`.

### Signature trust chains

- New `zpdf_document::trust` module: X.509 certificate-chain verification for
  PDF signatures against **caller-provided trust anchors** (PEM bundle or DER)
  — chain building over the CMS certificate set, per-link RSA / ECDSA
  P-256/P-384 signature verification (SHA-1/256/384/512), validity-period
  checks. `Signature` now retains `cms_blob` for this. CLI:
  `zpdf signatures --trust roots.pem` → `TRUSTED (leaf → … → anchor)` /
  `UNTRUSTED` / `unsupported`. Revocation (CRL/OCSP) remains out of scope.

### Linearization

- New `zpdf_writer::linearize_pdf`: "fast web view" output per ISO 32000-1
  Annex F — linearization parameter dictionary first, first-page objects and
  xref up front, minimal hint stream, two-pass fixed-width offset patching.
  CLI `zpdf optimize --linearize`.

### PDF/A validation

- New `zpdf_document::pdfa` module: best-effort conformance rule engine for
  **PDF/A-1b** and **PDF/A-2b** — encryption, trailer `/ID`, header version
  (A-1), XMP presence + `pdfaid` identification (and the claimed
  part/conformance), `GTS_PDFA1` output intent with embedded ICC profile, font
  embedding across all page resources (Type0 descendants included), and
  forbidden features (JavaScript/Launch actions, embedded files and
  transparency groups for A-1). CLI `zpdf validate --profile pdfa-1b|pdfa-2b`
  (exit code 3 on FAIL).

### TXT, Markdown, and HTML conversion

- Added the public `convert_pdf` facade API with `ConversionMode::TextOnly` and
  `ConversionMode::Rich`. Text-only mode omits the image cache entirely; rich
  mode returns extracted text, document/page metadata, decoded raster images,
  and every placement of each unique page image.
- Added `zpdf convert` with `--format txt|md|html`, `--mode text|rich`,
  single/list/all page selection, `--struct`, password support, inferred output
  names, and configurable Markdown/HTML image-assets directories.
- HTML output is a complete UTF-8 document with safely escaped content,
  responsive light/dark styling, semantic page sections, preserved text layout,
  metadata tables, and lazy-loaded rich-mode images.
- Rich conversion writes straight-alpha PNG assets, deduplicates repeated image
  draws, and continues with text when image decode or export fails.
- Added end-to-end coverage proving that malformed images do not interrupt text
  extraction, plus CLI parsing, path escaping, and alpha-conversion tests.

## 0.10.0 — Digital signature cryptographic verification (ISO 32000-1 §12.8)

Complete public-key signature verification for PDF digital signatures, extending
the existing byte-range integrity check with full RSA PKCS#1 v1.5 and ECDSA
(P-256/P-384) cryptographic verification against embedded certificates.

### Digital signature verification

- **Byte-range integrity** (`DigestStatus`): the existing check recomputes the
  SHA-1/256/384/512 digest of the `/ByteRange` spans and compares it to the
  `messageDigest` signed attribute in the CMS blob. `Verified` = covered bytes
  intact; `Mismatch` = tampered; `Unsupported` = unverifiable (unsupported
  `/SubFilter`, out-of-range `/ByteRange`, corrupt CMS, etc.).

- **Cryptographic signature verification** (`CryptoStatus`): **new**. Verifies
  the signer's RSA (PKCS#1 v1.5, SHA-1/256/384/512) or ECDSA (P-256/P-384,
  SHA-256) signature over the CMS signed attributes using the public key from the
  first embedded certificate. `Valid` = signature verifies; `Invalid` = forged or
  corrupt; `Unsupported` = unsupported algorithm (RSA-PSS, DSA, other curves) or
  unparseable certificate/key. **Does NOT validate certificate trust chains,
  revocation (CRL/OCSP), or signing-time validity** — those require a trust store
  and network access, which are out of scope for this pure-Rust library.

- **`Signature::is_cryptographically_valid()`**: convenience method returning
  `true` only when **both** checks pass (digest `Verified` + crypto `Valid`).
  This means "the signed bytes are intact and were signed by the private key
  matching the embedded certificate" — still **not** "the signer is a trusted,
  non-revoked identity." Callers must not overstate the verdict.

- **CMS / X.509 parser** (`signature.rs` `cms` module): a minimal, bounded
  hand-written DER TLV walker for RFC 5652 CMS `SignedData` and X.509
  `Certificate`. Extracts the digest algorithm, `messageDigest` attribute, signer
  certificate CN, `SubjectPublicKeyInfo` (algorithm + key bytes), signature
  algorithm OID, signature value, and signed-attributes DER (with the `[0]`
  IMPLICIT tag rewritten to `SET` per RFC 5652 §5.4 for hashing). Rejects
  indefinite-length encoding, depth- and count-bounded, returns `Option` on
  structural anomalies (never panics). OID-based classification skips `sid`
  `issuerAndSerialNumber` SEQUENCEs robustly.

- **Public-key verification** (`signature.rs` `pk` module): RustCrypto `rsa`
  0.9 (PKCS#1 v1.5 verify), `p256`/`p384` 0.13 (ECDSA prehash verify). The
  signature is verified over the digest of the SET-encoded signed attributes.

### API

- **New fields** on `Signature`: `crypto: CryptoStatus`, `signature_algorithm:
  Option<String>` (e.g., `"RSA"`, `"ECDSA (P-256)"`), and
  `is_cryptographically_valid()` method.
- **Re-exports**: facade `zpdf` now re-exports `CryptoStatus`.
- **CLI**: `zpdf signatures` prints both the integrity and cryptographic verdicts,
  with a summary line when both pass (and an explicit "trust anchor NOT validated"
  caveat).

### Dependencies (pure Rust, no C)

- **Runtime** (in `zpdf-document`): `rsa` 0.9, `p256` 0.13, `p384` 0.13,
  `sha1`/`sha2` 0.10 with `oid` feature (supplies RSA `DigestInfo` prefixes).
- **Dev** (test-only): `rand_chacha` 0.3 for deterministic RSA-2048 key
  generation in acceptance tests.

All dependencies are pure Rust with zero C/C++ toolchain requirements, preserving
zpdf's no-C design.

### Testing

- **8 end-to-end tests** (4 existing byte-range tests + 4 new crypto tests):
  - `ecdsa_p256_signature_verifies` — real deterministic ECDSA P-256 signer,
    asserts `Verified` + `Valid`.
  - `rsa_signature_verifies` — real RSA-2048 signer (deterministic via
    `ChaCha20Rng`), asserts `Verified` + `Valid`.
  - `corrupted_signature_is_detected_as_invalid` — flip the signature value (which
    lives in the unsigned `/Contents` gap), asserts digest stays `Verified` but
    crypto becomes `Invalid`.
  - `tampered_body_fails_both_checks` — alter a signed byte in the document body,
    asserts digest `Mismatch` (and thus not cryptographically valid overall).
- The test signer builds real X.509 certificates with correct SPKIs, embeds them
  in fully-formed CMS `SignedData` blobs, and signs the actual SET-encoded signed
  attributes — a genuine end-to-end path.

### Verification

All workspace tests pass (49 tests), including the signature acceptance suite.
`cargo clippy --workspace -- -D warnings` clean. Functional smoke-testing on
synthetic signed PDFs confirms both RSA and ECDSA paths.

## 0.9.0 — Performance & robustness improvements

Comprehensive audit and optimization pass targeting rendering speed, memory usage, and security.

### Performance optimizations (2–3× faster on typical workloads)

- **Eliminated knockout group cloning** — `render_shape_cmd` now uses helper methods with alpha overrides instead of cloning entire `GlyphRun`/`ImageDraw` structs. Major win for layered/transparent PDFs.
- **CMYK color cache** — Single-entry cache in `ContentInterpreter` for repeated CMYK→RGB conversions. Achieves 90%+ hit rate on technical drawings with uniform colors (e.g., black text, cyan guidelines).
- **ColorSpace object cache** — HashMap cache keyed by `ObjectId` for resolved ColorSpace indirect references. Eliminates redundant ICC profile loads and array parsing on pages with uniform color spaces.
- **Dash pattern in-place extension** — Odd-length dash arrays now doubled via `array.reserve()` + in-place push instead of `clone()` + `extend()`. Reduces allocations by 50% for stroked drawings.
- **RenderedPage zero-copy save** — `save_png` now consumes `self` instead of taking `&self`, eliminating a 512MB pixel buffer copy on high-DPI pages (64Mpx). Save time reduced by ~50%.

### Robustness & security fixes

- **Predictor overflow protection** — Added parameter validation (`MAX_COLORS=256`, `MAX_BPC=32`, `MAX_COLUMNS=65536`) and `checked_mul()` to PNG/TIFF predictor calculations. Prevents allocation bombs from malicious PDFs attempting to overflow `usize` in `colors × bpc × columns`.
- **ObjStm safe parsing** — Replaced unsafe `as u32` casts with `u32::try_from()` in object stream parsing. Prevents silent truncation of negative or out-of-range object numbers.
- **Font cache LRU eviction** — Added capacity limit (default 256 fonts) with least-recently-used eviction policy. Bounds memory usage to ~50MB typical, preventing font-based DoS attacks from documents with hundreds of unique fonts.
- **Mesh shading NaN validation** — Added `is_finite()` checks to `/Decode` arrays in mesh shading decoding. Rejects NaN/Infinity from malformed PDFs before they corrupt rendering.

### API changes

- **Breaking**: `RenderedPage::save_png` now takes `self` instead of `&self` (consumes the page).

### Verification

All workspace tests pass (41 tests), clippy clean with `-D warnings`, functional testing confirms correct rendering on corpus PDFs.

## 0.8.0 — Document navigation & metadata: outline, destinations, page labels, links, XMP, info

A read-only data-model release, pure Rust with zero new dependencies: the
document's **navigation and metadata** surface — bookmarks, named destinations,
page labels, link-annotation targets, XMP metadata, and the information
dictionary — is now exposed through the library and CLI. These ride the same
catalog-reader + bounded name/number-tree-walk machinery the embedded-files /
output-intent / optional-content readers established.

### Outline (bookmarks) & destinations

- **Document outline** (`zpdf-document/src/outline.rs`, ISO 32000-1 §12.3.3):
  the catalog's `/Outlines` tree is parsed into a nested `OutlineItem`
  (`title`, resolved `dest`, `uri`, `open`, `children`). The walk follows
  `/First`/`/Next` with a depth cap, a per-reference visited set (the outline
  root is pre-seeded), and a global item cap, so a malformed or cyclic tree
  terminates without a hang. `/Count`'s sign (read through the resolving numeric
  accessor, so an indirect or real `/Count` is honoured) drives the `open` flag.

- **Destinations** (`zpdf-document/src/destinations.rs`, §12.3.2): a shared
  resolver turns any destination — an explicit `[page /Fit …]` array, a *named*
  destination, a `<< /D … >>` dictionary, or an indirect reference to one — into
  a `Destination { page, page_ref, view }`. The target page reference is mapped
  to a 0-based page index via the new `Catalog::page_index_of`; a bare page
  *number* (remote go-to) is range-checked against the document, so `page` never
  points past the last page. All eight view modes (`DestView`: `/XYZ` `/Fit`
  `/FitH` `/FitV` `/FitR` `/FitB` `/FitBH` `/FitBV`) are parsed, with `null`
  coordinates and a zero `/XYZ` zoom normalized to "retain current value".

- **Named destinations** are resolved from **both** registries: the modern
  `/Names /Dests` name tree (bounded by depth, a visited set, a node budget,
  and `/Limits` pruning that never hides a present key) **and** the legacy
  `/Root /Dests` dictionary still emitted by older producers. Name → name
  indirection is depth-bounded so a self-referential name cannot loop.

- **Outline targets** resolve each item's `/Dest` or its `/A` action — go-to
  (`/S /GoTo` → a destination), URI (`/S /URI` → the hyperlink), and remote
  go-to (`/S /GoToR` → the target file name).

### Page labels (`/PageLabels`)

`zpdf-document/src/page_labels.rs` (ISO 32000-1 §12.4.2) reads the catalog's
`/PageLabels` **number tree** — the printed page "numbers" a viewer shows and a
user navigates by, which are *not* the physical 0-based page indices. A document
commonly numbers front matter in lowercase roman (`i, ii, iii …`), the body in
decimals (`1, 2, 3 …`), and an appendix with a prefix (`A-1, A-2 …`); each is one
labeling *range* keyed by the 0-based index of its first page.

- Every label dictionary (Table 159) is honoured: `/S` numbering style — `/D`
  decimal, `/R`/`/r` upper/lower **roman**, `/A`/`/a` upper/lower **letters**
  (`A…Z, AA…ZZ, AAA…`); `/P` prefix; and `/St` start value (default `1`, clamped
  to `≥ 1`). An absent `/S` yields a prefix-only label with no numeric portion.
- `PageLabels::label(page_index)` returns the printed label, computing the
  numeric value as `St + (page_index − range_start)` for the covering range.
  Pages *before* the first range carry no label (`None`); ranges extend to the
  start of the next one (or end of document).
- **Bounded** like the destination readers: the number tree is flattened once
  (depth cap, per-reference visited set, node/entry budget), the `/P` prefix is
  length-capped, and a crafted `/St` beyond a sane bound falls back to a decimal
  rendering so a roman/letters label can't expand into a multi-megabyte string.

### Link-annotation targets

A `Link` annotation's navigation target is now resolved alongside its rectangle.
`Annotation` gained `dest: Option<Destination>` and `uri: Option<String>`,
populated from the annotation's `/Dest` or `/A` action by the **same resolver the
outline reader uses** — `/Dest` and go-to (`/A /S /GoTo`) → a [`Destination`],
URI (`/A /S /URI`) → the hyperlink, remote go-to (`/A /S /GoToR /F`) → the target
file name. The shared `resolve_link_target` (in `destinations.rs`) replaced the
outline's private copy, so bookmarks and links resolve identically.

- The named-destination registries are flattened **once per page** (the same
  bounded `collect_named_dests` walk), so a page of many link annotations
  resolves in O(links), not O(links × tree) — and it short-circuits cheaply when
  the document declares no named destinations.
- **CLI**: `zpdf links <file.pdf>` lists each link's rectangle and target
  (`-> p.<N>` in-document, `-> uri:<…>` external), page by page (the scan is
  page-capped so a huge document can't hang).

### XMP metadata (`/Metadata`)

`zpdf-document/src/xmp.rs` (ISO 32000-1 §14.3.2) reads the catalog's `/Metadata`
XMP packet — the RDF/XML metadata that PDF 2.0 prefers over `/Info`. The common
Dublin Core / XMP / PDF-schema properties are surfaced through `XmpMetadata`:
`title`, `creators`, `description`, `subjects`, `keywords`, `producer`,
`creator_tool`, `create_date`, `modify_date`.

- **Bounded scrape, not an XML engine.** This is deliberate: a general XML parser
  that resolves DTD entities is open to "billion laughs" entity-expansion bombs,
  and a DOM builder can blow the stack on deeply-nested input. Here **no general
  entity is ever resolved** (only the five predefined XML entities and numeric
  character references, each mapping to exactly one character), every scan is
  linear over the byte string, and each field and array is length-capped. The
  packet is decoded BOM-aware (UTF-8 / UTF-16), capped to 8 MiB.
- Handles the standard property shapes — simple element, `rdf:Alt` (preferring
  the `x-default` language), `rdf:Seq` / `rdf:Bag` arrays, and the RDF attribute
  shorthand on `rdf:Description`. The trade-off: non-standard namespace prefixes
  (not `dc`/`xmp`/`pdf`) are not recognized; in practice these are universal.
- **CLI**: `zpdf info` prints an `XMP Metadata:` block when the document carries
  a packet. `PdfDocument::metadata_bytes()` returns the raw packet for callers
  that want to run their own (hardened) XML parser.

### Document information dictionary (`/Info`)

`zpdf-document/src/doc_info.rs` (§14.3.3) reads the trailer's `/Info` —
`DocInfo { title, author, subject, keywords, creator, producer, creation_date,
mod_date, trapped }`. Text strings are UTF-16BE/PDFDoc-decoded; dates are
reported as their raw PDF date strings (no date parsing). The `/Info` reference
is read tolerantly: an indirect reference (per spec) **or** a direct dictionary
inlined in the trailer (lax producers, mirroring the direct-`/Encrypt`
tolerance) is accepted. Returns `None` when the document carries no `/Info` or
it holds no populated field.

### API & CLI

- **`PdfDocument`**: `outline()`, `named_destination(&[u8])`,
  `resolve_destination(&PdfObject)` (resolves any destination value),
  `page_labels()`, `xmp_metadata()`, `metadata_bytes()`, and `info()`. A page's
  annotations (`page_annotations()`) now carry resolved link `dest`/`uri` fields.
  `Destination`, `DestView`, `OutlineItem`, `PageLabels`, `PageLabelStyle`,
  `XmpMetadata`, and `DocInfo` are re-exported from the `zpdf` facade.
- **CLI**: a new `zpdf outline <file.pdf>` prints the bookmark tree indented,
  each line ending in `-> p.<N>` (in-document page) or `-> uri:<…>` (link); a new
  `zpdf links <file.pdf>` lists each link annotation's rectangle and target.
  `zpdf info` now also prints a `Metadata:` block from `/Info`, an `XMP Metadata:`
  block from `/Metadata`, an `Outline:` summary line, and — when the document
  defines page labels — each page's printed label (e.g. `label: iv`).

### Notes

- Pure data-model work in `zpdf-document`: no new dependencies, no C/C++, no
  parser or render-backend changes. The new readers run **only** when explicitly
  called — never during `open` or rendering — so the malformed-corpus
  open/render robustness is untouched. A small shared `obj_util` module collects
  the reference-following accessors (mirroring the proven `embedded_files`
  helpers); the embedded-files reader itself is unchanged.
- **Bounded outline resolution.** The named-destination registries are flattened
  **once per `outline()` call** into a budgeted (`MAX_NAMED_DEST_ENTRIES`) map,
  and each bookmark resolves against it in O(1). This prevents a crafted file
  (tens of thousands of bookmarks each naming a missing destination over a
  budget-sized, `/Limits`-free name tree) from multiplying the per-lookup node
  budget by the item count into a multi-billion-node walk — i.e. a wall-clock
  hang on `outline()`/`info`. The one-off `named_destination` / `resolve_destination`
  APIs keep their per-call bounded walk. A remote-go-to (`/GoToR`) `/F` filename
  given as a bare string is decoded BOM-aware (UTF-16BE when so tagged),
  consistent with the filespec-dict / `/UF` and `embedded_files` paths.
- Verified by unit tests in each module (explicit/named/legacy destinations, all
  view modes, out-of-range and indirectly-encoded page numbers, name-tree
  `/Limits` descent and cycles; outline sibling/child traversal, open/closed via
  indirect/real `/Count`, URI/go-to/remote-go-to actions incl. `/UF`-preference
  and UTF-16BE filenames, many-bookmark shared-map resolution, sibling/`/First`/
  root cycles; all `/Info` fields incl. UTF-16BE, direct-trailer-dict, string
  `/Trapped`, and empty-dict; page labels — roman/decimal/letters styles, `/P`
  prefix, `/St` offset, prefix-only ranges, unlabeled leading pages, `/Kids`
  interior nodes, cyclic kids, negative keys, and the huge-`/St` decimal fallback;
  link annotations — explicit-array / named / go-to / URI / remote-go-to targets,
  non-link annotations carrying no target; XMP — the standard property shapes,
  `x-default` selection, entity and numeric-character-reference decoding, an
  unknown-entity left verbatim (no expansion), UTF-16 BOM decode, length caps,
  and char-boundary panic guards on adversarial multibyte input) plus facade
  integration tests for the outline, named-destination, `resolve_destination`,
  page-labels, link-target, XMP, and `/Info` surfaces. Page labels additionally
  verified end-to-end against a real 400-page encrypted document (indirect number
  tree → indirect label dict, decrypted) reporting `1 … 400`, and XMP against a
  real document's packet (creators / dates / producer extracted).

## 0.7.0 — PDF 2.0 colour & attachments, annotation appearances, overprint & variable fonts

A feature release, all with zero C/C++ dependencies: PDF 2.0 NChannel colour with
`None`/`All` colorant semantics, output-intent DeviceCMYK colour management, and
embedded / associated files (`/AF` attachments); synthesized appearances for the
markup, geometric, FreeText, Text-note, Stamp, Caret and Redact annotation
families; overprint compositing (`/OP` `/op` `/OPM`); OpenType variable fonts;
heuristic table detection; and higher-fidelity GPU soft masks.

### Caret & Redact annotation appearances (PDF 2.0 `Projection` recognized)

Two more annotation subtypes now get a synthesized appearance when their producer
shipped no `/AP` stream, completing the markup/geometric family in
`zpdf-document/src/annot_appearance.rs` (an existing `/AP` is still never
overridden, and both render backends draw the synthesized form XObject with no
changes):

- **`Caret`** (ISO 32000-1 §12.5.6.11): a filled insertion-mark wedge ("‸") drawn
  in the `/RD`-inset sub-rectangle of `/Rect`, coloured by `/C` (default black; a
  present-empty `/C []` is spec-transparent → nothing is drawn). `/Sy` (the
  paragraph variant) is not distinguished — the wedge serves both.
- **`Redact`** (§12.5.6.23): the regions slated for redaction are *marked* — the
  `/QuadPoints` quads (or the whole `/Rect` when absent) filled with the interior
  colour `/IC` and outlined in `/C` (default black so an un-coloured mark stays
  visible; a present-empty `/C []` is transparent). The renderer shows the marked
  state and never removes content, so the post-redaction overlay (`/OverlayText`
  / `/RO`) is intentionally not drawn. A `/QuadPoints` outline is inset by half
  the border width (a miter offset at each corner, clamped so it can't invert a
  small quad) so the stroke stays inside the `/Rect`-equal `/BBox` the painter
  clips to, matching the `/Rect` fallback.

The PDF 2.0 **`Projection`** subtype is recognized but has no defined default
appearance, so none is synthesized (it renders from its own `/AP` if present).
Pure Rust, zero new dependencies. Verified by unit tests (caret wedge geometry,
`/RD` inset, transparent `/C`; redact `/QuadPoints` + `/Rect` fallback,
transparent `/C`, the convex-quad inset helper; Projection draws nothing) and
end-to-end CPU render tests (caret wedge, redact region fill+outline, redact
rect-fallback outline).

### NChannel colour space & `None`/`All` colorant semantics (PDF 2.0)

Separation, DeviceN and the PDF 2.0 **NChannel** colour spaces now honour the
special colorant names and NChannel's per-colorant attributes. Tint→alternate
colour conversion already worked through the DeviceN path; this adds the colorant
*semantics* the spec attaches to the colorant **names** (ISO 32000-1 §8.6.6.4
Separation, §8.6.6.5 DeviceN; ISO 32000-2 NChannel).

- **`None` produces no marks.** A Separation whose colorant is `/None` — or a
  DeviceN/NChannel whose colorants are *all* `/None` — marks nothing on the page.
  Fills, strokes, glyph runs **and `/ImageMask` stencils** (which paint in the
  current fill colour) in such a space are suppressed; text **extraction** is
  unaffected (a `/None` text run is still recovered, like invisible render-mode-3
  text). Previously these painted the tint-transform's (typically dark) colour.

- **`All` knocks out.** The Separation special colorant `/All` refers to every
  colorant (registration marks), so it is not a selective overprint: it paints
  normally (no overprint mask) rather than overprinting a single colorant.

- **NChannel `/Colorants` per-colorant overprint.** When a DeviceN/NChannel
  carries an attributes dict with `/Colorants` (each spot colorant's own
  Separation space) — or contains a `/None` that must be excluded — the overprint
  active-colorant mask (PDF 8.6.7) is computed **per input colorant**: a `/None`
  contributes no ink, a standard process name (`Cyan`/`Magenta`/`Yellow`/`Black`)
  sets its channel, a spot projects through its individual Separation transform,
  and an unclassifiable spot beside a `/None` is isolated through the whole tint
  transform (so the `/None` is still dropped). The union of these is the mask.
  This is what lets K-only or single-spot overprint mix with the backdrop while a
  `/None` channel never knocks anything out. A plain Separation/DeviceN with no
  `/Colorants` and no `/None` keeps the existing whole-transform projection
  **byte-for-byte** — the per-colorant path only engages when it can differ.

The display colour is unchanged (still the full tint transform). Suppression and
the colorant mask are decided in the interpreter, upstream of the flat display
list, so **both render backends are unchanged** and CPU↔GPU parity holds
automatically (the overprint descriptors are the same shapes the wgpu composite
already matches at 0.000%). Pure Rust, zero new dependencies. Verified by unit
tests (name capture, `/Colorants` classification, the `None`/`All` projections,
the unclassifiable-spot-beside-`None` map) and CPU end-to-end render tests
(`/None` fill/stroke invisible, all-`None` DeviceN invisible, `/ImageMask`
stencil suppressed under a `/None` fill, NChannel `/None` adds no ink under
overprint, `/Colorants` spot overprints, and a normal-spot control).

### Embedded files & associated files (attachments, PDF 2.0 `/AF`)

The library now surfaces files **stored inside** a PDF: classic embedded files
from the catalog's `/Names /EmbeddedFiles` name tree (a viewer's "attachments"),
and ISO 32000-2 **associated files** (`/AF`) attached to the document or a page,
each carrying an `/AFRelationship`. This is the mechanism PDF/A-3 and
ZUGFeRD/Factur-X use to embed an invoice's source XML, so the bytes are now
recoverable.

- **Parsing & exposure** (`zpdf-document/src/embedded_files.rs`, zero new deps):
  one `EmbeddedFile` model spans both sources — best file name (`/UF` preferred,
  then `/F`/platform names), `/Desc`, `/AFRelationship`, the embedded stream's
  `/Subtype` (MIME) and `/Params` (`/Size`, `/CreationDate`, `/ModDate`,
  `/CheckSum`), and the stream's object id. A guarded name-tree walker (depth,
  per-reference cycle, and entry-count caps) handles interior `/Kids` and leaf
  `/Names` nodes; `/AF` arrays are read from the catalog and from page dicts.
  Metadata is read off stream **dictionaries** — the payload is never decoded
  during listing.

- **API** (`PdfDocument`): `embedded_files()` (name tree), `associated_files()`
  (catalog `/AF`), `page_associated_files(page)` (page `/AF`), and
  `embedded_file_bytes(&EmbeddedFile)` — which decodes on demand through the
  parser's filter pipeline, so it respects `ParseLimits`. `EmbeddedFile` /
  `EmbeddedSource` are re-exported from the `zpdf` facade.

- **CLI:** new `zpdf attachments <file.pdf> [--extract <index|name|all>]
  [--out-dir <dir>]` lists embedded/associated files (deduplicated by embedded
  stream, merging in the `/AF` relationship) and extracts them by listing index,
  name, or `all`. Extraction is hardened: file names are **sanitized** (a
  malicious `/UF` such as `../../etc/passwd` is reduced to its basename; path
  separators, Windows-reserved characters / device names, and trailing dots and
  spaces are neutralized) and writes **never overwrite an existing file** (atomic
  create-new; a collision gets a ` (n)` suffix) — so an attachment can neither
  escape `--out-dir` nor clobber a file in it. `zpdf info` also lists attachments.

- **Lazy & non-regressing:** these paths run only when explicitly called, never
  during open or rendering, so the malformed-corpus open/render robustness is
  untouched.

### Output Intents — DeviceCMYK colour management (PDF/X & PDF 2.0)

Output intents are now parsed, surfaced, and — for CMYK — honoured. An output
intent declares the *characterized printing condition* a document was prepared
for; its `/DestOutputProfile` (an embedded ICC profile) is exactly how the
document's DeviceCMYK is meant to be interpreted. When that profile is 4-channel
(CMYK), DeviceCMYK now renders **through the profile** (the PDF/X model) instead
of the generic Adobe SWOP polynomial — so a FOGRA/GRACoL/SWOP-tagged file is
colour-managed to its own condition rather than a one-size-fits-all approximation.

- **Parsing & exposure** (`zpdf-document/src/output_intents.rs`, zero colour-
  management deps): document-level `/OutputIntents` off the catalog **and**
  ISO 32000-2 **page-level** `/OutputIntents` off the page dict (page-level
  overrides document-level). `OutputIntent` carries `/S`, the condition
  identifier/condition/info text strings, the `/DestOutputProfile` object id, and
  the profile's `/N` (read without decoding the stream). Surfaced via
  `PdfDocument::output_intents()` / `page_output_intents()`, the new
  `OutputIntent::has_cmyk_profile()` predicate, and the `zpdf info` command.

- **Colour management** (`zpdf-content`): a render-side helper
  `output_intent_cmyk_profile` picks the effective intent (page over document)
  and compiles its profile through the existing `IccCache` (failures cached, the
  media-relative-colorimetric default intent — an output intent characterizes a
  device, so it is fixed at document scope). The interpreter gained an
  `output_intent_cmyk` field + `with_output_intent_cmyk` builder. DeviceCMYK
  routes through it at a single vector/text gate (`cmyk_to_display`, covering
  `k`/`K` and the `DeviceCMYK | ICCBased(4)` arm of `components_to_rgb` — so
  `sc`/`scn`, initial colours, and Indexed/Tint-over-CMYK all follow), and for
  raster images (`Cmyk` → the profile's `Icc{4}` space; an Indexed/DeviceCMYK
  palette is baked to RGB through the profile).

- **Strict gating, no regressions:** with no usable 4-channel output intent the
  field is `None` and every conversion keeps the SWOP polynomial **byte-
  identically**. An explicitly compiled embedded ICCBased(4) colour space always
  keeps its own profile (it never reaches the gate); the output intent only
  substitutes for *DeviceCMYK*. RGB / non-4-channel / unparseable intents are
  ignored. The overprint colorant projection keeps its raw C,M,Y,K tints — only
  the display colour is rerouted. **Both render backends are unchanged** —
  conversion happens upstream in the interpreter, so the display list already
  carries colour-managed sRGB and CPU↔GPU parity holds automatically.

Pure Rust, zero new dependencies. Verified by unit tests (parsing incl.
page-level + UTF-16BE strings + RGB rejection; the four CMYK conversion sites
route through a non-SWOP profile and differ from SWOP; no-OI stays exactly SWOP;
image `Cmyk`→`Icc{4}` and Indexed-base baking) and CPU end-to-end render tests
(document-level, page-level, page-overrides-document, and RGB-intent-ignored —
each comparing the rendered pixel against the SWOP baseline).

### Overprint (PDF 8.6.7)

Overprinting is now honoured on both backends. A painting operation set to
overprint paints **only the colorants its source colour names** and leaves the
rest of the backdrop untouched — so K-only black text overprints onto a colour
without knocking it out, and one process ink laid over another *mixes* (cyan
over yellow → green) instead of replacing it.

The graphics state grew `/OP` (stroking), `/op` (nonstroking; inherits `/OP`
when absent), and `/OPM` (overprint mode), parsed in the `gs` ExtGState handler.
At each colour-set operator the interpreter also records the source colour's
**CMYK colorant projection**:

- **DeviceCMYK / ICCBased(4)** keep their four tints, and `/OPM` decides the
  active colorants — mode 0 paints all four (knockout, a no-op on a CMYK-only
  device), mode 1 paints only the nonzero ones (the classic "nonzero overprint"
  that lets 0-valued components show the backdrop through);
- **DeviceGray** maps to the black colorant `(0,0,0,1−g)`;
- **Separation / DeviceN** run their tint transform and take the resulting
  process colorants (nonzero rule, independent of `/OPM`);
- **DeviceRGB, CIE (Lab/CalRGB), ICC non-4-channel, Pattern** are additive or
  non-colorant spaces where overprint has no visible effect → treated as a
  normal paint.

The active-colorant mask plus source CMYK travel into the flat display list as a
new `Overprint { cmyk, active }` on `FillPath` / `StrokePath` / `GlyphRun`
(images and shadings are out of scope). Because the backdrop is only known at
paint time, the composite happens in the **backends**, in *naïve subtractive
CMYK*: the active channels are taken from the source, the rest read from the
backdrop, recombined, and written back. The conversions
(`zpdf_core::{rgb_to_cmyk_naive, cmyk_to_rgb_naive}`, a new mutually-inverse
pair shared by the interpreter and both backends) round-trip exactly, so an
overprint never disturbs a colorant it does not name. Overprinted content thus
renders with the textbook ink model (100 % K = pure black) rather than the SWOP
fidelity polynomial used for normal CMYK painting — a deliberate trade for
round-trip safety, documented on the conversions.

- **CPU** (the oracle): the element is rendered to a scratch buffer to capture
  its coverage·opacity, then merged onto the canvas per-pixel (mirrors the
  existing knockout-merge structure).
- **wgpu**: an overprinted fill/stroke/glyph is routed through an offscreen
  layer (forcing the layered path) and composited with a new overprint mode in
  `composite.wgsl`, which decomposes the backdrop, selects per channel, and
  recombines — the same machinery as the 16 blend modes plus a colorant mask
  and source-CMYK uniform.

Pure-Rust, zero new dependencies. Verified by CPU acceptance tests (cyan+yellow
→ green, magenta+cyan → blue, knockout default, `/OPM 0` no-op, real-valued
`/OPM 1.0`, a Separation spot colour, white-gray paints-nothing, stroke
overprint) and a GPU↔CPU parity suite (fills, partial alpha, multi-colorant
DeviceN, stroke) — all **0.000 %** differing. An adversarial multi-dimension
review hardened the edge cases: ICC-CMYK initial colour, an `active == 0` paint
(paints nothing rather than bumping a non-opaque backdrop's alpha), non-finite
tint-transform output (sanitised to 0), tiling-cell / Pattern-space colorant
reset, and overprint inside a soft-mask group now honoured on the GPU to match
the CPU oracle.

Known limitations (documented residuals): image and shading overprint are not
composited (treated as normal paint); an element that is *both* overprinting and
carries a non-Normal blend mode or `/SMask` composites against the isolated
group's backdrop rather than the page (degrades to a knockout for that rare
combination); overprint inside a knockout group falls back to plain knockout;
and, as before, the wgpu backend has no per-page time budget, so an overprint —
which routes each element through the layered path — widens the (pre-existing)
surface where a pathological page can produce many composite passes (the CPU
backend's deadline backstop still truncates such pages).

### Variable fonts (OpenType `fvar`/`gvar`)

An embedded (or substituted) **variable** font program now renders at the instance
the FontDescriptor asks for, instead of always the default master. The descriptor's
style selectors drive the OpenType variation axes:

- `/FontWeight` → `wght`,
- `/FontStretch` (name) → `wdth` (mapped to its percentage, e.g. `Condensed`→75,
  `Normal`→100, `Expanded`→125),
- `/ItalicAngle` → `slnt` (same counter-clockwise-degrees convention),
- the Italic flag → `ital`.

`LoadedFont::set_variations` records the requested axes and they are applied
(`ttf-parser`'s `set_variation`, which clamps to each axis range and honors `avar`)
before every outline/advance read. It is a **no-op for static fonts** — axes the
program does not carry are ignored — so the common, already-instanced font is
untouched; `/Widths` remain authoritative for positioning. The descriptor is found
through the Type0 indirection too (the selectors live on the descendant CIDFont).

Pure-Rust, no new dependencies (`ttf-parser`'s `variable-fonts` is a default
feature). Verified with a minimal `fvar`/`gvar` fixture (`crates/zpdf-font/tests/`):
the `wght` axis widens a glyph's outline *and* its advance (default/400 → 900), an
intermediate weight interpolates, absent axes are ignored safely, and an
end-to-end PDF with `/FontWeight 900` drives the axis through the loader
(`crates/zpdf/tests/`). An adversarial review confirmed the variation is applied
on the live simple-font advance fallback (`simple_glyph_advance`), not just the
outline, so spacing matches the rendered weight.

### GPU soft-mask fidelity (`/TR`, tiling offset, nested groups)

The wgpu backend now matches the tiny-skia CPU oracle on three ExtGState `/SMask`
cases it previously approximated or dropped. Soft masks were already rendered on
the GPU (a coverage layer pre-multiplied into the group before compositing); these
close the remaining gaps, so a soft-masked page renders identically on both
backends:

- **`/TR` transfer function**: the mask's transfer LUT (pre-sampled to 256 steps by
  the interpreter) is uploaded with the mask uniform and applied to the reduced
  coverage in `mask_apply.wgsl`, exactly as the CPU does after reading luminosity/
  alpha — including the unpainted (`/BC`) value. The GPU previously ignored `/TR`.
- **Tiling-pattern reuse `offset`**: a mask built once for a pattern cell and reused
  at every cell (the cell CTMs differ only by a page-space translation) is now
  sampled at `coord − (dx, dy)` device pixels, with reads outside the built mask
  taking the unpainted value — mirroring the CPU's `shift_plane`. The GPU
  previously drew every cell's mask at the build position.
- **Transparency group nested inside the mask group**: the mask group is now
  composited through the same layered path as the page (`composite_into`, shared by
  the page render and recursively by `apply_soft_mask`), so a `gs`/group inside a
  `/G` mask composites correctly. The GPU previously detected the nested group and
  **dropped the whole mask**, rendering the group unmasked.

An adversarial review of the change surfaced three further GPU↔CPU parity gaps,
all now closed:

- the soft-mask luminosity reduction used the W3C blend-mode weights
  `(0.30, 0.59, 0.11)` rather than the oracle's Rec.601 `(0.299, 0.587, 0.114)`;
  harmless for the usual gray/white masks but, once `/TR` was applied, a steep
  transfer over a *colored* luminosity mask amplified the ~1–2/255 coverage error
  into a ~36% pixel swing. The soft-mask `lum` now matches the oracle (the
  blend-mode `lum` in `composite.wgsl` is left at the spec-mandated weights);
- LUT indexing used WGSL `round()` (ties-to-even) where the oracle uses Rust
  `round` (ties-away); now `floor(x + 0.5)` to agree on exact `.5` ties;
- the image-upload walk descended only one mask level, so an image inside a
  *mask nested in a mask* was silently dropped; the walk is now recursive.

Pure-Rust, zero new dependencies; only the wgpu backend changed (the display-list
`SoftMask` already carried `offset`/`transfer`). Verified by a new GPU↔CPU
acceptance test (`crates/zpdf/tests/gpu_softmask.rs`: invert-`/TR`, `(+40,+40)`
offset, nested 0.6-alpha group, alpha-mask + gamma `/TR`, a colored-luminosity +
step-`/TR` regression guard, and a mask-nested-in-a-mask) — all **0.000%**
differing — with the existing `gpu_acceptance` corpus and wgpu soft-mask oracle
tests unchanged.

### Table detection

A new `zpdf-content::tables` module recovers tabular structure from a page's
extracted text spans — PDF has no table model, so this is heuristic and purely
**alignment-based** (no rendering or backend changes). It groups spans into
baseline rows, segments the page into vertical bands at large gaps, and finds
clean vertical **gutters** — x-ranges that text does not cross down the band —
as column separators; a band with two or more columns over several rows becomes
a `Table`. Ordinary prose fills the line width and so crosses any candidate
gutter, disqualifying itself, which keeps false positives low without needing
the page's ruled lines.

- **API**: `zpdf::detect_tables(&[TextSpan]) -> Vec<Table>`. A `Table` exposes
  `cells: Vec<Vec<String>>` (row-major), the `col_x` / `row_y` separator
  positions, `rows()` / `cols()` / `bbox()`, and `to_csv()` (RFC-4180) /
  `to_tsv()` / `to_delimited(char)`.
- **CLI**: `zpdf tables <file.pdf> [-p <page>] [--all] [--csv]` prints each
  detected grid as TSV (or CSV).
- **Robustness**: non-finite span coordinates are dropped at entry (a NaN would
  otherwise make the sort comparators violate a total order — a panic on Rust
  ≥ 1.81 — or stall the gutter sweepline); span/table counts are bounded. The
  618-PDF malformed corpus runs with **0 panics**.
- **Heuristics hardened by an adversarial review**: a spanning group header,
  caption, or subtotal row no longer collapses columns or drops the table
  (full-width rows abstain from the gutter vote, and the crossing tolerance
  rounds up so one over-wide row is forgiven); the prose-fill guard rejects
  3-or-more-column page layouts too (not just two); and a 3-row table with a
  single spanning interior row is accepted.
- **Known limitations** (documented in the module; all improvable with future
  ruling-line capture): wrapped multi-line cells read as separate rows; a short
  left-aligned header sitting fully to one side of a right-aligned numeric column
  can open a spurious gutter; and a table beginning immediately under multi-line
  prose with no blank line may be missed.

### Text-note icons & Stamp badges

`Text` (sticky-note) and `Stamp` (rubber-stamp) annotations that ship **no `/AP`
stream** now synthesize an appearance from their `/Name`, the same way markup,
geometric and form annotations already did. A producer that left a note or stamp
implicit previously rendered nothing; these now paint. As with the other
generators the synthesized appearance is a form XObject replayed through the
existing `/AP` path, so **both the CPU and wgpu backends draw them with no
backend change**, and it remains zero C/C++ dependencies.

- **`Text` note icons** (`zpdf-document/src/annot_appearance.rs`): `/Name`
  selects a small vector glyph drawn into a centred square within `/Rect` —
  `Note` (the spec default — a dog-eared page with text lines), `Comment`,
  `Help` (a question mark in a circle), `Insert` (an upward caret), `Key`,
  `Check`/`Checkmark`, and `Cross`; any unknown name falls back to the note. The
  glyph is tinted by `/C` (default note yellow), with `/CA` constant opacity via
  a generated `/ExtGState`.
- **`Stamp` badges** (§12.5.6.12): `/Name` is decoded into a spaced, uppercase
  label (`NotApproved` → "NOT APPROVED"; the spec default is `Draft`) drawn in
  centred Helvetica-Bold, sized to fill a rounded-rectangle border. The colour
  follows a per-name convention — green for affirmative (`Approved`, `Final`, …),
  blue for neutral (`Experimental`, `ForPublicRelease`, `SignHere`, …), red for
  cautionary (`NotApproved`, `Confidential`, `TopSecret`, `Draft`, and any
  unknown name) — overridable by `/C`, with `/CA` opacity. The interior
  is left unfilled so the page shows through, like a real stamp.
- **Bounded by construction**: generation fires only for `Text`/`Stamp` with no
  usable `/AP`; tiny rects are rejected; the decoded label keeps only
  `[A-Z0-9 ]` (so it is always a safe PDF literal needing no escaping and a name
  that strips to empty draws nothing); the rounded-rect corner radius is clamped
  to the badge; and the shared 1 MiB per-appearance content ceiling applies. The
  618-PDF malformed corpus still renders with **0 panics and 0 timeouts**.
- Verified by unit tests (icon routing for each `/Name`, the camelCase label
  decoder, per-name colour, `/C` override, `/CA` on both the shared-wrapper and
  stamp paths, the empty-`/C`-still-draws-note divergence from markup, tiny-rect
  and non-decodable-name rejection, and the radius clamp) plus an end-to-end
  render of a synthetic note/stamp page.

### Markup, geometric & FreeText annotation appearances

Annotations that ship **no `/AP` stream** are now drawn by synthesizing an
appearance from their geometry, the same way interactive form fields are. A
producer that left a markup or geometric annotation's appearance implicit (as
many non-Acrobat tools do) previously rendered nothing; these now paint. Still
zero C/C++ dependencies, and — because the synthesized appearance is a form
XObject replayed through the existing `/AP` path — **both the CPU and wgpu
backends render them with no backend changes** (GPU↔CPU agreement 0.198% on the
mixed-markup acceptance page).

- **Text markup** (`zpdf-document/src/annot_appearance.rs`): `Highlight`,
  `Underline`, `StrikeOut`, and `Squiggly` are drawn from `/QuadPoints`,
  following each quad's **true baseline orientation** rather than its
  axis-aligned bounding box — so **rotated / skewed** text markup lies along the
  baseline. Each quad is resolved (centroid-angle sort → convex order, longer
  edge pair → baseline, midpoint comparison → which edge is the bottom) into a
  baseline frame robust to either common `/QuadPoints` point ordering (Acrobat's
  `TL TR BL BR` or the spec's counter-clockwise order). Highlights composite
  with the **Multiply** blend mode (via a generated `/ExtGState`), so the marked
  text shows through — yellow over white, dark over black — matching Acrobat.
  Underline/strikeout/squiggly stroke along the oriented quad (default black when
  `/C` is absent).
- **Geometric markup**: `Square` and `Circle` (interior `/IC` fill + `/C`
  border, inset by `/RD` and half the `/BS`/`/Border` width; the circle is four
  Bézier arcs), `Line` (`/L`), `Polygon`/`PolyLine` (`/Vertices`; polygons fill
  `/IC`), and `Ink` (`/InkList`, round caps/joins).
- **Line-ending styles** (`/LE`, PDF Table 176) on `Line` and `PolyLine`:
  `OpenArrow`, `ClosedArrow`, their reversed `R…` variants, `Butt`, `Slash`,
  `Square`, `Circle`, `Diamond` (and `None`). Each ending is oriented along the
  line direction and sized from the border width; a closed head fills with the
  interior colour `/IC` when present (else stroked hollow). `/LE` is read as a
  two-name array (the second slot defaults to `None`) or a bare single name.
- **FreeText** (`/Subtype /FreeText`, §12.5.6.6): `/Contents` is laid out per
  `/DA` (font / size / colour) and `/Q` quadding — reusing the AcroForm
  text-layout engine — with an optional `/C` background, an optional border, and
  an optional `/CL` callout line carrying an `/LE` arrow. The text is wrapped in
  a `q … cm … BT … ET Q` block that translates into a box-local frame (and clips
  to the text region inset by `/RD`); `/Contents` is capped at 50 000 chars
  against adversarial input.
- **Conservative `Link` border**: drawn only when the file gives **both** an
  explicit `/C` colour **and** an explicit non-zero border width — no width-1
  default, so ordinary hyperlinks are not boxed (matching mainstream viewers).
- **Colour & opacity**: `/C` and `/IC` arrays of 1/3/4 components map to device
  gray / RGB / CMYK. A present-but-empty `/C []` is treated as spec-transparent
  (nothing drawn) rather than defaulted. The annotation `/CA` becomes an
  ExtGState constant alpha.
- **Non-regressing by construction**: generation fires only for these subtypes
  when the annotation has **no** usable `/AP` (a producer appearance is always
  kept); `Widget`/`Popup`/`Text`/`Stamp` and hidden/no-view annotations are
  untouched. Bounded against adversarial geometry — a 1 MiB per-appearance byte
  ceiling, a shared Squiggly segment budget (so quad-count × segment-count cannot
  blow up), point/quad/ink caps, a 50 000-char `/Contents` cap, a ±1e7 coordinate
  clamp, and an inverted-inset guard. The 618-PDF malformed corpus still renders
  with **0 panics and 0 timeouts** (426 OK, unchanged).
- Verified by the appearance generator's unit tests (oriented-quad baseline
  resolution including rotation and degeneracy rejection, the Multiply
  appearance, line-ending arrowheads with `/IC` fill, FreeText background/text/
  callout, transparent `/C []`, inverted-inset rejection, link-border policy,
  bounded Squiggly) plus **9 CPU end-to-end render tests** (Multiply highlight,
  oriented diamond highlight whose bbox corners stay clear, underline, square,
  line, closed arrowhead fill, polygon, FreeText background + glyphs,
  hidden-annotation suppression) and a GPU↔CPU acceptance comparison.

## 0.6.0 — interactive forms, passwords, mesh shadings & CJK/CMYK fidelity

A feature release, all with zero C/C++ dependencies: interactive AcroForm
support with generated field appearances, password-protected document
decryption (user/owner passwords), type 4–7 mesh shadings, the full predefined
CJK CMap families (Big5 / Shift-JIS / KSC / GBK / EUC-JP), and DeviceCMYK colour
fidelity.

### Password-protected documents (non-empty user/owner password)

Encrypted PDFs that require a password now open with one supplied — previously
only the empty-password case decrypted. The cryptographic core (RC4/AES-128/256,
MD5/SHA-2, the R6 hardened hash, key-derivation Algorithms 2 / 2.A / 2.B) was
already in place and tested; this wires a real password through it. Still zero
C/C++ dependencies.

- **New API**: `PdfDocument::open_with_password(data, pw)` (and
  `_and_limits`); `PdfFile::parse_with_password`; `PdfDocument::is_encrypted()`.
  A wrong password returns the new `Error::WrongPassword`; the password may be
  the **user** or the **owner** password. The default `open()` is unchanged.
- **Owner-password recovery** (`zpdf-parser/src/crypt.rs`): RC4 documents now
  authenticate the owner password too — Algorithm 7 derives the owner key,
  RC4-decrypts `/O` to recover the user password (single pass for R2, the 20
  reverse-counter passes for R≥3), then re-derives the file key via Algorithm 2.
  `authenticate_rc4` tries the password as user (Algorithm 6) then owner. V5
  (AES-256) already had the owner path; it now uses the supplied password.
- **Robustness preserved**: the empty-password default open stays lenient — an
  RC4 document whose `/U` doesn't validate under the empty password still opens
  best-effort (with a warning), so the malformed/adversarial corpus is
  unaffected. Only an explicitly-supplied non-empty password that authenticates
  as neither user nor owner raises `WrongPassword`.
- **CLI**: a `--password <pw>` flag on `info` / `dump` / `render` / `text` /
  `forms`; `render` notes when a document is encrypted and no password was given.
- Verified by new unit tests: a hand-built RC4 V2/R3-128 PDF with distinct user
  and owner passwords decrypts under **either** (owner via Algorithm 7 recovery),
  a wrong password returns `WrongPassword`, and the empty-password default open
  degrades without erroring (no corpus regression).

### Interactive forms (AcroForm)

Interactive form fields now have a field model and, crucially for a renderer,
**generated appearances** — a text or choice field whose producer left no `/AP`
stream (or set `/NeedAppearances`) is now drawn with its value, instead of
rendering blank. Still zero C/C++ dependencies.

- **Field model** (`zpdf-document/src/forms.rs`, new): walks `/Root /AcroForm
  /Fields` (with `/Kids` recursion, cycle/depth guards), resolving the tree into
  terminal `FormField`s with **fully-qualified names** (`/T` partials joined by
  `.`) and **inherited** `/FT` `/V` `/DA` `/Ff` `/Q` (PDF 12.7.3.2). Each field
  records its widget-annotation ids, its kind (`Tx`/`Btn`/`Ch`/`Sig`), value
  (string / name / multi-select list, UTF-16BE-aware), flags, `/MaxLen`, and
  `/Opt`. Exposed as `PdfDocument::acro_form()` and a new `zpdf forms <file>`
  CLI command that lists fields, types, and values.
- **Appearance generation** (`forms.rs` + `zpdf-content` annotation painter):
  for text and choice fields needing one, a form-XObject appearance is
  synthesized and painted through the existing `/AP` path (a synthetic
  `PdfStream` replayed by `do_form_xobject`, so **both CPU and wgpu backends
  render it with no backend changes**). It honors the `/DA` font / size / color
  (size `0` auto-fits height then width), `/Q` justification (left / center /
  right), and the **multiline**, **comb** (`/MaxLen` cells), and list-box layout
  modes. The `/DA` font name resolves through the AcroForm `/DR` font resources,
  falling back to a synthesized standard Helvetica (`load_form_fonts` now also
  loads inline font dicts). Content is emitted as WinAnsi single-byte text.
- **Non-regressing by construction**: generation fires only when the widget has
  no usable `/AP` *or* `/NeedAppearances` is set; an existing producer
  appearance is otherwise kept untouched. Buttons (checkbox/radio) keep their
  supplied `/AP` states — only the `/AS` selection is hardened to fall back to
  the field `/V` when `/AS` is absent. Password and push-button fields never
  generate. Bounded against adversarial forms (field-count / depth / value-length
  caps, visited-set cycle guard), consistent with the existing anti-hang budgets.
- Verified by unit tests (field-tree FQN + inheritance + widget mapping, DA
  parsing, UTF-16BE values, comb/escape helpers) and end-to-end CPU render
  acceptance tests (a text field's value rasterizes to glyphs inside its rect
  via both the `/DR` font and the Helvetica fallback; an existing `/AP` is not
  overridden).

### Mesh shadings (types 4–7)

The four mesh shading types now decode and render, completing the shading
family (`sh` and shading-pattern fills), still with zero C/C++ dependencies.

- **Type 4** (free-form Gouraud triangle mesh) and **Type 5** (lattice-form
  Gouraud mesh) — the packed vertex bit-stream is decoded MSB-first with
  per-vertex byte alignment; type 4 follows the edge-flag triangle strip
  (`f=0` starts a triangle, `f=1`/`f=2` reuse the previous triangle's `vbc`/`vac`
  side), type 5 triangulates `/VerticesPerRow` rows pairwise.
- **Type 6** (Coons patch mesh) and **Type 7** (tensor-product patch mesh) —
  per-patch byte-aligned records with the `f=1/2/3` shared-edge control-point /
  corner-colour reuse table; the Coons surface is evaluated directly as
  `S = SC + SD − SB`, the tensor surface as a bicubic over all 16 control
  points (interior points placed per the ISO §8.7.4.5.8 grid). Patches are
  tessellated into a triangle grid.
- Implemented in a new `zpdf-content/src/mesh.rs` (decoder + tessellation) plus
  a Gouraud triangle rasterizer in `shading.rs`. Meshes rasterize through the
  existing shading→image path, so **both the CPU and wgpu backends render them
  with no backend changes**. Decoded with the spec's image-`/Decode` mapping;
  with a `/Function` the single parametric value per vertex is mapped through
  the function. Vertex colours are resolved to RGB then interpolated
  (barycentric per triangle, bilinear per patch) — matching pdf.js/pdfium.
- Robustness: a 32-bit coordinate divisor computed in `u64` (no overflow), a
  first-patch-`flag≠0` guard, graceful truncation of incomplete trailing
  triangles/rows/patches, and a 2M-triangle ceiling — consistent with the
  existing anti-hang budgets. Verified by unit test vectors (hand-computed
  decode + interpolation) and CPU end-to-end render tests.

### Predefined CJK byte-encoded CMaps (Big5 / Shift-JIS / KSC / GBK / EUC-JP)

Completes the predefined-CMap support that previously covered only `GBpc-EUC`
(GB2312). The remaining legacy byte-encoded families — used by non-embedded CJK
fonts — no longer fall back to `Identity-H` (which produced wrong/blank glyphs);
they now decode correctly for both rendering and text extraction. Still zero
C/C++ dependencies.

- **New encodings**: GBK (`GBK-EUC`, `GBKp-EUC`, `GBK2K`, `GB-EUC`), Big5
  (`B5pc`, `ETen-B5`, `ETenms-B5`, `HKscs-B5`), Shift-JIS (the `*-RKSJ` family:
  `90ms`/`90msp`/`90pv`/`83pv`/`Add`/`Ext`), EUC-KR / UHC (`KSC-EUC`,
  `KSCms-UHC`, `KSCpc-EUC`), and EUC-JP (`EUC-H/V`) — each in both `-H` and `-V`
  writing modes.
- **How it works**: `CidCMap` gains a `LegacyEncoding` enum. Each encoding
  declares its codespace (so `next_code` segments mixed 1-/2-byte text — including
  the Shift-JIS single-byte half-width katakana block `0xA1–0xDF` and the EUC-JP
  SS2 kana lead `0x8E`) and a 2-byte → Unicode table. For a *substituted*
  (non-embedded) face the code is decoded to Unicode and the glyph resolves
  through the face's Unicode `cmap`; the system-font substitution already picks
  the right CJK face from the descendant's `/CIDSystemInfo /Ordering`
  (`GB1`/`CNS1`/`Japan1`/`Korea1`). 1-byte ASCII keeps a CID range for `/W` Latin
  advances; 2-byte CJK falls to `/DW` (full width), matching the `GBpc` precedent.
- **Tables**: baked, sorted `(u16, u16)` slices (binary-searchable) generated by
  `crates/zpdf-font/tools/gen_cjk_tables.py` from the Python standard-library
  codecs (`gbk`, `cp950`, `cp932`, `cp949`, `euc_jp`) — the same technique used
  for the hand-baked `gb2312.rs`, so no new runtime dependency.
- **Scope**: embedded fonts that use a predefined byte-encoded CMap (rare —
  embedders almost always re-encode to `Identity-H`) keep the existing CID path
  and are not in scope. Verified by unit tests (segmentation + decode +
  name classification per encoding) and end-to-end `text`/`render` round-trips
  for Big5, GBK, Shift-JIS (incl. half-width kana), EUC-KR, and EUC-JP.

### DeviceCMYK colour fidelity

DeviceCMYK without an ICC profile previously used the crude `(1−c)(1−k)`
conversion, which renders oversaturated, unlike a reference viewer. It now uses
the Adobe DeviceCMYK→sRGB polynomial approximation (fitted to US Web Coated
SWOP — the same one Acrobat and pdf.js use), so colours match a reference
renderer. Pure cyan goes from `(0, 255, 255)` to `(0, 185, 242)`; pure yellow
to `(255, 235, 61)`. Most visibly, **100 % K renders as a dark near-black
`(44, 46, 53)`, not pure black** — ink impurity, matching Acrobat.

- Single source of truth in `zpdf_color::cmyk_to_rgb` (inputs clamped to 0..1).
  Applies to DeviceCMYK fills/strokes, raw CMYK images (Flate/LZW, via
  `zpdf-image`, which delegates), Indexed-over-CMYK palettes, Separation/DeviceN
  tint transforms whose alternate space is DeviceCMYK, and — so the filter
  pipeline stays consistent — the Adobe-**YCCK** JPEG decode arm in `zpdf-parser`
  (`ycck_to_rgb` now recovers the true CMYK and runs the polynomial instead of
  the old `(1−c)(1−k)` ink weighting). No new third-party dependency.
- Unchanged: DeviceCMYK *with* an ICC/Default profile converts through the
  moxcms transform (already accurate). Plain Adobe-CMYK JPEGs (APP14 transform
  0/1) are still colour-converted internally by `zune-jpeg`, which has no raw-CMYK
  output arm we can intercept — a minor residual non-fidelity for that one path.
- Verified against the pdf.js coefficients, cross-checked numerically, with an
  end-to-end CMYK render whose pixels match the polynomial, and per-encoding
  YCCK unit vectors (white/black/gray/colour) against hand-computed references.

## 0.5.0 — robustness & closing the 0.4.0 limitations

Two robustness passes and a feature-completion pass since 0.4.0, all with zero
C/C++ dependencies.

### Corrupt & adversarial PDF robustness (618-file failing corpus)

A large-scale run over a 618-file corpus of malformed/adversarial PDFs
(`tests/failed/`, drawn from the PDFBOX, Ghostscript, poppler, MOZILLA, PDFIUM,
cairo, … bug trackers and fuzzers). The harness runs `zpdf info` (document open)
and then `zpdf render` per page (which could TIMEOUT or PANIC).

- **Documents that open: 166 → 426**; **render panics 13 → 0**, **render
  timeouts 110 → 0**, **open-time hangs 2 → 0**. The residual 192 are genuinely
  unrecoverable (password-encrypted, sub-400-byte truncated fragments, non-PDFs,
  and fuzzer minimizations whose page objects were deleted/corrupted — the
  source tools reject them too).
- **Document-open recovery** (`zpdf-parser`, `zpdf-document`): lenient `%PDF`
  header (missing hyphen `%PDF/DA2` / garbage version) with object-scan recovery
  when the marker is absent entirely (headerless `N G obj` fragments);
  whole-buffer `startxref` search (tolerates trailing garbage after `%%EOF`);
  stronger tail-scan recovery — `find_catalog` scans every object header +
  `/ObjStm` members, finds a catalog compressed inside an object stream,
  re-points a catalog shadowed by a later same-id object, tolerates a
  byte-flipped/absent `/Type`, validates an explicit trailer `/Root`, and opens
  the file even with no catalog; `resolve` consults the repair table for
  missing/free xref entries (new `PdfFile::find_objects_by_type` /
  `all_object_ids` / `force_repair_scan`); a document-level page fallback that
  scans for `/Type /Page` then "page-shaped" dicts when the `/Pages` tree is
  unreachable; default `/MediaBox` (US Letter); and lenient `read_dict` (skips a
  corrupt key/value, tolerates a lost `>>`, recursion-limit errors still
  propagate).
- **Render safety** (`zpdf-render-cpu`, `zpdf-content`, `zpdf-image`): a
  path-bounds sanitizer (no more tiny-skia coverage-overflow panics), a
  `catch_unwind` around `hayro-jpeg2000` (no more JPX panics), and layered
  anti-hang budgets — a 64 Mpx raster clamp, a per-page clip-mask pixel-work
  budget plus bbox-bounded clip intersection, interpreter command (500k) and
  operator (4M) ceilings, and per-page wall-clock backstops on both the
  interpret and render phases (`CpuRenderer::with_render_budget`). `info` page
  listing capped at 1000 pages.

### veraPDF corpus: 2907/2907

Running the full veraPDF test corpus (`https://labs.pdfa.org/stressful-corpus/`, 2,907 atomic
PDF/A / PDF/UA / ISO 32000 / Isartor / TWG files) surfaced five failures;
all are fixed and the corpus now renders 100% (see `tests/corpus-report.md`,
harness: `tests/corpus_run.sh`).

- **Lenient header version** (`zpdf-parser`): a malformed version after the
  `%PDF-` magic (e.g. `%PDF-a.4`) warns and assumes 1.7 instead of rejecting
  the file; `NotAPdf` now only means the magic is missing.
- **String limit raised** (`zpdf-core`): default
  `ParseLimits::max_string_length` 64 KiB → 16 MiB. ISO 32000 has no string
  limit (64 KiB is PDF/A-1's); the cap remains a configurable allocation
  guard.
- **Tiling-pattern soft-mask reuse** (`zpdf-content`, `zpdf-display-list`,
  `zpdf-render-cpu`): a cell applying an ExtGState `/SMask` used to rebuild
  the mask group per tile (interpret + shading raster), and the CPU backend
  re-rasterized the mask plane per painted command — ~100 s for a 4 KB
  corpus file. Tile CTMs differ only by translation, so the mask is now
  built once per `gs` site (rebased to the loop's middle tile, keyed by
  per-tile operator index + ExtGState id + CTM linear part) and carried by
  the new `SoftMask::offset`; the CPU backend caches the rasterized plane
  per mask identity and derives offset uses by a shift-blit. Pixel-exact on
  the corpus shape, ~25× faster.

### Closing the 0.4.0 known-limitations list

The 0.4.0 "known limitations" are now implemented (all but legacy predefined
CMap data tables, intentionally deferred), still with zero C/C++ dependencies.

- **Transparency groups** (`zpdf-render-cpu`): knockout groups (`/K true`) now
  composite each element against the group's *initial* backdrop instead of the
  accumulation of preceding elements — a per-element pass captures the element's
  *shape* (a full-opacity render) so a semi-transparent solid fill still fully
  knocks out (PDF 11.4.9). Non-isolated groups (`/I false`) with no group-level
  effect now render their elements straight onto the backdrop (the only correct
  realization that lets element blend modes inside see it); a non-isolated group
  carrying a constant alpha / soft mask / non-Normal group blend is still
  approximated as isolated. A single object carrying a blend mode / soft mask is
  treated as an isolated one-element group (was incidentally non-isolated).
- **Pattern paints on strokes and text** (`zpdf-display-list`, `zpdf-content`,
  `zpdf-render-cpu`, `zpdf-render-wgpu`): a tiling/shading pattern selected for a
  stroke now clips the pattern to the stroke outline (new `PushClipStroke`
  command; the CPU backend lifts a stroke-coverage mask, the GPU backend stamps
  the stroke tessellation into the clip stencil) instead of stroking a solid
  average colour. Text filled (or "stroked", render modes 1–6) with a pattern
  clips the pattern to the glyph outlines (built from the font program) instead
  of painting solid.
- **`/RenderingIntent`** (`zpdf-color`, `zpdf-content`, `zpdf-image`): the `ri`
  operator, ExtGState `/RI`, and image `/Intent` are parsed into the graphics
  state and threaded through `IccTransform`/`IccCache` (now keyed by intent) to
  the `moxcms` rendering intent — perceptual / relative- & absolute-colorimetric
  / saturation, with the ICC-mandated fallback order.
- **Per-CID vertical metrics `/W2`** (`zpdf-font`, `zpdf-document`,
  `zpdf-content`): the `/W2` array (list and range forms) is parsed into per-CID
  `(w1y, vx, vy)` triples and used for vertical writing-mode glyph placement,
  overriding the `/DW2` default per glyph.
- **JPX embedded ICC** (`zpdf-image`): an ICC profile carried inside a JPEG 2000
  codestream is now compiled and applied (media-relative colorimetric) instead
  of falling back to the channel count, when no PDF-level `/ColorSpace` overrides.
- **JBIG2 advanced segments** (`zpdf-parser`): generic refinement regions
  (type 22, GRTEMPLATE, TPGRON), symbol/aggregate refinement (`SDREFAGG`) and
  text-region per-instance refinement (`SBREFINE`), Huffman coding (standard
  tables B.1–B.15 + custom type-53 tables; Huffman symbol dictionaries and text
  regions, types 40–43), and pattern dictionaries (16) + halftone regions (20)
  now decode instead of rendering blank — round-trip-tested with new encoder
  helpers. (Multi-plane MMR halftones remain lightly tested; arithmetic is the
  common case.)
- **wgpu soft masks + group alpha** (`zpdf-render-wgpu`): the GPU backend now
  applies a group's constant alpha at composite time and rasterizes an ExtGState
  `/SMask` into an offscreen coverage layer (luminosity over `/BC`, or group
  alpha), pre-multiplying it into the group before compositing — validated
  pixel-for-pixel against the CPU oracle. Residual: the `/TR` transfer function,
  the tiling `offset`, nested groups inside a mask, and the `/RenderingIntent`
  for codestream-ICC JPX are not yet honored on every path.

## 0.4.0 — closing the 0.3.0 gaps

Every item on the 0.3.0 "known limitations" list is now implemented, still
with zero C/C++ dependencies. The trigger was a real-world regression report
(tests/test8: a Word-generated formula collection rendering almost no text),
which turned out to be two distinct font bugs — both fixed here.

### Highlights

- **System-font fallback** — non-embedded fonts (ArialMT, SimSun, MS Mincho…)
  now render through an installed substitute instead of dropping every glyph.
- **Tiling patterns** — real cell replication (colored and uncolored),
  replacing the mid-gray placeholder.
- **Soft masks & transparency groups** — ExtGState `/SMask` (luminosity +
  alpha, `/TR`, `/BC`) and form `/Group` compositing with group alpha.
- **Annotations** — `/AP` appearance streams are painted (12.5.5 BBox→Rect
  mapping, `/AS` states, Hidden/NoView flags).
- **Optional content** — OCG `/OFF` layers, OCMD policies and `/VE`
  visibility expressions are honored everywhere (`BDC /OC`, XObject `/OC`,
  annotation `/OC`).
- **Composite-font CMaps & vertical writing** — embedded CMap streams, the
  predefined Unicode CMap families, `Identity-V`/`WMode 1` vertical layout.
- **JBIG2 + JPEG 2000** — both filters decode (hand-rolled T.88 decoder;
  `hayro-jpeg2000`), so scanned/bitonal and JPX images stop dropping.
- **ICC color management** — ICCBased spaces convert through their embedded
  profiles via `moxcms` (vector, shading, palette and image paths).

### Fonts (`zpdf-font`, `zpdf-document`)

- **Bug fix:** `/DescendantFonts` given as an indirect reference to the array
  failed the whole Type0 font load (placeholder under the resource name —
  the main text killer in tests/test8).
- **New module `zpdf_font::system`** — scans platform font directories once
  (Windows/macOS/Linux paths + `ZPDF_FONT_DIRS`), indexing every face by
  PostScript name, full name, and family+style with bounded partial reads
  (sfnt directory + `name` table only; TTC collections enumerated per face).
  Resolution: exact PostScript match → suffix-stripped family+style
  ("TimesNewRomanPS-BoldMT" → timesnewroman + bold) → aliases
  (Helvetica→Arial, STSong→SimSun…) → CID-ordering defaults (GB1 → YaHei/
  SimSun, Japan1 → Yu Gothic/MS Gothic…) → serif/sans/mono generics from the
  FontDescriptor flags. File bytes load (and cache) only on an actual hit.
- `LoadedFont` carries a TTC `face_index`; PDF `/Widths`//`/W` stay
  authoritative for substituted fonts. Substituted composite fonts synthesize
  CID→GID through `/ToUnicode` + the substitute's Unicode cmap.
- **Composite-font CMaps** (`zpdf_font::cmap::CidCMap`): embedded CMap
  streams parse fully (codespacerange — variable 1–4-byte codes — cidrange,
  cidchar, `usecmap`, `/WMode`); the predefined Identity and
  UniGB/UniCNS/UniJIS/UniKS UCS2/UTF16 families resolve (Unicode-coded:
  code→Unicode→GID); legacy byte-encoded CMaps (RKSJ/EUC/Big5/GBK) fall back
  to Identity with a warning.
- **Vertical writing**: `WMode 1` advances by `/DW2` (default [880 −1000])
  with glyph origin centering; the CPU backend honors per-glyph y-offsets.

### Patterns & transparency (`zpdf-content`, `zpdf-display-list`, `zpdf-render-cpu`)

- **Tiling patterns (PatternType 1):** the cell content stream is replayed
  per tile (form-XObject machinery: own resources/fonts, BBox clip, state
  floor), anchored to pattern space (`base CTM · /Matrix`), honoring
  `/XStep`/`/YStep` (negative/fractional ok) over the fill's pattern-space
  bounds, clipped to the fill path. Uncolored patterns (PaintType 2) paint
  with the `scn` color — the `[/Pattern base]` underlying space is now
  retained and the cell's own color operators are ignored per spec. A
  4096-tile clamp falls back to the old gray approximation.
- **Soft masks:** ExtGState `/SMask` parses `/S` (Luminosity|Alpha), `/G`
  (interpreted at `gs` time into a nested DisplayList — geometry fixed per
  11.6.5.2), `/BC` (luminosity approximation), `/TR` (pre-sampled 256-entry
  LUT); `PushBlendGroup` gained `alpha` + `mask` fields; the CPU backend
  rasterizes the mask group offscreen (backdrop-seeded for luminosity),
  converts via Rec. 601 luma or coverage, applies `/TR`, and multiplies the
  group before compositing.
- **Transparency groups:** form `/Group /S /Transparency` pushes a real blend
  group consuming `/ca`+`/BM`+`/SMask` (reset to defaults inside per 11.6.6);
  `/I` isolation and `/K` knockout are recorded (CPU composite approximates
  non-isolated as isolated, knockout pending). The wgpu backend composites
  groups with their blend mode but does not yet apply masks/group alpha
  (tracked for Phase 3 parity).

### Annotations & optional content (`zpdf-document`, `zpdf-content`)

- **New `zpdf_document::annotation`** — `/Annots` entries resolve to
  `{subtype, /Rect, /F flags, /AS-selected /AP /N stream, /OC}`;
  `PdfDocument::page_annotations()`. The interpreter paints them after the
  page body: `/BBox` transformed by the form `/Matrix`, its bounding box
  mapped onto `/Rect` (degenerate guards), Hidden/NoView/Popup skipped.
- **New `zpdf_document::optional_content`** — `/OCProperties /D` default
  config (`/OFF`, `/ON`, `/BaseState`); `PdfDocument::oc_config()`. The
  interpreter suppresses painting inside hidden `BDC /OC … EMC` ranges
  (nesting-correct, form-recursion-safe), for XObjects with hidden `/OC`,
  and for annotations in hidden groups; OCMD `/P` AnyOn/AllOn/AnyOff/AllOff
  and `/VE` Not/And/Or expressions are evaluated. `/Properties` resource
  lookups added to `ResourceDict`. Hidden layers also extract no text.

### Image filters (`zpdf-parser`, `zpdf-image`)

- **JBIG2Decode** — new hand-rolled, zero-dependency ITU-T T.88 decoder
  (`zpdf-parser/src/jbig2.rs`): MQ arithmetic coder (passes the Annex H.2
  conformance vector), generic regions (templates 0–3, TPGDON, custom AT
  pixels; MMR via the existing CCITT G4 code), symbol dictionaries + text
  regions (all REFCORNERs, transposed, OR/AND/XOR/XNOR), striped pages,
  `/JBIG2Globals` (resolved through the filter pipeline, cycle-safe).
  Refinement/aggregation, Huffman tables and halftone regions are
  warn-and-blank. Output is packed 1-bpp PDF-polarity rows, flowing through
  the existing bitonal image path unchanged.
- **JPXDecode** — `hayro-jpeg2000` (pure Rust, `#![forbid(unsafe_code)]`):
  5/3 + 9/7 wavelets, RCT/ICT, tiling, subsampling, JP2 boxes. The parser
  passes codestreams through; `zpdf-image` sniffs them (filter name + JP2/SOC
  magic) and decodes — codestream dimensions/components are authoritative
  (`/ColorSpace`//`/BitsPerComponent` may legally be absent), `/SMaskInData`
  0/1/2 handled, JPX-encoded `/SMask` streams fold correctly.

### Color management (`zpdf-color`)

- **New module `zpdf_color::icc`** — `IccTransform` compiles embedded ICC
  profiles (gray/RGB/Lab/CMYK, v2 + v4 LUT profiles) into →sRGB transforms
  via `moxcms`; `IccCache` memoizes per profile `ObjectId` (failures cached).
  Wired through `ContentInterpreter::with_colors`: fills/strokes, shading
  LUTs, Indexed palettes (baked at resolve time) and images (one buffer-level
  transform per image; CMYK JPEGs go through profile LUTs). Unusable
  profiles keep the exact old `/N` component-count behavior.

### Validation

- Workspace test count grew from 292 to 372: tiling/soft-mask/annotation/OCG
  pixel-level acceptance tests (CPU backend, synthetic PDFs), CidCMap and
  system-font unit tests, JBIG2 round-trip fixtures anchored to the T.88
  conformance vector, byte-exact JPEG 2000 fixtures vs OpenJPEG references,
  ICC tone-curve/LUT/fallback tests. Clippy clean.
- tests/test8 (44-page Word formula collection): page text renders complete
  (was: math-only fragments); spot-checked pages 1/3/14/26 against the
  pre-change output and the embedded-font corpus PDFs for no regressions.

### Dependencies added

`hayro-jpeg2000 0.3` (JPEG 2000), `moxcms 0.8` (ICC), `tracing-subscriber`
(CLI diagnostics only) — all pure Rust.

### Known limitations (current top gaps)

- Knockout groups composite as non-knockout; non-isolated groups composite as
  isolated; the wgpu backend ignores soft masks and group alpha.
- Legacy byte-encoded predefined CMaps (90ms-RKSJ, ETen-B5, GBK-EUC…) fall
  back to Identity; per-CID vertical metrics (`/W2`) are not parsed.
- JBIG2 Huffman/refinement/halftone segments render blank (warn); JPX ICC
  profiles inside the codestream use the channel-count fallback.
- `/RenderingIntent` is ignored (media-relative colorimetric throughout).
- Stroked paths take a solid approximation of pattern paints; text filled
  with patterns paints solid.

## 0.3.0 — PDF compatibility campaign

A broad correctness and compatibility release. Starting from a garbled-text bug
report on a macOS-Quartz PDF, the whole stack was audited against ISO 32000 and
validated page-by-page against pdfium (Chromium's renderer): a 56-page sweep
across seven real-world documents (LaTeX/CJK, Quartz, scanned & encrypted books,
Word-style forms) now renders every sampled page visually equal to the
reference — and on several pages (TeX minus signs, recovered Quartz glyphs)
*better* than it.

### Highlights

- **Encryption** — AES-128 (V4/AESV2) and AES-256 (V5/AESV3 R5+R6) decryption
  with crypt-filter (`/CF`/`/StmF`/`/StrF`) support, joining the existing RC4.
  Modern encrypted PDFs (empty user password) now open and render.
- **Gradients** — axial and radial shadings: the `sh` operator and
  PatternType 2 shading-pattern fills, driven by a new PDF function evaluator
  (all four types: sampled, exponential, stitching, PostScript calculator).
- **Blend modes** — ExtGState `/BM` is now wired into the display list; all 16
  blend modes composite in both backends.
- **Spot & special color** — Separation/DeviceN tint transforms, Lab, Indexed
  palettes (fills *and* images), ICCBased `/N` resolution, and colorspace
  resources given as direct arrays (previously dropped — matplotlib/Quartz
  plots rendered gray instead of colored).
- **CropBox and `/Rotate`** — pages render at their effective crop
  (CropBox ∩ MediaBox) with page-tree-inherited rotation; scanned-book covers
  no longer render as the full untrimmed spread.
- **Quartz font fix** — embedded Type1C (CFF) simple fonts no longer remap an
  already-resolved glyph id through the font's built-in encoding (the
  double-mapping garbled virtually all text in macOS-generated PDFs), and
  glyphs the Quartz subsetter left unnamed (charset SID 0, e.g. the CMSY
  minus at code 0) are recovered by pairing them with their declared widths —
  these render blank even in pdfium.
- **Image quality** — bilinear sampling with box-filter pre-downscale (both
  backends); scanned pages stop looking jagged/broken at screen resolutions.
- **Robustness** — xref repair, hybrid `/XRefStm`, corrupt-stream salvage,
  dangling references resolve to null per spec, cycle/recursion guards
  throughout.

### Encryption (`zpdf-parser/src/crypt.rs`)

- **AESV2 (V4 R4, AES-128-CBC):** crypt-filter dictionaries parsed; separate
  stream/string ciphers per `/StmF`/`/StrF`; per-object key derivation with the
  `sAlT` extension; IV-prefixed payloads; defensive PKCS#5 unpadding.
- **AESV3 (V5 R5/R6, AES-256-CBC):** ISO 32000-2 Algorithm 2.A key derivation,
  including the R6 hardened hash; file key unwrapped from `/UE` (or the owner
  `/O`+`/OE` path as fallback).
- `/StmF`/`/StrF` = `/Identity` correctly means *no* decryption (previously
  mangled by an RC4 fallback); a direct (non-reference) `/Encrypt` dict no
  longer disables decryption; `/EncryptMetadata false` metadata streams are
  left intact.
- End-to-end fixtures (`crates/zpdf-parser/tests/fixtures/`) generated with
  pypdf validate AES-128/256 decryption through the full parse path, plus NIST
  CBC known-answer vectors.

### Parsing robustness (`zpdf-parser`)

- References to missing or free objects resolve to `null` per ISO 32000 7.3.10
  instead of failing the document; ref→ref chains are followed with a cycle
  guard.
- **Hybrid-reference files:** the trailer's `/XRefStm` cross-reference stream
  is parsed (precedence: main table > XRefStm > `/Prev` chain).
- **Object-header validation + lazy repair:** resolving an object whose header
  doesn't match the xref entry triggers a one-time whole-file object scan and
  retry — files with shifted/wrong xref offsets now render instead of silently
  reading the wrong object.
- **FlateDecode tolerance:** truncated/corrupt streams salvage the bytes
  decoded so far; raw-deflate (headerless) streams and leading garbage are
  detected and handled; decode output is capped (anti-decompression-bomb), the
  same cap now also applying to LZW and RunLength.
- ASCII85/ASCIIHex accept stray bytes and data after EOD; traditional xref
  entries parse by tokens (19-byte line endings no longer drift); xref-stream
  `/W` widths are validated (no panic on hostile values); indirect `/Filter` /
  `/DecodeParms` are resolved.

### Color (`zpdf-color`, interpreter)

- **New module `zpdf_color::function`** — evaluator for PDF function types 0
  (sampled, multilinear, 1–32-bit samples), 2 (exponential), 3 (stitching) and
  4 (PostScript calculator with the full operator set), used by tint
  transforms and shadings.
- **Separation / DeviceN** evaluate their tint transform through the alternate
  space (a 100%-tint spot color used to render *white*); without a usable
  transform the fallback is polarity-correct gray.
- **Lab** converts analytically (Lab → XYZ → sRGB; new
  `zpdf_color::lab_to_rgb`); **Indexed** palettes are applied for `sc` fills
  including Indexed-over-Lab.
- ICCBased spaces resolve `/N` (1/3/4 → Gray/RGB/CMYK); colorspace resources
  whose value is a **direct array** (not a reference) are honored; `cs`/`CS`
  reset the color to the space's initial value; `g`/`rg`/`k` update the
  tracked space. CMYK→RGB conversion is centralized in
  `zpdf_color::cmyk_to_rgb`.

### Shadings, patterns, blend modes (`zpdf-content`)

- **New module `zpdf_content::shading`** — axial (type 2) and radial (type 3)
  shading evaluation with `/Domain`, `/Extend` and spec-correct radial root
  selection, rasterized through the ordinary image pipeline so both backends
  benefit identically.
- The **`sh` operator** paints the current clip region; **PatternType 2**
  shading patterns fill paths (clipped to the path) and approximate strokes
  with the gradient's average color. PatternType 1 (tiling) renders a neutral
  mid-gray placeholder instead of solid black.
- **ExtGState `/BM`** parses all 16 blend modes; painting commands are
  bracketed in `PushBlendGroup`/`PopBlendGroup`, which both backends already
  implemented (previously dead code).

### Fonts (`zpdf-font`, `zpdf-document`)

- **Simple-font CFF mapping rework:** the CFF built-in encoding
  (charcode→GID) moved out of the glyph-outline path into `code_to_gid`'s
  resolution chain — `/Encoding` glyph names resolved against the charset are
  no longer remapped a second time. Fixes garbled text in Quartz (macOS)
  PDFs; regression-tested against the real corpus file.
- **Quartz orphan-glyph recovery:** subset glyphs named `.notdef` (SID 0) at
  GID > 0 are paired with declared-width codes that no encoding maps — e.g.
  the CMSY minus at code 0 — recovering glyphs pdfium renders blank.
- `/CIDToGIDMap` **streams** are honored for CIDFontType2 descendants;
  FontFile3 `/OpenType`-wrapped **CID-keyed CFF** gets its charset CID→GID
  map; predefined Expert charset ids are no longer misread as offsets.
- Type3 fonts resolve **indirect** `/CharProcs`/`/Encoding`/`/Widths`/
  `/FontMatrix`, and a lookup bug rendered every Type3 font with
  `FirstChar ≠ 0` blank — fixed.
- TrueType cmap fallbacks: `0xF000|code` retry on (3,1) subtables for symbolic
  fonts and a glyph-name→MacRoman→(1,0) detour. Type1 `/FontMatrix` honors the
  full six-tuple (dvips slant/extend).

### Images (`zpdf-image`)

- 1-bpc DeviceGray polarity fixed (bitonal images rendered as negatives);
  2/4-bpc expansion and 16-bpc support added.
- `/Decode` arrays honored for Gray/RGB/CMYK/Indexed images.
- **SMask pipeline:** masks decode through the full image path (DCT, predictors,
  any bit depth, `/Decode`), resample bilinearly when sized differently from
  the image (previously dropped), and RGB is premultiplied at fold time
  (transparent regions no longer bleed).
- `/Mask` support: stencil-mask streams and color-key arrays (applied to raw
  samples before color conversion).
- Indexed palettes and ICCBased `/N` resolved by the interpreter and passed in
  via the new `ResolvedColorSpace` API; CMYK JPEG handling verified against an
  Adobe-APP14 fixture.

### Text & content interpretation (`zpdf-content`)

- **Text render modes:** mode 3 (invisible — the OCR-overlay case) and mode 7
  no longer paint; stroke modes approximate with the stroke color. Text rise
  (`Ts`) is applied to glyph placement.
- **Form XObjects:** the form's full `/Resources` (xobjects, gstates,
  colorspaces, patterns, shadings) now shadow the page's (previously only
  fonts); `/BBox` clips the content; unbalanced `q`/`Q`/`W` inside a form can
  no longer corrupt page-level state (state-stack floor + clip rebalancing);
  recursion is depth-limited. Form streams decode through the decrypting,
  filter-ref-resolving path.
- Inline-image `/CS` names resolve against the page's colorspace resources;
  `Tf` with an unresolvable font no longer leaves the previous font active.

### Document structure (`zpdf-document`)

- **CropBox:** new `PdfPage::effective_box()` (CropBox ∩ MediaBox, normalized,
  with fallbacks) is used by the CLI and viewer as the render rect; both
  backends honor a nonzero rect origin.
- `/Rotate` and `/Resources` are **inherited** through the page tree (PDF
  Table 31), joining MediaBox/CropBox; the in-flight page-rotation support
  applies the inherited value.
- Page-tree walks are cycle- and depth-guarded, tolerate missing `/Type`, and
  resolve indirect box arrays; dangling/null kids are skipped with a warning.
- Page `/Annots` are parsed into `PdfPage::annots` (rendering of appearance
  streams is future work).

### Rendering backends

- **Thin strokes** clamp to a 1-device-pixel hairline (pdfium semantics) in
  both backends; the wgpu backend's zero-width strokes rendered nothing —
  fixed.
- **Image sampling** is bilinear in both backends, with a box-filter
  pre-downscale below 0.5× on the CPU (scanned pages no longer break thin
  strokes when minified).
- **Dash patterns** are rendered: tiny-skia native on the CPU; flattened into
  solid sub-segments before tessellation on the GPU (shared helper in
  `zpdf_render::dash`).
- CPU clip masks are anti-aliased; raster dimensions use `ceil` (output sizes
  now match pdfium exactly — e.g. 910×1287 at 110 DPI for A4).

### Validation

- 56-page render sweep across the seven-document test corpus compared
  page-by-page against pdfium: all sampled pages visually match; ten
  previously-defective pages verified fixed; no regressions.
- Workspace test count grew from 168 to 292 (new unit tests across parser,
  crypt, color, content, image, font, document, render crates plus
  encrypted-PDF and Quartz-font integration fixtures); clippy clean.
- An adversarial review pass of the new shading/function/interpreter code
  found and fixed three bugs before release (radial root fallback, PostScript
  stack-top results, form `Q`-imbalance state corruption).

### Known limitations (current top gaps)

- Tiling patterns paint a neutral mid-gray placeholder (no cell replication).
- ExtGState `/SMask` soft masks and transparency-group isolation/knockout are
  not yet emitted.
- Non-embedded CJK fonts render no glyphs (system-font fallback planned).
- Annotation appearance streams (`/AP`) are parsed but not painted.
- JBIG2Decode and JPXDecode filters are unsupported (affected images drop).
- Optional-content groups (layers) always render; non-Identity CMaps and
  vertical writing are unsupported; ICC profile data is not color-managed
  (component-count fallback).

### Dependencies added

`aes 0.8`, `cbc 0.1`, `sha2 0.10` (RustCrypto, pure Rust) — AES decryption.

## 0.2.0 — wgpu GPU rendering backend

This release adds a complete, GPU-accelerated rendering backend (`zpdf-render-wgpu`)
that renders the same `DisplayList` as the CPU renderer and matches it pixel-for-pixel
within a <1% tolerance. It also fixes two rendering bugs surfaced while validating
the backend against real-world documents.

### Highlights

- **New `wgpu` GPU backend** implementing the full `RenderBackend` contract — fills,
  strokes, clips, text (outline + Type3), images, and transparency groups.
- **`--backend wgpu`** flag on the `render` CLI command (behind the `gpu` feature).
- **Interactive viewer** example (`zpdf-render-wgpu`, winit) for pan/zoom/page-flip.
- **CI acceptance harness** that renders a synthetic corpus through both backends and
  asserts GPU↔CPU parity at <1% differing pixels.
- **Two correctness fixes** (see below) affecting text layout and viewer display.

### GPU backend (`zpdf-render-wgpu`)

Built milestone by milestone, each verified against the tiny-skia CPU renderer (the
correctness oracle) with the existing `zpdf compare` tool:

| Area | Detail |
| --- | --- |
| Headless context | `Instance`/`Adapter`/`Device`/`Queue` via `pollster`; MSAA-4x + `Stencil8` negotiated; texture-dim limit raised to the adapter max. |
| Render target | Offscreen MSAA color + resolve + `Stencil8`; `copy_texture_to_buffer` → map → padding-stripped RGBA8 readback (256-byte row alignment). |
| Fills & strokes | `lyon` tessellation in device-pixel space; non-zero / even-odd fill rules; caps/joins/miter; dashes intentionally ignored (matches the CPU oracle). |
| Clipping | Stencil-based; nested clips via `IncrementClamp`; `PopClip` rebuilds the stencil. |
| Text | **Vector-fill baseline** — glyph outlines tessellated at the CPU's exact coordinates (correct by construction); Type3 glyphs interpreted as sub-display-lists. |
| Images | Per-image `Rgba8Unorm` texture + bind group; the `render_image` affine baked into quad vertices; nearest sampling; clip-tested. |
| Blend groups | Offscreen layer stack with per-group compositing; all 16 PDF blend modes via the W3C premultiplied formula. |
| Coordinate system | Single page→NDC transform reproducing the CPU's `(x·scale, (page_height−y)·scale)` with the `ctm_flips_y` heuristic and an f32→f64→f32 precision rule. |

**Validation.** All synthetic corpus cases pass <1%. The three real-world reference
PDFs render at 0.35–0.58% (page 1). A 62-page CJK document renders 52/62 pages at
<1%; the remaining dense-CJK pages sit at 1.0–1.4% — see *Known limitations*.

### CLI

- `render … --backend [cpu|wgpu]` selects the renderer (default `cpu`). `wgpu` requires
  building the CLI with `--features gpu`.
- Both backends now save through one shared PNG path, so output is identical apart from
  the renderer.

### Fixes

- **Indirect `/Widths` not resolved (text over-spacing).** Font-width parsing did not
  resolve `/Widths` and `/W` when they were *indirect references* (the form pdfTeX/LaTeX
  emits). Every glyph fell back to a 1-em default width, so text rendered uniformly
  over-spaced ("H a u s a u f g a b e"). The width parsers now resolve a reference before
  reading the array. *Affects CPU rendering, GPU rendering, and text extraction* (glyph
  advances also position extracted text spans).
- **Viewer washed out / too bright (sRGB double-encode).** The example viewer configured
  its surface with the default (sRGB) format, so blitting the already-gamma-encoded page
  bytes re-applied gamma on store and brightened the image. The viewer now selects a
  non-sRGB surface format for a 1:1 blit. *Viewer-only — the core renderer's pixels were
  always correct.*

### Known limitations

- **Dense CJK text AA.** tiny-skia uses analytic anti-aliasing; the GPU uses 4× MSAA.
  On glyph-dense CJK pages the per-edge-pixel difference can exceed the threshold-16 gate
  (~1.0–1.4% of pixels), though the text renders correctly. 8× MSAA was evaluated and made
  the match *worse* (a blend-space mismatch), so 4× is used. These pages pass at
  threshold ~24–32.
- **Transparency groups are dormant.** The content interpreter does not yet emit
  `PushBlendGroup`/`PopBlendGroup` (no `/BM` or transparency-group handling), so blend
  groups don't arise from real PDFs on *either* backend. The GPU implementation is ready
  for when interpreter support lands; it's validated programmatically.
- **Not implemented (intentionally deferred):** draw-call batching (immediate mode is
  correct and fast enough), an R8 glyph atlas (the vector baseline is a better AA match),
  GPU timing telemetry, and soft masks.

### Dependencies added

`wgpu 29`, `lyon 1`, `pollster` (GPU backend); `winit 0.30` (viewer example only — a
dev-dependency, never linked into the library or CLI).
