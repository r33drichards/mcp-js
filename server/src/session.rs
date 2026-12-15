use crate::service_io::ServiceIo;
use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, RwLock};
use tokio::time::Instant;

const JWKS_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const JWKS_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const JWKS_REFRESH_INTERVAL: Duration = Duration::from_secs(30);
const MAX_JWKS_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_JWKS_KEYS: usize = 100;

type JwksKeys = HashMap<String, DecodingKey>;

#[async_trait::async_trait]
trait JwksKeyLoader: Send + Sync {
    async fn load_keys(&self) -> Result<JwksKeys, String>;
}

struct ReqwestJwksKeyLoader {
    jwks_url: reqwest::Url,
    io: ServiceIo,
    client: reqwest::Client,
}

/// JWT signature algorithm selected by the operator for JWKS authentication.
/// The token header cannot select a different algorithm at verification time.
#[derive(Clone, Copy, Debug, Eq, PartialEq, clap::ValueEnum)]
pub enum JwtAlgorithm {
    #[value(name = "HS256")]
    Hs256,
    #[value(name = "HS384")]
    Hs384,
    #[value(name = "HS512")]
    Hs512,
    #[value(name = "ES256")]
    Es256,
    #[value(name = "ES384")]
    Es384,
    #[value(name = "RS256")]
    Rs256,
    #[value(name = "RS384")]
    Rs384,
    #[value(name = "RS512")]
    Rs512,
    #[value(name = "PS256")]
    Ps256,
    #[value(name = "PS384")]
    Ps384,
    #[value(name = "PS512")]
    Ps512,
    #[value(name = "EdDSA")]
    EdDsa,
}

impl JwtAlgorithm {
    fn jsonwebtoken(self) -> Algorithm {
        match self {
            Self::Hs256 => Algorithm::HS256,
            Self::Hs384 => Algorithm::HS384,
            Self::Hs512 => Algorithm::HS512,
            Self::Es256 => Algorithm::ES256,
            Self::Es384 => Algorithm::ES384,
            Self::Rs256 => Algorithm::RS256,
            Self::Rs384 => Algorithm::RS384,
            Self::Rs512 => Algorithm::RS512,
            Self::Ps256 => Algorithm::PS256,
            Self::Ps384 => Algorithm::PS384,
            Self::Ps512 => Algorithm::PS512,
            Self::EdDsa => Algorithm::EdDSA,
        }
    }
}

const JWT_CLOCK_SKEW_SECS: u64 = 60;

/// Cached JWKS key store that fetches public keys from a JWKS endpoint.
pub struct JwksKeyStore {
    key_loader: Arc<dyn JwksKeyLoader>,
    keys: RwLock<JwksKeys>,
    last_refresh_attempt: Mutex<Instant>,
}

#[derive(Clone, Copy)]
enum JwksTransportPolicy {
    HttpsOnly,
    AllowLoopbackHttp,
}

impl JwksKeyStore {
    /// Create a new key store from an HTTPS endpoint and perform an initial fetch.
    pub async fn new(jwks_url: String) -> Result<Self, String> {
        Self::with_service(jwks_url, false, ServiceIo::default()).await
    }

    /// Create a key store for local development, permitting HTTP only when the
    /// endpoint host is a literal loopback IP address.
    pub async fn new_for_loopback_development(jwks_url: String) -> Result<Self, String> {
        Self::with_service(jwks_url, true, ServiceIo::default()).await
    }

    /// Every issuer request, including key rotation, uses this local authority.
    pub async fn with_service(
        jwks_url: String,
        allow_loopback_http: bool,
        io: ServiceIo,
    ) -> Result<Self, String> {
        let transport_policy = if allow_loopback_http {
            JwksTransportPolicy::AllowLoopbackHttp
        } else {
            JwksTransportPolicy::HttpsOnly
        };
        let jwks_url = validate_jwks_url(&jwks_url, transport_policy)?;
        let mut client_builder = reqwest::Client::builder()
            // A validated URL must not redirect to an unvalidated transport or host.
            .redirect(reqwest::redirect::Policy::none());
        if jwks_url.scheme() == "http" {
            // A proxy could otherwise carry a loopback URL over plaintext to another host.
            client_builder = client_builder.no_proxy();
        }
        let client = client_builder
            .connect_timeout(JWKS_CONNECT_TIMEOUT)
            .timeout(JWKS_REQUEST_TIMEOUT)
            .build()
            .map_err(|e| format!("JWKS client setup failed: {e}"))?;
        Self::new_with_loader(Arc::new(ReqwestJwksKeyLoader { jwks_url, client, io })).await
    }

