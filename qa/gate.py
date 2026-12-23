"""Fail closed unless all required consumers verified these exact artifacts."""

import argparse
import hashlib
import json
import math
from pathlib import Path
import re
import sys
import tarfile
import zipfile

from package import sha256


def compat_candidate(dist, commit, version):
    hashes = {}
    for name in ("native-linux-x86_64", "wasm"):
        manifest = load(dist / f"candidate-{name}.json")
        require(manifest.get("id") == name and
                manifest.get("schema") == 1 and manifest.get("commit") == commit and
                manifest.get("version") == version, f"stale compatibility candidate {name}")
        inventory = manifest["files"]
        artifact = manifest["package"] if name == "wasm" else next(iter(inventory))
        require(Path(artifact).name == artifact and sha256(dist / artifact) == inventory[artifact],
                f"compatibility candidate artifact hash mismatch {name}")
        if name == "wasm":
            hashes["package"] = inventory[artifact]
        else:
            with zipfile.ZipFile(dist / artifact) as archive:
                binary = manifest["binary"]
                require(archive.namelist().count(binary) == 1, "missing compatibility candidate library")
                digest = hashlib.sha256(archive.read(binary)).hexdigest()
            require(digest == manifest["binarySha256"], "compatibility candidate library hash mismatch")
            hashes["native"] = digest
    return hashes


