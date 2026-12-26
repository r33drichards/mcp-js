//! One lazy Streamable HTTP session per configured source and invocation.
//! The host owns negotiation, credentials, request IDs and session headers.
//! A source credential is either a static bearer token or an OAuth
//! client-credentials grant against a configured issuer (for example a
//! Keycloak realm). OAuth access tokens are fetched by the host, cached
//! for this invocation only, and never exposed to guest code, policy
//! inputs, errors or logs.
use std::cell::{Cell, OnceCell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use base64::{Engine, engine::general_purpose::STANDARD};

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
    fn list(&self, params: Value) -> Result<Value, ErrorData>;
    fn call(&self, name: &str, arguments: Value) -> Result<Value, ErrorData>;
}

pub(super) struct Session {
    endpoint: Endpoint,
    ready: OnceCell<Result<Endpoint, ErrorData>>,
    next_id: Cell<i64>,
}

/// Host-owned downstream credential. The secret material stays in this
/// type; only the resulting Authorization header leaves it.
pub(super) enum Credential {
    Bearer(String),
    OAuth(Rc<OAuth>),
}

enum TokenEndpoint {
    Discover {
        issuer: Url,
        resolved: OnceCell<Result<Url, String>>,
    },
    Fixed(Url),
}

pub(super) struct OAuth {
    endpoint: TokenEndpoint,
    client_id: String,
    client_secret: String,
    scope: Option<String>,
    resource: Option<String>,
    cached: RefCell<Option<(String, Instant)>>,
}

const OAUTH_FAILED: &str = "Downstream MCP OAuth token request failed";

impl OAuth {
    pub(super) fn new(
        issuer: Url,
        client_id: String,
        client_secret: String,
        scope: Option<String>,
        resource: Option<String>,
    ) -> Self {
        Self {
            endpoint: TokenEndpoint::Discover {
                issuer,
                resolved: OnceCell::new(),
            },
            client_id,
            client_secret,
            scope,
            resource,
            cached: RefCell::new(None),
        }
    }

    pub(super) fn at_endpoint(
        endpoint: Url,
        id: String,
        secret: String,
        scope: Option<String>,
    ) -> Self {
        Self {
            endpoint: TokenEndpoint::Fixed(endpoint),
            client_id: id,
            client_secret: secret,
            scope,
            resource: None,
            cached: RefCell::new(None),
        }
    }

    fn discover(issuer_url: &Url, network: &Network) -> Result<Url, String> {
        let mut url = issuer_url.clone();
        url.path_segments_mut()
            .map_err(|_| OAUTH_FAILED.to_owned())?
            .extend([".well-known", "openid-configuration"]);
        let response = network
            .send(
                &url,
                "GET",
                &[("accept".into(), "application/json".into())],
                &[],
            )
            .map_err(|_| OAUTH_FAILED.to_owned())?;
        if response.status != 200 {
            return Err(OAUTH_FAILED.into());
        }
        let doc: Value =
            serde_json::from_slice(&response.body).map_err(|_| OAUTH_FAILED.to_owned())?;
        let issuer = doc["issuer"].as_str().ok_or(OAUTH_FAILED)?;
        if issuer.trim_end_matches('/') != issuer_url.as_str().trim_end_matches('/') {
            return Err(OAUTH_FAILED.into());
        }
        let endpoint = Url::parse(doc["token_endpoint"].as_str().ok_or(OAUTH_FAILED)?)
            .map_err(|_| OAUTH_FAILED.to_owned())?;
        if !super::web_url(&endpoint)
            || endpoint.fragment().is_some()
            || !secure_or_loopback(&endpoint)
        {
            return Err(OAUTH_FAILED.into());
        }
        Ok(endpoint)
    }

    fn fetch(&self, network: &Network) -> Result<String, String> {
        let endpoint = match &self.endpoint {
            TokenEndpoint::Fixed(url) => url,
            TokenEndpoint::Discover { issuer, resolved } => resolved
                .get_or_init(|| Self::discover(issuer, network))
                .as_ref()
                .map_err(Clone::clone)?,
        };
        let mut form = url::form_urlencoded::Serializer::new(String::new());
        let mut headers = vec![
            ("accept".into(), "application/json".into()),
            (
                "content-type".into(),
                "application/x-www-form-urlencoded".into(),
            ),
        ];
        if matches!(self.endpoint, TokenEndpoint::Discover { .. }) {
            form.append_pair("grant_type", "client_credentials");
            if let Some(scope) = &self.scope {
                form.append_pair("scope", scope);
            }
            if let Some(resource) = &self.resource {
                form.append_pair("resource", resource);
            }
            // RFC 6749 Appendix B: form-encode each half before Basic auth.
            let basic = STANDARD.encode(format!(
                "{}:{}",
                url::form_urlencoded::byte_serialize(self.client_id.as_bytes()).collect::<String>(),
                url::form_urlencoded::byte_serialize(self.client_secret.as_bytes())
                    .collect::<String>()
            ));
            headers.push(("authorization".into(), format!("Basic {basic}")));
        } else {
            form.extend_pairs(crate::fetch_headers::client_credentials_form(
                &self.client_id,
                &self.client_secret,
                self.scope.as_deref(),
            ));
        }
        let response = network
            .send(endpoint, "POST", &headers, form.finish().as_bytes())
            .map_err(|_| OAUTH_FAILED.to_owned())?;
        if response.status != 200 {
            return Err(OAUTH_FAILED.into());
        }
        let doc: Value =
            serde_json::from_slice(&response.body).map_err(|_| OAUTH_FAILED.to_owned())?;
        let token = doc["access_token"].as_str().ok_or(OAUTH_FAILED)?;
        if token.is_empty()
            || token.len() > 8192
            || !token.bytes().all(|b| b.is_ascii_graphic())
            || !doc["token_type"]
                .as_str()
                .is_some_and(|t| t.eq_ignore_ascii_case("bearer"))
        {
            return Err(OAUTH_FAILED.into());
        }
        let lifetime = doc["expires_in"].as_u64().unwrap_or(300).min(86_400);
        // Refresh ahead of expiry; very short-lived tokens are used once.
        let usable = lifetime.saturating_sub(30);
        *self.cached.borrow_mut() = (usable > 0).then(|| {
            (
                token.to_owned(),
                Instant::now() + Duration::from_secs(usable),
            )
        });
        Ok(token.to_owned())
    }

