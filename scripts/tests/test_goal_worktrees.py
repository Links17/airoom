"""Safety checks for the synthetic worktree benchmark. No compiler required."""

import importlib.util
import os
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


if __name__ == "__main__":
    unittest.main()
