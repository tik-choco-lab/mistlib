"""Research summaries retain failures and pair only matching seeds/directions."""

import contextlib
import io
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import storage_ab
import storage_report
from storage_report import plan_status, print_paired, print_series, print_table, summarise


def cell(repetition):
    return {"pair": "chromium-chromium", "profile": "clean", "size": 1024, "seed": repetition * 10,
            "repetition": repetition, "order": "forward", "direction": "chromium->chromium"}


def captured(function, *args):
    output = io.StringIO()
    with contextlib.redirect_stdout(output):
        function(*args)
    return output.getvalue()


def row(label, success=True, seed=10, repetition=1, completion=100):
    return {"schema": 1, "label": label, "pair": "chromium-chromium", "direction": "chromium->chromium",
            "order": "forward", "profile": "clean", "size": 1024, "seed": seed, "repetition": repetition,
            "success": success, "completionMs": completion if success else None,
            "goodputBps": 81920 if success else 0, "controlRttP95Ms": None,
            "controlSamples": None, "controlTimeouts": None}


class StorageReportTest(unittest.TestCase):
    def test_failures_and_missing_metrics_are_retained(self):
        summary = summarise([row("A"), row("A", False)])[0]
        self.assertEqual(summary["successes"], 1)
        self.assertEqual(summary["attempts"], 2)
        self.assertEqual(summary["medianCompletionMs"], 100)
        self.assertEqual(summary["medianGoodputBps"], 40960)
        self.assertIsNone(summary["medianControlRttP95Ms"])
        self.assertEqual(summary["controlMissingAttempts"], 2)

    def test_telemetry_summary_and_ascii_timeline(self):
        value = row("telemetry", False)
        value.update(id="run", partialBytes=500, maxNoProgressMs=1000,
                     duplicateBytes=20, steadyGoodputBps=4000, metricsComplete=True)
        summary = summarise([value])[0]
        self.assertEqual(summary["medianSteadyGoodputBps"], 4000)
        self.assertEqual(summary["medianPartialBytes"], 500)
        self.assertEqual(summary["metricsComplete"], 1)
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "run.series.json"
            value["seriesPath"] = str(path)
            def point(t, count):
                return {"t": t, "rx": {"storage": {"acceptedBytes": count},
                        "rtc": [{"currentRoundTripTime": 0.025}]},
                        "tx": {"nodes": [{"transport": {"reliableBufferedAmount": 123}}]}}
            path.write_text(json.dumps({"series": [point(0, 0), point(1000, 500)]}))
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                print_series(value)
            self.assertIn("rx bytes/s", output.getvalue())
            self.assertIn("500.0", output.getvalue())
            self.assertIn("123.0", output.getvalue())
            self.assertIn("25.0", output.getvalue())

    def test_pairing_requires_same_seed_and_retains_failed_pairs(self):
        rows = [row("A"), row("B", completion=120), row("A", False, 11), row("B", seed=11), row("A", seed=12)]
        pairs = storage_ab.paired_summary(rows, "A", "B")
        self.assertEqual(pairs[0]["pairs"], 2)
        self.assertEqual(pairs[0]["bothSuccessful"], 1)
        self.assertEqual(pairs[0]["medianCompletionDeltaMs_BminusA"], 20)
        self.assertIsNone(pairs[0]["medianControlRttP95DeltaMs_BminusA"])

    def test_ab_alternates_order_shares_seeds_and_builds_once(self):
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp) / "attempts.jsonl"
            plan = [{"pair": "chromium-chromium", "profile": "clean", "size": 1024,
                     "seed": r * 10, "repetition": r, "order": "forward", "direction": "chromium->chromium"}
                    for r in (1, 2)]
            calls = []

            def run(command, **kwargs):
                calls.append(command)
                if "--prepare-only" in command:
                    return subprocess.CompletedProcess(command, 0)
                def arg(key):
                    return command[command.index(key) + 1]
                attempt = row(arg("--label"), seed=int(arg("--seed")), repetition=int(arg("--repetition")))
                with out.open("a") as stream:
                    stream.write(json.dumps(attempt) + "\n")
                return subprocess.CompletedProcess(command, 0, json.dumps(attempt) + "\n")

            with patch.object(storage_ab.sys, "argv", ["storage_ab.py", "--out", str(out)]), \
                    patch.object(storage_ab.subprocess, "check_output", return_value=json.dumps(plan)), \
                    patch.object(storage_ab.subprocess, "run", side_effect=run), \
                    contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                self.assertEqual(storage_ab.main(), 0)
            self.assertEqual(sum("--prepare-only" in command for command in calls), 1)
            attempts = [json.loads(line) for line in out.read_text().splitlines()]
            self.assertEqual([attempt["label"] for attempt in attempts], ["A", "B", "B", "A"])
            self.assertEqual([attempt["seed"] for attempt in attempts], [10, 10, 20, 20])
            self.assertEqual(len(json.loads(out.with_suffix(".summary.json").read_text())["paired"]), 1)


