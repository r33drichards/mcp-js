# Validate builds and filesystem performance

Use source and runtime validation separately: a cached executable is not a cached
test verdict, and a benchmark improvement is not a compatibility guarantee.

## Run integration tests on a pull request

GitHub runs each matching suite automatically when you open, reopen or
push commits to a PR targeting `main`. GitHub checks the PR diff against
each suite's path filters. Pushes to `main` use the same filters.

| On-demand label | Suite | Changes that trigger a run | Schedule (UTC) |
| --- | --- | --- | --- |
| `integration-docker` | Docker Compose | Source Dockerfile, default Compose file, fetch configuration, policies, Compose test script or workflow | Daily at 06:00 |
| `integration-nixos` | Five NixOS VMs covering clustering, load balancing, fetch and filesystem policies, and isomorphic-git | Server, selected VM tests, shared test policies, Nix configuration or workflow dependencies | Mondays at 06:17 |
| `integration-sqlite` | SQLite, sled, blob storage and heap restore | Server source, metadata store, selected storage tests, Cargo files, CI helpers or workflow | None |
| `integration-dynamodb` | DynamoDB via LocalStack and sled | Metadata store, selected storage and configuration files, metadata tests, Cargo files or workflow | None |

On a PR from a branch in this repository, add **`integration-tests`** to
run all four suites regardless of the changed paths. Add an individual
label to run just that suite. Each label addition tests the current PR
merge commit once. Remove and reapply the label to request another run.
You can also choose **Run workflow** for an individual suite and branch
in GitHub Actions.

## Test Skills with Pi and Codex

