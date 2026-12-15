//! Events beta, pinned to modelcontextprotocol/ext-events@537c03d0815f422ce2b347651185164d53abbd32.
//! Wire contracts: schema/beta/schema.ts and specification/beta/events/events.mdx.
//! Poll and stream re-read the authoritative descriptor before opening a
//! subscription. Only validated occurrences leave the proxy.

mod headers;
pub(crate) mod stream;
pub(crate) mod webhooks;

use super::positions::Positions;
use super::*;
use crate::engine::mcp_client::EventHeaders;
use rmcp::{
    RoleClient,
    service::{PeerRequestOptions, RequestHandle},
};
use serde::de::DeserializeOwned;

pub(crate) const EXTENSION: &str = "io.modelcontextprotocol/events";
const LIST: &str = "events/list";
const POLL: &str = "events/poll";
const STREAM: &str = "events/stream";
const MAX_EVENTS: u64 = 1024;
const MAX_PAGES: usize = 64;
const PER_CALLER: usize = 8;

/// Limit subscriptions as well as short-lived requests. The manager-wide
/// request and listener semaphores bound the size of this map.
#[derive(Debug, Default)]
pub(super) struct Capacity(Mutex<std::collections::HashMap<blake3::Hash, usize>>);

struct Permit<'a>(&'a Capacity, blake3::Hash);

impl Capacity {
    fn acquire(&self, caller: &Caller) -> Result<Permit<'_>, ErrorData> {
        let owner = blake3::hash(&serde_json::to_vec(caller).map_err(|_| invalid())?);
        let mut active = self.0.lock().map_err(|_| unavailable())?;
        let count = active.entry(owner).or_default();
        if *count >= PER_CALLER {
            return Err(exhausted("concurrentRequests", PER_CALLER as u64));
        }
        *count += 1;
        Ok(Permit(self, owner))
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        if let Ok(mut active) = self.0.0.lock()
            && let Some(count) = active.get_mut(&self.1)
        {
            *count -= 1;
            if *count == 0 {
                active.remove(&self.1);
            }
        }
    }
}

pub(super) fn supports(manager: &McpClientManager, alias: &str, info: &ServerPeerInfo) -> bool {
    manager.proxy().enabled(alias, "events")
        && !info.protocol_version.has_initialize()
        && info
            .capabilities
            .extensions
            .as_ref()
            .is_some_and(|e| e.contains_key(EXTENSION))
        && manager.state().store.available()
}

pub(crate) fn available(manager: &McpClientManager) -> bool {
    manager.proxy().servers().any(|alias| {
        manager
            .source(alias)
            .is_some_and(|s| supports(manager, alias, &s.info))
    })
}

fn forbidden() -> ErrorData {
    ErrorData::new(ErrorCode(-32024), "Event access denied", None)
}

fn missing() -> ErrorData {
    ErrorData::new(
        ErrorCode(-32023),
        "Unknown event",
        Some(json!({"kind":"event"})),
    )
}

fn exhausted(limit: &str, max: u64) -> ErrorData {
    ErrorData::new(
        ErrorCode(-32025),
        "Event limit reached",
        Some(json!({"limit":limit, "max":max})),
    )
}

fn unsupported(mode: &str) -> ErrorData {
    ErrorData::new(
        ErrorCode(-32026),
        "Unsupported event delivery mode",
        Some(json!({"feature":"deliveryMode","value":mode})),
    )
}

fn malformed() -> ErrorData {
    ErrorData::internal_error("Invalid event source response", None)
}

fn options() -> PeerRequestOptions {
    let mut caps = ClientCapabilities::default();
    caps.extensions = Some([(EXTENSION.into(), JsonObject::new())].into());
    let mut meta = RequestMetaObject::new();
    meta.set_client_capabilities(caps);
    PeerRequestOptions::no_options().with_meta(meta)
}

/// Like the SDK's typed one-shot helpers, notify the source on deadline,
/// disconnect, or cancellation. Custom methods have no typed SDK helper.
struct PendingRequest(Option<RequestHandle<RoleClient>>);

impl Drop for PendingRequest {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            tokio::spawn(async move {
                let _ = handle.cancel(None).await;
            });
        }
    }
}

