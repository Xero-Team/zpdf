# cargo-fuzz harness for zpdf

This directory contains a **libFuzzer-based fuzz harness** for zpdf's untrusted-input surfaces. Twelve targets cover lexing, object parsing, stream filters, content tokenization, whole-file parsing, image decoding (including JPEG 2000), page interpretation, CMaps, embedded fonts, PDF functions, CMS/X.509 signatures, and full-document rewriting.

## Quick start (Linux / macOS)

```bash
# Install nightly and cargo-fuzz (one-time):
rustup toolchain install nightly
cargo install cargo-fuzz

# List targets:
cargo +nightly fuzz list

# Build all targets (instrumented):
cargo +nightly fuzz build

# Run any target (e.g. 60 seconds):
cargo +nightly fuzz run lexer -- -max_total_time=60 -timeout=10
cargo +nightly fuzz run object_parser -- -max_total_time=60 -timeout=10
cargo +nightly fuzz run filters -- -max_total_time=60 -timeout=10
cargo +nightly fuzz run content_tokenizer -- -max_total_time=60 -timeout=10
cargo +nightly fuzz run parse_pdf -- -max_total_time=60 -timeout=10
cargo +nightly fuzz run image -- -max_total_time=60 -timeout=10
cargo +nightly fuzz run interpret_page -- -max_total_time=60 -timeout=10
cargo +nightly fuzz run cmap -- -max_total_time=60 -timeout=10
cargo +nightly fuzz run font -- -max_total_time=60 -timeout=10
cargo +nightly fuzz run function -- -max_total_time=60 -timeout=10
cargo +nightly fuzz run signature -- -max_total_time=60 -timeout=10
cargo +nightly fuzz run rewrite -- -max_total_time=60 -timeout=10

# Longer runs for CI or overnight:
cargo +nightly fuzz run parse_pdf -- -max_total_time=3600 -timeout=10
```

Any crash or hang is saved to `artifacts/<target>/`. Reproducing a crash:
```bash
cargo +nightly fuzz run <target> artifacts/<target>/crash-<hash>
```

## Targets

### 1. `lexer`
Drives `Lexer::next_token` in a loop until EOF or error. Covers number/string/name/dict/array tokenization, the container-nesting depth guard, whitespace/comment skipping, and malformed token recovery. Panics if the lexer makes no forward progress or exceeds its token budget so livelocks fail the target.

**Invariant:** never panic, never hang (every input must make forward progress and terminate in a bounded number of tokens).

### 2. `object_parser`
Calls `ObjectParser::parse_indirect_with_id(0)` on arbitrary bytes (comparing borrowed and shared storage paths). Exercises the `<num> <gen> obj … endobj` header, `N G R` ref promotion, and **stream body extraction**: `/Length` trust vs. `endstream` scan, EOL stripping, and the `max_stream_bytes` guard.

**Invariant:** never panic, never hang, and respect the stream-size limit on large or malicious `/Length`.

### 3. `filters`
Feeds `zpdf_parser::filters::decode_stream_with_limits` with tight `ParseLimits` and a synthetic stream dictionary supporting 1–3 stage `/Filter` chains (both single names and arrays), per-filter `/DecodeParms`, Flate/LZW PNG/TIFF predictors, varied CCITT `/Columns` and flags, and inlined `/JBIG2Globals`.

`/JPXDecode` is intentionally excluded here because `decode_stream_with_limits` passes JPX codestreams through unchanged; JPEG 2000 decoding is covered by the `image` target below.

**Invariant:** never panic, never hang, never over-allocate past `ParseLimits`.

### 4. `content_tokenizer`
Drives `ContentTokenizer::next_token` until `None`. Covers the operator/operand scanner that feeds the interpreter, including the inline image (`BI … ID … EI`) length scan. Panics if the token budget is exhausted so livelocks fail the target.

**Invariant:** never panic, never hang.

### 5. `parse_pdf`
End-to-end whole-file parse: `PdfFile::parse_with_limits` on arbitrary bytes, then resolves every object and pulls every stream's decoded data (comparing shared and owned paths). Drives header detection, xref-table/xref-stream/object-stream parsers, tail-scan recovery, lazy decoding, and the full filter + decryption pipeline.

**Invariant:** never panic, never hang, never over-allocate.

### 6. `image`
Drives `zpdf_image::decode_image_xobject_resolved_with_limits` with tight `ParseLimits` (`max_image_pixels = 256×256`). Covers JPEG 2000 (`/JPXDecode` via `hayro-jpeg2000`, including `/SMaskInData` and Indexed JPX), `/DCTDecode`, 1-bit `/ImageMask` stencils, and raw sampled images across `DeviceGray`, `DeviceRGB`, `DeviceCMYK`, `Lab`, and `Indexed` colour spaces and 1/2/4/8/16 bpc.

**Invariant:** never panic, never hang, never over-allocate past `ParseLimits`.

### 7. `interpret_page`
End-to-end document open (`PdfDocument::open_with_limits`) and page interpretation (`zpdf::interpret_page_with_cache`) on up to 4 pages, plus document metadata, outlines, AcroForm, XMP, and structure tree queries. Reaches fonts, images, PDF functions, colour spaces, shadings, annotations, and optional content together.

