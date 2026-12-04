import csv
import json
import sqlite3
from collections import defaultdict
from datetime import date, timedelta
from pathlib import Path
from statistics import median
import sys


ROOT = Path(__file__).resolve().parent / "app"
ATTEMPT_COLUMNS = (
    "job_id", "workflow_run_id", "run_attempt", "workflow_id", "workflow", "job",
    "date_pt", "event", "branch", "conclusion", "started_at_utc",
    "completed_at_utc", "duration_seconds", "job_url",
)
METRIC_DEFINITIONS = (
    "job_attempts INTEGER NOT NULL, timed_attempts INTEGER NOT NULL, "
    "median_duration_seconds REAL, p95_duration_seconds REAL, "
    "total_duration_seconds INTEGER NOT NULL"
)


def percentile(sorted_values, percent):
    if not sorted_values:
        return None
    idx, fraction = divmod((len(sorted_values) - 1) * percent, 100)
    following = min(idx + 1, len(sorted_values) - 1)
    return (sorted_values[idx] * (100 - fraction) + sorted_values[following] * fraction) / 100


def metrics(attempts):
    seconds = sorted(attempt["duration_seconds"] for attempt in attempts
                     if attempt["duration_seconds"] is not None)
    return len(attempts), len(seconds), percentile(seconds, 50), percentile(seconds, 95), sum(seconds)


def csv_cell(value):
    if isinstance(value, str) and value.startswith(("=", "+", "-", "@", "\t", "\r")):
        return "'" + value
    return value


def main(source):
    snapshot = json.loads(source.read_text())
    attempts = [
        original | {
            "run_attempt": original["attempt"],
            "event": original["trigger"],
            "job_url": original["url"],
        }
        for original in snapshot["jobs"]
    ]
    first = date.fromisoformat(snapshot["period_start"])
    last = date.fromisoformat(snapshot["period_last_day"])
    days = [(first + timedelta(days=offset)).isoformat() for offset in range((last - first).days + 1)]
    assert all(first <= date.fromisoformat(row["date_pt"]) <= last for row in attempts)
    assert len({attempt["job_id"] for attempt in attempts}) == len(attempts)

    csv_path = ROOT / "static" / "mcp-js-ci-job-attempts.csv"
    csv_staging = csv_path.with_suffix(".csv.tmp")
    with csv_staging.open("w", encoding="utf-8", newline="") as file:
        writer = csv.writer(file)
        writer.writerow(ATTEMPT_COLUMNS)
        writer.writerows([csv_cell(attempt[key]) for key in ATTEMPT_COLUMNS] for attempt in attempts)

    by_day = defaultdict(list)
    by_workflow_day = defaultdict(list)
    by_job_day = defaultdict(list)
    by_job = defaultdict(list)
    workflow_names = {}
    for attempt in attempts:
        day = attempt["date_pt"]
        workflow_id = attempt["workflow_id"]
        name = attempt["job"]
        workflow_names[workflow_id] = attempt["workflow"]
        by_day[day].append(attempt)
        by_workflow_day[workflow_id, day].append(attempt)
        by_job_day[workflow_id, name, day].append(attempt)
        by_job[workflow_id, name].append(attempt)

    db_path = ROOT / "ci.db"
    staging_db = db_path.with_suffix(".db.tmp")
    staging_db.unlink(missing_ok=True)
    db = sqlite3.connect(staging_db)
    try:
        db.executescript(f"""
            CREATE TABLE job_attempts (
                job_id INTEGER PRIMARY KEY, workflow_run_id INTEGER NOT NULL,
                run_attempt INTEGER NOT NULL, workflow_id INTEGER NOT NULL,
                workflow TEXT NOT NULL, job TEXT NOT NULL, date_pt TEXT NOT NULL, event TEXT NOT NULL,
                branch TEXT, conclusion TEXT NOT NULL, started_at_utc TEXT NOT NULL,
                completed_at_utc TEXT, duration_seconds INTEGER CHECK (duration_seconds >= 0),
                job_url TEXT NOT NULL
            );
            CREATE TABLE daily_totals (
                date_pt TEXT PRIMARY KEY, {METRIC_DEFINITIONS}
            );
            CREATE TABLE daily_workflow_stats (
                workflow_id INTEGER NOT NULL, workflow TEXT NOT NULL, date_pt TEXT NOT NULL,
                {METRIC_DEFINITIONS}, PRIMARY KEY (workflow_id, date_pt)
            );
            CREATE TABLE daily_job_stats (
                workflow_id INTEGER NOT NULL, workflow TEXT NOT NULL, job TEXT NOT NULL,
                date_pt TEXT NOT NULL, {METRIC_DEFINITIONS}, PRIMARY KEY (workflow_id, job, date_pt)
            );
            CREATE TABLE job_stats (
                workflow_id INTEGER NOT NULL, workflow TEXT NOT NULL, job TEXT NOT NULL,
                {METRIC_DEFINITIONS}, PRIMARY KEY (workflow_id, job)
            );
            CREATE INDEX job_attempts_workflow_job ON job_attempts(workflow_id, job);
            CREATE INDEX job_attempts_date ON job_attempts(date_pt);
            CREATE INDEX job_attempts_started_at ON job_attempts(started_at_utc);
        """)
        db.executemany("INSERT INTO job_attempts VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                       ([attempt[key] for key in ATTEMPT_COLUMNS] for attempt in attempts))
        db.executemany("INSERT INTO daily_totals VALUES (?, ?, ?, ?, ?, ?)",
                       ((day, *metrics(by_day[day])) for day in days))
        db.executemany("INSERT INTO daily_workflow_stats VALUES (?, ?, ?, ?, ?, ?, ?, ?)", (
            (workflow_id, workflow, day, *metrics(by_workflow_day[workflow_id, day]))
            for workflow_id, workflow in workflow_names.items() for day in days
        ))
        db.executemany("INSERT INTO daily_job_stats VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)", (
            (workflow_id, workflow_names[workflow_id], name, day, *metrics(by_job_day[workflow_id, name, day]))
            for workflow_id, name in by_job for day in days
        ))
        db.executemany("INSERT INTO job_stats VALUES (?, ?, ?, ?, ?, ?, ?, ?)", (
            (workflow_id, workflow_names[workflow_id], name, *metrics(rows))
            for (workflow_id, name), rows in by_job.items()
        ))
        assert db.execute("PRAGMA integrity_check").fetchone() == ("ok",)
        for table in ("daily_totals", "daily_workflow_stats", "daily_job_stats", "job_stats"):
            assert db.execute(f"SELECT coalesce(sum(job_attempts), 0) FROM {table}").fetchone() == (len(attempts),)
        db.commit()
    finally:
        db.close()
    staging_db.replace(db_path)
    csv_staging.replace(csv_path)

    count, timed, p50, p95, _ = metrics(attempts)
    (ROOT / "static" / "snapshot.json").write_text(json.dumps({
        "start": first.isoformat(), "end": last.isoformat(), "job_attempts": count,
        "timed_attempts": timed, "median_duration_seconds": p50, "p95_duration_seconds": p95,
        "median_daily_attempts": median(len(by_day[day]) for day in days),
    }))
    print(f"{count:,} job attempts · {len(by_job):,} jobs · {len(days)} days")
    print(f"CSV  {csv_path}")
    print(f"SQLite  {db_path}")


if __name__ == "__main__":
    main(Path(sys.argv[1]))