COUNT_KEYS = ("planned", "withResult", "failedNoResult", "notRun")


class PlanCoverageTest(unittest.TestCase):
    """Planned / withResult / failedNoResult / notRun without a network or browser."""

    plan = [cell(r) for r in (1, 2, 3)]

    def failure(self, label, repetition):
        return {"label": label, "cell": cell(repetition), "error": "runner failed before emitting an attempt"}

    def test_each_planned_item_is_classified_once(self):
        rows = [row("A", seed=10, repetition=1), row("B", seed=10, repetition=1),
                row("A", False, seed=20, repetition=2)]
        status = plan_status(self.plan, ("A", "B"), rows, [self.failure("B", 2)])
        self.assertEqual(len(status), 6)
        summary = {item["label"]: item for item in summarise(rows, status)}
        self.assertEqual([summary["A"][key] for key in COUNT_KEYS], [3, 2, 0, 1])
        self.assertEqual([summary["B"][key] for key in COUNT_KEYS], [3, 1, 1, 1])
        # Per-attempt columns keep their definitions: failures stay in goodput as 0.
        self.assertEqual((summary["A"]["attempts"], summary["A"]["successes"]), (2, 1))
        self.assertEqual(summary["A"]["medianGoodputBps"], 40960)

    def test_group_without_any_row_is_still_listed(self):
        summary = summarise([], plan_status(self.plan, ("A", "B"), [], []))
        self.assertEqual([(item["label"], item["planned"], item["notRun"], item["attempts"]) for item in summary],
                         [("A", 3, 3, 0), ("B", 3, 3, 0)])

    def test_summary_without_plan_reports_unknown_not_zero(self):
        summary = summarise([row("A")])[0]
        for key in COUNT_KEYS:
            self.assertIsNone(summary[key])

    def test_paired_counts_one_sided_and_unrun_pairs(self):
        rows = [row("A", seed=10, repetition=1), row("B", seed=10, repetition=1, completion=130),  # both
                row("A", seed=20, repetition=2),  # B failed without a row
                row("B", seed=30, repetition=3)]  # A not run
        errors = [self.failure("B", 2), self.failure("A", 4)]  # repetition 4: B not run
        status = plan_status(self.plan + [cell(4), cell(5)], ("A", "B"), rows, errors)
        paired = storage_ab.paired_summary(rows, "A", "B", status)
        self.assertEqual(len(paired), 1)
        keys = ("planned", "withResult", "onlyOneResult", "onlyOneResultMissingFailed",
                "onlyOneResultMissingNotRun", "failedNoResult", "notRun", "pairs", "bothSuccessful")
        self.assertEqual([paired[0][key] for key in keys], [5, 1, 2, 1, 1, 1, 1, 1, 1])
        self.assertEqual(paired[0]["medianCompletionDeltaMs_BminusA"], 30)

    def test_paired_without_plan_reports_unknown(self):
        paired = storage_ab.paired_summary([row("A"), row("B")], "A", "B")
        self.assertIsNone(paired[0]["planned"])
        self.assertEqual(paired[0]["pairs"], 1)

    def test_tables_show_both_success_rates_and_definitions(self):
        rows = [row("A", seed=10, repetition=1), row("B", seed=10, repetition=1),
                row("A", False, seed=20, repetition=2)]
        status = plan_status(self.plan, ("A", "B"), rows, [])
        text = captured(print_table, summarise(rows, status))
        self.assertIn("success/planned", text)
        self.assertIn("success/run", text)
        self.assertIn("1/3 (33%)", text)  # A: 1 success of 3 planned
        self.assertIn("1/2 (50%)", text)  # A: 1 success of 2 attempts
        self.assertIn("success/planned = successes / planned", text)
        self.assertIn("success/run = successes / attempts", text)
        self.assertNotIn("planned n/a", text)
        paired_text = captured(print_paired, storage_ab.paired_summary(rows, "A", "B", status))
        self.assertIn("1/3 (33%) of planned", paired_text)
        self.assertIn("1/1 (100%) of paired", paired_text)
        self.assertIn("one side only 1", paired_text)

    def test_jsonl_only_table_says_planned_is_unknown(self):
        text = captured(print_table, summarise([row("A"), row("A", False)]))
        self.assertIn("planned n/a", text)
        self.assertIn("1/2 (50%)", text)

    def test_report_reads_ab_summary_json_and_old_schema(self):
        rows = [row("A", seed=10, repetition=1)]
        status = plan_status(self.plan, ("A", "B"), rows, [])
        new = {"schema": 2, "summary": summarise(rows, status),
               "paired": storage_ab.paired_summary(rows, "A", "B", status), "errors": []}
        old = {"schema": 1, "summary": summarise(rows), "paired": [], "errors": []}
        with tempfile.TemporaryDirectory() as temp:
            texts = []
            for name, value in (("new.summary.json", new), ("old.summary.json", old)):
                path = Path(temp) / name
                path.write_text(json.dumps(value))
                with patch.object(storage_ab.sys, "argv", ["storage_report.py", str(path)]):
                    texts.append(captured(storage_report.main))
            self.assertIn("1/3 (33%)", texts[0])
            self.assertIn("both successful", texts[0])
            self.assertIn("planned n/a", texts[1])
            bad = Path(temp) / "bad.json"
            bad.write_text("{}")
            with self.assertRaises(ValueError):
                storage_report.load_summary_report(bad)


