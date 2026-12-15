//! A list flag describes the entire aggregate catalog. Only accept it if
//! every contributor allows watching and has acknowledged the flag.
use super::{Child, LISTEN, MAX_SOURCES, interrupted};
use crate::{
    engine::{
        Engine,
        mcp_client::{McpClientManager, ProxySource, stub_candidates},
    },
    mcp_proxy::{Route, Router, catalog::Catalog, events, supports},
};
use rmcp::{ErrorData, RoleServer, model::*, service::RequestContext};
use std::collections::BTreeMap;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Resources,
    Prompts,
    Tools,
    Events,
}

const EVENTS_CHANGED: &str = "notifications/events/list_changed";
const KINDS: [Kind; 4] = [Kind::Resources, Kind::Prompts, Kind::Tools, Kind::Events];

pub(super) fn is_list_notification(notification: &ServerNotification) -> bool {
    KINDS.iter().any(|kind| kind.matches(notification))
}

pub(super) fn can_watch_events(info: &ServerPeerInfo) -> bool {
    info.capabilities
        .extensions
        .as_ref()
        .and_then(|caps| caps.get(events::EXTENSION))
        .and_then(|settings| settings.get("listChanged"))
        .is_some_and(|flag| flag == true)
}

impl Kind {
    fn requested(self, filter: &SubscriptionFilter) -> bool {
        (match self {
            Self::Resources => filter.resources_list_changed,
            Self::Prompts => filter.prompts_list_changed,
            Self::Tools => filter.tools_list_changed,
            Self::Events => filter.events_list_changed,
        }) == Some(true)
    }

    fn enable(self, filter: &mut SubscriptionFilter) {
        let field = match self {
            Self::Resources => &mut filter.resources_list_changed,
            Self::Prompts => &mut filter.prompts_list_changed,
            Self::Tools => &mut filter.tools_list_changed,
            Self::Events => &mut filter.events_list_changed,
        };
        *field = Some(true);
    }

    fn methods(self) -> &'static [&'static str] {
        match self {
            Self::Resources => &["resources/list", "resources/templates/list", "skills/list"],
            Self::Prompts => &["prompts/list"],
            Self::Tools => &["tools/list"],
            Self::Events => &["events/list"],
        }
    }

    fn watchable(self, manager: &McpClientManager, alias: &str, info: &ServerPeerInfo) -> bool {
        let caps = &info.capabilities;
        supports(manager, alias, info, LISTEN)
            && match self {
                Self::Resources => {
                    caps.resources.as_ref().and_then(|r| r.list_changed) == Some(true)
                }
                Self::Prompts => caps.prompts.as_ref().and_then(|p| p.list_changed) == Some(true),
                Self::Tools => caps.tools.as_ref().and_then(|t| t.list_changed) == Some(true),
                Self::Events => can_watch_events(info),
            }
    }

    // Stubs are published separately from direct tools. Mirror stub_tools()
    // so a source with visible stubs still requires listener coverage.
    fn has_stubs(self, manager: &McpClientManager, source: &ProxySource) -> bool {
        self == Self::Tools
            && manager.stub_config().enabled
            && stub_candidates(&source.tools).next().is_some()
            && manager
                .service_io()
                .check("mcp.listStubs", serde_json::json!({}))
                .is_ok()
    }

    // Discovery has no caller. Advertise potential coverage and decide
    // actual coverage against the caller when admitting the list flag.
    fn available(self, manager: &McpClientManager) -> bool {
        manager.proxy().servers().any(|alias| {
            manager.source(alias).is_some_and(|source| {
                self.watchable(manager, alias, &source.info)
                    && (self.has_stubs(manager, &source)
                        || self
                            .methods()
                            .iter()
                            .any(|method| supports(manager, alias, &source.info, method)))
            })
        })
    }

    async fn sources(self, router: &Router<'_>) -> Option<BTreeMap<String, Contributor>> {
        let mut sources = BTreeMap::new();
        for alias in router.manager.proxy().servers() {
            let mut methods = vec![];
            for &method in self.methods() {
                let Ok(route) = router.route(alias, method) else {
                    continue;
                };
                if route.check(method, None, None).await.is_ok() {
                    methods.push(method);
                }
            }
            let source = router.manager.source(alias)?;
            if methods.is_empty() && !self.has_stubs(router.manager, &source) {
                continue;
            }
            // A readable source must be covered even if it is empty today.
            // Failing to watch it could silently miss a newly visible item.
            if !self.watchable(router.manager, alias, &source.info) {
                return None;
            }
            sources.insert(
                alias.to_owned(),
                Contributor {
                    generation: source.generation,
                    methods,
                },
            );
        }
        (!sources.is_empty() && sources.len() <= MAX_SOURCES).then_some(sources)
    }

    fn notification(self) -> ServerNotification {
        // Rebuild notifications to avoid forwarding a child's metadata.
        match self {
            Self::Resources => {
                ServerNotification::ResourceListChangedNotification(Default::default())
            }
            Self::Prompts => ServerNotification::PromptListChangedNotification(Default::default()),
            Self::Tools => ServerNotification::ToolListChangedNotification(Default::default()),
            Self::Events => ServerNotification::CustomNotification(CustomNotification::new(
                EVENTS_CHANGED,
                None,
            )),
        }
    }

    fn matches(self, notification: &ServerNotification) -> bool {
        match self {
            Self::Resources => matches!(
                notification,
                ServerNotification::ResourceListChangedNotification(_)
            ),
            Self::Prompts => matches!(
                notification,
                ServerNotification::PromptListChangedNotification(_)
            ),
            Self::Tools => matches!(
                notification,
                ServerNotification::ToolListChangedNotification(_)
            ),
            Self::Events => notification.method() == EVENTS_CHANGED,
        }
    }
}

