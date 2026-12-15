//! Progress is scoped to one downstream connection. Each operation owns its
//! forwarding queue and its registration for exactly as long as its future.
#![allow(deprecated)] // SEP-2577 logging is explicitly compatibility-only.
use crate::service_io::ServiceIo;
use rmcp::{
    RoleServer,
    model::{
        GetMeta, LoggingLevel, LoggingMessageNotificationParam, NumberOrString,
        ProgressNotificationParam, ProgressToken, RequestId, RequestParamsMeta,
        ServerJsonRpcMessage, ServerNotification,
    },
    service::RequestContext,
};
use serde_json::json;
use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{sync::mpsc, time::Instant};

pub(super) const INTERVAL: Duration = Duration::from_millis(100);
const MESSAGE_BYTES: usize = 512;
const MAX_LOG_FRAME: usize = 4096;

pub(super) struct Forwarding<'a> {
    route: &'a super::Route<'a>,
    method: &'static str,
    id: String,
    parent: Option<ProgressToken>,
    guest_progress: bool,
    level: Option<LoggingLevel>,
}

impl Forwarding<'_> {
    async fn allowed(&self, operation: &'static str) -> bool {
        if operation == "notifications/message" {
            return self.level.is_some()
                && self.route.log_level(self.method, &self.id).await == self.level;
        }
        let args = json!({"method": self.method});
        self.route
            .check(operation, Some(&self.id), Some(&args))
            .await
            .is_ok()
            && self.route.approve(operation, false).await.is_ok()
    }
}

impl super::Route<'_> {
    pub(super) async fn progress_context(
        &self,
        method: &'static str,
        id: &str,
    ) -> Option<Forwarding<'_>> {
        let mut owner = Forwarding {
            route: self,
            method,
            id: id.to_owned(),
            parent: self
                .router
                .context
                .and_then(|c| c.meta.get_progress_token()),
            guest_progress: self
                .router
                .guest
                .is_some_and(|guest| guest.options.progress),
            level: self.router.context.and_then(super::logging::requested),
        };
        if (owner.parent.is_some() || owner.guest_progress)
            && !owner.allowed("notifications/progress").await
        {
            owner.parent = None;
            owner.guest_progress = false;
        }
        if owner.level.is_some() && !owner.allowed("notifications/message").await {
            owner.level = None;
        }
        (owner.parent.is_some() || owner.guest_progress || owner.level.is_some()).then_some(owner)
    }
}

pub(crate) fn logging_available(
    manager: Option<&crate::engine::mcp_client::McpClientManager>,
    context: &RequestContext<RoleServer>,
) -> bool {
    super::logging::request_scoped(context)
        && manager.is_some_and(|m| {
            m.proxy().servers().any(|alias| {
                m.source(alias)
                    .is_some_and(|s| super::supports(m, alias, &s.info, "notifications/message"))
            })
        })
}

enum Update {
    Progress(ProgressNotificationParam),
    Log(LoggingMessageNotificationParam),
}

#[derive(Default)]
pub(crate) struct Progress {
    next: AtomicU64,
    active: Mutex<HashMap<ProgressToken, Route>>,
}

struct Route {
    child_id: Option<RequestId>,
    last: Option<(f64, Instant)>,
    updates: Option<mpsc::Sender<Update>>,
    forward_progress: bool,
    level: Option<LoggingLevel>,
    last_log: Option<Instant>,
}

/// A source operation may outlive one incoming HTTP request. Keep only
/// its child token and original permissions across a retry, never a host.
pub(super) struct Registration {
    connection: Arc<Progress>,
    token: ProgressToken,
    progress: bool,
    level: Option<LoggingLevel>,
}

impl Registration {
    fn attach(
        &self,
        progress: bool,
        level: Option<LoggingLevel>,
    ) -> Option<mpsc::Receiver<Update>> {
        let mut active = self.connection.active.lock().unwrap();
        // A terminal frame while parked must never recreate the registration.
        let route = active.get_mut(&self.token)?;
        route.forward_progress = progress && self.progress;
        route.level = level.filter(|level| Some(*level) == self.level);
        // Never deliver stale frames to the next request. A dropped receiver
        // also means no updates are buffered while awaiting user input.
        let (tx, rx) = mpsc::channel(4);
        route.updates = Some(tx);
        Some(rx)
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.connection.active.lock().unwrap().remove(&self.token);
    }
}

impl Progress {
    /// Reserve the child token before the SDK can send the request. Keep the
    /// typed peer future intact so its cancel-on-drop behavior is preserved.
    pub(super) async fn forward<P: RequestParamsMeta, F: Future>(
        self: &Arc<Self>,
        owner: Option<Forwarding<'_>>,
        mut params: P,
        work: impl FnOnce(P) -> F,
    ) -> F::Output {
        let registration = self.start(owner.as_ref(), &mut params);
        Self::relay(owner, registration.as_ref(), work(params)).await
    }

