"""Safety checks for the synthetic worktree benchmark. No compiler required."""

import importlib.util
import os
import tempfile
import shutil
import unittest
from pathlib import Path
from unittest.mock import patch

path = Path(__file__).resolve().parents[1] / "bench_goal_worktrees.py"
spec = importlib.util.spec_from_file_location("bench_goal_worktrees", path)
bench = importlib.util.module_from_spec(spec)
spec.loader.exec_module(bench)


class BenchmarkTests(unittest.TestCase):
    def test_missing_tool_invalidates_sample(self):
        for name in ("cargo", "node", "rustc"):
            with self.subTest(name=name):
                def lookup(tool):
                    return None if tool == name else "/test/" + tool

                passed = {"code": 0, "stderr": "", "stdout": "ok"}
                with patch.object(bench.shutil, "which", side_effect=lookup), \
                        patch.object(bench, "run", return_value=passed):
                    result = bench.run_checks(Path("."), {})
                self.assertFalse(result["ok"])
                self.assertIn(name, result["skipped"])

    def test_invalid_sample_cannot_improve_median(self):
        report = bench.summarize([
            {"valid": False, "metrics": {"total_s": 1}},
            {"valid": True, "metrics": {"total_s": 5}},
        ])
        self.assertEqual(report["summary"]["total_s"]["median"], 5)

    def test_parent_git_environment_cannot_redirect_writes(self):
        variables = ("GIT_INDEX_FILE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY",
                     "GIT_DIR", "GIT_WORK_TREE", "GIT_CONFIG_COUNT", "CARGO_TARGET_DIR")
        with patch.dict(os.environ, dict.fromkeys(variables, "foreign")):
            env = bench.base_env(Path("cache"))
        self.assertFalse(set(variables).intersection(env))
        self.assertEqual(env["GIT_CONFIG_GLOBAL"], os.devnull)
        self.assertEqual(env["CARGO_NET_OFFLINE"], "true")

    def test_unknown_memory_denies_parallel_worktrees(self):
        host = {"disk_free_bytes": 5000000000, "memory": {"available": None}}
        self.assertFalse(bench.resources_allow(10, host)[0])


    def test_matching_exit_code_does_not_prove_rust_output_or_origin(self):
        work = Path.cwd().resolve()
        for text, expected in [(f"fixture-ok\n{work}\n", 0),
                               (f"fixture-ok-2\n{work}\n", 1),
                               (f"fixture-ok\n{work.parent}\n", 1),
                               ("fixture-ok\n.\n", 1), ("", 1)]:
            with self.subTest(text=text), patch.object(
                    bench, "run", side_effect=[{"code": 0}, {"code": 0, "stdout": text}]) as run:
                self.assertEqual(bench.verified_build(work, {}, "fixture-ok")["code"], expected)
                self.assertIn("--locked", run.call_args_list[0].args[0])
                self.assertIn("--offline", run.call_args_list[0].args[0])

    def test_unchanged_tool_exit_cannot_hide_wrong_frontend_or_asset(self):
        def fake(args, *rest, **kwargs):
            return {"cmd": args, "code": 0, "stdout": "unexpected", "stderr": ""}

        with patch.object(bench, "run", side_effect=fake), \
                patch.object(bench.shutil, "which", return_value="mock"), \
                patch.object(bench, "verified_build", return_value={"code": 0}):
            report = bench.run_checks(Path.cwd(), {})
        self.assertFalse(report["ok"])
        self.assertEqual(len(report["errors"]), 2)

    def test_watcher_requires_positive_result_and_clean_exit(self):
        root = Path.cwd()
        for code, output in [(0, ""), (3, "watch-ok"), (124, "")]:
            with patch.object(bench, "run", return_value={"code": code, "stdout": output}):
                self.assertFalse(bench.watch_edits(root, root / "a", root / "b", {}))

    @unittest.skipUnless(shutil.which("git"), "needs local Git")
    def test_fixture_is_identical_across_temporary_directories(self):
        with tempfile.TemporaryDirectory() as tmp:
            parent = Path(tmp)
            ids = []
            for name in ("a", "b"):
                root = parent / name
                bench.write_fixture(root)
                self.assertTrue((root / "Cargo.lock").is_file())
                ids.append(bench.init_repo(root, bench.base_env(parent)))
            self.assertEqual(ids[0], ids[1])

    def test_measured_failure_stops_sweep_and_keeps_evidence(self):
        host = {"disk_free_bytes": 10**10, "memory": {"available": 10**10}}
        with patch.object(bench, "sample_once", return_value={"valid": False, "error": "failed"}) as work:
            failed, later = bench.concurrency(Path("."), Path("."), [1, 10], 10, host)
        self.assertEqual(work.call_count, 1)
        self.assertFalse(later["ran"])
        self.assertEqual(failed["results"]["raw"][0]["error"], "failed")
        self.assertIsNone(failed["results"]["summary"]["total_s"]["median"])

    def test_known_low_memory_rejects_even_one_workspace(self):
        host = {"disk_free_bytes": 10**10, "memory": {"available": 1}}
        self.assertFalse(bench.resources_allow(1, host)[0])


if __name__ == "__main__":
    unittest.main()
