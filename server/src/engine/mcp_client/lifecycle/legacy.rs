//! The shared legacy channel carries only client-initiated watches. A source
//! that can call back into a host needs a fresh, request-owned channel.
use super::*;
use crate::engine::mcp_client::McpClientManager;
use crate::mcp_proxy::legacy::Callbacks;
use rmcp::model::{ServerJsonRpcMessage, ServerNotification, SubscriptionFilter};
use std::{
    collections::HashMap,
    sync::{Mutex, Weak},
};
use tokio::sync::mpsc;

pub(crate) struct Isolated {
    pub source: ProxySource,
    service: RunningService<RoleClient, Callbacks>,
}

impl Isolated {
    pub(crate) fn close(&self) {
        self.service.cancellation_token().cancel();
    }
}

impl Drop for Isolated {
    fn drop(&mut self) {
        self.close();
    }
}

impl McpClientManager {
    pub(crate) async fn isolated(
        &self,
        name: &str,
        generation: u64,
        callbacks: Option<Callbacks>,
    ) -> Result<Isolated, String> {
        let mut source = self.source(name).ok_or("MCP source unavailable")?;
        if generation != source.generation {
            return Err("Stale MCP connection".into());
        }
        let server = self.servers[name]
            .connection()
            .ok_or("MCP source unavailable")?;
        let signals = Arc::new(ConnectionSignals {
            isolated: Some(source.info.protocol_version.has_initialize()),
            owner_closed: Some(source.legacy.closed.clone()),
            ..Default::default()
        });
        let handler = callbacks.unwrap_or_else(Callbacks::disabled);
        let service = tokio::select! {
            biased;
            _ = self.shutdown.cancelled() => return Err("MCP manager shut down".into()),
            _ = source.legacy.closed.cancelled() => return Err("Retired MCP source".into()),
            result = Box::pin(start(&server.config, &self.io, &server.mode, &signals, handler)) => result?,
        };
        service
            .set_response_cache_config(ClientCacheConfig::disabled())
            .await;
        let info = service
            .peer_info()
            .ok_or("Missing isolated peer information")?;
        if info.protocol_version != source.info.protocol_version
            || info.capabilities != source.info.capabilities
            || info.server_info != source.info.server_info
            || self.source(name).is_none_or(|s| s.generation != generation)
        {
            return Err("Changed MCP source".into());
        }
        source.peer = service.peer().clone();
        source.progress = signals.progress.clone();
        source.events = signals.events.clone();
        source.legacy = signals.legacy.clone();
        Ok(Isolated { source, service })
    }

    /// A failed final unsubscribe leaves unknown state on the peer. Retire
    /// only that generation and let the next authorized probe re-establish it.
    pub(crate) fn retire(&self, name: &str, generation: u64) {
        if let Some(server) = self.servers.get(name).and_then(Catalog::connection) {
            let live = server.live.read().unwrap();
            if live.source.generation == generation {
                live.signals.legacy.close();
                live.service.cancellation_token().cancel();
            }
        }
    }
}

/// One physical legacy connection has no subscription IDs. Fan out in wire
/// order to the authorized queues that requested the specific notification.
#[derive(Default)]
pub(crate) struct LegacyHub {
    listeners: Mutex<Vec<Listener>>,
    refs: Mutex<HashMap<String, Weak<tokio::sync::Mutex<WatchState>>>>,
    closed: CancellationToken,
}

/// Serialize subscribe/unsubscribe only for the same physical URI.
/// An interrupted handshake must be cleaned up before a later admission.
#[derive(Default)]
pub(crate) enum WatchState {
    #[default]
    Idle,
    Opening,
    Active(usize),
}

struct Listener {
    filter: SubscriptionFilter,
    tx: mpsc::Sender<ServerNotification>,
    stop: CancellationToken,
}

pub(crate) struct LegacyFeed {
    hub: Weak<LegacyHub>,
    rx: mpsc::Receiver<ServerNotification>,
    stop: CancellationToken,
}

impl LegacyHub {
    pub(crate) fn watch(&self, uri: &str) -> Arc<tokio::sync::Mutex<WatchState>> {
        let mut refs = self.refs.lock().unwrap();
        refs.retain(|_, watch| watch.strong_count() > 0);
        let entry = refs.entry(uri.to_owned()).or_default();
        entry.upgrade().unwrap_or_else(|| {
            let watch = Arc::default();
            *entry = Arc::downgrade(&watch);
            watch
        })
    }

