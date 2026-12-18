//! Live submission and persisted heaps through the public Rust execution API.
#![cfg(feature = "network")]

use async_trait::async_trait;
use futures::executor::block_on;
use mcp_js_runtime::{
    BlobStorage, Config, Event, ExecutionContext, ExecutionHost, ExecutionRequest, ExecutionStatus,
    MemoryHeapStorage, Observation, OutputQuery, Runtime, Submit,
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, mpsc},
    thread,
    time::{Duration, Instant},
};

const WAIT: Duration = Duration::from_secs(5);
const POLICY: &str = r#"
package mcp.wasi
default allow := false
allow if { input.capability in {
    "run_js", "get_execution", "get_execution_output", "list_executions",
    "cancel_execution", "save_heap", "restore_heap"
} }
allow if {
    input.capability == "mcp_tools"
    input.operation == "mcp_call_tool"
    input.server == "host"
    input.tool == "echo"
}
"#;

fn config() -> Config {
    Config {
        policy: Some(POLICY.into()),
        ..Default::default()
    }
}

fn runtime() -> Runtime {
    Runtime::quickjs(config()).unwrap()
}

fn request(code: &str) -> ExecutionRequest {
    ExecutionRequest {
        code: code.into(),
        call_id: "outer-call".into(),
        ..Default::default()
    }
}

fn wait(runtime: &Runtime, id: &str) -> Observation {
    runtime.wait_execution(id, WAIT).unwrap()
}

fn tool(runtime: &Runtime, name: &str, args: Value) -> Value {
    let reply = runtime.call_tool(name, args).unwrap();
    serde_json::from_str(reply["content"][0]["text"].as_str().unwrap()).unwrap()
}

struct Echo(mpsc::Sender<ExecutionContext>);

impl ExecutionHost for Echo {
    fn list_tools(&self, _: &ExecutionContext) -> Result<Vec<Value>, String> {
        Ok(vec![json!({
            "name": "echo",
            "inputSchema": {
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"]
            }
        })])
    }

    fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        ctx: &ExecutionContext,
    ) -> Result<Value, String> {
        assert_eq!(name, "echo");
        self.0.send(ctx.clone()).unwrap();
        if arguments["text"] == "block" {
            let limit = Instant::now() + WAIT;
            while !ctx.is_cancelled() && Instant::now() < limit {
                thread::sleep(Duration::from_millis(2));
            }
            return Err("interrupted".into());
        }
        Ok(json!({"content": [{"type": "text", "text": arguments["text"]}]}))
    }
}

#[test]
fn yield_then_restore_in_another_runtime_without_replaying_the_tool_call() {
    let storage: Arc<dyn BlobStorage> = Arc::new(MemoryHeapStorage::default());
    let first = Runtime::quickjs_with_storage(config(), storage.clone()).unwrap();
    let (tx, calls) = mpsc::channel();
    let source = r#"
        const local = true;
        execution.emit("before");
        execution.yield();
        const reply = await mcp.callTool("host", "echo", {text: "after"});
        const value: string = reply.content[0].text;
        globalThis.saved = {value};
        saved.self = saved;
        execution.emit(value);
        execution.notify("saved");
    "#;
    let id = block_on(first.submit_execution_async(ExecutionRequest {
        snapshot: true,
        host: Some(Arc::new(Echo(tx))),
        ..request(source)
    }))
    .unwrap();
    let before = wait(&first, &id);
    assert_eq!(before.status, ExecutionStatus::Yielded, "{before:?}");
    assert_eq!(before.output, [Event::Text("before".into())]);
    let after = wait(&first, &id);
    assert_eq!(after.status, ExecutionStatus::Completed, "{after:?}");
    assert_eq!(
        after.output,
        [Event::Text("after".into()), Event::Notify("saved".into())]
    );
    assert_eq!(wait(&first, &id).status, ExecutionStatus::Unknown);
    let ctx = calls.recv_timeout(WAIT).unwrap();
    assert_eq!(ctx.execution_id, id);
    assert_eq!(ctx.call_id, "outer-call");

    let heap = first.get_execution(&id).unwrap().heap.unwrap();
    let args = json!({"execution_id": id});
    assert_eq!(tool(&first, "get_execution", args)["heap"], heap);
    drop(first);

    let restored = Runtime::quickjs_with_storage(config(), storage).unwrap();
    // Sharing heap storage must not share execution histories or select a
    // previous heap implicitly. Each restore creates an independent branch.
    assert!(restored.get_execution(&id).is_err());
    let fresh = restored
        .submit_execution(request("console.log(typeof saved)"))
        .unwrap();
    assert_eq!(
        wait(&restored, &fresh).output,
        [Event::Text("undefined".into())]
    );
    for _ in 0..2 {
        let probe = restored.submit_execution(ExecutionRequest {
            heap: Some(heap.clone()),
            ..request("console.log(saved.value, saved === saved.self, typeof local); saved.value = 'changed'")
        }).unwrap();
        let reply = wait(&restored, &probe);
        assert_eq!(reply.status, ExecutionStatus::Completed, "{reply:?}");
        assert_eq!(reply.output, [Event::Text("after true undefined".into())]);
        let branch = restored.get_execution(&probe).unwrap().heap.unwrap();
        assert_ne!(branch, heap);
    }
    assert!(matches!(
        calls.recv_timeout(WAIT),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));

    let isolated = runtime();
    assert_rejected(
        &isolated,
        ExecutionRequest {
            heap: Some(heap),
            ..request("console.log(saved.value)")
        },
    );
}

