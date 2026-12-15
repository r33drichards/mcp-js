//! Only the response stream of the requesting POST owns source diagnostics.
use super::{VERSION, launch_http, modern, server};
use axum::{Json, Router, response::IntoResponse, routing::post};
use rmcp::{
    ClientServiceExt,
    model::ClientConfig,
    transport::{
        StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::{Value, json};
use std::time::Duration;

const LEVEL: &str = "io.modelcontextprotocol/logLevel";
const URI: &str = "east+docs://readme";

async fn source(Json(request): Json<Value>) -> axum::response::Response {
    let id = &request["id"];
    match request["method"].as_str().unwrap() {
        "server/discover" => Json(json!({"jsonrpc":"2.0","id":id,"result":{
            "resultType":"complete","ttlMs":0,"cacheScope":"private",
            "supportedVersions":[VERSION],"capabilities":{"resources":{},"logging":{}}
        }}))
        .into_response(),
        "resources/read" => {
            let log = |level| {
                json!({"jsonrpc":"2.0","method":"notifications/message","params":{
                    "level":level,"logger":"private source","data":"private payload"
                }})
            };
            let level = request["params"]["_meta"][LEVEL].as_str().unwrap_or("none");
            let result = json!({"jsonrpc":"2.0","id":id,"result":{
                "resultType":"complete","contents":[{"uri":"docs://readme","text":level}]
            }});
            let stream = [log("info"), log("error"), result, log("emergency")]
                .into_iter()
                .map(|message| format!("data: {message}\n\n"))
                .collect::<String>();
            ([("content-type", "text/event-stream")], stream).into_response()
        }
        other => panic!("unexpected request {other}"),
    }
}

async fn read(url: &str, token: &str, request_log: bool) -> Vec<Value> {
    let mut meta = json!({
        "io.modelcontextprotocol/protocolVersion":VERSION,
        "io.modelcontextprotocol/clientInfo":{"name":"logging","version":"1"},
        "io.modelcontextprotocol/clientCapabilities":{}
    });
    if request_log {
        meta[LEVEL] = json!("warning");
    }
    let body = reqwest::Client::new()
        .post(url)
        .bearer_auth(token)
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", VERSION)
        .header("Mcp-Method", "resources/read")
        .header("Mcp-Name", URI)
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"resources/read",
            "params":{"uri":URI,"_meta":meta}}))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!body.contains("private source"));
    assert!(!body.contains("private payload"));
    if let Ok(value) = serde_json::from_str(&body) {
        return vec![value];
    }
    body.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter(|s| !s.trim().is_empty())
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn diagnostics_require_explicit_opt_in_and_a_level_on_each_post() {
    tokio::time::timeout(Duration::from_secs(25), async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let app = Router::new().route("/mcp", post(source));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        for compatibility in [json!([]), json!(["logging"])] {
            let dir = tempfile::tempdir().unwrap();
            let command = server(
                dir.path(),
                true,
                json!([{
                    "name":"east","transport":"http","url":url,
                    "compatibility":compatibility
                }]),
                false,
            );
            let (_proxy, endpoint, token) = launch_http(command).await;
            let transport = StreamableHttpClientTransport::from_config(
                StreamableHttpClientTransportConfig::with_uri(endpoint.clone())
                    .auth_header(token.clone()),
            );
            let client = ClientConfig::default()
                .serve_with_lifecycle(transport, modern())
                .await
                .unwrap();
            assert_eq!(
                client.peer_info().unwrap().capabilities.logging.is_some(),
                compatibility == json!(["logging"])
            );
            client.cancel().await.unwrap();

            // Both requests use the same JSON-RPC ID. The approved stream
            // cannot leak its messages or log level to the other response.
            let (logged, quiet) = tokio::join!(
                read(&endpoint, &token, true),
                read(&endpoint, &token, false)
            );
            for (requested, frames) in [(true, logged), (false, quiet)] {
                let relay = requested && compatibility == json!(["logging"]);
                assert_eq!(frames.len(), if relay { 2 } else { 1 }, "{frames:?}");
                let response = frames.last().unwrap();
                assert_eq!(
                    response["result"]["contents"][0]["text"],
                    if relay { "warning" } else { "none" },
                    "{frames:?}"
                );
                if relay {
                    assert_eq!(frames[0]["method"], "notifications/message");
                    let params = &frames[0]["params"];
                    assert_eq!(params["level"], "error");
                    assert_eq!(params["logger"], "east");
                    assert_eq!(params["data"], "[redacted]");
                }
            }
        }
    })
    .await
    .unwrap();
}
