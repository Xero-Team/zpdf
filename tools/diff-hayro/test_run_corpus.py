#!/usr/bin/env python3
"""Unit tests for `tools/diff-hayro/run_corpus.py` (stdlib only)."""

from __future__ import annotations

import os
from pathlib import Path
import stat
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import run_corpus  # noqa: E402


def _make_fake_binary(directory: Path) -> Path:
    """Create a tiny Python executable emulating `diff-hayro` subcommands."""
    script = directory / "fake-diff-hayro"
    script.write_text(
        """#!/usr/bin/env python3
import pathlib, sys, time

subcmd = sys.argv[1]
if subcmd == "render":
    engine, pdf, out_png, dpi = sys.argv[2:6]
    name = pathlib.Path(pdf).name
    if name == "slow.pdf" and engine == "hayro":
        time.sleep(5.0)
    if name == "panic.pdf" and engine == "hayro":
        print("thread 'main' panicked at 'boom'", file=sys.stderr)
        sys.exit(101)
    pathlib.Path(out_png).write_bytes(f"{engine}:{name}".encode())
    print(f"engine={engine} page=1 complete=true width=100 height=200 ms=1.250")
elif subcmd == "diff":
    a_path, b_path = sys.argv[2:4]
    a_data = pathlib.Path(a_path).read_text()
    montage = None
    if "--montage" in sys.argv:
        montage = pathlib.Path(sys.argv[sys.argv.index("--montage") + 1])
        montage.parent.mkdir(parents=True, exist_ok=True)
        montage.write_bytes(b"MONTAGE")
    if "diverge.pdf" in a_data:
        print("diff_fraction=0.125000 diff_pixels=2500 total_pixels=20000 mean_abs_delta=12.500 max_delta=200 dims_a=100x200 dims_b=100x200 threshold=48")
    else:
        print("diff_fraction=0.000000 diff_pixels=0 total_pixels=20000 mean_abs_delta=0.000 max_delta=0 dims_a=100x200 dims_b=100x200 threshold=48")
else:
    sys.exit(2)
""",
        encoding="utf-8",
    )
    script.chmod(script.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return script


class RunCorpusTests(unittest.TestCase):
    def test_parse_kv_output_and_slug_uniqueness(self) -> None:
        kv = run_corpus.parse_kv_output(
            "some warning\nengine=zpdf page=1 complete=true width=612 height=792 ms=4.500\n"
        )
        self.assertEqual(kv["engine"], "zpdf")
        self.assertEqual(kv["complete"], "true")
        self.assertEqual(kv["width"], "612")

        slug_a = run_corpus.make_artifact_slug("dir_a/sample.pdf")
        slug_b = run_corpus.make_artifact_slug("dir_b/sample.pdf")
        self.assertNotEqual(slug_a, slug_b)

    def test_driver_generates_tsv_handles_timeout_panic_and_montage(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            corpus = root / "corpus"
            corpus.mkdir()
            for name in ("match.pdf", "diverge.pdf", "slow.pdf", "panic.pdf"):
                (corpus / name).write_bytes(b"%PDF-1.4\n%%EOF\n")

            fake_bin = _make_fake_binary(root)
            out_dir = root / "out"

            rc = run_corpus.main(
                [
                    str(corpus),
                    "--bin",
                    str(fake_bin),
                    "--out-dir",
                    str(out_dir),
                    "--timeout",
                    "1.0",
                    "--mem-limit-mib",
                    "0",
                    "--montage-threshold",
                    "0.05",
                ]
            )
            self.assertEqual(rc, 0)

            report = out_dir / "report.tsv"
            self.assertTrue(report.is_file())
            lines = report.read_text(encoding="utf-8").splitlines()
            self.assertEqual(lines[0], "\t".join(run_corpus.TSV_COLUMNS))
            self.assertEqual(len(lines), 5)

            rows = {}
            for line in lines[1:]:
                cols = line.split("\t")
                self.assertEqual(len(cols), len(run_corpus.TSV_COLUMNS))
                rows[cols[0]] = dict(zip(run_corpus.TSV_COLUMNS, cols))

            # match.pdf: ok on both, 0 diff, no montage
            self.assertEqual(rows["match.pdf"]["zpdf_status"], "ok")
            self.assertEqual(rows["match.pdf"]["hayro_status"], "ok")
            self.assertEqual(rows["match.pdf"]["diff_fraction"], "0.000000")
            self.assertEqual(rows["match.pdf"]["montage"], "")

            # diverge.pdf: > 5% diff triggers montage creation
            self.assertEqual(rows["diverge.pdf"]["diff_fraction"], "0.125000")
            montage_rel = rows["diverge.pdf"]["montage"]
            self.assertTrue(montage_rel.startswith("montages/"))
            self.assertTrue((out_dir / montage_rel).is_file())

            # slow.pdf: hayro times out cleanly
            self.assertEqual(rows["slow.pdf"]["zpdf_status"], "ok")
            self.assertEqual(rows["slow.pdf"]["hayro_status"], "timeout")
            self.assertEqual(rows["slow.pdf"]["diff_fraction"], "")

            # panic.pdf: exit 101 classified as panic
            self.assertEqual(rows["panic.pdf"]["hayro_status"], "panic")


if __name__ == "__main__":
    unittest.main()
