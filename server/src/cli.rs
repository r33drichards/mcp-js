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

#[derive(Clone, Parser, StructuredArgs, Debug)]
#[command(author, version, about, long_about = None)]
pub struct Cli {
    #[arg(
        long,
        env = "MCP_V8_CONFIG",
        value_name = "PATH",
        help_heading = "Core"
    )]
    pub config: Option<String>,

    #[arg(long, help_heading = "Core")]
    pub print_openapi: bool,

    #[arg(
        long,
        env = "JWKS_URL",
        requires_all = ["jwks_issuer", "jwks_audience", "jwks_subject", "jwks_algorithm"],
        help_heading = "Core"
    )]
    pub jwks_url: Option<String>,

    #[arg(
        long,
        env = "MCP_V8_ALLOW_INSECURE_LOOPBACK_JWKS",
        default_value = "false",
        requires = "jwks_url",
        help_heading = "Core"
    )]
    pub allow_insecure_loopback_jwks: bool,

    #[arg(
        long,
        env = "JWKS_ISSUER",
        requires = "jwks_url",
        help_heading = "Core"
    )]
    pub jwks_issuer: Option<String>,

    #[arg(
        long,
        env = "JWKS_AUDIENCE",
        requires = "jwks_url",
        help_heading = "Core"
    )]
    pub jwks_audience: Option<String>,

    #[arg(
        long,
        env = "JWKS_SUBJECT",
        requires = "jwks_url",
        help_heading = "Core"
    )]
    pub jwks_subject: Option<String>,

    #[arg(
        long,
        env = "JWKS_ALGORITHM",
        requires = "jwks_url",
        help_heading = "Core"
    )]
    pub jwks_algorithm: Option<crate::session::JwtAlgorithm>,

    #[arg(long = "session-id", env = "MCP_V8_SESSION_ID", help_heading = "Core")]
    pub session_id: Option<String>,

    #[arg(
        long = "session-fork-from",
        env = "MCP_V8_SESSION_FORK_FROM",
        help_heading = "Core"
    )]
    pub session_fork_from: Option<String>,

    #[arg(
        long,
        env = "MCP_V8_HTTP_PORT",
        conflicts_with = "sse_port",
        help_heading = "Core"
    )]
    pub http_port: Option<u16>,

    #[arg(
        long,
        env = "MCP_V8_SSE_PORT",
        conflicts_with = "http_port",
        help_heading = "Core"
    )]
    pub sse_port: Option<u16>,

    #[arg(
        long,
        env = "MCP_V8_BIND_HOST",
        default_value = "0.0.0.0",
        help_heading = "Core"
    )]
    pub bind_host: String,

    #[arg(
        long,
        env = "MCP_V8_ALLOWED_HOSTS",
        value_delimiter = ',',
        value_name = "HOST",
        help_heading = "Core"
    )]
    pub allowed_hosts: Vec<String>,

    #[arg(
        long,
        env = "MCP_V8_ALLOWED_ORIGINS",
        value_delimiter = ',',
        value_name = "ORIGIN",
        help_heading = "Core"
    )]
    pub allowed_origins: Vec<String>,

    #[arg(
        long,
        env = "MCP_V8_HEAP_MEMORY_MAX",
        default_value = "8",
        value_parser = clap::value_parser!(u64).range(1..),
        help_heading = "Core"
    )]
    pub heap_memory_max: u64,

    #[arg(
        long,
        env = "MCP_V8_EXECUTION_TIMEOUT",
        default_value_t = DEFAULT_EXECUTION_TIMEOUT_SECS,
        value_parser = clap::value_parser!(u64).range(1..=300),
        help_heading = "Core"
    )]
    pub execution_timeout: u64,

    #[arg(long, env = "MCP_V8_MAX_CONCURRENT_EXECUTIONS", default_value_t = default_max_concurrent(), help_heading = "Core")]
    pub max_concurrent_executions: usize,

    #[arg(
        long,
        env = "MCP_V8_SESSION_DB_PATH",
        default_value = "/tmp/mcp-v8-sessions",
        help_heading = "Core"
    )]
    pub session_db_path: String,

    #[arg(long, env = "MCP_V8_DYNAMODB_TABLE", conflicts_with = "cluster_port", help_heading = "Core")]
    pub dynamodb_table: Option<String>,

    #[arg(long, env = "MCP_V8_SQLITE_PATH", conflicts_with_all = ["dynamodb_table", "cluster_port"], help_heading = "Core")]
    pub sqlite_path: Option<String>,

    #[arg(long, env = "MCP_V8_DYNAMODB_NAMESPACE", default_value = "mcp-v8", help_heading = "Core")]
    pub dynamodb_namespace: String,


    #[arg(long, env = "MCP_V8_HEAP_STORE", value_enum, default_value_t = StoreKind::None, help_heading = "Heap")]
    pub heap_store: StoreKind,

    #[arg(
        long,
        env = "MCP_V8_HEAP_DIR",
        value_name = "DIR",
        help_heading = "Heap"
    )]
    pub heap_dir: Option<String>,

    #[arg(long, env = "MCP_V8_FS_STORE", value_enum, default_value_t = StoreKind::None, help_heading = "Filesystem")]
    pub fs_store: StoreKind,

    #[arg(
        long = "fs-dir",
        env = "MCP_V8_FS_DIR",
        value_name = "DIR",
        help_heading = "Filesystem"
    )]
    pub fs_dir: Option<String>,

    #[arg(
        long = "fs-labels-db",
        env = "MCP_V8_FS_LABELS_DB",
        value_name = "PATH",
        help_heading = "Filesystem"
    )]
    pub fs_labels_db: Option<String>,

    #[arg(
        long = "fs-passthrough",
        env = "MCP_V8_FS_PASSTHROUGH",
        default_value = "false",
        help_heading = "Filesystem"
    )]
    pub fs_passthrough: bool,

    #[arg(
        long = "harden-freeze-ops",
        env = "MCP_V8_HARDEN_FREEZE_OPS",
        default_value = "false",
        help_heading = "Sandbox"
    )]
    pub harden_freeze_ops: bool,

    #[arg(
        long = "harden-neutralize-proxy-details",
        env = "MCP_V8_HARDEN_NEUTRALIZE_PROXY_DETAILS",
        default_value = "false",
        help_heading = "Sandbox"
    )]
    pub harden_neutralize_proxy_details: bool,

    #[arg(
        long = "harden-neutralize-introspection",
        env = "MCP_V8_HARDEN_NEUTRALIZE_INTROSPECTION",
        default_value = "false",
        help_heading = "Sandbox"
    )]
    pub harden_neutralize_introspection: bool,

    #[arg(
        long = "harden-remove-bootstrap",
        env = "MCP_V8_HARDEN_REMOVE_BOOTSTRAP",
        default_value = "false",
        help_heading = "Sandbox"
    )]
    pub harden_remove_bootstrap: bool,

    #[arg(
        long = "harden-remove-shared-memory",
        env = "MCP_V8_HARDEN_REMOVE_SHARED_MEMORY",
        default_value = "false",
        help_heading = "Sandbox"
    )]
    pub harden_remove_shared_memory: bool,

    #[arg(
        long = "sandbox-manifest",
        env = "MCP_V8_SANDBOX_MANIFEST",
        value_name = "FILE",
        help_heading = "OS Sandbox"
    )]
    pub sandbox_manifest: Option<String>,

    #[arg(long, env = "MCP_V8_S3_BUCKET", help_heading = "Storage (S3)")]
    pub s3_bucket: Option<String>,

    #[arg(
        long,
        env = "MCP_V8_CACHE_DIR",
        requires = "s3_bucket",
        help_heading = "Storage (S3)"
    )]
    pub cache_dir: Option<String>,

    #[arg(
        long,
        env = "MCP_V8_INSTRUCTIONS",
        value_name = "TEXT_OR_@FILE",
        help_heading = "Prompt"
    )]
    pub instructions: Option<String>,

    #[arg(
        long = "public-url",
        env = "MCP_V8_PUBLIC_URL",
        value_name = "URL",
        help_heading = "Core"
    )]
    pub public_url: Option<String>,

    #[arg(
        long = "run-js-description",
        env = "MCP_V8_RUN_JS_DESCRIPTION",
        value_name = "TEXT_OR_@FILE",
        help_heading = "Prompt"
    )]
    pub run_js_description: Option<String>,

    #[arg(
        long = "init-script",
        env = "MCP_V8_INIT_SCRIPT",
        value_name = "JS_OR_@FILE",
        help_heading = "Pre-run Scripts"
    )]
    pub init_script: Option<String>,

    #[arg(
        long = "pre-run-script",
        env = "MCP_V8_PRE_RUN_SCRIPT",
        value_name = "JS_OR_@FILE",
        help_heading = "Pre-run Scripts"
    )]
    pub pre_run_script: Option<String>,

    #[arg(
        long,
        env = "MCP_V8_CLUSTER_PORT",
        requires = "cluster_token",
        help_heading = "Cluster"
    )]
    pub cluster_port: Option<u16>,

    #[arg(
        long,
        env = "MCP_V8_CLUSTER_TOKEN",
        value_name = "TOKEN",
        hide_env_values = true,
        help_heading = "Cluster"
    )]
    pub cluster_token: Option<String>,

    #[arg(
        long,
        env = "MCP_V8_CLUSTER_BIND_HOST",
        default_value = "127.0.0.1",
        value_name = "IP",
        help_heading = "Cluster"
    )]
    pub cluster_bind_host: std::net::IpAddr,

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
            "policies_json",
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

    #[arg(
        long,
        env = "MCP_V8_NODE_ID",
        default_value = "node1",
        help_heading = "Cluster"
    )]
    pub node_id: String,

    #[arg(
        long,
        env = "MCP_V8_PEERS",
        value_delimiter = ',',
        help_heading = "Cluster"
    )]
    #[structured(grammar = crate::cli::peers_grammar)]
    pub peers: Vec<String>,

    #[arg(long, env = "MCP_V8_JOIN", help_heading = "Cluster")]
    pub join: Option<String>,

    #[arg(long, env = "MCP_V8_JOIN_AS_LEARNER", help_heading = "Cluster")]
    pub join_as_learner: bool,

    #[arg(long, env = "MCP_V8_ADVERTISE_ADDR", help_heading = "Cluster")]
    pub advertise_addr: Option<String>,

    #[arg(
        long,
        env = "MCP_V8_HEARTBEAT_INTERVAL",
        default_value = "100",
        help_heading = "Cluster"
    )]
    pub heartbeat_interval: u64,

    #[arg(
        long,
        env = "MCP_V8_ELECTION_TIMEOUT_MIN",
        default_value = "300",
        help_heading = "Cluster"
    )]
    pub election_timeout_min: u64,

    #[arg(
        long,
        env = "MCP_V8_ELECTION_TIMEOUT_MAX",
        default_value = "500",
        help_heading = "Cluster"
    )]
    pub election_timeout_max: u64,

    #[arg(
        long = "wasm-module",
        value_name = "NAME=PATH[:LIMIT]",
        help_heading = "WASM"
    )]
    #[structured(grammar = crate::cli::wasm_module_grammar)]
    pub wasm_modules: Vec<String>,

    #[arg(
        long = "wasm-config",
        env = "MCP_V8_WASM_CONFIG",
        value_name = "PATH_OR_JSON",
        help_heading = "WASM"
    )]
    pub wasm_config: Option<String>,

    #[arg(
        long = "wasm-default-max-memory",
        env = "MCP_V8_WASM_DEFAULT_MAX_MEMORY",
        default_value = "16m",
        help_heading = "WASM"
    )]
    pub wasm_default_max_memory: String,

    #[arg(
        long = "wasm-stubs",
        env = "MCP_V8_WASM_STUBS",
        default_value = "true",
        num_args = 1,
        help_heading = "WASM"
    )]
    pub wasm_stubs: bool,

    #[arg(
        long = "wasm-stub-prefix",
        env = "MCP_V8_WASM_STUB_PREFIX",
        default_value = DEFAULT_WASM_STUB_PREFIX,
        help_heading = "WASM"
    )]
    pub wasm_stub_prefix: String,

    #[arg(
        long = "wasm-stub-description",
        value_name = "NAME=TEXT",
        help_heading = "WASM"
    )]
    #[structured(grammar = crate::cli::wasm_stub_description_grammar)]
    pub wasm_stub_descriptions: Vec<String>,

    #[arg(long = "fetch-header", value_name = "RULE", help_heading = "Fetch")]
    #[structured(grammar = crate::cli::fetch_header_grammar)]
    pub fetch_headers: Vec<String>,

    #[arg(
        long = "fetch-header-config",
        env = "MCP_V8_FETCH_HEADER_CONFIG",
        value_name = "PATH_OR_JSON",
        help_heading = "Fetch"
    )]
    pub fetch_header_config: Option<String>,

    #[arg(
        long = "allow-external-modules",
        env = "MCP_V8_ALLOW_EXTERNAL_MODULES",
        default_value = "false",
        help_heading = "Module Import"
    )]
    pub allow_external_modules: bool,

    #[arg(
        long = "allow-run-js-file",
        env = "MCP_V8_ALLOW_RUN_JS_FILE",
        default_value = "false",
        help_heading = "Run JS File"
    )]
    pub allow_run_js_file: bool,

    #[arg(
        long = "policies-json",
        env = "MCP_V8_POLICIES_JSON",
        value_name = "JSON_OR_PATH",
        help_heading = "Policy"
    )]
    pub policies_json: Option<String>,

    #[arg(
        long = "mcp-server",
        value_name = "NAME=TRANSPORT:...",
        help_heading = "MCP Server Module"
    )]
    #[structured(grammar = crate::cli::mcp_server_grammar)]
    pub mcp_servers: Vec<String>,

    #[arg(
        long = "mcp-config",
        env = "MCP_V8_MCP_CONFIG",
        value_name = "PATH_OR_JSON",
        help_heading = "MCP Server Module"
    )]
    pub mcp_config: Option<String>,

    #[arg(
        long = "mcp-stubs",
        env = "MCP_V8_MCP_STUBS",
        default_value = "true",
        num_args = 1,
        help_heading = "MCP Server Module"
    )]
    pub mcp_stubs: bool,

    #[arg(
        long = "mcp-stub-prefix",
        env = "MCP_V8_MCP_STUB_PREFIX",
        default_value = DEFAULT_MCP_STUB_PREFIX,
        help_heading = "MCP Server Module"
    )]
    pub mcp_stub_prefix: String,
}

impl Cli {
    pub fn heap_enabled(&self) -> bool {
        self.heap_store != StoreKind::None
    }

    pub fn fs_enabled(&self) -> bool {
        self.fs_store != StoreKind::None
    }
}

macro_rules! fetch_header_keys {
    ( $( $variant:ident = $name:literal : $desc:literal ),+ $(,)? ) => {
        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        pub enum FetchHeaderKey {
            $( $variant, )+
        }

        impl FetchHeaderKey {
            pub const ALL: &'static [FetchHeaderKey] = &[ $( FetchHeaderKey::$variant ),+ ];

            pub fn as_str(self) -> &'static str {
                match self {
                    $( FetchHeaderKey::$variant => $name, )+
                }
            }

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

pub struct Grammar {
    summary: &'static str,
    parts_label: &'static str,
    parts: Vec<(&'static str, &'static str)>,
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


pub fn build_command() -> clap::Command {
    let mut command = Cli::command();
    for (arg_id, grammar) in Cli::structured_args() {
        let summary = grammar.summary;
        let long_help = grammar.render();
        command = command.mut_arg(arg_id, move |arg| arg.help(summary).long_help(long_help));
    }
    command
}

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
