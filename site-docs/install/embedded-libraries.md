# Embedded libraries

Run JavaScript inside an application with a native engine. Your application
owns the engine, sets limits, grants access to host operations and decides when
to shut it down. You can start with a calculation without running a server.

## Choose a library

| Host | What to install | First project |
| --- | --- | --- |
| Node.js 22+ | `@wholelottahoopla/mcp-js-node` | [Call a Node.js search function from JavaScript](../tutorials/node-package.md) |
| Python 3.10+ | The release kit's `python/` package, imported as `mcp_js` | [Calculate a total and handle an error](../tutorials/python-sdk.md) |
| Native application using V8 or QuickJS | `libmcp_v8_uniffi.a` and a matching generated wrapper | [Link a Swift application on Linux](../tutorials/static-uniffi.md) |
| Rust application using QuickJS | `mcp-js-uniffi` crate in the checkout's `wasm/uniffi/` directory | [Query a stock service from Rust](../tutorials/wasm-server.md#embed-quickjs-in-rust) |

The prebuilt native libraries target **Linux x86-64**. Select the libc of the
process that loads the library. A container can use musl even when its host
uses glibc. See [release packages and checksums](github-release-packages.md)
for the files to download. Check the assets on the chosen release. Older
packages can lack the sandbox and its runtime query.

**If a fatal engine error must never stop your application**, run the engine in
a separate process. The [HTTP client](github-release-packages.md#typescript-http-client)
connects to a running server. Embedding shares your process even with the
V8 Sandbox enabled. Native QuickJS runs without that sandbox. Review the
[license](https://github.com/r33drichards/mcp-js/blob/main/LICENSE)
(AGPL-3.0-only) before integrating the library.

## Find the right guide

| Library | Tutorial | How-to | Explanation | Reference |
| --- | --- | --- | --- | --- |
| Node.js | [First app](../tutorials/node-package.md) | [Register host tools](../how-to/native-javascript-sdk.md) | [Host and guest event loops](../concepts/node-sdk.md) | [Node.js API](../reference/node-sdk.md) |
| Python | [First script](../tutorials/python-sdk.md) | [Configure output and handle failures](../how-to/python-sdk.md) | [Engine lifetime and results](../concepts/python-sdk.md) | [Python API](../reference/python-sdk.md) |
| Static UniFFI | [First executable](../tutorials/static-uniffi.md) | [Generate bindings](../how-to/generate-uniffi-bindings.md) | [How linking works](../concepts/static-uniffi.md) | [Artifacts and API](../reference/uniffi-bindings.md) |
| Embedded QuickJS | [Rust application](../tutorials/wasm-server.md#embed-quickjs-in-rust) | [Connect MCP tools](../how-to/generate-uniffi-bindings.md#connect-an-embedded-runtime-to-mcp) | [Engine lifetimes](../concepts/static-uniffi.md#what-an-embedded-runtime-keeps) | [Rust and UniFFI APIs](../reference/uniffi-bindings.md#embedded-tool-interface) |

## Before deploying

The V8 libraries copy Rust-owned binary buffers into V8 when exposing them
as guest typed arrays. The cost depends on how much data crosses that boundary.
Read the [runtime limits and measured overhead](../reference/embedded-runtime.md)
and [measure your workload](../how-to/embedded-runtime.md). If your application
persists heaps, keep the original runtime and
[migrate the saved state](../how-to/embedded-runtime.md#migrate-legacy-heaps)
before switching builds.
