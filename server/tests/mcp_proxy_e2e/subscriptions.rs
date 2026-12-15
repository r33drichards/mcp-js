//! Real child streams with the same IDs on two different connections.
//! The rmcp client refuses any frame before the acknowledgment.
use super::{server, start_client};
use rmcp::{
    ErrorData, ServerHandler,
    model::*,
    service::{Subscription, SubscriptionContext, SubscriptionSink},
    transport::{
        StreamableHttpServerConfig, StreamableHttpService,
        streamable_http_server::session::local::LocalSessionManager,
    },
};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};

pub(super) struct Watch {
    version: Arc<AtomicUsize>,
    sink: SubscriptionSink,
    pub(super) closed: oneshot::Receiver<()>,
}

#[derive(Clone)]
struct Source {
    east: bool,
    version: Arc<AtomicUsize>,
    watches: mpsc::UnboundedSender<Watch>,
}

impl ServerHandler for Source {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_resources()
                .enable_resources_subscribe()
                .enable_resources_list_changed()
                .build(),
        )
    }

    async fn list_resources(
        &self,
        _: Option<PaginatedRequestParams>,
        _: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        let version = self.version.load(Ordering::SeqCst);
        Ok(ListResourcesResult::with_all_items(vec![
            Resource::new(
                "docs://readme",
                if version >= 2 { "Renamed" } else { "README" },
            ),
            Resource::new("memo:denied", format!("Hidden {version}")),
        ]))
    }

    fn accepted_subscription_filter(
        &self,
        requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        let mut accepted = requested.clone();
        if self.east {
            accepted.resources_list_changed = None;
        }
        if let Some(uris) = &mut accepted.resource_subscriptions {
            assert!(
                !uris.iter().any(|s| s == "memo:denied"),
                "denied watch reached the source"
            );
            if self.east {
                uris.retain(|s| s == "docs://readme");
            }
        }
        Some(accepted)
    }

    async fn listen(&self, context: SubscriptionContext) -> Result<(), ErrorData> {
        let (closed, wait) = oneshot::channel();
        let sink = context.sink().clone();
        // Send immediately. The proxy must buffer until *both* sources reply.
        for uri in context.accepted().resource_subscriptions.iter().flatten() {
            sink.notify_resource_updated(uri).await.unwrap();
        }
        self.watches
            .send(Watch {
                version: self.version.clone(),
                sink,
                closed: wait,
            })
            .unwrap();
        context.cancelled().await;
        let _ = closed.send(());
        Ok(())
    }
}

pub(super) async fn source(alias: &str) -> (Value, mpsc::UnboundedReceiver<Watch>) {
    let (watches, rx) = mpsc::unbounded_channel();
    let source = Source {
        east: alias == "east",
        version: Default::default(),
        watches,
    };
    let service = StreamableHttpService::new(
        move || Ok(source.clone()),
        LocalSessionManager::default().into(),
        StreamableHttpServerConfig::default(),
    );
    let app = axum::Router::new().nest_service("/mcp", service);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (json!({"name":alias, "transport":"http", "url":url}), rx)
}

async fn update(listener: &mut Subscription) -> String {
    let notification = listener.next().await.unwrap().unwrap();
    assert_eq!(
        notification.get_meta().subscription_id().as_ref(),
        Some(listener.id())
    );
    let ServerNotification::ResourceUpdatedNotification(update) = notification else {
        panic!("expected an update")
    };
    update.params.uri
}

