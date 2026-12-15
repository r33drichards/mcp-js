//! Events positions are durable, replayable and distinct from list cursors.
use super::{VERSION, connect, launch_http, modify_policies, producer_url, server};
use rmcp::model::{ClientConfig, ClientRequest, CustomRequest};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::timeout;

const EVENTS: &str = "io.modelcontextprotocol/events";
const NAME: &str = "east__issue.updated";

async fn source(alias: &str) -> (Value, Arc<Mutex<Vec<Value>>>) {
    let journal = Arc::new(Mutex::new(Vec::new()));
    let calls = journal.clone();
    let url = producer_url(move |headers, request| {
        let method = request["method"].as_str().unwrap();
        let params = &request["params"];
        assert_eq!(headers["mcp-method"], method);
        match method {
            "server/discover" => json!({
                "resultType":"complete", "supportedVersions":[VERSION],
                "capabilities":{"extensions":{EVENTS:{}}}, "ttlMs":0, "cacheScope":"private"
            }),
            "events/list" => {
                assert!(!headers.contains_key("mcp-name"));
                json!({"resultType":"complete", "events":[{
                    "name":"issue.updated", "description":"Issue status changed",
                    "delivery":["poll", "push", "webhook"],
                    "inputSchema":{"type":"object","required":["region"],"properties":{
                        "region":{"type":"string","x-mcp-header":"Region"}
                    }},
                    "payloadSchema":{"type":"object", "required":["status"]}
                }]})
            }
            "events/stream" => {
                calls.lock().unwrap().push(params.clone());
                json!({"resultType":"complete"})
            }
            "events/poll" => {
                calls.lock().unwrap().push(params.clone());
                assert_eq!(headers["mcp-name"], "issue.updated");
                assert_eq!(headers["mcp-param-region"], "west");
                assert_eq!(params["name"], "issue.updated");
                assert_eq!(params["maxEvents"], 5);
                if params["cursor"].is_null() {
                    return json!({"resultType":"complete", "events":[], "cursor":"source-first",
                                  "hasMore":true, "truncated":false, "nextPollMs":0});
                }
                assert_eq!(params["cursor"], "source-first");
                assert_eq!(params["maxAgeMs"], 1000);
                json!({"resultType":"complete", "events":[{
                    "name":"issue.updated","eventId":"42","timestamp":chrono::Utc::now().to_rfc3339(),
                    "data":{"status":"closed"}
                }],"cursor":null,"hasMore":false,"truncated":true,"nextPollMs":2000})
            }
            other => panic!("unexpected request to event source: {other}"),
        }
    }).await;
    (json!({"name":alias,"transport":"http","url":url}), journal)
}

fn options(cursor: &Value) -> Value {
    json!({"name":NAME, "arguments":{"region":"west"}, "cursor":cursor, "maxEvents":5,"maxAgeMs":1000})
}