async fn exchange<T: DeserializeOwned>(
    route: &Route<'_>,
    request: CustomRequest,
    options: PeerRequestOptions,
) -> Result<T, ErrorData> {
    let unsubscribe = request.method == webhooks::UNSUBSCRIBE;
    let handle = route
        .source
        .peer
        .send_cancellable_request(ClientRequest::CustomRequest(request), options)
        .await
        .map_err(upstream)?;
    let mut pending = PendingRequest(Some(handle));
    let response = (&mut pending.0.as_mut().unwrap().rx).await;
    pending.0 = None;
    let result = match response.map_err(|_| malformed())?.map_err(upstream)? {
        ServerResult::CustomResult(CustomResult(result)) => result,
        // rmcp classifies the bare modern complete acknowledgement as a
        // task ack even for custom RPCs. It is valid only for unsubscribe.
        ServerResult::TaskAckResult(_) if unsubscribe => json!({"resultType": "complete"}),
        _ => return Err(malformed()),
    };
    bounded(&result, MAX_RESPONSE_BYTES)?;
    if result["resultType"] != "complete" {
        return Err(malformed());
    }
    serde_json::from_value(result).map_err(|_| malformed())
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct EventType {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    description: String,
    delivery: Vec<String>,
    input_schema: JsonObject,
    payload_schema: JsonObject,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    meta: Option<MetaObject>,
}

fn validator(schema: &JsonObject) -> Result<jsonschema::Validator, ErrorData> {
    jsonschema::options()
        .with_retriever(tools::NoExternal)
        .build(&Value::Object(schema.clone()))
        .map_err(|_| malformed())
}

impl EventType {
    fn contract(&self) -> Result<blake3::Hash, ErrorData> {
        let mut schemas = json!([self.input_schema, self.payload_schema]);
        schemas.sort_all_objects();
        let mut hash = blake3::Hasher::new();
        serde_json::to_writer(&mut hash, &schemas).map_err(|_| malformed())?;
        Ok(hash.finalize())
    }

    fn validate(&self) -> Result<(), ErrorData> {
        routing::validate_name(&self.name)?;
        if !self.input_schema.get("type").is_some_and(|t| t == "object") {
            return Err(malformed());
        }
        headers::parameters(&self.input_schema, &Value::Null, None)?;
        validator(&self.input_schema)?;
        validator(&self.payload_schema)?;
        Ok(())
    }

    async fn expose(&mut self, route: &Route<'_>) -> Result<(), ErrorData> {
        self.validate()?;
        route.check(LIST, Some(&self.name), None).await?;
        let mut modes = vec![];
        for (mode, method) in [
            ("poll", POLL),
            ("push", STREAM),
            ("webhook", webhooks::SUBSCRIBE),
        ] {
            if (mode != "webhook" || webhooks::offered(route))
                && self.delivery.iter().any(|m| m == mode)
                && route.check(method, Some(&self.name), None).await.is_ok()
            {
                modes.push(mode.into());
            }
        }
        if modes.is_empty() {
            return Err(forbidden());
        }
        self.delivery = modes;
        self.name = format!("{}__{}", route.alias, self.name);
        routing::filter_meta(&mut self.meta);
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Page {
    result_type: ResultType,
    events: Vec<EventType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    next_cursor: Option<String>,
}

async fn page(route: &Route<'_>, cursor: Option<String>) -> Result<Page, ErrorData> {
    let params = cursor.map(|c| json!({"cursor":c}));
    exchange(route, CustomRequest::new(LIST, params), options()).await
}

impl catalog::Catalog for Page {
    const METHOD: &'static str = LIST;
    type Item = EventType;

    fn finish(events: Vec<EventType>, next_cursor: Option<String>) -> Self {
        Self {
            result_type: ResultType::COMPLETE,
            events,
            next_cursor,
        }
    }

    async fn fetch(
        route: &Route<'_>,
        cursor: Option<String>,
    ) -> Result<(Vec<EventType>, Option<String>), ErrorData> {
        let result = page(route, cursor).await?;
        let mut items = Vec::new();
        for mut item in result.events {
            if item.expose(route).await.is_ok() {
                items.push(item);
            }
        }
        Ok((items, result.next_cursor))
    }
}

/// Validate against a current descriptor from exactly one source. No catalog
/// cache or caller-supplied schema is ever trusted for a named request.
async fn descriptor(route: &Route<'_>, name: &str) -> Result<EventType, ErrorData> {
    let mut cursor = None;
    route
        .check(LIST, Some(name), None)
        .await
        .map_err(|_| forbidden())?;
    for _ in 0..MAX_PAGES {
        route
            .check(LIST, None, None)
            .await
            .map_err(|_| forbidden())?;
        route
            .approve(LIST, cursor.is_some())
            .await
            .map_err(|_| forbidden())?;
        let page = page(route, cursor).await?;
        if let Some(event) = page.events.into_iter().find(|e| e.name == name) {
            return Ok(event);
        }
        let Some(next) = page.next_cursor else {
            return Err(missing());
        };
        bounded(&next, MAX_REQUEST_BYTES)?;
        cursor = Some(next);
    }
    Err(exhausted("pages", MAX_PAGES as u64))
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SubscriptionParams {
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    arguments: Option<JsonObject>,
    cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_age_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_events: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    heartbeat_ms: Option<u64>,
}

pub(super) struct Endpoint<'a> {
    _permit: Permit<'a>,
    pub route: Route<'a>,
    pub request: CustomRequest,
    pub options: PeerRequestOptions,
    pub name: String,
    pub original: String,
    method: &'static str,
    args: Value,
    payload: jsonschema::Validator,
    contract: blake3::Hash,
    positions: Positions,
}

fn incoming<'a>(
    router: &'a Router<'_>,
    method: &str,
    params: &Value,
) -> Result<Permit<'a>, ErrorData> {
    if !router.modern || router.target.is_some() || !available(router.manager) {
        return Err(unavailable());
    }
    if !router.caller.can_resume() {
        return Err(forbidden());
    }
    bounded(params, MAX_REQUEST_BYTES)?;
    if let Some(http) = router
        .context
        .and_then(|ctx| ctx.extensions.get::<http::request::Parts>())
    {
        headers::validate(&http.headers, method, params)?;
    }
    router
        .manager
        .state()
        .event_capacity
        .acquire(&router.caller)
}

pub(super) async fn endpoint<'a>(
    router: &'a Router<'_>,
    method: &'static str,
    params: Value,
) -> Result<Endpoint<'a>, ErrorData> {
    let permit = incoming(router, method, &params)?;
    let mut input: SubscriptionParams = serde_json::from_value(params).map_err(|_| invalid())?;
    let mode = match method {
        POLL if input.heartbeat_ms.is_none() && input.max_events != Some(0) => "poll",
        STREAM if input.max_events.is_none() && input.heartbeat_ms != Some(0) => "push",
        _ => return Err(invalid()),
    };
    if input.max_events.is_some_and(|m| m > MAX_EVENTS) {
        return Err(exhausted("maxEvents", MAX_EVENTS));
    }
    let (alias, original) = routing::route_name(&input.name).map_err(|_| missing())?;
    let alias = router
        .manager
        .proxy()
        .servers()
        .find(|a| *a == alias)
        .ok_or_else(missing)?;
    let route = router.route(alias, method).map_err(|_| unsupported(mode))?;
    let args = Value::Object(input.arguments.clone().unwrap_or_default());
    route
        .check(method, Some(original), Some(&args))
        .await
        .map_err(|_| forbidden())?;
    let positions = Positions::new(&route, original, &args).await?;
    input.cursor = input.cursor.map(|c| positions.open(&c)).transpose()?;
    let event = descriptor(&route, original).await?;
    if !event.delivery.iter().any(|m| m == mode) {
        return Err(unsupported(mode));
    }
    if event.input_schema.get("type") != Some(&json!("object"))
        || !validator(&event.input_schema)?.is_valid(&args)
    {
        return Err(invalid());
    }
    let http = router
        .context
        .and_then(|ctx| ctx.extensions.get::<http::request::Parts>());
    let mut outgoing = headers::parameters(&event.input_schema, &args, http.map(|p| &p.headers))?;
    outgoing.insert(
        http::HeaderName::from_static("mcp-name"),
        headers::encode(original)?,
    );
    let payload = validator(&event.payload_schema)?;
    let original = original.to_owned();
    let name = std::mem::replace(&mut input.name, original.clone());
    let mut request = CustomRequest::new(method, Some(json!(input)));
    request.extensions.insert(EventHeaders(outgoing));
    route
        .approve(method, input.cursor.is_some())
        .await
        .map_err(|_| forbidden())?;
    Ok(Endpoint {
        _permit: permit,
        route,
        request,
        options: options(),
        name,
        original,
        method,
        args,
        payload,
        contract: event.contract()?,
        positions,
    })
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Occurrence {
    event_id: String,
    name: String,
    timestamp: String,
    data: JsonObject,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    meta: Option<MetaObject>,
}

