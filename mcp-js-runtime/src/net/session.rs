//! One lazy Streamable HTTP session per configured source and invocation.
//! The host owns negotiation, credentials, request IDs and session headers.
use std::cell::OnceCell;
use std::time::{Duration, Instant};

use rmcp::model::{
    CustomNotification, CustomRequest, ErrorCode, ErrorData, Implementation,
    InitializeRequestParams, InitializeResult, JsonRpcMessage, ProtocolVersion, RequestId,
};
use serde_json::{Value, json};
use url::Url;

use super::{MAX_UPLOAD, Network, http_client::Response};

type Message = JsonRpcMessage<CustomRequest, Value, CustomNotification>;
const INVALID: &str = "Invalid downstream MCP response";
const SESSION_ID: &str = "mcp-session-id";

pub(super) fn internal(message: impl Into<std::borrow::Cow<'static, str>>) -> ErrorData {
    ErrorData::internal_error(message, None)
}

pub(super) trait Transport {
    fn list(&mut self, params: Value) -> Result<Value, ErrorData>;
    fn call(&mut self, name: &str, arguments: Value) -> Result<Value, ErrorData>;
}

pub(super) struct Session {
    endpoint: Endpoint,
    ready: OnceCell<Result<Endpoint, ErrorData>>,
    next_id: i64,
}

#[derive(Clone)]
struct Endpoint {
    network: Network,
    url: Url,
    headers: Vec<(String, String)>,
}

impl Session {
    pub(super) fn new(network: Network, url: Url, mut headers: Vec<(String, String)>) -> Self {
        headers.push((
            "accept".into(),
            "application/json, text/event-stream".into(),
        ));
        headers.push(("content-type".into(), "application/json".into()));
        Self {
            endpoint: Endpoint {
                network,
                url,
                headers,
            },
            ready: OnceCell::new(),
            next_id: 2, // initialize uses 1
        }
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, ErrorData> {
        // Cache failures too. A lost response must never cause an implicit
        // reconnect or a replay of a potentially side-effecting tool call.
        let peer = self
            .ready
            .get_or_init(|| self.endpoint.initialize())
            .as_ref()
            .map_err(Clone::clone)?;
        let id = self.next_id;
        self.next_id += 1;
        let response = peer
            .post(json!({
                "jsonrpc": "2.0", "id": id, "method": method, "params": params
            }))
            .map_err(internal)?;
        result(&response, id)
    }
}

impl Transport for Session {
    fn list(&mut self, params: Value) -> Result<Value, ErrorData> {
        self.request("tools/list", params)
    }

    fn call(&mut self, name: &str, arguments: Value) -> Result<Value, ErrorData> {
        self.request("tools/call", json!({"name":name, "arguments":arguments}))
    }
}

impl Endpoint {
    fn initialize(&self) -> Result<Self, ErrorData> {
        let version = ProtocolVersion::LATEST_WITH_INITIALIZE;
        let params = InitializeRequestParams::new(
            Default::default(),
            Implementation::new(env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION")),
        )
        .with_protocol_version(version.clone());
        let response = self
            .post(json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": params
            }))
            .map_err(internal)?;
        let info: InitializeResult =
            serde_json::from_value(result(&response, 1)?).map_err(|_| internal(INVALID))?;
        if !ProtocolVersion::known_up_to(&version).contains(&info.protocol_version) {
            return Err(internal("Unsupported downstream MCP protocol version"));
        }
        let mut peer = self.clone();
        peer.headers.push((
            "mcp-protocol-version".into(),
            info.protocol_version.to_string(),
        ));
        if let Some(id) = header(&response, SESSION_ID).map_err(internal)? {
            if id.is_empty() || id.len() > 1024 || !id.bytes().all(|b| b.is_ascii_graphic()) {
                return Err(internal("Invalid downstream MCP session ID"));
            }
            peer.headers.push((SESSION_ID.into(), id.into()));
        }
        if info.capabilities.tools.is_none() {
            return Err(internal("Downstream MCP server does not advertise tools"));
        }
        let ack = peer
            .post(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .map_err(internal)?;
        if !ack.body.is_empty() {
            return Err(internal(
                "Expected an empty downstream MCP notification acknowledgement",
            ));
        }
        Ok(peer)
    }

