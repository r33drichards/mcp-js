use anyhow::Result;
use clap::CommandFactory;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use rmcp::{ServerHandler, ServiceExt, transport::stdio};
use tracing_subscriber::{self};
// Legacy HTTP+SSE server transport, vendored from rmcp 0.1.5 (dropped in 1.x).
use cluster::{ClusterConfig, ClusterNode};
use rmcp_legacy::transport::sse_server::{SseServer, SseServerConfig};
use serde::{
    Deserialize,
    de::{self, MapAccess, Visitor},
};
use server::bootstrap::{
    CapabilityBootstrapConfig, FeatureBootstrapConfig, McpSourceConfig, PolicyBootstrapConfig,
    RunJsFileAccess,
};
use server::cli::{Cli, FetchHeaderKey, StoreKind};
use server::engine::execution_worker::{ChildEnvironment, ExecutionWorkerConfig};
use server::engine::fetch::OAuthClientCredentialsConfig;
use server::engine::mcp_client::{McpServerConfig, McpServerTransport, StubConfig};
use server::engine::wasm_stub::WasmStubConfig;
use server::engine::{Engine, HardeningConfig, McpRequestHeaders, WasmModule};
use server::mcp::{McpService, StatelessMcpService, SubscriptionService, subscription_adapter};
use server::session::{
    JwksKeyStore, SessionVerifier, apply_auth_enforcement,
    apply_auth_enforcement_with_origins,
};
use server::{api, bootstrap, cli, cluster, mcp_sse, sandbox};
use server::service_io::{ServiceIo, transport::{self, Listener, Stream, LogWriter}};
use std::fmt;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;
use utoipa::OpenApi as _;

#[derive(Clone, Copy)]
struct HttpInterfaces {
    exec: bool,
    mcp: bool,
    gateway: bool,
}

impl HttpInterfaces {
    fn from_cli(cli: &Cli) -> Self {
        Self {
            exec: cli.http_exec && !cli.gateway_only,
            mcp: cli.http_mcp && !cli.gateway_only,
            gateway: cli.http_gateway,
        }
    }
}

fn main() -> Result<()> {
    let worker_environment =
        server::engine::execution_worker::take_child_environment().map_err(anyhow::Error::msg)?;
    let worker_mode = worker_environment.is_some();

    let mut cli = cli::parse();
    if cli.gateway_only {
        if cli.metadata_only || worker_mode || server::scheduled_worker::configured() {
            anyhow::bail!("--gateway-only cannot run as a metadata or execution worker");
        }
        if cli.sse_port.is_some() && !cli.sse_proxy {
            anyhow::bail!("--gateway-only with --sse-port requires --sse-proxy and --jwks-url");
        }
        if cli.http_port.is_some() && !cli.http_gateway {
            anyhow::bail!("--gateway-only requires --http-gateway true on HTTP");
        }
    }
    if !worker_mode && cli.skills_config.is_some()
        && (cli.gateway_only || (cli.http_port.is_some() && !cli.http_mcp))
    {
        anyhow::bail!("local --skills-config requires the standard MCP service");
    }
    let owner = server::owner_storage::OwnerStorage::from_cli(&cli).map_err(anyhow::Error::msg)?;
    if cli.allow_insecure_loopback_jwks && cli.jwks_url.is_none() {
        anyhow::bail!("--allow-insecure-loopback-jwks requires --jwks-url");
    }
    if !worker_mode && cli.sse_proxy && (cli.sse_port.is_none() || cli.jwks_url.is_none()) {
        anyhow::bail!("--sse-proxy requires --sse-port and --jwks-url");
    }
    let worker_headers = match worker_environment.as_ref() {
        Some(environment) => configure_execution_worker(&mut cli, environment)?,
        None => None,
    };
    let worker_fs_label = worker_environment
        .as_ref()
        .and_then(|environment| environment.fs_label.clone());
    if !worker_mode && server::scheduled_worker::configured() && cli.heap_store != StoreKind::None {
        anyhow::bail!(
            "scheduled-only worker requires --heap-store none: cancelling SnapshotCreator executions is unsupported"
        );
    }
    if !worker_mode
        && server::scheduled_worker::configured()
        && (cli.http_port.is_none() || cli.sse_port.is_some())
    {
        anyhow::bail!("scheduled-only worker requires --http-port and forbids SSE/stdio execution");
    }

    // ── --print-openapi: dump spec and exit ─────────────────────────────
    if !worker_mode && cli.print_openapi {
        let spec = openapi_spec(HttpInterfaces::from_cli(&cli).exec);
        println!(
            "{}",
            serde_json::to_string_pretty(&spec).expect("serialize OpenAPI spec")
        );
        return Ok(());
    }

    // The OS sandbox must be installed before Tokio or V8 spawn threads.
    if !worker_mode && cli.sandbox_manifest.is_some() {
        sandbox::apply(&cli)?;
    }

    let mut policy_config: PolicyBootstrapConfig = if let Some(ref json_or_path) = cli.policies_json
    {
        let json_str = if json_or_path.trim_start().starts_with('{') {
            json_or_path.clone()
        } else {
            std::fs::read_to_string(json_or_path).map_err(|e| {
                anyhow::anyhow!("Failed to read policies config '{}': {}", json_or_path, e)
            })?
        };
        let config = serde_json::from_str(&json_str)
            .map_err(|e| anyhow::anyhow!("Invalid policies JSON: {}", e))?;
        tracing::info!("Loaded policies configuration from --policies-json");
        config
    } else {
        PolicyBootstrapConfig::default()
    };

    let service_io = ServiceIo::new(policy_config.service.take())?
        .with_oauth_max_response_bytes(cli.oauth_max_response_bytes)?;
    if !service_io.is_configured() {
        anyhow::bail!("server transport requires an explicit service policy in --policies-json");
    }
    let log_policy = service_io.clone();
    tracing_subscriber::fmt()
        .with_writer(move || LogWriter(log_policy.clone()))
        .with_ansi(false)
        .init();

    let owner = owner.with_service_io(service_io.clone());
    if !worker_mode && !cli.metadata_only {
        // Check every existing root before claiming any fresh directories.
        let roots = owner.local_roots(&cli);
        for root in &roots {
            owner.check_local_root(root)?;
        }
    }

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("build tokio runtime")
        .block_on(async_main(
            cli,
            owner,
            worker_mode,
            worker_headers,
            worker_fs_label,
            policy_config,
            service_io,
        ))
}

fn configure_execution_worker(
    cli: &mut Cli,
    environment: &ChildEnvironment,
) -> Result<Option<McpRequestHeaders>> {
    // Preserve the parent's default fs-blob location before replacing the
    // metadata directory with this worker's disposable directory.
    if cli.fs_store == StoreKind::Dir && cli.fs_dir.is_none() {
        cli.fs_dir = Some(format!("{}/fs-blobs", cli.session_db_path));
    }
    let data_dir = environment
        .data_dir
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("execution worker data directory is not UTF-8"))?
        .to_string();
    cli.session_db_path = data_dir.clone();
    cli.fs_labels_db = Some(format!("{data_dir}/fs-labels"));
    cli.http_port = None;
    cli.sse_port = None;
    cli.cluster_port = None;
    cli.join = None;
    cli.peers.clear();
    cli.metadata_only = false;
    cli.dynamodb_table = None;
    cli.sqlite_path = None;
    cli.session_fork_from = None;
    cli.session_id = environment.session.clone();
    cli.jwks_url = None;
    cli.allow_insecure_loopback_jwks = false;
    cli.print_openapi = false;
    cli.max_concurrent_executions = 1;

    environment
        .headers
        .as_ref()
        .map(|headers| {
            let values = headers
                .as_object()
                .ok_or_else(|| anyhow::anyhow!("execution worker headers must be an object"))?
                .iter()
                .map(|(name, value)| {
                    value
                        .as_str()
                        .map(|value| (name.clone(), value.to_string()))
                        .ok_or_else(|| {
                            anyhow::anyhow!("execution worker header '{name}' must be a string")
                        })
                })
                .collect::<Result<_, _>>()?;
            Ok(McpRequestHeaders { values })
        })
        .transpose()
}

#[derive(Debug)]
struct StartupLogSummary {
    has_config_file: bool,
    has_mcp_config: bool,
    mcp_server_count: usize,
}

fn startup_log_summary(cli: &Cli) -> StartupLogSummary {
    StartupLogSummary {
        has_config_file: cli.config.is_some(),
        has_mcp_config: cli.mcp_config.is_some(),
        mcp_server_count: cli.mcp_servers.len(),
    }
}

