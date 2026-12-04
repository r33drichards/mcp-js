# GitHub Actions CI metrics

This Datasette app tracks job attempts, workflow outcomes, runtime, and the run-count versus median-duration Pareto frontier for `mcp-js`. [Pareto dashboard](https://mcp-js-ci.wasmer.app/) · [Job dashboard](https://mcp-js-ci.wasmer.app/job-metrics)

## Prepare the app

Use Python 3.11 or newer, `uv`, the GitHub CLI, and the Wasmer CLI. Start in the repository root.

```sh
cd tools/ci-metrics
uv pip install --target vendor -r requirements.txt
python3 prepare_chart_assets.py
```

## Refresh the snapshot

Sign in with `gh auth login` for Actions and Checks read access to the repository. These commands collect the latest 30 complete days in Pacific time and rebuild the SQLite database, job CSV, and both dashboards.

```sh
(
  set -e
  snapshot_dir=$(mktemp -d)
  github_token=$(gh auth token)
  GH_TOKEN="$github_token" python3 collect_ci.py --days 30 --output-dir "$snapshot_dir"
  python3 build_data.py "$snapshot_dir/ci-data.json"
  python3 build_workflow_metrics.py "$snapshot_dir/ci-data.json" "$snapshot_dir/runs"
)
```

Use `--through YYYY-MM-DD` to select an inclusive snapshot end date. On the Pareto dashboard, select a start and end date to filter the workflow charts and rankings within the snapshot. Both dates are inclusive in Pacific time. The seven-day success rate keeps its lookback at the start of the selected range.

Each workflow run counts once, with its latest attempt's conclusion. The frontier compares total runs and median duration across workflows with timing data. The chart and table show how many runs contributed a duration.

## Weekly refresh

The **Refresh CI metrics** GitHub Actions workflow starts every Monday at 9:17 a.m. New York time and can also be run from the Actions tab. It collects the same 30-day window, rebuilds the snapshot, deploys the configured app using the `WASMER_TOKEN` Actions secret, and verifies the live data. The collector waits for the API quota to reset if the Actions token reaches its limit.

## Preview and deploy

Start the bundled app locally and open `http://localhost:8766`.

```sh
wasmer run --net --env PORT=8766 .
```

After a successful refresh, publish with a Wasmer account that has access to the `mcp-js-ci` app configured in `app.yaml`.

```sh
wasmer login
wasmer deploy --non-interactive --publish-package
```