    async fn new_with_loader(key_loader: Arc<dyn JwksKeyLoader>) -> Result<Self, String> {
        let keys = key_loader.load_keys().await?;
        Ok(Self {
            key_loader,
            keys: RwLock::new(keys),
            last_refresh_attempt: Mutex::new(Instant::now()),
        })
    }

    async fn fetch_keys_inner(
        client: &reqwest::Client,
        url: &reqwest::Url,
    ) -> Result<JwksKeys, String> {
        let mut resp = client
            .get(url.clone())
            .send()
            .await
            .map_err(|e| format!("JWKS fetch failed: {}", e))?;
        if !resp.status().is_success() {
            return Err(format!(
                "JWKS endpoint returned non-success status {}",
                resp.status()
            ));
        }

        if let Some(content_length) = resp.content_length() {
            if content_length > MAX_JWKS_RESPONSE_BYTES as u64 {
                return Err(format!(
                    "JWKS response exceeds {} byte limit",
                    MAX_JWKS_RESPONSE_BYTES
                ));
            }
        }

        let mut body = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| format!("JWKS body read failed: {}", e))?
        {
            let Some(response_len) = body.len().checked_add(chunk.len()) else {
                return Err("JWKS response size overflow".to_string());
            };
            if response_len > MAX_JWKS_RESPONSE_BYTES {
                return Err(format!(
                    "JWKS response exceeds {} byte limit",
                    MAX_JWKS_RESPONSE_BYTES
                ));
            }
            body.extend_from_slice(&chunk);
        }

        let jwks: JwkSet = serde_json::from_slice(&body)
            .map_err(|e| format!("JWKS parse failed: {}", e))?;
        if jwks.keys.len() > MAX_JWKS_KEYS {
            return Err(format!(
                "JWKS endpoint returned more than {} keys",
                MAX_JWKS_KEYS
            ));
        }

        let mut map = HashMap::new();
        for jwk in &jwks.keys {
            if let Some(ref kid) = jwk.common.key_id {
                match DecodingKey::from_jwk(jwk) {
                    Ok(dk) => { map.insert(kid.clone(), dk); }
                    Err(e) => {
                        tracing::warn!(kid, "Skipping JWK: {}", e);
                    }
                }
            }
        }
        if map.is_empty() {
            return Err("JWKS endpoint returned no usable keys".to_string());
        }
        tracing::info!("Loaded {} key(s) from JWKS endpoint", map.len());
        Ok(map)
    }

    /// Get a cached key by kid, or refresh from the JWKS endpoint on cache miss.
    async fn get_key(&self, kid: &str) -> Option<DecodingKey> {
        {
            let cache = self.keys.read().await;
            if let Some(dk) = cache.get(kid) {
                return Some(dk.clone());
            }
        }

        // Hold this lock through the fetch so concurrent misses share one
        // refresh. Recheck the cache after waiting in case that refresh loaded
        // the requested key.
        let mut last_refresh_attempt = self.last_refresh_attempt.lock().await;
        {
            let cache = self.keys.read().await;
            if let Some(dk) = cache.get(kid) {
                return Some(dk.clone());
            }
        }

        // This global cooldown is also a bounded negative cache: repeated and
        // rotating unknown kids cannot grow attacker-controlled cache state or
        // trigger another outbound request until the interval expires.
        if last_refresh_attempt.elapsed() < JWKS_REFRESH_INTERVAL {
            tracing::debug!("Unknown kid during JWKS refresh cooldown");
            return None;
        }
        *last_refresh_attempt = Instant::now();

        tracing::info!("Unknown kid after cooldown, refreshing JWKS keys");
        match self.key_loader.load_keys().await {
            Ok(new_keys) => {
                let result = new_keys.get(kid).cloned();
                *self.keys.write().await = new_keys;
                result
            }
            Err(e) => {
                tracing::error!("JWKS refresh failed: {}", e);
                None
            }
        }
    }
}

