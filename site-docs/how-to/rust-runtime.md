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
mcp-js-runtime = "0.25.0"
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

## Supply tools for one execution

Use `ExecutionHost` when the caller's tools, approvals or notification
destination vary by request. Both QuickJS and V8 call this Rust object
for one submitted script. The host can keep credentials in the application
and return just the inventory count to JavaScript.

Keep the default features for
[per-execution callbacks](../reference/uniffi-bindings.md#per-execution-host-callbacks-and-events).
Add the following code above `fn main` in the
[inventory example](#reuse-the-applications-tools). It reuses the existing
catalog and dispatcher and sends notifications to the application.

```rust
use mcp_js_runtime::{ExecutionContext, ExecutionHost, ExecutionRequest, ExecutionStatus};
use std::time::Duration;

impl ExecutionHost for Inventory {
    fn list_tools(&self, ctx: &ExecutionContext) -> Result<Vec<Value>, String> {
        if ctx.is_cancelled() {
            return Err("cancelled".into());
        }
        ToolHost::list_tools(self, ctx.deadline)
    }

    fn call_tool(&self, name: &str, args: Value, ctx: &ExecutionContext) -> Result<Value, String> {
        if ctx.is_cancelled() {
            return Err("cancelled".into());
        }
        ToolHost::call_tool(self, name, args, ctx.deadline)
    }

    fn notify(&self, message: &str, ctx: &ExecutionContext) -> bool {
        if ctx.is_cancelled() || Instant::now() >= ctx.deadline {
            return false;
        }
        eprintln!("{} ({}) {message:?}", ctx.call_id, ctx.execution_id);
        true
    }
}
```

Keep `main` through the line that creates `config`. Replace the rest of
`main` with the following code. QuickJS uses the same explicit policy
as before. Leave `Config.servers` unset and construct the runtime without
a runtime-wide `ToolHost`.

```rust
    let runtime = Runtime::quickjs(config)?;
    let id = runtime.submit_execution(ExecutionRequest {
        call_id: "order-42".into(),
        host: Some(Arc::new(Inventory)),
        code: r#"
            execution.notify("Checking tea")
            execution.yield()
            const stock = await mcp.callTool("host", "stock", {item: "tea"})
            execution.emit(stock.content[0].text)
        "#.into(),
        ..Default::default()
    })?;
    loop {
        let result = runtime.wait_execution(&id, Duration::from_secs(5))?;
        for event in result.output {
            println!("{event:?}");
        }
        match result.status {
            ExecutionStatus::Yielded => continue,
            ExecutionStatus::Completed => return Ok(()),
            status => return Err(format!("{status:?} {:?}", result.error).into()),
        }
    }
}
```

Run `cargo run`. Expect a notification with `order-42` and the generated
execution ID on stderr, then `Text("12")` on stdout. Returning `true` from
`notify` prevents the next wait from delivering the notification again.

For native V8, use `let runtime = engine.as_runtime();` with the server's
`embedded-quickjs` feature. For a long-lived host that saves heaps, run
`python3 scripts/prepare-v8-sandbox.py` from the repository root and build
inside `.v8-sandbox` with both `v8-sandbox` and `embedded-quickjs`. This
build releases the isolate when a stateful execution fails, times out or
is cancelled. Only successful executions publish a heap. The standalone
and legacy builds use unpatched dependencies that can retain an isolate
after cancellation.

Keep your existing engine permissions and add a grant for this guest call to the
[host policy map](../reference/uniffi-bindings.md#host-policy-construction).

```json
{
  "mcp_tools": {
    "pre": [{
      "url": "inline:js:function pre(i) { return {allow: i.operation === 'mcp_call_tool' && i.server === 'host' && i.tool === 'stock' && i.arguments?.item === 'tea'} }"
    }]
  }
}
```

The submission and callbacks stay the same. The supplied host is the
only tool source for this execution. A missing tool never falls back to
a managed MCP server. Supply the host again when restoring a heap.

## Restore a QuickJS heap in a new runtime

Use the same [execution API checkout](#supply-tools-for-one-execution)
and replace `inventory/src/main.rs` with the following example.
It gives two runtimes access to one caller's heap store.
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
`as_runtime()` handle.

1. Keep the ID returned by `submit_execution`. Call `wait_execution` on
   a blocking thread and process the new events in each observation.
   On `ExecutionStatus::Yielded`, wait again when ready.
2. To wake a wait while leaving the script running, call
   `preempt_execution(&id)` from a clone of the runtime on another thread.
3. To stop the script, call `cancel_execution(&id)`. Let the waiter
   consume the terminal observation. Check `get_execution(&id)` for
   the retained result. Cancellation cannot undo dispatched I/O.

Use `execution.emit(value)` to produce a text event and `execution.yield()`
to end the current observation while the guest keeps running. For output
that must remain available through `get_execution_output`, use `console.log`.

## Call from an asynchronous application

Use `runtime.list_tools_async().await` and
`runtime.call_tool_async("run_js", arguments).await`. For a typed submission,
await `runtime.submit_execution_async(request)` and move subsequent
`wait_execution` calls to a blocking thread. Give each caller
a separate runtime to isolate [execution history and artifacts](../concepts/static-uniffi.md#what-an-embedded-runtime-keeps).

Host callbacks run synchronously on worker threads and can overlap.
Pass `ExecutionContext.deadline` and the cancellation signal through to
your dispatcher. Check `ctx.is_cancelled()` during waits for approvals and
network responses. Never wait for the execution that called you.
Dropping the calling future cannot undo a tool call already in progress.
Keep private diagnostics in your application. Only put caller-safe text
in an MCP result with `isError: true`.

See the [Rust API reference](../reference/uniffi-bindings.md#quickjs-in-a-rust-host)
for constructors and return values.
