use clap::{CommandFactory, FromArgMatches, Parser};
use cli_derive::StructuredArgs;

use crate::engine::{
    DEFAULT_EXECUTION_TIMEOUT_SECS, DEFAULT_MCP_STUB_PREFIX, DEFAULT_WASM_STUB_PREFIX,
};

fn default_max_concurrent() -> usize {
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
}

fn parse_oauth_max_response_bytes(value: &str) -> Result<usize, String> {
    let bytes = value.parse::<usize>().map_err(|_| "expected a byte count")?;
    crate::engine::mcp_oauth::validate_response_limit(bytes)
}

/// Backend selection for an independent state axis (heap or filesystem).
///
/// `none` disables that axis entirely; `dir` uses a node-local directory; `s3`
/// uses the shared `--s3-bucket` (optionally fronted by `--cache-dir`). Heap and
/// filesystem persistence are independent: any combination of the two is valid
/// (neither / heap-only / fs-only / both), with filesystem storage additionally
/// requiring a validated nonempty filesystem policy at startup.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum StoreKind {
    None,
    Dir,
    S3,
}

impl std::fmt::Display for StoreKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            StoreKind::None => "none",
            StoreKind::Dir => "dir",
            StoreKind::S3 => "s3",
        };
        f.write_str(s)
    }
}

