"""Compare published Linux C, TypeScript, and default-feature Rust APIs."""

import argparse
from collections import defaultdict
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tarfile
import tomllib

from package import ROOT, semver_key, sha256, version

COMPAT = Path(__file__).with_name("compat")
WORK = ROOT / "target/compat"
# Rust inventories are about 1 MB per release and never gate a release, so they are
# generated locally (`--refresh-baselines --surface rust`) instead of being committed.
RUST_SNAPSHOTS = WORK / "api-baseline"
SURFACES = {
    "c_abi": "C ABI",
    "wasm": "Wasm API",
    "rust": "Rust API",
}
METHODS = {
    "c_abi": "Linux dynamic function exports (nm) and ffi.rs signatures",
    "wasm": "Exported TypeScript functions, classes and methods",
    "rust": "rustdoc JSON (Linux, default features, core and native)",
}
SOURCE_METHOD = "ffi.rs declarations only"
RUST_CRATES = {"mistlib-core": "mistlib_core", "mistlib-native": "mistlib"}
FFI = "mistlib-native/src/ffi.rs"
TOKEN = re.compile(
    r'/\*[\s\S]*?\*/|//[^\n]*|"(?:\\.|[^"\\])*"|\x60(?:\\.|[^\x60\\])*\x60'
    r"|[A-Za-z_$][\w$]*|[0-9]+|::|->|=>|\.\.\.|[^\s]"
)
C_DECLARATION = re.compile(
    r'(?:#\s*\[\s*(?:no_mangle|unsafe\s*\(\s*no_mangle\s*\))\s*\])'
    r'(?:\s*#\[[^\n]*\])*\s*pub\s+(?:unsafe\s+)?extern\s+"C"\s+fn\s+(\w+)\s*\('
)
C_SYMBOL = re.compile(r"[A-Za-z][A-Za-z0-9_]*")
OPEN = {"(": ")", "{": "}", "[": "]", "<": ">"}


def tokens(source):
    return [token for token in TOKEN.findall(source) if not token.startswith(("//", "/*"))]


def spelling(parts):
    """Canonical token spacing, retaining spaces between words."""
    return re.sub(r"(?<![\w$]) | (?![\w$])", "", " ".join(parts))


def until(parts, start, stops):
    """Find a delimiter at the current nesting level."""
    stack = []
    for index in range(start, len(parts)):
        token = parts[index]
        if not stack and token in stops:
            return index
        if token in OPEN:
            stack.append(OPEN[token])
        elif stack and token == stack[-1]:
            stack.pop()
    if not stack and None in stops:
        return len(parts)
    raise ValueError(f"missing delimiter {stops} near {spelling(parts[start:start + 12])}")


def parameters(parts, *, typescript=False):
    result = []
    start = 0
    while start < len(parts):
        stop = until(parts, start, {",", None})
        parameter = parts[start:stop]
        colon = until(parameter, 0, {":", None})
        if colon == len(parameter):
            result.append(spelling(parameter))
        else:
            markers = [p for p in parameter[:colon] if p in ("...", "?")] if typescript else []
            receiver = ["this", ":"] if typescript and parameter[0] == "this" else []
            result.append(spelling(receiver + markers + parameter[colon + 1:]))
        start = stop + 1
    return ",".join(result)


def c_declarations(source):
    # Replace comments while preserving strings, including the ABI literal.
    source = re.sub(r'/\*[\s\S]*?\*/|//[^\n]*|"(?:\\.|[^"\\])*"',
                    lambda match: " " if match[0].startswith("/") else match[0], source)
    items = {}
    for match in C_DECLARATION.finditer(source):
        # Signatures terminate at the first top-level body brace.
        candidate = source[match.end():].split("{", 1)[0]
        parts = tokens(candidate)
        end = until(parts, 0, {")"})
        output = spelling(parts[end + 2:]) if parts[end + 1:end + 2] == ["->"] else "()"
        items[match[1]] = f"({parameters(parts[:end])})->{output}"
    if not items:
        raise ValueError("no C ABI declarations found")
    return items


def c_exports(nm_output, declarations):
    result = {}
    for line in nm_output.splitlines():
        if not line.strip():
            continue
        name, kind, *_ = line.split()
        symbol = name.split("@", 1)[0]
        public_c_name = C_SYMBOL.fullmatch(symbol) and not symbol.startswith("rust_")
        if kind in {"T", "W", "i", "I"} and (symbol in declarations or public_c_name):
            result[name] = declarations.get(symbol, "signature unavailable")
    if not result:
        raise ValueError("no C ABI function exports found")
    return result


