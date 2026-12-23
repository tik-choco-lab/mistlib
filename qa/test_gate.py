"""Negative controls for the mechanism that authorizes publication."""

from copy import deepcopy
import hashlib
import io
import json
import math
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import unittest
import zipfile

from api_diff import METHODS
from gate import evaluate, evaluate_compat, load
from package import sha256
from verify import verify

POLICY = Path(__file__).with_name("policy.json")
COMMIT = "a" * 40
VERSION = "1.2.3"


class GateTest(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.dist, self.reports = self.root / "dist", self.root / "reports"
        self.dist.mkdir()
        self.reports.mkdir()
        self.policy = load(POLICY)
        wan = self.policy["wanStorage"]
        self.limit_packets = math.ceil((2 * wan["delayMs"] + wan["queueMs"]) / 1000 * wan["rateKbit"] * 1000 / 8 / 1200)
        self.manifests = {}
        for target in self.policy["nativeTargets"]:
            identity = f"native-{target}"
            binary = f"library-{target}"
            data = binary.encode()
            archive = self.dist / f"{identity}.zip"
            with zipfile.ZipFile(archive, "w") as output:
                output.writestr(binary, data)
            self.manifests[identity] = {"schema": 1, "id": identity, "commit": COMMIT, "version": VERSION,
                "binary": binary, "binarySha256": hashlib.sha256(data).hexdigest(), "files": {archive.name: sha256(archive)}}
        files = {"package.json": json.dumps({"name": "@tik-choco/mistlib", "version": VERSION,
                 "type": "module", "main": "mistlib_wasm.js", "types": "mistlib_wasm.d.ts"}).encode(),
                 **{name: name.encode() for name in ["mistlib_wasm.js", "mistlib_wasm_bg.wasm", "mistlib_wasm.d.ts", "LICENSE", "README.md"]}}
        tarball = self.dist / "package.tgz"
        with tarfile.open(tarball, "w:gz") as output:
            for name, data in files.items():
                member = tarfile.TarInfo(f"package/{name}")
                member.size = len(data)
                output.addfile(member, io.BytesIO(data))
        archive = self.dist / "wasm.zip"
        with zipfile.ZipFile(archive, "w") as output:
            for name, data in files.items():
                output.writestr(f"pkg/{name}", data)
        self.manifests["wasm"] = {"schema": 1, "id": "wasm", "commit": COMMIT, "version": VERSION,
            "package": tarball.name, "files": {tarball.name: sha256(tarball), archive.name: sha256(archive)}}
        for identity, manifest in self.manifests.items():
            self.write(self.dist / f"candidate-{identity}.json", manifest)
        self.report_data = {}
        platforms = {"linux-x86_64": ("linux", "x64", "x86_64-unknown-linux-gnu"),
                     "windows-x86_64": ("win32", "x64", "x86_64-pc-windows-msvc"),
                     "macos-aarch64": ("darwin", "arm64", "aarch64-apple-darwin")}
        for target in self.policy["nativeTargets"] + self.policy["browsers"]:
            browser = target in self.policy["browsers"]
            identity = f"browser-{target}" if browser else f"native-{target}"
            platform, architecture, triple = platforms["linux-x86_64" if browser else target]
            info = {"version": VERSION, "commit": COMMIT, "profile": "release", "dirty": False, "target": triple}
            infos = [deepcopy(info) for _ in range(3)]
            if browser:
                infos += [{**info, "target": "wasm32-unknown-unknown"} for _ in range(6)]
                infos += [deepcopy(info), deepcopy(info), {**info, "target": "wasm32-unknown-unknown"}]
            cases = []
            for pair in (["browser-browser", "browser-native", "native-browser"] if browser else ["native-native"]):
                for phase in self.policy["phases"]:
                    metrics = {"sent": 128, "received": 128, "deliveryMs": 100, "connectionMs": 500}
                    metrics.update({"delivery": {}, "aoi": {"samples": 6, "missing": 0, "false": 0, "convergenceMs": 500},
                        "multi-room": {"roomLeaks": 0, "observationMs": 1000},
                        "leave-rejoin": {"cycles": 3, "sent": 384, "received": 384},
                        "relay-outage": {"disconnectedSockets": 2}, "peer-restart": {"restarts": 1},
                        "storage": {"transfers": 2, "corruptions": 0},
                        "storage-wan": {"transfers": 2, "corruptions": 0, "bytes": self.policy["wanStorage"]["bytes"],
                            "shaped": platform == "linux",
                            "delayMs": self.policy["wanStorage"]["delayMs"] if platform == "linux" else None,
                            "rateKbit": self.policy["wanStorage"]["rateKbit"] if platform == "linux" else None,
                            "queueMs": wan["queueMs"] if platform == "linux" else None,
                            "limitPackets": self.limit_packets if platform == "linux" else None,
                            "queueProfile": "bounded" if platform == "linux" else None,
                            "transferMs": [40000, 41000]},
                        "soak": {"observedMs": 15000, "samples": 10}}[phase])
                    cases.append({"id": f"{pair}/{phase}", "passed": True, "durationMs": 1000, "metrics": metrics})
            if browser:
                count = 6 * self.policy["messagesPerDirection"]
                cases.append({"id": "native-native-browser/mixed-room", "passed": True, "durationMs": 1000,
                    "metrics": {"sent": count, "received": count, "deliveryMs": 100, "connectionMs": 500,
                        "transfers": 6, "corruptions": 0, "links": {"native0-native1": "iceQuic",
                            "native0-browser": "webrtc", "native1-browser": "webrtc"}}})
            native = self.manifests["native-linux-x86_64" if browser else identity]
            report = {"schema": 1, "id": identity, "passed": True, "commit": COMMIT, "version": VERSION,
                "policySha256": sha256(POLICY), "nativeSha256": native["binarySha256"],
                "packageSha256": sha256(tarball) if browser else None, "platform": platform, "architecture": architecture,
                "browserVersion": "test-fixture", "nodeVersion": "v24.0.0", "buildInfo": infos, "cases": cases}
            self.report_data[identity] = report
            self.write(self.reports / f"{identity}.json", report)

    @staticmethod
    def write(path, value):
        path.write_text(json.dumps(value))

    def evaluate(self):
        return evaluate(self.dist, self.reports, COMMIT, VERSION, POLICY)

    def test_complete_evidence_and_identical_artifacts_pass(self):
        receipt = self.evaluate()
        path = self.root / "quality.json"
        self.write(path, receipt)
        self.assertEqual(verify(path, self.dist, COMMIT, VERSION), receipt)

    def compat_evidence(self):
        compat = self.root / "compat"
        tag = "v1.0.0"
        pin = {"tag": tag, "commit": "b" * 40, "assets": {
            "native": {"linux-x86_64": {"binarySha256": "1" * 64}},
            "package": {"sha256": "2" * 64},
        }}
        manifest = {"schema": 1, "repo": "fixture/mistlib", "slots": {"latest-stable": pin}}
        snapshots = compat / "api-baseline" / tag
        snapshots.mkdir(parents=True)
        self.write(compat / "baselines.json", manifest)
        expectation = {"native-native": {"expect": "pass"}, "wasm-wasm": {"expect": "pass"},
                       "native-wasm": {"expect": "pass"}}
        self.write(compat / "expectations.json", {"schema": 1, "dev-dev": expectation,
                   "latest-stable": {**expectation, "wasm-native": {"expect": "measure"}}})
        native = self.manifests["native-linux-x86_64"]["binarySha256"]
        wasm = self.manifests["wasm"]
        package = wasm["files"][wasm["package"]]
        hashes = {"native": native, "package": package}
        steps = ["first", "messages", "rejoin", "restart", "signaling-recovery", "broadcast", "transfer"]
        matrix = {"schema": 1, "repo": manifest["repo"], "slots": manifest["slots"],
                  "config": {"steps": steps, "trials": 3, "browser": "chromium", "relay": "loopback",
                             "iceServers": [], "transferBytes": 262144},
                  "host": {"platform": "linux", "arch": "x64"}, "browserVersions": {"chromium": "fixture"},
                  "dev": {"commit": COMMIT, "artifacts": {"native": {"sha256": native}, "wasm": {"sha256": package}}},
                  "harnessErrors": [], "gateFailures": [], "pairs": []}
        for slot in ("latest-stable", "dev-dev"):
            for pair, rule in load(compat / "expectations.json")[slot].items():
                a, b = pair.replace("wasm", "package").split("-")
                prior = slot == "latest-stable"
                first_digest = {"native": "1" * 64, "package": "2" * 64}[a] if prior else hashes[a]
                clients = [{"side": "a", "commit": pin["commit"] if prior else COMMIT,
                            "version": tag[1:] if prior else VERSION, "dirty": False},
                           {"side": "b", "commit": COMMIT, "version": VERSION, "dirty": False}]
                matrix["pairs"].append({"slot": slot, "pair": pair, "expect": rule["expect"], "skipped": None,
                                        "harnessError": None,
                                        "artifacts": {"a": {"sha256": first_digest}, "b": {"sha256": hashes[b]}},
                                        "trials": [{"index": index, "clients": deepcopy(clients),
                                                    "steps": {step: {"status": "passed"} for step in steps}}
                                                   for index in range(3)]})
        api = {"schema": 1, "version": VERSION, "commit": COMMIT, "artifactSha256": hashes,
               "unallowlistedBreaking": 0, "baselines": {tag: {}}}
        for surface, method in METHODS.items():
            snapshot = snapshots / f"{surface}.json"
            self.write(snapshot, {"items": {"old": "fixture"}})
            api["baselines"][tag][surface] = {"method": method, "snapshotSha256": sha256(snapshot), "changes": []}
        return compat, matrix, api

    def test_compatibility_evidence_binds_matrix_and_api_to_candidate(self):
        compat, matrix, api = self.compat_evidence()
        matrix_path, api_path = self.root / "matrix.json", self.root / "api-diff.json"
        self.write(api_path, api)

        def verify_compat():
            evaluate_compat(self.dist, matrix_path, api_path, COMMIT, VERSION, compat)

        with self.assertRaisesRegex(ValueError, "missing compatibility matrix"):
            verify_compat()
        self.write(matrix_path, matrix)
        verify_compat()

        def set_step(report, status):
            report["pairs"][0]["trials"][0]["steps"]["first"]["status"] = status

        for message, mutate in {
            "belongs to another commit": lambda report: report["dev"].update(commit="c" * 40),
            "guaranteed compatibility pair failed": lambda report: set_step(report, "failed"),
            "missing pairs": lambda report: report["pairs"].pop(),
            "used different candidate artifacts": lambda report: report["dev"]["artifacts"]["native"].update(sha256="0" * 64),
            "full Linux/Chromium loopback run": lambda report: report["config"].update(trials=1),
        }.items():
            with self.subTest(message=message):
                invalid = deepcopy(matrix)
                mutate(invalid)
                self.write(matrix_path, invalid)
                with self.assertRaisesRegex(ValueError, message):
                    verify_compat()

        # A measured failure is permitted. A forged zero in the API summary does not waive a break.
        matrix["pairs"][3]["trials"][0]["steps"]["first"]["status"] = "failed"
        self.write(matrix_path, matrix)
        verify_compat()
        change = {"kind": "removed", "item": "old", "breaking": True}
        api["baselines"]["v1.0.0"]["c_abi"]["changes"].append(change)
        self.write(api_path, api)
        with self.assertRaisesRegex(ValueError, "unallowlisted breaking API diff"):
            verify_compat()
        approval = {"surface": "c_abi", "item": "old", "reason": "Announced removal",
                    "deprecatedIn": "1.1.0", "removableAfter": VERSION}
        self.write(compat / "api-allowlist.json", [approval])
        change["allowlist"] = approval
        self.write(api_path, api)
        verify_compat()

    def test_negative_controls_block_promotion(self):
        identity = "browser-chromium"
        original = self.report_data[identity]

        def mutate_case(report, phase, field, value):
            next(case for case in report["cases"] if case["id"].endswith('/' + phase))["metrics"][field] = value

        mutations = {
            "failed run": lambda r: r.update(passed=False),
            "missing phase": lambda r: r["cases"].pop(0),
            "duplicate phase": lambda r: r["cases"].append(r["cases"][0]),
            "stale commit": lambda r: r.update(commit="b" * 40),
            "wrong policy": lambda r: r.update(policySha256="0" * 64),
            "wrong native bytes": lambda r: r.update(nativeSha256="0" * 64),
            "wrong npm bytes": lambda r: r.update(packageSha256="0" * 64),
            "wrong platform": lambda r: r.update(platform="darwin"),
            "wrong loaded target": lambda r: r["buildInfo"][0].update(target="unknown"),
            "dirty build": lambda r: r["buildInfo"][0].update(dirty=True),
            "development mode": lambda r: r.update(allowDirty=True),
            "no loaded identities": lambda r: r.update(buildInfo=[]),
            "lost message": lambda r: mutate_case(r, "delivery", "received", 0),
            "NaN timing": lambda r: mutate_case(r, "delivery", "deliveryMs", float('nan')),
            "boolean timing": lambda r: mutate_case(r, "delivery", "deliveryMs", True),
            "timeout": lambda r: mutate_case(r, "delivery", "deliveryMs", 10001),
            "AOI missing": lambda r: mutate_case(r, "aoi", "missing", 1),
            "room leakage": lambda r: mutate_case(r, "multi-room", "roomLeaks", 1),
            "boolean loss counter": lambda r: mutate_case(r, "multi-room", "roomLeaks", False),
            "no fault": lambda r: mutate_case(r, "relay-outage", "disconnectedSockets", 0),
            "no restart": lambda r: mutate_case(r, "peer-restart", "restarts", 0),
            "slow total recovery": lambda r: next(case for case in r["cases"] if case["id"].endswith('/peer-restart')).update(durationMs=60001),
            "too few rejoins": lambda r: mutate_case(r, "leave-rejoin", "cycles", 1),
            "no soak": lambda r: mutate_case(r, "soak", "observedMs", 0),
            "corrupt storage": lambda r: mutate_case(r, "storage", "corruptions", 1),
            "WAN missing transfer": lambda r: mutate_case(r, "storage-wan", "transfers", 1),
            "WAN corrupt storage": lambda r: mutate_case(r, "storage-wan", "corruptions", 1),
            "WAN small payload": lambda r: mutate_case(r, "storage-wan", "bytes", 30),
            "WAN wrong delay": lambda r: mutate_case(r, "storage-wan", "delayMs", 0),
            "WAN wrong rate": lambda r: mutate_case(r, "storage-wan", "rateKbit", 10000),
            "WAN timeout": lambda r: mutate_case(r, "storage-wan", "transferMs", [240001, 41000]),
            "WAN missing timing": lambda r: mutate_case(r, "storage-wan", "transferMs", [40000]),
            "WAN boolean timing": lambda r: mutate_case(r, "storage-wan", "transferMs", [True, 41000]),
            "WAN faster than shaped link": lambda r: mutate_case(r, "storage-wan", "transferMs", [20, 41000]),
        }
        path = self.reports / f"{identity}.json"
        for name, mutate in mutations.items():
            with self.subTest(name=name):
                report = deepcopy(original)
                mutate(report)
                self.write(path, report)
                with self.assertRaises(ValueError):
                    self.evaluate()
        self.write(path, original)

    def test_mixed_room_is_required_for_browsers_only(self):
        case_id = "native-native-browser/mixed-room"
        for identity in ("browser-chromium", "browser-firefox"):
            with self.subTest(identity=identity):
                original = self.report_data[identity]
                report = deepcopy(original)
                report["cases"] = [case for case in report["cases"] if case["id"] != case_id]
                path = self.reports / f"{identity}.json"
                self.write(path, report)
                with self.assertRaisesRegex(ValueError, "missing/duplicate cases"):
                    self.evaluate()
                self.write(path, original)
        mixed = next(case for case in self.report_data["browser-chromium"]["cases"] if case["id"] == case_id)
        report = deepcopy(self.report_data["native-linux-x86_64"])
        report["cases"].append(mixed)
        self.write(self.reports / "native-linux-x86_64.json", report)
        with self.assertRaisesRegex(ValueError, "missing/duplicate cases"):
            self.evaluate()

    def test_mixed_room_metrics_are_required(self):
        for identity in ("browser-chromium", "browser-firefox"):
            original = self.report_data[identity]
            path = self.reports / f"{identity}.json"
            for change, error in (({"links": {"native0-native1": "webrtc", "native0-browser": "webrtc",
                                               "native1-browser": "webrtc"}}, "mixed-room link selection"),
                                  ({"transfers": 5}, "mixed-room storage contract"),
                                  ({"corruptions": 1}, "mixed-room storage contract"),
                                  ({"received": 0}, "mixed-room missing messages"),
                                  ({"sent": 0, "received": 0}, "mixed-room missing messages")):
                with self.subTest(identity=identity, change=change):
                    report = deepcopy(original)
                    case = next(case for case in report["cases"] if case["id"] == "native-native-browser/mixed-room")
                    case["metrics"].update(change)
                    self.write(path, report)
                    with self.assertRaisesRegex(ValueError, error):
                        self.evaluate()
            self.write(path, original)

    def test_linux_wan_shaping_is_required_for_every_pair(self):
        for identity in ("native-linux-x86_64", "browser-chromium", "browser-firefox"):
            original = self.report_data[identity]
            path = self.reports / f"{identity}.json"
            for index, case in enumerate(original["cases"]):
                if not case["id"].endswith("/storage-wan"):
                    continue
                for shaped in (False, 1, None):
                    with self.subTest(identity=identity, pair=case["id"], shaped=shaped):
                        report = deepcopy(original)
                        report["cases"][index]["metrics"]["shaped"] = shaped
                        self.write(path, report)
                        with self.assertRaisesRegex(ValueError, "shaping required on Linux"):
                            self.evaluate()
            self.write(path, original)

    def test_policy_queue_and_unshaped_nulls_pass(self):
        self.assertEqual(self.limit_packets, 53)
        self.assertTrue(self.evaluate()["passed"])

    def test_queue_mismatches_block_every_linux_pair(self):
        changes = [
            {"queueMs": 201}, {"queueMs": None}, {"queueMs": True},
            {"limitPackets": self.limit_packets + 1}, {"limitPackets": None},
            {"limitPackets": float(self.limit_packets)},
            {"queueProfile": "deep"}, {"queueProfile": None},
            {"queueProfile": "deep", "limitPackets": None, "queueMs": None},
        ]
        for identity in ("native-linux-x86_64", "browser-chromium", "browser-firefox"):
            original = self.report_data[identity]
            path = self.reports / f"{identity}.json"
            for index, case in enumerate(original["cases"]):
                if not case["id"].endswith("/storage-wan"):
                    continue
                for change in changes + [{field: "missing"} for field in ("queueMs", "limitPackets", "queueProfile")]:
                    with self.subTest(identity=identity, pair=case["id"], change=change):
                        report = deepcopy(original)
                        metrics = report["cases"][index]["metrics"]
                        for field, value in change.items():
                            if value == "missing":
                                metrics.pop(field)
                            else:
                                metrics[field] = value
                        self.write(path, report)
                        with self.assertRaisesRegex(ValueError, "WAN storage queue parameters"):
                            self.evaluate()
            self.write(path, original)

    def test_unshaped_reports_require_null_queue_fields(self):
        for identity in ("native-windows-x86_64", "native-macos-aarch64"):
            original = self.report_data[identity]
            path = self.reports / f"{identity}.json"
            for field, value in (("queueMs", 200), ("limitPackets", 53), ("queueProfile", "deep")):
                with self.subTest(identity=identity, field=field):
                    report = deepcopy(original)
                    metrics = next(case["metrics"] for case in report["cases"] if case["id"].endswith("/storage-wan"))
                    metrics[field] = value
                    self.write(path, report)
                    with self.assertRaisesRegex(ValueError, "unshaped WAN storage queue parameters"):
                        self.evaluate()
            self.write(path, original)

    def test_missing_report_and_duplicate_json_are_rejected(self):
        path = self.reports / "browser-firefox.json"
        path.unlink()
        with self.assertRaisesRegex(ValueError, "missing reports"):
            self.evaluate()
        path.write_text('{"passed":false,"passed":true}')
        with self.assertRaisesRegex(ValueError, "duplicate JSON"):
            self.evaluate()

    def test_changed_shipping_bytes_block_gate_and_publish(self):
        receipt = self.evaluate()
        path = self.root / "quality.json"
        self.write(path, receipt)
        (self.dist / "package.tgz").write_bytes(b"changed after QA")
        with self.assertRaises(ValueError):
            self.evaluate()
        with self.assertRaisesRegex(ValueError, "hash mismatch"):
            verify(path, self.dist, COMMIT, VERSION)

    def test_receipt_without_actual_quality_evidence_cannot_publish(self):
        receipt = self.evaluate()
        path = self.root / "quality.json"
        receipt["reports"] = {}
        self.write(path, receipt)
        with self.assertRaisesRegex(ValueError, "missing quality evidence"):
            verify(path, self.dist, COMMIT, VERSION)

    # ---- Record-only (advisory) browsers: reported, never gating. ----

    def advisory_report(self, **changes):
        report = deepcopy(self.report_data["browser-chromium"])
        report["id"] = "browser-webkit"
        report.update(changes)
        self.write(self.reports / "browser-webkit.json", report)
        return report

    def webkit(self):
        return self.evaluate()["advisory"]["browser-webkit"]

    def test_webkit_is_record_only_in_policy(self):
        self.assertEqual(self.policy["advisoryBrowsers"], ["webkit"])
        self.assertEqual(self.policy["browsers"], ["chromium", "firefox"])
        self.assertFalse(set(self.policy["advisoryBrowsers"]) & set(self.policy["browsers"]))

    def test_missing_advisory_report_does_not_stop_the_gate(self):
        receipt = self.evaluate()
        self.assertTrue(receipt["passed"])
        self.assertEqual(receipt["advisory"]["browser-webkit"]["status"], "missing")
        self.assertNotIn("browser-webkit", receipt["reports"])

    def test_passing_advisory_report_is_summarized_but_not_authoritative(self):
        self.advisory_report()
        receipt = self.evaluate()
        self.assertEqual(receipt["advisory"]["browser-webkit"]["status"], "passed")
        self.assertNotIn("browser-webkit", receipt["reports"])

    def test_failed_or_broken_advisory_reports_do_not_stop_the_gate(self):
        path = self.reports / "browser-webkit.json"
        failing = deepcopy(self.report_data["browser-chromium"])
        failing["cases"][0]["passed"] = False
        failing["cases"][0]["error"] = "boom"
        failing["cases"].pop()
        failing.update(id="browser-webkit", passed=False, error="boom")
        variants = {
            "failed cases": (lambda: self.write(path, failing), "failed"),
            "stale commit": (lambda: self.advisory_report(commit="b" * 40), "invalid"),
            "different policy": (lambda: self.advisory_report(policySha256="0" * 64), "invalid"),
            "dirty run": (lambda: self.advisory_report(allowDirty=True), "invalid"),
            "wrong id": (lambda: self.advisory_report(id="browser-firefox"), "invalid"),
            "other artifact": (lambda: self.advisory_report(nativeSha256="0" * 64), "invalid"),
            "invalid JSON": (lambda: path.write_text("{not json"), "invalid"),
            "duplicate keys": (lambda: path.write_text('{"passed":false,"passed":true}'), "invalid"),
            "not an object": (lambda: path.write_text("[1, 2]"), "invalid"),
            "bad cases": (lambda: self.advisory_report(cases="nope"), "failed"),
            "unexpected case": (lambda: self.advisory_report(cases=self.report_data["browser-chromium"]["cases"] +
                                                              [{"id": "x/y", "passed": True}]), "invalid"),
        }
        for name, (write, status) in variants.items():
            with self.subTest(name=name):
                write()
                receipt = self.evaluate()  # must not raise
                self.assertTrue(receipt["passed"])
                self.assertEqual(receipt["advisory"]["browser-webkit"]["status"], status)
        failing_summary = (self.write(path, failing), self.webkit())[1]
        self.assertTrue(failing_summary["failedCases"] and failing_summary["notRunCases"])

    def test_advisory_exclusions_need_a_recorded_reason(self):
        report = self.advisory_report()
        storage = [case for case in report["cases"] if case["id"].endswith("/storage")]
        for case in storage:
            case.update(passed=False, notApplicable=True, reason="OPFS createWritable is unavailable", durationMs=0, metrics={})
        self.write(self.reports / "browser-webkit.json", report)
        summary = self.webkit()
        self.assertEqual(summary["status"], "passed-with-exclusions")
        self.assertEqual({entry["id"] for entry in summary["notApplicable"]}, {case["id"] for case in storage})
        self.assertTrue(all(entry["reason"] for entry in summary["notApplicable"]))
        for reason in ("", "   ", None):  # silently skipped: counts as a failure
            for case in storage:
                case["reason"] = reason
            self.write(self.reports / "browser-webkit.json", report)
            self.assertEqual(self.webkit()["status"], "failed", reason)

    def test_advisory_summary_is_rendered_for_the_run_summary(self):
        from gate import render_advisory
        report = self.advisory_report(passed=False, error="boom")
        report["cases"][0].update(passed=False, notApplicable=True, reason="no WebRTC here", durationMs=0)
        self.write(self.reports / "browser-webkit.json", report)
        text = render_advisory(self.evaluate()["advisory"])
        self.assertIn("browser-webkit", text)
        self.assertIn("no WebRTC here", text)
        self.assertEqual(render_advisory({}), "")

    def test_cli_prints_summary_even_though_webkit_failed(self):
        self.advisory_report(passed=False, error="boom")
        receipt, summary = self.root / "quality.json", self.root / "summary.md"
        result = subprocess.run([sys.executable, str(Path(__file__).with_name("gate.py")),
            "--dist", str(self.dist), "--reports", str(self.reports), "--commit", COMMIT,
            "--version", VERSION, "--out", str(receipt), "--summary", str(summary)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(receipt.exists())
        self.assertIn("browser-webkit", summary.read_text())

    def test_advisory_report_never_replaces_a_required_one(self):
        self.advisory_report()
        (self.reports / "browser-firefox.json").unlink()
        with self.assertRaisesRegex(ValueError, "missing reports"):
            self.evaluate()

    def test_unlisted_browser_report_is_still_rejected(self):
        report = deepcopy(self.report_data["browser-chromium"])
        report["id"] = "browser-safari"
        self.write(self.reports / "browser-safari.json", report)
        with self.assertRaisesRegex(ValueError, "unexpected/duplicate report"):
            self.evaluate()

    def test_required_reports_cannot_use_not_applicable(self):
        for identity in ("browser-chromium", "browser-firefox"):
            original = self.report_data[identity]
            path = self.reports / f"{identity}.json"
            for passed in (True, False):
                with self.subTest(identity=identity, passed=passed):
                    report = deepcopy(original)
                    report["cases"][0].update(notApplicable=True, reason="excused", passed=passed)
                    self.write(path, report)
                    with self.assertRaises(ValueError):
                        self.evaluate()
            self.write(path, original)

    def test_a_browser_cannot_be_required_and_record_only(self):
        policy = deepcopy(self.policy)
        policy["advisoryBrowsers"] = ["firefox"]
        path = self.root / "policy.json"
        self.write(path, policy)
        with self.assertRaisesRegex(ValueError, "both required and advisory"):
            evaluate(self.dist, self.reports, COMMIT, VERSION, path)
        policy["advisoryBrowsers"] = ["webkit", "webkit"]
        self.write(path, policy)
        with self.assertRaisesRegex(ValueError, "advisoryBrowsers"):
            evaluate(self.dist, self.reports, COMMIT, VERSION, path)

    def test_receipt_verification_ignores_advisory_summary_only(self):
        self.advisory_report()
        receipt = self.evaluate()
        path = self.root / "quality.json"
        self.write(path, receipt)
        self.assertEqual(verify(path, self.dist, COMMIT, VERSION)["advisory"]["browser-webkit"]["status"], "passed")
        receipt["advisory"] = {"browser-webkit": {"status": "failed"}}  # informational only
        self.write(path, receipt)
        self.assertTrue(verify(path, self.dist, COMMIT, VERSION)["passed"])
        receipt["reports"]["browser-firefox"]["passed"] = False  # required evidence still re-derived
        self.write(path, receipt)
        with self.assertRaises(ValueError):
            verify(path, self.dist, COMMIT, VERSION)

    def test_failed_rerun_removes_previous_successful_receipt(self):
        receipt = self.root / "quality.json"
        self.write(receipt, self.evaluate())
        (self.reports / "browser-firefox.json").unlink()
        result = subprocess.run([sys.executable, str(Path(__file__).with_name("gate.py")),
            "--dist", str(self.dist), "--reports", str(self.reports), "--commit", COMMIT,
            "--version", VERSION, "--out", str(receipt)], capture_output=True)
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(receipt.exists())


if __name__ == "__main__":
    unittest.main()