async fn async_main(
    cli: Cli,
    owner: server::owner_storage::OwnerStorage,
    execution_worker: bool,
    worker_headers: Option<McpRequestHeaders>,
    worker_fs_label: Option<(String, String)>,
    mut policy_config: PolicyBootstrapConfig,
    service_io: ServiceIo,
) -> Result<()> {
    let interfaces = HttpInterfaces::from_cli(&cli);
    let startup = startup_log_summary(&cli);
    tracing::info!(
        has_config_file = startup.has_config_file,
        has_mcp_config = startup.has_mcp_config,
        mcp_server_count = startup.mcp_server_count,
        "Starting MCP server"
    );

    let heap_memory_max_bytes = (cli.heap_memory_max as usize) * 1024 * 1024;
    let execution_timeout_secs = cli.execution_timeout;
    tracing::info!(
        "V8 heap memory limit: {} MB ({} bytes)",
        cli.heap_memory_max,
        heap_memory_max_bytes
    );
    tracing::info!("V8 execution timeout: {} seconds", execution_timeout_secs);
    tracing::info!(
        "Max concurrent V8 executions: {}",
        cli.max_concurrent_executions
    );

    // Cluster membership attaches to the engine (session log / heap tags / fs
    // labels via `with_cluster`), which is independent of the MCP transport, so
    // a stdio node can join a cluster. This enables the per-thread "learner"
    // pattern: an orchestrator (e.g. codex) spawns one stdio mcp-v8 per thread
    // that joins the cluster as a learner (`--join --join-as-learner`), keyed
    // to a stable session id (`--session-id`), giving that thread a stateful,
    // resumable heap+fs backed by shared storage (`--heap-store s3
    // --fs-store s3`) and leader-replicated session metadata.

    // The clap-level --metadata-only conflicts only fire for values that are
    // "present" (command line or MCP_V8_* env var); --config file values are
    // folded in as per-arg defaults, which clap does not count. Re-check here
    // so the combination is rejected no matter where the setting came from.
    if cli.metadata_only {
        let conflicting: Vec<&str> = [
            ("--http-port", cli.http_port.is_some()),
            ("--sse-port", cli.sse_port.is_some()),
            ("--jwks-url", cli.jwks_url.is_some()),
            ("--wasm-module", !cli.wasm_modules.is_empty()),
            ("--wasm-config", cli.wasm_config.is_some()),
            ("--mcp-server", !cli.mcp_servers.is_empty()),
            ("--mcp-config", cli.mcp_config.is_some()),
            ("--skills-config", cli.skills_config.is_some()),
            ("--allow-run-js-file", cli.allow_run_js_file),
            ("--allow-external-modules", cli.allow_external_modules),
            ("--instructions", cli.instructions.is_some()),
            ("--run-js-description", cli.run_js_description.is_some()),
            ("--init-script", cli.init_script.is_some()),
            ("--pre-run-script", cli.pre_run_script.is_some()),
        ]
        .into_iter()
        .filter(|(_, set)| *set)
        .map(|(name, _)| name)
        .collect();
        if !conflicting.is_empty() {
            anyhow::bail!(
                "--metadata-only cannot be combined with {} (set on the command line, \
                 via an MCP_V8_* environment variable, or in the --config file)",
                conflicting.join(", ")
            );
        }
    }

    let skills_config = if cli.skills_config.is_none()
        || execution_worker
        || server::scheduled_worker::configured()
    {
        policy_config.skills = None;
        None
    } else {
        bootstrap::skills_config(&cli, &policy_config)?
    };

    // Parse peer list (supports both "host:port" and "id@host:port" formats).
    let (peer_addrs_list, peer_addrs_map) = ClusterConfig::parse_peers(&cli.peers);

    // Start cluster node if cluster_port is specified.
    let cluster_node: Option<Arc<ClusterNode>> = if let Some(cluster_port) = cli.cluster_port {
        let cluster_token = cli
            .cluster_token
            .as_deref()
            .filter(|token| !token.is_empty())
            .ok_or_else(|| anyhow::anyhow!("--cluster-port requires a non-empty --cluster-token or MCP_V8_CLUSTER_TOKEN"))?;
        let cluster_config = ClusterConfig {
            node_id: cli.node_id.clone(),
            peers: peer_addrs_list,
            peer_addrs: peer_addrs_map,
            cluster_port,
            advertise_addr: cli
                .advertise_addr
                .clone()
                .or_else(|| Some(format!("{}:{}", cli.node_id, cluster_port))),
            heartbeat_interval: std::time::Duration::from_millis(cli.heartbeat_interval),
            election_timeout_min: std::time::Duration::from_millis(cli.election_timeout_min),
            election_timeout_max: std::time::Duration::from_millis(cli.election_timeout_max),
            learner: cli.join_as_learner,
        };

        let cluster_db_path = format!("{}/cluster-{}", cli.session_db_path, cli.node_id);
        service_io.check("cluster_open", serde_json::json!({"node":cli.node_id})).map_err(anyhow::Error::msg)?;
        let cluster_db =
            sled::open(&cluster_db_path).expect("Failed to open cluster sled database");

        let node = ClusterNode::new_authenticated_with_io(
            cluster_config,
            cluster_db,
            cluster_token.to_owned(),
            service_io.clone(),
        )
        .map_err(|e| anyhow::anyhow!("invalid cluster credential: {e}"))?
        .with_bind_host(cli.cluster_bind_host);
        node.start().await;
        tracing::info!(
            "Cluster node {} started on port {}",
            cli.node_id,
            cluster_port
        );

        // If --join is specified, register with an existing cluster member.
        if let Some(ref seed_addr) = cli.join {
            let my_addr = cli
                .advertise_addr
                .clone()
                .unwrap_or_else(|| format!("{}:{}", cli.node_id, cluster_port));
            tracing::info!("Joining cluster via seed node {}", seed_addr);
            let join_req = cluster::JoinRequest {
                node_id: cli.node_id.clone(),
                addr: my_addr,
                as_learner: cli.join_as_learner,
            };
            match node.join_seed(seed_addr, join_req).await {
                Ok(()) => {
                    tracing::info!("Successfully joined cluster via {}", seed_addr);
                }
                Err(e) => {
                    tracing::warn!("Failed to join cluster via {}: {}", seed_addr, e);
                }
            }
        }

        Some(node)
    } else {
        None
    };

    // ── Metadata-only mode ───────────────────────────────────────────────
    // The node is purely a leader/replica for the cluster's replicated
    // metadata (session log, heap tags, fs labels). No V8 engine is built, no
    // MCP transport or REST sidecar is started, and the service policy applies —
    // the Raft HTTP server on --cluster-port is the entire surface.
    if cli.metadata_only {
        let node =
            cluster_node.expect("--metadata-only requires --cluster-port (enforced at parse time)");
        tracing::info!(
            "Metadata-only mode: node {} serves Raft replication on port {}; \
             Guest execution and MCP transports are disabled",
            cli.node_id,
            node.config.cluster_port
        );
        service_io.check("runtime.signal",serde_json::json!({"signal":"interrupt"})).map_err(anyhow::Error::msg)?;
        tokio::signal::ctrl_c().await?;
        tracing::info!("Received Ctrl+C, shutting down metadata node");
        node.shutdown();
        return Ok(());
    }

    // ── WASM configuration ─────────────────────────────────────────────
    let wasm_default_max_bytes = parse_memory_size(&cli.wasm_default_max_memory)
        .map_err(|e| anyhow::anyhow!("Invalid --wasm-default-max-memory: {}", e))?;
    tracing::info!(
        "WASM default max memory: {} bytes ({} MiB)",
        wasm_default_max_bytes,
        wasm_default_max_bytes / 1024 / 1024
    );

    let wasm_modules = load_wasm_modules(
        &server::bootstrap::WasmReader::new(policy_config.wasm.take())?,
        &cli.wasm_modules,
        &cli.wasm_config,
        &cli.wasm_stub_descriptions,
    )?;
    if !wasm_modules.is_empty() {
        tracing::info!(
            "Loaded {} WASM module(s): {}",
            wasm_modules.len(),
            wasm_modules
                .iter()
                .map(|m| m.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
    }

    let heap_enabled = cli.heap_enabled();
    let fs_enabled = cli.fs_enabled();

    // Forking seeds a session from another's snapshot, which only exists when
    // per-session state is persisted.
    if cli.session_fork_from.is_some() && !(heap_enabled || fs_enabled) {
        anyhow::bail!(
            "--session-fork-from requires heap and/or fs persistence (set --heap-store and/or --fs-store)"
        );
    }

    // Heap snapshots run in a V8 SnapshotCreator isolate, which disables
    // WebAssembly. Reject heap + WASM at startup rather than failing at the
    // first execution with "WebAssembly is not an object".
    if heap_enabled && !wasm_modules.is_empty() {
        use clap::CommandFactory;
        Cli::command()
            .error(
                clap::error::ErrorKind::ArgumentConflict,
                "--wasm-module/--wasm-config is incompatible with heap persistence \
                 (--heap-store other than 'none'). V8 heap snapshots require a \
                 SnapshotCreator isolate that disables WebAssembly. Use filesystem \
                 persistence (--fs-store) instead, or drop the WASM modules.",
            )
            .exit();
    }

    if fs_enabled && cluster_node.is_some() && cli.fs_store != StoreKind::S3 {
        Cli::command()
            .error(
                clap::error::ErrorKind::ArgumentConflict,
                "--fs-store s3 (with --s3-bucket) is required in cluster mode: \
                 fs snapshot blobs must live on shared storage. Node-local \
                 (--fs-store dir) blobs are single-node only.",
            )
            .exit();
    }
    if cli.fs_store == StoreKind::S3 && cli.s3_bucket.is_none() {
        Cli::command()
            .error(
                clap::error::ErrorKind::MissingRequiredArgument,
                "--fs-store s3 requires --s3-bucket.",
            )
            .exit();
    }

    // ── Build session verifier (if --jwks-url) ─────────────────────────
    let session_verifier: Option<Arc<SessionVerifier>> = if let Some(ref jwks_url) = cli.jwks_url {
        // Validate here as well as in Clap: config-file values are installed as
        // defaults, and Clap does not apply cross-argument requirements to
        // defaults. Authenticated mode must never start without recipient
        // binding, a single owner, and an operator-selected algorithm.
        let expected_issuer = cli
            .jwks_issuer
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow::anyhow!("--jwks-url requires a non-empty --jwks-issuer"))?;
        let expected_audience = cli
            .jwks_audience
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow::anyhow!("--jwks-url requires a non-empty --jwks-audience"))?;
        let expected_subject = cli
            .jwks_subject
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow::anyhow!("--jwks-url requires a non-empty --jwks-subject"))?;
        let algorithm = cli
            .jwks_algorithm
            .ok_or_else(|| anyhow::anyhow!("--jwks-url requires --jwks-algorithm"))?;
        tracing::info!("Fetching JWKS keys");
        let key_store = JwksKeyStore::with_service(
            jwks_url.clone(), cli.allow_insecure_loopback_jwks, service_io.clone(),
        ).await
        .map_err(|e| anyhow::anyhow!("Failed to initialize JWKS key store: {}", e))?;
        Some(Arc::new(SessionVerifier::new(
            Arc::new(key_store),
            expected_issuer.to_string(),
            expected_audience.to_string(),
            expected_subject.to_string(),
            algorithm,
        )))
    } else {
        None
    };

    if !execution_worker {
        owner.bind_shared_stores(&cli, cluster_node.as_deref()).await?;
        for root in owner.local_roots(&cli) {
            owner.bind_local_root(&root)?;
        }
    }

    // Storage, session replication/forking, heap tags, filesystem snapshots,
    // and the execution registry are constructed by the canonical library.
    let runtime_builder = bootstrap::build_storage_engine_for_owner(
        bootstrap::StorageBootstrapConfig {
            heap_store: cli.heap_store,
            heap_dir: cli.heap_dir.clone(),
            fs_store: cli.fs_store,
            fs_dir: cli.fs_dir.clone(),
            fs_labels_db: cli.fs_labels_db.clone(),
            s3_bucket: cli.s3_bucket.clone(),
            cache_dir: cli.cache_dir.clone(),
            session_db_path: cli.session_db_path.clone(),
            dynamodb_table: cli.dynamodb_table.clone(),
            sqlite_path: cli.sqlite_path.clone(),
            dynamodb_namespace: cli.dynamodb_namespace.clone(),
            http_port: cli.http_port,
            execution_db_path: None,
            heap_memory_max_bytes,
            execution_timeout_secs,
            max_concurrent_executions: cli.max_concurrent_executions,
            session_id: cli.session_id.clone(),
            session_fork_from: cli.session_fork_from.clone(),
        },
        cluster_node.clone(),
        owner.clone(),
        service_io.clone(),
    )
    .await?;

    // ── Policy and capability configuration ──────────────────────────────
    let fetch_header_rules = load_fetch_header_rules(&cli.fetch_headers, &cli.fetch_header_config)?;
    if !fetch_header_rules.is_empty() {
        tracing::info!(
            "Loaded {} fetch header injection rule(s)",
            fetch_header_rules.len()
        );
    }
    if cli.allow_external_modules {
        tracing::info!("External module imports: ENABLED");
        if policy_config.modules.is_some() {
            tracing::info!("Module policy chain: ENABLED");
        }
    } else {
        tracing::info!(
            "External module imports: DISABLED (use --allow-external-modules to enable)"
        );
    }
    let run_js_file_access = if policy_config.run_js_file.is_some() {
        RunJsFileAccess::Policy
    } else if cli.allow_run_js_file {
        anyhow::bail!("--allow-run-js-file requires a run_js_file policy with explicit approval");
    } else {
        RunJsFileAccess::Disabled
    };
    let capability_config = CapabilityBootstrapConfig {
        fetch_header_rules,
        filesystem_passthrough: cli.fs_passthrough,
        allow_external_modules: cli.allow_external_modules,
        run_js_file_access,
    };
    let has_mcp_tools_authorization = policy_config.mcp_tools.is_some();
    let runtime_builder = runtime_builder.with_policy_config(policy_config, capability_config)?;

    // ── MCP server modules ────────────────────────────────────────────────
    let mcp_server_configs = load_mcp_server_configs(&cli.mcp_servers, &cli.mcp_config)?;
    let has_upstream_mcp_servers = !mcp_server_configs.is_empty();
    if has_upstream_mcp_servers {
        tracing::info!(
            "Connecting to {} MCP server(s)...",
            mcp_server_configs.len()
        );
        tracing::info!(
            stubs = cli.mcp_stubs,
            prefix = %cli.mcp_stub_prefix,
            "Upstream MCP tool stubbing"
        );
    }
    let runtime_builder = runtime_builder
        .with_upstream_mcp_sources(
            mcp_server_configs,
            StubConfig {
                prefix: cli.mcp_stub_prefix.clone(),
                enabled: cli.mcp_stubs,
            },
        )
        .await?;
    if has_upstream_mcp_servers {
        if has_mcp_tools_authorization {
            tracing::info!(
                "All MCP servers connected. JS tool access is gated by the mcp_tools authorization chain"
            );
        } else {
            tracing::warn!(
                "All MCP servers connected. JS tool access requires an mcp_tools authorization chain"
            );
        }
    }

    // ── Embedded runtime features ────────────────────────────────────────
    // Resolve CLI file references before handing one typed configuration to
    // the canonical library bootstrap.
    let instructions_override = cli
        .instructions
        .as_deref()
        .map(|value| resolve_text_or_file(value, "--instructions"))
        .transpose()?;
    if let Some(text) = &instructions_override {
        tracing::info!("Overriding MCP server instructions ({} chars)", text.len());
    }
    let run_js_description_override = cli
        .run_js_description
        .as_deref()
        .map(|value| resolve_text_or_file(value, "--run-js-description"))
        .transpose()?;
    if let Some(text) = &run_js_description_override {
        tracing::info!("Overriding run_js tool description ({} chars)", text.len());
    }
    if !wasm_modules.is_empty() {
        tracing::info!(
            stubs = cli.wasm_stubs,
            prefix = %cli.wasm_stub_prefix,
            "WASM module stubbing"
        );
    }
    let feature_config = FeatureBootstrapConfig {
        wasm_default_max_bytes,
        hardening: HardeningConfig {
            freeze_ops: cli.harden_freeze_ops,
            neutralize_proxy_details: cli.harden_neutralize_proxy_details,
            neutralize_introspection: cli.harden_neutralize_introspection,
            remove_bootstrap: cli.harden_remove_bootstrap,
            remove_shared_memory: cli.harden_remove_shared_memory,
        },
        wasm_modules,
        wasm_stubs: WasmStubConfig {
            prefix: cli.wasm_stub_prefix.clone(),
            enabled: cli.wasm_stubs,
        },
        instructions_override,
        run_js_description_override,
        init_script: cli
            .init_script
            .as_deref()
            .map(|value| resolve_text_or_file(value, "--init-script"))
            .transpose()?,
        pre_run_script: cli
            .pre_run_script
            .as_deref()
            .map(|value| resolve_text_or_file(value, "--pre-run-script"))
            .transpose()?,
        public_url: cli.public_url.clone(),
    };
    let runtime_builder = runtime_builder.with_feature_config(feature_config)?;
    let runtime_builder = if execution_worker {
        runtime_builder.with_worker_stdio()
    } else {
        service_io.check("runtime.executable", serde_json::json!({"purpose":"executionWorker"}))
            .map_err(anyhow::Error::msg)?;
        let command = std::env::current_exe()?
            .into_os_string()
            .into_string()
            .map_err(|_| anyhow::anyhow!("server executable path is not UTF-8"))?;
        let args = std::env::args_os()
            .skip(1)
            .map(|arg| {
                arg.into_string()
                    .map_err(|_| anyhow::anyhow!("server argument is not UTF-8"))
            })
            .collect::<Result<Vec<_>>>()?;
        runtime_builder.with_execution_worker(ExecutionWorkerConfig::new(
            command,
            args,
            sandbox::worker_dir_for_session(&owner.directory(std::path::Path::new(&cli.session_db_path))),
        ).with_service_io(service_io.clone()))
    };

    let runtime = runtime_builder.with_gateway_only(cli.gateway_only).build();
    let skills = match skills_config {
        Some(config) => Some(
            server::skills::Catalog::open(
                config,
                runtime.clone(),
                service_io.clone(),
                cli.http_port.is_some(),
            )
            .await?,
        ),
        None => None,
    };
    if let Some((label, ca_id)) = worker_fs_label {
        runtime
            .seed_execution_worker_fs_label(&label, &ca_id)
            .await
            .map_err(anyhow::Error::msg)?;
    }
    // Initialize once; HTTP and every MCP session share revisions and capacity.
    if !execution_worker && !server::scheduled_worker::configured()
        && !cli.gateway_only && (cli.http_port.is_none() || interfaces.exec || interfaces.mcp)
    {
        let _ = server::http_functions::configured_router(runtime.clone()).map_err(anyhow::Error::msg)?;
    }

    // ── Start transport ─────────────────────────────────────────────────
    // McpService (session-capable) is used whenever any per-session state axis
    // is on (heap and/or fs); StatelessMcpService only when neither is.
    let bind_host = cli.bind_host.clone();
    let authoring = skills.as_ref().is_some_and(|s| s.allows_edits());
    let transport_result: Result<()> = if let Some(port) = cli.http_port {
        tracing::info!("Starting Streamable HTTP transport on port {}", port);
        let allowed_hosts = cli::resolve_allowed_hosts(&cli.allowed_hosts);
        let allowed_origins = cli::normalize_allowlist(&cli.allowed_origins);
        if allowed_hosts.is_empty() {
            tracing::info!("Host header validation disabled: accepting any Host");
        } else {
            tracing::info!("Host header allowlist: {}", allowed_hosts.join(", "));
        }
        if allowed_origins.is_empty() {
            tracing::info!("Origin header validation disabled: accepting any Origin");
        } else {
            tracing::info!("Origin header allowlist: {}", allowed_origins.join(", "));
        }
        // One TaskManager for the standard MCP endpoint: services are created per
        // session — and per request for session-less (2026-07-28) clients —
        // so SEP-2663 task state must outlive any single service instance.
        let tasks = rmcp::task_manager::TaskManager::new();
        if runtime.session_capable() {
            let verifier = session_verifier.clone();
            start_streamable_http(
                runtime.clone(),
                bind_host,
                port,
                allowed_hosts,
                allowed_origins,
                session_verifier.clone(),
                authoring,
                interfaces,
                move |e| McpService::new(e, verifier.clone()).with_skills(skills.clone()).with_task_manager(tasks.clone()),
            )
            .await
        } else {
            let verifier = session_verifier.clone();
            start_streamable_http(
                runtime.clone(),
                bind_host,
                port,
                allowed_hosts,
                allowed_origins,
                session_verifier.clone(),
                authoring,
                interfaces,
                move |e| {
                    StatelessMcpService::new(e, verifier.clone()).with_skills(skills.clone()).with_task_manager(tasks.clone())
                },
            )
            .await
        }
    } else if let Some(port) = cli.sse_port {
        // Legacy HTTP+SSE transport, served by the vendored rmcp 0.1.5 SSE
        // server. No MCP tasks support here — use --http-port for tasks.
        tracing::info!(
            "Starting legacy HTTP+SSE transport on port {} (no MCP tasks; use --http-port for tasks)",
            port
        );
        let allowed_hosts = cli::resolve_allowed_hosts(&cli.allowed_hosts);
        let allowed_origins = cli::normalize_allowlist(&cli.allowed_origins);
        if allowed_hosts.is_empty() {
            tracing::info!("Host header validation disabled: accepting any Host");
        } else {
            tracing::info!("Host header allowlist: {}", allowed_hosts.join(", "));
        }
        if allowed_origins.is_empty() {
            tracing::info!("Origin header validation disabled: accepting any Origin");
        } else {
            tracing::info!("Origin header allowlist: {}", allowed_origins.join(", "));
        }
        let verifier = session_verifier.clone();
        start_sse_server(
            runtime.clone(),
            bind_host,
            port,
            allowed_hosts,
            allowed_origins,
            verifier,
            cli.sse_proxy,
        )
        .await
    } else {
        tracing::info!("Starting stdio transport");
        let (input, output) = stdio();
        let mut streams = rmcp::transport::async_rw::AsyncRwTransport::new_server(
            Stream::new(input, &service_io, "stdio"),
            Stream::new(output, &service_io, "stdio"),
        );
        if authoring {
            streams = streams.with_max_line_length(SKILL_REQUEST_BYTES);
        }
        let streams = SubscriptionService::new(streams);
        if runtime.session_capable() || execution_worker {
            async {
                let service = McpService::new(runtime.clone(), None)
                    .with_skills(skills)
                    .with_session_id(cli.session_id.clone())
                    .with_mcp_headers(worker_headers);
                let service = if execution_worker {
                    service.with_execution_worker_mode()
                } else {
                    service
                };
                let service = service.serve(streams).await.inspect_err(|e| {
                    tracing::error!("serving error: {:?}", e);
                })?;
                service.waiting().await.map(|_| ()).map_err(Into::into)
            }
            .await
        } else {
            async {
                let service = StatelessMcpService::new(runtime.clone(), None)
                    .with_skills(skills)
                    .serve(streams)
                    .await
                    .inspect_err(|e| {
                        tracing::error!("serving error: {:?}", e);
                    })?;
                service.waiting().await.map(|_| ()).map_err(Into::into)
            }
            .await
        }
    };
    runtime.shutdown().await;
    transport_result?;

    Ok(())
}

