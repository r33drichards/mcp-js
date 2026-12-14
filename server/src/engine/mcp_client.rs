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

use crate::service_io::ServiceIo;
use serde_json::json;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

use deno_core::{JsRuntime, OpState, op2};
use deno_error::JsErrorBox;
use serde::{Deserialize, Serialize};

use rmcp::RoleClient;
use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock, Tool};
use rmcp::service::Peer;

// ── Configuration ────────────────────────────────────────────────────────

/// Authentication configuration for HTTP-based MCP server connections.
///
/// Only available via `--mcp-config` JSON file (too complex for CLI flags).
/// HTTP and SSE connections fail closed until OAuth runtime support is added;
/// stdio connections continue to use their existing process transport.
#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpServerAuth {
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
        #[serde(default)]
        redirect_port: Option<u16>,
        #[serde(default)]
        token_cache: Option<String>,
    },
}

impl std::fmt::Debug for McpServerAuth {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OauthBrowser {
                scope,
                client_id,
                client_secret,
                authorization_server,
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
    /// Reject auth-bearing network transports until their OAuth runtime exists.
    pub fn validate_for_connection(&self) -> Result<(), String> {
        if self.auth.is_none() {
            return Ok(());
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

/// The result of a single `connect_one` handshake: a live peer, its tool list,
/// and the task that holds the underlying RunningService alive.
struct ConnectedMcpServer {
    peer: Peer<RoleClient>,
    tools: Vec<Tool>,
    /// Holds the RunningService alive. Aborting this drops the connection.
    _keep_alive: tokio::task::AbortHandle,
}

/// A single-use MCP connection used for disposable execution workers.
///
/// Unlike [`McpClientManager`], this client never probes, reconnects, or
/// retries a failed call. A worker disappearing while it executes guest code
/// is a terminal result for that execution; replaying the same request in a
/// fresh process would turn a fatal guest payload into a restart loop.
pub(crate) struct EphemeralMcpClient {
    io: ServiceIo,
    peer: Peer<RoleClient>,
    keep_alive: tokio::task::AbortHandle,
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
        )
        .await?;
        Ok(Self {
            io,
            peer: connected.peer,
            keep_alive: connected._keep_alive,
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
        self.peer
            .call_tool(request)
            .await
            .map_err(|error| format!("execution worker call failed: {error}"))
    }
}

impl Drop for EphemeralMcpClient {
    fn drop(&mut self) {
        // Dropping the peer closes its stdio pipes; aborting the owner task
        // makes that happen promptly on timeout or cancellation as well.
        self.keep_alive.abort();
    }
}

/// The live connection for one downstream server. Swapped wholesale by
/// `reconnect` when the server goes unhealthy (e.g. the downstream restarted),
/// so an established connection can self-heal without restarting MCPJS.
struct LiveConn {
    peer: Peer<RoleClient>,
    /// Holds the RunningService alive; aborted when the connection is replaced.
    keep_alive: tokio::task::AbortHandle,
}

/// A named downstream server: the config needed to reconnect, plus the current
/// live connection behind a lock so a background liveness task (or a failed
/// `call_tool`) can replace it in place.
struct ServerConn {
    io: ServiceIo,
    config: McpServerConfig,
    live: RwLock<LiveConn>,
}

/// How often the background liveness task probes each downstream connection.
const LIVENESS_INTERVAL: Duration = Duration::from_secs(20);

/// A cheap round-trip that fails if the transport is disconnected. Used both as
/// the periodic liveness probe and to tell a dead connection apart from a
/// genuine tool error inside `call_tool`.
async fn is_healthy(peer: &Peer<RoleClient>, server: &ServerConn) -> Result<bool, String> {
    discover_tools(peer, &server.config.name, &server.io)
        .await
        .map(|result| result.is_ok())
}

/// Approval covers just one page of a remote catalog. A denied probe must
/// not trigger recovery I/O as if the transport had failed.
async fn discover_tools(
    peer: &Peer<RoleClient>,
    name: &str,
    io: &ServiceIo,
) -> Result<Result<Vec<Tool>, String>, String> {
    let mut tools = Vec::new();
    let mut cursor = None;
    loop {
        io.check(
            "mcp.discover",
            json!({"server":name, "continuation":cursor.is_some()}),
        )?;
        let page = match peer
            .list_tools(Some(
                rmcp::model::PaginatedRequestParams::default().with_cursor(cursor),
            ))
            .await
        {
            Ok(page) => page,
            Err(error) => return Ok(Err(format!("Failed to list tools from '{name}': {error}"))),
        };
        tools.extend(page.tools);
        cursor = page.next_cursor;
        if cursor.is_none() {
            return Ok(Ok(tools));
        }
    }
}

/// Re-run the handshake for a server and swap in the fresh peer, aborting the
/// stale RunningService. Tools are intentionally left as first-connect values.
async fn reconnect(server: &ServerConn) -> Result<(), String> {
    let fresh = connect_one(&server.config, &server.io).await?;
    let mut live = server.live.write().await;
    live.keep_alive.abort();
    live.peer = fresh.peer;
    live.keep_alive = fresh._keep_alive;
    Ok(())
}

/// Spawn a detached task that periodically health-checks one server and
/// reconnects it when the probe fails.
fn spawn_liveness(server: Arc<ServerConn>, shutdown: CancellationToken) {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = tokio::time::sleep(LIVENESS_INTERVAL) => {}
            }
            let peer = { server.live.read().await.peer.clone() };
            if !matches!(is_healthy(&peer, &server).await, Ok(false)) {
                continue;
            }
            if shutdown.is_cancelled() {
                break;
            }
            tracing::warn!(
                "MCP server '{}' failed liveness check; reconnecting...",
                server.config.name
            );
            match reconnect(&server).await {
                Ok(()) => tracing::info!("MCP server '{}' reconnected", server.config.name),
                Err(e) => tracing::warn!(
                    "MCP server '{}' reconnect attempt failed: {} (will retry)",
                    server.config.name,
                    e
                ),
            }
        }
    });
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
/// `tools_by_server` is the source of truth for tool listings (and the basis
/// for the auto-generated MCP tool stubs that MCPJS exposes to its own
/// clients). It is populated alongside `servers` during `connect()`, and can
/// be populated independently for tests via `from_tools_for_test()`.
#[derive(Clone)]
pub struct McpClientManager {
    io: ServiceIo,
    tools_by_server: Arc<HashMap<String, Vec<Tool>>>,
    servers: Arc<HashMap<String, Arc<ServerConn>>>,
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
        let mut servers = HashMap::new();
        let mut tools_by_server: HashMap<String, Vec<Tool>> = HashMap::new();
        let shutdown = CancellationToken::new();