/// Command line arguments. Heap snapshots and the content-addressed filesystem
/// are two independent, opt-in axes of per-session state (see `StoreKind`).
///
/// Every flag is also bindable from an `MCP_V8_*` environment variable
/// (precedence: explicit CLI flag > env var > default).
#[derive(Clone, Parser, StructuredArgs, Debug)]
#[command(author, version, about, long_about = None)]
pub struct Cli {
    /// Load configuration from a single TOML or JSON file (format chosen by
    /// extension). Every other flag is available as a key, named after the flag
    /// (dashes and underscores are interchangeable), and the structured
    /// sections `wasm`, `mcp_servers`, `fetch_headers`, and `policies` inline
    /// what is otherwise a separate JSON file. Precedence: explicit CLI flag >
    /// MCP_V8_* env var > config file > built-in default. Unknown keys are
    /// rejected at startup. See the "Configuration file" reference page.
    #[arg(
        long,
        env = "MCP_V8_CONFIG",
        value_name = "PATH",
        help_heading = "Core"
    )]
    pub config: Option<String>,

    /// Print the OpenAPI JSON specification to stdout and exit.
    /// Use this to regenerate openapi.json: `./server --print-openapi > openapi.json`
    #[arg(long, help_heading = "Core")]
    pub print_openapi: bool,

    /// HTTPS JWKS endpoint URL for fetching public keys (e.g., Keycloak OIDC
    /// certs URL). Plain HTTP is rejected unless the endpoint is a literal
    /// loopback IP and --allow-insecure-loopback-jwks is explicitly enabled.
    /// When set, the HTTP transports ENFORCE auth: every request to /mcp and the
    /// HTTP API (/api/*) must carry a valid `Authorization: Bearer <jwt>` (or
    /// `agent-session` header) verified against this JWKS, else it is rejected
    /// with 401. Leaving it unset keeps the server open (no auth). The openapi
    /// spec route is exempt; valid CORS preflights receive a non-routing
    /// response before authentication.
    /// Requires --jwks-issuer, --jwks-audience, --jwks-subject, and
    /// --jwks-algorithm so tokens are bound to one principal at this service
    /// rather than merely signed by a shared IdP.
    #[arg(
        long,
        env = "JWKS_URL",
        requires_all = ["jwks_issuer", "jwks_audience", "jwks_subject", "jwks_algorithm"],
        help_heading = "Core"
    )]
    pub jwks_url: Option<String>,

    /// Permit a plain-HTTP JWKS URL for local development only. The URL must
    /// use a literal loopback IP address (127.0.0.0/8 or ::1); remote HTTP and
    /// hostnames such as localhost remain rejected. Requires --jwks-url.
    #[arg(
        long,
        env = "MCP_V8_ALLOW_INSECURE_LOOPBACK_JWKS",
        default_value = "false",
        requires = "jwks_url",
        help_heading = "Core"
    )]
    pub allow_insecure_loopback_jwks: bool,

    /// Exact `iss` claim required on every JWT accepted through --jwks-url.
    #[arg(
        long,
        env = "JWKS_ISSUER",
        requires = "jwks_url",
        help_heading = "Core"
    )]
    pub jwks_issuer: Option<String>,

    /// Audience value that every JWT accepted through --jwks-url must contain.
    #[arg(
        long,
        env = "JWKS_AUDIENCE",
        requires = "jwks_url",
        help_heading = "Core"
    )]
    pub jwks_audience: Option<String>,

    /// Exact `sub` claim required on every JWT accepted through --jwks-url.
    /// This makes authenticated mode single-principal: all protected sessions,
    /// executions, artifacts, and stored state belong to this configured owner.
    #[arg(
        long,
        env = "JWKS_SUBJECT",
        requires = "jwks_url",
        help_heading = "Core"
    )]
    pub jwks_subject: Option<String>,

    /// Only JWT signature algorithm accepted through --jwks-url. The token's
    /// `alg` header must match this operator-selected value.
    #[arg(
        long,
        env = "JWKS_ALGORITHM",
        requires = "jwks_url",
        help_heading = "Core"
    )]
    pub jwks_algorithm: Option<crate::session::JwtAlgorithm>,

    /// Fixed session id for this process, used when no X-MCP-Session-Id header
    /// is available (i.e. the stdio transport). Keys per-session heap+fs state
    /// so a process spawned for a given logical session (e.g. one per thread)
    /// resumes that session's stateful heap+fs. Over HTTP the header still wins.
    #[arg(long = "session-id", env = "MCP_V8_SESSION_ID", help_heading = "Core")]
    pub session_id: Option<String>,

    /// Fork the new session (given by --session-id) from a previous session's
    /// latest heap+fs snapshot. The new session starts with the source
    /// session's state but is independent: subsequent snapshots are written
    /// under the new session id, leaving the source untouched (copy-on-write).
    /// Requires --session-id and heap and/or fs persistence. No-op if the
    /// target session already has history.
    #[arg(
        long = "session-fork-from",
        env = "MCP_V8_SESSION_FORK_FROM",
        help_heading = "Core"
    )]
    pub session_fork_from: Option<String>,

    /// HTTP port using Streamable HTTP transport (MCP 2025-03-26+,
    /// load-balanceable). Falls back to the `PORT` environment variable when
    /// neither this nor `--sse-port` is set anywhere, so platforms that inject
    /// `PORT` (Railway, Render, Heroku, Fly, Cloud Run) serve Streamable HTTP
    /// unmodified.
    #[arg(
        long,
        env = "MCP_V8_HTTP_PORT",
        conflicts_with = "sse_port",
        help_heading = "Core"
    )]
    pub http_port: Option<u16>,

    /// SSE port using the legacy HTTP+SSE transport (served by a vendored rmcp
    /// 0.1.5; no MCP tasks support — use --http-port for tasks).
    #[arg(
        long,
        env = "MCP_V8_SSE_PORT",
        conflicts_with = "http_port",
        help_heading = "Core"
    )]
    pub sse_port: Option<u16>,

    /// Serve REST execution, artifact uploads and HTTP functions on the HTTP listener.
    #[arg(long, env = "MCP_V8_HTTP_EXEC", action = clap::ArgAction::Set, default_value = "true", help_heading = "Core")]
    pub http_exec: bool,

    /// Serve the standard MCP catalog, including run_js, at /mcp on the HTTP listener.
    #[arg(long, env = "MCP_V8_HTTP_MCP", action = clap::ArgAction::Set, default_value = "true", help_heading = "Core")]
    pub http_mcp: bool,

    /// Serve a separate upstream-only MCP catalog at /gateway on the HTTP listener.
    #[arg(long, env = "MCP_V8_HTTP_GATEWAY", action = clap::ArgAction::Set, default_value = "true", help_heading = "Core")]
    pub http_gateway: bool,

    /// Serve only the upstream gateway (/gateway on HTTP). Also supports stdio and authenticated SSE proxy.
    #[arg(long, env = "MCP_V8_GATEWAY_ONLY", default_value = "false", help_heading = "Core")]
    pub gateway_only: bool,

    /// Enable configured MCP proxy features for legacy HTTP+SSE clients.
    /// Requires `--sse-port` and JWT authentication with `--jwks-url`.
    #[arg(long, env = "MCP_V8_SSE_PROXY", default_value = "false", help_heading = "Core")]
    pub sse_proxy: bool,

    /// Host/address the HTTP and SSE transports bind to. Defaults to all IPv4
    /// interfaces (0.0.0.0). Set to "::" for a dual-stack IPv6 listener, which is
    /// required to be reachable over IPv6-resolving private networks (e.g. Railway).
    #[arg(
        long,
        env = "MCP_V8_BIND_HOST",
        default_value = "0.0.0.0",
        help_heading = "Core"
    )]
    pub bind_host: String,

    /// `Host` header allowlist for the HTTP and SSE transports, which rejects
    /// unlisted hosts with 403 to blunt DNS-rebinding attacks. Entries are
    /// hostnames or `host:port` authorities (a bare hostname matches any port);
    /// `*` allows any host. Defaults to loopback-only (`localhost`, `127.0.0.1`,
    /// `::1`) whatever `--bind-host` is, because a wildcard bind still answers
    /// on loopback and so is reachable by a browser on the same machine. Set
    /// this to the hostnames clients use when serving over a network; the Docker
    /// image ships `MCP_V8_ALLOWED_HOSTS=*`.
    #[arg(
        long,
        env = "MCP_V8_ALLOWED_HOSTS",
        value_delimiter = ',',
        value_name = "HOST",
        help_heading = "Core"
    )]
    pub allowed_hosts: Vec<String>,

    /// `Origin` header allowlist for the HTTP and SSE transports, for browser
    /// clients. Entries must include a scheme (`https://app.example.com`);
    /// `null` matches a sandboxed browser's `Origin: null`. Empty (the default)
    /// skips Origin validation entirely; when non-empty, a request carrying an
    /// unlisted Origin is rejected with 403, while one sending no Origin at all
    /// still passes.
    #[arg(
        long,
        env = "MCP_V8_ALLOWED_ORIGINS",
        value_delimiter = ',',
        value_name = "ORIGIN",
        help_heading = "Core"
    )]
    pub allowed_origins: Vec<String>,

    /// Maximum V8 heap memory per isolate in megabytes (default: 8)
    #[arg(
        long,
        env = "MCP_V8_HEAP_MEMORY_MAX",
        default_value = "8",
        value_parser = clap::value_parser!(u64).range(1..),
        help_heading = "Core"
    )]
    pub heap_memory_max: u64,

    /// Maximum execution timeout in seconds (default: 30, max: 300)
    #[arg(
        long,
        env = "MCP_V8_EXECUTION_TIMEOUT",
        default_value_t = DEFAULT_EXECUTION_TIMEOUT_SECS,
        value_parser = clap::value_parser!(u64).range(1..=300),
        help_heading = "Core"
    )]
    pub execution_timeout: u64,

    /// Maximum concurrent V8 executions (default: CPU core count)
    #[arg(long, env = "MCP_V8_MAX_CONCURRENT_EXECUTIONS", default_value_t = default_max_concurrent(), help_heading = "Core")]
    pub max_concurrent_executions: usize,

    /// Path to the sled database for the session log (per-session heap+fs
    /// history) and the execution registry. Also the default parent for the
    /// heap-tag store, fs blob store, and fs label db. Default: /tmp/mcp-v8-sessions.
    #[arg(
        long,
        env = "MCP_V8_SESSION_DB_PATH",
        default_value = "/tmp/mcp-v8-sessions",
        help_heading = "Core"
    )]
    pub session_db_path: String,

    /// Shared DynamoDB metadata table (String keys pk/sk). Overrides default sled.
    /// Covers session history, heap tags, filesystem labels and runtime bookkeeping.
    /// Artifact and console payloads use S3 or local files; other metadata obeys native item limits.
    /// Incompatible with cluster mode.
    #[arg(long, env = "MCP_V8_DYNAMODB_TABLE", conflicts_with = "cluster_port", help_heading = "Core")]
    pub dynamodb_table: Option<String>,

    /// SQLite metadata file for session history, heap tags, filesystem labels and runtime bookkeeping.
    /// Parent directory must exist. Does not replace the Raft log.
    #[arg(long, env = "MCP_V8_SQLITE_PATH", conflicts_with_all = ["dynamodb_table", "cluster_port"], help_heading = "Core")]
    pub sqlite_path: Option<String>,

    /// Isolation namespace within the DynamoDB metadata table.
    #[arg(long, env = "MCP_V8_DYNAMODB_NAMESPACE", default_value = "mcp-v8", help_heading = "Core")]
    pub dynamodb_namespace: String,


    // ── Heap persistence (independent axis) ──────────────────────────────────
    /// V8 heap-snapshot backend. `none` (default) = no heap persistence; JS
    /// globals do NOT survive between runs. `dir` = node-local directory
    /// (`--heap-dir`). `s3` = shared `--s3-bucket` (optionally `--cache-dir`).
    ///
    /// Heap snapshots require a V8 SnapshotCreator isolate, which disables
    /// WebAssembly — so heap persistence is mutually exclusive with
    /// `--wasm-module`/`--wasm-config` (rejected at startup).
    #[arg(long, env = "MCP_V8_HEAP_STORE", value_enum, default_value_t = StoreKind::None, help_heading = "Heap")]
    pub heap_store: StoreKind,

    /// Directory for the heap-snapshot store when `--heap-store dir`.
    /// Defaults to /tmp/mcp-v8-heaps.
    #[arg(
        long,
        env = "MCP_V8_HEAP_DIR",
        value_name = "DIR",
        help_heading = "Heap"
    )]
    pub heap_dir: Option<String>,

    // ── Filesystem persistence (independent axis) ────────────────────────────
    /// Content-addressed `/work` filesystem backend. `none` (default) = no fs
    /// persistence. `dir` = node-local blob store (`--fs-dir`). `s3` = shared
    /// `--s3-bucket`. When enabled, the `fs` parameter of run_js can mount a
    /// snapshot (by label or CA id) and the `fs_*` tools / `/api/fs/...`
    /// endpoints become functional. Requires a non-empty `filesystem` policy;
    /// executions without a snapshot handle get a fresh empty isolated overlay,
    /// so snapshot storage never falls through to host files. Works with any
    /// isolate (compatible with `--wasm-module`).
    ///
    /// In cluster mode labels replicate cluster-wide, but blobs/manifests are
    /// only shared when stored on shared storage — so `--fs-store s3` is required
    /// when running fs persistence in a cluster.
    #[arg(long, env = "MCP_V8_FS_STORE", value_enum, default_value_t = StoreKind::None, help_heading = "Filesystem")]
    pub fs_store: StoreKind,

    /// Directory for the fs snapshot blob store (chunks + manifests) when
    /// `--fs-store dir`. Defaults to `<session-db-path>/fs-blobs`.
    #[arg(
        long = "fs-dir",
        env = "MCP_V8_FS_DIR",
        value_name = "DIR",
        help_heading = "Filesystem"
    )]
    pub fs_dir: Option<String>,

    /// Path for the fs label/reflog database (sled). Defaults to
    /// `<session-db-path>/fs-labels`.
    #[arg(
        long = "fs-labels-db",
        env = "MCP_V8_FS_LABELS_DB",
        value_name = "PATH",
        help_heading = "Filesystem"
    )]
    pub fs_labels_db: Option<String>,

    /// Overlay read behaviour when a per-session fs snapshot is mounted.
    /// Off (default): overlay-only — the mounted snapshot is the entire fs view,
    /// so a read that misses it is ENOENT (strict isolation). On: overlayfs-style
    /// — fall through to the real filesystem as a read-only lower layer (still
    /// gated by the filesystem policy), so bundled read-only paths like
    /// `/opt/languages` resolve while `/work` stays the per-session overlay.
    /// Requires a non-empty `filesystem` policy containing policies, pre hooks,
    /// or a real stack hook, whether or not snapshot storage is enabled.
    #[arg(
        long = "fs-passthrough",
        env = "MCP_V8_FS_PASSTHROUGH",
        default_value = "false",
        help_heading = "Filesystem"
    )]
    pub fs_passthrough: bool,

    // ── Sandbox hardening (all opt-in; OFF by default → unhardened) ───────────
    /// Freeze `Deno.core.ops` so user code cannot replace/intercept any op
    /// (e.g. a persistent trojan op surviving in stateful/snapshot mode).
    #[arg(
        long = "harden-freeze-ops",
        env = "MCP_V8_HARDEN_FREEZE_OPS",
        default_value = "false",
        help_heading = "Sandbox"
    )]
    pub harden_freeze_ops: bool,

    /// Neutralize `op_get_proxy_details` (otherwise it bypasses `Proxy` handlers
    /// and can read a proxied target).
    #[arg(
        long = "harden-neutralize-proxy-details",
        env = "MCP_V8_HARDEN_NEUTRALIZE_PROXY_DETAILS",
        default_value = "false",
        help_heading = "Sandbox"
    )]
    pub harden_neutralize_proxy_details: bool,

    /// Neutralize `op_memory_usage` + `op_is_terminal` (host info leaks).
    #[arg(
        long = "harden-neutralize-introspection",
        env = "MCP_V8_HARDEN_NEUTRALIZE_INTROSPECTION",
        default_value = "false",
        help_heading = "Sandbox"
    )]
    pub harden_neutralize_introspection: bool,

    /// Remove `globalThis.__bootstrap` (event-loop hooks, primordials such as a
    /// pristine `Function` constructor, and internal registries).
    #[arg(
        long = "harden-remove-bootstrap",
        env = "MCP_V8_HARDEN_REMOVE_BOOTSTRAP",
        default_value = "false",
        help_heading = "Sandbox"
    )]
    pub harden_remove_bootstrap: bool,

    /// Remove `globalThis.SharedArrayBuffer` + `globalThis.Atomics` — the
    /// high-resolution Spectre-timer prerequisite. NOTE: these are also the
    /// shared-memory primitives emscripten wasm-threads require, so leave this
    /// OFF to run pthreads-based WASM modules.
    #[arg(
        long = "harden-remove-shared-memory",
        env = "MCP_V8_HARDEN_REMOVE_SHARED_MEMORY",
        default_value = "false",
        help_heading = "Sandbox"
    )]
    pub harden_remove_shared_memory: bool,

    // ── OS sandbox (nono: Landlock on Linux, Seatbelt on macOS) ──────────────
    /// Confine the whole server process with an OS-enforced sandbox (nono:
    /// Landlock on Linux 5.13+, Seatbelt on macOS) described by a nono
    /// capability manifest — a JSON file path or inline JSON; in a --config
    /// file the structured `sandbox` section is the ergonomic form (and the
    /// NixOS module exposes it as a plain attrset). nono capabilities compose
    /// additively,
    /// so the enforced set is the manifest (verbatim, in nono's schema and
    /// semantics) unioned with a server baseline derived from this
    /// configuration: storage directories read-write, config/policy/WASM
    /// inputs and system paths read-only, and bind grants for configured
    /// listener ports. The manifest owns the network egress posture — the
    /// baseline never opens outbound access. Applied before the async runtime
    /// and V8 spawn any threads; irreversible once applied. This is defense
    /// in depth *underneath* the OPA policy layer. Fails closed: startup
    /// aborts if the platform cannot enforce the composed set, and manifest
    /// features that need nono's CLI supervisor (network proxy mode,
    /// credentials, rollback, fs deny rules) are rejected rather than
    /// silently ignored.
    #[arg(
        long = "sandbox-manifest",
        env = "MCP_V8_SANDBOX_MANIFEST",
        value_name = "FILE",
        help_heading = "OS Sandbox"
    )]
    pub sandbox_manifest: Option<String>,

    // ── Shared S3 backend ─────────────────────────────────────────────────
    /// S3 bucket for artifact and console payloads (otherwise stored on disk), and snapshot axes selecting `s3`.
    /// Required for `--heap-store s3` or `--fs-store s3`.
    #[arg(long, env = "MCP_V8_S3_BUCKET", help_heading = "Storage (S3)")]
    pub s3_bucket: Option<String>,

    /// Local filesystem cache directory for S3 write-through caching (only used
    /// with `--s3-bucket`).
    #[arg(
        long,
        env = "MCP_V8_CACHE_DIR",
        requires = "s3_bucket",
        help_heading = "Storage (S3)"
    )]
    pub cache_dir: Option<String>,

    /// Override the MCP server `instructions` (the "system prompt" the server
    /// reports to clients during `initialize`). The value is used verbatim as
    /// inline text, unless it begins with `@`, in which case the remainder is
    /// treated as a path to a file whose contents are used (`@-` is not special;
    /// use `@@` for a literal leading `@`).
    /// Examples: --instructions "Run JS for me"  --instructions @./prompt.txt
    #[arg(
        long,
        env = "MCP_V8_INSTRUCTIONS",
        value_name = "TEXT_OR_@FILE",
        help_heading = "Prompt"
    )]
    pub instructions: Option<String>,

    /// Externally reachable base URL of this server, e.g.
    /// `https://mcp.example.com`. Used to build the absolute upload URLs
    /// returned by the `get_artifact_upload_url` tool; without it the tool
    /// returns only a path for the client to resolve against the server's
    /// address.
    #[arg(
        long = "public-url",
        env = "MCP_V8_PUBLIC_URL",
        value_name = "URL",
        help_heading = "Core"
    )]
    pub public_url: Option<String>,

    /// Override the description advertised for the `run_js` tool in `tools/list`.
    /// The value is used verbatim as inline text, unless it begins with `@`, in
    /// which case the remainder is treated as a path to a file whose contents are
    /// used (use `@@` for a literal leading `@`).
    /// Examples: --run-js-description "Execute JS"  --run-js-description @./run_js.md
    #[arg(
        long = "run-js-description",
        env = "MCP_V8_RUN_JS_DESCRIPTION",
        value_name = "TEXT_OR_@FILE",
        help_heading = "Prompt"
    )]
    pub run_js_description: Option<String>,

    /// JavaScript/TypeScript that initializes the JS environment. Runs before
    /// an execution whenever the isolate lacks the init marker
    /// (`globalThis.__mcpV8InitDone`): on fresh isolates, and on restored
    /// heaps that never ran it (including heaps created before this flag was
    /// set). On success the marker is set and, in stateful mode, baked into
    /// the resulting heap, so each heap lineage runs the script once. In
    /// stateless mode every isolate is fresh, so the script runs before every
    /// execution. Runs as an ES module (imports and top-level `await` are
    /// allowed; expose values to subsequent code via `globalThis.x = ...`).
    /// The value is used verbatim as inline code, unless it begins with `@`,
    /// in which case the remainder is treated as a path to a file whose
    /// contents are used (use `@@` for a literal leading `@`).
    /// Examples: --init-script "globalThis.helper = () => 42"  --init-script @./init.js
    #[arg(
        long = "init-script",
        env = "MCP_V8_INIT_SCRIPT",
        value_name = "JS_OR_@FILE",
        help_heading = "Pre-run Scripts"
    )]
    pub init_script: Option<String>,

    /// JavaScript/TypeScript that runs before every execution, right before
    /// the submitted code — including on snapshot-restored isolates. Runs
    /// after the init script when both are configured. Same value syntax and
    /// ES-module semantics as --init-script.
    /// Examples: --pre-run-script "console.log('run')"  --pre-run-script @./pre.js
    #[arg(
        long = "pre-run-script",
        env = "MCP_V8_PRE_RUN_SCRIPT",
        value_name = "JS_OR_@FILE",
        help_heading = "Pre-run Scripts"
    )]
    pub pre_run_script: Option<String>,

    /// Port for the Raft cluster HTTP server. Enables cluster mode when set
    /// and requires a shared cluster credential.
    #[arg(
        long,
        env = "MCP_V8_CLUSTER_PORT",
        requires = "cluster_token",
        help_heading = "Cluster"
    )]
    pub cluster_port: Option<u16>,

    /// Shared bearer credential for Raft, membership, and replicated data
    /// requests. Every node in a cluster must use the same non-empty value.
    #[arg(
        long,
        env = "MCP_V8_CLUSTER_TOKEN",
        value_name = "TOKEN",
        hide_env_values = true,
        help_heading = "Cluster"
    )]
    pub cluster_token: Option<String>,

    /// IP address for the cluster listener. Defaults to IPv4 loopback; set an
    /// explicit private interface address when peers run on other hosts.
    #[arg(
        long,
        env = "MCP_V8_CLUSTER_BIND_HOST",
        default_value = "127.0.0.1",
        value_name = "IP",
        help_heading = "Cluster"
    )]
    pub cluster_bind_host: std::net::IpAddr,

    /// Run as a metadata-only cluster node: serve Raft replication of session
    /// metadata (session log, heap tags, fs labels) without guest execution.
    /// The service policy must authorize the node’s Raft HTTP server
    /// on --cluster-port, where it acts purely as a leader or replica for the
    /// replicated metadata store. Requires --cluster-port and conflicts with
    /// the MCP transports and all JS-execution configuration.
    #[arg(
        long = "metadata-only",
        env = "MCP_V8_METADATA_ONLY",
        default_value = "false",
        requires = "cluster_port",
        conflicts_with_all = [
            "http_port",
            "sse_port",
            "jwks_url",
            "jwks_issuer",
            "jwks_audience",
            "jwks_subject",
            "jwks_algorithm",
            "wasm_modules",
            "wasm_config",
            "mcp_servers",
            "mcp_config",
            "allow_run_js_file",
            "allow_external_modules",
            "instructions",
            "run_js_description",
            "init_script",
            "pre_run_script",
        ],
        help_heading = "Cluster"
    )]
    pub metadata_only: bool,

    /// Unique node identifier within the cluster
    #[arg(
        long,
        env = "MCP_V8_NODE_ID",
        default_value = "node1",
        help_heading = "Cluster"
    )]
    pub node_id: String,

    // Help is generated from `peers_grammar()` via `build_command` (the
    // structured-arg registry), so it cannot drift from the parser.
    #[arg(
        long,
        env = "MCP_V8_PEERS",
        value_delimiter = ',',
        help_heading = "Cluster"
    )]
    #[structured(grammar = crate::cli::peers_grammar)]
    pub peers: Vec<String>,

    /// Join an existing cluster by contacting this seed address (host:port).
    /// The node will register itself with the cluster leader via /raft/join.
    #[arg(long, env = "MCP_V8_JOIN", help_heading = "Cluster")]
    pub join: Option<String>,

    /// Join as a non-voting learner: the node replicates the log but is
    /// excluded from election and commit quorums and never starts elections.
    /// Use for ephemeral nodes whose churn must not affect availability.
    #[arg(long, env = "MCP_V8_JOIN_AS_LEARNER", help_heading = "Cluster")]
    pub join_as_learner: bool,

    /// Advertise address for this node (host:port). Used for peer discovery
    /// and write forwarding. Defaults to <node-id>:<cluster-port>.
    #[arg(long, env = "MCP_V8_ADVERTISE_ADDR", help_heading = "Cluster")]
    pub advertise_addr: Option<String>,

    /// Heartbeat interval in milliseconds
    #[arg(
        long,
        env = "MCP_V8_HEARTBEAT_INTERVAL",
        default_value = "100",
        help_heading = "Cluster"
    )]
    pub heartbeat_interval: u64,

    /// Minimum election timeout in milliseconds
    #[arg(
        long,
        env = "MCP_V8_ELECTION_TIMEOUT_MIN",
        default_value = "300",
        help_heading = "Cluster"
    )]
    pub election_timeout_min: u64,

    /// Maximum election timeout in milliseconds
    #[arg(
        long,
        env = "MCP_V8_ELECTION_TIMEOUT_MAX",
        default_value = "500",
        help_heading = "Cluster"
    )]
    pub election_timeout_max: u64,

    // Help is generated from `wasm_module_grammar()` via `build_command` (the
    // structured-arg registry), so it cannot drift from the parser.
    #[arg(
        long = "wasm-module",
        value_name = "NAME=PATH[:LIMIT]",
        help_heading = "WASM"
    )]
    #[structured(grammar = crate::cli::wasm_module_grammar)]
    pub wasm_modules: Vec<String>,

    /// JSON config mapping global names to .wasm file paths or objects
    /// (a path to a JSON file, or inline JSON — also settable as the `wasm`
    /// section of a --config file).
    /// String value: {"name": "/path/to/module.wasm"}
    /// Object value: {"name": {"path": "/path/to/module.wasm", "max_memory_bytes": 16777216, "description": "what the module does"}}
    /// The optional "description" sets the MCP stub tool's description.
    /// NOTE: incompatible with heap persistence (`--heap-store` other than none).
    #[arg(
        long = "wasm-config",
        env = "MCP_V8_WASM_CONFIG",
        value_name = "PATH_OR_JSON",
        help_heading = "WASM"
    )]
    pub wasm_config: Option<String>,

    /// Serve host or snapshot skill bundles. Accepts a JSON file path or inline
    /// JSON, also settable as the skills section of --config. Edits default off.
    #[arg(long, env = "MCP_V8_SKILLS_CONFIG", value_name = "PATH_OR_JSON", help_heading = "Skills")]
    pub skills_config: Option<String>,

    /// Default max native memory for WASM modules without a per-module limit.
    /// Supports suffixes: k/K (KiB), m/M (MiB), g/G (GiB), or raw bytes.
    /// This is separate from --heap-memory-max (JS heap); WASM linear memory
    /// is allocated as native memory outside the V8 heap.
    #[arg(
        long = "wasm-default-max-memory",
        env = "MCP_V8_WASM_DEFAULT_MAX_MEMORY",
        default_value = "16m",
        help_heading = "WASM"
    )]
    pub wasm_default_max_memory: String,

    /// Expose pre-loaded WASM modules on the MCPJS server itself as
    /// `<prefix>wasm__<name>` stubs. When `true` (the default whenever at
    /// least one WASM module is loaded), an external client of MCPJS can
    /// discover the module via tools/list and tool search; calling a stub
    /// returns instructional text telling the caller to use the module from
    /// JavaScript via run_js (the module is available as the `__wasm_<name>`
    /// global). Pass `--wasm-stubs false` to disable.
    #[arg(
        long = "wasm-stubs",
        env = "MCP_V8_WASM_STUBS",
        default_value = "true",
        num_args = 1,
        help_heading = "WASM"
    )]
    pub wasm_stubs: bool,

    /// Prefix applied to WASM stub tool names. Defaults to `runjs__` so it is
    /// obvious to a calling agent that these modules execute through the JS
    /// runtime rather than dispatching directly. Has no effect when
    /// --wasm-stubs is false.
    #[arg(
        long = "wasm-stub-prefix",
        env = "MCP_V8_WASM_STUB_PREFIX",
        default_value = DEFAULT_WASM_STUB_PREFIX,
        help_heading = "WASM"
    )]
    pub wasm_stub_prefix: String,

    // Help is generated from `wasm_stub_description_grammar()` via `build_command`
    // (the structured-arg registry), so it cannot drift from the parser.
    #[arg(
        long = "wasm-stub-description",
        value_name = "NAME=TEXT",
        help_heading = "WASM"
    )]
    #[structured(grammar = crate::cli::wasm_stub_description_grammar)]
    pub wasm_stub_descriptions: Vec<String>,

    // Help is generated from `fetch_header_grammar()` via `build_command` (the
    // structured-arg registry), with the key list coming straight from
    // `FetchHeaderKey`, so it cannot drift from the parser.
    #[arg(long = "fetch-header", value_name = "RULE", help_heading = "Fetch")]
    #[structured(grammar = crate::cli::fetch_header_grammar)]
    pub fetch_headers: Vec<String>,

    /// JSON array of header injection rules (a path to a JSON file, or inline
    /// JSON — also settable as the `fetch_headers` section of a --config file).
    /// Each rule sets "host", optional "scheme" (default "https"), optional
    /// "port" (default for the scheme), optional "methods", and exactly one of
    /// "headers" or "auth". A "headers" rule may also set "override" (bool,
    /// default true): true overwrites a same-named header the sandbox already
    /// set, false only fills it when absent.
    /// Static: [{"scheme": "https", "host": "api.github.com", "port": 443, "methods": ["GET","POST"], "headers": {"Authorization": "Bearer ..."}, "override": true}]
    /// OAuth: [{"scheme": "https", "host": "api.example.com", "port": 443, "auth": {"type": "oauth_client_credentials", "header": "Authorization", "token_url": "https://issuer.example.com/token", "client_id": "abc", "client_secret": "xyz", "scope": "read:all", "refresh_buffer_secs": 30}}]
    #[arg(
        long = "fetch-header-config",
        env = "MCP_V8_FETCH_HEADER_CONFIG",
        value_name = "PATH_OR_JSON",
        help_heading = "Fetch"
    )]
    pub fetch_header_config: Option<String>,

    /// Allow external module imports (npm:, jsr:, and URL imports).
    /// Enabling imports requires a modules policy or pre-hook at startup.
    #[arg(
        long = "allow-external-modules",
        env = "MCP_V8_ALLOW_EXTERNAL_MODULES",
        default_value = "false",
        help_heading = "Module Import"
    )]
    pub allow_external_modules: bool,

    /// The legacy flag requires a run_js_file policy. It never overrides the decision.
    #[arg(
        long = "allow-run-js-file",
        env = "MCP_V8_ALLOW_RUN_JS_FILE",
        default_value = "false",
        help_heading = "Run JS File"
    )]
    pub allow_run_js_file: bool,

    /// JSON policy and hook configuration (inline JSON or path to a JSON
    /// file). Enables per-operation gating (fetch, modules, filesystem, …)
    /// via local Rego files and/or remote OPA servers, plus composable
    /// pre/post hooks that can deny or mutate operation inputs and outputs.
    /// Policies run as the final pre hook, so they always evaluate the
    /// effective (post-mutation) input.
    ///
    /// Example: --policies-json '{"fetch":{"policies":[{"url":"file:///path/to/fetch.rego"}]}}'
    ///
    /// Schema per operation: { "mode": "all"|"any", "policies": [{"url": "...", "policy_path": "...", "rule": "..."}], "pre": [{"url": "...", ...}], "post": [{"url": "...", ...}] }.
    /// Hook sources: file://*.cedar (Cedar authorization gate), file://*.rego (Rego rule; "rule" names it), file://*.js (JavaScript in its own V8 isolate — "rule" names the function, default pre/post; "timeout_ms" bounds a call, default 5000; hooks may be async; "capabilities": ["fs","fetch"] requires separate local hook_filesystem or hook_fetch policies), or http(s):// (OPA-style REST).
    /// A hook evaluates to a bool, or to {"allow": bool, "reason": "...", "input"|"output": {...}} to deny or rewrite; undefined and bare true abstain. Each attempt requires explicit approval via {"allow":true} or a policy.
    /// Input mutation applies to fetch, filesystem, subprocess, mcp_tools, and run_js_file; see the hook reference for post results.
    /// Every operation also accepts "stack": an ordered layered form replacing pre/post — hook sources plus the built-ins "@inject" (fetch only), "@policy", and "@execute" (required, last). Injection and policy are final gates, in that order; configured layers may not follow them. JS stack sources export handle(input, next). fetch/subprocess/guest mcp_tools run full mode (short-circuit, retry, response transforms); the other operations run gate mode (next resolves to null, layers gate/rewrite/observe, synthetic outputs fail closed).
    /// The last stack entry may instead be {"execute": {"url": "file://*.js", ...}} — a virtual executor replacing "@execute": the file is called as handle(input) with no next and must return the operation's output document (full-mode operations only; mocked/recorded backends).
    #[arg(
        long = "policies-json",
        env = "MCP_V8_POLICIES_JSON",
        value_name = "JSON_OR_PATH",
        help_heading = "Policy"
    )]
    pub policies_json: Option<String>,

    // Help is generated from `mcp_server_grammar()` via `build_command` (the
    // structured-arg registry), so it cannot drift from the parser.
    #[arg(
        long = "mcp-server",
        value_name = "NAME=TRANSPORT:...",
        help_heading = "MCP Server Module"
    )]
    #[structured(grammar = crate::cli::mcp_server_grammar)]
    pub mcp_servers: Vec<String>,

    /// JSON config for MCP server modules (a path to a JSON file, or inline
    /// JSON — also settable as the `mcp_servers` section of a --config file).
    /// Format: [{"name": "srv", "transport": "stdio", "command": "cmd", "args": ["a"]},
    ///          {"name": "srv2", "transport": "sse", "url": "http://..."},
    ///          {"name": "srv3", "transport": "http", "url": "https://...",
    ///           "auth": {"type": "oauth_browser", "scope": ["read"],
    ///                    "client_id": "...", "client_secret": "...",
    ///                    "authorization_server": "https://issuer.example.com",
    ///                    "redirect_port": 48123, "token_cache": "/path/to/cache.json"}}]
    /// `oauth_browser` is supported for HTTP only through `--mcp-config` and
    /// structured JSON/TOML `mcp_servers` configuration; compact `--mcp-server`
    /// syntax does not support it.
    /// A static client_secret requires authorization_server; discovery must
    /// return that issuer and a same-origin token endpoint.
    /// Protected-resource and discovered OAuth endpoints require HTTPS unless
    /// loopback. It prints an authorization URL only when no cached credential
    /// can provide a token; cached refresh tokens renew access on connection or
    /// reconnect without opening a browser. The callback binds to localhost on
    /// redirect_port (or an available port). See the README for headless
    /// authorization and cache-file security.
    /// For an HTTP source with a static token, set
    /// `"auth": {"type": "bearer", "bearer_env": "WEECHAT_MCP_TOKEN"}`.
    /// Set the named variable to the raw token in the server environment.
    /// This requires HTTPS or loopback HTTP and service permission to read
    /// and attach the credential.
    /// Compact and structured sources use the same `policies.mcp_proxy`
    /// hooks. Every operation needs explicit approval. A pre hook returning
    /// `{allow: true}` approves all eligible proxy requests. Return
    /// `{allow: false}` to veto, or check `input.server`, `input.surface`
    /// and `input.method` to narrow access. With no proxy hook or policy,
    /// only the existing upstream tool and stub configuration applies.
    /// Use a lowercase alias. The host service must approve each attempt.
    /// Direct tools require `policies.mcp_tools`, Apps require `trusted = true`
    /// and webhooks need explicit callback configuration. The separate
    /// `compatibility` array accepts `roots`, `sampling` and `logging`.
    #[arg(
        long = "mcp-config",
        env = "MCP_V8_MCP_CONFIG",
        value_name = "PATH_OR_JSON",
        help_heading = "MCP Server Module"
    )]
    pub mcp_config: Option<String>,

    /// Maximum bytes per upstream browser OAuth response during discovery,
    /// dynamic registration, authorization code exchange and token refresh.
    /// Accepts 1 to 16777216 bytes (16 MiB). The default is 1 MiB.
    #[arg(
        long,
        env = "MCP_V8_OAUTH_MAX_RESPONSE_BYTES",
        default_value_t = crate::engine::mcp_oauth::DEFAULT_OAUTH_MAX_RESPONSE_BYTES,
        value_parser = parse_oauth_max_response_bytes,
        value_name = "BYTES",
        help_heading = "MCP Server Module"
    )]
    pub oauth_max_response_bytes: usize,

    /// Expose upstream MCP server tools on the MCPJS server itself as
    /// `<prefix><server>__<tool>` stubs. When `true` (the default whenever
    /// at least one --mcp-server is configured), an external client of
    /// MCPJS can discover those tools via tools/list and tool search;
    /// calling a stub returns instructional text telling the caller to
    /// invoke the tool from JavaScript via run_js + mcp.callTool(...).
    /// Pass `--mcp-stubs false` to disable.
    #[arg(
        long = "mcp-stubs",
        env = "MCP_V8_MCP_STUBS",
        default_value = "true",
        num_args = 1,
        help_heading = "MCP Server Module"
    )]
    pub mcp_stubs: bool,

    /// Prefix applied to stub tool names. Defaults to `runjs__` so it is
    /// obvious to a calling agent that these tools execute through the JS
    /// runtime rather than dispatching directly. Has no effect when
    /// --mcp-stubs is false.
    #[arg(
        long = "mcp-stub-prefix",
        env = "MCP_V8_MCP_STUB_PREFIX",
        default_value = DEFAULT_MCP_STUB_PREFIX,
        help_heading = "MCP Server Module"
    )]
    pub mcp_stub_prefix: String,
}

