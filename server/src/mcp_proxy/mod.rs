//! Content proxy shared by the two primary MCP services and the guest API.
//! Remote identifiers are decoded once at the boundary. Policy and the source
//! always see the original identifiers, never the aggregate endpoint's names.

pub(crate) mod apps;
mod catalog;
mod elicitation;
pub(crate) use elicitation::guest::{GuestCallbacks, GuestEvent, GuestOptions};
pub(crate) mod events;
pub(crate) mod legacy;
pub(crate) mod logging;
mod positions;
pub(crate) mod progress;
mod routing;
mod store;
pub(crate) mod subscriptions;
pub(crate) mod tasks;
pub(crate) mod tools;

use crate::{
    engine::mcp_client::{McpClientManager, ProxySource},
    session::AuthenticatedPrincipal,
};
use rmcp::{
    ErrorData, RoleServer,
    model::*,
    service::{RequestContext, ServiceError},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{sync::Mutex, time::Duration};
use tokio::{sync::Semaphore, time::Instant};
use tokio_util::sync::CancellationToken;

pub(crate) const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_REQUEST_BYTES: usize = 64 * 1024;
const DEADLINE: Duration = Duration::from_secs(30);

#[derive(Debug)]
pub(crate) struct ProxyState {
    pub(crate) store: store::Store,
    webhooks: events::webhooks::Registry,
    cursors: catalog::Cursors,
    pending: elicitation::Pending,
    root_changes: legacy::RootChanges,
    event_capacity: events::Capacity,
    in_flight: Semaphore,
    listeners: std::sync::Arc<Semaphore>,
    completions: Mutex<(Instant, usize)>,
}

impl Default for ProxyState {
    fn default() -> Self {
        Self {
            store: Default::default(),
            webhooks: Default::default(),
            cursors: Default::default(),
            pending: Default::default(),
            root_changes: Default::default(),
            event_capacity: Default::default(),
            in_flight: Semaphore::new(32),
            listeners: std::sync::Arc::new(Semaphore::new(64)),
            completions: Mutex::new((Instant::now(), 0)),
        }
    }
}

/// Request-local identity established by the transport, independent of any
/// user-supplied session or x-mcp-* header. Only the trusted supervisor relays
/// it to a disposable JS worker.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(crate) struct Caller {
    transport: Transport,
    #[serde(skip_serializing_if = "Option::is_none")]
    issuer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    subject: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    execution_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    app_source: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Transport {
    Embedded,
    Stdio,
    Http,
}

tokio::task_local! {
    pub(crate) static JS_CALLER: Caller;
}

impl Caller {
    pub(crate) fn embedded() -> Self {
        Self {
            transport: Transport::Embedded,
            issuer: None,
            subject: None,
            execution_id: None,
            app_source: None,
        }
    }

    pub(crate) fn new(context: &RequestContext<RoleServer>) -> Self {
        let http = context.extensions.get::<http::request::Parts>();
        let principal = http.and_then(|p| p.extensions.get::<AuthenticatedPrincipal>());
        Self {
            transport: if http.is_some() {
                Transport::Http
            } else {
                Transport::Stdio
            },
            issuer: principal.map(|p| p.issuer().to_owned()),
            subject: principal.map(|p| p.subject().to_owned()),
            execution_id: None,
            app_source: None,
        }
    }

    pub(crate) fn for_js(&self, execution_id: &str) -> Self {
        Self {
            execution_id: Some(execution_id.to_owned()),
            ..self.clone()
        }
    }

    fn can_resume(&self) -> bool {
        self.transport == Transport::Stdio || self.subject.is_some() || self.execution_id.is_some()
    }
}

fn denied() -> ErrorData {
    ErrorData::new(ErrorCode(-32001), "MCP proxy access denied", None)
}

pub(crate) fn unavailable() -> ErrorData {
    ErrorData::new(
        ErrorCode::METHOD_NOT_FOUND,
        "MCP proxy method unavailable",
        None,
    )
}

fn invalid() -> ErrorData {
    ErrorData::invalid_params("Invalid MCP proxy request", None)
}

fn cancelled() -> ErrorData {
    ErrorData::new(ErrorCode(-32800), "MCP proxy request cancelled", None)
}

fn upstream(error: ServiceError) -> ErrorData {
    // Never relay transport details, credentials, or peer-provided error data.
    match error {
        ServiceError::McpError(e) if e.code == ErrorCode::RESOURCE_NOT_FOUND => invalid(),
        ServiceError::McpError(e) => ErrorData::new(e.code, "MCP source rejected request", None),
        ServiceError::Cancelled { .. } => cancelled(),
        _ => ErrorData::internal_error("MCP source request failed", None),
    }
}

fn bounded<T: Serialize>(value: &T, limit: usize) -> Result<(), ErrorData> {
    // Use a counting writer so even an over-limit response is never copied.
    struct Budget(usize);
    impl std::io::Write for Budget {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(bytes.len())
                .ok_or(std::io::ErrorKind::FileTooLarge)?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Budget(limit), value)
        .map_err(|_| ErrorData::invalid_params("MCP proxy size limit exceeded", None))
}

async fn authorize(
    manager: &McpClientManager,
    caller: &Caller,
    alias: &str,
    method: &str,
    id: Option<&str>,
    args: Option<&Value>,
) -> Result<(), ErrorData> {
    let surface = if caller.app_source.is_some() {
        "app"
    } else if caller.execution_id.is_some() {
        "js"
    } else {
        "mcp"
    };
    authorize_surface(manager, caller, surface, alias, method, id, args).await
}

async fn authorize_surface(
    manager: &McpClientManager,
    caller: &Caller,
    surface: &str,
    alias: &str,
    method: &str,
    id: Option<&str>,
    args: Option<&Value>,
) -> Result<(), ErrorData> {
    let mut input = json!({
        "caller": caller,
        "surface": surface,
        "server": alias, "method": method, "operation": method,
    });
    if let Some(id) = id {
        input[if method.starts_with("prompts/")
            || method.starts_with("tools/")
            || method.starts_with("tasks/")
            || method.starts_with("events/")
        {
            "name"
        } else {
            "uri"
        }] = json!(id);
    }
    if let Some(args) = args {
        input["arguments"] = args.clone();
    }
    manager.proxy().authorize(input).await.map_err(|_| denied())
}

fn supports(manager: &McpClientManager, alias: &str, info: &ServerPeerInfo, method: &str) -> bool {
    let enabled = |feature| manager.proxy().enabled(alias, feature);
    let caps = &info.capabilities;
    let resources = enabled("resources") && caps.resources.is_some();
    let prompts = enabled("prompts") && caps.prompts.is_some();
    let skills = resources
        && enabled("skills")
        && !info.protocol_version.has_initialize()
        && caps.supports_skills();
    match method {
        "resources/list" | "resources/templates/list" | "resources/read" => resources,
        "prompts/list" | "prompts/get" => prompts,
        "completion/complete" => {
            enabled("completions") && caps.completions.is_some() && (resources || prompts)
        }
        "skills/list" | "skills/get" => skills,
        "events/subscribe" | "events/unsubscribe" | "notifications/events/webhook" => {
            enabled("event_webhooks") && events::supports(manager, alias, info)
        }
        "events/list" | "events/poll" => events::supports(manager, alias, info),
        "events/stream" => enabled("event_streams") && events::supports(manager, alias, info),
        "tasks/get" | "tasks/update" | "tasks/cancel" => {
            enabled("tasks")
                && enabled("direct_tools")
                && caps.tools.is_some()
                && caps.supports_tasks()
                && !info.protocol_version.has_initialize()
        }
        "tools/list" | "tools/call" => enabled("direct_tools") && caps.tools.is_some(),
        "notifications/progress" => enabled("progress"),
        "notifications/message" | "logging/setLevel" => {
            enabled("logging")
                && caps.logging.is_some()
                && (resources || prompts || (enabled("direct_tools") && caps.tools.is_some()))
        }
        "elicitation/create" => enabled("elicitation"),
        "roots/list" => enabled("roots"),
        "notifications/roots/list_changed" => {
            enabled("roots") && info.protocol_version.has_initialize()
        }
        "sampling/createMessage" => enabled("sampling"),
        "subscriptions/listen" => enabled("subscriptions"),
        "resources/subscribe" | "resources/unsubscribe" => {
            resources && enabled("subscriptions") && info.protocol_version.has_initialize()
        }
        "resources/directory/read" => skills && caps.supports_directory_read(),
        _ => false,
    }
}

pub(crate) fn capabilities(
    manager: Option<&McpClientManager>,
    modern: bool,
    local_skills: bool,
) -> ServerCapabilities {
    let mut builder = ServerCapabilities::builder()
        .enable_tools()
        .enable_resources()
        .enable_tasks();
    let (mut prompts, mut completions, mut skills, mut directories) =
        (false, false, modern && local_skills, true);
    if let Some(manager) = manager {
        for alias in manager.proxy().servers() {
            let Some(source) = manager.source(alias) else {
                continue;
            };
            let has = |method| supports(manager, alias, &source.info, method);
            prompts |= has("prompts/list");
            completions |= has("completion/complete");
            if modern && has("skills/list") {
                skills = true;
                directories &= has("resources/directory/read");
            }
        }
    }
    if skills {
        builder = if directories {
            builder.enable_skills_with_directory_read()
        } else {
            builder.enable_skills()
        };
    }
    let mut caps = builder.build();
    caps.prompts = prompts.then(Default::default);
    if modern && let Some(manager) = manager {
        if events::available(manager) {
            caps.extensions
                .get_or_insert_default()
                .insert(events::EXTENSION.to_owned(), JsonObject::new());
        }
        subscriptions::advertise(manager, &mut caps);
    }
    caps.completions = completions.then(Default::default);
    caps
}

pub(crate) struct Router<'a> {
    manager: &'a McpClientManager,
    context: Option<&'a RequestContext<RoleServer>>,
    guest: Option<&'a GuestCallbacks>,
    caller: Caller,
    /// JS names one configured server and uses original URIs. MCP clients
    /// address the aggregate catalog using qualified identifiers.
    target: Option<&'a str>,
    modern: bool,
    cancel: CancellationToken,
}

