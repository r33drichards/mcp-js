//! Request-scoped hosts must not freeze V8 before snapshot persistence finishes.
#[path = "support/approval.rs"]
mod approval;

use serde_json::{Value, json};
use server::engine::ffi_config::{
    BlobStoreBuilder, EngineConfigBuilder, ExecutionLimitsBuilder, FilesystemAccessBuilder,
    StoreBackend,
};
use server::engine::{Engine, ToolCallRequest, initialize_v8};
use std::{path::Path, sync::Arc};

fn engine(dir: &Path) -> Arc<Engine> {
    let policy = dir.join("fs.rego");
    std::fs::write(&policy, "package mcp.filesystem\ndefault allow = false\nallow if { startswith(input.path, \"/workspace/\") }\n").unwrap();
    Engine::create(
        EngineConfigBuilder::new()
            .policies_json(approval::merge(json!({
                "fs_snapshot":{"policies":[{"url":"inline:rego:package mcp.fs_snapshot\ndefault allow = true"}]}
            })))
            .limits(
                ExecutionLimitsBuilder::new()
                    .heap_memory_max_mb(64)
                    .execution_timeout_secs(2)
                    .build()
                    .unwrap(),
            )
            .data_dir(dir.to_string_lossy().to_string())
            .filesystem(
                FilesystemAccessBuilder::new()
                    .policies_json(
                        json!({"policies":[{"url":format!("file://{}",policy.display())}]})
                            .to_string(),
                    )
                    .build()
                    .unwrap(),
            )
            .fs_snapshot_store(
                BlobStoreBuilder::new()
                    .backend(StoreBackend::Directory)
                    .build()
                    .unwrap(),
            )
            .build()
            .unwrap(),
    )
    .unwrap()
}