impl Cli {
    /// True when heap persistence is configured (`--heap-store` != none).
    pub fn heap_enabled(&self) -> bool {
        self.heap_store != StoreKind::None
    }

    /// True when filesystem persistence is configured (`--fs-store` != none).
    pub fn fs_enabled(&self) -> bool {
        self.fs_store != StoreKind::None
    }
}

/// Declares the `--fetch-header` key vocabulary — and each key's help blurb — in
/// exactly one place.
///
/// Adding, renaming, or removing a key is a single edit to the
/// `fetch_header_keys!` invocation below. Everything downstream is generated
/// from it: the enum, the variant<->string mapping (`as_str`), the accepted-key
/// list (`ALL`), the "expected keys" error text (`expected`), and — via
/// [`fetch_header_long_help`] — the flag's `--help` text. So nothing can drift
/// (O(1) maintenance), and the help can never omit a key: there is no separate
/// list to keep in sync and therefore no runtime test to forget. The parser's
/// dispatch `match` (in main.rs) is exhaustive, so a newly added key is a
/// *compile error* until it is handled there too.
macro_rules! fetch_header_keys {
    ( $( $variant:ident = $name:literal : $desc:literal ),+ $(,)? ) => {
        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        pub enum FetchHeaderKey {
            $( $variant, )+
        }

        impl FetchHeaderKey {
            /// Every accepted key, generated from the declaration.
            pub const ALL: &'static [FetchHeaderKey] = &[ $( FetchHeaderKey::$variant ),+ ];

            pub fn as_str(self) -> &'static str {
                match self {
                    $( FetchHeaderKey::$variant => $name, )+
                }
            }

            /// One-line help blurb for the key, rendered into `--help`.
            fn description(self) -> &'static str {
                match self {
                    $( FetchHeaderKey::$variant => $desc, )+
                }
            }

            pub fn from_key(key: &str) -> Option<FetchHeaderKey> {
                FetchHeaderKey::ALL
                    .iter()
                    .copied()
                    .find(|candidate| candidate.as_str() == key)
            }

            /// Comma-separated list of accepted keys, for the "unknown key" error.
            pub fn expected() -> String {
                FetchHeaderKey::ALL
                    .iter()
                    .map(|key| key.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        }
    };
}