impl<'a> Router<'a> {
    /// A foreign host has no negotiated MCP client, app identity or input
    /// continuation channel. Caller-supplied headers cannot grant any of them.
    pub(crate) fn embedded(manager: &'a McpClientManager) -> Self {
        Self {
            manager,
            context: None,
            guest: None,
            caller: Caller::embedded(),
            target: None,
            modern: false,
            cancel: CancellationToken::new(),
        }
    }

    pub(crate) fn native(
        manager: &'a McpClientManager,
        context: &'a RequestContext<RoleServer>,
    ) -> Self {
        Self {
            manager,
            context: Some(context),
            guest: None,
            caller: Caller::new(context),
            target: None,
            modern: context
                .protocol_version()
                .is_some_and(|v| !v.has_initialize()),
            cancel: context.ct.clone(),
        }
    }

    // Allocate the child before building the deadline/select state machine.
    // The SDK keeps the largest handler future in every request dispatcher.
    pub(crate) fn run<T>(
        &self,
        work: impl Future<Output = Result<T, ErrorData>>,
    ) -> impl Future<Output = Result<T, ErrorData>> {
        self.run_bounded(Box::pin(work))
    }

    async fn run_bounded<T>(
        &self,
        work: impl Future<Output = Result<T, ErrorData>>,
    ) -> Result<T, ErrorData> {
        let _slot = self
            .manager
            .state()
            .in_flight
            .try_acquire()
            .map_err(|_| ErrorData::internal_error("MCP proxy at capacity", None))?;
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => Err(cancelled()),
            result = tokio::time::timeout(DEADLINE, work) =>
                result.map_err(|_| ErrorData::internal_error("MCP proxy deadline exceeded", None))?,
        }
    }

    fn permits(&self, alias: &str, info: &ServerPeerInfo, method: &str) -> bool {
        if method == "tools/call" && self.target == Some(alias) {
            // A guest callback extends an existing mcp_tools grant. The
            // direct_tools switch controls publication to native MCP only.
            return self.guest.is_some_and(|guest| guest.hooks.is_some())
                && self.manager.proxy().enabled(alias, "javascript")
                && info.capabilities.tools.is_some();
        }
        supports(self.manager, alias, info, method)
    }

    fn route<'b>(&'b self, alias: &'b str, method: &str) -> Result<Route<'b>, ErrorData> {
        if self
            .caller
            .app_source
            .as_deref()
            .is_some_and(|source| source != alias || !self.manager.proxy().enabled(alias, "apps"))
        {
            return Err(denied());
        }
        if self.target.is_some()
            && (self.target != Some(alias) || !self.manager.proxy().enabled(alias, "javascript"))
        {
            return Err(denied());
        }
        if !self.modern
            && matches!(
                method,
                "skills/list" | "skills/get" | "resources/directory/read"
            )
        {
            return Err(unavailable());
        }
        let source = self.manager.source(alias).ok_or_else(invalid)?;
        if !self.permits(alias, &source.info, method) {
            return Err(unavailable());
        }
        Ok(Route {
            router: self,
            alias,
            source,
        })
    }

    fn identifier<'b>(
        &'b self,
        id: &'b str,
        prompt: bool,
        template: bool,
    ) -> Result<(&'b str, String), ErrorData> {
        if let Some(alias) = self.target {
            if prompt {
                routing::validate_name(id)?;
            } else {
                routing::validate_uri(id, template)?;
            }
            Ok((alias, id.to_owned()))
        } else if prompt {
            routing::route_name(id).map(|(alias, name)| (alias, name.to_owned()))
        } else {
            routing::route_uri(id, template)
        }
    }
}

