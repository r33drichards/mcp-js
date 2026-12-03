import argparse
import json
import os
import re
import threading
import time
from collections import Counter, defaultdict
from concurrent.futures import ThreadPoolExecutor
from datetime import date, datetime, timedelta, timezone
from pathlib import Path
from urllib.error import HTTPError, URLError
from urllib.parse import urlencode
from urllib.request import Request, urlopen
from zoneinfo import ZoneInfo


REPOSITORY = "r33drichards/mcp-js"
API = f"https://api.github.com/repos/{REPOSITORY}"
PACIFIC = ZoneInfo("America/Los_Angeles")
JOB_URL = re.compile(rf"https://github\.com/{REPOSITORY}/actions/runs/(\d+)/job/(\d+)")
REQUEST_LOCK = threading.Lock()
NEXT_REQUEST = 0.0


def at_utc(value):
    return value.astimezone(timezone.utc).isoformat(timespec="seconds").replace("+00:00", "Z")


def instant(value):
    return datetime.fromisoformat(value) if value else None


def wait_for_request_slot():
    global NEXT_REQUEST
    while True:
        with REQUEST_LOCK:
            now = time.monotonic()
            delay = NEXT_REQUEST - now
            if delay <= 0:
                NEXT_REQUEST = now + 0.10
                return
        time.sleep(min(delay, 60))


def rate_limit_delay(headers):
    retry_after = headers.get("Retry-After", "")
    delay = int(retry_after) if retry_after.isdigit() else 0
    reset = headers.get("X-RateLimit-Reset", "")
    if headers.get("X-RateLimit-Remaining") == "0" and reset.isdigit():
        delay = max(delay, int(reset) - time.time() + 1, 1)
    return delay


def postpone_requests(seconds):
    global NEXT_REQUEST
    with REQUEST_LOCK:
        resume = time.monotonic() + seconds
        if resume > NEXT_REQUEST + 1:
            print(f"Pausing GitHub API requests for {seconds:.0f} seconds due to rate limits.", flush=True)
        NEXT_REQUEST = max(NEXT_REQUEST, resume)


def api(path, **params):
    query = f"?{urlencode(params)}" if params else ""
    req = Request(API + path + query, headers={
        "Accept": "application/vnd.github+json",
        "X-GitHub-Api-Version": "2022-11-28",
    })
    token = os.environ.get("GH_TOKEN") or os.environ.get("GITHUB_TOKEN")
    if token:
        req.add_unredirected_header("Authorization", f"Bearer {token}")
    for retry in range(5):
        wait_for_request_slot()
        try:
            with urlopen(req, timeout=25) as response:
                delay = rate_limit_delay(response.headers)
                if delay:
                    postpone_requests(delay)
                return json.load(response)
        except HTTPError as err:
            delay = rate_limit_delay(err.headers)
            if delay:
                postpone_requests(delay)
                continue
            if err.code == 429 or (err.code == 403 and b"secondary rate limit" in err.read().lower()):
                postpone_requests(60 * 2 ** retry)
                continue
            if err.code not in (500, 502, 503, 504):
                raise
            pause = 2 ** retry
        except (OSError, URLError, ValueError):
            if retry == 4:
                raise
            pause = 2 ** retry
        time.sleep(pause)
    raise RuntimeError(f"GitHub request retries exhausted for {path}")


