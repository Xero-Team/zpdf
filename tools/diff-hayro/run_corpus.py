#!/usr/bin/env python3
"""Drive the detached `diff-hayro` binary over a PDF corpus.

Renders one page (default: page 1) of each discovered PDF with both `zpdf` and
`hayro` under a per-invocation wall-clock timeout and optional address-space
cap, diffs the rendered PNGs after compositing onto white, writes a TSV report,
and saves `[zpdf | hayro | diff]` triage montages for pages whose diverging
pixel fraction exceeds `--montage-threshold` (default: 0.05).
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
import hashlib
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time
from typing import Iterable, Sequence

try:
    import resource
except ImportError:  # pragma: no cover - Windows
    resource = None  # type: ignore[assignment]

SCRIPT_DIR = Path(__file__).resolve().parent
TSV_COLUMNS = (
    "file",
    "zpdf_status",
    "zpdf_complete",
    "zpdf_ms",
    "zpdf_dims",
    "hayro_status",
    "hayro_ms",
    "hayro_dims",
    "diff_fraction",
    "diff_pixels",
    "total_pixels",
    "mean_abs_delta",
    "max_delta",
    "montage",
    "zpdf_error",
    "hayro_error",
)


@dataclass
class EngineResult:
    status: str  # ok | error | panic | timeout | signal | reused
    complete: str = ""
    ms: str = ""
    dims: str = ""
    error: str = ""


@dataclass
class CorpusRow:
    rel_file: str
    zpdf: EngineResult
    hayro: EngineResult
    diff_fraction: str = ""
    diff_pixels: str = ""
    total_pixels: str = ""
    mean_abs_delta: str = ""
    max_delta: str = ""
    montage: str = ""

    def to_tsv_line(self) -> str:
        fields = (
            self.rel_file,
            self.zpdf.status,
            self.zpdf.complete,
            self.zpdf.ms,
            self.zpdf.dims,
            self.hayro.status,
            self.hayro.ms,
            self.hayro.dims,
            self.diff_fraction,
            self.diff_pixels,
            self.total_pixels,
            self.mean_abs_delta,
            self.max_delta,
            self.montage,
            self.zpdf.error,
            self.hayro.error,
        )
        return "\t".join(_sanitize_tsv(value) for value in fields)


def _sanitize_tsv(value: str) -> str:
    return " ".join(value.replace("\t", " ").splitlines()).strip()


def parse_kv_output(stdout: str) -> dict[str, str]:
    """Parse the final whitespace-delimited key=value line from `diff-hayro`."""
    parsed: dict[str, str] = {}
    for line in stdout.splitlines():
        line = line.strip()
        if not line or "=" not in line:
            continue
        tokens = line.split()
        if all("=" in tok for tok in tokens):
            parsed = dict(tok.split("=", 1) for tok in tokens)
    return parsed


def discover_pdfs(inputs: Sequence[Path]) -> list[tuple[Path, str]]:
    """Return sorted `(absolute_path, display_label)` pairs for all `.pdf` files."""
    found: list[tuple[Path, str]] = []
    seen: set[Path] = set()
    for raw in inputs:
        path = raw.resolve()
        if not path.exists():
            raise FileNotFoundError(f"input path does not exist: {raw}")
        if path.is_file():
            if path not in seen:
                seen.add(path)
                found.append((path, raw.name))
        else:
            for pdf in sorted(
                p for p in path.rglob("*") if p.is_file() and p.suffix.lower() == ".pdf"
            ):
                resolved = pdf.resolve()
                if resolved not in seen:
                    seen.add(resolved)
                    rel = pdf.relative_to(path).as_posix()
                    label = f"{raw.name}/{rel}" if len(inputs) > 1 else rel
                    found.append((resolved, label))
    found.sort(key=lambda item: item[1])
    return found


def make_artifact_slug(label: str) -> str:
    """Create a collision-free filesystem stem from a relative PDF label."""
    stem = re.sub(r"[^A-Za-z0-9._-]+", "_", label.removesuffix(".pdf")).strip("_")
    if not stem:
        stem = "pdf"
    digest = hashlib.sha1(label.encode("utf-8")).hexdigest()[:8]
    return f"{stem[:80]}-{digest}"


def _make_memory_preexec(mem_limit_mib: int):
    if mem_limit_mib <= 0 or resource is None or not hasattr(resource, "RLIMIT_AS"):
        return None
    limit_bytes = mem_limit_mib * 1024 * 1024

    def _apply_limit() -> None:
        try:
            _soft, hard = resource.getrlimit(resource.RLIMIT_AS)
            effective = limit_bytes
            if hard != resource.RLIM_INFINITY and effective > hard:
                effective = hard
            resource.setrlimit(resource.RLIMIT_AS, (effective, hard))
        except (ValueError, OSError):
            # Some platforms disallow lowering or setting RLIMIT_AS; proceed without crashing.
            pass

    return _apply_limit


def _classify_failure(returncode: int, stderr: str) -> tuple[str, str]:
    msg = _sanitize_tsv(stderr)
    if returncode < 0:
        sig = -returncode
        return "signal", f"killed by signal {sig}: {msg}" if msg else f"killed by signal {sig}"
    if returncode == 101 or "panicked at" in stderr:
        return "panic", msg or f"exit {returncode}"
    return "error", msg or f"exit {returncode}"


def run_engine(
    binary: Path,
    engine: str,
    pdf: Path,
    out_png: Path,
    dpi: float,
    page: int,
    timeout_secs: float,
    mem_limit_mib: int,
) -> EngineResult:
    cmd = [
        str(binary),
        "render",
        engine,
        str(pdf),
        str(out_png),
        f"{dpi:g}",
        "--page",
        str(page),
    ]
    start = time.monotonic()
    try:
        proc = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            timeout=timeout_secs,
            preexec_fn=_make_memory_preexec(mem_limit_mib),
        )
    except subprocess.TimeoutExpired:
        elapsed_ms = (time.monotonic() - start) * 1000.0
        return EngineResult(
            status="timeout",
            ms=f"{elapsed_ms:.3f}",
            error=f"timed out after {timeout_secs:g}s",
        )

    elapsed_ms = (time.monotonic() - start) * 1000.0
    if proc.returncode != 0:
        status, err = _classify_failure(proc.returncode, proc.stderr)
        return EngineResult(status=status, ms=f"{elapsed_ms:.3f}", error=err)

    kv = parse_kv_output(proc.stdout)
    width = kv.get("width", "")
    height = kv.get("height", "")
    dims = f"{width}x{height}" if width and height else ""
    return EngineResult(
        status="ok",
        complete=kv.get("complete", ""),
        ms=kv.get("ms", f"{elapsed_ms:.3f}"),
        dims=dims,
    )


def run_diff(
    binary: Path,
    zpdf_png: Path,
    hayro_png: Path,
    threshold: int,
    montage_out: Path | None,
    timeout_secs: float,
) -> tuple[bool, dict[str, str], str]:
    cmd = [
        str(binary),
        "diff",
        str(zpdf_png),
        str(hayro_png),
        "--threshold",
        str(threshold),
    ]
    if montage_out is not None:
        cmd.extend(["--montage", str(montage_out)])
    try:
        proc = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            timeout=timeout_secs,
        )
    except subprocess.TimeoutExpired:
        return False, {}, f"diff timed out after {timeout_secs:g}s"
    if proc.returncode != 0:
        return False, {}, _sanitize_tsv(proc.stderr) or f"diff exit {proc.returncode}"
    return True, parse_kv_output(proc.stdout), ""


def process_one(
    binary: Path,
    pdf: Path,
    label: str,
    out_dir: Path,
    dpi: float,
    page: int,
    timeout_secs: float,
    mem_limit_mib: int,
    threshold: int,
    montage_threshold: float,
    keep_renders: bool,
    reuse_hayro: Path | None,
) -> CorpusRow:
    slug = make_artifact_slug(label)
    montages_dir = out_dir / "montages"

    if keep_renders:
        work_dir = out_dir / "renders"
        work_dir.mkdir(parents=True, exist_ok=True)
        temp_ctx = None
    else:
        temp_ctx = tempfile.TemporaryDirectory(prefix="diff-hayro-")
        work_dir = Path(temp_ctx.name)

    try:
        zpdf_png = work_dir / f"{slug}.zpdf.png"
        hayro_png = work_dir / f"{slug}.hayro.png"

        zpdf_res = run_engine(
            binary, "zpdf", pdf, zpdf_png, dpi, page, timeout_secs, mem_limit_mib
        )

        reused_path = None
        if reuse_hayro is not None:
            for candidate in (
                reuse_hayro / f"{slug}.hayro.png",
                reuse_hayro / f"{slug}.png",
                reuse_hayro / f"{Path(label).stem}.png",
            ):
                if candidate.is_file():
                    reused_path = candidate
                    break

        if reused_path is not None:
            hayro_png = reused_path
            hayro_res = EngineResult(status="reused")
        else:
            hayro_res = run_engine(
                binary, "hayro", pdf, hayro_png, dpi, page, timeout_secs, mem_limit_mib
            )

        row = CorpusRow(rel_file=label, zpdf=zpdf_res, hayro=hayro_res)

        if zpdf_res.status == "ok" and hayro_res.status in ("ok", "reused"):
            ok, kv, err = run_diff(
                binary, zpdf_png, hayro_png, threshold, None, timeout_secs
            )
            if ok:
                row.diff_fraction = kv.get("diff_fraction", "")
                row.diff_pixels = kv.get("diff_pixels", "")
                row.total_pixels = kv.get("total_pixels", "")
                row.mean_abs_delta = kv.get("mean_abs_delta", "")
                row.max_delta = kv.get("max_delta", "")
                if not row.hayro.dims and kv.get("dims_b"):
                    row.hayro.dims = kv["dims_b"]
                try:
                    frac = float(row.diff_fraction)
                except ValueError:
                    frac = 0.0
                if frac > montage_threshold:
                    montages_dir.mkdir(parents=True, exist_ok=True)
                    montage_path = montages_dir / f"{slug}.png"
                    m_ok, _mkv, _merr = run_diff(
                        binary,
                        zpdf_png,
                        hayro_png,
                        threshold,
                        montage_path,
                        timeout_secs,
                    )
                    if m_ok:
                        row.montage = montage_path.relative_to(out_dir).as_posix()
            else:
                row.zpdf.error = f"{row.zpdf.error}; {err}".strip("; ")
        return row
    finally:
        if temp_ctx is not None:
            temp_ctx.cleanup()


def resolve_binary(explicit: Path | None, build: bool) -> Path:
    if explicit is not None:
        return explicit.resolve()
    exe_suffix = ".exe" if os.name == "nt" else ""
    release = SCRIPT_DIR / "target" / "release" / f"diff-hayro{exe_suffix}"
    debug = SCRIPT_DIR / "target" / "debug" / f"diff-hayro{exe_suffix}"
    if build or (not release.is_file() and not debug.is_file()):
        subprocess.run(
            [
                "cargo",
                "build",
                "--release",
                "--manifest-path",
                str(SCRIPT_DIR / "Cargo.toml"),
            ],
            check=True,
        )
        return release
    return release if release.is_file() else debug


def write_tsv(report_path: Path, rows: Sequence[CorpusRow]) -> None:
    report_path.parent.mkdir(parents=True, exist_ok=True)
    with report_path.open("w", encoding="utf-8", newline="\n") as handle:
        handle.write("\t".join(TSV_COLUMNS) + "\n")
        for row in rows:
            handle.write(row.to_tsv_line() + "\n")


def summarize(rows: Sequence[CorpusRow], montage_threshold: float) -> dict[str, int]:
    total = len(rows)
    zpdf_ok = sum(1 for r in rows if r.zpdf.status == "ok")
    zpdf_complete = sum(
        1 for r in rows if r.zpdf.status == "ok" and r.zpdf.complete == "true"
    )
    zpdf_panics = sum(1 for r in rows if r.zpdf.status == "panic")
    zpdf_timeouts = sum(1 for r in rows if r.zpdf.status == "timeout")
    hayro_ok = sum(1 for r in rows if r.hayro.status in ("ok", "reused"))
    hayro_panics = sum(1 for r in rows if r.hayro.status == "panic")
    hayro_timeouts = sum(1 for r in rows if r.hayro.status == "timeout")
    both_ok = sum(
        1
        for r in rows
        if r.zpdf.status == "ok" and r.hayro.status in ("ok", "reused")
    )
    diverging = 0
    for r in rows:
        if r.diff_fraction:
            try:
                if float(r.diff_fraction) > montage_threshold:
                    diverging += 1
            except ValueError:
                pass
    montages = sum(1 for r in rows if r.montage)
    return {
        "total": total,
        "zpdf_ok": zpdf_ok,
        "zpdf_complete": zpdf_complete,
        "zpdf_panics": zpdf_panics,
        "zpdf_timeouts": zpdf_timeouts,
        "hayro_ok": hayro_ok,
        "hayro_panics": hayro_panics,
        "hayro_timeouts": hayro_timeouts,
        "both_ok": both_ok,
        "diverging": diverging,
        "montages": montages,
    }


def build_arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Run zpdf vs hayro differential rendering over a corpus of PDFs."
    )
    parser.add_argument(
        "inputs",
        nargs="+",
        type=Path,
        help="One or more PDF files or directories to scan recursively for *.pdf.",
    )
    parser.add_argument(
        "--out-dir",
        type=Path,
        default=Path("diff-hayro-out"),
        help="Output directory for report.tsv and triage montages (default: diff-hayro-out).",
    )
    parser.add_argument(
        "--bin",
        type=Path,
        default=None,
        help="Path to the compiled `diff-hayro` binary (default: target/release or debug).",
    )
    parser.add_argument(
        "--build",
        action="store_true",
        help="Build `tools/diff-hayro` in release mode before running.",
    )
    parser.add_argument(
        "--dpi",
        type=float,
        default=72.0,
        help="Render resolution in DPI (default: 72).",
    )
    parser.add_argument(
        "--page",
        type=int,
        default=1,
        help="1-based page number to render (default: 1).",
    )
    parser.add_argument(
        "--timeout",
        type=float,
        default=30.0,
        help="Per-engine wall-clock timeout in seconds (default: 30).",
    )
    parser.add_argument(
        "--mem-limit-mib",
        type=int,
        default=3072,
        help="Per-engine RLIMIT_AS cap in MiB on Unix; 0 disables (default: 3072 = 3 GiB).",
    )
    parser.add_argument(
        "--threshold",
        type=int,
        default=48,
        help="Channel delta threshold (0..=255); pixels with max delta > threshold count (default: 48).",
    )
    parser.add_argument(
        "--montage-threshold",
        type=float,
        default=0.05,
        help="Generate a [zpdf|hayro|diff] montage when diff_fraction > value (default: 0.05).",
    )
    parser.add_argument(
        "--jobs",
        type=int,
        default=1,
        help="Number of concurrent PDF jobs (default: 1).",
    )
    parser.add_argument(
        "--keep-renders",
        action="store_true",
        help="Keep per-engine PNGs under <out-dir>/renders/.",
    )
    parser.add_argument(
        "--reuse-hayro",
        type=Path,
        default=None,
        help="Optional directory of pre-rendered hayro PNGs to reuse.",
    )
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    parser = build_arg_parser()
    args = parser.parse_args(argv)

    if args.dpi <= 0:
        parser.error("--dpi must be > 0")
    if args.page < 1:
        parser.error("--page must be >= 1")
    if args.timeout <= 0:
        parser.error("--timeout must be > 0")
    if not (0 <= args.threshold <= 255):
        parser.error("--threshold must be in 0..=255")
    if args.jobs < 1:
        parser.error("--jobs must be >= 1")

    pdfs = discover_pdfs(args.inputs)
    if not pdfs:
        print("No PDF files found.", file=sys.stderr)
        return 1

    binary = resolve_binary(args.bin, args.build)
    if not binary.is_file() and shutil.which(str(binary)) is None:
        print(f"error: diff-hayro binary not found at {binary}", file=sys.stderr)
        return 1

    out_dir = args.out_dir.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)

    def _run_item(item: tuple[Path, str]) -> CorpusRow:
        pdf_path, label = item
        return process_one(
            binary=binary,
            pdf=pdf_path,
            label=label,
            out_dir=out_dir,
            dpi=args.dpi,
            page=args.page,
            timeout_secs=args.timeout,
            mem_limit_mib=args.mem_limit_mib,
            threshold=args.threshold,
            montage_threshold=args.montage_threshold,
            keep_renders=args.keep_renders,
            reuse_hayro=args.reuse_hayro.resolve() if args.reuse_hayro else None,
        )

    if args.jobs == 1:
        rows = [_run_item(item) for item in pdfs]
    else:
        with ThreadPoolExecutor(max_workers=args.jobs) as pool:
            rows = list(pool.map(_run_item, pdfs))

    report_path = out_dir / "report.tsv"
    write_tsv(report_path, rows)

    stats = summarize(rows, args.montage_threshold)
    pct = args.montage_threshold * 100.0
    print(f"Wrote {report_path} ({stats['total']} PDFs)")
    print(
        f"  zpdf:  {stats['zpdf_ok']} ok ({stats['zpdf_complete']} complete), "
        f"{stats['zpdf_panics']} panic, {stats['zpdf_timeouts']} timeout"
    )
    print(
        f"  hayro: {stats['hayro_ok']} ok, "
        f"{stats['hayro_panics']} panic, {stats['hayro_timeouts']} timeout"
    )
    print(
        f"  diff:  {stats['both_ok']} compared, "
        f"{stats['diverging']} diverging >{pct:g}% ({stats['montages']} montages)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