def c_surface(source, binary=None):
    declarations = c_declarations((source / FFI).read_text(encoding="utf-8"))
    if binary is None:
        return declarations
    output = subprocess.check_output(["nm", "-D", "--defined-only", "--format=posix", binary], text=True)
    return c_exports(output, declarations)


def ts_signature(parts, start, end):
    opening = until(parts, start, {"("})
    closing = until(parts, opening + 1, {")"})
    return (spelling(parts[start:opening]) +
            f"({parameters(parts[opening + 1:closing], typescript=True)})" +
            spelling(parts[closing + 1:end]))


def ts_items(source):
    parts = tokens(source)
    items = defaultdict(list)
    start = 0
    while start < len(parts):
        stop = until(parts, start, {";", "{", None})
        if parts[start] != "export":
            start = (until(parts, stop + 1, {"}"}) if parts[stop:stop + 1] == ["{"] else stop) + 1
            continue
        cursor = start + 1
        default = parts[cursor] == "default"
        if default:
            cursor += 1
        if parts[cursor] == "declare":
            cursor += 1
        kind, name = parts[cursor:cursor + 2]
        if kind == "function":
            stop = until(parts, cursor + 2, {";"})
            items["default" if default else name].append("function " + ts_signature(parts, cursor + 2, stop))
        elif kind == "class":
            body = until(parts, cursor + 2, {"{"})
            stop = until(parts, body + 1, {"}"})
            items[name].append("class " + spelling(parts[cursor + 2:body]))
            member = body + 1
            while member < stop:
                end = until(parts, member, {";", "}"})
                opening = until(parts[member:end], 0, {"(", ":", "=", None}) + member
                prefix = parts[member:opening]
                if parts[opening] == "(" and prefix and not {"private", "protected"}.intersection(prefix):
                    generic = prefix.index("<") if "<" in prefix else len(prefix)
                    label = prefix[:generic]
                    method = label.pop() if label[-1] != "?" else label.pop(-2)
                    member_name = f"{name}.{method}"
                    if "static" in label:
                        member_name = f"{name}::{method}"
                    items[member_name].append(spelling(label) + ts_signature(parts, member + generic, end))
                member = end + 1
        elif kind in {"interface", "enum"}:
            body = until(parts, cursor + 2, {"{"})
            stop = until(parts, body + 1, {"}"})
        else:
            stop = until(parts, cursor + 1, {";", None})
        start = stop + 1
    if not items:
        raise ValueError("no functions or classes found in TypeScript package entry point")
    return {item: sorted(set(signatures)) for item, signatures in items.items()}


def wasm_surface(path):
    with tarfile.open(path, "r:gz") as archive:
        metadata = json.load(archive.extractfile("package/package.json"))
        declaration = metadata.get("types") or metadata.get("typings")
        if declaration:
            member = f"package/{declaration.removeprefix('./')}"
        elif "package/mistlib_wasm.d.ts" in archive.getnames():
            member = "package/mistlib_wasm.d.ts"
        else:
            declarations = [entry.name for entry in archive.getmembers()
                            if entry.isfile() and entry.name.endswith(".d.ts")
                            and not entry.name.endswith(".wasm.d.ts")]
            if len(declarations) != 1:
                raise ValueError(f"{path}: cannot identify a unique TypeScript entry point")
            member, = declarations
        file = archive.extractfile(member)
        return ts_items(file.read().decode("utf-8"))


