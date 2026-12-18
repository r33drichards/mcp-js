//! Secure browser OAuth runtime for downstream HTTP MCP servers.

use crate::service_io::ServiceIo;
use serde_json::json;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use reqwest::header::{LOCATION, WWW_AUTHENTICATE};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};

use rmcp::transport::auth::{
    AuthError, AuthorizationManager, AuthorizationMetadata, CredentialStore, OAuthClientConfig,
    StoredCredentials,
};

const OAUTH_BROWSER_TIMEOUT: Duration = Duration::from_secs(300);
const CALLBACK_READ_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_DISCOVERY_REDIRECTS: usize = 5;

/// An origin without a path, credentials, query, fragment or wildcard.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct OAuthOrigin(url::Origin);

impl TryFrom<String> for OAuthOrigin {
    type Error = String;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        // Reject paths before URL normalization can collapse them to "/".
        let invalid = "OAuth trusted_origins requires an exact origin";
        let (scheme, authority) = value.split_once("://").ok_or(invalid)?;
        let authority = authority.strip_suffix('/').unwrap_or(authority);
        if authority.is_empty()
            || authority.contains(['/', '\\', '@', '?', '#', '*'])
            || authority.ends_with(':')
            || value.chars().any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(invalid.into());
        }
        let url = url::Url::parse(&value).map_err(|_| invalid)?;
        validate_oauth_url(&url, "trusted origin")?;
        if !url.scheme().eq_ignore_ascii_case(scheme)
            || url.host_str().is_none_or(|host| host.contains('*'))
        {
            return Err(invalid.into());
        }
        Ok(Self(url.origin()))
    }
}

impl From<OAuthOrigin> for String {
    fn from(origin: OAuthOrigin) -> Self {
        origin.0.ascii_serialization()
    }
}

/// Only these advertised endpoint types support a separate origin.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum OAuthEndpoint {
    Authorization,
    Token,
    Registration,
}

/// One explicitly configured relationship for an upstream OAuth provider.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OAuthTrustedOrigin {
    pub authorization_server_origin: OAuthOrigin,
    pub endpoint: OAuthEndpoint,
    pub origin: OAuthOrigin,
}

impl OAuthTrustedOrigin {
    pub(super) fn validate_pin(&self, pin: &url::Url) -> Result<(), String> {
        if self.authorization_server_origin.0 != pin.origin() {
            return Err("OAuth trusted_origins must match the pinned authorization_server".into());
        }
        if self.endpoint == OAuthEndpoint::Token && self.origin.0 != pin.origin() {
            return Err("OAuth trusted_origins cannot override a pinned token origin".into());
        }
        Ok(())
    }
}

/// Per-document limit for upstream MCP browser OAuth, including reconnects.
pub const DEFAULT_OAUTH_MAX_RESPONSE_BYTES: usize = 1024 * 1024;

pub(crate) fn validate_response_limit(bytes: usize) -> Result<usize, String> {
    // Stay within the network body size supported by the native I/O reservation.
    let max = super::native_io::MAX_NETWORK_BODY_BYTES;
    if !(1..=max).contains(&bytes) {
        return Err(format!("oauth_max_response_bytes must be between 1 and {max} bytes"));
    }
    Ok(bytes)
}

/// Only an origin is exposed, never a URL query, OAuth state, code or secret.
fn check_endpoint(io: &ServiceIo, operation: &'static str, url: &url::Url) -> Result<(), String> {
    io.check(
        operation,
        json!({"origin":url.origin().ascii_serialization()}),
    )
}

pub(crate) async fn resolve_browser_oauth(
    io: &ServiceIo,
    server_name: &str,
    server_url: &str,
    scope: Option<&[String]>,
    client_id: Option<&str>,
    client_secret: Option<&str>,
    authorization_server: Option<&str>,
    trusted_origins: &[OAuthTrustedOrigin],
    redirect_port: Option<u16>,
    token_cache: Option<&str>,
) -> Result<String, String> {
    resolve_browser_oauth_with_opener(
        io,
        server_name,
        server_url,
        scope,
        client_id,
        client_secret,
        authorization_server,
        trusted_origins,
        redirect_port,
        token_cache,
        open_browser,
    )
    .await
}

async fn resolve_browser_oauth_with_opener<F>(
    io: &ServiceIo,
    server_name: &str,
    server_url: &str,
    scope: Option<&[String]>,
    client_id: Option<&str>,
    client_secret: Option<&str>,
    authorization_server: Option<&str>,
    trusted_origins: &[OAuthTrustedOrigin],
    redirect_port: Option<u16>,
    token_cache: Option<&str>,
    open: F,
) -> Result<String, String>
where
    F: FnOnce(&str) -> std::io::Result<()>,
{
    validate_oauth_endpoint(server_url, "protected resource URL")?;
    let pinned_authorization_server =
        parse_authorization_server_pin(authorization_server, client_secret.is_some())
            .map_err(|_| oauth_failure(server_name, "authorization server configuration"))?;
    let http_client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| oauth_failure(server_name, "HTTP client setup"))?;
    let discovered = match pinned_authorization_server.as_ref() {
        Some(expected) => discover_authorization_server(io, expected, &http_client)
            .await
            .map_err(|_| oauth_failure(server_name, "metadata discovery"))?
            .ok_or_else(|| oauth_failure(server_name, "metadata discovery"))?,
        None => discover_authorization(io, server_url, &http_client)
            .await
            .map_err(|_| oauth_failure(server_name, "metadata discovery"))?,
    };
    // All discovery paths converge here, before reading the cache or using
    // any endpoint. Reconnects resolve against the same upstream config.
    discovered
        .validate_metadata(trusted_origins)
        .map_err(|_| oauth_failure(server_name, "metadata validation"))?;
    if let Some(expected) = pinned_authorization_server.as_ref() {
        validate_pinned_authorization_metadata(expected, &discovered)
            .map_err(|_| oauth_failure(server_name, "metadata validation"))?;
    }
    let cache_path = match token_cache {
        Some(path) => PathBuf::from(path),
        None => default_token_cache_path(io, server_name)?,
    };
    let scopes = scope.unwrap_or_default();
    let scope_refs: Vec<&str> = scopes.iter().map(String::as_str).collect();
    let binding = CacheBinding::new(server_url, scope, client_id, client_secret, &discovered);
    let store = FileCredentialStore::new(io, cache_path, binding);

    let mut manager =
        AuthorizationManager::new_with_max_response_bytes(server_url, io.oauth_max_response_bytes())
            .await
            .map_err(|_| oauth_failure(server_name, "manager initialization"))?;
    manager.set_metadata(discovered.metadata.clone());
    manager.set_credential_store(store.clone());

    let cached_client = if let Some(client_id) = client_id {
        let registration = CachedClientRegistration {
            client_id: client_id.to_string(),
            client_secret: client_secret.map(str::to_string),
            token_endpoint_auth_method: select_static_auth_method(
                &discovered.metadata,
                client_secret.is_some(),
            )?,
            redirect_uri: "http://localhost".to_string(),
            scopes: scopes.to_vec(),
        };
        store.set_registration(registration.clone());
        Some(registration)
    } else {
        None
    };
    if let Some(token) =
        resolve_cached_token(&store, cached_client, &discovered.metadata, &http_client)
            .await
            .map_err(|_| oauth_failure(server_name, "cached token retrieval"))?
    {
        return Ok(token);
    }

    io.check(
        "identity.listen",
        json!({"port":redirect_port.unwrap_or(0)}),
    )?;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", redirect_port.unwrap_or(0)))
        .await
        .map_err(|_| oauth_failure(server_name, "callback listener setup"))?;
    let port = listener
        .local_addr()
        .map_err(|_| oauth_failure(server_name, "callback listener setup"))?
        .port();
    let redirect_uri = format!("http://localhost:{port}/callback");

    match client_id {
        Some(client_id) => {
            let registration = CachedClientRegistration {
                client_id: client_id.to_string(),
                client_secret: client_secret.map(str::to_string),
                token_endpoint_auth_method: select_static_auth_method(
                    &discovered.metadata,
                    client_secret.is_some(),
                )?,
                redirect_uri: redirect_uri.clone(),
                scopes: scopes.to_vec(),
            };
            configure_client_with_auth_method(&mut manager, &discovered.metadata, &registration)
                .map_err(|_| oauth_failure(server_name, "client configuration"))?;
            store.set_registration(registration);
        }
        None => {
            let registration = register_dynamic_client(
                io,
                &discovered.metadata,
                &http_client,
                "mcp-js",
                &redirect_uri,
                &scope_refs,
            )
            .await
            .map_err(|_| oauth_failure(server_name, "dynamic client registration"))?;
            configure_client_with_auth_method(&mut manager, &discovered.metadata, &registration)
                .map_err(|_| oauth_failure(server_name, "dynamic client configuration"))?;
            store.set_registration(registration);
        }
    }

    io.check("identity.nonce", json!({"purpose":"oauth_state"}))?;
    let authorization_url = manager
        .get_authorization_url(&scope_refs)
        .await
        .map_err(|_| oauth_failure(server_name, "authorization URL construction"))?;
    let expected_state = url::Url::parse(&authorization_url)
        .ok()
        .and_then(|url| {
            url.query_pairs()
                .find(|(key, _)| key == "state")
                .map(|(_, value)| value.into_owned())
        })
        .ok_or_else(|| oauth_failure(server_name, "authorization state generation"))?;

    let endpoint = url::Url::parse(&authorization_url)
        .map_err(|_| oauth_failure(server_name, "authorization URL"))?;
    check_endpoint(io, "identity.prompt", &endpoint)?;
    println!("[mcp-js] Authorize '{server_name}' by opening:\n  {authorization_url}");
    check_endpoint(io, "identity.launch", &endpoint)?;
    if open(&authorization_url).is_err() {
        tracing::warn!(server = %server_name, "Could not open browser; use the printed authorization URL");
    }

    let code = tokio::time::timeout(
        OAUTH_BROWSER_TIMEOUT,
        await_authorization_code(io, listener, &expected_state),
    )
    .await
    .map_err(|_| oauth_failure(server_name, "browser authorization timeout"))??;

    let token_endpoint = url::Url::parse(&discovered.metadata.token_endpoint)
        .map_err(|_| oauth_failure(server_name, "token endpoint"))?;
    check_endpoint(io, "identity.exchange", &token_endpoint)?;
    let _permit = super::native_io::NativeIoBudget::fallback()
        .reserve_operation("OAuth JSON")
        .await?;
    let token = manager
        .exchange_code_for_token(&code, &expected_state)
        .await
        .map_err(|_| oauth_failure(server_name, "authorization code exchange"))?;
    // Read the direct exchange result. The manager's convenience accessor
    // can initiate its own implicit refresh outside our refresh gate.
    serde_json::to_value(token)
        .ok()
        .and_then(|value| value["access_token"].as_str().map(str::to_owned))
        .ok_or_else(|| oauth_failure(server_name, "access token retrieval"))
}

