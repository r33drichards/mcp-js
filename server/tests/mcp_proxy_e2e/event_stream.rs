//! A source controlled by the test writes real Streamable HTTP SSE frames,
//! including multiple streams on the same connection and delayed responses.
use super::{VERSION, connect, launch_http, server};
use axum::{
    Json, Router,
    http::HeaderMap,
    response::{IntoResponse, Response, Sse, sse::Event},
    routing::post,
};
use rmcp::{
    ClientHandler, RoleClient,
    model::{
        ClientConfig, ClientRequest, CustomNotification, CustomRequest, NotificationMetaObject,
    },
    service::{NotificationContext, PeerRequestOptions},
};
use serde_json::{Value, json};
use std::{convert::Infallible, time::Duration};
use tokio::{sync::mpsc, time::timeout};

const EXTENSION: &str = "io.modelcontextprotocol/events";
const ID: &str = "io.modelcontextprotocol/subscriptionId";
const NAME: &str = "east__issue.updated";

struct Stream {
    id: Value,
    params: Value,
    send: mpsc::UnboundedSender<Event>,
}

impl Stream {
    fn frame(&self, kind: &str, mut params: Value) {
        params["_meta"] = json!({ID:self.id});
        let notification = json!({
            "jsonrpc":"2.0","method":format!("notifications/events/{kind}"), "params":params
        });
        self.send
            .send(Event::default().json_data(notification).unwrap())
            .unwrap();
    }

    fn active(&self, ms: u64) {
        self.frame(
            "active",
            json!({"truncated":false,"cursor":null,"heartbeatMs":ms}),
        );
    }

    fn finish(&self) {
        let result = json!({
            "jsonrpc":"2.0","id":self.id,"result":{"resultType":"complete","_meta":{ID:self.id}}
        });
        self.send
            .send(Event::default().json_data(result).unwrap())
            .unwrap();
    }
}

async fn dispatch(
    tx: mpsc::UnboundedSender<Stream>,
    headers: HeaderMap,
    request: Value,
) -> Response {
    let id = &request["id"];
    let result = match request["method"].as_str().unwrap() {
        "server/discover" => json!({"resultType":"complete", "supportedVersions":[VERSION],
            "capabilities":{"extensions":{EXTENSION:{}}}, "ttlMs":0, "cacheScope":"private"}),
        "events/list" => json!({"resultType":"complete","events":[{
            "name":"issue.updated","description":"Issue changed","delivery":["push"],
            "inputSchema":{"type":"object"},
            "payloadSchema":{"type":"object","required":["issue"]}
        }]}),
        "events/stream" => {
            assert_eq!(headers["mcp-name"], "issue.updated");
            assert_eq!(request["params"]["name"], "issue.updated");
            let (send, rx) = mpsc::unbounded_channel();
            tx.send(Stream {
                id: id.clone(),
                params: request["params"].clone(),
                send,
            })
            .unwrap();
            let events = futures::stream::unfold(rx, |mut rx| async move {
                rx.recv()
                    .await
                    .map(|event| (Ok::<_, Infallible>(event), rx))
            });
            return Sse::new(events).into_response();
        }
        "ping" => json!({"resultType":"complete"}),
        other => panic!("unexpected source method {other}"),
    };
    Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response()
}