def rust_items(document):
    index, paths = document["index"], document["paths"]
    root = index[str(document["root"])]
    items = defaultdict(set)

    def normalize(value):
        if isinstance(value, list):
            return [normalize(item) for item in value]
        if isinstance(value, dict):
            if {"path", "id", "args"} <= value.keys():
                target = paths.get(str(value["id"]))
                name = "::".join(target["path"]) if target else value["path"]
                return {"path": name, "args": normalize(value["args"])}
            return {key: normalize(item) for key, item in value.items()}
        return value

    def signature(kind, data, member):
        if kind == "function":
            sig = data["sig"]
            return {"header": data["header"], "generics": data["generics"],
                    "inputs": [typ for _, typ in sig["inputs"]], "output": sig["output"],
                    "variadic": sig["is_c_variadic"],
                    **({"hasBody": data["has_body"]} if member else {})}
        if kind == "struct_field":
            return data
        if kind in {"type_alias", "assoc_type", "assoc_const", "constant", "static"}:
            # Preserve the declared type, and trait associated type bounds.
            return {key: data[key] for key in ("type", "generics", "bounds", "is_mutable") if key in data}
        if kind == "trait":
            return {key: value for key, value in data.items() if key not in ("items", "implementations")}
        if kind in {"struct", "enum", "union"}:
            value = {"generics": data["generics"]}
            if kind == "struct":
                value["shape"] = data["kind"] if isinstance(data["kind"], str) else next(iter(data["kind"]))
            return value
        if kind == "variant":
            shape = data["kind"]
            return {"shape": shape if isinstance(shape, str) else next(iter(shape)),
                    "discriminant": data["discriminant"]}
        return {}

    def walk(identity, name, ancestors=(), *, member=False):
        if identity in ancestors:
            return  # Module re-export cycle.
        item = index.get(str(identity))
        if item is None:
            if external := paths.get(str(identity)):
                items[name].add((external["kind"], "::".join(external["path"])))
            return
        (kind, data), = item["inner"].items()
        if kind == "use":
            target = index.get(str(data["id"]))
            if data["is_glob"] and target and "module" in target["inner"]:
                children = target["inner"]["module"]["items"]
                for child in children:
                    public_child(child, name.rsplit("::", 1)[0], (*ancestors, identity))
            elif not data["is_glob"]:
                walk(data["id"], name, (*ancestors, identity))
            return
        declaration = normalize(signature(kind, data, member))
        if {"other": "#[non_exhaustive]"} in item.get("attrs", []):
            declaration["nonExhaustive"] = True
        items[name].add((kind, json.dumps(declaration, sort_keys=True, separators=(",", ":"))))
        lineage = (*ancestors, identity)
        if kind == "module":
            for child in data["items"]:
                public_child(child, name, lineage)
        if kind in {"enum", "trait"}:
            for child in data["variants" if kind == "enum" else "items"]:
                entry = index[str(child)]
                walk(child, f"{name}::{entry['name']}", lineage, member=kind == "trait")
        if kind in {"struct", "union", "variant"}:
            shape = data.get("kind", {"plain": data})
            if isinstance(shape, dict):
                fields = shape.get("tuple", shape.get("plain", shape.get("struct", {})))
                if isinstance(fields, dict):
                    fields = fields.get("fields", [])
                for field in fields:
                    if field is not None:
                        entry = index[str(field)]
                        walk(field, f"{name}::{entry['name']}", lineage)
        for impl_id in data.get("impls", []) if kind in {"struct", "enum", "union", "type_alias"} else ():
            impl = index[str(impl_id)]["inner"]["impl"]
            if impl["trait"] is None:
                for child in impl["items"]:
                    public_child(child, name, lineage)

    def public_child(identity, parent, ancestors):
        child = index[str(identity)]
        if child["visibility"] == "public":
            use = child["inner"].get("use")
            label = use["name"] if use else child["name"]
            walk(identity, f"{parent}::{label}", ancestors)

    walk(document["root"], root["name"])
    return {item: [f"{kind} {sig}" if sig != "{}" else kind for kind, sig in sorted(signatures)]
            for item, signatures in items.items()}


def rust_surface(source, target, toolchain):
    env = {**os.environ, "RUSTC_BOOTSTRAP": "1"}
    items = {}
    for crate, document in RUST_CRATES.items():
        subprocess.run(["cargo", f"+{toolchain}", "rustdoc", "--locked", "--target-dir", target.resolve(),
                        "-p", crate, "--lib", "--", "-Z", "unstable-options", "--output-format", "json"],
                       cwd=source, env=env, check=True)
        items.update(rust_items(read_json(target / "doc" / f"{document}.json")))
    return items


def read_json(path):
    return json.loads(path.read_text(encoding="utf-8"))


def write_json(path, data):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(data, indent=2, sort_keys=True) + "\n", encoding="utf-8")


