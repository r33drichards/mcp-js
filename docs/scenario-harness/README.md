# Declarative scenario harness: real JS on a real-sled cluster under simulation

Explainer for the #316 feature stack (PRs #312 -> #322 -> #336). Read the
diagrams in this directory first: stack-overview.svg (what talks to what),
scenario-lifecycle.svg (one scenario end to end), storage-ownership.svg
(who owns sled handles and how stale ones get fenced).

## The problem it solves

Before this stack, cluster behavior was tested with handwritten fault
injection: tests poked in-memory nodes directly and asserted on their
internals. That proves the mock behaves, not the system. This stack runs the
real thing — actual JavaScript executing on actual MCP-JS cluster nodes
backed by real sled databases, with network partitions, disk exhaustion, and
node crashes injected by a controller — and then checks meaningful
filesystem/database/cluster properties after recovery.

## One scenario, one runner, two oracles

A scenario is a serializable object (serde): seed, bounded topology (voters +
clients), a workload of timed RunJs operations (program -> write /data/... ->
snapshot -> publish CAS), timed faults (crash current leader, partition
groups, heal all), a recovery policy (stop workload, heal, restart crashed,
deadline), and explicit assertions. The same object drives three consumers:

1. Fixture tests: checked-in scenarios run deterministically and assert exact
   outcomes (known-answer regressions).
2. The fuzz track: libFuzzer generates structured scenarios; the modeled
   runner (in-memory nodes, the handwritten hooks we deliberately kept) is
   the fast oracle that explores topologies and fault schedules.
3. The real-I/O track (the `real-sled` feature): the identical scenario
   executes on Turmoil-simulated hosts whose `sled::Db` is the patched
   vendored sled with Turmoil's filesystem underneath. Only the controller
   may call Sim::crash/Sim::bounce; the observer and hosts exchange
   serialized RPC messages (ScenarioHost), never sled/engine handles.

The real-I/O track also supports a `concurrent_session_writes` workload with
two simulated clients targeting one session. The host waits for both requests
before starting either run. With `overlap_write_path`, each writer's
`fs.writeFile` pauses after acquiring its overlay lock. The runner releases
both calls once each is inside the write. This uses the same rendezvous as
request arrival and works with inline and chunked files. After both writes,
a separate barrier publishes the two snapshots in fixture order. The
`session_files_equal` assertion compares file values in both snapshots and
reads them again in the next JavaScript run. A null expectation checks that
the file is absent.

## Why the real track matters

It is the proof that the production code paths — Raft appends, label CAS,
snapshot publication, console/blob writes — survive actual storage faults:
ENOSPC reaches sled's log flush, EIO reaches its config write, a crashed
host's database is dropped and reopened exclusively by a new generation
whose fenced handles make pre-crash writers fail closed. The modeled track
can assert "the oracle says X"; the real track demonstrates "the shipped
code did X under a real fs fault".

## Snapshot recovery scope

The sled scenario proof covers a crash and restart with the blob owner's
durable storage retained. After the owner reopens that storage, a surviving
observer reads the pre-crash acknowledged snapshot bytes by content ID over
RPC. Each simulated owner has its own blob store. Permanent owner-storage
loss is outside this recovery guarantee. Raft replicates label pointers and
history. Production cluster deployments use the shared blob backend for the
snapshot bytes. [Validation record](../../experiments/sled-fs/VALIDATION.md) ·
[Production snapshot storage](../../site-docs/concepts/fs-snapshots.md#in-a-cluster)

## Failure artifacts: replay and minimize

Each call to `Scenario::run_and_dump` writes three replay files:

- `<dir>/scenario.json` contains the exact scenario and seed.
- `<dir>/result.json` contains `status`, `acked`, `unknown`, `failed`, and `final_heads`.
- `<dir>/events.json` contains the full `ScenarioEvent` log.

Replay a failing fixture with:

    cargo test --manifest-path experiments/sled-fs/Cargo.toml --locked \
        --features scenario --test scenario_js <test_name> -- --nocapture

To turn a minimized scenario into a regression: reduce faults/workload to the
smallest failing case (drop one fault at a time while the assertion still
fails, shrink the topology to the minimum voters that still reproduce, then
shrink the JS program), copy the scenario into a `#[test]` calling
`run_and_dump` with the same assertion, and commit it. A failure must replay
without fuzzing; the minimized case is the regression.

## Evidence

GitHub Actions records qualification per commit in the **Sled filesystem
proof** workflow. The validation record preserves the earlier measurements
and the hook-retirement audit. [Proof runs](https://github.com/r33drichards/mcp-js/actions/workflows/sled-fs-proof.yml) ·
[Validation record](../../experiments/sled-fs/VALIDATION.md)

