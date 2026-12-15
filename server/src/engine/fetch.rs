//! OPA-gated `fetch()` implementation for the JavaScript runtime.
//!
//! Uses a deno_core async op (`op_fetch`) to perform truly non-blocking HTTP
//! requests. Each request is evaluated against an OPA policy before execution.
//!
//! The `fetch()` function follows the web standard Fetch API:
//! ```js
//! const resp = await fetch("https://example.com");
//! resp.ok              // boolean
//! resp.status          // number
//! resp.statusText      // string
//! resp.url             // string
//! resp.headers         // Headers object with .get(name)
//! await resp.text()    // body as string (Promise)
//! await resp.json()    // parsed JSON (Promise)
//! ```

use std::cell::RefCell;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::rc::Rc;
use std::sync::Arc;

use anyhow::Result;
use deno_core::{JsRuntime, OpState, op2};
use deno_error::JsErrorBox;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use serde::Serialize;

use super::fetch_auth::{OAuthClientCredentialsTokenSource, OAuthTokenSourceConfig};
use super::hooks::{Hook, HookChain, PostOutcome, PreOutcomeWithPostInput};
use super::native_io::{MAX_NETWORK_BODY_BYTES, NativeIoBudget, read_response_limited, run_native_io_task};
use super::opa::PolicyChain;

// ── Configuration ────────────────────────────────────────────────────────

/// Configuration for the fetch() function, including hook/policy settings.
/// Stored in deno_core's `OpState` for access from async ops.
#[derive(Clone, Debug)]
pub struct FetchConfig {
    pub hooks: Arc<HookChain>,
    // Private so callers cannot replace the client and bypass the resolver
    // that enforces the guest-network boundary.
    http_client: reqwest::Client,
    pub header_rules: Vec<HeaderRule>,
}

impl FetchConfig {
    /// Create from a full [`HookChain`] (used with `--policies-json`).
    pub fn new_with_hooks(hooks: Arc<HookChain>) -> Self {
        let http_client = build_fetch_http_client();
        Self {
            hooks,
            http_client,
            header_rules: Vec::new(),
        }
    }

    /// Create from a bare [`PolicyChain`], wrapped as the sole pre hook.
    pub fn new_with_chain(chain: Arc<PolicyChain>) -> Self {
        Self::new_with_hooks(Arc::new(HookChain::from_policy("fetch", chain)))
    }

    /// Attach header injection rules by inserting a native
    /// [`Hook::FetchHeaderInject`] into the chain — after every configured
    /// pre hook, before the policy. Injection therefore keys off the
    /// *effective* request (a hook rewrite can never carry a credential to a
    /// destination its rule doesn't match), the policy validates the headers
    /// that will actually be sent, and user hooks never see the credentials.
    ///
    /// Must be called at construction time, before the chain is shared.
    pub fn with_header_rules(mut self, rules: Vec<HeaderRule>) -> Self {
        if !rules.is_empty() {
            let chain = Arc::get_mut(&mut self.hooks)
                .expect("with_header_rules must be called before the hook chain is shared");
            if chain.has_stack() {
                chain.attach_stack_header_rules(rules.clone());
            } else {
                chain.insert_pre_before_policy(Hook::FetchHeaderInject(rules.clone()));
            }
        }
        self.header_rules = rules;
        self
    }
}

pub fn default_refresh_buffer_secs() -> u64 {
    30
}

#[derive(Clone, PartialEq, Eq)]
pub struct OAuthClientCredentialsConfig {
    pub header_name: String,
    pub token_url: String,
    pub client_id: String,
    pub client_secret: String,
    pub scope: Option<String>,
    pub refresh_buffer_secs: u64,
}

impl std::fmt::Debug for OAuthClientCredentialsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthClientCredentialsConfig")
            .field("header_name", &self.header_name)
            .field("token_url", &self.token_url)
            .field("client_id", &self.client_id)
            .field("client_secret", &"<redacted>")
            .field("scope", &self.scope)
            .field("refresh_buffer_secs", &self.refresh_buffer_secs)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HeaderInjection {
    Static {
        headers: HashMap<String, String>,
    },
    OAuthClientCredentials(OAuthClientCredentialsConfig),
}

/// A rule for injecting headers into outgoing fetch requests.
#[derive(Clone, Debug)]
pub struct HeaderRule {
    /// URL scheme this credential may be sent over. Defaults to `https`.
    scheme: String,
    /// Host to match (exact match or leading-wildcard like "*.github.com"). Case-insensitive.
    pub host: String,
    /// Effective destination port this credential may be sent to. Defaults to
    /// the standard port for `scheme` (`443` for HTTPS).
    port: u16,
    /// HTTP methods to match (e.g., ["GET", "POST"]). Empty means all methods.
    pub methods: Vec<String>,
    /// Injection strategy for matching requests.
    pub injection: HeaderInjection,
    /// For `Static` injection: whether an injected header overwrites a value the
    /// caller (sandboxed JS) already set for the same name. Defaults to `true`
    /// (the operator-declared value wins) so that server-side credential
    /// injection cannot be defeated by an SDK that pre-sets a placeholder. Set
    /// `false` to fall back to fill-only-if-absent. Has no effect on
    /// `OAuthClientCredentials` injection, which is always fill-only-if-absent.
    pub override_existing: bool,
    dynamic_auth_source: Option<Arc<OAuthClientCredentialsTokenSource>>,
}

impl HeaderRule {
    /// Token acquisition and refresh need independent decisions.
    pub fn with_oauth_hooks(mut self, hooks: Option<Arc<HookChain>>) -> Self {
        self.dynamic_auth_source = self.dynamic_auth_source
            .map(|source| Arc::new(source.with_hooks(hooks)));
        self
    }

    pub fn new(host: String, methods: Vec<String>, injection: HeaderInjection) -> Result<Self> {
        let host = require_non_empty("host", host)?;
        let injection = normalize_injection(injection)?;
        let dynamic_auth_source = build_dynamic_auth_source(&injection);

        Ok(Self {
            scheme: "https".to_string(),
            host,
            port: 443,
            methods: normalize_methods(methods),
            injection,
            override_existing: true,
            dynamic_auth_source,
        })
    }

    /// Set whether static injection overwrites a caller-provided header of the
    /// same name (builder form; default is `true`).
    pub fn with_override_existing(mut self, override_existing: bool) -> Self {
        self.override_existing = override_existing;
        self
    }

    /// Bind this rule to an explicit URL scheme and effective port. Omitting
    /// `port` selects the standard port for the scheme.
    pub fn with_origin(mut self, scheme: String, port: Option<u16>) -> Result<Self> {
        let scheme = require_non_empty("scheme", scheme)?.to_ascii_lowercase();
        let default_port = default_port_for_scheme(&scheme).ok_or_else(|| {
            anyhow::anyhow!(
                "fetch rule unsupported scheme '{}'; expected http, https, ws, or wss",
                scheme
            )
        })?;
        self.scheme = scheme;
        self.port = port.unwrap_or(default_port);
        Ok(self)
    }

    pub fn static_header(
        host: String,
        methods: Vec<String>,
        header_name: String,
        header_value: String,
    ) -> Result<Self> {
        let mut headers = HashMap::new();
        headers.insert(
            require_non_empty("header", header_name)?,
            require_non_empty("value", header_value)?,
        );
        Self::new(host, methods, HeaderInjection::Static { headers })
    }

    pub fn oauth_client_credentials(
        host: String,
        methods: Vec<String>,
        config: OAuthClientCredentialsConfig,
    ) -> Result<Self> {
        Self::new(
            host,
            methods,
            HeaderInjection::OAuthClientCredentials(config),
        )
    }

    pub fn scheme(&self) -> &str {
        &self.scheme
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn methods(&self) -> &[String] {
        &self.methods
    }

    pub fn static_headers(&self) -> Option<&HashMap<String, String>> {
        match &self.injection {
            HeaderInjection::Static { headers } => Some(headers),
            HeaderInjection::OAuthClientCredentials(_) => None,
        }
    }

    pub fn dynamic_auth(&self) -> Option<&OAuthClientCredentialsConfig> {
        match &self.injection {
            HeaderInjection::Static { .. } => None,
            HeaderInjection::OAuthClientCredentials(config) => Some(config),
        }
    }

    fn matches(
        &self,
        request_scheme: &str,
        request_host: &str,
        request_port: Option<u16>,
        request_method: &str,
    ) -> bool {
        if !self.scheme.eq_ignore_ascii_case(request_scheme)
            || effective_port(request_scheme, request_port) != Some(self.port)
        {
            return false;
        }

        if !self.methods.is_empty() {
            let method_upper = request_method.to_uppercase();
            if !self.methods.iter().any(|m| m.eq_ignore_ascii_case(&method_upper)) {
                return false;
            }
        }

        let pattern = self.host.to_lowercase();
        let host = request_host.to_lowercase();

        if let Some(suffix) = pattern.strip_prefix('*') {
            // "*.github.com" matches "api.github.com" and "github.com"
            host == pattern[2..] || host.ends_with(suffix)
        } else {
            host == pattern
        }
    }
}

impl PartialEq for HeaderRule {
    fn eq(&self, other: &Self) -> bool {
        self.scheme == other.scheme
            && self.host == other.host
            && self.port == other.port
            && self.methods == other.methods
            && self.injection == other.injection
            && self.override_existing == other.override_existing
    }
}

impl Eq for HeaderRule {}

fn default_port_for_scheme(scheme: &str) -> Option<u16> {
    match scheme {
        "http" | "ws" => Some(80),
        "https" | "wss" => Some(443),
        _ => None,
    }
}

fn effective_port(scheme: &str, port: Option<u16>) -> Option<u16> {
    port.or_else(|| default_port_for_scheme(&scheme.to_ascii_lowercase()))
}

/// Check the HTTP routing authority against the origin used for credential matching.
pub(super) fn authority_matches_origin(
    authority: &str,
    scheme: &str,
    host: &str,
    port: Option<u16>,
) -> bool {
    let Some(default_port) = default_port_for_scheme(scheme) else {
        return false;
    };
    let port = port.unwrap_or(default_port);
    (port == default_port && authority.eq_ignore_ascii_case(host))
        || authority.eq_ignore_ascii_case(&format!("{host}:{port}"))
}

fn require_non_empty(field: &str, value: String) -> Result<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        anyhow::bail!("fetch rule '{}' cannot be empty", field);
    }
    Ok(trimmed.to_string())
}