    pub(super) fn start(
        self: &Arc<Self>,
        owner: Option<&Forwarding<'_>>,
        params: &mut impl RequestParamsMeta,
    ) -> Option<Registration> {
        let owner = owner?;
        let registration =
            self.register(owner.parent.is_some() || owner.guest_progress, owner.level);
        params.set_progress_token(registration.token.clone());
        Some(registration)
    }

    pub(super) async fn relay<F: Future>(
        owner: Option<Forwarding<'_>>,
        registration: Option<&Registration>,
        job: F,
    ) -> F::Output {
        let (Some(owner), Some(registration)) = (owner, registration) else {
            return job.await;
        };
        let Some(mut updates) =
            registration.attach(owner.parent.is_some() || owner.guest_progress, owner.level)
        else {
            return job.await;
        };
        tokio::pin!(job);
        loop {
            tokio::select! {
                // Deliver progress queued just before the response even when
                // both were read during a single service loop iteration.
                biased;
                Some(update) = updates.recv() => {
                    let router = owner.route.router;
                    if router.cancel.is_cancelled() { continue; }
                    match update {
                        Update::Progress(mut params) if owner.allowed("notifications/progress").await => {
                            if let (Some(context), Some(parent)) = (router.context, &owner.parent) {
                                params.progress_token = parent.clone();
                                let _ = context.peer.notify_progress(params).await;
                            } else if owner.guest_progress
                                && let Some(guest) = router.guest
                                && guest.report(params).await.is_err()
                            {
                                router.cancel.cancel();
                            }
                        }
                        Update::Log(params) if owner.allowed("notifications/message").await => {
                            if let Some(context) = router.context {
                                let _ = context.peer.notify_logging_message(params).await;
                            }
                        }
                        _ => {}
                    }
                }
                result = &mut job => return result,
            }
        }
    }

    fn register(
        self: &Arc<Self>,
        forward_progress: bool,
        level: Option<LoggingLevel>,
    ) -> Registration {
        // SDK-generated progress tokens are numeric. Use a separate namespace
        // so a concurrent, non-forwarded call cannot ever match a route.
        let seq = self.next.fetch_add(1, Ordering::Relaxed);
        let token = ProgressToken(NumberOrString::String(format!("proxy-{seq}").into()));
        let route = Route {
            child_id: None,
            last: None,
            forward_progress,
            level,
            last_log: None,
            updates: None,
        };
        self.active.lock().unwrap().insert(token.clone(), route);
        Registration {
            connection: self.clone(),
            token,
            progress: forward_progress,
            level,
        }
    }

    /// Capture the SDK's actual JSON-RPC ID just before the first byte is sent.
    pub(crate) fn bind(
        &self,
        token: &ProgressToken,
        id: &RequestId,
        envelope: &mut rmcp::model::RequestMetaObject,
    ) {
        let mut active = self.active.lock().unwrap();
        let Some(route) = active.get_mut(token) else {
            return;
        };
        if route.child_id.is_some() {
            return;
        }
        route.child_id = Some(id.clone());
        if route.forward_progress {
            envelope.set_progress_token(token.clone());
        }
        if let Some(level) = route.level
            && envelope
                .protocol_version()
                .is_some_and(|v| !v.has_initialize())
        {
            envelope.set_log_level(level);
        }
    }

    /// Only called on the originating HTTP POST, never a listener or a replay
    /// GET. Stop observing on the first terminal, oversized or invalid frame.
    pub(crate) fn log_frame(
        &self,
        id: &RequestId,
        data: &str,
        io: &ServiceIo,
        alias: &str,
    ) -> bool {
        if data.trim().is_empty() {
            return true;
        }
        if data.len() > MAX_LOG_FRAME {
            return false;
        }
        let Ok(ServerJsonRpcMessage::Notification(frame)) = serde_json::from_str(data) else {
            return false;
        };
        if frame.notification.get_meta().subscription_id().is_some() {
            return true;
        }
        let ServerNotification::LoggingMessageNotification(log) = frame.notification else {
            return true;
        };
        if io.check("mcp.receive", json!({"server":alias})).is_err() {
            return false;
        }
        let mut active = self.active.lock().unwrap();
        let Some(route) = active
            .values_mut()
            .find(|r| r.child_id.as_ref() == Some(id))
        else {
            return false;
        };
        Self::emit_log(route, log.params.level, alias)
    }

