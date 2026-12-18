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

## Restore a QuickJS heap in a new runtime

Use a source checkout or pin a release candidate that includes the
[shared execution API](../reference/uniffi-bindings.md#rust-execution-api).
The initial `0.1.0` release predates it. For a checkout beside `inventory/`,
replace the runtime dependency with the following entry.

```toml
mcp-js-runtime = { path = "../mcp-js/mcp-js-runtime" }
```

Keep the default features. Replace `inventory/src/main.rs` with this
example. It gives two runtimes access to one caller's heap store.
Each runtime has independent execution history.

```rust
use mcp_js_runtime::{
    BlobStorage, Config, ExecutionRequest, ExecutionStatus, MemoryHeapStorage,
    OutputQuery, Runtime,
};
use std::{sync::Arc, time::Duration};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let storage: Arc<dyn BlobStorage> = Arc::new(MemoryHeapStorage::default());
    let first = Runtime::quickjs_with_storage(Config::default(), storage.clone())?;
    let id = first.submit_execution(ExecutionRequest {
        code: "globalThis.stock = {tea: 12}".into(),
        snapshot: true,
        ..Default::default()
    })?;
    let timeout = Duration::from_secs(5);
    assert_eq!(first.wait_execution(&id, timeout)?.status, ExecutionStatus::Completed);
    let heap = first.get_execution(&id)?.heap.ok_or("missing heap")?;
    drop(first);

    let second = Runtime::quickjs_with_storage(Config::default(), storage)?;
    let next = second.submit_execution(ExecutionRequest {
        code: "console.log(--globalThis.stock.tea)".into(),
        heap: Some(heap),
        ..Default::default()
    })?;
    assert_eq!(second.wait_execution(&next, timeout)?.status, ExecutionStatus::Completed);
    let output = second.get_execution_output(&next, OutputQuery::default())?;
    println!("{}", output.page.data);
    Ok(())
}
```

Run `cargo run`. Expect `11`. To create a different branch of the same
inventory, submit another script with the original heap ID. Restore loads
the saved data without repeating the first script's actions.

For persistence across process restarts, supply a durable `BlobStorage`
implementation and save the heap ID with the caller's application data.
Give each caller a separate storage namespace. For a custom QuickJS policy,
grant `run_js`, `save_heap`, `restore_heap`, `get_execution` and
`get_execution_output` as needed.

## Observe and cancel a running script

Use the same `Runtime` methods with QuickJS or a native V8 engine's
`as_runtime()` handle. Use console output for portable scripts.

1. Keep the ID returned by `submit_execution`. Call `wait_execution` on
   a blocking thread and process the new events in each observation.
   On `ExecutionStatus::Yielded`, wait again when ready.
2. To wake a wait while leaving the script running, call
   `preempt_execution(&id)` from a clone of the runtime on another thread.
3. To stop the script, call `cancel_execution(&id)`. Let the waiter
   consume the terminal observation. Check `get_execution(&id)` for
   the retained result. Cancellation cannot undo dispatched I/O.

For QuickJS, use `execution.emit(value)` to produce an event and
`execution.yield()` to end the current observation. To receive
`execution.notify(value)` between waits, implement `ExecutionHost` and
pass it in `ExecutionRequest.host` with an explicit tool policy. Return
`true` from `notify` after forwarding the event to your application or
`false` to leave it in the next observation. Propagate the deadline and
`ExecutionContext::is_cancelled()` to pending tool calls.

## Call from an asynchronous application

Use `runtime.list_tools_async().await` and
`runtime.call_tool_async("run_js", arguments).await`. For a typed submission,
await `runtime.submit_execution_async(request)` and move subsequent
`wait_execution` calls to a blocking thread. Give each caller
a separate runtime to isolate [execution history and artifacts](../concepts/static-uniffi.md#what-an-embedded-runtime-keeps).

The callbacks run synchronously on the QuickJS worker. Pass the supplied
deadline through to your dispatcher, including waits for approvals and
network responses. Never wait for another request on the same worker.
Dropping the calling future cannot undo a tool call already in progress.
Keep private diagnostics in your application. Only put caller-safe text
in an MCP result with `isError: true`.

See the [Rust API reference](../reference/uniffi-bindings.md#quickjs-in-a-rust-host)
for constructors and return values.
