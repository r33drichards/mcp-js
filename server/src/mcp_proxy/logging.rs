//! Legacy levels are connection-local and never alter a shared source.
//! A legacy channel or a stdio logging stream belongs to one parent request.
#![allow(deprecated)]
use super::*;
use crate::engine::{Engine, mcp_client::Isolated};
use subscriptions::legacy::Watches;

const SET: &str = "logging/setLevel";
const LOG: &str = "notifications/message";

pub(super) fn request_scoped(context: &RequestContext<RoleServer>) -> bool {
    context
        .protocol_version()
        .is_some_and(|v| !v.has_initialize())
        && context
            .extensions
            .get::<http::request::Parts>()
            .is_none_or(|p| !p.headers.contains_key("mcp-session-id"))
}

pub(super) fn requested(context: &RequestContext<RoleServer>) -> Option<LoggingLevel> {
    if request_scoped(context) {
        context.meta.log_level()
    } else {
        context.extensions.get::<Watches>().and_then(Watches::level)
    }
}

pub(crate) async fn set_level(
    engine: &Engine,
    context: &RequestContext<RoleServer>,
    level: LoggingLevel,
) -> Result<(), ErrorData> {
    let watches = context
        .extensions
        .get::<Watches>()
        .ok_or_else(unavailable)?;
    let manager = engine.mcp_client_manager().ok_or_else(unavailable)?;
    let router = Router::native(&manager, context);
    if router.modern {
        return Err(unavailable());
    }
    router
        .run(async {
            for alias in manager.proxy().servers() {
                if let Ok(route) = router.route(alias, SET)
                    && route
                        .check(SET, None, Some(&json!({"level":level})))
                        .await
                        .is_ok()
                    && route.approve(SET, false).await.is_ok()
                {
                    watches.set_level(level);
                    return Ok(());
                }
            }
            Err(denied())
        })
        .await
}

impl Route<'_> {
    pub(super) async fn log_level(&self, method: &str, id: &str) -> Option<LoggingLevel> {
        let level = self.router.context.and_then(requested)?;
        let args = json!({"method":method, "level":level});
        self.check(LOG, Some(id), Some(&args)).await.ok()?;
        self.approve(LOG, false).await.ok()?;
        if !self.router.modern || self.source.info.protocol_version.has_initialize() {
            self.check(SET, None, Some(&json!({"level":level})))
                .await
                .ok()?;
            self.approve(SET, false).await.ok()?;
        }
        Some(level)
    }

    pub(super) async fn legacy_logging(&self, method: &str, id: &str) -> bool {
        (self.source.stdio || self.source.info.protocol_version.has_initialize())
            && self.log_level(method, id).await.is_some()
    }

    pub(super) async fn isolated(
        &self,
        callbacks: Option<legacy::Callbacks>,
        method: &str,
        id: &str,
    ) -> Result<Isolated, ErrorData> {
        let channel = self
            .router
            .manager
            .isolated(self.alias, self.source.generation, callbacks)
            .await
            .map_err(|_| unavailable())?;
        if channel.source.info.protocol_version.has_initialize()
            && let Some(level) = self.log_level(method, id).await
        {
            channel
                .source
                .peer
                .set_level(SetLevelRequestParams::new(level))
                .await
                .map_err(upstream)?;
        }
        Ok(channel)
    }
}
