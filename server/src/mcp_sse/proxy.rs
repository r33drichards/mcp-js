//! Opt-in legacy HTTP+SSE. The vendored SSE server gives its service no
//! authenticated GET context, so the adapter owns the endpoint and binds each
//! POST to the same live stream. The primary SDK runs the legacy handshake,
//! dispatch, cancellation and proxy policies; only 0.1.5 shapes leave here.

use crate::{
    engine::Engine,
    mcp::{McpService, StatelessMcpService},
    mcp_proxy::subscriptions::legacy::Watches,
    session::{AuthenticatedPrincipal, SessionVerifier},
};
use axum::{
    Router,
    body::to_bytes,
    extract::{Query, Request, State},
    http::{StatusCode, request::Parts},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event, KeepAlive},
    },
    routing::{get, post},
};
use futures::{StreamExt, stream};
use rmcp::{
    RoleServer, ServiceExt,
    model::*,
    transport::{StreamableHttpServerConfig, Transport},
};
use rmcp_legacy::model as legacy;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    convert::Infallible,
    io,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const MAX_CONNECTIONS: usize = 64;
const QUEUE: usize = 16;

type Sessions = Arc<Mutex<HashMap<String, Session>>>;
// Callback IDs are meaningful on a single live, authenticated SSE stream.
type Callbacks = Arc<Mutex<HashMap<RequestId, &'static str>>>;

#[derive(Clone)]
struct Endpoint {
    engine: Arc<Engine>,
    verifier: Arc<SessionVerifier>,
    sessions: Sessions,
    shutdown: CancellationToken,
}

#[derive(Clone)]
struct Session {
    owner: AuthenticatedPrincipal,
    input: mpsc::Sender<ClientJsonRpcMessage>,
    output: mpsc::Sender<Value>,
    watches: Watches,
    callbacks: Callbacks,
}

struct StreamGuard {
    sessions: Sessions,
    id: String,
    cancel: CancellationToken,
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.sessions.lock().unwrap().remove(&self.id);
        self.cancel.cancel();
    }
}

pub fn proxy_router(
    engine: Arc<Engine>,
    verifier: Arc<SessionVerifier>,
    shutdown: CancellationToken,
) -> Router {
    Router::new()
        .route("/sse", get(connect))
        .route("/message", post(message))
        .with_state(Endpoint {
            engine,
            verifier,
            sessions: Sessions::default(),
            shutdown,
        })
}

async fn connect(
    State(endpoint): State<Endpoint>,
    request: Request,
) -> Result<Response, StatusCode> {
    let owner = request
        .extensions()
        .get::<AuthenticatedPrincipal>()
        .cloned()
        .ok_or(StatusCode::UNAUTHORIZED)?;
    endpoint
        .engine
        .service_io()
        .check("runtime.entropy", json!({"purpose":"sseSession"}))
        .map_err(|_| StatusCode::FORBIDDEN)?;
    let id = uuid::Uuid::new_v4().to_string();
    let cancel = endpoint.shutdown.child_token();
    let (input, requests) = mpsc::channel(QUEUE);
    let (output, responses) = mpsc::channel(QUEUE);
    let watches = Watches::new(cancel.clone());
    let callbacks = Callbacks::default();
    {
        let mut sessions = endpoint.sessions.lock().unwrap();
        if sessions.len() >= MAX_CONNECTIONS || sessions.contains_key(&id) {
            return Err(StatusCode::TOO_MANY_REQUESTS);
        }
        sessions.insert(
            id.clone(),
            Session {
                owner,
                input,
                output: output.clone(),
                watches,
                callbacks: callbacks.clone(),
            },
        );
    }
    let wire = Wire {
        requests,
        callbacks,
        output,
        cancel: cancel.clone(),
        subscriptions: Watches::supported(&endpoint.engine),
    };
    let verifier = Some(endpoint.verifier);
    if endpoint.engine.session_capable() {
        tokio::spawn(serve(McpService::new(endpoint.engine, verifier), wire));
    } else {
        tokio::spawn(serve(
            StatelessMcpService::new(endpoint.engine, verifier),
            wire,
        ));
    }

    let first = Event::default()
        .event("endpoint")
        .data(format!("/message?sessionId={id}"));
    let guard = StreamGuard {
        sessions: endpoint.sessions,
        id,
        cancel: cancel.clone(),
    };
    let events = stream::unfold((responses, guard), |(mut rx, guard)| async move {
        let value: Value = rx.recv().await?;
        let event = Event::default().event("message").data(value.to_string());
        Some((Ok::<_, Infallible>(event), (rx, guard)))
    });
    let stream = stream::once(async move { Ok(first) })
        .chain(events)
        .take_until(cancel.cancelled_owned());
    Ok(Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(15)))
        .into_response())
}

