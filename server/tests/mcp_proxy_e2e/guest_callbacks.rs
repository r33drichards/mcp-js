use super::{PYTHON, modify_policies, server, source_calls, start_client};
use rmcp::model::CallToolRequestParams;
use serde_json::{Value, json};
use std::time::Duration;

async fn exercise(stateful: bool, http: bool) {
    let dir = tempfile::tempdir().unwrap();
    let sources: Vec<_> = ["east", "west", "hand"]
        .into_iter()
        .map(|alias| {
            json!({
                "name":alias,"transport":"stdio","command":PYTHON,
                "args":[concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/guest_callbacks.py"),
                        alias,dir.path().join(alias)]
            })
        })
        .collect();
    let command = server(dir.path(), stateful, json!(sources), false);
    modify_policies(dir.path(), |policies| {
        // The caller policy still checks identity. The pre-hook permits
        // these requests only from an active guest execution.
        policies["mcp_proxy"]["pre"] = json!([{"url":r#"inline:js:function pre(i) {
            return {allow:i.surface === "js" && typeof i.caller.execution_id === "string"}
        }"#}]);
        policies["mcp_tools"] = json!({
            "pre":[{"url":"inline:js:function pre(i) { return {allow:i.server === 'hand' && i.tool === 'choose'} }"}]
        });
    });
    let (client, _child) = start_client(command, http).await;
    assert!(
        !client
            .list_all_tools()
            .await
            .unwrap()
            .iter()
            .any(|t| t.name == "hand__choose")
    );
    let direct = client
        .call_tool(CallToolRequestParams::new("hand__choose"))
        .await;
    assert!(matches!(direct, Err(rmcp::ServiceError::McpError(e)) if e.code.0 == -32001));
    assert!(source_calls(dir.path(), "hand", "tools/call").is_empty());
    let script = include_str!("../fixtures/guest_callbacks.js");
    let save_read = "globalThis.savedRead = mcp.readResource;";
    let mut args = json!({"code":script});
    if stateful {
        // A saved read and the newly injected methods must have distinct
        // callback channels even when both wrappers make their first call.
        let saved = client
            .call_tool(
                CallToolRequestParams::new("run_js").with_arguments(
                    json!({"code":save_read, "wait":true})
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
            )
            .await
            .unwrap();
        let output = &saved.content[0].as_text().unwrap().text;
        let info: Value = serde_json::from_str(output).unwrap();
        args["heap"] = json!(info["heap"].as_str().unwrap());
        args["wait"] = json!(true);
    } else {
        args["code"] = json!(format!("{save_read}\n{script}"));
    }
    let response = client
        .call_tool(
            CallToolRequestParams::new("run_js").with_arguments(args.as_object().unwrap().clone()),
        )
        .await
        .unwrap();
    let output = &response.content[0].as_text().unwrap().text;
    assert!(output.contains("guest callbacks completed"), "{output}");
    for (alias, method, count) in [
        ("east", "resources/read", 7),
        ("west", "prompts/get", 3),
        ("hand", "tools/call", 3),
    ] {
        let calls = source_calls(dir.path(), alias, method);
        assert_eq!(calls.len(), count, "{calls:?}");
        assert_ne!(calls[0]["id"], calls[1]["id"]);
        assert!(calls[1]["params"].get("requestState").is_none());
        assert!(calls[2]["params"].get("inputResponses").is_none());
        assert_eq!(
            calls[2]["params"]["requestState"],
            format!("private-{alias}")
        );
        assert_eq!(
            calls[1]["params"]["inputResponses"]["choice"]["content"]["language"],
            alias
        );
    }
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn individual_guest_promises_suspend_without_replaying_the_program() {
    for stateful in [false, true] {
        for http in [false, true] {
            tokio::time::timeout(Duration::from_secs(60), exercise(stateful, http))
                .await
                .unwrap();
        }
    }
}
