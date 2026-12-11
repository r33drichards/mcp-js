use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use deno_core::{JsRuntime, OpState, op2};
use deno_error::JsErrorBox;
use futures::stream::{SplitSink, SplitStream};
use futures::{SinkExt, StreamExt};
use serde::Serialize;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

use super::fetch::{HeaderRule, apply_header_rules, b64_decode, b64_encode};
use super::hooks::{HookChain, PreOutcome};
use super::opa::PolicyChain;


#[derive(Clone)]
pub struct WebSocketConfig {
    pub hooks: Arc<HookChain>,
    pub header_rules: Vec<HeaderRule>,
}

impl WebSocketConfig {
    pub fn new_with_hooks(hooks: Arc<HookChain>) -> Self {
        Self {
            hooks,
            header_rules: Vec::new(),
        }
    }

    pub fn new_with_chain(chain: Arc<PolicyChain>) -> Self {
        Self::new_with_hooks(Arc::new(HookChain::from_policy("websocket", chain)))
    }

    pub fn with_header_rules(mut self, rules: Vec<HeaderRule>) -> Self {
        self.header_rules = rules;
        self
    }
}

impl std::fmt::Debug for WebSocketConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebSocketConfig")
            .field("header_rules", &format!("<{} rule(s)>", self.header_rules.len()))
            .finish_non_exhaustive()
    }
}


type WsSink = Arc<tokio::sync::Mutex<SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, Message>>>;
type WsSource = Arc<tokio::sync::Mutex<SplitStream<WebSocketStream<MaybeTlsStream<TcpStream>>>>>;

#[derive(Clone)]
struct WsHandle {
    sink: WsSink,
    source: WsSource,
    cancel: tokio_util::sync::CancellationToken,
}

#[derive(Default)]
struct WsConnections {
    next_id: u32,
    conns: HashMap<u32, WsHandle>,
}

fn take_handle(state: &Rc<RefCell<OpState>>, rid: u32) -> Result<WsHandle, JsErrorBox> {
    let state = state.borrow();
    let conns = state
        .try_borrow::<WsConnections>()
        .ok_or_else(|| JsErrorBox::generic("websocket: no open connections"))?;
    conns
        .conns
        .get(&rid)
        .cloned()
        .ok_or_else(|| JsErrorBox::generic(format!("websocket: unknown connection id {rid}")))
}


#[derive(Serialize)]
struct WsPolicyInput {
    operation: &'static str,
    url: String,
    protocols: Vec<String>,
    headers: HashMap<String, String>,
    url_parsed: WsUrlParsed,
}

#[derive(Serialize)]
struct WsUrlParsed {
    scheme: String,
    host: String,
    port: Option<u16>,
    path: String,
    query: String,
}


const CONNECT_TIMEOUT_SECS: u64 = 30;

#[op2]
#[string]
async fn op_ws_connect(
    state: Rc<RefCell<OpState>>,
    #[string] url: String,
    #[string] protocols_json: String,
) -> Result<String, JsErrorBox> {
    let (hooks, header_rules) = {
        let state = state.borrow();
        let config = state.try_borrow::<WebSocketConfig>().ok_or_else(|| {
            JsErrorBox::generic("websocket: internal error — no websocket config available")
        })?;
        (config.hooks.clone(), config.header_rules.clone())
    };

    let protocols: Vec<String> = serde_json::from_str(&protocols_json)
        .map_err(|e| JsErrorBox::generic(format!("websocket: invalid protocols JSON: {e}")))?;

    let (ws, accepted_protocol) = tokio::spawn(async move {
        do_ws_connect(url, protocols, hooks, header_rules).await
    })
    .await
    .map_err(|e| JsErrorBox::generic(format!("websocket task join error: {e}")))?
    .map_err(JsErrorBox::generic)?;

    let (sink, source) = ws.split();
    let rid = {
        let mut state = state.borrow_mut();
        if state.try_borrow::<WsConnections>().is_none() {
            state.put(WsConnections::default());
        }
        let conns = state.borrow_mut::<WsConnections>();
        let rid = conns.next_id;
        conns.next_id += 1;
        conns.conns.insert(
            rid,
            WsHandle {
                sink: Arc::new(tokio::sync::Mutex::new(sink)),
                source: Arc::new(tokio::sync::Mutex::new(source)),
                cancel: tokio_util::sync::CancellationToken::new(),
            },
        );
        rid
    };

    Ok(serde_json::json!({ "rid": rid, "protocol": accepted_protocol }).to_string())
}

