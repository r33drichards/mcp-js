//! Admission for 2026-07-28 subscriptions. rmcp acknowledges a typed listen
//! before invoking ServerHandler::listen and its filter hook cannot await.
//! Route just that request through the SDK's async custom handler instead.
//! The in-process marker is required on both transports. Neither an arbitrary
//! custom method nor a header supplied by a client can create one.

mod changes;
pub(crate) mod legacy;
mod source;

pub(super) use changes::EventChanges;

use super::{
    MAX_REQUEST_BYTES, MAX_RESPONSE_BYTES, Route, Router, bounded, cancelled, denied, invalid,
    routing, tasks, unavailable, upstream,
};
use crate::engine::{Engine, mcp_client::McpClientManager};
use axum::{
    body::{Body, to_bytes},
    extract::{Request, State},
    middleware::Next,
    response::{IntoResponse, Response},
};
use futures::{FutureExt, StreamExt, future::try_join_all, stream::FuturesUnordered};
use rmcp::{
    ErrorData, RoleServer,
    model::*,
    service::{RequestContext, SubscriptionEnd},
    transport::{StreamableHttpServerConfig, Transport},
};
use std::{collections::BTreeMap, time::Duration};
use tokio::time::{MissedTickBehavior, interval, timeout};
use tokio_util::sync::CancellationToken;

const LISTEN: &str = "subscriptions/listen";
const ADAPTER: &str = "mcp-js/internal/listen";
const MAX_WATCHES: usize = 64;
const MAX_SOURCES: usize = 16;
const CHILD_QUEUE: usize = 32;
const SEND_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
struct Shutdown(CancellationToken);

pub(super) fn shutdown(context: &RequestContext<RoleServer>) -> CancellationToken {
    context
        .extensions
        .get::<http::request::Parts>()
        .map_or_else(
            || context.extensions.get::<Shutdown>(),
            |parts| parts.extensions.get::<Shutdown>(),
        )
        .map(|token| token.0.clone())
        .unwrap_or_default()
}

#[derive(Clone, Debug)]
struct Pending {
    filter: SubscriptionFilter,
    shutdown: CancellationToken,
}

/// Preserve the SDK-parsed request ID, metadata and extensions. The handler
/// still sees all normal protocol checks before any source I/O.
fn adapt(message: &mut ClientJsonRpcMessage, shutdown: &CancellationToken) -> Option<Pending> {
    let ClientJsonRpcMessage::Request(request) = message else {
        return None;
    };
    let ClientRequest::SubscriptionsListenRequest(listen) = &mut request.request else {
        return None;
    };
    let filter = std::mem::take(&mut listen.params.notifications);
    let mut adapted = CustomRequest::new(ADAPTER, None);
    adapted.extensions = std::mem::take(&mut listen.extensions);
    request.request = ClientRequest::CustomRequest(adapted);
    Some(Pending {
        filter,
        shutdown: shutdown.clone(),
    })
}

/// Transport adapter for the two primary stdio services. EOF ends outstanding
/// listeners while the SDK can still flush the final completion frames.
pub struct SubscriptionService<T> {
    transport: T,
    watches: legacy::Watches,
    shutdown: CancellationToken,
}

impl<T> SubscriptionService<T> {
    pub fn new(transport: T) -> Self {
        let shutdown = CancellationToken::new();
        Self {
            transport,
            watches: legacy::Watches::new(shutdown.clone()),
            shutdown,
        }
    }
}

impl<T: Transport<RoleServer>> Transport<RoleServer> for SubscriptionService<T> {
    type Error = T::Error;

    fn send(
        &mut self,
        message: ServerJsonRpcMessage,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        self.transport.send(message)
    }

    async fn receive(&mut self) -> Option<ClientJsonRpcMessage> {
        let message = tokio::select! {
            biased;
            _ = self.shutdown.cancelled() => return None,
            message = self.transport.receive() => message,
        };
        let Some(mut message) = message else {
            self.shutdown.cancel();
            return None;
        };
        if let Some(pending) = adapt(&mut message, &self.shutdown)
            && let ClientJsonRpcMessage::Request(request) = &mut message
        {
            request.request.extensions_mut().insert(pending);
        } else if let ClientJsonRpcMessage::Request(request) = &mut message
            && matches!(&request.request,ClientRequest::CustomRequest(custom) if custom.method == "events/stream")
        {
            request
                .request
                .extensions_mut()
                .insert(Shutdown(self.shutdown.clone()));
        }
        if let ClientJsonRpcMessage::Request(request) = &mut message {
            request
                .request
                .extensions_mut()
                .insert(self.watches.clone());
        }
        Some(message)
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        self.shutdown.cancel();
        self.transport.close().await
    }
}

