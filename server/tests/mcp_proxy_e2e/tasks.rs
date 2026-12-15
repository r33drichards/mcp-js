//! Both producers deliberately use the same ID. They outlive the proxy so the
//! only way to resume after restart is through its durable task mapping.
use super::{Client, connect, modify_policies, producer_url, server};
use axum::http::HeaderMap;
use rmcp::model::*;
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{process::Child, time::timeout};

#[derive(Default)]
struct Producer {
    calls: usize,
    polls: usize,
    updates: Vec<Value>,
    cancelled: bool,
    failure: Option<Value>,
    ttl_ms: Option<u64>,
}

impl Producer {
    fn dispatch(&mut self, created: &str, headers: HeaderMap, request: &Value) -> Value {
        let method = request["method"].as_str().unwrap();
        let params = &request["params"];
        if method.starts_with("tasks/") {
            assert_eq!(params["taskId"], "same-id");
            assert_eq!(headers["mcp-name"], "same-id");
            assert!(
                params["_meta"]["io.modelcontextprotocol/clientCapabilities"]["extensions"]
                    [TASKS_EXTENSION_ID]
                    .is_object(),
                "{method} must advertise the tasks extension"
            );
        }
        let mut task = json!({
            "taskId":"same-id", "status":"working", "createdAt":created,
            "lastUpdatedAt":created, "ttlMs":self.ttl_ms.unwrap_or(120_000), "pollIntervalMs":1
        });
        match method {
            "server/discover" => json!({
                "resultType":"complete", "supportedVersions":["2026-07-28"],
                "capabilities":{"tools":{}, "extensions":{"io.modelcontextprotocol/tasks":{}}},
                "ttlMs":0, "cacheScope":"private"
            }),
            "tools/list" => json!({
                "resultType":"complete", "tools":[{"name":"process","inputSchema":{"type":"object"}}],
                "ttlMs":0, "cacheScope":"private"
            }),
            "tools/call" => {
                self.calls += 1;
                assert_eq!(params["name"], "process");
                assert!(
                    params["_meta"]["io.modelcontextprotocol/clientCapabilities"]["extensions"]
                        [TASKS_EXTENSION_ID]
                        .is_object()
                );
                task["resultType"] = json!("task");
                task
            }
            "tasks/get" => {
                self.polls += 1;
                task["resultType"] = json!("complete");
                if self.cancelled {
                    task["status"] = json!("cancelled");
                } else if let Some(error) = &self.failure {
                    task["status"] = json!("failed");
                    task["error"] = error.clone();
                } else if self.updates.len() == 2 {
                    task["status"] = json!("completed");
                    task["result"] = json!({
                        "resultType":"complete", "isError":true,
                        "content":[{"type":"text", "text":"Rejected by producer"}]
                    });
                } else {
                    task["status"] = json!("input_required");
                    let ask = json!({"method":"elicitation/create", "params":{
                        "mode":"form", "message":"Continue?",
                        "requestedSchema":{"type":"object", "properties":{"ready":{"type":"boolean"}}}
                    }});
                    task["inputRequests"] = json!({"second":ask});
                    if self.updates.is_empty() {
                        task["inputRequests"]["first"] = ask;
                    }
                }
                task
            }
            "tasks/update" => {
                self.updates.push(params["inputResponses"].clone());
                json!({"resultType":"complete"})
            }
            "tasks/cancel" => {
                self.cancelled = true;
                json!({"resultType":"complete"})
            }
            other => panic!("unexpected source method {other}"),
        }
    }
}

async fn producer(alias: &str) -> (Value, Arc<Mutex<Producer>>) {
    let state = Arc::new(Mutex::new(Producer::default()));
    let producer = state.clone();
    let created = chrono::Utc::now().to_rfc3339();
    let url = producer_url(move |headers, request| {
        producer
            .lock()
            .unwrap()
            .dispatch(&created, headers, request)
    })
    .await;
    (json!({"name":alias, "transport":"http", "url":url}), state)
}

async fn start(dir: &Path, sources: &Value, configure: impl FnOnce(&mut Value)) -> (Client, Child) {
    let command = server(dir, false, sources.clone(), false);
    modify_policies(dir, |policies| {
        policies["mcp_tools"] = policies["console"].clone();
        configure(policies);
    });
    let mut config = ClientConfig::default();
    config.capabilities = ClientCapabilities::builder()
        .enable_tasks()
        .enable_elicitation()
        .build();
    let (client, child) = connect(command, true, config).await;
    (client, child.unwrap())
}

async fn create(client: &Client, name: &'static str) -> String {
    let response = client
        .call_tool_once(CallToolRequestParams::new(name))
        .await
        .unwrap();
    let CallToolResponse::Task(result) = response else {
        panic!("expected task, got {response:?}")
    };
    assert!(result.task.task_id.starts_with("remote-"));
    assert_eq!(result.task.status, TaskStatus::Working);
    assert_eq!(result.task.poll_interval_ms, Some(1));
    result.task.task_id
}

