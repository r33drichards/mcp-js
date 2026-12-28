"""Validate the published Terminal-Bench tables with Python 3.10+."""

import csv
from collections import Counter, defaultdict
from pathlib import Path
from statistics import median

ROOT = Path(__file__).resolve().parent
SETUPS = ("old_vm", "combined", "improved_docker", "improved_vm")


def read(name):
    with (ROOT / name).open(encoding="utf-8", newline="") as source:
        yield from csv.DictReader(source)


def index(name, *keys):
    rows = {}
    for row in read(name):
        key = tuple(row[k] for k in keys) if keys else row["task"]
        assert key not in rows, (name, key)
        rows[key] = row
    return rows


def check_events(attempt, events, seconds, row, wait):
    """Account for startup, turns, dispatches, calls and the final interval."""
    end = 0
    calls = []
    stops = Counter()
    for event in events:
        start = float(event["start_s"])
        assert start == end, (attempt, "discontinuous times", start, end)
        end = float(event["end_s"])
        # Times are rounded to milliseconds independently.
        assert end >= start and abs(end - start - float(event["duration_s"])) < 0.002, attempt
        stops[event["phase"], event["stop"]] += 1
        if event["phase"] == "run_js":
            calls.append(event)

    assert events[0]["phase"] == "startup" and abs(end - seconds) < 0.002, attempt
    assert stops["turn", "toolUse"] == stops["dispatch", ""] == len(calls), attempt
    assert stops["tail", "exit"] + stops["tail", "deadline"] + stops["run_js", "open"] == 1, attempt
    assert [int(e["call"]) for e in calls] == list(range(1, int(row["calls"]) + 1)), attempt
    assert stops["run_js", "error"] == int(row["tool_errors"]), attempt
    assert stops["turn", "error"] == int(row["model_errors"]), attempt
    assert stops["tail", "deadline"] + stops["run_js", "open"] == int(row["deadline"]), attempt
    assert abs(sum(float(e["duration_s"]) for e in calls) - wait) < 0.01, attempt


def validate(results, followups, timing):
    assert len(results) == 75 and len(followups) == 11
    assert followups.keys() <= results.keys()
    assert set(timing) == {(t, k) for t in results for k in SETUPS}
    events = defaultdict(list)
    for event in read("events.csv"):
        events[event["arm"], event["task"]].append(event)

    for task, row in results.items():
        total = int(row["checks_total"])
        passed = int(row["checks_passed"])
        assert 0 <= passed <= total and total > 0, task
        assert (row["improved_vm"] == "pass") == (passed == total), task
        assert 0 < float(row["agent_s"]) <= float(row["budget_s"]) + 1, task
        assert row["stock"] in ("pass", "fail") and row["extended"] in ("pass", "fail", ""), task
        assert bool(row["extended"]) == bool(int(row["old_vm_deadline"])), task
        assert (row["combined"] == "pass") == ("pass" in (row["old_vm"], row["extended"])), task
        if not row["extended"]:
            assert float(row["combined_s"]) == float(row["old_vm_s"]), task

        for setup in SETUPS:
            record = timing[task, setup]
            assert row[setup] in ("pass", "fail"), (task, setup)
            assert int(record["attempts"]) == 1 + int(setup == "combined" and bool(row["extended"]))
            assert int(record["timed_calls"]) <= int(record["calls"]), (task, setup)
            assert 0 <= int(record["deadlines"]) <= int(record["attempts"]), (task, setup)
            if setup in ("old_vm", "improved_docker"):
                assert row[setup + "_deadline"] == record["deadlines"], (task, setup)
            key = "agent_s" if setup == "improved_vm" else setup + "_s"
            assert abs(float(row[key]) - float(record["agent_s"])) < 0.01, (task, setup)
            if setup in ("improved_vm", "improved_docker"):
                accounted = float(record["tool_wait_s"]) + float(record["other_s"])
                assert abs(accounted - float(row[key])) < 0.01, (task, setup)
            else:
                assert not record["tool_wait_s"] and not record["other_s"], (task, setup)

        live = timing[task, "improved_vm"]
        assert row["calls"] == live["calls"] and row["deadline"] == live["deadlines"], task
        assert row["model_errors"] == live["model_errors"], task
        key = ("primary", task)
        intervals = events.pop(key)
        check_events(key, intervals, float(row["agent_s"]), row, float(live["tool_wait_s"]))
        long = [e for e in intervals if float(e["duration_s"]) > 300]
        turns = [e for e in long if e["phase"] == "turn"]
        assert len(turns) == int(live["long_turns"]), task
        for field, selected in [
            ("long_turn_s", turns),
            ("long_error_s", [e for e in turns if e["stop"] == "error"]),
            ("long_tail_s", [e for e in long if e["stop"] == "deadline"]),
        ]:
            assert abs(sum(float(e["duration_s"]) for e in selected) - float(live[field])) < 0.01, task

    for task, row in followups.items():
        primary = results[task]
        assert row["before_checks"] == primary["checks_passed"], task
        assert row["before_s"] == primary["agent_s"] and row["budget_s"] == primary["budget_s"], task
        assert int(row["old_pass"]) == (primary["improved_vm"] == "pass"), task
        assert row["total"] == primary["checks_total"], task
        assert 0 <= int(row["after_checks"]) <= int(row["total"]), task
        assert int(row["new_pass"]) == (row["after_checks"] == row["total"]), task
        assert 0 < float(row["after_s"]) <= float(row["budget_s"]) + 1, task
        assert row["change"] == "bounded" or row["caps"] == "0", task
        key = ("extra", task)
        check_events(key, events.pop(key), float(row["after_s"]), row, float(row["tool_wait_s"]))

    assert not events, list(events)


