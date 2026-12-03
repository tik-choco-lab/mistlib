"""Pure release arithmetic and precedence shared by release entry points."""

import unittest
from unittest.mock import patch
from argparse import Namespace
from pathlib import Path
import json
import os
import tarfile
import tempfile
import tomllib

from package import ROOT, build, next_version, npm_dist_tag, semver_key


class WasmPackageTest(unittest.TestCase):
    def test_npm_archive_contains_imported_runtime_snippets(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            pkg = root / "pkg"
            pkg.mkdir()
            files = ["mistlib_wasm.js", "mistlib_wasm_bg.wasm", "mistlib_wasm.d.ts"]
            for name in files:
                (pkg / name).write_text("fixture")
            (pkg / "package.json").write_text(json.dumps({"name": "fixture", "version": "0.7.3-beta.2", "files": files}))
            snippet = pkg / "snippets" / "fixture" / "src" / "hash_worker.js"
            snippet.parent.mkdir(parents=True)
            snippet.write_text("export function hashBlock() {}")
            out = root / "out"
            with patch("package.version", return_value="0.7.3-beta.2"), patch.dict(os.environ, {
                "GITHUB_SHA": "a" * 40, "npm_config_cache": str(root / "cache")
            }):
                build(Namespace(kind="wasm", pkg=pkg, out=out))
            with tarfile.open(next(out.glob("*.tgz"))) as archive:
                self.assertIn("package/snippets/fixture/src/hash_worker.js", archive.getnames())
                metadata = json.load(archive.extractfile("package/package.json"))
                wasm_package = tomllib.loads((ROOT / "mistlib-wasm" / "Cargo.toml").read_text())["package"]
                self.assertEqual(metadata["description"], wasm_package["description"])
                self.assertEqual(metadata["keywords"], wasm_package["keywords"])


class VersionTest(unittest.TestCase):
    def test_cycle(self):
        for bump, expected in (("minor", "0.8.0-beta.1"), ("patch", "0.7.1-beta.1"), ("major", "1.0.0-beta.1")):
            with self.subTest(bump=bump):
                self.assertEqual(next_version("0.7.0", "beta", bump), expected)
        self.assertEqual(next_version("0.7.0", "beta"), "0.8.0-beta.1")
        self.assertEqual(next_version("0.8.0-beta.0", "beta"), "0.8.0-beta.1")
        self.assertEqual(next_version("0.8.0-beta.9", "beta"), "0.8.0-beta.10")
        self.assertEqual(next_version("0.8.0-beta.10", "stable"), "0.8.0")
        with self.assertRaisesRegex(ValueError, "already stable; start a beta first"):
            next_version("0.8.0", "stable")

    def test_cycle_rejections(self):
        for channel in ("beta", "stable"):
            for bump in ("minor", "patch", "major"):
                with self.subTest(channel=channel, bump=bump), self.assertRaisesRegex(ValueError, "finish with stable first"):
                    next_version("0.8.0-beta.1", channel, bump)
            for value in ("0.8.0-rc.1", "0.8.0-beta", "0.8.0-beta.1.extra", "0.8.0-alpha.1"):
                with self.subTest(value=value, channel=channel), self.assertRaises(ValueError):
                    next_version(value, channel)
        for value in ("0.8", "v0.8.0", "01.8.0", "0.8.0-beta.01", "0.8.0-rc..1"):
            with self.subTest(value=value), self.assertRaises(ValueError):
                semver_key(value)
        with self.assertRaises(ValueError):
            next_version("0.7.0", "rc")
        with self.assertRaises(ValueError):
            next_version("0.7.0", "beta", "other")

    def test_semver_precedence(self):
        ordered = ["0.8.0-alpha", "0.8.0-alpha.1", "0.8.0-beta.2", "0.8.0-beta.10",
                   "0.8.0-rc.1", "0.8.0", "0.8.1-beta.1", "1.0.0"]
        self.assertEqual(sorted(reversed(ordered), key=semver_key), ordered)

    def test_dist_tags(self):
        for value, expected in (("0.8.0", "latest"), ("0.8.0-beta.1", "beta"),
                                ("0.8.0-rc.1", "rc"), ("0.8.0-alpha", "alpha"),
                                ("0.8.0-Beta.1", "next"), ("0.8.0-123", "next"),
                                ("0.8.0-beta-test.1", "next")):
            with self.subTest(value=value):
                self.assertEqual(npm_dist_tag(value), expected)
