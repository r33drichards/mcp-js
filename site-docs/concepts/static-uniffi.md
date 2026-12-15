# Static linking and generated bindings

A static application needs both a native implementation and a way to call
it from its host language. In the [Swift tutorial](../tutorials/static-uniffi.md),
those pieces come from the same release.

## What goes into the executable

The Rust `server` crate describes its exported types and operations with
UniFFI metadata. The `mcp-v8-uniffi` crate packages that metadata and the
implementation into `libmcp_v8_uniffi.a`. The archive already contains V8.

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

## What static linking leaves unchanged

The guest still runs in the application's process. V8 reserves the sandbox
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
