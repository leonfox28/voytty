"""Keep the standalone Iroh and NOQ comparison suites out of the product build."""

from pathlib import Path
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[2]


class TransportSourceTests(unittest.TestCase):
    def test_workspace_uses_exact_registry_iroh(self):
        manifest = tomllib.loads((ROOT / "Cargo.toml").read_text())
        lock = tomllib.loads((ROOT / "Cargo.lock").read_text())
        for name in ("iroh", "noq", "noq-proto"):
            with self.subTest(package=name):
                self.assertNotIn(name, manifest.get("patch", {}).get("crates-io", {}))
                packages = [p for p in lock["package"] if p["name"] == name]
                self.assertEqual(len(packages), 1)
                package = packages[0]
                self.assertEqual(package["source"], "registry+https://github.com/rust-lang/crates.io-index")
                self.assertRegex(package["checksum"], r"^[0-9a-f]{64}$")
                if name == "iroh":
                    self.assertEqual(manifest["workspace"]["dependencies"]["iroh"]["version"],
                                     "=" + package["version"])
