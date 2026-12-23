"""Check a published release from the outside, the way a new user or AI agent meets it.

Everything is read from public URLs only: the GitHub Release and its assets, the npm
registry and dist-tag, the jsDelivr CDN file the READMEs import, and the documents at the
release tag (version pins, the agent skills, and every link they contain).

    python qa/released.py --version 0.8.0-beta.7 [--repo tik-choco-lab/mistlib]
    python qa/released.py --latest beta          # newest release of a channel

Exit status 1 lists every problem. Links that only fail with rate limiting or a network
error are printed as warnings, so a flaky third-party host does not fail the check.
"""

import argparse
import io
import json
import os
from pathlib import Path
import re
import sys
import tarfile
import tempfile
import time
from urllib.error import HTTPError, URLError
from urllib.parse import quote, urldefrag, urlparse
from urllib.request import Request, urlopen

from package import (SKILL_READMES, check_readme_versions, check_skills, npm_dist_tag, semver_key,
                     validate_version)

NATIVE_TARGETS = ("linux-x86_64", "windows-x86_64", "macos-aarch64")
# Documents a user or agent reads first. Skills are added by walking skills/.
DOCUMENTS = (*SKILL_READMES, "llms.txt", "COMPATIBILITY.md", "CONNECTIVITY.md", "AGENTS.md")
PAGES = ".github/pages"
# Hosts the project controls or depends on for installation. Other links are not fetched:
# a third-party outage must not block a release, and some sites refuse automated clients.
CHECKED_HOSTS = ("github.com", "tik-choco-lab.github.io", "cdn.jsdelivr.net", "raw.githubusercontent.com",
                 "tik-choco.com")
OWNED_PATH = re.compile(r"^/tik-choco(-lab)?/", re.IGNORECASE)
_MD_LINK = re.compile(r"\[[^\]]*\]\(<?([^()\s<>]+)>?(?:\s+\"[^\"]*\")?\)")
_HREF = re.compile(r"""\bhref\s*=\s*["']([^"']+)["']""", re.IGNORECASE)
_BARE_URL = re.compile(r"https://[^\s)\]>`\"']+")
_FENCE = re.compile(r"^ {0,3}(```|~~~).*?^ {0,3}\1[ \t]*$", re.MULTILINE | re.DOTALL)
USER_AGENT = "mistlib-release-check"


class Fetcher:
    """GET with retries; returns (status, body). status 0 means a network error."""

    def __init__(self, token=None, attempts=3, delay=2.0):
        self.token, self.attempts, self.delay = token, attempts, delay

    def __call__(self, url, accept=None):
        headers = {"User-Agent": USER_AGENT}
        if accept:
            headers["Accept"] = accept
        if self.token and urlparse(url).hostname == "api.github.com":
            headers["Authorization"] = f"Bearer {self.token}"
        status, body = 0, b""
        for attempt in range(self.attempts):
            try:
                with urlopen(Request(url, headers=headers), timeout=60) as response:
                    return response.status, response.read()
            except HTTPError as error:
                status, body = error.code, b""
                if error.code not in (403, 429) and error.code < 500:
                    return status, body
            except (URLError, TimeoutError, OSError):
                status, body = 0, b""
            if attempt + 1 < self.attempts:
                time.sleep(self.delay * (attempt + 1))
        return status, body


def expected_assets(version):
    return {*(f"mistlib-native-{target}-v{version}.zip" for target in NATIVE_TARGETS),
            f"mistlib-wasm-v{version}.zip", f"tik-choco-mistlib-{version}.tgz", "quality.json"}


def check_release(fetch, repo, version):
    problems = []
    status, body = fetch(f"https://api.github.com/repos/{repo}/releases/tags/v{version}",
                         accept="application/vnd.github+json")
    if status != 200:
        return [f"GitHub Release v{version}: HTTP {status}"]
    release = json.loads(body)
    if release.get("draft"):
        problems.append(f"GitHub Release v{version} is still a draft")
    if bool(release.get("prerelease")) != ("-" in version):
        problems.append(f"GitHub Release v{version}: prerelease={release.get('prerelease')}, "
                        f"expected {'-' in version}")
    names = {asset["name"] for asset in release.get("assets", [])}
    for name in sorted(expected_assets(version) - names):
        problems.append(f"GitHub Release v{version}: missing asset {name}")
    return problems


def check_npm(fetch, version):
    status, body = fetch("https://registry.npmjs.org/@tik-choco%2Fmistlib")
    if status != 200:
        return [f"npm @tik-choco/mistlib: HTTP {status}"]
    metadata = json.loads(body)
    problems = []
    if version not in metadata.get("versions", {}):
        problems.append(f"npm: @tik-choco/mistlib@{version} is not published")
    tag = npm_dist_tag(version)
    current = metadata.get("dist-tags", {}).get(tag)
    # A newer release on the same channel is fine; an older one means the tag did not move.
    if current is None or semver_key(current) < semver_key(version):
        problems.append(f"npm: dist-tag {tag} is {current}, expected {version} or newer")
    return problems


def check_cdn(fetch, version):
    url = f"https://cdn.jsdelivr.net/npm/@tik-choco/mistlib@{version}/mistlib_wasm.js"
    status, body = fetch(url)
    if status != 200 or b"export" not in body:
        return [f"CDN: {url} returned HTTP {status}"]
    return []


