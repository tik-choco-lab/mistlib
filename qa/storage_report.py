"""Summarise storage JSONL attempts; failed attempts remain in success/goodput counts.

A JSONL file alone does not say how many attempts were planned. Pass the storage_ab
`.summary.json` instead to also see planned / no-result / not-run counts."""

import argparse
from collections import defaultdict
import json
from pathlib import Path
import statistics


GROUP = ("label", "pair", "direction", "profile", "size")
CELL = ("pair", "direction", "order", "profile", "size", "seed", "repetition")
SUMMARY_SCHEMAS = (1, 2)
COUNTS = ("planned", "withResult", "failedNoResult", "notRun")


def load_rows(paths):
    rows = []
    for path in paths:
        with open(path, encoding="utf-8") as stream:
            for number, line in enumerate(stream, 1):
                if line.strip():
                    try:
                        row = json.loads(line)
                        if row.get("schema") != 1 or "success" not in row:
                            raise ValueError("not a storage benchmark row")
                        rows.append(row)
                    except (ValueError, AttributeError) as error:
                        raise ValueError(f"{path}:{number}: {error}") from error
    return rows


def median(values):
    values = [value for value in values if value is not None]
    return statistics.median(values) if values else None


def cell_key(item):
    return tuple(item.get(key) for key in CELL)


def plan_status(plan, labels, rows, errors=()):
    """Classify every planned (label, cell) item as withResult, failedNoResult or notRun.

    withResult: at least one JSONL row exists. failedNoResult: no row, and the runner
    reported it failed before emitting one. notRun: neither (interrupted / aborted before it ran).
    """
    have = {(row.get("label"), cell_key(row)) for row in rows}
    failed = {(error["label"], cell_key(error["cell"])) for error in errors
              if isinstance(error, dict) and "label" in error and isinstance(error.get("cell"), dict)}
    status = {}
    for cell in plan:
        for label in labels:
            key = (label, cell_key(cell))
            status[key] = ("withResult" if key in have
                           else "failedNoResult" if key in failed else "notRun")
    return status


def status_counts(status):
    """Planned/withResult/failedNoResult/notRun per summary group (GROUP key)."""
    counts = defaultdict(lambda: dict.fromkeys(COUNTS, 0))
    for (label, cell), state in status.items():
        group = counts[(label, cell[0], cell[1], cell[3], cell[4])]
        group["planned"] += 1
        group[state] += 1
    return counts


def summarise(rows, status=None):
    """Per-group summary. `status` (from plan_status) adds planned/withResult/failedNoResult/notRun;
    without it those fields are None (unknown), never 0."""
    groups = defaultdict(list)
    for row in rows:
        groups[tuple(row.get(key) for key in GROUP)].append(row)
    counts = status_counts(status) if status is not None else {}
    for key in counts:
        groups.setdefault(key, [])
    result = []
    for key, attempts in sorted(groups.items()):
        result.append({**dict(zip(GROUP, key)),
                       **(counts[key] if status is not None else dict.fromkeys(COUNTS)),
                       "attempts": len(attempts),
                       "successes": sum(bool(row["success"]) for row in attempts),
                       "medianCompletionMs": median(row.get("completionMs") for row in attempts if row["success"]),
                       "medianGoodputBps": median(row.get("goodputBps") for row in attempts),
                       "medianControlRttP95Ms": median(row.get("controlRttP95Ms") for row in attempts),
                       "medianMaxNoProgressMs": median(row.get("maxNoProgressMs") for row in attempts),
                       "medianDuplicateBytes": median(row.get("duplicateBytes") for row in attempts),
                       "medianSteadyGoodputBps": median(row.get("steadyGoodputBps") for row in attempts),
                       "medianPartialBytes": median(row.get("partialBytes") for row in attempts),
                       "metricsComplete": sum(bool(row.get("metricsComplete")) for row in attempts),
                       "controlSamples": sum(row.get("controlSamples") or 0 for row in attempts),
                       "controlTimeouts": sum(row.get("controlTimeouts") or 0 for row in attempts),
                       "controlMissingAttempts": sum(row.get("controlSamples") is None for row in attempts)})
    return result


def rate(successes, total):
    if not total:
        return f"{successes}/{total} (n/a)"
    return f"{successes}/{total} ({100 * successes / total:.0f}%)"


def print_paired(paired):
    print("Paired deltas (B - A):")
    for cell in paired:
        delta = cell["medianCompletionDeltaMs_BminusA"]
        head = f'{cell["pair"]} {cell["direction"]} {cell["order"]} {cell["profile"]} {cell["size"]}B: '
        both = cell["bothSuccessful"]
        if cell.get("planned") is None:
            counts = f'both successful {rate(both, cell["pairs"])} of paired, planned n/a'
        else:
            counts = (f'both successful {rate(both, cell["planned"])} of planned, '
                      f'{rate(both, cell["pairs"])} of paired; '
                      f'both results {cell["withResult"]}, one side only {cell["onlyOneResult"]} '
                      f'(missing side: {cell["onlyOneResultMissingFailed"]} no result, '
                      f'{cell["onlyOneResultMissingNotRun"]} not run), '
                      f'no result {cell["failedNoResult"]}, not run {cell["notRun"]}')
        print(head + counts + "; median completion delta " + ("n/a" if delta is None else f"{delta:.2f} ms"))


