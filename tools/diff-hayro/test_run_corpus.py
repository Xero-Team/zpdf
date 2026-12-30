#!/usr/bin/env python3
"""Unit tests for `tools/diff-hayro/run_corpus.py` (stdlib only)."""

from __future__ import annotations

import contextlib
import csv
import io
import json
import os
from pathlib import Path
import shutil
import stat
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
import limit_exec  # noqa: E402
import run_corpus  # noqa: E402


def _make_fake_binary(directory: Path) -> Path:
    """Create a tiny Python executable emulating `diff-hayro` subcommands."""
    script = directory / "fake-diff-hayro"
    script.write_text(
        """#!/usr/bin/env python3
import os, pathlib, sys, time

subcmd = sys.argv[1]
if os.environ.get("DIFF_HAYRO_TEST_LIMIT"):
    import resource
    assert 0 < resource.getrlimit(resource.RLIMIT_AS)[0] <= 3072 * 1024**2
if subcmd == "render":
    engine, pdf, out_png, dpi = sys.argv[2:6]
    page = sys.argv[sys.argv.index("--page") + 1]
    name = pathlib.Path(pdf).name
    if engine == "hayro" and os.environ.get("FAIL_HAYRO"):
        sys.exit(1)
    if name == "slow.pdf" and engine == "hayro":
        time.sleep(5.0)
    if name == "panic.pdf" and engine == "hayro":
        print("thread 'main' panicked at 'boom'", file=sys.stderr)
        sys.exit(101)
    pathlib.Path(out_png).write_bytes(f"{engine}:{pdf}:{page}:{dpi}".encode())
    complete = "false" if engine == "zpdf" and name == "partial.pdf" else "true"
    print(f"engine={engine} page={page} complete={complete} width=100 height=200 ms=1.250")
elif subcmd == "diff":
    a_path, b_path = sys.argv[2:4]
    a_data = pathlib.Path(a_path).read_text()
    b_data = pathlib.Path(b_path).read_text()
    if a_data.partition(":")[2] != b_data.partition(":")[2]:
        sys.exit("mismatched renders")
    if "diff-fail.pdf" in a_data:
        sys.exit("bad image")
    if "bad-metrics.pdf" in a_data:
        print("total_pixels=0 diff_pixels=0")
        sys.exit(0)
    montage = None
    if "--montage" in sys.argv:
        if "montage-fail.pdf" in a_data:
            sys.exit("montage write failed")
        montage = pathlib.Path(sys.argv[sys.argv.index("--montage") + 1])
        montage.parent.mkdir(parents=True, exist_ok=True)
        montage.write_bytes(b"MONTAGE")
    if "rounded.pdf" in a_data:
        print("diff_fraction=0.050000 diff_pixels=200001 total_pixels=4000000 mean_abs_delta=7.500 max_delta=200 dims_a=2000x2000 dims_b=2000x2000 threshold=48")
    elif "diverge.pdf" in a_data or "montage-fail.pdf" in a_data:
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
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.binary = _make_fake_binary(self.root)

    def pdf(self, name: str) -> Path:
        pdf = self.root / name
        pdf.parent.mkdir(parents=True, exist_ok=True)
        pdf.write_bytes(b"%PDF-1.4\n%%EOF\n")
        return pdf

    def corpus(self, *args, out="out", limit=0):
        directory = self.root / out
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            rc = run_corpus.main([
                "--bin", str(self.binary), "--out-dir", str(directory),
                "--mem-limit-mib", str(limit), *map(str, args),
            ])
        self.assertEqual(rc, 0)
        with (directory / "report.tsv").open(encoding="utf-8") as f:
            report = csv.DictReader(f, delimiter="\t")
            self.assertEqual(report.fieldnames, list(run_corpus.TSV_COLUMNS))
            rows = list(report)
            for row in rows:
                self.assertNotIn(None, row)
                self.assertNotIn(None, row.values())
            return rows, stdout.getvalue()

    def test_render_diff_and_montage_all_receive_the_memory_limit(self):
        with contextlib.ExitStack() as ctx:
            if sys.platform == "darwin":
                ctx.enter_context(mock.patch.object(run_corpus, "_darwin_rss_kib", return_value=1024))
            else:
                ctx.enter_context(mock.patch.dict(os.environ, DIFF_HAYRO_TEST_LIMIT="1"))
            calls = ctx.enter_context(mock.patch.object(run_corpus, "_run_child", wraps=run_corpus._run_child))
            rows, _ = self.corpus(self.pdf("diverge.pdf"), limit=3072)
        self.assertTrue(rows[0]["montage"])
        self.assertEqual([c.args[2] for c in calls.call_args_list], [3072] * 4)

    def test_limit_setup_failure_stops_before_exec(self):
        resource = mock.Mock(RLIMIT_AS=9, RLIM_INFINITY=-1)
        resource.getrlimit.return_value = (-1, -1)
        resource.setrlimit.side_effect = ValueError("denied")
        for module in (resource, None):
            with mock.patch.dict(sys.modules, {"resource": module}), mock.patch.object(os, "execv") as launch:
                stderr = io.StringIO()
                with contextlib.redirect_stderr(stderr):
                    self.assertEqual(limit_exec.main(["3072", "./diff-hayro"]), 1)
                self.assertIn("cannot set RLIMIT_AS", stderr.getvalue())
                launch.assert_not_called()

    def test_darwin_stops_on_excess_rss_or_lost_monitor(self):
        cmd = [sys.executable, "-c", "import time; time.sleep(5)"]
        with mock.patch.object(run_corpus, "_darwin_rss_kib", return_value=2048):
            with self.assertRaisesRegex(OSError, "RSS exceeded"):
                run_corpus._run_darwin(cmd, 2, 1)
        with mock.patch.object(run_corpus, "_darwin_rss_kib", side_effect=OSError("lost monitor")):
            with self.assertRaisesRegex(OSError, "memory monitor unavailable: lost monitor"):
                run_corpus._run_darwin(cmd, 2, 1)

    def test_darwin_slow_ps_does_not_cause_false_renderer_timeout(self):
        self.assertEqual(run_corpus._DARWIN_RSS_POLL_SECS, 0.25)

        # Transient ps TimeoutExpired must convert to OSError inside
        # _darwin_rss_kib and be tolerated so a healthy renderer completes.
        with mock.patch.object(
            run_corpus.subprocess,
            "check_output",
            side_effect=run_corpus.subprocess.TimeoutExpired(["/bin/ps"], 2.0),
        ):
            with self.assertRaisesRegex(OSError, "cannot read RSS"):
                run_corpus._darwin_rss_kib(1234, 2.0)

        calls = 0

        def transient_slow_ps(cmd, timeout=None, stderr=None):
            nonlocal calls
            calls += 1
            if calls <= run_corpus._DARWIN_RSS_MAX_FAILURES - 1:
                raise run_corpus.subprocess.TimeoutExpired(cmd, timeout)
            return b"1024\n"

        pdf = self.pdf("slow-ps.pdf")
        out_png = self.root / "slow-ps.png"
        # Fake renderer takes ~0.7s (more than two 250ms poll intervals).
        slow_ok_script = self.root / "slow-ok-diff-hayro"
        slow_ok_script.write_text(
            """#!/usr/bin/env python3
import pathlib, sys, time
_, engine, pdf, out_png, dpi = sys.argv[1:6]
page = sys.argv[sys.argv.index("--page") + 1]
time.sleep(0.7)
pathlib.Path(out_png).write_bytes(b"PNG")
print(f"engine={engine} page={page} complete=true width=10 height=10 ms=700.0")
""",
            encoding="utf-8",
        )
        slow_ok_script.chmod(slow_ok_script.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)

        with mock.patch.object(run_corpus.sys, "platform", "darwin"), \
                mock.patch.object(run_corpus.subprocess, "check_output", side_effect=transient_slow_ps):
            res = run_corpus.run_engine(slow_ok_script, "zpdf", pdf, out_png, 72.0, 1, 10.0, 3072)
        self.assertEqual(res.status, "ok")
        self.assertEqual(res.complete, "true")
        self.assertGreaterEqual(calls, 2)

        # Persistent ps TimeoutExpired must report an error ("memory monitor
        # unavailable"), never a false renderer timeout.
        long_script = self.root / "long-diff-hayro"
        long_script.write_text(
            "#!/usr/bin/env python3\nimport time\ntime.sleep(5.0)\n",
            encoding="utf-8",
        )
        long_script.chmod(long_script.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
        with mock.patch.object(run_corpus.sys, "platform", "darwin"), \
                mock.patch.object(
                    run_corpus.subprocess,
                    "check_output",
                    side_effect=run_corpus.subprocess.TimeoutExpired(["/bin/ps"], 2.0),
                ):
            res = run_corpus.run_engine(long_script, "zpdf", pdf, out_png, 72.0, 1, 10.0, 3072)
        self.assertEqual(res.status, "error")
        self.assertIn("memory monitor unavailable", res.error)

    def test_equal_labels_have_distinct_parallel_renders_montages_and_cache(self):
        pdfs = [self.pdf(f"{sub}/diverge.pdf") for sub in ("one", "two")]
        rows, _ = self.corpus(*pdfs, "--jobs", 2, "--keep-renders")
        self.assertEqual([r["file"] for r in rows], ["diverge.pdf"] * 2)
        self.assertEqual(len({r["montage"] for r in rows}), 2)
        for row in rows:
            self.assertTrue((self.root / "out" / row["montage"]).is_file())
        cache = self.root / "out/renders"
        self.assertEqual(len(list(cache.glob("*.png"))), 4)
        rows, summary = self.corpus(*pdfs, "--jobs", 2, "--reuse-hayro", cache, out="again")
        self.assertEqual([r["hayro_status"] for r in rows], ["reused"] * 2)
        self.assertIn("2 compared", summary)

    def test_reuse_requires_matching_page_dpi_pdf_contents_and_png(self):
        pdf = self.pdf("sample.pdf")
        self.corpus(pdf, "--keep-renders")
        cache = self.root / "out/renders"

        def status(*options):
            rows, _ = self.corpus(pdf, "--reuse-hayro", cache, *options, out="check")
            return rows[0]["hayro_status"]

        self.assertEqual(status(), "reused")
        self.assertEqual(status("--page", 2), "ok")
        self.assertEqual(status("--dpi", 144), "ok")
        pdf.write_bytes(b"changed")
        self.assertEqual(status(), "ok")
        self.pdf("sample.pdf")
        png = next(cache.glob("*.hayro.png"))
        png.write_bytes(b"changed")
        self.assertEqual(status(), "ok")

    def test_reuse_checks_metadata_on_every_filename_and_invalidates_failures(self):
        pdf = self.pdf("sample.pdf")
        self.corpus(pdf, "--keep-renders")
        cache = self.root / "out/renders"
        png = next(cache.glob("*.hayro.png"))
        metadata = png.with_suffix(".png.json")
        for name in (png.name.replace(".hayro.png", ".png"), "sample.png"):
            alternate = self.root / name
            alternate.mkdir()
            shutil.copy(png, alternate / name)
            args = [pdf, "--reuse-hayro", alternate]
            self.assertEqual(self.corpus(*args)[0][0]["hayro_status"], "ok")
            shutil.copy(metadata, alternate / (name + ".json"))
            self.assertEqual(self.corpus(*args)[0][0]["hayro_status"], "reused")
            self.assertEqual(self.corpus(*args, "--page", 2)[0][0]["hayro_status"], "ok")
            other = self.pdf("elsewhere/sample.pdf")
            self.assertEqual(self.corpus(other, *args[1:])[0][0]["hayro_status"], "ok")
        with mock.patch.dict(os.environ, FAIL_HAYRO="1"):
            self.assertEqual(self.corpus(pdf, "--keep-renders")[0][0]["hayro_status"], "error")
        self.assertEqual(self.corpus(pdf, "--reuse-hayro", cache)[0][0]["hayro_status"], "ok")

    def test_report_escapes_undecodable_names_and_keeps_later_rows(self):
        name = b"scan-\xe9.pdf".decode("utf-8", errors="surrogateescape")
        failed = run_corpus.EngineResult("error", error=name)
        ok = run_corpus.EngineResult("ok")
        report = self.root / "report.tsv"
        run_corpus.write_tsv(report, [
            run_corpus.CorpusRow(name, failed, failed),
            run_corpus.CorpusRow("正常.pdf", ok, ok),
        ])
        with report.open(encoding="utf-8") as handle:
            rows = list(csv.DictReader(handle, delimiter="\t"))
        self.assertEqual([row["file"] for row in rows], [r"scan-\udce9.pdf", "正常.pdf"])
        self.assertEqual(rows[0]["zpdf_error"], r"scan-\udce9.pdf")

    def test_report_uses_counts_and_separates_diff_and_montage_failures(self):
        rows, summary = self.corpus(*[
            self.pdf(name + ".pdf") for name in ("rounded", "montage-fail", "diff-fail", "bad-metrics")
        ])
        by_name = {r["file"]: r for r in rows}
        self.assertEqual(by_name["rounded.pdf"]["diff_fraction"], "0.050000")
        self.assertTrue(by_name["rounded.pdf"]["montage"])
        failed = by_name["montage-fail.pdf"]
        self.assertEqual(failed["diff_pixels"], "2500")
        self.assertEqual(failed["montage"], "")
        self.assertIn("montage write failed", failed["montage_error"])
        self.assertIn("bad image", by_name["diff-fail.pdf"]["diff_error"])
        self.assertTrue(by_name["bad-metrics.pdf"]["diff_error"])
        for row in rows:
            self.assertEqual((row["zpdf_status"], row["hayro_status"]), ("ok", "ok"))
            self.assertEqual(row["zpdf_error"], "")
        self.assertIn("2 compared, 2 diverging", summary)
        self.assertIn("2 diff errors, 1 montage errors", summary)
        rows, summary = self.corpus(self.pdf("diverge.pdf"), "--montage-threshold", 0.125)
        self.assertEqual(rows[0]["montage"], "")
        self.assertIn("1 compared, 0 diverging", summary)

    def test_partial_zpdf_render_is_comparable_but_not_complete(self):
        rows, summary = self.corpus(self.pdf("partial.pdf"))
        self.assertEqual(rows[0]["zpdf_status"], "ok")
        self.assertEqual(rows[0]["zpdf_complete"], "false")
        self.assertEqual(rows[0]["diff_status"], "ok")
        self.assertIn("1 ok (0 complete)", summary)

    def test_build_uses_cargo_executable_even_with_a_stale_local_release(self):
        stale = self.root / "target/release/diff-hayro"
        stale.parent.mkdir(parents=True)
        stale.touch()
        shared = self.root / "shared target"
        built = shared / "release/diff-hayro"
        built.parent.mkdir(parents=True)
        shutil.copy(self.binary, built)
        messages = [
            {"reason": "compiler-artifact", "target": {"name": "dependency"}, "executable": None},
            {"reason": "compiler-artifact", "target": {"name": "diff-hayro", "kind": ["bin"]},
             "executable": str(built)},
            {"reason": "build-finished", "success": True},
        ]
        with mock.patch.object(run_corpus, "SCRIPT_DIR", self.root), \
                mock.patch.dict(os.environ, CARGO_TARGET_DIR=str(shared)), \
                mock.patch.object(run_corpus.subprocess, "run") as cargo:
            cargo.return_value.stdout = "\n".join(map(json.dumps, messages))
            self.assertEqual(run_corpus.resolve_binary(None, build=True), built)
            self.assertIn("--message-format=json-render-diagnostics", cargo.call_args.args[0])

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
        for name in ("match.pdf", "diverge.pdf", "slow.pdf", "panic.pdf"):
            self.pdf(f"corpus/{name}")
        report, _ = self.corpus(self.root / "corpus", "--timeout", 1)
        self.assertEqual(len(report), 4)
        rows = {r["file"]: r for r in report}
        self.assertEqual(rows["match.pdf"]["zpdf_status"], "ok")
        self.assertEqual(rows["match.pdf"]["hayro_status"], "ok")
        self.assertEqual(rows["match.pdf"]["diff_fraction"], "0.000000")
        self.assertEqual(rows["match.pdf"]["montage"], "")

        self.assertEqual(rows["diverge.pdf"]["diff_fraction"], "0.125000")
        montage_rel = rows["diverge.pdf"]["montage"]
        self.assertTrue(montage_rel.startswith("montages/"))
        self.assertTrue((self.root / "out" / montage_rel).is_file())

        self.assertEqual(rows["slow.pdf"]["zpdf_status"], "ok")
        self.assertEqual(rows["slow.pdf"]["hayro_status"], "timeout")
        self.assertEqual(rows["slow.pdf"]["diff_fraction"], "")
        self.assertEqual(rows["slow.pdf"]["diff_status"], "skipped")
        self.assertEqual(rows["panic.pdf"]["hayro_status"], "panic")


if __name__ == "__main__":
    unittest.main()
