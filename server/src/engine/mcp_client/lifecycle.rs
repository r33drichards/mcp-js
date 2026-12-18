//! Downstream MCP lifecycle. Only the small snapshot swap takes a write lock.
//! In particular, approved I/O and handshakes never block synchronous JS reads.
mod http;
mod legacy;
use super::{
    McpServerAuth, McpServerConfig, McpServerTransport, ProxyConfig, emit_stdio_auth_warning,
};
use crate::engine::mcp_oauth;
use crate::mcp_proxy::{events::stream::Streams, progress::Progress};
use crate::service_io::ServiceIo;
pub(crate) use http::EventHeaders;
pub(crate) use legacy::{Isolated, LegacyFeed, LegacyHub, WatchState};
use rmcp::model::{
    ClientCapabilities, ClientJsonRpcMessage, ClientRequest, GetMeta, PaginatedRequestParams,
    ProtocolVersion, RequestMetaObject, ServerPeerInfo, Tool,
};
use rmcp::service::{ClientInitializeError, RunningService, RxJsonRpcMessage, TxJsonRpcMessage};
use rmcp::transport::{
    StreamableHttpClientTransport, TokioChildProcess, Transport,
    streamable_http_client::StreamableHttpClientTransportConfig,
};
use rmcp::{
    ClientCacheConfig, ClientLifecycleMode, ClientServiceExt, Peer, RoleClient, ServiceError,
};
use serde_json::json;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::sync::{Notify, Semaphore};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;

const LIVENESS_INTERVAL: Duration = Duration::from_secs(20);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const CATALOG_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_TOOL_PAGES: usize = 1024;

#[derive(Clone)]
pub(crate) struct ProxySource {
    pub peer: Peer<RoleClient>,
    pub info: Arc<ServerPeerInfo>,
    pub tools: Arc<[Tool]>,
    pub generation: u64,
    /// Stable across reconnects, distinct when the configured endpoint changes.
    pub identity: String,
    pub progress: Arc<Progress>,
    pub events: Arc<Streams>,
    pub legacy: Arc<LegacyHub>,
    pub stdio: bool,
}

pub(super) struct LiveConn {
    // Dropping the owner cancels the SDK service even if snapshots still exist.
    pub(super) service: RunningService<RoleClient, ()>,
    source: ProxySource,
    signals: Arc<ConnectionSignals>,
}

pub(super) enum Catalog {
    Live(Arc<ServerConn>),
    #[cfg(test)]
    Snapshot(Arc<[Tool]>),
}

impl Catalog {
    pub(super) fn connection(&self) -> Option<&Arc<ServerConn>> {
        match self {
            Self::Live(server) => Some(server),
            #[cfg(test)]
            Self::Snapshot(_) => None,
        }
    }

    pub(super) fn tools(&self) -> Arc<[Tool]> {
        match self {
            Self::Live(server) => server.live.read().unwrap().source.tools.clone(),
            #[cfg(test)]
            Self::Snapshot(tools) => tools.clone(),
        }
    }
}

#[derive(Default, Clone)]
pub(super) struct ClientMode {
    opted_in: bool,
    http_extensions: bool,
    optional_tools: bool,
    excluded_env: Arc<[String]>,
    apps: bool,
}

impl ClientMode {
    fn stdio_command(
        &self,
        command: &str,
        args: &[String],
        env: &std::collections::HashMap<String, String>,
    ) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new(command);
        cmd.args(args).envs(env);
        // Never let stdio sources inherit or override HTTP tokens or webhook keys.
        for name in self.excluded_env.iter() {
            cmd.env_remove(name);
        }
        cmd
    }
}

pub(super) struct ServerConn {
    pub(super) io: ServiceIo,
    config: McpServerConfig,
    mode: ClientMode,
    live: RwLock<LiveConn>,
    reconnecting: Semaphore,
    refreshing: Semaphore,
    changed: Arc<Notify>,
    shutdown: CancellationToken,
}

