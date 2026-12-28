# Did longer deadlines help the 16 VM timeouts?

**Pi with mcp-js and unkernel passed 6/16 with triple the agent budget.
Three tasks went from failing to passing after the original deadline
within the same attempt.** In the [original comparison](README.md),
the VM passed 1/16 and stock Pi passed 14/16 on these tasks.

We gave Pi both a fresh attempt and extra time. To see what changed
during the extra time, we compared the work saved by the original deadline
with the final submission from the same attempt.

- **Three late passes.** `pytorch-model-recovery` went from 1/5 to 5/5
  checks. `sqlite-with-gcov` gained the missing coverage check.
  `train-fasttext` had 61.60% accuracy at 60 minutes, below the 62%
  threshold. It passed both checks at the end.
- **Two passes within the original time.** `count-dataset-tokens`
  finished in 13 minutes 27 seconds, inside its 15-minute budget.
  Its first attempt had been affected by host memory pressure.
  `largest-eigenval` passed both times.
- **One pass with an unknown early result.** `mailman` passed at
  44 minutes 21 seconds. Its 30-minute checkpoint could not be graded.

Across the 15 attempts with both grades, the result went from **2/15 at
the original limit to 5/15 at the end**. Ten failed at both points. No
passing submission went on to fail.

Across the [75 graded tasks](combined.csv), counting a pass on either
VM attempt raises the score from 46/75 to **51/75**. Stock Pi passed
**62/75** at normal limits. All five additional VM passes were tasks
stock Pi had already passed. The gap narrowed from 16 tasks to 11.

## What passed on each task?

The four score columns show tests passed out of tests collected. Bold
marks a final rerun that passed the whole task. Times are rounded to
the nearest second. The last six rows reached their extended deadlines.

| Task | Stock | Original VM | Rerun at 1× | Rerun final | 1× → 3× limits (min) | Agent (min:sec) |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| `pytorch-model-recovery` | 5/5 | 1/5 | 1/5 | **5/5** | 15 → 45 | 20:59 |
| `sqlite-with-gcov` | 3/3 | 2/3 | 2/3 | **3/3** | 15 → 45 | 35:43 |
| `train-fasttext` | 2/2 | 1/2 | 1/2 | **2/2** | 60 → 180 | 82:36 |
| `count-dataset-tokens` | 1/1 | 0/1 | 1/1 | **1/1** | 15 → 45 | 13:27 |
| `largest-eigenval` | 27/27 | 27/27 | 27/27 | **27/27** | 15 → 45 | 8:19 |
| `mailman` | 3/3 | 2/3 | Unscored | **3/3** | 30 → 90 | 44:21 |
| `adaptive-rejection-sampler` | 9/9 | 3/9 | 7/9 | 7/9 | 15 → 45 | 7:27 |
| `large-scale-text-editing` | 5/5 | 4/5 | 2/5 | 3/5 | 20 → 60 | 29:43 |
| `mcmc-sampling-stan` | 6/6 | 2/6 | 2/6 | 2/6 | 30 → 90 | 53:12 |
| `sanitize-git-repo` | 2/3 | 1/3 | 1/3 | 2/3 | 15 → 45 | 31:00 |
| `build-cython-ext` | 11/11 | 2/11 | 2/11 | 2/11 | 15 → 45 | 45:00 |
| `caffe-cifar-10` | 3/6 | 1/6 | 1/6 | 1/6 | 20 → 60 | 60:00 |
| `compile-compcert` | 3/3 | 0/3 | 0/3 | 0/3 | 40 → 120 | 120:00 |
| `qemu-alpine-ssh` | 1/1 | 0/1 | 0/1 | 0/1 | 15 → 45 | 45:00 |
| `qemu-startup` | 1/1 | 0/1 | 0/1 | 0/1 | 15 → 45 | 45:00 |
| `rstan-to-pystan` | 6/6 | 1/6 | 1/6 | 1/6 | 30 → 90 | 90:00 |

## Where the time went

The reruns used **12.20 agent-hours** in total, including **6.38 hours**
past the old limits. These are elapsed times summed across attempts.
Some ran concurrently. The six attempts that hit their new limits used
**4.50 of those extra hours (70.6%)**. All six failed, and each passed
the same number of tests at both checkpoints. The three confirmed late
passes used 49.3 extra minutes combined.

