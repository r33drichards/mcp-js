# Pi on Terminal-Bench 2.0 with mcp-js and unkernel

## MCP normal plus extended vs. stock Pi at normal limits

**Pi using only mcp-js in unkernel passed 51/75 tasks (68.0%) including
the extended reruns. Stock Pi passed 62/75 (82.7%) at normal limits.**
Stock Pi led by 11 tasks, or 14.7 percentage points.

| Measure | MCP normal + extended | Stock Pi normal |
| --- | ---: | ---: |
| Tasks where the original VM run finished within budget | 45/59 | 48/59 |
| Tasks where the original VM run hit its deadline | 6/16 | 14/16 |
| **All graded tasks** | **51/75 (68.0%)** | **62/75 (82.7%)** |
| Scored attempts | 91 | 75 |
| Total agent-hours | 27.15 | 3.22 |
| Tool calls | 1,640 | 953 |

The [combined results](combined.csv) count each task once. A pass on
either VM attempt earns credit. The VM passed 46 tasks at normal limits.
We gave the 16 tasks that reached their deadlines a fresh attempt with
three times their original agent budget. Six reruns passed, including
`largest-eigenval`, which had already passed. Stock Pi had one scored
attempt per task.

The **five additional passes** were `count-dataset-tokens`, `mailman`,
`pytorch-model-recovery`, `sqlite-with-gcov` and `train-fasttext`.
Stock Pi had passed all five. In total, both setups passed 49 tasks.
Stock Pi alone passed 13, the VM alone passed two, and neither passed 11.

The time and call totals include both VM attempts on all 16 rerun tasks.
Agent-hours sum model and tool time across scored attempts, excluding
setup and grading. Some attempts ran concurrently. The VM used 8.43×
the total agent time of stock Pi.

The [checkpoint comparison](extended.md) separates fresh attempts from
the effects of extra time. Three reruns failed at the original deadline
and passed by the end. Two already passed within the original limit.
The sixth passed at the end, but its earlier checkpoint could not be
scored. Six tasks still hit the longer deadline.

## Both setups at normal limits

The remaining comparisons use the original budgets. **Stock Pi passed
62/75 tasks (82.7%). Pi with mcp-js passed 46/75 (61.3%).** Stock Pi
finished sooner on 72 of the 75 paired tasks, including 42 of the 44
that both setups passed.

The largest difference came on tasks where the VM run reached its time
limit. Those tasks account for **13 of stock Pi's 16 net additional passes**.
On the other 59 tasks, the difference was 3 passes.

Both setups used Pi SDK 1.10.0, `openai/gpt-6.2-sol`, medium reasoning,
the same task instructions and the same per-task time limits. Stock Pi used
its default `read`, `bash`, `edit` and `write` tools through a Docker adapter
in x86-64 containers. The [tutorial setup](../../site-docs/tutorials/unkernel-docker-compose.md)
gave Pi just `run_js` in an Alpine AArch64 guest running in WebAssembly.