def download_tag(fetch, repo, version, into):
    status, body = fetch(f"https://codeload.github.com/{repo}/tar.gz/refs/tags/v{quote(version)}")
    if status != 200:
        raise ValueError(f"source archive for v{version}: HTTP {status}")
    root = Path(into).resolve()
    with tarfile.open(fileobj=io.BytesIO(body), mode="r:gz") as archive:
        archive.extractall(root, filter="data")
    tops = [path for path in root.iterdir() if path.is_dir()]
    if len(tops) != 1:
        raise ValueError("unexpected source archive layout")
    return tops[0]


def documents(root, pages=True):
    """pages: Pages are built only from stable releases (qa/pages.py), so a prerelease's
    landing pages are never deployed and their site-relative links are not checked."""
    found = [root / name for name in DOCUMENTS if (root / name).is_file()]
    found += sorted((root / "skills").rglob("*.md")) if (root / "skills").is_dir() else []
    found += sorted((root / PAGES).glob("*.html")) if pages and (root / PAGES).is_dir() else []
    return found


def links(path):
    text = path.read_text(encoding="utf-8")
    if path.suffix == ".html":
        return set(_HREF.findall(text))
    prose = _FENCE.sub("", text)
    return set(_MD_LINK.findall(prose)) | {url.rstrip(".,;:") for url in _BARE_URL.findall(prose)}


def should_fetch(url):
    parsed = urlparse(url)
    host = (parsed.hostname or "").lower()
    if host not in CHECKED_HOSTS:
        return False
    if host in ("github.com", "raw.githubusercontent.com"):
        return bool(OWNED_PATH.match(parsed.path))
    return "__" not in url  # landing page placeholders are filled in when Pages are built


def check_links(fetch, root, pages=True):
    """Relative links must name a file at the tag; owned absolute links must answer 200."""
    problems, warnings, remote = [], [], {}
    for document in documents(root, pages):
        where = document.relative_to(root).as_posix()
        for target in sorted(links(document)):
            if target.startswith(("mailto:", "#")) or target.startswith("javascript:"):
                continue
            if re.match(r"^[a-z][a-z0-9+.-]*:", target, re.IGNORECASE):
                if target.startswith("https://") and should_fetch(target):
                    remote.setdefault(urldefrag(target)[0], where)
                continue
            path = urldefrag(target)[0]
            if document.suffix == ".html" or not path:
                continue  # page-relative assets exist only in the built site
            resolved = (document.parent / path).resolve()
            if not resolved.is_relative_to(root) or not resolved.exists():
                problems.append(f"{where}: link {target} does not exist at the release tag")
    for url, where in sorted(remote.items()):
        status, _ = fetch(url)
        if status == 200:
            continue
        message = f"{where}: {url} returned {'a network error' if status == 0 else f'HTTP {status}'}"
        (warnings if status in (0, 403, 429) or status >= 500 else problems).append(message)
    return problems, warnings


def check(fetch, repo, version):
    validate_version(version)
    problems = check_release(fetch, repo, version) + check_npm(fetch, version) + check_cdn(fetch, version)
    warnings = []
    with tempfile.TemporaryDirectory(prefix="mistlib-released-") as temp:
        try:
            root = download_tag(fetch, repo, version, temp)
        except ValueError as error:
            return problems + [str(error)], warnings
        for name, run in (("version pins", check_readme_versions), ("agent skills", check_skills)):
            try:
                run(root, version)
            except (OSError, ValueError) as error:
                problems.append(f"{name} at v{version}: {error}")
        link_problems, warnings = check_links(fetch, root, pages="-" not in version)
        problems += link_problems
    return problems, warnings


def latest(fetch, repo, channel):
    status, body = fetch(f"https://api.github.com/repos/{repo}/releases?per_page=100",
                         accept="application/vnd.github+json")
    if status != 200:
        raise ValueError(f"release list: HTTP {status}")
    versions = [release["tag_name"].removeprefix("v") for release in json.loads(body)
                if not release.get("draft") and release["tag_name"].startswith("v")]
    versions = [value for value in versions if npm_dist_tag(value) == channel]
    if not versions:
        raise ValueError(f"no published release on channel {channel}")
    return max(versions, key=semver_key)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    which = parser.add_mutually_exclusive_group(required=True)
    which.add_argument("--version")
    which.add_argument("--latest", metavar="CHANNEL", help="npm dist-tag name, e.g. latest or beta")
    parser.add_argument("--repo", default=os.environ.get("GITHUB_REPOSITORY", "tik-choco-lab/mistlib"))
    args = parser.parse_args(argv)
    fetch = Fetcher(token=os.environ.get("GH_TOKEN") or os.environ.get("GITHUB_TOKEN"))
    version = args.version or latest(fetch, args.repo, args.latest)
    problems, warnings = check(fetch, args.repo, version)
    for warning in warnings:
        print(f"warning: {warning}")
    if problems:
        print(f"v{version} as published has {len(problems)} problem(s):")
        for problem in problems:
            print(f"  - {problem}")
        return 1
    print(f"v{version}: release assets, npm, CDN, version pins, skills and links match.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