    fn post(&self, message: Value) -> Result<Response, String> {
        let body = serde_json::to_vec(&message).map_err(|_| "Invalid MCP request")?;
        if body.len() > MAX_UPLOAD {
            return Err("MCP request exceeds 256 KiB".into());
        }
        let response = self
            .network
            .send(&self.url, "POST", &self.headers, &body)
            .map_err(|error| match error.as_str() {
                "Network request limit exceeded" | "HTTP response exceeds 1 MiB" => error,
                _ => "Downstream MCP transport failed. Outcome unknown. Request was not retried."
                    .into(),
            })?;
        if !(200..300).contains(&response.status) {
            return Err(format!("Downstream MCP HTTP {}", response.status));
        }
        Ok(response)
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        // Best effort within the same network budget and deadline. A peer
        // may decline DELETE, and cleanup cannot change a completed result.
        if self.headers.iter().any(|(name, _)| name == SESSION_ID) {
            let deadline = Instant::now() + Duration::from_millis(250);
            let _ = self
                .network
                .send_before(&self.url, "DELETE", &self.headers, &[], deadline);
        }
    }
}

fn header<'a>(response: &'a Response, name: &str) -> Result<Option<&'a str>, String> {
    let mut values = response
        .headers
        .iter()
        .filter(|(k, _)| k.eq_ignore_ascii_case(name));
    let value = values.next().map(|(_, v)| v.as_str());
    match values.next() {
        None => Ok(value),
        Some(_) => Err(INVALID.into()),
    }
}

fn result(response: &Response, id: i64) -> Result<Value, ErrorData> {
    let mime = header(response, "content-type")
        .map_err(internal)?
        .ok_or_else(|| internal(INVALID))?
        .split(';')
        .next()
        .unwrap_or_default()
        .trim();
    let decoder: &dyn Decoder = match mime.to_ascii_lowercase().as_str() {
        "application/json" => &Json,
        "text/event-stream" => &EventStream,
        _ => return Err(internal("Unsupported downstream MCP content type")),
    };
    let message = decoder.decode(&response.body).map_err(internal)?;
    match message.into_result() {
        Some((Ok(result), Some(RequestId::Number(n)))) if n == id && result.is_object() => {
            Ok(result)
        }
        Some((Err(error), Some(RequestId::Number(n)))) if n == id => {
            // Never expose arbitrary upstream diagnostics or error.data.
            match error.code {
                ErrorCode::RESOURCE_NOT_FOUND => {
                    Err(ErrorData::invalid_params("MCP tool unavailable", None))
                }
                code => Err(ErrorData::new(code, "MCP source rejected request", None)),
            }
        }
        _ => Err(internal(INVALID)),
    }
}

trait Decoder {
    fn decode(&self, body: &[u8]) -> Result<Message, String>;
}

struct Json;

impl Decoder for Json {
    fn decode(&self, body: &[u8]) -> Result<Message, String> {
        serde_json::from_slice(body).map_err(|_| INVALID.into())
    }
}

// A finite POST reply can contain keepalives, notifications and one
// response. Never open a long-lived GET stream or resume a disconnected POST.
struct EventStream;

impl Decoder for EventStream {
    fn decode(&self, body: &[u8]) -> Result<Message, String> {
        let stream = std::str::from_utf8(body)
            .map_err(|_| INVALID)?
            .trim_start_matches('\u{feff}')
            .replace("\r\n", "\n")
            .replace('\r', "\n");
        let mut reply = None;
        for event in stream.split("\n\n") {
            let data = event
                .lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .map(|s| s.strip_prefix(' ').unwrap_or(s))
                .collect::<Vec<_>>()
                .join("\n");
            if data.trim().is_empty() {
                continue;
            }
            match Json.decode(data.as_bytes())? {
                Message::Notification(_) => continue,
                Message::Request(_) => return Err("Downstream MCP callbacks unsupported".into()),
                message if reply.is_none() => reply = Some(message),
                _ => return Err(INVALID.into()),
            }
        }
        reply.ok_or_else(|| INVALID.into())
    }
}
