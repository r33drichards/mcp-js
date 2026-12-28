"""Check the 3× reruns and the combined results against normal-budget stock Pi."""

from collections import Counter
from decimal import Decimal

from check import check_result, check_time, read, require, score
from compare import validate


def check_trial(row, baseline):
    task = row["task"]
    for field, original in [
        ("original_result", "mcp_result"),
        ("stock_result", "stock_result"),
        ("original_limit_s", "budget_s"),
        ("tests_total", "tests_total"),
    ]:
        require(row[field] == baseline[original], f"{task} {field}")

    limit = int(row["original_limit_s"])
    end = int(row["extended_limit_s"])
    elapsed = float(row["agent_s"])
    early = float(row["early_state_s"])
    require(end == 3 * limit, task)
    require(check_time(elapsed, end, row["timed_out"]), task)
    if row["timed_out"] == "1":
        require(end - 1 <= elapsed <= end + 5, task)
    require(0 <= early <= min(limit, elapsed), task)
    require(int(row["calls"]) > 0 and int(row["provider_errors"]) >= 0, task)
    require(0 <= int(row["call_timeouts"]) <= int(row["calls"]), task)
    for field in (
        "final_grader_repeat",
        "vm_reconnected",
        "replaced_launch",
        "prompt_changed",
    ):
        require(row[field] in ("0", "1"), f"{task} {field}")

    check_result(row, "new_final", "final_passed")
    mode = row["early_grade_from"]
    if elapsed <= limit:
        require(mode == "finished" and early == elapsed, task)
        require(row["early_passed"] == row["final_passed"], task)
    else:
        require(mode in ("snapshot", "inconclusive"), task)
    if mode == "inconclusive":
        require(
            row["new_at_original_limit"] == "unscored" and not row["early_passed"], task
        )
    else:
        check_result(row, "new_at_original_limit", "early_passed")


def combine(pair, rerun):
    """Credit each task once and charge all scored attempts to that task."""
    original = pair["mcp_result"]
    extended = rerun["new_final"] if rerun else ""
    seconds = Decimal(pair["mcp_s"]) + (Decimal(rerun["agent_s"]) if rerun else 0)
    calls = int(pair["mcp_calls"]) + (int(rerun["calls"]) if rerun else 0)
    return {
        "task": pair["task"],
        "mcp_combined": "pass" if "pass" in (original, extended) else "fail",
        "stock_normal": pair["stock_result"],
        "mcp_normal": original,
        "mcp_extended": extended,
        "mcp_normal_s": pair["mcp_s"],
        "mcp_extended_s": rerun["agent_s"] if rerun else "",
        "mcp_total_s": f"{seconds:.2f}",
        "stock_s": pair["stock_s"],
        "mcp_total_calls": str(calls),
        "stock_calls": pair["stock_calls"],
    }


def check_combined(pairs, study):
    combined = read("combined.csv", len(pairs))
    for pair in pairs:
        task = pair["task"]
        require(
            combined.get(task) == combine(pair, study.get(task)), f"combined {task}"
        )
    rows = list(combined.values())
    for label, group in [
        ("Original VM only", [r for r in rows if not r["mcp_extended"]]),
        ("VM rerun available", [r for r in rows if r["mcp_extended"]]),
        ("Combined", rows),
    ]:
        print(
            label,
            "MCP",
            score(group, "mcp_combined"),
            "stock",
            score(group, "stock_normal"),
        )
    outcomes = Counter((r["mcp_combined"], r["stock_normal"]) for r in rows)
    for (mcp, stock), count in sorted(outcomes.items()):
        print("  MCP", mcp, "stock", stock, count)
    gains = [
        r["task"]
        for r in rows
        if r["mcp_normal"] == "fail" and r["mcp_extended"] == "pass"
    ]
    print("Additional passes", len(gains), *gains)
    lead = outcomes["fail", "pass"] - outcomes["pass", "fail"]
    print(f"Stock lead {lead} tasks, {100 * lead / len(rows):.1f} percentage points")
    totals = {}
    for side, attempts in (("mcp_total", len(rows) + len(study)), ("stock", len(rows))):
        seconds = sum(Decimal(r[side + "_s"]) for r in rows)
        totals[side] = seconds
        calls = sum(int(r[side + "_calls"]) for r in rows)
        print(
            side,
            attempts,
            "attempts",
            f"{seconds / 3600:.2f} agent-hours",
            calls,
            "calls",
        )
    print(
        f"Ratio of total MCP to stock time {totals['mcp_total'] / totals['stock']:.2f}"
    )


def main():
    pairs = validate()
    baseline = {r["task"]: r for r in pairs if r["mcp_timeout"] == "1"}
    study = read("extended.csv", 16)
    require(study.keys() == baseline.keys(), "original VM timeouts")
    for task, row in study.items():
        check_trial(row, baseline[task])
    rows = list(study.values())
    paired = [r for r in rows if r["new_at_original_limit"] != "unscored"]
    print(
        "Original VM",
        score(rows, "original_result"),
        "stock",
        score(rows, "stock_result"),
    )
    print("Rerun, final", score(rows, "new_final"))
    print(
        "Same attempt, both grades",
        score(paired, "new_at_original_limit"),
        "to",
        score(paired, "new_final"),
    )
    changes = Counter((r["new_at_original_limit"], r["new_final"]) for r in rows)
    for (start, end), count in sorted(changes.items()):
        print(" ", start, "→", end, count)
    late = [
        r["task"]
        for r in paired
        if r["new_at_original_limit"] == "fail" and r["new_final"] == "pass"
    ]
    print("Late passes", *late)
    elapsed = sum(float(r["agent_s"]) for r in rows)
    extra = {
        r["task"]: max(0, float(r["agent_s"]) - int(r["original_limit_s"]))
        for r in rows
    }
    total = sum(extra.values())
    capped = sum(extra[r["task"]] for r in rows if r["timed_out"] == "1")
    print(
        f"Agent hours {elapsed / 3600:.2f}, beyond original limits {total / 3600:.2f}"
    )
    if total:
        print(
            f"Extra hours on tasks that hit 3× {capped / 3600:.2f} ({capped / total:.1%})"
        )
    print(f"Extra minutes on late passes {sum(extra[t] for t in late) / 60:.1f}")
    for field in (
        "timed_out",
        "calls",
        "call_timeouts",
        "provider_errors",
        "final_grader_repeat",
        "vm_reconnected",
        "replaced_launch",
        "prompt_changed",
    ):
        print(field, sum(int(r[field]) for r in rows))
    check_combined(pairs, study)


if __name__ == "__main__":
    main()
