"""Offline checks for qa/released.py with a fake HTTP fetcher."""

import io
import json
from pathlib import Path
import posixpath
import tarfile
import unittest

from package import ROOT, public_documents
import released

VERSION = "9.9.9-beta.1"
REPO = "example-org/mistlib"


def source_archive(files):
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode="w:gz") as archive:
        for name, text in files.items():
            data = text.encode("utf-8")
            info = tarfile.TarInfo(f"mistlib-{VERSION}/{name}")
            info.size = len(data)
            archive.addfile(info, io.BytesIO(data))
    return buffer.getvalue()


def public_tree():
    """The public documents as they would sit at the release tag, pinned to VERSION."""
    docs = Path(public_documents())
    files = {}
    for path in docs.rglob("*"):
        if path.is_file() and (path.suffix in (".md", ".txt") or path.parent.name == "pages"):
            text = path.read_text(encoding="utf-8")
            files[path.relative_to(docs).as_posix()] = text
    from package import README_PIN
    for name in list(files):
        files[name] = README_PIN.sub(lambda match: match[1] + VERSION, files[name])
    # Source files the documents link to: stubs for every target present in this checkout.
    for name, text in list(files.items()):
        if name.endswith(".html"):
            continue
        for target in released._MD_LINK.findall(released._FENCE.sub("", text)):
            path = target.split("#")[0]
            if not path or ":" in path:
                continue
            # Resolve "..", or a stub for skills/mistlib/../../README.md would unpack over README.md.
            relative = posixpath.normpath((Path(name).parent / path).as_posix())
            if (ROOT / relative).exists() and relative not in files:
                files[relative] = "stub"
    # The skills may name the version in prose; make COMPATIBILITY.md list it.
    files["COMPATIBILITY.md"] += f"\n`{VERSION}`\n"
    return files


class FakeFetch:
    def __init__(self, routes, default=200):
        self.routes, self.default, self.seen = routes, default, []

    def __call__(self, url, accept=None):
        self.seen.append(url)
        if url in self.routes:
            return self.routes[url]
        return (self.default, b"ok")


def healthy_routes(files):
    release = {"draft": False, "prerelease": True,
               "assets": [{"name": name} for name in released.expected_assets(VERSION)]}
    return {
        f"https://api.github.com/repos/{REPO}/releases/tags/v{VERSION}": (200, json.dumps(release).encode()),
        "https://registry.npmjs.org/@tik-choco%2Fmistlib":
            (200, json.dumps({"versions": {VERSION: {}}, "dist-tags": {"beta": VERSION}}).encode()),
        f"https://cdn.jsdelivr.net/npm/@tik-choco/mistlib@{VERSION}/mistlib_wasm.js": (200, b"export default 1"),
        f"https://codeload.github.com/{REPO}/tar.gz/refs/tags/v{VERSION}": (200, source_archive(files)),
    }


class ReleasedTest(unittest.TestCase):
    def test_a_consistent_release_passes(self):
        files = public_tree()
        problems, warnings = released.check(FakeFetch(healthy_routes(files)), REPO, VERSION)
        self.assertEqual(problems, [])
        self.assertEqual(warnings, [])

    def test_reports_missing_assets_stale_tag_and_cdn(self):
        files = public_tree()
        routes = healthy_routes(files)
        routes[f"https://api.github.com/repos/{REPO}/releases/tags/v{VERSION}"] = (
            200, json.dumps({"prerelease": False, "assets": []}).encode())
        routes["https://registry.npmjs.org/@tik-choco%2Fmistlib"] = (
            200, json.dumps({"versions": {}, "dist-tags": {"beta": "9.9.9-beta.0"}}).encode())
        routes[f"https://cdn.jsdelivr.net/npm/@tik-choco/mistlib@{VERSION}/mistlib_wasm.js"] = (404, b"")
        problems, _ = released.check(FakeFetch(routes), REPO, VERSION)
        text = "\n".join(problems)
        self.assertIn("prerelease=False", text)
        self.assertIn(f"missing asset mistlib-wasm-v{VERSION}.zip", text)
        self.assertIn("is not published", text)
        self.assertIn("dist-tag beta is 9.9.9-beta.0", text)
        self.assertIn("CDN:", text)

    def test_reports_stale_pins_and_broken_links(self):
        files = public_tree()
        files["llms.txt"] = files["llms.txt"].replace(VERSION, "9.9.8") + "\n[gone](missing.md)\n"
        files["README.md"] += "\n[repo](https://github.com/tik-choco-lab/mistlib/blob/main/nothing.md)\n"
        routes = healthy_routes(files)
        routes["https://github.com/tik-choco-lab/mistlib/blob/main/nothing.md"] = (404, b"")
        problems, _ = released.check(FakeFetch(routes), REPO, VERSION)
        text = "\n".join(problems)
        self.assertIn("llms.txt: pins", text)
        self.assertIn("llms.txt: link missing.md does not exist", text)
        self.assertIn("nothing.md returned HTTP 404", text)

    def test_rate_limits_and_third_party_hosts_do_not_fail(self):
        files = public_tree()
        files["README.md"] += ("\n[busy](https://github.com/tik-choco-lab/mistlib/issues)"
                               "\n[other](https://example.com/down)\n")
        routes = healthy_routes(files)
        routes["https://github.com/tik-choco-lab/mistlib/issues"] = (429, b"")
        fetch = FakeFetch(routes)
        problems, warnings = released.check(fetch, REPO, VERSION)
        self.assertEqual(problems, [])
        self.assertTrue(any("429" in warning for warning in warnings))
        self.assertNotIn("https://example.com/down", fetch.seen)

    def test_prerelease_does_not_check_undeployed_landing_pages(self):
        files = public_tree()
        files[".github/pages/index.html"] = '<a href="https://tik-choco-lab.github.io/mistlib/ja.html">ja</a>'
        routes = healthy_routes(files)
        routes["https://tik-choco-lab.github.io/mistlib/ja.html"] = (404, b"")
        fetch = FakeFetch(routes)
        problems, _ = released.check(fetch, REPO, VERSION)
        self.assertEqual(problems, [])
        self.assertNotIn("https://tik-choco-lab.github.io/mistlib/ja.html", fetch.seen)

    def test_latest_picks_the_newest_release_of_a_channel(self):
        listing = [{"tag_name": tag, "draft": False} for tag in
                   ("v0.7.3", "v0.8.0-beta.6", "v0.8.0-beta.10", "v0.8.0-beta.9")]
        fetch = FakeFetch({f"https://api.github.com/repos/{REPO}/releases?per_page=100":
                           (200, json.dumps(listing).encode())})
        self.assertEqual(released.latest(fetch, REPO, "beta"), "0.8.0-beta.10")
        self.assertEqual(released.latest(fetch, REPO, "latest"), "0.7.3")


if __name__ == "__main__":
    unittest.main()
