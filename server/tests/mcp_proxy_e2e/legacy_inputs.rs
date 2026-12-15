//! Legacy callbacks stay on one request-owned source transport. The caller
//! may speak either legacy MCP or the modern multi-round protocol.
#![allow(deprecated)]

use super::{PYTHON, connect, modify_policies, server, stdio_source};
use rmcp::{
    ClientHandler, ErrorData, RoleClient, ServiceExt, model::*, service::RequestContext,
    transport::TokioChildProcess,
};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};
use tokio::time::timeout;

fn old(dir: &Path) -> Value {
    json!({
        "name":"old", "transport":"stdio","command":PYTHON,
        "args":[concat!(env!("CARGO_MANIFEST_DIR"),"/tests/fixtures/mcp_legacy_inputs.py"),dir.join("old")],
        "compatibility":["roots","sampling"]
    })
}

fn config() -> ClientConfig {
    let mut config = ClientConfig::default();
    config.capabilities = serde_json::from_value(json!({
        "elicitation":{"form":{},"url":{}}, "roots":{"listChanged":true},"sampling":{}
    }))
    .unwrap();
    config
}

#[tokio::test]
async fn retries_resume_their_own_legacy_rpc_once() {
    for http in [false, true] {
        timeout(Duration::from_secs(30), async {
            let dir = tempfile::tempdir().unwrap();
            let command = server(dir.path(), false, json!([old(dir.path())]), false);
            let (client, _child) = connect(command, http, config()).await;
            let mut pending = Vec::new();
            for uri in ["memo:first", "memo:second"] {
                let request = ReadResourceRequestParams::new(format!("old+{uri}"));
                let ReadResourceResponse::InputRequired(input) =
                    client.read_resource_once(request.clone()).await.unwrap()
                else {
                    panic!("expected a form")
                };
                let requests = input.input_requests.unwrap();
                assert_eq!(requests.len(), 1);
                let (key, form) = requests.into_iter().next().unwrap();
                assert_eq!(json!(form)["params"]["message"], format!("[old] {uri}"));
                let state = input.request_state.unwrap();
                let answers = [(key, json!({"action":"accept","content":{"value":uri}}))].into();
                let retry = request
                    .with_request_state(state)
                    .with_input_responses(answers);
                pending.push((uri, retry));
            }
            let mut swapped = pending[0].1.clone();
            swapped.uri = pending[1].1.uri.clone();
            assert!(client.read_resource_once(swapped).await.is_err());
            for (uri, retry) in pending.into_iter().rev() {
                let ReadResourceResponse::Complete(done) =
                    client.read_resource_once(retry.clone()).await.unwrap()
                else {
                    panic!("expected the original operation to finish")
                };
                assert_eq!(json!(done.contents)[0]["text"], uri);
                assert!(client.read_resource_once(retry).await.is_err());
            }
            let journal = std::fs::read_to_string(dir.path().join("old")).unwrap();
            let readers: Vec<Value> = journal
                .lines()
                .map(|line| serde_json::from_str::<Value>(line).unwrap())
                .filter(|row| row[1]["method"] == "resources/read")
                .collect();
            assert_eq!(readers.len(), 2);
            assert_ne!(readers[0][0], readers[1][0]);
            client.cancel().await.unwrap();
        })
        .await
        .unwrap();
    }
}

struct LegacyHost;
impl ClientHandler for LegacyHost {
    fn get_info(&self) -> ClientConfig {
        config().with_protocol_version(ProtocolVersion::V_2025_11_25)
    }
    async fn list_roots(
        &self,
        ctx: RequestContext<RoleClient>,
    ) -> Result<ListRootsResult, ErrorData> {
        ctx.peer.notify_roots_list_changed().await.unwrap();
        Ok(ListRootsResult::new(vec![
            Root::new("file:///project"),
            Root::new("file:///private"),
        ]))
    }
    async fn create_message(
        &self,
        request: CreateMessageRequestParams,
        _: RequestContext<RoleClient>,
    ) -> Result<CreateMessageResult, ErrorData> {
        assert_eq!(request.max_tokens, 64);
        Ok(serde_json::from_value(json!({
            "role":"assistant","model":"local-model","content":{"type":"text","text":"draft"}
        }))
        .unwrap())
    }
    async fn create_elicitation(
        &self,
        request: ElicitRequestParams,
        _: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, ErrorData> {
        let params = json!(request);
        assert!(params["message"].as_str().unwrap().starts_with("[east]"));
        if params["mode"] == "url" {
            Ok(ElicitResult::new(ElicitationAction::Decline))
        } else {
            Ok(ElicitResult::new(ElicitationAction::Accept).with_content(json!({"language":"en"})))
        }
    }
}

#[tokio::test]
async fn legacy_host_handles_callbacks_and_modern_rounds() {
    timeout(Duration::from_secs(30), async {
        let dir = tempfile::tempdir().unwrap();
        let east = stdio_source(dir.path(), "east");
        let command = server(dir.path(), false, json!([old(dir.path()), east]), false);
        modify_policies(dir.path(), |policies| {
            policies["mcp_proxy"] = json!({"policies":[{
                "url":r#"inline:rego:package host
                    import rego.v1
                    default allow := true
                    allow := false if { input.uri == "file:///private" }"#,
                "rule":"data.host.allow"
            }]});
        });
        let client = LegacyHost
            .serve(TokioChildProcess::new(command).unwrap())
            .await
            .unwrap();
        for (uri, expected) in [
            ("old+memo:legacy", "draft"),
            ("east+memo:choose", "resumed"),
        ] {
            let result = client
                .read_resource(ReadResourceRequestParams::new(uri))
                .await
                .unwrap();
            assert_eq!(json!(result.contents)[0]["text"], expected);
        }
        client.cancel().await.unwrap();
    })
    .await
    .unwrap();
}