impl ServerConn {
    pub(super) async fn connect(
        config: McpServerConfig,
        io: &ServiceIo,
        proxy: &ProxyConfig,
        shutdown: &CancellationToken,
        excluded_env: Arc<[String]>,
    ) -> Result<Arc<Self>, String> {
        tracing::info!("Connecting to MCP server '{}'...", config.name);
        let mode = ClientMode {
            opted_in: proxy.opted_in(&config.name),
            optional_tools: proxy.content_only(&config.name),
            excluded_env,
            apps: proxy.enabled(&config.name, "apps"),
            http_extensions: proxy.enabled(&config.name, "logging")
                || proxy.enabled(&config.name, "events"),
        };
        let live = connect_one(&config, io, &mode, 1).await?;
        tracing::info!(
            "MCP server '{}': {} tool(s) available",
            config.name,
            live.source.tools.len()
        );
        Ok(Arc::new(Self {
            config,
            io: io.clone(),
            mode,
            live: RwLock::new(live),
            reconnecting: Semaphore::new(1),
            refreshing: Semaphore::new(1),
            changed: Arc::new(Notify::new()),
            shutdown: shutdown.clone(),
        }))
    }

    pub(super) fn snapshot(&self) -> ProxySource {
        self.live.read().unwrap().source.clone()
    }

    pub(super) fn close(&self) {
        let live = self.live.read().unwrap();
        live.signals.legacy.close();
        live.service.cancellation_token().cancel();
    }

    pub(super) fn spawn_liveness(self: &Arc<Self>) {
        let server = Arc::downgrade(self);
        let shutdown = self.shutdown.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tokio::time::sleep(LIVENESS_INTERVAL) => {}
                }
                let Some(server) = server.upgrade() else {
                    break;
                };
                let source = server.snapshot();
                if matches!(server.probe(&source).await, Ok(false))
                    && server.reconnect(source.generation).await.is_err()
                {
                    tracing::warn!(server = %server.config.name, "MCP reconnect failed, will retry");
                }
            }
        });
    }

    /// A denial is neither a failed liveness probe nor permission to reconnect.
    /// Legacy ping is optional. An unimplemented or ignored ping alone cannot
    /// establish that a still-open legacy transport is gone.
    async fn probe(&self, source: &ProxySource) -> Result<bool, String> {
        let legacy = source.info.protocol_version.has_initialize();
        if source.peer.is_transport_closed() {
            approve_discovery(
                &self.io,
                &self.config.name,
                if legacy { "ping" } else { "server/discover" },
                false,
            )?;
            // A receive denial closes the SDK read loop. Only a subsequent
            // independently approved probe can authorize recovery from it.
            let signals = {
                let live = self.live.read().unwrap();
                if live.source.generation != source.generation {
                    return Ok(true);
                }
                live.signals.clone()
            };
            if signals.receive_denied.load(Ordering::Acquire) {
                self.io
                    .check("mcp.receive", json!({"server":self.config.name}))?;
                signals.receive_denied.store(false, Ordering::Release);
            }
            return Ok(false);
        }
        let probe = async {
            if legacy {
                source
                    .peer
                    .send_request(ClientRequest::PingRequest(Default::default()))
                    .await?;
                Ok(true)
            } else {
                let info = source.peer.discover(RequestMetaObject::new()).await?;
                // A sessionless HTTP server can be replaced in place. Re-negotiate
                // if its capabilities or the selected version have changed.
                Ok(info
                    .supported_versions
                    .contains(&source.info.protocol_version)
                    && info.capabilities == source.info.capabilities
                    && info.server_info() == source.info.server_info)
            }
        };
        match timeout(PROBE_TIMEOUT, probe).await {
            Ok(Ok(healthy)) => Ok(healthy),
            Ok(Err(error)) if transport_failed(&error) => Ok(false),
            Ok(Err(error)) => Err(error.to_string()),
            Err(_) => Ok(legacy),
        }
    }

    pub(super) async fn reconnect(&self, generation: u64) -> Result<(), String> {
        // One handshake per server. Stale failures cannot displace a newer peer.
        let _permit = self
            .reconnecting
            .try_acquire()
            .map_err(|_| "MCP reconnect in progress")?;
        {
            let live = self.live.read().unwrap();
            if live.source.generation != generation {
                return Ok(());
            }
            if live.signals.receive_denied.load(Ordering::Acquire) {
                return Err("MCP receive denied".into());
            }
        }
        let fresh = tokio::select! {
            biased;
            _ = self.shutdown.cancelled() => return Err("MCP client manager is shut down".into()),
            conn = Box::pin(connect_one(&self.config, &self.io, &self.mode, generation + 1)) => conn?,
        };
        let mut live = self.live.write().unwrap();
        if !self.shutdown.is_cancelled() && live.source.generation == generation {
            live.signals.legacy.close();
            *live = fresh;
            self.changed.notify_one();
        }
        Ok(())
    }

    pub(super) async fn refresh_tools(&self, generation: u64) -> Result<bool, String> {
        // A client listener and the background watch can observe the same
        // change. Serialize catalog fetches without blocking normal requests.
        let _permit = self
            .refreshing
            .acquire()
            .await
            .map_err(|_| "MCP catalog unavailable")?;
        let source = self.snapshot();
        if source.generation != generation || self.shutdown.is_cancelled() {
            return Err("Stale MCP connection".into());
        }
        let tools = discover_tools(&source, &self.config.name, &self.io, false).await?;
        let changed = tools != source.tools;
        let mut live = self.live.write().unwrap();
        if live.source.generation != generation || self.shutdown.is_cancelled() {
            return Err("Stale MCP connection".into());
        }
        if changed {
            live.source.tools = tools;
        }
        Ok(changed)
    }
}

