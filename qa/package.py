"""Build distribution archives once; QA and publishing consume these exact files."""

import argparse
import hashlib
import html
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import tomllib
import zipfile

ROOT = Path(__file__).resolve().parent.parent
BINARIES = {"linux-x86_64": "libmistlib.so", "windows-x86_64": "mistlib.dll", "macos-aarch64": "libmistlib.dylib"}
README_VERSION_PREFIXES = (
    "**mistlib v",
    "@tik-choco/mistlib@",
    "https://cdn.jsdelivr.net/npm/@tik-choco/mistlib@",
    "https://github.com/tik-choco-lab/mistlib/releases/tag/v",
)
# Public documents that name the current release, with the pins each must contain.
VERSIONED_FILES = {
    "README.md": README_VERSION_PREFIXES,
    "README.ja.md": README_VERSION_PREFIXES,
    "README.zh.md": README_VERSION_PREFIXES,
    "llms.txt": README_VERSION_PREFIXES[1:3],
    "skills/mistlib/SKILL.md": README_VERSION_PREFIXES,
}
README_PIN = re.compile(
    "(" + "|".join(map(re.escape, README_VERSION_PREFIXES)) + ")"
    r"([0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?)"
    r"(?=$|[\s*/`\")])"
)
# Public guides whose samples must only use the API the packaged WASM module exports.
# readme_parity.rs keeps the translated READMEs' code identical to README.md, and
# check-parity.mjs does the same for the homepages, so checking each file here means
# every language's guide runs against the archive being published.
DOCUMENTED_API_FILES = ("README.md", "README.ja.md", "README.zh.md")
DOCUMENTED_API_PAGES = ".github/pages"
_MODULE = r"""(?P<quote>["'])(?:@tik-choco/mistlib|[^"'\s]*/mistlib_wasm\.js)(?P=quote)"""
_STATIC_IMPORT = re.compile(r"\bimport\s+(?:([A-Za-z_$][\w$]*)\s*,?\s*)?(?:\{([^{}]*)\}\s*)?from\s*" + _MODULE)
_DYNAMIC_IMPORT = re.compile(r"\{([^{}]*)\}\s*=\s*await\s+import\(\s*" + _MODULE + r"\s*\)")
_SAMPLE_FENCE = re.compile(r"^ {0,3}(```|~~~)[ \t]*(js|javascript|mjs|ts|typescript|html)\b[^\n]*\n(.*?)^ {0,3}\1[ \t]*$",
                           re.MULTILINE | re.DOTALL | re.IGNORECASE)
_PAGE_CODE = re.compile(r"<pre\b[^>]*>\s*<code\b[^>]*>(.*?)</code>\s*</pre>", re.DOTALL | re.IGNORECASE)


def exported_api(declarations):
    """Map each value exported by a wasm-bindgen .d.ts to its enum members (None for non-enums)."""
    exports = {}
    for match in re.finditer(r"^export\s+(?:declare\s+)?(?:const\s+)?enum\s+(\w+)\s*\{(.*?)^\}", declarations,
                             re.MULTILINE | re.DOTALL):
        body = re.sub(r"/\*.*?\*/|//[^\n]*", "", match[2], flags=re.DOTALL)
        exports[match[1]] = set(re.findall(r"^\s*(\w+)\s*(?:=|,|$)", body, re.MULTILINE))
    for name in re.findall(r"^export\s+(?:declare\s+)?(?:function|class|const|let|var|type|interface)\s+(\w+)",
                           declarations, re.MULTILINE):
        exports.setdefault(name, None)
    if re.search(r"^export\s+default\b", declarations, re.MULTILINE):
        exports["default"] = None
    return exports


def _bindings(names, separator):
    """Yield (imported, local) pairs from an import or destructuring list."""
    for item in names.split(","):
        item = re.sub(r"/\*.*?\*/|//[^\n]*", "", item, flags=re.DOTALL).strip()
        if item:
            imported, _, local = (part.strip() for part in item.partition(separator))
            yield imported, local or imported


