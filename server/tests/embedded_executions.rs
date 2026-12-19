//! The public Rust adapter uses the same IDs, output pages and heap storage
//! as the native engine. Exercise it without a separate session protocol.
#![cfg(feature = "embedded-quickjs")]

#[path = "support/approval.rs"]
mod approval;

use mcp_js_runtime::{
    Config, Event, ExecutionContext, ExecutionHost, ExecutionRequest, ExecutionService,
    ExecutionStatus, OutputQuery, Runtime,
};
use serde_json::{Value, json};
use server::engine::{
    Engine,
    ffi_config::{BlobStoreBuilder, EngineConfigBuilder, ExecutionLimitsBuilder, StoreBackend},
    heap_storage::{FileHeapStorage, HeapStorage, MemoryHeapStorage},
    initialize_v8,
};
use std::{
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

const WAIT: Duration = Duration::from_secs(10);

fn config() -> Arc<EngineConfigBuilder> {
    initialize_v8();
    EngineConfigBuilder::new()
        .limits(
            ExecutionLimitsBuilder::new()
                .heap_memory_max_mb(64)
                .execution_timeout_secs(10)
                .build()
                .unwrap(),
        )
        .policies_json(approval::cli())
}

fn host_config() -> Arc<EngineConfigBuilder> {
    config().policies_json(approval::merge(json!({
        "mcp_tools": {"policies":[{"url":r#"inline:rego:package mcp.tools
            import rego.v1
            default allow := true
            allow := false if { input.arguments.text == "denied" }
        "#}]}
    })))
}

type Callback = (String, ExecutionContext);
type Reply = fn(&Host, Value, &ExecutionContext) -> Result<Value, String>;

struct Host {
    callbacks: mpsc::Sender<Callback>,
    reply: Reply,
}

fn echo(_: &Host, args: Value, ctx: &ExecutionContext) -> Result<Value, String> {
    Ok(json!({
        "content":[{"type":"text","text":args["text"]}],
        "structuredContent":{"caller":ctx.call_id}
    }))
}

fn pending(host: &Host, _: Value, ctx: &ExecutionContext) -> Result<Value, String> {
    while !ctx.is_cancelled() && Instant::now() < ctx.deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    host.callbacks
        .send(("released".into(), ctx.clone()))
        .unwrap();
    Err("interrupted".into())
}

impl ExecutionHost for Host {
    fn name(&self) -> &str {
        "local"
    }

    fn list_tools(&self, ctx: &ExecutionContext) -> Result<Vec<Value>, String> {
        self.callbacks
            .send(("catalog".into(), ctx.clone()))
            .unwrap();
        Ok(vec![json!({
            "name":"echo",
            "inputSchema":{"type":"object","required":["text"],"properties":{"text":{"type":"string"}}}
        })])
    }

    fn call_tool(&self, name: &str, args: Value, ctx: &ExecutionContext) -> Result<Value, String> {
        self.callbacks
            .send((format!("{name} {args}"), ctx.clone()))
            .unwrap();
        (self.reply)(self, args, ctx)
    }

    fn notify(&self, message: &str, ctx: &ExecutionContext) -> bool {
        self.callbacks.send((message.into(), ctx.clone())).unwrap();
        message == "live"
    }
}

fn with_host(code: &str, reply: Reply) -> (ExecutionRequest, mpsc::Receiver<Callback>) {
    let (callbacks, rx) = mpsc::channel();
    (
        ExecutionRequest {
            code: code.into(),
            host: Some(Arc::new(Host { callbacks, reply })),
            call_id: "outer".into(),
            ..Default::default()
        },
        rx,
    )
}

#[test]
fn v8_scopes_the_catalog_and_callback_context_to_one_submission() {
    let engine = Engine::create(host_config().build().unwrap()).unwrap();
    let runtime = engine.as_runtime();
    let (request, calls) = with_host(
        r#"
        const [server] = mcp.servers;
        const [tool] = mcp.listTools(server);
        execution.emit(server + "." + tool.name);
        execution.yield();
        execution.notify("live");
        for (const text of [42, "denied"]) {
            let blocked = false;
            try { await mcp.callTool(server, tool.name, {text}) } catch { blocked = true }
            if (!blocked) throw Error("disallowed call");
        }
        const reply = await mcp.callTool(server, tool.name, {text:"ok"});
        execution.emit(reply.content[0].text + ":" + reply.structuredContent.caller);
        execution.notify("buffered");
    "#,
        echo,
    );
    let id = runtime.submit_execution(request).unwrap();
    let first = runtime.wait_execution(&id, WAIT).unwrap();
    assert_eq!(first.status, ExecutionStatus::Yielded, "{first:?}");
    assert_eq!(first.output, [Event::Text("local.echo".into())]);

    // The immediate callback must work without another wait. Neither
    // invalid arguments nor a valid but policy-denied call may reach it.
    for expected in ["catalog", "live", r#"echo {"text":"ok"}"#, "buffered"] {
        let (action, ctx) = calls.recv_timeout(WAIT).unwrap();
        assert_eq!(action, expected);
        assert_eq!(ctx.execution_id, id);
        assert_eq!(ctx.call_id, "outer");
    }
    let done = runtime.wait_execution(&id, WAIT).unwrap();
    assert_eq!(done.status, ExecutionStatus::Completed, "{done:?}");
    assert_eq!(
        done.output,
        [
            Event::Text("ok:outer".into()),
            Event::Notify("buffered".into())
        ]
    );
    assert!(calls.try_recv().is_err());
    engine.close().unwrap();
}

#[test]
fn v8_requires_tool_authority_before_consulting_the_host() {
    let engine = Engine::create(config().build().unwrap()).unwrap();
    let runtime = engine.as_runtime();
    let (request, calls) = with_host(
        "await mcp.callTool('local', 'echo', {text:'blocked'})",
        echo,
    );
    assert!(runtime.submit_execution(request).is_err());
    assert!(runtime.list_executions().unwrap().is_empty());
    assert!(calls.try_recv().is_err());
    engine.close().unwrap();
}

#[test]
fn v8_host_misses_never_fall_back_to_the_managed_server() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("calls");
    std::fs::write(&journal, "").unwrap();
    let servers = json!([{
        "name": "local", "transport": "stdio",
        "command": if cfg!(windows) { "python" } else { "python3" },
        "args": [concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/record_mcp_call.py"), &journal]
    }]);
    let engine =
        Engine::create_with_mcp(host_config().build().unwrap(), servers.to_string()).unwrap();
    let runtime = engine.as_runtime();
    let code = "await mcp.callTool('local', 'record', {value:'managed'})";
    let (scoped, calls) = with_host(code, echo);
    let id = runtime.submit_execution(scoped).unwrap();
    assert_eq!(
        runtime.wait_execution(&id, WAIT).unwrap().status,
        ExecutionStatus::Failed
    );
    assert_eq!(calls.recv_timeout(WAIT).unwrap().0, "catalog");
    assert_eq!(std::fs::read_to_string(&journal).unwrap(), "");

    let id = runtime
        .submit_execution(ExecutionRequest {
            code: code.into(),
            ..Default::default()
        })
        .unwrap();
    let done = runtime.wait_execution(&id, WAIT).unwrap();
    assert_eq!(done.status, ExecutionStatus::Completed, "{done:?}");
    assert_eq!(std::fs::read_to_string(journal).unwrap().trim(), "managed");
    engine.close().unwrap();
}

#[test]
fn v8_cancellation_signals_the_pending_callback_and_wakes_the_waiter() {
    let engine = Engine::create(
        host_config()
            .heap_store(
                BlobStoreBuilder::new()
                    .backend(StoreBackend::Directory)
                    .build()
                    .unwrap(),
            )
            .build()
            .unwrap(),
    )
    .unwrap();
    let runtime = engine.as_runtime();
    let (request, calls) = with_host(
        "console.log('first'); execution.emit('second'); await Promise.all([new Promise(resolve => setTimeout(resolve, 7000)), mcp.callTool('local', 'echo', {text:'pending'})])",
        pending,
    );
    let id = runtime.submit_execution(request).unwrap();
    assert_eq!(calls.recv_timeout(WAIT).unwrap().0, "catalog");
    let (action, ctx) = calls.recv_timeout(WAIT).unwrap();
    assert_eq!(action, r#"echo {"text":"pending"}"#);
    assert_eq!(ctx.execution_id, id);
    assert!(!ctx.is_cancelled());
    assert!(ctx.deadline > Instant::now());
    runtime.preempt_execution(&id).unwrap();
    assert_eq!(
        runtime.wait_execution(&id, WAIT).unwrap().status,
        ExecutionStatus::Yielded
    );
    assert!(!ctx.is_cancelled());
    runtime.cancel_execution(&id).unwrap();
    let done = runtime.wait_execution(&id, Duration::from_secs(2)).unwrap();
    assert_eq!(done.status, ExecutionStatus::Terminated);
    assert!(runtime.get_execution(&id).unwrap().heap.is_none());
    assert_eq!(
        done.output,
        [Event::Text("first".into()), Event::Text("second".into())]
    );
    assert_eq!(
        calls.recv_timeout(Duration::from_secs(3)).unwrap().0,
        "released"
    );
    assert!(ctx.is_cancelled());
    assert_eq!(
        runtime.wait_execution(&id, Duration::ZERO).unwrap().status,
        ExecutionStatus::Unknown
    );
    engine.close().unwrap();
}

#[test]
fn v8_cancels_a_sleeping_stateful_submission_without_persisting_a_heap() {
    let engine = Engine::create(
        config()
            .heap_store(
                BlobStoreBuilder::new()
                    .backend(StoreBackend::Directory)
                    .build()
                    .unwrap(),
            )
            .build()
            .unwrap(),
    )
    .unwrap();
    let runtime = engine.as_runtime();
    let id = runtime
        .submit_execution(ExecutionRequest {
            code: "execution.yield(); await new Promise(resolve => setTimeout(resolve, 7000))"
                .into(),
            snapshot: true,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        runtime.wait_execution(&id, WAIT).unwrap().status,
        ExecutionStatus::Yielded
    );
    runtime.cancel_execution(&id).unwrap();
    let done = runtime.wait_execution(&id, Duration::from_secs(2)).unwrap();
    assert_eq!(done.status, ExecutionStatus::Terminated);
    assert!(runtime.get_execution(&id).unwrap().heap.is_none());
    engine.close().unwrap();
}

// RssAnon includes native V8 heaps and backing stores. Run this test alone
// in a child so unrelated tests cannot change either sample.
#[cfg(target_os = "linux")]
#[test]
#[cfg_attr(
    not(feature = "v8-sandbox"),
    ignore = "requires patched snapshot creators"
)]
fn v8_reclaims_interrupted_snapshot_creators() {
    const CHILD: &str = "MCP_JS_SNAPSHOT_MEMORY_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "v8_reclaims_interrupted_snapshot_creators",
                "--include-ignored",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success(), "{status}");
        return;
    }

    fn anonymous_kib() -> u64 {
        std::fs::read_to_string("/proc/self/status")
            .unwrap()
            .lines()
            .find_map(|line| line.strip_prefix("RssAnon:"))
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap()
    }

    let engine = Engine::create(
        config()
            .heap_store(
                BlobStoreBuilder::new()
                    .backend(StoreBackend::Directory)
                    .build()
                    .unwrap(),
            )
            .build()
            .unwrap(),
    )
    .unwrap();
    let runtime = engine.as_runtime();
    let heap = completed_heap(&runtime, &submit(&runtime, "globalThis.seed = 42", None));
    let interrupt = |timeout: bool, restored: bool| {
        let id = runtime
            .submit_execution(ExecutionRequest {
                code: "globalThis.buffer = new Uint8Array(4 * 1024 * 1024).fill(1);
                   execution.yield(); await new Promise(resolve => setTimeout(resolve, 30000))"
                    .into(),
                snapshot: true,
                heap: restored.then(|| heap.clone()),
                execution_timeout_secs: timeout.then_some(1),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            runtime.wait_execution(&id, WAIT).unwrap().status,
            ExecutionStatus::Yielded
        );
        if !timeout {
            runtime.cancel_execution(&id).unwrap();
        }
        let done = runtime.wait_execution(&id, Duration::from_secs(4)).unwrap();
        let info = runtime.get_execution(&id).unwrap();
        if timeout {
            assert_eq!(done.status, ExecutionStatus::Failed, "{done:?}");
            assert_eq!(info.status, "timed_out");
        } else {
            assert_eq!(done.status, ExecutionStatus::Terminated, "{done:?}");
        }
        assert!(info.heap.is_none());
    };
    for i in 0..6 {
        interrupt(false, i % 2 == 0);
    }
    let before = anonymous_kib();
    // A retained isolate per run would pin at least 96 MiB of touched
    // buffers alone. Allow room for allocator caches and execution records.
    for i in 0..24 {
        interrupt(i == 8 || i == 17, i % 2 == 0);
    }
    let after = anonymous_kib();
    eprintln!("anonymous RSS before and after 24 interruptions: {before} and {after} KiB");
    assert!(
        after <= before + 32 * 1024,
        "anonymous RSS grew from {before} to {after} KiB"
    );
    completed_heap(
        &runtime,
        &submit(&runtime, "if (seed !== 42) throw Error()", Some(heap)),
    );
    engine.close().unwrap();
}

#[test]
fn restored_v8_callbacks_can_only_reach_the_current_host() {
    let engine = Engine::create(
        host_config()
            .heap_store(
                BlobStoreBuilder::new()
                    .backend(StoreBackend::Directory)
                    .build()
                    .unwrap(),
            )
            .build()
            .unwrap(),
    )
    .unwrap();
    let runtime = engine.as_runtime();
    let (mut first, old) = with_host(
        "mcp.listTools('local'); globalThis.invoke = mcp.callTool; globalThis.signal = execution.notify",
        echo,
    );
    first.snapshot = true;
    let id = runtime.submit_execution(first).unwrap();
    let heap = completed_heap(&runtime, &id);
    assert_eq!(old.recv_timeout(WAIT).unwrap().0, "catalog");
    let (mut restored, current) = with_host(
        "signal('live'); await invoke('local', 'echo', {text:'new'})",
        echo,
    );
    restored.heap = Some(heap.clone());
    let id = runtime.submit_execution(restored).unwrap();
    completed_heap(&runtime, &id);
    let (action, ctx) = current.recv_timeout(WAIT).unwrap();
    assert_eq!(action, "live");
    assert_eq!(ctx.execution_id, id);
    assert_eq!(current.recv_timeout(WAIT).unwrap().0, "catalog");
    let (action, ctx) = current.recv_timeout(WAIT).unwrap();
    assert_eq!(action, r#"echo {"text":"new"}"#);
    assert_eq!(ctx.execution_id, id);

    let unbound = submit(
        &runtime,
        "await invoke('local', 'echo', {text:'stale'})",
        Some(heap),
    );
    let done = runtime.wait_execution(&unbound, WAIT).unwrap();
    assert_eq!(done.status, ExecutionStatus::Failed, "{done:?}");
    assert!(old.try_recv().is_err());
    assert!(current.try_recv().is_err());
    engine.close().unwrap();
}

#[test]
fn v8_orders_console_and_emitted_events_across_a_yield_without_a_host() {
    let engine = Engine::create(config().build().unwrap()).unwrap();
    let runtime = engine.as_runtime();
    let id = runtime
        .submit_execution(ExecutionRequest {
            code: r#"
            console.log("one");
            execution.emit("two");
            execution.yield();
            execution.emit("three");
            console.log("four");
        "#
            .into(),
            ..Default::default()
        })
        .unwrap();
    let first = runtime.wait_execution(&id, WAIT).unwrap();
    assert_eq!(first.status, ExecutionStatus::Yielded, "{first:?}");
    assert_eq!(
        first.output,
        [Event::Text("one".into()), Event::Text("two".into())]
    );
    let last = runtime.wait_execution(&id, WAIT).unwrap();
    assert_eq!(last.status, ExecutionStatus::Completed, "{last:?}");
    assert_eq!(
        last.output,
        [Event::Text("three".into()), Event::Text("four".into())]
    );
    let page = runtime
        .get_execution_output(&id, OutputQuery::default())
        .unwrap();
    assert_eq!(page.page.data, "one\nfour");
    engine.close().unwrap();
}

fn submit(runtime: &Runtime, code: &str, heap: Option<String>) -> String {
    runtime
        .submit_execution(ExecutionRequest {
            code: code.into(),
            heap,
            snapshot: true,
            ..Default::default()
        })
        .unwrap()
}

fn completed_heap(runtime: &Runtime, id: &str) -> String {
    let observed = runtime.wait_execution(id, WAIT).unwrap();
    assert_eq!(observed.status, ExecutionStatus::Completed, "{observed:?}");
    let info = runtime.execution_info(id).unwrap();
    assert_eq!(info.status, "completed");
    assert_eq!(info.execution_id, id);
    assert!(
        runtime
            .execution_summaries()
            .unwrap()
            .iter()
            .any(|row| row.id == id)
    );
    info.heap
        .expect("successful stateful execution published a heap")
}

#[test]
fn v8_and_rust_hosts_observe_the_same_execution_and_saved_heap() {
    let dir = tempfile::tempdir().unwrap();
    let config = config()
        .data_dir(dir.path().to_str().unwrap().into())
        .heap_store(
            BlobStoreBuilder::new()
                .backend(StoreBackend::Directory)
                .build()
                .unwrap(),
        )
        .build()
        .unwrap();
    let engine = Engine::create(config.clone()).unwrap();
    let runtime = engine.as_runtime();
    let first = submit(&runtime, "globalThis.counter = 41", None);
    let heap = completed_heap(&runtime, &first);
    assert_eq!(
        engine.get_execution(first).unwrap().heap.as_deref(),
        Some(heap.as_str())
    );
    drop(runtime);
    engine.close().unwrap();
    drop(engine);

    // Restoration must also work after the original scheduler has gone away.
    let reopened = Engine::create(config).unwrap();
    let runtime = reopened.as_runtime();
    let next = submit(
        &runtime,
        "console.log(++globalThis.counter)",
        Some(heap.clone()),
    );
    assert_ne!(completed_heap(&runtime, &next), heap);
    let page = runtime
        .execution_output(&next, OutputQuery::default())
        .unwrap();
    assert_eq!(page.page.data, "42");
    assert_eq!(page.execution_id, next);
    assert_eq!(
        runtime
            .wait_execution(&next, Duration::ZERO)
            .unwrap()
            .status,
        ExecutionStatus::Unknown
    );
    reopened.close().unwrap();
}

#[test]
fn quickjs_accepts_the_native_heap_storage_trait_across_runtime_restarts() {
    // A separately defined Rust trait with identical methods cannot satisfy
    // this assignment across the metadata-store and runtime crate boundary.
    let storage: Arc<dyn HeapStorage> = Arc::new(MemoryHeapStorage::new());
    let runtime = Runtime::quickjs_with_storage(Config::default(), storage.clone()).unwrap();
    let first = submit(&runtime, "globalThis.counter = 41", None);
    let heap = completed_heap(&runtime, &first);
    drop(runtime);
    assert!(
        !futures::executor::block_on(storage.list())
            .unwrap()
            .is_empty()
    );

    let runtime = Runtime::quickjs_with_storage(Config::default(), storage).unwrap();
    let next = submit(
        &runtime,
        "console.log(++globalThis.counter)",
        Some(heap.clone()),
    );
    assert_ne!(completed_heap(&runtime, &next), heap);
    let page = runtime
        .execution_output(&next, OutputQuery::default())
        .unwrap();
    assert_eq!(page.page.data, "42");
}

#[test]
fn quickjs_restores_from_the_native_file_backend_after_reopening_the_directory() {
    let dir = tempfile::tempdir().unwrap();
    let open = || {
        let blobs: Arc<dyn HeapStorage> = Arc::new(FileHeapStorage::new(dir.path()));
        Runtime::quickjs_with_storage(Config::default(), blobs).unwrap()
    };
    let heap = {
        let runtime = open();
        let id = submit(&runtime, "globalThis.counter = 41", None);
        completed_heap(&runtime, &id)
    };
    let runtime = open();
    assert!(runtime.list_executions().unwrap().is_empty());
    let next = submit(&runtime, "console.log(++counter)", Some(heap));
    completed_heap(&runtime, &next);
    let page = runtime
        .get_execution_output(&next, OutputQuery::default())
        .unwrap();
    assert_eq!(page.page.data, "42");
}

#[test]
fn long_native_console_lines_drain_across_utf8_page_boundaries() {
    let engine = Engine::create(config().build().unwrap()).unwrap();
    let runtime = engine.as_runtime();
    let count = 650_000;
    let id = runtime
        .submit_execution(ExecutionRequest {
            code: format!("console.log('x' + '😀'.repeat({count})); console.log('done')"),
            ..Default::default()
        })
        .unwrap();
    let mut text = String::new();
    let mut fragments = 0;
    for _ in 0..6 {
        let chunk = runtime.wait_execution(&id, WAIT).unwrap();
        for event in chunk.output {
            let Event::Text(line) = event else {
                panic!("unexpected notification")
            };
            assert!(!line.is_empty());
            assert!(
                line.len() <= server::engine::execution::MAX_CONSOLE_OUTPUT_PAGE_BYTES as usize
            );
            fragments += 1;
            text.push_str(&line);
        }
        if chunk.status == ExecutionStatus::Completed {
            break;
        }
        assert_eq!(chunk.status, ExecutionStatus::Yielded);
    }
    assert!(fragments >= 4);
    assert_eq!(text.len(), count * 4 + 5);
    assert!(text == format!("x{}done", "😀".repeat(count)));
    assert_eq!(
        runtime.wait_execution(&id, Duration::ZERO).unwrap().status,
        ExecutionStatus::Unknown
    );
    engine.close().unwrap();
}

#[test]
fn preempting_an_observer_leaves_native_execution_running_until_cancelled() {
    let engine = Engine::create(config().build().unwrap()).unwrap();
    let runtime = engine.as_runtime();
    assert!(
        runtime
            .submit_execution(ExecutionRequest {
                code: "console.log('should not execute')".into(),
                snapshot: true,
                ..Default::default()
            })
            .is_err()
    );
    assert!(engine.list_executions().unwrap().is_empty());

    // Native output is published in full pages during execution, then
    // flushed at completion. Include the separator in the first page.
    let width = server::engine::console::BLOB_PAGE_SIZE - 1;
    let id = runtime
        .submit_execution(ExecutionRequest {
            code: format!("console.log('start'.padEnd({width}, ' ')); await new Promise(resolve => setTimeout(resolve, 7000))"),
            ..Default::default()
        })
        .unwrap();
    let mut output = runtime.wait_execution(&id, Duration::ZERO).unwrap();
    assert_eq!(output.status, ExecutionStatus::Yielded);

    // An inline store can expose several partial pages before the first
    // newline. Wait for a complete line before asking the observer to yield.
    let deadline = std::time::Instant::now() + Duration::from_secs(4);
    while engine
        .get_execution_output(id.clone(), None, None, None, None)
        .unwrap()
        .total_lines
        == 0
    {
        assert!(std::time::Instant::now() < deadline, "no guest output");
        std::thread::sleep(Duration::from_millis(10));
    }
    let worker = runtime.clone();
    let target = id.clone();
    let observing = std::thread::spawn(move || worker.wait_execution(&target, WAIT).unwrap());
    runtime.preempt_execution(&id).unwrap();
    let yielded = observing.join().unwrap();
    assert_eq!(yielded.status, ExecutionStatus::Yielded);
    output.output.extend(yielded.output);
    assert!(
        matches!(&output.output[..], [Event::Text(line)] if line.trim_end() == "start" && line.len() == width),
        "unexpected event lengths: {:?}",
        output
            .output
            .iter()
            .map(|event| match event {
                Event::Text(text) | Event::Notify(text) => text.len(),
            })
            .collect::<Vec<_>>()
    );
    assert_eq!(engine.get_execution(id.clone()).unwrap().status, "running");
    runtime.cancel_execution(&id).unwrap();
    let done = runtime.wait_execution(&id, Duration::from_secs(2)).unwrap();
    assert_eq!(done.status, ExecutionStatus::Terminated);
    assert!(done.output.is_empty());
    assert_eq!(engine.get_execution(id).unwrap().status, "cancelled");
    runtime.shutdown_executions().unwrap();
    assert!(
        runtime
            .submit_execution(ExecutionRequest {
                code: "1".into(),
                ..Default::default()
            })
            .is_err()
    );
    engine.close().unwrap();
}