fn normalize_injection(injection: HeaderInjection) -> Result<HeaderInjection> {
    match injection {
        HeaderInjection::Static { headers } => Ok(HeaderInjection::Static {
            headers: normalize_static_headers(headers)?,
        }),
        HeaderInjection::OAuthClientCredentials(config) => Ok(
            HeaderInjection::OAuthClientCredentials(normalize_oauth_config(config)?),
        ),
    }
}

fn normalize_static_headers(headers: HashMap<String, String>) -> Result<HashMap<String, String>> {
    if headers.is_empty() {
        anyhow::bail!("fetch rule static headers cannot be empty");
    }

    let mut normalized = HashMap::with_capacity(headers.len());
    let mut seen_names = HashMap::with_capacity(headers.len());

    for (header_name, header_value) in headers {
        let normalized_name = require_non_empty("header", header_name)?;
        let normalized_value = require_non_empty("value", header_value)?;
        let normalized_name_key = normalized_name.to_ascii_lowercase();

        if let Some(existing_name) = seen_names.insert(normalized_name_key, normalized_name.clone()) {
            anyhow::bail!(
                "fetch rule duplicate static header name '{}' conflicts with '{}'",
                normalized_name,
                existing_name
            );
        }

        normalized.insert(normalized_name, normalized_value);
    }

    Ok(normalized)
}

fn normalize_oauth_config(config: OAuthClientCredentialsConfig) -> Result<OAuthClientCredentialsConfig> {
    Ok(OAuthClientCredentialsConfig {
        header_name: require_non_empty("header", config.header_name)?,
        token_url: require_non_empty("token_url", config.token_url)?,
        client_id: require_non_empty("client_id", config.client_id)?,
        client_secret: require_non_empty("client_secret", config.client_secret)?,
        scope: config.scope.map(|scope| scope.trim().to_string()).filter(|scope| !scope.is_empty()),
        refresh_buffer_secs: config.refresh_buffer_secs,
    })
}

fn build_fetch_http_client() -> reqwest::Client {
    build_http_client()
        // A proxy would resolve the request hostname outside this process and
        // bypass PolicyDnsResolver's address validation and pinning.
        .no_proxy()
        .dns_resolver(Arc::new(PolicyDnsResolver))
        .build()
        .expect("Failed to create fetch HTTP client")
}

fn build_credential_http_client() -> reqwest::Client {
    // OAuth token endpoints are trusted operator configuration rather than a
    // guest-selected destination. Keep their existing resolver/proxy behavior.
    build_http_client()
        .build()
        .expect("Failed to create credential HTTP client")
}

fn build_http_client() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .retry(reqwest::retry::never())
        .timeout(std::time::Duration::from_secs(30))
        // Never auto-follow redirects: a 3xx is returned to the caller unfollowed
        // so every URL that is actually fetched has passed the policy check in
        // do_fetch. reqwest's default (follow up to 10) would fetch redirect
        // destinations below the policy layer, letting an allowed host redirect
        // to a policy-denied one and return its body.
        .redirect(reqwest::redirect::Policy::none())
}

fn build_dynamic_auth_source(
    injection: &HeaderInjection,
) -> Option<Arc<OAuthClientCredentialsTokenSource>> {
    match injection {
        HeaderInjection::Static { .. } => None,
        HeaderInjection::OAuthClientCredentials(config) => Some(Arc::new(
            OAuthClientCredentialsTokenSource::new(
                build_credential_http_client(),
                OAuthTokenSourceConfig {
                    header: config.header_name.clone(),
                    token_url: config.token_url.clone(),
                    client_id: config.client_id.clone(),
                    client_secret: config.client_secret.clone(),
                    scope: config.scope.clone(),
                    refresh_buffer_secs: config.refresh_buffer_secs,
                },
            ),
        )),
    }
}

fn sanitized_dynamic_auth_error(header_name: &str, stage: &str) -> String {
    format!(
        "dynamic credential injection failed for header '{}' during {}",
        header_name, stage
    )
}

fn normalize_methods(methods: Vec<String>) -> Vec<String> {
    methods
        .into_iter()
        .map(|method| method.trim().to_uppercase())
        .filter(|method| !method.is_empty())
        .collect()
}

/// Describe matching injected headers without resolving credentials. Even
/// remote evaluators and virtual executors only see the placeholder.
pub(super) fn credential_references(
    rules: &[HeaderRule],
    url: &url::Url,
    method: &str,
    headers: &mut HashMap<String, String>,
) -> Vec<String> {
    let host = url.host_str().unwrap_or("");
    if headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("host")
            && !authority_matches_origin(v, url.scheme(), host, url.port())
    }) {
        return Vec::new();
    }
    let mut names = Vec::new();
    for rule in rules {
        if !rule.matches(url.scheme(), host, url.port(), method) {
            continue;
        }
        let mut record = |name: &str, replace: bool| {
            let key = name.to_ascii_lowercase();
            if replace || !headers.contains_key(&key) {
                headers.insert(key.clone(), "[redacted]".into());
                names.push(key);
            }
        };
        match &rule.injection {
            HeaderInjection::Static { headers } => {
                for name in headers.keys() {
                    record(name, rule.override_existing);
                }
            }
            HeaderInjection::OAuthClientCredentials(config) => record(&config.header_name, false),
        }
    }
    names.sort();
    names.dedup();
    names
}

/// Apply header injection rules to an outgoing request's headers.
///
/// For `Static` injection the injected value overwrites a caller-provided
/// header of the same name by default (`rule.override_existing == true`), so a
/// server-side credential cannot be defeated by sandboxed JS that pre-sets a
/// placeholder for the same header. A rule built with `override_existing ==
/// false` falls back to fill-only-if-absent. `OAuthClientCredentials` injection
/// is always fill-only-if-absent (a caller-supplied value is left untouched).
pub async fn apply_header_rules(
    rules: &[HeaderRule],
    scheme: &str,
    host: &str,
    port: Option<u16>,
    method: &str,
    headers: &mut HashMap<String, String>,
) -> Result<(), String> {
    apply_header_rules_tracked(rules, scheme, host, port, method, headers).await?;
    Ok(())
}

/// One header actually inserted by [`apply_header_rules_tracked`], with the
/// index of the rule that injected it.
#[derive(Debug, Clone)]
pub struct InjectedHeader {
    pub name: String,
    pub value: String,
    pub rule: usize,
}

/// Like [`apply_header_rules`], but reports exactly which headers were
/// inserted. Fetch uses this to strip injected credentials back out when a
/// pre hook rewrites the request so the injecting rule no longer matches —
/// otherwise a credential intended for host A would ride along to host B.
pub async fn apply_header_rules_tracked(
    rules: &[HeaderRule],
    scheme: &str,
    host: &str,
    port: Option<u16>,
    method: &str,
    headers: &mut HashMap<String, String>,
) -> Result<Vec<InjectedHeader>, String> {
    if headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("host") && !authority_matches_origin(value, scheme, host, port)
    }) {
        return Ok(Vec::new());
    }
    let mut injected = Vec::new();
    for (rule_idx, rule) in rules.iter().enumerate() {
        if !rule.matches(scheme, host, port, method) {
            continue;
        }

        match &rule.injection {
            HeaderInjection::Static { headers: rule_headers } => {
                for (k, v) in rule_headers {
                    let key = k.to_ascii_lowercase();
                    let inserted = if rule.override_existing {
                        headers.insert(key.clone(), v.clone());
                        true
                    } else if headers.contains_key(&key) {
                        false
                    } else {
                        headers.insert(key.clone(), v.clone());
                        true
                    };
                    if inserted {
                        injected.push(InjectedHeader {
                            name: key,
                            value: v.clone(),
                            rule: rule_idx,
                        });
                    }
                }
            }
            HeaderInjection::OAuthClientCredentials(config) => {
                let key = config.header_name.to_ascii_lowercase();
                if headers.contains_key(&key) {
                    continue;
                }

                let source = rule.dynamic_auth_source.as_ref().ok_or_else(|| {
                    sanitized_dynamic_auth_error(&config.header_name, "source initialization")
                })?;
                let value = source
                    .authorization_header_value()
                    .await
                    .map_err(|_| sanitized_dynamic_auth_error(&config.header_name, "token acquisition"))?;
                headers.insert(key.clone(), value.clone());
                injected.push(InjectedHeader {
                    name: key,
                    value,
                    rule: rule_idx,
                });
            }
        }
    }

    Ok(injected)
}

// ── Network target validation ───────────────────────────────────────────

/// Reqwest resolver used for guest-selected fetch destinations. DNS is
/// resolved once here; every answer is validated before the exact returned
/// socket addresses are handed to reqwest's connector.
#[derive(Debug)]
pub(crate) struct PolicyDnsResolver;

impl Resolve for PolicyDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addresses = resolve_network_target(&host, 0).await.map_err(|message| {
                let error: Box<dyn std::error::Error + Send + Sync> = Box::new(
                    std::io::Error::new(std::io::ErrorKind::PermissionDenied, message),
                );
                error
            })?;
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