def main():
    results = index("results.csv")
    followups = index("followups.csv")
    timing = index("timing.csv", "task", "setup")
    validate(results, followups, timing)

    def wins(key):
        return {task for task, row in results.items() if row[key] == "pass"}

    primary = wins("improved_vm")
    hours = {}
    for key in ("stock", *SETUPS):
        seconds = [float(r["agent_s" if key == "improved_vm" else key + "_s"])
                   for r in results.values()]
        passes = wins(key)
        hours[key] = sum(seconds) / 3600
        print(f"{key:16} {len(passes)}/75   {hours[key]:.2f} h   median {median(seconds):.1f} s")
        if key != "improved_vm":
            print(f"  Persistent VM only {len(primary - passes)}, comparator only {len(passes - primary)}")

    print(f"Extended retries   {hours['combined'] - hours['old_vm']:.2f} h")
    print(f"New passes        {', '.join(sorted(primary - wins('old_vm')))}")
    print(f"Lost passes       {', '.join(sorted(wins('old_vm') - primary))}")
    print(f"Docker D only     {', '.join(sorted(wins('improved_docker') - primary))}")
    for key in SETUPS:
        rows = [timing[t, key] for t in results]
        attempts = sum(int(r["attempts"]) for r in rows)
        deadlines = sum(int(r["deadlines"]) for r in rows)
        calls = sum(int(r["calls"]) for r in rows)
        timed = sum(int(r["timed_calls"]) for r in rows)
        server = sum(float(r["server_s"]) for r in rows)
        print(f"{key:16} {attempts} attempts, {deadlines} deadlines, "
              f"{timed}/{calls} calls timed by server, {server/3600:.2f} h")
        if rows[0]["tool_wait_s"]:
            wait = sum(float(r["tool_wait_s"]) for r in rows)
            other = sum(float(r["other_s"]) for r in rows)
            print(f"  Tool wait {wait/3600:.2f} h, outside calls {other/3600:.2f} h")

    extra = {t for t, r in followups.items() if r["new_pass"] == "1"}
    seconds = sum(float(r["after_s"]) for r in followups.values())
    print(f"Follow-ups   {len(primary & followups.keys())}/11 to {len(extra)}/11 in {seconds/3600:.2f} h")
    print(f"Without reconstructed Vim credit   {len(primary - {'large-scale-text-editing'})}/75")
    print(f"Any pass over 86 attempts   {len(primary | extra)}/75 "
          f"in {hours['improved_vm'] + seconds / 3600:.2f} h (exploratory)")


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run Python without -O to enable validation.")
    main()