#[derive(Clone)]
struct DiscoveredAuthorization {
    authorization_server: url::Url,
    metadata: AuthorizationMetadata,
}

#[derive(Deserialize)]
struct ResourceServerMetadata {
    #[serde(default)]
    authorization_server: Option<String>,
    #[serde(default)]
    authorization_servers: Vec<String>,
}

async fn discover_authorization(
    io: &ServiceIo,
    protected_resource: &str,
    client: &reqwest::Client,
) -> Result<DiscoveredAuthorization, String> {
    let base = url::Url::parse(protected_resource)
        .map_err(|_| "OAuth protected resource URL is invalid".to_string())?;
    let mut resource_metadata_url = None;

    let response = safe_get(io, client, base.clone(), "protected resource URL").await?;
    if response.status() == reqwest::StatusCode::UNAUTHORIZED {
        resource_metadata_url = response
            .headers()
            .get_all(WWW_AUTHENTICATE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .find_map(|header| extract_resource_metadata_url(header, &base));
    } else if response.status().is_success() {
        if let Ok(metadata) = bounded_json::<ResourceServerMetadata>(io, response).await {
            if let Some(found) = discover_from_resource_metadata(io, metadata, client).await? {
                return Ok(found);
            }
        }
    }

    if let Some(resource_metadata_url) = resource_metadata_url {
        validate_oauth_url(&resource_metadata_url, "protected-resource metadata URL")?;
        if let Some(metadata) = fetch_json::<ResourceServerMetadata>(
            io,
            client,
            resource_metadata_url,
            "protected-resource metadata URL",
        )
        .await?
        {
            if let Some(found) = discover_from_resource_metadata(io, metadata, client).await? {
                return Ok(found);
            }
        }
    }

    for path in well_known_paths(base.path(), "oauth-protected-resource") {
        let mut candidate = base.clone();
        candidate.set_query(None);
        candidate.set_fragment(None);
        candidate.set_path(&path);
        if let Some(metadata) = fetch_json::<ResourceServerMetadata>(
            io,
            client,
            candidate,
            "protected-resource metadata URL",
        )
        .await?
        {
            if let Some(found) = discover_from_resource_metadata(io, metadata, client).await? {
                return Ok(found);
            }
        }
    }

    discover_authorization_server(io, &base, client)
        .await?
        .ok_or_else(|| "OAuth authorization metadata was not found".to_string())
}

async fn discover_from_resource_metadata(
    io: &ServiceIo,
    metadata: ResourceServerMetadata,
    client: &reqwest::Client,
) -> Result<Option<DiscoveredAuthorization>, String> {
    let mut candidates = Vec::new();
    if let Some(candidate) = metadata.authorization_server {
        candidates.push(candidate);
    }
    candidates.extend(metadata.authorization_servers);
    for candidate in candidates {
        let url = url::Url::parse(&candidate)
            .map_err(|_| "OAuth authorization server URL is invalid".to_string())?;
        validate_oauth_url(&url, "authorization server URL")?;
        if let Some(found) = discover_authorization_server(io, &url, client).await? {
            return Ok(Some(found));
        }
    }
    Ok(None)
}

async fn discover_authorization_server(
    io: &ServiceIo,
    authorization_server: &url::Url,
    client: &reqwest::Client,
) -> Result<Option<DiscoveredAuthorization>, String> {
    validate_oauth_url(authorization_server, "authorization server URL")?;
    for candidate in authorization_discovery_urls(authorization_server) {
        if let Some(metadata) = fetch_json::<AuthorizationMetadata>(
            io,
            client,
            candidate,
            "authorization-server metadata URL",
        )
        .await?
        {
            return Ok(Some(DiscoveredAuthorization {
                authorization_server: authorization_server.clone(),
                metadata,
            }));
        }
    }
    Ok(None)
}

async fn resolve_cached_token(
    store: &FileCredentialStore,
    static_client: Option<CachedClientRegistration>,
    metadata: &AuthorizationMetadata,
    client: &reqwest::Client,
) -> Result<Option<String>, AuthError> {
    let Some(credentials) = store.load().await? else {
        return Ok(None);
    };
    let client_config = static_client.or_else(|| store.loaded_registration());
    let Some(client_config) = client_config else {
        return Ok(None);
    };
    let token = serde_json::to_value(&credentials)
        .map_err(|_| AuthError::InternalError("token cache serialization error".to_string()))?;
    let Some(access_token) = token
        .pointer("/token_response/access_token")
        .and_then(serde_json::Value::as_str)
    else {
        return Ok(None);
    };
    let expires_in = token
        .pointer("/token_response/expires_in")
        .and_then(serde_json::Value::as_u64);
    let expired = expires_in.is_some_and(|expires_in| {
        let received_at = credentials.token_received_at.unwrap_or(0);
        let elapsed = now_epoch_secs().saturating_sub(received_at);
        elapsed.saturating_add(30) >= expires_in
    });
    if !expired {
        return Ok(Some(access_token.to_string()));
    }
    let Some(refresh_token) = token
        .pointer("/token_response/refresh_token")
        .and_then(serde_json::Value::as_str)
    else {
        return Ok(None);
    };

    refresh_cached_token(
        store,
        &credentials,
        &client_config,
        metadata,
        client,
        refresh_token,
    )
    .await
}

async fn refresh_cached_token(
    store: &FileCredentialStore,
    credentials: &StoredCredentials,
    client_config: &CachedClientRegistration,
    metadata: &AuthorizationMetadata,
    client: &reqwest::Client,
    refresh_token: &str,
) -> Result<Option<String>, AuthError> {
    let url = url::Url::parse(&metadata.token_endpoint)
        .map_err(|_| AuthError::InternalError("invalid token endpoint".to_string()))?;
    validate_oauth_url(&url, "token endpoint").map_err(AuthError::InternalError)?;
    let mut form = vec![
        ("grant_type".to_string(), "refresh_token".to_string()),
        ("refresh_token".to_string(), refresh_token.to_string()),
    ];
    if !credentials.granted_scopes.is_empty() {
        form.push(("scope".to_string(), credentials.granted_scopes.join(" ")));
    }
    check_endpoint(&store.io, "identity.refresh", &url).map_err(AuthError::InternalError)?;
    let request = apply_client_auth(client.post(url), &mut form, client_config);
    let response = match request.form(&form).send().await {
        Ok(response) => response,
        Err(_) => return Ok(None),
    };
    if response.status().is_redirection() || !response.status().is_success() {
        return Ok(None);
    }
    let mut token_response = bounded_json::<serde_json::Value>(&store.io, response)
        .await
        .map_err(|_| AuthError::InternalError("invalid token response".to_string()))?;
    if token_response
        .get("refresh_token")
        .and_then(serde_json::Value::as_str)
        .is_none()
    {
        token_response["refresh_token"] = serde_json::json!(refresh_token);
    }
    let access_token = token_response
        .get("access_token")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| AuthError::InternalError("missing access token".to_string()))?
        .to_string();
    let stored: StoredCredentials = serde_json::from_value(serde_json::json!({
        "client_id": client_config.client_id,
        "token_response": token_response,
        "granted_scopes": credentials.granted_scopes,
        "token_received_at": now_epoch_secs(),
    }))
    .map_err(|_| AuthError::InternalError("invalid token response".to_string()))?;
    store.save(stored).await?;
    Ok(Some(access_token))
}

