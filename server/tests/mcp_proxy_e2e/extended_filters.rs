//! Task and event-catalog subscriptions share one child request per source.
//! Exercise real SDK serialization on both sides of the proxy.
use super::{Client, connect, modify_policies, server};
use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    model::*,
    service::{RequestContext, Subscription, SubscriptionContext, SubscriptionSink},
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

const EVENTS: &str = "io.modelcontextprotocol/events";
const CHANGED: &str = "notifications/events/list_changed";

struct Watch {
    sink: SubscriptionSink,
    closed: oneshot::Receiver<()>,
}

#[derive(Clone)]
struct Source {
    created: String,
    version: Arc<AtomicUsize>,
    watches: mpsc::UnboundedSender<Watch>,
}

impl Source {
    fn task(&self, id: &str) -> Task {
        Task::new(id, TaskStatus::Working, &self.created, &self.created).with_ttl_ms(120_000)
    }
}

impl ServerHandler for Source {
    fn get_info(&self) -> ServerConfig {
        let mut caps = ServerCapabilities::builder()
            .enable_tools()
            .enable_tasks()
            .build();
        caps.extensions.get_or_insert_default().insert(
            EVENTS.into(),
            [("listChanged".into(), json!(true))].into_iter().collect(),
        );
        ServerConfig::new(caps)
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(
            ["process", "declined", "denied"]
                .into_iter()
                .map(|name| {
                    serde_json::from_value(json!({"name":name,"inputSchema":{"type":"object"}}))
                        .unwrap()
                })
                .collect(),
        ))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let id = if request.name == "process" {
            "same-id"
        } else {
            request.name.as_ref()
        };
        Ok(CallToolResponse::Task(CreateTaskResult::new(self.task(id))))
    }

    async fn on_custom_request(
        &self,
        request: CustomRequest,
        context: RequestContext<RoleServer>,
    ) -> Result<CustomResult, ErrorData> {
        if request.method == "events/stream" {
            let mut active = CustomNotification::new(
                "notifications/events/active",
                Some(json!({"cursor":null, "truncated":false, "heartbeatMs":5000})),
            );
            active
                .get_meta_mut()
                .set_subscription_id(context.id.clone());
            context
                .peer
                .send_notification(ServerNotification::CustomNotification(active))
                .await
                .unwrap();
            context.ct.cancelled().await;
            return Ok(CustomResult(json!(SubscriptionsListenResult::complete(
                context.id
            ))));
        }
        assert_eq!(request.method, "events/list");
        let version = self.version.load(Ordering::SeqCst);
        let schema = if version < 3 {
            json!({"type":"object"})
        } else {
            json!({"type":"object","required":["state"]})
        };
        let event = |name, description| {
            json!({"name":name,"description":description,"delivery":["poll","push"],
                "inputSchema":{"type":"object"},"payloadSchema":schema})
        };
        Ok(CustomResult(json!({"resultType":"complete","events":[
            event("visible",format!("Visible {}",version / 2)), event("hidden",format!("Hidden {version}"))
        ]})))
    }

    fn accepted_subscription_filter(
        &self,
        requested: &SubscriptionFilter,
    ) -> Option<SubscriptionFilter> {
        let mut accepted = requested.clone();
        if self.version.load(Ordering::SeqCst) == 4 {
            accepted.events_list_changed = None;
        }
        if let Some(ids) = &mut accepted.task_ids {
            assert!(ids.iter().all(|id| id == "same-id" || id == "declined"));
            ids.retain(|id| id == "same-id");
        }
        Some(accepted)
    }

    async fn listen(&self, context: SubscriptionContext) -> Result<(), ErrorData> {
        let (done, closed) = oneshot::channel();
        self.watches
            .send(Watch {
                sink: context.sink().clone(),
                closed,
            })
            .unwrap();
        context.cancelled().await;
        let _ = done.send(());
        Ok(())
    }
}

