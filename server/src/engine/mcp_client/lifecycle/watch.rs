//! The manager's tool watch survives individual client listeners. It keeps the
//! synchronous JS and stub catalog fresh, without inheriting caller authority.
use super::{LIVENESS_INTERVAL, PROBE_TIMEOUT, ProxyConfig, ProxySource, ServerConn};
use crate::service_io::ServiceIo;
use futures::FutureExt;
use rmcp::model::{ServerNotification, SubscriptionFilter};
use serde_json::json;
use std::{
    num::NonZeroUsize,
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::time::{sleep, timeout};

impl ServerConn {
    pub(in crate::engine::mcp_client) fn spawn_tool_watch(
        self: &Arc<Self>,
        proxy: Arc<ProxyConfig>,
    ) {
        let owner = Arc::downgrade(self);
        let shutdown = self.shutdown.clone();
        let changed = self.changed.clone();
        let io = self.io.clone();
        let alias = self.config.name.clone();
        tokio::spawn(async move {
            loop {
                let Some(source) = owner.upgrade().map(|server| server.snapshot()) else {
                    return;
                };
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => return,
                    _ = changed.notified() => continue,
                    _ = watch(&owner, &source, &io, &proxy, &alias) => {}
                }
                // Missing approval, lost coverage or a full queue only ends this
                // stream. Avoid a tight retry loop. A new generation wakes us.
                tokio::select! {
                    _ = shutdown.cancelled() => return,
                    _ = changed.notified() => {}
                    _ = sleep(LIVENESS_INTERVAL) => {}
                }
            }
        });
    }
}

// This watch has no client request. A host transport grant alone does
// not authorize a background subscription or its catalog refresh.
async fn allowed(proxy: &ProxyConfig, io: &ServiceIo, alias: &str) -> bool {
    matches!(
        timeout(PROBE_TIMEOUT, proxy.authorize_background(alias)).await,
        Ok(true)
    ) && io
        .check(
            "mcp.proxy",
            json!({
                "server": alias,
                "method": "subscriptions/listen",
                "continuation": false,
                "background": true,
            }),
        )
        .is_ok()
}

async fn watch(
    owner: &Weak<ServerConn>,
    source: &ProxySource,
    io: &ServiceIo,
    proxy: &ProxyConfig,
    alias: &str,
) {
    if !source
        .info
        .capabilities
        .tools
        .as_ref()
        .is_some_and(|tools| tools.list_changed == Some(true))
        || !allowed(proxy, io, alias).await
    {
        return;
    }
    let filter = SubscriptionFilter::builder().tools_list_changed().build();
    let mut stream = if source.info.protocol_version.has_initialize() {
        ToolWatch::Legacy(source.legacy.listen(filter.clone(), 32), filter)
    } else {
        let listen = source
            .peer
            .listen_with_capacity(filter, NonZeroUsize::new(32).unwrap());
        let Ok(Ok(stream)) = timeout(PROBE_TIMEOUT, listen).await else {
            return;
        };
        if stream.acknowledged().tools_list_changed != Some(true) {
            return;
        }
        ToolWatch::Modern(stream)
    };
    // Refresh after admission to close the gap between initial discovery and
    // the acknowledgment, or between a dropped stream and its successor.
    loop {
        if !allowed(proxy, io, alias).await {
            return;
        }
        {
            let Some(server) = owner.upgrade() else {
                return;
            };
            if server.refresh_tools(source.generation).await.is_err() {
                return;
            }
        }
        loop {
            match timeout(LIVENESS_INTERVAL, stream.next()).await {
                Ok(Ok(Some(ServerNotification::ToolListChangedNotification(_)))) => break,
                Err(_) if allowed(proxy, io, alias).await => continue,
                _ => return,
            }
        }
        // Collapse bursts into one fetch, without letting a noisy source
        // postpone the refresh indefinitely.
        sleep(Duration::from_millis(50)).await;
        for _ in 0..32 {
            match stream.next().now_or_never() {
                None => break,
                Some(Ok(Some(ServerNotification::ToolListChangedNotification(_)))) => {}
                _ => return,
            }
        }
    }
}

enum ToolWatch {
    Modern(rmcp::service::Subscription),
    Legacy(super::LegacyFeed, SubscriptionFilter),
}
impl ToolWatch {
    async fn next(&mut self) -> Result<Option<ServerNotification>, rmcp::ServiceError> {
        match self {
            Self::Modern(stream) => stream.next().await,
            Self::Legacy(feed, filter) => feed.next(filter).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn host_approval_alone_cannot_open_a_background_watch() {
        let host = ServiceIo::for_tests();
        let policy = ProxyConfig::for_tests(&["east"], host.clone());
        assert!(!allowed(&ProxyConfig::default(), &host, "east").await);
        assert!(!allowed(&policy, &ServiceIo::default(), "east").await);
        assert!(allowed(&policy, &host, "east").await);
    }
}
