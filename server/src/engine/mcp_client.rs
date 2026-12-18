//! MCP client manager for programmatic tool calling from JavaScript.
//!
//! Connects to external MCP servers at startup (via stdio, SSE, or HTTP
//! transports) and exposes their tools to JS code through a `globalThis.mcp`
//! object. Follows the same deno_core op pattern as `fetch.rs`.
//!
//! JS API:
//! ```js
//! mcp.servers                              // string[] — connected server names
//! mcp.listTools("server")                  // [{server, name, description, inputSchema}, ...]
//! mcp.listTools()                          // all tools from all servers
//! await mcp.callTool("server", "tool", {}) // {content: [...], isError: false} — throws McpToolError on error
//! ```

use crate::bootstrap::ProxyConfig;
use crate::mcp_proxy::ProxyState;
use crate::service_io::ServiceIo;
use serde_json::json;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
#[cfg(test)]
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use deno_core::{JsRuntime, OpState, op2};
use deno_error::JsErrorBox;
use serde::{Deserialize, Serialize};

use rmcp::RoleClient;
use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock, Tool};
use rmcp::service::RunningService;

mod lifecycle;
#[cfg(test)]
use lifecycle::CheckedTransport;
use lifecycle::{Catalog, ServerConn, connect_one};
pub(crate) use lifecycle::{
    EventHeaders, Isolated, LegacyFeed, ProxySource, WatchState, transport_failed,
};

// ── Configuration ────────────────────────────────────────────────────────

pub use super::mcp_oauth::{OAuthEndpoint, OAuthOrigin, OAuthTrustedOrigin};

/// Authentication configuration for HTTP-based MCP server connections.
///
/// Bearer credentials require an HTTP source. For backwards compatibility,
/// stdio ignores the legacy browser OAuth setting with a warning.
#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpServerAuth {
    /// Read a raw token from the host environment on each HTTP connection.
    Bearer { bearer_env: String },
    /// Interactive browser OAuth 2.1 authorization-code flow configuration.
    OauthBrowser {
        #[serde(default)]
        scope: Option<Vec<String>>,
        #[serde(default)]
        client_id: Option<String>,
        #[serde(default)]
        client_secret: Option<String>,
        #[serde(default)]
        authorization_server: Option<String>,
        /// Exact exceptions to the same-origin rule, scoped to this upstream.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        trusted_origins: Vec<OAuthTrustedOrigin>,
        #[serde(default)]
        redirect_port: Option<u16>,
        #[serde(default)]
        token_cache: Option<String>,
    },
}

impl std::fmt::Debug for McpServerAuth {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bearer { .. } => formatter.write_str("Bearer { .. }"),
            Self::OauthBrowser {
                scope,
                client_id,
                client_secret,
                authorization_server,
                trusted_origins,
                redirect_port,
                token_cache,
            } => formatter
                .debug_struct("OauthBrowser")
                .field("scope", scope)
                .field("client_id", client_id)
                .field(
                    "client_secret",
                    &client_secret.as_ref().map(|_| "[REDACTED]"),
                )
                .field("authorization_server", authorization_server)
                .field("trusted_origins", trusted_origins)
                .field("redirect_port", redirect_port)
                .field("token_cache", token_cache)
                .finish(),
        }
    }
}

/// Transport configuration for a single MCP server.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "transport", rename_all = "lowercase")]
pub enum McpServerTransport {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: HashMap<String, String>,
    },
    Sse {
        url: String,
    },
    Http {
        url: String,
    },
}

/// Configuration for a single named MCP server.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct McpServerConfig {
    pub name: String,
    #[serde(flatten)]
    pub transport: McpServerTransport,
    #[serde(default)]
    pub auth: Option<McpServerAuth>,
}

impl McpServerConfig {
    /// Check credential references and destinations before opening a transport.
    pub fn validate_for_connection(&self) -> Result<(), String> {
        if self.auth.is_none() {
            return Ok(());
        }

        if let Some(McpServerAuth::Bearer { bearer_env }) = &self.auth {
            let McpServerTransport::Http { url } = &self.transport else {
                return Err(format!(
                    "MCP server '{}': bearer auth requires HTTP transport",
                    self.name
                ));
            };
            let mut bytes = bearer_env.bytes();
            if !matches!(bytes.next(), Some(b'a'..=b'z' | b'A'..=b'Z' | b'_'))
                || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                return Err(format!(
                    "MCP server '{}': invalid bearer_env variable name",
                    self.name
                ));
            }
            let endpoint = url::Url::parse(url).map_err(|_| "invalid upstream URL")?;
            let loopback = match endpoint.host() {
                Some(url::Host::Domain("localhost")) => true,
                Some(url::Host::Ipv4(address)) => address.is_loopback(),
                Some(url::Host::Ipv6(address)) => address.is_loopback(),
                _ => false,
            };
            if (endpoint.scheme() != "https" && !(endpoint.scheme() == "http" && loopback))
                || !endpoint.username().is_empty()
                || endpoint.password().is_some()
                || endpoint.fragment().is_some()
            {
                return Err(format!(
                    "MCP server '{}': bearer auth requires HTTPS or loopback HTTP without URL credentials or fragments",
                    self.name
                ));
            }
            return Ok(());
        }

        if let Some(McpServerAuth::OauthBrowser {
            authorization_server: Some(pin),
            trusted_origins,
            ..
        }) = &self.auth
            && !trusted_origins.is_empty()
        {
            let server = url::Url::parse(pin).map_err(|_| "invalid OAuth authorization_server")?;
            for rule in trusted_origins {
                rule.validate_pin(&server)?;
            }
        }

        if let Some(McpServerAuth::OauthBrowser {
            client_id: None,
            client_secret: Some(_),
            ..
        }) = &self.auth
        {
            return Err(format!(
                "MCP server '{}': OAuth client_secret requires client_id",
                self.name
            ));
        }

        if let Some(McpServerAuth::OauthBrowser {
            client_secret: Some(_),
            authorization_server: None,
            ..
        }) = &self.auth
        {
            return Err(format!(
                "MCP server '{}': OAuth client_secret requires authorization_server",
                self.name
            ));
        }

        match self.transport {
            McpServerTransport::Http { .. } => Ok(()),
            McpServerTransport::Stdio { .. } => Ok(()),
            McpServerTransport::Sse { .. } => Err(format!(
                "MCP server '{}' uses SSE transport auth, but OAuth runtime support is not implemented",
                self.name
            )),
        }
    }
}

// ── Tool metadata for JS ─────────────────────────────────────────────────

/// Serializable tool info returned to JavaScript.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolInfo {
    pub server: String,
    pub name: String,
    pub description: Option<String>,
    pub input_schema: serde_json::Value,
}

impl ToolInfo {
    pub(super) fn from_tool(server_name: &str, tool: &Tool) -> Self {
        Self {
            server: server_name.to_string(),
            name: tool.name.to_string(),
            description: tool.description.as_ref().map(|d| d.to_string()),
            input_schema: serde_json::Value::Object(tool.input_schema.as_ref().clone()),
        }
    }
}

// ── Connected server ─────────────────────────────────────────────────────

/// A single-use MCP connection used for disposable execution workers.
///
/// Unlike [`McpClientManager`], this client never probes, reconnects, or
/// retries a failed call. A worker disappearing while it executes guest code
/// is a terminal result for that execution; replaying the same request in a
/// fresh process would turn a fatal guest payload into a restart loop.
pub(crate) struct EphemeralMcpClient {
    io: ServiceIo,
    // Dropping the service cancels its loop and closes the transport.
    service: RunningService<RoleClient, ()>,
}

