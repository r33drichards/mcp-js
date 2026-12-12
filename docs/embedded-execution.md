# Embedded execution

For the UniFFI constructors, build the matching server with
`cargo build --release -p server --bin server`. Set
`MCP_JS_WORKER_BINARY` to its absolute path before constructing an engine.
Each execution uses a disposable child with a clean environment. A missing or
failed worker never triggers an in-process retry. A child crash fails the
execution and leaves the host available.

Embedded workers support stateless execution and directory-backed snapshots.
They cannot use embedded S3 stores, preloaded WASM, or host-local callbacks.
For trusted scripts only, leaving the worker path unset and setting
`MCP_JS_TRUSTED_IN_PROCESS=1` selects the original in-process behavior.
A fatal V8 error in that mode can terminate the host. Low-level Rust APIs
that execute V8 directly have the same risk.

## Test the two embedding modes

Run the existing library fixtures that require local callbacks and WASM with
`MCP_JS_TRUSTED_IN_PROCESS=1 cargo test -p server --lib` and no worker path.
To check process isolation separately, build the server and run the synchronous
embedding test with the matching binary.

```sh
cargo build -p server --bin server
MCP_JS_WORKER_BINARY="$PWD/target/debug/server" cargo test -p server --lib synchronous_engine_executes_and_closes
```