pub(crate) struct Route<'a> {
    router: &'a Router<'a>,
    alias: &'a str,
    source: ProxySource,
}

impl Route<'_> {
    async fn check(
        &self,
        method: &str,
        id: Option<&str>,
        args: Option<&Value>,
    ) -> Result<(), ErrorData> {
        let manager = self.router.manager;
        if !self.router.permits(self.alias, &self.source.info, method) {
            return Err(unavailable());
        }
        authorize(manager, &self.router.caller, self.alias, method, id, args).await
    }

    async fn approve(&self, method: &str, continuation: bool) -> Result<(), ErrorData> {
        self.router
            .manager
            .proxy()
            .approve(self.alias, method, continuation)
            .await
            .map_err(|_| denied())
    }

    fn mapper<'b>(
        &'b self,
    ) -> routing::Mapper<'b, impl Fn(&'static str, String) -> futures::future::BoxFuture<'b, bool>>
    {
        routing::Mapper {
            alias: self.alias,
            preserve_identifiers: self.router.target.is_some()
                || self.router.caller.app_source.is_some(),
            allow: move |method, id: String| -> futures::future::BoxFuture<'b, bool> {
                Box::pin(async move { self.check(method, Some(&id), None).await.is_ok() })
            },
        }
    }
}

impl Router<'_> {
    pub(crate) async fn read(
        &self,
        request: ReadResourceRequestParams,
    ) -> Result<ReadResourceResponse, ErrorData> {
        bounded(&request, MAX_REQUEST_BYTES)?;
        let (alias, uri) = self.identifier(&request.uri, false, false)?;
        const METHOD: &str = "resources/read";
        let route = self.route(alias, METHOD)?;
        route.check(METHOD, Some(&uri), None).await?;
        let continuation = request.request_state.is_some();
        let mut round = elicitation::begin(
            &route,
            METHOD,
            &uri,
            None,
            request.request_state,
            request.input_responses,
        )
        .await?;
        let mut params = ReadResourceRequestParams::new(uri.clone());
        params.meta = round.meta.clone();
        params.request_state = round.state.clone();
        params.input_responses = round.responses.clone();
        route.approve(METHOD, continuation).await?;
        let response = legacy::exchange(&route, METHOD, &uri, params, &mut round)
            .await
            .map_err(upstream)?;
        let mut result = match response {
            ReadResourceResponse::Complete(result) => result,
            ReadResourceResponse::InputRequired(result) => {
                return Ok(round.finish(&route, result).await?.into());
            }
            _ => return Err(input_unsupported()),
        };
        bounded(&result, MAX_RESPONSE_BYTES)?;
        route.mapper().contents(&mut result.contents).await?;
        bounded(&result, MAX_RESPONSE_BYTES)?;
        routing::filter_meta(&mut result.meta);
        result.result_type = Some(ResultType::COMPLETE);
        Ok(result
            .with_ttl_ms(0)
            .with_cache_scope(CacheScope::Private)
            .into())
    }

    pub(crate) async fn skill(
        &self,
        request: GetSkillRequestParams,
    ) -> Result<GetSkillResult, ErrorData> {
        bounded(&request, MAX_REQUEST_BYTES)?;
        let (alias, uri) = self.identifier(&request.uri, false, false)?;
        const METHOD: &str = "skills/get";
        let route = self.route(alias, METHOD)?;
        route.check(METHOD, Some(&uri), None).await?;
        route.approve(METHOD, false).await?;
        let mut result = route
            .source
            .peer
            .get_skill(GetSkillRequestParams::new(&uri))
            .await
            .map_err(upstream)?;
        bounded(&result, MAX_RESPONSE_BYTES)?;
        route.mapper().skill(&uri, &mut result.skill).await?;
        bounded(&result, MAX_RESPONSE_BYTES)?;
        routing::filter_meta(&mut result.meta);
        result.result_type = Some(ResultType::COMPLETE);
        Ok(result.with_ttl_ms(0).with_cache_scope(CacheScope::Private))
    }

    pub(crate) async fn prompt(
        &self,
        request: GetPromptRequestParams,
    ) -> Result<GetPromptResponse, ErrorData> {
        bounded(&request, MAX_REQUEST_BYTES)?;
        let (alias, name) = self.identifier(&request.name, true, false)?;
        const METHOD: &str = "prompts/get";
        let route = self.route(alias, METHOD)?;
        let args = request.arguments.map(Value::Object);
        route.check(METHOD, Some(&name), args.as_ref()).await?;
        let continuation = request.request_state.is_some();
        let mut round = elicitation::begin(
            &route,
            METHOD,
            &name,
            args.as_ref(),
            request.request_state,
            request.input_responses,
        )
        .await?;
        let mut params = GetPromptRequestParams::new(name.clone());
        if let Some(Value::Object(arguments)) = args {
            params.arguments = Some(arguments);
        }
        params.meta = round.meta.clone();
        params.request_state = round.state.clone();
        params.input_responses = round.responses.clone();
        route.approve(METHOD, continuation).await?;
        let response = legacy::exchange(&route, METHOD, &name, params, &mut round)
            .await
            .map_err(upstream)?;
        let mut result = match response {
            GetPromptResponse::Complete(result) => result,
            GetPromptResponse::InputRequired(result) => {
                return Ok(round.finish(&route, result).await?.into());
            }
            _ => return Err(input_unsupported()),
        };
        bounded(&result, MAX_RESPONSE_BYTES)?;
        route.mapper().messages(&mut result.messages).await?;
        bounded(&result, MAX_RESPONSE_BYTES)?;
        routing::filter_meta(&mut result.meta);
        result.result_type = Some(ResultType::COMPLETE);
        Ok(result.into())
    }

    pub(crate) async fn complete(
        &self,
        mut request: CompleteRequestParams,
    ) -> Result<CompleteResult, ErrorData> {
        bounded(&request, MAX_REQUEST_BYTES)?;
        let (alias, id, method) = match &request.r#ref {
            Reference::Prompt(r) => {
                let (alias, name) = self.identifier(&r.name, true, false)?;
                (alias, name, "prompts/get")
            }
            Reference::Resource(r) => {
                let (alias, uri) = self.identifier(&r.uri, false, true)?;
                (alias, uri, "resources/read")
            }
            _ => return Err(invalid()),
        };
        const METHOD: &str = "completion/complete";
        let route = self.route(alias, METHOD)?;
        let arguments = request
            .context
            .as_ref()
            .and_then(|c| c.arguments.as_ref())
            .map(|a| json!(a));
        route.check(method, Some(&id), arguments.as_ref()).await?;
        let mut params = CompleteRequestParams::new(
            if method == "prompts/get" {
                Reference::for_prompt(&id)
            } else {
                Reference::for_resource(&id)
            },
            request.argument,
        );
        params.context = request.context.take();
        route.check(METHOD, None, Some(&json!(params))).await?;
        {
            let mut rate = self.manager.state().completions.lock().unwrap();
            if rate.0.elapsed() >= Duration::from_secs(1) {
                *rate = (Instant::now(), 0);
            }
            if rate.1 >= 64 {
                return Err(ErrorData::internal_error("Completion rate exceeded", None));
            }
            rate.1 += 1;
        }
        route.approve(METHOD, false).await?;
        let mut result = route.source.peer.complete(params).await.map_err(upstream)?;
        bounded(&result, MAX_RESPONSE_BYTES)?;
        result.completion.validate().map_err(|_| invalid())?;
        routing::filter_meta(&mut result.meta);
        result.result_type = Some(ResultType::COMPLETE);
        Ok(result)
    }
}