pub(super) fn advertise(manager: &McpClientManager, caps: &mut ServerCapabilities) {
    if let Some(settings) = caps
        .extensions
        .as_mut()
        .and_then(|extensions| extensions.get_mut(events::EXTENSION))
        && Kind::Events.available(manager)
    {
        settings.insert("listChanged".into(), serde_json::Value::Bool(true));
    }
    if let Some(resources) = &mut caps.resources {
        resources.list_changed = Kind::Resources.available(manager).then_some(true);
    }
    if let Some(prompts) = &mut caps.prompts {
        prompts.list_changed = Kind::Prompts.available(manager).then_some(true);
    }
    if let Some(tools) = &mut caps.tools {
        tools.list_changed = Kind::Tools.available(manager).then_some(true);
    }
}

/// Hash visible entries only. An empty or re-paginated hidden page must
/// never reveal a change through a list notification.
async fn digest<T: Catalog>(route: &Route<'_>, hash: &mut blake3::Hasher) -> Result<(), ErrorData>
where
    T::Item: serde::Serialize,
{
    hash.update(T::METHOD.as_bytes());
    let mut cursor = None;
    for _ in 0..64 {
        route.check(T::METHOD, None, None).await?;
        route.approve(T::METHOD, cursor.is_some()).await?;
        let (items, next) = T::fetch(route, cursor).await?;
        for item in items {
            serde_json::to_writer(&mut *hash, &item).map_err(|_| interrupted())?;
            hash.update(b"\n");
        }
        let Some(next) = next else { return Ok(()) };
        if next.len() > 8192 {
            return Err(interrupted());
        }
        cursor = Some(next);
    }
    Err(interrupted())
}

#[derive(PartialEq, Eq)]
struct Contributor {
    generation: u64,
    methods: Vec<&'static str>,
}

pub(super) struct Watch {
    kind: Kind,
    sources: BTreeMap<String, Contributor>,
    snapshot: blake3::Hash,
}

impl Watch {
    pub(super) async fn prepare(
        router: &Router<'_>,
        runtime: &Engine,
        context: &RequestContext<RoleServer>,
        filter: &SubscriptionFilter,
    ) -> Result<Vec<Self>, ErrorData> {
        let mut result = vec![];
        for kind in KINDS {
            if !kind.requested(filter) {
                continue;
            }
            if kind == Kind::Events
                && (!router.caller.can_resume()
                    || !context
                        .client_capabilities()
                        .and_then(|caps| caps.extensions)
                        .is_some_and(|caps| caps.contains_key(events::EXTENSION)))
            {
                continue;
            }
            let Some(sources) = kind.sources(router).await else {
                continue;
            };
            let mut watch = Self {
                kind,
                sources,
                snapshot: blake3::Hash::from_bytes([0; 32]),
            };
            if watch.check(router).await.is_err() {
                continue;
            }
            watch.snapshot = watch.digest(router, runtime, context).await?;
            result.push(watch);
        }
        Ok(result)
    }

    pub(super) fn request(&self, groups: &mut BTreeMap<String, super::Group>) {
        for alias in self.sources.keys() {
            self.kind
                .enable(&mut groups.entry(alias.clone()).or_default().filter);
        }
    }

    pub(super) fn accepted(&self, children: &[Child], filter: &mut SubscriptionFilter) -> bool {
        if self.sources.iter().all(|(alias, contributor)| {
            children.iter().any(|child| {
                &child.alias == alias
                    && child.generation == contributor.generation
                    && self.kind.requested(child.stream.acknowledged())
            })
        }) {
            self.kind.enable(filter);
            return true;
        }
        false
    }

    pub(super) async fn check(&self, router: &Router<'_>) -> Result<(), ErrorData> {
        if self.kind.sources(router).await.as_ref() != Some(&self.sources) {
            return Err(interrupted());
        }
        let mut filter = SubscriptionFilter::new();
        self.kind.enable(&mut filter);
        let args = serde_json::json!(filter);
        for alias in self.sources.keys() {
            let route = router.route(alias, LISTEN)?;
            route.check(LISTEN, None, Some(&args)).await?;
            route.approve(LISTEN, false).await?;
        }
        Ok(())
    }

    async fn digest(
        &self,
        router: &Router<'_>,
        runtime: &Engine,
        context: &RequestContext<RoleServer>,
    ) -> Result<blake3::Hash, ErrorData> {
        let mut hash = blake3::Hasher::new();
        if self.kind == Kind::Tools {
            let tools = crate::mcp_proxy::tools::list(runtime, context).await?;
            serde_json::to_writer(&mut hash, &tools.tools).map_err(|_| interrupted())?;
        } else {
            for (alias, source) in &self.sources {
                for &method in &source.methods {
                    let route = router.route(alias, method)?;
                    match method {
                        "resources/list" => {
                            digest::<ListResourcesResult>(&route, &mut hash).await?
                        }
                        "resources/templates/list" => {
                            digest::<ListResourceTemplatesResult>(&route, &mut hash).await?
                        }
                        "skills/list" => digest::<ListSkillsResult>(&route, &mut hash).await?,
                        "events/list" => digest::<events::Page>(&route, &mut hash).await?,
                        "prompts/list" => digest::<ListPromptsResult>(&route, &mut hash).await?,
                        _ => return Err(interrupted()),
                    }
                }
            }
        }
        Ok(hash.finalize())
    }

    pub(super) async fn change(
        &mut self,
        router: &Router<'_>,
        runtime: &Engine,
        context: &RequestContext<RoleServer>,
        child: &Child,
        notification: &ServerNotification,
    ) -> Result<Option<ServerNotification>, ErrorData> {
        if !self.kind.matches(notification) {
            return Ok(None);
        }
        self.check(router).await?;
        if self.kind == Kind::Tools {
            router
                .manager
                .refresh_tools(&child.alias, child.generation)
                .await
                .map_err(|_| interrupted())?;
        }
        let next = self.digest(router, runtime, context).await?;
        if self.snapshot == next {
            return Ok(None);
        }
        self.check(router).await?;
        self.snapshot = next;
        super::super::catalog::invalidate(router.manager.state(), &child.alias).await?;
        Ok(Some(self.kind.notification()))
    }
}

/// A push subscription watches its own source's descriptor independently
/// of aggregate listener coverage. Its catalog traffic never reaches the
/// events/stream consumer.
pub(in crate::mcp_proxy) struct EventChanges(Option<super::source::Stream>);

impl EventChanges {
    async fn permission(route: &Route<'_>) -> Result<(), ErrorData> {
        route
            .check(
                LISTEN,
                None,
                Some(&serde_json::json!({"eventsListChanged":true})),
            )
            .await?;
        route.approve(LISTEN, false).await
    }

    pub(in crate::mcp_proxy) async fn open(route: &Route<'_>) -> Result<Self, ErrorData> {
        if !can_watch_events(&route.source.info) || Self::permission(route).await.is_err() {
            return Ok(Self(None));
        }
        let mut filter = SubscriptionFilter::new();
        filter.events_list_changed = Some(true);
        let stream = super::source::Stream::open(route, filter).await?;
        Ok(Self(
            (stream.acknowledged().events_list_changed == Some(true)).then_some(stream),
        ))
    }

    pub(in crate::mcp_proxy) fn enabled(&self) -> bool {
        self.0.is_some()
    }

    pub(in crate::mcp_proxy) async fn check(&self, route: &Route<'_>) -> Result<(), ErrorData> {
        if self.enabled() {
            Self::permission(route).await?;
        }
        Ok(())
    }

    pub(in crate::mcp_proxy) async fn changed(&mut self) -> Result<(), ErrorData> {
        let Some(stream) = self.0.as_mut() else {
            return std::future::pending().await;
        };
        match stream.next().await {
            Ok(Some(notification)) if Kind::Events.matches(&notification) => Ok(()),
            _ => Err(interrupted()),
        }
    }
}

/// Re-read after all child acks. A source can change between the first
/// snapshot and the point at which its listener starts buffering.
pub(super) async fn refresh(
    router: &Router<'_>,
    runtime: &Engine,
    context: &RequestContext<RoleServer>,
    lists: &mut [Watch],
) -> Result<Vec<ServerNotification>, ErrorData> {
    let mut changes = vec![];
    for list in lists {
        let current = list.digest(router, runtime, context).await?;
        list.check(router).await?;
        if current != list.snapshot {
            for alias in list.sources.keys() {
                super::super::catalog::invalidate(router.manager.state(), alias).await?;
            }
            list.snapshot = current;
            changes.push(list.kind.notification());
        }
    }
    Ok(changes)
}

/// Only reconnect when the actual transport ended or a newer generation
/// already exists. A rejected operation, a lagged queue or a malformed
/// notification on a healthy connection must still end this listener.
pub(super) async fn reopen(
    router: &Router<'_>,
    runtime: &Engine,
    context: &RequestContext<RoleServer>,
    old: &[Watch],
) -> Result<(Vec<Child>, Vec<Watch>, Vec<ServerNotification>), ErrorData> {
    // rmcp closes outstanding responders before it closes the sender.
    // Allow transport teardown to finish before checking that signal.
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    let mut requested = SubscriptionFilter::new();
    let mut changed = false;
    for list in old {
        list.kind.enable(&mut requested);
        for (alias, contributor) in &list.sources {
            let source = router.manager.source(alias).ok_or_else(interrupted)?;
            if source.generation != contributor.generation {
                changed = true;
            } else if source.peer.is_transport_closed() {
                Box::pin(router.manager.reconnect(alias, contributor.generation))
                    .await
                    .map_err(|_| interrupted())?;
                changed = true;
            }
        }
    }
    if !changed {
        return Err(interrupted());
    }
    let (children, mut lists, accepted) =
        super::admit(router, runtime, context, &requested).await?;
    if accepted != requested {
        return Err(interrupted());
    }
    for list in &mut lists {
        let before = old
            .iter()
            .find(|l| l.kind == list.kind)
            .ok_or_else(interrupted)?;
        list.snapshot = before.snapshot;
    }
    let notifications = refresh(router, runtime, context, &mut lists).await?;
    Ok((children, lists, notifications))
}
