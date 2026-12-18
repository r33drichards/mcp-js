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

## License

AGPL-3.0-only. Review the [license](https://github.com/r33drichards/mcp-js/blob/main/LICENSE)
and [third-party notices](https://docs.rs/crate/mcp-js-runtime/0.1.0/source/THIRD_PARTY_NOTICES.txt) before distributing
the application or offering a network service.