/// The SDK's HTTP service constructs its own transport and requires a
/// ServerHandler. Translate only a matching method/body pair on a modern
/// POST. The outer service, Host, Origin and authentication layers have
/// already run. The SDK still validates the request and its protocol version.
pub async fn subscription_adapter(
    State(shutdown): State<CancellationToken>,
    mut request: Request,
    next: Next,
) -> Response {
    if request
        .headers()
        .get("mcp-method")
        .is_some_and(|h| h == "events/stream")
    {
        request.extensions_mut().insert(Shutdown(shutdown));
        return next.run(request).await;
    }
    let headers = request.headers();
    if request.method() != http::Method::POST
        || !headers.get("mcp-method").is_some_and(|h| h == LISTEN)
        || !headers
            .get("mcp-protocol-version")
            .is_some_and(|h| h == ProtocolVersion::V_2026_07_28.as_str())
        || headers.contains_key("mcp-session-id")
    {
        return next.run(request).await;
    }
    if headers.get_all("mcp-method").iter().count() != 1 {
        return http::StatusCode::BAD_REQUEST.into_response();
    }
    let (mut parts, body) = request.into_parts();
    let limit = StreamableHttpServerConfig::default().max_request_body_bytes;
    let Ok(mut bytes) = to_bytes(body, limit).await else {
        return http::StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    if let Ok(mut message) = serde_json::from_slice(&bytes)
        && let Some(pending) = adapt(&mut message, &shutdown)
    {
        let Ok(body) = serde_json::to_vec(&message) else {
            return http::StatusCode::BAD_REQUEST.into_response();
        };
        parts.extensions.insert(pending);
        parts
            .headers
            .insert("mcp-method", http::HeaderValue::from_static(ADAPTER));
        parts.headers.remove(http::header::CONTENT_LENGTH);
        bytes = body.into();
    }
    next.run(Request::from_parts(parts, Body::from(bytes)))
        .await
}

fn interrupted() -> ErrorData {
    ErrorData::internal_error("Subscription interrupted; resubscribe and refresh", None)
}

fn can_subscribe(manager: &McpClientManager, alias: &str, info: &ServerPeerInfo) -> bool {
    super::supports(manager, alias, info, LISTEN)
        && super::supports(manager, alias, info, "resources/read")
        && info
            .capabilities
            .resources
            .as_ref()
            .is_some_and(|r| r.subscribe == Some(true))
}

pub(super) fn advertise(manager: &McpClientManager, caps: &mut ServerCapabilities) {
    changes::advertise(manager, caps);
    if let Some(resources) = &mut caps.resources {
        resources.subscribe = manager
            .proxy()
            .servers()
            .any(|alias| {
                manager
                    .source(alias)
                    .is_some_and(|source| can_subscribe(manager, alias, &source.info))
            })
            .then_some(true);
    }
}

async fn permitted(route: &Route<'_>, uri: &str) -> Result<(), ErrorData> {
    if !can_subscribe(route.router.manager, route.alias, &route.source.info) {
        return Err(unavailable());
    }
    route.check("resources/read", Some(uri), None).await?;
    route.check(LISTEN, Some(uri), None).await
}

#[derive(Default)]
struct Group {
    tasks: BTreeMap<String, String>,
    names: BTreeMap<String, String>,
    filter: SubscriptionFilter,
}

struct Child {
    generation: u64,
    stream: source::Stream,
    deferred: Option<ServerNotification>,
    alias: String,
    /// Keys are original task IDs. The same ID on a different source must
    /// never select a handle from this connection.
    tasks: BTreeMap<String, String>,
    /// Only names in the source's acknowledgment remain in the mapping.
    names: BTreeMap<String, String>,
}

impl Child {
    async fn open(
        router: &Router<'_>,
        alias: &str,
        group: Group,
    ) -> Result<Option<Self>, ErrorData> {
        let Ok(route) = router.route(alias, LISTEN) else {
            return Ok(None);
        };
        let Group {
            mut tasks,
            mut names,
            mut filter,
        } = group;
        let mut uris = vec![];
        for uri in names.keys() {
            if permitted(&route, uri).await.is_ok() {
                uris.push(uri.clone());
            }
        }
        if !uris.is_empty() {
            filter.resource_subscriptions = Some(uris);
        }
        if !tasks.is_empty() {
            filter.task_ids = Some(tasks.keys().cloned().collect());
        }
        if filter == SubscriptionFilter::new() || route.approve(LISTEN, false).await.is_err() {
            return Ok(None);
        }
        // Each SDK handle has its own bounded queue and verifies child IDs
        // and the acknowledged subset. Dropping it also cancels the stream,
        // including when a sibling fails or the parent disconnects.
        let stream = source::Stream::open(&route, filter.clone()).await?;
        let accepted = filter.intersection(stream.acknowledged());
        names.retain(|uri, _| {
            accepted
                .resource_subscriptions
                .as_ref()
                .is_some_and(|uris| uris.contains(uri))
        });
        tasks.retain(|id, _| {
            accepted
                .task_ids
                .as_ref()
                .is_some_and(|ids| ids.contains(id))
        });
        Ok((accepted != SubscriptionFilter::new()).then(|| Self {
            generation: route.source.generation,
            stream,
            deferred: None,
            alias: alias.to_owned(),
            tasks,
            names,
        }))
    }

    async fn next(mut self) -> Result<(Self, Option<ServerNotification>), ErrorData> {
        let notification = match self.deferred.take() {
            Some(item) => Some(item),
            None => self.stream.next().await.map_err(upstream)?,
        };
        if let Some(current) = &notification
            && changes::is_list_notification(current)
        {
            // List notifications invalidate the entire catalog. Collapse only
            // consecutive invalidations of that same catalog. A resource update
            // or a different list is a barrier and must stay in wire order.
            tokio::time::sleep(Duration::from_millis(25)).await;
            for _ in 1..CHILD_QUEUE {
                let Some(next) = self.stream.next().now_or_never() else {
                    break;
                };
                let Some(next) = next.map_err(upstream)? else {
                    break;
                };
                if next.method() != current.method() {
                    self.deferred = Some(next);
                    break;
                }
            }
        }
        if notification.is_none()
            && !matches!(self.stream.end(), Some(SubscriptionEnd::Graceful(_)))
        {
            return Err(interrupted());
        }
        Ok((self, notification))
    }
}

async fn admit(
    router: &Router<'_>,
    runtime: &Engine,
    context: &RequestContext<RoleServer>,
    filter: &SubscriptionFilter,
) -> Result<(Vec<Child>, Vec<changes::Watch>, SubscriptionFilter), ErrorData> {
    bounded(filter, MAX_REQUEST_BYTES)?;
    let uris = filter.resource_subscriptions.as_deref().unwrap_or_default();
    let task_ids = filter.task_ids.as_deref().unwrap_or_default();
    if uris.len() + task_ids.len() > MAX_WATCHES {
        return Err(invalid());
    }
    let mut groups = BTreeMap::<String, Group>::new();
    for uri in uris {
        if let Ok((alias, original)) = routing::route_uri(uri, false) {
            groups
                .entry(alias.to_owned())
                .or_default()
                .names
                .insert(original, uri.clone());
        }
    }
    for handle in task_ids {
        if tasks::is_remote(handle)
            && let Ok((alias, original)) = tasks::watch(runtime, router, handle).await
        {
            let group = groups.entry(alias).or_default();
            if let Some(previous) = group.tasks.insert(original, handle.clone())
                && previous != *handle
            {
                // Two different records cannot share a source's task ID.
                return Err(invalid());
            }
        }
    }
    let mut lists = changes::Watch::prepare(router, runtime, context, filter).await?;
    for list in &lists {
        list.request(&mut groups);
    }
    if groups.len() > MAX_SOURCES {
        return Err(invalid());
    }
    let children = try_join_all(
        groups
            .into_iter()
            .map(|(alias, group)| async move { Child::open(router, &alias, group).await }),
    )
    .await?;
    let mut children: Vec<_> = children.into_iter().flatten().collect();
    let mut accepted = SubscriptionFilter::new();
    lists.retain(|watch| watch.accepted(&children, &mut accepted));
    children.retain(|child| {
        !child.names.is_empty()
            || !child.tasks.is_empty()
            || child.stream.acknowledged().intersection(&accepted) != SubscriptionFilter::new()
    });
    for child in &children {
        for handle in child.tasks.values() {
            accepted
                .task_ids
                .get_or_insert_default()
                .push(handle.clone());
        }
        for qualified in child.names.values() {
            accepted
                .resource_subscriptions
                .get_or_insert_default()
                .push(qualified.clone());
        }
    }
    Ok((children, lists, filter.intersection(&accepted)))
}

pub(super) async fn send(
    context: &RequestContext<RoleServer>,
    mut notification: ServerNotification,
) -> Result<(), ErrorData> {
    notification
        .get_meta_mut()
        .set_subscription_id(context.id.clone());
    timeout(SEND_TIMEOUT, context.peer.send_notification(notification))
        .await
        .map_err(|_| interrupted())?
        .map_err(upstream)
}

async fn check_watch(
    router: &Router<'_>,
    alias: &str,
    generation: u64,
    uri: &str,
) -> Result<(), ErrorData> {
    let route = router.route(alias, LISTEN)?;
    if route.source.generation != generation {
        return Err(interrupted());
    }
    permitted(&route, uri).await?;
    if route.source.info.protocol_version.has_initialize() {
        source::permitted_legacy(&route, uri).await?;
    }
    route.approve(LISTEN, false).await
}

async fn check_task(
    runtime: &Engine,
    router: &Router<'_>,
    alias: &str,
    generation: u64,
    original: &str,
    handle: &str,
) -> Result<(), ErrorData> {
    let route = router.route(alias, LISTEN)?;
    let (owner, id) = tasks::watch(runtime, router, handle).await?;
    if route.source.generation != generation || alias != owner || original != id {
        return Err(interrupted());
    }
    route.approve(LISTEN, false).await
}

async fn task_update(
    router: &Router<'_>,
    runtime: &Engine,
    child: &Child,
    update: TaskStatusNotification,
) -> Result<ServerNotification, ErrorData> {
    let task = update.params.task;
    bounded(&task, MAX_RESPONSE_BYTES)?;
    let original = &task.task.task_id;
    let handle = child.tasks.get(original).ok_or_else(denied)?;
    let route = router.route(&child.alias, LISTEN)?;
    if route.source.generation != child.generation {
        return Err(interrupted());
    }
    route.approve(LISTEN, false).await?;
    // The task resolver rechecks ownership, tool grants and the original
    // source ID before applying the exact same validation as tasks/get.
    let task = tasks::notification(runtime, router, handle, task).await?;
    bounded(&task, MAX_RESPONSE_BYTES)?;
    let params = TaskStatusNotificationParams::new(task);
    Ok(ServerNotification::TaskStatusNotification(
        TaskStatusNotification::new(params),
    ))
}

async fn relay(
    router: &Router<'_>,
    runtime: &Engine,
    context: &RequestContext<RoleServer>,
    filter: &SubscriptionFilter,
) -> Result<(), ErrorData> {
    let (mut children, mut lists, accepted) =
        router.run(admit(router, runtime, context, filter)).await?;
    // A fresh digest can reconcile a list. Individual URI and task updates
    // cannot be reconstructed safely after losing the source connection.
    let recoverable = !lists.is_empty()
        && accepted.resource_subscriptions.is_none()
        && accepted.task_ids.is_none();
    let mut first = Some(accepted);
    loop {
        let outcome = Box::pin(forward(
            router, runtime, context, children, &mut lists, &mut first,
        ))
        .await;
        if first.is_some() || !recoverable || outcome.is_ok() || context.ct.is_cancelled() {
            return outcome;
        }
        let (reopened, current, changes) = router
            .run(changes::reopen(router, runtime, context, &lists))
            .await?;
        children = reopened;
        lists = current;
        for change in changes {
            send(context, change).await?;
        }
    }
}

async fn forward(
    router: &Router<'_>,
    runtime: &Engine,
    context: &RequestContext<RoleServer>,
    children: Vec<Child>,
    lists: &mut [changes::Watch],
    first: &mut Option<SubscriptionFilter>,
) -> Result<(), ErrorData> {
    let mut watches = Vec::new();
    let mut task_watches = Vec::new();
    for child in &children {
        for (original, handle) in &child.tasks {
            task_watches.push((
                child.alias.clone(),
                child.generation,
                original.clone(),
                handle.clone(),
            ));
        }
        for uri in child.names.keys() {
            watches.push((child.alias.clone(), child.generation, uri.clone()));
        }
    }

    // Recheck after admission in case a grant or peer changed while
    // waiting for the last acknowledgment, then periodically during idle time.
    let recheck = async |lists: &[changes::Watch]| {
        for list in lists {
            list.check(router).await?;
        }
        for (alias, generation, uri) in &watches {
            check_watch(router, alias, *generation, uri).await?;
        }
        for (alias, generation, original, handle) in &task_watches {
            check_task(runtime, router, alias, *generation, original, handle).await?;
        }
        Ok::<_, ErrorData>(())
    };
    router.run(recheck(lists)).await?;
    if let Some(accepted) = first.as_ref() {
        let changes = router
            .run(changes::refresh(router, runtime, context, lists))
            .await?;
        let ack = SubscriptionsAcknowledgedNotification::new(
            SubscriptionsAcknowledgedNotificationParams::new(accepted.clone()),
        );
        send(
            context,
            ServerNotification::SubscriptionsAcknowledgedNotification(ack),
        )
        .await?;
        *first = None;
        for change in changes {
            send(context, change).await?;
        }
    }

    // An empty filter has no future deliveries. Complete after the ack so
    // denied or unsupported watches cannot retain all listener permits.
    if children.is_empty() {
        return Ok(());
    }

    // Do not spawn detached forwarders. A slow receiver fills only this
    // listener's child queues. The SDK ends an overflowing stream as lagged.
    let mut pending: FuturesUnordered<_> = children.into_iter().map(Child::next).collect();
    let mut audit = interval(Duration::from_secs(15));
    audit.set_missed_tick_behavior(MissedTickBehavior::Skip);
    audit.tick().await;
    loop {
        tokio::select! {
            biased;
            _ = audit.tick() => router.run(recheck(lists)).await?,
            Some(result) = pending.next(), if !pending.is_empty() => {
                let (child, notification) = result?;
                let Some(notification) = notification else { return Ok(()) };
                if let ServerNotification::ResourceUpdatedNotification(update) = notification {
                    let uri = update.params.uri;
                    let qualified = child.names.get(&uri).ok_or_else(denied)?;
                    let check = check_watch(router, &child.alias, child.generation, &uri);
                    router.run(check).await?;
                    let params = ResourceUpdatedNotificationParam::new(qualified.clone());
                    let update = ResourceUpdatedNotification::new(params);
                    send(context, ServerNotification::ResourceUpdatedNotification(update)).await?;
                } else if let ServerNotification::TaskStatusNotification(update) = notification {
                    let update = router.run(task_update(router, runtime, &child, update)).await?;
                    send(context, update).await?;
                } else {
                    for list in lists.iter_mut() {
                        let check = list.change(router, runtime, context, &child, &notification);
                        if let Some(change) = router.run(check).await? {
                            send(context, change).await?;
                        }
                    }
                }
                pending.push(child.next());
            }
        }
    }
}

pub(crate) async fn custom(
    runtime: &Engine,
    request: CustomRequest,
    context: RequestContext<RoleServer>,
) -> Result<CustomResult, ErrorData> {
    let pending = context
        .extensions
        .get::<http::request::Parts>()
        .map_or_else(
            || context.extensions.get::<Pending>(),
            |parts| parts.extensions.get::<Pending>(),
        );
    let Some(pending) = pending.filter(|_| request.method == ADAPTER) else {
        return Err(ErrorData::new(
            ErrorCode::METHOD_NOT_FOUND,
            request.method,
            None,
        ));
    };
    let manager = runtime.mcp_client_manager().ok_or_else(unavailable)?;
    let router = Router::native(&manager, &context);
    if !router.modern
        || !manager
            .proxy()
            .servers()
            .any(|alias| router.route(alias, LISTEN).is_ok())
    {
        return Err(unavailable());
    }
    let _slot = manager
        .state()
        .listeners
        .try_acquire()
        .map_err(|_| ErrorData::internal_error("MCP proxy listener capacity reached", None))?;
    tokio::select! {
        biased;
        _ = context.ct.cancelled() => return Err(cancelled()),
        _ = pending.shutdown.cancelled() => (),
        result = Box::pin(relay(&router, runtime, &context, &pending.filter)) => result?,
    }
    complete(&context)
}

pub(super) fn complete(context: &RequestContext<RoleServer>) -> Result<CustomResult, ErrorData> {
    let mut result = SubscriptionsListenResult::complete(context.id.clone());
    result
        .meta
        .set_server_info(ServerConfig::default().server_info);
    serde_json::to_value(result)
        .map(CustomResult)
        .map_err(|_| interrupted())
}
