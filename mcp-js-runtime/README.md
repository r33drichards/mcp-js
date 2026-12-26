# mcp-js-runtime

Run JavaScript and TypeScript inside a Rust application. QuickJS runs on
a worker thread. Use the same runtime to look up an execution by ID,
retrieve a saved artifact or call a tool on a downstream MCP server.
The native build needs a Rust toolchain and a C compiler. It runs without
V8, UniFFI, a Wasm SDK or a separate mcp-js process.

## Run a script

Add these entries under `[dependencies]` in your project's `Cargo.toml`.

```toml
mcp-js-runtime = "0.25.0"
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

## Submit an execution and restore its heap

Keep the default `network` feature enabled and use a native or
thread-capable WASIX host.

Submit a script and keep its execution ID to observe progress. After the
script finishes, use the heap ID from its record to start another run
with the saved data.

```rust
# #[cfg(feature = "network")]
# fn example() -> Result<(), Box<dyn std::error::Error>> {
use mcp_js_runtime::{Config, Event, ExecutionRequest, ExecutionStatus, Runtime};
use std::time::Duration;

let runtime = Runtime::quickjs(Config::default())?;
let id = runtime.submit_execution(ExecutionRequest {
    code: "globalThis.count = 41; execution.yield()".into(),
    snapshot: true,
    ..Default::default()
})?;
let wait = Duration::from_secs(5);
assert_eq!(runtime.wait_execution(&id, wait)?.status, ExecutionStatus::Yielded);
assert_eq!(runtime.wait_execution(&id, wait)?.status, ExecutionStatus::Completed);
let heap = runtime.get_execution(&id)?.heap.ok_or("missing heap")?;

let next = runtime.submit_execution(ExecutionRequest {
    code: "console.log(++globalThis.count)".into(),
    heap: Some(heap),
    ..Default::default()
})?;
let result = runtime.wait_execution(&next, wait)?;
assert_eq!(result.status, ExecutionStatus::Completed);
assert_eq!(result.output, [Event::Text("42".into())]);
# Ok(())
# }
# fn main() {
#     #[cfg(feature = "network")]
#     example().unwrap();
# }
```

QuickJS saves supported data reachable from new properties of `globalThis`.
Functions, module-local bindings and running tasks cannot be restored.
Use `Runtime::quickjs_with_storage(config, storage)` with an
`Arc<dyn BlobStorage>` to choose where snapshots live. Give unrelated
callers separate stores or isolated namespaces.

Native applications can pass `Engine::as_runtime()` from the V8 server
to the same Rust execution code. V8 uses its configured heap store and
its own snapshot format. Both engines support `execution.emit(value)`,
`execution.notify(value)` and `execution.yield()` in typed submissions.

## Give one script access to application tools

Set `ExecutionRequest.host` to `Some(Arc::new(your_host))` and `call_id` to
the application's request ID. Implement `ExecutionHost` to list the tools
this caller may use, handle guest calls such as
`await mcp.callTool("host", "stock", {item: "tea"})` and optionally
receive notifications between waits. Honor the deadline and cancellation
signal in each callback's `ExecutionContext`.

QuickJS requires an explicit policy and no other tool source. Native V8
requires an authorizing `mcp_tools` policy. The supplied host is the only
tool source for that execution. A saved heap never retains the host.

## License

AGPL-3.0-only. Review the [license](https://github.com/r33drichards/mcp-js/blob/main/LICENSE)
and [third-party notices](https://docs.rs/crate/mcp-js-runtime/0.25.0/source/THIRD_PARTY_NOTICES.txt) before distributing
the application or offering a network service.

## Authenticated fetch in embedded QuickJS

With the network feature, configure an exact origin grant and a separate header
rule. This example uses the checkout containing the new API. The embedding
application supplies the secret. Guest code can call
`await fetch("https://api.example.org/items")` without receiving the key.

```rust,no_run
# #[cfg(feature = "network")]
# {
use mcp_js_runtime::{Config, FetchCredential, FetchHeader, Runtime};

let origin = "https://api.example.org";
let runtime = Runtime::quickjs(Config {
    fetch: Some(origin.into()),
    policy: Some(r#"package mcp.wasi
default allow := false
allow if { input.capability == "run_js" }
allow if { input.capability == "fetch"; input.method == "GET"; input.url_parsed.path == "/items" }
"#.into()),
    fetch_headers: vec![FetchHeader {
        origin: origin.into(),
        methods: vec!["GET".into()],
        header: "X-Api-Key".into(),
        credential: FetchCredential::Static {
            value: std::env::var("API_KEY").unwrap(),
            override_existing: true,
        },
    }],
    ..Config::default()
}).unwrap();
# }
```

Only HTTPS and loopback HTTP origins accept credentials. Rules run in order
after policy approval. An empty methods list matches any supported method.
Use policy to deny other operations. A rule by itself only determines when
to inject a header. Static replacement clears all existing values for that
name. Set `override_existing: false` to preserve a caller value.

For OAuth, use header `Authorization` and
`FetchCredential::OAuth { token_url, client_id, client_secret, scope }`.
The host uses client credentials with `client_secret_post` and caches
the bearer within the execution. A caller-supplied header suppresses OAuth.
The token endpoint does not need a guest grant. Fetch rules never apply to
token requests, imports or MCP calls. Redirects are never followed. Only grant
access to trusted endpoints because a service can echo credentials back.