fn apply_client_auth(
    request: reqwest::RequestBuilder,
    form: &mut Vec<(String, String)>,
    client: &CachedClientRegistration,
) -> reqwest::RequestBuilder {
    match client.token_endpoint_auth_method {
        TokenEndpointAuthMethod::ClientSecretBasic => {
            request.basic_auth(&client.client_id, client.client_secret.as_deref())
        }
        TokenEndpointAuthMethod::ClientSecretPost => {
            form.push(("client_id".to_string(), client.client_id.clone()));
            if let Some(secret) = &client.client_secret {
                form.push(("client_secret".to_string(), secret.clone()));
            }
            request
        }
        TokenEndpointAuthMethod::None => {
            form.push(("client_id".to_string(), client.client_id.clone()));
            request
        }
    }
}

fn now_epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[derive(Deserialize)]
struct DynamicClientRegistrationResponse {
    client_id: String,
    #[serde(default)]
    client_secret: Option<String>,
    #[serde(default)]
    token_endpoint_auth_method: Option<TokenEndpointAuthMethod>,
}

async fn register_dynamic_client(
    io: &ServiceIo,
    metadata: &AuthorizationMetadata,
    client: &reqwest::Client,
    client_name: &str,
    redirect_uri: &str,
    scopes: &[&str],
) -> Result<CachedClientRegistration, String> {
    let endpoint = metadata.registration_endpoint.as_deref().ok_or_else(|| {
        "OAuth authorization server does not support dynamic registration".to_string()
    })?;
    let mut url = url::Url::parse(endpoint)
        .map_err(|_| "OAuth registration endpoint is invalid".to_string())?;
    let requested_auth_method = select_registration_auth_method(metadata)?;
    let registration_origin = url.origin();
    let body = serde_json::json!({
        "client_name": client_name,
        "redirect_uris": [redirect_uri],
        "grant_types": ["authorization_code", "refresh_token"],
        "token_endpoint_auth_method": requested_auth_method.as_str(),
        "response_types": ["code"],
        "scope": scopes.join(" "),
    });
    for _ in 0..=MAX_DISCOVERY_REDIRECTS {
        if url.origin() != registration_origin {
            return Err("cross-origin OAuth registration redirect".into());
        }
        validate_oauth_url(&url, "registration endpoint")?;
        check_endpoint(io, "identity.register", &url)?;
        let response = client
            .post(url.clone())
            .json(&body)
            .send()
            .await
            .map_err(|_| "OAuth dynamic registration request failed".to_string())?;
        if response.status().is_redirection() {
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| "OAuth registration redirect is missing Location".to_string())?;
            url = url
                .join(location)
                .map_err(|_| "OAuth registration redirect URL is invalid".to_string())?;
            validate_oauth_url(&url, "registration endpoint")?;
            continue;
        }
        if !response.status().is_success() {
            return Err("OAuth dynamic registration was rejected".to_string());
        }
        let response = bounded_json::<DynamicClientRegistrationResponse>(io, response)
            .await
            .map_err(|_| "OAuth dynamic registration response is invalid".to_string())?;
        let client_secret = response.client_secret.filter(|secret| !secret.is_empty());
        let token_endpoint_auth_method = response
            .token_endpoint_auth_method
            .unwrap_or(requested_auth_method);
        validate_client_auth_method(token_endpoint_auth_method, client_secret.is_some())?;
        return Ok(CachedClientRegistration {
            client_id: response.client_id,
            client_secret,
            token_endpoint_auth_method,
            redirect_uri: redirect_uri.to_string(),
            scopes: scopes.iter().map(|scope| (*scope).to_string()).collect(),
        });
    }
    Err("OAuth registration exceeded redirect limit".to_string())
}

// Bound decoded bytes even for chunked responses without Content-Length.
async fn bounded_json<T: DeserializeOwned>(
    io: &ServiceIo,
    response: reqwest::Response,
) -> Result<T, String> {
    let _permit = super::native_io::NativeIoBudget::fallback()
        .reserve_operation("OAuth JSON")
        .await?;
    let bytes =
        super::native_io::read_response_limited(response, io.oauth_max_response_bytes(), "OAuth")
            .await?;
    serde_json::from_slice(&bytes).map_err(|_| "invalid OAuth JSON".into())
}

async fn fetch_json<T: DeserializeOwned>(
    io: &ServiceIo,
    client: &reqwest::Client,
    url: url::Url,
    label: &str,
) -> Result<Option<T>, String> {
    let response = safe_get(io, client, url, label).await?;
    if response.status() != reqwest::StatusCode::OK {
        return Ok(None);
    }
    Ok(bounded_json::<T>(io, response).await.ok())
}

async fn safe_get(
    io: &ServiceIo,
    client: &reqwest::Client,
    mut url: url::Url,
    label: &str,
) -> Result<reqwest::Response, String> {
    for _ in 0..=MAX_DISCOVERY_REDIRECTS {
        validate_oauth_url(&url, label)?;
        check_endpoint(io, "identity.discover", &url)?;
        let response = client
            .get(url.clone())
            .header("MCP-Protocol-Version", "2024-11-05")
            .send()
            .await
            .map_err(|_| format!("OAuth {label} request failed"))?;
        if !response.status().is_redirection() {
            return Ok(response);
        }
        let location = response
            .headers()
            .get(LOCATION)
            .and_then(|value| value.to_str().ok())
            .ok_or_else(|| format!("OAuth {label} redirect is missing Location"))?;
        url = url
            .join(location)
            .map_err(|_| format!("OAuth {label} redirect URL is invalid"))?;
        validate_oauth_url(&url, label)?;
    }
    Err(format!("OAuth {label} exceeded redirect limit"))
}

fn extract_resource_metadata_url(header: &str, base: &url::Url) -> Option<url::Url> {
    let lower = header.to_ascii_lowercase();
    let start = lower.find("resource_metadata=")? + "resource_metadata=".len();
    let remainder = header[start..].trim_start();
    let value = if let Some(quoted) = remainder.strip_prefix('"') {
        quoted.split('"').next()?
    } else {
        remainder.split([',', ' ']).next()?
    };
    url::Url::parse(value).or_else(|_| base.join(value)).ok()
}

fn well_known_paths(base_path: &str, resource: &str) -> Vec<String> {
    let trimmed = base_path.trim_matches('/');
    let canonical = format!("/.well-known/{resource}");
    if trimmed.is_empty() {
        vec![canonical]
    } else {
        vec![
            format!("{canonical}/{trimmed}"),
            format!("/{trimmed}/.well-known/{resource}"),
            canonical,
        ]
    }
}

