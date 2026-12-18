# Embedded runtime limits and overhead

The measurements on this page cover V8 **in the host process**. For QuickJS,
see the [embedded tool interface](uniffi-bindings.md#embedded-tool-interface).
The default Linux x86-64 V8 builds require a full V8 Sandbox
reservation on both glibc and musl. Check the actual library in use,
especially when upgrading an older installation.

## Which paths pay for the copy?

| Execution path | Extra copy of Rust-owned bytes into sandboxed V8? | Runtime check |
| --- | --- | --- |
| [Node.js embedded SDK](node-sdk.md) | Yes | `engine.v8SandboxEnabled()` |
| [Python embedded SDK](python-sdk.md) | Yes | `engine.v8_sandbox_enabled()` |
| [Static UniFFI library](uniffi-bindings.md) | Yes | `mcp_js_v8_sandbox_enabled()` in C or `engine.v8SandboxEnabled()` in Swift |
| Standalone server with its default V8 build | No | Uses the standalone build and its worker policy |
| CLI and TypeScript HTTP client | No local conversion | The remote runtime determines execution costs |

The deciding factor is the V8 build and the direction of the data transfer.
A custom Rust host using the sandboxed engine also pays this cost. The
explicit `legacy-v8` recovery build lacks the sandbox and the targeted
sparse-array guard.

When Rust hands an owned byte vector to guest JavaScript as a `Uint8Array`,
the sandboxed engine allocates backing memory inside V8 and copies the bytes.
The legacy engine could transfer ownership of the existing allocation.
During the copy both allocations can be live.

**Only calls that make this conversion incur the extra copy.** Evaluating
`6 * 7`, allocating `new Uint8Array(1024)` entirely in guest code, or taking
another view of that array does not itself transfer Rust-owned bytes. Passing
JSON text through a host tool has separate serialization costs. The numbers
below also exclude network transport and copying a result back to the host.

## Measured latency

In these runs, converting a 1 MiB buffer added about **2.64 ms on glibc**
and **0.69 ms on musl** when comparing the two median times. For an
application that moves many buffers per request, measure the transfer count
as well as the buffer sizes.

Release builds of V8 `15.2.124.1-rusty` ran each workload in a fresh process
with a 128 MiB isolate limit. Each process warmed up three times, then ran
160 measured cycles. Each median below is the median of three run medians.
The last column gives the range of differences between paired run medians.

| Host and workload | Legacy median | Sandbox median | Change across runs |
| --- | ---: | ---: | ---: |
| glibc, 1 MiB transfer | 0.0066 ms | 2.651 ms | +0.75 to +2.81 ms |
| musl, 1 MiB transfer | 0.0061 ms | 0.699 ms | +0.62 to +0.99 ms |
| glibc, snapshot cycle | 180.77 ms | 165.84 ms | −21.33 to +1.46 ms |
| musl, snapshot cycle | 191.13 ms | 186.76 ms | −26.22 to −2.83 ms |

The transfer timer covers allocation and conversion of a prepared Rust vector.
It excludes input generation and validation. A snapshot cycle validates,
restores, mutates and resaves a heap containing a 1 MiB typed array.
Repeated saves slowed down in both builds. For example, the first 20 cycles
on sandboxed glibc had a median of 65 ms and the last 20 had a median of 275 ms.

These measurements came from a Linux x86-64 host with a four-CPU quota,
Debian 13 (glibc 2.41) and Alpine 3.23 (musl). They describe the shared
engine path. They cannot predict a particular application's end-to-end
latency or establish that one libc is generally faster.
[Measure your own workload](../how-to/embedded-runtime.md#measure-buffer-transfers).

## Memory and timeout limits

| Resource | Behavior |
| --- | --- |
| Engine heap setting | 16–4096 MiB. The Python wrapper defaults to 64 MiB. |
| Execution timeout | 1–300 seconds at construction. The Python wrapper defaults to 2 seconds. |
| ArrayBuffer backing memory | Each isolate gets a separate budget equal to its configured heap limit with a 16 MiB floor. Fixed buffers charge their length. Resizable buffers reserve their maximum. Views share one charge until the last reference is gone. |
| Memory outside that budget | WebAssembly linear memory, temporary snapshot copies, the Rust source allocation and other host memory can raise total process memory above the heap setting. |
| Saved heaps | A restore checks the runtime profile and required buffer budget before deserialization. Incompatible heaps remain intact. |

Peak resident memory (RSS) includes startup. Growth is the last sample minus
the post-warmup sample. As with latency, each value summarizes three runs.

| Workload | Peak RSS in MiB, legacy → sandbox | RSS growth in MiB, legacy → sandbox |
| --- | ---: | ---: |
| glibc transfer | 128.86 → 127.02 | 97.55 → 34.39 |
| musl transfer | 135.98 → 135.09 | 97.73 → 34.39 |
| glibc snapshot | 94.85 → 83.66 | 27.70 → 19.40 |
| musl snapshot | 93.55 → 85.00 | 17.55 → 12.09 |

The lower observed RSS does not imply a hard cap. See the
[benchmark methodology](https://github.com/r33drichards/mcp-js/blob/main/docs/embedded-v8-sandbox/README.md#release-measurements-for-468)
for the machine details and timing boundaries.

## Failure and isolation limits

Engine initialization fails if the default build cannot reserve the full V8
Sandbox. An oversized full fill of an empty sparse array is handled as a
`RangeError` by the targeted guard. A partial fill remains valid. The engine
can accept another call after this error.

A fatal V8 error can still stop the entire host. **Keep a process boundary
when untrusted JavaScript must never terminate your application.** The V8
Sandbox is separate from [OS sandboxing](../concepts/os-sandbox.md) and
[policies for guest operations](../concepts/policies.md). The host remains
responsible for permissions, native callbacks and external effects.

[Choose an embedded library](../install/embedded-libraries.md) ·
[Upgrade saved heaps](../how-to/embedded-runtime.md#migrate-legacy-heaps)