#[test]
fn typed_and_mcp_calls_use_one_history_and_console_pagination() {
    let runtime = runtime();
    let id = block_on(runtime.submit(request("console.log('one'); console.log('two')"))).unwrap();
    let reply = wait(&runtime, &id);
    assert_eq!(reply.status, ExecutionStatus::Completed, "{reply:?}");
    let args = json!({"execution_id": id});
    let info = tool(&runtime, "get_execution", args);
    assert_eq!(info["status"], "completed");
    assert_eq!(info["execution_id"], id);
    let query = OutputQuery {
        line_limit: Some(1),
        ..Default::default()
    };
    let page = runtime.get_execution_output(&id, query).unwrap();
    assert_eq!(page.page.data, "one");
    assert!(page.page.has_more);
    let next = tool(
        &runtime,
        "get_execution_output",
        json!({"execution_id":id, "line_offset":page.page.next_line_offset}),
    );
    assert_eq!(next["data"], "two");
    assert_eq!(next["has_more"], false);

    let other = tool(&runtime, "run_js", json!({"code":"console.log(42)"}));
    let other_id = other["execution_id"].as_str().unwrap();
    let rows = runtime.list_executions().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].id, other_id);
    assert_eq!(rows[1].id, id);
    let page = runtime
        .get_execution_output(other_id, OutputQuery::default())
        .unwrap();
    assert_eq!(page.page.data, "42");
    assert_eq!(page.status, "completed");
    let catalog = tool(&runtime, "list_executions", json!({}));
    assert_eq!(catalog["executions"], json!(rows));
}

#[test]
fn mcp_and_rust_can_handoff_the_same_heap_in_both_directions() {
    let runtime = runtime();
    let first = tool(
        &runtime,
        "run_js",
        json!({"code":"globalThis.counter = 40", "snapshot":true}),
    );
    let id = runtime
        .submit_execution(ExecutionRequest {
            heap: Some(first["heap"].as_str().unwrap().into()),
            ..request("++globalThis.counter")
        })
        .unwrap();
    assert_eq!(wait(&runtime, &id).status, ExecutionStatus::Completed);
    let heap = runtime.get_execution(&id).unwrap().heap.unwrap();
    let last = tool(
        &runtime,
        "run_js",
        json!({"code":"console.log(++globalThis.counter)", "heap":heap}),
    );
    let page = runtime
        .get_execution_output(
            last["execution_id"].as_str().unwrap(),
            OutputQuery::default(),
        )
        .unwrap();
    assert_eq!(page.page.data, "42");
}

#[test]
fn a_live_notification_after_yield_is_delivered_without_waiting_or_replay() {
    struct Notifier(mpsc::Sender<(String, ExecutionContext)>);

    impl ExecutionHost for Notifier {
        fn list_tools(&self, _: &ExecutionContext) -> Result<Vec<Value>, String> {
            Ok(vec![])
        }

        fn call_tool(&self, _: &str, _: Value, _: &ExecutionContext) -> Result<Value, String> {
            unreachable!("notification dispatched as a tool")
        }

        fn notify(&self, message: &str, context: &ExecutionContext) -> bool {
            self.0.send((message.into(), context.clone())).unwrap();
            true
        }
    }

    let runtime = runtime();
    let (tx, notifications) = mpsc::channel();
    let id = runtime
        .submit_execution(ExecutionRequest {
            host: Some(Arc::new(Notifier(tx))),
            ..request("execution.yield(); execution.notify('ready'); execution.emit('done')")
        })
        .unwrap();
    let first = wait(&runtime, &id);
    assert_eq!(first.status, ExecutionStatus::Yielded);
    assert!(first.output.is_empty());
    let (message, ctx) = notifications.recv_timeout(WAIT).unwrap();
    assert_eq!(message, "ready");
    assert_eq!(ctx.execution_id, id);
    assert_eq!(ctx.call_id, "outer-call");
    let last = wait(&runtime, &id);
    assert_eq!(last.status, ExecutionStatus::Completed, "{last:?}");
    assert_eq!(last.output, [Event::Text("done".into())]);
    assert!(notifications.try_recv().is_err());
}