// Resolve the listen address for the HTTP transports from `--bind-host`
// (env MCP_V8_BIND_HOST). Defaults to all IPv4 interfaces (0.0.0.0); set "::"
// for a dual-stack IPv6 listener, required to be reachable over private
// networks (e.g. Railway) that resolve service hostnames to IPv6.
fn resolve_bind_addr(host: &str, port: u16) -> Result<std::net::SocketAddr> {
    let ip: std::net::IpAddr = host
        .parse()
        .map_err(|e| anyhow::anyhow!("invalid --bind-host '{host}': {e}"))?;
    Ok(std::net::SocketAddr::new(ip, port))
}

/// Host and browser-Origin policy shared by every route on an HTTP listener.
/// Keeping this outside the transport-specific services prevents sibling REST,
/// function, upload, and legacy SSE routes from bypassing the same boundary.
#[derive(Clone)]
struct RequestSecurityPolicy {
    allowed_hosts: Arc<[String]>,
    allowed_origins: Arc<[String]>,
}

impl RequestSecurityPolicy {
    fn new(allowed_hosts: Vec<String>, allowed_origins: Vec<String>) -> Self {
        Self {
            allowed_hosts: allowed_hosts.into(),
            allowed_origins: allowed_origins.into(),
        }
    }
}

fn host_and_port(authority: &axum::http::uri::Authority) -> Option<(&str, Option<u16>)> {
    // HTTP Host and :authority contain only a host and an optional numeric port.
    let host = authority.host();
    let suffix = authority.as_str().strip_prefix(host)?;
    if host.is_empty() {
        return None;
    }
    let port = if suffix.is_empty() {
        None
    } else {
        let raw = suffix.strip_prefix(':')?;
        if !raw.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        Some(raw.parse().ok()?)
    };
    Some((host, port))
}

fn bracketed_ipv6(host: &str) -> Option<std::net::Ipv6Addr> {
    host.strip_prefix('[')?.strip_suffix(']')?.parse().ok()
}

fn authority_matches_allowed_host(authority: &axum::http::uri::Authority, allowed: &str) -> bool {
    let Some((host, port)) = host_and_port(authority) else {
        return false;
    };
    // CLI defaults use a bare IPv6 address. HTTP brackets the same address.
    if let Ok(address) = allowed.parse::<std::net::Ipv6Addr>() {
        return bracketed_ipv6(host) == Some(address);
    }
    let Ok(rule) = allowed.parse::<axum::http::uri::Authority>() else {
        return false;
    };
    let Some((allowed_host, allowed_port)) = host_and_port(&rule) else {
        return false;
    };
    let host_matches = host.eq_ignore_ascii_case(allowed_host)
        || bracketed_ipv6(host).is_some_and(|address| bracketed_ipv6(allowed_host) == Some(address));
    host_matches && allowed_port.is_none_or(|expected| port == Some(expected))
}

fn request_host_is_allowed(request: &axum::extract::Request, allowed_hosts: &[String]) -> bool {
    if allowed_hosts.is_empty() {
        return true;
    }

    // HTTP/1 carries the authority in Host, while HTTP/2 can carry it in the
    // request URI. If both representations are present, both must be allowed.
    let mut saw_authority = false;
    let mut host_values = request.headers().get_all(axum::http::header::HOST).iter();
    let host_header = host_values.next();
    if host_values.next().is_some() {
        return false;
    }
    if let Some(value) = host_header {
        let Ok(value) = value.to_str() else {
            return false;
        };
        let Ok(authority) = value.parse::<axum::http::uri::Authority>() else {
            return false;
        };
        saw_authority = true;
        if !allowed_hosts
            .iter()
            .any(|allowed| authority_matches_allowed_host(&authority, allowed))
        {
            return false;
        }
    }

    if let Some(authority) = request.uri().authority() {
        saw_authority = true;
        if !allowed_hosts
            .iter()
            .any(|allowed| authority_matches_allowed_host(authority, allowed))
        {
            return false;
        }
    }

    saw_authority
}

fn request_origin_is_allowed(request: &axum::extract::Request, allowed_origins: &[String]) -> bool {
    if allowed_origins.is_empty() {
        return true;
    }

    let mut values = request.headers().get_all(axum::http::header::ORIGIN).iter();
    let Some(origin) = values.next() else {
        // Non-browser clients generally omit Origin and retain their existing
        // behavior when browser-Origin validation is configured.
        return true;
    };
    if values.next().is_some() {
        return false;
    }
    let Ok(origin) = origin.to_str() else {
        return false;
    };
    allowed_origins.iter().any(|allowed| allowed == origin)
}

fn forbidden_header(header: &'static str) -> axum::response::Response {
    use axum::response::IntoResponse;

    (
        axum::http::StatusCode::FORBIDDEN,
        axum::Json(serde_json::json!({
            "error": "forbidden",
            "message": format!("{header} header is not allowed"),
        })),
    )
        .into_response()
}

async fn enforce_request_security(
    axum::extract::State(policy): axum::extract::State<RequestSecurityPolicy>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    if !request_host_is_allowed(&request, &policy.allowed_hosts) {
        tracing::warn!(
            method = %request.method(),
            "rejecting request with an unlisted or invalid Host"
        );
        return forbidden_header("Host");
    }
    if !request_origin_is_allowed(&request, &policy.allowed_origins) {
        tracing::warn!(
            method = %request.method(),
            "rejecting request with an unlisted or invalid Origin"
        );
        return forbidden_header("Origin");
    }
    next.run(request).await
}