async fn source(alias: &str) -> (Value, Source, mpsc::UnboundedReceiver<Watch>) {
    let (watches, rx) = mpsc::unbounded_channel();
    let source = Source {
        created: chrono::Utc::now().to_rfc3339(),
        version: Default::default(),
        watches,
    };
    let handler = source.clone();
    let service = StreamableHttpService::new(
        move || Ok(handler.clone()),
        LocalSessionManager::default().into(),
        StreamableHttpServerConfig::default(),
    );
    let app = axum::Router::new().nest_service("/mcp", service);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (
        json!({"name":alias,"url":url,"transport":"http"}),
        source,
        rx,
    )
}

async fn create(client: &Client, name: &'static str) -> String {
    let response = client
        .call_tool_once(CallToolRequestParams::new(name))
        .await
        .unwrap();
    let CallToolResponse::Task(task) = response else {
        panic!("remote handle expected")
    };
    task.task.task_id
}

async fn next(listener: &mut Subscription) -> ServerNotification {
    let item = listener.next().await.unwrap().unwrap();
    assert_eq!(
        item.get_meta().subscription_id().as_ref(),
        Some(listener.id())
    );
    item
}

async fn check_filters(http: bool) {
    let directory = tempfile::tempdir().unwrap();
    let (east, east_source, mut east_rx) = source("east").await;
    let (west, west_source, mut west_rx) = source("west").await;
    let command = server(directory.path(), false, json!([east, west]), false);
    modify_policies(directory.path(), |policies| {
        policies["mcp_tools"] = policies["console"].clone();
        let rule = &mut policies["mcp_proxy"]["policies"][0]["url"];
        *rule = json!(format!(
            "{}\ndenied if {{ input.name == \"hidden\" }}\ndenied if {{ input.operation == \"subscriptions/listen\"; input.arguments.tool == \"denied\" }}",
            rule.as_str().unwrap()
        ));
    });
    let mut config = ClientConfig::default();
    config.capabilities = ClientCapabilities::builder().enable_tasks().build();
    config
        .capabilities
        .extensions
        .get_or_insert_default()
        .insert(EVENTS.into(), Default::default());
    let (client, _child) = connect(command, http, config).await;
    assert_eq!(
        client
            .peer_info()
            .unwrap()
            .capabilities
            .extensions
            .as_ref()
            .unwrap()[EVENTS]["listChanged"],
        true
    );
    let east = create(&client, "east__process").await;
    let west = create(&client, "west__process").await;
    let declined = create(&client, "east__declined").await;
    let denied = create(&client, "east__denied").await;
    assert_ne!(east, west);

    let mut refused = SubscriptionFilter::new();
    refused.task_ids = Some(vec![denied.clone()]);
    let mut empty = client.listen(refused).await.unwrap();
    assert_eq!(empty.acknowledged(), &SubscriptionFilter::new());
    assert!(empty.next().await.unwrap().is_none());
    assert!(east_rx.try_recv().is_err());

    let mut filter = SubscriptionFilter::new();
    filter.events_list_changed = Some(true);
    filter.task_ids = Some(vec![
        west.clone(),
        declined,
        denied,
        "remote-invalid".into(),
        east.clone(),
    ]);
    let mut listener = client.listen(filter.clone()).await.unwrap();
    filter.task_ids = Some(vec![west.clone(), east.clone()]);
    assert_eq!(listener.acknowledged(), &filter);
    let e = east_rx.recv().await.unwrap();
    let w = west_rx.recv().await.unwrap();
    for watch in [&e, &w] {
        let accepted = watch.sink.accepted();
        assert_eq!(accepted.events_list_changed, Some(true));
        assert_eq!(accepted.task_ids.as_ref().unwrap(), &["same-id"]);
    }
    let changed = || ServerNotification::CustomNotification(CustomNotification::new(CHANGED, None));
    let status = |source: &Source, payload| {
        let task = DetailedTask::new(source.task("same-id"), payload);
        ServerNotification::TaskStatusNotification(TaskStatusNotification::new(task.into()))
    };

    // A hidden-only change must not escape, and task statuses are ordering
    // barriers even if two of them arrive in one read.
    east_source.version.store(1, Ordering::SeqCst);
    e.sink.send(changed()).await.unwrap();
    e.sink
        .send(status(&east_source, TaskPayload::Working))
        .await
        .unwrap();
    e.sink
        .send(status(
            &east_source,
            TaskPayload::Completed {
                result: json!({"resultType":"complete","content":[{"type":"text","text":"done"}]})
                    .as_object()
                    .unwrap()
                    .clone(),
            },
        ))
        .await
        .unwrap();
    for expected in [TaskStatus::Working, TaskStatus::Completed] {
        let ServerNotification::TaskStatusNotification(n) = next(&mut listener).await else {
            panic!("unexpected frame")
        };
        assert_eq!(n.params.task.task.task_id, east);
        assert_eq!(n.params.task.status(), expected);
        if expected == TaskStatus::Completed {
            assert_eq!(json!(n.params)["result"]["content"][0]["text"], "done");
        }
    }

    west_source.version.store(2, Ordering::SeqCst);
    w.sink.send(changed()).await.unwrap();
    assert_eq!(next(&mut listener).await.method(), CHANGED);
    w.sink
        .send(status(&west_source, TaskPayload::Cancelled))
        .await
        .unwrap();
    let ServerNotification::TaskStatusNotification(n) = next(&mut listener).await else {
        panic!("task expected")
    };
    assert_eq!(n.params.task.task.task_id, west);
    assert_eq!(n.params.task.status(), TaskStatus::Cancelled);
    listener.cancel().await.unwrap();
    e.closed.await.unwrap();
    w.closed.await.unwrap();

    // Even one missing contributor prevents a global promise. Preserve both
    // independent task watches and suppress the remaining list subscription.
    east_source.version.store(4, Ordering::SeqCst);
    let mut partial = client.listen(filter.clone()).await.unwrap();
    filter.events_list_changed = None;
    assert_eq!(partial.acknowledged(), &filter);
    let e = east_rx.recv().await.unwrap();
    let w = west_rx.recv().await.unwrap();
    assert_eq!(e.sink.accepted().events_list_changed, None);
    west_source.version.store(3, Ordering::SeqCst);
    w.sink.send(changed()).await.unwrap();
    w.sink
        .send(status(&west_source, TaskPayload::Cancelled))
        .await
        .unwrap();
    let ServerNotification::TaskStatusNotification(n) = next(&mut partial).await else {
        panic!("a partially accepted list watch leaked an update")
    };
    assert_eq!(n.params.task.task.task_id, west);
    partial.cancel().await.unwrap();
    e.closed.await.unwrap();
    w.closed.await.unwrap();
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn task_and_event_filters_are_admitted_and_translated_on_both_transports() {
    for http in [false, true] {
        timeout(Duration::from_secs(30), check_filters(http))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn incompatible_catalog_change_terminates_the_event_stream() {
    let check = async {
        let directory = tempfile::tempdir().unwrap();
        let (source, producer, mut watches) = source("east").await;
        let command = server(directory.path(), false, json!([source]), false);
        let (tx, mut frames) = mpsc::unbounded_channel();
        let consumer = super::event_stream::Consumer(tx);
        let (client, _) = connect(command, false, consumer).await;
        let request = CustomRequest::new("events/stream", Some(json!({"name":"east__visible"})));
        let handle = client
            .send_cancellable_request(
                ClientRequest::CustomRequest(request),
                rmcp::service::PeerRequestOptions::no_options(),
            )
            .await
            .unwrap();
        let catalog = watches.recv().await.unwrap();
        assert_eq!(catalog.sink.accepted().events_list_changed, Some(true));
        assert_eq!(
            frames.recv().await.unwrap()["method"],
            "notifications/events/active"
        );
        producer.version.store(3, Ordering::SeqCst);
        catalog
            .sink
            .send(ServerNotification::CustomNotification(
                CustomNotification::new(CHANGED, None),
            ))
            .await
            .unwrap();
        let stopped = frames.recv().await.unwrap();
        assert_eq!(stopped["id"], json!(handle.id));
        assert_eq!(stopped["method"], "notifications/events/terminated");
        assert_eq!(stopped["params"]["error"]["code"], -32023);
        assert_eq!(
            json!(handle.await_response().await.unwrap())["resultType"],
            "complete"
        );
        catalog.closed.await.unwrap();
        client.cancel().await.unwrap();
    };
    timeout(Duration::from_secs(25), check).await.unwrap();
}
