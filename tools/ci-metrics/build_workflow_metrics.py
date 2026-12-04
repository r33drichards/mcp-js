import json
import sqlite3
import sys
from collections import defaultdict
from datetime import date, datetime, timedelta
from pathlib import Path
from zoneinfo import ZoneInfo

from app.metrics import COUNT_COLUMNS, chart_data, run_metrics, workflow_metrics
from build_data import ROOT


PACIFIC = ZoneInfo("America/Los_Angeles")
METRIC_COLUMNS = ("total_runs", "completed_runs", *COUNT_COLUMNS, "timed_runs")
SCHEMA = ", ".join(f"{name} INTEGER NOT NULL" for name in METRIC_COLUMNS) + """,
    success_rate REAL, median_duration_seconds REAL, p95_duration_seconds REAL
"""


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

    if len(runs) != snapshot["workflow_runs_created"]:
        raise ValueError(f"Expected {snapshot['workflow_runs_created']} workflow runs, found {len(runs)}")

    daily_metrics = []
    for day in days:
        rolling = (run for offset in range(7) for run in daily[day - timedelta(days=offset)])
        complete = [run for run in rolling if run["status"] == "completed"]
        successes = sum(run["conclusion"] == "success" for run in complete)
        daily_metrics.append({
            "date_pt": day.isoformat(), **run_metrics(daily[day]),
            "rolling_7d_success_rate": successes / len(complete) if complete else None,
        })
    run_rows = list(runs.values())
    workflows = workflow_metrics(run_rows)
    summary = run_metrics(run_rows)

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
        insert(db, "workflow_runs", run_rows)
        insert(db, "workflow_daily_stats", daily_metrics)
        insert(db, "workflow_stats", workflows)
        assert db.execute("PRAGMA integrity_check").fetchone() == ("ok",)
        assert db.execute("SELECT count(*) FROM job_attempts").fetchone() == (len(snapshot["jobs"]),)

    chart_path = ROOT / "static" / "workflow-metrics.json"
    staged_data = chart_path.with_suffix(".json.tmp")
    charts = chart_data(start.isoformat(), end.isoformat(), daily_metrics, summary, workflows)
    staged_data.write_text(json.dumps(charts, separators=(",", ":")))
    staged_db.replace(live_db)
    staged_data.replace(chart_path)
    print(f"{summary['total_runs']:,} workflow runs across {len(workflows)} workflows")
    if summary["success_rate"] is not None:
        print(f"{summary['completed_runs']:,} completed · {summary['success_rate']:.1%} success rate")
    if summary["timed_runs"]:
        print(f"{summary['timed_runs']:,} timed runs · median {summary['median_duration_seconds']:g}s · p95 {summary['p95_duration_seconds']:g}s")


if __name__ == "__main__":
    main(Path(sys.argv[1]), Path(sys.argv[2]))
