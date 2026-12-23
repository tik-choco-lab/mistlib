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

from package import (ROOT, VERSIONED_FILES, build, check_documented_api, check_readme_versions, check_skills,
                     documented_api, exported_api, heading_slugs, next_version, npm_dist_tag, public_documents,
                     semver_key, skill_versions, version)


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
            with patch("package.version", return_value="0.7.3-beta.2"), \
                    patch("package.check_documented_api") as check_api, patch.dict(os.environ, {
                "GITHUB_SHA": "a" * 40, "npm_config_cache": str(root / "cache")
            }):
                build(Namespace(kind="wasm", pkg=pkg, out=out))
            check_api.assert_called_once()
            with tarfile.open(next(out.glob("*.tgz"))) as archive:
                self.assertIn("package/snippets/fixture/src/hash_worker.js", archive.getnames())
                metadata = json.load(archive.extractfile("package/package.json"))
                wasm_package = tomllib.loads((ROOT / "mistlib-wasm" / "Cargo.toml").read_text())["package"]
                self.assertEqual(metadata["description"], wasm_package["description"])
                self.assertEqual(metadata["keywords"], wasm_package["keywords"])


DECLARATIONS = """
export enum Delivery {
    /**
     * Arrives, and in order.
     */
    Reliable = 0,
    Unreliable = 2,
}
export function init_with_config(id: string, config: string): boolean;
export function join_room_async(room_id: string): Promise<any>;
export type InitInput = RequestInfo;
export default function __wbg_init (module_or_path?: InitInput): Promise<InitOutput>;
"""

README = """# Guide
```js
import init, { init_with_config, join_room_async as join, Delivery } from "@tik-choco/mistlib";
await join("lobby"); send(Delivery.Reliable); // Delivery.Ignored in a comment is still checked
```
```html
<script type="module">
try {
  const { default: start, init_with_config: configure } =
    await import("https://cdn.jsdelivr.net/npm/@tik-choco/mistlib@0.0.1/mistlib_wasm.js");
} catch {}
</script>
```
```sh
import nothing from "@tik-choco/mistlib"
```
"""

PAGE = """<pre><code id="quickstart-code">import init, { Delivery } from "@tik-choco/mistlib";
f(() =&gt; Delivery.Unreliable);</code></pre>"""


