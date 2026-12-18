# mcp-js-runtime

Run JavaScript and TypeScript inside a Rust application. QuickJS runs on
a worker thread. Use the same runtime to look up an execution by ID,
retrieve a saved artifact or call a tool on a downstream MCP server.
The native build needs a Rust toolchain and a C compiler. It runs without
V8, UniFFI, a Wasm SDK or a separate mcp-js process.

## Run a script

Add these entries under `[dependencies]` in your project's `Cargo.toml`.

```toml
mcp-js-runtime = "0.1.0"
serde_json = "1"
```

To try a local checkout instead, replace the first line with
`mcp-js-runtime = { path = "../mcp-js/mcp-js-runtime" }` when the two
projects are in the same parent directory.

Save this as `src/main.rs` and run `cargo run`.

```rust
use mcp_js_runtime::{Config, Runtime};
use serde_json::{Value, json};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let runtime = Runtime::quickjs(Config::default())?;
    let reply = runtime.call_tool("run_js", json!({
        "code": "const answer: number = 6 * 7; console.log(answer)"
    }))?;
    let text = reply["content"][0]["text"].as_str().ok_or("missing output")?;
    if reply["isError"] == true {
        return Err(text.into());
    }
    let run: Value = serde_json::from_str(text)?;
    if let Some(error) = run["error"].as_str() {
        return Err(error.into());
    }
    println!("{}", run["output"].as_str().ok_or("missing console output")?);
    Ok(())
}
```

Expect `42`. The outer result is an MCP `CallToolResult`. The first text
block from `run_js` contains JSON with the execution ID and console output.
Use `get_execution` and `get_execution_output` with that ID on the same
runtime. Each run gets a fresh JS context. Separate runtime instances keep
independent in-memory execution histories and artifact stores.

## Choose a tool source

- `Runtime::quickjs(Config::default())` starts with local execution,
  history and artifact tools. Use `list_tools()` to inspect their schemas.
- `Runtime::with_tools(config, host)` connects JavaScript to an application's
  existing catalog and dispatcher through `Arc<dyn ToolHost>`. Keep approvals,
  credentials and connections in the application.
- `Runtime::quickjs(config)` with `config.servers` set to a JSON array
  connects to managed HTTP MCP servers. Supply the endpoints and credentials
  through trusted host configuration.

The default `network` feature enables both tool integrations. Both require
an explicit Rego policy. The guest starts without general `fetch`, remote
imports or filesystem access. Use `list_tools_async().await` and
`call_tool_async(name, arguments).await` from asynchronous code.

Native execution shares the host's address space. Use process isolation
when a fatal engine error must leave the application running.

## Run live cells in Rust

Use a source checkout for this API until the next crate release. Version
`0.1.0` predates it. Enable the default `network` feature on a native or
thread-capable WASIX host. An application can accept `Arc<dyn CellSession>`
and choose the implementation when opening a session. The supplied
implementation uses QuickJS.

```rust
# #[cfg(feature = "network")]
# fn example() -> Result<(), String> {
use mcp_js_runtime::{Config, cells::{CellRequest, CellSession, CellStatus, Event, Session}};
use std::{sync::Arc, time::Duration};

let session: Arc<dyn CellSession> = Arc::new(Session::new(Config::default())?);
let id = session.start(CellRequest {
    code: "store('count', 41); yield_control(); text(load('count') + 1)".into(),
    ..Default::default()
}, None)?;
let wait = Duration::from_secs(5);
assert_eq!(session.wait(&id, wait).status, CellStatus::Yielded);
let result = session.wait(&id, wait);
assert_eq!(result.status, CellStatus::Completed);
assert_eq!(result.output, [Event::Text("42".into())]);
let restored = Session::restore(Config::default(), session.snapshot())?;
assert_eq!(restored.snapshot()["count"], 41);
# Ok(())
# }
# fn main() {
#     #[cfg(feature = "network")]
#     example().unwrap();
# }
```

Each cell starts with fresh globals. Only `store(key, value)` writes to the
session's JSON store. `wait` blocks the observing thread and drains new
events. A timeout, `preempt` or `yield_control()` leaves execution running.
`terminate` requests cancellation and consumes the remaining observation.
Implement `CellHost` for per-cell tools and optional live notifications.
The application owns routing, durable storage and cancellation of host I/O.

## License

AGPL-3.0-only. Review the [license](https://github.com/r33drichards/mcp-js/blob/main/LICENSE)
and [third-party notices](https://docs.rs/crate/mcp-js-runtime/0.1.0/source/THIRD_PARTY_NOTICES.txt) before distributing
the application or offering a network service.