    /// The checked transport invokes this only on a dedicated connection.
    /// Ignore setup diagnostics, unrelated notifications and late messages.
    pub(crate) fn isolated_log(&self, item: &ServerJsonRpcMessage, alias: &str) {
        let ServerJsonRpcMessage::Notification(note) = item else {
            return;
        };
        let ServerNotification::LoggingMessageNotification(log) = &note.notification else {
            return;
        };
        if note.notification.get_meta().subscription_id().is_some() {
            return;
        }
        let mut active = self.active.lock().unwrap();
        if active.len() == 1
            && let Some(route) = active.values_mut().next()
            && route.child_id.is_some()
        {
            Self::emit_log(route, log.params.level, alias);
        }
    }

    fn emit_log(route: &mut Route, level: LoggingLevel, alias: &str) -> bool {
        let Some(minimum) = route.level else {
            return false;
        };
        if (level as u8) < (minimum as u8) || route.last_log.is_some_and(|t| t.elapsed() < INTERVAL)
        {
            return true;
        }
        // Free-form diagnostic data can contain source credentials or text
        // belonging to other users. Only severity and the configured alias
        // are public. A raw source logger name is equally untrusted.
        let public =
            LoggingMessageNotificationParam::new(level, json!("[redacted]")).with_logger(alias);
        if route
            .updates
            .as_ref()
            .is_some_and(|tx| tx.try_send(Update::Log(public)).is_ok())
        {
            route.last_log = Some(Instant::now());
        }
        true
    }

    /// Observe messages in wire order, before the SDK dispatches callbacks on
    /// separate tasks. Never await an external writer in the shared read loop.
    pub(crate) fn receive(&self, item: &ServerJsonRpcMessage) {
        let id = match item {
            ServerJsonRpcMessage::Response(response) => &response.id,
            ServerJsonRpcMessage::Error(error) => {
                let Some(id) = &error.id else { return };
                id
            }
            ServerJsonRpcMessage::Notification(notification) => {
                if let ServerNotification::ProgressNotification(progress) =
                    &notification.notification
                    && notification
                        .notification
                        .get_meta()
                        .subscription_id()
                        .is_none()
                {
                    self.deliver(&progress.params);
                }
                return;
            }
            _ => return,
        };
        self.active
            .lock()
            .unwrap()
            .retain(|_, route| route.child_id.as_ref() != Some(id));
    }