pub(crate) fn transport_failed(error: &ServiceError) -> bool {
    match error {
        ServiceError::TransportClosed => true,
        ServiceError::TransportSend(send) => {
            !error.is_authorization_required()
                && error.auth_challenge().is_none()
                && !send
                    .error
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
        }
        _ => false,
    }
}

fn approve_discovery(
    io: &ServiceIo,
    server: &str,
    method: &str,
    continuation: bool,
) -> Result<(), String> {
    io.check(
        "mcp.discover",
        json!({"server":server, "method":method, "continuation":continuation}),
    )
}

async fn discover_tools(
    source: &ProxySource,
    name: &str,
    io: &ServiceIo,
    optional: bool,
) -> Result<Arc<[Tool]>, String> {
    if source.info.capabilities.tools.is_none() {
        return Ok(Arc::from([]));
    }
    timeout(CATALOG_TIMEOUT, async {
        let mut tools = Vec::new();
        let mut cursor = None;
        for _ in 0..MAX_TOOL_PAGES {
            // Content-only policy can grant discovery of the source and
            // still deny one or all pages of tools. Publish no partial list.
            if let Err(error) = approve_discovery(io, name, "tools/list", cursor.is_some()) {
                return if optional {
                    Ok(Arc::from([]))
                } else {
                    Err(error)
                };
            }
            let page = match source
                .peer
                .list_tools(Some(PaginatedRequestParams::default().with_cursor(cursor)))
                .await
            {
                Ok(page) => page,
                Err(ServiceError::McpError(_)) if optional => return Ok(Arc::from([])),
                Err(error) => return Err(format!("Failed to list tools from '{name}': {error}")),
            };
            tools.extend(page.tools);
            cursor = page.next_cursor;
            if cursor.is_none() {
                return Ok(Arc::from(tools));
            }
        }
        Err(format!("Too many tool pages from '{name}'"))
    })
    .await
    .map_err(|_| format!("Tool discovery timed out for '{name}'"))?
}

#[derive(Default)]
pub(super) struct ConnectionSignals {
    apps: bool,
    receive_denied: AtomicBool,
    progress: Arc<Progress>,
    events: Arc<Streams>,
    legacy: Arc<LegacyHub>,
    isolated: Option<bool>,
    /// The shared generation owns the lifetime of all its isolated calls.
    owner_closed: Option<CancellationToken>,
}

/// Handshakes and liveness requests pass through the same checked transport
/// as calls. In particular each SDK discovery attempt needs its own approval.
pub(super) struct CheckedTransport<T> {
    pub(super) inner: T,
    pub(super) server: String,
    pub(super) io: ServiceIo,
    pub(super) authenticated: bool,
    pub(super) signals: Arc<ConnectionSignals>,
    pub(super) opted_in: bool,
}

impl<T: Transport<RoleClient>> Transport<RoleClient> for CheckedTransport<T> {
    type Error = std::io::Error;

