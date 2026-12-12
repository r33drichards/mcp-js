# Pi on Terminal-Bench 2.0 with mcp-js and unkernel

Pi passed **46 of 75 graded tasks (61.3%)** using only `run_js`. This experiment
covered 75 of the 89 tasks in [Terminal-Bench 2.0](https://www.tbench.ai/).
The other 14 have no score. Changes to the environment, inputs and grading
limit how well this local result compares with leaderboard scores.

| Which tasks | Passed | Graded | Pass rate |
| --- | ---: | ---: | ---: |
| Pilot selected for VM compatibility | 17 | 17 | 100% |
| Remaining tasks with grades | 29 | 58 | 50.0% |
| Combined | 46 | 75 | 61.3% |

The pilot originally passed **15/17** in the VM. Regrading the same saved
files with two changes added two passes. Keeping the initial pilot grades
gives **44/75 (58.7%)**. Both totals include the other changes described
under [What was graded](#what-was-graded).

- For `cancel-async-tasks`, the grader scaled simulated work durations, interrupt
  delays, minimum elapsed times and process timeouts by 10. Event counts stayed fixed.
- For `circuit-fibsqrt`, the grader enabled Linux memory overcommit in the guest.

## Comparison with Pi's default tools

**Stock Pi was faster on 15 of 17 tasks.** The one apparent difference in
accuracy disappeared on repeat grading. The pilot was selected for VM
compatibility, and the other 58 graded tasks have no stock baseline.
This comparison cannot estimate the accuracy gap across all 75 tasks.

| Agent setup on the same 17 tasks | Passed on x86-64 | Median agent time |
| --- | ---: | ---: |
| Pi with only mcp-js in unkernel | 17/17 | 61.19 s |
| Pi with default tools in Docker | 16/17 | 51.59 s |

The x86-64 column compares the original VM submissions, regraded on x86-64,
with fresh stock Pi attempts. Each setup contributed one scored attempt per
task. The table retains the first valid x86-64 grade on each side.

The only different result was `cancel-async-tasks`. Stock Pi passed 5/6
checks initially, then 6/6 when the saved file was regraded with the MCP
grader's Python version. In three further runs per saved file, both passed
all six checks every time in fresh x86-64 containers using Python 3.13.18
and the original timings. These rechecks do not establish which factor
caused the first failure.

### How closely does this match stock Pi?

The baseline used Pi SDK 1.10.0's standard `read`, `bash`, `edit` and `write`
tools. Before each run the harness checked the active tools, definitions
and system prompt against a default SDK session. A Docker adapter handled
file and shell operations, so this measures the default toolset with
an isolation layer. No MCP tools or previous solutions were available.

Both sides used the same model, reasoning level, task instructions and
total time budgets. Stock Pi worked in offline x86-64 containers with one
CPU and 2 GiB of memory, using the task images listed in [pilot.csv](pilot.csv).
The runner imported flattened filesystems and staged Vim or Git where needed.
The MCP side used the Alpine guest and a prompt explaining its interface.
These differences prevent isolating the effect of the tools alone.

Both x86-64 graders used each task's original Python test assertions with
pytest 8.4.1 and offline dependencies. The MCP regrade applied the saved
submission to a fresh task environment with Python 3.13.18. The stock grader
ran in the task container after Pi exited. Its Python version varied by task
and is recorded in the CSV. Times measure agent wall time in the original
working environment, including model and tool latency. The two runs took place
at different times and some tasks ran concurrently.

Three stock trials needed a fresh session because the harness discarded
the original containers after grader setup errors. One lacked a test
fixture (`cancel-async-tasks`) and two lacked a working grader interpreter
(`polyglot-c-py` and `regex-log`). Each replacement started from scratch with
no feedback. The `stock_replacement` column flags these rows.
Excluding those three pairs gives **14/14 for both setups**.

Two stock runs encountered provider errors and recovered within their
budgets. The timings include those retries. Excluding both affected pairs
leaves median times of 44.17 s for stock Pi and 61.19 s for mcp-js.
The `stock_error_turns` field counts model responses marked as errors.

## How Pi ran

This run used the [Docker Compose tutorial](../../site-docs/tutorials/unkernel-docker-compose.md)
at [`3224036`](https://github.com/r33drichards/mcp-js/commit/3224036cbecb8e9fd001532b1253a228cc496d42).
The server image was `mcp-js:0.23.3-rc.3`, with unkernel
`0.3.0-261202-b033dc7` running an Alpine Linux AArch64 guest in WebAssembly.

- Pi SDK 1.10.0 used `openai/gpt-6.2-sol` with medium reasoning. The harness
  disabled Pi's built-in tools and supplied a guest-specific system prompt.
  Pi ran commands and manipulated files through JavaScript in `run_js`.
  The adapter automatically retrieved images emitted by that call.
- Every task had a separate guest filesystem. Successful calls saved a
  checkpoint. Seven tasks resumed after interruptions, with elapsed time
  charged against the original budget. Some required replaying earlier actions.
- The task's agent budget covered model and tool time. Setup and grading
  were separate. Budgets ranged from 600 to 12,000 seconds, with 900 seconds
  for 43 tasks. Individual `run_js` calls had a 120-second execution limit
  in the pilot and 240 seconds thereafter.
- Pi issued 1,019 calls. The harness recorded 23 tool timeouts.
  **16 tasks reached their agent deadline**. Grading the saved files gave
  1/16 passes there and 45/59 among the other tasks.

## What was graded

Pi worked inside unkernel for all 75 tasks. The grader ran after the agent
stopped. Each task contributed one pass if all its checks passed.

| Where the checks ran | Passed | Graded |
| --- | ---: | ---: |
| Guest only | 41 | 64 |
| Separate CPU environment only | 4 | 9 |
| Both | 1 | 2 |

The [task ledger](results.csv) identifies the grader for each task. CPU
checks covered dependencies or workloads that the VM could not handle.
Some graders also needed more time or memory. Guest memory ranged from
224 to 1,280 MiB. The harness staged packages, data and source archives
offline, with some version differences. Some dependencies and external
services remained unavailable, so a failed task can reflect the environment.

Input changes included a smaller C4 sample for `reshard-c4-data` and the
standard Alpine ISO in place of the extended edition for both QEMU tasks.
The 14 unscored rows cover eight security and three biology exclusions,
two tasks requiring unavailable game assets and one failed video download.

In `results.csv`, `agent_s` records elapsed agent time and `budget_s` records
the task limit. A timeout can include a few seconds of shutdown overhead.
The `timed_out` and `resumed` flags use 1 for yes and 0 for no. Calls count
attempts, including interrupted requests. Blank measurements indicate
unscored tasks.

## Check the numbers

From the repository root, run the following with Python 3.9 or later.
It validates the task IDs, scores, time budgets and pairings and prints
the totals from both CSVs. It needs no network access or model credentials.

```sh
python3 experiments/terminal-bench-pi/check.py
```

The CSVs contain measurements only. Repeating the agent runs would also
require the task environments, adapters and model access.