fetch_header_keys! {
    Host = "host": "host pattern the request URL must match (required)",
    Scheme = "scheme": "URL scheme to match; defaults to https (optional)",
    Port = "port": "effective destination port; defaults to the scheme's standard port (optional)",
    Methods = "methods": "semicolon-separated HTTP methods to match, e.g. GET;POST (optional)",
    Header = "header": "name of the header to inject (required)",
    Value = "value": "static header value (static form)",
    Override = "override": "static form: true (default) overwrites a same-named header the sandbox already set; false only fills when absent",
    TokenUrl = "token_url": "OAuth token endpoint URL (OAuth form)",
    ClientId = "client_id": "OAuth client id (OAuth form)",
    ClientSecret = "client_secret": "OAuth client secret (OAuth form)",
    Scope = "scope": "OAuth scope (OAuth form, optional)",
    RefreshBufferSecs = "refresh_buffer_secs": "seconds before expiry to refresh the token, default 30 (OAuth form, optional)",
}

/// A documented grammar for a structured CLI flag value, rendered uniformly into
/// `--help`. Declaring the grammar once (and registering it in
/// [`structured_args`]) means a flag's mini-language is *generated*, never
/// hand-written prose that can drift from the parser.
pub struct Grammar {
    /// One-line summary; also the short (`-h`) help.
    summary: &'static str,
    /// Heading for the labelled parts (e.g. "Accepted keys", "Transports").
    parts_label: &'static str,
    /// `(label, description)` rows — the keys, transports, or format forms.
    parts: Vec<(&'static str, &'static str)>,
    /// Illustrative example values.
    examples: &'static [&'static str],
}

