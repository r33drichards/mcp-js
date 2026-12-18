//! In-process session contract, using only the public Rust embedding API.
#![cfg(feature = "network")]

use mcp_js_runtime::{
    Config,
    cells::{CellContext, CellHost, CellRequest, CellSession, CellStatus, Event, Session},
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
allow if { input.capability == "run_js" }
allow if {
    input.capability == "mcp_tools"
    input.operation == "mcp_call_tool"
    input.server == "host"
    input.tool == "echo"
}
"#;

fn session() -> Session {
    Session::new(Config {
        policy: Some(POLICY.into()),
        ..Default::default()
    })
    .unwrap()
}

fn cell(code: &str) -> CellRequest {
    CellRequest {
        code: code.into(),
        call_id: "outer-call".into(),
        ..Default::default()
    }
}

struct Echo(mpsc::Sender<CellContext>);

impl CellHost for Echo {
    fn list_tools(&self, _: &CellContext) -> Result<Vec<Value>, String> {
        Ok(vec![json!({
            "name": "echo",
            "inputSchema": {
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"]
            }
        })])
    }

    fn call_tool(&self, name: &str, arguments: Value, ctx: &CellContext) -> Result<Value, String> {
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
fn yield_resumes_once_and_only_stored_data_crosses_cells() {
    let session = session();
    let (tx, calls) = mpsc::channel();
    let input = cell(
        r#"
        globalThis.transient = true;
        const tools = {echo: args => mcp.callTool("host", "echo", args)};
        // Local operations must not exhaust the 16 network exchanges.
        for (let i = 0; i < 20; ++i) store("count", i);
        text("before");
        yield_control();
        const reply = await tools.echo({text: "after"});
        const value: string = reply.content[0].text;
        store("last", value);
        text(load("last"));
        notify("saved");
        "#,
    );
    let id = session.start(input, Some(Arc::new(Echo(tx)))).unwrap();
    let first = session.wait(&id, WAIT);
    assert_eq!(first.status, CellStatus::Yielded, "{first:?}");
    assert_eq!(first.output, [Event::Text("before".into())]);
    let last = session.wait(&id, WAIT);
    assert_eq!(last.status, CellStatus::Completed, "{last:?}");
    assert_eq!(
        last.output,
        [Event::Text("after".into()), Event::Notify("saved".into())]
    );
    assert_eq!(session.wait(&id, WAIT).status, CellStatus::Unknown);
    let ctx = calls.recv_timeout(WAIT).unwrap();
    assert_eq!(ctx.cell_id, id);
    assert_eq!(ctx.call_id, "outer-call");

    let saved = serde_json::to_vec(&session.snapshot()).unwrap();
    let restored =
        Session::restore(Config::default(), serde_json::from_slice(&saved).unwrap()).unwrap();
    let fresh = Session::new(Config::default()).unwrap();
    for (owner, expected) in [
        (&session, "after"),
        (&restored, "after"),
        (&fresh, "undefined"),
    ] {
        let probe = cell("console.log(String(load('last')), typeof transient)");
        let id = owner.start(probe, None).unwrap();
        let reply = owner.wait(&id, WAIT);
        assert_eq!(reply.status, CellStatus::Completed, "{reply:?}");
        assert_eq!(reply.output, [Event::Text(format!("{expected} undefined"))]);
    }
    assert!(matches!(
        calls.recv_timeout(WAIT),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
}

#[test]
fn a_live_notification_after_yield_is_delivered_without_waiting_or_replay() {
    struct Notifier(mpsc::Sender<(String, CellContext)>);

    impl CellHost for Notifier {
        fn list_tools(&self, _: &CellContext) -> Result<Vec<Value>, String> {
            Ok(vec![])
        }

        fn call_tool(&self, _: &str, _: Value, _: &CellContext) -> Result<Value, String> {
            unreachable!("notification dispatched as a tool")
        }

        fn notify(&self, message: &str, context: &CellContext) -> bool {
            self.0.send((message.into(), context.clone())).unwrap();
            true
        }
    }

    let session = session();
    let (tx, notifications) = mpsc::channel();
    let input = cell("yield_control(); notify('ready'); text('done')");
    let id = session.start(input, Some(Arc::new(Notifier(tx)))).unwrap();
    let first = session.wait(&id, WAIT);
    assert_eq!(first.status, CellStatus::Yielded);
    assert!(first.output.is_empty());
    let (message, ctx) = notifications.recv_timeout(WAIT).unwrap();
    assert_eq!(message, "ready");
    assert_eq!(ctx.cell_id, id);
    assert_eq!(ctx.call_id, "outer-call");
    let last = session.wait(&id, WAIT);
    assert_eq!(last.status, CellStatus::Completed, "{last:?}");
    assert_eq!(last.output, [Event::Text("done".into())]);
    assert!(notifications.try_recv().is_err());
}

#[test]
fn preemption_and_termination_wake_another_thread_waiting_on_the_same_session() {
    // Moving a shared handle to the observer requires Session: Send + Sync.
    let session: Arc<dyn CellSession> = Arc::new(session());
    let input = cell("yield_control(); await new Promise(r => setTimeout(r, 20000))");
    let id = session.start(input, None).unwrap();
    assert_eq!(session.wait(&id, WAIT).status, CellStatus::Yielded);

    let (ready, waiting) = mpsc::sync_channel(0);
    let (reply, observed) = mpsc::channel();
    let observer = session.clone();
    let target = id.clone();
    let waiter = thread::spawn(move || {
        for _ in 0..2 {
            ready.send(()).unwrap();
            reply
                .send(observer.wait(&target, Duration::from_secs(20)))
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
    session.preempt(&id);
    assert_eq!(
        observed.recv_timeout(WAIT).unwrap().status,
        CellStatus::Yielded
    );
    assert_pending();
    assert_eq!(session.terminate(&id).status, CellStatus::Terminated);
    assert_eq!(
        observed.recv_timeout(WAIT).unwrap().status,
        CellStatus::Unknown
    );
    waiter.join().unwrap();
}

#[test]
fn the_host_never_receives_invalid_arguments() {
    let session = session();
    let (tx, calls) = mpsc::channel();
    let bad = cell("await mcp.callTool('host', 'echo', {text: 42})");
    let id = session.start(bad, Some(Arc::new(Echo(tx)))).unwrap();
    let reply = session.wait(&id, WAIT);
    assert_eq!(reply.status, CellStatus::Failed, "{reply:?}");
    assert!(reply.error.is_some());
    assert!(calls.try_recv().is_err());
}

#[test]
fn observation_timeout_does_not_replace_the_execution_deadline() {
    let session = session();
    let mut slow = cell("await new Promise(resolve => setTimeout(resolve, 15000))");
    slow.execution_timeout_secs = Some(1);
    let id = session.start(slow, None).unwrap();
    assert_eq!(
        session.wait(&id, Duration::ZERO).status,
        CellStatus::Yielded
    );
    let reply = session.wait(&id, WAIT);
    assert_eq!(reply.status, CellStatus::Failed, "{reply:?}");
    assert!(reply.error.unwrap().contains("timed out"));
}

#[test]
fn terminate_interrupts_cpu_work_and_preserves_a_buffered_result_once() {
    let session = session();
    let (tx, worker) = mpsc::channel();
    let busy = session
        .start(
            cell("yield_control(); while (true) {}"),
            Some(Arc::new(Echo(tx))),
        )
        .unwrap();
    assert_eq!(session.wait(&busy, WAIT).status, CellStatus::Yielded);
    let done = session.start(cell("text('finished')"), None).unwrap();
    let deadline = Instant::now() + WAIT;
    while !session.is_finished(&done) {
        assert!(
            Instant::now() < deadline,
            "other cell was blocked by busy JS"
        );
        thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(session.terminate(&busy).status, CellStatus::Terminated);
    // The worker must release its host before the 30-second JS deadline.
    assert!(matches!(
        worker.recv_timeout(WAIT),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
    assert_eq!(session.terminate(&busy).status, CellStatus::Unknown);
    let reply = session.terminate(&done);
    assert_eq!(reply.status, CellStatus::Completed, "{reply:?}");
    assert_eq!(reply.output, [Event::Text("finished".into())]);
    assert_eq!(session.wait(&done, WAIT).status, CellStatus::Unknown);
}

#[test]
fn preemption_keeps_the_host_call_alive_until_termination_or_shutdown() {
    let session = session();
    let (tx, calls) = mpsc::channel();
    let host = Arc::new(Echo(tx));
    let source = r#"
        try { await mcp.callTool("host", "echo", {text:"block"}) } catch {}
        await mcp.callTool("host", "echo", {text:"late"});
    "#;
    let first = session.start(cell(source), Some(host.clone())).unwrap();
    let a = calls.recv_timeout(WAIT).unwrap();
    session.preempt(&first);
    assert_eq!(session.wait(&first, WAIT).status, CellStatus::Yielded);
    assert!(!a.is_cancelled());
    let second = session.start(cell(source), Some(host)).unwrap();
    let b = calls.recv_timeout(WAIT).unwrap();
    assert_eq!(b.cell_id, second);
    assert_eq!(session.terminate(&first).status, CellStatus::Terminated);
    assert!(a.is_cancelled());
    assert!(!b.is_cancelled());
    session.shutdown();
    assert!(b.is_cancelled());
    assert_eq!(session.wait(&second, WAIT).status, CellStatus::Unknown);
    assert!(session.start(cell("42"), None).is_err());
    assert!(matches!(
        calls.recv_timeout(WAIT),
        Err(mpsc::RecvTimeoutError::Disconnected)
    ));
}

#[test]
fn state_is_bounded_on_both_write_and_restore() {
    let session = session();
    // Include the outer store object in the JSON nesting budget, so every
    // accepted value remains readable from the serialized session snapshot.
    for source in [
        "store('large', 'x'.repeat(300000))",
        "let v = 0; for (let i = 0; i < 127; i++) v = [v]; store('deep', v)",
    ] {
        let id = session.start(cell(source), None).unwrap();
        assert_eq!(session.wait(&id, WAIT).status, CellStatus::Failed);
    }
    assert_eq!(session.snapshot(), json!({}));
    Session::restore(Config::default(), session.snapshot()).unwrap();
    let oversized = json!({"large":"x".repeat(300000)});
    assert!(Session::restore(Config::default(), oversized).is_err());
}