def pins(path):
    manifest = read_json(path)
    if manifest["schema"] != 1:
        raise ValueError("unsupported baseline manifest schema")
    result = {}
    for pin in manifest["slots"].values():
        if pin["tag"] is not None:
            if not re.fullmatch(r"v[\w.-]+", pin["tag"]):
                raise ValueError(f"invalid baseline tag {pin['tag']}")
            if result.setdefault(pin["tag"], pin) != pin:
                # Different slots may pin the same tag for different reasons.
                if any(result[pin["tag"]][key] != pin[key] for key in ("commit", "assets")):
                    raise ValueError(f"conflicting baseline pins for {pin['tag']}")
    if not result:
        raise ValueError("no pinned API baselines")
    return dict(sorted(result.items()))


def snapshot_header(surface, pin):
    native, package = pin["assets"]["native"]["linux-x86_64"], pin["assets"]["package"]
    assets = {native["name"]: native["sha256"], package["name"]: package["sha256"]}
    return {"schema": 1, "surface": surface, "tag": pin["tag"], "commit": pin["commit"],
            "assetSha256": assets, "method": METHODS[surface]}


def toolchain(source):
    return tomllib.loads((source / "rust-toolchain.toml").read_text())["toolchain"]["channel"]


def generate_snapshots(args, selected, baselines):
    cargo_target = args.work / "rustdoc/build"
    installed = (subprocess.check_output(["rustup", "toolchain", "list", "--quiet"], text=True).splitlines()
                 if "rust" in selected else [])
    for tag, pin in baselines.items():
        artifact_dir = args.artifacts / tag
        source = args.baseline_sources / tag
        package = artifact_dir / pin["assets"]["package"]["name"]
        binary = artifact_dir / "native/libmistlib.so"
        if sha256(binary) != pin["assets"]["native"]["linux-x86_64"]["binarySha256"]:
            raise ValueError(f"{tag}: extracted native binary hash mismatch")
        for name, digest in snapshot_header("c_abi", pin)["assetSha256"].items():
            if sha256(artifact_dir / name) != digest:
                raise ValueError(f"{tag}: hash mismatch for {name}")
        for surface in selected:
            snapshot = snapshot_header(surface, pin)
            if surface == "c_abi":
                snapshot["items"] = c_surface(source, binary)
                snapshot["declarations"] = c_surface(source)
            elif surface == "wasm":
                snapshot["items"] = wasm_surface(package)
            else:
                pinned = toolchain(source)
                chosen = pinned if any(i == pinned or i.startswith(pinned + "-") for i in installed) else toolchain(ROOT)
                copy = args.work / "rust-src" / tag
                shutil.copytree(source, copy, dirs_exist_ok=True, ignore=shutil.ignore_patterns("target", ".git"))
                snapshot.update(items=rust_surface(copy, cargo_target, chosen),
                                toolchain=chosen, pinnedToolchain=pinned)
            directory = args.rust_snapshots if surface == "rust" else args.snapshots
            write_json(directory / tag / f"{surface}.json", snapshot)


def load_allowlist(path, candidate):
    if not path.exists():
        return {}
    entries = read_json(path)
    if not isinstance(entries, list):
        raise ValueError("API allowlist must be a JSON array")
    allowed = {}
    seen = set()
    for entry in entries:
        surface, item, reason, deprecated, removable = (
            entry[key] for key in ("surface", "item", "reason", "deprecatedIn", "removableAfter"))
        key = (surface, item)
        if (surface not in SURFACES or not item or not isinstance(reason, str) or not reason.strip()
                or key in seen or semver_key(deprecated) >= semver_key(removable)):
            raise ValueError(f"invalid API allowlist entry: {entry}")
        seen.add(key)
        if semver_key(candidate) >= semver_key(removable):
            allowed[key] = entry
    return allowed


# Surfaces whose breaking changes block a release. The Rust API is internal before 1.0
# (docs/publish/SUPPORT_POLICY.md): its changes are reported, never gated.
GATED = {"c_abi", "wasm"}
_C_SIGNATURE = re.compile(r"^\((.*)\)->(.*)$")
_TS_SIGNATURE = re.compile(r"^function \((.*)\):(.*)$")


def _split_top(text):
    parts, depth, current = [], 0, ""
    for char in text:
        depth += char in "(<[{"
        depth -= char in ")>]}"
        if char == "," and depth == 0:
            parts.append(current)
            current = ""
        else:
            current += char
    return [part for part in [*parts, current] if part]


