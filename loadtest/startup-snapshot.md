# Benchmark V8 startup snapshots

The experimental `startup-snapshot` Cargo feature embeds a Deno core snapshot
in the standalone server. It requires a native build with the same host and
target. Leave the feature off for cross-compilation and embedded SDK builds.

Each stateless execution still gets a disposable worker. The guest and
JavaScript policy hooks each start from a separate copy of the built-in
JavaScript state. Rust operations, permissions, hardening, operator scripts
and user code are applied at runtime. The stateful guest still creates and
restores its own saved heaps. No data migration is required.

## Compare two builds

Run from the repository root with k6 and jq available. These commands keep
both binaries so the second build cannot overwrite the control. To compare
against a specific base revision, run the first build in that checkout.

```bash
set -e
bench="$(mktemp -d)"
export LOADTEST_RAW=0 LOADTEST_SERVICE_POLICY=0 MCP_V8_MAX_CONCURRENT_EXECUTIONS=4
cargo build --locked --release -p server --bin server
cp "${CARGO_TARGET_DIR:-target}/release/server" "$bench/control"
cargo build --locked --release -p server --bin server --features startup-snapshot
cp "${CARGO_TARGET_DIR:-target}/release/server" "$bench/snapshot"

for topology in single cluster; do
  for variant in control snapshot snapshot control; do
    dir="$(mktemp -d "$bench/$topology-$variant.XXXXXX")"
    LOADTEST_RESULTS_DIR="$dir" LOADTEST_SERVER_BIN="$bench/$variant" \
      loadtest/run-local.sh "$topology" stateless 100 60s
  done
done
echo "Reports are in $bench"
```

Run one test at a time on an otherwise idle host. Compare successful
executions per second, p95 duration and dropped arrivals in each pair of
reports. Dropped arrivals do not count toward the success rate. Repeat with
the same binary on both sides to estimate normal variation.

Exercise per-isolate bindings, policy hooks, heap limits and saved heaps
with the feature enabled.

```bash
cargo test --locked --release -p server --features startup-snapshot \
  --lib --test pre_run_scripts --test hooks_e2e --test heap_limit -- --test-threads=1
```
