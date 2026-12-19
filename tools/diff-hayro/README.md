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
  --jobs 3
```

Outputs:
- `<out-dir>/report.tsv`: per-file status (`ok`, `error`, `panic`, `timeout`,
  `signal`, `reused`), completeness flag, wall-clock milliseconds, dimensions,
  diff metrics, and relative montage path.
- `<out-dir>/montages/*.png`: `[zpdf | hayro | diff]` triage montages for every
  page whose `diff_fraction` exceeds `--montage-threshold`.

Pass `--reuse-hayro <dir>` to reuse previously rendered `hayro` PNGs across
iterations, and `--keep-renders` to retain raw per-engine PNGs under
`<out-dir>/renders/`.

> Note: because `hayro-syntax` enables `flate2`'s `zlib-rs` feature, Cargo
> feature unification inside this detached binary applies it to `zpdf` as well.
> Read timings from `run_corpus.py` as rough ratios rather than microbenchmarks.
