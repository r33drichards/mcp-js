# How the comparison was run

## Tasks and scoring

We used the same 75 tasks from [Terminal-Bench 2.0](https://www.tbench.ai/)
as the [earlier study](https://github.com/r33drichards/mcp-js/blob/138db0d4aa19ed6c9273ac7d167b22a693f02d2e/experiments/terminal-bench-pi/methods.md).
Of the remaining 14, eight were security exclusions, three were biology
exclusions, two required unavailable game assets and one required a video
we could not download. We assigned no outcome to those tasks.

Each primary attempt started with a fresh Pi session and the task
instructions. Pi received no solutions, previous submissions or feedback
from the grader. The original agent budgets ranged from 600 to 12,000 s,
with 43 at 900 s. VM calls had a separate execution limit of 120 s on the
17 pilot tasks and 240 s on the other 58. The older extended run gave only
the 16 tasks that hit a deadline a fresh attempt at triple the task budget.
Six retries passed. One of those tasks had already passed.

Agent time sums elapsed time across attempts, including model responses,
retries and tool waits. It excludes guest preparation and grading. The
persistent run shared four CPUs and 16 GiB of memory across up to five
primary workers. Longer tasks generally started first. Some verification,
follow-ups and probes overlapped. Agent-hours can exceed elapsed time on
the host. These were successive experiments with varying load and provider
latency. We did not randomize their order.

A task passes if every check on the saved work passes, including when the
agent reaches the deadline. In the VM comparison, 64 tasks used guest
graders, nine used a separate x86-64 environment and two used both. Grading
started after the agent stopped. We kept the earlier port's 10× scaling of
simulated delays and timeouts in `cancel-async-tasks` and Linux memory
overcommit setting in `circuit-fibsqrt`. Offline dependencies, adapted
checks and different guest resources limit comparisons with other runs.

## What Pi could do

Pi SDK 1.10.0 used `openai/gpt-6.2-sol` at medium reasoning. Stock Pi used
the SDK's `read`, `bash`, `edit` and `write` tools in x86-64 Docker. In
the mcp-js configurations Pi had only `run_js`. We checked the active tool
list, model, call names, budgets and test totals against the run records.

The [Docker experiment](docker/README.md) held the starting x86-64 task
images fixed while changing the adapter. Variant D sets Pi's working
directory to the task directory, adds checked UTF-8 file helpers, asks for
an early runnable version and verification, reports remaining time and
guards against 120 s of model silence. We used D in the persistent VM run.

The [Compose tutorial](../../../site-docs/tutorials/unkernel-docker-compose.md)
uses a checkpointed guest. Our original VM run used the HTTP service,
restoring the guest for each call and saving it on success. The persistent
run used the following arrangement.

1. A per-task Docker worker restored a clean AArch64 Alpine Linux 3.24.4
   guest with the task inputs. Guests used 224 to 1,280 MiB, the tutorial's
   snapshot store, Wisp service and restricted Alpine mirror.
2. Pi called mcp-js `0.23.3-rc.3` over stdio. Each call ran in a fresh V8
   isolate. The only permitted upstream operation, `task.exec`, forwarded
   commands to `vm.exec` in that guest. Pi had no host or Docker tools.
3. The guest kept its files, processes and compiled code between calls.
   A failed call could leave changes in place. A crashed worker could lose
   work since the initial restore.

The runtime used the tutorial kernel and matching JavaScript at
[`0.3.0-261202-b033dc7`](https://github.com/pithings/unkernel/tree/b033dc7b5026b31c3eb8491ccb36559e5f2fc306)
with a local change to batch up to seven terminal frames per stream write.
See [paired measurements](probes/README.md#terminal-input). The snapshots
require a matching kernel. The [newer checkout](https://github.com/pithings/unkernel/tree/294f21348e98458a950cb2638f836e27114c7e22)
includes further JIT work outside this comparison.

## Grading exceptions

* **`large-scale-text-editing`** — The 768 MiB guest froze. Changing the
  requested RAM when restoring its snapshot left the stored size unchanged.
  We reconstructed the final Vim macro from the last confirmed write and
  readback in a new 1,280 MiB guest with the original input and same Vim
  version. It passed 5/5. The final disk state was unreadable. Removing
  this credit lowers the primary result from 51 to 50 passes.
* **`path-tracing`** — The first verifier filled the guest filesystem.
  We verified hashes of the saved source and reference image when moving
  them into a clean 1,280 MiB rendering guest. All five checks passed.
* **`fix-ocaml-gc`** — The provider stopped after 27 calls. The saved work
  passed 1/1 without a model restart.
* **`custom-memory-heap-crash`** — Host storage ran out while creating the
  verifier container. We streamed the pinned image through the same
  library filter into temporary memory-backed storage.

None of these steps gave Pi extra time. The [original Docker results](docker/README.md)
also include two verifier repairs, with the initial check counts retained.

## Data dictionary

Join the tables on `task`. Durations use seconds (`_s`) or milliseconds
(`_ms`). Boolean fields use 1 for true. Blank cells mean unavailable or
inapplicable measurements.

* [results.csv](results.csv) has one row per task. The profile, guest RAM,
  grader, check counts and unprefixed metrics describe `improved_vm`.
  `boot_ms` sums compile, read, decode and restore time outside the agent
  budget. `deadline` is the task cutoff. `provider_stop` marks a terminal
  provider error and `regraded` marks the two fresh-guest regrades.
  `old_vm` is the original single pass. `extended` is the retry result
  where available. `combined` credits either pass and `combined_s` charges
  both attempts. `stock` and `improved_docker` refer to the Docker controls.
  The original Docker adapter's data are in [docker.csv](docker/docker.csv).
* [timing.csv](timing.csv) has four rows per task. `server_s` sums the
  `timed_calls` with both server endpoints. `call_timeouts` counts execution
  timeouts. `tool_wait_s` includes all client waits through a result,
  error or deadline. `other_s` is remaining agent time. The older VM logs
  lack comparable client intervals. `long_turns` and `long_turn_s` cover
  completed model turns over 300 s, including retries and SDK time.
  `long_error_s` is the subset ending in error. `long_tail_s` counts
  non-tool deadline tails over 300 s without a completed turn.
* [events.csv](events.csv) partitions each persistent attempt, keyed by
  `task` and `arm` (`primary` or `extra`). Intervals start at agent time
  zero. `turn` ends with the recorded model stop reason, `dispatch` precedes
  a numbered `run_js` call and `tail` ends at exit or deadline. A call
  marked `open` runs through the deadline in place of a tail. In the results
  and follow-up tables, `tool_errors` counts failed tool calls and
  `model_errors` counts turns ending in error. A command with nonzero exit
  can still return a tool result.
* [followups.csv](followups.csv) pairs each selected retry with its
  persistent primary attempt. `old_pass` and `before_*` refer to that
  primary. Other timing and resource fields describe the retry. `bounded`
  caps each model request at 180 s even while streaming. `caps` records
  activations. `tiering` uses Node 24.24.0 with
  `--wasm-tiering-budget=220000000`. The remaining labels identify
  [memory or dependency changes](README.md#what-changed-on-selected-retries).

The [validation scripts](README.md#verify-the-published-results) recompute
summaries from these records. A full benchmark rerun would also need the
agent harness, local runtime changes, model access, task assets, matching
snapshots, pinned images and offline dependencies. This directory contains
measurements and small probe workloads. It excludes the benchmark inputs,
solutions and raw sessions.