async fn do_ws_connect(
    url_str: String,
    protocols: Vec<String>,
    hooks: Arc<HookChain>,
    header_rules: Vec<HeaderRule>,
) -> Result<(WebSocketStream<MaybeTlsStream<TcpStream>>, String), String> {
    let parsed_url = url::Url::parse(&url_str)
        .map_err(|e| format!("websocket: invalid URL '{url_str}': {e}"))?;
    if parsed_url.scheme() != "ws" && parsed_url.scheme() != "wss" {
        return Err(format!(
            "websocket: unsupported scheme '{}' (expected ws or wss)",
            parsed_url.scheme()
        ));
    }
    let url_host = parsed_url.host_str().unwrap_or("").to_string();

    let mut headers: HashMap<String, String> = HashMap::new();
    apply_header_rules(
        &header_rules,
        parsed_url.scheme(),
        &url_host,
        parsed_url.port(),
        "GET",
        &mut headers,
    )
        .await
        .map_err(|e| format!("websocket: credential injection failed for host '{url_host}': {e}"))?;

    let policy_input = WsPolicyInput {
        operation: "connect",
        url: url_str.clone(),
        protocols: protocols.clone(),
        headers: headers.clone(),
        url_parsed: WsUrlParsed {
            scheme: parsed_url.scheme().to_string(),
            host: url_host,
            port: parsed_url.port(),
            path: parsed_url.path().to_string(),
            query: parsed_url.query().unwrap_or("").to_string(),
        },
    };
    let input_value = serde_json::to_value(&policy_input)
        .map_err(|e| format!("websocket: failed to serialize policy input: {e}"))?;
    if hooks.has_stack() {
        hooks.run_stack_gate(input_value, |_| Ok(())).await?;
    } else if let PreOutcome::Deny(deny) = hooks.run_pre(input_value).await? {
        return Err(format!(
            "websocket {deny}: connect to {url_str} is not allowed"
        ));
    }

    let mut request = url_str
        .as_str()
        .into_client_request()
        .map_err(|e| format!("websocket: invalid URL '{url_str}': {e}"))?;
    if !protocols.is_empty() {
        request.headers_mut().insert(
            "Sec-WebSocket-Protocol",
            protocols
                .join(", ")
                .parse()
                .map_err(|e| format!("websocket: invalid protocol list: {e}"))?,
        );
    }
    for (name, value) in &headers {
        let name: tokio_tungstenite::tungstenite::http::HeaderName = name
            .parse()
            .map_err(|e| format!("websocket: invalid injected header name '{name}': {e}"))?;
        let value = value
            .parse()
            .map_err(|e| format!("websocket: invalid injected header value for '{name}': {e}"))?;
        request.headers_mut().insert(name, value);
    }

    let (ws, response) = tokio::time::timeout(
        std::time::Duration::from_secs(CONNECT_TIMEOUT_SECS),
        connect_async(request),
    )
    .await
    .map_err(|_| format!("websocket: connect to {url_str} timed out"))?
    .map_err(|e| format!("websocket: connect to {url_str} failed: {e}"))?;

    let accepted_protocol = response
        .headers()
        .get("sec-websocket-protocol")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    Ok((ws, accepted_protocol))
}

