# Where the VM spends time

On the numeric image, restoring and saving the VM took seconds even for a no-op. Keeping it alive cut the median server interval from 5.750 to 0.171 seconds. Code running inside the guest still showed large, workload-dependent slowdowns.

Run `python3 check.py` here to recompute the summaries from the CSVs with the standard library. All durations in the CSVs are milliseconds. These small probes used the tutorial's unkernel build `0.3.0-261202-b033dc7`. They exclude model calls and grading. None tested WASI or measured how much of a full task's time KWEMU alone accounts for.

## MCP calls

| Profile | RAM (MiB) | No-op, checkpoint → live (ms) | Python, checkpoint → live (ms) |
| --- | ---: | ---: | ---: |
| base | 224 | 1,986 → 252 | 3,666 → 1,004 |
| numeric | 768 | 5,750 → 171 | 5,880 → 925 |
| build | 1,280 | 4,486 → 222 | 7,228 → 1,062 |

[Checkpoint samples](hot.csv) time `true` and `python3 -c 'print(sum(range(1000000)))'` under Bash. Each group starts a fresh worker. Each call restores the same parent and saves a full snapshot. [Stage medians](hot_medians.csv) include the first call. Restore sums decode and creation per call. Non-execution time subtracts execution from the server interval per call. Stage medians need not add up. Client time includes RPC and first-call initialization.

[Live samples](live.csv) time calls after restoring once. [The comparison](speed.csv) divides checkpointed by live median server time using the first three calls per workload on each side. The fourth live sample is retained for inspection. The server interval spans MCP start to completion, including work outside guest execution. Transport, worker lifetime, input batching and host load also differed, so the ratios describe these configurations as a whole.

## Inside a running process

[Default measurements](cpu.csv) compare native x86-64 with ARM64 under KWEMU. The [C loop](inner.c) uses GCC 14.2 and 15.2 respectively with `-O2 -std=c11 -fno-tree-vectorize`. The [Python loops](inner.py) use `-S`, summing two million integers or decoding 5,000 JSON records four times and summing one field. The harness checked results and converted nanoseconds to milliseconds. Ratios divide guest by native medians of runs 1–5, excluding warm-up 0 and process launch.

| Guest / native | Scalar C | Python sum | Python JSON |
| --- | ---: | ---: | ---: |
| Default (Python 3.14.11 / 3.13.18) | 1.4× | 9.8× | 51.0× |
| [Both Python 3.13.18](matched-cpu.csv) | — | 14.9× | 31.7× |

Matching Python versions still leaves architecture, build and library differences.

## Paired experiments

Both tables use the median of `100 × (after / before − 1)` over pairs. A negative change means less time. The ratio of two medians can differ.

### V8 and guest JIT

[Command timings](jit.csv) cover one busy host logical CPU, Node 24.24.0 and a 160 MiB Alpine guest. Each variant restored the same snapshot in two rounds. Within each round, `order` gives boot order. Discard pass 0, sum commands per pass and pair by round and pass 1 or 2 against that trial's default. The four warm pairs share two boots per variant.

| Trial and variant | Wall medians (ms) | Wall change | Process CPU change | Main thread CPU change |
| --- | ---: | ---: | ---: | ---: |
| short, raised | 1,123 → 915 | −15.4% | −10.1% | −3.9% |
| full, raised | 3,911 → 3,250 | −22.2% | −11.8% | −9.0% |
| jit, off | 2,911 → 2,412 | −17.8% | −17.4% | +18.2% |

The short mix runs Bash, three subprocesses, Python startup, a 30,000-term Python sum of squares and SHA-256 on 256 KiB. Both seven-command trials add JSON import and a 260,000-term sum. Each row in the CSV times one `vm.exec`. CPU includes user and system time across Node threads, with the main thread also recorded separately.

The default enables guest JIT with V8's tiering budget of 13,000,000. `raised` delays V8 optimization with `--wasm-tiering-budget=220000000`. `off` disables guest JIT at the default V8 budget. `off_low` also lowers the budget to 3,000,000. Disabling guest JIT increased wall time for the longer sum by 15.6% and SHA-256 by 88.1% in the seven-command trial. These tuning trials do not change defaults.

### Terminal input

[TTY timings](tty.csv) compare the original SDK with a local patch grouping up to seven 4,096-byte frames per stream write. The persistent VM experiment used that patch. This PR does not ship it.

| Input (bytes) | Wall medians (ms) | Paired change |
| --- | ---: | ---: |
| Echo 4,096 | 2.68 → 2.72 | −0.2% |
| Echo 307,200 | 6.21 → 5.47 | −15.4% |
| Echo 2,100,289 | 17.80 → 15.29 | −12.9% |
| Upload 2,100,289 | 15.25 → 11.25 | −24.2% |

Each case used one warm offline 224 MiB Alpine VM and Node 24.22.1. Four warm-ups preceded 24 pairs with alternating order. Times are per `execSubprocess` averaged over `execs_per_variant` calls. The harness compared echoed bytes or read back the uploaded file outside the timer.