#[test]
fn host_staged_writes_survive_cancelling_the_writer() {
    // The host owns one parent's pending JSON. A successful heap snapshot
    // cannot represent a write that needs to be visible before completion.
    #[derive(Default)]
    struct Draft(std::sync::Mutex<serde_json::Map<String, Value>>);

    impl Draft {
        fn script(&self, source: &str) -> ExecutionRequest {
            // Pass JSON as a quoted string, never interpolate raw guest data
            // into source. Each reader starts with the latest pending values.
            let encoded = json!(serde_json::to_string(&*self.0.lock().unwrap()).unwrap());
            request(&format!(
                r#"
                const data = Object.assign(Object.create(null), JSON.parse({encoded}));
                const load = key => data[key];
                const store = (key, value) => {{
                    execution.notify(["write", key, value]);
                    data[key] = value;
                }};
                {source}
            "#
            ))
        }
    }

    struct Writer {
        draft: Arc<Draft>,
        pending: Echo,
        released: mpsc::Sender<String>,
    }

    impl ExecutionHost for Writer {
        fn list_tools(&self, ctx: &ExecutionContext) -> Result<Vec<Value>, String> {
            self.pending.list_tools(ctx)
        }

        fn call_tool(
            &self,
            name: &str,
            args: Value,
            ctx: &ExecutionContext,
        ) -> Result<Value, String> {
            let result = self.pending.call_tool(name, args, ctx);
            assert!(ctx.is_cancelled());
            self.released.send(ctx.execution_id.clone()).unwrap();
            result
        }

        fn notify(&self, msg: &str, ctx: &ExecutionContext) -> bool {
            let Ok((op, key, value)) = serde_json::from_str::<(String, String, Value)>(msg) else {
                return false;
            };
            if op != "write" || ctx.is_cancelled() {
                return false;
            }
            self.draft.0.lock().unwrap().insert(key, value);
            true
        }
    }

    let runtime = runtime();
    let draft = Arc::new(Draft::default());
    let (tx, calls) = mpsc::channel();
    let (released, callbacks) = mpsc::channel();
    let writer = runtime
        .submit_execution(ExecutionRequest {
            host: Some(Arc::new(Writer {
                draft: draft.clone(),
                pending: Echo(tx),
                released,
            })),
            snapshot: true,
            ..draft.script(
                r#"
            store("last", {count: 42});
            execution.yield();
            await mcp.callTool("host", "echo", {text:"block"});
        "#,
            )
        })
        .unwrap();
    let first = wait(&runtime, &writer);
    assert_eq!(first.status, ExecutionStatus::Yielded);
    assert!(first.output.is_empty());
    let pending = calls.recv_timeout(WAIT).unwrap();
    assert_eq!(pending.execution_id, writer);
    let read = || {
        let id = runtime
            .submit_execution(draft.script("execution.emit(load('last').count)"))
            .unwrap();
        let reply = wait(&runtime, &id);
        assert_eq!(reply.status, ExecutionStatus::Completed, "{reply:?}");
        assert_eq!(reply.output, [Event::Text("42".into())]);
    };
    read();
    assert_eq!(runtime.get_execution(&writer).unwrap().status, "running");
    assert!(!pending.is_cancelled());
    runtime.cancel_execution(&writer).unwrap();
    assert_eq!(callbacks.recv_timeout(WAIT).unwrap(), writer);
    assert_eq!(wait(&runtime, &writer).status, ExecutionStatus::Terminated);
    assert_eq!(wait(&runtime, &writer).status, ExecutionStatus::Unknown);
    assert!(runtime.get_execution(&writer).unwrap().heap.is_none());
    read();
    assert!(calls.try_recv().is_err());
}