impl Grammar {
    fn render(&self) -> String {
        let mut out = self.summary.to_string();
        if !self.parts.is_empty() {
            out.push('\n');
            out.push_str(self.parts_label);
            out.push(':');
            for (label, desc) in &self.parts {
                out.push_str(&format!("\n  {label} — {desc}"));
            }
        }
        if !self.examples.is_empty() {
            out.push_str("\nExamples:");
            for example in self.examples {
                out.push_str(&format!("\n  {example}"));
            }
        }
        out
    }
}

fn fetch_header_grammar() -> Grammar {
    Grammar {
        summary: "Inject a header into fetch requests that match origin/method rules. Each \
                  rule is a comma-separated list of key=value pairs and must use either the \
                  static value form or the OAuth client-credentials form (mutually \
                  exclusive). Can be specified multiple times.",
        parts_label: "Accepted keys",
        // Generated from the parser's own key table, so the documented keys are
        // exactly the keys the parser accepts.
        parts: FetchHeaderKey::ALL
            .iter()
            .map(|key| (key.as_str(), key.description()))
            .collect(),
        examples: &[],
    }
}

fn mcp_server_grammar() -> Grammar {
    Grammar {
        summary: "Connect to an external MCP server as a module; JS can call its tools via \
                  the `mcp` global (mcp.callTool, mcp.listTools, mcp.servers). Can be \
                  specified multiple times.",
        parts_label: "Transports",
        parts: vec![
            (
                "name=stdio:command:arg1:arg2",
                "spawn a stdio MCP server process",
            ),
            ("name=sse:url", "connect to an SSE MCP server endpoint"),
            (
                "name=http:url",
                "connect to a Streamable HTTP MCP server endpoint",
            ),
        ],
        examples: &[
            "weather=stdio:python:server.py",
            "remote=sse:http://localhost:9000/sse",
            "remote=http:https://example.com/mcp",
        ],
    }
}