def c_widened(old, new):
    """`T` -> `Option<T>` for a callback parameter: same C ABI (nullable function pointer),
    and every call that was valid before (a non-NULL pointer) stays valid."""
    old_match, new_match = _C_SIGNATURE.match(old or ""), _C_SIGNATURE.match(new or "")
    if not old_match or not new_match or old_match[2] != new_match[2]:
        return False
    before, after = _split_top(old_match[1]), _split_top(new_match[1])
    return len(before) == len(after) and before != after and all(
        a == b or (b == f"Option<{a}>" and re.fullmatch(r"\w*Callback\w*|unsafe extern \"C\" fn.*", a))
        for a, b in zip(before, after))


def ts_widened(old, new):
    """Every old overload is still callable: the new one only appends optional parameters."""
    def widened(before, after):
        old_match, new_match = _TS_SIGNATURE.match(before), _TS_SIGNATURE.match(after)
        if not old_match or not new_match or old_match[2] != new_match[2]:
            return False
        a, b = _split_top(old_match[1]), _split_top(new_match[1])
        return len(b) > len(a) and b[:len(a)] == a and all(param.startswith("?") for param in b[len(a):])
    return all(any(o == n or widened(o, n) for n in new) for o in old)


def compare(before, after, surface, allowed):
    changes = []
    for item in sorted(before.keys() | after.keys()):
        old, new = before.get(item), after.get(item)
        if old == new:
            continue
        if old is None or (surface == "wasm" and new is not None and set(old) <= set(new)):
            kind = "added"
        elif new is None:
            kind = "removed"
        elif (surface == "c_abi" and c_widened(old, new)) or (surface == "wasm" and ts_widened(old, new)):
            kind = "widened"
        else:
            kind = "changed"
        breaking = kind in ("removed", "changed")
        change = {"item": item, "kind": kind, "before": old, "after": new, "breaking": breaking,
                  "gated": breaking and surface in GATED}
        if change["breaking"] and (surface, item) in allowed:
            change["allowlist"] = allowed[surface, item]
        changes.append(change)
    return changes


def evaluate(snapshots, baselines, dev, methods, commit, candidate, hashes, allowlist, rust_toolchain=None,
             rust_snapshots=None):
    allowed = load_allowlist(allowlist, candidate)
    reports = {}
    for tag, pin in baselines.items():
        reports[tag] = {}
        for surface, items in dev.items():
            path = (rust_snapshots or RUST_SNAPSHOTS if surface == "rust" else snapshots) / tag / f"{surface}.json"
            snapshot = read_json(path)
            if any(snapshot.get(key) != value for key, value in snapshot_header(surface, pin).items()):
                raise ValueError(f"snapshot does not match baseline pin: {path}")
            mode = methods[surface]
            before = snapshot["declarations" if mode == SOURCE_METHOD else "items"]
            if not before or not items:
                raise ValueError(f"empty API inventory: {tag}/{surface}")
            report = {"method": mode, "snapshotSha256": sha256(path),
                      "changes": compare(before, items, surface, allowed)}
            if surface == "rust":
                report["toolchains"] = {"dev": rust_toolchain, "baseline": snapshot["toolchain"],
                                        "baselinePinned": snapshot["pinnedToolchain"]}
            reports[tag][surface] = report
    blocked = sum(change["gated"] and "allowlist" not in change for report in reports.values()
                  for surface in report.values() for change in surface["changes"])
    return {"schema": 1, "commit": commit, "version": candidate, "artifactSha256": hashes,
            "unallowlistedBreaking": blocked, "baselines": reports}


def markdown(tag, report):
    lines = [f"# API diff against {tag}", "",
             "| Surface | Breaking | Allowlisted | Non-breaking | Blocks a release |",
             "| --- | ---: | ---: | ---: | --- |"]
    details = []
    for surface, result in report.items():
        changes = result["changes"]
        breaking = sum(change["breaking"] and "allowlist" not in change for change in changes)
        allowed = sum("allowlist" in change for change in changes)
        added = sum(not change["breaking"] for change in changes)
        gate = "yes" if surface in GATED else "no (internal before 1.0, reported only)"
        lines.append(f"| {SURFACES[surface]} | {breaking} | {allowed} | {added} | {gate} |")
        details += ["", f"## {SURFACES[surface]} ({result['method']})", ""]
        if tc := result.get("toolchains"):
            details.extend([f"Rust toolchains: baseline {tc['baseline']} (pinned {tc['baselinePinned']}), dev {tc['dev']}.", ""])
        for change in changes:
            state = "breaking" if change["breaking"] else "non-breaking"
            if "allowlist" in change:
                state += f", allowlisted: {change['allowlist']['reason']}"
            details.append(f"- {change['kind'].capitalize()} `{change['item']}` ({state})")
        if not changes:
            details.append("No changes.")
    return "\n".join(lines + details) + "\n"