Pi attempted 621 `run_js` calls. The server reported 15 individual call
timeouts. Tests could also impose their own limits.
For example, Pi finished `adaptive-rejection-sampler` in under eight
minutes, but two checks hit subprocess limits of 30 and 60 seconds.
On `large-scale-text-editing`, one check ran into a 600-second limit
and the macro format check also failed.

After 45 minutes the `build-cython-ext` grader still could not import the
required modules. On `mcmc-sampling-stan` the RStan installation check
still failed. Investigating those installation failures and the cost of
running checks inside the VM could help identify which tasks would benefit
from a different environment.

## How we measured late passes

We selected exactly the 16 rows with `mcp_timeout=1` in
[comparison.csv](comparison.csv). Stock Pi's grades come from the original
comparison. Each VM rerun started fresh with the task instructions, without
prior submissions or test feedback. We used Pi SDK 1.10.0, `openai/gpt-6.2-sol`,
medium reasoning and just `run_js` in the tutorial's Alpine AArch64 guest.
The VM profile, RAM and 240-second limit per call stayed the same. Each
task's agent budget tripled. For example, PyTorch model recovery went
from 15 minutes to 45. The clock covered model and tool time and excluded
setup and grading.

For each rerun that crossed its original limit, we saved the guest state
from the last completed call at or before that limit. A call still running
at the cutoff could contribute only to the final grade. We waited until
the agent finished before checking the earlier state. When the agent
finished within its old limit, we used the same submission for both grades.
All checks ran in the guest with the [original VM adaptations](methods.md).
A task passed only if every test passed.

This comparison tracks what changed within one attempt. It does not give
the exact moment a task first passed. A fresh attempt can also differ
from the original in its approach, timing, or environment. The sample was
selected for hitting a deadline, so it tells us little about how longer
budgets would affect other tasks.

### Run conditions and interruptions

- Each worker used a disk-backed directory for recoverable checkpoints.
  Shared host load and concurrency varied. We reduced concurrency
  from three workers to two, then ran the remaining work serially.
- During `compile-compcert` and `rstan-to-pystan`, host memory pressure
  stopped the VM service. We reconnected the same Pi sessions to their
  saved states. The agent clocks kept running. Both trials reached the
  extended limit and failed.
- A host restart interrupted an ungraded `sanitize-git-repo` launch. We
  replaced it with a fresh attempt without feedback. The system prompt
  matched the earlier VM run on 15 tasks. For `largest-eigenval` the
  rerun added a reminder to keep secrets private. Both attempts passed.
- The `mailman` verifier ran out of guest memory twice on the original
  deadline checkpoint. Its early result remains unscored. For
  `caffe-cifar-10`, the host stopped the final grader under memory
  pressure. We verified that the saved submission and Pi log were
  unchanged when we reran the grader. A terminal interruption during
  setup of the early `qemu-startup` grader also required restarting that
  grader from the same checkpoint.
- The two QEMU tasks used the same standard Alpine ISOs as the original
  VM run. Stock Pi used extended ISOs. For `qemu-alpine-ssh`, the
  original VM grader allowed 900 seconds on the guest clock and up to
  3,300 seconds on the host to account for checkpoint overhead. We kept
  both limits.

## Reading the data

[extended.csv](extended.csv) records one row per task. The two original
results come from the [paired comparison](comparison.csv).
`new_at_original_limit` and `new_final` refer to the same rerun.
`early_grade_from` distinguishes a completed attempt (`finished`), a
separately graded checkpoint (`snapshot`) and a grader that could not
finish (`inconclusive`). In the last case `early_passed` is blank.
`early_state_s` measures time to the saved state or the end of an
attempt that finished early. `agent_s` gives the final elapsed time.
A small amount of shutdown time can appear after the deadline.

`timed_out` records hitting the extended agent deadline. `calls` counts
attempted calls, `call_timeouts` counts server-reported timeouts and
`provider_errors` counts model turns reporting an error. The remaining
flags record the exceptions above. A 1 means yes.

Run the following command from the repository root with Python 3.9 or
later to validate the task selection and recompute the results offline.

```sh
python3 experiments/terminal-bench-pi/check_extended.py
```