fn wasm_module_grammar() -> Grammar {
    Grammar {
        summary: "Pre-load a WASM module as a global named <name>; its exports become that \
                  global. An optional :max_memory suffix caps the module's native memory \
                  (linear memory + tables) with suffixes raw bytes, k/K (KiB), m/M (MiB), \
                  g/G (GiB). Can be specified multiple times. Incompatible with heap \
                  persistence (--heap-store other than none).",
        parts_label: "Format",
        parts: vec![(
            "name=/path/to/module.wasm[:max_memory]",
            "load <name> from a .wasm file, optionally capping its native memory",
        )],
        examples: &[
            "math=/path.wasm",
            "math=/path.wasm:16m",
            "math=/path.wasm:1048576",
        ],
    }
}

fn wasm_stub_description_grammar() -> Grammar {
    Grammar {
        summary: "Set the MCP stub tool description for a loaded WASM module; the text is \
                  shown to downstream agents alongside the auto-generated usage hint. \
                  Overrides a `description` set inline via --wasm-config. The named module \
                  must be loaded with --wasm-module or --wasm-config. Can be specified \
                  multiple times.",
        parts_label: "Format",
        parts: vec![(
            "name=description text",
            "set <name>'s stub tool description",
        )],
        examples: &["math=Adds two numbers and returns the sum"],
    }
}

