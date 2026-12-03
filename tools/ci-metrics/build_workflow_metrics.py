import json
import sqlite3
import sys
from collections import Counter, defaultdict
from datetime import date, datetime, timedelta
from pathlib import Path
from zoneinfo import ZoneInfo

from build_data import ROOT, percentile


PACIFIC = ZoneInfo("America/Los_Angeles")
CONCLUSIONS = ("success", "failure", "cancelled", "skipped", "pending", "other")
COUNT_COLUMNS = tuple(f"{conclusion}_runs" for conclusion in CONCLUSIONS)
METRIC_COLUMNS = ("total_runs", "completed_runs", *COUNT_COLUMNS, "timed_runs")
SCHEMA = ", ".join(f"{name} INTEGER NOT NULL" for name in METRIC_COLUMNS) + """,
    success_rate REAL, median_duration_seconds REAL, p95_duration_seconds REAL
"""


def bucket(run):
    if run["status"] != "completed":
        return "pending"
    conclusion = run["conclusion"]
    return conclusion if conclusion in CONCLUSIONS and conclusion != "pending" else "other"


def metrics(runs):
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


def insert(db, table, rows):
    if not rows:
        return
    fields = tuple(rows[0])
    values = ", ".join("?" for _ in fields)
    db.executemany(
        f"INSERT INTO {table} ({', '.join(fields)}) VALUES ({values})",
        ([row[field] for field in fields] for row in rows),
    )


def run_date(timestamp):
    return datetime.fromisoformat(timestamp).astimezone(PACIFIC).date()


def compare_workflows(rows):
    timed = [row for row in rows if row["median_duration_seconds"] is not None]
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