class AbRunCoverageTest(unittest.TestCase):
    plan = [cell(r) for r in (1, 2, 3)]

    def run_main(self, behaviour):
        """Drive storage_ab.main with a fake runner.

        behaviour(label, repetition, call_index) returns None (emit a row) or an exit code
        (no row), or raises. Returns (exit code, RuntimeError or None, summary.json, stdout)."""
        with tempfile.TemporaryDirectory() as temp:
            out = Path(temp) / "attempts.jsonl"
            calls = []

            def run(command, **kwargs):
                if "--prepare-only" in command:
                    return subprocess.CompletedProcess(command, 0)
                def arg(key):
                    return command[command.index(key) + 1]
                label, repetition = arg("--label"), int(arg("--repetition"))
                calls.append((label, repetition))
                code = behaviour(label, repetition, len(calls))
                if code is None:
                    attempt = row(label, seed=int(arg("--seed")), repetition=repetition)
                    with out.open("a") as stream:
                        stream.write(json.dumps(attempt) + "\n")
                    return subprocess.CompletedProcess(command, 0, json.dumps(attempt) + "\n")
                return subprocess.CompletedProcess(command, code, "")

            error = None
            stdout = io.StringIO()
            with patch.object(storage_ab.sys, "argv", ["storage_ab.py", "--out", str(out)]), \
                    patch.object(storage_ab.subprocess, "check_output", return_value=json.dumps(self.plan)), \
                    patch.object(storage_ab.subprocess, "run", side_effect=run), \
                    contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(io.StringIO()):
                try:
                    code = storage_ab.main()
                except RuntimeError as exc:
                    code, error = None, exc
            report = json.loads(out.with_suffix(".summary.json").read_text())
            return code, error, report, stdout.getvalue()

    @staticmethod
    def counts(report, label):
        item = next(item for item in report["summary"] if item["label"] == label)
        return tuple(item[key] for key in COUNT_KEYS)

    def test_complete_run_has_nothing_missing(self):
        code, _, report, text = self.run_main(lambda *_: None)
        self.assertEqual(code, 0)
        self.assertEqual(report["schema"], 2)
        self.assertEqual(self.counts(report, "A"), (3, 3, 0, 0))
        self.assertEqual(self.counts(report, "B"), (3, 3, 0, 0))
        self.assertEqual((report["paired"][0]["planned"], report["paired"][0]["withResult"]), (3, 3))
        self.assertIn("3/3 (100%)", text)

    def test_runner_failure_without_row_is_counted_as_no_result(self):
        code, _, report, text = self.run_main(lambda label, rep, _: 1 if (label, rep) == ("B", 2) else None)
        self.assertEqual(code, 1)  # exit-code meaning unchanged: errors make the run fail
        self.assertEqual(self.counts(report, "A"), (3, 3, 0, 0))
        self.assertEqual(self.counts(report, "B"), (3, 2, 1, 0))
        paired = report["paired"][0]
        self.assertEqual((paired["withResult"], paired["onlyOneResult"], paired["onlyOneResultMissingFailed"]),
                         (2, 1, 1))
        b = next(item for item in report["summary"] if item["label"] == "B")
        self.assertEqual((b["successes"], b["attempts"]), (2, 2))  # run-based rate would read 100%
        self.assertIn("2/3 (67%)", text)  # the planned-based rate does not

    def test_interrupt_leaves_remaining_cells_not_run(self):
        def behaviour(label, repetition, call_index):
            if call_index == 3:  # first variant of repetition 2
                raise KeyboardInterrupt
        code, _, report, _ = self.run_main(behaviour)
        self.assertEqual(code, 1)
        self.assertEqual(self.counts(report, "A"), (3, 1, 0, 2))
        self.assertEqual(self.counts(report, "B"), (3, 1, 0, 2))
        paired = report["paired"][0]
        self.assertEqual((paired["planned"], paired["withResult"], paired["notRun"]), (3, 1, 2))
        self.assertIn({"error": "interrupted"}, report["errors"])

    def test_unexpected_exit_code_stops_and_counts_the_rest_as_not_run(self):
        code, error, report, _ = self.run_main(lambda label, rep, call_index: 2 if call_index == 3 else None)
        self.assertIsNotNone(error)
        self.assertEqual(report["errors"][0]["label"], "B")  # repetition 2 runs B first
        self.assertEqual(self.counts(report, "B"), (3, 1, 1, 1))
        self.assertEqual(self.counts(report, "A"), (3, 1, 0, 2))
        paired = report["paired"][0]
        self.assertEqual((paired["withResult"], paired["failedNoResult"], paired["notRun"]), (1, 1, 1))
