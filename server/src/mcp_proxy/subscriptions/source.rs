//! Modern and initialized sources share one admission and filtering path.
//! Legacy resource watches are reference counted on a single connection.
#![allow(deprecated)]
use super::*;
use crate::engine::mcp_client::{LegacyFeed, ProxySource, WatchState};
use rmcp::{ServiceError, service::Subscription};
use std::{num::NonZeroUsize, sync::Arc};

pub(super) enum Stream {
    Modern(Subscription),
    Legacy(Box<Legacy>),
}

impl Stream {
    pub(super) async fn open(
        route: &Route<'_>,
        mut filter: SubscriptionFilter,
    ) -> Result<Self, ErrorData> {
        if !route.source.info.protocol_version.has_initialize() {
            return route
                .source
                .peer
                .listen_with_capacity(filter, NonZeroUsize::new(CHILD_QUEUE).unwrap())
                .await
                .map(Self::Modern)
                .map_err(upstream);
        }
        let feed = route.source.legacy.listen(filter.clone(), CHILD_QUEUE);
        let mut stream = Legacy {
            feed,
            accepted: SubscriptionFilter::new(),
            lease: Lease {
                manager: route.router.manager.clone(),
                source: route.source.clone(),
                alias: route.alias.to_owned(),
                uris: vec![],
            },
        };
        filter.task_ids = None;
        filter.events_list_changed = None;
        let requested = filter.resource_subscriptions.take().unwrap_or_default();
        for uri in requested {
            if permitted_legacy(route, &uri).await.is_ok() && stream.lease.acquire(&uri).await? {
                filter
                    .resource_subscriptions
                    .get_or_insert_default()
                    .push(uri);
            }
        }
        stream.accepted = filter;
        Ok(Self::Legacy(Box::new(stream)))
    }

    pub(super) fn acknowledged(&self) -> &SubscriptionFilter {
        match self {
            Self::Modern(sub) => sub.acknowledged(),
            Self::Legacy(sub) => &sub.accepted,
        }
    }

    pub(super) fn end(&self) -> Option<&SubscriptionEnd> {
        match self {
            Self::Modern(sub) => sub.end(),
            Self::Legacy(_) => None,
        }
    }

    pub(super) async fn next(&mut self) -> Result<Option<ServerNotification>, ServiceError> {
        match self {
            Self::Modern(sub) => sub.next().await,
            Self::Legacy(sub) => sub.feed.next(&sub.accepted).await,
        }
    }
}

pub(super) async fn permitted_legacy(route: &Route<'_>, uri: &str) -> Result<(), ErrorData> {
    for method in ["resources/subscribe", "resources/unsubscribe"] {
        route.check(method, Some(uri), None).await?;
        route.approve(method, false).await?;
    }
    Ok(())
}

pub(super) struct Legacy {
    feed: LegacyFeed,
    accepted: SubscriptionFilter,
    lease: Lease,
}

struct Lease {
    manager: McpClientManager,
    source: ProxySource,
    alias: String,
    uris: Vec<(String, Arc<tokio::sync::Mutex<WatchState>>)>,
}

impl Lease {
    async fn acquire(&mut self, uri: &str) -> Result<bool, ErrorData> {
        let watch = self.source.legacy.watch(uri);
        let mut state = watch.lock().await;
        match &mut *state {
            WatchState::Opening => return Ok(false),
            WatchState::Active(count) => {
                *count += 1;
                self.uris.push((uri.to_owned(), watch.clone()));
                return Ok(true);
            }
            WatchState::Idle => *state = WatchState::Opening,
        }
        // Cancellation during this subscribe must still release the source.
        self.uris.push((uri.to_owned(), watch.clone()));
        match self
            .source
            .peer
            .subscribe(SubscribeRequestParams::new(uri))
            .await
        {
            Ok(()) => {
                *state = WatchState::Active(1);
                Ok(true)
            }
            Err(ServiceError::McpError(_)) => {
                *state = WatchState::Idle;
                self.uris.pop();
                Ok(false)
            }
            Err(error) => Err(upstream(error)),
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if self.uris.is_empty() {
            return;
        }
        let manager = self.manager.clone();
        let alias = self.alias.clone();
        let source = self.source.clone();
        let uris = std::mem::take(&mut self.uris);
        manager.runtime().spawn(async move {
            for (uri, watch) in uris {
                let mut state = watch.lock().await;
                match &mut *state {
                    WatchState::Idle => continue,
                    WatchState::Active(count) if *count > 1 => {
                        *count -= 1;
                        continue;
                    }
                    _ => {}
                }
                *state = WatchState::Idle;
                if source.peer.is_transport_closed() {
                    continue;
                }
                // Serialize with new admissions so an old unsubscribe cannot
                // silently cancel a newly admitted watch on the same URI.
                if manager
                    .proxy()
                    .approve(&alias, "resources/unsubscribe", false)
                    .await
                    .is_err()
                    || !matches!(
                        timeout(
                            SEND_TIMEOUT,
                            source.peer.unsubscribe(UnsubscribeRequestParams::new(uri))
                        )
                        .await,
                        Ok(Ok(()))
                    )
                {
                    manager.retire(&alias, source.generation);
                    return;
                }
            }
        });
    }
}