def evaluate_compat(dist, matrix_path, api_path, commit, version, compat):
    """Require full loopback coverage and an API comparison for the shipping candidate."""
    from api_diff import GATED, METHODS, load_allowlist, pins

    require(matrix_path.is_file(), "missing compatibility matrix")
    require(api_path.is_file(), "missing API diff")
    hashes = compat_candidate(dist, commit, version)
    manifest_path = compat / "baselines.json"
    manifest = load(manifest_path)
    expectations = load(compat / "expectations.json")
    matrix = load(matrix_path)
    steps = ["first", "messages", "rejoin", "restart", "signaling-recovery", "broadcast", "transfer"]
    config = matrix["config"]
    require(matrix.get("schema") == 1 and matrix["dev"].get("commit") == commit,
            "compatibility matrix belongs to another commit")
    require(matrix.get("repo") == manifest["repo"] and matrix.get("slots") == manifest["slots"],
            "compatibility matrix baseline pins differ")
    require(config.get("steps") == steps and config.get("trials") == 3 and
            config.get("browser") == "chromium" and config.get("relay") == "loopback" and
            config.get("iceServers") == [] and config.get("transferBytes") == 262144 and
            matrix.get("browserVersions", {}).get("chromium") and
            matrix["host"].get("platform") == "linux" and matrix["host"].get("arch") == "x64",
            "compatibility matrix must cover the full Linux/Chromium loopback run")
    require(matrix.get("harnessErrors") == [] and matrix.get("gateFailures") == [],
            "compatibility matrix reports a harness error or guaranteed pair failure")
    artifacts = matrix["dev"]["artifacts"]
    require(set(artifacts) == {"native", "wasm"} and artifacts["native"]["sha256"] == hashes["native"] and
            artifacts["wasm"]["sha256"] == hashes["package"],
            "compatibility matrix used different candidate artifacts")

    expected_pairs = {"native-native", "wasm-wasm", "native-wasm", "wasm-native"}
    expected = {(slot, pair): expectations[slot][pair]["expect"]
                for slot in manifest["slots"] for pair in expected_pairs}
    expected.update({("dev-dev", pair): expectations["dev-dev"][pair]["expect"]
                     for pair in expected_pairs - {"wasm-native"}})
    pairs = {(entry["slot"], entry["pair"]): entry for entry in matrix["pairs"]}
    require(set(pairs) == set(expected) and len(pairs) == len(matrix["pairs"]),
            "compatibility matrix is missing pairs or has duplicates")
    for (slot, pair), expectation in expected.items():
        entry = pairs[slot, pair]
        label = f"{slot}/{pair}"
        require(expectation in {"pass", "measure"} and entry.get("expect") == expectation and
                entry.get("harnessError") is None, f"invalid compatibility evidence {label}")
        pin = manifest["slots"].get(slot)
        if pin is not None and pin["tag"] is None:
            require(expectation == "measure" and entry.get("skipped") == pin["reason"],
                    f"guaranteed compatibility pair skipped: {label}")
            continue
        require(entry.get("skipped") is None, f"compatibility pair skipped: {label}")
        native_a, native_b = (part == "native" for part in pair.split("-"))
        baseline_hashes = hashes if pin is None else {
            "native": pin["assets"]["native"]["linux-x86_64"]["binarySha256"],
            "package": pin["assets"]["package"]["sha256"],
        }
        require(entry["artifacts"]["a"]["sha256"] == baseline_hashes["native" if native_a else "package"] and
                entry["artifacts"]["b"]["sha256"] == hashes["native" if native_b else "package"],
                f"compatibility pair used different artifacts: {label}")
        trials = entry["trials"]
        require(len(trials) == 3 and {trial["index"] for trial in trials} == {0, 1, 2},
                f"missing compatibility trials: {label}")
        if expectation == "pass":
            for trial in trials:
                require(not trial.get("error") and
                        all(trial["steps"].get(step, {}).get("status") == "passed" for step in steps),
                        f"guaranteed compatibility pair failed: {label}")
                identities = {"a": (pin["commit"], pin["tag"][1:]) if pin else (commit, version),
                              "b": (commit, version)}
                sides = set()
                for client in trial["clients"]:
                    side = client["side"]
                    require((client.get("commit"), client.get("version")) == identities.get(side) and
                            (pin is not None and side == "a" or client.get("dirty") is False),
                            f"wrong loaded compatibility build: {label}")
                    sides.add(side)
                require(sides == set(identities), f"missing loaded compatibility builds: {label}")

    api = load(api_path)
    require(api.get("schema") == 1 and api.get("commit") == commit and api.get("version") == version and
            api.get("artifactSha256") == hashes, "API diff belongs to a different candidate")
    baselines = pins(manifest_path)
    require(set(api["baselines"]) == set(baselines), "API diff is missing pinned baselines")
    allowed = load_allowlist(compat / "api-allowlist.json", version)
    for tag, report in api["baselines"].items():
        require(GATED <= set(report) <= set(METHODS), f"API diff is missing surfaces for {tag}")
        for surface, result in report.items():
            if surface not in GATED:
                continue  # Report-only surface (Rust API): its snapshot is generated locally.
            snapshot = compat / "api-baseline" / tag / f"{surface}.json"
            require(result.get("method") == METHODS[surface] and result.get("snapshotSha256") == sha256(snapshot),
                    f"API diff used a different inventory for {tag}/{surface}")
            for change in result["changes"]:
                key = (surface, change["item"])
                require(not change.get("gated", change["kind"] not in ("added", "widened")) or
                        (key in allowed and change.get("allowlist") == allowed[key]),
                        f"unallowlisted breaking API diff: {tag}/{surface}/{change['item']}")
    require(api.get("unallowlistedBreaking") == 0, "API diff reports unallowlisted breaking changes")


def compat_main(argv):
    parser = argparse.ArgumentParser(description=evaluate_compat.__doc__)
    for name in ("dist", "matrix", "api"):
        parser.add_argument(f"--{name}", required=True, type=Path)
    for name in ("commit", "version"):
        parser.add_argument(f"--{name}", required=True)
    args = parser.parse_args(argv)
    try:
        evaluate_compat(args.dist, args.matrix, args.api, args.commit, args.version,
                        Path(__file__).with_name("compat"))
    except (OSError, ValueError, KeyError, TypeError, zipfile.BadZipFile) as error:
        parser.exit(1, f"compatibility gate: {error}\n")
    print(f"Compatibility gate passed for {args.version} ({args.commit})")