fn peers_grammar() -> Grammar {
    Grammar {
        summary: "Comma-separated list of seed peer addresses. Peers can also join \
                  dynamically via POST /raft/join.",
        parts_label: "Forms",
        parts: vec![
            ("id@host:port", "peer address with an explicit node id"),
            ("host:port", "peer address only (node id learned on join)"),
        ],
        examples: &["node2@10.0.0.2:4000", "10.0.0.3:4000"],
    }
}

// `Cli::structured_args()` and `Cli::structured_arg_ids()` are generated by
// `#[derive(StructuredArgs)]` on `Cli` (below) from the `#[structured(grammar
// = ...)]` field attributes — so there is no hand-maintained registry list to
// keep in sync with the fields.

/// Canonical `clap::Command` for the binary: the derived command with every
/// structured flag's short and long help generated from its [`Grammar`]. The
/// server binary ([`parse`]) and `generate-cli-markdown` both build through here,
/// so the live `--help` and the generated CLI reference stay identical and
/// table-driven — there is no per-flag code in this function.
pub fn build_command() -> clap::Command {
    let mut command = Cli::command();
    for (arg_id, grammar) in Cli::structured_args() {
        let summary = grammar.summary;
        let long_help = grammar.render();
        command = command.mut_arg(arg_id, move |arg| arg.help(summary).long_help(long_help));
    }
    command
}

/// Parse CLI arguments through [`build_command`]. Mirrors `Cli::parse`, but
/// with the generated `--fetch-header` help wired in and any `--config` /
/// `MCP_V8_CONFIG` file folded in as per-arg defaults (so the precedence is
/// CLI flag > env var > config file > built-in default).
pub fn parse() -> Cli {
    let command = crate::config::apply_config_file(build_command());
    let mut matches = command.get_matches();
    let mut cli = Cli::from_arg_matches_mut(&mut matches).unwrap_or_else(|err| err.exit());
    if let Err(message) = apply_port_env(&mut cli, std::env::var("PORT").ok().as_deref()) {
        build_command()
            .error(clap::error::ErrorKind::InvalidValue, message)
            .exit();
    }
    cli
}

/// Resolve the effective `Host` allowlist for the HTTP and SSE transports.
///
/// rmcp defaults this to loopback-only as DNS-rebinding protection. The attack
/// is not a page fetching `http://localhost:<port>` directly — that request
/// carries `Host: localhost`, which the allowlist permits. It is a page served
/// from `evil.example`, whose DNS the attacker re-points at a loopback address
/// after the page loads: the browser still treats it as same-origin, so it
/// sends the request to 127.0.0.1 carrying `Host: evil.example`, and the
/// allowlist rejects it because that name is not loopback. Against a server
/// exposing `run_js`, letting that through is arbitrary code execution.
///
/// The exposure therefore tracks whether a browser on the machine can reach the
/// port, not which address was bound — `0.0.0.0`, the default, answers on
/// 127.0.0.1 exactly as an explicit loopback bind does. So the bind address is
/// deliberately not consulted here and the default stays loopback-only for
/// every bind.
///
/// Serving clients over a network is an explicit choice instead:
/// `--allowed-hosts` names the hostnames to accept, and `*` turns the check
/// off. The Docker image sets `MCP_V8_ALLOWED_HOSTS=*`, since publishing a
/// container that listens on a port is already that choice.
///
/// An empty return means "allow any host" — that is rmcp's own encoding for a
/// disabled check, not an accidental empty list.
pub fn resolve_allowed_hosts(configured: &[String]) -> Vec<String> {
    const LOOPBACK_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "::1"];

    let configured = normalize_allowlist(configured);
    if configured.iter().any(|host| host == "*") {
        return Vec::new();
    }
    if !configured.is_empty() {
        return configured;
    }
    LOOPBACK_HOSTS
        .iter()
        .map(|host| (*host).to_string())
        .collect()
}

