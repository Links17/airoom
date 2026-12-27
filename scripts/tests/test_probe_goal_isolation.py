import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

PROBE = Path(__file__).resolve().parents[1] / "probe_goal_isolation.py"


def run_probe(left, right):
    proc = subprocess.run(
        [sys.executable, str(PROBE), str(left), str(right)],
        capture_output=True,
        text=True,
        timeout=30,
    )
    try:
        data = json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        raise AssertionError(f"invalid JSON: {proc.stdout!r}") from exc
    return proc, data


def snapshot(root):
    result = {}
    for path in root.rglob("*"):
        rel = path.relative_to(root).as_posix()
        if path.is_symlink():
            result[rel] = (True, None)
        elif path.is_file():
            result[rel] = (False, path.read_bytes())
        else:
            result[rel] = (False, None)
    return result


class GoalIsolationProbeTests(unittest.TestCase):
    def assert_rejected(self, left, right):
        proc, data = run_probe(left, right)
        self.assertNotEqual(proc.returncode, 0, proc.stderr)
        self.assertIs(data.get("ok"), False)

    def test_same_directory_rejected(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            self.assert_rejected(root, root)

    def test_nested_directory_rejected(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            child = root / "nested"
            child.mkdir()
            self.assert_rejected(root, child)

    def test_symlink_rejected(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            target = root / "target"
            target.mkdir()
            link = root / "link"
            try:
                link.symlink_to(target, target_is_directory=True)
            except OSError as exc:
                self.skipTest(f"symlink unavailable: {exc}")
            other = root / "other"
            other.mkdir()
            self.assert_rejected(link, other)

    def test_missing_root_rejected(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            missing = root / "missing"
            other = root / "other"
            other.mkdir()
            self.assert_rejected(missing, other)

    def test_success_is_clean_and_repeatable(self):
        with tempfile.TemporaryDirectory() as td:
            base = Path(td)
            left = base / "left"
            right = base / "right"
            left.mkdir()
            right.mkdir()
            left_sentinel = left / "sentinel.txt"
            right_sentinel = right / "sentinel.txt"
            left_sentinel.write_text("left-sentinel")
            right_sentinel.write_text("right-sentinel")
            before = (snapshot(left), snapshot(right))
            for _ in range(2):
                proc, data = run_probe(left, right)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertIs(data.get("ok"), True)
                self.assertIs(data.get("leak"), False)
                self.assertIs(data.get("symlink"), True)
                self.assertIs(data.get("executable"), True)
                self.assertEqual((snapshot(left), snapshot(right)), before)
                self.assertEqual(left_sentinel.read_text(), "left-sentinel")
                self.assertEqual(right_sentinel.read_text(), "right-sentinel")


if __name__ == "__main__":
    unittest.main()