def documented_api(text, *, page=False):
    """Return the (imported, local) bindings and `Local.Member` uses of the WASM module in a guide's samples."""
    samples = [html.unescape(code) for code in _PAGE_CODE.findall(text)] if page else \
        [match[3] for match in _SAMPLE_FENCE.finditer(text)]
    found = []
    for code in samples:
        bindings = []
        for match in _STATIC_IMPORT.finditer(code):
            if match[1]:
                bindings.append(("default", match[1]))
            bindings.extend(_bindings(match[2] or "", " as "))
        for match in _DYNAMIC_IMPORT.finditer(code):
            bindings.extend(_bindings(match[1], ":"))
        for imported, local in bindings:
            members = set(re.findall(rf"(?<![\w$.]){re.escape(local)}\.(\w+)", code))
            found.append((imported, members))
    return found


def check_documented_api(directory, declarations_path):
    """Fail when a public guide imports a name, or uses an enum member, the package does not export."""
    exports = exported_api(Path(declarations_path).read_text(encoding="utf-8"))
    directory = Path(directory)
    documents = [(directory / name, False) for name in DOCUMENTED_API_FILES]
    documents += [(page, True) for page in sorted((directory / DOCUMENTED_API_PAGES).glob("*.html"))]
    problems = []
    for path, page in documents:
        if not path.is_file():
            problems.append(f"{path.name}: missing")
            continue
        uses = documented_api(path.read_text(encoding="utf-8"), page=page)
        if not uses:
            problems.append(f"{path.name}: no sample imports the WASM module")
        for imported, members in uses:
            if imported not in exports:
                problems.append(f"{path.name}: imports {imported}, which the package does not export")
            elif exports[imported] is not None:
                problems.extend(f"{path.name}: uses {imported}.{member}, which the package does not export"
                                for member in sorted(members - exports[imported]))
    if problems:
        raise ValueError("documented samples drift from the WASM API:\n" + "\n".join(sorted(set(problems))))


def public_documents():
    """The upstream repository keeps the public guides in an overlay; the public one at its root."""
    overlay = ROOT / "publish" / "overlay"
    return overlay if overlay.is_dir() else ROOT