fn authorization_discovery_urls(base: &url::Url) -> Vec<url::Url> {
    let trimmed = base.path().trim_matches('/');
    let paths = if trimmed.is_empty() {
        vec![
            "/.well-known/oauth-authorization-server".to_string(),
            "/.well-known/openid-configuration".to_string(),
        ]
    } else {
        vec![
            format!("/.well-known/oauth-authorization-server/{trimmed}"),
            format!("/.well-known/openid-configuration/{trimmed}"),
            format!("/{trimmed}/.well-known/openid-configuration"),
            "/.well-known/oauth-authorization-server".to_string(),
        ]
    };
    paths
        .into_iter()
        .map(|path| {
            let mut candidate = base.clone();
            candidate.set_query(None);
            candidate.set_fragment(None);
            candidate.set_path(&path);
            candidate
        })
        .collect()
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct CacheBinding {
    version: u8,
    fingerprint: String,
}

impl CacheBinding {
    fn new(
        protected_resource: &str,
        requested_scopes: Option<&[String]>,
        client_id: Option<&str>,
        client_secret: Option<&str>,
        discovered: &DiscoveredAuthorization,
    ) -> Self {
        let mut scopes = requested_scopes.unwrap_or_default().to_vec();
        scopes.sort();
        scopes.dedup();
        let payload = serde_json::json!({
            "version": 3,
            "protected_resource": protected_resource,
            "requested_scopes": scopes,
            "client_id": client_id,
            "client_secret": client_secret,
            "authorization_server": discovered.authorization_server.as_str().trim_end_matches('/'),
            "issuer": discovered.metadata.issuer,
            "authorization_endpoint": discovered.metadata.authorization_endpoint,
            "token_endpoint": discovered.metadata.token_endpoint,
            "registration_endpoint": discovered.metadata.registration_endpoint,
            "token_endpoint_auth_methods_supported": discovered
                .metadata
                .additional_fields
                .get("token_endpoint_auth_methods_supported"),
        });
        let mut hasher = Sha256::new();
        hasher.update(serde_json::to_vec(&payload).expect("cache binding is serializable"));
        Self {
            version: 3,
            fingerprint: format!("{:x}", hasher.finalize()),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum TokenEndpointAuthMethod {
    ClientSecretBasic,
    ClientSecretPost,
    #[default]
    None,
}

impl TokenEndpointAuthMethod {
    fn as_str(self) -> &'static str {
        match self {
            Self::ClientSecretBasic => "client_secret_basic",
            Self::ClientSecretPost => "client_secret_post",
            Self::None => "none",
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct CachedClientRegistration {
    client_id: String,
    client_secret: Option<String>,
    #[serde(default)]
    token_endpoint_auth_method: TokenEndpointAuthMethod,
    redirect_uri: String,
    scopes: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct DiskTokenCache {
    binding: CacheBinding,
    credentials: StoredCredentials,
    #[serde(default)]
    client_registration: Option<CachedClientRegistration>,
}

#[derive(Clone)]
struct FileCredentialStore {
    io: ServiceIo,
    path: PathBuf,
    binding: CacheBinding,
    registration: Arc<Mutex<Option<CachedClientRegistration>>>,
}

impl FileCredentialStore {
    fn new(io: &ServiceIo, path: PathBuf, binding: CacheBinding) -> Self {
        Self {
            io: io.clone(),
            path,
            binding,
            registration: Arc::new(Mutex::new(None)),
        }
    }

    fn set_registration(&self, registration: CachedClientRegistration) {
        *self
            .registration
            .lock()
            .expect("registration lock poisoned") = Some(registration);
    }

    fn loaded_registration(&self) -> Option<CachedClientRegistration> {
        self.registration
            .lock()
            .expect("registration lock poisoned")
            .clone()
    }
}

impl std::fmt::Debug for FileCredentialStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FileCredentialStore")
            .field("path", &self.path)
            .finish()
    }
}

#[async_trait]
impl CredentialStore for FileCredentialStore {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        self.io
            .check(
                "identity.readCredential",
                json!({"path":self.path, "action":"metadata"}),
            )
            .map_err(AuthError::InternalError)?;
        validate_cache_file(&self.path)?;
        self.io
            .check(
                "identity.readCredential",
                json!({"path":self.path, "action":"read"}),
            )
            .map_err(AuthError::InternalError)?;
        match std::fs::read(&self.path) {
            Ok(bytes) => {
                let cache: DiskTokenCache = serde_json::from_slice(&bytes)
                    .map_err(|_| AuthError::InternalError("token cache parse error".to_string()))?;
                if cache.binding != self.binding {
                    return Ok(None);
                }
                *self
                    .registration
                    .lock()
                    .expect("registration lock poisoned") = cache.client_registration;
                Ok(Some(cache.credentials))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(AuthError::InternalError(
                "token cache read error".to_string(),
            )),
        }
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        let bytes = serde_json::to_vec_pretty(&DiskTokenCache {
            binding: self.binding.clone(),
            credentials,
            client_registration: self.loaded_registration(),
        })
        .map_err(|_| AuthError::InternalError("token cache serialization error".to_string()))?;
        write_private_file(&self.io, &self.path, &bytes)
            .map_err(|_| AuthError::InternalError("token cache write error".to_string()))
    }

    async fn clear(&self) -> Result<(), AuthError> {
        self.io
            .check("identity.clearCredential", json!({"path":self.path}))
            .map_err(AuthError::InternalError)?;
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(AuthError::InternalError(
                "token cache clear error".to_string(),
            )),
        }
    }
}

pub(crate) fn invalidate_cached_access_token(
    io: &ServiceIo,
    server_name: &str,
    token_cache: Option<&str>,
) -> Result<(), String> {
    let path = match token_cache {
        Some(path) => PathBuf::from(path),
        None => default_token_cache_path(io, server_name)?,
    };
    io.check(
        "identity.readCredential",
        json!({"path":path,"action":"metadata"}),
    )?;
    validate_cache_file(&path).map_err(|_| oauth_failure(server_name, "token cache validation"))?;
    io.check(
        "identity.readCredential",
        json!({"path":path,"action":"read"}),
    )?;
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(oauth_failure(server_name, "token cache read")),
    };
    let mut cache: serde_json::Value = serde_json::from_slice(&bytes)
        .map_err(|_| oauth_failure(server_name, "token cache parse"))?;
    cache["credentials"]["token_received_at"] = serde_json::json!(0);
    cache["credentials"]["token_response"]["expires_in"] = serde_json::json!(0);
    let bytes = serde_json::to_vec_pretty(&cache)
        .map_err(|_| oauth_failure(server_name, "token cache serialization"))?;
    write_private_file(io, &path, &bytes)
        .map_err(|_| oauth_failure(server_name, "token cache write"))
}

fn configure_client_with_auth_method(
    manager: &mut AuthorizationManager,
    metadata: &AuthorizationMetadata,
    client: &CachedClientRegistration,
) -> Result<(), AuthError> {
    let mut client_metadata = metadata.clone();
    client_metadata.additional_fields.insert(
        "token_endpoint_auth_methods_supported".to_string(),
        serde_json::json!([client.token_endpoint_auth_method.as_str()]),
    );
    manager.set_metadata(client_metadata);
    let mut config = OAuthClientConfig::new(&client.client_id, &client.redirect_uri)
        .with_scopes(client.scopes.clone());
    if client.token_endpoint_auth_method != TokenEndpointAuthMethod::None {
        if let Some(secret) = &client.client_secret {
            config = config.with_client_secret(secret);
        }
    }
    manager.configure_client(config)
}

fn supported_auth_methods(metadata: &AuthorizationMetadata) -> Option<Vec<&str>> {
    metadata
        .additional_fields
        .get("token_endpoint_auth_methods_supported")
        .and_then(serde_json::Value::as_array)
        .map(|methods| {
            methods
                .iter()
                .filter_map(serde_json::Value::as_str)
                .collect()
        })
}

fn select_static_auth_method(
    metadata: &AuthorizationMetadata,
    has_secret: bool,
) -> Result<TokenEndpointAuthMethod, String> {
    let Some(methods) = supported_auth_methods(metadata) else {
        return Ok(if has_secret {
            TokenEndpointAuthMethod::ClientSecretBasic
        } else {
            TokenEndpointAuthMethod::None
        });
    };
    let selected = if has_secret {
        if methods.contains(&"client_secret_basic") {
            TokenEndpointAuthMethod::ClientSecretBasic
        } else if methods.contains(&"client_secret_post") {
            TokenEndpointAuthMethod::ClientSecretPost
        } else {
            return Err(
                "OAuth authorization server does not support a confidential client authentication method"
                    .to_string(),
            );
        }
    } else if methods.contains(&"none") {
        TokenEndpointAuthMethod::None
    } else {
        return Err("OAuth authorization server does not support the configured client authentication method".to_string());
    };
    Ok(selected)
}

fn select_registration_auth_method(
    metadata: &AuthorizationMetadata,
) -> Result<TokenEndpointAuthMethod, String> {
    let Some(methods) = supported_auth_methods(metadata) else {
        return Ok(TokenEndpointAuthMethod::None);
    };
    if methods.contains(&"client_secret_basic") {
        Ok(TokenEndpointAuthMethod::ClientSecretBasic)
    } else if methods.contains(&"client_secret_post") {
        Ok(TokenEndpointAuthMethod::ClientSecretPost)
    } else if methods.contains(&"none") {
        Ok(TokenEndpointAuthMethod::None)
    } else {
        Err("OAuth authorization server has no supported client authentication method".to_string())
    }
}

fn validate_client_auth_method(
    method: TokenEndpointAuthMethod,
    has_secret: bool,
) -> Result<(), String> {
    if matches!(
        method,
        TokenEndpointAuthMethod::ClientSecretBasic | TokenEndpointAuthMethod::ClientSecretPost
    ) && !has_secret
    {
        return Err(
            "OAuth registration selected confidential authentication without a client secret"
                .to_string(),
        );
    }
    Ok(())
}

fn validate_oauth_endpoint(endpoint: &str, label: &str) -> Result<(), String> {
    let url = url::Url::parse(endpoint).map_err(|_| format!("OAuth {label} is not a valid URL"))?;
    validate_oauth_url(&url, label)
}

fn parse_authorization_server_pin(
    configured: Option<&str>,
    has_static_secret: bool,
) -> Result<Option<url::Url>, String> {
    if has_static_secret && configured.is_none() {
        return Err("OAuth client_secret requires a pinned authorization_server".to_string());
    }
    let Some(configured) = configured else {
        return Ok(None);
    };
    let url = url::Url::parse(configured)
        .map_err(|_| "OAuth authorization_server is not a valid URL".to_string())?;
    validate_oauth_url(&url, "authorization_server")?;
    if url.query().is_some() || url.fragment().is_some() {
        return Err("OAuth authorization_server cannot contain a query or a fragment".into());
    }
    Ok(Some(url))
}

fn validate_pinned_authorization_metadata(
    expected: &url::Url,
    discovered: &DiscoveredAuthorization,
) -> Result<(), String> {
    if &discovered.authorization_server != expected {
        return Err(
            "OAuth discovered authorization server does not match the configured pin".to_string(),
        );
    }

    let issuer = discovered
        .metadata
        .issuer
        .as_deref()
        .ok_or_else(|| "OAuth pinned authorization metadata is missing issuer".to_string())?;
    let issuer =
        url::Url::parse(issuer).map_err(|_| "OAuth discovered issuer is invalid".to_string())?;
    validate_oauth_url(&issuer, "issuer URL")?;
    if &issuer != expected {
        return Err("OAuth discovered issuer does not match the configured pin".to_string());
    }

    let token_endpoint = url::Url::parse(&discovered.metadata.token_endpoint)
        .map_err(|_| "OAuth token endpoint is invalid".to_string())?;
    validate_oauth_url(&token_endpoint, "token endpoint")?;
    if token_endpoint.origin() != expected.origin() {
        return Err(
            "OAuth token endpoint origin does not match the configured authorization_server"
                .to_string(),
        );
    }
    Ok(())
}

fn validate_oauth_url(url: &url::Url, label: &str) -> Result<(), String> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err(format!("OAuth {label} cannot contain credentials"));
    }
    if url.scheme() == "https" {
        return Ok(());
    }
    let loopback = match url.host() {
        Some(url::Host::Domain("localhost")) => true,
        Some(url::Host::Ipv4(address)) => address.is_loopback(),
        Some(url::Host::Ipv6(address)) => address.is_loopback(),
        _ => false,
    };
    if url.scheme() == "http" && loopback {
        return Ok(());
    }
    Err(format!(
        "OAuth {label} must use HTTPS unless it is loopback"
    ))
}

impl DiscoveredAuthorization {
    fn validate_metadata(&self, trusted_origins: &[OAuthTrustedOrigin]) -> Result<(), String> {
        let server = self.authorization_server.origin();
        let metadata = &self.metadata;
        // An issuer identifies the server and is never an endpoint exception.
        if let Some(issuer) = &metadata.issuer {
            let url = url::Url::parse(issuer).map_err(|_| "invalid OAuth issuer")?;
            validate_oauth_url(&url, "issuer URL")?;
            if url.origin() != server {
                return Err("OAuth issuer does not match the authorization server origin".into());
            }
        }
        for (endpoint, value) in [
            (
                OAuthEndpoint::Authorization,
                Some(&metadata.authorization_endpoint),
            ),
            (OAuthEndpoint::Token, Some(&metadata.token_endpoint)),
            (
                OAuthEndpoint::Registration,
                metadata.registration_endpoint.as_ref(),
            ),
        ] {
            let Some(value) = value else { continue };
            let url = url::Url::parse(value).map_err(|_| "invalid OAuth endpoint")?;
            validate_oauth_url(&url, "authorization metadata")?;
            let origin = url.origin();
            if origin != server
                && !trusted_origins.iter().any(|rule| {
                    rule.authorization_server_origin.0 == server
                        && rule.endpoint == endpoint
                        && rule.origin.0 == origin
                })
            {
                return Err(
                    "OAuth endpoint origin is not trusted for this authorization server".into(),
                );
            }
        }
        Ok(())
    }
}

fn validate_cache_file(path: &Path) -> Result<(), AuthError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => {
            return Err(AuthError::InternalError(
                "token cache metadata error".to_string(),
            ));
        }
    };
    if !metadata.file_type().is_file() || metadata.file_type().is_symlink() {
        return Err(AuthError::InternalError(
            "token cache is not a regular file".to_string(),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.uid() != unsafe { libc::geteuid() } {
            return Err(AuthError::InternalError(
                "token cache owner mismatch".to_string(),
            ));
        }
        if metadata.mode() & 0o077 != 0 {
            return Err(AuthError::InternalError(
                "token cache permissions are too broad".to_string(),
            ));
        }
    }
    Ok(())
}

fn write_private_file(io: &ServiceIo, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let check = |action: &str| {
        io.check(
            "identity.writeCredential",
            json!({"path":path, "action":action}),
        )
        .map_err(std::io::Error::other)
    };
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        check("mkdir")?;
        std::fs::create_dir_all(parent)?;
    }

    io.check("identity.nonce", json!({"purpose":"cache_write"}))
        .map_err(std::io::Error::other)?;
    let temporary = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    #[cfg(unix)]
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    check("create")?;
    let mut file = options.open(&temporary)?;
    let publish = (|| -> std::io::Result<()> {
        check("write")?;
        file.write_all(bytes)?;
        check("sync")?;
        file.sync_all()?;
        drop(file);
        check("rename")?;
        std::fs::rename(&temporary, path)
    })();
    if let Err(error) = publish {
        // Mandatory cleanup of our own temporary file cannot depend on approval.
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        check("permissions")?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

fn default_token_cache_path(io: &ServiceIo, server_name: &str) -> Result<PathBuf, String> {
    io.check("identity.cachePath", json!({"name":"XDG_CACHE_HOME"}))?;
    let base = if let Some(path) = std::env::var_os("XDG_CACHE_HOME") {
        PathBuf::from(path)
    } else {
        io.check("identity.cachePath", json!({"name":"HOME"}))?;
        match std::env::var_os("HOME") {
            Some(path) => PathBuf::from(path).join(".cache"),
            None => {
                io.check("identity.cachePath", json!({"name":"temp_dir"}))?;
                std::env::temp_dir()
            }
        }
    };
    Ok(default_token_cache_path_from(&base, server_name))
}

fn default_token_cache_path_from(base: &Path, server_name: &str) -> PathBuf {
    let safe_name: String = server_name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' || character == '_' {
                character
            } else {
                '_'
            }
        })
        .collect();
    base.join("mcp-js").join(format!("oauth-{safe_name}.json"))
}

