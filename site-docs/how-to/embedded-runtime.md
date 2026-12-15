# Measure and upgrade an embedded runtime

Use this guide when rolling out a new Node.js, Python or static UniFFI build.
For measured release results and the scope of the copy, see
[embedded runtime limits and overhead](../reference/embedded-runtime.md).

## Check the loaded library

1. Match the host architecture and libc to the [release asset](../install/github-release-packages.md).
   Verify the kit checksum before extracting it. Keep the wrapper and binary
   from the same release.
2. Start an engine with a small known calculation. Run the
   [Node.js](../tutorials/node-package.md), [Python](../tutorials/python-sdk.md)
   or [Swift](../tutorials/static-uniffi.md) example on the deployment host.
3. Check the runtime query before accepting work. If the method is missing,
   check the package version. If initialization reports a missing sandbox
   reservation, check the process's virtual address space limits. Keep the
   service out of rotation until it starts with the expected reservation.

## Measure buffer transfers

1. Identify operations that convert Rust-owned bytes into a typed array for
   guest code. Count the number and size of those buffers per request.
   Keep JSON parsing, host callbacks and network time separate when measuring
   the conversion.
2. Read `benchmark.json` in the matching kit. Under `transfer` and `snapshot`,
   compare `legacy` and `sandbox`. Each records `median_ns`, `latency_ns`,
   `peak_rss_kib` and `rss_growth_kib`. Divide nanoseconds by 1,000,000 for
   milliseconds and KiB by 1,024 for MiB.
3. On a Linux x86-64 glibc development host, use a matching source checkout
   to repeat the release comparison. These commands assume you have extracted
   a glibc kit into `embedded/` and installed the
   [build prerequisites](generate-uniffi-bindings.md#prerequisites).

```sh
export MCP_JS_V8_BUNDLE="$PWD/embedded"
scripts/build-embedded.sh
python3 scripts/benchmark-v8-sandbox.py --bytes 1048576 --iterations 160 \
  --summary benchmark.md > benchmark.json
```

The script builds both variants and runs them in separate processes.
Use the supplied benchmark workloads for the legacy baseline. Never load
legacy and sandbox libraries together. For musl, inspect the Alpine results
in that kit or run the [linked workflow](https://github.com/r33drichards/mcp-js/actions/workflows/embedded-v8-sandbox.yml)
on the matching revision.

## Reduce repeated copies

Repeat the test at representative sizes and measure the full application
on its target host. Look at both early and late snapshot cycles. If data
crosses the boundary repeatedly, try processing several steps on one
guest buffer and returning only the result. Compare peak resident memory
as well as latency. A larger live buffer still needs to fit its budget.

The release workflow reports these results for review. It has no automatic
performance cutoff.

## Migrate legacy heaps

This applies to hosts that opted into a heap store. A stateless Python
`Engine` or Node.js `Engine.createStateless` has no saved heap to migrate.

1. Stop writers. Back up the store, metadata, session IDs, policies, original
   library and bindings. Test the migration on a separate copy.
2. In a separate process, reopen the original ID with the **matching original
   runtime** and extension configuration. For a compatible source revision,
   `scripts/build-embedded.sh --legacy-v8` builds an explicit recovery
   variant. It lacks the V8 Sandbox and the sparse-array guard. Use only
   trusted recovery code.
3. Export the values your application needs. For example, run
   `console.log(JSON.stringify({counter: globalThis.counter}))` with the old
   heap and console permission. Validate the output in the host. Preserve
   typed-array bytes, element type and length. Recreate closures and native
   resources from trusted application code.
4. Start the new engine against a fresh store. Import the validated values,
   save a new heap and reopen its ID. Verify state before switching traffic.
   Keep the old store and runtime together for rollback. Reconcile new writes
   separately if you switch back.

An incompatible restore fails before V8 deserializes the heap and leaves
the original bytes intact. A budget error can also prevent restore. Retry
with an appropriate limit on the matching build. Never edit a snapshot
header to force a restore.
