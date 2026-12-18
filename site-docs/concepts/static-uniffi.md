# Static linking and generated bindings

A static application needs both a native implementation and a way to call
it from its host language. In the [Swift tutorial](../tutorials/static-uniffi.md),
those pieces come from the same release.

## What goes into the executable

The Rust `server` crate describes its exported types and operations with
UniFFI metadata. The `mcp-v8-uniffi` crate packages that metadata and the
implementation into `libmcp_v8_uniffi.a`. The archive contains the engines
linked by that build.

A Rust application can [embed QuickJS with `mcp-js-runtime`](../tutorials/wasm-server.md#embed-quickjs-in-rust).
It passes JSON values directly to the runtime. The `mcp-js-uniffi`
adapter makes the same MCP tool operations available to foreign languages by
converting between those values and JSON strings. The runtime's
`Backend` trait lets the combined bindings route calls to either
QuickJS or a configured V8 engine. The application selects its engine
once when it constructs the runtime.

The generator reads the metadata to produce a Swift wrapper, a C header
and a module map. When Swift calls `Engine.callTool`, the wrapper converts
the arguments to the native representation, calls the linked Rust function
and converts its response back to Swift. The linker resolves the native
symbols from the archive. The compiler still needs the header and module map
when it compiles the wrapper.

Generating a wrapper alone cannot provide the native implementation.
Kotlin, Ruby and the generated Python wrapper normally look for a loadable
library. The release kit includes that separately as `libmcp_v8_uniffi.so`.
The [Python SDK](python-sdk.md) adds a smaller public interface over those
generated calls.

## What has to match

The archive belongs to a CPU architecture and C library. Linking it into
an executable does not remove all dynamic dependencies. For example, the
Alpine probe still uses the musl loader and compiler runtimes. A successful
link on glibc tells you little about a musl deployment.

Wrapper types and function signatures come from a particular version of
the metadata. A release also includes `librusty_v8.a` and `src_binding.rs`
for rebuilding the Rust crates. Those files describe the Rust-to-V8
interface. Swift uses the UniFFI wrapper. Mixing the two interfaces or
linking another copy of V8 into the same host can break initialization.

## What an embedded runtime keeps

An application chooses an engine when it constructs `EmbeddedRuntime`.
From then on it can ask for the tool catalog and call a tool in exactly
the same way. A V8 runtime uses the supplied `Engine`, including its
configured policies, stores and managed clients. The QuickJS runtime
owns a worker so its thread-local engine stays on one thread even when
different callers use the bindings.

In QuickJS, each `run_js` starts a fresh context. Downstream sessions
end with that invocation. A Rust host can [save and restore supported
global data](../how-to/rust-runtime.md#restore-a-quickjs-heap-in-a-new-runtime)
by passing a heap ID. QuickJS and V8 use the same blob storage contract
and encode snapshots in their own formats. Execution history and
artifact bytes belong to the engine and remain available across calls
through the same handle. Cloned Rust handles also share this state.
Give unrelated callers separate engines. For
example, sharing the stock service's URL need not mean sharing its
credential, console history or results.

The same tool can be available to scripts through `mcp.callTool` and to
the host under a name such as `east__search`. The latter is a direct
call that skips JavaScript. [Grant each path](../how-to/generate-uniffi-bindings.md#connect-an-embedded-runtime-to-mcp)
according to the caller's needs. A host exposing only `run_js` must still
restrict which tools the script can call.

A Rust application can [supply tools for one execution](../how-to/rust-runtime.md#supply-tools-for-one-execution)
on either engine. For example, two requests can use the same script and
different inventory accounts. Each request's `ExecutionHost` decides which
tools to expose and holds the credentials for that account. The host stays
in Rust. Restoring a heap loads guest data, and the new request determines
which host can handle calls. Passing a different host does not erase data
that the previous script saved in the heap.

## What static linking leaves unchanged

The guest still runs in the application's process. Native QuickJS shares
the process address space and has neither a WebAssembly boundary nor the
V8 Sandbox. A worker thread keeps calls serialized but cannot contain a
fatal engine failure. V8 reserves the sandbox
at initialization. A static link cannot prove that the reservation succeeded
on the deployment host. The linked probe checks this at runtime.

The same binary buffer rules apply whether the host entered Rust through
a static or shared library. Rust-owned bytes exposed as a guest typed array
need V8-owned backing storage. The [runtime reference](../reference/embedded-runtime.md)
covers its latency and memory cost. A fatal V8 failure can still terminate
the executable.

[Generate bindings](../how-to/generate-uniffi-bindings.md) ·
[Static library reference](../reference/uniffi-bindings.md) ·
[Compare embedded libraries](../install/embedded-libraries.md)
