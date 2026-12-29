//! The source talks only to a proxy-owned receiver. The destination receives
//! newly signed, qualified events. A registration never stores a bearer token.
mod storage;
mod transport;
mod wire;
mod worker;

use super::*;
use crate::engine::Engine;
use crate::mcp_proxy::store::Backend;
use axum::{
    Json,
    body::Bytes,
    extract::{DefaultBodyLimit, Path, State},
    response::{IntoResponse, Response},
    routing::post,
};
use base64::{Engine as _, prelude::BASE64_STANDARD};
use http::{HeaderMap, StatusCode};
use ring::aead::{AES_256_GCM, LessSafeKey, UnboundKey};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, OnceLock},
};
use storage::Row;
use tokio::sync::{Mutex as AsyncMutex, Notify};

pub(super) const SUBSCRIBE: &str = "events/subscribe";
pub(super) const UNSUBSCRIBE: &str = "events/unsubscribe";
const DELIVERY: &str = "notifications/events/webhook";
const CALLBACK_PATH: &str = "/mcp/events/webhooks";
const MAX_TTL: i64 = 86_400_000;
const MAX_QUEUE: usize = 64;
const RESERVATION: i64 = 45_000;
fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
fn date(t: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(t)
        .unwrap_or_default()
        .to_rfc3339()
}
fn busy() -> ErrorData {
    ErrorData::internal_error(
        "Webhook registration changed. Refresh the subscription.",
        None,
    )
}
fn not_found() -> ErrorData {
    ErrorData::new(
        ErrorCode(-32023),
        "Unknown subscription",
        Some(json!({"kind":"subscription"})),
    )
}
fn callback(reason: &str) -> ErrorData {
    ErrorData::new(
        ErrorCode(-32027),
        "Webhook verification failed",
        Some(json!({"reason":reason})),
    )
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebhookConfig {
    receiver_origin: String,
    destinations: Vec<String>,
    pub(crate) key_env: String,
    #[serde(default)]
    ca_pem: Option<String>,
}
impl std::fmt::Debug for WebhookConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebhookConfig")
            .field("destinations", &self.destinations.len())
            .finish_non_exhaustive()
    }
}
impl WebhookConfig {
    pub(crate) fn validate(&self) -> Result<(), String> {
        let origin = transport::url(&self.receiver_origin)
            .map_err(|_| "webhooks.receiver_origin must be an HTTPS origin")?;
        if origin.path() != "/"
            || origin.query().is_some()
            || self.destinations.is_empty()
            || self.destinations.len() > 64
            || self
                .destinations
                .iter()
                .any(|url| transport::url(url).is_err())
        {
            return Err(
                "webhooks requires an HTTPS origin and 1 to 64 exact HTTPS destinations".into(),
            );
        }
        if self.key_env.is_empty()
            || !self
                .key_env
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'_')
        {
            return Err("webhooks.key_env must name a deployment encryption key".into());
        }
        if let Some(pem) = &self.ca_pem {
            reqwest::Certificate::from_pem(pem.as_bytes())
                .map_err(|_| "Invalid webhook CA certificate")?;
        }
        Ok(())
    }
}

type RegistryMap = HashMap<String, Arc<Gateway>>;
#[derive(Default)]
pub(crate) struct Registry(OnceLock<RegistryMap>);
impl std::fmt::Debug for Registry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Webhooks")
            .field("active", &self.0.get().is_some())
            .finish()
    }
}
struct Gateway {
    alias: String,
    config: WebhookConfig,
    key: LessSafeKey,
    control: AsyncMutex<()>,
    wake: Notify,
    incoming: Semaphore,
    verified: Mutex<HashMap<blake3::Hash, i64>>,
}
fn gateway<'a>(manager: &'a McpClientManager, alias: &str) -> Option<&'a Arc<Gateway>> {
    manager.state().webhooks.0.get()?.get(alias)
}
pub(super) fn offered(route: &Route<'_>) -> bool {
    route.router.caller.subject.is_some() && gateway(route.router.manager, route.alias).is_some()
}

