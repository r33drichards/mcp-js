# Embed JavaScript in a Rust application

Use `mcp-js-runtime` when your application owns the caller's session and
wants to run JavaScript or TypeScript in process. The native QuickJS build
needs Rust and a C compiler. It runs without V8, Wasmer or a binding
generator. Review the [AGPL-3.0-only license](https://github.com/r33drichards/mcp-js/blob/main/LICENSE)
before distributing or hosting the application.

## Add the crate

Run `cargo new inventory` to create a Rust project.
Add these entries under `[dependencies]` in `inventory/Cargo.toml`.

```toml
mcp-js-runtime = "0.1.0"
serde_json = "1"
```

Use `Runtime::quickjs(Config::default())` for local scripts. To connect
an HTTP server, follow the [stock service tutorial](../tutorials/wasm-server.md#embed-quickjs-in-rust).
If your application already manages tools, use the callback below to keep
connections, approval prompts and credentials in the application.

## Reuse the application's tools

Implement `ToolHost` for your existing dispatcher. Return only tools the
caller can use. Check authorization again when invoking a tool, since its
permissions may have changed since discovery.

The following example exposes one read-only tool through the default
server name `host`. The guest can ask for the stock of tea. The policy
grants neither direct forwarding nor discovery of other tools.
Save the complete program as `inventory/src/main.rs`.

```rust
use mcp_js_runtime::{Config, Runtime, ToolHost};
use serde_json::{Value, json};
use std::{sync::Arc, time::Instant};

struct Inventory;

impl ToolHost for Inventory {
    fn list_tools(&self, deadline: Instant) -> Result<Vec<Value>, String> {
        if Instant::now() >= deadline {
            return Err("deadline exceeded".into());
        }
        Ok(vec![json!({
            "name": "stock",
            "inputSchema": {
                "type": "object",
                "properties": {"item": {"type": "string"}},
                "required": ["item"],
                "additionalProperties": false
            }
        })])
    }

    fn call_tool(&self, name: &str, args: Value, deadline: Instant) -> Result<Value, String> {
        if Instant::now() >= deadline {
            return Err("deadline exceeded".into());
        }
        match (name, args["item"].as_str()) {
            ("stock", Some("tea")) => Ok(json!({
                "content": [{"type": "text", "text": "12"}]
            })),
            _ => Err("request denied".into()),
        }
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let policy = r#"
        package mcp.wasi
        default allow := false
        allow if { input.capability == "run_js" }
        allow if {
            input.capability == "mcp_tools"
            input.operation == "mcp_call_tool"
            input.server == "host"
            input.tool == "stock"
            input.arguments.item == "tea"
        }
    "#;
    let config = Config { policy: Some(policy.into()), ..Config::default() };
    let runtime = Runtime::with_tools(config, Arc::new(Inventory))?;
    let code = r#"
        const item = await mcp.callTool("host", "stock", { item: "tea" })
        console.log(item.content[0].text)
    "#;
    let result = runtime.call_tool("run_js", json!({"code": code}))?;
    let text = result["content"][0]["text"].as_str().ok_or("missing result")?;
    if result["isError"] == true {
        return Err(text.into());
    }
    let run: Value = serde_json::from_str(text)?;
    if let Some(error) = run["error"].as_str() {
        return Err(error.into());
    }
    println!("{}", run["output"].as_str().ok_or("missing output")?);
    Ok(())
}
```

Run `cargo run` from `inventory/`. Expect `12`. Change `"tea"` in the
JavaScript to `"coffee"` and run it again. The policy denies that request
before `Inventory::call_tool` runs.

The default `network` feature includes `ToolHost`. Leave `Config.servers`
unset when using callbacks. The host can reuse existing connections, and
the runtime opens no MCP connection for this example. To also expose
`host__stock` through `list_tools` and `call_tool`, grant
[`mcp_proxy` access](../reference/wasm-server.md#policy-inputs) for
`tools/list` and `tools/call`. Keep the `mcp_tools` invocation grant.

## Observe a live session

Use the default features of the source checkout. The initial registry
release predates the [live cell API](../reference/uniffi-bindings.md#live-cells-in-rust).
Use one `Arc<dyn CellSession>` per caller. Start with `Session::new(config)`.

1. Pass a `CellRequest` with the script and your correlation ID to
   `start`. Supply `None` for a local script. For tools, implement
   `CellHost` with the same explicit grants used above and pass the host
   with the request. Keep application-specific tool aliases in host code.
2. Call `wait` on a blocking thread. Forward each returned event once.
   On `Yielded`, wait again when ready. To interrupt an outstanding wait
   without stopping the script, call `preempt` on another thread.
3. For immediate messages between waits, forward `CellHost::notify`
   to your application's event queue and return `true`. Returning `false`
   leaves the message in the next observation.
4. Call `terminate` to stop one cell. Handle its returned observation.
   Pass the deadline and `CellContext::is_cancelled()` through to pending
   host operations. Call `shutdown` when closing the session.
5. Persist `snapshot()` in your own storage. Use `Session::restore(config,
   snapshot)` to open a new session with those values. Host operations
   and scripts are never replayed.

## Call from an asynchronous application

Use `runtime.list_tools_async().await` and
`runtime.call_tool_async("run_js", arguments).await`. Give each caller
a separate runtime to isolate [execution history and artifacts](../concepts/static-uniffi.md#what-an-embedded-runtime-keeps).

The callbacks run synchronously on the QuickJS worker. Pass the supplied
deadline through to your dispatcher, including waits for approvals and
network responses. Never wait for another request on the same worker.
Dropping the calling future cannot undo a tool call already in progress.
Keep private diagnostics in your application. Only put caller-safe text
in an MCP result with `isError: true`.

See the [Rust API reference](../reference/uniffi-bindings.md#quickjs-in-a-rust-host)
for constructors and return values.