fn apply_request_security(
    router: axum::Router,
    allowed_hosts: Vec<String>,
    allowed_origins: Vec<String>,
) -> axum::Router {
    if allowed_hosts.is_empty() && allowed_origins.is_empty() {
        return router;
    }
    router.layer(axum::middleware::from_fn_with_state(
        RequestSecurityPolicy::new(allowed_hosts, allowed_origins),
        enforce_request_security,
    ))
}

#[cfg(test)]
mod request_security_tests {
    use super::apply_request_security;
    use axum::{
        Router,
        body::Body,
        extract::State,
        http::{Method, Request, StatusCode, header},
        routing::any,
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tower::ServiceExt;

    const REQUEST_PATHS: [&str; 8] = [
        "/api/exec",
        "/functions/v1/run",
        "/sse",
        "/message",
        "/mcp",
        "/gateway",
        "/api-doc/openapi.json",
        "/api/artifact-uploads/token",
    ];

    async fn counted_handler(State(calls): State<Arc<AtomicUsize>>) -> StatusCode {
        calls.fetch_add(1, Ordering::SeqCst);
        StatusCode::NO_CONTENT
    }

    fn guarded_app(allowed_hosts: &[&str], allowed_origins: &[&str]) -> (Router, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let app = Router::new()
            .route("/api/exec", any(counted_handler))
            .route("/functions/v1/{name}", any(counted_handler))
            .route("/sse", any(counted_handler))
            .route("/message", any(counted_handler))
            .route("/mcp", any(counted_handler))
            .route("/gateway", any(counted_handler))
            .route("/api-doc/openapi.json", any(counted_handler))
            .route("/api/artifact-uploads/{token}", any(counted_handler))
            .with_state(calls.clone());
        (
            apply_request_security(
                app,
                allowed_hosts
                    .iter()
                    .map(|value| (*value).to_string())
                    .collect(),
                allowed_origins
                    .iter()
                    .map(|value| (*value).to_string())
                    .collect(),
            ),
            calls,
        )
    }

    async fn send(app: &Router, uri: &str, host: Option<&str>, origin: Option<&str>) -> StatusCode {
        let mut builder = Request::builder().method(Method::POST).uri(uri);
        if let Some(host) = host {
            builder = builder.header(header::HOST, host);
        }
        if let Some(origin) = origin {
            builder = builder.header(header::ORIGIN, origin);
        }
        app.clone()
            .oneshot(builder.body(Body::from("code")).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn unlisted_host_cannot_reach_any_merged_route() {
        let (app, calls) = guarded_app(&["localhost"], &[]);
        for path in REQUEST_PATHS {
            assert_eq!(
                send(&app, path, Some("attacker.example"), None).await,
                StatusCode::FORBIDDEN,
                "{path} must share the outer Host policy"
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn allowed_host_preserves_every_merged_route() {
        let (app, calls) = guarded_app(&["localhost"], &[]);
        for path in REQUEST_PATHS {
            assert_eq!(
                send(&app, path, Some("localhost:7788"), None).await,
                StatusCode::NO_CONTENT,
                "a bare allowed hostname must accept any listener port on {path}"
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), REQUEST_PATHS.len());
    }

    #[tokio::test]
    async fn configured_origin_policy_covers_browser_routes() {
        let mutation_paths = [
            "/api/exec",
            "/functions/v1/run",
            "/message",
            "/mcp",
            "/gateway",
            "/api/artifact-uploads/token",
        ];
        let (app, calls) = guarded_app(&["localhost"], &["https://trusted.example"]);
        for path in mutation_paths {
            assert_eq!(
                send(
                    &app,
                    path,
                    Some("localhost:7788"),
                    Some("https://attacker.example"),
                )
                .await,
                StatusCode::FORBIDDEN,
                "{path} must reject an unlisted browser Origin"
            );
            assert_eq!(
                send(
                    &app,
                    path,
                    Some("localhost:7788"),
                    Some("https://trusted.example"),
                )
                .await,
                StatusCode::NO_CONTENT,
                "{path} must accept the configured browser Origin"
            );
            assert_eq!(
                send(&app, path, Some("localhost:7788"), None).await,
                StatusCode::NO_CONTENT,
                "{path} must continue accepting non-browser clients without Origin"
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), mutation_paths.len() * 2);
    }

    #[tokio::test]
    async fn host_authority_forms_keep_documented_semantics() {
        let (port_app, calls) = guarded_app(&["localhost:7443"], &[]);
        assert_eq!(
            send(&port_app, "/api/exec", Some("localhost:7443"), None).await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            send(&port_app, "/api/exec", Some("localhost:7444"), None).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            send(&port_app, "/api/exec", None, None).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            send(&port_app, "http://localhost:7443/api/exec", None, None).await,
            StatusCode::NO_CONTENT,
            "HTTP/2-style URI authority must be validated when Host is absent"
        );
        assert_eq!(
            send(
                &port_app,
                "http://localhost:7443/api/exec",
                Some("attacker.example"),
                None,
            )
            .await,
            StatusCode::FORBIDDEN,
            "an allowed URI authority must not hide an unlisted Host"
        );
        assert_eq!(
            send(
                &port_app,
                "http://attacker.example/api/exec",
                Some("localhost:7443"),
                None,
            )
            .await,
            StatusCode::FORBIDDEN,
            "an allowed Host must not hide an unlisted URI authority"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        let (ipv6_app, ipv6_calls) = guarded_app(&["::1"], &[]);
        assert_eq!(
            send(&ipv6_app, "/api/exec", Some("[::1]:7443"), None).await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(ipv6_calls.load(Ordering::SeqCst), 1);

        let (ipv6_port_app, _) = guarded_app(&["[::1]:7443"], &[]);
        assert_eq!(
            send(&ipv6_port_app, "/api/exec", Some("[0:0:0:0:0:0:0:1]:7443"), None).await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(
            send(&ipv6_port_app, "/api/exec", Some("[::1]:7444"), None).await,
            StatusCode::FORBIDDEN
        );
        let (bare_host_app, _) = guarded_app(&["localhost"], &[]);
        for invalid in ["user@localhost", "localhost:", "localhost:abc", "localhost:65536"] {
            assert_eq!(send(&bare_host_app, "/api/exec", Some(invalid), None).await,
                StatusCode::FORBIDDEN, "{invalid}");
        }
    }

    #[tokio::test]
    async fn empty_host_policy_preserves_explicit_opt_out() {
        let (app, calls) = guarded_app(&[], &[]);
        assert_eq!(
            send(&app, "/api/exec", None, None).await,
            StatusCode::NO_CONTENT
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}


fn openapi_spec(exec: bool) -> utoipa::openapi::OpenApi {
    if !exec {
        use utoipa::openapi::{Info, OpenApi, Paths};
        OpenApi::new(
            Info::new("mcp-v8", env!("CARGO_PKG_VERSION")),
            Paths::default(),
        )
    } else {
        api::ApiDoc::openapi()
    }
}

/// Both listeners keep the public OpenAPI health check used by Railway.
fn local_http_routes(runtime: &Arc<Engine>, exec: bool) -> Result<(axum::Router, axum::Router)> {
    let public = axum::Router::new().route(
        "/api-doc/openapi.json",
        axum::routing::get({
            let spec = axum::body::Bytes::from(serde_json::to_vec(&openapi_spec(exec))?);
            move || async move {
                (
                    [(axum::http::header::CONTENT_TYPE, "application/json")],
                    spec,
                )
            }
        }),
    );
    if !exec {
        return Ok((axum::Router::new(), public));
    }
    let protected = api::api_router(runtime.clone()).merge(
        server::http_functions::configured_router(runtime.clone()).map_err(anyhow::Error::msg)?,
    );
    Ok((
        protected,
        public.merge(api::artifact_upload_router(runtime.clone())),
    ))
}

// ── Streamable HTTP transport (--http-port) ─────────────────────────────

// Room for a 16 MiB bundle encoded as base64 plus JSON framing.
const SKILL_REQUEST_BYTES: usize = 24 * 1024 * 1024;

async fn start_streamable_http<S, F>(
    runtime: Arc<Engine>,
    host: String,
    port: u16,
    allowed_hosts: Vec<String>,
    allowed_origins: Vec<String>,
    verifier: Option<Arc<SessionVerifier>>,
    authoring: bool,
    interfaces: HttpInterfaces,
    make_service: F,
) -> Result<()>
where
    S: ServerHandler + Send + Sync + 'static,
    F: Fn(Arc<Engine>) -> S + Send + Sync + Clone + 'static,
{
    let service = runtime.service_io();
    if host.parse::<std::net::IpAddr>().is_err() {
        service
            .check(
                "transport.resolve",
                serde_json::json!({"host":host,"port":port}),
            )
            .map_err(anyhow::Error::msg)?;
    }
    let bind: std::net::SocketAddr = resolve_bind_addr(&host, port)?;
    let ct = CancellationToken::new();
    let auth_allowed_origins = allowed_origins.clone();

    let app = if server::scheduled_worker::configured() {
        // Dedicated mode: the scheduled credential has no legacy API/MCP path.
        apply_auth_enforcement_with_origins(
            api::scheduled_router(runtime.clone()).map_err(anyhow::Error::msg)?,
            &verifier,
            &auth_allowed_origins,
        )
    } else {
        let (mut protected, public) = local_http_routes(&runtime, interfaces.exec)?;
        // Use independent session managers so a session can never switch catalogs.
        let transport = || {
            StreamableHttpServerConfig::default()
                .with_allowed_hosts(allowed_hosts.clone())
                .with_allowed_origins(allowed_origins.clone())
        };
        if interfaces.mcp {
            let engine = runtime.clone();
            let mut config = transport();
            if authoring {
                config = config.with_max_request_body_bytes(SKILL_REQUEST_BYTES);
            }
            let mcp = StreamableHttpService::new(
                move || Ok(make_service(engine.clone())),
                LocalSessionManager::default().into(),
                config,
            );
            protected = protected.merge(
                axum::Router::new()
                    .route_service("/mcp", mcp.clone())
                    .route_service("/mcp/", mcp)
                    .layer(axum::middleware::from_fn_with_state(
                        ct.clone(),
                        subscription_adapter,
                    )),
            );
        }
        if interfaces.gateway {
            let engine = runtime.gateway_view();
            let auth = verifier.clone();
            let gateway = StreamableHttpService::new(
                move || Ok(StatelessMcpService::new(engine.clone(), auth.clone())),
                LocalSessionManager::default().into(),
                transport(),
            );
            protected = protected.merge(
                axum::Router::new()
                    .route_service("/gateway", gateway.clone())
                    .route_service("/gateway/", gateway)
                    .layer(axum::middleware::from_fn_with_state(
                        ct.clone(),
                        subscription_adapter,
                    )),
            );
        }
        // Source-specific Apps and webhooks support both MCP catalogs.
        let proxy_routes = verifier.is_some() && (interfaces.mcp || interfaces.gateway);
        if proxy_routes {
            protected = protected.merge(server::app_router(
                runtime.clone(),
                &allowed_hosts,
                &allowed_origins,
            ));
        }
        // Source callbacks authenticate exact HTTP bytes with their own
        // Standard Webhooks signatures. Bearer tokens stay on the MCP route.
        let callbacks = if proxy_routes {
            server::webhook_router(runtime.clone(), ct.clone()).map_err(anyhow::Error::msg)?
        } else {
            axum::Router::new()
        };
        apply_auth_enforcement_with_origins(protected, &verifier, &auth_allowed_origins)
            .merge(callbacks)
            .merge(public)
    };
    // Install this after every merge so no sibling route can bypass the
    // listener-wide Host/Origin boundary or consume a rejected request body.
    let app = apply_request_security(app, allowed_hosts, allowed_origins);

    let app = app.layer(axum::middleware::from_fn_with_state(
        service.clone(),
        transport::authorize,
    ));
    let listener = Listener::bind(service, "http", bind).await?;
    tracing::info!("Streamable HTTP server listening on {}", bind);

    let signal_policy = service.clone();
    let ct_shutdown = ct.clone();
    let server_result = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            if signal_policy
                .check("runtime.signal", serde_json::json!({"signal":"interrupt"}))
                .is_err()
            {
                return std::future::pending::<()>().await;
            }
            let _ = tokio::signal::ctrl_c().await;
            tracing::info!("Received Ctrl+C, shutting down");
            ct_shutdown.cancel();
        })
        .await;
    server_result?;

    Ok(())
}

// ── Legacy HTTP+SSE transport (--sse-port) ──────────────────────────────
//
// Served by the vendored rmcp 0.1.5 SSE server, which rmcp 1.x removed. One
// `SseService` handles both stateful and stateless modes; it does not advertise
// MCP tasks (use the Streamable HTTP transport for those).

async fn start_sse_server(
    runtime: Arc<Engine>,
    host: String,
    port: u16,
    allowed_hosts: Vec<String>,
    allowed_origins: Vec<String>,
    verifier: Option<Arc<SessionVerifier>>,
    proxy: bool,
) -> Result<()> {
    let service = runtime.service_io();
    if host.parse::<std::net::IpAddr>().is_err() {
        service.check("transport.resolve",serde_json::json!({"host":host,"port":port})).map_err(anyhow::Error::msg)?;
    }
    let addr = resolve_bind_addr(&host, port)?;

    let config = SseServerConfig {
        bind: addr,
        sse_path: "/sse".to_string(),
        post_path: "/message".to_string(),
        ct: CancellationToken::new(),
        sse_keep_alive: Some(std::time::Duration::from_secs(15)),
    };

    let ct = config.ct.clone();
    let (sse_server, sse_router) = if proxy {
        let verifier = verifier
            .clone()
            .ok_or_else(|| anyhow::anyhow!("SSE proxy requires authentication"))?;
        (
            None,
            mcp_sse::proxy_router(runtime.clone(), verifier, ct.clone()),
        )
    } else {
        let (server, router) = SseServer::new(config);
        (Some(server), router)
    };

    let (api_routes, public) = local_http_routes(&runtime, !runtime.gateway_only())?;
    let app = apply_auth_enforcement(sse_router.merge(api_routes), &verifier).merge(public);
    // Legacy SSE shares the same outer boundary as Streamable HTTP, including
    // /message and the REST/function routers merged beside it.
    let app = apply_request_security(app, allowed_hosts, allowed_origins);

    let app = app.layer(axum::middleware::from_fn_with_state(service.clone(),transport::authorize));
    let listener = Listener::bind(service,"sse",addr).await?;
    tracing::info!("SSE server listening on {}", addr);

    let ct_shutdown = ct.child_token();
    let server = axum::serve(listener, app).with_graceful_shutdown(async move {
        ct_shutdown.cancelled().await;
        tracing::info!("SSE server shutting down");
    });

    if let Some(sse_server) = sse_server {
        let service_runtime = runtime.clone();
        sse_server.with_service(move || {
            mcp_sse::SseService::new(service_runtime.clone(), verifier.clone())
        });
    }

    let server_task = tokio::spawn(async move {
        if let Err(e) = server.await {
            tracing::error!("SSE server error: {:?}", e);
        }
    });

    if service.check("runtime.signal", serde_json::json!({"signal":"interrupt"})).is_ok() {
        tokio::signal::ctrl_c().await?;
    } else {
        return server_task.await.map_err(Into::into);
    }
    tracing::info!("Received Ctrl+C, shutting down SSE server");
    ct.cancel();
    let _ = server_task.await;

    Ok(())
}

// ── WASM module loading ──────────────────────────────────────────────────

/// Parse `--wasm-module name=/path` flags and optional `--wasm-config` JSON file,
/// read `.wasm` bytes from disk, and return validated `WasmModule` entries.
fn load_wasm_modules(
    reader: &server::bootstrap::WasmReader,
    cli_modules: &[String],
    config_path: &Option<String>,
    stub_descriptions: &[String],
) -> Result<Vec<WasmModule>> {
    let mut modules = Vec::new();

    // Parse CLI --wasm-module flags (format: name=/path/to/file.wasm[:max_memory])
    for entry in cli_modules {
        let (name, rest) = entry.split_once('=').ok_or_else(|| {
            anyhow::anyhow!(
                "Invalid --wasm-module format: '{}'. Expected name=/path/to/file.wasm[:max_memory]",
                entry
            )
        })?;
        let name = name.trim().to_string();
        let rest = rest.trim();
        validate_wasm_name(&name)?;

        // Split path and optional :max_memory suffix.
        // Scan from the right for ':' that isn't part of a Windows drive letter (e.g. C:\).
        let (path, max_memory_bytes) = match rest.rfind(':') {
            Some(pos)
                if pos > 0
                    && !rest[..pos].ends_with(|c: char| c.is_ascii_alphabetic() && pos == 1) =>
            {
                let suffix = &rest[pos + 1..];
                if suffix.is_empty() {
                    (rest, None)
                } else {
                    match parse_memory_size(suffix) {
                        Ok(size) => (&rest[..pos], Some(size)),
                        Err(_) => {
                            // Not a valid size suffix — treat entire rest as path
                            (rest, None)
                        }
                    }
                }
            }
            _ => (rest, None),
        };

        let bytes = reader
            .read(&name, path)
            .map_err(|e| anyhow::anyhow!("Failed to read WASM file '{}': {}", path, e))?;
        modules.push(WasmModule {
            name,
            bytes,
            max_memory_bytes,
            description: None,
        });
    }

    // Parse --wasm-config: inline JSON (as injected by the `wasm` section of a
    // --config file) or a path to a JSON file.
    // String value: {"name": "/path/to/file.wasm"}
    // Object value: {"name": {"path": "/path/to/file.wasm", "max_memory_bytes": 16777216}}
    if let Some(config_path) = config_path {
        let config_str = if config_path.trim_start().starts_with('{') {
            config_path.clone()
        } else {
            std::fs::read_to_string(config_path).map_err(|e| {
                anyhow::anyhow!("Failed to read WASM config '{}': {}", config_path, e)
            })?
        };
        let config: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&config_str)
            .map_err(|e| anyhow::anyhow!("Invalid JSON in WASM config '{}': {}", config_path, e))?;
        for (name, value) in config {
            let (path, max_memory_bytes, description) = if let Some(s) = value.as_str() {
                (s.to_string(), None, None)
            } else if let Some(obj) = value.as_object() {
                let path = obj
                    .get("path")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "WASM config object for '{}' must have a \"path\" string field",
                            name
                        )
                    })?
                    .to_string();
                let max_mem = obj
                    .get("max_memory_bytes")
                    .map(|v| {
                        v.as_u64().ok_or_else(|| anyhow::anyhow!(
                        "WASM config \"max_memory_bytes\" for '{}' must be a positive integer", name
                    ))
                    })
                    .transpose()?;
                let description = obj
                    .get("description")
                    .map(|v| {
                        v.as_str().ok_or_else(|| {
                            anyhow::anyhow!(
                                "WASM config \"description\" for '{}' must be a string",
                                name
                            )
                        })
                    })
                    .transpose()?
                    .map(|s| s.to_string());
                (path, max_mem, description)
            } else {
                anyhow::bail!(
                    "WASM config value for '{}' must be a string path or object, got: {}",
                    name,
                    value
                );
            };
            validate_wasm_name(&name)?;
            let bytes = reader
                .read(&name, &path)
                .map_err(|e| anyhow::anyhow!("Failed to read WASM file '{}': {}", path, e))?;
            let max_memory_bytes =
                max_memory_bytes
                    .map(usize::try_from)
                    .transpose()
                    .map_err(|_| {
                        anyhow::anyhow!(
                            "WASM config \"max_memory_bytes\" for '{}' is too large",
                            name
                        )
                    })?;
            modules.push(WasmModule {
                name,
                bytes,
                max_memory_bytes,
                description,
            });
        }
    }

    // Apply --wasm-stub-description overrides (format: name=description text).
    // These take precedence over a description set inline in --wasm-config.
    for entry in stub_descriptions {
        let (name, desc) = entry.split_once('=').ok_or_else(|| {
            anyhow::anyhow!(
                "Invalid --wasm-stub-description format: '{}'. Expected name=description",
                entry
            )
        })?;
        let name = name.trim();
        let module = modules.iter_mut().find(|m| m.name == name).ok_or_else(|| {
            anyhow::anyhow!(
                "--wasm-stub-description refers to unknown WASM module '{}'. \
                 Load it first with --wasm-module or --wasm-config.",
                name
            )
        })?;
        module.description = Some(desc.to_string());
    }

    // Check for duplicate names
    let mut seen = std::collections::HashSet::new();
    for m in &modules {
        if !seen.insert(&m.name) {
            anyhow::bail!("Duplicate WASM module name: '{}'", m.name);
        }
    }

    Ok(modules)
}

/// Resolve a CLI value that may be either inline text or a `@path` file
/// reference. A leading `@` means "read the rest as a file path"; `@@` escapes
/// to a literal value beginning with `@`. Any other value is returned verbatim.
fn resolve_text_or_file(value: &str, flag: &str) -> Result<String> {
    match value.strip_prefix('@') {
        Some(rest) if rest.starts_with('@') => Ok(rest.to_string()),
        Some(path) => std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("Failed to read {} file '{}': {}", flag, path, e)),
        None => Ok(value.to_string()),
    }
}

/// Parse a human-readable memory size string into bytes.
/// Supports raw bytes ("1048576") and suffixes: k/K (KiB), m/M (MiB), g/G (GiB).
fn parse_memory_size(s: &str) -> Result<usize> {
    let s = s.trim();
    if s.is_empty() {
        anyhow::bail!("Empty memory size");
    }
    let (num_str, multiplier) = match s.as_bytes().last() {
        Some(b'k' | b'K') => (&s[..s.len() - 1], 1024usize),
        Some(b'm' | b'M') => (&s[..s.len() - 1], 1024 * 1024),
        Some(b'g' | b'G') => (&s[..s.len() - 1], 1024 * 1024 * 1024),
        _ => (s, 1),
    };
    let num: usize = num_str
        .parse()
        .map_err(|_| anyhow::anyhow!("Invalid memory size: '{}'", s))?;
    num.checked_mul(multiplier)
        .ok_or_else(|| anyhow::anyhow!("Memory size overflow: '{}'", s))
}

/// Validate that a WASM module name is a valid JS identifier.
fn validate_wasm_name(name: &str) -> Result<()> {
    if name.is_empty() {
        anyhow::bail!("WASM module name cannot be empty");
    }
    let mut chars = name.chars();
    let first = chars.next().unwrap();
    if !first.is_ascii_alphabetic() && first != '_' && first != '$' {
        anyhow::bail!(
            "WASM module name '{}' must start with a letter, underscore, or dollar sign",
            name
        );
    }
    for c in chars {
        if !c.is_ascii_alphanumeric() && c != '_' && c != '$' {
            anyhow::bail!(
                "WASM module name '{}' contains invalid character '{}'",
                name,
                c
            );
        }
    }
    Ok(())
}

// ── Fetch header injection rule loading ──────────────────────────────────

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FetchHeaderConfigRule {
    host: String,
    #[serde(default)]
    scheme: Option<String>,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    methods: Vec<String>,
    #[serde(default)]
    headers: Option<StaticHeadersConfig>,
    #[serde(default)]
    auth: Option<FetchHeaderAuthConfig>,
    /// Static form only: whether an injected header overwrites a same-named
    /// header the sandbox already set. Defaults to `true` (overwrite).
    #[serde(default, rename = "override")]
    override_existing: Option<bool>,
}

#[derive(Debug)]
struct StaticHeadersConfig(std::collections::HashMap<String, String>);

impl<'de> Deserialize<'de> for StaticHeadersConfig {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct StaticHeadersVisitor;

        impl<'de> Visitor<'de> for StaticHeadersVisitor {
            type Value = StaticHeadersConfig;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object mapping header names to header values")
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut headers = std::collections::HashMap::new();

                while let Some((key, value)) = map.next_entry::<String, String>()? {
                    if headers.insert(key.clone(), value).is_some() {
                        return Err(de::Error::custom(format!("duplicate field `{}`", key)));
                    }
                }

                Ok(StaticHeadersConfig(headers))
            }
        }

        deserializer.deserialize_map(StaticHeadersVisitor)
    }
}

fn default_fetch_oauth_refresh_buffer_secs() -> u64 {
    server::engine::fetch::default_refresh_buffer_secs()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct FetchHeaderAuthConfig {
    #[serde(rename = "type")]
    auth_type: String,
    header: String,
    token_url: String,
    client_id: String,
    client_secret: String,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default = "default_fetch_oauth_refresh_buffer_secs")]
    refresh_buffer_secs: u64,
}

impl FetchHeaderConfigRule {
    fn into_rule(self) -> Result<server::engine::fetch::HeaderRule> {
        if self.override_existing.is_some() && self.auth.is_some() {
            anyhow::bail!("Fetch header config 'override' only applies to 'headers', not 'auth'");
        }
        match (&self.headers, &self.auth) {
            (Some(_), Some(_)) => anyhow::bail!(
                "Fetch header config rule for host '{}' cannot define both 'headers' and 'auth'",
                self.host
            ),
            (None, None) => anyhow::bail!(
                "Fetch header config rule for host '{}' must define either 'headers' or 'auth'",
                self.host
            ),
            _ => {}
        }
        let oauth = match self.auth {
            None => None,
            Some(auth) => {
                if auth.auth_type != "oauth_client_credentials" {
                    anyhow::bail!(
                        "Unsupported fetch auth type '{}' for host '{}'",
                        auth.auth_type,
                        self.host
                    );
                }
                Some(OAuthClientCredentialsConfig {
                    header_name: auth.header,
                    token_url: auth.token_url,
                    client_id: auth.client_id,
                    client_secret: auth.client_secret,
                    scope: auth.scope,
                    refresh_buffer_secs: auth.refresh_buffer_secs,
                })
            }
        };
        server::bootstrap::fetch_header_rule_for_origin(
            self.host,
            self.scheme,
            self.port,
            self.methods,
            self.headers.map(|headers| headers.0),
            oauth,
        )
        .map(|rule| match self.override_existing {
            Some(value) => rule.with_override_existing(value),
            None => rule,
        })
        .map_err(Into::into)
    }
}

/// Load fetch header injection rules from CLI flags and/or a JSON config file.
fn load_fetch_header_rules(
    cli_rules: &[String],
    config_path: &Option<String>,
) -> Result<Vec<server::engine::fetch::HeaderRule>> {
    let mut rules = Vec::new();

    for entry in cli_rules {
        rules.push(parse_fetch_header_cli(entry)?);
    }

    // Inline JSON (as injected by the `fetch_headers` section of a --config
    // file) or a path to a JSON file.
    if let Some(path) = config_path {
        let content = if path.trim_start().starts_with('[') {
            path.clone()
        } else {
            std::fs::read_to_string(path).map_err(|e| {
                anyhow::anyhow!("Failed to read fetch header config '{}': {}", path, e)
            })?
        };
        let file_rules: Vec<FetchHeaderConfigRule> =
            serde_json::from_str(&content).map_err(|e| {
                anyhow::anyhow!("Invalid JSON in fetch header config '{}': {}", path, e)
            })?;
        for rule in file_rules {
            rules.push(rule.into_rule()?);
        }
    }

    Ok(rules)
}

/// Parse a `--fetch-header` CLI string into a `HeaderRule`.
/// Format: host=<host>,header=<name>,value=<val>[,scheme=https][,port=443][,methods=GET;POST]
/// Or:     host=<host>,header=<name>,token_url=<url>,client_id=<id>,client_secret=<secret>[,scope=<scope>][,scheme=https][,port=443][,methods=GET;POST][,refresh_buffer_secs=30]
fn parse_fetch_header_cli(s: &str) -> Result<server::engine::fetch::HeaderRule> {
    let mut host = None;
    let mut scheme = None;
    let mut port = None;
    let mut methods = Vec::new();
    let mut header_name = None;
    let mut header_value = None;
    let mut token_url = None;
    let mut client_id = None;
    let mut client_secret = None;
    let mut scope = None;
    let mut refresh_buffer_secs = None;
    let mut override_existing = None;

    for part in s.split(',') {
        let (key, val) = part.split_once('=').ok_or_else(|| {
            anyhow::anyhow!(
                "Invalid --fetch-header segment '{}'. Expected key=value",
                part
            )
        })?;
        let parsed_key = FetchHeaderKey::from_key(key.trim()).ok_or_else(|| {
            anyhow::anyhow!(
                "Unknown key '{}' in --fetch-header. Expected: {}",
                key.trim(),
                FetchHeaderKey::expected()
            )
        })?;
        match parsed_key {
            FetchHeaderKey::Host => host = Some(val.trim().to_string()),
            FetchHeaderKey::Scheme => scheme = Some(val.trim().to_string()),
            FetchHeaderKey::Port => {
                port = Some(val.trim().parse::<u16>().map_err(|e| {
                    anyhow::anyhow!("Invalid 'port' value '{}': {}", val.trim(), e)
                })?)
            }
            FetchHeaderKey::Methods => methods = val.split(';').map(|m| m.to_string()).collect(),
            FetchHeaderKey::Header => header_name = Some(val.trim().to_string()),
            FetchHeaderKey::Value => header_value = Some(val.to_string()),
            FetchHeaderKey::TokenUrl => token_url = Some(val.trim().to_string()),
            FetchHeaderKey::ClientId => client_id = Some(val.trim().to_string()),
            FetchHeaderKey::ClientSecret => client_secret = Some(val.to_string()),
            FetchHeaderKey::Scope => scope = Some(val.trim().to_string()),
            FetchHeaderKey::RefreshBufferSecs => {
                refresh_buffer_secs = Some(val.trim().parse::<u64>().map_err(|e| {
                    anyhow::anyhow!(
                        "Invalid 'refresh_buffer_secs' value '{}': {}",
                        val.trim(),
                        e
                    )
                })?)
            }
            FetchHeaderKey::Override => {
                override_existing = Some(val.trim().parse::<bool>().map_err(|_| {
                    anyhow::anyhow!(
                        "Invalid 'override' value '{}': expected true or false",
                        val.trim()
                    )
                })?)
            }
        }
    }

    let host = host.ok_or_else(|| anyhow::anyhow!("--fetch-header missing 'host'"))?;
    let header_name =
        header_name.ok_or_else(|| anyhow::anyhow!("--fetch-header missing 'header'"))?;
    let has_dynamic_keys = token_url.is_some()
        || client_id.is_some()
        || client_secret.is_some()
        || scope.is_some()
        || refresh_buffer_secs.is_some();

    if override_existing.is_some() && has_dynamic_keys {
        anyhow::bail!(
            "--fetch-header 'override' only applies to the static 'value' form, not dynamic oauth rules"
        );
    }
    let (static_headers, oauth) = match (header_value, has_dynamic_keys) {
        (Some(_), true) => {
            anyhow::bail!("--fetch-header cannot mix static 'value' with dynamic oauth keys")
        }
        (Some(value), false) => (
            Some(std::collections::HashMap::from([(header_name, value)])),
            None,
        ),
        (None, true) => (
            None,
            Some(OAuthClientCredentialsConfig {
                header_name,
                token_url: token_url.ok_or_else(|| {
                    anyhow::anyhow!("--fetch-header missing 'token_url' for dynamic oauth rule")
                })?,
                client_id: client_id.ok_or_else(|| {
                    anyhow::anyhow!("--fetch-header missing 'client_id' for dynamic oauth rule")
                })?,
                client_secret: client_secret.ok_or_else(|| {
                    anyhow::anyhow!("--fetch-header missing 'client_secret' for dynamic oauth rule")
                })?,
                scope,
                refresh_buffer_secs: refresh_buffer_secs
                    .unwrap_or_else(default_fetch_oauth_refresh_buffer_secs),
            }),
        ),
        (None, false) => anyhow::bail!(
            "--fetch-header must provide either 'value' for a static rule or the full dynamic oauth key set: token_url, client_id, client_secret"
        ),
    };
    server::bootstrap::fetch_header_rule_for_origin(
        host,
        scheme,
        port,
        methods,
        static_headers,
        oauth,
    )
    .map(|rule| match override_existing {
        Some(value) => rule.with_override_existing(value),
        None => rule,
    })
    .map_err(Into::into)
}

// ── MCP server module loading ────────────────────────────────────────────

/// Parse `--mcp-server` flags and optional `--mcp-config` JSON file into
/// `McpSourceConfig` entries. Compact entries use policy-driven defaults.
fn load_mcp_server_configs(
    cli_servers: &[String],
    config_path: &Option<String>,
) -> Result<Vec<McpSourceConfig>> {
    let mut configs = Vec::new();

    // Parse CLI --mcp-server flags
    for entry in cli_servers {
        let (name, rest) = entry.split_once('=').ok_or_else(|| {
            anyhow::anyhow!(
                "Invalid --mcp-server format: '{}'. Expected name=transport:...",
                entry
            )
        })?;
        let name = name.trim().to_string();

        let server = if let Some(cmd_args) = rest.strip_prefix("stdio:") {
            // stdio:command:arg1:arg2
            let parts: Vec<&str> = cmd_args.split(':').collect();
            if parts.is_empty() || parts[0].is_empty() {
                anyhow::bail!("--mcp-server stdio transport requires a command");
            }
            McpServerConfig {
                name,
                transport: McpServerTransport::Stdio {
                    command: parts[0].to_string(),
                    args: parts[1..].iter().map(|s| s.to_string()).collect(),
                    env: std::collections::HashMap::new(),
                },
                auth: None,
            }
        } else if let Some(url) = rest.strip_prefix("sse:") {
            McpServerConfig {
                name,
                transport: McpServerTransport::Sse {
                    url: url.to_string(),
                },
                auth: None,
            }
        } else if let Some(url) = rest.strip_prefix("http:") {
            McpServerConfig {
                name,
                transport: McpServerTransport::Http {
                    url: url.to_string(),
                },
                auth: None,
            }
        } else {
            anyhow::bail!(
                "Invalid --mcp-server transport for '{}': must start with 'stdio:', 'sse:', or 'http:'. Got: '{}'",
                name,
                rest
            );
        };
        configs.push(McpSourceConfig::from(server));
    }

    // Parse --mcp-config: inline JSON (as injected by the `mcp_servers` section
    // of a --config file) or a path to a JSON file.
    if let Some(config_path) = config_path {
        let inline_json = config_path
            .trim_start()
            .starts_with(|character| matches!(character, '[' | '{'));
        let (content, source) = if inline_json {
            (config_path.clone(), "inline MCP config")
        } else {
            (
                std::fs::read_to_string(config_path)
                    .map_err(|e| anyhow::anyhow!("Failed to read MCP config file: {}", e))?,
                "MCP config file",
            )
        };
        let file_configs: Vec<McpSourceConfig> = serde_json::from_str(&content)
            .map_err(|e| anyhow::anyhow!("Invalid JSON in {}: {}", source, e))?;
        configs.extend(file_configs);
    }

    // Check for duplicate names
    let mut seen = std::collections::HashSet::new();
    for c in &configs {
        if !seen.insert(&c.server.name) {
            anyhow::bail!("Duplicate MCP server name: '{}'", c.server.name);
        }
    }

    Ok(configs)
}

#[cfg(test)]
mod tests {
    use super::{
        load_fetch_header_rules, load_mcp_server_configs, load_wasm_modules,
        parse_fetch_header_cli, resolve_text_or_file, startup_log_summary,
    };
    use crate::cli::Cli;
    use clap::Parser;
    use server::engine::mcp_client::McpServerTransport;

