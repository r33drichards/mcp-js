//! The operator's credential belongs to the selected HTTP source.
use super::*;

#[tokio::test]
async fn invalid_or_unapproved_bearer_fails_before_contacting_the_source() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    for (token, denied) in [
        (None, None),
        (Some(""), None),
        (Some("invalid\nheader"), None),
        (Some("some-token"), Some("identity.readCredential")),
        (Some("some-token"), Some("runtime.environment")),
        (Some("some-token"), Some("mcp.attachCredential")),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let source = json!({"name":"east","transport":"http","url":url,
            "auth":{"type":"bearer","bearer_env":"TEST_UPSTREAM_TOKEN"}});
        let mut command = server(dir.path(), false, json!([source]), false);
        command.env_remove("TEST_UPSTREAM_TOKEN");
        if let Some(value) = token {
            command.env("TEST_UPSTREAM_TOKEN", value);
        }
        if let Some(operation) = denied {
            modify_policies(dir.path(), |policies| {
                policies["service"] = json!({"pre":[{"url":format!(
                    "inline:js:function pre(i) {{ return {{allow: i.operation !== '{operation}'}} }}"
                )}]});
            });
        }
        let output = timeout(Duration::from_secs(15), command.output())
            .await
            .unwrap()
            .unwrap();
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!stderr.contains("some-token") && !stderr.contains("invalid\nheader"));
        if denied.is_none() {
            assert!(stderr.contains("bearer_env"), "{stderr}");
        }
    }
    assert!(
        timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn only_the_selected_source_receives_the_token_on_discovery_and_tool_calls() {
    let dir = tempfile::tempdir().unwrap();
    let url = producer_url(|headers, request| {
        assert_eq!(headers["authorization"], "Bearer upstream-test-token");
        match request["method"].as_str().unwrap() {
            "server/discover" => json!({"resultType":"complete", "supportedVersions":[VERSION],
                "capabilities":{"tools":{}}, "ttlMs":0, "cacheScope":"private"}),
            "tools/list" => json!({"resultType":"complete","tools":[{
                "name":"list_watches","inputSchema":{"type":"object"}
            }]}),
            "tools/call" => {
                assert_eq!(request["params"]["name"], "list_watches");
                json!({"resultType":"complete","content":[{"type":"text","text":"ready"}]})
            }
            "ping" => json!({"resultType":"complete"}),
            other => panic!("unexpected request: {other}"),
        }
    })
    .await;
    // A stdio source declared first must neither inherit the token nor set an
    // override for its name. Keep an ordinary variable to check the scope.
    let child = r#"
import os, runpy, sys
assert "TEST_UPSTREAM_TOKEN" not in os.environ
assert os.environ["ORDINARY"] == "present"
sys.argv.pop(0)
runpy.run_path(sys.argv[0], run_name="__main__")
"#;
    let sources = json!([
        {"name":"west","transport":"stdio","command":PYTHON,
         "args":["-c",child,SOURCE,"west",dir.path().join("west")],
         "env":{"TEST_UPSTREAM_TOKEN":"override","ORDINARY":"present"}},
        {"name":"east","transport":"http","url":url,
         "auth":{"type":"bearer","bearer_env":"TEST_UPSTREAM_TOKEN"}}
    ]);
    let mut command = server(dir.path(), false, sources, false);
    command.env("TEST_UPSTREAM_TOKEN", "upstream-test-token");
    modify_policies(dir.path(), |p| p["mcp_tools"] = p["console"].clone());
    let (client, _) = start_client(command, false).await;
    let result = client
        .call_tool(CallToolRequestParams::new("east__list_watches"))
        .await
        .unwrap();
    assert_eq!(json!(result)["content"][0]["text"], "ready");
    client.cancel().await.unwrap();
}