#[tokio::test]
async fn lists_qualified_types_and_filters_delivery_modes() {
    timeout(Duration::from_secs(25), async {
        let dir = tempfile::tempdir().unwrap();
        let (east, east_calls) = source("east").await;
        let (west, west_calls) = source("west").await;
        let mut config = ClientConfig::default();
        config.capabilities.extensions = Some([(EVENTS.to_owned(), Default::default())].into());
        let command = server(dir.path(), false, json!([west, east]), false);
        // Both producers offer push. A caller hook vetoes it for east only,
        // even though the normal caller policy permits both sources.
        modify_policies(dir.path(), |policies| {
            policies["mcp_proxy"]["pre"] = json!([{"url":r#"inline:js:function pre(i) {
                return {allow: !(i.server === "east" && i.method === "events/stream")}
            }"#}]);
        });
        let (client, _) = connect(command, false, config).await;
        assert!(
            client
                .peer_info()
                .unwrap()
                .capabilities
                .extensions
                .as_ref()
                .unwrap()
                .contains_key(EVENTS)
        );
        let send = |method: &'static str, params| {
            client.send_request(ClientRequest::CustomRequest(CustomRequest::new(
                method,
                Some(params),
            )))
        };
        let list = json!(send("events/list", json!({})).await.unwrap());
        assert_eq!(list["events"][0]["name"], NAME);
        assert_eq!(list["events"][1]["name"], "west__issue.updated");
        assert_eq!(list["events"][0]["delivery"], json!(["poll"]));
        assert_eq!(list["events"][1]["delivery"], json!(["poll", "push"]));
        let stream = json!({"name":NAME,"arguments":{"region":"west"}});
        assert!(matches!(
            send("events/stream", stream).await,
            Err(rmcp::ServiceError::McpError(error)) if error.code.0 == -32024
        ));
        assert!(east_calls.lock().unwrap().is_empty());
        let first = json!(send("events/poll", options(&Value::Null)).await.unwrap());
        assert!(first["cursor"].is_string());
        assert_eq!(first["events"], json!([]));
        assert_eq!(first["hasMore"], true);

        let mut params = options(&first["cursor"]);
        params["name"] = json!("west__issue.updated");
        assert!(send("events/poll", params).await.is_err());
        assert!(west_calls.lock().unwrap().is_empty());
        assert_eq!(east_calls.lock().unwrap().len(), 1);
        client.cancel().await.unwrap();
    })
    .await
    .unwrap();
}

async fn poll(url: &str, token: &str, mut params: Value, name: &str, region: &str) -> (u16, Value) {
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion":VERSION,
        "io.modelcontextprotocol/clientInfo":{"name":"events","version":"1"},
        "io.modelcontextprotocol/clientCapabilities":{"extensions":{EVENTS:{}}}
    });
    let response = reqwest::Client::new()
        .post(url)
        .bearer_auth(token)
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", VERSION)
        .header("Mcp-Method", "events/poll")
        .header("Mcp-Name", name)
        .header("Mcp-Param-Region", region)
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"events/poll","params":params}))
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    let response = response.text().await.unwrap();
    let data = response
        .lines()
        .find_map(|line| line.strip_prefix("data:"))
        .unwrap_or(&response);
    let result =
        serde_json::from_str(data).unwrap_or_else(|_| panic!("invalid event response: {response}"));
    (status, result)
}

#[tokio::test]
async fn authenticated_http_can_replay_after_restart_with_original_arguments() {
    timeout(Duration::from_secs(30), async {
        let dir = tempfile::tempdir().unwrap();
        let (east, calls) = source("east").await;
        let command = || server(dir.path(), false, json!([east]), false);
        let (mut child, url, token) = launch_http(command()).await;
        let (status, first) = poll(&url, &token, options(&Value::Null), NAME, "west").await;
        assert_eq!(status, 200, "{first}");
        let cursor = &first["result"]["cursor"];
        assert!(cursor.is_string(), "{first}");
        assert_ne!(cursor, "source-first");
        child.kill().await.unwrap();
        let (mut child, url, token) = launch_http(command()).await;
        for (name, region) in [(NAME, "wrong"), ("wrong", "west")] {
            let (status, wrong) = poll(&url, &token, options(cursor), name, region).await;
            assert_eq!(status, 400, "{wrong}");
            assert_eq!(wrong["error"]["code"], -32020, "{wrong}");
        }
        let mut changed = options(cursor);
        changed["arguments"]["region"] = json!("other");
        let (_, wrong) = poll(&url, &token, changed, NAME, "other").await;
        assert!(wrong["error"].is_object());
        assert_eq!(calls.lock().unwrap().len(), 1);

        for _ in 0..2 {
            let (status, replay) = poll(&url, &token, options(cursor), NAME, "west").await;
            assert_eq!(status, 200, "{replay}");
            let result = &replay["result"];
            assert_eq!(result["events"][0]["name"], NAME, "{replay}");
            assert_eq!(result["events"][0]["eventId"], "42");
            assert_eq!(result["events"][0]["data"]["status"], "closed");
            assert_eq!(result["truncated"], true);
            assert_eq!(result["nextPollMs"], 2000);
            assert_eq!(result.get("cursor"), Some(&Value::Null));
        }
        assert_eq!(calls.lock().unwrap().len(), 3);
        child.kill().await.unwrap();
    })
    .await
    .unwrap();
}