pub fn webhook_router(
    engine: Arc<Engine>,
    shutdown: CancellationToken,
) -> Result<axum::Router, String> {
    let Some(manager) = engine.mcp_client_manager() else {
        return Ok(axum::Router::new());
    };
    let mut services = HashMap::new();
    for alias in manager.proxy().servers() {
        if !manager.proxy().enabled(alias, "event_webhooks") {
            continue;
        }
        let Some(cfg) = manager.proxy().webhooks(alias) else {
            continue;
        };
        let error = || format!("Missing or invalid 32-byte base64 webhook storage key for {alias}");
        let encoded = std::env::var(&cfg.key_env).map_err(|_| error())?;
        let bytes = BASE64_STANDARD.decode(encoded).map_err(|_| error())?;
        let key = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, &bytes).map_err(|_| error())?);
        services.insert(
            alias.to_string(),
            Arc::new(Gateway {
                alias: alias.to_string(),
                key,
                config: cfg.clone(),
                control: AsyncMutex::new(()),
                wake: Notify::new(),
                incoming: Semaphore::new(16),
                verified: Mutex::new(HashMap::new()),
            }),
        );
    }
    if services.is_empty() {
        return Ok(axum::Router::new());
    }
    let registry = manager.state().webhooks.0.get_or_init(|| services);
    for g in registry.values() {
        tokio::spawn(worker::run(manager.clone(), g.clone(), shutdown.clone()));
    }
    Ok(axum::Router::new()
        .route(&format!("{CALLBACK_PATH}/{{route_id}}"), post(receive))
        .layer(DefaultBodyLimit::max(wire::MAX_BODY))
        .with_state(manager))
}

