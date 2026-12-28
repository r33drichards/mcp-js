"""Validate the two CSVs and recompute task-level results with Python 3.9+."""

import csv
from collections import Counter
from math import isfinite
from pathlib import Path
from statistics import median


def require(condition, context):
    if not condition:
        raise ValueError(f"Check {context}")


def read(name, count):
    with Path(__file__).with_name(name).open(encoding="utf-8", newline="") as f:
        rows = list(csv.DictReader(f))
    index = {r["task"]: r for r in rows}
    require(len(rows) == len(index) == count and "" not in index, f"task IDs in {name}")
    require(all(None not in r and None not in r.values() for r in rows), name)
    return index


def score(rows, key="result"):
    return f"{sum(r[key] == 'pass' for r in rows)}/{len(rows)}"


def check_result(row, field, passed):
    n, total = int(row[passed]), int(row["tests_total"])
    expected = "pass" if n == total else "fail"
    require(0 <= n <= total and total > 0 and row[field] == expected, row["task"])


def check_time(seconds, budget, timed_out):
    t = float(seconds)
    return (
        isfinite(t)
        and t > 0
        and timed_out in ("0", "1")
        and (t <= int(budget) or timed_out == "1")
    )


def main():
    ledger = read("results.csv", 89)
    pairs = read("pilot.csv", 17)
    graded = []
    skipped = Counter()
    for task, r in ledger.items():
        if r["result"] not in ("pass", "fail"):
            skipped[r["result"]] += 1
            fields = set(r) - {"task", "result", "budget_s"}
            require(all(not r[k] for k in fields), task)
            continue
        check_result(r, "result", "tests_passed")
        require(r["grader"] in ("vm", "cpu", "mixed"), task)
        require(
            r["call_limit_s"] == {"pilot": "120", "expansion": "240"}[r["phase"]], task
        )
        require(0 <= int(r["call_timeouts"]) <= int(r["calls"]), task)
        require(check_time(r["agent_s"], r["budget_s"], r["timed_out"]), task)
        require(r["resumed"] in ("0", "1") and int(r["guest_mib"]) > 0, task)
        graded.append(r)
    require(
        skipped
        == {
            "excluded-security": 8,
            "excluded-biology": 3,
            "blocked-asset": 2,
            "blocked-download": 1,
        },
        "unscored counts",
    )
    require(set(pairs) == {r["task"] for r in graded if r["phase"] == "pilot"}, "pairs")

    for task, r in pairs.items():
        check_result(r, "stock_x86", "stock_tests_passed")
        mcp = ledger[task]
        require(mcp["grader"] == "vm" and mcp["tests_total"] == r["tests_total"], task)
        require(r["mcp_s"] == mcp["agent_s"] and r["mcp_calls"] == mcp["calls"], task)
        check_result(r, "vm_initial", "vm_initial_tests_passed")
        check_result(r, "mcp_x86", "mcp_x86_tests_passed")
        require(r["stock_replacement"] in ("", "python", "fixture"), task)
        require(check_time(r["stock_s"], mcp["budget_s"], r["stock_timed_out"]), task)
        require(int(r["stock_calls"]) > 0 and int(r["stock_error_turns"]) >= 0, task)

    print("Graded", score(graded), "Unscored", dict(skipped))
    for field in ("phase", "grader", "timed_out", "resumed"):
        for value in sorted({r[field] for r in graded}):
            print(field, value, score([r for r in graded if r[field] == value]))
    print("Calls", sum(int(r["calls"]) for r in graded))
    print("Tool timeouts", sum(int(r["call_timeouts"]) for r in graded))
    print("Median agent seconds", median(float(r["agent_s"]) for r in graded))

    pilot = list(pairs.values())
    clean = [r for r in pilot if not r["stock_replacement"]]
    no_errors = [r for r in pilot if r["stock_error_turns"] == "0"]
    expansion = [r for r in graded if r["phase"] == "expansion"]
    initial = sum(r["vm_initial"] == "pass" for r in pilot)
    print("Initial VM pilot", score(pilot, "vm_initial"))
    print(
        "Keeping initial grades",
        initial + sum(r["result"] == "pass" for r in expansion),
        "of",
        len(graded),
    )
    for label, group in [
        ("Pilot", pilot),
        ("Without replacements", clean),
        ("No provider errors", no_errors),
    ]:
        for prefix in ("mcp", "stock"):
            times = [float(r[prefix + "_s"]) for r in group]
            print(
                label,
                prefix,
                score(group, prefix + "_x86"),
                "median seconds",
                round(median(times), 2),
            )
    print("Stock faster", sum(float(r["stock_s"]) < float(r["mcp_s"]) for r in pilot))
    for r in pilot:
        if r["mcp_x86"] != r["stock_x86"]:
            print(
                "Different outcomes",
                r["task"],
                "mcp",
                r["mcp_x86"],
                "stock",
                r["stock_x86"],
            )


if __name__ == "__main__":
    main()
