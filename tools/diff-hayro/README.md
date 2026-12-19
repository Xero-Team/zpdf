# `diff-hayro` — Detached `zpdf` vs `hayro` Differential Render Harness

Detached developer tooling (Issue #186) that renders PDF pages with both `zpdf`
and `hayro` (`0.9`), measures pixel divergence after compositing onto white, and
drives corpus-wide comparisons with per-file timeouts, memory caps, TSV reports,
and triage montages.

`tools/diff-hayro` is explicitly excluded from the root Cargo workspace so
`hayro` never enters `zpdf`'s normal dependency graph or workspace `Cargo.lock`.

## Building

```bash
cargo build --release --manifest-path tools/diff-hayro/Cargo.toml
```

The corpus driver's `--build` option uses the executable path reported by
Cargo, including when `CARGO_TARGET_DIR` points to a shared directory.

## Subcommands

### `render`

Render a single page (default: page 1) to PNG composited onto white:

```bash
tools/diff-hayro/target/release/diff-hayro render zpdf  sample.pdf zpdf.png  72 [--page 1]
tools/diff-hayro/target/release/diff-hayro render hayro sample.pdf hayro.png 72 [--page 1]
```

Prints a single machine-readable summary line:

```text
engine=zpdf page=1 complete=true width=612 height=792 ms=4.120
```

For zpdf, `complete=true` requires complete interpretation and no paint
skipped due to the CPU renderer's time budget. A partial PNG remains
available for comparison and is excluded from the complete-page count.
If the page would exceed zpdf's pixel limit at the requested DPI, the
render fails and the driver skips the comparison. Lower `--dpi` for both
engines and retry.

### `diff`

Composite two PNGs onto white and report the fraction of pixels whose largest
RGB channel delta strictly exceeds `--threshold` (default `48`):

```bash
tools/diff-hayro/target/release/diff-hayro diff zpdf.png hayro.png [--threshold 48] [--montage triage.png]
```

When `--montage` is set, writes a 3-panel `[zpdf | hayro | diff]` PNG where
diverging pixels (`max(|Δr|, |Δg|, |Δb|) > threshold`) are highlighted in red
and sub-threshold non-zero deltas in amber.

## Corpus Driver (`run_corpus.py`)

Runs both engines in isolated subprocesses over one or more files/directories
using only the Python 3 standard library:

```bash
python3 tools/diff-hayro/run_corpus.py tests/corpus tests/failed \
  --build \
  --out-dir /tmp/diff-hayro-run \
  --dpi 72 \
  --timeout 30 \
  --mem-limit-mib 3072 \
  --montage-threshold 0.05 \
  --keep-renders \
  --jobs 3
```

Each render, comparison and montage gets its own timeout and memory limit.
The default limit is 3072 MiB per subprocess. The launcher sets `RLIMIT_AS`
before starting the binary. On macOS the driver instead samples resident
memory with `ps` about every 50 ms and stops a process over the limit. This
can miss brief peaks. If the limit cannot be set or monitored, the operation
fails. Use `--mem-limit-mib 0` to explicitly disable the limit.

### Reading the report

`<out-dir>/report.tsv` records each engine's status, timing and dimensions,
the zpdf completeness flag, pixel counts and a relative montage path. The
`file` label can repeat. The `artifact_id` uses the PDF stem and a hash of its
resolved path to distinguish same-named inputs across parallel jobs.

Only rows with `diff_status=ok` count as compared. A failed comparison sets
`diff_error` and leaves both render results intact. A skipped comparison
means a render failed. The driver writes a three-panel PNG in
`<out-dir>/montages/` when `diff_pixels / total_pixels` strictly exceeds
`--montage-threshold`, even when the displayed fraction rounds to the cutoff.
If the montage fails, `montage_error` records why and the metrics remain valid.

### Reusing Hayro renders

`--keep-renders` retains both PNGs under `<out-dir>/renders/`. A complete
Hayro render also gets a `.png.json` sidecar. Pass
`--reuse-hayro /tmp/diff-hayro-run/renders` on a later run to reuse it.
The driver checks the engine, absolute PDF path, page, DPI and SHA-256 hashes
of both the PDF and PNG. All three accepted names (`<artifact_id>.hayro.png`,
`<artifact_id>.png` and `<pdf-stem>.png`) require matching metadata next to
the PNG. Missing or stale metadata causes a fresh render. Retrying a retained
render invalidates the previous sidecar before starting Hayro.

> Note: because `hayro-syntax` enables `flate2`'s `zlib-rs` feature, Cargo
> feature unification inside this detached binary applies it to `zpdf` as well.
> Read timings from `run_corpus.py` as rough ratios rather than microbenchmarks.