async fn call(engine: &Arc<Engine>, args: Value) -> Value {
    engine
        .invoke_tool_response(ToolCallRequest {
            name: "run_js".into(),
            arguments_json: args.to_string(),
            session_id: Some("wait-proof".into()),
            mcp_headers: None,
            host_tools: None,
        })
        .await
        .unwrap()
        .json
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wait_settles_execution_and_filesystem_before_reply() {
    initialize_v8();
    let dir = tempfile::tempdir().unwrap();
    let first = engine(dir.path());
    let written = call(&first, json!({"wait":true,"code":"await new Promise(r => setTimeout(r, 50)); await fs.writeFile('/workspace/proof.txt', 'persisted'); console.log('written');"})).await;
    assert_eq!(written["status"], "completed", "{written}");
    assert!(written["output"].as_str().unwrap().contains("written"));
    assert_eq!(written["output_truncated"], false);
    assert_eq!(written["fs"].as_str().unwrap().len(), 64);
    // The session pointer must be durable before the caller freezes/exits.
    first.shutdown().await;
    drop(first);
    let reopened = engine(dir.path());
    let read = call(
        &reopened,
        json!({"wait":true,"code":"console.log(await fs.readFile('/workspace/proof.txt', 'utf8'));"}),
    )
    .await;
    assert_eq!(read["status"], "completed", "{read}");
    assert!(read["output"].as_str().unwrap().contains("persisted"));
    // Persistence belongs to the policy-approved virtual workspace, not host /tmp.
    let outside = call(
        &reopened,
        json!({"wait":true,"code":"await fs.writeFile('/tmp/not-a-workspace-file', 'denied');"}),
    )
    .await;
    assert_eq!(outside["status"], "failed", "{outside}");
    let output = reopened
        .get_execution_output(
            read["execution_id"].as_str().unwrap().into(),
            None,
            None,
            None,
            None,
        )
        .unwrap();
    assert!(output.data.contains("persisted"));
    let failed = call(
        &reopened,
        json!({"wait":true,"code":"throw new Error('expected failure');"}),
    )
    .await;
    assert_eq!(failed["status"], "failed", "{failed}");
    assert!(
        failed["error"]
            .as_str()
            .unwrap()
            .contains("expected failure")
    );
    let rejected = call(&reopened, json!({"wait":true,"file":"/workspace/proof.txt"})).await;
    assert!(
        rejected["error"]
            .as_str()
            .unwrap()
            .contains("file-path execution is disabled"),
        "{rejected}"
    );
    assert!(rejected.get("execution_id").is_none());
    let large = call(&reopened, json!({"wait":true,"code":"console.log('x'.repeat(2 * 1024 * 1024));"})).await;
    assert_eq!(large["status"], "completed", "{large}");
    assert!(large["output"].as_str().unwrap().len() <= 1024 * 1024);
    assert_eq!(large["output_truncated"], true);
    // Omission keeps the old execution-id-only async response contract.
    let asynchronous = call(
        &reopened,
        json!({"code":"await new Promise(r => setTimeout(r, 100)); console.log('async');"}),
    )
    .await;
    assert!(asynchronous.get("status").is_none(), "{asynchronous}");
    reopened
        .clone()
        .await_execution(asynchronous["execution_id"].as_str().unwrap().into())
        .await
        .unwrap();
    reopened.shutdown().await;
}

#[tokio::test]
async fn explicit_wait_stays_inline_for_task_capable_http_clients() {
    let dir = tempfile::tempdir().unwrap();
    let policy = dir.path().join("filesystem.rego");
    std::fs::write(
        &policy,
        "package mcp.filesystem\ndefault allow = false\n",
    )
    .unwrap();
    let policies = approval::merge(json!({
        "filesystem": {"policies": [{"url": format!("file://{}", policy.display())}]}
    }));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_server"))
        .args([
            "--http-port",
            &port.to_string(),
            "--fs-store",
            "dir",
            "--session-id",
            "wire-proof",
            "--session-db-path",
            dir.path().to_str().unwrap(),
            "--policies-json",
            &policies,
        ])
        .kill_on_drop(true)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let base = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .unwrap();
    let mut ready = false;
    for _ in 0..100 {
        if client
            .get(format!("{base}/api/version"))
            .send()
            .await
            .is_ok()
        {
            ready = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert!(ready);
    let response = client.post(format!("{base}/mcp"))
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", "2026-07-28")
        .header("Mcp-Method", "tools/call").header("Mcp-Name", "run_js")
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{
            "name":"run_js","arguments":{"code":"console.log(42)","wait":true},
            "_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28",
                "io.modelcontextprotocol/clientCapabilities":{"extensions":{"io.modelcontextprotocol/tasks":{}}}}
        }})).send().await.unwrap();
    assert!(response.status().is_success());
    let body = response.text().await.unwrap();
    let raw = body
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .unwrap_or(&body);
    let rpc: Value = serde_json::from_str(raw).unwrap();
    assert_eq!(rpc["result"]["resultType"], "complete", "{rpc}");
    let result: Value =
        serde_json::from_str(rpc["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(result["status"], "completed", "{result}");
    assert!(result["output"].as_str().unwrap().contains("42"));
    child.kill().await.unwrap();
    child.wait().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waiting_request_does_not_block_other_tools_or_cancellation() {
    initialize_v8();
    let dir = tempfile::tempdir().unwrap();
    let engine = engine(dir.path());
    let waiting_engine = engine.clone();
    let waiting = tokio::spawn(async move {
        call(&waiting_engine, json!({"wait":true,"code":"await new Promise(r => setTimeout(r, 10000));"})).await
    });
    let id = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        loop {
            if let Some(item) = engine.list_executions().unwrap().first() { break item.id.clone(); }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }).await.unwrap();
    let cancelled = tokio::time::timeout(std::time::Duration::from_secs(1), engine.invoke_tool_response(ToolCallRequest {
        name: "cancel_execution".into(), arguments_json: json!({"execution_id": id}).to_string(),
        session_id: Some("another-session".into()), mcp_headers: None, host_tools: None,
    })).await.expect("wait must not hold lifecycle lock").unwrap();
    assert!(cancelled.json.get("error").is_none(), "{}", cancelled.json);
    let result = waiting.await.unwrap();
    assert_eq!(result["status"], "cancelled", "{result}");
    engine.shutdown().await;
}

#[tokio::test]
async fn dropping_invocation_closes_pending_host_consumer() {
    use server::engine::{ToolDefinition, host_tools::HostToolRun};
    use std::time::Duration;

    initialize_v8();
    let engine = Engine::create(
        EngineConfigBuilder::new()
            .limits(
                server::engine::ffi_config::ExecutionLimitsBuilder::new()
                    .heap_memory_max_mb(64)
                    .execution_timeout_secs(10)
                    .build()
                    .unwrap(),
            )
            .policies_json(approval::merge(json!({
                "mcp_tools":{"policies":[{"url":"inline:rego:package mcp.tools\ndefault allow = true"}]}
            })))
            .build()
            .unwrap(),
    )
    .unwrap();
    let channel = HostToolRun::create(
        "host".into(),
        vec![ToolDefinition {
            name: "echo".into(),
            description: None,
            input_schema_json: r#"{"type":"object"}"#.into(),
        }],
    )
    .unwrap();

    let mut invocation = Box::pin(engine.invoke_tool_response(ToolCallRequest {
        name: "run_js".into(),
        arguments_json: json!({"code": "await mcp.callTool('host', 'echo', {})"}).to_string(),
        session_id: None,
        mcp_headers: None,
        host_tools: Some(channel.clone()),
    }));

    tokio::select! {
        call = tokio::time::timeout(Duration::from_secs(5), channel.next_call()) => {
            assert_eq!(call.expect("guest reached the host").unwrap().name, "echo");
        }
        _ = &mut invocation => panic!("invocation finished before the host responded"),
    }

    let mut pending = Box::pin(channel.next_call());
    assert!(futures::poll!(&mut pending).is_pending());
    drop(invocation);
    assert!(
        tokio::time::timeout(Duration::from_secs(1), pending)
            .await
            .expect("dropping the invocation wakes the host consumer")
            .is_none()
    );
    engine.shutdown().await;
}