fn open_browser(url: &str) -> std::io::Result<()> {
    use std::process::Stdio;

    #[cfg(target_os = "macos")]
    let mut command = std::process::Command::new("open");
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = std::process::Command::new("xdg-open");
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut command = std::process::Command::new("cmd");
        command.args(["/C", "start", ""]);
        command
    };
    command
        .arg(url)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|_| ())
}

async fn await_authorization_code(
    io: &ServiceIo,
    listener: tokio::net::TcpListener,
    expected_state: &str,
) -> Result<String, String> {
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    loop {
        tokio::select! {
            biased;
            result = receiver.recv() => {
                return result.ok_or_else(|| "OAuth callback listener failed".to_string())?;
            }
            accepted = async {
                io.check("identity.accept", json!({}))?;
                listener.accept().await.map_err(|_| "OAuth callback listener failed".to_string())
            } => {
                let (stream, _) = accepted?;
                let io = io.clone();
                let sender = sender.clone();
                let expected_state = expected_state.to_string();
                tokio::spawn(async move {
                    if let Some(result) = handle_callback(&io, stream, &expected_state).await {
                        let _ = sender.send(result);
                    }
                });
            }
        }
    }
}

async fn handle_callback(
    io: &ServiceIo,
    mut stream: tokio::net::TcpStream,
    expected_state: &str,
) -> Option<Result<String, String>> {
    use tokio::io::AsyncReadExt;

    if let Err(error) = io.check("identity.readCallback", json!({})) {
        return Some(Err(error));
    }
    let mut buffer = [0_u8; 8192];
    let Ok(Ok(size)) = tokio::time::timeout(CALLBACK_READ_TIMEOUT, stream.read(&mut buffer)).await
    else {
        return None;
    };
    let request = String::from_utf8_lossy(&buffer[..size]);
    let target = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("");
    let callback = parse_callback_target(target);
    if let Err(error) = io.check("identity.writeCallback", json!({})) {
        return Some(Err(error));
    }

    if callback.state.as_deref() != Some(expected_state) {
        let _ = write_callback_response(&mut stream, "Waiting", "Waiting for authorization.").await;
        return None;
    }
    if callback.error.is_some() {
        let _ = write_callback_response(
            &mut stream,
            "Authorization failed",
            "The authorization server rejected the request.",
        )
        .await;
        return Some(Err(
            "OAuth authorization server returned an error".to_string()
        ));
    }
    let Some(code) = callback.code else {
        let _ = write_callback_response(&mut stream, "Waiting", "Waiting for authorization.").await;
        return None;
    };

    let _ = write_callback_response(
        &mut stream,
        "Authorized",
        "Authorization complete. You can close this tab.",
    )
    .await;
    Some(Ok(code))
}

struct CallbackParameters {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

fn parse_callback_target(target: &str) -> CallbackParameters {
    let Ok(url) = url::Url::parse(&format!("http://localhost{target}")) else {
        return CallbackParameters {
            code: None,
            state: None,
            error: None,
        };
    };
    if url.path() != "/callback" {
        return CallbackParameters {
            code: None,
            state: None,
            error: None,
        };
    }
    let mut result = CallbackParameters {
        code: None,
        state: None,
        error: None,
    };
    for (key, value) in url.query_pairs() {
        match key.as_ref() {
            "code" => result.code = Some(value.into_owned()),
            "state" => result.state = Some(value.into_owned()),
            "error" => result.error = Some(value.into_owned()),
            _ => {}
        }
    }
    result
}

async fn write_callback_response(
    stream: &mut tokio::net::TcpStream,
    title: &str,
    message: &str,
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;

    let body = format!("<!doctype html><title>{title}</title><h1>{title}</h1><p>{message}</p>");
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await
}

fn oauth_failure(server_name: &str, action: &str) -> String {
    format!(
        "MCP server '{}': OAuth {} failed",
        redact_oauth_error(server_name),
        redact_oauth_error(action)
    )
}

fn redact_oauth_error(message: &str) -> String {
    let mut redacted = message.to_string();
    for key in ["client_secret", "refresh_token", "access_token", "code"] {
        let pattern = format!("{key}=");
        let mut cursor = 0;
        while let Some(offset) = redacted[cursor..].find(&pattern) {
            let value_start = cursor + offset + pattern.len();
            let value_end = redacted[value_start..]
                .find(['&', ' ', '\n', '\r'])
                .map(|offset| value_start + offset)
                .unwrap_or(redacted.len());
            redacted.replace_range(value_start..value_end, "[REDACTED]");
            cursor = value_start + "[REDACTED]".len();
        }
    }
    redacted
}

#[cfg(test)]
mod origin_tests;

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::Mutex;

