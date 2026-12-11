{ lib }:
{
  advertise_addr = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "Advertise address for this node (host:port). Used for peer discovery and write forwarding. Defaults to <node-id>:<cluster-port>. Config-file key for the `--advertise-addr` flag. Environment variable: `MCP_V8_ADVERTISE_ADDR`.";
  };
  allow_external_modules = lib.mkOption {
    type = lib.types.nullOr lib.types.bool;
    default = null;
    description = "Allow external module imports (npm:, jsr:, and URL imports). When disabled (the default), code using import declarations for external packages will be rejected. Enable with --allow-external-modules. Config-file key for the `--allow-external-modules` flag. Environment variable: `MCP_V8_ALLOW_EXTERNAL_MODULES`. Server default: `false`.";
  };
  allow_insecure_loopback_jwks = lib.mkOption {
    type = lib.types.nullOr lib.types.bool;
    default = null;
    description = "Permit a plain-HTTP JWKS URL for local development only. The URL must use a literal loopback IP address (127.0.0.0/8 or ::1); remote HTTP and hostnames such as localhost remain rejected. Requires --jwks-url. Config-file key for the `--allow-insecure-loopback-jwks` flag. Environment variable: `MCP_V8_ALLOW_INSECURE_LOOPBACK_JWKS`. Server default: `false`.";
  };
  allow_run_js_file = lib.mkOption {
    type = lib.types.nullOr lib.types.bool;
    default = null;
    description = "Allow the `run_js` tool to read its code from a file on the server's own filesystem (the `file` parameter). OFF by default. When set, ANY path the server process can read is allowed — this is the easy \"allow all\" switch. For finer control, leave this off and configure a `run_js_file` policy in --policies-json instead (a Rego/OPA chain decides which paths are allowed); the policy input is `{ \"operation\": \"read\", \"path\": \"<canonical path>\" }`. This flag takes precedence over a configured run_js_file policy. Config-file key for the `--allow-run-js-file` flag. Environment variable: `MCP_V8_ALLOW_RUN_JS_FILE`. Server default: `false`.";
  };
  allowed_hosts = lib.mkOption {
    type = lib.types.nullOr (lib.types.listOf lib.types.str);
    default = null;
    description = "`Host` header allowlist for the HTTP and SSE transports, which rejects unlisted hosts with 403 to blunt DNS-rebinding attacks. Entries are hostnames or `host:port` authorities (a bare hostname matches any port); `*` allows any host. Defaults to loopback-only (`localhost`, `127.0.0.1`, `::1`) whatever `--bind-host` is, because a wildcard bind still answers on loopback and so is reachable by a browser on the same machine. Set this to the hostnames clients use when serving over a network; the Docker image ships `MCP_V8_ALLOWED_HOSTS=*`. Config-file key for the `--allowed-hosts` flag. Environment variable: `MCP_V8_ALLOWED_HOSTS`.";
  };
  allowed_origins = lib.mkOption {
    type = lib.types.nullOr (lib.types.listOf lib.types.str);
    default = null;
    description = "`Origin` header allowlist for the HTTP and SSE transports, for browser clients. Entries must include a scheme (`https://app.example.com`); `null` matches a sandboxed browser's `Origin: null`. Empty (the default) skips Origin validation entirely; when non-empty, a request carrying an unlisted Origin is rejected with 403, while one sending no Origin at all still passes. Config-file key for the `--allowed-origins` flag. Environment variable: `MCP_V8_ALLOWED_ORIGINS`.";
  };
  bind_host = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "Host/address the HTTP and SSE transports bind to. Defaults to all IPv4 interfaces (0.0.0.0). Set to \"::\" for a dual-stack IPv6 listener, which is required to be reachable over IPv6-resolving private networks (e.g. Railway). Config-file key for the `--bind-host` flag. Environment variable: `MCP_V8_BIND_HOST`. Server default: `0.0.0.0`.";
  };
  cache_dir = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "Local filesystem cache directory for S3 write-through caching (only used with `--s3-bucket`). Config-file key for the `--cache-dir` flag. Environment variable: `MCP_V8_CACHE_DIR`.";
  };
  cluster_bind_host = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "IP address for the cluster listener. Defaults to IPv4 loopback; set an explicit private interface address when peers run on other hosts. Config-file key for the `--cluster-bind-host` flag. Environment variable: `MCP_V8_CLUSTER_BIND_HOST`. Server default: `127.0.0.1`.";
  };
  cluster_port = lib.mkOption {
    type = lib.types.nullOr lib.types.port;
    default = null;
    description = "Port for the Raft cluster HTTP server. Enables cluster mode when set and requires a shared cluster credential. Config-file key for the `--cluster-port` flag. Environment variable: `MCP_V8_CLUSTER_PORT`.";
  };
  cluster_token = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "Shared bearer credential for Raft, membership, and replicated data requests. Every node in a cluster must use the same non-empty value. Config-file key for the `--cluster-token` flag. Environment variable: `MCP_V8_CLUSTER_TOKEN`.";
  };
  dynamodb_namespace = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "Isolation namespace within the DynamoDB metadata table. Config-file key for the `--dynamodb-namespace` flag. Environment variable: `MCP_V8_DYNAMODB_NAMESPACE`. Server default: `mcp-v8`.";
  };
  dynamodb_table = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "Shared DynamoDB metadata table (String keys pk/sk). Overrides default sled. Covers session history, heap tags, filesystem labels and runtime bookkeeping. Artifact and console payloads use S3 or local files; other metadata obeys native item limits. Incompatible with cluster mode. Config-file key for the `--dynamodb-table` flag. Environment variable: `MCP_V8_DYNAMODB_TABLE`.";
  };
  election_timeout_max = lib.mkOption {
    type = lib.types.nullOr lib.types.ints.unsigned;
    default = null;
    description = "Maximum election timeout in milliseconds. Config-file key for the `--election-timeout-max` flag. Environment variable: `MCP_V8_ELECTION_TIMEOUT_MAX`. Server default: `500`.";
  };
  election_timeout_min = lib.mkOption {
    type = lib.types.nullOr lib.types.ints.unsigned;
    default = null;
    description = "Minimum election timeout in milliseconds. Config-file key for the `--election-timeout-min` flag. Environment variable: `MCP_V8_ELECTION_TIMEOUT_MIN`. Server default: `300`.";
  };
  execution_timeout = lib.mkOption {
    type = lib.types.nullOr lib.types.ints.unsigned;
    default = null;
    description = "Maximum execution timeout in seconds (default: 30, max: 300). Config-file key for the `--execution-timeout` flag. Environment variable: `MCP_V8_EXECUTION_TIMEOUT`. Server default: `30`.";
  };
  fetch_header_config = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "JSON array of header injection rules (a path to a JSON file, or inline JSON — also settable as the `fetch_headers` section of a --config file). Each rule sets \"host\", optional \"scheme\" (default \"https\"), optional \"port\" (default for the scheme), optional \"methods\", and exactly one of \"headers\" or \"auth\". A \"headers\" rule may also set \"override\" (bool, default true): true overwrites a same-named header the sandbox already set, false only fills it when absent. Static: [{\"scheme\": \"https\", \"host\": \"api.github.com\", \"port\": 443, \"methods\": [\"GET\",\"POST\"], \"headers\": {\"Authorization\": \"Bearer ...\"}, \"override\": true}] OAuth: [{\"scheme\": \"https\", \"host\": \"api.example.com\", \"port\": 443, \"auth\": {\"type\": \"oauth_client_credentials\", \"header\": \"Authorization\", \"token_url\": \"https://issuer.example.com/token\", \"client_id\": \"abc\", \"client_secret\": \"xyz\", \"scope\": \"read:all\", \"refresh_buffer_secs\": 30}}]. Config-file key for the `--fetch-header-config` flag. Environment variable: `MCP_V8_FETCH_HEADER_CONFIG`.";
  };
  fetch_headers = lib.mkOption {
    type = lib.types.nullOr (lib.types.listOf (lib.types.attrsOf lib.types.anything));
    default = null;
    description = "Structured `fetch_headers` section of the config file; the inline equivalent of the `--fetch-header-config` flag (and mutually exclusive with the `fetch_header_config` key). JSON array of header injection rules (a path to a JSON file, or inline JSON — also settable as the `fetch_headers` section of a --config file). Each rule sets \"host\", optional \"scheme\" (default \"https\"), optional \"port\" (default for the scheme), optional \"methods\", and exactly one of \"headers\" or \"auth\". A \"headers\" rule may also set \"override\" (bool, default true): true overwrites a same-named header the sandbox already set, false only fills it when absent. Static: [{\"scheme\": \"https\", \"host\": \"api.github.com\", \"port\": 443, \"methods\": [\"GET\",\"POST\"], \"headers\": {\"Authorization\": \"Bearer ...\"}, \"override\": true}] OAuth: [{\"scheme\": \"https\", \"host\": \"api.example.com\", \"port\": 443, \"auth\": {\"type\": \"oauth_client_credentials\", \"header\": \"Authorization\", \"token_url\": \"https://issuer.example.com/token\", \"client_id\": \"abc\", \"client_secret\": \"xyz\", \"scope\": \"read:all\", \"refresh_buffer_secs\": 30}}].";
  };
  fs_dir = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "Directory for the fs snapshot blob store (chunks + manifests) when `--fs-store dir`. Defaults to `<session-db-path>/fs-blobs`. Config-file key for the `--fs-dir` flag. Environment variable: `MCP_V8_FS_DIR`.";
  };
  fs_labels_db = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "Path for the fs label/reflog database (sled). Defaults to `<session-db-path>/fs-labels`. Config-file key for the `--fs-labels-db` flag. Environment variable: `MCP_V8_FS_LABELS_DB`.";
  };
  fs_passthrough = lib.mkOption {
    type = lib.types.nullOr lib.types.bool;
    default = null;
    description = "Overlay read behaviour when a per-session fs snapshot is mounted. Off (default): overlay-only — the mounted snapshot is the entire fs view, so a read that misses it is ENOENT (strict isolation). On: overlayfs-style — fall through to the real filesystem as a read-only lower layer (still gated by the filesystem policy), so bundled read-only paths like `/opt/languages` resolve while `/work` stays the per-session overlay. Requires a non-empty `filesystem` policy containing policies, pre hooks, or a real stack hook, whether or not snapshot storage is enabled. Config-file key for the `--fs-passthrough` flag. Environment variable: `MCP_V8_FS_PASSTHROUGH`. Server default: `false`.";
  };
  fs_store = lib.mkOption {
    type = lib.types.nullOr (lib.types.enum [ "none" "dir" "s3" ]);
    default = null;
    description = "Content-addressed `/work` filesystem backend. `none` (default) = no fs persistence. `dir` = node-local blob store (`--fs-dir`). `s3` = shared `--s3-bucket`. When enabled, the `fs` parameter of run_js can mount a snapshot (by label or CA id) and the `fs_*` tools / `/api/fs/...` endpoints become functional. Requires a non-empty `filesystem` policy; executions without a snapshot handle get a fresh empty isolated overlay, so snapshot storage never falls through to host files. Works with any isolate (compatible with `--wasm-module`). In cluster mode labels replicate cluster-wide, but blobs/manifests are only shared when stored on shared storage — so `--fs-store s3` is required when running fs persistence in a cluster. Config-file key for the `--fs-store` flag. Environment variable: `MCP_V8_FS_STORE`. Server default: `none`.";
  };
  harden_freeze_ops = lib.mkOption {
    type = lib.types.nullOr lib.types.bool;
    default = null;
    description = "Freeze `Deno.core.ops` so user code cannot replace/intercept any op (e.g. a persistent trojan op surviving in stateful/snapshot mode). Config-file key for the `--harden-freeze-ops` flag. Environment variable: `MCP_V8_HARDEN_FREEZE_OPS`. Server default: `false`.";
  };
  harden_neutralize_introspection = lib.mkOption {
    type = lib.types.nullOr lib.types.bool;
    default = null;
    description = "Neutralize `op_memory_usage` + `op_is_terminal` (host info leaks). Config-file key for the `--harden-neutralize-introspection` flag. Environment variable: `MCP_V8_HARDEN_NEUTRALIZE_INTROSPECTION`. Server default: `false`.";
  };
  harden_neutralize_proxy_details = lib.mkOption {
    type = lib.types.nullOr lib.types.bool;
    default = null;
    description = "Neutralize `op_get_proxy_details` (otherwise it bypasses `Proxy` handlers and can read a proxied target). Config-file key for the `--harden-neutralize-proxy-details` flag. Environment variable: `MCP_V8_HARDEN_NEUTRALIZE_PROXY_DETAILS`. Server default: `false`.";
  };
  harden_remove_bootstrap = lib.mkOption {
    type = lib.types.nullOr lib.types.bool;
    default = null;
    description = "Remove `globalThis.__bootstrap` (event-loop hooks, primordials such as a pristine `Function` constructor, and internal registries). Config-file key for the `--harden-remove-bootstrap` flag. Environment variable: `MCP_V8_HARDEN_REMOVE_BOOTSTRAP`. Server default: `false`.";
  };
  harden_remove_shared_memory = lib.mkOption {
    type = lib.types.nullOr lib.types.bool;
    default = null;
    description = "Remove `globalThis.SharedArrayBuffer` + `globalThis.Atomics` — the high-resolution Spectre-timer prerequisite. NOTE: these are also the shared-memory primitives emscripten wasm-threads require, so leave this OFF to run pthreads-based WASM modules. Config-file key for the `--harden-remove-shared-memory` flag. Environment variable: `MCP_V8_HARDEN_REMOVE_SHARED_MEMORY`. Server default: `false`.";
  };
  heap_dir = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "Directory for the heap-snapshot store when `--heap-store dir`. Defaults to /tmp/mcp-v8-heaps. Config-file key for the `--heap-dir` flag. Environment variable: `MCP_V8_HEAP_DIR`.";
  };
  heap_memory_max = lib.mkOption {
    type = lib.types.nullOr lib.types.ints.unsigned;
    default = null;
    description = "Maximum V8 heap memory per isolate in megabytes (default: 8). Config-file key for the `--heap-memory-max` flag. Environment variable: `MCP_V8_HEAP_MEMORY_MAX`. Server default: `8`.";
  };
  heap_store = lib.mkOption {
    type = lib.types.nullOr (lib.types.enum [ "none" "dir" "s3" ]);
    default = null;
    description = "V8 heap-snapshot backend. `none` (default) = no heap persistence; JS globals do NOT survive between runs. `dir` = node-local directory (`--heap-dir`). `s3` = shared `--s3-bucket` (optionally `--cache-dir`). Heap snapshots require a V8 SnapshotCreator isolate, which disables WebAssembly — so heap persistence is mutually exclusive with `--wasm-module`/`--wasm-config` (rejected at startup). Config-file key for the `--heap-store` flag. Environment variable: `MCP_V8_HEAP_STORE`. Server default: `none`.";
  };
  heartbeat_interval = lib.mkOption {
    type = lib.types.nullOr lib.types.ints.unsigned;
    default = null;
    description = "Heartbeat interval in milliseconds. Config-file key for the `--heartbeat-interval` flag. Environment variable: `MCP_V8_HEARTBEAT_INTERVAL`. Server default: `100`.";
  };
  http_port = lib.mkOption {
    type = lib.types.nullOr lib.types.port;
    default = null;
    description = "HTTP port using Streamable HTTP transport (MCP 2025-03-26+, load-balanceable). Falls back to the `PORT` environment variable when neither this nor `--sse-port` is set anywhere, so platforms that inject `PORT` (Railway, Render, Heroku, Fly, Cloud Run) serve Streamable HTTP unmodified. Config-file key for the `--http-port` flag. Environment variable: `MCP_V8_HTTP_PORT`.";
  };
  init_script = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "JavaScript/TypeScript that initializes the JS environment. Runs before an execution whenever the isolate lacks the init marker (`globalThis.__mcpV8InitDone`): on fresh isolates, and on restored heaps that never ran it (including heaps created before this flag was set). On success the marker is set and, in stateful mode, baked into the resulting heap, so each heap lineage runs the script once. In stateless mode every isolate is fresh, so the script runs before every execution. Runs as an ES module (imports and top-level `await` are allowed; expose values to subsequent code via `globalThis.x = ...`). The value is used verbatim as inline code, unless it begins with `@`, in which case the remainder is treated as a path to a file whose contents are used (use `@@` for a literal leading `@`). Examples: --init-script \"globalThis.helper = () => 42\" --init-script @./init.js. Config-file key for the `--init-script` flag. Environment variable: `MCP_V8_INIT_SCRIPT`.";
  };
  instructions = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "Override the MCP server `instructions` (the \"system prompt\" the server reports to clients during `initialize`). The value is used verbatim as inline text, unless it begins with `@`, in which case the remainder is treated as a path to a file whose contents are used (`@-` is not special; use `@@` for a literal leading `@`). Examples: --instructions \"Run JS for me\" --instructions @./prompt.txt. Config-file key for the `--instructions` flag. Environment variable: `MCP_V8_INSTRUCTIONS`.";
  };
  join = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "Join an existing cluster by contacting this seed address (host:port). The node will register itself with the cluster leader via /raft/join. Config-file key for the `--join` flag. Environment variable: `MCP_V8_JOIN`.";
  };
  join_as_learner = lib.mkOption {
    type = lib.types.nullOr lib.types.bool;
    default = null;
    description = "Join as a non-voting learner: the node replicates the log but is excluded from election and commit quorums and never starts elections. Use for ephemeral nodes whose churn must not affect availability. Config-file key for the `--join-as-learner` flag. Environment variable: `MCP_V8_JOIN_AS_LEARNER`.";
  };
  jwks_algorithm = lib.mkOption {
    type = lib.types.nullOr (lib.types.enum [ "HS256" "HS384" "HS512" "ES256" "ES384" "RS256" "RS384" "RS512" "PS256" "PS384" "PS512" "EdDSA" ]);
    default = null;
    description = "Only JWT signature algorithm accepted through --jwks-url. The token's `alg` header must match this operator-selected value. Config-file key for the `--jwks-algorithm` flag. Environment variable: `JWKS_ALGORITHM`.";
  };
  jwks_audience = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "Audience value that every JWT accepted through --jwks-url must contain. Config-file key for the `--jwks-audience` flag. Environment variable: `JWKS_AUDIENCE`.";
  };
  jwks_issuer = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "Exact `iss` claim required on every JWT accepted through --jwks-url. Config-file key for the `--jwks-issuer` flag. Environment variable: `JWKS_ISSUER`.";
  };
  jwks_subject = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "Exact `sub` claim required on every JWT accepted through --jwks-url. This makes authenticated mode single-principal: all protected sessions, executions, artifacts, and stored state belong to this configured owner. Config-file key for the `--jwks-subject` flag. Environment variable: `JWKS_SUBJECT`.";
  };
  jwks_url = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "HTTPS JWKS endpoint URL for fetching public keys (e.g., Keycloak OIDC certs URL). Plain HTTP is rejected unless the endpoint is a literal loopback IP and --allow-insecure-loopback-jwks is explicitly enabled. When set, the HTTP transports ENFORCE auth: every request to /mcp and the HTTP API (/api/*) must carry a valid `Authorization: Bearer <jwt>` (or `agent-session` header) verified against this JWKS, else it is rejected with 401. Leaving it unset keeps the server open (no auth). The openapi spec route is exempt; valid CORS preflights receive a non-routing response before authentication. Requires --jwks-issuer, --jwks-audience, --jwks-subject, and --jwks-algorithm so tokens are bound to one principal at this service rather than merely signed by a shared IdP. Config-file key for the `--jwks-url` flag. Environment variable: `JWKS_URL`.";
  };
  max_concurrent_executions = lib.mkOption {
    type = lib.types.nullOr lib.types.ints.unsigned;
    default = null;
    description = "Maximum concurrent V8 executions (default: CPU core count). Config-file key for the `--max-concurrent-executions` flag. Environment variable: `MCP_V8_MAX_CONCURRENT_EXECUTIONS`.";
  };
  mcp_config = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "JSON config for MCP server modules (a path to a JSON file, or inline JSON — also settable as the `mcp_servers` section of a --config file). Format: [{\"name\": \"srv\", \"transport\": \"stdio\", \"command\": \"cmd\", \"args\": [\"a\"]}, {\"name\": \"srv2\", \"transport\": \"sse\", \"url\": \"http://...\"}, {\"name\": \"srv3\", \"transport\": \"http\", \"url\": \"https://...\", \"auth\": {\"type\": \"oauth_browser\", \"scope\": [\"read\"], \"client_id\": \"...\", \"client_secret\": \"...\", \"authorization_server\": \"https://issuer.example.com\", \"redirect_port\": 48123, \"token_cache\": \"/path/to/cache.json\"}}] `oauth_browser` is supported for HTTP only through `--mcp-config` and structured JSON/TOML `mcp_servers` configuration; compact `--mcp-server` syntax does not support it. A static client_secret requires authorization_server; discovery must return that issuer and a same-origin token endpoint. Protected-resource and discovered OAuth endpoints require HTTPS unless loopback. It prints an authorization URL only when no cached credential can provide a token; cached refresh tokens renew access on connection or reconnect without opening a browser. The callback binds to localhost on redirect_port (or an available port). See the README for headless authorization and cache-file security. Config-file key for the `--mcp-config` flag. Environment variable: `MCP_V8_MCP_CONFIG`.";
  };
  mcp_servers = lib.mkOption {
    type = lib.types.nullOr (lib.types.listOf (lib.types.attrsOf lib.types.anything));
    default = null;
    description = "Structured `mcp_servers` section of the config file; the inline equivalent of the `--mcp-config` flag (and mutually exclusive with the `mcp_config` key). JSON config for MCP server modules (a path to a JSON file, or inline JSON — also settable as the `mcp_servers` section of a --config file). Format: [{\"name\": \"srv\", \"transport\": \"stdio\", \"command\": \"cmd\", \"args\": [\"a\"]}, {\"name\": \"srv2\", \"transport\": \"sse\", \"url\": \"http://...\"}, {\"name\": \"srv3\", \"transport\": \"http\", \"url\": \"https://...\", \"auth\": {\"type\": \"oauth_browser\", \"scope\": [\"read\"], \"client_id\": \"...\", \"client_secret\": \"...\", \"authorization_server\": \"https://issuer.example.com\", \"redirect_port\": 48123, \"token_cache\": \"/path/to/cache.json\"}}] `oauth_browser` is supported for HTTP only through `--mcp-config` and structured JSON/TOML `mcp_servers` configuration; compact `--mcp-server` syntax does not support it. A static client_secret requires authorization_server; discovery must return that issuer and a same-origin token endpoint. Protected-resource and discovered OAuth endpoints require HTTPS unless loopback. It prints an authorization URL only when no cached credential can provide a token; cached refresh tokens renew access on connection or reconnect without opening a browser. The callback binds to localhost on redirect_port (or an available port). See the README for headless authorization and cache-file security.";
  };
  mcp_stub_prefix = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "Prefix applied to stub tool names. Defaults to `runjs__` so it is obvious to a calling agent that these tools execute through the JS runtime rather than dispatching directly. Has no effect when --mcp-stubs is false. Config-file key for the `--mcp-stub-prefix` flag. Environment variable: `MCP_V8_MCP_STUB_PREFIX`. Server default: `runjs__`.";
  };
  mcp_stubs = lib.mkOption {
    type = lib.types.nullOr lib.types.bool;
    default = null;
    description = "Expose upstream MCP server tools on the MCPJS server itself as `<prefix><server>__<tool>` stubs. When `true` (the default whenever at least one --mcp-server is configured), an external client of MCPJS can discover those tools via tools/list and tool search; calling a stub returns instructional text telling the caller to invoke the tool from JavaScript via run_js + mcp.callTool(...). Pass `--mcp-stubs false` to disable. Config-file key for the `--mcp-stubs` flag. Environment variable: `MCP_V8_MCP_STUBS`. Server default: `true`.";
  };
  metadata_only = lib.mkOption {
    type = lib.types.nullOr lib.types.bool;
    default = null;
    description = "Run as a metadata-only cluster node: serve Raft replication of session metadata (session log, heap tags, fs labels) and nothing else. No V8 engine is created, no MCP transport or REST sidecar is started, and no policies are needed — the node's only surface is the Raft HTTP server on --cluster-port, where it acts purely as a leader or replica for the replicated metadata store. Requires --cluster-port and conflicts with the MCP transports and all JS-execution configuration. Config-file key for the `--metadata-only` flag. Environment variable: `MCP_V8_METADATA_ONLY`. Server default: `false`.";
  };
  node_id = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "Unique node identifier within the cluster. Config-file key for the `--node-id` flag. Environment variable: `MCP_V8_NODE_ID`. Server default: `node1`.";
  };
  peers = lib.mkOption {
    type = lib.types.nullOr (lib.types.listOf lib.types.str);
    default = null;
    description = "Comma-separated list of seed peer addresses. Peers can also join dynamically via POST /raft/join. Forms: id@host:port — peer address with an explicit node id host:port — peer address only (node id learned on join) Examples: node2@10.0.0.2:4000 10.0.0.3:4000. Config-file key for the `--peers` flag. Environment variable: `MCP_V8_PEERS`.";
  };
  policies = lib.mkOption {
    type = lib.types.nullOr (lib.types.attrsOf lib.types.anything);
    default = null;
    description = "Structured `policies` section of the config file; the inline equivalent of the `--policies-json` flag (and mutually exclusive with the `policies_json` key). JSON policy and hook configuration (inline JSON or path to a JSON file). Enables per-operation gating (fetch, modules, filesystem, …) via local Rego files and/or remote OPA servers, plus composable pre/post hooks that can deny or mutate operation inputs and outputs. Policies run as the final pre hook, so they always evaluate the effective (post-mutation) input. Example: --policies-json '{\"fetch\":{\"policies\":[{\"url\":\"file:///path/to/fetch.rego\"}]}}' Schema per operation: { \"mode\": \"all\"|\"any\", \"policies\": [{\"url\": \"...\", \"policy_path\": \"...\", \"rule\": \"...\"}], \"pre\": [{\"url\": \"...\", ...}], \"post\": [{\"url\": \"...\", ...}] }. Hook sources: file://*.cedar (Cedar authorization gate), file://*.rego (Rego rule; \"rule\" names it), file://*.js (JavaScript in its own V8 isolate — \"rule\" names the function, default pre/post; \"timeout_ms\" bounds a call, default 5000; hooks may be async; \"capabilities\": [\"fs\",\"fetch\"] grants the guest environment's APIs, ungated, for observing hooks like write-audit logs), or http(s):// (OPA-style REST). A hook evaluates to a bool, or to {\"allow\": bool, \"reason\": \"...\", \"input\"|\"output\": {...}} to deny or rewrite; an undefined result abstains. Input mutation applies to fetch, filesystem, subprocess, mcp_tools, and run_js_file; post hooks to fetch, subprocess, and mcp_tools. Every operation also accepts \"stack\": an ordered layered form replacing pre/post — hook sources plus the built-ins \"@inject\" (fetch only), \"@policy\", and \"@execute\" (required, last). Injection and policy are final gates, in that order; configured layers may not follow them. JS stack sources export handle(input, next). fetch/subprocess/mcp_tools run full mode (short-circuit, retry, response transforms); the other operations run gate mode (next resolves to null, layers gate/rewrite/observe, synthetic outputs fail closed). The last stack entry may instead be {\"execute\": {\"url\": \"file://*.js\", ...}} — a virtual executor replacing \"@execute\": the file is called as handle(input) with no next and must return the operation's output document (full-mode operations only; mocked/recorded backends).";
  };
  policies_json = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "JSON policy and hook configuration (inline JSON or path to a JSON file). Enables per-operation gating (fetch, modules, filesystem, …) via local Rego files and/or remote OPA servers, plus composable pre/post hooks that can deny or mutate operation inputs and outputs. Policies run as the final pre hook, so they always evaluate the effective (post-mutation) input. Example: --policies-json '{\"fetch\":{\"policies\":[{\"url\":\"file:///path/to/fetch.rego\"}]}}' Schema per operation: { \"mode\": \"all\"|\"any\", \"policies\": [{\"url\": \"...\", \"policy_path\": \"...\", \"rule\": \"...\"}], \"pre\": [{\"url\": \"...\", ...}], \"post\": [{\"url\": \"...\", ...}] }. Hook sources: file://*.cedar (Cedar authorization gate), file://*.rego (Rego rule; \"rule\" names it), file://*.js (JavaScript in its own V8 isolate — \"rule\" names the function, default pre/post; \"timeout_ms\" bounds a call, default 5000; hooks may be async; \"capabilities\": [\"fs\",\"fetch\"] grants the guest environment's APIs, ungated, for observing hooks like write-audit logs), or http(s):// (OPA-style REST). A hook evaluates to a bool, or to {\"allow\": bool, \"reason\": \"...\", \"input\"|\"output\": {...}} to deny or rewrite; an undefined result abstains. Input mutation applies to fetch, filesystem, subprocess, mcp_tools, and run_js_file; post hooks to fetch, subprocess, and mcp_tools. Every operation also accepts \"stack\": an ordered layered form replacing pre/post — hook sources plus the built-ins \"@inject\" (fetch only), \"@policy\", and \"@execute\" (required, last). Injection and policy are final gates, in that order; configured layers may not follow them. JS stack sources export handle(input, next). fetch/subprocess/mcp_tools run full mode (short-circuit, retry, response transforms); the other operations run gate mode (next resolves to null, layers gate/rewrite/observe, synthetic outputs fail closed). The last stack entry may instead be {\"execute\": {\"url\": \"file://*.js\", ...}} — a virtual executor replacing \"@execute\": the file is called as handle(input) with no next and must return the operation's output document (full-mode operations only; mocked/recorded backends). Config-file key for the `--policies-json` flag. Environment variable: `MCP_V8_POLICIES_JSON`.";
  };
  pre_run_script = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "JavaScript/TypeScript that runs before every execution, right before the submitted code — including on snapshot-restored isolates. Runs after the init script when both are configured. Same value syntax and ES-module semantics as --init-script. Examples: --pre-run-script \"console.log('run')\" --pre-run-script @./pre.js. Config-file key for the `--pre-run-script` flag. Environment variable: `MCP_V8_PRE_RUN_SCRIPT`.";
  };
  public_url = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "Externally reachable base URL of this server, e.g. `https://mcp.example.com`. Used to build the absolute upload URLs returned by the `get_artifact_upload_url` tool; without it the tool returns only a path for the client to resolve against the server's address. Config-file key for the `--public-url` flag. Environment variable: `MCP_V8_PUBLIC_URL`.";
  };
  run_js_description = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "Override the description advertised for the `run_js` tool in `tools/list`. The value is used verbatim as inline text, unless it begins with `@`, in which case the remainder is treated as a path to a file whose contents are used (use `@@` for a literal leading `@`). Examples: --run-js-description \"Execute JS\" --run-js-description @./run_js.md. Config-file key for the `--run-js-description` flag. Environment variable: `MCP_V8_RUN_JS_DESCRIPTION`.";
  };
  s3_bucket = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "S3 bucket for artifact and console payloads (otherwise stored on disk), and snapshot axes selecting `s3`. Required for `--heap-store s3` or `--fs-store s3`. Config-file key for the `--s3-bucket` flag. Environment variable: `MCP_V8_S3_BUCKET`.";
  };
  sandbox = lib.mkOption {
    type = lib.types.nullOr (lib.types.attrsOf lib.types.anything);
    default = null;
    description = "Structured `sandbox` section of the config file; the inline equivalent of the `--sandbox-manifest` flag (and mutually exclusive with the `sandbox_manifest` key). Confine the whole server process with an OS-enforced sandbox (nono: Landlock on Linux 5.13+, Seatbelt on macOS) described by a nono capability manifest — a JSON file path or inline JSON; in a --config file the structured `sandbox` section is the ergonomic form (and the NixOS module exposes it as a plain attrset). nono capabilities compose additively, so the enforced set is the manifest (verbatim, in nono's schema and semantics) unioned with a server baseline derived from this configuration: storage directories read-write, config/policy/WASM inputs and system paths read-only, and bind grants for configured listener ports. The manifest owns the network egress posture — the baseline never opens outbound access. Applied before the async runtime and V8 spawn any threads; irreversible once applied. This is defense in depth *underneath* the OPA policy layer. Fails closed: startup aborts if the platform cannot enforce the composed set, and manifest features that need nono's CLI supervisor (network proxy mode, credentials, rollback, fs deny rules) are rejected rather than silently ignored.";
  };
  sandbox_manifest = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "Confine the whole server process with an OS-enforced sandbox (nono: Landlock on Linux 5.13+, Seatbelt on macOS) described by a nono capability manifest — a JSON file path or inline JSON; in a --config file the structured `sandbox` section is the ergonomic form (and the NixOS module exposes it as a plain attrset). nono capabilities compose additively, so the enforced set is the manifest (verbatim, in nono's schema and semantics) unioned with a server baseline derived from this configuration: storage directories read-write, config/policy/WASM inputs and system paths read-only, and bind grants for configured listener ports. The manifest owns the network egress posture — the baseline never opens outbound access. Applied before the async runtime and V8 spawn any threads; irreversible once applied. This is defense in depth *underneath* the OPA policy layer. Fails closed: startup aborts if the platform cannot enforce the composed set, and manifest features that need nono's CLI supervisor (network proxy mode, credentials, rollback, fs deny rules) are rejected rather than silently ignored. Config-file key for the `--sandbox-manifest` flag. Environment variable: `MCP_V8_SANDBOX_MANIFEST`.";
  };
  session_db_path = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "Path to the sled database for the session log (per-session heap+fs history) and the execution registry. Also the default parent for the heap-tag store, fs blob store, and fs label db. Default: /tmp/mcp-v8-sessions. Config-file key for the `--session-db-path` flag. Environment variable: `MCP_V8_SESSION_DB_PATH`. Server default: `/tmp/mcp-v8-sessions`.";
  };
  session_fork_from = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "Fork the new session (given by --session-id) from a previous session's latest heap+fs snapshot. The new session starts with the source session's state but is independent: subsequent snapshots are written under the new session id, leaving the source untouched (copy-on-write). Requires --session-id and heap and/or fs persistence. No-op if the target session already has history. Config-file key for the `--session-fork-from` flag. Environment variable: `MCP_V8_SESSION_FORK_FROM`.";
  };
  session_id = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "Fixed session id for this process, used when no X-MCP-Session-Id header is available (i.e. the stdio transport). Keys per-session heap+fs state so a process spawned for a given logical session (e.g. one per thread) resumes that session's stateful heap+fs. Over HTTP the header still wins. Config-file key for the `--session-id` flag. Environment variable: `MCP_V8_SESSION_ID`.";
  };
  sqlite_path = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "SQLite metadata file for session history, heap tags, filesystem labels and runtime bookkeeping. Parent directory must exist. Does not replace the Raft log. Config-file key for the `--sqlite-path` flag. Environment variable: `MCP_V8_SQLITE_PATH`.";
  };
  sse_port = lib.mkOption {
    type = lib.types.nullOr lib.types.port;
    default = null;
    description = "SSE port using the legacy HTTP+SSE transport (served by a vendored rmcp 0.1.5; no MCP tasks support — use --http-port for tasks). Config-file key for the `--sse-port` flag. Environment variable: `MCP_V8_SSE_PORT`.";
  };
  wasm = lib.mkOption {
    type = lib.types.nullOr (lib.types.attrsOf lib.types.anything);
    default = null;
    description = "Structured `wasm` section of the config file; the inline equivalent of the `--wasm-config` flag (and mutually exclusive with the `wasm_config` key). JSON config mapping global names to .wasm file paths or objects (a path to a JSON file, or inline JSON — also settable as the `wasm` section of a --config file). String value: {\"name\": \"/path/to/module.wasm\"} Object value: {\"name\": {\"path\": \"/path/to/module.wasm\", \"max_memory_bytes\": 16777216, \"description\": \"what the module does\"}} The optional \"description\" sets the MCP stub tool's description. NOTE: incompatible with heap persistence (`--heap-store` other than none).";
  };
  wasm_config = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "JSON config mapping global names to .wasm file paths or objects (a path to a JSON file, or inline JSON — also settable as the `wasm` section of a --config file). String value: {\"name\": \"/path/to/module.wasm\"} Object value: {\"name\": {\"path\": \"/path/to/module.wasm\", \"max_memory_bytes\": 16777216, \"description\": \"what the module does\"}} The optional \"description\" sets the MCP stub tool's description. NOTE: incompatible with heap persistence (`--heap-store` other than none). Config-file key for the `--wasm-config` flag. Environment variable: `MCP_V8_WASM_CONFIG`.";
  };
  wasm_default_max_memory = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "Default max native memory for WASM modules without a per-module limit. Supports suffixes: k/K (KiB), m/M (MiB), g/G (GiB), or raw bytes. This is separate from --heap-memory-max (JS heap); WASM linear memory is allocated as native memory outside the V8 heap. Config-file key for the `--wasm-default-max-memory` flag. Environment variable: `MCP_V8_WASM_DEFAULT_MAX_MEMORY`. Server default: `16m`.";
  };
  wasm_stub_prefix = lib.mkOption {
    type = lib.types.nullOr lib.types.str;
    default = null;
    description = "Prefix applied to WASM stub tool names. Defaults to `runjs__` so it is obvious to a calling agent that these modules execute through the JS runtime rather than dispatching directly. Has no effect when --wasm-stubs is false. Config-file key for the `--wasm-stub-prefix` flag. Environment variable: `MCP_V8_WASM_STUB_PREFIX`. Server default: `runjs__`.";
  };
  wasm_stubs = lib.mkOption {
    type = lib.types.nullOr lib.types.bool;
    default = null;
    description = "Expose pre-loaded WASM modules on the MCPJS server itself as `<prefix>wasm__<name>` stubs. When `true` (the default whenever at least one WASM module is loaded), an external client of MCPJS can discover the module via tools/list and tool search; calling a stub returns instructional text telling the caller to use the module from JavaScript via run_js (the module is available as the `__wasm_<name>` global). Pass `--wasm-stubs false` to disable. Config-file key for the `--wasm-stubs` flag. Environment variable: `MCP_V8_WASM_STUBS`. Server default: `true`.";
  };
}