        for config in configs {
            tracing::info!("Connecting to MCP server '{}'...", config.name);
            let connected = connect_one(&config, &io).await?;

            tracing::info!(
                "MCP server '{}': {} tool(s) available",
                config.name,
                connected.tools.len()
            );
            for tool in &connected.tools {
                tracing::info!("  - {}.{}", config.name, tool.name);
            }

            if servers.contains_key(&config.name) {
                return Err(format!("Duplicate MCP server name: '{}'", config.name));
            }
            let name = config.name.clone();
            tools_by_server.insert(name.clone(), connected.tools.clone());
            let server = Arc::new(ServerConn {
                io: io.clone(),
                config,
                live: RwLock::new(LiveConn {
                    peer: connected.peer,
                    keep_alive: connected._keep_alive,
                }),
            });
            // Self-heal: probe this connection periodically and reconnect if the
            // downstream server restarts (the long-lived handshake otherwise
            // stays dead until MCPJS is restarted).
            spawn_liveness(server.clone(), shutdown.clone());
            servers.insert(name, server);
        }

        Ok(Self {
            io,
            tools_by_server: Arc::new(tools_by_server),
            servers: Arc::new(servers),
            stub_config: StubConfig::default(),
            runtime: Some(tokio::runtime::Handle::current()),
            shutdown,
        })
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
            tools_by_server: Arc::new(tools_by_server),
            servers: Arc::new(HashMap::new()),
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
        for server in self.servers.values() {
            server.live.read().await.keep_alive.abort();
        }
        self.servers.len() as u64
    }

    /// List connected server names.
    pub fn server_names(&self) -> Vec<String> {
        self.tools_by_server.keys().cloned().collect()
    }

