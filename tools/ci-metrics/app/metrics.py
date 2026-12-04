from collections import Counter, defaultdict


CONCLUSIONS = ("success", "failure", "cancelled", "skipped", "pending", "other")
COUNT_COLUMNS = tuple(f"{conclusion}_runs" for conclusion in CONCLUSIONS)


def percentile(sorted_values, percent):
    if not sorted_values:
        return None
    idx, fraction = divmod((len(sorted_values) - 1) * percent, 100)
    following = min(idx + 1, len(sorted_values) - 1)
    return (sorted_values[idx] * (100 - fraction) + sorted_values[following] * fraction) / 100


def bucket(run):
    if run["status"] != "completed":
        return "pending"
    conclusion = run["conclusion"]
    return conclusion if conclusion in CONCLUSIONS and conclusion != "pending" else "other"


def run_metrics(runs):
    outcomes = Counter(bucket(run) for run in runs)
    durations = sorted(run["duration_seconds"] for run in runs if run["duration_seconds"] is not None)
    completed = len(runs) - outcomes["pending"]
    return {
        "total_runs": len(runs),
        "completed_runs": completed,
        **{name: outcomes[conclusion] for name, conclusion in zip(COUNT_COLUMNS, CONCLUSIONS)},
        "timed_runs": len(durations),
        "success_rate": outcomes["success"] / completed if completed else None,
        "median_duration_seconds": percentile(durations, 50),
        "p95_duration_seconds": percentile(durations, 95),
    }


def workflow_metrics(runs):
    by_workflow = defaultdict(list)
    for run in runs:
        by_workflow[run["workflow_id"]].append(run)
    rows = [
        {"workflow_id": workflow_id, "workflow": runs[-1]["workflow"], **run_metrics(runs)}
        for workflow_id, runs in by_workflow.items()
    ]
    return sorted(rows, key=lambda row: (-row["total_runs"], row["workflow"].casefold(), row["workflow_id"]))


def compare_workflows(timed):
    comparison = []
    for row in timed:
        runs = row["total_runs"]
        median = row["median_duration_seconds"]
        dominated = any(
            peer["total_runs"] >= runs
            and peer["median_duration_seconds"] >= median
            and (peer["total_runs"] > runs or peer["median_duration_seconds"] > median)
            for peer in timed
        )
        comparison.append(row | {"on_frontier": not dominated})
    return comparison


def chart_data(start, end, daily, summary, workflows):
    timed = [row for row in workflows if row["median_duration_seconds"] is not None]
    slowest = sorted(
        timed,
        key=lambda row: (-row["median_duration_seconds"], row["workflow"].casefold(), row["workflow_id"]),
    )
    return {
        "start": start,
        "end": end,
        "summary": summary,
        "daily": daily,
        "most_run": workflows[:15],
        "slowest": slowest[:15],
        "comparison": compare_workflows(timed),
    }
