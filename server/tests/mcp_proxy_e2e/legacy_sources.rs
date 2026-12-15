//! Legacy source watches, callback isolation and diagnostic severity.
#![allow(deprecated)]
use super::{PYTHON, http_endpoint, launch_http, server, start_client};
use rmcp::{
    ClientHandler, RoleClient, ServiceExt,
    model::*,
    service::NotificationContext,
    transport::{
        StreamableHttpClientTransport, TokioChildProcess,
        streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};
use tokio::{
    sync::mpsc,
    time::{sleep, timeout},
};

const URI: &str = "east+memo:one";
const SOURCE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/legacy_source.py"
);

fn proxy(dir: &Path) -> tokio::process::Command {
    server(
        dir,
        false,
        json!([{
            "name":"east","transport":"stdio","command":PYTHON,"args":[SOURCE, dir.join("calls")],
            "compatibility":["logging"]
        }]),
        false,
    )
}

fn records(dir: &Path) -> Vec<Value> {
    std::fs::read_to_string(dir.join("calls"))
        .unwrap()
        .lines()
        .filter_map(|s| serde_json::from_str(s).ok())
        .collect()
}

async fn final_unsubscribe(dir: &Path) {
    loop {
        let calls = records(dir);
        assert!(!calls.iter().any(|v| v[2] == "memo:denied"));
        assert_eq!(
            calls
                .iter()
                .filter(|v| v[1] == "resources/subscribe" && v[2] == "memo:one")
                .count(),
            1
        );
        if calls.iter().any(|v| v[1] == "resources/unsubscribe") {
            assert_eq!(
                calls
                    .iter()
                    .filter(|v| v[1] == "resources/unsubscribe")
                    .count(),
                1
            );
            return;
        }
        sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn modern_listeners_share_only_the_approved_physical_watch() {
    timeout(Duration::from_secs(20), async {
        let dir = tempfile::tempdir().unwrap();
        let (client, _child) = start_client(proxy(dir.path()), false).await;
        let mut first = client
            .listen(
                SubscriptionFilter::builder()
                    .resource_subscriptions([URI, "east+memo:denied", "east+memo:rejected"])
                    .build(),
            )
            .await
            .unwrap();
        assert_eq!(
            first.acknowledged().resource_subscriptions.as_deref(),
            Some([URI.to_string()].as_slice())
        );
        let ServerNotification::ResourceUpdatedNotification(update) =
            first.next().await.unwrap().unwrap()
        else {
            panic!("missing early update")
        };
        assert_eq!(update.params.uri, URI);
        let mut second = client
            .listen(
                SubscriptionFilter::builder()
                    .resource_subscription(URI)
                    .resources_list_changed()
                    .build(),
            )
            .await
            .unwrap();
        assert_eq!(second.acknowledged().resources_list_changed, Some(true));
        first.cancel().await.unwrap();
        client
            .read_resource(ReadResourceRequestParams::new("east+memo:update"))
            .await
            .unwrap();
        let ServerNotification::ResourceUpdatedNotification(update) =
            second.next().await.unwrap().unwrap()
        else {
            panic!("missing update")
        };
        assert_eq!(update.params.uri, URI);
        assert!(matches!(
            second.next().await.unwrap(),
            Some(ServerNotification::ResourceListChangedNotification(_))
        ));
        assert!(
            !records(dir.path())
                .iter()
                .any(|v| v[1] == "resources/unsubscribe")
        );
        second.cancel().await.unwrap();
        final_unsubscribe(dir.path()).await;
        client.cancel().await.unwrap();
    })
    .await
    .unwrap();
}

struct Receiver(mpsc::UnboundedSender<Value>);
impl ClientHandler for Receiver {
    async fn on_resource_updated(
        &self,
        params: ResourceUpdatedNotificationParam,
        _: NotificationContext<RoleClient>,
    ) {
        self.0.send(json!(params.uri)).unwrap();
    }
    async fn on_resource_list_changed(&self, _: NotificationContext<RoleClient>) {
        self.0.send(json!("list")).unwrap();
    }
    async fn on_logging_message(
        &self,
        params: LoggingMessageNotificationParam,
        _: NotificationContext<RoleClient>,
    ) {
        self.0
            .send(json!([params.level, params.logger, params.data]))
            .unwrap();
    }
}

async fn initialized(http: bool) {
    let dir = tempfile::tempdir().unwrap();
    let (tx, mut rx) = mpsc::unbounded_channel();
    let cmd = proxy(dir.path());
    let (client, _child) = if http {
        let (child, url, token) = launch_http(cmd).await;
        let transport = StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(url).auth_header(token),
        );
        (Receiver(tx).serve(transport).await.unwrap(), Some(child))
    } else {
        (
            Receiver(tx)
                .serve(TokioChildProcess::new(cmd).unwrap())
                .await
                .unwrap(),
            None,
        )
    };
    let info = client.peer_info().unwrap();
    let resources = info.capabilities.resources.as_ref().unwrap();
    assert_eq!(resources.subscribe, Some(true));
    assert_eq!(resources.list_changed, Some(true));
    assert!(info.capabilities.logging.is_some());
    client
        .subscribe(SubscribeRequestParams::new(URI))
        .await
        .unwrap();
    assert_eq!(rx.recv().await.unwrap(), URI);
    client
        .read_resource(ReadResourceRequestParams::new("east+memo:update"))
        .await
        .unwrap();
    let updates = [rx.recv().await.unwrap(), rx.recv().await.unwrap()];
    assert!(updates.contains(&json!(URI)) && updates.contains(&json!("list")));
    client
        .unsubscribe(UnsubscribeRequestParams::new(URI))
        .await
        .unwrap();
    final_unsubscribe(dir.path()).await;

    client
        .set_level(SetLevelRequestParams::new(LoggingLevel::Warning))
        .await
        .unwrap();
    let result = client
        .read_resource(ReadResourceRequestParams::new(URI))
        .await
        .unwrap();
    assert_eq!(json!(result)["contents"][0]["text"], "warning");
    assert_eq!(
        rx.recv().await.unwrap(),
        json!(["error", "east", "[redacted]"])
    );
    let calls = records(dir.path());
    let pid = |method| calls.iter().find(|call| call[1] == method).unwrap()[0].clone();
    assert_ne!(pid("resources/subscribe"), pid("logging/setLevel"));
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn initialized_clients_keep_logs_and_watches_on_their_connection() {
    for http in [false, true] {
        timeout(Duration::from_secs(20), initialized(http))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn anonymous_http_cannot_establish_cross_request_watches_or_log_levels() {
    timeout(Duration::from_secs(20), async {
        let dir = tempfile::tempdir().unwrap();
        let (_child, url) = http_endpoint(proxy(dir.path())).await;
        let transport = StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(url),
        );
        let client = ().serve(transport).await.unwrap();
        let info = client.peer_info().unwrap();
        let resources = info.capabilities.resources.as_ref().unwrap();
        assert_ne!(resources.subscribe, Some(true));
        assert_ne!(resources.list_changed, Some(true));
        assert!(info.capabilities.logging.is_none());
        assert!(
            client
                .subscribe(SubscribeRequestParams::new(URI))
                .await
                .is_err()
        );
        assert!(
            client
                .set_level(SetLevelRequestParams::new(LoggingLevel::Warning))
                .await
                .is_err()
        );
        assert!(!records(dir.path()).iter().any(|v| {
            v[1] == "resources/subscribe" || v[1] == "logging/setLevel" || v[1] == "resources/list"
        }));
        client.cancel().await.unwrap();
    })
    .await
    .unwrap();
}