**Invariant:** never panic, never hang, never over-allocate past `ParseLimits`.

### 8. `cmap`
Drives `zpdf_font::cmap::ToUnicodeMap::parse` and `CidCMap::parse` on arbitrary bytes and exercises code lookups and decoding against the parsed tables.

**Invariant:** never panic, never hang, never over-allocate.

### 9. `font`
Drives `zpdf_font::LoadedFont::new_with_data` across `TrueType`, `Type1`, and `Type0CidType2` (covering TTF, OTF/CFF, raw CFF, and Type 1 PFB/PFA) and extracts glyph outlines via `LoadedFont::glyph_outline`.

**Invariant:** never panic, never hang, never over-allocate.

### 10. `function`
Drives `zpdf_color::PdfFunction` parsing and evaluation across Type 0 (Sampled), Type 2 (Exponential), Type 3 (arbitrary indirect PDF object graph), and Type 4 (PostScript calculator), evaluating each parsed function over boundary and non-finite inputs.

**Invariant:** never panic, never hang, never over-allocate.

### 11. `signature`
Drives `zpdf_document::trust::{parse_trust_anchors, verify_certificate_chain}` and embeds arbitrary CMS bytes as `/Contents` in a minimal signed PDF passed to `zpdf_document::signature::parse_signatures` (covering DER/CMS parsing, `SignerInfo` matching, digest and RSA/ECDSA verification, timestamp detection, and offline CRL revocation).

**Invariant:** never panic, never hang, never over-allocate.

### 12. `rewrite`
Parses arbitrary bytes with `PdfFile::parse_with_limits`, runs `zpdf_writer::rewrite_pdf`, and reparses the rewritten output with `PdfFile::parse_with_limits`.

**Invariant:** never panic, never hang, never over-allocate.

## Corpora

Seed inputs are committed under `seeds/<target>/` and copied into the working `corpus/<target>/` (git-ignored — the fuzzer grows it) by CI, or by hand on a fresh checkout:

```bash
for t in lexer object_parser filters content_tokenizer parse_pdf image interpret_page cmap font function signature rewrite; do
  mkdir -p corpus/$t && cp -n seeds/$t/* corpus/$t/ 2>/dev/null || true
done
```

## Windows (MSVC) limitation

cargo-fuzz relies on **libFuzzer's coverage instrumentation**, which on Linux emits ELF section markers `__start___sancov_pcs` / `__stop___sancov_pcs`. On Windows/MSVC, those symbols don't exist (they're linker-generated on ELF), and the MSVC linker fails with unresolved externals. Additionally, AddressSanitizer runtime DLLs aren't shipped with rustup's Windows toolchains.

**Workaround for Windows developers:**
- Use **Windows Subsystem for Linux (WSL 2)** with a Linux nightly toolchain.
- Or defer fuzzing to CI (Linux runners work out of the box).

The targets **type-check and compile** on Windows in dev mode (`cargo check --manifest-path fuzz/Cargo.toml` succeeds), so the code itself is portable — only the instrumented fuzzing binary requires Linux or macOS.

## CI integration

`.github/workflows/fuzz.yml` runs all twelve targets on `ubuntu-latest`, one matrix job per target (`timeout-minutes: 30`, libFuzzer `-timeout=10`):

- **Nightly** (scheduled): 15 minutes per target.
- **Push to main/staging** touching `fuzz/` or any fuzzed crate: 90-second smoke test.
- **Manual dispatch**: configurable seconds per target (default 300).

The working corpus is persisted between runs with `actions/cache` (keyed per target), so each night builds on the coverage the last one grew. A crash or hang fails the job and uploads `fuzz/artifacts/<target>/` as a `fuzz-artifacts-<target>` artifact; download it and reproduce locally with `cargo +nightly fuzz run <target> artifacts/<target>/<file>`.

## Design notes

### Why a detached workspace?

The fuzz harness is its own Cargo workspace (the `[workspace]` table in `fuzz/Cargo.toml` and `exclude = ["fuzz"]` in the root) so the nightly-only, sanitizer-instrumented build **never contaminates** normal `cargo build`/`test`/`clippy`. The root workspace sees `fuzz/` only as a directory to ignore.

### Zero unsafe code

zpdf's parser and library crates contain **no unsafe blocks**. The fuzzer's primary value here is catching:

- **Panics** (e.g. unwrap on malformed input, integer overflow)
- **Hangs** (e.g. unbounded loops, exponential predictor expansion)
- **Excessive allocation** (e.g. malicious `/Length` bypassing guards)

libFuzzer's coverage guidance is still valuable even without ASAN: it explores branches and finds code paths unit tests miss.

## Further reading

- [cargo-fuzz book](https://rust-fuzz.github.io/book/cargo-fuzz.html)
- [libFuzzer documentation](https://llvm.org/docs/LibFuzzer.html)
- [Rust Fuzz project](https://github.com/rust-fuzz)
