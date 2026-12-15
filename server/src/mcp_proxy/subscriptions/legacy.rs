//! One watch per qualified URI and initialized client connection.
//! The old protocol has no end-of-watch frame. Close the session on loss of
//! a source or grant so the client knows it needs to refresh.
#![allow(deprecated)]
use super::*;
use crate::mcp_proxy::Caller;
use std::sync::{Mutex as StdMutex, OnceLock};
use std::{collections::HashMap, sync::Arc};
use tokio::{sync::Mutex, task::JoinHandle};

#[derive(Clone, Debug)]
pub(crate) struct Watches {
    shutdown: CancellationToken,
    active: Arc<Mutex<HashMap<String, JoinHandle<()>>>>,
    level: Arc<StdMutex<Option<LoggingLevel>>>,
}

impl Watches {
    pub(crate) fn new(shutdown: CancellationToken) -> Self {
        Self {
            shutdown,
            active: Arc::default(),
            level: Arc::default(),
        }
    }

    pub(crate) fn level(&self) -> Option<LoggingLevel> {
        *self.level.lock().unwrap()
    }

    pub(crate) fn set_level(&self, level: LoggingLevel) {
        *self.level.lock().unwrap() = Some(level);
    }

    pub(crate) fn supported(engine: &Engine) -> bool {
        engine.mcp_client_manager().is_some_and(|manager| {
            manager.proxy().servers().any(|alias| {
                manager
                    .source(alias)
                    .is_some_and(|s| can_subscribe(&manager, alias, &s.info))
            })
        })
    }

    fn take(context: &mut RequestContext<RoleServer>) -> Result<Self, ErrorData> {
        if !context
            .protocol_version()
            .is_some_and(|v| v.has_initialize())
        {
            return Err(unavailable());
        }
        context.extensions.remove::<Self>().ok_or_else(unavailable)
    }
}

pub(crate) async fn subscribe(
    engine: &Engine,
    mut context: RequestContext<RoleServer>,
    qualified: String,
) -> Result<(), ErrorData> {
    let watches = Watches::take(&mut context)?;
    let manager = engine.mcp_client_manager().ok_or_else(unavailable)?;
    let router = Router::native(&manager, &context);
    let (alias, original) = routing::route_uri(&qualified, false)?;
    // Serialize admission with unsubscribe for this connection only.
    let mut active = watches.active.lock().await;
    let child = router
        .run(async {
            let route = router.route(alias, LISTEN)?;
            permitted(&route, &original).await?;
            if active.contains_key(&qualified) {
                return Ok(None);
            }
            let slot = manager
                .state()
                .listeners
                .clone()
                .try_acquire_owned()
                .map_err(|_| {
                    ErrorData::internal_error("MCP proxy listener capacity reached", None)
                })?;
            let mut group = Group::default();
            group.names.insert(original.clone(), qualified.clone());
            let child = Child::open(&router, alias, group)
                .await?
                .ok_or_else(denied)?;
            check_watch(&router, alias, child.generation, &original).await?;
            Ok(Some((child, slot)))
        })
        .await?;
    if let Some((child, slot)) = child {
        let shutdown = watches.shutdown.clone();
        // rmcp cancels the subscribe request's token on sending its reply.
        // The accepted watch then belongs to the authenticated connection.
        context.ct = shutdown.child_token();
        active.insert(
            qualified,
            tokio::spawn(async move {
                let _permit = slot;
                let router = Router::native(&manager, &context);
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => (),
                    _ = forward(&router, &context, child, original) => shutdown.cancel(),
                }
            }),
        );
    }
    Ok(())
}

pub(crate) async fn unsubscribe(
    mut context: RequestContext<RoleServer>,
    qualified: String,
) -> Result<(), ErrorData> {
    let watches = Watches::take(&mut context)?;
    let mut active = watches.active.lock().await;
    if let Some(watch) = active.remove(&qualified) {
        watch.abort();
        let _ = watch.await;
    }
    Ok(())
}

async fn forward(
    router: &Router<'_>,
    context: &RequestContext<RoleServer>,
    mut child: Child,
    original: String,
) -> Result<(), ErrorData> {
    let alias = child.alias.clone();
    let generation = child.generation;
    let mut audit = interval(Duration::from_secs(15));
    audit.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        let pending = child.next();
        tokio::pin!(pending);
        let (next, notification) = loop {
            tokio::select! {
                biased;
                _ = audit.tick() => router.run(check_watch(router, &alias, generation, &original)).await?,
                result = &mut pending => break result?,
            }
        };
        let Some(ServerNotification::ResourceUpdatedNotification(update)) = notification else {
            return Err(interrupted());
        };
        let qualified = next.names.get(&update.params.uri).ok_or_else(denied)?;
        router
            .run(check_watch(router, &alias, generation, &original))
            .await?;
        let params = ResourceUpdatedNotificationParam::new(qualified.clone());
        timeout(SEND_TIMEOUT, context.peer.notify_resource_updated(params))
            .await
            .map_err(|_| interrupted())?
            .map_err(upstream)?;
        child = next;
    }
}

/// Kept on the actual service instance. Sessionless requests never initialize
/// this state. A header, session label or caller-provided ID cannot select it.
#[derive(Default)]
pub(crate) struct Connection {
    owner: OnceLock<(Caller, Watches)>,
    ready: CancellationToken,
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some((_, watches)) = self.owner.get() {
            watches.shutdown.cancel();
        }
    }
}