    use super::*;

    #[tokio::test]
    async fn security_regression_oauth_json_limit() {
        let io = ServiceIo::default();
        assert_eq!(io.oauth_max_response_bytes(), 1_048_576);
        let larger = io.clone().with_oauth_max_response_bytes(2_097_152).unwrap();
        let body = format!("\"{}\"", "a".repeat(1_048_576));
        let response = || hyper::Response::new(reqwest::Body::from(body.clone())).into();
        assert_eq!(
            bounded_json::<String>(&io, response()).await.unwrap_err(),
            "OAuth exceeds 1048576-byte limit"
        );
        assert_eq!(
            bounded_json::<String>(&larger, response()).await.unwrap().len(),
            1_048_576
        );
    }

    #[tokio::test]
    async fn oauth_limit_counts_bytes_across_chunks_without_a_declared_size() {
        let io = ServiceIo::default().with_oauth_max_response_bytes(4).unwrap();
        for (tail, allowed) in [("ll", true), ("ll ", false)] {
            // Both bodies are valid JSON. Only the trailing space exceeds the cap.
            let chunks = futures::stream::iter([Ok::<_, std::io::Error>("nu"), Ok(tail)]);
            let response: reqwest::Response =
                hyper::Response::new(reqwest::Body::wrap_stream(chunks)).into();
            assert_eq!(response.content_length(), None);
            let result = bounded_json::<serde_json::Value>(&io, response).await;
            if allowed {
                assert_eq!(result.unwrap(), serde_json::Value::Null);
            } else {
                assert_eq!(result.unwrap_err(), "OAuth exceeds 4-byte limit");
            }
        }
    }

    #[test]
    fn embedded_oauth_limit_is_bounded_and_grants_no_authority() {
        for invalid in [0, 16_777_217, usize::MAX] {
            assert!(ServiceIo::default().with_oauth_max_response_bytes(invalid).is_err());
        }
        for valid in [1, 16_777_216] {
            let io = ServiceIo::default().with_oauth_max_response_bytes(valid).unwrap();
            assert_eq!(io.clone().oauth_max_response_bytes(), valid);
            assert!(!io.is_configured());
        }
    }

    #[derive(Clone, Copy)]
    enum TokenMode {
        Refreshes,
        RejectsRefresh,
    }