/// Resolve a hostname into the only socket addresses a caller may connect to.
///
/// Private/special-use IP literals remain available because the policy sees
/// that literal as the requested host and can explicitly authorize it. The
/// same applies to reserved local aliases used by the bundled policy. Ordinary
/// DNS names, however, may resolve only to public unicast addresses; rejecting
/// the complete answer set avoids resolver fallback to a prohibited address.
pub(crate) async fn resolve_network_target(
    host: &str,
    port: u16,
) -> Result<Vec<SocketAddr>, String> {
    if let Some(ip) = parse_ip_literal(host) {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }

    let addresses: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| format!("failed to resolve network target '{host}': {e}"))?
        .collect();
    validate_resolved_addresses(host, addresses)
}

fn parse_ip_literal(host: &str) -> Option<IpAddr> {
    host.strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host)
        .parse()
        .ok()
}

fn validate_resolved_addresses(
    host: &str,
    addresses: Vec<SocketAddr>,
) -> Result<Vec<SocketAddr>, String> {
    if addresses.is_empty() {
        return Err(format!("network target '{host}' resolved to no addresses"));
    }

    let host_without_dot = host.trim_end_matches('.');
    let is_localhost = host_without_dot.eq_ignore_ascii_case("localhost")
        || host_without_dot.to_ascii_lowercase().ends_with(".localhost");
    let is_docker_host = host_without_dot.eq_ignore_ascii_case("host.docker.internal");
    for address in &addresses {
        let ip = address.ip();
        let allowed = if is_localhost {
            ip.is_loopback()
        } else {
            is_docker_host || is_public_unicast(ip)
        };
        if !allowed {
            return Err(format!(
                "network target '{host}' resolved to prohibited address {ip}"
            ));
        }
    }

    // Preserve resolver preference while ensuring reqwest/h2 never receives a
    // second representation of the same socket target.
    let mut unique = Vec::with_capacity(addresses.len());
    for address in addresses {
        if !unique.contains(&address) {
            unique.push(address);
        }
    }
    Ok(unique)
}

pub(crate) fn is_public_unicast(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => is_public_ipv4(address),
        IpAddr::V6(address) => is_public_ipv6(address),
    }
}

fn is_public_ipv4(address: Ipv4Addr) -> bool {
    let [a, b, c, _] = address.octets();
    !(a == 0
        || a == 10
        || a == 127
        || (a == 100 && (64..=127).contains(&b))
        || (a == 169 && b == 254)
        || (a == 172 && (16..=31).contains(&b))
        || (a == 192 && b == 0 && c == 0)
        || (a == 192 && b == 0 && c == 2)
        || (a == 192 && b == 88 && c == 99)
        || (a == 192 && b == 168)
        || (a == 198 && (b == 18 || b == 19))
        || (a == 198 && b == 51 && c == 100)
        || (a == 203 && b == 0 && c == 113)
        || a >= 224)
}

fn is_public_ipv6(address: Ipv6Addr) -> bool {
    if let Some(address) = address.to_ipv4_mapped() {
        return is_public_ipv4(address);
    }

    let segments = address.segments();

    // DNS64's well-known prefix represents an IPv4 destination. Classify the
    // embedded address instead of rejecting legitimate public NAT64 traffic.
    if segments[..6] == [0x0064, 0xff9b, 0, 0, 0, 0] {
        return is_public_ipv4(Ipv4Addr::new(
            (segments[6] >> 8) as u8,
            segments[6] as u8,
            (segments[7] >> 8) as u8,
            segments[7] as u8,
        ));
    }

    // Public IPv6 unicast is allocated from 2000::/3. Exclude special-use
    // ranges inside it, including transition mechanisms that can encode a
    // prohibited IPv4 destination.
    (segments[0] & 0xe000) == 0x2000
        && !(segments[0] == 0x2001 && segments[1] <= 0x01ff)
        && !(segments[0] == 0x2001 && segments[1] == 0x0db8)
        && segments[0] != 0x2002
        && !(segments[0] == 0x3fff && (segments[1] & 0xf000) == 0)
}

// ── OPA policy input ─────────────────────────────────────────────────────

#[derive(Serialize)]
struct FetchPolicyInput {
    operation: &'static str,
    url: String,
    method: String,
    headers: HashMap<String, String>,
    url_parsed: UrlParsed,
}

#[derive(Serialize)]
struct UrlParsed {
    scheme: String,
    host: String,
    port: Option<u16>,
    path: String,
    query: String,
}

// ── Async deno_core op ──────────────────────────────────────────────────

/// Async op: performs an OPA-gated HTTP fetch. Called from JS via
/// `Deno.core.ops.op_fetch(url, method, headersJson, body)`.
/// Returns a JSON string with {status, statusText, url, headers, body}.
#[op2]
#[string]
async fn op_fetch(
    state: Rc<RefCell<OpState>>,
    #[string] url: String,
    #[string] method: String,
    #[string] headers_json: String,
    #[string] body: String,
) -> Result<String, JsErrorBox> {
    // Clone config from OpState before any .await (Rc is !Send).
    let (hooks, http_client, native_io_budget) = {
        let state = state.borrow();
        let config = state.try_borrow::<FetchConfig>()
            .ok_or_else(|| JsErrorBox::generic("fetch: internal error — no fetch config available"))?;
        let native_io_budget = state
            .try_borrow::<NativeIoBudget>()
            .cloned()
            .unwrap_or_else(NativeIoBudget::fallback);
        (
            config.hooks.clone(),
            config.http_client.clone(),
            native_io_budget,
        )
    };

    // Convert empty string (from JS null body) to None.
    let body = if body.is_empty() { None } else { Some(body) };

    // Spawn on a separate tokio task so deno_core's op driver only sees a
    // simple task join future. Without this, the deeply nested async state
    // machine from PolicyChain → PolicyEvaluatorKind → reqwest triggers a
    // RefCell re-entrancy panic in deno_core's FuturesUnorderedDriver on
    // some Rust toolchains (observed with stable, not nightly).
    run_native_io_task(async move {
        do_fetch(
            url,
            method,
            headers_json,
            body,
            hooks,
            http_client,
            native_io_budget,
        )
        .await
    })
    .await
    .map_err(|e| JsErrorBox::generic(format!("fetch task join error: {}", e)))?
    .map_err(|e| JsErrorBox::generic(e))
}

// ── Extension registration ──────────────────────────────────────────────

crate::engine::hooks::inventory::registered_extension!(
    fetch_ext,
    ops = [op_fetch],
);

/// Create the fetch extension for use in `RuntimeOptions::extensions`.
pub fn create_extension() -> deno_core::Extension {
    fetch_ext::init()
}

// ── Inject fetch() JS wrapper into the global scope ─────────────────────

/// Inject the `globalThis.fetch` JS wrapper. Must be called after the
/// runtime is created (with the fetch extension) but before user code runs.
pub fn inject_fetch(runtime: &mut JsRuntime) -> Result<(), String> {
    runtime
        .execute_script("<fetch-setup>", FETCH_JS_WRAPPER.to_string())
        .map_err(|e| format!("Failed to install fetch wrapper: {}", e))?;
    Ok(())
}

/// JavaScript wrapper that provides the web-standard Fetch API.
/// The async op `Deno.core.ops.op_fetch(url, method, headersJson, body)`
/// returns a Promise<string> with JSON {status, statusText, url, headers, body}.
/// This wrapper parses it into a proper Response-like object.
const FETCH_JS_WRAPPER: &str = r#"
(function() {
    function Headers(init) {
        this._map = {};
        if (init) {
            for (const key of Object.keys(init)) {
                this._map[key.toLowerCase()] = init[key];
            }
        }
    }
    Headers.prototype.get = function(name) {
        return this._map[name.toLowerCase()] || null;
    };
    Headers.prototype.has = function(name) {
        return name.toLowerCase() in this._map;
    };
    Headers.prototype.set = function(name, value) {
        this._map[name.toLowerCase()] = String(value);
    };
    Headers.prototype.append = function(name, value) {
        const key = name.toLowerCase();
        if (key in this._map) {
            this._map[key] += ', ' + String(value);
        } else {
            this._map[key] = String(value);
        }
    };
    Headers.prototype.delete = function(name) {
        delete this._map[name.toLowerCase()];
    };
    Headers.prototype.entries = function() {
        return Object.entries(this._map);
    };
    Headers.prototype.keys = function() {
        return Object.keys(this._map);
    };
    Headers.prototype.values = function() {
        return Object.values(this._map);
    };
    Headers.prototype.forEach = function(cb) {
        for (const [k, v] of Object.entries(this._map)) {
            cb(v, k, this);
        }
    };

    globalThis.fetch = async function fetch(resource, init) {
        if (typeof resource !== 'string') {
            throw new TypeError('fetch: first argument must be a URL string');
        }

        const opts = init || {};
        const method = (opts.method || 'GET').toUpperCase();
        const headers = opts.headers || {};

        // Normalize headers to plain object with lowercase keys
        const normalizedHeaders = {};
        if (headers && typeof headers === 'object') {
            if (typeof headers.entries === 'function' && headers instanceof Headers) {
                for (const [k, v] of headers.entries()) {
                    normalizedHeaders[k] = v;
                }
            } else {
                for (const key of Object.keys(headers)) {
                    normalizedHeaders[key.toLowerCase()] = String(headers[key]);
                }
            }
        }

        // Request/response bodies cross the op boundary base64-encoded so binary
        // payloads (e.g. git smart-HTTP packfiles) are preserved.
        function _b64FromBytes(bytes) {
            let bin = '';
            const CHUNK = 0x8000;
            for (let i = 0; i < bytes.length; i += CHUNK) {
                bin += String.fromCharCode.apply(null, bytes.subarray(i, i + CHUNK));
            }
            return btoa(bin);
        }
        function _bytesFromB64(b64) {
            const bin = atob(b64 || '');
            const out = new Uint8Array(bin.length);
            for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i) & 0xff;
            return out;
        }

        let body = "";
        if (opts.body !== undefined && opts.body !== null) {
            let bytes;
            if (typeof FormData !== 'undefined' && opts.body instanceof FormData) {
                // _serialize returns a latin1 byte-string (file parts come
                // straight from Blob._data); TextEncoder would re-encode every
                // byte >= 0x80 and corrupt binary uploads.
                const serialized = opts.body._serialize();
                bytes = new Uint8Array(serialized.body.length);
                for (let i = 0; i < serialized.body.length; i++) {
                    bytes[i] = serialized.body.charCodeAt(i) & 0xff;
                }
                if (!('content-type' in normalizedHeaders)) {
                    normalizedHeaders['content-type'] = 'multipart/form-data; boundary=' + serialized.boundary;
                }
            } else if (opts.body instanceof Uint8Array) {
                bytes = opts.body;
            } else if (ArrayBuffer.isView(opts.body)) {
                bytes = new Uint8Array(opts.body.buffer, opts.body.byteOffset, opts.body.byteLength);
            } else if (opts.body instanceof ArrayBuffer) {
                bytes = new Uint8Array(opts.body);
            } else {
                bytes = new TextEncoder().encode(String(opts.body));
            }
            body = _b64FromBytes(bytes);
        }

        const headersJson = JSON.stringify(normalizedHeaders);

        // Async op — truly non-blocking, returns a Promise
        const rawResult = await Deno.core.ops.op_fetch(resource, method, headersJson, body);
        const result = JSON.parse(rawResult);

        // result.body is base64 (bodyEncoding: "base64"); decode once to bytes.
        const responseBytes = _bytesFromB64(result.body);
        const responseHeaders = new Headers(result.headers);
        const decodeText = function() { return new TextDecoder().decode(responseBytes); };
        const toArrayBuffer = function() {
            return responseBytes.buffer.slice(
                responseBytes.byteOffset,
                responseBytes.byteOffset + responseBytes.byteLength
            );
        };
        const mkResponse = function() {
            return {
                ok: result.status >= 200 && result.status < 300,
                status: result.status,
                statusText: result.statusText,
                url: result.url,
                headers: responseHeaders,
                redirected: result.redirected || false,
                type: 'basic',
                bodyUsed: false,
                text: function() { return Promise.resolve(decodeText()); },
                json: function() { return Promise.resolve(JSON.parse(decodeText())); },
                arrayBuffer: function() { return Promise.resolve(toArrayBuffer()); },
                bytes: function() { return Promise.resolve(new Uint8Array(responseBytes)); },
                // Built from the raw bytes, not decodeText(): a UTF-8 round-trip
                // turns every invalid sequence into U+FFFD and silently mangles
                // binary bodies (wasm, fonts, images).
                blob: function() { return Promise.resolve(new Blob([responseBytes], { type: responseHeaders.get('content-type') || '' })); },
                clone: function() { return mkResponse(); },
            };
        };
        return mkResponse();
    };
})();
"#;