#[async_trait::async_trait]
impl JwksKeyLoader for ReqwestJwksKeyLoader {
    async fn load_keys(&self) -> Result<JwksKeys, String> {
        self.io.check("identity.jwks", serde_json::json!({
            "origin": self.jwks_url.origin().ascii_serialization(),
        }))?;
        JwksKeyStore::fetch_keys_inner(&self.client, &self.jwks_url).await
    }
}

fn validate_jwks_url(
    value: &str,
    transport_policy: JwksTransportPolicy,
) -> Result<reqwest::Url, String> {
    let url = reqwest::Url::parse(value).map_err(|e| format!("Invalid JWKS URL: {e}"))?;
    if url.scheme() == "https" {
        return Ok(url);
    }

    let is_literal_loopback = match url.host() {
        Some(url::Host::Ipv4(addr)) => addr.is_loopback(),
        Some(url::Host::Ipv6(addr)) => addr.is_loopback(),
        _ => false,
    };
    if url.scheme() == "http"
        && matches!(transport_policy, JwksTransportPolicy::AllowLoopbackHttp)
        && is_literal_loopback
    {
        return Ok(url);
    }

    Err(
        "JWKS URL must use HTTPS; plain HTTP requires the explicit loopback-development option and a literal loopback IP address"
            .to_string(),
    )
}

/// The only principal admitted by a configured verifier. Keeping the issuer
/// and subject together prevents callers from accidentally treating a bare,
/// IdP-local subject as a globally unique identity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuthenticatedPrincipal {
    issuer: Arc<str>,
    subject: Arc<str>,
}

impl AuthenticatedPrincipal {
    pub fn issuer(&self) -> &str {
        &self.issuer
    }

    pub fn subject(&self) -> &str {
        &self.subject
    }
}

/// Verifies JWTs against a JWKS endpoint and an operator-configured trust
/// domain. Authenticated mode admits exactly one issuer/subject owner; session
/// IDs select that owner's state and are not themselves authorization tokens.
pub struct SessionVerifier {
    key_store: Arc<JwksKeyStore>,
    expected_audience: String,
    principal: AuthenticatedPrincipal,
    algorithm: Algorithm,
}

impl SessionVerifier {
    pub fn new(
        key_store: Arc<JwksKeyStore>,
        expected_issuer: String,
        expected_audience: String,
        expected_subject: String,
        algorithm: JwtAlgorithm,
    ) -> Self {
        let principal = AuthenticatedPrincipal {
            issuer: Arc::from(expected_issuer.as_str()),
            subject: Arc::from(expected_subject.as_str()),
        };
        Self {
            key_store,
            expected_audience,
            principal,
            algorithm: algorithm.jsonwebtoken(),
        }
    }

    /// Verify a JWT signature and its trust-domain and ownership claims. The
    /// returned type proves that the request belongs to the configured owner.
    pub async fn verify(&self, token: &str) -> Option<AuthenticatedPrincipal> {
        let header = decode_header(token).ok()?;
        let kid = header.kid.as_deref()?;
        if header.alg != self.algorithm {
            return None;
        }
        let dk = self.key_store.get_key(kid).await?;

        let mut validation = Validation::new(self.algorithm);
        validation.set_issuer(&[self.principal.issuer()]);
        validation.set_audience(&[self.expected_audience.as_str()]);
        validation.required_spec_claims.insert("exp".to_string());
        validation.required_spec_claims.insert("iss".to_string());
        validation.required_spec_claims.insert("aud".to_string());
        validation.required_spec_claims.insert("sub".to_string());
        validation.validate_exp = true;
        validation.validate_aud = true;
        validation.validate_nbf = true;
        validation.leeway = JWT_CLOCK_SKEW_SECS;

        let Ok(token_data) = decode::<serde_json::Value>(token, &dk, &validation) else {
            return None;
        };
        if token_data.claims.get("sub").and_then(serde_json::Value::as_str)
            != Some(self.principal.subject())
        {
            return None;
        }
        let Some(issued_at) = token_data.claims.get("iat").and_then(serde_json::Value::as_u64)
        else {
            return None;
        };
        let Some(now) = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|duration| duration.as_secs())
        else {
            return None;
        };

        (issued_at <= now.saturating_add(JWT_CLOCK_SKEW_SECS)).then(|| self.principal.clone())
    }
}

// ── HTTP bearer-token enforcement ────────────────────────────────────────

