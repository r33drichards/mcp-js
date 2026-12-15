//! The same caller hook gates compact and structured sources. Host service
//! discovery happens separately, before any request has a caller.
use super::*;

fn compact_west(dir: &Path, command: &mut Command) {
    // Use relative names in the compact syntax so a Windows drive letter
    // cannot be confused with its argument separator.
    std::fs::copy(SOURCE, dir.join("source.py")).unwrap();
    command
        .current_dir(dir)
        .arg("--mcp-server")
        .arg(format!("west=stdio:{PYTHON}:source.py:west:west"));
}

#[tokio::test]
async fn policy_stack_scopes_sources_without_storage_or_tool_grants() {
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();
    let mut command = server(
        dir,
        false,
        json!([
            stdio_source(dir, "east"),
            stdio_source(dir, "off"),
            stdio_source(dir, "limited"),
        ]),
        false,
    );
    compact_west(dir, &mut command);
    modify_policies(dir, |p| {
        p["mcp_proxy"] = json!({
            "stack":["@policy","@execute"],
            "policies":[{"url":r#"inline:rego:package mcp.proxy
                import rego.v1
                default allow := false
                allow if {
                    input.surface == "mcp"
                    input.caller.subject == "reader"
                    input.server in {"east", "west"}
                    input.method in {"resources/list", "resources/read"}
                }
                allow if {
                    input.surface == "mcp"
                    input.caller.subject == "reader"
                    input.server == "limited"
                    input.method in {"prompts/list", "prompts/get"}
                }"#}]
        });
        p["service"] = json!({"policies":[{"rule":"data.service.allow","url":r#"inline:rego:package service
            import rego.v1
            default allow := true
            allow := false if { input.metadata.domain == "mcp_proxy" }
            allow := false if { input.operation == "mcp.call" }
        "#}]});
    });
    let (client, _process) = start_client(command, true).await;
    let resources = client.list_all_resources().await.unwrap();
    for alias in ["east", "west"] {
        let uri = format!("{alias}+docs://readme");
        assert!(resources.iter().any(|r| r.uri == uri));
        assert_eq!(
            read(&client, &uri).await.unwrap()["contents"][0]["text"],
            alias
        );
        assert!(source_calls(dir, alias, "tools/list").is_empty());
    }
    for alias in ["off", "limited"] {
        assert!(
            read(&client, &format!("{alias}+docs://readme"))
                .await
                .is_err()
        );
        assert!(!source_calls(dir, alias, "server/discover").is_empty());
        assert!(source_calls(dir, alias, "resources/list").is_empty());
        assert!(resource_reads(dir, alias).is_empty());
    }
    let prompts = client.list_all_prompts().await.unwrap();
    assert_eq!(
        prompts.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
        ["limited__review", "limited__next"]
    );
    for alias in ["east", "west", "off"] {
        assert!(source_calls(dir, alias, "prompts/list").is_empty());
    }
    assert!(!dir.join("sessions/mcp-proxy.sqlite").exists());
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn explicit_allow_hook_covers_compact_and_json_sources() {
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();
    let mut command = server(dir, false, json!([]), false);
    command
        .arg("--mcp-config")
        .arg(json!([stdio_source(dir, "east")]).to_string());
    compact_west(dir, &mut command);
    modify_policies(dir, |policies| {
        policies["mcp_proxy"] = json!({
            "pre":[{"url":"inline:js:function pre() { return {allow:true} }"}]
        });
    });
    let (client, _) = start_client(command, false).await;
    let catalog = client.list_all_resources().await.unwrap();
    let prompts = client.list_all_prompts().await.unwrap();
    for alias in ["east", "west"] {
        let uri = format!("{alias}+docs://readme");
        assert!(catalog.iter().any(|item| item.uri == uri));
        assert_eq!(
            read(&client, &uri).await.unwrap()["contents"][0]["text"],
            alias
        );
        assert!(
            prompts
                .iter()
                .any(|item| item.name == format!("{alias}__review"))
        );
        assert_eq!(resource_reads(dir, alias).len(), 1);
    }
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn authenticated_pre_hooks_need_approval_and_reject_vetoes_and_redirects() {
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();
    let mut command = server(dir, false, json!([stdio_source(dir, "east")]), false);
    compact_west(dir, &mut command);
    modify_policies(dir, |policies| {
        policies["mcp_proxy"] = json!({"pre":[
            {"url":r#"inline:js:function pre(i) {
                if (i.operation !== "resources/read" || i.surface !== "mcp" ||
                    i.caller.transport !== "http" || i.caller.subject !== "reader" ||
                    i.caller.issuer !== "https://fixture.example/") return false
                if (i.uri === "memo:abstain") return true
                if (i.uri === "memo:redirect") return {allow:true, input:{...i, server:"east"}}
                return {allow:true}
            }"#},
            {"url":r#"inline:js:function pre(i) {
                if (i.server === "west" && i.uri === "memo:private") return false
            }"#}
        ]});
    });
    let (client, _process) = start_client(command, true).await;
    for uri in [
        "west+memo:abstain",
        "west+memo:private",
        "west+memo:redirect",
    ] {
        let error = read(&client, uri).await.unwrap_err();
        assert!(
            matches!(error, ServiceError::McpError(e) if e.code.0 == -32001),
            "{uri}"
        );
    }
    assert!(resource_reads(dir, "east").is_empty());
    assert!(resource_reads(dir, "west").is_empty());
    for uri in ["east+memo:private", "west+docs://readme"] {
        let result = read(&client, uri).await.unwrap();
        assert_eq!(result["contents"][0]["uri"], uri);
    }
    assert_eq!(resource_reads(dir, "east").len(), 1);
    assert_eq!(resource_reads(dir, "west").len(), 1);
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn direct_access_follows_both_policies_while_stubs_are_independent() {
    for grant in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let dir = directory.path();
        let source = json!({
            "name":"east", "transport":"stdio", "command": PYTHON,
            "args":[concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/direct_tools.py"), "east", dir.join("journal")],
        });
        let command = server(dir, false, json!([source]), false);
        if grant {
            modify_policies(dir, |p| p["mcp_tools"] = p["console"].clone());
        }
        let (client, _process) = start_client(command, false).await;
        let tools = client.list_all_tools().await.unwrap();
        assert!(tools.iter().any(|t| t.name == "runjs__east__search"));
        assert_eq!(tools.iter().any(|t| t.name == "east__search"), grant);
        assert!(!tools.iter().any(|t| t.name == "east__view"));
        let result = client
            .call_tool(
                CallToolRequestParams::new("east__search")
                    .with_arguments([("query".to_owned(), json!("q"))].into_iter().collect()),
            )
            .await;
        assert_eq!(result.is_ok(), grant);
        assert_eq!(dir.join("journal").exists(), grant);
        assert!(!dir.join("sessions/mcp-proxy.sqlite").exists());
        client.cancel().await.unwrap();
    }
}

#[tokio::test]
async fn denying_optional_tool_discovery_keeps_content_available() {
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();
    let command = server(
        dir,
        false,
        json!([{
            "name":"east", "transport":"stdio", "command": PYTHON,
            "args":[concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/direct_tools.py"), "east", dir.join("journal")],
        }]),
        false,
    );
    modify_policies(dir, |p| {
        p["service"] = json!({"policies":[{"rule":"data.host.allow", "url":r#"inline:rego:package host
            import rego.v1
            default allow := true
            allow := false if {
                input.operation == "mcp.discover"
                input.metadata.method == "tools/list"
            }"#}]});
    });
    let (client, _process) = start_client(command, false).await;
    assert_eq!(
        read(&client, "east+docs://readme").await.unwrap()["contents"][0]["text"],
        "east"
    );
    assert!(
        client
            .list_all_tools()
            .await
            .unwrap()
            .iter()
            .all(|t| !t.name.contains("east__"))
    );
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn default_tasks_and_events_open_storage_on_first_use() {
    use rmcp::model::{
        CallToolResponse, ClientCapabilities, ClientRequest, CustomRequest, TASKS_EXTENSION_ID,
    };
    const EVENTS: &str = "io.modelcontextprotocol/events";
    let directory = tempfile::tempdir().unwrap();
    let dir = directory.path();
    let url = producer_url(|_, request| match request["method"].as_str().unwrap() {
        "server/discover" => json!({
            "supportedVersions":[VERSION], "resultType":"complete",
            "capabilities":{"tools":{}, "extensions":{TASKS_EXTENSION_ID:{}, EVENTS:{}}},
            "cacheScope":"private","ttlMs":0
        }),
        "tools/list" => json!({
            "tools":[{"name":"process","inputSchema":{"type":"object"}}],
            "resultType":"complete", "cacheScope":"private","ttlMs":0
        }),
        "tools/call" => {
            assert!(request["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"]
                ["extensions"][TASKS_EXTENSION_ID].is_object());
            let created = chrono::Utc::now().to_rfc3339();
            json!({"resultType":"task", "taskId":"upstream", "status":"working",
                "createdAt":created, "lastUpdatedAt":created,"ttlMs":120_000,"pollIntervalMs":1})
        }
        "events/list" => json!({"resultType":"complete","events":[{
            "name":"news","description":"Update","delivery":["poll","webhook"],
            "inputSchema":{"type":"object"},"payloadSchema":{"type":"object"}
        }]}),
        "events/poll" => json!({"resultType":"complete", "events":[], "cursor":"source-position",
            "hasMore":false, "truncated":false, "nextPollMs":1000}),
        method => panic!("unexpected default request {method}"),
    })
    .await;
    let command = server(
        dir,
        false,
        json!([{"name":"east","transport":"http","url":url}]),
        false,
    );
    modify_policies(dir, |p| p["mcp_tools"] = p["console"].clone());
    let mut config = ClientConfig::default();
    config.capabilities = ClientCapabilities::builder().enable_tasks().build();
    config
        .capabilities
        .extensions
        .get_or_insert_default()
        .insert(EVENTS.to_owned(), Default::default());
    let (client, _process) = connect(command, false, config).await;
    let send = |method: &'static str, params| {
        client.send_request(ClientRequest::CustomRequest(CustomRequest::new(
            method,
            Some(params),
        )))
    };
    let types = json!(send("events/list", json!({})).await.unwrap());
    assert_eq!(types["events"][0]["delivery"], json!(["poll"]));
    let db = dir.join("sessions/mcp-proxy.sqlite");
    assert!(!db.exists());
    let page = json!(
        send(
            "events/poll",
            json!({"name":"east__news","cursor":null,"arguments":{}})
        )
        .await
        .unwrap()
    );
    assert!(page["cursor"].is_string());
    assert_ne!(page["cursor"], "source-position");
    assert!(db.exists());
    let response = client
        .call_tool_once(CallToolRequestParams::new("east__process"))
        .await
        .unwrap();
    assert!(matches!(response, CallToolResponse::Task(t) if t.task.task_id.starts_with("remote-")));
    client.cancel().await.unwrap();
}
