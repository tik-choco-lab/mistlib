"""Fetch and verify the pinned GitHub release artifacts for compatibility QA."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
from tempfile import NamedTemporaryFile
from urllib.parse import quote
from urllib.request import Request, urlopen
from zipfile import BadZipFile, ZipFile


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def verify(path, expected, name=None):
    actual = sha256(path)
    if actual != expected:
        raise ValueError(f"SHA-256 mismatch for {name or path}: expected {expected}, got {actual}")


def write_verified(source, destination, expected, mode=None):
    stream = NamedTemporaryFile(dir=destination.parent, delete=False)
    temp = Path(stream.name)
    try:
        with stream:
            shutil.copyfileobj(source, stream)
        verify(temp, expected, destination)
        if mode:
            temp.chmod(mode)
        temp.replace(destination)
    finally:
        temp.unlink(missing_ok=True)


def component(name):
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._+-]*", name):
        raise ValueError(f"invalid path component {name!r}")
    return name


def fetch_asset(base, asset, directory, opener, token):
    name = component(asset["name"])
    path = directory / name
    if path.exists():
        verify(path, asset["sha256"])
    else:
        request = Request(f"{base}/{quote(name)}")
        if token:
            # GitHub redirects downloads to asset storage. Keep the token on GitHub.
            request.add_unredirected_header("Authorization", f"Bearer {token}")
        with opener(request, timeout=60) as source:
            write_verified(source, path, asset["sha256"])
    return path


def extract_native(path, directory, binary_sha256):
    directory.mkdir(exist_ok=True)
    with ZipFile(path) as archive:
        binary = archive.getinfo("libmistlib.so")
        with archive.open(binary) as source:
            if hashlib.file_digest(source, "sha256").hexdigest() != binary_sha256:
                raise ValueError(f"SHA-256 mismatch for libmistlib.so in {path}")
        for member in archive.infolist():
            destination = directory / component(member.filename)
            mode = member.external_attr >> 16
            if member.is_dir() or stat.S_ISLNK(mode):
                raise ValueError(f"invalid native zip member {member.filename!r}")
            with archive.open(member) as source:
                expected = hashlib.file_digest(source, "sha256").hexdigest()
            if destination.exists():
                verify(destination, expected)
            else:
                with archive.open(member) as source:
                    write_verified(source, destination, expected, mode & 0o777)


def fetch_baselines(manifest, out, *, opener=urlopen, token=None, native_platform=None):
    if manifest["schema"] != 1:
        raise ValueError("expected baselines schema 1")
    owner, repo_name = manifest["repo"].split("/")
    repo = f"{component(owner)}/{component(repo_name)}"
    native_platform = native_platform or f"{sys.platform}-{platform.machine()}"
    for slot, baseline in {**manifest["slots"], **manifest.get("restartSlots", {})}.items():
        tag = baseline["tag"]
        if tag is None:
            print(f"{slot}: skipped ({baseline['reason']})")
            continue
        directory = out / component(tag)
        directory.mkdir(parents=True, exist_ok=True)
        base = f"https://github.com/{repo}/releases/download/{quote(tag)}"
        assets = baseline["assets"]
        for kind in ("package", "wasm"):
            fetch_asset(base, assets[kind], directory, opener, token)
        native = assets["native"].get(native_platform)
        if native:
            archive = fetch_asset(base, native, directory, opener, token)
            extract_native(archive, directory / "native", native["binarySha256"])
        else:
            print(f"{slot} ({tag}): native not pinned for {native_platform}")
        print(f"{slot} ({tag}): verified")


def git_tree(directory):
    """Git tree SHA of every file under `directory`, computed in a throwaway index."""
    with tempfile.TemporaryDirectory(prefix="compat-src-git-") as git_dir:
        env = {**os.environ, "GIT_DIR": git_dir, "GIT_WORK_TREE": str(directory),
               "GIT_INDEX_FILE": str(Path(git_dir) / "index")}
        run = lambda *args: subprocess.run(["git", "-c", "core.autocrlf=false", "-c", "core.safecrlf=false", *args],
                                           env=env, check=True, capture_output=True, text=True).stdout.strip()
        run("init", "-q")
        run("add", "-A", "-f", ".")
        return run("write-tree")


def extract_source(archive, destination, top):
    with tarfile.open(archive) as tar:
        for member in tar.getmembers():
            parts = Path(member.name).parts
            if not parts or parts[0] != top or ".." in parts or Path(member.name).is_absolute():
                raise ValueError(f"unexpected source archive member {member.name!r}")
            if not (member.isfile() or member.isdir() or member.issym()):
                raise ValueError(f"unsupported source archive member {member.name!r}")
        tar.extractall(destination, filter="data")


def fetch_sources(manifest, out, *, opener=urlopen, token=None, tree=git_tree):
    """Downloads each pinned commit's source and accepts it only if its git tree SHA matches
    `sourceTree`. Used to regenerate the Rust API inventories instead of committing them."""
    owner, repo_name = (component(part) for part in manifest["repo"].split("/"))
    for slot, baseline in manifest["slots"].items():
        tag, commit = baseline["tag"], baseline.get("commit")
        if tag is None:
            print(f"{slot}: skipped ({baseline['reason']})")
            continue
        if not re.fullmatch(r"[0-9a-f]{40}", commit or "") or not re.fullmatch(r"[0-9a-f]{40}", baseline.get("sourceTree", "")):
            raise ValueError(f"{slot}: commit and sourceTree must be pinned")
        destination = out / component(tag)
        marker = destination / ".compat-source-tree"
        if marker.exists() and marker.read_text().strip() == baseline["sourceTree"]:
            print(f"{slot} ({tag}): source already verified")
            continue
        with tempfile.TemporaryDirectory(prefix="compat-src-") as temp:
            archive = Path(temp) / "source.tar.gz"
            request = Request(f"https://codeload.github.com/{owner}/{repo_name}/tar.gz/{commit}")
            if token:
                request.add_unredirected_header("Authorization", f"Bearer {token}")
            with opener(request, timeout=120) as source, archive.open("wb") as stream:
                shutil.copyfileobj(source, stream)
            top = f"{repo_name}-{commit}"
            extract_source(archive, Path(temp), top)
            actual = tree(Path(temp) / top)
            if actual != baseline["sourceTree"]:
                raise ValueError(f"{slot} ({tag}): source tree {actual} does not match pinned {baseline['sourceTree']}")
            shutil.rmtree(destination, ignore_errors=True)
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.move(str(Path(temp) / top), destination)
        marker.write_text(baseline["sourceTree"] + "\n")
        print(f"{slot} ({tag}): source verified (tree {baseline['sourceTree']})")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baselines", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--sources", type=Path,
                        help="also fetch each pinned commit's source here, verified by git tree SHA")
    args = parser.parse_args()
    try:
        manifest = json.loads(args.baselines.read_text())
        token = os.environ.get("GITHUB_TOKEN")
        fetch_baselines(manifest, args.out, token=token)
        if args.sources:
            fetch_sources(manifest, args.sources, token=token)
    except (OSError, ValueError, TypeError, KeyError, BadZipFile, tarfile.TarError,
            subprocess.CalledProcessError) as error:
        print(f"compat fetch: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