    struct TestOAuthServer {
        url: String,
        calls: Arc<Mutex<Vec<String>>>,
        requests: Arc<Mutex<Vec<String>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl TestOAuthServer {
        async fn start(mode: TokenMode) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let calls = Arc::new(Mutex::new(Vec::new()));
            let requests = Arc::new(Mutex::new(Vec::new()));
            let task_calls = calls.clone();
            let task_requests = requests.clone();
            let task_url = url.clone();
            let task = tokio::spawn(async move {
                loop {
                    let Ok((mut stream, _)) = listener.accept().await else {
                        break;
                    };
                    let calls = task_calls.clone();
                    let requests = task_requests.clone();
                    let url = task_url.clone();
                    tokio::spawn(async move {
                        let mut buffer = [0_u8; 8192];
                        let size = stream.read(&mut buffer).await.unwrap_or(0);
                        let request = String::from_utf8_lossy(&buffer[..size]).to_string();
                        let line = request.lines().next().unwrap_or_default().to_string();
                        calls.lock().await.push(line.clone());
                        requests.lock().await.push(request.clone());
                        let (status, body) = if line.contains("oauth-protected-resource") {
                            (
                                "200 OK",
                                format!(r#"{{"authorization_servers":["{url}"]}}"#),
                            )
                        } else if line.contains("oauth-authorization-server") {
                            ("200 OK", test_authorization_metadata(&url).to_string())
                        } else if line.starts_with("POST /token")
                            && request.contains("grant_type=refresh_token")
                        {
                            match mode {
                                TokenMode::Refreshes => ("200 OK", r#"{"access_token":"refreshed-access","token_type":"Bearer","refresh_token":"rotated-refresh","expires_in":3600}"#.to_string()),
                                TokenMode::RejectsRefresh => ("400 Bad Request", r#"{"error":"invalid_grant","error_description":"refresh-secret"}"#.to_string()),
                            }
                        } else if line.starts_with("POST /token") {
                            ("200 OK", r#"{"access_token":"browser-access","token_type":"Bearer","refresh_token":"browser-refresh","expires_in":3600}"#.to_string())
                        } else {
                            ("404 Not Found", "{}".to_string())
                        };
                        let response = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes()).await;
                    });
                }
            });
            Self {
                url,
                calls,
                requests,
                task,
            }
        }
    }

    impl Drop for TestOAuthServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn credentials(
        access_token: &str,
        refresh_token: Option<&str>,
        expires_in: u64,
        received_at: u64,
    ) -> StoredCredentials {
        serde_json::from_value(serde_json::json!({
            "client_id": "client-id",
            "token_response": {
                "access_token": access_token,
                "token_type": "Bearer",
                "refresh_token": refresh_token,
                "expires_in": expires_in
            },
            "granted_scopes": ["calendar.read"],
            "token_received_at": received_at
        }))
        .unwrap()
    }

    #[test]
    fn discovery_requires_consistent_origins_by_default() {
        let mut discovered = test_discovered("https://auth.example");
        discovered.validate_metadata(&[]).unwrap();
        discovered.metadata.token_endpoint = "https://other.example/token".into();
        assert!(discovered.validate_metadata(&[]).is_err());
    }

    #[test]
    fn trusted_origins_match_effective_ports_and_preserve_url_and_pin_checks() {
        let rules = [origin_tests::trusted_origin(
            "https://login.example",
            "token",
            "https://tokens.example",
        )];
        let mut split = test_discovered("https://login.example/tenant");
        split.metadata.token_endpoint = "https://tokens.example:443/token?q=private".into();
        split.validate_metadata(&rules).unwrap();
        assert!(
            validate_pinned_authorization_metadata(&split.authorization_server, &split).is_err()
        );
        for url in [
            "https://tokens.example:444/token",
            "https://other.example/token",
            "http://tokens.example/token",
            "https://user@tokens.example/token",
            "https://user:password@login.example/token",
        ] {
            split.metadata.token_endpoint = url.into();
            assert!(split.validate_metadata(&rules).is_err(), "{url}");
        }
    }

    #[test]
    fn trusted_endpoints_never_reassign_the_issuer() {
        let rules = [
            origin_tests::trusted_origin(
                "https://auth.example",
                "authorization",
                "https://login.example",
            ),
            origin_tests::trusted_origin(
                "https://auth.example",
                "registration",
                "https://clients.example",
            ),
        ];
        let mut split = test_discovered("https://auth.example");
        split.metadata.authorization_endpoint = "https://login.example/authorize".into();
        split.metadata.registration_endpoint = Some("https://clients.example/register".into());
        split.validate_metadata(&rules).unwrap();
        split.metadata.issuer = Some("https://login.example".into());
        assert!(split.validate_metadata(&rules).is_err());
    }

    fn test_authorization_metadata(issuer: &str) -> serde_json::Value {
        serde_json::json!({
            "issuer": issuer,
            "authorization_endpoint": format!("{issuer}/authorize"),
            "token_endpoint": format!("{issuer}/token"),
            "response_types_supported": ["code"],
            "code_challenge_methods_supported": ["S256"]
        })
    }

    fn test_discovered(server_url: &str) -> DiscoveredAuthorization {
        let issuer = server_url.strip_suffix("/mcp").unwrap_or(server_url);
        DiscoveredAuthorization {
            authorization_server: url::Url::parse(issuer).unwrap(),
            metadata: serde_json::from_value(test_authorization_metadata(issuer)).unwrap(),
        }
    }

    fn unexpected_cache_test_browser(_: &str) -> std::io::Result<()> {
        panic!("cache reuse and refresh must complete without opening a browser")
    }

    async fn save_cache(path: PathBuf, credentials: StoredCredentials) {
        FileCredentialStore::new(
            &ServiceIo::for_tests(),
            path,
            CacheBinding::new(
                "https://calendar.example.com/mcp",
                None,
                None,
                None,
                &test_discovered("https://calendar.example.com/mcp"),
            ),
        )
        .save(credentials)
        .await
        .unwrap();
    }

    async fn save_bound_cache(
        path: PathBuf,
        server_url: &str,
        client_secret: Option<&str>,
        credentials: StoredCredentials,
    ) {
        FileCredentialStore::new(
            &ServiceIo::for_tests(),
            path,
            CacheBinding::new(
                server_url,
                None,
                Some("client-id"),
                client_secret,
                &test_discovered(server_url),
            ),
        )
        .save(credentials)
        .await
        .unwrap();
    }

    fn now() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    #[test]
    fn rejects_static_secret_when_server_only_supports_public_auth() {
        let mut metadata = test_discovered("https://calendar.example.com/mcp").metadata;
        metadata.additional_fields.insert(
            "token_endpoint_auth_methods_supported".to_string(),
            serde_json::json!(["none"]),
        );

        let error = select_static_auth_method(&metadata, true).unwrap_err();

        assert!(error.contains("confidential"));
    }

    #[test]
    fn static_secret_requires_an_authorization_server_pin() {
        let error = parse_authorization_server_pin(None, true).unwrap_err();

        assert!(error.contains("client_secret"));
        assert!(error.contains("authorization_server"));
        assert!(
            parse_authorization_server_pin(None, false)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn pinned_metadata_requires_the_configured_issuer() {
        let expected = url::Url::parse("https://login.example.com/tenant").unwrap();
        let discovered = DiscoveredAuthorization {
            authorization_server: expected.clone(),
            metadata: serde_json::from_value(serde_json::json!({
                "issuer": "https://attacker.example/tenant",
                "authorization_endpoint": "https://login.example.com/authorize",
                "token_endpoint": "https://login.example.com/token"
            }))
            .unwrap(),
        };

        let error = validate_pinned_authorization_metadata(&expected, &discovered).unwrap_err();
        assert!(error.contains("issuer"));
        assert!(error.contains("configured pin"));
    }

    #[test]
    fn pinned_metadata_rejects_a_missing_issuer() {
        let expected = url::Url::parse("https://login.example.com").unwrap();
        let discovered = DiscoveredAuthorization {
            authorization_server: expected.clone(),
            metadata: serde_json::from_value(serde_json::json!({
                "authorization_endpoint": "https://login.example.com/authorize",
                "token_endpoint": "https://login.example.com/token"
            }))
            .unwrap(),
        };

        let error = validate_pinned_authorization_metadata(&expected, &discovered).unwrap_err();
        assert!(error.contains("missing issuer"));
    }

    #[test]
    fn pinned_metadata_rejects_cross_origin_token_endpoint() {
        let expected = url::Url::parse("https://login.example.com").unwrap();
        let discovered = DiscoveredAuthorization {
            authorization_server: expected.clone(),
            metadata: serde_json::from_value(serde_json::json!({
                "issuer": "https://login.example.com",
                "authorization_endpoint": "https://login.example.com/authorize",
                "token_endpoint": "https://attacker.example/token"
            }))
            .unwrap(),
        };

        let error = validate_pinned_authorization_metadata(&expected, &discovered).unwrap_err();
        assert!(error.contains("token endpoint origin"));
        assert!(error.contains("authorization_server"));
    }

    #[test]
    fn pinned_metadata_accepts_matching_issuer_and_token_origin() {
        let expected = url::Url::parse("https://login.example.com/tenant").unwrap();
        let discovered = DiscoveredAuthorization {
            authorization_server: expected.clone(),
            metadata: serde_json::from_value(serde_json::json!({
                "issuer": "https://login.example.com/tenant",
                "authorization_endpoint": "https://login.example.com/authorize",
                "token_endpoint": "https://login.example.com:443/oauth/token"
            }))
            .unwrap(),
        };

        validate_pinned_authorization_metadata(&expected, &discovered).unwrap();
    }

    #[test]
    fn derives_a_safe_cache_path_from_the_server_name() {
        assert_eq!(
            default_token_cache_path_from(Path::new("/cache"), "calendar/prod"),
            Path::new("/cache/mcp-js/oauth-calendar_prod.json")
        );
    }

    #[tokio::test]
    async fn creates_owner_only_token_cache_files() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tokens.json");
        save_cache(
            path.clone(),
            credentials("access-secret", Some("refresh-secret"), 3600, now()),
        )
        .await;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[tokio::test]
    async fn valid_cached_token_is_reused() {
        let server = TestOAuthServer::start(TokenMode::Refreshes).await;
        let directory = tempfile::tempdir().unwrap();
        let cache = directory.path().join("tokens.json");
        save_bound_cache(
            cache.clone(),
            &format!("{}/mcp", server.url),
            None,
            credentials("cached-access", Some("refresh-secret"), 3600, now()),
        )
        .await;
        let token = resolve_browser_oauth_with_opener(
            &ServiceIo::for_tests(),
            "calendar",
            &format!("{}/mcp", server.url),
            None,
            Some("client-id"),
            None,
            None,
            &[],
            None,
            cache.to_str(),
            unexpected_cache_test_browser,
        )
        .await
        .unwrap();
        assert_eq!(token, "cached-access");
        assert!(
            !server
                .calls
                .lock()
                .await
                .iter()
                .any(|call| call.starts_with("POST /token"))
        );
    }

    #[tokio::test]
    async fn expired_cached_token_is_refreshed() {
        let server = TestOAuthServer::start(TokenMode::Refreshes).await;
        let directory = tempfile::tempdir().unwrap();
        let cache = directory.path().join("tokens.json");
        save_bound_cache(
            cache.clone(),
            &format!("{}/mcp", server.url),
            None,
            credentials("expired-access", Some("refresh-secret"), 1, 0),
        )
        .await;
        let token = resolve_browser_oauth_with_opener(
            &ServiceIo::for_tests(),
            "calendar",
            &format!("{}/mcp", server.url),
            None,
            Some("client-id"),
            None,
            None,
            &[],
            None,
            cache.to_str(),
            unexpected_cache_test_browser,
        )
        .await
        .unwrap();
        assert_eq!(token, "refreshed-access");
        assert!(
            server
                .calls
                .lock()
                .await
                .iter()
                .any(|call| call.starts_with("POST /token"))
        );
    }

    #[tokio::test]
    async fn expired_confidential_client_cache_refreshes_with_its_secret() {
        let server = TestOAuthServer::start(TokenMode::Refreshes).await;
        let directory = tempfile::tempdir().unwrap();
        let cache = directory.path().join("tokens.json");
        save_bound_cache(
            cache.clone(),
            &format!("{}/mcp", server.url),
            Some("client-secret"),
            credentials("expired-access", Some("refresh-secret"), 1, 0),
        )
        .await;

        let token = resolve_browser_oauth_with_opener(
            &ServiceIo::for_tests(),
            "calendar",
            &format!("{}/mcp", server.url),
            None,
            Some("client-id"),
            Some("client-secret"),
            Some(&server.url),
            &[],
            None,
            cache.to_str(),
            unexpected_cache_test_browser,
        )
        .await
        .unwrap();
        assert_eq!(token, "refreshed-access");
        let requests = server.requests.lock().await;
        assert!(
            requests.iter().any(|request| request
                .to_ascii_lowercase()
                .contains("authorization: basic")),
            "confidential refresh request did not include HTTP Basic client authentication: {requests:?}"
        );
    }

    #[tokio::test]
    async fn refresh_does_not_follow_token_endpoint_redirects() {
        let destination = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let destination_address = destination.local_addr().unwrap();
        let contacted = Arc::new(AtomicBool::new(false));
        let contacted_task = contacted.clone();
        let destination_task = tokio::spawn(async move {
            let Ok((mut stream, _)) = destination.accept().await else {
                return;
            };
            contacted_task.store(true, Ordering::SeqCst);
            let mut buffer = [0_u8; 2048];
            let _ = stream.read(&mut buffer).await;
            let body =
                r#"{"access_token":"redirected-access","token_type":"Bearer","expires_in":3600}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
        });

        let source = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source_address = source.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut stream, _) = source.accept().await.unwrap();
            let mut buffer = [0_u8; 2048];
            let _ = stream.read(&mut buffer).await;
            let response = format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{destination_address}/token\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });

        let directory = tempfile::tempdir().unwrap();
        let server_url = format!("http://{source_address}/mcp");
        let mut discovered = test_discovered(&server_url);
        discovered.metadata = serde_json::from_value(serde_json::json!({
            "authorization_endpoint": format!("http://{source_address}/authorize"),
            "token_endpoint": format!("http://{source_address}/token")
        }))
        .unwrap();
        let store = FileCredentialStore::new(
            &ServiceIo::for_tests(),
            directory.path().join("tokens.json"),
            CacheBinding::new(
                &server_url,
                None,
                Some("client-id"),
                Some("secret"),
                &discovered,
            ),
        );
        let credentials = credentials("expired", Some("refresh-secret"), 1, 0);
        let client_config = CachedClientRegistration {
            client_id: "client-id".to_string(),
            client_secret: Some("secret".to_string()),
            token_endpoint_auth_method: TokenEndpointAuthMethod::ClientSecretBasic,
            redirect_uri: "http://localhost/callback".to_string(),
            scopes: Vec::new(),
        };
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        let result = refresh_cached_token(
            &store,
            &credentials,
            &client_config,
            &discovered.metadata,
            &client,
            "refresh-secret",
        )
        .await
        .unwrap();
        assert!(result.is_none());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!contacted.load(Ordering::SeqCst));
        destination_task.abort();
    }