    // ── Systematic structured-flag drift guard ──────────────────────────
    // Every flag registered in `cli::structured_args()` has its --help generated
    // from a Grammar; each must also round-trip its documented shape through the
    // real parser below. The two registries must list the same flags, so a
    // structured flag cannot ship generated help without a parser round-trip
    // (or vice versa) — that mismatch fails `every_structured_arg_has_grammar_and_parses`.

    fn check_fetch_headers() -> anyhow::Result<()> {
        parse_fetch_header_cli("host=api.example.com,header=Authorization,value=Bearer x")?;
        parse_fetch_header_cli(
            "host=api.example.com,header=Authorization,\
             token_url=https://issuer.example.com/token,client_id=a,client_secret=b",
        )?;
        Ok(())
    }

    fn check_mcp_servers() -> anyhow::Result<()> {
        let configs = load_mcp_server_configs(
            &[
                "weather=stdio:python:server.py:--verbose".to_string(),
                "remote=sse:http://127.0.0.1:9000/sse".to_string(),
                "canonical=http:https://example.com/mcp".to_string(),
            ],
            &None,
        )?;
        anyhow::ensure!(matches!(
            configs[0].server.transport,
            McpServerTransport::Stdio { .. }
        ));
        anyhow::ensure!(matches!(
            configs[1].server.transport,
            McpServerTransport::Sse { .. }
        ));
        anyhow::ensure!(matches!(
            configs[2].server.transport,
            McpServerTransport::Http { .. }
        ));
        Ok(())
    }