#[derive(Serialize, Deserialize)]
struct Message {
    id: String,
    body: Value,
    attempts: u8,
    due: i64,
}
impl Message {
    fn new(body: Value) -> Self {
        Self {
            id: wire::message_id(&body),
            body,
            attempts: 0,
            due: now(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
enum Phase {
    Registering,
    Active,
    Closing,
    Terminating,
}

#[derive(Serialize, Deserialize)]
struct Record {
    id: String,
    receiver: String,
    owner: Caller,
    identity: String,
    name: String,
    args: Value,
    input_schema: JsonObject,
    payload_schema: JsonObject,
    source_id: Option<String>,
    source_secret: String,
    url: String,
    secret: String,
    previous: Option<(String, i64)>,
    expires: i64,
    renew: i64,
    #[serde(default)]
    check_descriptor: i64,
    safe: Option<String>,
    queue: VecDeque<Message>,
    seen: VecDeque<(String, String)>,
    phase: Phase,
    busy_until: i64,
    failed_since: Option<i64>,
    error: Option<String>,
    last_delivery: Option<i64>,
    suspended: bool,
    retry_cleanup: u8,
}
impl Record {
    fn router<'a>(&self, manager: &'a McpClientManager) -> Router<'a> {
        Router {
            manager,
            caller: self.owner.clone(),
            context: None,
            guest: None,
            target: None,
            modern: true,
            cancel: CancellationToken::new(),
        }
    }

    fn status(&self) -> Value {
        let mut status = json!({"active": !self.suspended && self.phase==Phase::Active,
            "lastError": self.error,"lastDeliveryAt":self.last_delivery.map(date)});
        if let Some(since) = self.failed_since {
            status["failedSince"] = json!(date(since));
        }
        status
    }
    fn close(&mut self) {
        self.phase = Phase::Closing;
        self.queue.clear();
        self.busy_until = 0;
    }
    fn original(&self) -> &str {
        self.name
            .split_once("__")
            .map(|(_, name)| name)
            .unwrap_or("")
    }
    async fn allow(&self, route: &Route<'_>, method: &str) -> Result<(), ErrorData> {
        allow(route, method, self.original(), &self.args, &self.url).await
    }

    async fn permitted(&self, route: &Route<'_>) -> Result<(), ErrorData> {
        if self.owner != route.router.caller
            || self.identity != route.source.identity
            || self.expires <= now()
        {
            return Err(forbidden());
        }
        let g = gateway(route.router.manager, route.alias).ok_or_else(forbidden)?;
        if !g.config.destinations.contains(&self.url) {
            return Err(forbidden());
        }
        self.allow(route, SUBSCRIBE).await?;
        self.allow(route, DELIVERY).await?;
        route
            .approve(DELIVERY, false)
            .await
            .map_err(|_| forbidden())
    }

    async fn source<T: DeserializeOwned>(
        &self,
        route: &Route<'_>,
        subscribe: bool,
        cursor: Option<String>,
    ) -> Result<T, ErrorData> {
        if self.identity != route.source.identity {
            return Err(forbidden());
        }
        let method = if subscribe { SUBSCRIBE } else { UNSUBSCRIBE };
        let mut outgoing = headers::parameters(&self.input_schema, &self.args, None)?;
        outgoing.insert(
            http::HeaderName::from_static("mcp-name"),
            headers::encode(self.original())?,
        );
        let mut params =
            json!({"name":self.original(),"arguments":self.args,"delivery":{"url":self.receiver}});
        if subscribe {
            params["delivery"]["mode"] = json!("webhook");
            params["delivery"]["secret"] = json!(&self.source_secret);
            params["cursor"] = json!(cursor);
            params["ttlMs"] = json!((self.expires - now()).max(1));
        }
        let mut request = CustomRequest::new(method, Some(params));
        request.extensions.insert(EventHeaders(outgoing));
        route
            .approve(method, cursor.is_some())
            .await
            .map_err(|_| forbidden())?;
        exchange(route, request, options()).await
    }
    fn accept(&mut self, result: &Granted) -> Result<(), ErrorData> {
        if result.id.is_empty()
            || result.id.len() > 1024
            || self.source_id.as_ref().is_some_and(|s| *s != result.id)
        {
            return Err(malformed());
        }
        self.source_id = Some(result.id.clone());
        self.renew = if let Some(time) = result.refresh_before.as_str() {
            let until = chrono::DateTime::parse_from_rfc3339(time)
                .map_err(|_| malformed())?
                .timestamp_millis();
            if until <= now() {
                return Err(malformed());
            }
            if until >= self.expires {
                self.expires
            } else {
                now() + ((until - now()) * 3 / 4).max(250)
            }
        } else if result.refresh_before.is_null() {
            self.expires
        } else {
            return Err(malformed());
        };
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Granted {
    id: String,
    refresh_before: Value,
    cursor: Value,
    truncated: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Params {
    name: String,
    #[serde(default)]
    arguments: JsonObject,
    delivery: Destination,
    cursor: Option<String>,
    ttl_ms: Option<u64>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Destination {
    url: String,
    secret: Option<String>,
    mode: Option<String>,
}

fn hash(mut v: Value) -> blake3::Hash {
    v.sort_all_objects();
    blake3::hash(&serde_json::to_vec(&v).expect("JSON value"))
}

async fn verify_destination(
    manager: &McpClientManager,
    g: &Gateway,
    sub: &Record,
) -> Result<(), ErrorData> {
    let key = hash(json!([sub.owner, sub.url]));
    {
        let mut cache = g.verified.lock().map_err(|_| busy())?;
        cache.retain(|_, until| *until > now());
        if cache.contains_key(&key) {
            return Ok(());
        }
        if cache.len() >= 128 {
            return Err(exhausted("verifiedDestinations", 128));
        }
    }
    let challenge = wire::challenge();
    let message = Message::new(json!({"type":"verification","challenge":challenge}));
    transport::post(manager, g, sub, &message, Some(&challenge))
        .await
        .map_err(|err| {
            if err.denied {
                forbidden()
            } else {
                callback(err.reason)
            }
        })?;
    g.verified
        .lock()
        .map_err(|_| busy())?
        .insert(key, now() + 3_600_000);
    Ok(())
}

/// Authorization includes the exact callback URL but never its signing
/// secret, source receiver address, auth token or event payload.
async fn allow(
    route: &Route<'_>,
    method: &str,
    name: &str,
    args: &Value,
    url: &str,
) -> Result<(), ErrorData> {
    if !route
        .router
        .permits(route.alias, &route.source.info, method)
    {
        return Err(forbidden());
    }
    route
        .router
        .manager
        .proxy()
        .authorize(json!({
            "caller":route.router.caller,"surface":"mcp","server":route.alias,
            "operation":method,"method":method,"name":name,"arguments":args,"destination":url,
        }))
        .await
        .map_err(|_| forbidden())
}

pub(super) async fn dispatch(
    router: &Router<'_>,
    method: &str,
    params: Value,
) -> Result<Value, ErrorData> {
    let manager = router.manager;
    let _permit = incoming(router, method, &params)?;
    if router.caller.subject.is_none() {
        return Err(forbidden());
    }
    let subscribe = method == SUBSCRIBE;
    if !subscribe && (params.get("cursor").is_some() || params.get("ttlMs").is_some()) {
        return Err(invalid());
    }
    let Params {
        name,
        arguments,
        delivery,
        cursor,
        ttl_ms,
    } = serde_json::from_value(params).map_err(|_| invalid())?;
    let (alias, original) = routing::route_name(&name).map_err(|_| missing())?;
    let route = router
        .route(alias, method)
        .map_err(|_| unsupported("webhook"))?;
    let g = gateway(manager, alias).ok_or_else(|| unsupported("webhook"))?;
    let args = Value::Object(arguments);
    transport::url(&delivery.url)?;
    if !g.config.destinations.contains(&delivery.url) {
        return Err(forbidden());
    }
    allow(&route, method, original, &args, &delivery.url).await?;
    if subscribe {
        if ttl_ms == Some(0)
            || delivery.mode.as_deref() != Some("webhook")
            || !delivery.secret.as_deref().is_some_and(wire::valid_secret)
        {
            return Err(invalid());
        }
        allow(&route, DELIVERY, original, &args, &delivery.url).await?;
    } else if delivery.mode.is_some() || delivery.secret.is_some() {
        return Err(invalid());
    }
    let id = format!(
        "sub_{}",
        hash(json!([router.caller, delivery.url, name, args])).to_hex()
    );
    // A denied source operation must never cause a destination challenge,
    // store reservation or source catalog lookup.
    route
        .approve(method, cursor.is_some())
        .await
        .map_err(|_| forbidden())?;
    let _serial = g.control.lock().await;
    let store = manager.state().store.backend().await?;
    let rows = storage::rows(store, g).await?;
    if !subscribe
        && !rows
            .iter()
            .any(|row| row.sub.as_ref().is_some_and(|s| s.id == id))
    {
        return Err(not_found());
    }
    let mut row = storage::select(g, rows, &id)?;
    let http = router
        .context
        .and_then(|ctx| ctx.extensions.get::<http::request::Parts>())
        .map(|p| &p.headers);
    if let Some(sub) = &row.sub {
        if sub.owner != router.caller || sub.identity != route.source.identity {
            return Err(forbidden());
        }
        if sub.busy_until > now() {
            return Err(busy());
        }
        if !subscribe {
            headers::parameters(&sub.input_schema, &args, http)?;
            if sub.phase == Phase::Closing {
                return Err(not_found());
            }
            row.sub.as_mut().unwrap().close();
            row.commit(store, g).await?;
            // Persist stopped state before attempting remote cleanup. A
            // failed unsubscribe remains owned by the cleanup worker.
            let _ = worker::cleanup(store, g, &route, &mut row).await;
            g.wake.notify_one();
            return Ok(json!({"resultType":"complete"}));
        }
        if sub.phase != Phase::Active {
            return Err(busy());
        }
    }
    let positions = Positions::new(&route, original, &args).await?;
    let raw = cursor.as_ref().map(|s| positions.open(s)).transpose()?;
    let event = descriptor(&route, original).await?;
    event.validate()?;
    if !event.delivery.iter().any(|v| v == "webhook") {
        return Err(unsupported("webhook"));
    }
    if !validator(&event.input_schema)?.is_valid(&args) {
        return Err(invalid());
    }
    headers::parameters(&event.input_schema, &args, http)?;
    let expires = now() + ttl_ms.unwrap_or(3_600_000).min(MAX_TTL as u64) as i64;
    let secret = delivery.secret.ok_or_else(invalid)?;
    let new = row.sub.is_none();
    let sub = row.sub.get_or_insert_with(|| Record {
        id: id.clone(),
        receiver: format!(
            "{}{CALLBACK_PATH}/{}_{}",
            g.config.receiver_origin.trim_end_matches('/'),
            row.key,
            wire::challenge()
        ),
        owner: router.caller.clone(),
        identity: route.source.identity.clone(),
        name: name.clone(),
        args: args.clone(),
        input_schema: event.input_schema.clone(),
        payload_schema: event.payload_schema.clone(),
        source_id: None,
        source_secret: wire::new_secret(),
        url: delivery.url,
        secret: secret.clone(),
        previous: None,
        expires,
        renew: expires,
        check_descriptor: now() + 30_000,
        safe: cursor,
        queue: VecDeque::new(),
        seen: VecDeque::new(),
        phase: Phase::Registering,
        busy_until: 0,
        failed_since: None,
        last_delivery: None,
        error: None,
        suspended: false,
        retry_cleanup: 0,
    });
    if sub.input_schema != event.input_schema || sub.payload_schema != event.payload_schema {
        return Err(unsupported("webhook"));
    }
    // Verify the proposed destination key before replacing any active key.
    let old = std::mem::replace(&mut sub.secret, secret.clone());
    sub.permitted(&route).await?;
    verify_destination(manager, g, sub).await?;
    sub.secret = old;
    sub.busy_until = now() + RESERVATION;
    row.commit(store, g).await?;
    let mut pending = row.sub.take().ok_or_else(busy)?;
    pending.expires = expires;
    let result = pending.source::<Granted>(&route, true, raw).await;
    // The producer may have synchronously verified the endpoint or posted
    // events during subscribe. Never overwrite those durable changes.
    for _ in 0..8 {
        let mut current = Row::load(store, g, &row.key).await?;
        let record = current
            .sub
            .as_mut()
            .filter(|v| v.receiver == pending.receiver)
            .ok_or_else(busy)?;
        let granted = match &result {
            Ok(response) => response,
            Err(e) => {
                if new {
                    record.close();
                } else {
                    record.busy_until = 0;
                }
                if !current.save(store, g).await? {
                    continue;
                }
                return Err(e.clone());
            }
        };
        record.expires = expires;
        record.accept(granted)?;
        if record.phase == Phase::Registering {
            record.phase = Phase::Active;
        }
        if record.secret != secret {
            record.previous = Some((
                std::mem::replace(&mut record.secret, secret.clone()),
                now() + 300_000,
            ));
        }
        if record.queue.is_empty() {
            let pos: Option<String> =
                serde_json::from_value(granted.cursor.clone()).map_err(|_| malformed())?;
            record.safe = pos.map(|v| positions.seal(v)).transpose()?;
        }
        record.busy_until = 0;
        if record.suspended
            && let Some(msg) = record.queue.front_mut()
        {
            msg.due = now();
            msg.attempts = 0;
        }
        let status = record.status();
        record.suspended = false;
        let response = json!({"resultType":"complete","id":id,"cursor":record.safe,
            "truncated":granted.truncated,"refreshBefore":date(expires),"deliveryStatus":status});
        if current.save(store, g).await? {
            g.wake.notify_one();
            return Ok(response);
        }
    }
    Err(busy())
}

async fn receive(
    State(manager): State<Arc<McpClientManager>>,
    Path(rid): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    match accept(&manager, &rid, &headers, &body).await {
        Ok(r) => r,
        Err(e) if e.code == ErrorCode(-32025) => StatusCode::TOO_MANY_REQUESTS.into_response(),
        Err(e) if e.code == ErrorCode::INTERNAL_ERROR => {
            StatusCode::SERVICE_UNAVAILABLE.into_response()
        }
        Err(_) => StatusCode::FORBIDDEN.into_response(),
    }
}

async fn accept(
    manager: &McpClientManager,
    rid: &str,
    headers: &HeaderMap,
    bytes: &[u8],
) -> Result<Response, ErrorData> {
    let mut parts = rid.splitn(3, '_');
    let alias = parts.next().ok_or_else(forbidden)?;
    let slot = parts.next().ok_or_else(forbidden)?;
    let token = parts.next().ok_or_else(forbidden)?;
    if slot.len() != 2 || !slot.bytes().all(|b| b.is_ascii_digit()) || token.len() != 43 {
        return Err(forbidden());
    }
    let g = gateway(manager, alias).ok_or_else(forbidden)?;
    let _capacity = g
        .incoming
        .try_acquire()
        .map_err(|_| exhausted("webhookIncoming", 16))?;
    manager
        .service_io()
        .check("mcp.webhookReceive", json!({"server":alias}))
        .map_err(|_| forbidden())?;
    let store = manager.state().store.backend().await?;
    for _ in 0..8 {
        let mut row = Row::load(store, g, &format!("{alias}_{slot}")).await?;
        let record = row.sub.as_mut().ok_or_else(forbidden)?;
        if record.receiver
            != format!(
                "{}{CALLBACK_PATH}/{rid}",
                g.config.receiver_origin.trim_end_matches('/')
            )
            || record.phase == Phase::Closing
        {
            return Err(forbidden());
        }
        let delivery = wire::verify(headers, bytes, &record.source_secret, now() / 1000)?;
        if record
            .source_id
            .as_ref()
            .is_some_and(|v| v != &delivery.subscription)
        {
            return Err(forbidden());
        }
        let router = record.router(manager);
        let route = router.route(alias, DELIVERY)?;
        record.permitted(&route).await?;
        let digest = blake3::hash(bytes).to_hex().to_string();
        if let Some((_, prior)) = record.seen.iter().find(|(id, _)| *id == delivery.id) {
            if prior != &digest {
                return Err(forbidden());
            }
            return Ok(StatusCode::NO_CONTENT.into_response());
        }
        if record.phase == Phase::Terminating {
            return Err(forbidden());
        }
        record.source_id = Some(delivery.subscription);
        if record.seen.len() == 512 {
            record.seen.pop_front();
        }
        record.seen.push_back((delivery.id, digest));
        if let wire::Body::Verification { challenge } = delivery.body {
            if !row.save(store, g).await? {
                continue;
            }
            return Ok(Json(json!({"challenge":challenge})).into_response());
        }
        if record.queue.len() >= MAX_QUEUE {
            return Err(exhausted("webhookQueue", MAX_QUEUE as u64));
        }
        let positions = Positions::new(&route, record.original(), &record.args).await?;
        let cursor = match &delivery.body {
            wire::Body::Gap { cursor } | wire::Body::Occurrence { cursor, .. } => {
                cursor.clone().map(|s| positions.seal(s)).transpose()?
            }
            wire::Body::Terminated { .. } => {
                record.phase = Phase::Terminating;
                None
            }
            _ => return Err(invalid()),
        };
        let value = wire::transform(
            delivery.body,
            record.original(),
            &record.name,
            &validator(&record.payload_schema)?,
            cursor,
        )?;
        bounded(&value, wire::MAX_BODY)?;
        record.queue.push_back(Message::new(value));
        if row.save(store, g).await? {
            g.wake.notify_one();
            return Ok(StatusCode::ACCEPTED.into_response());
        }
    }
    Err(busy())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> WebhookConfig {
        WebhookConfig {
            receiver_origin: "https://proxy.example/".into(),
            destinations: vec!["https://consumer.example/hook".into()],
            key_env: "MCP_WEBHOOK_KEY_1".into(),
            ca_pem: None,
        }
    }

    fn record() -> Record {
        serde_json::from_value(json!({
            "id":"sub_east", "owner":{"transport":"http","subject":"owner"},
            "identity":"stable-source", "receiver":"https://proxy.example/receiver",
            "name":"east__issue", "args":{}, "input_schema":{}, "payload_schema":{},
            "source_id":null, "source_secret":wire::new_secret(),
            "url":"https://consumer.example/", "secret":wire::new_secret(),
            "previous":null, "expires":9000, "renew":7000, "queue":[], "seen":[],
            "phase":"Active", "busy_until":0, "failed_since":null, "error":null,
            "last_delivery":null, "suspended":false, "retry_cleanup":0
        }))
        .unwrap()
    }

    fn granted(id: &str, refresh_before: Value) -> Granted {
        Granted {
            id: id.into(),
            refresh_before,
            cursor: Value::Null,
            truncated: false,
        }
    }

    fn rfc3339(millis: i64) -> String {
        chrono::DateTime::<chrono::Utc>::from_timestamp_millis(millis)
            .unwrap()
            .to_rfc3339()
    }

    #[test]
    fn config_validate_accepts_an_https_origin_and_exact_destinations() {
        assert!(config().validate().is_ok());
        let mut many = config();
        many.destinations = (0..64)
            .map(|n| format!("https://consumer{n}.example/hook"))
            .collect();
        assert!(many.validate().is_ok());
    }

    #[test]
    fn config_validate_rejects_a_receiver_that_is_not_a_bare_https_origin() {
        for origin in [
            "http://proxy.example/",
            "https://proxy.example/callback",
            "https://proxy.example/?tenant=1",
            "https://user@proxy.example/",
        ] {
            let mut cfg = config();
            cfg.receiver_origin = origin.into();
            assert!(cfg.validate().is_err(), "{origin} should be rejected");
        }
    }

    #[test]
    fn config_validate_rejects_bad_destination_lists_and_keys() {
        let mut cfg = config();
        cfg.destinations = vec![];
        assert!(cfg.validate().unwrap_err().contains("destinations"));

        let mut cfg = config();
        cfg.destinations = (0..65)
            .map(|n| format!("https://consumer{n}.example/hook"))
            .collect();
        assert!(cfg.validate().is_err());

        let mut cfg = config();
        cfg.destinations = vec!["http://consumer.example/hook".into()];
        assert!(cfg.validate().is_err());

        for key_env in ["", "BAD-KEY", "has space", "semi;colon"] {
            let mut cfg = config();
            cfg.key_env = key_env.into();
            assert!(
                cfg.validate().unwrap_err().contains("key_env"),
                "{key_env:?} should be rejected"
            );
        }
    }

    #[test]
    fn config_and_registry_debug_never_print_urls_or_secrets() {
        let debug = format!("{:?}", config());
        assert!(debug.contains("destinations: 1"), "{debug}");
        assert!(!debug.contains("consumer.example"), "{debug}");
        assert!(!debug.contains("proxy.example"), "{debug}");
        assert!(format!("{:?}", Registry::default()).contains("active: false"));
    }

    #[test]
    fn record_status_reports_activity_failures_and_delivery_time() {
        let mut sub = record();
        sub.error = Some("boom".into());
        sub.failed_since = Some(1_740_852_000_000);
        sub.last_delivery = Some(1_740_852_000_000);
        let status = sub.status();
        assert_eq!(status["active"], json!(true));
        assert_eq!(status["lastError"], json!("boom"));
        assert_eq!(status["lastDeliveryAt"], json!(rfc3339(1_740_852_000_000)));
        assert_eq!(status["failedSince"], json!(rfc3339(1_740_852_000_000)));

        let mut sub = record();
        assert!(sub.status().get("failedSince").is_none());
        assert_eq!(sub.status()["lastDeliveryAt"], Value::Null);
        sub.suspended = true;
        assert_eq!(sub.status()["active"], json!(false));
        sub.suspended = false;
        sub.phase = Phase::Registering;
        assert_eq!(sub.status()["active"], json!(false));
    }

    #[test]
    fn record_close_clears_the_queue_and_original_strips_the_alias_prefix() {
        let mut sub = record();
        sub.queue.push_back(Message::new(json!({"type": "gap"})));
        sub.busy_until = 123;
        sub.close();
        assert!(matches!(sub.phase, Phase::Closing));
        assert!(sub.queue.is_empty());
        assert_eq!(sub.busy_until, 0);

        assert_eq!(sub.original(), "issue");
        sub.name = "a__b__c".into();
        assert_eq!(sub.original(), "b__c");
        sub.name = "plain".into();
        assert_eq!(sub.original(), "");
    }

    #[test]
    fn record_accept_binds_the_source_id_and_schedules_refresh() {
        // No refresh hint: renewal falls back to the expiry.
        let mut sub = record();
        sub.expires = now() + 3_600_000;
        sub.accept(&granted("source-1", Value::Null)).unwrap();
        assert_eq!(sub.source_id.as_deref(), Some("source-1"));
        assert_eq!(sub.renew, sub.expires);

        // A refresh time at or after expiry is clamped to the expiry.
        let mut sub = record();
        sub.expires = now() + 3_600_000;
        sub.accept(&granted("source-1", json!(rfc3339(sub.expires + 60_000))))
            .unwrap();
        assert_eq!(sub.renew, sub.expires);

        // A refresh time in between renews part-way there, never immediately
        // and never past the expiry.
        let mut sub = record();
        let before = now();
        sub.expires = before + 3_600_000;
        sub.accept(&granted("source-1", json!(rfc3339(before + 1_800_000))))
            .unwrap();
        assert!(sub.renew > before + 250, "renew={}", sub.renew);
        assert!(sub.renew < sub.expires, "renew={}", sub.renew);
    }

    #[test]
    fn record_accept_rejects_malformed_grants() {
        let mut sub = record();
        sub.expires = now() + 3_600_000;
        assert!(sub.accept(&granted("", Value::Null)).is_err());
        assert!(
            sub.accept(&granted(&"x".repeat(1025), Value::Null))
                .is_err()
        );
        assert!(
            sub.accept(&granted("source-1", json!("not-a-date")))
                .is_err()
        );
        assert!(sub.accept(&granted("source-1", json!(42))).is_err());
        assert!(
            sub.accept(&granted("source-1", json!(rfc3339(now() - 60_000))))
                .is_err()
        );

        // A grant for a different source than the one already bound is refused.
        let mut sub = record();
        sub.expires = now() + 3_600_000;
        sub.source_id = Some("source-1".into());
        assert!(sub.accept(&granted("source-2", Value::Null)).is_err());
        assert_eq!(sub.source_id.as_deref(), Some("source-1"));
    }

    #[test]
    fn message_new_stamps_type_specific_ids_and_starts_unattempted() {
        let before = now();
        let msg = Message::new(json!({"type": "verification", "challenge": "x"}));
        assert!(msg.id.starts_with("msg_verification_"), "{}", msg.id);
        assert_eq!(msg.attempts, 0);
        assert!(msg.due >= before && msg.due <= now());
        assert!(
            Message::new(json!({"type": "gap"}))
                .id
                .starts_with("msg_gap_")
        );
        let other = Message::new(json!({"type": "occurrence"}));
        assert!(other.id.starts_with("msg_"));
        assert!(!other.id.starts_with("msg_occurrence_"));
    }

    #[test]
    fn hash_ignores_object_key_order_and_date_falls_back_at_epoch() {
        assert_eq!(
            hash(json!({"b": 1, "a": {"y": 2, "x": 3}})),
            hash(json!({"a": {"x": 3, "y": 2}, "b": 1}))
        );
        assert_ne!(hash(json!({"a": 1})), hash(json!({"a": 2})));
        assert_eq!(date(0), "1970-01-01T00:00:00+00:00");
        assert_eq!(date(i64::MAX), date(0));
    }

    #[test]
    fn error_helpers_carry_the_documented_codes_and_reasons() {
        assert_eq!(not_found().code, ErrorCode(-32023));
        assert_eq!(not_found().data.unwrap()["kind"], json!("subscription"));
        assert_eq!(callback("challenge_failed").code, ErrorCode(-32027));
        assert_eq!(
            callback("challenge_failed").data.unwrap()["reason"],
            json!("challenge_failed")
        );
        assert!(busy().message.contains("changed"));
    }
}
