from datetime import date

from datasette import hookimpl
from datasette.utils.asgi import Response

from metrics import chart_data, run_metrics, workflow_metrics


def is_iso_date(value):
    if not value:
        return False
    try:
        return date.fromisoformat(value).isoformat() == value
    except ValueError:
        return False


async def filtered_workflow_metrics(request, datasette):
    start = request.args.get("start")
    end = request.args.get("end")
    if not is_iso_date(start) or not is_iso_date(end) or start > end:
        return Response.json({"error": "Choose an ordered pair of dates in YYYY-MM-DD format."}, status=400)

    db = datasette.get_database("ci")
    available = await db.execute("SELECT min(date_pt), max(date_pt) FROM workflow_daily_stats")
    first, last = available.first()
    if first is None or not first <= start <= end <= last:
        return Response.json({"error": "Choose dates within the available snapshot."}, status=400)

    params = {"start": start, "end": end}
    runs = await db.execute("""
        SELECT workflow_id, workflow, status, conclusion, duration_seconds
        FROM workflow_runs
        WHERE date_pt BETWEEN :start AND :end
        ORDER BY date_pt, created_at_utc DESC, workflow_run_id DESC
    """, params)
    days = await db.execute("""
        SELECT *
        FROM workflow_daily_stats
        WHERE date_pt BETWEEN :start AND :end
        ORDER BY date_pt
    """, params)
    daily = [dict(day) for day in days.rows]
    data = chart_data(start, end, daily, run_metrics(runs.rows), workflow_metrics(runs.rows))
    return Response.json(data, headers={"Cache-Control": "no-store"})


@hookimpl
def register_routes():
    return [(r"^/workflow-metrics-data\.json$", filtered_workflow_metrics)]