impl EphemeralMcpClient {
    pub(crate) async fn connect_stdio(
        command: String,
        args: Vec<String>,
        env: HashMap<String, String>,
        io: ServiceIo,
    ) -> Result<Self, String> {
        let connected = connect_one(
            &McpServerConfig {
                name: "execution-worker".to_string(),
                transport: McpServerTransport::Stdio { command, args, env },
                auth: None,
            },
            &io,
            &Default::default(),
            0,
        )
        .await?;
        Ok(Self {
            io,
            service: connected.service,
        })
    }

    pub(crate) async fn call_tool(
        &self,
        name: &str,
        arguments: serde_json::Value,
    ) -> Result<CallToolResult, String> {
        let mut request = CallToolRequestParams::new(name.to_string());
        request.arguments = arguments.as_object().cloned();
        self.io
            .check("mcp.call", json!({"server":"execution-worker","tool":name}))?;
        self.service
            .call_tool(request)
            .await
            .map_err(|error| format!("execution worker call failed: {error}"))
    }
}

// ── McpClientManager ─────────────────────────────────────────────────────

/// Configuration for the auto-generated MCP tool stubs that MCPJS exposes
/// to its own clients on behalf of upstream servers. The default prefix
/// `runjs__` makes it obvious to a calling agent that these tools execute
/// indirectly through the JavaScript runtime (`run_js` + `mcp.callTool(...)`),
/// rather than through MCPJS's normal tool dispatcher.
#[derive(Debug, Clone)]
pub struct StubConfig {
    pub prefix: String,
    pub enabled: bool,
}

pub const DEFAULT_STUB_PREFIX: &str = "runjs__";

impl Default for StubConfig {
    fn default() -> Self {
        Self {
            prefix: DEFAULT_STUB_PREFIX.to_string(),
            enabled: true,
        }
    }
}

/// Manages connections to multiple MCP servers. Thread-safe and cloneable
/// for sharing across V8 executions (stored in deno_core OpState).
///
/// Each source publishes one snapshot of its peer, negotiated capabilities,
/// and tool catalog. JavaScript and stub reads use that same snapshot.
#[derive(Clone)]
pub struct McpClientManager {
    io: ServiceIo,
    servers: Arc<HashMap<String, Catalog>>,
    pub(crate) proxy: ProxyConfig,
    state: Arc<ProxyState>,
    stub_config: StubConfig,
    /// The runtime that owns the server connections (captured at `connect()`,
    /// i.e. the multi-thread server runtime). `call_tool` bridges onto it: the
    /// peers' transport I/O lives here, so awaiting a call from the isolate's
    /// per-execution current-thread runtime would otherwise stall. Mirrors
    /// `S3HeapStorage`'s `runtime` handle. `None` for test-only constructors.
    runtime: Option<tokio::runtime::Handle>,
    shutdown: CancellationToken,
}

impl McpClientManager {
    /// Connect to all configured MCP servers. Fails fast if any connection fails.
    pub async fn connect(configs: Vec<McpServerConfig>) -> Result<Self, String> {
        Self::connect_with_service(configs, ServiceIo::default()).await
    }

    pub async fn connect_with_service(
        configs: Vec<McpServerConfig>,
        io: ServiceIo,
    ) -> Result<Self, String> {
        Self::connect_with_proxy(configs, io, ProxyConfig::default()).await
    }

    pub(crate) async fn connect_with_proxy(
        configs: Vec<McpServerConfig>,
        io: ServiceIo,
        proxy: ProxyConfig,
    ) -> Result<Self, String> {
        let mut servers = HashMap::new();
        let shutdown = CancellationToken::new();
        // Reserve names before launching any child, regardless of source order or
        // whether the caller enabled proxying. Reconnects reuse this same set.
        let mut excluded_env: Vec<_> = proxy.webhook_key_names().map(str::to_owned).collect();
        for config in &configs {
            if let Some(McpServerAuth::Bearer { bearer_env }) = &config.auth {
                config.validate_for_connection()?;
                excluded_env.push(bearer_env.clone());
            }
        }
        let excluded_env: Arc<[String]> = excluded_env.into();
        for config in configs {
            let name = config.name.clone();
            if servers.contains_key(&name) {
                return Err(format!("Duplicate MCP server name: '{name}'"));
            }
            let server =
                ServerConn::connect(config, &io, &proxy, &shutdown, excluded_env.clone()).await?;
            servers.insert(name, Catalog::Live(server));
        }
        // Start watchers only once the whole setup succeeded. Failed startup
        // drops all partially opened services without leaving any probes alive.
        let background = Arc::new(proxy.clone());
        for (name, catalog) in &servers {
            if let Some(server) = catalog.connection() {
                server.spawn_liveness();
                if proxy.opted_in(name) {
                    server.spawn_tool_watch(background.clone());
                }
            }
        }
        Ok(Self {
            io,
            servers: Arc::new(servers),
            proxy,
            state: Arc::default(),
            stub_config: StubConfig::default(),
            runtime: Some(tokio::runtime::Handle::current()),
            shutdown,
        })
    }

    pub(crate) fn proxy(&self) -> &ProxyConfig {
        &self.proxy
    }

    pub(crate) fn state(&self) -> &ProxyState {
        &self.state
    }

    pub(crate) fn service_io(&self) -> &ServiceIo {
        &self.io
    }

    pub(crate) fn runtime(&self) -> tokio::runtime::Handle {
        self.runtime
            .clone()
            .unwrap_or_else(tokio::runtime::Handle::current)
    }

    pub(crate) fn source(&self, name: &str) -> Option<ProxySource> {
        if self.shutdown.is_cancelled() || !self.proxy.opted_in(name) {
            return None;
        }
        Some(self.servers.get(name)?.connection()?.snapshot())
    }

    pub(crate) async fn reconnect(&self, name: &str, generation: u64) -> Result<(), String> {
        let server = self
            .servers
            .get(name)
            .and_then(Catalog::connection)
            .ok_or("Unknown MCP server")?;
        server.reconnect(generation).await
    }

    pub(crate) async fn refresh_tools(&self, name: &str, generation: u64) -> Result<bool, String> {
        let server = self
            .servers
            .get(name)
            .and_then(Catalog::connection)
            .ok_or("Unknown MCP server")?;
        server.refresh_tools(generation).await
    }

    /// Override the stub-tool exposure config. Builder-style; intended to be
    /// chained right after `connect()`.
    pub fn with_stub_config(mut self, config: StubConfig) -> Self {
        self.stub_config = config;
        self
    }

    pub fn stub_config(&self) -> &StubConfig {
        &self.stub_config
    }

    /// Test-only constructor: build a catalog-only manager (no live peers).
    /// `call_tool` will fail because no peers exist, but `list_tools`,
    /// `stub_tools`, and `stub_call_response` work as if the servers were
    /// connected. Reserved for unit tests.
    #[cfg(test)]
    pub fn from_tools_for_test(tools_by_server: HashMap<String, Vec<Tool>>) -> Self {
        Self {
            io: ServiceIo::for_tests(),
            servers: Arc::new(
                tools_by_server
                    .into_iter()
                    .map(|(name, tools)| (name, Catalog::Snapshot(tools.into())))
                    .collect(),
            ),
            proxy: ProxyConfig::default(),
            state: Arc::default(),
            stub_config: StubConfig::default(),
            runtime: None,
            shutdown: CancellationToken::new(),
        }
    }

    /// Stop liveness probes and close every live upstream connection.
    pub async fn shutdown(&self) -> u64 {
        if self.shutdown.is_cancelled() {
            return 0;
        }
        self.shutdown.cancel();
        for server in self.servers.values().filter_map(Catalog::connection) {
            server.close();
        }
        self.servers.len() as u64
    }

    /// List connected server names.
    pub fn server_names(&self) -> Vec<String> {
        self.servers.keys().cloned().collect()
    }