    pub(crate) fn listen(
        self: &Arc<Self>,
        filter: SubscriptionFilter,
        capacity: usize,
    ) -> LegacyFeed {
        let (tx, rx) = mpsc::channel(capacity);
        let stop = self.closed.child_token();
        let mut listeners = self.listeners.lock().unwrap();
        listeners.retain(|listener| !listener.tx.is_closed());
        listeners.push(Listener {
            filter,
            tx,
            stop: stop.clone(),
        });
        LegacyFeed {
            hub: Arc::downgrade(self),
            rx,
            stop,
        }
    }

    pub(super) fn receive(&self, message: &ServerJsonRpcMessage) {
        let ServerJsonRpcMessage::Notification(note) = message else {
            return;
        };
        let notification = &note.notification;
        if notification.get_meta().subscription_id().is_some() {
            return;
        }
        // Strip arbitrary source metadata before fan-out. The queues only
        // need a category or a URI, even for very large source messages.
        let clean = match notification {
            ServerNotification::ToolListChangedNotification(_) => {
                ServerNotification::ToolListChangedNotification(Default::default())
            }
            ServerNotification::PromptListChangedNotification(_) => {
                ServerNotification::PromptListChangedNotification(Default::default())
            }
            ServerNotification::ResourceListChangedNotification(_) => {
                ServerNotification::ResourceListChangedNotification(Default::default())
            }
            ServerNotification::ResourceUpdatedNotification(update) => {
                ServerNotification::ResourceUpdatedNotification(
                    rmcp::model::ResourceUpdatedNotification::new(
                        rmcp::model::ResourceUpdatedNotificationParam::new(
                            update.params.uri.clone(),
                        ),
                    ),
                )
            }
            _ => return,
        };
        self.listeners.lock().unwrap().retain(|listener| {
            if listener.tx.is_closed() {
                return false;
            }
            if matches_filter(&listener.filter, notification)
                && listener.tx.try_send(clean.clone()).is_err()
            {
                listener.stop.cancel();
                return false;
            }
            true
        });
    }

    pub(super) fn close(&self) {
        self.closed.cancel();
        self.listeners.lock().unwrap().clear();
    }
}

impl Drop for LegacyFeed {
    fn drop(&mut self) {
        self.rx.close();
        if let Some(hub) = self.hub.upgrade() {
            hub.listeners
                .lock()
                .unwrap()
                .retain(|listener| !listener.tx.is_closed());
        }
    }
}

fn matches_filter(filter: &SubscriptionFilter, notification: &ServerNotification) -> bool {
    match notification {
        ServerNotification::ToolListChangedNotification(_) => {
            filter.tools_list_changed == Some(true)
        }
        ServerNotification::PromptListChangedNotification(_) => {
            filter.prompts_list_changed == Some(true)
        }
        ServerNotification::ResourceListChangedNotification(_) => {
            filter.resources_list_changed == Some(true)
        }
        ServerNotification::ResourceUpdatedNotification(update) => filter
            .resource_subscriptions
            .as_ref()
            .is_some_and(|uris| uris.contains(&update.params.uri)),
        _ => false,
    }
}

impl LegacyFeed {
    pub(crate) async fn next(
        &mut self,
        accepted: &SubscriptionFilter,
    ) -> Result<Option<ServerNotification>, ServiceError> {
        loop {
            let message = tokio::select! {
                biased;
                _ = self.stop.cancelled() => return Err(ServiceError::TransportClosed),
                item = self.rx.recv() => item.ok_or(ServiceError::TransportClosed)?,
            };
            // Notifications can race subscribe acknowledgments. Filter them
            // again against the subset that was actually admitted.
            if matches_filter(accepted, &message) {
                return Ok(Some(message));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn slow_legacy_listener_cannot_interrupt_a_sibling_or_leak_a_watch() {
        let hub = Arc::new(LegacyHub::default());
        let filter = SubscriptionFilter::builder()
            .resource_subscription("memo:one")
            .build();
        let mut first = hub.listen(filter.clone(), 1);
        let mut other = hub.listen(filter.clone(), 1);
        let update = |uri| {
            serde_json::from_value(json!({
                "jsonrpc":"2.0","method":"notifications/resources/updated","params":{"uri":uri}
            }))
            .unwrap()
        };
        hub.receive(&update("memo:two"));
        hub.receive(&update("memo:one"));
        assert!(other.next(&filter).await.unwrap().is_some());
        hub.receive(&update("memo:one"));
        assert!(first.next(&filter).await.is_err());
        assert!(other.next(&filter).await.unwrap().is_some());
        assert_eq!(hub.listeners.lock().unwrap().len(), 1);
        drop(other);
        assert!(hub.listeners.lock().unwrap().is_empty());
        let mut last = hub.listen(filter.clone(), 1);
        hub.close();
        assert!(last.next(&filter).await.is_err());
        assert!(hub.listeners.lock().unwrap().is_empty());
    }
}