We scored **75 of the 89 tasks** in [Terminal-Bench 2.0](https://www.tbench.ai/).
Both setups skipped the same 14 tasks. Eight were security exclusions and
three were biology exclusions. Two needed unavailable game assets and one
required a video that could not be downloaded. The [task table](comparison.csv)
includes all 89 IDs. Each scored task contributes one attempt per setup.

These local scores reflect the complete setups. Differences in system
prompts, available packages, hardware, inputs and grading prevent us from
attributing the gap to MCP alone or treating the results as leaderboard scores.

### Where the results differed

| Task set | Stock Pi | Pi with mcp-js |
| --- | ---: | ---: |
| Pilot selected for VM compatibility | 16/17 (94.1%) | 17/17 (100.0%) |
| Remaining graded tasks | 46/58 (79.3%) | 29/58 (50.0%) |
| **All paired tasks** | **62/75 (82.7%)** | **46/75 (61.3%)** |

| Paired outcomes | Stock passed | Stock failed |
| --- | ---: | ---: |
| mcp-js passed | 44 | 2 |
| mcp-js failed | 18 | 11 |

The pilot favored mcp-js by one task. Stock Pi passed 17 more tasks in
the expansion, giving it an overall lead of **21.3 percentage points**.
Keeping the two original VM pilot failures would put mcp-js at **44/75
(58.7%)**. All 17 saved VM pilot submissions also passed separate x86-64
checks. See the
[grading notes](methods.md#why-there-are-two-vm-totals).

| Task timing | Stock Pi | Pi with mcp-js |
| --- | ---: | ---: |
| VM reached the task deadline | 14/16 | 1/16 |
| Both runs finished within budget | 48/59 | 45/59 |

Stock Pi reached no task deadlines. The VM run reached 16. A deadline
stops agent work, and the grader still checks the saved files.
`largest-eigenval` passed all 27 cases that way. Per-call limits were
separate. The server recorded 23 `run_js` timeouts across 1,019 calls.

### Examples from the same tasks

| Task | Stock Pi | Pi with mcp-js | What happened |
| --- | ---: | ---: | --- |
| `compile-compcert` | 489 s | 2,400 s | Stock passed. The VM had no working compiler after 40 minutes. |
| `build-cython-ext` | 387 s | 901 s | Stock passed all 11 checks. The VM package was unavailable for import at the deadline. |
| `financial-document-processor` | 54 s | 708 s | Both passed 7/7. The VM server spent 650 s executing nine calls. |
| `extract-elf` | 64 s | 158 s | The VM passed both checks. The stock output failed the value comparison. |
| `query-optimize` | 352 s | 647 s | Each passed 5/6 checks and exceeded the query size limit. |

The other task that only mcp-js passed was `cancel-async-tasks`. Stock
Pi's saved file passed repeated checks after its initial failure. We kept
the initial stock result. The [timing investigation](methods.md#invalid-launches-and-regrades)
explains why this particular difference is uncertain.

### How long the agent took

| Metric | Stock Pi | Pi with mcp-js |
| --- | ---: | ---: |
| Median elapsed time, all pairs | 77.68 s | 449.72 s |
| Median elapsed time, both passed | 61.11 s | 201.25 s |
| Median tool calls per task | 8 | 9 |
| Total tool calls | 953 | 1,019 |

The clock covers model and tool time. It excludes setup and grading.
On tasks both passed, stock Pi saved a median **111.01 seconds** per
task. The median ratio of VM time to stock time was **3.28×**.
Both statistics compare times within each pair. Removing the one shared
pass that hit a deadline leaves a median ratio of 3.25×.

For 33 expansion pairs with no resumes, we have timestamps for every
tool call on both sides. The median share of agent time spent inside
recorded calls was **60.0% for the VM server** and **10.5% for stock Pi's SDK
tools**. The two clocks cover different operations. One JavaScript call can
also do several shell or file operations. This breakdown points to time spent
executing work in the guest as a useful place to investigate. It cannot
separate emulation, filesystem, checkpoint and command costs.

### How sensitive is the comparison?

| Pairs retained | Stock Pi | Pi with mcp-js |
| --- | ---: | ---: |
| Exclude C4 and both QEMU tasks with different inputs | 59/72 | 45/72 |
| Exclude stock replacements and grader repairs | 57/68 | 40/68 |
| Exclude the stock run interrupted by a host restart | 61/74 | 46/74 |
| Exclude resumes on either side | 57/68 | 44/68 |
| Apply all of the above exclusions together | 51/60 | 38/60 |
| VM graded entirely inside the guest | 56/64 | 41/64 |
| VM submission graded in a separate CPU environment | 5/9 | 4/9 |
| VM submission graded in both environments | 1/2 | 1/2 |

All mcp-js agent work took place in the guest. The last three rows
distinguish where the checks ran **after** the agent stopped. The groups
differ in difficulty and software requirements. The 60 pairs above
include `count-dataset-tokens`, where a host memory incident overlapped
the VM deadline and Pi never resumed. Removing it too gives 50/59 for
stock and 38/59 for mcp-js.

Two stock runs had model errors and recovered within budget. Excluding
just those two pairs gives median times of 71.62 s for stock and 449.72 s
for mcp-js.

### By difficulty and task category

| Benchmark difficulty | Stock Pi | Pi with mcp-js |
| --- | ---: | ---: |
| Easy | 4/4 | 4/4 |
| Medium | 43/50 | 28/50 |
| Hard | 15/21 | 14/21 |

Medium tasks accounted for 15 of the 16 net additional passes. The largest
category in the table below, software engineering, differed by just one
pass. System administration differed by five, including both QEMU tasks
with different ISO images.

The table covers categories with at least five pairs. The checker prints
all categories. Small groups and single attempts make these counts descriptive.

| Category | Stock Pi | Pi with mcp-js |
| --- | ---: | ---: |
| Software engineering | 21/23 | 20/23 |
| System administration | 7/9 | 2/9 |
| Data science | 5/8 | 2/8 |
| Debugging | 5/5 | 4/5 |
| Scientific computing | 5/5 | 2/5 |

## Check the numbers

The [methods](methods.md) cover offline setup, interruptions, grader changes
and column definitions. [combined.csv](combined.csv) joins the 75 graded
pairs with the [16 reruns](extended.csv). Blank extended fields mean the
task had no rerun. [comparison.csv](comparison.csv) pairs the two original
setups. [results.csv](results.csv) gives the original VM measurements and
[pilot.csv](pilot.csv) includes the pilot's separate x86-64 checks.

Run these commands from the repository root with Python 3.9 or later.
They validate the CSVs and recompute the summaries offline.

```sh
python3 experiments/terminal-bench-pi/check.py
python3 experiments/terminal-bench-pi/compare.py
python3 experiments/terminal-bench-pi/check_extended.py
```
