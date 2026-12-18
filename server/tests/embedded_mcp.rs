//! Test the actual UniFFI entry points with owned and caller-provided runtimes.
#[path = "support/approval.rs"]
mod approval;

use axum::{Json, Router, http::HeaderMap, routing::post};
use serde_json::{Value, json};
use server::engine::{
    Engine, RuntimeError,
    ffi_config::{EngineConfig, EngineConfigBuilder, ExecutionLimitsBuilder},
};
use std::sync::{Arc, Mutex};

const PYTHON: &str = if cfg!(windows) { "python" } else { "python3" };

fn config(policies: Value) -> EngineConfig {
    EngineConfigBuilder::new()
        .limits(
            ExecutionLimitsBuilder::new()
                .heap_memory_max_mb(64)
                .execution_timeout_secs(5)
                .build()
                .unwrap(),
        )
        .policies_json(approval::merge(policies))
        .build()
        .unwrap()
}

fn policies() -> Value {
    json!({
        "mcp_tools": {"policies":[{"url":r#"inline:rego:package mcp.tools
            import rego.v1
            default allow := true
            allow := false if { input.arguments.query == "tools-denied" }
        "#}]},
        "mcp_proxy": {"policies":[{"url":r#"inline:rego:package mcp.proxy
            import rego.v1
            default allow := false
            allow if {
                input.surface == "mcp"
                input.caller.transport == "embedded"
                object.get(input, "name", "") != "blocked"
                not denied
            }
            denied if { input.arguments.query == "proxy-denied" }
        "#}]}
    })
}

#[test]
fn synchronous_embed_uses_both_policy_gates_and_preserves_content() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("calls");
    let servers = json!([{
        "name":"east", "transport":"stdio","command": PYTHON,
        "args":[concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/direct_tools.py"),"east",&journal]
    }]);
    let engine = Engine::create_with_mcp(config(policies()), servers.to_string()).unwrap();
    let tools = engine.list_tools().unwrap();
    let found = |name: &str| tools.iter().any(|t| t.name == name);
    assert!(found("east__search") && found("run_js"));
    assert!(!found("east__blocked") && !found("east__view") && !found("runjs__east__search"));
    let call =
        |name: &str, args: Value| engine.call_tool(name.into(), args.to_string(), None, None);

    for args in [
        json!({"query":42}),
        json!({"query":"tools-denied"}),
        json!({"query":"proxy-denied"}),
    ] {
        assert!(call("east__search", args).is_err());
    }
    assert!(call("east__blocked", json!({"query":"hidden"})).is_err());
    assert!(!journal.exists());

    let result: Value = serde_json::from_str(
        &call(
            "run_js",
            json!({"code":r#"
        const tool = mcp.listTools("east").find(t => t.name === "search");
        const reply = await mcp.callTool(mcp.servers[0], tool.name, {query: "guest"});
        console.log(reply.content[0].text);
    "#}),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(result["output"], "guest", "{result}");
    let result: Value =
        serde_json::from_str(&call("east__search", json!({"query":"direct"})).unwrap()).unwrap();
    assert_eq!(result["content"][0]["text"], "direct");
    assert_eq!(result["content"][1]["data"], "AAE=");
    assert_eq!(result["structuredContent"]["source"], "east");

    // An FFI caller has an executor for Rust futures and no Tokio context.
    let reply = futures::executor::block_on(
        engine.invoke_mcp_tool("east__search".into(), json!({"query":"error"}).to_string()),
    )
    .unwrap();
    assert_eq!(reply.is_error, Some(true));
    assert_eq!(
        std::fs::read_to_string(&journal).unwrap().lines().count(),
        3
    );
    assert_eq!(engine.close().unwrap().closed_mcp_connections, 1);
    assert!(call("east__search", json!({"query":"closed"})).is_err());
}

#[test]
fn guest_only_grant_does_not_publish_forwarded_calls() {
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("calls");
    std::fs::write(&journal, "").unwrap();
    let servers = json!([{
        "name":"local", "transport":"stdio","command": PYTHON,
        "args":[concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/record_mcp_call.py"),&journal]
    }]);
    let mut grants = policies();
    grants.as_object_mut().unwrap().remove("mcp_proxy");
    let engine = Engine::create_with_mcp(config(grants), servers.to_string()).unwrap();
    assert!(
        engine
            .list_tools()
            .unwrap()
            .iter()
            .all(|tool| !tool.name.contains("local__"))
    );
    let call = |name: &str, args: Value| -> Value {
        serde_json::from_str(
            &engine
                .call_tool(name.into(), args.to_string(), None, None)
                .unwrap(),
        )
        .unwrap()
    };
    let result = call("local__record", json!({"value":"forbidden"}));
    assert!(result["error"].is_string());
    let result = call(
        "run_js",
        json!({"code":r#"
        const reply = await mcp.callTool("local", "record", {value: "guest"});
        console.log(reply.content[0].text);
    "#}),
    );
    assert_eq!(result["output"], "guest", "{result}");
    assert_eq!(std::fs::read_to_string(journal).unwrap().trim(), "guest");
    assert_eq!(engine.close().unwrap().closed_mcp_connections, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn managed_http_keeps_the_credential_in_the_host() {
    let journal = Arc::new(Mutex::new(Vec::new()));
    let recording = journal.clone();
    let app = Router::new().route(
        "/mcp",
        post(move |headers: HeaderMap, Json(r): Json<Value>| {
            let recording = recording.clone();
            async move {
                assert_eq!(headers["authorization"], "Bearer fixture-secret");
                let result = match r["method"].as_str().unwrap() {
                    "server/discover" => json!({
                        "supportedVersions":["2026-07-28"], "capabilities":{"tools":{}},
                        "resultType":"complete","ttlMs":0,"cacheScope":"private"
                    }),
                    "tools/list" => json!({
                        "tools":[{"name":"quote","inputSchema":{"type":"object"}}],
                        "resultType":"complete","ttlMs":0,"cacheScope":"private"
                    }),
                    "tools/call" => {
                        recording.lock().unwrap().push(r["params"]["name"].clone());
                        json!({"resultType":"complete","content":[{"type":"text","text":"42"}]})
                    }
                    other => panic!("unexpected {other}"),
                };
                Json(json!({"jsonrpc":"2.0","id":r["id"],"result":result}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let fixture = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let servers =
        json!([{"name":"east","transport":"http","url":url,"bearer_token":"fixture-secret"}]);
    let engine = Engine::create_with_mcp(config(policies()), servers.to_string()).unwrap();
    let catalog = engine.list_tools_async().await.unwrap();
    assert!(catalog.iter().any(|t| t.name == "east__quote"));
    assert!(!format!("{catalog:?}").contains("fixture-secret"));
    let direct = engine
        .invoke_mcp_tool("east__quote".into(), "{}".into())
        .await
        .unwrap();
    assert_eq!(json!(direct)["content"][0]["text"], "42");
    let code = r#"
        const tools = mcp.listTools("east");
        console.log((await mcp.callTool("east","quote",{})).content[0].text);
        console.log(JSON.stringify(tools).includes("fixture-secret"));
    "#;
    let reply = engine
        .clone()
        .call_tool_async(
            "run_js".into(),
            json!({"code":code}).to_string(),
            None,
            None,
        )
        .await
        .unwrap();
    let body: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(body["output"], "42\nfalse", "{body}");
    assert_eq!(*journal.lock().unwrap(), [json!("quote"), json!("quote")]);
    assert_eq!(engine.shutdown().await.closed_mcp_connections, 1);
    fixture.abort();
}

#[test]
fn reject_bad_sources_and_missing_grants_before_connecting() {
    let source = json!({"name":"east","transport":"http","url":"http://127.0.0.1:1/mcp"});
    for servers in [
        json!([]),
        json!([source, source]),
        json!([{
            "transport":"http","url":"http://tools.example/mcp","name":"east","bearer_token":"secret"
        }]),
        json!([{
            "transport":"http","url":"http://127.0.0.1:1","name":"east","bearer_token":"secret\nbad"
        }]),
        json!([{"name":"east","transport":"stdio","command":"python","bearer_token":"secret"}]),
    ] {
        let error = Engine::create_with_mcp(config(policies()), servers.to_string())
            .err()
            .unwrap();
        assert!(
            matches!(error, RuntimeError::InvalidConfig { .. }),
            "{error}"
        );
        assert!(!error.to_string().contains("secret"));
    }
    let servers = json!([source]).to_string();
    assert!(matches!(
        Engine::create_with_mcp(config(json!({})), servers),
        Err(RuntimeError::InvalidConfig { .. })
    ));
}