async fn serve(service: impl rmcp::ServerHandler, wire: Wire) {
    let cancel = wire.cancel.clone();
    let _on_exit = cancel.clone().drop_guard();
    // Do not let an idle GET occupy a session slot without initializing.
    let handshake = service.serve_with_ct(wire, cancel);
    if let Ok(Ok(running)) = tokio::time::timeout(Duration::from_secs(30), handshake).await {
        let _ = running.waiting().await;
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Address {
    session_id: String,
}

async fn message(
    State(endpoint): State<Endpoint>,
    Query(address): Query<Address>,
    request: Request,
) -> Result<StatusCode, StatusCode> {
    let (parts, body) = request.into_parts();
    let owner = parts
        .extensions
        .get::<AuthenticatedPrincipal>()
        .ok_or(StatusCode::UNAUTHORIZED)?;
    let session = endpoint
        .sessions
        .lock()
        .unwrap()
        .get(&address.session_id)
        .filter(|s| &s.owner == owner)
        .cloned()
        .ok_or(StatusCode::NOT_FOUND)?;
    let limit = StreamableHttpServerConfig::default().max_request_body_bytes;
    let bytes = to_bytes(body, limit)
        .await
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| StatusCode::BAD_REQUEST)?;
    if value.get("method").is_none() {
        if bytes.len() > crate::mcp_proxy::MAX_REQUEST_BYTES {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        // Reserve capacity before claiming the outstanding callback. A full
        // transport queue must not consume an otherwise valid response.
        let slot = session.input.try_reserve().map_err(queue_status)?;
        let reply = callback_response(value, &session.callbacks)?;
        slot.send(reply);
        return Ok(StatusCode::ACCEPTED);
    }
    match request_message(value, parts, &session) {
        Ok(message) => session.input.try_send(message).map_err(queue_status)?,
        Err(error) if error.get("id").is_some() => {
            session.output.try_send(error).map_err(queue_status)?
        }
        Err(_) => return Err(StatusCode::BAD_REQUEST),
    }
    Ok(StatusCode::ACCEPTED)
}

fn queue_status<T>(error: mpsc::error::TrySendError<T>) -> StatusCode {
    match error {
        mpsc::error::TrySendError::Closed(_) => StatusCode::NOT_FOUND,
        mpsc::error::TrySendError::Full(_) => StatusCode::TOO_MANY_REQUESTS,
    }
}

fn rpc_error(id: &RequestId, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

#[allow(deprecated)]
fn callback_response(
    value: Value,
    pending: &Callbacks,
) -> Result<ClientJsonRpcMessage, StatusCode> {
    let bad = StatusCode::BAD_REQUEST;
    if value["jsonrpc"] != "2.0" || value.get("result").is_some() == value.get("error").is_some() {
        return Err(bad);
    }
    let message = serde_json::from_value::<ClientJsonRpcMessage>(value).map_err(|_| bad)?;
    let (id, kind) = match &message {
        ClientJsonRpcMessage::Response(response) => (
            &response.id,
            Some(match response.result {
                ClientResult::ListRootsResult(_) => "roots/list",
                ClientResult::CreateMessageResult(_) => "sampling/createMessage",
                _ => return Err(bad),
            }),
        ),
        ClientJsonRpcMessage::Error(error) => (error.id.as_ref().ok_or(bad)?, None),
        _ => return Err(bad),
    };
    let mut callbacks = pending.lock().unwrap();
    let expected = callbacks.get(id).ok_or(bad)?;
    if kind.is_some_and(|m| m != *expected) {
        return Err(bad);
    }
    callbacks.remove(id);
    Ok(message)
}

fn request_message(
    mut value: Value,
    parts: Parts,
    session: &Session,
) -> Result<ClientJsonRpcMessage, Value> {
    if value["jsonrpc"] != "2.0" {
        return Err(Value::Null);
    }
    let id = value
        .get("id")
        .map(|v| serde_json::from_value::<RequestId>(v.clone()))
        .transpose()
        .map_err(|_| Value::Null)?;
    let method = value["method"].as_str().ok_or(Value::Null)?;
    if let Some(id) = &id {
        if !matches!(
            method,
            "initialize"
                | "ping"
                | "tools/list"
                | "tools/call"
                | "resources/list"
                | "resources/templates/list"
                | "resources/read"
                | "logging/setLevel"
                | "resources/subscribe"
                | "resources/unsubscribe"
                | "prompts/list"
                | "prompts/get"
                | "completion/complete"
        ) {
            return Err(rpc_error(id, -32601, "Method not found"));
        }
        if ["task", "requestState", "inputResponses"]
            .iter()
            .any(|k| value["params"].get(k).is_some())
        {
            return Err(rpc_error(id, -32602, "Invalid legacy request"));
        }
        if method == "initialize" {
            let params = value["params"].as_object_mut().ok_or(Value::Null)?;
            if params.get("protocolVersion").is_none_or(|v| !v.is_string()) {
                return Err(rpc_error(id, -32602, "Missing protocol version"));
            }
            if params["protocolVersion"] != "2024-11-05" {
                params.insert("protocolVersion".into(), json!("2025-03-26"));
            }
            // This transport predates elicitation. Keep only the two
            // original callback capabilities, without context or tools.
            let mut caps = json!({});
            if let Some(host) = params.get("capabilities") {
                if host["roots"].is_object() {
                    caps["roots"] = json!({"listChanged":host["roots"]["listChanged"] == true});
                }
                if host["sampling"].is_object() {
                    caps["sampling"] = json!({});
                }
            }
            params.insert("capabilities".into(), caps);
        }
    } else if !matches!(
        method,
        "notifications/initialized"
            | "notifications/cancelled"
            | "notifications/roots/list_changed"
    ) {
        return Err(Value::Null);
    }
    // A caller must not override the handshake version on individual requests.
    if let Some(params) = value.get_mut("params").and_then(Value::as_object_mut)
        && let Some(meta) = params.remove("_meta")
        && let Some(token) = meta.get("progressToken")
    {
        params.insert("_meta".into(), json!({"progressToken":token}));
    }

    let mut message = serde_json::from_value::<ClientJsonRpcMessage>(value).map_err(|_| {
        id.as_ref().map_or(Value::Null, |id| {
            rpc_error(id, -32602, "Invalid parameters")
        })
    })?;
    if let ClientJsonRpcMessage::Request(req) = &mut message {
        // Keep the endpoint ID, bearer, cookies and all unrelated HTTP
        // extensions out of SDK contexts, application logs and child calls.
        let (mut trusted, _) = http::Request::post("/message")
            .body(())
            .unwrap()
            .into_parts();
        trusted.extensions.insert(session.owner.clone());
        for (name, value) in parts.headers.iter() {
            if name.as_str().starts_with("x-mcp-") {
                trusted.headers.append(name, value.clone());
            }
        }
        req.request.extensions_mut().insert(trusted);
        req.request.extensions_mut().insert(session.watches.clone());
    }
    Ok(message)
}

// Project each known successful result into the exact old SDK model. Avoid
// deserializing into the untagged result union: its EmptyResult fallback
// would silently turn unrepresentable content into a successful empty reply.
fn project<T: DeserializeOwned + Serialize>(value: impl Serialize) -> serde_json::Result<Value> {
    let old: T = serde_json::from_value(serde_json::to_value(value)?)?;
    serde_json::to_value(old)
}

// 0.1.5 has no resource-link block. Keep the already policy-checked,
// qualified URI as text, without implicitly reading or opening the link.
fn adapt_link(block: &mut ContentBlock) {
    if let ContentBlock::ResourceLink(link) = block {
        *block = ContentBlock::text(link.uri.clone());
    }
}

fn response(result: ServerResult, subscriptions: bool) -> Option<Value> {
    match result {
        ServerResult::InitializeResult(mut info) => {
            info.capabilities.experimental = None;
            if let Some(resources) = &mut info.capabilities.resources {
                resources.subscribe = subscriptions.then_some(true);
            }
            project::<legacy::InitializeResult>(info)
        }
        ServerResult::ListToolsResult(list) => project::<legacy::ListToolsResult>(list),
        ServerResult::CallToolResult(mut call) => {
            for block in &mut call.content {
                adapt_link(block);
            }
            if call.content.is_empty()
                && let Some(value) = &call.structured_content
            {
                call.content.push(ContentBlock::text(value.to_string()));
            }
            project::<legacy::CallToolResult>(call)
        }
        ServerResult::ListResourcesResult(list) => project::<legacy::ListResourcesResult>(list),
        ServerResult::ListResourceTemplatesResult(list) => {
            project::<legacy::ListResourceTemplatesResult>(list)
        }
        ServerResult::ReadResourceResult(read) => project::<legacy::ReadResourceResult>(read),
        ServerResult::ListPromptsResult(list) => project::<legacy::ListPromptsResult>(list),
        ServerResult::GetPromptResult(mut prompt) => {
            for message in &mut prompt.messages {
                adapt_link(&mut message.content);
            }
            let mut value = serde_json::to_value(prompt).ok()?;
            // Prompt resources had an extra embedded-resource wrapper in 0.1.5.
            for message in value["messages"].as_array_mut()? {
                let content = &mut message["content"];
                if content["type"] == "resource" {
                    content["resource"] = json!({"resource":content["resource"]});
                }
            }
            project::<legacy::GetPromptResult>(value)
        }
        ServerResult::CompleteResult(completion) => project::<legacy::CompleteResult>(completion),
        ServerResult::EmptyResult(_) => return Some(json!({})),
        _ => return None,
    }
    .ok()
}

struct Wire {
    callbacks: Callbacks,
    requests: mpsc::Receiver<ClientJsonRpcMessage>,
    output: mpsc::Sender<Value>,
    cancel: CancellationToken,
    subscriptions: bool,
}

impl Transport<RoleServer> for Wire {
    type Error = io::Error;

    #[allow(deprecated)]
    fn send(
        &mut self,
        message: ServerJsonRpcMessage,
    ) -> impl Future<Output = io::Result<()>> + Send + 'static {
        let callbacks = self.callbacks.clone();
        let output = self.output.clone();
        let cancel = self.cancel.clone();
        let subscriptions = self.subscriptions;
        async move {
            let value = match message {
                ServerJsonRpcMessage::Response(reply) => {
                    match response(reply.result, subscriptions) {
                        Some(result) => json!({"jsonrpc":"2.0","id":reply.id,"result":result}),
                        None => {
                            rpc_error(&reply.id, -32603, "Result unavailable on legacy transport")
                        }
                    }
                }
                ServerJsonRpcMessage::Error(error) => {
                    let Some(id) = &error.id else { return Ok(()) };
                    rpc_error(id, error.error.code.0, error.error.message.as_ref())
                }
                ServerJsonRpcMessage::Notification(note) => match note.notification {
                    ServerNotification::CancelledNotification(note) => {
                        let Some(id) = note.params.request_id else {
                            return Ok(());
                        };
                        if callbacks.lock().unwrap().remove(&id).is_none() {
                            return Ok(());
                        }
                        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":id}})
                    }
                    ServerNotification::ToolListChangedNotification(_) => {
                        json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"})
                    }
                    ServerNotification::ResourceListChangedNotification(_) => {
                        json!({"jsonrpc":"2.0","method":"notifications/resources/list_changed"})
                    }
                    ServerNotification::PromptListChangedNotification(_) => {
                        json!({"jsonrpc":"2.0","method":"notifications/prompts/list_changed"})
                    }
                    ServerNotification::LoggingMessageNotification(note) => {
                        json!({"jsonrpc":"2.0","method":"notifications/message","params":note.params})
                    }
                    ServerNotification::ResourceUpdatedNotification(update) => {
                        json!({"jsonrpc":"2.0","method":"notifications/resources/updated","params":{"uri":update.params.uri}})
                    }
                    ServerNotification::ProgressNotification(progress) => {
                        // The old wire format admits only unsigned integral progress.
                        let value = progress.params;
                        let int = |v: f64| ((v as u32) as f64 == v).then_some(v as u32);
                        let Some(done) = int(value.progress) else {
                            return Ok(());
                        };
                        let Ok(params) = project::<legacy::ProgressNotificationParam>(json!({
                            "progressToken":value.progress_token, "progress":done,
                            "total":value.total.and_then(int), "message":value.message
                        })) else {
                            return Ok(());
                        };
                        json!({"jsonrpc":"2.0","method":"notifications/progress","params":params})
                    }
                    _ => return Ok(()),
                },
                ServerJsonRpcMessage::Request(request) => {
                    let (method, params) = match request.request {
                        ServerRequest::ListRootsRequest(_) => ("roots/list", json!({})),
                        ServerRequest::CreateMessageRequest(r) => {
                            ("sampling/createMessage", json!(r.params))
                        }
                        _ => return Err(io::Error::other("Unsupported legacy callback")),
                    };
                    let mut pending = callbacks.lock().unwrap();
                    if pending.len() >= QUEUE || pending.contains_key(&request.id) {
                        return Err(io::Error::other("Legacy callback capacity reached"));
                    }
                    pending.insert(request.id.clone(), method);
                    json!({"jsonrpc":"2.0","method":method,"id":request.id,"params":params})
                }
            };
            output.try_send(value).map_err(|_| {
                cancel.cancel();
                io::Error::other("legacy SSE connection closed or full")
            })
        }
    }

    async fn receive(&mut self) -> Option<ClientJsonRpcMessage> {
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => None,
            item = self.requests.recv() => item,
        }
    }

    async fn close(&mut self) -> io::Result<()> {
        self.cancel.cancel();
        Ok(())
    }
}