    fn send(
        &mut self,
        mut item: TxJsonRpcMessage<RoleClient>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let check = || {
            if self
                .signals
                .owner_closed
                .as_ref()
                .is_some_and(CancellationToken::is_cancelled)
            {
                return Err("Retired MCP source".into());
            }
            if let ClientJsonRpcMessage::Request(request) = &item {
                match &request.request {
                    ClientRequest::DiscoverRequest(_) => {
                        approve_discovery(&self.io, &self.server, "server/discover", false)?
                    }
                    ClientRequest::PingRequest(_) => {
                        approve_discovery(&self.io, &self.server, "ping", false)?
                    }
                    _ => {}
                }
            }
            self.io.check("mcp.send", json!({"server":self.server}))?;
            if self.authenticated {
                self.io
                    .check("mcp.attachCredential", json!({"server":self.server}))?;
            }
            Ok::<_, String>(())
        };
        let send = check().map(|()| {
            if self.opted_in
                && let ClientJsonRpcMessage::Request(r) = &mut item
            {
                self.apply_request_metadata(r);
            }
            if self.opted_in {
                self.signals.events.bind(&item);
            }
            self.inner.send(item)
        });
        async move {
            let send =
                send.map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e))?;
            send.await.map_err(std::io::Error::other)
        }
    }

    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleClient>> {
        if self
            .io
            .check("mcp.receive", json!({"server":self.server}))
            .is_err()
        {
            self.signals.receive_denied.store(true, Ordering::Release);
            return None;
        }
        let item = if let Some(owner) = &self.signals.owner_closed {
            tokio::select! {
                biased;
                _ = owner.cancelled() => return None,
                item = self.inner.receive() => item?,
            }
        } else {
            self.inner.receive().await?
        };
        if self.opted_in {
            self.signals.progress.receive(&item);
            self.signals.events.receive(&item);
            self.signals.legacy.receive(&item);
            if self.signals.isolated.is_some() {
                self.signals.progress.isolated_log(&item, &self.server);
            }
        }
        Some(item)
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        self.signals.legacy.close();
        self.inner.close().await.map_err(std::io::Error::other)
    }
}

impl<T> CheckedTransport<T> {
    /// rmcp sets connection defaults on the request envelope, which take
    /// precedence over typed parameters. Only the router constructs these
    /// parameters. Never copy the incoming request's metadata wholesale.
    fn apply_request_metadata(&self, request: &mut rmcp::model::JsonRpcRequest<ClientRequest>) {
        // Modern peers negotiate extensions per request. A task grant on the
        // originating tools/call does not carry over to its follow-up requests.
        let task_caps = || ClientCapabilities::builder().enable_tasks().build();
        let extensions = match &request.request {
            ClientRequest::GetTaskRequest(_)
            | ClientRequest::UpdateTaskRequest(_)
            | ClientRequest::CancelTaskRequest(_) => Some(task_caps()),
            ClientRequest::SubscriptionsListenRequest(listen) => {
                let filter = &listen.params.notifications;
                let mut caps = if filter.task_ids.as_ref().is_some_and(|ids| !ids.is_empty()) {
                    task_caps()
                } else {
                    ClientCapabilities::default()
                };
                if filter.events_list_changed == Some(true) {
                    caps.extensions.get_or_insert_default().insert(
                        crate::mcp_proxy::events::EXTENSION.to_owned(),
                        Default::default(),
                    );
                }
                Some(caps)
            }
            _ => None,
        };
        if let Some(caps) = extensions {
            request.request.get_meta_mut().set_client_capabilities(caps);
            return;
        }
        if self.signals.apps && matches!(&request.request, ClientRequest::ListToolsRequest(_)) {
            let envelope = request.request.get_meta_mut();
            if envelope
                .protocol_version()
                .is_some_and(|v| !v.has_initialize())
            {
                envelope.set_client_capabilities(crate::mcp_proxy::apps::client_capabilities());
            }
            return;
        }
        let meta = match &mut request.request {
            ClientRequest::ReadResourceRequest(r) => &mut r.params.meta,
            ClientRequest::GetPromptRequest(r) => &mut r.params.meta,
            ClientRequest::CallToolRequest(r) => &mut r.params.meta,
            _ => return,
        };
        // Consume the internal typed marker. A logging-only operation must
        // never send a progress token just because it owns a delivery queue.
        let typed = meta.take();
        let envelope = request.request.get_meta_mut();
        if envelope
            .protocol_version()
            .is_some_and(|v| !v.has_initialize())
            && let Some(capabilities) = typed
                .as_ref()
                .and_then(RequestMetaObject::client_capabilities)
        {
            envelope.set_client_capabilities(capabilities);
        }
        envelope.remove("progressToken");
        if let Some(token) = typed
            .as_ref()
            .and_then(RequestMetaObject::get_progress_token)
        {
            self.signals.progress.bind(&token, &request.id, envelope);
        }
    }
}