class DocumentedApiTest(unittest.TestCase):
    def write(self, root, readme=README, page=PAGE):
        for name in ("README.md", "README.ja.md", "README.zh.md"):
            (root / name).write_text(readme, encoding="utf-8")
        pages = root / ".github" / "pages"
        pages.mkdir(parents=True, exist_ok=True)
        (pages / "index.html").write_text(page, encoding="utf-8")
        (root / "pkg.d.ts").write_text(DECLARATIONS, encoding="utf-8")

    def test_parses_declarations_and_samples(self):
        exports = exported_api(DECLARATIONS)
        self.assertEqual(exports["Delivery"], {"Reliable", "Unreliable"})
        self.assertIn("default", exports)
        self.assertIsNone(exports["init_with_config"])
        uses = documented_api(README)
        self.assertEqual([name for name, _ in uses],
                         ["default", "init_with_config", "join_room_async", "Delivery", "default", "init_with_config"])
        self.assertEqual(uses[3][1], {"Reliable", "Ignored"})
        self.assertEqual(documented_api(PAGE, page=True), [("default", set()), ("Delivery", {"Unreliable"})])

    def test_reports_names_and_members_the_package_lacks(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.write(root, README.replace("// Delivery.Ignored in a comment is still checked", ""))
            check_documented_api(root, root / "pkg.d.ts")
            self.write(root, README.replace("join_room_async as join", "join_room as join"))
            with self.assertRaisesRegex(ValueError, "README.ja.md: imports join_room, which"):
                check_documented_api(root, root / "pkg.d.ts")
            self.write(root, README)
            with self.assertRaisesRegex(ValueError, "uses Delivery.Ignored"):
                check_documented_api(root, root / "pkg.d.ts")
            self.write(root, README.replace("// Delivery.Ignored in a comment is still checked", ""),
                       page="<pre><code>console.log(1)</code></pre>")
            with self.assertRaisesRegex(ValueError, "index.html: no sample imports the WASM module"):
                check_documented_api(root, root / "pkg.d.ts")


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


class ReadmeVersionTest(unittest.TestCase):
    PINNED = ("本文适用于 **mistlib v{v}**。\n"
              "npm install --save-exact @tik-choco/mistlib@{v}\n"
              "npm install @tik-choco/mistlib@beta\n"
              "https://cdn.jsdelivr.net/npm/@tik-choco/mistlib@{v}/mistlib_wasm.js\n"
              "[Release](https://github.com/tik-choco-lab/mistlib/releases/tag/v{v}).\n"
              "`mistlib-wasm-v<version>.zip`\n"
              "Historical release v0.7.3.\n")

    def write(self, directory, version):
        for name in VERSIONED_FILES:
            (directory / name).parent.mkdir(parents=True, exist_ok=True)
            (directory / name).write_text(self.PINNED.format(v=version), encoding="utf-8")

    def test_set_rewrites_every_pin_and_nothing_else(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            self.write(directory, "0.8.0-beta.6")
            check_readme_versions(directory, "0.8.0-beta.6")
            for target in ("0.8.0-beta.7", "0.8.0", "1.0.0-rc.zip"):
                with self.subTest(target=target):
                    check_readme_versions(directory, target, update=True)
                    check_readme_versions(directory, target)
                    for name in VERSIONED_FILES:
                        self.assertEqual((directory / name).read_text(encoding="utf-8"), self.PINNED.format(v=target))
            with self.assertRaises(ValueError):
                check_readme_versions(directory, "v1.0.0", update=True)

    def test_check_reports_stale_and_missing_pins(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            self.write(directory, "0.8.0-beta.6")
            readme = directory / "README.zh.md"
            pinned = readme.read_text(encoding="utf-8")
            readme.write_text(pinned.replace("0.8.0-beta.6/mistlib_wasm.js", "0.6.0/mistlib_wasm.js"), encoding="utf-8")
            with self.assertRaisesRegex(ValueError, r"README\.zh\.md: pins 0\.6\.0"):
                check_readme_versions(directory, "0.8.0-beta.6")
            readme.write_text(pinned.replace("@0.8.0-beta.6/mistlib_wasm.js", "/mistlib_wasm.js"), encoding="utf-8")
            with self.assertRaisesRegex(ValueError, r"README\.zh\.md: missing version after https://cdn"):
                check_readme_versions(directory, "0.8.0-beta.7", update=True)
            self.assertEqual((directory / "README.md").read_text(encoding="utf-8"), pinned)

    def test_public_documents_must_not_link_to_develop(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            self.write(directory, "0.8.0-beta.6")
            llms = directory / "llms.txt"
            llms.write_text(llms.read_text(encoding="utf-8") +
                            "\n[API](https://github.com/tik-choco-lab/mistlib/blob/develop/README.md#api)\n",
                            encoding="utf-8")
            with self.assertRaisesRegex(ValueError, r"llms\.txt: .*blob/develop/README\.md#api points at unreleased"):
                check_readme_versions(directory, "0.8.0-beta.6")
            llms.write_text(llms.read_text(encoding="utf-8").replace("/blob/develop/", "/blob/main/"), encoding="utf-8")
            check_readme_versions(directory, "0.8.0-beta.6")


class SkillTest(unittest.TestCase):
    SKILL = ("---\nname: demo\ndescription: Use when testing the skill checks.\n---\n\n# Demo\n\n"
             "Engine {v}. Unity package 0.7.1. Relay ws://127.0.0.1:7777.\n"
             "See [Unity](references/unity.md#first-check) and [README](../../README.md#install).\n"
             "```sh\n[not a link](missing.md)\n```\n")
    UNITY = "# Unity\n\n## First check\n\nBack to [the skill](../SKILL.md).\n"

    def write(self, root, skill=SKILL, readme="## Install\n\n[skill](skills/demo/SKILL.md)\n"):
        (root / "skills/demo/references").mkdir(parents=True, exist_ok=True)
        (root / "skills/demo/SKILL.md").write_text(skill.format(v="0.9.0"), encoding="utf-8")
        (root / "skills/demo/references/unity.md").write_text(self.UNITY, encoding="utf-8")
        (root / "COMPATIBILITY.md").write_text("mistlib-unity 0.7.1\n", encoding="utf-8")
        for name in ("README.md", "README.ja.md", "README.zh.md"):
            (root / name).write_text(readme, encoding="utf-8")

    def check(self, **changes):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            self.write(root, **changes)
            check_skills(root, "0.9.0")

    def test_published_skills_match_the_documents(self):
        check_skills(public_documents(), version())
        check_readme_versions(public_documents(), version())

    def test_valid_fixture_passes(self):
        self.check()

    def test_reports_drift(self):
        cases = {
            "name": dict(skill=self.SKILL.replace("name: demo", "name: Demo_Skill")),
            "does not resolve": dict(skill=self.SKILL.replace("references/unity.md#", "references/gone.md#")),
            "heading that does not exist": dict(skill=self.SKILL.replace("#first-check", "#second-check")),
            "version 0.6.2": dict(skill=self.SKILL.replace("0.7.1", "0.6.2")),
            "does not link": dict(readme="## Install\n"),
            "description": dict(skill=self.SKILL.replace("Use when testing", "Use <b>when")),
            "frontmatter": dict(skill=self.SKILL.replace("---\n", "", 1)),
        }
        for message, change in cases.items():
            with self.subTest(message=message):
                with self.assertRaisesRegex(ValueError, message):
                    self.check(**change)

    def test_links_must_stay_inside_the_public_documents(self):
        with self.assertRaisesRegex(ValueError, "does not resolve"):
            self.check(skill=self.SKILL.replace("../../README.md", "../../../outside.md"))

    def test_versions_and_slugs(self):
        self.assertEqual(skill_versions("v0.8.0-beta.6/x, 1.2.3. 127.0.0.1 @a@0.3.0 6000.0"),
                         {"0.8.0-beta.6", "1.2.3", "0.3.0"})
        self.assertEqual(heading_slugs("## Which Unity package to use\n### Unity とブラウザ\n## Unity\n## Unity\n"),
                         {"which-unity-package-to-use", "unity-とブラウザ", "unity", "unity-1"})