async fn check_subscriptions(http: bool) {
    let directory = tempfile::tempdir().unwrap();
    let (east, mut east_rx) = source("east").await;
    let (west, mut west_rx) = source("west").await;
    let command = server(directory.path(), http, json!([east, west]), false);
    let (client, _child) = start_client(command, http).await;
    assert_eq!(
        client
            .peer_info()
            .unwrap()
            .capabilities
            .resources
            .as_ref()
            .unwrap()
            .subscribe,
        Some(true)
    );

    // Sending the adapter name directly must never initiate a subscription.
    let forged = CustomRequest::new("mcp-js/internal/listen", Some(json!({"notifications":{}})));
    let err = client
        .send_request(ClientRequest::CustomRequest(forged))
        .await
        .unwrap_err();
    assert!(
        matches!(err, rmcp::ServiceError::McpError(err) if err.code == ErrorCode::METHOD_NOT_FOUND)
    );

    let requested = SubscriptionFilter::builder()
        .tools_list_changed()
        .resources_list_changed()
        .resource_subscriptions([
            "west+memo:two",
            "east+memo:denied",
            "east+docs://readme",
            "west+docs://readme",
            "east+memo:two",
            "docs://readme",
        ])
        .build();
    let mut first = client.listen(requested).await.unwrap();
    let east = east_rx.recv().await.unwrap();
    let west = west_rx.recv().await.unwrap();
    let expected = ["west+memo:two", "east+docs://readme", "west+docs://readme"];
    assert_eq!(
        first.acknowledged(),
        &SubscriptionFilter::builder()
            .resource_subscriptions(expected)
            .build()
    );
    let mut updates = [
        update(&mut first).await,
        update(&mut first).await,
        update(&mut first).await,
    ];
    updates.sort();
    let mut sorted = expected;
    sorted.sort();
    assert_eq!(updates, sorted);

    let mut second = client
        .listen(
            SubscriptionFilter::builder()
                .resource_subscription("west+memo:two")
                .build(),
        )
        .await
        .unwrap();
    let other = west_rx.recv().await.unwrap();
    assert_eq!(update(&mut second).await, "west+memo:two");
    first.cancel().await.unwrap();
    east.closed.await.unwrap();
    west.closed.await.unwrap();
    other
        .sink
        .notify_resource_updated("memo:two")
        .await
        .unwrap();
    assert_eq!(update(&mut second).await, "west+memo:two");
    drop(second);
    other.closed.await.unwrap();
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn admits_only_acknowledged_watches_and_cleans_up_independently() {
    for http in [false, true] {
        timeout(Duration::from_secs(25), check_subscriptions(http))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn list_changes_only_report_visible_differences() {
    timeout(Duration::from_secs(25), async {
        let directory = tempfile::tempdir().unwrap();
        let (west, mut rx) = source("west").await;
        let command = server(directory.path(), false, json!([west]), false);
        let (client, _child) = start_client(command, false).await;
        let filter = SubscriptionFilter::builder()
            .resources_list_changed()
            .resource_subscription("west+docs://readme")
            .build();
        let mut listener = client.listen(filter.clone()).await.unwrap();
        assert_eq!(listener.acknowledged(), &filter);
        let watch = rx.recv().await.unwrap();
        assert_eq!(update(&mut listener).await, "west+docs://readme");

        // The resource update is a barrier behind the hidden list change.
        watch.version.store(1, Ordering::SeqCst);
        watch.sink.notify_resource_list_changed().await.unwrap();
        watch
            .sink
            .notify_resource_updated("docs://readme")
            .await
            .unwrap();
        assert_eq!(update(&mut listener).await, "west+docs://readme");

        watch.version.store(2, Ordering::SeqCst);
        for _ in 0..3 {
            watch.sink.notify_resource_list_changed().await.unwrap();
        }
        watch
            .sink
            .notify_resource_updated("docs://readme")
            .await
            .unwrap();
        assert!(matches!(
            listener.next().await.unwrap(),
            Some(ServerNotification::ResourceListChangedNotification(_))
        ));
        assert_eq!(update(&mut listener).await, "west+docs://readme");
        let visible = client.list_resources(None).await.unwrap();
        assert!(
            visible
                .resources
                .iter()
                .any(|r| r.uri == "west+docs://readme" && r.name == "Renamed")
        );
        listener.cancel().await.unwrap();
        watch.closed.await.unwrap();
        client.cancel().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn stdio_eof_finishes_with_the_outer_request_id_and_releases_watches() {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let check = async {
        let directory = tempfile::tempdir().unwrap();
        let (east, mut rx) = source("east").await;
        let mut proxy = server(directory.path(), false, json!([east]), false)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = proxy.stdin.take().unwrap();
        let mut lines = BufReader::new(proxy.stdout.take().unwrap()).lines();
        let request = json!({
            "jsonrpc":"2.0","id":"outer-42","method":"subscriptions/listen",
            "params":{"notifications":{"resourceSubscriptions":["east+docs://readme","east+memo:two"]},
                "_meta":{
                    "io.modelcontextprotocol/protocolVersion": super::VERSION,
                    "io.modelcontextprotocol/clientInfo":{"name":"watch","version":"1"},
                    "io.modelcontextprotocol/clientCapabilities":{}
                }
            }
        });
        input
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let ack: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(
            ack["method"], "notifications/subscriptions/acknowledged",
            "{ack}"
        );
        assert_eq!(
            ack["params"]["notifications"],
            json!({"resourceSubscriptions":["east+docs://readme"]})
        );
        let watch = rx.recv().await.unwrap();
        let update: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(update["params"]["uri"], "east+docs://readme");
        drop(input);
        let result: Value =
            serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(result["id"], "outer-42");
        assert_eq!(result["result"]["resultType"], "complete");
        let id = "io.modelcontextprotocol/subscriptionId";
        assert_eq!(ack["params"]["_meta"][id], "outer-42");
        assert_eq!(update["params"]["_meta"][id], "outer-42");
        assert_eq!(result["result"]["_meta"][id], "outer-42");
        watch.closed.await.unwrap();
        assert!(proxy.wait().await.unwrap().success());
    };
    timeout(Duration::from_secs(25), check).await.unwrap();
}

#[tokio::test]
async fn list_only_listener_refreshes_on_reconnect_and_ends_on_lost_coverage() {
    // Generation two has a changed visible list. Generation three no longer
    // advertises changes and cannot honor the existing acknowledgment.
    let producer = r#"
import json, os, pathlib, sys, threading, time
base = pathlib.Path(sys.argv[1])
generation = 1 + len(list(base.glob("started-*")))
(base / ("started-%d" % generation)).touch()
def disconnect():
    while not (base / ("stop-%d" % generation)).exists():
        time.sleep(0.02)
    os._exit(0)
threading.Thread(target=disconnect, daemon=True).start()
def send(message):
    print(json.dumps(dict(message,jsonrpc="2.0")),flush=True)
for line in sys.stdin:
    r = json.loads(line)
    if "id" not in r:
        continue
    result = {"resultType":"complete","ttlMs":0,"cacheScope":"private"}
    if r["method"] == "server/discover":
        result.update(supportedVersions=["2026-07-28"],
                      capabilities={"resources":{"listChanged":generation<3}})
    elif r["method"] == "resources/list":
        result.update(resources=[{"uri":"docs://test","name":"revision-%d"%generation}])
    elif r["method"] == "resources/templates/list":
        result.update(resourceTemplates=[])
    elif r["method"] == "subscriptions/listen":
        send({"method":"notifications/subscriptions/acknowledged","params":{
            "notifications":{"resourcesListChanged":True},
            "_meta":{"io.modelcontextprotocol/subscriptionId":r["id"]}}})
        continue
    send({"id":r["id"],"result":result})
"#;
    let check = async {
        let dir = tempfile::tempdir().unwrap();
        let source = json!({"name":"east","transport":"stdio","command":super::PYTHON,
            "args":["-c",producer,dir.path()]});
        let command = server(dir.path(), false, json!([source]), false);
        let (client, _) = start_client(command, false).await;
        let filter = SubscriptionFilter::builder()
            .resources_list_changed()
            .build();
        let mut listener = client.listen(filter.clone()).await.unwrap();
        assert_eq!(listener.acknowledged(), &filter);
        std::fs::write(dir.path().join("stop-1"), "").unwrap();
        let changed = listener.next().await.unwrap().unwrap();
        assert_eq!(changed.method(), "notifications/resources/list_changed");
        assert_eq!(
            changed.get_meta().subscription_id().as_ref(),
            Some(listener.id())
        );
        let resources = client.list_resources(None).await.unwrap().resources;
        assert!(resources.iter().any(|r| r.name == "revision-2"));
        std::fs::write(dir.path().join("stop-2"), "").unwrap();
        assert!(listener.next().await.is_err());
        assert!(dir.path().join("started-3").exists());
        client.cancel().await.unwrap();
    };
    timeout(Duration::from_secs(40), check).await.unwrap();
}

#[tokio::test]
async fn watches_only_readable_catalogs_but_requires_every_readable_source() {
    let check = async {
        for visible in [false, true] {
            let directory = tempfile::tempdir().unwrap();
            let (west, mut west_rx) = source("west").await;
            let (east, mut east_rx) = source("east").await;
            // The hidden server also exposes skills, but cannot announce changes.
            let hidden = super::stdio_source(directory.path(), "hidden");
            let command = server(directory.path(), false, json!([west, east, hidden]), false);
            super::modify_policies(directory.path(), |policies| {
                let rule = &mut policies["mcp_proxy"]["policies"][0]["url"];
                *rule = json!(format!(
                    r#"{}
                    denied if {{ input.method == "resources/templates/list" }}
                    denied if {{ input.server == "hidden" }}
                    denied if {{ input.server == "east"; input.method == "subscriptions/listen" }}
                    denied if {{ input.server == "east"; input.method == "resources/list"; {} }}
                "#,
                    rule.as_str().unwrap(),
                    !visible
                ));
            });
            let (client, _) = start_client(command, false).await;
            let filter = SubscriptionFilter::builder()
                .resources_list_changed()
                .build();
            let mut listener = client.listen(filter.clone()).await.unwrap();
            assert!(east_rx.try_recv().is_err());
            for method in [
                "resources/list",
                "resources/templates/list",
                "skills/list",
                "subscriptions/listen",
            ] {
                assert!(super::source_calls(directory.path(), "hidden", method).is_empty());
            }
            if visible {
                assert_eq!(listener.acknowledged(), &SubscriptionFilter::new());
                assert!(listener.next().await.unwrap().is_none());
                assert!(west_rx.try_recv().is_err());
            } else {
                assert_eq!(listener.acknowledged(), &filter);
                let watch = west_rx.recv().await.unwrap();
                watch.version.store(2, Ordering::SeqCst);
                watch.sink.notify_resource_list_changed().await.unwrap();
                assert!(matches!(
                    listener.next().await.unwrap(),
                    Some(ServerNotification::ResourceListChangedNotification(_))
                ));
                listener.cancel().await.unwrap();
                watch.closed.await.unwrap();
            }
            client.cancel().await.unwrap();
        }
    };
    timeout(Duration::from_secs(25), check).await.unwrap();
}