async fn source(authenticated: bool) -> (Value, mpsc::UnboundedReceiver<Stream>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let app = Router::new().route(
        "/mcp",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            if authenticated {
                assert_eq!(headers["authorization"], "Bearer upstream-test-token");
            } else {
                assert!(!headers.contains_key("authorization"));
            }
            dispatch(tx.clone(), headers, body)
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut source = json!({"name":"east","transport":"http","url":url});
    if authenticated {
        source["auth"] = json!({"type":"bearer", "bearer_env":"TEST_UPSTREAM_TOKEN"});
    }
    (source, rx)
}

pub(super) struct Consumer(pub(super) mpsc::UnboundedSender<Value>);

impl ClientHandler for Consumer {
    fn get_info(&self) -> ClientConfig {
        let mut config = ClientConfig::default();
        config.capabilities.extensions = Some([(EXTENSION.into(), Default::default())].into());
        config
    }

    async fn on_custom_notification(
        &self,
        notification: CustomNotification,
        context: NotificationContext<RoleClient>,
    ) {
        // rmcp 3.14 moves the original metadata with the notification's
        // extensions before constructing NotificationContext.meta.
        let id = context
            .extensions
            .get::<NotificationMetaObject>()
            .unwrap_or(&context.meta)
            .subscription_id();
        self.0
            .send(json!({"id":id,"method":notification.method,"params":notification.params}))
            .unwrap();
    }
}

fn request(cursor: Value) -> ClientRequest {
    ClientRequest::CustomRequest(CustomRequest::new(
        "events/stream",
        Some(json!({
            "name":NAME,"heartbeatMs":1250,"cursor":cursor,
        })),
    ))
}

#[tokio::test]
async fn interleaved_streams_rewrite_positions_recover_and_stop_independently() {
    let check = async {
        let dir = tempfile::tempdir().unwrap();
        let (source, mut opened) = source(false).await;
        let command = server(dir.path(), false, json!([source]), false);
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (client, _) = connect(command, false, Consumer(tx)).await;
        let start = |cursor| {
            client.send_cancellable_request(request(cursor), PeerRequestOptions::no_options())
        };
        let first = start(Value::Null).await.unwrap();
        let source_a = opened.recv().await.unwrap();
        assert_eq!(source_a.params["heartbeatMs"], 1250);
        source_a.active(5000);
        let active = rx.recv().await.unwrap();
        assert_eq!(active["id"], json!(first.id));
        assert_eq!(active["params"]["heartbeatMs"], 5000);
        source_a.frame("heartbeat", json!({"cursor":"quiet"}));
        let heartbeat = rx.recv().await.unwrap();
        let position = &heartbeat["params"]["cursor"];
        assert!(position.is_string());
        assert_ne!(position, "quiet");

        let second = start(position.clone()).await.unwrap();
        let source_b = opened.recv().await.unwrap();
        assert_ne!(source_a.id, source_b.id);
        assert_eq!(source_b.params["cursor"], "quiet");
        source_b.active(5000);
        assert_eq!(rx.recv().await.unwrap()["id"], json!(second.id));
        source_b.frame(
            "error",
            json!({"error":{"code":-32603,"message":"private","data":{"secret":42}}}),
        );
        let recoverable = rx.recv().await.unwrap();
        assert_eq!(recoverable["params"]["error"]["code"], -32603);
        assert!(!recoverable.to_string().contains("private"));
        assert!(!recoverable.to_string().contains("secret"));
        source_b.frame(
            "active",
            json!({"cursor":"after-gap","truncated":true,"heartbeatMs":4000}),
        );
        let gap = rx.recv().await.unwrap();
        assert_eq!(gap["params"]["truncated"], true);
        assert_eq!(gap["params"]["heartbeatMs"], 4000);
        first.cancel(None).await.unwrap();
        source_a.send.closed().await;
        source_b.frame("event",json!({"eventId":"e1","name":"issue.updated","timestamp":"2026-03-01T01:02:03Z","data":{"issue":17},"cursor":"done"}));
        let event = rx.recv().await.unwrap();
        assert_eq!(event["id"], json!(second.id));
        assert_eq!(event["params"]["name"], NAME);
        assert_eq!(event["params"]["data"]["issue"], 17);
        assert_ne!(event["params"]["cursor"], "done");
        source_b.finish();
        let id = json!(second.id);
        let result = json!(second.await_response().await.unwrap());
        assert_eq!(result["resultType"], "complete");
        assert_eq!(result["_meta"][ID], id);

        let third = start(Value::Null).await.unwrap();
        let source_c = opened.recv().await.unwrap();
        source_c.active(5000);
        assert_eq!(rx.recv().await.unwrap()["id"], json!(third.id));
        source_c.frame(
            "terminated",
            json!({"error":{"code":-32024,"message":"Forbidden"}}),
        );
        assert_eq!(
            rx.recv().await.unwrap()["method"],
            "notifications/events/terminated"
        );
        assert_eq!(
            json!(third.await_response().await.unwrap())["resultType"],
            "complete"
        );
        source_c.send.closed().await;

        // No event may arrive before active, and a peer cannot hold open a
        // silent stream indefinitely once it has granted an interval.
        let fourth = start(Value::Null).await.unwrap();
        let source_d = opened.recv().await.unwrap();
        source_d.frame("heartbeat", json!({"cursor":null}));
        assert!(fourth.await_response().await.is_err());
        source_d.send.closed().await;
        let stalled = start(Value::Null).await.unwrap();
        let source_e = opened.recv().await.unwrap();
        source_e.active(250);
        assert_eq!(rx.recv().await.unwrap()["id"], json!(stalled.id));
        assert!(stalled.await_response().await.is_err());
        source_e.send.closed().await;
        client.cancel().await.unwrap();
    };
    timeout(Duration::from_secs(30), check).await.unwrap();
}

#[tokio::test]
async fn aborting_the_outer_http_response_releases_the_child_stream() {
    let check = async {
        let dir = tempfile::tempdir().unwrap();
        let (source, mut opened) = source(true).await;
        let mut command = server(dir.path(), false, json!([source]), false);
        command.env("TEST_UPSTREAM_TOKEN", "upstream-test-token");
        let (mut child, url, token) = launch_http(command).await;
        let outer = reqwest::Client::new().post(url).bearer_auth(token)
            .header("Accept","application/json, text/event-stream")
            .header("Mcp-Method","events/stream")
            .header("Mcp-Name",NAME)
            .header("MCP-Protocol-Version",VERSION)
            .json(&json!({"jsonrpc":"2.0","method":"events/stream","id":"outer","params":{"name":NAME,"_meta":{
                "io.modelcontextprotocol/protocolVersion":VERSION,
                "io.modelcontextprotocol/clientInfo":{"name":"events","version":"1"},
                "io.modelcontextprotocol/clientCapabilities":{"extensions":{EXTENSION:{}}}
            }}}));
        let response = tokio::spawn(outer.send());
        let source = opened.recv().await.unwrap();
        source.active(5000);
        let mut response = response.await.unwrap().unwrap();
        let mut body = String::new();
        while !body.contains("notifications/events/active") {
            let bytes = response
                .chunk()
                .await
                .unwrap()
                .expect("missing active notification");
            body.push_str(std::str::from_utf8(&bytes).unwrap());
        }
        assert!(body.contains("outer"), "{body}");
        drop(response);
        source.send.closed().await;
        child.kill().await.unwrap();
    };
    timeout(Duration::from_secs(25), check).await.unwrap();
}