// ── base64 (binary-safe body transfer over the op boundary) ─────────────
//
// Request and response bodies cross the JS↔Rust op boundary as base64 so that
// binary payloads (e.g. git's smart-HTTP packfiles) survive intact — a plain
// String body would be mangled by UTF-8 (de)coding. Standard RFC 4648 alphabet
// with padding; the JS side uses btoa/atob, which match.

const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub(crate) fn b64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_TABLE[((n >> 18) & 63) as usize] as char);
        out.push(B64_TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { B64_TABLE[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { B64_TABLE[(n & 63) as usize] as char } else { '=' });
    }
    out
}

pub(crate) fn b64_decode(s: &str) -> Result<Vec<u8>, String> {
    fn val(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut buf = 0u32;
    let mut bits = 0u32;
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    for &c in s.as_bytes() {
        match c {
            b'=' => break,
            b'\n' | b'\r' | b' ' | b'\t' => continue,
            _ => {}
        }
        let v = val(c).ok_or_else(|| "fetch: invalid base64 in body".to_string())?;
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Ok(out)
}

// ── Pure-Rust fetch implementation (no V8 types) ─────────────────────────

/// Execute a policy-gated HTTP fetch. All V8 interaction happens in the caller.
///
/// The HTTP client does not auto-follow redirects (see `build_fetch_http_client`),
/// so a 3xx response is returned to the caller as-is rather than transparently
/// fetched. This is what keeps the policy honest: every URL that is actually
/// requested passes through the check below, and a redirect to a policy-denied
/// host is never fetched. An agent that wants to follow a redirect reads the
/// `Location` header and issues a fresh `fetch()`, which gets its own policy
/// check. (Following redirects below the policy layer was the authorization
/// bypass this guards against — the authorizer would validate the reference but
/// not the destination.)
/// The request fields a pre hook may have mutated, extracted back out of the
/// effective hook-chain input.
#[derive(serde::Deserialize)]
struct EffectiveFetchInput {
    url: String,
    method: String,
    headers: HashMap<String, String>,
}

/// Recompute `url_parsed` from `url` after a pre hook mutates the input, so
/// later hooks — and the policy, which runs last — never see a stale
/// derivation.
fn normalize_fetch_input(input: &mut serde_json::Value) -> Result<(), String> {
    let url_str = input
        .get("url")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "fetch: pre hook produced an input without a string 'url'".to_string())?
        .to_string();
    let parsed = url::Url::parse(&url_str)
        .map_err(|e| format!("fetch: pre hook produced invalid URL '{}': {}", url_str, e))?;
    input["url_parsed"] = serde_json::json!({
        "scheme": parsed.scheme(),
        "host": parsed.host_str().unwrap_or(""),
        "port": parsed.port(),
        "path": parsed.path(),
        "query": parsed.query().unwrap_or(""),
    });
    Ok(())
}

/// The real fetch executor: send the effective request, return the response
/// document `{status, statusText, url, headers, body(base64), bodyEncoding,
/// redirected}`. In layered-stack mode this runs at the innermost position
/// and may be invoked more than once (a layer may retry).
async fn execute_fetch_request(
    hooks: &HookChain,
    http_client: &reqwest::Client,
    effective: serde_json::Value,
    body: Option<String>,
) -> Result<serde_json::Value, String> {
    let EffectiveFetchInput {
        url: url_str,
        method,
        mut headers,
    } = serde_json::from_value(effective.clone())
        .map_err(|e| format!("fetch: invalid effective input after pre hooks: {}", e))?;
    let url = url::Url::parse(&url_str).map_err(|e| e.to_string())?;
    let mut pending = Vec::new();
    if matches!(url.host(), Some(url::Host::Domain(_))) {
        pending.push(hooks.transport_gate(&effective, "dns").await?);
    }
    pending.push(hooks.transport_gate(&effective, "connect").await?);
    if url.scheme() == "https" {
        pending.push(hooks.transport_gate(&effective, "tls").await?);
    }
    pending.push(hooks.transport_gate(&effective, "send").await?);
    if let Some(names) = effective["credential_headers"]
        .as_array()
        .filter(|v| !v.is_empty())
    {
        let input = hooks
            .transport_gate(&effective, "attach_credentials")
            .await?;
        for name in names.iter().filter_map(|v| v.as_str()) {
            headers.remove(name);
        }
        let host = url.host_str().unwrap_or("");
        apply_header_rules(
            hooks.header_rules(),
            url.scheme(),
            host,
            url.port(),
            &method,
            &mut headers,
        )
        .await
        .map_err(|e| format!("fetch: credential injection failed for host '{host}': {e}"))?;
        hooks
            .check_post(&input, serde_json::json!({"attached":true}))
            .await?;
    }

    // Execute the HTTP request. The client is configured not to auto-follow
    // redirects, so a 3xx comes back here unfollowed.
    let mut req_builder = http_client.request(
        method
            .parse::<reqwest::Method>()
            .map_err(|e| format!("fetch: invalid method '{}': {}", method, e))?,
        &url_str,
    );

    for (k, v) in &headers {
        req_builder = req_builder.header(k.as_str(), v.as_str());
    }

    if let Some(body) = body {
        // The JS wrapper sends the request body base64-encoded so binary
        // payloads (git packfiles, etc.) are preserved.
        let body_bytes = b64_decode(&body)?;
        req_builder = req_builder.body(body_bytes);
    }

    let resp = req_builder
        .send()
        .await
        .map_err(|e| format!("fetch: request failed: {}", e))?;

    let status = resp.status().as_u16();
    for input in pending {
        hooks
            .check_post(&input, serde_json::json!({"status":status}))
            .await?;
    }
    let read = hooks.transport_gate(&effective, "read_response").await?;
    let status_text = resp
        .status()
        .canonical_reason()
        .unwrap_or("")
        .to_string();
    let final_url = resp.url().to_string();

    let resp_headers: HashMap<String, String> = resp
        .headers()
        .iter()
        .map(|(k, v)| {
            (
                k.as_str().to_string(),
                v.to_str().unwrap_or("").to_string(),
            )
        })
        .collect();

    // Stream the response under a hard byte ceiling before base64 and JSON
    // create additional copies. Binary responses still survive unchanged.
    let resp_bytes = read_response_limited(resp, MAX_NETWORK_BODY_BYTES, "response body")
        .await
        .map_err(|error| format!("fetch: {error}"))?;
    hooks
        .check_post(&read, serde_json::json!({"length":resp_bytes.len()}))
        .await?;
    let resp_body = b64_encode(&resp_bytes);

    Ok(serde_json::json!({
        "status": status,
        "statusText": status_text,
        "url": final_url,
        "headers": resp_headers,
        "body": resp_body,
        "bodyEncoding": "base64",
        // Redirects are not auto-followed, so the response is never the product
        // of a redirect this layer performed.
        "redirected": false,
    }))
}

async fn do_fetch(
    url_str: String,
    method: String,
    headers_json: String,
    body: Option<String>,
    hooks: Arc<HookChain>,
    http_client: reqwest::Client,
    native_io_budget: NativeIoBudget,
) -> Result<String, String> {
    let headers: HashMap<String, String> = serde_json::from_str(&headers_json)
        .map_err(|e| format!("fetch: invalid headers JSON: {}", e))?;

    // Parse URL into components for the hook/policy input. Header injection
    // is not applied here: it runs inside the chain as a native pre hook
    // (`Hook::FetchHeaderInject`, inserted by `with_header_rules`), after
    // every configured pre hook and before the policy — so it keys off the
    // effective request and user hooks never see operator credentials.
    let parsed_url = url::Url::parse(&url_str)
        .map_err(|e| format!("fetch: invalid URL '{}': {}", url_str, e))?;

    let url_host = parsed_url.host_str().unwrap_or("").to_string();

    let url_parsed = UrlParsed {
        scheme: parsed_url.scheme().to_string(),
        host: url_host,
        port: parsed_url.port(),
        path: parsed_url.path().to_string(),
        query: parsed_url.query().unwrap_or("").to_string(),
    };

    let policy_input = FetchPolicyInput {
        operation: "fetch",
        url: url_str.clone(),
        method: method.clone(),
        headers: headers.clone(),
        url_parsed,
    };

    // Run pre hooks, then the policy chain (as the final pre hook) over the
    // effective input.
    let input_value = serde_json::to_value(&policy_input)
        .map_err(|e| format!("fetch: failed to serialize policy input: {}", e))?;

    // Layered-stack mode: the executor is the innermost layer; layers may
    // rewrite the request, short-circuit with a synthetic response, retry,
    // or transform the response on the way back out.
    if hooks.has_stack() {
        let _native_io_permit = native_io_budget.reserve_operation("fetch").await?;
        let client = http_client.clone();
        let body = body.clone();
        let transport = hooks.clone();
        let executor: super::hooks::StackExecutor =
            Arc::new(move |effective: serde_json::Value| {
                let client = client.clone();
                let body = body.clone();
                let transport = transport.clone();
                Box::pin(async move {
                    execute_fetch_request(&transport, &client, effective, body).await
                })
                    as std::pin::Pin<
                        Box<dyn std::future::Future<Output = Result<serde_json::Value, String>> + Send>,
                    >
            });
        let output = hooks
            .run_stack_full(input_value, normalize_fetch_input, executor)
            .await?;
        return Ok(output.to_string());
    }

    let (effective, before_injection) = match hooks
        .run_pre_with_post_input(input_value, normalize_fetch_input)
        .await?
    {
        PreOutcomeWithPostInput::Allow {
            effective,
            before_injection,
        } => {
            super::hooks::verify_operation(&effective, "fetch", "fetch")?;
            (effective, before_injection)
        }
        PreOutcomeWithPostInput::Deny(deny) => {
            return Err(format!(
                "fetch {}: {} {} is not allowed",
                deny, method, url_str
            ));
        }
    };

    // Execute the request a pre hook may have rewritten.
    let _native_io_permit = native_io_budget.reserve_operation("fetch").await?;
    let post_hook_input = hooks.has_post()
        .then(|| before_injection.unwrap_or_else(|| effective.clone()));
    let result = execute_fetch_request(&hooks, &http_client, effective, body).await?;

    // Post hooks see the effective request as it stood before native credential
    // injection, plus the response. The policy and HTTP executor receive the
    // fully effective request above, but operator credentials must not cross
    // back into configured hook payloads.
    if let Some(post_hook_input) = post_hook_input {
        return match hooks.run_post(&post_hook_input, result).await? {
            PostOutcome::Allow(v) => Ok(v.to_string()),
            PostOutcome::Deny(deny) => Err(format!(
                "fetch response {}: {} {}",
                deny, method, url_str
            )),
        };
    }

    Ok(result.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Arc;

    use axum::extract::{Form, State};
    use axum::http::{HeaderMap, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use serde::Deserialize;
    use serde_json::{Value, json};

    use crate::engine::opa::{EvalMode, LocalPolicyEvaluator, PolicyEvaluatorKind};

    #[test]
    fn authority_matches_the_origin_with_its_effective_port() {
        assert!(authority_matches_origin("API.Example", "https", "api.example", None));
        assert!(authority_matches_origin("api.example:443", "https", "api.example", None));
        assert!(authority_matches_origin("[::1]:8443", "https", "[::1]", Some(8443)));
        assert!(!authority_matches_origin("api.example", "https", "api.example", Some(8443)));
        assert!(!authority_matches_origin("api.example:80", "https", "api.example", None));
        assert!(!authority_matches_origin("other.example", "https", "api.example", None));
    }

    fn rule_matches_url(rule: &HeaderRule, url: &str, method: &str) -> bool {
        let parsed = url::Url::parse(url).expect("test URL should parse");
        rule.matches(
            parsed.scheme(),
            parsed.host_str().unwrap_or(""),
            parsed.port(),
            method,
        )
    }

    fn rule_for_url(rule: HeaderRule, url: &str) -> HeaderRule {
        let parsed = url::Url::parse(url).expect("test URL should parse");
        rule
            .with_origin(parsed.scheme().to_string(), parsed.port())
            .expect("test origin should be valid")
    }

    #[derive(Clone)]
    struct TestTokenServer {
        base_url: String,
        state: TestTokenServerState,
    }

    impl TestTokenServer {
        fn token_url(&self) -> String {
            format!("{}/token", self.base_url)
        }

        async fn requests(&self) -> Vec<TestTokenRequest> {
            self.state.requests.lock().await.clone()
        }
    }

    #[derive(Clone)]
    struct TestTokenServerState {
        responses: Arc<tokio::sync::Mutex<VecDeque<TestTokenResponse>>>,
        requests: Arc<tokio::sync::Mutex<Vec<TestTokenRequest>>>,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct TestTokenResponse {
        status: StatusCode,
        body: Value,
    }

    impl TestTokenResponse {
        fn success(body: Value) -> Self {
            Self {
                status: StatusCode::OK,
                body,
            }
        }

        fn failure(status: StatusCode, body: Value) -> Self {
            Self { status, body }
        }
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    struct TestTokenRequest {
        grant_type: String,
    }

    async fn start_token_server(responses: Vec<TestTokenResponse>) -> TestTokenServer {
        async fn token_handler(
            State(state): State<TestTokenServerState>,
            Form(form): Form<HashMap<String, String>>,
        ) -> Response {
            state.requests.lock().await.push(TestTokenRequest {
                grant_type: form.get("grant_type").cloned().unwrap_or_default(),
            });

            let response = state
                .responses
                .lock()
                .await
                .pop_front()
                .unwrap_or_else(|| {
                    TestTokenResponse::failure(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        json!({"error":"no_more_responses"}),
                    )
                });

            (response.status, Json(response.body)).into_response()
        }

        let state = TestTokenServerState {
            responses: Arc::new(tokio::sync::Mutex::new(VecDeque::from(responses))),
            requests: Arc::new(tokio::sync::Mutex::new(Vec::new())),
        };

        let app = Router::new()
            .route("/token", post(token_handler))
            .with_state(state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();

        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        TestTokenServer {
            base_url: format!("http://{}", address),
            state,
        }
    }

    #[derive(Clone)]
    struct EchoServer {
        url: String,
        state: EchoServerState,
    }

    impl EchoServer {
        async fn requests(&self) -> Vec<EchoRequestRecord> {
            self.state.requests.lock().await.clone()
        }
    }

    #[derive(Clone)]
    struct EchoServerState {
        requests: Arc<tokio::sync::Mutex<Vec<EchoRequestRecord>>>,
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    struct EchoRequestRecord {
        authorization: Option<String>,
    }

    async fn start_echo_server() -> EchoServer {
        async fn echo_handler(
            State(state): State<EchoServerState>,
            headers: HeaderMap,
        ) -> impl IntoResponse {
            state.requests.lock().await.push(EchoRequestRecord {
                authorization: headers
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .map(ToOwned::to_owned),
            });

            (StatusCode::OK, Json(json!({"ok": true})))
        }

        let state = EchoServerState {
            requests: Arc::new(tokio::sync::Mutex::new(Vec::new())),
        };

        let app = Router::new()
            .route("/resource", get(echo_handler))
            .with_state(state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();

        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        EchoServer {
            url: format!("http://{}/resource", address),
            state,
        }
    }

    fn oauth_rule_for_host(host: &str, token_url: String) -> HeaderRule {
        HeaderRule::oauth_client_credentials(
            host.to_string(),
            vec![],
            OAuthClientCredentialsConfig {
                header_name: "Authorization".to_string(),
                token_url,
                client_id: "client-id".to_string(),
                client_secret: "client-secret".to_string(),
                scope: Some("read:all".to_string()),
                refresh_buffer_secs: 0,
            },
        )
        .expect("rule should be valid")
        .with_oauth_hooks(Some(crate::engine::fetch_auth::test_hooks()))
    }

    fn wrap(chain: Arc<PolicyChain>) -> Arc<crate::engine::hooks::HookChain> {
        Arc::new(crate::engine::hooks::HookChain::from_policy("fetch", chain))
    }

    /// Like `wrap`, with header injection installed as the native pre hook —
    /// the same shape `FetchConfig::with_header_rules` produces.
    fn wrap_with_rules(
        chain: Arc<PolicyChain>,
        rules: Vec<HeaderRule>,
    ) -> Arc<crate::engine::hooks::HookChain> {
        let mut hc = crate::engine::hooks::HookChain::from_policy("fetch", chain);
        hc.insert_pre_before_policy(Hook::FetchHeaderInject(rules));
        Arc::new(hc)
    }

    fn allow_when_authorization_matches(expected: &str) -> Arc<PolicyChain> {
        let tempdir = tempfile::tempdir().expect("tempdir should be created");
        let policy_path = tempdir.path().join("fetch.rego");
        std::fs::write(
            &policy_path,
            format!(
                r#"
package mcp.fetch

default allow := false

allow if {{
  input.headers.authorization == "{expected}"
}}
"#
            ),
        )
        .expect("rego policy should be written");

        let evaluator = LocalPolicyEvaluator::from_file(&policy_path, "data.mcp.fetch.allow".to_string())
            .expect("local policy evaluator should be created");

        Arc::new(PolicyChain::new(
            vec![PolicyEvaluatorKind::Local(evaluator)],
            EvalMode::All,
        ))
    }

    #[derive(Debug, Deserialize)]
    struct FetchResponseBody {
        ok: bool,
    }

    #[test]
    fn test_header_rule_new_rejects_empty_host() {
        let err = HeaderRule::new(
            "   ".to_string(),
            vec![],
            HeaderInjection::Static {
                headers: HashMap::from([("authorization".into(), "Bearer tok".into())]),
            },
        )
        .expect_err("blank host should fail");

        assert!(err.to_string().contains("'host' cannot be empty"));
    }

    #[test]
    fn test_header_rule_static_header_rejects_empty_name() {
        let err = HeaderRule::static_header(
            "example.com".to_string(),
            vec![],
            "   ".to_string(),
            "Bearer tok".to_string(),
        )
        .expect_err("blank header name should fail");

        assert!(err.to_string().contains("'header' cannot be empty"));
    }

    #[test]
    fn test_header_rule_oauth_client_credentials_rejects_blank_required_fields() {
        let err = HeaderRule::oauth_client_credentials(
            "example.com".to_string(),
            vec![],
            OAuthClientCredentialsConfig {
                header_name: "Authorization".to_string(),
                token_url: " ".to_string(),
                client_id: "abc".to_string(),
                client_secret: "xyz".to_string(),
                scope: None,
                refresh_buffer_secs: 30,
            },
        )
        .expect_err("blank token_url should fail");

        assert!(err.to_string().contains("'token_url' cannot be empty"));
    }

    #[test]
    fn test_header_rule_new_rejects_empty_static_headers_map() {
        let err = HeaderRule::new(
            "example.com".to_string(),
            vec![],
            HeaderInjection::Static {
                headers: HashMap::new(),
            },
        )
        .expect_err("empty static headers map should fail");

        assert!(err.to_string().contains("static headers cannot be empty"));
    }

    #[test]
    fn test_header_rule_new_rejects_blank_static_header_value() {
        let err = HeaderRule::new(
            "example.com".to_string(),
            vec![],
            HeaderInjection::Static {
                headers: HashMap::from([("authorization".into(), "   ".into())]),
            },
        )
        .expect_err("blank static header value should fail");

        assert!(err.to_string().contains("'value' cannot be empty"));
    }

    #[test]
    fn test_header_rule_new_rejects_case_variant_duplicate_static_headers() {
        let err = HeaderRule::new(
            "example.com".to_string(),
            vec![],
            HeaderInjection::Static {
                headers: HashMap::from([
                    ("Authorization".into(), "Bearer one".into()),
                    ("authorization".into(), "Bearer two".into()),
                ]),
            },
        )
        .expect_err("case-variant duplicate headers should fail");

        assert!(err.to_string().contains("duplicate static header name"));
    }

    #[test]
    fn test_header_rule_oauth_client_credentials_trims_required_fields() {
        let rule = HeaderRule::oauth_client_credentials(
            " example.com ".to_string(),
            vec![" get ".to_string()],
            OAuthClientCredentialsConfig {
                header_name: " Authorization ".to_string(),
                token_url: " https://issuer/token ".to_string(),
                client_id: " abc ".to_string(),
                client_secret: " xyz ".to_string(),
                scope: Some("read:all".to_string()),
                refresh_buffer_secs: 30,
            },
        )
        .expect("required auth fields should be trimmed");

        let auth = rule.dynamic_auth().expect("dynamic auth expected");
        assert_eq!(rule.host, "example.com");
        assert_eq!(rule.methods(), &["GET".to_string()]);
        assert_eq!(auth.header_name, "Authorization");
        assert_eq!(auth.token_url, "https://issuer/token");
        assert_eq!(auth.client_id, "abc");
        assert_eq!(auth.client_secret, "xyz");
    }

    #[test]
    fn test_header_rule_exact_host_match() {
        let rule = HeaderRule::new(
            "api.github.com".to_string(),
            vec![],
            HeaderInjection::Static {
                headers: HashMap::from([("authorization".into(), "Bearer tok".into())]),
            },
        )
        .expect("rule should be valid");
        assert!(rule_matches_url(&rule, "https://api.github.com", "GET"));
        assert!(rule_matches_url(&rule, "https://api.github.com", "POST"));
        assert!(!rule_matches_url(&rule, "https://other.github.com", "GET"));
        assert!(!rule_matches_url(&rule, "https://github.com", "GET"));
    }

    #[test]
    fn test_header_rule_wildcard_host_match() {
        let rule = HeaderRule::new(
            "*.github.com".to_string(),
            vec![],
            HeaderInjection::Static {
                headers: HashMap::from([("authorization".into(), "Bearer tok".into())]),
            },
        )
        .expect("rule should be valid");
        assert!(rule_matches_url(&rule, "https://api.github.com", "GET"));
        assert!(rule_matches_url(&rule, "https://github.com", "GET"));
        assert!(rule_matches_url(&rule, "https://sub.api.github.com", "GET"));
        assert!(!rule_matches_url(&rule, "https://github.org", "GET"));
        assert!(!rule_matches_url(&rule, "http://api.github.com", "GET"));
        assert!(!rule_matches_url(&rule, "https://api.github.com:8443", "GET"));
    }

    #[test]
    fn test_header_rule_case_insensitive_host() {
        let rule = HeaderRule::new(
            "API.GitHub.COM".to_string(),
            vec![],
            HeaderInjection::Static {
                headers: HashMap::from([("authorization".into(), "Bearer tok".into())]),
            },
        )
        .expect("rule should be valid");
        assert!(rule_matches_url(&rule, "https://api.github.com", "GET"));
        assert!(rule_matches_url(&rule, "https://API.GITHUB.COM", "GET"));
    }

    #[test]
    fn test_header_rule_method_filter() {
        let rule = HeaderRule::new(
            "example.com".to_string(),
            vec!["GET".to_string(), "POST".to_string()],
            HeaderInjection::Static {
                headers: HashMap::from([("authorization".into(), "Bearer tok".into())]),
            },
        )
        .expect("rule should be valid");
        assert!(rule_matches_url(&rule, "https://example.com", "GET"));
        assert!(rule_matches_url(&rule, "https://example.com", "post"));
        assert!(!rule_matches_url(&rule, "https://example.com", "DELETE"));
    }

    #[test]
    fn test_header_rule_empty_methods_matches_all() {
        let rule = HeaderRule::new(
            "example.com".to_string(),
            vec![],
            HeaderInjection::Static {
                headers: HashMap::from([("authorization".into(), "Bearer tok".into())]),
            },
        )
        .expect("rule should be valid");
        assert!(rule_matches_url(&rule, "https://example.com", "GET"));
        assert!(rule_matches_url(&rule, "https://example.com", "POST"));
        assert!(rule_matches_url(&rule, "https://example.com", "DELETE"));
        assert!(rule_matches_url(&rule, "https://example.com", "PATCH"));
    }

    #[test]
    fn test_header_rule_defaults_to_https_origin() {
        let rule = HeaderRule::static_header(
            "api.example.com".to_string(),
            vec![],
            "authorization".to_string(),
            "Bearer tok".to_string(),
        )
        .expect("rule should be valid");

        assert_eq!(rule.scheme, "https");
        assert_eq!(rule.port, 443);
        assert!(rule_matches_url(&rule, "https://api.example.com", "GET"));
        assert!(rule_matches_url(&rule, "https://api.example.com:443", "GET"));
        assert!(!rule_matches_url(&rule, "http://api.example.com", "GET"));
        assert!(!rule_matches_url(&rule, "https://api.example.com:8443", "GET"));
    }

    #[test]
    fn test_header_rule_allows_explicit_non_default_origin() {
        let rule = HeaderRule::static_header(
            "127.0.0.1".to_string(),
            vec![],
            "authorization".to_string(),
            "Bearer tok".to_string(),
        )
        .expect("rule should be valid")
        .with_origin("http".to_string(), Some(8080))
        .expect("explicit HTTP origin should be valid");

        assert!(rule_matches_url(&rule, "http://127.0.0.1:8080", "GET"));
        assert!(!rule_matches_url(&rule, "http://127.0.0.1", "GET"));
        assert!(!rule_matches_url(&rule, "https://127.0.0.1:8080", "GET"));
    }

    #[test]
    fn test_header_rule_rejects_unsupported_scheme() {
        let error = HeaderRule::static_header(
            "api.example.com".to_string(),
            vec![],
            "authorization".to_string(),
            "Bearer tok".to_string(),
        )
        .expect("rule should be valid")
        .with_origin("ftp".to_string(), None)
        .expect_err("unsupported credential transport should fail");

        assert!(error.to_string().contains("unsupported scheme"));
    }

    #[test]
    fn test_dns_answers_reject_non_public_and_mixed_targets() {
        for address in [
            "127.0.0.1:80",
            "10.0.0.1:80",
            "169.254.169.254:80",
            "224.0.0.1:80",
            "[::1]:80",
            "[fc00::1]:80",
            "[fe80::1]:80",
            "[::ffff:127.0.0.1]:80",
            "[64:ff9b::7f00:1]:80",
        ] {
            let error = validate_resolved_addresses(
                "allowed.example",
                vec![address.parse().expect("test address should parse")],
            )
            .expect_err("a DNS name must not resolve to a non-public address");
            assert!(error.contains("prohibited address"), "unexpected error: {error}");
        }

        let error = validate_resolved_addresses(
            "allowed.example",
            vec![
                "93.184.216.34:443".parse().unwrap(),
                "10.0.0.1:443".parse().unwrap(),
            ],
        )
        .expect_err("one private fallback must reject the complete DNS answer set");
        assert!(error.contains("10.0.0.1"));
    }

    #[test]
    fn test_dns_answers_preserve_public_and_explicit_local_targets() {
        let public = vec![
            "93.184.216.34:443".parse().unwrap(),
            "[2606:2800:220:1:248:1893:25c8:1946]:443"
                .parse()
                .unwrap(),
        ];
        assert_eq!(
            validate_resolved_addresses("allowed.example", public.clone()).unwrap(),
            public
        );

        let loopback = vec!["127.0.0.1:4010".parse().unwrap()];
        assert_eq!(
            validate_resolved_addresses("host.docker.internal", loopback.clone()).unwrap(),
            loopback
        );
        assert!(validate_resolved_addresses("service.localhost", loopback).is_ok());
        let other = vec!["192.0.2.1:4010".parse().unwrap()];
        assert!(validate_resolved_addresses("service.LOCALHOST.", other).is_err());
    }

    #[tokio::test]
    async fn test_ip_literal_is_pinned_without_dns_classification() {
        assert_eq!(
            resolve_network_target("127.0.0.1", 4010).await.unwrap(),
            vec!["127.0.0.1:4010".parse().unwrap()]
        );
        assert_eq!(
            resolve_network_target("[::1]", 4010).await.unwrap(),
            vec!["[::1]:4010".parse().unwrap()]
        );
    }

    #[tokio::test]
    async fn test_apply_header_rules_injects_when_absent() {
        let rules = vec![HeaderRule::new(
            "example.com".to_string(),
            vec![],
            HeaderInjection::Static {
                headers: HashMap::from([("authorization".into(), "Bearer injected".into())]),
            },
        )
        .expect("rule should be valid")];
        let mut headers = HashMap::new();
        apply_header_rules(&rules, "https", "example.com", None, "GET", &mut headers)
            .await
            .expect("rule application should succeed");
        assert_eq!(headers["authorization"], "Bearer injected");
    }

    #[tokio::test]
    async fn test_apply_header_rules_static_overwrites_caller_value_by_default() {
        // Default override_existing == true: the injected (operator-declared)
        // value wins over a value the caller pre-set for the same header. This
        // is what keeps server-side credential injection from being defeated by
        // an SDK that sets a placeholder for the same header name.
        let rules = vec![HeaderRule::new(
            "example.com".to_string(),
            vec![],
            HeaderInjection::Static {
                headers: HashMap::from([("authorization".into(), "Bearer injected".into())]),
            },
        )
        .expect("rule should be valid")];
        let mut headers = HashMap::new();
        headers.insert("authorization".to_string(), "Bearer placeholder".to_string());
        apply_header_rules(&rules, "https", "example.com", None, "GET", &mut headers)
            .await
            .expect("rule application should succeed");
        assert_eq!(headers["authorization"], "Bearer injected");
    }

    #[tokio::test]
    async fn test_apply_header_rules_static_preserves_caller_value_when_override_disabled() {
        // override_existing == false restores the fill-only-if-absent behavior:
        // a caller-provided value for the same header is left untouched.
        let rules = vec![HeaderRule::new(
            "example.com".to_string(),
            vec![],
            HeaderInjection::Static {
                headers: HashMap::from([("authorization".into(), "Bearer injected".into())]),
            },
        )
        .expect("rule should be valid")
        .with_override_existing(false)];
        let mut headers = HashMap::new();
        headers.insert("authorization".to_string(), "Bearer user-provided".to_string());
        apply_header_rules(&rules, "https", "example.com", None, "GET", &mut headers)
            .await
            .expect("rule application should succeed");
        assert_eq!(headers["authorization"], "Bearer user-provided");
    }

    #[tokio::test]
    async fn test_apply_header_rules_no_match() {
        let rules = vec![HeaderRule::new(
            "example.com".to_string(),
            vec!["POST".to_string()],
            HeaderInjection::Static {
                headers: HashMap::from([("authorization".into(), "Bearer tok".into())]),
            },
        )
        .expect("rule should be valid")];
        let mut headers = HashMap::new();

        // Host mismatch
        apply_header_rules(&rules, "https", "other.com", None, "POST", &mut headers)
            .await
            .expect("host mismatch should not fail");
        assert!(headers.is_empty());

        // Method mismatch
        apply_header_rules(&rules, "https", "example.com", None, "GET", &mut headers)
            .await
            .expect("method mismatch should not fail");
        assert!(headers.is_empty());

        headers.insert("Host".into(), "other.example".into());
        apply_header_rules(&rules, "https", "example.com", None, "POST", &mut headers)
            .await
            .expect("a request with a different routing authority remains uncredentialed");
        assert!(!headers.contains_key("authorization"));
    }

    #[tokio::test]
    async fn test_apply_header_rules_multiple_headers() {
        let rules = vec![HeaderRule::new(
            "example.com".to_string(),
            vec![],
            HeaderInjection::Static {
                headers: HashMap::from([
                    ("authorization".into(), "Bearer tok".into()),
                    ("x-custom".into(), "custom-value".into()),
                ]),
            },
        )
        .expect("rule should be valid")];
        let mut headers = HashMap::new();
        apply_header_rules(&rules, "https", "example.com", None, "GET", &mut headers)
            .await
            .expect("rule application should succeed");
        assert_eq!(headers["authorization"], "Bearer tok");
        assert_eq!(headers["x-custom"], "custom-value");
    }

    #[tokio::test]
    async fn test_apply_header_rules_injects_dynamic_auth_when_absent() {
        let token_server = start_token_server(vec![TestTokenResponse::success(json!({
            "access_token": "dynamic-token",
            "token_type": "Bearer",
            "expires_in": 3600
        }))])
        .await;
        let rules = vec![oauth_rule_for_host("example.com", token_server.token_url())];
        let mut headers = HashMap::new();

        apply_header_rules(&rules, "https", "example.com", None, "GET", &mut headers)
            .await
            .expect("dynamic auth should be injected");

        assert_eq!(headers["authorization"], "Bearer dynamic-token");
        assert_eq!(
            token_server.requests().await,
            vec![TestTokenRequest {
                grant_type: "client_credentials".to_string(),
            }]
        );
    }

    #[tokio::test]
    async fn test_apply_header_rules_skips_dynamic_injection_when_user_header_exists() {
        let token_server = start_token_server(vec![TestTokenResponse::success(json!({
            "access_token": "dynamic-token",
            "token_type": "Bearer",
            "expires_in": 3600
        }))])
        .await;
        let rules = vec![oauth_rule_for_host("example.com", token_server.token_url())];
        let mut headers = HashMap::from([(
            "authorization".to_string(),
            "Bearer user-provided".to_string(),
        )]);

        apply_header_rules(&rules, "https", "example.com", None, "GET", &mut headers)
            .await
            .expect("user-provided authorization should win");

        assert_eq!(headers["authorization"], "Bearer user-provided");
        assert!(token_server.requests().await.is_empty());
    }

    #[tokio::test]
    async fn test_do_fetch_applies_dynamic_auth_before_policy_evaluation() {
        let token_server = start_token_server(vec![TestTokenResponse::success(json!({
            "access_token": "policy-token",
            "token_type": "Bearer",
            "expires_in": 3600
        }))])
        .await;
        let echo_server = start_echo_server().await;
        let policy_chain = wrap_with_rules(
            allow_when_authorization_matches("[redacted]"),
            vec![rule_for_url(
                oauth_rule_for_host("127.0.0.1", token_server.token_url()),
                &echo_server.url,
            )],
        );

        let response = do_fetch(
            echo_server.url.clone(),
            "GET".to_string(),
            "{}".to_string(),
            None,
            policy_chain,
            reqwest::Client::new(),
            NativeIoBudget::default(),
        )
        .await
        .expect("fetch should succeed when policy sees injected auth");

        // The response body is base64-encoded (binary-safe op boundary); decode
        // it before parsing the echo server's JSON.
        let response_value: serde_json::Value =
            serde_json::from_str(&response).expect("response JSON should parse");
        let body_b64 = response_value
            .get("body")
            .and_then(Value::as_str)
            .expect("response body should exist");
        let body_bytes = super::b64_decode(body_b64).expect("response body should base64-decode");
        let payload: FetchResponseBody =
            serde_json::from_slice(&body_bytes).expect("response body JSON should parse");

        assert!(payload.ok);
        assert_eq!(
            echo_server.requests().await,
            vec![EchoRequestRecord {
                authorization: Some("Bearer policy-token".to_string()),
            }]
        );
    }

    #[tokio::test]
    async fn test_do_fetch_reports_host_when_dynamic_auth_fails() {
        let token_server = start_token_server(vec![TestTokenResponse::failure(
            StatusCode::BAD_REQUEST,
            json!({
                "error":"invalid_client",
                "access_token":"server-access-token",
                "refresh_token":"server-refresh-token",
                "detail":"client-secret should never surface"
            }),
        )])
        .await;

        let err = do_fetch(
            "http://example.com/resource".to_string(),
            "GET".to_string(),
            "{}".to_string(),
            None,
            wrap_with_rules(
                Arc::new(PolicyChain::allow_all()),
                vec![oauth_rule_for_host("example.com", token_server.token_url())
                    .with_origin("http".to_string(), None)
                    .expect("explicit HTTP origin should be valid")],
            ),
            reqwest::Client::new(),
            NativeIoBudget::default(),
        )
        .await
        .expect_err("dynamic auth failure should bubble up");

        assert!(err.contains("host 'example.com'"), "unexpected error: {err}");
        assert!(err.contains("credential injection failed"), "unexpected error: {err}");
        assert!(err.contains("header 'Authorization'"), "unexpected error: {err}");
        assert!(err.contains("token acquisition"), "unexpected error: {err}");
        assert!(!err.contains("client-secret"), "secret leaked in error: {err}");
        assert!(!err.contains("invalid_client"), "endpoint body leaked in error: {err}");
        assert!(
            !err.contains("server-access-token"),
            "access token leaked in error: {err}"
        );
        assert!(
            !err.contains("server-refresh-token"),
            "refresh token leaked in error: {err}"
        );
    }

    #[tokio::test]
    async fn test_do_fetch_sends_multipart_body() {
        #[derive(Clone)]
        struct MultipartState {
            requests: Arc<tokio::sync::Mutex<Vec<(String, String)>>>,
        }

        async fn multipart_handler(
            State(state): State<MultipartState>,
            headers: HeaderMap,
            body: axum::body::Bytes,
        ) -> impl IntoResponse {
            let ct = headers
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            let body_str = String::from_utf8_lossy(&body).to_string();
            state.requests.lock().await.push((ct, body_str));
            (StatusCode::OK, Json(json!({"received": true})))
        }

        let state = MultipartState {
            requests: Arc::new(tokio::sync::Mutex::new(Vec::new())),
        };

        let app = Router::new()
            .route("/upload", post(multipart_handler))
            .with_state(state.clone());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let url = format!("http://{}/upload", addr);
        let boundary = "----TestBoundary123";
        let body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"f\"; filename=\"test.txt\"\r\nContent-Type: text/plain\r\n\r\nhello world\r\n--{boundary}--\r\n"
        );
        let ct = format!("multipart/form-data; boundary={boundary}");
        let headers_json = serde_json::json!({"content-type": ct}).to_string();

        let resp = do_fetch(
            url,
            "POST".to_string(),
            headers_json,
            // do_fetch expects the request body base64-encoded (binary-safe).
            Some(super::b64_encode(body.as_bytes())),
            wrap(Arc::new(PolicyChain::allow_all())),
            reqwest::Client::new(),
            NativeIoBudget::default(),
        )
        .await
        .expect("multipart fetch should succeed");

        let parsed: Value = serde_json::from_str(&resp).unwrap();
        assert_eq!(parsed["status"], 200);

        let reqs = state.requests.lock().await;
        assert_eq!(reqs.len(), 1);
        assert!(reqs[0].0.starts_with("multipart/form-data; boundary="));
        assert!(reqs[0].1.contains("hello world"));
        assert!(reqs[0].1.contains("name=\"f\""));
        assert!(reqs[0].1.contains("filename=\"test.txt\""));
    }

    // ── Article case #3: authorization logic gap (SQL-authorizer bypass) ────
    //
    // Check Point's "When Agentic Glue Melts" (2026) escalated through a SQL
    // authorizer that "validates the tables a query references, but not the
    // destination name of a rename" — the authorizer covered the obvious path
    // to the protected resource but not a second path that reached the same
    // place. mcp-v8's authorizer is the OPA/Rego `PolicyChain` gating `fetch()`.
    //
    // These tests cover that class for fetch():
    //   * a directly-denied host is blocked before any network call, and
    //   * a redirect from an allowed host to a denied host is NOT auto-followed,
    //     so the denied destination is never fetched and its body can't leak.
    //     The client does not follow redirects (build_fetch_http_client uses
    //     redirect::Policy::none()); a 3xx is returned unfollowed, and an agent
    //     that wants to follow issues a fresh, independently policy-checked
    //     fetch().

    /// Build a policy chain that allows a fetch only when its destination port
    /// equals `port`. A port no server is bound to (e.g. 0) yields a default-deny
    /// policy; any other URL — including a redirect target on a different port —
    /// is denied.
    fn policy_allowing_only_port(port: u16) -> Arc<PolicyChain> {
        let dir = tempfile::tempdir().expect("tempdir should be created");
        let path = dir.path().join("fetch.rego");
        std::fs::write(
            &path,
            format!(
                "package mcp.fetch\n\ndefault allow := false\n\nallow if {{ input.url_parsed.port == {port} }}\n"
            ),
        )
        .expect("rego policy should be written");
        // from_file loads the policy source at construction, so the temp file
        // is no longer needed once the evaluator exists.
        let evaluator = LocalPolicyEvaluator::from_file(&path, "data.mcp.fetch.allow".to_string())
            .expect("local policy evaluator should be created");
        Arc::new(PolicyChain::new(
            vec![PolicyEvaluatorKind::Local(evaluator)],
            EvalMode::All,
        ))
    }

    /// The authorizer works for the direct path: a request to a host the policy
    /// forbids is rejected in `do_fetch` before the HTTP request is issued, so
    /// the denied server never receives a connection.
    #[tokio::test]
    async fn test_do_fetch_denies_direct_request_to_disallowed_host() {
        let echo = start_echo_server().await;

        // No real port equals 0, so this policy denies every request.
        let policy = wrap(policy_allowing_only_port(0));

        let err = do_fetch(
            echo.url.clone(),
            "GET".to_string(),
            "{}".to_string(),
            None,
            policy,
            reqwest::Client::new(),
            NativeIoBudget::default(),
        )
        .await
        .expect_err("a policy-denied host must be rejected");

        assert!(err.contains("denied by policy"), "unexpected error: {err}");
        assert!(
            echo.requests().await.is_empty(),
            "a policy-denied request must never reach the network"
        );
    }

    /// Regression for the direct analog of the article's SQL-authorizer bypass:
    /// a redirect from an allowed host to a policy-denied host must not disclose
    /// the denied host's body.
    ///
    /// Because the fetch client never auto-follows redirects, the allowed host's
    /// 3xx is returned to the caller unfollowed — the denied destination is never
    /// contacted, so its body can't leak. An agent that wants to follow reads the
    /// `Location` header and issues a fresh `fetch()`, which gets its own policy
    /// check.
    #[tokio::test]
    async fn test_do_fetch_does_not_follow_redirect_to_denied_host() {
        use axum::response::Redirect;
        use std::sync::atomic::{AtomicUsize, Ordering};

        const SECRET: &str = "TOP-SECRET-FROM-DENIED-HOST";

        // Denied host: serves a secret at /secret and counts hits, so we can
        // prove it is never contacted.
        let denied_hits = Arc::new(AtomicUsize::new(0));
        async fn secret_handler(State(hits): State<Arc<AtomicUsize>>) -> impl IntoResponse {
            hits.fetch_add(1, Ordering::SeqCst);
            (StatusCode::OK, SECRET)
        }
        let denied_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let denied_addr = denied_listener.local_addr().unwrap();
        let secret_url = format!("http://{}/secret", denied_addr);
        {
            let hits = denied_hits.clone();
            tokio::spawn(async move {
                let app = Router::new()
                    .route("/secret", get(secret_handler))
                    .with_state(hits);
                axum::serve(denied_listener, app).await.unwrap();
            });
        }

        // Allowed host: 307-redirects /start to the denied host's /secret.
        async fn redirect_handler(State(target): State<String>) -> Redirect {
            Redirect::temporary(&target)
        }
        let allowed_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let allowed_addr = allowed_listener.local_addr().unwrap();
        let start_url = format!("http://{}/start", allowed_addr);
        {
            let secret_url = secret_url.clone();
            tokio::spawn(async move {
                let app = Router::new()
                    .route("/start", get(redirect_handler))
                    .with_state(secret_url);
                axum::serve(allowed_listener, app).await.unwrap();
            });
        }

        // Allow only the allowed host's port.
        let policy = wrap(policy_allowing_only_port(allowed_addr.port()));

        let response = do_fetch(
            start_url,
            "GET".to_string(),
            "{}".to_string(),
            None,
            policy,
            // Production client — does not auto-follow redirects.
            super::build_fetch_http_client(),
            NativeIoBudget::default(),
        )
        .await
        .expect("fetching the allowed host should succeed; the redirect is returned unfollowed");

        let v: Value = serde_json::from_str(&response).expect("response JSON should parse");

        // The redirect comes back as-is: a 3xx, flagged not-redirected, with the
        // Location header intact for a caller that wants to follow it manually.
        assert_eq!(v["status"], 307, "the 3xx should be returned unfollowed, got: {v}");
        assert_eq!(v["redirected"], false, "do_fetch must not auto-follow redirects");
        assert_eq!(
            v["headers"]["location"].as_str().unwrap_or(""),
            secret_url,
            "the Location header should be preserved for manual following"
        );

        // The denied destination's body must not be present, and it must never
        // have been contacted.
        let body_bytes = super::b64_decode(v["body"].as_str().unwrap_or("")).expect("decode body");
        let body = String::from_utf8_lossy(&body_bytes);
        assert!(!body.contains(SECRET), "denied host body must not leak, got: {body}");
        assert_eq!(
            denied_hits.load(Ordering::SeqCst),
            0,
            "the policy-denied redirect destination must never be contacted"
        );
    }

    #[test]
    fn test_b64_round_trips_binary() {
        // Every byte value must survive the base64 round-trip used to carry
        // fetch request/response bodies across the op boundary.
        let all_bytes: Vec<u8> = (0u16..=255).map(|b| b as u8).collect();
        assert_eq!(
            super::b64_decode(&super::b64_encode(&all_bytes)).expect("decode"),
            all_bytes
        );
        // Exercise every padding case (len % 3 == 0/1/2) and empty input.
        for n in [0usize, 1, 2, 3, 4, 5, 100, 255] {
            let d: Vec<u8> = (0..n).map(|i| (i * 31 + 7) as u8).collect();
            assert_eq!(
                super::b64_decode(&super::b64_encode(&d)).unwrap(),
                d,
                "round-trip failed for len {n}"
            );
        }
    }
}