    fn deliver(&self, update: &ProgressNotificationParam) {
        let mut active = self.active.lock().unwrap();
        let Some(route) = active.get_mut(&update.progress_token) else {
            return;
        };
        let value = update.progress;
        if !route.forward_progress
            || route.child_id.is_none()
            || !value.is_finite()
            || value < 0.0
            || route
                .last
                .is_some_and(|(last, when)| value <= last || when.elapsed() < INTERVAL)
        {
            return;
        }
        let mut safe = ProgressNotificationParam::new(update.progress_token.clone(), value);
        safe.total = update
            .total
            .filter(|total| total.is_finite() && *total >= value);
        safe.message = update
            .message
            .as_ref()
            .filter(|s| s.len() <= MESSAGE_BYTES && !s.chars().any(char::is_control))
            .cloned();
        if route
            .updates
            .as_ref()
            .is_some_and(|tx| tx.try_send(Update::Progress(safe)).is_ok())
        {
            route.last = Some((value, Instant::now()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn progress(update: Update) -> ProgressNotificationParam {
        let Update::Progress(params) = update else {
            panic!("unexpected log")
        };
        params
    }

    #[tokio::test(start_paused = true)]
    async fn child_tokens_are_scoped_monotonic_and_retired_on_reply() {
        let connection = Arc::new(Progress::default());
        let a = connection.register(true, None);
        let mut rx_a = a.attach(true, None).unwrap();
        let b = connection.register(true, None);
        let mut rx_b = b.attach(true, None).unwrap();
        let other = Arc::new(Progress::default());
        let c = other.register(true, None);
        let mut rx_c = c.attach(true, None).unwrap();
        assert_ne!(a.token, b.token);
        assert_eq!(a.token, c.token);
        let one = NumberOrString::Number(1);
        connection.bind(&a.token, &one, &mut Default::default());
        connection.bind(
            &b.token,
            &NumberOrString::Number(2),
            &mut Default::default(),
        );
        other.bind(&c.token, &one, &mut Default::default());
        let update = |token: &ProgressToken, value| {
            ProgressNotificationParam::new(token.clone(), value).with_total(10.)
        };
        connection.deliver(&update(&a.token, 1.).with_message("safe"));
        connection.deliver(&update(&a.token, 2.)); // Too soon.
        connection.deliver(&update(&b.token, 3.).with_message("unsafe\nmessage"));
        let forwarded = progress(rx_a.try_recv().unwrap());
        assert_eq!(forwarded.progress, 1.);
        assert_eq!(forwarded.total, Some(10.));
        assert_eq!(forwarded.message.as_deref(), Some("safe"));
        assert_eq!(progress(rx_b.try_recv().unwrap()).message, None);
        assert!(rx_c.try_recv().is_err());

        tokio::time::advance(INTERVAL).await;
        connection.deliver(&update(&a.token, 0.));
        connection.deliver(&update(&a.token, 4.));
        assert_eq!(progress(rx_a.try_recv().unwrap()).progress, 4.);
        let reply = serde_json::from_value(json!({"jsonrpc":"2.0","id":1,"result":{}})).unwrap();
        connection.receive(&reply);
        tokio::time::advance(INTERVAL).await;
        connection.deliver(&update(&a.token, 5.));
        connection.deliver(&update(&b.token, 6.));
        assert!(rx_a.try_recv().is_err());
        assert_eq!(progress(rx_b.try_recv().unwrap()).progress, 6.);
        drop(b);
        assert!(connection.active.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_parked_child_forwards_only_live_frames_to_its_next_request() {
        let connection = Arc::new(Progress::default());
        let child = connection.register(true, None);
        let mut first = child.attach(true, None).unwrap();
        connection.bind(
            &child.token,
            &NumberOrString::Number(7),
            &mut Default::default(),
        );
        let update = |value| ProgressNotificationParam::new(child.token.clone(), value);
        connection.deliver(&update(1.));
        assert_eq!(progress(first.try_recv().unwrap()).progress, 1.);
        drop(first);
        tokio::time::advance(INTERVAL).await;
        connection.deliver(&update(2.));
        let mut second = child.attach(true, Some(LoggingLevel::Debug)).unwrap();
        assert!(second.try_recv().is_err());
        assert!(
            connection.active.lock().unwrap()[&child.token]
                .level
                .is_none()
        );
        connection.deliver(&update(1.));
        connection.deliver(&update(3.));
        assert_eq!(progress(second.try_recv().unwrap()).progress, 3.);
        let reply = serde_json::from_value(json!({"jsonrpc":"2.0","id":7,"result":{}})).unwrap();
        connection.receive(&reply);
        assert!(child.attach(true, None).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn abandoning_an_in_flight_child_clears_its_route() {
        let connection = Arc::new(Progress::default());
        let pending = async {
            let child = connection.register(true, None);
            connection.bind(
                &child.token,
                &NumberOrString::Number(7),
                &mut Default::default(),
            );
            assert_eq!(connection.active.lock().unwrap().len(), 1);
            std::future::pending::<()>().await
        };
        assert!(tokio::time::timeout(INTERVAL, pending).await.is_err());
        assert!(connection.active.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn logs_are_private_to_the_approved_post_and_stop_on_completion() {
        let io = ServiceIo::for_tests();
        let connection = Arc::new(Progress::default());
        let a = connection.register(false, Some(LoggingLevel::Warning));
        let mut first = a.attach(false, Some(LoggingLevel::Warning)).unwrap();
        let b = connection.register(true, None);
        let mut second = b.attach(true, None).unwrap();
        let (one, two) = (NumberOrString::Number(1), NumberOrString::Number(2));
        let mut metadata = rmcp::model::RequestMetaObject::new();
        metadata.set_protocol_version(rmcp::model::ProtocolVersion::V_2026_07_28);
        connection.bind(&a.token, &one, &mut metadata);
        assert_eq!(metadata.log_level(), Some(LoggingLevel::Warning));
        assert!(metadata.get_progress_token().is_none());
        let mut metadata = rmcp::model::RequestMetaObject::new();
        connection.bind(&b.token, &two, &mut metadata);
        assert!(metadata.log_level().is_none());
        let frame = |level| {
            json!({"jsonrpc":"2.0","method":"notifications/message",
            "params":{"logger":"private name","data":"private payload","level":level}})
            .to_string()
        };
        assert!(connection.log_frame(&one, &frame("info"), &io, "east"));
        assert!(first.try_recv().is_err());
        assert!(!connection.log_frame(&two, &frame("error"), &io, "east"));
        assert!(second.try_recv().is_err());
        assert!(connection.log_frame(&one, &frame("error"), &io, "east"));
        let Update::Log(log) = first.try_recv().unwrap() else {
            panic!("unexpected progress")
        };
        assert_eq!(log.level, LoggingLevel::Error);
        assert_eq!(log.data, "[redacted]");
        assert_eq!(log.logger.as_deref(), Some("east"));
        assert!(connection.log_frame(&one, &frame("emergency"), &io, "east"));
        assert!(first.try_recv().is_err());
        assert!(!connection.log_frame(
            &one,
            r#"{"jsonrpc":"2.0","id":1,"result":{}}"#,
            &io,
            "east"
        ));
    }
}