async fn handshake<T: Transport<RoleClient> + 'static, H: rmcp::ClientHandler>(
    transport: T,
    config: &McpServerConfig,
    io: &ServiceIo,
    opted_in: bool,
    signals: &Arc<ConnectionSignals>,
    handler: H,
) -> Result<RunningService<RoleClient, H>, ClientInitializeError> {
    let checked = CheckedTransport {
        inner: transport,
        server: config.name.clone(),
        io: io.clone(),
        authenticated: matches!(config.transport, McpServerTransport::Http { .. })
            && config.auth.is_some(),
        signals: signals.clone(),
        opted_in,
    };
    let mode = if let Some(legacy) = signals.isolated {
        // An isolated request must negotiate exactly the lifecycle of its
        // admitted source. Never retry it against a different protocol.
        if legacy {
            ClientLifecycleMode::Initialize
        } else {
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            }
        }
    } else if opted_in {
        ClientLifecycleMode::Auto {
            preferred_versions: vec![ProtocolVersion::V_2026_07_28],
            legacy_version: Some(ProtocolVersion::LATEST_WITH_INITIALIZE),
        }
    } else {
        ClientLifecycleMode::Initialize
    };
    handler.serve_with_lifecycle(checked, mode).await
}

pub(super) async fn connect_one(
    config: &McpServerConfig,
    io: &ServiceIo,
    mode: &ClientMode,
    generation: u64,
) -> Result<LiveConn, String> {
    let signals = Arc::new(ConnectionSignals {
        apps: mode.apps,
        ..Default::default()
    });
    let service = Box::pin(start(config, io, mode, &signals, ())).await?;
    finish_connection(
        service,
        io,
        config,
        generation,
        signals,
        mode.optional_tools,
    )
    .await
}