    #[tokio::test]
    async fn refresh_failure_falls_back_to_browser_authorization() {
        let server = TestOAuthServer::start(TokenMode::RejectsRefresh).await;
        let directory = tempfile::tempdir().unwrap();
        let cache = directory.path().join("tokens.json");
        save_bound_cache(
            cache.clone(),
            &format!("{}/mcp", server.url),
            None,
            credentials("expired-access", Some("refresh-secret"), 1, 0),
        )
        .await;
        let token = resolve_browser_oauth_with_opener(&ServiceIo::for_tests(), "calendar", &format!("{}/mcp", server.url), None, Some("client-id"), None, None, &[], None, cache.to_str(), |authorization_url| {
            let url = url::Url::parse(authorization_url).unwrap();
            let redirect_uri = url.query_pairs().find(|(key, _)| key == "redirect_uri").unwrap().1.into_owned();
            let state = url.query_pairs().find(|(key, _)| key == "state").unwrap().1.into_owned();
            tokio::spawn(async move {
                let redirect = url::Url::parse(&redirect_uri).unwrap();
                let mut stream = tokio::net::TcpStream::connect((redirect.host_str().unwrap(), redirect.port().unwrap())).await.unwrap();
                let request = format!("GET {}?code=browser-code&state={state} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n", redirect.path());
                let _ = stream.write_all(request.as_bytes()).await;
            });
            Ok(())
        }).await.unwrap();
        assert_eq!(token, "browser-access");
    }

    #[tokio::test]
    async fn rejects_unsafe_resource_metadata_url_before_contact() {
        let malicious = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let malicious_address = malicious.local_addr().unwrap();
        let protected = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let protected_url = format!("http://{}/mcp", protected.local_addr().unwrap());
        let advertised = format!("http://evil.test:{}/metadata", malicious_address.port());
        tokio::spawn(async move {
            let (mut stream, _) = protected.accept().await.unwrap();
            let mut buffer = [0_u8; 2048];
            let _ = stream.read(&mut buffer).await;
            let response = format!(
                "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Bearer resource_metadata=\"{advertised}\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .resolve("evil.test", malicious_address)
            .build()
            .unwrap();

        assert!(
            discover_authorization(&ServiceIo::for_tests(), &protected_url, &client)
                .await
                .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(150), malicious.accept())
                .await
                .is_err(),
            "unsafe protected-resource metadata URL was contacted"
        );
    }

    #[tokio::test]
    async fn rejects_unsafe_discovery_redirect_before_contact() {
        let malicious = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let malicious_address = malicious.local_addr().unwrap();
        let protected = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let protected_address = protected.local_addr().unwrap();
        let protected_url = format!("http://{protected_address}/mcp");
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = protected.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buffer = [0_u8; 2048];
                    let size = stream.read(&mut buffer).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buffer[..size]);
                    let (status, headers) = if request.contains("oauth-protected-resource") {
                        (
                            "302 Found",
                            format!(
                                "Location: http://evil.test:{}/metadata\r\n",
                                malicious_address.port()
                            ),
                        )
                    } else {
                        ("404 Not Found", String::new())
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\n{headers}Content-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .resolve("evil.test", malicious_address)
            .build()
            .unwrap();

        assert!(
            discover_authorization(&ServiceIo::for_tests(), &protected_url, &client)
                .await
                .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(150), malicious.accept())
                .await
                .is_err(),
            "unsafe discovery redirect was contacted"
        );
    }

    #[tokio::test]
    async fn rejects_unsafe_authorization_server_url_before_contact() {
        let malicious = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let malicious_address = malicious.local_addr().unwrap();
        let protected = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let protected_address = protected.local_addr().unwrap();
        let protected_url = format!("http://{protected_address}/mcp");
        let advertised = format!("http://evil.test:{}", malicious_address.port());
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = protected.accept().await else {
                    break;
                };
                let advertised = advertised.clone();
                tokio::spawn(async move {
                    let mut buffer = [0_u8; 2048];
                    let size = stream.read(&mut buffer).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buffer[..size]);
                    let body = if request.contains("oauth-protected-resource") {
                        format!(r#"{{"authorization_servers":["{advertised}"]}}"#)
                    } else {
                        "{}".to_string()
                    };
                    let status = if request.contains("oauth-protected-resource") {
                        "200 OK"
                    } else {
                        "404 Not Found"
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                });
            }
        });
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .resolve("evil.test", malicious_address)
            .build()
            .unwrap();

        assert!(
            discover_authorization(&ServiceIo::for_tests(), &protected_url, &client)
                .await
                .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(150), malicious.accept())
                .await
                .is_err(),
            "unsafe authorization-server URL was contacted"
        );
    }

    #[test]
    fn rejects_plaintext_non_loopback_oauth_endpoints() {
        for endpoint in [
            "http://calendar.example.com/mcp",
            "http://auth.example.com/authorize",
        ] {
            assert!(validate_oauth_endpoint(endpoint, "test endpoint").is_err());
        }
        assert!(validate_oauth_endpoint("http://127.0.0.1:8080/mcp", "test endpoint").is_ok());
        assert!(
            validate_oauth_endpoint("https://calendar.example.com/mcp", "test endpoint").is_ok()
        );
    }

    #[tokio::test]
    async fn rejects_cache_metadata_that_does_not_match_the_connection() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tokens.json");
        let original = CacheBinding::new(
            "https://calendar.example.com/mcp",
            Some(&["calendar.read".to_string()]),
            Some("calendar-cli"),
            Some("client-secret"),
            &test_discovered("https://calendar.example.com/mcp"),
        );
        FileCredentialStore::new(&ServiceIo::for_tests(), path.clone(), original)
            .save(credentials(
                "access-secret",
                Some("refresh-secret"),
                3600,
                now(),
            ))
            .await
            .unwrap();

        let changed = CacheBinding::new(
            "https://calendar.example.com/mcp",
            Some(&["calendar.read".to_string()]),
            Some("calendar-cli"),
            Some("client-secret"),
            &DiscoveredAuthorization {
                authorization_server: url::Url::parse("https://login.example.com").unwrap(),
                metadata: serde_json::from_value(serde_json::json!({
                    "issuer": "https://login.example.com",
                    "authorization_endpoint": "https://login.example.com/authorize",
                    "token_endpoint": "https://login.example.com/token-v2",
                    "registration_endpoint": "https://login.example.com/register"
                }))
                .unwrap(),
            },
        );
        assert!(
            FileCredentialStore::new(&ServiceIo::for_tests(), path, changed)
                .load()
                .await
                .unwrap()
                .is_none()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rejects_insecure_or_symlinked_token_caches() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("tokens.json");
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let binding = CacheBinding::new(
            "https://calendar.example.com/mcp",
            None,
            None,
            None,
            &test_discovered("https://calendar.example.com/mcp"),
        );
        assert!(
            FileCredentialStore::new(&ServiceIo::for_tests(), path.clone(), binding.clone())
                .load()
                .await
                .is_err()
        );

        let target = directory.path().join("target.json");
        std::fs::write(&target, "{}").unwrap();
        let link = directory.path().join("tokens-link.json");
        symlink(&target, &link).unwrap();
        assert!(
            FileCredentialStore::new(&ServiceIo::for_tests(), link, binding)
                .load()
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn ignores_invalid_error_state_then_accepts_the_valid_callback() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            for request in [
                "GET /callback?error=access_denied&state=wrong HTTP/1.1\r\nHost: localhost\r\n\r\n",
                "GET /callback?code=valid-code&state=expected HTTP/1.1\r\nHost: localhost\r\n\r\n",
            ] {
                let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
                stream.write_all(request.as_bytes()).await.unwrap();
            }
        });
        assert_eq!(
            await_authorization_code(&ServiceIo::for_tests(), listener, "expected")
                .await
                .unwrap(),
            "valid-code"
        );
    }

    #[tokio::test]
    async fn stalled_callback_connection_does_not_block_valid_callback() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let stalled = tokio::net::TcpStream::connect(address).await.unwrap();
        let valid = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
            stream
                .write_all(b"GET /callback?code=valid-code&state=expected HTTP/1.1\r\nHost: localhost\r\n\r\n")
                .await
                .unwrap();
        });

        let code = tokio::time::timeout(
            Duration::from_millis(500),
            await_authorization_code(&ServiceIo::for_tests(), listener, "expected"),
        )
        .await
        .expect("stalled callback starved the valid callback")
        .unwrap();
        drop(stalled);
        valid.await.unwrap();
        assert_eq!(code, "valid-code");
    }

    #[test]
    fn errors_and_debug_output_redact_oauth_secrets() {
        let error = redact_oauth_error(
            "token exchange failed: client_secret=client-secret&refresh_token=refresh-secret&code=code-secret",
        );
        assert!(!error.contains("client-secret"));
        assert!(!error.contains("refresh-secret"));
        assert!(!error.contains("code-secret"));

        let credentials = credentials("access-secret", Some("refresh-secret"), 3600, now());
        let debug = format!("{credentials:?}");
        assert!(!debug.contains("access-secret"));
        assert!(!debug.contains("refresh-secret"));
    }

    #[tokio::test]
    async fn credential_io_requires_a_service_grant() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("credentials.json");
        let binding = CacheBinding::new(
            "https://calendar.example.com/mcp",
            None,
            None,
            None,
            &test_discovered("https://calendar.example.com/mcp"),
        );
        let store = FileCredentialStore::new(&ServiceIo::default(), path.clone(), binding);
        assert!(
            store
                .save(credentials("private", None, 3600, now()))
                .await
                .is_err()
        );
        assert!(!path.exists());
        assert!(store.load().await.is_err());
        assert!(store.clear().await.is_err());
    }
}
