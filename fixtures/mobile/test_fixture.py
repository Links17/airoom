import base64
import tempfile
import unittest
import xml.etree.ElementTree as ET
from pathlib import Path

try:
    import yaml
except ImportError:
    yaml = None

A = "{http://schemas.android.com/apk/res/android}"
ROOT = Path(__file__).resolve().parent
PNG = base64.b64decode(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg=="
)


def load(path):
    return ET.parse(ROOT / path).getroot()


def backgrounds(root):
    return [it.get(A + "drawable") for it in root.findall("item") if it.get(A + "drawable")]


def image_refs(root):
    return [b.get(A + "src") for b in root.iter("bitmap")]


def resolve_drawable(res_dir, ref):
    if ref != "@drawable/launch_mark":
        raise AssertionError("unexpected bitmap reference")
    name = ref[len("@drawable/"):]
    bitmap = res_dir / "drawable" / (name + ".png")
    if not bitmap.is_file():
        raise AssertionError("missing bitmap: " + name)
    return bitmap


class FixturePreflight(unittest.TestCase):
    def test_xml_backgrounds_and_active_refs(self):
        pairs = (
            ("res/drawable/launch_background.xml", "@android:color/white"),
            ("res/drawable-v21/launch_background.xml", "?android:colorBackground"),
        )
        for rel, color in pairs:
            for rev, expect_src in (("before", []), ("after", ["@drawable/launch_mark"])):
                root = load(rev + "/" + rel)
                self.assertEqual(backgrounds(root), [color])
                self.assertEqual(image_refs(root), expect_src)

    def test_launch_mark_bitmap_resolution(self):
        with tempfile.TemporaryDirectory() as tmp:
            res = Path(tmp) / "res"
            assets = Path(tmp) / "assets" / "launch_mark"
            (res / "drawable").mkdir(parents=True)
            assets.mkdir(parents=True)
            (res / "drawable" / "launch_mark.png").write_bytes(PNG)
            (assets / "launch_mark.png").write_bytes(PNG)
            for variant in ("drawable", "drawable-v21"):
                refs = image_refs(load(f"after/res/{variant}/launch_background.xml"))
                self.assertEqual(refs, ["@drawable/launch_mark"])
                self.assertEqual(resolve_drawable(res, refs[0]).read_bytes(), PNG)
            self.assertTrue((assets / "launch_mark.png").is_file())
            (res / "drawable" / "launch_mark.png").unlink()
            with self.assertRaises(AssertionError):
                resolve_drawable(res, "@drawable/launch_mark")

    def test_yaml_assets_list(self):
        if yaml is None:
            self.skipTest("PyYAML unavailable; YAML left to Rust verification")
        before = yaml.safe_load((ROOT / "before" / "pubspec.yaml").read_text())
        after = yaml.safe_load((ROOT / "after" / "pubspec.yaml").read_text())
        self.assertNotIn("assets", before["flutter"])
        self.assertEqual(after["flutter"]["assets"], ["assets/launch_mark/"])


if __name__ == "__main__":
    unittest.main()