def load_summary_report(path):
    """Load a storage_ab `.summary.json` (schema 1 has no plan counts; schema 2 adds them)."""
    with open(path, encoding="utf-8") as stream:
        report = json.load(stream)
    if (not isinstance(report, dict) or report.get("schema") not in SUMMARY_SCHEMAS
            or not isinstance(report.get("summary"), list)):
        raise ValueError(f"{path}: not a storage_ab summary")
    return report


def print_table(summary):
    columns = ["label", "pair", "direction", "profile", "size", "success/planned", "success/run",
               "no result", "not run", "median ms", "median Mbit/s", "RTT p95 ms", "stall ms", "dup bytes", "steady Mbit/s", "partial bytes", "metrics"]
    def number(value, scale=1):
        return "n/a" if value is None else f"{value / scale:.2f}"
    lines = [columns]
    for row in summary:
        known = row.get("planned") is not None
        lines.append([str(row[key]) for key in GROUP] + [
                     rate(row["successes"], row["planned"]) if known else "planned n/a",
                     rate(row["successes"], row["attempts"]),
                     str(row["failedNoResult"]) if known else "n/a",
                     str(row["notRun"]) if known else "n/a",
                     number(row["medianCompletionMs"]), number(row["medianGoodputBps"], 1e6),
                     number(row["medianControlRttP95Ms"]), number(row["medianMaxNoProgressMs"]),
                     number(row["medianDuplicateBytes"]), number(row["medianSteadyGoodputBps"], 1e6),
                     number(row["medianPartialBytes"]), f'{row["metricsComplete"]}/{row["attempts"]}'])
    widths = [max(len(line[i]) for line in lines) for i in range(len(columns))]
    for line in lines:
        print("  ".join(value.ljust(width) for value, width in zip(line, widths)))
    print("success/planned = successes / planned (no-result and not-run count as non-success); "
          "success/run = successes / attempts with a result row; "
          "no result = runner failed before emitting a row; not run = never executed (e.g. interrupted).")
    print("Completion: successful attempts only; goodput includes failures (0). RTT: median of attempt p95s.")
    if any(row.get("planned") is None for row in summary):
        print("planned n/a: the input has no plan, so planned and not-run counts are unknown "
              "(pass the storage_ab .summary.json to see them).")


def print_series(row):
    if not row.get("seriesPath"):
        raise ValueError("row has no seriesPath")
    series = json.loads(Path(row["seriesPath"]).read_text(encoding="utf-8"))["series"]
    print(f'Run {row["id"]} ({row.get("direction", "?")})')
    print("    t (s)     rx bytes/s     tx buffered (B)    RTT (ms)  rx rate")
    previous = None
    rates = []
    for point in series:
        current = point.get("rx", {}).get("storage", {}).get("acceptedBytes")
        rate = None
        if previous and current is not None and previous[1] is not None:
            elapsed = point["t"] - previous[0]
            if elapsed > 0:
                rate = max(0, current - previous[1]) * 1000 / elapsed
        rates.append(rate)
        previous = (point["t"], current)
    peak = max((rate or 0 for rate in rates), default=0)
    def number(value):
        return "n/a" if value is None else f"{value:.1f}"
    for point, rate in zip(series, rates):
        nodes = point.get("tx", {}).get("nodes", [])
        buffered = [node.get("transport", {}).get(key) for node in nodes
                    for key in ("reliableBufferedAmount", "reliableUnorderedBufferedAmount")]
        buffered = [value for value in buffered if value is not None]
        rtts = [stat["currentRoundTripTime"] * 1000 for end in ("rx", "tx")
                for stat in point.get(end, {}).get("rtc", []) if "currentRoundTripTime" in stat]
        bar = "#" * round(32 * rate / peak) if peak and rate is not None else ""
        print(f'{point["t"] / 1000:9.3f}  {number(rate):>13}  '
              f'{number(sum(buffered) if buffered else None):>18}  '
              f'{number(max(rtts) if rtts else None):>10}  {bar}')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("files", nargs="+",
                        help="storage JSONL files, or one storage_ab .summary.json (adds planned counts)")
    parser.add_argument("--out", help="optional summary JSON path")
    parser.add_argument("--series", metavar="ROW_ID", help="print one run's 1 Hz ASCII timeline")
    args = parser.parse_args()
    if any(path.endswith(".json") for path in args.files):
        if len(args.files) != 1 or args.series:
            parser.error("a storage_ab .summary.json must be the only input and cannot be used with --series")
        report = load_summary_report(args.files[0])
        print_table(report["summary"])
        if report.get("paired"):
            print_paired(report["paired"])
        if args.out:
            Path(args.out).write_text(json.dumps(report["summary"], indent=2) + "\n", encoding="utf-8")
        return
    rows = load_rows(args.files)
    if args.series:
        matches = [row for row in rows if row.get("id") == args.series]
        if len(matches) != 1:
            parser.error("--series must identify exactly one row by id")
        print_series(matches[0])
        return
    summary = summarise(rows)
    print_table(summary)
    if args.out:
        Path(args.out).write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