#[derive(Clone)]
struct BearerAuthState {
    verifier: Arc<SessionVerifier>,
    allowed_origins: Arc<[String]>,
}

/// Extract the session JWT from an incoming request. `Authorization: Bearer
/// <jwt>` takes precedence; otherwise the raw `agent-session` header is used
/// (matching the MCP header-capture precedence).
pub fn extract_session_token(headers: &axum::http::HeaderMap) -> Option<String> {
    if let Some(bearer) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        return Some(bearer.to_string());
    }
    headers
        .get("agent-session")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

fn valid_cors_origin(origin: &str) -> bool {
    if origin == "null" {
        return true;
    }
    url::Url::parse(origin).is_ok_and(|origin| {
        origin.host_str().is_some()
            && origin.username().is_empty()
            && origin.password().is_none()
            && matches!(origin.path(), "" | "/")
            && origin.query().is_none()
            && origin.fragment().is_none()
    })
}

/// Build a terminal response only for a well-formed CORS preflight. Returning
/// the response here, rather than forwarding the request, keeps unauthenticated
/// `OPTIONS` requests out of application handlers that use it as a real method.
fn cors_preflight_response(
    request: &axum::extract::Request,
    allowed_origins: &[String],
) -> Option<axum::response::Response> {
    use axum::http::{HeaderName, Method, StatusCode, header};
    use axum::response::IntoResponse;

    if request.method() != Method::OPTIONS {
        return None;
    }
    let origin = request.headers().get(header::ORIGIN)?;
    let origin_text = origin.to_str().ok()?;
    if !valid_cors_origin(origin_text) {
        return None;
    }
    let requested_method = request
        .headers()
        .get(header::ACCESS_CONTROL_REQUEST_METHOD)?;
    requested_method.to_str().ok()?.parse::<Method>().ok()?;
    let requested_headers = request
        .headers()
        .get(header::ACCESS_CONTROL_REQUEST_HEADERS);
    if requested_headers.is_some_and(|value| {
        value.to_str().map_or(true, |value| {
            value.split(',').any(|name| {
                let name = name.trim();
                name.is_empty() || HeaderName::from_bytes(name.as_bytes()).is_err()
            })
        })
    }) {
        return None;
    }

    if !allowed_origins.is_empty()
        && !allowed_origins
            .iter()
            .any(|allowed| allowed == origin_text)
    {
        return Some(StatusCode::FORBIDDEN.into_response());
    }

    let mut response = StatusCode::NO_CONTENT.into_response();
    let headers = response.headers_mut();
    headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin.clone());
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        requested_method.clone(),
    );
    if let Some(requested_headers) = requested_headers {
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            requested_headers.clone(),
        );
    }
    headers.insert(
        header::VARY,
        axum::http::HeaderValue::from_static(
            "origin, access-control-request-method, access-control-request-headers",
        ),
    );
    Some(response)
}

async fn enforce_bearer_auth_inner(
    verifier: &SessionVerifier,
    allowed_origins: &[String],
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;

    if let Some(response) = cors_preflight_response(&request, allowed_origins) {
        return response;
    }

    let principal = match extract_session_token(request.headers()) {
        Some(token) => verifier.verify(&token).await,
        None => None,
    };

    if let Some(principal) = principal {
        request.extensions_mut().insert(principal);
        next.run(request).await
    } else {
        tracing::warn!(
            method = %request.method(),
            "rejecting request without a valid JWT (JWKS enforcement enabled)"
        );
        (
            axum::http::StatusCode::UNAUTHORIZED,
            [(axum::http::header::WWW_AUTHENTICATE, "Bearer")],
            axum::Json(serde_json::json!({
                "error": "unauthorized",
                "message": "a valid Bearer token is required",
            })),
        )
            .into_response()
    }
}

/// Axum middleware that rejects any request lacking a JWKS-verified bearer
/// token with `401 Unauthorized`. Installed only when a [`SessionVerifier`]
/// exists (i.e. `--jwks-url` / `JWKS_URL` is configured), so servers with no
/// JWKS configured are unaffected. A valid CORS preflight receives a terminal
/// response here; every request forwarded to an application handler, including
/// an application-level `OPTIONS`, must authenticate.
pub async fn enforce_bearer_auth(
    axum::extract::State(verifier): axum::extract::State<Arc<SessionVerifier>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    enforce_bearer_auth_inner(&verifier, &[], request, next).await
}