impl Connection {
    pub(crate) fn attach(&self, context: &mut RequestContext<RoleServer>) -> Result<(), ErrorData> {
        context.extensions.remove::<Watches>();
        if context
            .protocol_version()
            .is_some_and(|v| !v.has_initialize())
        {
            return Ok(());
        }
        if let Some((owner, watches)) = self.owner.get() {
            if &Caller::new(context) != owner || watches.shutdown.is_cancelled() {
                return Err(denied());
            }
            context.extensions.insert(watches.clone());
        }
        Ok(())
    }

    pub(crate) fn ready(&self) {
        self.ready.cancel();
    }

    pub(crate) async fn initialize(
        &self,
        engine: &Arc<Engine>,
        mut context: RequestContext<RoleServer>,
        caps: &mut ServerCapabilities,
    ) -> Result<(), ErrorData> {
        let Some(manager) = engine.mcp_client_manager() else {
            return Ok(());
        };
        // A session header alone cannot establish who will consume a later
        // notification or which requests should inherit a logging level.
        let caller = Caller::new(&context);
        if !caller.can_resume() {
            return Ok(());
        }
        let watches = context
            .extensions
            .remove::<Watches>()
            .unwrap_or_else(|| Watches::new(CancellationToken::new()));
        self.owner
            .set((caller, watches.clone()))
            .map_err(|_| invalid())?;
        advertise(&manager, caps);
        caps.logging = manager
            .proxy()
            .servers()
            .any(|alias| {
                manager.source(alias).is_some_and(|source| {
                    super::super::supports(&manager, alias, &source.info, "logging/setLevel")
                })
            })
            .then(Default::default);

        let mut filter = SubscriptionFilter::new();
        filter.tools_list_changed = caps.tools.as_mut().and_then(|cap| cap.list_changed.take());
        filter.resources_list_changed = caps
            .resources
            .as_mut()
            .and_then(|cap| cap.list_changed.take());
        filter.prompts_list_changed = caps
            .prompts
            .as_mut()
            .and_then(|cap| cap.list_changed.take());
        if filter == SubscriptionFilter::new() {
            return Ok(());
        }
        let Ok(slot) = manager.state().listeners.clone().try_acquire_owned() else {
            return Ok(());
        };
        let router = Router::native(&manager, &context);
        let Ok((children, lists, accepted)) =
            router.run(admit(&router, engine, &context, &filter)).await
        else {
            // No coverage is safer than promising a partial catalog.
            return Ok(());
        };
        if lists.is_empty() {
            return Ok(());
        }
        if let Some(tools) = caps.tools.as_mut() {
            tools.list_changed = accepted.tools_list_changed;
        }
        if let Some(resources) = caps.resources.as_mut() {
            resources.list_changed = accepted.resources_list_changed;
        }
        if let Some(prompts) = caps.prompts.as_mut() {
            prompts.list_changed = accepted.prompts_list_changed;
        }
        let ready = self.ready.clone();
        let engine = engine.clone();
        let shutdown = watches.shutdown;
        context.ct = shutdown.child_token();
        tokio::spawn(async move {
            let _slot = slot;
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => (),
                _ = async {
                    ready.cancelled().await;
                    let router = Router::native(&manager, &context);
                    let _ = forward_lists(&router, &engine, &context, children, lists).await;
                } => shutdown.cancel(),
            }
        });
        Ok(())
    }
}

async fn forward_lists(
    router: &Router<'_>,
    engine: &Engine,
    context: &RequestContext<RoleServer>,
    children: Vec<Child>,
    mut lists: Vec<changes::Watch>,
) -> Result<(), ErrorData> {
    // The initial snapshot can change while another source is admitting
    // its listeners. Compare again after the client is ready to receive.
    let updates = router
        .run(changes::refresh(router, engine, context, &mut lists))
        .await?;
    for update in updates {
        timeout(SEND_TIMEOUT, context.peer.send_notification(update))
            .await
            .map_err(|_| interrupted())?
            .map_err(upstream)?;
    }
    let mut pending: FuturesUnordered<_> = children.into_iter().map(Child::next).collect();
    let mut audit = interval(Duration::from_secs(15));
    audit.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            _ = audit.tick() => {
                for list in &lists {
                    router.run(list.check(router)).await?;
                }
            }
            Some(result) = pending.next() => {
                let (child, notice) = match result {
                    Ok((child, Some(notice))) => (child, notice),
                    ended => {
                        drop(ended);
                        pending.clear();
                        // URI watches run independently and cannot bridge
                        // a gap. List snapshots can be recomputed safely.
                        let (children, refreshed, updates) = router
                            .run(changes::reopen(router, engine, context, &lists)).await?;
                        lists = refreshed;
                        for update in updates {
                            timeout(SEND_TIMEOUT, context.peer.send_notification(update))
                                .await.map_err(|_| interrupted())?.map_err(upstream)?;
                        }
                        pending.extend(children.into_iter().map(Child::next));
                        continue;
                    }
                };
                for list in &mut lists {
                    if let Some(update) = router.run(list.change(router, engine, context, &child, &notice)).await? {
                        timeout(SEND_TIMEOUT, context.peer.send_notification(update))
                            .await.map_err(|_| interrupted())?.map_err(upstream)?;
                    }
                }
                pending.push(child.next());
            }
        }
    }
}