#[test]
fn preemption_and_cancellation_wake_a_concurrent_waiter() {
    let runtime = runtime();
    let input = request("execution.yield(); await new Promise(r => setTimeout(r, 20000))");
    let id = runtime.submit_execution(input).unwrap();
    assert_eq!(wait(&runtime, &id).status, ExecutionStatus::Yielded);

    let (ready, waiting) = mpsc::sync_channel(0);
    let (reply, observed) = mpsc::channel();
    let observer = runtime.clone();
    let target = id.clone();
    let waiter = thread::spawn(move || {
        for _ in 0..2 {
            ready.send(()).unwrap();
            reply
                .send(
                    observer
                        .wait_execution(&target, Duration::from_secs(20))
                        .unwrap(),
                )
                .unwrap();
        }
    });
    let assert_pending = || {
        waiting.recv_timeout(WAIT).unwrap();
        assert_eq!(
            observed.recv_timeout(Duration::from_millis(20)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
    };
    assert_pending();
    runtime.preempt_execution(&id).unwrap();
    assert_eq!(
        observed.recv_timeout(WAIT).unwrap().status,
        ExecutionStatus::Yielded
    );
    assert_pending();
    runtime.cancel_execution(&id).unwrap();
    assert_eq!(
        observed.recv_timeout(WAIT).unwrap().status,
        ExecutionStatus::Terminated
    );
    waiter.join().unwrap();
    assert_eq!(wait(&runtime, &id).status, ExecutionStatus::Unknown);
}

#[test]
fn the_host_never_receives_invalid_arguments() {
    let runtime = runtime();
    let (tx, calls) = mpsc::channel();
    let id = runtime
        .submit_execution(ExecutionRequest {
            host: Some(Arc::new(Echo(tx))),
            ..request("await mcp.callTool('host', 'echo', {text: 42})")
        })
        .unwrap();
    let reply = wait(&runtime, &id);
    assert_eq!(reply.status, ExecutionStatus::Failed, "{reply:?}");
    assert!(reply.error.is_some());
    assert!(calls.try_recv().is_err());
}

#[test]
fn observation_timeout_does_not_replace_the_execution_deadline() {
    let runtime = runtime();
    let mut slow = request("await new Promise(resolve => setTimeout(resolve, 15000))");
    slow.execution_timeout_secs = Some(1);
    let id = runtime.submit_execution(slow).unwrap();
    assert_eq!(
        runtime.wait_execution(&id, Duration::ZERO).unwrap().status,
        ExecutionStatus::Yielded
    );
    let reply = wait(&runtime, &id);
    assert_eq!(reply.status, ExecutionStatus::Failed, "{reply:?}");
    assert!(reply.error.unwrap().contains("timed out"));
    assert_eq!(runtime.get_execution(&id).unwrap().status, "timed_out");
}

#[test]
fn cancellation_interrupts_cpu_work_and_preserves_a_buffered_result_once() {
    let runtime = runtime();
    let (tx, worker) = mpsc::channel();
    let busy = runtime
        .submit_execution(ExecutionRequest {
            host: Some(Arc::new(Echo(tx))),
            snapshot: true,
            ..request("globalThis.uncommitted = 42; execution.yield(); while (true) {}")
        })
        .unwrap();
    assert_eq!(wait(&runtime, &busy).status, ExecutionStatus::Yielded);
    let done = runtime
        .submit_execution(request("execution.emit('finished')"))
        .unwrap();
    let deadline = Instant::now() + WAIT;
    while runtime.get_execution(&done).unwrap().status != "completed" {
        assert!(
            Instant::now() < deadline,
            "second submission blocked by busy JS"
        );
        thread::sleep(Duration::from_millis(2));
    }
    runtime.cancel_execution(&busy).unwrap();
    assert_eq!(wait(&runtime, &busy).status, ExecutionStatus::Terminated);
    // The worker must release its host before the 30-second JS deadline.
    assert!(matches!(
        worker.recv_timeout(WAIT),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
    let info = runtime.get_execution(&busy).unwrap();
    assert_eq!(info.status, "cancelled");
    assert!(info.heap.is_none());
    // A late cancellation must never consume a completed result.
    let _ = runtime.cancel_execution(&done);
    let reply = wait(&runtime, &done);
    assert_eq!(reply.status, ExecutionStatus::Completed, "{reply:?}");
    assert_eq!(reply.output, [Event::Text("finished".into())]);
    assert_eq!(wait(&runtime, &done).status, ExecutionStatus::Unknown);
}

#[test]
fn preemption_keeps_the_host_call_alive_until_cancellation_or_shutdown() {
    let runtime = runtime();
    let (tx, calls) = mpsc::channel();
    let host = Arc::new(Echo(tx));
    let source = r#"
        try { await mcp.callTool("host", "echo", {text:"block"}) } catch {}
        await mcp.callTool("host", "echo", {text:"late"});
    "#;
    let start = || {
        runtime
            .submit_execution(ExecutionRequest {
                host: Some(host.clone()),
                ..request(source)
            })
            .unwrap()
    };
    let first = start();
    let a = calls.recv_timeout(WAIT).unwrap();
    runtime.preempt_execution(&first).unwrap();
    assert_eq!(wait(&runtime, &first).status, ExecutionStatus::Yielded);
    assert!(!a.is_cancelled());
    let second = start();
    drop(host);
    let b = calls.recv_timeout(WAIT).unwrap();
    assert_eq!(b.execution_id, second);
    runtime.cancel_execution(&first).unwrap();
    assert_eq!(wait(&runtime, &first).status, ExecutionStatus::Terminated);
    assert!(a.is_cancelled());
    assert!(!b.is_cancelled());
    runtime.shutdown_executions().unwrap();
    assert!(b.is_cancelled());
    assert!(runtime.submit_execution(request("42")).is_err());
    assert!(matches!(
        calls.recv_timeout(WAIT),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
}

// Admission can reject the request before the worker starts. An error
// discovered in the worker must be terminal and produce no snapshot.
fn assert_rejected(runtime: &Runtime, input: ExecutionRequest) {
    if let Ok(id) = runtime.submit_execution(input) {
        let outcome = wait(runtime, &id);
        assert_eq!(outcome.status, ExecutionStatus::Failed, "{outcome:?}");
        assert!(outcome.error.is_some());
        assert!(runtime.get_execution(&id).unwrap().heap.is_none());
    }
}

#[test]
fn failed_invalid_and_oversized_heaps_are_not_published() {
    let runtime = runtime();
    for source in [
        "globalThis.n = 1; throw Error('failed')",
        "globalThis.unsupported = () => 42",
        "globalThis.oversized = 'x'.repeat(300000)",
    ] {
        let id = runtime
            .submit_execution(ExecutionRequest {
                snapshot: true,
                ..request(source)
            })
            .unwrap();
        let outcome = wait(&runtime, &id);
        assert_eq!(
            outcome.status,
            ExecutionStatus::Failed,
            "{source}: {outcome:?}"
        );
        assert!(outcome.error.is_some());
        assert!(runtime.get_execution(&id).unwrap().heap.is_none());
    }
}

#[test]
fn event_overflow_and_cancellation_have_distinct_terminal_records() {
    let runtime = runtime();
    let id = runtime
        .submit_execution(ExecutionRequest {
            snapshot: true,
            ..request("execution.emit('x'.repeat(300000))")
        })
        .unwrap();
    let result = wait(&runtime, &id);
    assert_eq!(result.status, ExecutionStatus::Failed);
    let info = runtime.get_execution(&id).unwrap();
    assert_eq!(info.status, "failed");
    assert_eq!(info.error, result.error);
    assert!(info.heap.is_none());
}

#[test]
fn storage_failures_cannot_publish_a_heap_or_start_the_guest() {
    struct Unavailable(mpsc::Sender<&'static str>);

    #[async_trait]
    impl BlobStorage for Unavailable {
        async fn put(&self, _: &str, _: &[u8]) -> Result<(), String> {
            self.0.send("mutable").unwrap();
            Err("unexpected mutable write".into())
        }

        async fn get(&self, _: &str) -> Result<Vec<u8>, String> {
            self.0.send("unbounded").unwrap();
            Err("unexpected unbounded read".into())
        }

        async fn put_immutable(&self, _: &str, _: &[u8]) -> Result<(), String> {
            self.0.send("immutable").unwrap();
            Err("write failed".into())
        }

        async fn get_bounded(&self, _: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
            assert!(max_bytes <= 256 * 1024);
            self.0.send("bounded").unwrap();
            Err("read failed".into())
        }
    }

    let (events, operations) = mpsc::channel();
    let runtime = Runtime::quickjs_with_storage(config(), Arc::new(Unavailable(events))).unwrap();
    assert_rejected(
        &runtime,
        ExecutionRequest {
            snapshot: true,
            ..request("globalThis.n = 42")
        },
    );
    assert_eq!(operations.recv_timeout(WAIT).unwrap(), "immutable");
    let (tx, calls) = mpsc::channel();
    assert_rejected(
        &runtime,
        ExecutionRequest {
            heap: Some("0".repeat(64)),
            host: Some(Arc::new(Echo(tx))),
            ..request("await mcp.callTool('host', 'echo', {text: 'unexpected'})")
        },
    );
    assert_eq!(operations.recv_timeout(WAIT).unwrap(), "bounded");
    assert!(operations.try_recv().is_err());
    assert!(calls.try_recv().is_err());
}