async fn enforce_bearer_auth_with_origins(
    axum::extract::State(state): axum::extract::State<BearerAuthState>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    enforce_bearer_auth_inner(&state.verifier, &state.allowed_origins, request, next).await
}

/// Wrap `router` with [`enforce_bearer_auth`] when a verifier is present.
pub fn apply_auth_enforcement(
    router: axum::Router,
    verifier: &Option<Arc<SessionVerifier>>,
) -> axum::Router {
    apply_auth_enforcement_with_origins(router, verifier, &[])
}

/// Apply bearer authentication and terminate valid preflights according to the
/// transport's configured Origin allowlist. This is how `--jwks-url` turns from
/// audit logging into hard enforcement without routing preflight requests.
pub fn apply_auth_enforcement_with_origins(
    router: axum::Router,
    verifier: &Option<Arc<SessionVerifier>>,
    allowed_origins: &[String],
) -> axum::Router {
    match verifier {
        Some(verifier) => router.layer(axum::middleware::from_fn_with_state(
            BearerAuthState {
                verifier: verifier.clone(),
                allowed_origins: Arc::from(allowed_origins.to_vec()),
            },
            enforce_bearer_auth_with_origins,
        )),
        None => router,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        JWKS_REFRESH_INTERVAL, JwksKeyLoader, JwksKeyStore, JwksKeys,
        cors_preflight_response, extract_session_token, validate_jwks_url, JwksTransportPolicy,
    };
    use axum::http::{Method, Request, StatusCode, header};
    use futures::poll;
    use jsonwebtoken::DecodingKey;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex as StdMutex};
    use std::task::Poll;
    use std::time::Duration;
    use tokio::sync::oneshot;

    type KeyDelivery = oneshot::Receiver<Result<JwksKeys, String>>;

    #[derive(Clone, Default)]
    struct CountingGatedKeyLoader {
        count: Arc<AtomicUsize>,
        deliveries: Arc<StdMutex<VecDeque<KeyDelivery>>>,
    }

    impl CountingGatedKeyLoader {
        fn enqueue(&self) -> oneshot::Sender<Result<JwksKeys, String>> {
            let (sender, receiver) = oneshot::channel();
            self.deliveries.lock().unwrap().push_back(receiver);
            sender
        }

        fn count(&self) -> usize {
            self.count.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl JwksKeyLoader for CountingGatedKeyLoader {
        async fn load_keys(&self) -> Result<JwksKeys, String> {
            self.count.fetch_add(1, Ordering::SeqCst);
            let delivery = self
                .deliveries
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected extra JWKS key load");
            delivery.await.expect("JWKS key delivery dropped")
        }
    }

    fn signing_keys(kids: &[&str]) -> JwksKeys {
        kids.iter()
            .map(|kid| ((*kid).to_string(), DecodingKey::from_secret(kid.as_bytes())))
            .collect()
    }

    async fn store_with_key_a(loader: &CountingGatedKeyLoader) -> Arc<JwksKeyStore> {
        let initial = loader.enqueue();
        assert!(initial.send(Ok(signing_keys(&["A"]))).is_ok());
        let store = JwksKeyStore::new_with_loader(Arc::new(loader.clone()))
            .await
            .expect("initial JWKS key load");
        assert_eq!(loader.count(), 1);
        Arc::new(store)
    }

    fn header_map(pairs: &[(&str, &str)]) -> axum::http::HeaderMap {
        let mut map = axum::http::HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                axum::http::HeaderValue::from_str(value).unwrap(),
            );
        }
        map
    }

    #[test]
    fn extract_session_token_reads_bearer() {
        let headers = header_map(&[("authorization", "Bearer abc.def.ghi")]);
        assert_eq!(extract_session_token(&headers).as_deref(), Some("abc.def.ghi"));
    }

    #[test]
    fn extract_session_token_falls_back_to_agent_session() {
        let headers = header_map(&[("agent-session", "raw.jwt.token")]);
        assert_eq!(extract_session_token(&headers).as_deref(), Some("raw.jwt.token"));
    }

    #[test]
    fn extract_session_token_prefers_bearer_over_agent_session() {
        let headers = header_map(&[
            ("authorization", "Bearer from-bearer"),
            ("agent-session", "from-agent-session"),
        ]);
        assert_eq!(extract_session_token(&headers).as_deref(), Some("from-bearer"));
    }

    #[test]
    fn extract_session_token_none_when_absent_or_empty() {
        assert_eq!(extract_session_token(&header_map(&[])), None);
        // A bare "Bearer" with no token is not a token.
        assert_eq!(extract_session_token(&header_map(&[("authorization", "Bearer ")])), None);
        // A non-bearer Authorization scheme is ignored (no agent-session fallback present).
        assert_eq!(extract_session_token(&header_map(&[("authorization", "Basic xyz")])), None);
    }

    fn request(method: Method, headers: &[(&str, &str)]) -> Request<axum::body::Body> {
        let mut request = Request::builder().method(method).uri("/functions/v1/example");
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        request.body(axum::body::Body::empty()).unwrap()
    }

    #[test]
    fn valid_preflight_is_answered_without_routing() {
        let request = request(
            Method::OPTIONS,
            &[
                ("origin", "https://client.example"),
                ("access-control-request-method", "POST"),
                ("access-control-request-headers", "authorization, content-type"),
            ],
        );
        let response = cors_preflight_response(
            &request,
            &["https://client.example".to_string()],
        )
        .expect("valid preflight must be handled before routing");
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "https://client.example"
        );
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_METHODS],
            "POST"
        );
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_HEADERS],
            "authorization, content-type"
        );
    }

    #[test]
    fn disallowed_preflight_origin_is_rejected_without_routing() {
        let request = request(
            Method::OPTIONS,
            &[
                ("origin", "https://attacker.example"),
                ("access-control-request-method", "POST"),
            ],
        );
        let response = cors_preflight_response(
            &request,
            &["https://client.example".to_string()],
        )
        .expect("a disallowed preflight must be rejected before routing");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
    }

    #[test]
    fn application_and_malformed_options_continue_to_authentication() {
        for request in [
            request(Method::OPTIONS, &[]),
            request(Method::OPTIONS, &[("origin", "https://client.example")]),
            request(
                Method::OPTIONS,
                &[
                    ("origin", "not an origin"),
                    ("access-control-request-method", "POST"),
                ],
            ),
            request(
                Method::OPTIONS,
                &[
                    ("origin", "https://client.example"),
                    ("access-control-request-method", "not a method"),
                ],
            ),
        ] {
            assert!(cors_preflight_response(&request, &[]).is_none());
        }
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn jwks_refresh_replay_coalesces_signing_key_rotation() {
        let loader = CountingGatedKeyLoader::default();
        let store = store_with_key_a(&loader).await;

        tokio::time::advance(Duration::from_millis(29_999)).await;
        let before_cooldown = store.get_key("B");
        tokio::pin!(before_cooldown);
        assert!(
            matches!(poll!(before_cooldown.as_mut()), Poll::Ready(None)),
            "unknown key lookup before the cooldown should finish immediately"
        );
        assert_eq!(loader.count(), 1);

        tokio::time::advance(Duration::from_millis(1)).await;
        let rotation = loader.enqueue();
        let first = store.get_key("B");
        let second = store.get_key("B");
        tokio::pin!(first, second);
        assert!(
            matches!(poll!(first.as_mut()), Poll::Pending),
            "first rotation lookup should await the controlled delivery"
        );
        assert!(
            matches!(poll!(second.as_mut()), Poll::Pending),
            "second rotation lookup should await the in-flight refresh"
        );
        assert_eq!(loader.count(), 2);

        let cached = store.get_key("A");
        tokio::pin!(cached);
        assert!(
            matches!(poll!(cached.as_mut()), Poll::Ready(Some(_))),
            "cached key A should remain available during refresh"
        );

        assert!(rotation.send(Ok(signing_keys(&["A", "B"]))).is_ok());
        assert!(
            matches!(poll!(first.as_mut()), Poll::Ready(Some(_))),
            "first rotation lookup should receive key B"
        );
        assert!(
            matches!(poll!(second.as_mut()), Poll::Ready(Some(_))),
            "coalesced rotation lookup should receive cached key B"
        );
        assert_eq!(loader.count(), 2);
    }

    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn jwks_refresh_replay_retries_from_failed_attempt_start() {
        let loader = CountingGatedKeyLoader::default();
        let store = store_with_key_a(&loader).await;

        tokio::time::advance(JWKS_REFRESH_INTERVAL).await;
        let failure = loader.enqueue();
        let failed_lookup = store.get_key("B");
        tokio::pin!(failed_lookup);
        assert!(
            matches!(poll!(failed_lookup.as_mut()), Poll::Pending),
            "rotation lookup should await the controlled failure"
        );
        assert_eq!(loader.count(), 2);

        let cached_during_failure = store.get_key("A");
        tokio::pin!(cached_during_failure);
        assert!(
            matches!(poll!(cached_during_failure.as_mut()), Poll::Ready(Some(_))),
            "cached key A should remain available while the provider is pending"
        );
        assert_eq!(loader.count(), 2);

        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(failure.send(Err("controlled provider failure".to_string())).is_ok());
        assert!(
            matches!(poll!(failed_lookup.as_mut()), Poll::Ready(None)),
            "failed refresh should return no rotated key"
        );

        let cached_after_failure = store.get_key("A");
        tokio::pin!(cached_after_failure);
        assert!(
            matches!(poll!(cached_after_failure.as_mut()), Poll::Ready(Some(_))),
            "cached key A should survive a provider failure"
        );
        assert_eq!(loader.count(), 2);

        tokio::time::advance(Duration::from_millis(27_999)).await;
        let suppressed = store.get_key("B");
        tokio::pin!(suppressed);
        assert!(
            matches!(poll!(suppressed.as_mut()), Poll::Ready(None)),
            "failed refresh should retain its cooldown through 59.999 seconds"
        );
        assert_eq!(loader.count(), 2);

        tokio::time::advance(Duration::from_millis(1)).await;
        let retry_delivery = loader.enqueue();
        let retry = store.get_key("B");
        tokio::pin!(retry);
        assert!(
            matches!(poll!(retry.as_mut()), Poll::Pending),
            "retry at 60 seconds should await the controlled delivery"
        );
        assert_eq!(loader.count(), 3);
        assert!(retry_delivery.send(Ok(signing_keys(&["A", "B"]))).is_ok());
        assert!(
            matches!(poll!(retry.as_mut()), Poll::Ready(Some(_))),
            "successful retry should return rotated key B"
        );
        assert_eq!(loader.count(), 3);
    }

    #[test]
    fn jwks_url_requires_https_by_default() {
        assert!(
            validate_jwks_url(
                "https://idp.example.com/.well-known/jwks.json",
                JwksTransportPolicy::HttpsOnly,
            )
            .is_ok()
        );
        for url in [
            "http://idp.example.com/jwks.json",
            "http://127.0.0.1:8080/jwks.json",
            "ftp://idp.example.com/jwks.json",
        ] {
            assert!(
                validate_jwks_url(url, JwksTransportPolicy::HttpsOnly).is_err(),
                "strict JWKS policy must reject {url}"
            );
        }
    }

    #[test]
    fn jwks_url_loopback_development_policy_is_narrow() {
        for url in [
            "http://127.0.0.1:8080/jwks.json",
            "http://127.255.255.254/jwks.json",
            "http://[::1]:8080/jwks.json",
        ] {
            assert!(
                validate_jwks_url(url, JwksTransportPolicy::AllowLoopbackHttp).is_ok(),
                "loopback development policy should allow {url}"
            );
        }
        for url in [
            "http://idp.example.com/jwks.json",
            "http://localhost:8080/jwks.json",
            "http://10.0.0.1/jwks.json",
            "http://[::ffff:127.0.0.1]/jwks.json",
        ] {
            assert!(
                validate_jwks_url(url, JwksTransportPolicy::AllowLoopbackHttp).is_err(),
                "loopback development policy must reject {url}"
            );
        }
    }
}


#[cfg(test)]
#[tokio::test]
async fn unapproved_key_request_never_reaches_issuer() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/keys?private=redacted", listener.local_addr().unwrap());
    let Err(error) = JwksKeyStore::new_for_loopback_development(url).await else {
        panic!("unapproved issuer request succeeded")
    };
    assert!(error.contains("denied"), "{error}");
    assert!(!error.contains("private"));
    assert!(tokio::time::timeout(Duration::from_millis(50), listener.accept()).await.is_err());
}