fn input_unsupported() -> ErrorData {
    ErrorData::internal_error(
        "Interactive input unavailable for this MCP proxy request",
        None,
    )
}

pub(crate) async fn javascript(
    manager: &McpClientManager,
    caller: &Caller,
    server: &str,
    method: &str,
    params: Value,
    cancel: CancellationToken,
    guest: Option<&GuestCallbacks>,
) -> Result<Value, ErrorData> {
    if caller.execution_id.is_none() || !manager.proxy().enabled(server, "javascript") {
        return Err(denied());
    }
    bounded(&params, MAX_REQUEST_BYTES)?;
    let router = Router {
        manager,
        context: None,
        guest,
        caller: caller.clone(),
        target: Some(server),
        modern: true,
        cancel,
    };
    router
        .run(async {
            fn decode<T: serde::de::DeserializeOwned>(params: Value) -> Result<T, ErrorData> {
                serde_json::from_value(params).map_err(|_| invalid())
            }
            let mut value = match method {
                "resources/list" => json!(
                    router
                        .list::<ListResourcesResult>(decode(params)?, vec![])
                        .await?
                ),
                "resources/templates/list" => json!(
                    router
                        .list::<ListResourceTemplatesResult>(decode(params)?, vec![])
                        .await?
                ),
                "skills/list" => json!(
                    router
                        .list::<ListSkillsResult>(decode(params)?, vec![])
                        .await?
                ),
                "prompts/list" => json!(
                    router
                        .list::<ListPromptsResult>(decode(params)?, vec![])
                        .await?
                ),
                "skills/get" => json!(router.skill(decode(params)?).await?.skill),
                "completion/complete" => json!(router.complete(decode(params)?).await?.completion),
                "resources/read" | "prompts/get" | "tools/call" => {
                    elicitation::guest::invoke(&router, method, params).await?
                }
                _ => return Err(unavailable()),
            };
            if let Value::Object(o) = &mut value {
                for field in ["resultType", "ttlMs", "cacheScope"] {
                    o.remove(field);
                }
            }
            bounded(&value, MAX_RESPONSE_BYTES)?;
            Ok(value)
        })
        .await
        .map_err(|error| {
            if error == input_unsupported() {
                unavailable()
            } else {
                error
            }
        })
}
