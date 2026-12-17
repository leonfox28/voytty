"""Require registry sources throughout the Iroh and NOQ dependency graph."""

from pathlib import Path
import tomllib
import unittest

ROOT = Path(__file__).resolve().parents[2]


class TransportSourceTests(unittest.TestCase):
    def test_workspace_uses_registry_transport(self):
        manifest = tomllib.loads((ROOT / "Cargo.toml").read_text())
        lock = tomllib.loads((ROOT / "Cargo.lock").read_text())
        for name in ("iroh", "iroh-base", "iroh-relay", "noq", "noq-proto", "noq-udp"):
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