def require(condition, message):
    if not condition:
        raise ValueError(message)


def number(value, minimum=0):
    return type(value) in (int, float) and math.isfinite(value) and value >= minimum


def load(path):
    def unique(pairs):
        result = {}
        for key, value in pairs:
            require(key not in result, f"duplicate JSON key: {key}")
            result[key] = value
        return result
    return json.loads(path.read_text(), object_pairs_hook=unique,
                      parse_constant=lambda value: (_ for _ in ()).throw(ValueError(f"invalid number {value}")))


def summarize_advisory(path, identity, expected_cases, commit, version, policy_path, native_sha, package_sha):
    """Describe a record-only browser report. Never raises and never affects authorization.

    A missing, failed, stale or malformed report is reported as such so it is visible in the
    run summary, but only the required reports decide whether a candidate may be published.
    """
    summary = {"id": identity, "status": "missing"}
    if path is None:
        return summary
    try:
        report = load(path)
        problems = []
        if report.get("id") != identity:
            problems.append("report id differs from its file name")
        if report.get("schema") != 1:
            problems.append("unknown report schema")
        if report.get("commit") != commit or report.get("version") != version:
            problems.append("stale report")
        if report.get("policySha256") != sha256(policy_path):
            problems.append("different policy")
        if report.get("allowDirty", False) is not False:
            problems.append("development-only run")
        if report.get("nativeSha256") != native_sha or report.get("packageSha256") != package_sha:
            problems.append("different artifacts")
        cases = report.get("cases")
        cases = cases if type(cases) is list else []
        by_id = {}
        for case in cases:
            if type(case) is dict and type(case.get("id")) is str:
                if case["id"] in by_id:
                    problems.append(f"duplicate case {case['id']}")
                by_id[case["id"]] = case
        # A case is excluded only with a recorded reason; anything else that did not pass failed.
        excluded = {key: case for key, case in by_id.items() if case.get("notApplicable") is True and
                    case.get("passed") is not True and type(case.get("reason")) is str and case["reason"].strip()}
        passed = sorted(key for key, case in by_id.items() if case.get("passed") is True and not case.get("error"))
        failed = sorted(key for key in by_id if key not in excluded and key not in passed and key in expected_cases)
        not_run = sorted(expected_cases - set(by_id))
        summary.update({
            "browserVersion": report.get("browserVersion") if type(report.get("browserVersion")) is str else None,
            "expectedCases": len(expected_cases), "passedCases": len([key for key in passed if key in expected_cases]),
            "failedCases": failed, "notRunCases": not_run,
            "notApplicable": [{"id": key, "reason": excluded[key]["reason"]} for key in sorted(excluded) if key in expected_cases],
            "unexpectedCases": sorted(set(by_id) - expected_cases),
            "problems": problems, "error": report.get("error") if type(report.get("error")) is str else None,
        })
        if problems or summary["unexpectedCases"]:
            summary["status"] = "invalid"
        elif failed or not_run or summary["error"] or report.get("passed") is not True:
            summary["status"] = "failed"
        else:
            summary["status"] = "passed-with-exclusions" if excluded else "passed"
    except Exception as error:  # Advisory evidence must never be able to stop the gate.
        summary.update({"status": "invalid", "problems": [f"unreadable report: {error}"]})
    return summary