def sha256(path):
    with open(path, "rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def validate_version(value):
    core, separator, suffix = value.partition("-")
    if not re.fullmatch(r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)", core):
        raise ValueError("invalid release version")
    if separator and any(not re.fullmatch(r"[0-9A-Za-z-]+", part) or
                         (part.isdigit() and len(part) > 1 and part.startswith("0")) for part in suffix.split(".")):
        raise ValueError("invalid prerelease version")
    return value


class _DefaultBump(str):
    """Distinguish the default minor bump from an explicit minor argument."""


_DEFAULT_BUMP = _DefaultBump("minor")


def next_version(current: str, channel: str, bump: str = _DEFAULT_BUMP) -> str:
    validate_version(current)
    if channel not in ("beta", "stable"):
        raise ValueError("channel must be beta or stable")
    if bump not in ("minor", "patch", "major"):
        raise ValueError("bump must be minor, patch or major")
    core, _, suffix = current.partition("-")
    if suffix:
        if not re.fullmatch(r"beta\.[0-9]+", suffix):
            raise ValueError("only beta.N prereleases are part of the beta/stable cycle")
        if bump is not _DEFAULT_BUMP:
            raise ValueError("explicit bump is not allowed during a beta cycle; finish with stable first")
        return core if channel == "stable" else f"{core}-beta.{int(suffix.split('.')[1]) + 1}"
    if channel == "stable":
        raise ValueError("already stable; start a beta first")
    major, minor, patch = map(int, core.split("."))
    if bump == "major":
        major, minor, patch = major + 1, 0, 0
    elif bump == "minor":
        minor, patch = minor + 1, 0
    else:
        patch += 1
    return f"{major}.{minor}.{patch}-beta.1"


def semver_key(value):
    """SemVer precedence for validated release versions (numeric identifiers first)."""
    core, _, suffix = validate_version(value).partition("-")
    identifiers = tuple((0, int(part)) if part.isdigit() else (1, part)
                        for part in suffix.split(".")) if suffix else ()
    return (*map(int, core.split(".")), not bool(suffix), identifiers)


def npm_dist_tag(version: str) -> str:
    _, separator, suffix = validate_version(version).partition("-")
    if not separator:
        return "latest"
    first = suffix.split(".")[0]
    return first if re.fullmatch(r"[a-z]+", first) else "next"


def version():
    versions = {tomllib.loads((ROOT / crate / "Cargo.toml").read_text())["package"]["version"]
                for crate in ("mistlib-core", "mistlib-native", "mistlib-wasm")}
    if len(versions) != 1:
        raise ValueError("crate versions disagree")
    return validate_version(versions.pop())


def check_readme_versions(directory, expected, *, update=False):
    """Validate the documented release and optionally update its pins."""
    validate_version(expected)
    updates = {}
    for name, required in VERSIONED_FILES.items():
        path = Path(directory) / name
        text = path.read_bytes().decode("utf-8")
        pins = README_PIN.findall(text)
        missing = set(required) - {prefix for prefix, _ in pins}
        if missing:
            raise ValueError(f"{name}: missing version after {', '.join(sorted(missing))}")
        found = {value for _, value in pins}
        if update:
            updates[path] = README_PIN.sub(lambda match: match[1] + expected, text)
        elif found != {expected}:
            raise ValueError(f"{name}: pins {', '.join(sorted(found))}; expected {expected}")
        for match in _DEVELOP_LINK.finditer(text):
            raise ValueError(f"{name}: {match[0]} points at unreleased develop; link to main or a release tag")

    for path, text in updates.items():
        path.write_bytes(text.encode("utf-8"))


# Users and agents read the released documents; develop can describe behavior no release has.
_DEVELOP_LINK = re.compile(r"https://github\.com/tik-choco-lab/mistlib/(?:blob|tree)/develop\b[^\s)]*")
_SKILL_NAME = re.compile(r"^[a-z0-9]+(?:-[a-z0-9]+)*$")
_MARKDOWN_LINK = re.compile(r"\[[^\]]*\]\(([^()\s]+)\)")
_SEMVER = re.compile(r"(?<![\w.])v?([0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?)(?![\w-]|\.[0-9])")
_FENCE = re.compile(r"^ {0,3}(```|~~~).*?^ {0,3}\1[ \t]*$", re.MULTILINE | re.DOTALL)
SKILL_READMES = ("README.md", "README.ja.md", "README.zh.md")


def _frontmatter(text):
    lines = text.split("\n")
    if not lines or lines[0].strip() != "---":
        return None
    fields = {}
    for line in lines[1:]:
        if line.strip() == "---":
            return fields
        key, separator, value = line.partition(":")
        if separator and key.strip() and not key.startswith((" ", "\t")):
            fields[key.strip()] = value.strip().strip("\"'")
    return None


def heading_slugs(text):
    """GitHub-style anchors of the Markdown headings outside fenced code."""
    slugs = set()
    seen = {}
    for line in _FENCE.sub("", text).split("\n"):
        match = re.match(r"^ {0,3}#{1,6}[ \t]+(.*?)[ \t#]*$", line)
        if not match:
            continue
        title = re.sub(r"\[([^\]]*)\]\([^)]*\)", r"\1", match[1])
        slug = "".join(ch for ch in title.lower() if ch.isalnum() or ch in " -_").replace(" ", "-")
        count = seen.get(slug, 0)
        seen[slug] = count + 1
        slugs.add(slug if count == 0 else f"{slug}-{count}")
    return slugs


def skill_versions(text):
    """Version numbers a skill names, without a sentence's trailing period."""
    return {match[1].rstrip(".") for match in _SEMVER.finditer(text)}


def check_skills(directory, expected):
    """Validate the agent skills published next to the READMEs.

    Each skill needs valid frontmatter, links that resolve inside the public documents,
    only versions that are the crate version or listed in COMPATIBILITY.md, and a link
    from every README so that the guides in each language point to it.
    """
    root = Path(directory).resolve()
    compatibility = (root / "COMPATIBILITY.md").read_text(encoding="utf-8")
    listed = skill_versions(compatibility)
    readmes = {name: (root / name).read_text(encoding="utf-8") for name in SKILL_READMES}
    problems = []
    skills = sorted((root / "skills").glob("*/SKILL.md"))
    if not skills:
        problems.append("skills/: no SKILL.md found")
    for skill in skills:
        folder = skill.parent
        label = skill.relative_to(root).as_posix()
        meta = _frontmatter(skill.read_text(encoding="utf-8"))
        if meta is None:
            problems.append(f"{label}: missing frontmatter delimited by --- lines")
            meta = {}
        name = meta.get("name", "")
        if name != folder.name:
            problems.append(f"{label}: name {name!r} must equal the directory name {folder.name!r}")
        if not _SKILL_NAME.match(name) or len(name) > 64:
            problems.append(f"{label}: name {name!r} must be lowercase words joined by hyphens, at most 64 characters")
        description = meta.get("description", "")
        if not description or len(description) > 1024 or "<" in description or ">" in description:
            problems.append(f"{label}: description must be 1-1024 characters without < or >")
        for document in sorted(folder.rglob("*.md")):
            where = document.relative_to(root).as_posix()
            text = document.read_text(encoding="utf-8")
            for target in _MARKDOWN_LINK.findall(_FENCE.sub("", text)):
                if re.match(r"^[a-z][a-z0-9+.-]*:", target, re.IGNORECASE):
                    continue
                path, _, fragment = target.partition("#")
                resolved = (document.parent / path).resolve() if path else document
                if not resolved.is_relative_to(root) or not resolved.is_file():
                    problems.append(f"{where}: link {target} does not resolve to a public file")
                elif fragment and resolved.suffix == ".md" and \
                        fragment not in heading_slugs(resolved.read_text(encoding="utf-8")):
                    problems.append(f"{where}: link {target} names a heading that does not exist")
            for value in sorted(skill_versions(text) - listed - {expected}):
                problems.append(f"{where}: version {value} is neither {expected} nor listed in COMPATIBILITY.md")
        link = f"skills/{folder.name}/SKILL.md"
        for readme, text in readmes.items():
            if f"]({link})" not in text:
                problems.append(f"{readme}: does not link to {link}")
    if problems:
        raise ValueError("agent skills drift from the public documents:\n" + "\n".join(problems))


def build(args):
    out = Path(args.out).resolve()
    out.mkdir(parents=True, exist_ok=True)
    release_version = version()
    commit = os.environ.get("GITHUB_SHA") or subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    manifest = {"schema": 1, "version": release_version, "commit": commit, "files": {}}
    with tempfile.TemporaryDirectory(prefix="mistlib-package-") as temp:
        staging = Path(temp)
        if args.kind == "native":
            binary = Path(args.binary).resolve()
            if not binary.is_file() or binary.stat().st_size == 0:
                raise ValueError("missing native binary")
            archive = out / f"mistlib-native-{args.target}-v{release_version}.zip"
            with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as target:
                target.write(binary, BINARIES[args.target])
                for name in ("LICENSE", "README.md"):
                    target.write(ROOT / name, name)
            manifest.update({"id": f"native-{args.target}", "binary": BINARIES[args.target], "binarySha256": sha256(binary)})
        else:
            pkg = staging / "pkg"
            shutil.copytree(args.pkg, pkg)
            # Never ship the previous build's tgz or incidental output.
            for item in pkg.iterdir():
                if item.name not in {"package.json", "mistlib_wasm.js", "mistlib_wasm_bg.wasm", "mistlib_wasm.d.ts", "snippets"}:
                    if item.is_dir():
                        shutil.rmtree(item)
                    else:
                        item.unlink()
            for name in ("LICENSE", "README.md"):
                shutil.copyfile(ROOT / name, pkg / name)
            check_documented_api(public_documents(), pkg / "mistlib_wasm.d.ts")
            metadata = json.loads((pkg / "package.json").read_text())
            if metadata["version"] != release_version:
                raise ValueError("WASM package is stale; rebuild it before packaging")
            wasm_package = tomllib.loads((ROOT / "mistlib-wasm" / "Cargo.toml").read_text())["package"]
            metadata.update({"name": "@tik-choco/mistlib", "version": release_version,
                             "description": wasm_package["description"], "keywords": wasm_package["keywords"],
                             "repository": {"type": "git", "url": "git+https://github.com/tik-choco-lab/mistlib.git"},
                             "homepage": "https://github.com/tik-choco-lab/mistlib"})
            # wasm-pack's generated whitelist may omit imported JS modules.
            # These snippets are runtime dependencies, not optional debug files.
            if (pkg / "snippets").exists() and "files" in metadata:
                metadata["files"] = sorted(set(metadata["files"]) | {"snippets"})
            (pkg / "package.json").write_text(json.dumps(metadata, indent=2) + "\n")
            result = subprocess.check_output(["npm", "pack", "--json", "--ignore-scripts", "--pack-destination", str(out)], cwd=pkg, text=True)
            packed = json.loads(result)[0]
            required = {"mistlib_wasm.js", "mistlib_wasm_bg.wasm", "mistlib_wasm.d.ts", "README.md", "LICENSE", "package.json"}
            required.update(file.relative_to(pkg).as_posix() for file in (pkg / "snippets").rglob("*") if file.is_file())
            if not required.issubset({file["path"] for file in packed["files"]}):
                raise ValueError("npm archive omits required files")
            tarball = out / packed["filename"]
            manifest["files"][tarball.name] = sha256(tarball)
            archive = out / f"mistlib-wasm-v{release_version}.zip"
            with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as target:
                for file in sorted(pkg.rglob("*")):
                    if file.is_file():
                        target.write(file, file.relative_to(staging))
                for name in ("LICENSE", "README.md"):
                    target.write(ROOT / name, name)
            manifest.update({"id": "wasm", "package": tarball.name})
        manifest["files"][archive.name] = sha256(archive)
    (out / f"candidate-{manifest['id']}.json").write_text(json.dumps(manifest, indent=2) + "\n")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="kind", required=True)
    native = sub.add_parser("native")
    native.add_argument("--binary", required=True)
    native.add_argument("--target", choices=BINARIES, required=True)
    native.add_argument("--out", required=True)
    wasm = sub.add_parser("wasm")
    wasm.add_argument("--pkg", required=True)
    wasm.add_argument("--out", required=True)
    show_version = sub.add_parser("version")
    show_version.add_argument("value", nargs="?")
    next_release = sub.add_parser("next-version")
    next_release.add_argument("current")
    next_release.add_argument("channel", choices=("beta", "stable"))
    next_release.add_argument("--bump", choices=("minor", "patch", "major"), default=_DEFAULT_BUMP)
    compare = sub.add_parser("compare")
    compare.add_argument("left")
    compare.add_argument("right")
    dist_tag = sub.add_parser("npm-dist-tag")
    dist_tag.add_argument("value")
    readme = sub.add_parser("readme-version", help="check the public README pins against the crate version")
    readme.add_argument("--set", action="store_true", help="update the pins to match the crates")
    sub.add_parser("skills", help="check the public agent skills against COMPATIBILITY.md and the READMEs")
    docs_api = sub.add_parser("docs-api", help="check the public guides' samples against a built WASM package")
    docs_api.add_argument("--pkg", default=str(ROOT / "mistlib-wasm" / "pkg"))
    args = parser.parse_args()
    if args.kind == "docs-api":
        try:
            check_documented_api(public_documents(), Path(args.pkg) / "mistlib_wasm.d.ts")
        except (OSError, ValueError) as error:
            sys.exit(f"error: {error}")
        print("Documented samples match the WASM API.")
    elif args.kind == "readme-version":
        try:
            expected = version()
            check_readme_versions(ROOT / "publish" / "overlay", expected, update=args.set)
        except (OSError, ValueError) as error:
            sys.exit(f"error: {error}")
        print(expected)
    elif args.kind == "skills":
        try:
            check_skills(public_documents(), version())
        except (OSError, ValueError) as error:
            sys.exit(f"error: {error}")
        print("Agent skills match the public documents.")
    elif args.kind == "version":
        print(validate_version(args.value) if args.value is not None else version())
    elif args.kind in ("next-version", "compare", "npm-dist-tag"):
        try:
            if args.kind == "next-version":
                print(next_version(args.current, args.channel, args.bump))
            elif args.kind == "compare":
                left, right = semver_key(args.left), semver_key(args.right)
                print((left > right) - (left < right))
            else:
                print(npm_dist_tag(args.value))
        except ValueError as error:
            sys.exit(f"error: {error}")
    else:
        build(args)


if __name__ == "__main__":
    main()