fn bearer_token(
    io: &ServiceIo,
    server: &str,
    origin: &str,
    reference: &str,
) -> Result<String, String> {
    io.check(
        "identity.readCredential",
        json!({"server":server, "origin":origin, "action":"read", "reference":reference}),
    )?;
    io.check("runtime.environment", json!({"name":reference}))?;
    std::env::var(reference)
        .ok()
        .filter(|token| !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or_else(|| format!("MCP server '{server}': missing or invalid token for bearer_env"))
}

async fn start<H: rmcp::ClientHandler + Clone>(
    config: &McpServerConfig,
    io: &ServiceIo,
    mode: &ClientMode,
    signals: &Arc<ConnectionSignals>,
    handler: H,
) -> Result<RunningService<RoleClient, H>, String> {
    config.validate_for_connection()?;
    let opted_in = mode.opted_in;
    match &config.transport {
        McpServerTransport::Stdio { command, args, env } => {
            io.check(
                "mcp.connect",
                json!({"server":config.name,"transport":"stdio"}),
            )?;
            emit_stdio_auth_warning(config, |message| {
                tracing::warn!(server = %config.name, "{message}");
            });
            let cmd = mode.stdio_command(command, args, env);
            let transport = TokioChildProcess::new(cmd)
                .map_err(|e| format!("Failed to spawn '{command}': {e}"))?;
            Box::pin(handshake(
                transport,
                config,
                io,
                opted_in,
                signals,
                handler.clone(),
            ))
            .await
        }
        // The SSE setting has historically used the Streamable HTTP client.
        McpServerTransport::Sse { url } | McpServerTransport::Http { url } => {
            let transport_name = if matches!(config.transport, McpServerTransport::Sse { .. }) {
                "sse"
            } else {
                "http"
            };
            let origin = url::Url::parse(url)
                .map_err(|_| "invalid upstream URL")?
                .origin()
                .ascii_serialization();
            let mut retried = false;
            loop {
                io.check(
                    "mcp.connect",
                    json!({"server":config.name, "transport":transport_name, "origin":origin}),
                )?;
                // A transparent HTTP reinitialization could repeat tools/call
                // without a new approval. Recovery belongs to ServerConn.
                let mut http = StreamableHttpClientTransportConfig::with_uri(url.clone())
                    .reinit_on_expired_session(false);
                if let Some(auth) = &config.auth {
                    let token = match auth {
                        McpServerAuth::Bearer { bearer_env } => {
                            bearer_token(io, &config.name, &origin, bearer_env)?
                        }
                        McpServerAuth::EmbeddedBearer { token } => token.clone(),
                        McpServerAuth::OauthBrowser {
                            scope,
                            client_id,
                            client_secret,
                            authorization_server,
                            trusted_origins,
                            redirect_port,
                            token_cache,
                        } => {
                            Box::pin(mcp_oauth::resolve_browser_oauth(
                                io,
                                &config.name,
                                url,
                                scope.as_deref(),
                                client_id.as_deref(),
                                client_secret.as_deref(),
                                authorization_server.as_deref(),
                                trusted_origins,
                                *redirect_port,
                                token_cache.as_deref(),
                            ))
                            .await?
                        }
                    };
                    http = http.auth_header(token);
                }
                let result = if mode.http_extensions {
                    let client = http::ProxyHttp::new(io, &config.name, signals.progress.clone())?;
                    let transport = StreamableHttpClientTransport::with_client(client, http);
                    Box::pin(handshake(
                        transport,
                        config,
                        io,
                        opted_in,
                        signals,
                        handler.clone(),
                    ))
                    .await
                } else {
                    let transport = StreamableHttpClientTransport::from_config(http);
                    Box::pin(handshake(
                        transport,
                        config,
                        io,
                        opted_in,
                        signals,
                        handler.clone(),
                    ))
                    .await
                };
                if !retried
                    && let Some(McpServerAuth::OauthBrowser { token_cache, .. }) = &config.auth
                    && result
                        .as_ref()
                        .is_err_and(ClientInitializeError::is_authorization_required)
                {
                    mcp_oauth::invalidate_cached_access_token(
                        io,
                        &config.name,
                        token_cache.as_deref(),
                    )?;
                    retried = true;
                    continue;
                }
                break result;
            }
        }
    }
    .map_err(|error| {
        format!(
            "MCP client handshake with '{}' failed: {error}",
            config.name
        )
    })
}

/// Hash only the configured source descriptor. No request, resolved access
/// token or caller identity can participate. Sort nested environment maps so
/// identities survive process restarts regardless of the hash map seed.
fn source_identity(config: &McpServerConfig) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let mut descriptor = serde_json::to_value(config).map_err(|e| e.to_string())?;
    descriptor.sort_all_objects();
    let bytes = serde_json::to_vec(&descriptor).map_err(|e| e.to_string())?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

async fn finish_connection(
    service: RunningService<RoleClient, ()>,
    io: &ServiceIo,
    config: &McpServerConfig,
    generation: u64,
    signals: Arc<ConnectionSignals>,
    optional_tools: bool,
) -> Result<LiveConn, String> {
    service
        .set_response_cache_config(ClientCacheConfig::disabled())
        .await;
    let mut source = ProxySource {
        peer: service.peer().clone(),
        info: service
            .peer_info()
            .ok_or("MCP handshake missing peer information")?,
        tools: Arc::from([]),
        generation,
        identity: source_identity(config)?,
        progress: signals.progress.clone(),
        events: signals.events.clone(),
        legacy: signals.legacy.clone(),
        stdio: matches!(config.transport, McpServerTransport::Stdio { .. }),
    };
    source.tools = discover_tools(&source, &config.name, io, optional_tools).await?;
    Ok(LiveConn {
        service,
        source,
        signals,
    })
}

mod watch;

#[cfg(test)]
mod tests;