def render_advisory(advisory):
    """Markdown for the run summary."""
    if not advisory:
        return ""
    lines = ["### Record-only browsers (do not block publication)", "",
             "| Report | Status | Passed | Failed | Not run | Not applicable |", "| --- | --- | --- | --- | --- | --- |"]
    for identity, item in sorted(advisory.items()):
        lines.append(f"| {identity} | {item['status']} | {item.get('passedCases', 0)}/{item.get('expectedCases', '?')} | "
                     f"{len(item.get('failedCases', []))} | {len(item.get('notRunCases', []))} | {len(item.get('notApplicable', []))} |")
    for identity, item in sorted(advisory.items()):
        details = [("Failed", item.get("failedCases", [])), ("Not run", item.get("notRunCases", [])),
                   ("Problems", item.get("problems", []))]
        details += [("Not applicable", [f"{entry['id']}: {entry['reason']}" for entry in item.get("notApplicable", [])])]
        for title, values in details:
            if values:
                lines += ["", f"**{identity} — {title}**", ""] + [f"- {value}" for value in values]
    return "\n".join(lines) + "\n"


def evaluate(dist, reports, commit, version, policy_path):
    policy = load(policy_path)
    require(policy.get("schema") == 1, "unknown policy schema")
    for field in ("nativeTargets", "browsers", "phases"):
        values = policy.get(field)
        require(type(values) is list and len(values) > 0 and len(values) == len(set(values)), f"empty/duplicate policy {field}")
    advisory_browsers = policy.get("advisoryBrowsers", [])
    require(type(advisory_browsers) is list and len(advisory_browsers) == len(set(advisory_browsers)) and
            all(type(name) is str for name in advisory_browsers), "invalid policy advisoryBrowsers")
    # A browser is either required or record-only, never both: record-only can't weaken a required one.
    require(not set(advisory_browsers) & set(policy["browsers"]), "browser cannot be both required and advisory")
    require(set(policy["phases"]) == {"delivery", "aoi", "multi-room", "leave-rejoin", "relay-outage", "peer-restart", "storage", "storage-wan", "soak"}, "incomplete phase policy")
    for field in ("messagesPerDirection", "connectionDeadlineMs", "deliveryDeadlineMs", "negativeObservationMs", "soakSeconds", "rejoinCycles"):
        require(number(policy.get(field), 1), f"invalid policy {field}")
    wan = policy.get("wanStorage", {})
    for field in ("bytes", "delayMs", "rateKbit", "queueMs", "deadlineMs"):
        require(type(wan.get(field)) is int and wan[field] > 0, f"invalid policy wanStorage.{field}")
    # Same shared-band propagation + queue budget and 1200 B assumption as suite.mjs.
    limit_packets = math.ceil((2 * wan["delayMs"] + wan["queueMs"]) / 1000 * wan["rateKbit"] * 1000 / 8 / 1200)
    require(re.fullmatch(r"[0-9a-f]{40}", commit), "expected a full commit SHA")
    manifests = {}
    for path in dist.glob("candidate-*.json"):
        manifest = load(path)
        identity = manifest.get("id")
        require(identity not in manifests, f"duplicate manifest {identity}")
        require(manifest.get("schema") == 1 and manifest.get("commit") == commit and manifest.get("version") == version, f"stale manifest {path.name}")
        require(type(manifest.get("files")) is dict and len(manifest["files"]) > 0, f"empty artifacts {identity}")
        for name, digest in manifest["files"].items():
            require(Path(name).name == name and name not in (".", ".."), "invalid artifact path")
            require(re.fullmatch(r"[0-9a-f]{64}", digest) and sha256(dist / name) == digest, f"artifact hash mismatch {name}")
        if identity.startswith("native-"):
            require(len(manifest["files"]) == 1, f"unexpected native files {identity}")
            with zipfile.ZipFile(dist / next(iter(manifest["files"]))) as archive:
                import hashlib
                require(archive.namelist().count(manifest["binary"]) == 1, f"missing/duplicate library {identity}")
                require(hashlib.sha256(archive.read(manifest["binary"])).hexdigest() == manifest["binarySha256"], f"packaged library differs {identity}")
        manifests[identity] = manifest
    expected_manifests = {f"native-{target}" for target in policy["nativeTargets"]} | {"wasm"}
    require(set(manifests) == expected_manifests, "missing/unexpected candidate manifests")
    wasm = manifests["wasm"]
    require(len(wasm["files"]) == 2 and wasm.get("package") in wasm["files"], "missing npm/zip inventory")
    wasm_zip = [name for name in wasm["files"] if name.endswith(".zip")]
    require(len(wasm_zip) == 1, "missing WASM archive")
    with tarfile.open(dist / wasm["package"], "r:gz") as packed, zipfile.ZipFile(dist / wasm_zip[0]) as archive:
        members = [member for member in packed.getmembers() if member.isfile()]
        require(len({m.name for m in members}) == len(members), "duplicate npm file")
        require({"package/mistlib_wasm.js", "package/mistlib_wasm_bg.wasm", "package/mistlib_wasm.d.ts", "package/LICENSE", "package/README.md", "package/package.json"}.issubset({m.name for m in members}), "incomplete npm package")
        for member in members:
            require(member.name.startswith("package/") and ".." not in Path(member.name).parts, "invalid npm member")
            name = "pkg/" + member.name.removeprefix("package/")
            require(archive.namelist().count(name) == 1 and archive.read(name) == packed.extractfile(member).read(), f"WASM zip and tested npm package differ: {name}")
        metadata = json.loads(packed.extractfile("package/package.json").read())
        require(metadata.get("name") == "@tik-choco/mistlib" and metadata.get("version") == version, "wrong npm package metadata")
        require(metadata.get("type") == "module" and metadata.get("main") == "mistlib_wasm.js" and
                metadata.get("types") == "mistlib_wasm.d.ts", "broken npm JavaScript/TypeScript entrypoints")
    required_reports = {f"native-{target}" for target in policy["nativeTargets"]} | {f"browser-{browser}" for browser in policy["browsers"]}
    advisory_files = {f"browser-{browser}": None for browser in advisory_browsers}
    seen = set()
    verified_reports = {}
    for path in reports.glob("*.json"):
        if path.stem in advisory_files:
            advisory_files[path.stem] = path  # Judged separately; cannot fail the gate.
            continue
        report = load(path)
        identity = report.get("id")
        require(identity in required_reports and identity not in seen, f"unexpected/duplicate report {identity}")
        seen.add(identity)
        require(report.get("schema") == 1 and report.get("passed") is True, f"failed/incomplete report {identity}")
        require(not report.get("error"), f"run contains an error {identity}")
        require(report.get("allowDirty", False) is False, f"development-only run {identity}")
        require(report.get("commit") == commit and report.get("version") == version, f"stale report {identity}")
        require(report.get("policySha256") == sha256(policy_path), f"different policy {identity}")
        browser = identity.startswith("browser-")
        platforms = {"native-linux-x86_64": ("linux", "x64", "x86_64-unknown-linux-gnu"),
                     "native-windows-x86_64": ("win32", "x64", "x86_64-pc-windows-msvc"),
                     "native-macos-aarch64": ("darwin", "arm64", "aarch64-apple-darwin")}
        platform, architecture, target = platforms["native-linux-x86_64" if browser else identity]
        require(report.get("platform") == platform and report.get("architecture") == architecture, f"wrong execution platform {identity}")
        require(type(report.get("nodeVersion")) is str and re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+", report["nodeVersion"]), f"missing Node runtime version {identity}")
        native = manifests["native-linux-x86_64" if browser else identity]
        require(report.get("nativeSha256") == native["binarySha256"], f"different native artifact {identity}")
        if browser:
            wasm = manifests["wasm"]
            require(report.get("packageSha256") == wasm["files"][wasm["package"]], f"different npm artifact {identity}")
            require(type(report.get("browserVersion")) is str and report["browserVersion"], "missing browser version")
        pairs = ["browser-browser", "browser-native", "native-browser"] if browser else ["native-native"]
        expected_cases = {f"{pair}/{phase}" for pair in pairs for phase in policy["phases"]}
        if browser:
            expected_cases.add("native-native-browser/mixed-room")
        cases = report.get("cases", [])
        require(len(cases) == len(expected_cases) and {case.get("id") for case in cases} == expected_cases, f"missing/duplicate cases {identity}")
        infos = report.get("buildInfo", [])
        require(len(infos) >= 3 * len(pairs), f"missing loaded build identities {identity}")
        require(all(info.get("version") == version and info.get("commit") == commit and info.get("dirty") is False and info.get("profile") == "release" for info in infos), f"wrong loaded build {identity}")
        require({info.get("target") for info in infos} == ({target, "wasm32-unknown-unknown"} if browser else {target}), f"wrong loaded target {identity}")
        for case in cases:
            # "Not applicable" exists only for record-only browsers; a required report cannot use it.
            require("notApplicable" not in case, f"required report excludes a case {identity}/{case.get('id')}")
            require(case.get("passed") is True and number(case.get("durationMs"), 0.001), f"failed/unmeasured case {identity}/{case.get('id')}")
            require(not case.get("error"), f"case contains an error {identity}/{case.get('id')}")
            phase = case["id"].split("/")[1]
            metrics = case.get("metrics", {})
            for counter in ("sent", "received", "transfers", "corruptions", "bytes", "samples", "missing", "false", "roomLeaks", "cycles", "disconnectedSockets", "restarts"):
                if counter in metrics:
                    require(type(metrics[counter]) is int and metrics[counter] >= 0, f"invalid counter {identity}/{phase}/{counter}")
            if phase == "mixed-room":
                require(metrics.get("transfers") == 6 and metrics.get("corruptions") == 0, f"mixed-room storage contract {identity}")
                sent = metrics.get("sent")
                require(type(sent) is int and sent > 0 and metrics.get("received") == sent, f"mixed-room missing messages {identity}")
                require(metrics.get("links") == {"native0-native1": "iceQuic", "native0-browser": "webrtc",
                        "native1-browser": "webrtc"}, f"mixed-room link selection {identity}")
            elif phase == "storage":
                require(metrics.get("transfers") == 2 and metrics.get("corruptions") == 0, f"storage contract {identity}")
            elif phase == "storage-wan":
                require(metrics.get("transfers") == 2 and metrics.get("corruptions") == 0 and
                        metrics.get("bytes") == wan["bytes"], f"WAN storage contract {identity}")
                require(type(metrics.get("shaped")) is bool and (platform != "linux" or metrics["shaped"] is True),
                        f"WAN storage shaping required on Linux {identity}")
                applied = (wan["delayMs"], wan["rateKbit"]) if metrics["shaped"] else (None, None)
                require((metrics.get("delayMs"), metrics.get("rateKbit")) == applied,
                        f"WAN storage shaping parameters {identity}")
                queue_fields = ("queueMs", "limitPackets", "queueProfile")
                require(all(field in metrics for field in queue_fields), f"missing WAN storage queue parameters {identity}")
                if metrics["shaped"]:
                    require(type(metrics["queueMs"]) is int and type(metrics["limitPackets"]) is int and
                            (metrics["queueMs"], metrics["limitPackets"], metrics["queueProfile"]) ==
                            (wan["queueMs"], limit_packets, "bounded"), f"WAN storage queue parameters {identity}")
                else:
                    require(all(metrics[field] is None for field in queue_fields), f"unshaped WAN storage queue parameters {identity}")
                timings = metrics.get("transferMs")
                require(type(timings) is list and len(timings) == 2 and
                        all(number(value, 0.001) and value <= wan["deadlineMs"] for value in timings),
                        f"WAN storage per-direction deadline {identity}")
                if metrics["shaped"]:
                    floor = 0.9 * wan["bytes"] * 8 / wan["rateKbit"]
                    require(all(value >= floor for value in timings), f"WAN transfer below shaped-link floor {identity}")
            elif phase == "aoi":
                require(metrics.get("samples") == 6 and metrics.get("missing") == 0 and metrics.get("false") == 0, f"AOI contract {identity}")
                require(number(metrics.get("convergenceMs"), 0.001) and metrics["convergenceMs"] <= policy["connectionDeadlineMs"], f"AOI convergence deadline {identity}")
            else:
                sent = metrics.get("sent")
                require(type(sent) is int and sent >= 2 * policy["messagesPerDirection"] and metrics.get("received") == sent, f"missing messages {identity}/{phase}")
                require(number(metrics.get("deliveryMs"), 0.001) and metrics["deliveryMs"] <= policy["deliveryDeadlineMs"], f"delivery deadline {identity}/{phase}")
            if phase in ("delivery", "multi-room", "leave-rejoin", "peer-restart"):
                require(number(metrics.get("connectionMs"), 0.001) and metrics["connectionMs"] <= policy["connectionDeadlineMs"], f"connection deadline {identity}/{phase}")
            if phase == "multi-room":
                require(sent >= 4 * policy["messagesPerDirection"] and metrics.get("roomLeaks") == 0 and number(metrics.get("observationMs"), policy["negativeObservationMs"]), "missing room isolation observation")
            if phase == "leave-rejoin":
                require(metrics.get("cycles") == policy["rejoinCycles"] and sent >= 4 * policy["messagesPerDirection"] * policy["rejoinCycles"], "missing rejoin cycles")
            if phase == "relay-outage":
                require(number(metrics.get("disconnectedSockets"), 2), "relay fault was not injected")
            if phase == "peer-restart":
                require(metrics.get("restarts") == 1, "peer was not restarted")
                require(case["durationMs"] <= 2 * policy["connectionDeadlineMs"], "total crash detection/recovery deadline")
            if phase == "soak":
                require(number(metrics.get("observedMs"), policy["soakSeconds"] * 1000) and number(metrics.get("samples"), 2), "insufficient soak samples")
        verified_reports[identity] = report
    require(seen == required_reports, f"missing reports: {sorted(required_reports - seen)}")
    advisory = {}
    for identity, path in advisory_files.items():
        expected = {f"{pair}/{phase}" for pair in ["browser-browser", "browser-native", "native-browser"] for phase in policy["phases"]}
        expected.add("native-native-browser/mixed-room")
        wasm = manifests["wasm"]
        advisory[identity] = summarize_advisory(path, identity, expected, commit, version, policy_path,
                                                manifests["native-linux-x86_64"]["binarySha256"], wasm["files"][wasm["package"]])
    # Includes only shipping files; publishers recheck these immediately before use.
    files = {name: digest for manifest in manifests.values() for name, digest in manifest["files"].items()}
    # "advisory" is informational: verify.py ignores it when deciding whether a receipt may publish.
    return {"schema": 1, "passed": True, "commit": commit, "version": version,
            "policySha256": sha256(policy_path), "files": files, "reports": verified_reports, "advisory": advisory}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ("dist", "reports", "commit", "version", "out"):
        parser.add_argument(f"--{key}", required=True)
    parser.add_argument("--policy", default=str(Path(__file__).with_name("policy.json")))
    parser.add_argument("--summary", help="append a Markdown summary of record-only browsers (e.g. $GITHUB_STEP_SUMMARY)")
    args = parser.parse_args()
    output = Path(args.out)
    output.unlink(missing_ok=True)  # A failed rerun must not leave a successful receipt behind.
    result = evaluate(Path(args.dist), Path(args.reports), args.commit, args.version, Path(args.policy))
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(json.dumps(result, indent=2) + "\n")
    text = render_advisory(result["advisory"])
    print(text)
    if args.summary and text:
        with open(args.summary, "a") as summary:
            summary.write(text)


if __name__ == "__main__":
    if sys.argv[1:2] == ["compat"]:
        compat_main(sys.argv[2:])
    else:
        main()
