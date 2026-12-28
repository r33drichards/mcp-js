"""Verify Docker results, adapter selection and timing using the standard library."""

import csv
from decimal import Decimal
from itertools import product
from pathlib import Path

HERE = Path(__file__).resolve().parent


def load(filename, *keys):
    with (HERE / filename).open(newline="", encoding="utf-8") as f:
        table = {}
        for row in csv.DictReader(f):
            key = tuple(row[k] for k in keys) if keys else row["task"]
            if key in table:
                raise ValueError(f"Duplicate key in {filename}: {key}")
            table[key] = row
        return table


def grade(row, result, passed):
    n, k = int(row["tests_total"]), int(row[passed])
    assert 0 <= k <= n and n > 0, row["task"]
    assert row[result] == ("pass" if k == n else "fail"), row["task"]


def timing(times, group, row):
    key = (group, row["task"])
    t = times.pop(key)
    for col in ("agent_s", "calls", "tool_errors", "model_errors", "deadline"):
        source = "timeout" if col == "deadline" else col
        if group == "historical":
            source = "docker_s" if col == "agent_s" else "docker_" + source
        assert t[col] == row[source], (key, col)
    seconds = Decimal(t["agent_s"])
    assert 0 < seconds <= int(row["budget_s"]) + 1, key
    assert 0 <= Decimal(t["tool_wait_s"]) <= seconds, key
    assert Decimal(t["tool_wait_s"]) + Decimal(t["other_s"]) == seconds, key


def check():
    base = load("docker.csv")
    main = load("../results.csv")
    trials = load("trials.csv", "variant", "replicate", "task")
    validation = load("validation.csv")
    times = load("timing.csv", "group", "task")
    assert len(base) == 75 and base.keys() == main.keys() == validation.keys()
    dev = {t for t, r in base.items() if r["stock"] != r["mcp_docker"]}
    assert len(dev) == 8 and set(trials) == set(product("ABCD", "123", dev))

    all_times = load("../timing.csv", "setup", "task")
    for task in base:
        row = all_times["improved_docker", task]
        for col in ("agent_s", "calls", "model_errors", "tool_wait_s", "other_s", "long_turn_s"):
            assert Decimal(row[col]) == Decimal(times["DV", task][col]), (task, col)

    for r in [*trials.values(), *validation.values()]:
        ref = base[r["task"]]
        assert r["status"] == "graded" and not r["issue"], r["task"]
        for k in ref.keys() & r.keys():
            assert r[k] == ref[k], (r["task"], k)
        grade(r, "result", "tests_passed")
        timing(times, r["variant"] + r["replicate"], r)

    scores = {}
    for variant in "ABCD":
        group = [r for r in trials.values() if r["variant"] == variant]
        wins = sum(r["result"] == "pass" for r in group)
        seconds = sum(Decimal(r["agent_s"]) for r in group)
        scores[variant] = (-wins, seconds, variant)
        print(f"{variant}  {wins}/24  {seconds:.2f} agent-seconds")
    winner = min(scores.values())[2]
    assert winner == "D"

    columns = {"vm_normal": "old_vm", "vm_normal_s": "old_vm_s",
               "vm_normal_timeout": "old_vm_deadline", "vm_extended": "extended",
               "vm_combined": "combined", "vm_combined_s": "combined_s",
               "stock": "stock", "stock_s": "stock_s", "stock_timeout": "stock_deadline",
               "tests_total": "checks_total", "budget_s": "budget_s"}
    for task, row in base.items():
        grade(row, "stock", "stock_tests")
        grade(row, "mcp_docker", "docker_tests")
        changed = row["docker_initial_tests"] != row["docker_tests"]
        assert bool(row["docker_regrade"]) == changed, task
        timing(times, "historical", row)
        for src, dest in columns.items():
            assert row[src] == main[task][dest], (task, src)
        v = validation[task]
        assert v["variant"] == winner and v["replicate"] == "V", task
        for src, suffix in [("result", ""), ("agent_s", "_s"), ("timeout", "_deadline")]:
            assert v[src] == main[task]["improved_docker" + suffix], (task, src)
    assert not times, "Unexpected extra timing rows"
    changed = {t for t in base if validation[t]["result"] != base[t]["mcp_docker"]}
    assert changed - dev == {"cancel-async-tasks"}

    for label, data, result, secs, calls in [
        ("Stock", base, "stock", "stock_s", "stock_calls"),
        ("Original", base, "mcp_docker", "docker_s", "docker_calls"),
        (winner, validation, "result", "agent_s", "calls"),
    ]:
        wins = sum(r[result] == "pass" for r in data.values())
        hours = sum(Decimal(r[secs]) for r in data.values()) / 3600
        count = sum(int(r[calls]) for r in data.values())
        print(f"{label}  {wins}/75  {hours:.2f} agent-hours  {count:,} calls")


if __name__ == "__main__":
    if not __debug__:
        raise SystemExit("Run without -O to enable checks")
    check()
