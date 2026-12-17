# Pi on Terminal-Bench with a persistent unkernel VM

**Pi passed 51 of 75 tasks in 13.61 agent-hours** using only mcp-js and a
VM that stayed alive between calls. At the original deadlines that is five
more passes than the checkpointed VM, ten fewer than improved mcp-js on
Docker and eleven fewer than stock Pi. Counting the reconstructed Vim
submission as a failure gives **50/75**. See [grading exceptions](methods.md#grading-exceptions).

This study covers the same 75 of 89 Terminal-Bench 2.0 tasks as
[the first comparison](https://github.com/r33drichards/mcp-js/pull/456).
It uses adapted environments and grading. All rates below refer to this
local subset. Each row with 75 attempts gives each task one attempt.

| Pi configuration | Attempts | Passes | Rate | Agent-hours | Tool calls |
| --- | ---: | ---: | ---: | ---: | ---: |
| Stock Pi, x86-64 Docker | 75 | 62/75 | 82.7% | 3.22 | 953 |
| Original mcp-js, x86-64 Docker | 75 | 58/75 | 77.3% | 4.15 | 725 |
| Improved mcp-js, x86-64 Docker | 75 | 61/75 | 81.3% | 7.33 | 1,090 |
| Original mcp-js, checkpointed VM | 75 | 46/75 | 61.3% | 14.96 | 1,019 |
| Checkpointed VM including extended retries | 91 | 51/75 | 68.0% | 27.15 | 1,640 |
| **Improved mcp-js, persistent VM** | **75** | **51/75** | **68.0%** | **13.61** | **1,456** |

[Per-task results](results.csv) · [Docker comparisons and adapter selection](docker/README.md) · [Methods and data dictionary](methods.md)

The original **27.15 hours** include 16 fresh attempts with triple deadlines.
Those retries cost 12.20 hours and added five passes. Totals use unrounded
times. The persistent VM used 9.0% fewer agent-hours than the original
single pass and 49.9% fewer than the run with retries. The latter saving
includes the cost of avoiding retries. Seven tasks reached their deadlines,
down from sixteen. Four of the seven still passed on saved work.

Against the original single pass, the persistent VM gained seven tasks and
lost two. Against the extended result it gained four and lost four. The
adapter, VM lifecycle and terminal input handling changed together.
A single run per configuration cannot tell us how much each change helped.

## Where the extra time went

The persistent VM used **6.28 more agent-hours** than the improved Docker
run. Pi spent 2.98 of those extra hours waiting for tools. The other 3.30
hours include model responses, unsuccessful requests and SDK work.
There were also 366 more calls. Background guest work can overlap model time.

| [Timing totals](timing.csv) in hours | Improved Docker | Persistent VM |
| --- | ---: | ---: |
| Client waiting for tools | 2.21 | 5.19 |
| Outside tool calls | 5.12 | 8.42 |
| Of which, turns over 300 s ending in error | 1.00 | 1.71 |
| Of which, unfinished responses or other non-tool time over 300 s at deadline | 0.37 | 0.90 |

For the older VM we have partial server timings. The server recorded 9.50
hours for 934 of 1,019 calls at normal deadlines and 19.10 hours for 1,527
of 1,640 calls including retries. It recorded 5.14 hours for 1,400 of 1,456
persistent calls. These intervals include the requested commands and VM
lifecycle work. They overlap the client waits above.

### What the probes tell us about KWEMU

In [unkernel](https://github.com/pithings/unkernel/tree/b033dc7b5026b31c3eb8491ccb36559e5f2fc306),
the Linux kernel runs as WebAssembly. KWEMU runs existing AArch64 user
programs, compiling frequently executed blocks to WebAssembly at runtime.
Two kinds of cost showed up in the [performance measurements](probes/README.md).

* **Between commands.** On the 768 MiB profile, the median server time for
  a no-op fell from 5.75 s to 0.17 s. The old service restored and saved the
  guest on every successful call. The persistent worker restored it once.
  Batching terminal input saved about 4 ms on a 2.1 MB upload.
* **Inside a running program.** With CPython 3.13.18 on both sides, the
  guest took 14.9× as long as native x86-64 for an integer sum and 31.7×
  for JSON decoding and summing. A scalar C loop took 1.4× as long.
  The architectures, builds and libraries differ. These ratios measure
  particular workloads and cannot isolate KWEMU's share of agent-hours.

## Which tasks still differed

Improved Docker and the persistent VM shared 50 passes and 13 failures.
Only the VM passed `raman-fitting`. The 11 Docker-only passes below account
for the net gap of ten. The observations come from reviewing the saved
attempts and graders. They describe the failure seen on that attempt.

| Task | VM checks passed | Observation |
| --- | ---: | --- |
| `build-cython-ext` | 2/11 | The verifier could not import the installed extensions. |
| `compile-compcert` | 0/3 | Two model errors consumed 1,800 of 2,400 s. The compiler was missing. |
| `mailman` | 2/3 | Pi reported memory pressure at startup. The mailing list workflow failed. |
| `mcmc-sampling-stan` | 3/6 | The offline RStan build never finished. The alternative sampler missed the RStan requirement. |
| `mteb-retrieve` | 1/2 | The guest lacked the expected model stack and the top document differed. |
| `qemu-alpine-ssh` | 0/1 | The nested guest had no usable SSH service at grading. |
| `qemu-startup` | 0/1 | The nested guest did not reach the login prompt in time. |
| `rstan-to-pystan` | 1/6 | Pi reported exhausting memory during compilation. Output files were missing. |
| `schemelike-metacircular-eval` | 0/1 | Two closure cases failed in the aggregate test. |
| `sqlite-with-gcov` | 2/3 | The coverage build was unfinished. The grader found no execution data. |
| `video-processing` | 4/5 | The predicted takeoff missed the accepted interval by one frame. |

## What changed on selected retries

We tried [11 follow-ups](followups.csv) with fresh sessions at the same
task deadlines. These included nine misses and two passes. Seven passed
on retry, for **five additional passes in 3.64 agent-hours**.

* A larger guest passed `mailman`. The first attempt also lost 900 s to
  a model error.
* The retry with delayed V8 optimization passed `qemu-alpine-ssh`. Pi last
  saw the inner guest still booting. The verifier ran another 298 s before
  reporting success, so readiness within the agent budget remains uncertain.
  `qemu-startup` and `build-cython-ext` still failed.
* A 180 s model request cap fired twice on `schemelike-metacircular-eval`,
  which passed, and once on `compile-compcert`, which failed.
  `sqlite-with-gcov` and `video-processing` passed without hitting the cap.
* Adding CPU PyTorch and Transformers left `mteb-retrieve` at 1/2.
  `raman-fitting` with SciPy took 213 s instead of 575 s. `tune-mjcf`
  with local MuJoCo took 764 s instead of 192 s. Both passed both times.

Giving credit for any pass over these 86 attempts yields **56/75 in 17.25
agent-hours**. This exploratory total mixes configurations selected after
seeing results. There were no unchanged retries to measure run-to-run variation.

## Next experiment

One untested option is to build a compatible command for WASI on demand
with Nix. Upstream [kwwasi](https://github.com/pithings/unkernel/blob/b033dc7b5026b31c3eb8491ccb36559e5f2fc306/guest/src/kwwasi.c#L4-L26)
already supports running WebAssembly on the host engine with file operations
handled by the guest. Compare identical inputs and outputs under KWEMU and
WASI, timing the first build separately from cached launches. Keep the
AArch64 path for packages that need unsupported Linux features. None of the
benchmark runs used this approach.

## Verify the published results

From this directory, run the following with Python 3.10+ and the standard
library. The scripts check the exported data without running Pi or the graders.

```sh
python3 check.py
python3 docker/check.py
python3 probes/check.py
```

The [event timeline](events.csv) contains 5,973 relative timing intervals
for the 75 primary VM attempts and 11 follow-ups. It omits prompts, tool
arguments, command output and account data.