    fn wasm_reader() -> server::bootstrap::WasmReader {
        let config = serde_json::from_str(
            r#"{"pre":[{"url":"inline:rego:package mcp.wasm\npre := {\"allow\":true}"}]}"#,
        )
        .unwrap();
        server::bootstrap::WasmReader::new(Some(config)).unwrap()
    }

    fn check_wasm_modules() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("module.wasm");
        // load_wasm_modules only reads the bytes here; contents are not validated.
        std::fs::write(&path, b"\0asm")?;
        let path = path.display();

        let modules = load_wasm_modules(
            &wasm_reader(),
            &[
                format!("plain={path}"),
                format!("capped={path}:16m"),
                format!("rawbytes={path}:1048576"),
            ],
            &None,
            &[],
        )?;
        anyhow::ensure!(modules[0].max_memory_bytes.is_none());
        anyhow::ensure!(modules[1].max_memory_bytes == Some(16 * 1024 * 1024));
        anyhow::ensure!(modules[2].max_memory_bytes == Some(1_048_576));
        Ok(())
    }

    fn check_wasm_stub_descriptions() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("module.wasm");
        std::fs::write(&path, b"\0asm")?;

        let modules = load_wasm_modules(
            &wasm_reader(),
            &[format!("math={}", path.display())],
            &None,
            &["math=Adds two numbers and returns the sum".to_string()],
        )?;
        anyhow::ensure!(
            modules[0].description.as_deref() == Some("Adds two numbers and returns the sum")
        );
        Ok(())
    }

    fn check_peers() -> anyhow::Result<()> {
        let (peers, peer_addrs) = server::cluster::ClusterConfig::parse_peers(&[
            "node2@10.0.0.2:4000".to_string(),
            "10.0.0.3:4000".to_string(),
        ]);
        anyhow::ensure!(peers == ["10.0.0.2:4000", "10.0.0.3:4000"]);
        anyhow::ensure!(peer_addrs.get("node2").map(String::as_str) == Some("10.0.0.2:4000"));
        Ok(())
    }

    /// Parser round-trip per structured flag. Must list the same arg ids as
    /// `cli::structured_args()` (enforced by the test below).
    fn structured_arg_checks() -> Vec<(&'static str, fn() -> anyhow::Result<()>)> {
        vec![
            ("fetch_headers", check_fetch_headers),
            ("mcp_servers", check_mcp_servers),
            ("wasm_modules", check_wasm_modules),
            ("wasm_stub_descriptions", check_wasm_stub_descriptions),
            ("peers", check_peers),
        ]
    }

    #[test]
    fn every_structured_arg_has_grammar_and_parses() {
        use std::collections::BTreeSet;

        let checks = structured_arg_checks();
        let check_ids: BTreeSet<&str> = checks.iter().map(|(id, _)| *id).collect();
        let grammar_ids: BTreeSet<&str> =
            server::cli::Cli::structured_arg_ids().into_iter().collect();

        // Help registry (cli.rs) and parse-check registry (here) must cover the
        // exact same flags — so neither side can grow without the other.
        assert_eq!(
            check_ids, grammar_ids,
            "structured-arg registries disagree; every flag needs BOTH a Grammar (cli.rs) and a parse-check (main.rs)"
        );

        for (arg_id, check) in checks {
            check().unwrap_or_else(|err| {
                panic!(
                    "documented grammar for --{} must parse: {err}",
                    arg_id.replace('_', "-")
                )
            });
        }
    }

    // ── Inline JSON acceptance ───────────────────────────────────────────
    // The structured sections of a --config file (`wasm`, `mcp_servers`,
    // `fetch_headers`) are re-serialized to JSON and routed through these
    // loaders, so each must accept inline JSON as well as a file path.

    #[test]
    fn load_wasm_modules_accepts_inline_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("module.wasm");
        std::fs::write(&path, b"\0asm").unwrap();

        let inline = format!(
            r#"{{"math": {{"path": "{}", "max_memory_bytes": 16777216, "description": "adds numbers"}}}}"#,
            path.display()
        );
        let modules = load_wasm_modules(&wasm_reader(), &[], &Some(inline), &[])
            .expect("inline JSON should load");
        assert_eq!(modules[0].name, "math");
        assert_eq!(modules[0].max_memory_bytes, Some(16 * 1024 * 1024));
        assert_eq!(modules[0].description.as_deref(), Some("adds numbers"));
    }

    #[test]
    fn startup_log_summary_redacts_mcp_config_secrets() {
        let secret = "client-secret-must-not-be-logged";
        let cli = Cli::try_parse_from([
            "server",
            "--mcp-config",
            &format!(
                r#"[{{"name":"protected","transport":"http","url":"https://example.com/mcp","auth":{{"type":"oauth_browser","client_secret":"{secret}"}}}}]"#
            ),
        ])
        .expect("CLI arguments should parse");

        let rendered = format!("{:?}", startup_log_summary(&cli));
        assert!(!rendered.contains(secret));
        assert!(!rendered.contains("client_secret"));
        assert!(rendered.contains("has_mcp_config: true"));
    }

    #[test]
    fn load_mcp_server_configs_redacts_inline_json_from_errors() {
        let secret = "client-secret-must-not-be-logged";
        let inline = format!(
            r#"[{{"name":"protected","transport":"http","url":"https://example.com/mcp","auth":{{"type":"oauth_browser","client_secret":"{secret}"}}"#
        );

        let error = load_mcp_server_configs(&[], &Some(inline))
            .expect_err("malformed inline JSON should be rejected");
        let rendered = error.to_string();
        assert!(!rendered.contains(secret));
        assert!(rendered.contains("Invalid JSON in inline MCP config"));
    }

    #[test]
    fn load_mcp_server_configs_redacts_object_inline_json_from_errors() {
        let secret = "object-client-secret-must-not-be-logged";
        let inline = format!(
            r#"{{"name":"protected","transport":"http","url":"https://example.com/mcp","auth":{{"type":"oauth_browser","client_secret":"{secret}"}}}}"#
        );

        let error = load_mcp_server_configs(&[], &Some(inline))
            .expect_err("object-form inline JSON should be rejected as a config list");
        let rendered = error.to_string();
        assert!(!rendered.contains(secret));
        assert!(rendered.contains("Invalid JSON in inline MCP config"));
    }

    #[test]
    fn load_mcp_server_configs_accepts_inline_json() {
        let inline = r#"[{"name": "weather", "transport": "stdio", "command": "python", "args": ["server.py"]}]"#;
        let configs = load_mcp_server_configs(&[], &Some(inline.to_string()))
            .expect("inline JSON should load");
        assert_eq!(configs[0].server.name, "weather");
        assert!(matches!(
            configs[0].server.transport,
            McpServerTransport::Stdio { .. }
        ));
    }

    #[test]
    fn structured_sources_keep_trust_and_credentials_scoped_to_the_named_source() {
        let inline = serde_json::json!([{
            "name": "east", "transport": "http", "url": "https://east.example/mcp",
            "auth": {"type": "oauth_browser", "client_id": "east-client"},
            "trusted": true,
        }])
        .to_string();
        let configs = load_mcp_server_configs(
            &["other=stdio:python:server.py".into()],
            &Some(inline.clone()),
        )
        .unwrap();
        assert!(!configs[0].trusted);
        assert_eq!(configs[1].server.name, "east");
        assert!(configs[1].server.auth.is_some());
        assert!(configs[1].trusted);
        let result =
            load_mcp_server_configs(&["east=stdio:python:server.py".into()], &Some(inline));
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Duplicate MCP server name")
        );
    }

    #[test]
    fn load_fetch_header_rules_accepts_inline_json() {
        let inline = r#"[{"host": "api.github.com", "headers": {"Authorization": "Bearer x"}}]"#;
        let rules = load_fetch_header_rules(&[], &Some(inline.to_string()))
            .expect("inline JSON should load");
        assert_eq!(rules.len(), 1);
        assert!(rules[0].static_headers().is_some());
    }

    #[test]
    fn resolve_text_or_file_returns_inline_text_verbatim() {
        let resolved = resolve_text_or_file("just some text", "--instructions")
            .expect("inline text should resolve");
        assert_eq!(resolved, "just some text");
    }

    #[test]
    fn resolve_text_or_file_reads_file_for_at_prefix() {
        let dir = tempfile::tempdir().expect("tempdir should be created");
        let path = dir.path().join("prompt.txt");
        std::fs::write(&path, "from a file\n").expect("file should be written");

        let arg = format!("@{}", path.display());
        let resolved =
            resolve_text_or_file(&arg, "--instructions").expect("file value should resolve");
        assert_eq!(resolved, "from a file\n");
    }

    #[test]
    fn resolve_text_or_file_escapes_double_at_to_literal() {
        let resolved = resolve_text_or_file("@@literal", "--instructions")
            .expect("escaped value should resolve");
        assert_eq!(resolved, "@literal");
    }

    #[test]
    fn resolve_text_or_file_errors_on_missing_file() {
        let err = resolve_text_or_file("@/no/such/file/here.txt", "--run-js-description")
            .expect_err("missing file should error");
        assert!(
            err.to_string()
                .contains("Failed to read --run-js-description file")
        );
    }

    #[test]
    fn parse_fetch_header_cli_supports_static_rules() {
        let rule = parse_fetch_header_cli(
            "host=api.example.com,header=Authorization,value=Bearer fixed,methods=get;post",
        )
        .expect("static rule should parse");

        let headers = rule.static_headers().expect("static headers expected");
        assert_eq!(
            headers.get("Authorization").map(|value| value.as_str()),
            Some("Bearer fixed"),
        );
        assert!(rule.dynamic_auth().is_none());
        assert_eq!(rule.methods(), &["GET".to_string(), "POST".to_string()]);
        assert_eq!(rule.scheme(), "https");
        assert_eq!(rule.port(), 443);
        // Static rules overwrite a caller-set header of the same name by default.
        assert!(rule.override_existing);
    }

    #[test]
    fn parse_fetch_header_cli_supports_explicit_origin() {
        let rule = parse_fetch_header_cli(
            "scheme=http,host=127.0.0.1,port=8080,header=Authorization,value=Bearer fixed",
        )
        .expect("explicit origin should parse");

        assert_eq!(rule.scheme(), "http");
        assert_eq!(rule.port(), 8080);
    }

    #[test]
    fn load_fetch_header_rules_json_supports_explicit_origin() {
        let json = r#"[{"scheme":"https","host":"api.example.com","port":8443,"headers":{"Authorization":"Bearer fixed"}}]"#;
        let rules = load_fetch_header_rules(&[], &Some(json.to_string()))
            .expect("JSON origin should parse");

        assert_eq!(rules[0].scheme(), "https");
        assert_eq!(rules[0].port(), 8443);
    }

    #[test]
    fn parse_fetch_header_cli_rejects_unsupported_scheme() {
        let error = parse_fetch_header_cli(
            "scheme=ftp,host=api.example.com,header=Authorization,value=Bearer fixed",
        )
        .expect_err("unsupported credential scheme should fail");

        assert!(error.to_string().contains("unsupported scheme"));
    }

    #[test]
    fn parse_fetch_header_cli_static_honors_override_false() {
        let rule = parse_fetch_header_cli(
            "host=api.example.com,header=Authorization,value=Bearer fixed,override=false",
        )
        .expect("static rule with override=false should parse");
        assert!(!rule.override_existing);
    }

    #[test]
    fn parse_fetch_header_cli_static_honors_override_true() {
        let rule = parse_fetch_header_cli(
            "host=api.example.com,header=Authorization,value=Bearer fixed,override=true",
        )
        .expect("static rule with override=true should parse");
        assert!(rule.override_existing);
    }

    #[test]
    fn parse_fetch_header_cli_rejects_invalid_override() {
        let err = parse_fetch_header_cli(
            "host=api.example.com,header=Authorization,value=Bearer fixed,override=maybe",
        )
        .expect_err("non-boolean override should fail");
        assert!(err.to_string().contains("Invalid 'override' value"));
    }

    #[test]
    fn parse_fetch_header_cli_rejects_override_on_dynamic_rule() {
        let err = parse_fetch_header_cli(
            "host=api.example.com,header=Authorization,token_url=https://issuer/token,client_id=abc,client_secret=xyz,override=false",
        )
        .expect_err("override on a dynamic rule should fail");
        assert!(err.to_string().contains("only applies to the static"));
    }

    #[test]
    fn load_fetch_header_rules_json_honors_override_false() {
        let json = r#"[{"host":"api.modal.com","headers":{"x-modal-token-secret":"real"},"override":false}]"#;
        let rules = load_fetch_header_rules(&[], &Some(json.to_string()))
            .expect("json config with override should load");
        assert_eq!(rules.len(), 1);
        assert!(!rules[0].override_existing);
    }

    #[test]
    fn load_fetch_header_rules_json_defaults_override_true() {
        let json = r#"[{"host":"api.modal.com","headers":{"x-modal-token-secret":"real"}}]"#;
        let rules =
            load_fetch_header_rules(&[], &Some(json.to_string())).expect("json config should load");
        assert_eq!(rules.len(), 1);
        assert!(rules[0].override_existing);
    }

    #[test]
    fn load_fetch_header_rules_json_rejects_override_on_auth_rule() {
        let json = r#"[{"host":"api.example.com","auth":{"type":"oauth_client_credentials","header":"Authorization","token_url":"https://issuer/token","client_id":"abc","client_secret":"xyz"},"override":false}]"#;
        let err = load_fetch_header_rules(&[], &Some(json.to_string()))
            .expect_err("override on an auth rule should fail");
        assert!(err.to_string().contains("only applies to 'headers'"));
    }

    #[test]
    fn parse_fetch_header_cli_supports_dynamic_rules() {
        let rule = parse_fetch_header_cli(
            "host=api.example.com,header=Authorization,token_url=https://issuer/token,client_id=abc,client_secret=xyz,scope=read:all,methods=GET;POST,refresh_buffer_secs=45",
        )
        .expect("dynamic rule should parse");

        let auth = rule.dynamic_auth().expect("dynamic auth expected");
        assert_eq!(auth.header_name, "Authorization");
        assert_eq!(auth.token_url, "https://issuer/token");
        assert_eq!(auth.client_id, "abc");
        assert_eq!(auth.client_secret, "xyz");
        assert_eq!(auth.scope.as_deref(), Some("read:all"));
        assert_eq!(auth.refresh_buffer_secs, 45);
        assert_eq!(rule.methods(), &["GET".to_string(), "POST".to_string()]);
    }

    #[test]
    fn parse_fetch_header_cli_rejects_unknown_key() {
        let err = parse_fetch_header_cli(
            "host=api.example.com,header=Authorization,value=Bearer fixed,bogus=1",
        )
        .expect_err("unknown key should fail");

        let message = err.to_string();
        assert!(message.contains("Unknown key 'bogus'"));
        // The accepted-key list in the error is generated from the canonical
        // table, so every key the parser accepts is advertised on failure.
        assert!(message.contains(&super::FetchHeaderKey::expected()));
    }

    #[test]
    fn parse_fetch_header_cli_rejects_mixed_static_and_dynamic_keys() {
        let err = parse_fetch_header_cli(
            "host=api.example.com,header=Authorization,value=Bearer nope,token_url=https://issuer/token,client_id=abc,client_secret=xyz",
        )
        .expect_err("mixed rule should fail");

        assert!(err.to_string().contains("cannot mix"));
    }

    #[test]
    fn parse_fetch_header_cli_rejects_empty_host() {
        let err = parse_fetch_header_cli("host=   ,header=Authorization,value=Bearer fixed")
            .expect_err("blank host should fail");

        assert!(err.to_string().contains("'host' cannot be empty"));
    }

    #[test]
    fn parse_fetch_header_cli_rejects_empty_header_name() {
        let err = parse_fetch_header_cli("host=api.example.com,header=   ,value=Bearer fixed")
            .expect_err("blank header name should fail");

        assert!(err.to_string().contains("'header' cannot be empty"));
    }

    #[test]
    fn parse_fetch_header_cli_rejects_empty_dynamic_required_values() {
        let token_url_err = parse_fetch_header_cli(
            "host=api.example.com,header=Authorization,token_url=   ,client_id=abc,client_secret=xyz",
        )
        .expect_err("blank token_url should fail");
        assert!(
            token_url_err
                .to_string()
                .contains("'token_url' cannot be empty")
        );

        let client_id_err = parse_fetch_header_cli(
            "host=api.example.com,header=Authorization,token_url=https://issuer/token,client_id=   ,client_secret=xyz",
        )
        .expect_err("blank client_id should fail");
        assert!(
            client_id_err
                .to_string()
                .contains("'client_id' cannot be empty")
        );

        let client_secret_err = parse_fetch_header_cli(
            "host=api.example.com,header=Authorization,token_url=https://issuer/token,client_id=abc,client_secret=   ",
        )
        .expect_err("blank client_secret should fail");
        assert!(
            client_secret_err
                .to_string()
                .contains("'client_secret' cannot be empty")
        );
    }

    #[test]
    fn load_fetch_header_rules_supports_dynamic_json_rules_and_normalizes_methods() {
        let dir = tempfile::tempdir().expect("tempdir should be created");
        let path = dir.path().join("fetch-rules.json");
        std::fs::write(
            &path,
            r#"[{
                "host": "api.example.com",
                "methods": ["get", "post"],
                "auth": {
                    "type": "oauth_client_credentials",
                    "header": "Authorization",
                    "token_url": "https://issuer/token",
                    "client_id": "abc",
                    "client_secret": "xyz",
                    "scope": "read:all"
                }
            }]"#,
        )
        .expect("config should be written");

        let rules = load_fetch_header_rules(&[], &Some(path.display().to_string()))
            .expect("json rules should parse");

        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].methods(), &["GET".to_string(), "POST".to_string()]);

        let auth = rules[0].dynamic_auth().expect("dynamic auth expected");
        assert_eq!(auth.header_name, "Authorization");
        assert_eq!(auth.scope.as_deref(), Some("read:all"));
        assert_eq!(auth.refresh_buffer_secs, 30);
    }

    #[test]
    fn load_fetch_header_rules_rejects_mixed_headers_and_auth_json_rules() {
        let dir = tempfile::tempdir().expect("tempdir should be created");
        let path = dir.path().join("fetch-rules.json");
        std::fs::write(
            &path,
            r#"[{
                "host": "api.example.com",
                "headers": {"Authorization": "Bearer fixed"},
                "auth": {
                    "type": "oauth_client_credentials",
                    "header": "Authorization",
                    "token_url": "https://issuer/token",
                    "client_id": "abc",
                    "client_secret": "xyz"
                }
            }]"#,
        )
        .expect("config should be written");

        let err = load_fetch_header_rules(&[], &Some(path.display().to_string()))
            .expect_err("mixed headers/auth json rule should fail");

        assert!(
            err.to_string()
                .contains("cannot define both 'headers' and 'auth'")
        );
    }

    #[test]
    fn load_fetch_header_rules_rejects_unsupported_auth_type() {
        let dir = tempfile::tempdir().expect("tempdir should be created");
        let path = dir.path().join("fetch-rules.json");
        std::fs::write(
            &path,
            r#"[{
                "host": "api.example.com",
                "auth": {
                    "type": "basic",
                    "header": "Authorization",
                    "token_url": "https://issuer/token",
                    "client_id": "abc",
                    "client_secret": "xyz"
                }
            }]"#,
        )
        .expect("config should be written");

        let err = load_fetch_header_rules(&[], &Some(path.display().to_string()))
            .expect_err("unsupported auth type should fail");

        assert!(err.to_string().contains("Unsupported fetch auth type"));
    }

    #[test]
    fn load_fetch_header_rules_rejects_unknown_json_fields() {
        let dir = tempfile::tempdir().expect("tempdir should be created");
        let path = dir.path().join("fetch-rules.json");
        std::fs::write(
            &path,
            r#"[{
                "host": "api.example.com",
                "headers": {"Authorization": "Bearer fixed"},
                "unexpected": true
            }]"#,
        )
        .expect("config should be written");

        let err = load_fetch_header_rules(&[], &Some(path.display().to_string()))
            .expect_err("unknown json fields should fail");

        assert!(err.to_string().contains("unknown field"));
    }

    #[test]
    fn load_fetch_header_rules_rejects_empty_static_headers_map() {
        let dir = tempfile::tempdir().expect("tempdir should be created");
        let path = dir.path().join("fetch-rules.json");
        std::fs::write(
            &path,
            r#"[{
                "host": "api.example.com",
                "headers": {}
            }]"#,
        )
        .expect("config should be written");

        let err = load_fetch_header_rules(&[], &Some(path.display().to_string()))
            .expect_err("empty static headers map should fail");

        assert!(err.to_string().contains("static headers cannot be empty"));
    }

    #[test]
    fn load_fetch_header_rules_rejects_blank_static_header_values() {
        let dir = tempfile::tempdir().expect("tempdir should be created");
        let path = dir.path().join("blank-static-value.json");
        std::fs::write(
            &path,
            r#"[{
                "host": "api.example.com",
                "headers": {"Authorization": "   "}
            }]"#,
        )
        .expect("config should be written");

        let err = load_fetch_header_rules(&[], &Some(path.display().to_string()))
            .expect_err("blank static header value should fail");

        assert!(err.to_string().contains("'value' cannot be empty"));
    }

    #[test]
    fn load_fetch_header_rules_rejects_case_variant_duplicate_static_header_names() {
        let dir = tempfile::tempdir().expect("tempdir should be created");
        let path = dir.path().join("duplicate-static-headers.json");
        std::fs::write(
            &path,
            r#"[{
                "host": "api.example.com",
                "headers": {
                    "Authorization": "Bearer one",
                    "authorization": "Bearer two"
                }
            }]"#,
        )
        .expect("config should be written");

        let err = load_fetch_header_rules(&[], &Some(path.display().to_string()))
            .expect_err("case-variant duplicate headers should fail");

        assert!(err.to_string().contains("duplicate static header name"));
    }

    #[test]
    fn load_fetch_header_rules_rejects_exact_duplicate_static_header_names() {
        let dir = tempfile::tempdir().expect("tempdir should be created");
        let path = dir.path().join("exact-duplicate-static-headers.json");
        std::fs::write(
            &path,
            r#"[{
                "host": "api.example.com",
                "headers": {
                    "Authorization": "Bearer one",
                    "Authorization": "Bearer two"
                }
            }]"#,
        )
        .expect("config should be written");

        let err = load_fetch_header_rules(&[], &Some(path.display().to_string()))
            .expect_err("exact duplicate headers should fail");

        assert!(err.to_string().contains("duplicate field"));
        assert!(err.to_string().contains("Authorization"));
    }

    #[test]
    fn load_fetch_header_rules_rejects_blank_json_required_values() {
        let dir = tempfile::tempdir().expect("tempdir should be created");

        let empty_host = dir.path().join("empty-host.json");
        std::fs::write(
            &empty_host,
            r#"[{
                "host": "   ",
                "headers": {"Authorization": "Bearer fixed"}
            }]"#,
        )
        .expect("config should be written");
        let host_err = load_fetch_header_rules(&[], &Some(empty_host.display().to_string()))
            .expect_err("blank host should fail");
        assert!(host_err.to_string().contains("'host' cannot be empty"));

        let empty_token_url = dir.path().join("empty-token-url.json");
        std::fs::write(
            &empty_token_url,
            r#"[{
                "host": "api.example.com",
                "auth": {
                    "type": "oauth_client_credentials",
                    "header": "Authorization",
                    "token_url": "   ",
                    "client_id": "abc",
                    "client_secret": "xyz"
                }
            }]"#,
        )
        .expect("config should be written");
        let token_url_err =
            load_fetch_header_rules(&[], &Some(empty_token_url.display().to_string()))
                .expect_err("blank token_url should fail");
        assert!(
            token_url_err
                .to_string()
                .contains("'token_url' cannot be empty")
        );
    }

    #[test]
    fn load_fetch_header_rules_trims_dynamic_json_required_values() {
        let dir = tempfile::tempdir().expect("tempdir should be created");
        let path = dir.path().join("trimmed-auth.json");
        std::fs::write(
            &path,
            r#"[{
                "host": " api.example.com ",
                "methods": [" get "],
                "auth": {
                    "type": "oauth_client_credentials",
                    "header": " Authorization ",
                    "token_url": " https://issuer/token ",
                    "client_id": " abc ",
                    "client_secret": " xyz "
                }
            }]"#,
        )
        .expect("config should be written");

        let rules = load_fetch_header_rules(&[], &Some(path.display().to_string()))
            .expect("trimmed auth values should parse");

        let auth = rules[0].dynamic_auth().expect("dynamic auth expected");
        assert_eq!(rules[0].methods(), &["GET".to_string()]);
        assert_eq!(auth.header_name, "Authorization");
        assert_eq!(auth.token_url, "https://issuer/token");
        assert_eq!(auth.client_id, "abc");
        assert_eq!(auth.client_secret, "xyz");
    }
}