def print_annotations(result, limit=20):
    """GitHub annotations: errors for gated breaking changes, warnings for report-only ones
    (the Rust API before 1.0), so a Rust API change is visible on the run without failing it."""
    shown = 0
    for tag, report in result["baselines"].items():
        for surface, data in report.items():
            changes = [change for change in data["changes"] if change["breaking"] and "allowlist" not in change]
            for change in changes[:limit]:
                level = "error" if change.get("gated") else "warning"
                print(f"::{level} title={SURFACES[surface]} vs {tag}::{change['kind']} {change['item']}")
                shown += 1
            if len(changes) > limit:
                print(f"::warning title={SURFACES[surface]} vs {tag}::{len(changes) - limit} more breaking changes "
                      "in the uploaded report")
    return shown


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baselines", type=Path, default=COMPAT / "baselines.json")
    parser.add_argument("--snapshots", type=Path, default=COMPAT / "api-baseline")
    parser.add_argument("--rust-snapshots", type=Path, default=RUST_SNAPSHOTS)
    parser.add_argument("--allowlist", type=Path, default=COMPAT / "api-allowlist.json")
    parser.add_argument("--artifacts", type=Path, default=WORK / "artifacts")
    parser.add_argument("--baseline-sources", type=Path, default=WORK / "src")
    parser.add_argument("--work", type=Path, default=WORK)
    parser.add_argument("--refresh-baselines", action="store_true")
    parser.add_argument("--surface", choices=SURFACES, action="append")
    parser.add_argument("--source-only", action="store_true", help="use only ffi.rs, with no native build (C ABI only)")
    parser.add_argument("--dev-native", type=Path)
    parser.add_argument("--dev-package", type=Path)
    parser.add_argument("--out", type=Path, default=WORK / "results/api")
    args = parser.parse_args()
    # Without --surface, compare the gated surfaces; the Rust API is opt-in (report only).
    selected = list(dict.fromkeys(args.surface or [surface for surface in SURFACES if surface in GATED]))
    try:
        baselines = pins(args.baselines)
        if args.refresh_baselines:
            generate_snapshots(args, selected, baselines)
            return 0
        if args.source_only and selected != ["c_abi"]:
            parser.error("--source-only requires --surface c_abi")
        methods = {surface: METHODS[surface] for surface in selected}
        native = args.dev_native or args.artifacts / "dev/native/libmistlib.so"
        candidate = version()
        package = args.dev_package or args.artifacts / f"dev/tik-choco-mistlib-{candidate}.tgz"
        dev, hashes = {}, {}
        tc = None
        if "c_abi" in selected:
            dev["c_abi"] = c_surface(ROOT, None if args.source_only else native)
            if args.source_only:
                methods["c_abi"] = SOURCE_METHOD
            else:
                hashes["native"] = sha256(native)
        if "wasm" in selected:
            dev["wasm"] = wasm_surface(package)
            hashes["package"] = sha256(package)
        if "rust" in selected:
            tc = toolchain(ROOT)
            dev["rust"] = rust_surface(ROOT, args.work / "rustdoc/build", tc)
        commit = subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
        result = evaluate(args.snapshots, baselines, dev, methods, commit, candidate, hashes, args.allowlist, tc,
                          args.rust_snapshots)
        write_json(args.out / "api-diff.json", result)
        summary = os.environ.get("GITHUB_STEP_SUMMARY")
        for tag, report in result["baselines"].items():
            path = args.out / f"{tag}.md"
            text = markdown(tag, report)
            path.write_text(text, encoding="utf-8")
            print(path)
            if summary:
                with open(summary, "a", encoding="utf-8") as stream:
                    stream.write(text + "\n")
        if os.environ.get("GITHUB_ACTIONS") == "true":
            print_annotations(result)
        return int(result["unallowlistedBreaking"] > 0)
    except (OSError, ValueError, KeyError, TypeError, tarfile.TarError, subprocess.CalledProcessError) as error:
        print(f"api diff: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
