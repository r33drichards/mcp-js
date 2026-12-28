# How we compared the two Pi setups

The question was how well Pi works when its only tool is mcp-js connected
to an unkernel guest. We compared that setup with Pi's default tools on
the same Terminal-Bench 2.0 tasks. This is an end-to-end comparison.
The operating system, architecture, system prompt, package availability
and execution costs changed along with the tools.

## What stayed the same

- Both runs used Pi SDK 1.10.0, `openai/gpt-6.2-sol` and medium reasoning.
  They received the benchmark task instructions without solutions, submissions
  from the other setup or verifier feedback.
- Each setup contributed one scored attempt per covered task. The first 17
  tasks were chosen for VM compatibility. We retained both pilot runs and
  extended the comparison to the other 58 graded tasks.
- Agent time includes model and tool latency. Setup and grading have separate
  clocks. Each side used the task's agent budget, ranging from 600 to
  12,000 seconds. For 43 tasks the budget was 900 seconds.
- A task earns one pass if all its checks pass. A deadline stops agent work
  and the grader evaluates the saved work. This rule allowed one VM task to
  pass after reaching its deadline. Tests within a task have no separate
  weight in the score.

## Pi with mcp-js

We used the [Docker Compose tutorial](../../site-docs/tutorials/unkernel-docker-compose.md)
at [`3224036`](https://github.com/r33drichards/mcp-js/commit/3224036cbecb8e9fd001532b1253a228cc496d42).
The server image was `mcp-js:0.23.3-rc.3`, with unkernel
`0.3.0-261202-b033dc7` running Alpine Linux on AArch64 in WebAssembly.

Pi's built-in tools were disabled. A guest-specific system prompt explained
how to run commands and change files by sending JavaScript to `run_js`.
The VM prompt also described staged files and missing tools for some tasks.
The adapter fetched images emitted by that call automatically. The model
had no independent artifact retrieval tool.

Each task used a separate guest filesystem. Successful calls saved a
checkpoint. Seven tasks resumed after interruptions, with time already spent
charged against the original budget. Some needed earlier actions replayed.
One additional task, `count-dataset-tokens`, reached its deadline during a
host memory incident. Its agent never resumed.

The per-call execution limit was 120 seconds for the pilot and 240 seconds
for the expansion. Pi issued 1,019 calls and the server recorded 23 tool
timeouts. An interrupted request can leave a call without a server interval.

Pi did all its work in the guest. After Pi stopped, 64 tasks were graded
inside the VM, nine in a separate CPU environment and two with a combination
of both. The [VM ledger](results.csv) identifies each grader. Guest memory
ranged from 224 to 1,280 MiB. Some checks needed extra time or memory,
or dependencies available only outside the VM. For example, we rechecked
`path-tracing` with 1,280 MiB after the first grader stopped during image
comparison. For `query-optimize`, a CPU grader completed the checks after
the guest grader ran out of time.

### Why there are two VM totals

The pilot initially passed 15/17 in the VM. Two saved submissions passed
after adjustments made during grading.

- For `cancel-async-tasks`, the grader multiplied simulated work durations,
  interrupt delays, minimum elapsed times and process timeouts by 10.
  Event counts stayed fixed.
- For `circuit-fibsqrt`, the grader enabled Linux memory overcommit.

These regrades raised the overall result from 44/75 to 46/75. Both totals
include other environment adaptations. Independently, all 17 saved pilot
submissions passed when copied into fresh x86-64 task environments with
the original Python test assertions. Those checks involved no new model calls.

## Pi with default tools

The baseline used the SDK's standard `read`, `bash`, `edit` and `write`
tools. A Docker adapter handled file and shell operations. Before each trial
the harness compared the active tools, their definitions and the system
prompt with a default SDK session. The agent had no extensions, project
instructions from the host or MCP tools. This measures Pi's default toolset
through an SDK harness. A direct CLI run may behave differently.

Each agent worked in an isolated x86-64 container without outbound network
access. The pilot used one CPU and 2 GiB of memory. The expansion used one
CPU and each task's declared memory limit. The runner imported task
filesystems and restored their working directories and relevant environment
variables. The image digests in [comparison.csv](comparison.csv) identify
the starting images, before local adaptations.

The verifier ran inside the stock task container after the agent stopped.
It used benchmark tests with offline dependency setup. The pilot used
pytest 8.4.1. Its Python versions are in [pilot.csv](pilot.csv). Most expansion
checks used Python 3.13.18, with task-specific interpreters for packages
and environments that required them.

One stock task, `train-fasttext`, was running during a host restart. Its
container retained the working files, but the active processes stopped.
Pi resumed with the original instruction and its own recorded tool history.
We charged 926.49 seconds from launch to the recorded container exit,
including time with no tool events. This left 2,673.51 seconds of the
original 3,600. The final tool call before the restart lacks an end event.

### Offline setup and differences that matter

- Both runs staged dependencies, data and source archives. The stock runner
  used local package indexes, cached models, source mirrors and preinstalled
  dependencies for selected tasks. For example, Git and Vim were staged for
  two pilot tasks. A staged dependency can spare the agent setup work.
  Missing packages or live services can also make a task harder.
- The VM used a smaller C4 sample for `reshard-c4-data` and standard Alpine
  ISOs for the two QEMU tasks. The stock images supplied the original C4
  sample and extended ISOs. The VM used 80 development shards and 335
  held-out shards for C4. Both QEMU tasks used Alpine 3.19.0 and the
  requested kernel.
- The stock runner replaced the large GPU package layers in `hf-model-inference`,
  `pytorch-model-recovery`, `mteb-leaderboard` and `mteb-retrieve` with CPU
  installations. Other PyTorch workloads also used CPU wheels. The benchmark
  ran on a shared CPU host, at different times, with some parallel trials.
- For `mteb-retrieve`, the VM had the requested model revision, tokenizer
  and NumPy, but lacked Torch, Transformers and MTEB. For `tune-mjcf`,
  MuJoCo was available only to the VM submission's CPU grader.
- The live leaderboard was unavailable to the agents. The stock grader
  had an offline test archive for `filter-js-from-html` that the VM run lacked.
  Package versions, accessible files and dependency setup can differ even
  for tasks with the same instructions.

### Invalid launches and regrades

Three pilot launches lost their containers after grader setup errors.
One lacked a fixture (`cancel-async-tasks`) and two lacked a working test
interpreter (`polyglot-c-py` and `regex-log`). Each replacement started
from scratch with no feedback, and only the replacement counts. Excluding
those pairs gives 14/14 for both setups on x86-64.

The only pilot difference on x86-64 was `cancel-async-tasks`. Stock Pi
passed five of six checks initially, then all six when the same file was
regraded with Python 3.13.18. In three further fresh containers per saved
file, both submissions passed every check with the original timings.
The first valid scores stay in the table. These rechecks leave the cause
of the initial failure uncertain.

The expansion retained the working containers for grader repairs. We
regraded the same stock submissions for the following tasks.

| Task | Grader repair |
| --- | --- |
| `git-multibranch` | Supplied missing offline packages requested by the verifier. |
| `pypi-server` | Used a virtual environment so the verifier could install a package from the submitted server. |
| `mteb-leaderboard` | Switched the grader to its Python 3.13 interpreter because the image's Python 3.10 lacked a required interpreter option. |
| `reshard-c4-data` | Supplied the full held-out C4 file from the benchmark URL locally after the offline verifier could not reach the dataset host. |

For C4, the stock verifier read the 318,185,592-byte compressed JSON file
through the local JSON loader. The original code still split the records,
generated input files, ran the submitted scripts and checked sizes and hashes.
The file's SHA-256 was
`807a548efbb10153c9eff0df5733a97a1b51ab1743242530de1b02a8ea17ace7`.

## Reading the data

[comparison.csv](comparison.csv) is the side-by-side ledger. It lists the
same 89 task IDs as [results.csv](results.csv). The [pilot ledger](pilot.csv)
also records initial VM grades and the separate x86-64 regrades. The tables
contain measurements. Rerunning the agents requires the environments, the
adapters and model access.

- `phase` marks the selected pilot or the expansion. Difficulty and category
  come from task metadata. Blank measurements in both setups mark unscored
  rows. The two result columns use the same exclusion and blocked reasons.
- The two `*_tests_passed` fields count individual pytest cases. The number
  collected, `tests_total`, matched across setups. We checked the stock
  results against pytest's final summaries because the JSON reporter
  groups some parameterized cases. Only the all-pass result affects the score.
- `mcp_s` and `stock_s` measure elapsed agent time in seconds. `budget_s`
  is the limit. A few seconds of shutdown overhead can appear after timeout.
  Binary flags use 1 for yes and 0 for no. The `*_resumed` fields identify
  trials continued after an interruption.
- Call counts include attempted tool calls. One JavaScript call can perform
  multiple shell or file operations. Comparing call counts alone can obscure
  differences in how the agent batches work.
- `stock_error_turns` counts model turns that reported errors. Agent time
  includes retries. `stock_provider_stop` flags a run that ended on a provider
  error. `stock_replacement` identifies an invalid pilot launch replaced by
  a new agent run. `stock_grader_repeat` flags a repeated expansion check
  on the same submission to fix a grader issue. It excludes the separate
  pilot timing investigation.
- `mcp_server_s` measures recorded server execution intervals for Pi's
  `run_js` calls. `stock_tool_s` measures intervals between the SDK's tool
  start and finish events. The pilot stock runs did not record those times.
  Overlapping intervals count once. The two `*_timed_calls` fields give
  the number with complete intervals. Intervals missing either timestamp
  are omitted, so partial totals understate tool time.
- The timing breakdown uses only expansion pairs with all calls timed on
  both sides and no resume on either side. We divide each task's measured
  tool time by its elapsed agent time and report the median of these ratios.
  Server execution excludes client and transport work outside that interval.
  SDK events include the adapter. The remaining wall time includes model
  latency and other overhead.