def main(snapshot_path, runs_dir):
    snapshot = json.loads(snapshot_path.read_text())
    start = date.fromisoformat(snapshot["period_start"])
    end = date.fromisoformat(snapshot["period_last_day"])
    days = [start + timedelta(days=i) for i in range((end - start).days + 1)]
    lookback = start - timedelta(days=6)

    live_db = ROOT / "ci.db"
    staged_db = live_db.with_suffix(".workflow.tmp")
    staged_db.unlink(missing_ok=True)
    with sqlite3.connect(f"{live_db.as_uri()}?mode=ro", uri=True) as existing:
        job_spans = {
            (run_id, attempt): (first, last)
            for run_id, attempt, first, last in existing.execute("""
                SELECT workflow_run_id, run_attempt, min(started_at_utc), max(completed_at_utc)
                FROM job_attempts
                WHERE completed_at_utc IS NOT NULL
                GROUP BY workflow_run_id, run_attempt
            """)
        }
        with sqlite3.connect(staged_db) as db:
            existing.backup(db)

    daily = defaultdict(list)
    by_workflow = defaultdict(list)
    runs = {}
    seen = set()
    for path in sorted(runs_dir.glob("*.json")):
        for record in json.loads(path.read_text()):
            created = run_date(record["created_at"])
            if not lookback <= created <= end:
                continue
            run_id = record["id"]
            if run_id in seen:
                raise ValueError(f"Duplicate workflow run {run_id} in the GitHub cache")
            seen.add(run_id)
            attempt = record["run_attempt"]
            first, last = job_spans.get((run_id, attempt), (None, None))
            duration = None
            if record["status"] == "completed" and first and last:
                duration = int((datetime.fromisoformat(last) - datetime.fromisoformat(first)).total_seconds())
                if duration < 0:
                    raise ValueError(f"Invalid job span for workflow run {run_id}")
            run = {
                "workflow_run_id": run_id,
                "workflow_id": record["workflow_id"],
                "workflow": record["name"],
                "date_pt": created.isoformat(),
                "created_at_utc": record["created_at"],
                "event": record["event"],
                "branch": record["head_branch"],
                "status": record["status"],
                "conclusion": record["conclusion"],
                "latest_attempt": attempt,
                "first_job_started_at_utc": first,
                "last_job_completed_at_utc": last,
                "duration_seconds": duration,
                "run_url": record["html_url"],
            }
            daily[created].append(run)
            if created >= start:
                runs[run_id] = run
                by_workflow[run["workflow_id"]].append(run)

    if len(runs) != snapshot["workflow_runs_created"]:
        raise ValueError(f"Expected {snapshot['workflow_runs_created']} workflow runs, found {len(runs)}")

    daily_metrics = []
    for day in days:
        rolling = (run for offset in range(7) for run in daily[day - timedelta(days=offset)])
        complete = [run for run in rolling if run["status"] == "completed"]
        successes = sum(run["conclusion"] == "success" for run in complete)
        daily_metrics.append({
            "date_pt": day.isoformat(), **metrics(daily[day]),
            "rolling_7d_success_rate": successes / len(complete) if complete else None,
        })
    workflow_metrics = [
        {"workflow_id": workflow_id, "workflow": rows[-1]["workflow"], **metrics(rows)}
        for workflow_id, rows in by_workflow.items()
    ]
    workflow_metrics.sort(key=lambda row: (-row["total_runs"], row["workflow"].casefold(), row["workflow_id"]))
    slowest = sorted(
        (row for row in workflow_metrics if row["median_duration_seconds"] is not None),
        key=lambda row: (-row["median_duration_seconds"], row["workflow"].casefold(), row["workflow_id"]),
    )
    summary = metrics(list(runs.values()))

    with sqlite3.connect(staged_db) as db:
        db.executescript(f"""
            DROP TABLE IF EXISTS workflow_runs;
            DROP TABLE IF EXISTS workflow_daily_stats;
            DROP TABLE IF EXISTS workflow_stats;
            CREATE TABLE workflow_runs (
                workflow_run_id INTEGER PRIMARY KEY, workflow_id INTEGER NOT NULL,
                workflow TEXT NOT NULL, date_pt TEXT NOT NULL, created_at_utc TEXT NOT NULL,
                event TEXT NOT NULL, branch TEXT, status TEXT NOT NULL, conclusion TEXT,
                latest_attempt INTEGER NOT NULL, first_job_started_at_utc TEXT,
                last_job_completed_at_utc TEXT, duration_seconds INTEGER, run_url TEXT NOT NULL
            );
            CREATE TABLE workflow_daily_stats (
                date_pt TEXT PRIMARY KEY, {SCHEMA}, rolling_7d_success_rate REAL
            );
            CREATE TABLE workflow_stats (
                workflow_id INTEGER PRIMARY KEY, workflow TEXT NOT NULL, {SCHEMA}
            );
            CREATE INDEX workflow_runs_workflow ON workflow_runs(workflow_id);
            CREATE INDEX workflow_runs_date ON workflow_runs(date_pt);
        """)
        insert(db, "workflow_runs", list(runs.values()))
        insert(db, "workflow_daily_stats", daily_metrics)
        insert(db, "workflow_stats", workflow_metrics)
        assert db.execute("PRAGMA integrity_check").fetchone() == ("ok",)
        assert db.execute("SELECT count(*) FROM job_attempts").fetchone() == (len(snapshot["jobs"]),)

    chart_data = ROOT / "static" / "workflow-metrics.json"
    staged_data = chart_data.with_suffix(".json.tmp")
    staged_data.write_text(json.dumps({
        "start": start.isoformat(), "end": end.isoformat(),
        "summary": summary, "daily": daily_metrics,
        "most_run": workflow_metrics[:15], "slowest": slowest[:15],
        "comparison": compare_workflows(workflow_metrics),
    }, separators=(",", ":")))
    staged_db.replace(live_db)
    staged_data.replace(chart_data)
    print(f"{summary['total_runs']:,} workflow runs across {len(workflow_metrics)} workflows")
    if summary["success_rate"] is not None:
        print(f"{summary['completed_runs']:,} completed · {summary['success_rate']:.1%} success rate")
    if summary["timed_runs"]:
        print(f"{summary['timed_runs']:,} timed runs · median {summary['median_duration_seconds']:g}s · p95 {summary['p95_duration_seconds']:g}s")


if __name__ == "__main__":
    main(Path(sys.argv[1]), Path(sys.argv[2]))