    pub(super) fn token(&self, network: &Network) -> Result<String, String> {
        if let Some((token, until)) = &*self.cached.borrow()
            && Instant::now() < *until
        {
            return Ok(token.clone());
        }
        self.fetch(network)
    }

    fn refresh(&self, network: &Network) -> Result<String, String> {
        *self.cached.borrow_mut() = None;
        self.fetch(network)
    }

    fn cached_token(&self) -> Option<String> {
        self.cached
            .borrow()
            .as_ref()
            .map(|(token, _)| token.clone())
    }
}

pub(super) fn secure_or_loopback(url: &Url) -> bool {
    url.scheme() == "https" || matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"))
}

impl Credential {
    fn authorization(&self, network: &Network) -> Result<String, String> {
        match self {
            Self::Bearer(token) => Ok(format!("Bearer {token}")),
            Self::OAuth(oauth) => Ok(format!("Bearer {}", oauth.token(network)?)),
        }
    }

    fn refresh_authorization(&self, network: &Network) -> Result<Option<String>, String> {
        match self {
            Self::Bearer(_) => Ok(None),
            Self::OAuth(oauth) => Ok(Some(format!("Bearer {}", oauth.refresh(network)?))),
        }
    }

    fn cached_authorization(&self) -> Option<String> {
        match self {
            Self::Bearer(token) => Some(format!("Bearer {token}")),
            Self::OAuth(oauth) => oauth.cached_token().map(|t| format!("Bearer {t}")),
        }
    }
}

#[derive(Clone)]
struct Endpoint {
    network: Network,
    url: Url,
    headers: Vec<(String, String)>,
    credential: Option<Rc<Credential>>,
}

impl Session {
    pub(super) fn new(network: Network, url: Url, credential: Option<Credential>) -> Self {
        let headers = vec![
            (
                "accept".into(),
                "application/json, text/event-stream".into(),
            ),
            ("content-type".into(), "application/json".into()),
        ];
        Self {
            endpoint: Endpoint {
                network,
                url,
                headers,
                credential: credential.map(Rc::new),
            },
            ready: OnceCell::new(),
            next_id: Cell::new(2), // initialize uses 1
        }
    }

    fn request(&self, method: &str, params: Value) -> Result<Value, ErrorData> {
        // Cache failures too. A lost response must never cause an implicit
        // reconnect or a replay of a potentially side-effecting tool call.
        let peer = self
            .ready
            .get_or_init(|| self.endpoint.initialize())
            .as_ref()
            .map_err(Clone::clone)?;
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        // A 401 may refresh an OAuth token and retry only requests that
        // cannot have dispatched side effects. tools/call is never replayed.
        let response = peer
            .post(
                json!({
                    "jsonrpc": "2.0", "id": id, "method": method, "params": params
                }),
                method != "tools/call",
            )
            .map_err(internal)?;
        result(&response, id)
    }
}

impl Transport for Session {
    fn list(&self, params: Value) -> Result<Value, ErrorData> {
        self.request("tools/list", params)
    }

    fn call(&self, name: &str, arguments: Value) -> Result<Value, ErrorData> {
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
            .post(
                json!({
                    "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": params
                }),
                true,
            )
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
            .post(
                json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
                true,
            )
            .map_err(internal)?;
        if !ack.body.is_empty() {
            return Err(internal(
                "Expected an empty downstream MCP notification acknowledgement",
            ));
        }
        Ok(peer)
    }

    fn headers(&self, authorization: Option<String>) -> Vec<(String, String)> {
        let mut headers = self.headers.clone();
        if let Some(value) = authorization {
            headers.push(("authorization".into(), value));
        }
        headers
    }

    fn send(&self, body: &[u8], authorization: Option<String>) -> Result<Response, String> {
        self.network
            .send(&self.url, "POST", &self.headers(authorization), body)
            .map_err(|error| match error.as_str() {
                "Network request limit exceeded" | "HTTP response exceeds 1 MiB" => error,
                _ => "Downstream MCP transport failed. Outcome unknown. Request was not retried."
                    .into(),
            })
    }

    fn post(&self, message: Value, retryable: bool) -> Result<Response, String> {
        let body = serde_json::to_vec(&message).map_err(|_| "Invalid MCP request")?;
        if body.len() > MAX_UPLOAD {
            return Err("MCP request exceeds 256 KiB".into());
        }
        let authorization = self
            .credential
            .as_ref()
            .map(|c| c.authorization(&self.network))
            .transpose()?;
        let mut response = self.send(&body, authorization)?;
        if response.status == 401
            && retryable
            && let Some(credential) = &self.credential
            && let Some(fresh) = credential.refresh_authorization(&self.network)?
        {
            response = self.send(&body, Some(fresh))?;
        }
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
            // Cleanup never fetches a fresh OAuth token.
            let authorization = self
                .credential
                .as_ref()
                .and_then(|c| c.cached_authorization());
            let _ = self.network.send_before(
                &self.url,
                "DELETE",
                &self.headers(authorization),
                &[],
                deadline,
            );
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