#[op2]
async fn op_ws_send(
    state: Rc<RefCell<OpState>>,
    #[smi] rid: u32,
    #[string] kind: String,
    #[string] data: String,
) -> Result<(), JsErrorBox> {
    let WsHandle { sink, .. } = take_handle(&state, rid)?;
    let message = match kind.as_str() {
        "text" => Message::Text(data.into()),
        "binary" => Message::Binary(b64_decode(&data).map_err(JsErrorBox::generic)?.into()),
        other => {
            return Err(JsErrorBox::generic(format!(
                "websocket: unknown frame kind '{other}'"
            )));
        }
    };
    tokio::spawn(async move { sink.lock().await.send(message).await })
        .await
        .map_err(|e| JsErrorBox::generic(format!("websocket task join error: {e}")))?
        .map_err(|e| JsErrorBox::generic(format!("websocket: send failed: {e}")))
}

#[op2]
#[string]
async fn op_ws_recv(state: Rc<RefCell<OpState>>, #[smi] rid: u32) -> Result<String, JsErrorBox> {
    let WsHandle { source, cancel, .. } = take_handle(&state, rid)?;
    let event = tokio::spawn(async move {
        let mut source = source.lock().await;
        loop {
            let next = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return serde_json::json!({
                        "kind": "close", "code": 1006, "reason": "", "wasClean": false,
                    });
                }
                next = source.next() => next,
            };
            match next {
                Some(Ok(Message::Text(text))) => {
                    return serde_json::json!({"kind": "text", "data": text.as_str()});
                }
                Some(Ok(Message::Binary(bytes))) => {
                    return serde_json::json!({"kind": "binary", "data": b64_encode(&bytes)});
                }
                Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => continue,
                Some(Ok(Message::Close(frame))) => {
                    let (code, reason) = match frame {
                        Some(CloseFrame { code, reason }) => (u16::from(code), reason.to_string()),
                        None => (1005, String::new()),
                    };
                    return serde_json::json!({
                        "kind": "close", "code": code, "reason": reason, "wasClean": true,
                    });
                }
                Some(Ok(Message::Frame(_))) => continue,
                Some(Err(e)) => {
                    return serde_json::json!({"kind": "error", "message": e.to_string()});
                }
                None => {
                    return serde_json::json!({
                        "kind": "close", "code": 1006, "reason": "", "wasClean": false,
                    });
                }
            }
        }
    })
    .await
    .map_err(|e| JsErrorBox::generic(format!("websocket task join error: {e}")))?;

    Ok(event.to_string())
}

#[op2]
async fn op_ws_close(
    state: Rc<RefCell<OpState>>,
    #[smi] rid: u32,
    #[smi] code: u32,
    #[string] reason: String,
) -> Result<(), JsErrorBox> {
    let WsHandle { sink, .. } = take_handle(&state, rid)?;
    let frame = if code == 0 {
        None
    } else {
        Some(CloseFrame {
            code: CloseCode::from(code as u16),
            reason: reason.into(),
        })
    };
    tokio::spawn(async move { sink.lock().await.send(Message::Close(frame)).await })
        .await
        .map_err(|e| JsErrorBox::generic(format!("websocket task join error: {e}")))?
        .or(Ok(()))
}

#[op2(fast)]
fn op_ws_drop(state: &mut OpState, #[smi] rid: u32) {
    if let Some(conns) = state.try_borrow_mut::<WsConnections>() {
        if let Some(handle) = conns.conns.remove(&rid) {
            handle.cancel.cancel();
        }
    }
}


deno_core::extension!(
    websocket_ext,
    ops = [op_ws_connect, op_ws_send, op_ws_recv, op_ws_close, op_ws_drop],
);

pub fn create_extension() -> deno_core::Extension {
    websocket_ext::init()
}


const WEBSOCKET_JS: &str = include_str!("web_compat/websocket.js");

pub fn inject_websocket(runtime: &mut JsRuntime) -> Result<(), String> {
    runtime
        .execute_script("<websocket-setup>", WEBSOCKET_JS.to_string())
        .map_err(|e| format!("Failed to install WebSocket: {e}"))?;
    Ok(())
}

pub fn inject_websocket_snapshot(
    runtime: &mut deno_core::JsRuntimeForSnapshot,
) -> Result<(), String> {
    runtime
        .execute_script("<websocket-setup>", WEBSOCKET_JS.to_string())
        .map_err(|e| format!("Failed to install WebSocket: {e}"))?;
    Ok(())
}