    /// List tools, optionally filtered by server name.
    pub fn list_tools(&self, server_name: Option<&str>) -> Result<Vec<ToolInfo>, String> {
        match server_name {
            Some(name) => {
                let tools = self.servers.get(name).ok_or_else(|| {
                    format!(
                        "MCP server '{}' not found. Available: {:?}",
                        name,
                        self.server_names()
                    )
                })?;
                Ok(tools
                    .tools()
                    .iter()
                    .filter(|t| model_visible(t))
                    .map(|t| ToolInfo::from_tool(name, t))
                    .collect())
            }
            None => {
                let mut all = Vec::new();
                for (name, tools) in self.servers.as_ref() {
                    for tool in tools.tools().iter().filter(|t| model_visible(t)) {
                        all.push(ToolInfo::from_tool(name, tool));
                    }
                }
                Ok(all)
            }
        }
    }

    /// Generate stub `Tool` definitions for eligible upstream tools. These are
    /// intended to be served by MCPJS's own MCP server so that an external
    /// agent can discover the tool via MCP tool-list/search but invoke it
    /// through the JavaScript runtime (`run_js` → `mcp.callTool(...)`).
    /// Returns an empty vec when stub exposure is disabled in the config.
    pub fn stub_tools(&self) -> Vec<Tool> {
        if !self.stub_config.enabled || self.io.check("mcp.listStubs", json!({})).is_err() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for (server, tools) in self.servers.as_ref() {
            for tool in stub_candidates(&tools.tools()) {
                out.push(make_stub_tool(&self.stub_config.prefix, server, tool));
            }
        }
        out
    }

    /// If `name` is a stub for a known upstream tool, build the instructional
    /// `CallToolResult` (telling the caller to invoke the tool via `run_js`).
    /// Returns `None` if stubs are disabled or if `name` does not match any
    /// known stub — callers should fall through to their normal tool
    /// dispatcher in that case.
    pub fn stub_call_response(
        &self,
        name: &str,
        arguments: Option<&serde_json::Map<String, serde_json::Value>>,
    ) -> Option<CallToolResult> {
        if !self.stub_config.enabled {
            return None;
        }
        let (server, tool) = parse_stub_tool_name(&self.stub_config.prefix, name)?;
        self.io
            .check("mcp.stub", json!({"server":server, "tool":tool}))
            .ok()?;
        let tools = self.servers.get(&server)?.tools();
        if !stub_candidates(&tools).any(|t| t.name == tool) {
            return None;
        }
        Some(CallToolResult::success(vec![ContentBlock::text(
            stub_call_instructions(&server, &tool, arguments),
        )]))
    }

    /// Call a tool on a specific server.
    pub async fn call_tool(
        &self,
        server_name: &str,
        tool_name: &str,
        arguments: Option<serde_json::Map<String, serde_json::Value>>,
    ) -> Result<serde_json::Value, String> {
        if self.shutdown.is_cancelled() {
            return Err("MCP client manager is shut down".to_string());
        }
        let server = self
            .servers
            .get(server_name)
            .and_then(Catalog::connection)
            .ok_or_else(|| {
                format!(
                    "MCP server '{}' not found. Available: {:?}",
                    server_name,
                    self.server_names()
                )
            })?
            .clone();
        let apps = self.proxy.enabled(server_name, "apps");
        let server_name = server_name.to_string();
        let tool_name = tool_name.to_string();

        // The downstream peer's transport I/O lives on the runtime that owns the
        // connection (captured at `connect()`). run_js ops run on a per-execution
        // current-thread runtime, from which awaiting the peer would stall, so run
        // the whole call on the connection's runtime and await the JoinHandle
        // (safe to poll from any runtime) — mirrors S3HeapStorage::*_blocking.
        let call = async move {
            let mut req = CallToolRequestParams::new(tool_name.clone());
            req.arguments = arguments;

            let source = server.snapshot();
            let mut matching = source.tools.iter().filter(|t| t.name == tool_name);
            let visible = if apps {
                // Require one known model-visible descriptor on a source
                // that also serves private app callbacks.
                matching.next().is_some_and(model_visible) && matching.next().is_none()
            } else {
                matching.all(model_visible)
            };
            if !visible {
                return Err("mcp.callTool: tool unavailable to the model".into());
            }
            // The request is consumed by this one physical attempt. The
            // recovery branch cannot replay it without explicitly constructing
            // a new request, keeping transparent retries out of the normal path.
            server
                .io
                .check("mcp.call", json!({"server":server_name, "tool":tool_name}))?;
            let result = match source.peer.call_tool(req).await {
                Ok(r) => r,
                Err(e) => {
                    // A correlated protocol error (or an authorization denial) is
                    // not a broken connection. Only recover from transport loss.
                    if !transport_failed(&e) {
                        return Err(format!(
                            "mcp.callTool({}.{}): {}",
                            server_name, tool_name, e
                        ));
                    }
                    tracing::warn!(
                        "MCP server '{}' looks disconnected after an ambiguous tool call ({}); reconnecting without retrying the request",
                        server_name,
                        e
                    );
                    let recovery = match server.reconnect(source.generation).await {
                        Ok(()) => "connection restored for future calls".to_string(),
                        Err(re) => format!("reconnect failed: {}", re),
                    };
                    return Err(format!(
                        "mcp.callTool({}.{}): outcome unknown after connection failure: {}; {}; request was not retried",
                        server_name, tool_name, e, recovery
                    ));
                }
            };

            // Serialize content to JSON for JS consumption.
            let content_json: Vec<serde_json::Value> = result
                .content
                .iter()
                .map(|c| {
                    serde_json::to_value(c)
                        .unwrap_or(serde_json::json!({"error": "serialization failed"}))
                })
                .collect();

            Ok(serde_json::json!({
                "content": content_json,
                "isError": result.is_error.unwrap_or(false),
            }))
        };

        match &self.runtime {
            Some(rt) => rt
                .spawn(call)
                .await
                .map_err(|e| format!("mcp.callTool: task join error: {e}"))?,
            None => call.await,
        }
    }
}

// ── Tool stubs ──────────────────────────────────────────────────────────
//
// Stub names follow `<prefix><server>__<tool>`. The default prefix is
// `runjs__`, signalling that the tool is dispatched through the JS runtime
// rather than through MCPJS's normal tool dispatcher. The stub Tool's
// input schema is identical to the upstream tool's schema, so the agent
// can plan a `run_js` call with correct arguments.

const STUB_SEPARATOR: &str = "__";

/// MCP clients validate these fields on the entire tools/list response.
/// Stubs only mirror the schema, so avoid compiling a validator on each read.
pub(crate) fn has_object_input(tool: &Tool) -> bool {
    let schema = &tool.input_schema;
    schema.get("type").is_some_and(|ty| ty == "object")
        && schema.get("properties").is_none_or(|props| {
            props
                .as_object()
                .is_some_and(|map| map.values().all(serde_json::Value::is_object))
        })
        && schema.get("required").is_none_or(|required| {
            required
                .as_array()
                .is_some_and(|names| names.iter().all(serde_json::Value::is_string))
        })
}

/// Count all names in this source before filtering. An app-only or malformed
/// descriptor sharing the name still makes the target ambiguous.
pub(crate) fn unique_tools(tools: &[Tool]) -> impl Iterator<Item = &Tool> {
    let mut unique = HashMap::with_capacity(tools.len());
    for tool in tools {
        unique
            .entry(tool.name.as_ref())
            .and_modify(|only| *only = false)
            .or_insert(true);
    }
    tools
        .iter()
        .filter(move |tool| !tool.name.is_empty() && unique[tool.name.as_ref()])
}

pub(crate) fn stub_candidates(tools: &[Tool]) -> impl Iterator<Item = &Tool> {
    unique_tools(tools).filter(|tool| model_visible(tool) && has_object_input(tool))
}

/// Build the stub tool name for `server.tool` under the given `prefix`.
pub fn stub_tool_name(prefix: &str, server: &str, tool: &str) -> String {
    format!("{}{}{}{}", prefix, server, STUB_SEPARATOR, tool)
}