/// Trim each allowlist entry and drop the empty ones.
///
/// A list holding nothing but empty entries — `--allowed-hosts ,` or an
/// `MCP_V8_ALLOWED_HOSTS=` that survived shell expansion — is otherwise a
/// silent deny-all: it is non-empty, so validation stays on, but no entry
/// parses, so every request is rejected, including from loopback. Collapsing it
/// to an empty list makes the caller fall back to its default instead, which is
/// what someone who passed no real hostnames meant.
///
/// Entries are also trimmed so a spaced list (`--allowed-hosts a.example, \
/// b.example`) does not depend on the downstream parser normalizing for us.
pub fn normalize_allowlist(entries: &[String]) -> Vec<String> {
    entries
        .iter()
        .map(|entry| entry.trim())
        .filter(|entry| !entry.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod allowed_hosts_tests {
    use super::*;

    fn resolve(configured: &[&str]) -> Vec<String> {
        let configured: Vec<String> = configured.iter().map(|s| (*s).to_string()).collect();
        resolve_allowed_hosts(&configured)
    }

    const LOOPBACK: [&str; 3] = ["localhost", "127.0.0.1", "::1"];

    #[test]
    fn the_default_is_loopback_only_regardless_of_bind_address() {
        // A 0.0.0.0 bind still answers on 127.0.0.1, so a browser on the same
        // machine can reach it and DNS rebinding applies exactly as it does to
        // an explicit loopback bind. The bind address must not weaken this.
        assert_eq!(resolve(&[]), LOOPBACK);
    }

    #[test]
    fn explicit_hosts_replace_the_default() {
        assert_eq!(resolve(&["example.com"]), vec!["example.com"]);
        assert_eq!(
            resolve(&["example.com:8443", "mcp.internal"]),
            vec!["example.com:8443", "mcp.internal"]
        );
    }

    #[test]
    fn star_disables_the_check() {
        assert!(resolve(&["*"]).is_empty());
        assert!(
            resolve(&["example.com", "*"]).is_empty(),
            "an explicit * anywhere in the list opts out"
        );
    }

    #[test]
    fn entries_are_trimmed() {
        assert_eq!(
            resolve(&["a.example.com", " b.example.com", "c.example.com\t"]),
            vec!["a.example.com", "b.example.com", "c.example.com"]
        );
        assert!(resolve(&[" * "]).is_empty(), "a padded * still opts out");
    }

    #[test]
    fn an_all_empty_list_falls_back_instead_of_denying_everything() {
        // `--allowed-hosts ,` reaches rmcp as a non-empty list that parses to
        // no entries, which rejects every request including from loopback.
        for configured in [vec![""], vec!["", ""], vec!["   "]] {
            assert_eq!(
                resolve(&configured),
                LOOPBACK,
                "{configured:?} must fall back to the default, not deny everything"
            );
        }
    }

    #[test]
    fn normalize_allowlist_trims_and_drops_empties() {
        let entries: Vec<String> = ["", " https://app.example.com ", "  ", "null"]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        assert_eq!(
            normalize_allowlist(&entries),
            vec!["https://app.example.com", "null"]
        );
    }
}

/// Fold the PaaS-conventional `PORT` environment variable into `--http-port`.
///
/// Hosted platforms (Railway, Render, Heroku, Fly, Cloud Run, …) tell a service
/// which port to listen on through a generic `PORT` variable rather than a
/// project-specific one, and route their health checks to it. Honouring it lets
/// the published image deploy on those platforms unmodified.
///
/// It is strictly a fallback, sitting below every other way to choose a port:
/// an explicit `--http-port`/`--sse-port` — whether from the command line, from
/// `MCP_V8_HTTP_PORT`/`MCP_V8_SSE_PORT`, or from a `--config` file (which clap
/// resolves as a per-arg default before this runs) — always wins. Because
/// `PORT` selects a *transport* and not just a number, `--metadata-only` nodes,
/// which reject both HTTP transports, ignore it rather than failing at startup.
///
/// An empty or all-whitespace value counts as unset, so `-e PORT=` opts back
/// out and returns the process to the stdio transport.
fn apply_port_env(cli: &mut Cli, port: Option<&str>) -> Result<(), String> {
    if cli.http_port.is_some() || cli.sse_port.is_some() || cli.metadata_only {
        return Ok(());
    }
    let Some(raw) = port.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(());
    };
    let parsed: u16 = raw.parse().map_err(|_| {
        format!("invalid PORT '{raw}': expected a TCP port number between 0 and 65535")
    })?;
    cli.http_port = Some(parsed);
    Ok(())
}

#[cfg(test)]
mod port_env_tests {
    use super::*;

    fn parse_argv(argv: &[&str]) -> Cli {
        let mut matches = build_command()
            .try_get_matches_from(std::iter::once("server").chain(argv.iter().copied()))
            .expect("argv must parse");
        Cli::from_arg_matches_mut(&mut matches).expect("argv must map onto Cli")
    }

    #[test]
    fn port_env_selects_streamable_http() {
        let mut cli = parse_argv(&[]);
        apply_port_env(&mut cli, Some("3000")).expect("valid PORT");
        assert_eq!(cli.http_port, Some(3000));
        assert_eq!(
            cli.sse_port, None,
            "PORT must not touch the legacy transport"
        );
    }

    #[test]
    fn explicit_http_port_beats_port_env() {
        let mut cli = parse_argv(&["--http-port", "9000"]);
        apply_port_env(&mut cli, Some("3000")).expect("valid PORT");
        assert_eq!(cli.http_port, Some(9000));
    }

    #[test]
    fn explicit_sse_port_beats_port_env() {
        let mut cli = parse_argv(&["--sse-port", "8081"]);
        apply_port_env(&mut cli, Some("3000")).expect("valid PORT");
        assert_eq!(cli.sse_port, Some(8081));
        assert_eq!(
            cli.http_port, None,
            "PORT must not re-add a conflicting transport"
        );
    }

    #[test]
    fn metadata_only_ignores_port_env() {
        let mut cli = parse_argv(&[
            "--metadata-only",
            "--cluster-port",
            "4000",
            "--cluster-token",
            "test-only",
        ]);
        apply_port_env(&mut cli, Some("3000")).expect("valid PORT");
        assert_eq!(
            cli.http_port, None,
            "a metadata-only node serves no MCP transport"
        );
    }

    #[test]
    fn unset_or_empty_port_env_leaves_stdio() {
        for value in [None, Some(""), Some("   ")] {
            let mut cli = parse_argv(&[]);
            apply_port_env(&mut cli, value).expect("empty PORT is not an error");
            assert_eq!(
                cli.http_port, None,
                "PORT={value:?} must leave stdio selected"
            );
        }
    }

    #[test]
    fn malformed_port_env_is_an_error() {
        for value in ["http", "8080x", "-1", "65536", "3000.0"] {
            let mut cli = parse_argv(&[]);
            let err = apply_port_env(&mut cli, Some(value)).expect_err("PORT must be a u16");
            assert!(
                err.contains(value),
                "error must quote the offending value: {err}"
            );
        }
    }

    #[test]
    fn surrounding_whitespace_is_tolerated() {
        let mut cli = parse_argv(&[]);
        apply_port_env(&mut cli, Some(" 3000\n")).expect("valid PORT");
        assert_eq!(cli.http_port, Some(3000));
    }
}

#[cfg(test)]
mod dynamodb_cli_tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn sqlite_is_explicit_and_conflicts_with_other_metadata_modes() {
        let cli = Cli::try_parse_from(["server", "--sqlite-path", "metadata.sqlite"]).unwrap();
        assert_eq!(cli.sqlite_path.as_deref(), Some("metadata.sqlite"));
        assert!(Cli::try_parse_from(["server", "--sqlite-path", "db", "--dynamodb-table", "table"]).is_err());
        assert!(Cli::try_parse_from(["server", "--sqlite-path", "db", "--cluster-port", "4000"]).is_err());
        assert!(Cli::try_parse_from(["server"]).unwrap().sqlite_path.is_none());
    }

    #[test]
    fn dynamodb_is_explicit_and_conflicts_with_raft() {
        let cli = Cli::try_parse_from(["server", "--dynamodb-table", "metadata", "--dynamodb-namespace", "pi"]).unwrap();
        assert_eq!(cli.dynamodb_table.as_deref(), Some("metadata"));
        assert_eq!(cli.dynamodb_namespace, "pi");
        assert!(Cli::try_parse_from(["server", "--dynamodb-table", "metadata", "--cluster-port", "4000"]).is_err());
    }
}

#[cfg(test)]
mod jwks_cli_tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn insecure_loopback_jwks_requires_an_endpoint() {
        assert!(Cli::try_parse_from(["server", "--allow-insecure-loopback-jwks"]).is_err());
        let cli = Cli::try_parse_from([
            "server",
            "--jwks-url",
            "http://127.0.0.1:8080/jwks.json",
            "--allow-insecure-loopback-jwks",
            "--jwks-issuer", "https://idp.example/",
            "--jwks-audience", "mcp-v8",
            "--jwks-subject", "service-account-mcp-v8",
            "--jwks-algorithm", "RS256",
        ])
        .unwrap();
        assert!(cli.allow_insecure_loopback_jwks);
    }

    #[test]
    fn jwks_auth_requires_recipient_binding_and_algorithm() {
        assert!(
            Cli::try_parse_from(["server", "--jwks-url", "https://idp.example/jwks"]).is_err()
        );
        assert!(
            Cli::try_parse_from([
                "server",
                "--jwks-url",
                "https://idp.example/jwks",
                "--jwks-issuer",
                "https://idp.example/",
                "--jwks-audience",
                "mcp-v8",
                "--jwks-algorithm",
                "RS256",
            ])
            .is_err()
        );
        let cli = Cli::try_parse_from([
            "server",
            "--jwks-url",
            "https://idp.example/jwks",
            "--jwks-issuer",
            "https://idp.example/",
            "--jwks-audience",
            "mcp-v8",
            "--jwks-subject",
            "service-account-mcp-v8",
            "--jwks-algorithm",
            "RS256",
        ])
        .expect("complete JWKS trust-domain configuration must parse");
        assert_eq!(cli.jwks_issuer.as_deref(), Some("https://idp.example/"));
        assert_eq!(cli.jwks_audience.as_deref(), Some("mcp-v8"));
        assert_eq!(
            cli.jwks_subject.as_deref(),
            Some("service-account-mcp-v8")
        );
        assert_eq!(
            cli.jwks_algorithm,
            Some(crate::session::JwtAlgorithm::Rs256)
        );
    }
}
