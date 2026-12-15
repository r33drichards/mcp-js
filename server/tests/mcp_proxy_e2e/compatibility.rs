//! Deprecated operations are input requests in modern MCP. No independent
//! roots/list or sampling/createMessage RPC may be sent to a modern client.
use super::{connect, modify_policies, resource_reads, server, stdio_source};
use rmcp::model::{ClientConfig, ReadResourceRequestParams, ReadResourceResponse};
use serde_json::json;
use std::time::Duration;

async fn exercise(http: bool) {
    let dir = tempfile::tempdir().unwrap();
    let mut east = stdio_source(dir.path(), "east");
    east["compatibility"] = json!(["roots", "sampling"]);
    let west = stdio_source(dir.path(), "west");
    let command = server(dir.path(), false, json!([east, west]), false);
    modify_policies(dir.path(), |policies| {
        policies["mcp_proxy"] = json!({"policies":[{
            "url":r#"inline:rego:package host
                import rego.v1
                default allow := true
                allow := false if {
                    input.operation == "roots/list"
                    input.uri == "file:///private"
                }"#,
            "rule":"data.host.allow"
        }]});
    });
    let mut config = ClientConfig::default();
    config.capabilities.roots = Some(Default::default());
    config.capabilities.sampling = Some(Default::default());
    let (client, _child) = connect(command, http, config).await;

    let request = ReadResourceRequestParams::new("east+memo:sample");
    let ReadResourceResponse::InputRequired(input) =
        client.read_resource_once(request.clone()).await.unwrap()
    else {
        panic!("expected both deprecated input requests")
    };
    let pending = json!(input.input_requests);
    assert_eq!(pending["paths"]["method"], "roots/list");
    assert_eq!(pending["draft"]["method"], "sampling/createMessage");
    assert_eq!(pending["draft"]["params"]["maxTokens"], 100);
    let draft = json!({
        "role":"assistant", "content":{"type":"text","text":"World"},
        "model":"model-a", "stopReason":"endTurn"
    });
    let roots = json!({"roots":[{"uri":"file:///allowed"},{"uri":"file:///private"}]});
    let retry = request
        .with_request_state(input.request_state.unwrap())
        .with_input_responses([("paths".into(), roots), ("draft".into(), draft.clone())].into());
    let ReadResourceResponse::Complete(reply) = client.read_resource_once(retry).await.unwrap()
    else {
        panic!("expected a completed read")
    };
    assert_eq!(json!(reply.contents)[0]["text"], "complete");

    // Reject unsupported context, excessive tokens and a second generation
    // within one series. Even with host consent, west has no opt-in.
    for uri in [
        "east+memo:sample-context",
        "east+memo:sample-oversized",
        "west+memo:sample",
    ] {
        let request = ReadResourceRequestParams::new(uri);
        assert!(
            client.read_resource_once(request).await.is_err(),
            "accepted {uri}"
        );
    }
    let request = ReadResourceRequestParams::new("east+memo:sample-twice");
    let ReadResourceResponse::InputRequired(input) =
        client.read_resource_once(request.clone()).await.unwrap()
    else {
        panic!("expected sampling request")
    };
    let retry = request
        .with_request_state(input.request_state.unwrap())
        .with_input_responses([("draft".into(), draft)].into());
    assert!(client.read_resource_once(retry).await.is_err());

    let journal = resource_reads(dir.path(), "east");
    assert_eq!(journal.len(), 6);
    let caps = &journal[0]["_meta"]["io.modelcontextprotocol/clientCapabilities"];
    assert_eq!(caps["roots"], json!({}));
    assert_eq!(caps["sampling"], json!({}));
    let answers = &journal[1]["inputResponses"];
    assert_eq!(
        answers["paths"]["roots"],
        json!([{"uri":"file:///allowed"}])
    );
    assert_eq!(answers["draft"]["content"]["text"], "World");
    let west = resource_reads(dir.path(), "west");
    assert_eq!(west.len(), 1);
    let caps = &west[0]["_meta"]["io.modelcontextprotocol/clientCapabilities"];
    assert!(caps.get("roots").is_none() && caps.get("sampling").is_none());
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn modern_roots_and_sampling_require_separate_compatibility_opt_in() {
    for http in [false, true] {
        tokio::time::timeout(Duration::from_secs(30), exercise(http))
            .await
            .unwrap();
    }
}