/// Inverse of `stub_tool_name`. Returns `(server, tool)` or `None` if `name`
/// does not start with `prefix` or does not contain a `__` separator after
/// the prefix. Splits on the **first** `__` after the prefix so server
/// names without `__` round-trip exactly; tool names containing `__` are
/// preserved. An empty `prefix` is treated as "no stub recognition" and
/// always returns `None` — pass a non-empty prefix or disable stubs via
/// `StubConfig::enabled = false`.
pub fn parse_stub_tool_name(prefix: &str, name: &str) -> Option<(String, String)> {
    if prefix.is_empty() {
        return None;
    }
    let rest = name.strip_prefix(prefix)?;
    let idx = rest.find(STUB_SEPARATOR)?;
    let server = &rest[..idx];
    let tool = &rest[idx + STUB_SEPARATOR.len()..];
    if server.is_empty() || tool.is_empty() {
        return None;
    }
    Some((server.to_string(), tool.to_string()))
}

/// Build a stub `Tool` mirroring an upstream tool's schema. The description
/// is rewritten to make it clear the tool is invoked via `run_js`.
pub fn make_stub_tool(prefix: &str, server: &str, tool: &Tool) -> Tool {
    let stub_name = stub_tool_name(prefix, server, &tool.name);
    let original_desc = tool.description.as_deref().unwrap_or("");
    let header = format!(
        "[stub for upstream MCP tool {server}.{tool} — invoke via run_js then \
         `await mcp.callTool({server:?}, {tool:?}, args)`. Calling this tool \
         directly only returns instructions; it does not execute.]",
        server = server,
        tool = tool.name,
    );
    let new_desc = if original_desc.is_empty() {
        header
    } else {
        format!("{}\n\n{}", header, original_desc)
    };
    // Drop annotations from stubs: upstream servers (e.g. GitHub MCP,
    // Linear) may return `null` for optional boolean hint fields
    // (readOnlyHint, destructiveHint, etc.). The rmcp ToolAnnotations
    // struct serializes Option::None as JSON `null` (its fields lack
    // skip_serializing_if), which violates the MCP spec and causes
    // Claude Code SDK's Zod validator to reject the entire tools/list
    // response.
    //
    // Since stubs are discovery mechanisms (they return instructions, not
    // results), upstream annotations about behavior are misleading anyway.
    // Setting annotations to None omits the field entirely from the JSON.
    Tool::new(stub_name, new_desc, tool.input_schema.clone())
}

/// Render the instructional text returned when an external client calls a
/// stub tool. The caller is expected to re-invoke the tool from JavaScript.
pub fn stub_call_instructions(
    server: &str,
    tool: &str,
    arguments: Option<&serde_json::Map<String, serde_json::Value>>,
) -> String {
    let args_value = arguments
        .map(|m| serde_json::Value::Object(m.clone()))
        .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));
    let pretty = serde_json::to_string_pretty(&args_value).unwrap_or_else(|_| "{}".into());
    format!(
        "This tool is a stub. Execute it from JavaScript via the `run_js` tool, e.g.:\n\
         \n\
         const result = await mcp.callTool({server:?}, {tool:?}, {pretty});\n\
         console.log(JSON.stringify(result));\n",
        server = server,
        tool = tool,
        pretty = pretty,
    )
}

// ── Connection logic ─────────────────────────────────────────────────────

const STDIO_AUTH_IGNORED_WARNING: &str = "Ignoring MCP auth configuration for stdio transport";