def paginate(path, response_key, first, **params):
    expected = first["total_count"]
    rows = first[response_key].copy()
    for page in range(2, (expected + 99) // 100 + 1):
        rows.extend(api(path, per_page=100, page=page, **params)[response_key])
    if len(rows) != expected or len({row["id"] for row in rows}) != expected:
        raise RuntimeError(f"Expected {expected} unique rows for {path}, received {len(rows)}")
    return rows


def workflow_runs(start, end):
    path = "/actions/runs"
    created = f"{at_utc(start)}..{at_utc(end - timedelta(seconds=1))}"
    first = api(path, per_page=100, created=created)
    if first["total_count"] > 1000:
        midpoint = start + (end - start) // 2
        return workflow_runs(start, midpoint) + workflow_runs(midpoint, end)
    return paginate(path, "workflow_runs", first, created=created)


def cached(directory, key, fetch):
    path = directory / f"{key}.json"
    if path.exists():
        return json.loads(path.read_text())
    rows = fetch()
    temp = path.with_suffix(".tmp")
    temp.write_text(json.dumps(rows, separators=(",", ":")))
    temp.replace(path)
    return rows


def fetch_checks(sha):
    path = f"/commits/{sha}/check-runs"
    try:
        rows = paginate(path, "check_runs", api(path, per_page=100, filter="all"), filter="all")
    except (RuntimeError, HTTPError) as error:
        print(f"Using workflow job endpoints for commit {sha[:10]}: {error}", flush=True)
        return []
    jobs = []
    for row in rows:
        match = JOB_URL.fullmatch(row.get("details_url") or "")
        if match and int(match[2]) == row["id"]:
            jobs.append({
                key: row[key]
                for key in ("id", "name", "status", "conclusion", "started_at", "completed_at")
            } | {
                "run_id": int(match[1]),
                "suite_id": row["check_suite"]["id"],
                "run_attempt": 1,
                "url": row["details_url"],
            })
    return jobs


def fetch_jobs(run_id):
    path = f"/actions/runs/{run_id}/jobs"
    rows = paginate(path, "jobs", api(path, per_page=100, filter="all"), filter="all")
    return [{
        key: row[key]
        for key in ("id", "name", "status", "conclusion", "started_at", "completed_at", "run_id", "run_attempt")
    } | {
        "url": row["html_url"],
        "runner_started": bool(row["runner_id"] or row["runner_name"] or
                               any(step.get("started_at") for step in row["steps"])),
    } for row in rows]


def compare(jobs, checks):
    keys = ("id", "name", "status", "conclusion", "started_at", "completed_at")
    return {tuple(row[key] for key in keys) for row in jobs} == {
        tuple(row[key] for key in keys) for row in checks
    }


def collect(work, start, end):
    work.mkdir(parents=True, exist_ok=True)
    run_cache, check_cache, job_cache = [work / kind for kind in ("runs", "checks", "jobs")]
    for directory in (run_cache, check_cache, job_cache):
        directory.mkdir(exist_ok=True)
    # GitHub permits reruns for 30 days and a workflow can wait and execute for up to 35 days.
    lookback = start - timedelta(days=65)
    windows = []
    upper = end
    while upper > lookback:
        lower = max(lookback, upper - timedelta(days=5))
        windows.append((lower, upper))
        upper = lower
    with ThreadPoolExecutor(max_workers=12) as pool:
        def fetch_window(pair):
            lower, upper = pair
            return cached(run_cache, f"{lower.date()}_{upper.date()}", lambda: workflow_runs(lower, upper))

        all_runs = [run for page in pool.map(fetch_window, windows) for run in page]
        assert len({run["id"] for run in all_runs}) == len(all_runs)
        start_utc = at_utc(start)
        triggered = Counter(run["created_at"] >= start_utc for run in all_runs)
        # A completed run's jobs could not start after its last API update.
        runs = {
            run["id"]: run for run in all_runs
            if run["updated_at"] >= start_utc or run["status"] != "completed"
        }
        print(f"{triggered[True]} workflow runs created in range, {len(runs)} runs to check", flush=True)
        shas = sorted({run["head_sha"] for run in runs.values()})
        print(f"Reading check runs across {len(shas)} commits", flush=True)

        by_run = defaultdict(list)
        def checks_for(sha):
            return cached(check_cache, sha, lambda: fetch_checks(sha))

        for check_list in pool.map(checks_for, shas):
            for job in check_list:
                run = runs.get(job["run_id"])
                if run and job["suite_id"] == run["check_suite_id"]:
                    by_run[job["run_id"]].append(job)

        # Requests with an ambiguous start, multiple attempts, or a missing check record
        # need the Actions job payload. Audit a sample of the remaining check records.
        exact_ids, audit_ids = [], []
        for run_id, run in runs.items():
            checks = by_run[run_id]
            if (run["run_attempt"] > 1 or not checks or
                (run["conclusion"] != "skipped" and all(job["conclusion"] == "skipped" for job in checks)) or
                any(job["conclusion"] not in ("success", "skipped") or not job["started_at"] or
                    not job["completed_at"] for job in checks)):
                exact_ids.append(run_id)
            elif run_id % 19 == 0:
                audit_ids.append(run_id)

        print(f"Confirming {len(exact_ids)} runs and auditing {len(audit_ids)} against the Actions jobs endpoint", flush=True)

        def jobs_for(run_id):
            return cached(job_cache, run_id, lambda: fetch_jobs(run_id))

        def load_jobs(ids):
            results = {}
            for run_id, jobs in zip(ids, pool.map(jobs_for, ids)):
                results[run_id] = jobs
                if len(results) % 200 == 0:
                    print(f"Verified {len(results)} of {len(ids)} workflow runs", flush=True)
            return results

        exact = load_jobs(exact_ids + audit_ids)
        mismatches = [run_id for run_id in audit_ids if not compare(exact[run_id], by_run[run_id])]
        print(f"Cross-check discrepancies: {len(mismatches)}", flush=True)
        if mismatches:
            remaining = sorted(runs.keys() - exact.keys())
            print(f"Switching to exact job payloads for {len(remaining)} additional workflow runs", flush=True)
            exact.update(load_jobs(remaining))

    data = []
    quality = Counter()
    for run_id, run in runs.items():
        jobs = exact.get(run_id, by_run[run_id])
        for job in jobs:
            if job["conclusion"] == "skipped":
                quality["skipped"] += 1
                continue
            job_start = instant(job["started_at"])
            if job_start is None or not start <= job_start < end:
                quality["unstarted_or_outside_range"] += 1
                continue
            if not job.get("runner_started", True):
                if job["conclusion"] == "success":
                    quality["success_missing_runner_metadata"] += 1
                else:
                    quality["never_assigned_runner"] += 1
                    continue
            finish = instant(job["completed_at"])
            duration = int((finish - job_start).total_seconds()) if finish is not None and finish >= job_start else None
            data.append({
                "date_pt": job_start.astimezone(PACIFIC).date().isoformat(),
                "workflow_id": run["workflow_id"],
                "workflow": run["name"],
                "job": job["name"],
                "job_id": job["id"],
                "workflow_run_id": run_id,
                "attempt": job["run_attempt"],
                "trigger": run["event"],
                "branch": run["head_branch"],
                "conclusion": job["conclusion"] or job["status"],
                "started_at_utc": job["started_at"],
                "completed_at_utc": job["completed_at"],
                "duration_seconds": duration,
                "url": job["url"],
            })
    assert len({row["job_id"] for row in data}) == len(data)
    data.sort(key=lambda row: (row["started_at_utc"], row["job_id"]))
    report = {
        "period_start": start.date().isoformat(),
        "period_last_day": (end - timedelta(days=1)).date().isoformat(),
        "workflow_runs_created": triggered[True],
        "jobs": data,
        "exact_run_count": len(exact),
        "check_run_audit_count": len(audit_ids),
        "quality": quality,
    }
    (work / "ci-data.json").write_text(json.dumps(report, separators=(",", ":")))
    print(f"{len(data)} jobs started in range; quality: {dict(quality)}", flush=True)


def main():
    parser = argparse.ArgumentParser(description=f"Collect GitHub Actions history for {REPOSITORY}.")
    parser.add_argument("--days", type=int, default=30, help="Number of Pacific calendar days.")
    parser.add_argument(
        "--through", type=date.fromisoformat,
        default=datetime.now(PACIFIC).date() - timedelta(days=1),
        help="Inclusive last date in YYYY-MM-DD format. Defaults to yesterday in Pacific time.",
    )
    parser.add_argument("--output-dir", type=Path, required=True, help="Empty directory for the new snapshot.")
    args = parser.parse_args()
    if args.days < 1:
        parser.error("--days must be positive")
    if args.output_dir.exists() and (not args.output_dir.is_dir() or any(args.output_dir.iterdir())):
        parser.error("--output-dir must be empty to collect a fresh snapshot")

    end = datetime.combine(args.through + timedelta(days=1), datetime.min.time(), PACIFIC)
    collect(args.output_dir, end - timedelta(days=args.days), end)


if __name__ == "__main__":
    main()
