//! Host decisions must apply to every HTTP request, even if JS catches the error.
#![cfg(feature = "network")]

use mcp_js_runtime::{
    Config, Event, ExecutionContext, ExecutionHost, ExecutionRequest, ExecutionStatus, Runtime,
    ToolHost,
};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

const CODE: &str = r#"
    for (let i = 0; i < 2; ++i) {
        try { await fetch('http://127.0.0.1:1/test'); }
        catch (err) { console.log(err.message); }
    }
"#;
const REFUSAL: &str = "HTTP request refused by host";

fn config() -> Config {
    Config {
        policy: Some(
            r#"package mcp.wasi
default allow := false
allow if { input.capability in {"run_js", "fetch"} }"#
                .into(),
        ),
        fetch: Some("http://127.0.0.1:1".into()),
        ..Default::default()
    }
}

#[derive(Default)]
struct Deny(AtomicUsize);

impl ToolHost for Deny {
    fn list_tools(&self, _: Instant) -> Result<Vec<Value>, String> {
        Ok(vec![])
    }

    fn call_tool(&self, _: &str, _: Value, _: Instant) -> Result<Value, String> {
        unreachable!()
    }

    fn before_http_send(&self, deadline: Instant) -> Result<(), String> {
        assert!(deadline > Instant::now());
        self.0.fetch_add(1, Ordering::Relaxed);
        Err("private operator diagnostic".into())
    }
}

impl ExecutionHost for Deny {
    fn list_tools(&self, _: &ExecutionContext) -> Result<Vec<Value>, String> {
        Ok(vec![])
    }

    fn call_tool(&self, _: &str, _: Value, _: &ExecutionContext) -> Result<Value, String> {
        unreachable!()
    }

    fn before_http_send(&self, context: &ExecutionContext) -> Result<(), String> {
        assert_eq!(context.call_id, "outer");
        assert!(!context.is_cancelled());
        ToolHost::before_http_send(self, context.deadline)
    }
}

#[test]
fn tool_host_can_refuse_every_send_without_leaking_diagnostics() {
    let host = Arc::new(Deny::default());
    let runtime = Runtime::with_tools(config(), host.clone()).unwrap();
    let reply = runtime.call_tool("run_js", json!({"code": CODE})).unwrap();
    let result: Value =
        serde_json::from_str(reply["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(result["output"], format!("{REFUSAL}\n{REFUSAL}"));
    assert_eq!(host.0.load(Ordering::Relaxed), 2);
}

#[test]
fn interactive_network_uses_the_current_executions_host() {
    let runtime = Runtime::quickjs(config()).unwrap();
    for _ in 0..2 {
        let host = Arc::new(Deny::default());
        let id = runtime
            .submit_execution(ExecutionRequest {
                call_id: "outer".into(),
                code: CODE.into(),
                host: Some(host.clone()),
                ..Default::default()
            })
            .unwrap();
        let result = runtime.wait_execution(&id, Duration::from_secs(5)).unwrap();
        assert_eq!(result.status, ExecutionStatus::Completed, "{result:?}");
        assert_eq!(result.output, vec![Event::Text(REFUSAL.into()); 2]);
        assert_eq!(host.0.load(Ordering::Relaxed), 2);
    }
}