impl Endpoint<'_> {
    pub fn cursor(&self, cursor: Option<String>) -> Result<Option<String>, ErrorData> {
        cursor.map(|c| self.positions.seal(c)).transpose()
    }

    pub async fn authorize(&self) -> Result<(), ErrorData> {
        if !self
            .route
            .router
            .manager
            .source(self.route.alias)
            .is_some_and(|s| s.generation == self.route.source.generation)
        {
            return Err(unavailable());
        }
        self.route
            .check(self.method, Some(&self.original), Some(&self.args))
            .await
            .map_err(|_| forbidden())
    }

    pub fn occurrence(&self, event: &mut Value) -> Result<(), ErrorData> {
        let cursor = event.as_object_mut().and_then(|o| o.remove("cursor"));
        if self.method == POLL && cursor.is_some() {
            return Err(malformed());
        }
        let mut data: Occurrence = serde_json::from_value(event.take()).map_err(|_| malformed())?;
        if data.name != self.original
            || data.event_id.is_empty()
            || chrono::DateTime::parse_from_rfc3339(&data.timestamp).is_err()
            || !self.payload.is_valid(&Value::Object(data.data.clone()))
        {
            return Err(malformed());
        }
        routing::filter_meta(&mut data.meta);
        data.name.clone_from(&self.name);
        *event = json!(data);
        if let Some(cursor) = cursor {
            event["cursor"] = cursor;
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PollResult {
    result_type: ResultType,
    events: Vec<Value>,
    // Required even when null. Option alone would accept an absent field.
    cursor: Value,
    truncated: bool,
    has_more: bool,
    next_poll_ms: u64,
}

pub(crate) async fn dispatch(
    router: &Router<'_>,
    request: CustomRequest,
) -> Result<CustomResult, ErrorData> {
    let params = request.params.unwrap_or_else(|| json!({}));
    let result = match request.method.as_str() {
        webhooks::SUBSCRIBE | webhooks::UNSUBSCRIBE => {
            webhooks::dispatch(router, &request.method, params).await?
        }
        LIST => {
            let _permit = incoming(router, LIST, &params)?;
            let params: PaginatedRequestParams =
                serde_json::from_value(params).map_err(|_| invalid())?;
            json!(router.list::<Page>(Some(params), vec![]).await?)
        }
        POLL => {
            let mut endpoint = endpoint(router, POLL, params).await?;
            let limit = endpoint
                .request
                .params
                .as_ref()
                .and_then(|p| p["maxEvents"].as_u64())
                .unwrap_or(MAX_EVENTS);
            let mut batch: PollResult = exchange(
                &endpoint.route,
                endpoint.request.clone(),
                std::mem::take(&mut endpoint.options),
            )
            .await?;
            if batch.events.len() as u64 > limit {
                return Err(malformed());
            }
            endpoint.authorize().await?;
            for event in &mut batch.events {
                endpoint.occurrence(event)?;
            }
            let cursor = serde_json::from_value(batch.cursor).map_err(|_| malformed())?;
            batch.cursor = json!(endpoint.cursor(cursor)?);
            json!(batch)
        }
        _ => return Err(unavailable()),
    };
    bounded(&result, MAX_RESPONSE_BYTES)?;
    Ok(CustomResult(result))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrency_is_scoped_and_released_on_drop() {
        let caller = |subject: &str| -> Caller {
            serde_json::from_value(
                json!({"transport":"http", "issuer":"https://issuer","subject":subject}),
            )
            .unwrap()
        };
        let capacity = Capacity::default();
        let slots: Vec<_> = (0..PER_CALLER)
            .map(|_| capacity.acquire(&caller("alice")).unwrap())
            .collect();
        assert_eq!(
            capacity.acquire(&caller("alice")).err().unwrap().code,
            ErrorCode(-32025)
        );
        assert!(capacity.acquire(&caller("bob")).is_ok());
        drop(slots);
        assert!(capacity.acquire(&caller("alice")).is_ok());
        assert!(capacity.0.lock().unwrap().is_empty());
    }
}