#[tokio::test]
async fn remote_protocol_failure_is_distinct_from_a_local_task() {
    timeout(Duration::from_secs(30), async {
        let dir = tempfile::tempdir().unwrap();
        let (east, state) = producer("east").await;
        let (client, mut child) = start(dir.path(), &json!([east]), |_| {}).await;
        let remote = create(&client, "east__process").await;
        let args = json!({"code":"console.log(6 * 7)"});
        let request =
            CallToolRequestParams::new("run_js").with_arguments(args.as_object().unwrap().clone());
        let CallToolResponse::Task(local) = client.call_tool_once(request).await.unwrap() else {
            panic!("expected a local task")
        };
        let id = local.task.task_id;
        assert_ne!(id, remote);
        assert!(!id.starts_with("remote-"));

        let error = json!({"code":-32602, "message":"Invalid job"});
        state.lock().unwrap().failure = Some(error.clone());
        let failed = client.get_task(GetTaskParams::new(remote)).await.unwrap();
        assert_eq!(failed.task.status(), TaskStatus::Failed);
        assert_eq!(json!(failed)["error"], error);
        loop {
            let result = client.get_task(GetTaskParams::new(&id)).await.unwrap();
            if result.task.status().is_terminal() {
                assert_eq!(result.task.status(), TaskStatus::Completed);
                assert!(json!(result)["result"].to_string().contains("42"));
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(state.lock().unwrap().calls, 1);
        assert_eq!(state.lock().unwrap().polls, 1);
        client.cancel().await.unwrap();
        child.kill().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn durable_tasks_route_by_source_and_recheck_permissions() {
    timeout(Duration::from_secs(45), async {
        let dir = tempfile::tempdir().unwrap();
        let (east, e) = producer("east").await;
        let (west, w) = producer("west").await;
        let sources = json!([east, west]);

        let (client, mut child) = start(dir.path(), &sources, |policies| {
            policies["service"] = json!({"policies":[{
                "url":r#"inline:rego:package service
                    import rego.v1
                    default allow := true
                    allow := false if {
                        input.operation == "mcp.proxy"
                        input.metadata.method == "tasks/get"
                    }"#,
                "rule":"data.service.allow"
            }]});
        })
        .await;
        let first = create(&client, "east__process").await;
        let second = create(&client, "west__process").await;
        assert_ne!(first, second);
        assert!(client.get_task(GetTaskParams::new(&first)).await.is_err());
        assert_eq!(e.lock().unwrap().polls, 0);
        client.cancel().await.unwrap();
        child.kill().await.unwrap();

        // Changing east's URL invalidates its binding even though policy still
        // allows east. West is unchanged and its caller permission is revoked.
        let (replacement, other) = producer("east").await;
        let changed = json!([replacement, west]);
        let (client, mut child) = start(dir.path(), &changed, |policies| {
            policies["mcp_proxy"] = json!({"policies":[{
                "url":r#"inline:rego:package east
                    import rego.v1
                    default allow := false
                    allow if { input.server == "east" }"#,
                "rule":"data.east.allow"
            }]});
        })
        .await;
        for id in [&first, &second] {
            assert!(client.get_task(GetTaskParams::new(id)).await.is_err());
        }
        assert_eq!(other.lock().unwrap().polls, 0);
        assert_eq!(w.lock().unwrap().polls, 0);
        client.cancel().await.unwrap();
        child.kill().await.unwrap();

        let (client, mut child) = start(dir.path(), &sources, |_| {}).await;
        assert!(
            client
                .get_task(GetTaskParams::new("remote-unknown"))
                .await
                .is_err()
        );
        let waiting = client.get_task(GetTaskParams::new(&first)).await.unwrap();
        assert_eq!(waiting.task.task.task_id, first);
        assert_eq!(waiting.task.status(), TaskStatus::InputRequired);
        assert_eq!(w.lock().unwrap().polls, 0);
        let decline = json!({"action":"decline"});
        let accept = json!({"action":"accept", "content":{"ready":true}});
        let update = |answers| {
            client.update_task(UpdateTaskParams::new(
                &first,
                serde_json::from_value(answers).unwrap(),
            ))
        };
        update(json!({"first":decline, "unknown":decline}))
            .await
            .unwrap();
        update(json!({"first":decline, "second":accept}))
            .await
            .unwrap();
        let done = client.get_task(GetTaskParams::new(&first)).await.unwrap();
        assert_eq!(done.task.status(), TaskStatus::Completed);
        assert_eq!(json!(done)["result"]["isError"], true);
        // A completion already observed by the proxy wins a subsequent cancel.
        client
            .cancel_task(CancelTaskParams::new(&first))
            .await
            .unwrap();
        client
            .cancel_task(CancelTaskParams::new(&second))
            .await
            .unwrap();
        let cancelled = client.get_task(GetTaskParams::new(&second)).await.unwrap();
        assert_eq!(cancelled.task.status(), TaskStatus::Cancelled);
        assert_eq!(cancelled.task.task.task_id, second);
        assert_eq!(
            e.lock().unwrap().updates,
            [json!({"first":decline}), json!({"second":accept})]
        );
        assert_eq!(e.lock().unwrap().calls, 1);
        assert_eq!(w.lock().unwrap().calls, 1);
        assert!(!e.lock().unwrap().cancelled);
        client.cancel().await.unwrap();
        child.kill().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn expired_remote_handles_never_reach_a_producer_or_replay_the_tool() {
    timeout(Duration::from_secs(20), async {
        let dir = tempfile::tempdir().unwrap();
        let (east, state) = producer("east").await;
        let (client, mut child) = start(dir.path(), &json!([east]), |_| {}).await;
        state.lock().unwrap().ttl_ms = Some(2_000);
        let handle = create(&client, "east__process").await;
        tokio::time::sleep(Duration::from_millis(2_010)).await;
        for _ in 0..2 {
            assert!(client.get_task(GetTaskParams::new(&handle)).await.is_err());
        }
        assert_eq!(state.lock().unwrap().polls, 0);
        assert_eq!(state.lock().unwrap().calls, 1);
        client.cancel().await.unwrap();
        child.kill().await.unwrap();
    })
    .await
    .unwrap();
}