**Skills agent E2E** runs both deterministic harnesses when a PR changes
the Skills implementation, MCP or storage code, server configuration,
Skills tests or examples, or the build and workflow files listed in the
[path filters](https://github.com/r33drichards/mcp-js/blob/main/.github/workflows/skills-agent-e2e.yml).
Opening, reopening or updating a matching PR starts the checks automatically.
No label or model account is needed. Pi uses its mock provider and Codex
uses a local mock Responses endpoint. Both drive the real clients, MCP
server and temporary storage.

For a manual run, choose **Actions → Skills agent E2E → Run workflow** and
select `both`, `pi` or `codex`. To add live **read** tests, configure the
`OPENAI_API_KEY` Actions secret and check **live** on a trusted revision.
Only that manual step receives the key. Live runs incur API charges.
Writes always use scripted turns.

To reproduce the checks locally, start in the repository root with Rust,
Node.js 24 and npm installed. On Linux, run

```sh
cargo build --locked -p server --bin server
bash tests/skills-agents/setup-pi.sh
cli_dir="$(mktemp -d)"
npm install --prefix "$cli_dir" --ignore-scripts @openai/codex@0.177.4
export PATH="$cli_dir/node_modules/.bin:$PATH"
node tests/skills-agents/run.mjs --harness both
```

For Codex alone, skip Pi setup and pass `--harness codex`. For scripted Pi
alone, skip the CLI installation and pass `--harness pi`. Pi setup pins
[Pi's native Skills implementation](https://github.com/r33drichards/pi/pull/13)
in `pi-checkout/`. If that path is in use, export `PI_CHECKOUT` pointing
to a new directory before setup and keep it set for the tests.

For a live local run, sign in with `codex login` or set `CODEX_API_KEY`,
then run `node tests/skills-agents/run.mjs --harness both --live`.
The Pi harness uses the Codex CLI to choose actions from Pi's tools.
Pi handles MCP discovery, consent and file access. The direct Codex
test uses its own MCP resource tools.

The default run with both clients has five checks.

- Each client discovers a skill, reads `SKILL.md` and a supporting file
  over stdio, then produces a dispatch label. The scripted tests use fixed
  route codes. Live reads use a fresh random code.
- Each client calls `register_skill` and feeds the returned revision into
  `edit_skill`. It updates the instructions and adds a route file, then
  edits just the route file. A write using the original revision must fail.
  A fresh client restarts the server with editing disabled, checks both file
  digests and uses the revised route. Each test gets a separate store.
- Pi also declines a skill. The trace must contain no `resources/read`
  requests after that denial.

## Reuse Crane compilation artifacts

The [Crane comparison pipeline](https://github.com/r33drichards/mcp-js/blob/main/nix/benchmarks/README-crane.md)
builds test executables and records Cargo's target inventory. Its external runner
executes every installed test target and the real rustdoc invocation on each run,
even when Nix restores the compilation outputs from cache.

The comparison checks exact warm reuse and source-only invalidation. It records
artifact sizes, timings, feature selection, target coverage, and runtime results.
Historical test totals are a comparison baseline, not a reason to skip new tests;
when adding/removing a target, update
`scripts/ci/expected-nix-comparison-tests.json` to match Cargo metadata.

```bash
python3 scripts/ci/compare-nix-builds.py --implementation crane \
  --results /tmp/mcp-build-comparison
```

Run in the configured Nix environment with enough disk for V8-linked artifacts.
The script writes phase logs and comparison JSON to the results directory.
Avoid publishing speedup percentages without comparable cold/warm measurements.

## Exercise scheduler and consensus contracts

```bash
cargo test --locked --manifest-path server/cluster-tests/Cargo.toml
cargo test --locked --manifest-path scheduler-core/Cargo.toml
cargo test --locked --manifest-path scheduler-runner/Cargo.toml
```

The [model replay instructions](https://github.com/r33drichards/mcp-js/blob/main/specs/runner/README.md)
cover the checksum-pinned TLC tool, generated traces, and disposable source
mutations. Keep expected counterexamples distinct from unexpected safety
failures. Local TCP integration, bounded model exploration, and real-storage
restart tests cover different boundaries; none alone proves arbitrary
network/storage fault behavior or exactly-once external effects.

## Request a load test on a pull request

Add the **`load-test`** label to a PR from this repository targeting
`main`. The **PR integration tests** workflow benchmarks the current
merge commit on one node and a three-node cluster, with and without
heap saves. GitHub Actions posts the results and a link to the workflow
run in the PR conversation.

To test a later commit, remove and reapply `load-test`. Each addition
requests one run and refreshes the same comment. Pushing to the PR or
adding `integration-tests` leaves this benchmark alone. Pushes to `main`
still run it automatically. To choose different rates or durations,
use **Actions → Load Test → Run workflow**.

## Measure the cost of an optional service policy

Run the same release binary twice with k6 and jq installed. Each invocation
starts a fresh server and data directory. The second adds the loopback
service policy, keeping the same guest grants and 50 ms status polling.

```bash
export LOADTEST_RESULTS_DIR="$(mktemp -d)"
export LOADTEST_RAW=0
LOADTEST_SERVICE_POLICY=0 loadtest/run-local.sh single stateless 100 60s
LOADTEST_SERVICE_POLICY=1 loadtest/run-local.sh single stateless 100 60s
cat "$LOADTEST_RESULTS_DIR/benchmark-report.md"
```

The report marks the second row with `-service-policy`. Compare completed
iterations per second, success rate, p95 duration and dropped iterations.
Dropped arrivals never started and are excluded from the success rate.
Use `cluster` for three nodes or `stateful` to include heap saves.
Set `LOADTEST_SERVER_BIN` to select a previously built server.

## Reproduce the filesystem workload

The [filesystem grep benchmark](https://github.com/r33drichards/mcp-js/blob/main/loadtest/fs-grep.md)
compares local and S3-backed snapshot scans, with cold/warm passes, corpus
revisions, count checks, and distinct request-to-completion versus guest scan
timings. A local S3 emulator can check correctness; an intended production endpoint
is needed for representative storage latency.

```bash
node loadtest/fs-grep.mjs --s3-bucket YOUR_BENCHMARK_BUCKET \
  --mdn-files 100 --wiki-shards 1 --wiki-articles 1000
```

This command uses credentials and writes to the named bucket. Use a dedicated
benchmark bucket and follow the benchmark's cleanup/retention instructions.
The full workload downloads large corpora and leaves S3 snapshot objects.

The opt-in `.auto/` research setup pins/prepares corpora, checks expected counts,
records a baseline before candidates, and runs filesystem regressions. Read
[the measurement contract](https://github.com/r33drichards/mcp-js/blob/main/.auto/prompt.md)
and [references](https://github.com/r33drichards/mcp-js/blob/main/.auto/references.md)
before running `.auto/measure.sh`. Keep workloads, timing boundaries, and
correctness oracles unchanged while comparing candidates. The experiment cap is
33 measurements; retain verified results and regressions rather than assuming a
candidate is faster. This is developer tooling, not a runtime scheduler feature.

## Source

- [Comparison driver](https://github.com/r33drichards/mcp-js/blob/main/scripts/ci/compare-nix-builds.py)
- [Filesystem prefetch](https://github.com/r33drichards/mcp-js/blob/main/server/src/engine/fs_store.rs)
- [Research checks](https://github.com/r33drichards/mcp-js/blob/main/.auto/checks.sh)