    /// List tools, optionally filtered by server name.
    pub fn list_tools(&self, server_name: Option<&str>) -> Result<Vec<ToolInfo>, String> {
        match server_name {
            Some(name) => {
                let tools = self.tools_by_server.get(name).ok_or_else(|| {
                    format!(
                        "MCP server '{}' not found. Available: {:?}",
                        name,
                        self.server_names()
                    )
                })?;
                Ok(tools.iter().map(|t| ToolInfo::from_tool(name, t)).collect())
            }
            None => {
                let mut all = Vec::new();
                for (name, tools) in self.tools_by_server.as_ref() {
                    for tool in tools {
                        all.push(ToolInfo::from_tool(name, tool));
                    }
                }
                Ok(all)
            }
        }
    }

    /// Generate stub `Tool` definitions for every upstream tool. These are
    /// intended to be served by MCPJS's own MCP server so that an external
    /// agent can discover the tool via MCP tool-list/search but invoke it
    /// through the JavaScript runtime (`run_js` → `mcp.callTool(...)`).
    /// Returns an empty vec when stub exposure is disabled in the config.
    pub fn stub_tools(&self) -> Vec<Tool> {
        if !self.stub_config.enabled || self.io.check("mcp.listStubs", json!({})).is_err() {
            return Vec::new();
        }
        let mut out = Vec::new();
        for (server, tools) in self.tools_by_server.as_ref() {
            for tool in tools {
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
        let tools = self.tools_by_server.get(&server)?;
        if !tools.iter().any(|t| t.name.as_ref() == tool) {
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
            .ok_or_else(|| {
                format!(
                    "MCP server '{}' not found. Available: {:?}",
                    server_name,
                    self.server_names()
                )
            })?
            .clone();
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

            let peer = { server.live.read().await.peer.clone() };
            // The request is consumed by this one physical attempt. The
            // recovery branch cannot replay it without explicitly constructing
            // a new request, keeping transparent retries out of the normal path.
            server
                .io
                .check("mcp.call", json!({"server":server_name, "tool":tool_name}))?;
            let result = match peer.call_tool(req).await {
                Ok(r) => r,
                Err(e) => {
                    // A call can fail because the tool errored OR because the
                    // downstream connection died (e.g. the server restarted).
                    // Probe to tell them apart: if the connection is still
                    // healthy the error is genuine. A dead connection leaves the
                    // tool outcome ambiguous, so reconnect for future calls but
                    // never replay this request: it may already have taken effect.
                    if is_healthy(&peer, &server).await? {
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
                    let recovery = match reconnect(&server).await {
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

/// Wrap the transport so notifications and handshakes cannot bypass the
/// per-message decisions. Closing a dead peer always remains possible.
struct CheckedTransport<T> {
    inner: T,
    server: String,
    io: ServiceIo,
    authenticated: bool,
}

impl<T: rmcp::transport::Transport<RoleClient>> rmcp::transport::Transport<RoleClient>
    for CheckedTransport<T>
{
    type Error = std::io::Error;

    fn send(
        &mut self,
        item: rmcp::service::TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let check = self
            .io
            .check("mcp.send", json!({"server":self.server}))
            .and_then(|()| {
                if self.authenticated {
                    self.io
                        .check("mcp.attachCredential", json!({"server":self.server}))
                } else {
                    Ok(())
                }
            });
        let send = check.map(|()| self.inner.send(item));
        async move {
            let send = send.map_err(std::io::Error::other)?;
            send.await.map_err(std::io::Error::other)
        }
    }

    async fn receive(&mut self) -> Option<rmcp::service::RxJsonRpcMessage<RoleClient>> {
        self.io
            .check("mcp.receive", json!({"server":self.server}))
            .ok()?;
        self.inner.receive().await
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        self.inner.close().await.map_err(std::io::Error::other)
    }
}

fn checked<T>(inner: T, config: &McpServerConfig, io: &ServiceIo) -> CheckedTransport<T> {
    CheckedTransport {
        inner,
        server: config.name.clone(),
        io: io.clone(),
        authenticated: matches!(config.transport, McpServerTransport::Http { .. })
            && config.auth.is_some(),
    }
}

async fn connect_one(
    config: &McpServerConfig,
    io: &ServiceIo,
) -> Result<ConnectedMcpServer, String> {
    use rmcp::ServiceExt;

    config.validate_for_connection()?;

    match &config.transport {
        McpServerTransport::Stdio { command, args, env } => {
            io.check(
                "mcp.connect",
                json!({"server":config.name,"transport":"stdio"}),
            )?;
            emit_stdio_auth_warning(config, |message| {
                tracing::warn!(server = %config.name, "{message}");
            });
            let mut cmd = tokio::process::Command::new(command);
            cmd.args(args);
            for (k, v) in env {
                cmd.env(k, v);
            }
            let transport = rmcp::transport::TokioChildProcess::new(cmd)
                .map_err(|e| format!("Failed to spawn '{}': {}", command, e))?;

            let service: rmcp::service::RunningService<RoleClient, ()> =
                ().serve(checked(transport, config, io))
                    .await
                    .map_err(|e| {
                        format!("MCP client handshake with '{}' failed: {}", config.name, e)
                    })?;

            let peer = service.peer().clone();
            let tools = discover_tools(&peer, &config.name, io).await??;

            let keep_alive = tokio::spawn(async move {
                let _ = service.waiting().await;
            });

            Ok(ConnectedMcpServer {
                peer,
                tools,
                _keep_alive: keep_alive.abort_handle(),
            })
        }
        McpServerTransport::Sse { url } => {
            // The standalone SSE client transport was removed in rmcp 1.x; the
            // Streamable HTTP client transport is its replacement and speaks to
            // the same `/mcp`-style endpoints modern MCP servers expose.
            io.check("mcp.connect", json!({"server":config.name,"transport":"sse",
                "origin":url::Url::parse(url).map_err(|_|"invalid upstream URL")?.origin().ascii_serialization()}))?;
            let transport = rmcp::transport::StreamableHttpClientTransport::from_uri(url.clone());

            let service: rmcp::service::RunningService<RoleClient, ()> =
                ().serve(checked(transport, config, io))
                    .await
                    .map_err(|e| {
                        format!("MCP client handshake with '{}' failed: {}", config.name, e)
                    })?;

            let peer = service.peer().clone();
            let tools = discover_tools(&peer, &config.name, io).await??;

            let keep_alive = tokio::spawn(async move {
                let _ = service.waiting().await;
            });

            Ok(ConnectedMcpServer {
                peer,
                tools,
                _keep_alive: keep_alive.abort_handle(),
            })
        }
        McpServerTransport::Http { url } => {
            let oauth = match &config.auth {
                Some(McpServerAuth::OauthBrowser {
                    scope,
                    client_id,
                    client_secret,
                    authorization_server,
                    redirect_port,
                    token_cache,
                }) => Some((
                    scope.as_deref(),
                    client_id.as_deref(),
                    client_secret.as_deref(),
                    authorization_server.as_deref(),
                    *redirect_port,
                    token_cache.as_deref(),
                )),
                None => None,
            };
            let mut retried_unauthorized = false;

            loop {
                io.check("mcp.connect", json!({"server":config.name, "transport":"http",
                    "origin":url::Url::parse(url).map_err(|_|"invalid upstream URL")?.origin().ascii_serialization()}))?;
                let token = if let Some((
                    scope,
                    client_id,
                    client_secret,
                    authorization_server,
                    redirect_port,
                    token_cache,
                )) = oauth
                {
                    Some(
                        super::mcp_oauth::resolve_browser_oauth(
                            io,
                            &config.name,
                            url,
                            scope,
                            client_id,
                            client_secret,
                            authorization_server,
                            redirect_port,
                            token_cache,
                        )
                        .await?,
                    )
                } else {
                    None
                };
                let transport = match token {
                    Some(token) => {
                        use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
                        let transport_config =
                            StreamableHttpClientTransportConfig::with_uri(url.clone())
                                .auth_header(token);
                        rmcp::transport::StreamableHttpClientTransport::from_config(
                            transport_config,
                        )
                    }
                    None => rmcp::transport::StreamableHttpClientTransport::from_uri(url.clone()),
                };

                let service: rmcp::service::RunningService<RoleClient, ()> =
                    match ().serve(checked(transport, config, io)).await {
                        Ok(service) => service,
                        Err(error)
                            if oauth.is_some()
                                && !retried_unauthorized
                                && is_oauth_unauthorized(&error) =>
                        {
                            let token_cache = oauth.and_then(|value| value.5);
                            super::mcp_oauth::invalidate_cached_access_token(
                                io,
                                &config.name,
                                token_cache,
                            )?;
                            retried_unauthorized = true;
                            continue;
                        }
                        Err(error) => {
                            return Err(format!(
                                "MCP client handshake with '{}': {}",
                                config.name, error
                            ));
                        }
                    };

                let peer = service.peer().clone();
                let tools = discover_tools(&peer, &config.name, io).await??;

                let keep_alive = tokio::spawn(async move {
                    let _ = service.waiting().await;
                });

                return Ok(ConnectedMcpServer {
                    peer,
                    tools,
                    _keep_alive: keep_alive.abort_handle(),
                });
            }
        }
    }
}

fn is_oauth_unauthorized(error: &rmcp::service::ClientInitializeError) -> bool {
    let rmcp::service::ClientInitializeError::TransportError {
        error: transport, ..
    } = error
    else {
        return false;
    };
    transport.error.to_string() == "Auth required"
}

// ── OpState config ───────────────────────────────────────────────────────

/// Configuration stored in deno_core's OpState for the MCP ops.
#[derive(Clone)]
pub struct McpConfig {
    provider: McpToolProvider,
    /// Required hook chain for `mcp.callTool()` calls: pre hooks may deny or
    /// mutate the call (server/tool/arguments), the policy gates the
    /// effective call, post hooks may deny or mutate the tool result.
    hooks: std::sync::Arc<super::hooks::HookChain>,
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
        let hooks = match (&provider, hooks) {
            (McpToolProvider::Upstream(_), Some(hooks)) if hooks.has_pre_authorizer() => hooks,
            (McpToolProvider::Upstream(_), _) => return None,
            (McpToolProvider::Host(_), Some(hooks)) => hooks,
            (McpToolProvider::Host(_), None) => std::sync::Arc::new(
                super::hooks::HookChain::permissive("request-scoped host tools"),
            ),
        };
        Some(Self { provider, hooks })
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

/// OPA policy input for MCP tool calls.
#[derive(Serialize)]
struct McpToolPolicyInput {
    operation: &'static str,
    server: String,
    tool: String,
    arguments: serde_json::Value,
}

/// The call fields a pre hook may have mutated, extracted back out of the
/// effective hook-chain input.
#[derive(serde::Deserialize)]
struct EffectiveMcpCall {
    server: String,
    tool: String,
    #[serde(default)]
    arguments: serde_json::Value,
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
        (config.provider.clone(), config.hooks.clone())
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
        let mut server_name = server_name;
        let mut tool_name = tool_name;
        let mut arguments = arguments;

        // Layered-stack mode: the tool call is the innermost layer; layers
        // may rewrite the call, short-circuit with a synthetic result,
        // retry, or transform the result.
        if hooks.has_stack() {
            let policy_input = McpToolPolicyInput {
                operation: "mcp_call_tool",
                server: server_name.clone(),
                tool: tool_name.clone(),
                arguments: arguments
                    .as_ref()
                    .map(|a| serde_json::Value::Object(a.clone()))
                    .unwrap_or(serde_json::Value::Null),
            };
            let input_value = serde_json::to_value(&policy_input).map_err(|e| {
                JsErrorBox::generic(format!("mcp.callTool: failed to serialize input: {}", e))
            })?;
            let provider = provider.clone();
            let executor: super::hooks::StackExecutor =
                std::sync::Arc::new(move |effective: serde_json::Value| {
                    let provider = provider.clone();
                    Box::pin(async move {
                        let eff: EffectiveMcpCall = serde_json::from_value(effective)
                            .map_err(|e| format!("mcp.callTool: invalid effective input: {}", e))?;
                        let arguments = match eff.arguments {
                            serde_json::Value::Object(map) => Some(map),
                            serde_json::Value::Null => None,
                            other => {
                                return Err(format!(
                                    "mcp.callTool: layer produced non-object arguments: {}",
                                    other
                                ));
                            }
                        };
                        provider.call_tool(&eff.server, &eff.tool, arguments).await
                    })
                        as std::pin::Pin<Box<dyn std::future::Future<Output = _> + Send>>
                });
            let output = hooks
                .run_stack_full(input_value, |_| Ok(()), executor)
                .await
                .map_err(|e| JsErrorBox::generic(e))?;
            return Ok(output.to_string());
        }

        // Every injected MCP provider has a hook chain; run it before dispatch
        // and let a hook rewrite the effective call when configured to do so.
        let policy_input = McpToolPolicyInput {
            operation: "mcp_call_tool",
            server: server_name.clone(),
            tool: tool_name.clone(),
            arguments: arguments
                .as_ref()
                .map(|a| serde_json::Value::Object(a.clone()))
                .unwrap_or(serde_json::Value::Null),
        };
        let input_value = serde_json::to_value(&policy_input).map_err(|e| {
            JsErrorBox::generic(format!(
                "mcp.callTool: failed to serialize policy input: {}",
                e
            ))
        })?;
        let effective =
            match hooks.run_pre(input_value).await.map_err(|e| {
                JsErrorBox::generic(format!("mcp.callTool: hook chain error: {}", e))
            })? {
                super::hooks::PreOutcome::Allow(v) => {
                    super::hooks::verify_operation(&v, "mcp_call_tool", "mcp.callTool")
                        .map_err(JsErrorBox::generic)?;
                    v
                }
                super::hooks::PreOutcome::Deny(deny) => {
                    return Err(JsErrorBox::generic(format!(
                        "mcp.callTool {}: {}.{} is not allowed",
                        deny, server_name, tool_name
                    )));
                }
            };

        let eff: EffectiveMcpCall = serde_json::from_value(effective.clone()).map_err(|e| {
            JsErrorBox::generic(format!(
                "mcp.callTool: invalid effective input after pre hooks: {}",
                e
            ))
        })?;
        server_name = eff.server;
        tool_name = eff.tool;
        arguments = match eff.arguments {
            serde_json::Value::Object(map) => Some(map),
            serde_json::Value::Null => None,
            other => {
                return Err(JsErrorBox::generic(format!(
                    "mcp.callTool: pre hook produced non-object arguments: {}",
                    other
                )));
            }
        };

        let result = provider
            .call_tool(&server_name, &tool_name, arguments)
            .await
            .map_err(|e| JsErrorBox::generic(e))?;

        // Post hooks see {"input": <effective call>, "output": <tool result>}
        // and may mutate or deny the result.
        if hooks.has_post() {
            return match hooks
                .run_post(&effective, result)
                .await
                .map_err(|e| JsErrorBox::generic(format!("mcp.callTool: post hook error: {}", e)))?
            {
                super::hooks::PostOutcome::Allow(v) => Ok(v.to_string()),
                super::hooks::PostOutcome::Deny(deny) => Err(JsErrorBox::generic(format!(
                    "mcp.callTool result {}: {}.{}",
                    deny, server_name, tool_name
                ))),
            };
        }

        Ok(result.to_string())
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
        .map(|config| config.hooks.clone());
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
        .map(|config| config.hooks.clone());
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
    ops = [op_mcp_call_tool, op_mcp_list_tools, op_mcp_list_servers],
);

/// Create the MCP client extension for use in `RuntimeOptions::extensions`.
pub fn create_extension() -> deno_core::Extension {
    mcp_client_ext::init()
}

// ── Inject mcp JS wrapper into the global scope ─────────────────────────

/// Inject the `globalThis.mcp` JS wrapper. Must be called after the
/// runtime is created (with the mcp_client extension) but before user code runs.
pub fn inject_mcp(runtime: &mut JsRuntime) -> Result<(), String> {
    runtime
        .execute_script("<mcp-setup>", MCP_JS_WRAPPER.to_string())
        .map_err(|e| format!("Failed to install mcp wrapper: {}", e))?;
    Ok(())
}

/// JavaScript wrapper that provides the `globalThis.mcp` API.
const MCP_JS_WRAPPER: &str = r#"
(function() {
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
    globalThis.McpToolError = McpToolError;

    globalThis.mcp = {
        /**
         * Call a tool on a connected MCP server.
         * Throws McpToolError if the tool returns an error result (isError: true).
         * @param {string} serverName - Name of the MCP server
         * @param {string} toolName - Name of the tool to call
         * @param {object} [args] - Arguments to pass to the tool
         * @returns {Promise<{content: Array, isError: boolean}>}
         * @throws {McpToolError} When the tool returns isError: true
         */
        callTool: async function(serverName, toolName, args) {
            if (typeof serverName !== 'string') throw new TypeError('mcp.callTool: serverName must be a string');
            if (typeof toolName !== 'string') throw new TypeError('mcp.callTool: toolName must be a string');
            var argsJson = args ? JSON.stringify(args) : '';
            var raw = await Deno.core.ops.op_mcp_call_tool(serverName, toolName, argsJson);
            var result = JSON.parse(raw);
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
})();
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
