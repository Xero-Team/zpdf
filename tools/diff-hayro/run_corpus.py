#!/usr/bin/env python3
"""Drive the detached `diff-hayro` binary over a PDF corpus.

Renders one page (default: page 1) of each discovered PDF with both `zpdf` and
`hayro` under a per-invocation wall-clock timeout and optional memory
cap, diffs the rendered PNGs after compositing onto white, writes a TSV report,
and saves `[zpdf | hayro | diff]` triage montages for pages whose diverging
pixel fraction exceeds `--montage-threshold` (default: 0.05).
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
import hashlib
import json
import math
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time
from typing import Sequence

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
    "artifact_id",
    "diff_status",
    "diff_error",
    "montage_error",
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
    artifact_id: str = ""
    diff_status: str = "skipped"
    diff_error: str = ""
    montage_error: str = ""

    def exceeds(self, threshold: float) -> bool:
        # The CLI rounds diff_fraction to six decimal places for display.
        if self.diff_status != "ok":
            return False
        return int(self.diff_pixels) / int(self.total_pixels) > threshold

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
            self.artifact_id,
            self.diff_status,
            self.diff_error,
            self.montage_error,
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


def make_artifact_slug(pdf: Path | str) -> str:
    """Use the same identity for a file alone, in a directory, or via a symlink."""
    path = Path(pdf).resolve()
    stem = re.sub(r"[^A-Za-z0-9._-]+", "_", path.stem).strip("_") or "pdf"
    digest = hashlib.sha256(os.fsencode(path)).hexdigest()[:32]
    return f"{stem[:80]}-{digest}"


def _sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def _cached_hayro(directory: Path, slug: str, pdf: Path, identity: dict) -> Path | None:
    for name in (f"{slug}.hayro.png", f"{slug}.png", f"{pdf.stem}.png"):
        png = directory / name
        try:
            meta = json.loads(png.with_suffix(".png.json").read_text(encoding="utf-8"))
            if png.is_file() and meta == {**identity, "png_sha256": _sha256(png)}:
                return png
        except (OSError, ValueError):
            # A missing or malformed sidecar cannot vouch for a reference image.
            continue
    return None


_DARWIN_RSS_POLL_SECS = 0.25
_DARWIN_RSS_MAX_FAILURES = 3


def _darwin_rss_kib(pid: int, timeout: float) -> int:
    try:
        return int(subprocess.check_output(
            ["/bin/ps", "-p", str(pid), "-o", "rss="], timeout=timeout,
            stderr=subprocess.PIPE,
        ))
    except (ValueError, subprocess.CalledProcessError, subprocess.TimeoutExpired) as exc:
        raise OSError(f"cannot read RSS for process {pid}") from exc


def _run_darwin(cmd: list[str], timeout_secs: float, mem_limit_mib: int) -> subprocess.CompletedProcess:
    # Darwin rejects practical RLIMIT_AS values. Sample this single-process
    # renderer's resident memory while communicate() drains both output pipes.
    deadline = time.monotonic() + timeout_secs
    consecutive_rss_failures = 0
    with subprocess.Popen(
        cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, errors="replace",
    ) as child:
        try:
            while True:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise subprocess.TimeoutExpired(cmd, timeout_secs)
                try:
                    out, err = child.communicate(timeout=min(_DARWIN_RSS_POLL_SECS, remaining))
                    return subprocess.CompletedProcess(cmd, child.returncode, out, err)
                except subprocess.TimeoutExpired:
                    remaining = deadline - time.monotonic()
                    if remaining <= 0:
                        raise subprocess.TimeoutExpired(cmd, timeout_secs) from None
                try:
                    rss = _darwin_rss_kib(child.pid, min(remaining, 2.0))
                except OSError as exc:
                    if child.poll() is not None:
                        continue  # The child exited between communicate() and ps.
                    consecutive_rss_failures += 1
                    if consecutive_rss_failures >= _DARWIN_RSS_MAX_FAILURES:
                        raise OSError(f"memory monitor unavailable: {exc}") from exc
                    continue
                consecutive_rss_failures = 0
                if rss > mem_limit_mib * 1024:
                    raise OSError(f"RSS exceeded {mem_limit_mib} MiB")
        finally:
            if child.poll() is None:
                child.kill()


def _run_child(cmd: list[str], timeout_secs: float, mem_limit_mib: int) -> subprocess.CompletedProcess:
    if mem_limit_mib and sys.platform == "darwin":
        return _run_darwin(cmd, timeout_secs, mem_limit_mib)
    if mem_limit_mib:
        # preexec_fn is unsafe with ThreadPoolExecutor. The launcher replaces
        # itself with the binary, keeping a single PID for timeout handling.
        cmd = [
            sys.executable, "-I", "-S", str(SCRIPT_DIR / "limit_exec.py"),
            str(mem_limit_mib), *cmd,
        ]
    return subprocess.run(
        cmd, capture_output=True, text=True, errors="replace", timeout=timeout_secs,
    )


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
        str(dpi),
        "--page",
        str(page),
    ]
    start = time.monotonic()
    try:
        out_png.unlink(missing_ok=True)
        proc = _run_child(cmd, timeout_secs, mem_limit_mib)
    except OSError as exc:
        return EngineResult(status="error", error=str(exc))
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
    if (
        kv.get("engine") != engine or kv.get("page") != str(page)
        or not out_png.is_file() or kv.get("complete") not in ("true", "false")
    ):
        return EngineResult(status="error", error="missing render or invalid render metrics")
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
    mem_limit_mib: int,
) -> tuple[bool, dict[str, str], str]:
    cmd = [
        str(binary),
        "diff",
        str(zpdf_png),
        str(hayro_png),
        "--threshold",
        str(threshold),
    ]
    try:
        if montage_out is not None:
            montage_out.parent.mkdir(parents=True, exist_ok=True)
            cmd.extend(["--montage", str(montage_out)])
        proc = _run_child(cmd, timeout_secs, mem_limit_mib)
    except subprocess.TimeoutExpired:
        return False, {}, f"diff timed out after {timeout_secs:g}s"
    except OSError as exc:
        return False, {}, str(exc)
    if proc.returncode != 0:
        return False, {}, _sanitize_tsv(proc.stderr) or f"diff exit {proc.returncode}"
    if montage_out is not None and not montage_out.is_file():
        return False, {}, "montage file was not produced"
    kv = parse_kv_output(proc.stdout)
    try:
        total, differing = int(kv["total_pixels"]), int(kv["diff_pixels"])
        if total <= 0 or not 0 <= differing <= total:
            raise ValueError
    except (KeyError, ValueError):
        return False, {}, "missing or invalid diff pixel counts"
    return True, kv, ""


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
    pdf = pdf.resolve()
    slug = make_artifact_slug(pdf)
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

        try:
            identity = {}
            if keep_renders or reuse_hayro is not None:
                identity = {
                    "engine": "hayro", "pdf": str(pdf), "pdf_sha256": _sha256(pdf),
                    "page": page, "dpi": dpi,
                }
            cached = (
                _cached_hayro(reuse_hayro, slug, pdf, identity)
                if reuse_hayro is not None else None
            )
            sidecar = hayro_png.with_suffix(".png.json")
            publish = keep_renders and cached != hayro_png
            if publish:
                # A failed retry must not leave a previous PNG eligible for reuse.
                sidecar.unlink(missing_ok=True)
            if cached is not None:
                if publish:
                    shutil.copyfile(cached, hayro_png)
                else:
                    hayro_png = cached
                hayro_res = EngineResult(status="reused", complete="true")
            else:
                hayro_res = run_engine(
                    binary, "hayro", pdf, hayro_png, dpi, page, timeout_secs, mem_limit_mib
                )
            if publish and hayro_res.complete == "true":
                sidecar.write_text(
                    json.dumps({**identity, "png_sha256": _sha256(hayro_png)}) + "\n",
                    encoding="utf-8",
                )
        except OSError as exc:
            hayro_res = EngineResult(status="error", error=f"Hayro cache: {exc}")

        row = CorpusRow(rel_file=label, zpdf=zpdf_res, hayro=hayro_res, artifact_id=slug)

        if zpdf_res.status == "ok" and hayro_res.status in ("ok", "reused"):
            ok, kv, row.diff_error = run_diff(
                binary, zpdf_png, hayro_png, threshold, None, timeout_secs, mem_limit_mib
            )
            row.diff_status = "ok" if ok else "error"
            if ok:
                row.diff_fraction = kv.get("diff_fraction", "")
                row.diff_pixels = kv.get("diff_pixels", "")
                row.total_pixels = kv.get("total_pixels", "")
                row.mean_abs_delta = kv.get("mean_abs_delta", "")
                row.max_delta = kv.get("max_delta", "")
                if not row.hayro.dims and kv.get("dims_b"):
                    row.hayro.dims = kv["dims_b"]
                if row.exceeds(montage_threshold):
                    montage_path = montages_dir / f"{slug}.png"
                    m_ok, _, row.montage_error = run_diff(
                        binary,
                        zpdf_png,
                        hayro_png,
                        threshold,
                        montage_path,
                        timeout_secs,
                        mem_limit_mib,
                    )
                    if m_ok:
                        row.montage = montage_path.relative_to(out_dir).as_posix()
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
        result = subprocess.run(
            [
                "cargo",
                "build",
                "--release",
                "--message-format=json-render-diagnostics",
                "--manifest-path",
                str(SCRIPT_DIR / "Cargo.toml"),
            ],
            check=True,
            stdout=subprocess.PIPE,
            text=True,
        )
        # Cargo may use a shared target directory or a target-specific subdirectory.
        for line in result.stdout.splitlines():
            message = json.loads(line)
            if message.get("reason") != "compiler-artifact":
                continue
            target = message["target"]
            if target["name"] == "diff-hayro" and "bin" in target["kind"] and message.get("executable"):
                return Path(message["executable"])
        raise FileNotFoundError("Cargo did not report the diff-hayro executable")
    return release if release.is_file() else debug


def write_tsv(report_path: Path, rows: Sequence[CorpusRow]) -> None:
    report_path.parent.mkdir(parents=True, exist_ok=True)
    # POSIX filenames may contain bytes decoded with surrogateescape.
    with report_path.open("w", encoding="utf-8", errors="backslashreplace", newline="\n") as handle:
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
    compared = sum(r.diff_status == "ok" for r in rows)
    diverging = sum(r.exceeds(montage_threshold) for r in rows)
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
        "compared": compared,
        "diff_errors": sum(r.diff_status == "error" for r in rows),
        "montage_errors": sum(bool(r.montage_error) for r in rows),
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
        help="Timeout per render, diff or montage in seconds (default: 30).",
    )
    parser.add_argument(
        "--mem-limit-mib",
        type=int,
        default=3072,
        help="MiB per render, diff or montage (RLIMIT_AS, sampled RSS on macOS, default 3072, 0 disables).",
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

    if not math.isfinite(args.dpi) or args.dpi <= 0:
        parser.error("--dpi must be finite and > 0")
    if args.page < 1:
        parser.error("--page must be >= 1")
    if not math.isfinite(args.timeout) or args.timeout <= 0:
        parser.error("--timeout must be finite and > 0")
    if args.mem_limit_mib < 0:
        parser.error("--mem-limit-mib must be >= 0")
    if not 0 <= args.montage_threshold <= 1:
        parser.error("--montage-threshold must be between 0 and 1")
    if not (0 <= args.threshold <= 255):
        parser.error("--threshold must be in 0..=255")
    if args.jobs < 1:
        parser.error("--jobs must be >= 1")

    if args.mem_limit_mib and sys.platform == "darwin":
        try:
            _darwin_rss_kib(os.getpid(), 2.0)
        except (OSError, subprocess.TimeoutExpired) as exc:
            parser.error(f"cannot monitor RSS: {exc} (use --mem-limit-mib 0 to disable)")
        print("macOS memory limit uses sampled RSS and may miss brief peaks.", file=sys.stderr)

    pdfs = discover_pdfs(args.inputs)
    if not pdfs:
        print("No PDF files found.", file=sys.stderr)
        return 1

    try:
        binary = resolve_binary(args.bin, args.build)
    except (OSError, subprocess.CalledProcessError, json.JSONDecodeError) as exc:
        print(f"error: cannot locate or build diff-hayro: {exc}", file=sys.stderr)
        return 1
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
        f"  diff:  {stats['compared']} compared, "
        f"{stats['diverging']} diverging >{pct:g}% ({stats['montages']} montages), "
        f"{stats['diff_errors']} diff errors, {stats['montage_errors']} montage errors"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
