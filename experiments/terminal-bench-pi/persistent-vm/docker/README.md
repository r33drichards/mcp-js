# Selecting the Docker comparator

Pi 1.10.0 used `openai/gpt-6.2-sol` at medium reasoning on the same 75
Terminal-Bench 2.0 tasks and pinned x86-64 Docker images. Stock Pi had
its default tools. Every mcp-js run exposed only `run_js` to Pi.
A pass required all checks on the saved work, even if time expired.

| Configuration | Passes | Agent-hours | Calls |
| --- | ---: | ---: | ---: |
| Stock Pi | 62/75 | 3.22 | 953 |
| Original mcp-js | 58/75 | 4.15 | 725 |
| Improved mcp-js (D) | 61/75 | 7.33 | 1,090 |

The [historical comparison](docker.csv) includes check counts, budgets,
image digests and initial grades. Two verifier repairs raised the original
mcp-js score from 56 to 58. We replayed saved writes in fresh containers
after correcting a cross-filesystem rename on `path-tracing-reverse` and
restoring missing MNIST data on `pytorch-model-cli`. Neither replay used
additional model calls. We could verify recorded file sizes and behavior,
but lacked original file hashes.

## How we selected D

On the eight tasks where stock and original mcp-js disagreed, we ran
[three fresh attempts per variant and task](trials.csv). Changes accumulated.

| Variant | Change | Passes |
| --- | --- | ---: |
| A | Original adapter with the host working directory in Pi’s context | 15/24 |
| B | Set the SDK working directory to the task directory and added UTF-8 file helpers and examples | 13/24 |
| C | Asked Pi to check saved work against each requirement from a caller’s perspective | 14/24 |
| D | Asked for an early runnable version, showed time left after successful calls and allowed retries after 120 seconds of model silence | 16/24 |

We selected the most passes, breaking ties by lower total agent time,
then alphabetically. D received [one fresh attempt per task](validation.csv).
Its outcomes appear under `improved_docker` in the [main table](../results.csv).

D gained four passes and lost one relative to original mcp-js. Of the 67
tasks outside development, only `cancel-async-tasks` changed outcome, to
a pass. The eight reused tasks and the 67 historical agreements are both
selected groups. Single attempts, provider latency and shared host load
limit how much of the change can be attributed to the adapter.

## Data checks

Run `python3 check.py` here with the Python standard library. It checks
the task sets, selection, grades and timings against each other and the
[main results](../results.csv) and [timings](../timing.csv). It does not rerun the model or graders.

[Timing rows](timing.csv) use `historical` for original mcp-js, `A1` through
`D3` for development and `DV` for validation. Times in seconds include
model responses, retries and tool calls. Setup and grading are excluded.
Tool wait includes command execution and any outstanding call through the
deadline. Long turns count completed model turns over 300 seconds. The
first B attempt on `gpt2-codegolf` used timestamps to estimate agent time
after a log parsing error. Blank text-derived fields mean command text was
unavailable.