fn emit_stdio_auth_warning(config: &McpServerConfig, emit: impl FnOnce(&'static str)) {
    if config.auth.is_some() && matches!(config.transport, McpServerTransport::Stdio { .. }) {
        emit(STDIO_AUTH_IGNORED_WARNING);
    }
}

// ── OpState config ───────────────────────────────────────────────────────

mod content;
pub(super) use content::Grant as ContentGrant;

use content::{op_mcp_proxy, op_mcp_proxy_cancel, op_mcp_proxy_event};

impl McpClientManager {
    fn guest_feature(&self, feature: &str) -> bool {
        self.proxy.servers().any(|alias| {
            self.proxy.enabled(alias, "javascript") && self.proxy.enabled(alias, feature)
        })
    }

    pub(super) fn append_guest_help(&self, tools: &mut [Tool]) {
        let Some(run) = tools.iter_mut().find(|tool| tool.name == "run_js") else {
            return;
        };
        let mut methods = Vec::new();
        for (feature, names) in [
            (
                "resources",
                "listResources, listResourceTemplates, readResource",
            ),
            ("skills", "listSkills, getSkill"),
            ("prompts", "listPrompts, getPrompt"),
            ("completions", "complete"),
        ] {
            if self.guest_feature(feature) {
                methods.push(names);
            }
        }
        if !methods.is_empty() {
            run.description.get_or_insert_with(Default::default).to_mut().push_str(&format!(
                "\n\n## MCP content\n\nUse `await mcp.method(server, ...)` with the configured server alias and original source URIs or names. Available methods include {}. Caller and source policies apply on every call. Tool access requires a separate grant.",
                methods.join(", ")
            ));
        }
        let mut callbacks = Vec::new();
        if self.guest_feature("progress") {
            callbacks.push("onProgress({server, method, progress, total, message})");
        }
        if self.guest_feature("elicitation") {
            callbacks.push(
                "onInput({server, method, inputRequests}) returning this round's keyed answers",
            );
        }
        if !callbacks.is_empty() {
            run.description.get_or_insert_with(Default::default).to_mut().push_str(&format!(
                "\n\nOn permitted sources the last options argument of mcp.readResource, mcp.getPrompt or mcp.callTool can provide {}. Callbacks are scoped to one Promise. Never put secrets in forms.",
                callbacks.join(" or ")
            ));
        }
    }
}

/// Configuration stored in deno_core's OpState for the MCP ops.
#[derive(Clone)]
pub struct McpConfig {
    provider: McpToolProvider,
    /// Required hook chain for `mcp.callTool()` calls: pre hooks may deny or
    /// mutate the call (server/tool/arguments), the policy gates the
    /// effective call, post hooks may deny or mutate the tool result.
    hooks: Option<Arc<super::hooks::HookChain>>,
    content: Option<Arc<content::Grant>>,
}

impl McpConfig {
    /// Build guest-visible MCP configuration. Upstream connectivity is not
    /// authorization, so it requires an operator-supplied hook chain. Host
    /// tools require both the request-scoped allowlist and a hook grant.
    /// Without hooks the host API remains visible but denies every call.
    pub fn for_provider(
        provider: McpToolProvider,
        hooks: Option<std::sync::Arc<super::hooks::HookChain>>,
    ) -> Option<Self> {
        Self::for_execution(provider, hooks, None)
    }

    pub(super) fn for_execution(
        provider: McpToolProvider,
        hooks: Option<Arc<super::hooks::HookChain>>,
        grant: Option<content::Grant>,
    ) -> Option<Self> {
        // A request-scoped host provider is exclusive. Its tool misses and
        // content requests cannot fall back to connected servers.
        let (hooks, content) = match &provider {
            McpToolProvider::Upstream(manager) => {
                let proxy = manager.proxy();
                let content = grant.filter(|_| {
                    proxy
                        .servers()
                        .any(|alias| proxy.enabled(alias, "javascript"))
                });
                (hooks.filter(|chain| chain.has_pre_authorizer()), content)
            }
            McpToolProvider::Host(_) => (
                Some(hooks.unwrap_or_else(|| {
                    Arc::new(super::hooks::HookChain::permissive(
                        "request-scoped host tools",
                    ))
                })),
                None,
            ),
        };
        (hooks.is_some() || content.is_some()).then_some(Self {
            provider,
            hooks,
            content: content.map(Arc::new),
        })
    }

    fn features(&self) -> serde_json::Value {
        let enabled = |feature| match &self.provider {
            McpToolProvider::Upstream(manager) if self.content.is_some() => {
                manager.guest_feature(feature)
            }
            _ => false,
        };
        json!({
            "tools": self.hooks.is_some(),
            "callbacks": enabled("progress") || enabled("elicitation"),
            "resources": enabled("resources"),
            "skills": enabled("skills"),
            "prompts": enabled("prompts"),
            "completions": enabled("completions"),
        })
    }
}

#[derive(Clone)]
pub enum McpToolProvider {
    Upstream(McpClientManager),
    Host(Arc<super::host_tools::HostToolRun>),
}

impl McpToolProvider {
    async fn call_tool(
        &self,
        server: &str,
        tool: &str,
        arguments: Option<serde_json::Map<String, serde_json::Value>>,
    ) -> Result<serde_json::Value, String> {
        match self {
            Self::Upstream(manager) => {
                let result = manager.call_tool(server, tool, arguments).await?;
                serde_json::to_value(result)
                    .map_err(|e| format!("mcp.callTool: serialization error: {e}"))
            }
            Self::Host(host) => host.call(server, tool, arguments.unwrap_or_default()).await,
        }
    }
}

// ── Deno ops ─────────────────────────────────────────────────────────────

mod dispatch;
pub(crate) use dispatch::AuthorizedCall;

/// Only model-visible tools belong in the shared model and guest catalog.
/// A tool without visibility metadata defaults to both model and app.
pub(crate) fn model_visible(tool: &Tool) -> bool {
    let Some(meta) = &tool.meta else { return true };
    let Some(ui) = meta.get("ui") else {
        return true;
    };
    let Some(ui) = ui.as_object() else {
        return false;
    };
    ui.get("visibility").is_none_or(|visibility| {
        visibility
            .as_array()
            .is_some_and(|items| items.iter().any(|v| v == "model"))
    })
}

/// Async op: call an MCP tool. Spawned on a separate tokio task to avoid
/// RefCell re-entrancy issues (same pattern as op_fetch).
#[op2]
#[string]
async fn op_mcp_call_tool(
    state: Rc<RefCell<OpState>>,
    #[string] server_name: String,
    #[string] tool_name: String,
    #[string] arguments_json: String,
) -> Result<String, JsErrorBox> {
    let (provider, hooks) = {
        let state = state.borrow();
        let config = state
            .try_borrow::<McpConfig>()
            .ok_or_else(|| JsErrorBox::generic("mcp: internal error — no MCP config available"))?;
        let hooks = config
            .hooks
            .clone()
            .ok_or_else(|| JsErrorBox::generic("mcp.callTool: no tool grant for this execution"))?;
        (config.provider.clone(), hooks)
    };

    let arguments: Option<serde_json::Map<String, serde_json::Value>> = if arguments_json.is_empty()
    {
        None
    } else {
        Some(serde_json::from_str(&arguments_json).map_err(|e| {
            JsErrorBox::generic(format!("mcp.callTool: invalid arguments JSON: {}", e))
        })?)
    };

    // Spawn on separate tokio task (same pattern as fetch) to avoid
    // RefCell re-entrancy panic in deno_core's FuturesUnorderedDriver.
    tokio::spawn(async move {
        dispatch::guest(provider, hooks, &server_name, &tool_name, arguments)
            .await
            .map(|result| result.to_string())
            .map_err(JsErrorBox::generic)
    })
    .await
    .map_err(|e| JsErrorBox::generic(format!("mcp task join error: {}", e)))?
}

/// Sync op: list available tools from cached data (no network call).
#[op2]
#[string]
fn op_mcp_list_tools(
    state: &mut OpState,
    #[string] server_name: String,
) -> Result<String, JsErrorBox> {
    let chain = state
        .try_borrow::<McpConfig>()
        .and_then(|config| config.hooks.clone());
    let input = serde_json::json!({"operation": "list_tools", "server_name": server_name});
    super::hooks::io::run_sync(chain, "mcp_tools", input, || {
        let config = state
            .try_borrow::<McpConfig>()
            .ok_or_else(|| JsErrorBox::generic("mcp: internal error — no MCP config available"))?;
        let manager = match &config.provider {
            McpToolProvider::Host(host) => return Ok(host.list(&server_name)),
            McpToolProvider::Upstream(manager) => manager,
        };

        let server_filter = if server_name.is_empty() {
            None
        } else {
            Some(server_name.as_str())
        };
        let tools = manager
            .list_tools(server_filter)
            .map_err(|e| JsErrorBox::generic(e))?;

        serde_json::to_string(&tools)
            .map_err(|e| JsErrorBox::generic(format!("mcp.listTools: serialization error: {}", e)))
    })
}

/// Sync op: list connected server names.
#[op2]
#[string]
fn op_mcp_list_servers(state: &mut OpState) -> Result<String, JsErrorBox> {
    let chain = state
        .try_borrow::<McpConfig>()
        .and_then(|config| config.hooks.clone());
    let input = serde_json::json!({"operation": "list_servers"});
    super::hooks::io::run_sync(chain, "mcp_tools", input, || {
        let config = state
            .try_borrow::<McpConfig>()
            .ok_or_else(|| JsErrorBox::generic("mcp: internal error — no MCP config available"))?;
        let servers = match &config.provider {
            McpToolProvider::Host(host) => return Ok(host.servers()),
            McpToolProvider::Upstream(manager) => manager.server_names(),
        };
        serde_json::to_string(&servers)
            .map_err(|e| JsErrorBox::generic(format!("mcp.servers: serialization error: {}", e)))
    })
}

// ── Extension registration ──────────────────────────────────────────────

crate::engine::hooks::inventory::registered_extension!(
    mcp_client_ext,
    ops = [
        op_mcp_call_tool,
        op_mcp_list_tools,
        op_mcp_list_servers,
        op_mcp_proxy,
        op_mcp_proxy_cancel,
        op_mcp_proxy_event,
    ],
);

/// Create the MCP client extension for use in `RuntimeOptions::extensions`.
pub fn create_extension() -> deno_core::Extension {
    mcp_client_ext::init()
}

// ── Inject mcp JS wrapper into the global scope ─────────────────────────

/// Inject the `globalThis.mcp` JS wrapper. Must be called after the
/// runtime is created (with the mcp_client extension) but before user code runs.
pub fn inject_mcp(runtime: &mut JsRuntime) -> Result<(), String> {
    let features = runtime
        .op_state()
        .borrow()
        .try_borrow::<McpConfig>()
        .map(McpConfig::features);
    let script = match features {
        Some(features) => format!("{MCP_JS_WRAPPER}({features});"),
        None => {
            // A restored heap may retain a wrapper from a previously granted
            // execution. Saved references are also checked at the Rust boundary.
            "if (globalThis.mcp?.[Symbol.for('mcp-js.wrapper')]) { delete globalThis.mcp; }".into()
        }
    };
    runtime
        .execute_script("<mcp-setup>", script)
        .map_err(|e| format!("Failed to install mcp wrapper: {}", e))?;
    Ok(())
}

/// JavaScript wrapper that provides the `globalThis.mcp` API.
const MCP_JS_WRAPPER: &str = r#"
(function(features) {
    const api = { [Symbol.for('mcp-js.wrapper')]: true };
    globalThis.mcp = api;
    /**
     * Error thrown when an MCP tool returns an error result.
     * The original result (with content and isError) is available on the `result` property.
     */
    class McpToolError extends Error {
        constructor(serverName, toolName, result) {
            var text = (result.content && result.content.length > 0 && result.content[0].text)
                ? result.content[0].text
                : 'Tool returned an error';
            super('mcp.callTool ' + serverName + '.' + toolName + ' failed: ' + text);
            this.name = 'McpToolError';
            this.result = result;
            this.serverName = serverName;
            this.toolName = toolName;
        }
    }
    if (features.tools) globalThis.McpToolError = McpToolError;

    const tools = {
        /**
         * Call a tool on a connected MCP server.
         * Throws McpToolError if the tool returns an error result (isError: true).
         * @param {string} serverName - Name of the MCP server
         * @param {string} toolName - Name of the tool to call
         * @param {object} [args] - Arguments to pass to the tool
         * @returns {Promise<{content: Array, isError: boolean}>}
         * @throws {McpToolError} When the tool returns isError: true
         */
        callTool: async function(serverName, toolName, args, options) {
            if (typeof serverName !== 'string') throw new TypeError('mcp.callTool: serverName must be a string');
            if (typeof toolName !== 'string') throw new TypeError('mcp.callTool: toolName must be a string');
            let result;
            if (options !== undefined) {
                result = await request("tools/call", serverName,
                    {name: toolName, arguments: args ?? {}}, options);
            } else {
                const argsJson = args ? JSON.stringify(args) : '';
                result = JSON.parse(await Deno.core.ops.op_mcp_call_tool(serverName, toolName, argsJson));
            }
            if (result.isError) {
                throw new McpToolError(serverName, toolName, result);
            }
            return result;
        },

        /**
         * List available tools, optionally filtered by server name.
         * Each tool has: server, name, description, inputSchema.
         * @param {string} [serverName] - If provided, list only tools for this server
         * @returns {Array<{server: string, name: string, description: string|null, inputSchema: object}>}
         */
        listTools: function(serverName) {
            var raw = Deno.core.ops.op_mcp_list_tools(serverName || '');
            return JSON.parse(raw);
        },

        /**
         * Get the list of connected MCP server names.
         * @returns {string[]}
         */
        get servers() {
            var raw = Deno.core.ops.op_mcp_list_servers();
            return JSON.parse(raw);
        },
    };
    if (features.tools) {
        Object.defineProperties(api, Object.getOwnPropertyDescriptors(tools));
    }

    class McpProxyError extends Error {
        constructor(code, method, server) {
            super(method + ' on ' + server + ' failed (' + code + ')');
            this.name = 'McpProxyError';
            this.code = code;
            this.method = method;
            this.server = server;
        }
    }
    if (features.resources || features.prompts || features.callbacks) {
        globalThis.McpProxyError = McpProxyError;
    }

    // A restored heap can call an old method and a freshly injected one
    // concurrently. Share only the counter across these wrappers. Grants,
    // cancellation and event queues remain native and execution-local.
    const counter = Symbol.for("mcp-js.requestCounter");
    if (!Object.hasOwn(globalThis, counter)) {
        let current = 0;
        Object.defineProperty(globalThis, counter, {value: () => ++current});
    }
    const nextId = globalThis[counter];
    async function request(method, server, params, options) {
        const fail = code => new McpProxyError(code, method, server);
        if (typeof server !== 'string' || !server) throw fail('invalid_input');
        if (options !== undefined &&
            (!options || typeof options !== 'object' || Array.isArray(options))) {
            throw fail('invalid_input');
        }
        const signal = options?.signal;
        if (signal !== undefined && !(signal instanceof AbortSignal)) throw fail('invalid_input');
        const {onInput, onProgress, inputModes} = options ?? {};
        if ((onInput !== undefined && typeof onInput !== "function") ||
            (onProgress !== undefined && typeof onProgress !== "function") ||
            (inputModes !== undefined && (!onInput || !Array.isArray(inputModes) ||
                inputModes.length === 0 || inputModes.some(m => m !== "form" && m !== "url")))) {
            throw fail("invalid_input");
        }
        const modes = inputModes ?? (onInput ? ["form"] : []);
        const interactive = !!(onInput || onProgress);
        if (method === "tools/call" && !interactive) throw fail("invalid_input");
        let json;
        try {
            json = JSON.stringify(params);
        } catch {
            throw fail("invalid_input");
        }
        if (signal?.aborted) throw fail("cancelled");
        const id = nextId();
        const cancel = () => Deno.core.ops.op_mcp_proxy_cancel(id);
        const callbacks = interactive ? JSON.stringify({
            progress: !!onProgress, form: modes.includes("form"), url: modes.includes("url"),
        }) : undefined;
        let finished = false, callbackError;
        async function events() {
            let reply = "";
            while (!finished && !signal?.aborted) {
                const raw = await Deno.core.ops.op_mcp_proxy_event(id, reply);
                if (!raw || finished || signal?.aborted) return;
                const event = JSON.parse(raw);
                if (event.kind === "progress") {
                    await onProgress({server, method, ...event.update});
                    reply = "null";
                } else {
                    const answer = await onInput({server, method, inputRequests: event.inputRequests});
                    if (finished || signal?.aborted) return;
                    reply = JSON.stringify(answer);
                    if (reply === undefined) throw fail("invalid_input");
                }
            }
        }
        signal?.addEventListener('abort', cancel, {once: true});
        try {
            const pending = Deno.core.ops.op_mcp_proxy(id, server, method, json, callbacks);
            if (interactive) {
                // Await the operation independently: a callback stuck awaiting
                // its own Promise cannot suppress cancellation or the deadline.
                events().catch(error => {
                    if (finished || signal?.aborted) return;
                    cancel();
                    callbackError = fail(error?.message === "limit" ? "limit" : "invalid_input");
                });
            }
            return JSON.parse(await pending);
        } catch (error) {
            throw callbackError ?? fail(error.message);
        } finally {
            finished = true;
            signal?.removeEventListener('abort', cancel);
        }
    }

    const list = method => (server, options) =>
        request(method, server, {cursor: options?.cursor}, options);
    if (features.resources) {
        api.listResources = list('resources/list');
        api.listResourceTemplates = list('resources/templates/list');
        api.readResource = (server, uri, options) =>
            request('resources/read', server, {uri}, options);
    }
    if (features.skills) {
        api.listSkills = list('skills/list');
        api.getSkill = (server, uri, options) => request('skills/get', server, {uri}, options);
    }
    if (features.prompts) {
        api.listPrompts = list('prompts/list');
        api.getPrompt = (server, name, args, options) =>
            request('prompts/get', server, {name, arguments: args}, options);
    }
    if (features.completions) {
        api.complete = (server, ref, argument, context, options) =>
            request('completion/complete', server, {ref, argument, context}, options);
    }
})
"#;

// ── Tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::Tool;
    use serde_json::json;
    use std::sync::Arc as StdArc;

    fn schema(props: serde_json::Value) -> StdArc<rmcp::model::JsonObject> {
        let obj = json!({"type": "object", "properties": props})
            .as_object()
            .cloned()
            .unwrap();
        StdArc::new(obj)
    }

    fn tool(name: &'static str, desc: &'static str) -> Tool {
        Tool::new(name, desc, schema(json!({"x": {"type": "number"}})))
    }

    #[test]
    fn missing_stub_grants_withhold_catalog_and_instructions() {
        let mut manager = McpClientManager::from_tools_for_test(HashMap::from([(
            "origin".to_owned(),
            vec![tool("ping", "availability")],
        )]));
        manager.io = ServiceIo::default();
        assert!(manager.stub_tools().is_empty());
        assert!(
            manager
                .stub_call_response("runjs__origin__ping", None)
                .is_none()
        );
    }

    #[tokio::test]
    async fn denied_peer_messages_leave_only_cleanup_available() {
        use rmcp::transport::Transport;

        struct PeerProbe(bool);
        impl Transport<RoleClient> for PeerProbe {
            type Error = std::io::Error;
            fn send(
                &mut self,
                _: rmcp::service::TxJsonRpcMessage<RoleClient>,
            ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
                async { panic!("send reached transport") }
            }
            async fn receive(&mut self) -> Option<rmcp::service::RxJsonRpcMessage<RoleClient>> {
                panic!("read reached transport")
            }
            async fn close(&mut self) -> Result<(), Self::Error> {
                self.0 = true;
                Ok(())
            }
        }

        let mut transport = CheckedTransport {
            inner: PeerProbe(false),
            server: "origin".to_owned(),
            io: ServiceIo::default(),
            authenticated: true,
            signals: Default::default(),
            opted_in: false,
        };
        let message =
            serde_json::from_value(json!({"jsonrpc":"2.0","method":"ping","id":1})).unwrap();
        assert!(transport.send(message).await.is_err());
        assert!(transport.receive().await.is_none());
        transport.close().await.unwrap();
        assert!(transport.inner.0);
    }

    #[test]
    fn upstream_config_requires_hooks_and_host_tools_remain_explicitly_available() {
        let upstream =
            McpToolProvider::Upstream(McpClientManager::from_tools_for_test(HashMap::new()));
        let host = McpToolProvider::Host(
            super::super::host_tools::HostToolRun::create(
                "host".into(),
                vec![super::super::ToolDefinition {
                    name: "echo".into(),
                    description: None,
                    input_schema_json: r#"{"type":"object"}"#.into(),
                }],
            )
            .unwrap(),
        );
        let hooks = StdArc::new(super::super::hooks::HookChain::permissive("mcp_tools"));

        assert!(McpConfig::for_provider(upstream.clone(), None).is_none());
        assert!(McpConfig::for_provider(upstream.clone(), Some(hooks.clone())).is_none());
        let empty = super::super::hooks::HookChain::from_policy(
            "mcp_tools",
            StdArc::new(super::super::opa::PolicyChain::new(
                Vec::new(),
                Default::default(),
            )),
        );
        assert!(McpConfig::for_provider(upstream.clone(), Some(StdArc::new(empty))).is_none());
        let config = serde_json::from_value(json!({
            "policies": [{"url": "https://policy.example/mcp"}]
        }))
        .unwrap();
        let authorized = super::super::hooks::build_hook_chain(
            "mcp_tools",
            &config,
            "mcp/tools",
            "data.mcp.tools.allow",
            super::super::hooks::HookCaps {
                input_mutation: true,
                post: true,
            },
        )
        .unwrap();
        assert!(McpConfig::for_provider(upstream, Some(StdArc::new(authorized))).is_some());
        assert!(McpConfig::for_provider(host.clone(), None).is_some());
        assert!(McpConfig::for_provider(host, Some(hooks)).is_some());
    }

    #[test]
    fn default_stub_prefix_is_runjs() {
        // The default prefix advertises that the tool runs via the JS
        // runtime rather than dispatching through MCPJS directly.
        assert_eq!(StubConfig::default().prefix, "runjs__");
        assert_eq!(DEFAULT_STUB_PREFIX, "runjs__");
        assert!(StubConfig::default().enabled);
    }

    #[test]
    fn stub_name_round_trips() {
        let n = stub_tool_name("runjs__", "github", "create_issue");
        assert_eq!(n, "runjs__github__create_issue");
        assert_eq!(
            parse_stub_tool_name("runjs__", &n),
            Some(("github".to_string(), "create_issue".to_string()))
        );
    }

    #[test]
    fn stub_name_round_trips_with_custom_prefix() {
        let n = stub_tool_name("rj_", "srv", "do_thing");
        assert_eq!(n, "rj_srv__do_thing");
        assert_eq!(
            parse_stub_tool_name("rj_", &n),
            Some(("srv".to_string(), "do_thing".to_string()))
        );
        // Default prefix should not match a name minted with a custom prefix.
        assert_eq!(parse_stub_tool_name("runjs__", &n), None);
    }

    #[test]
    fn parse_stub_preserves_underscores_in_tool_name() {
        // Tool names with `__` should round-trip via the rest of the string.
        let n = stub_tool_name("runjs__", "srv", "do__a_thing");
        assert_eq!(n, "runjs__srv__do__a_thing");
        assert_eq!(
            parse_stub_tool_name("runjs__", &n),
            Some(("srv".to_string(), "do__a_thing".to_string()))
        );
    }

    #[test]
    fn parse_stub_rejects_non_stub_names() {
        // Built-in MCPJS tools should not be misclassified as stubs.
        assert_eq!(parse_stub_tool_name("runjs__", "run_js"), None);
        assert_eq!(parse_stub_tool_name("runjs__", "get_execution"), None);
        // Missing separator after server name.
        assert_eq!(parse_stub_tool_name("runjs__", "runjs__github"), None);
        // Empty server or tool segment.
        assert_eq!(parse_stub_tool_name("runjs__", "runjs____tool"), None);
        assert_eq!(parse_stub_tool_name("runjs__", "runjs__server__"), None);
        // Wrong prefix.
        assert_eq!(parse_stub_tool_name("runjs__", "mcp__server__tool"), None);
        // Empty prefix is treated as "no stub recognition".
        assert_eq!(parse_stub_tool_name("", "server__tool"), None);
    }

    #[test]
    fn make_stub_tool_preserves_schema_and_rewrites_description() {
        let upstream = tool("create_issue", "Create a GitHub issue.");
        let stub = make_stub_tool("runjs__", "github", &upstream);
        assert_eq!(stub.name, "runjs__github__create_issue");
        // Schema is the *same Arc* — stubs share the upstream schema.
        assert!(StdArc::ptr_eq(&stub.input_schema, &upstream.input_schema));
        // Description hints at run_js usage and includes original docs.
        let desc = stub.description.expect("description");
        assert!(
            desc.contains("run_js"),
            "description should mention run_js: {}",
            desc
        );
        assert!(
            desc.contains("mcp.callTool"),
            "description should mention mcp.callTool: {}",
            desc
        );
        assert!(desc.contains("Create a GitHub issue."));
    }

    #[test]
    fn make_stub_handles_missing_description() {
        let upstream = Tool::new_with_raw("ping", None, schema(json!({})));
        let stub = make_stub_tool("runjs__", "infra", &upstream);
        let desc = stub.description.unwrap();
        assert!(desc.contains("run_js"));
        // No trailing duplicated newlines from empty original docs.
        assert!(!desc.contains("\n\n\n"));
    }

    #[test]
    fn stub_call_instructions_includes_args() {
        let mut args = serde_json::Map::new();
        args.insert("title".into(), json!("hello"));
        let text = stub_call_instructions("github", "create_issue", Some(&args));
        assert!(text.contains("mcp.callTool"));
        assert!(text.contains("\"github\""));
        assert!(text.contains("\"create_issue\""));
        assert!(text.contains("\"title\""));
        assert!(text.contains("\"hello\""));
    }

    #[test]
    fn stub_call_instructions_handles_no_args() {
        let text = stub_call_instructions("srv", "ping", None);
        assert!(text.contains("mcp.callTool"));
        // Should render an empty object placeholder, not "null".
        assert!(text.contains("{}") || text.contains("{\n}"));
    }

    #[test]
    fn manager_stub_tools_lists_every_upstream_tool() {
        let mut by_server = HashMap::new();
        by_server.insert(
            "github".to_string(),
            vec![tool("create_issue", "doc"), tool("close_issue", "doc")],
        );
        by_server.insert("infra".to_string(), vec![tool("ping", "doc")]);
        let mgr = McpClientManager::from_tools_for_test(by_server);

        let mut names: Vec<String> = mgr
            .stub_tools()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                "runjs__github__close_issue".to_string(),
                "runjs__github__create_issue".to_string(),
                "runjs__infra__ping".to_string(),
            ]
        );
    }

    #[test]
    fn malformed_stub_inputs_do_not_break_valid_siblings_or_yield_instructions() {
        for input in [
            json!({}),
            json!({"type":"bad-type"}),
            json!({"type":"string"}),
            json!({"type":"object","properties":[]}),
            json!({"type":"object","properties":{"query":null}}),
            json!({"type":"object","required":"query"}),
            json!({"type":"object","required":[1]}),
        ] {
            let bad = Tool::new("broken", "", input.as_object().unwrap().clone());
            let manager = McpClientManager::from_tools_for_test(HashMap::from([(
                "east".into(),
                vec![bad, tool("search", "")],
            )]));
            let listed = manager.stub_tools();
            assert_eq!(listed.len(), 1, "{input}");
            assert_eq!(listed[0].name, "runjs__east__search");
            assert!(
                manager
                    .stub_call_response("runjs__east__broken", None)
                    .is_none()
            );
            assert!(
                manager
                    .stub_call_response("runjs__east__search", None)
                    .is_some()
            );
        }
    }

    #[test]
    fn ambiguous_stub_names_are_excluded_before_visibility_filtering_per_source() {
        let mut hidden = tool("mixed", "");
        hidden.meta = Some(serde_json::from_value(json!({"ui":{"visibility":["app"]}})).unwrap());
        let east = vec![
            tool("duplicate", ""),
            tool("mixed", ""),
            tool("duplicate", ""),
            hidden,
        ];
        assert!(stub_candidates(&east).next().is_none());
        let manager = McpClientManager::from_tools_for_test(HashMap::from([
            ("east".into(), east),
            ("west".into(), vec![tool("mixed", "")]),
        ]));
        let listed = manager.stub_tools();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "runjs__west__mixed");
        for name in ["runjs__east__duplicate", "runjs__east__mixed"] {
            assert!(manager.stub_call_response(name, None).is_none());
        }
        assert!(
            manager
                .stub_call_response("runjs__west__mixed", None)
                .is_some()
        );
    }

    #[test]
    fn manager_stub_tools_honours_custom_prefix() {
        let mut by_server = HashMap::new();
        by_server.insert("github".to_string(), vec![tool("create_issue", "doc")]);
        let mgr = McpClientManager::from_tools_for_test(by_server).with_stub_config(StubConfig {
            prefix: "rj_".to_string(),
            enabled: true,
        });

        let names: Vec<String> = mgr
            .stub_tools()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        assert_eq!(names, vec!["rj_github__create_issue".to_string()]);

        // And the dispatcher recognises the custom-prefixed name.
        let resp = mgr.stub_call_response("rj_github__create_issue", None);
        assert!(resp.is_some());
        // The default-prefix name is no longer recognised.
        assert!(
            mgr.stub_call_response("runjs__github__create_issue", None)
                .is_none()
        );
    }

    #[test]
    fn manager_stub_tools_empty_when_disabled() {
        let mut by_server = HashMap::new();
        by_server.insert("github".to_string(), vec![tool("create_issue", "doc")]);
        let mgr = McpClientManager::from_tools_for_test(by_server).with_stub_config(StubConfig {
            prefix: "runjs__".to_string(),
            enabled: false,
        });

        // No stub tools advertised at all.
        assert!(mgr.stub_tools().is_empty());
        // And calls to stub-shaped names fall through (return None, so the
        // caller can dispatch as a normal tool / report not-found).
        assert!(
            mgr.stub_call_response("runjs__github__create_issue", None)
                .is_none()
        );
    }

    #[test]
    fn manager_stub_call_response_matches_known_stub() {
        let mut by_server = HashMap::new();
        by_server.insert("github".to_string(), vec![tool("create_issue", "doc")]);
        let mgr = McpClientManager::from_tools_for_test(by_server);

        let mut args = serde_json::Map::new();
        args.insert("title".into(), json!("hi"));
        let resp = mgr
            .stub_call_response("runjs__github__create_issue", Some(&args))
            .expect("stub should match");
        // Expect a single text content block with usage instructions.
        assert_eq!(resp.is_error, Some(false));
        assert_eq!(resp.content.len(), 1);
        let json = serde_json::to_value(&resp.content[0]).unwrap();
        let text = json
            .get("text")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        assert!(text.contains("mcp.callTool"));
        assert!(text.contains("github"));
        assert!(text.contains("create_issue"));
    }

    #[test]
    fn manager_stub_call_response_returns_none_for_unknowns() {
        let mut by_server = HashMap::new();
        by_server.insert("github".to_string(), vec![tool("create_issue", "doc")]);
        let mgr = McpClientManager::from_tools_for_test(by_server);

        // Built-in tool names: not stubs.
        assert!(mgr.stub_call_response("run_js", None).is_none());
        // Stub-shaped name but unknown server.
        assert!(mgr.stub_call_response("runjs__other__tool", None).is_none());
        // Stub-shaped name with known server but unknown tool.
        assert!(
            mgr.stub_call_response("runjs__github__delete_issue", None)
                .is_none()
        );
        // Default-prefix dispatcher should reject the old `mcp__` prefix.
        assert!(
            mgr.stub_call_response("mcp__github__create_issue", None)
                .is_none()
        );
    }

    #[test]
    fn stdio_auth_warning_is_emitted_and_auth_is_ignored() {
        let config = McpServerConfig {
            name: "legacy".to_string(),
            transport: McpServerTransport::Stdio {
                command: "legacy-mcp".to_string(),
                args: Vec::new(),
                env: HashMap::new(),
            },
            auth: Some(McpServerAuth::OauthBrowser {
                scope: None,
                client_id: None,
                client_secret: None,
                authorization_server: None,
                trusted_origins: Vec::new(),
                redirect_port: None,
                token_cache: None,
            }),
        };

        config
            .validate_for_connection()
            .expect("stdio auth should remain compatible");

        let mut warning = None;
        emit_stdio_auth_warning(&config, |message| warning = Some(message));
        assert_eq!(warning, Some(STDIO_AUTH_IGNORED_WARNING));
    }

    #[test]
    fn make_stub_drops_annotations_with_nulls() {
        use rmcp::model::ToolAnnotations;

        // Simulate GitHub MCP server: hints with None values that would
        // serialize as JSON null and break Claude Code SDK's Zod validator.
        let mut annotations = ToolAnnotations::default();
        annotations.title = Some("Create a GitHub issue".into());
        let mut upstream = Tool::new(
            "create_issue",
            "Create issue",
            schema(json!({"title": {"type": "string"}})),
        );
        upstream.annotations = Some(annotations);
        let stub = make_stub_tool("runjs__", "github", &upstream);

        // Stubs should never carry upstream annotations — they are discovery
        // mechanisms, not executable tools, so behavioral hints are misleading.
        let json = serde_json::to_value(&stub).unwrap();
        assert!(
            json.get("annotations").is_none(),
            "stub annotations should be absent to avoid null serialization issues"
        );
    }

    #[test]
    fn make_stub_drops_annotations_even_when_valid() {
        use rmcp::model::ToolAnnotations;

        // Even fully valid annotations are dropped — stubs don't execute.
        let mut annotations = ToolAnnotations::default();
        annotations.title = Some("Get file".into());
        annotations.read_only_hint = Some(true);
        annotations.destructive_hint = Some(false);
        annotations.idempotent_hint = Some(true);
        annotations.open_world_hint = Some(false);
        let mut upstream = Tool::new(
            "get_file",
            "Get file contents",
            schema(json!({"path": {"type": "string"}})),
        );
        upstream.annotations = Some(annotations);
        let stub = make_stub_tool("runjs__", "github", &upstream);

        let json = serde_json::to_value(&stub).unwrap();
        assert!(
            json.get("annotations").is_none(),
            "stub annotations should be absent"
        );
    }
}

#[cfg(test)]
#[tokio::test]
async fn upstream_connection_denied_before_handshake() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = McpServerConfig {
        name: "calendar".into(),
        transport: McpServerTransport::Http {
            url: format!(
                "http://{}/mcp?private=redacted",
                listener.local_addr().unwrap()
            ),
        },
        auth: None,
    };
    let Err(error) = McpClientManager::connect(vec![config]).await else {
        panic!("unapproved connection succeeded")
    };
    assert!(error.contains("denied"), "{error}");
    assert!(!error.contains("private"));
    assert!(
        tokio::time::timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
}
