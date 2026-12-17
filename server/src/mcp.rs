use base64::Engine as _;
use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler,
    handler::server::{router::tool::ToolRouter, tool::ToolCallContext, wrapper::Parameters},
    model::*,
    schemars,
    service::RequestContext,
    task_manager::{TaskExit, TaskManager, TaskOptions},
    tool, tool_router,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use crate::engine::{Engine, McpRequestHeaders, ToolCallRequest};
pub use crate::mcp_proxy::subscriptions::{SubscriptionService, subscription_adapter};
use crate::mcp_proxy::{self, Caller, JS_CALLER, Router as ProxyRouter};
use crate::session::{AuthenticatedPrincipal, SessionVerifier};
use crate::skills::Catalog;

// ── Embedded documentation resources ───────────────────────────────────

/// llms.txt content — machine-readable agent guide (https://llmstxt.org/)
const LLMS_TXT: &str = include_str!("llms_txt.md");

/// Full README
const README_MD: &str = include_str!("../README.md");

#[derive(Debug, Clone, Serialize)]
pub struct ToolDoc {
    pub name: String,
    pub description: Option<String>,
    pub input_schema: serde_json::Value,
}

impl ToolDoc {
    pub fn from_tool(tool: Tool) -> Self {
        Self {
            name: tool.name.to_string(),
            description: tool.description.as_ref().map(|value| value.to_string()),
            input_schema: serde_json::Value::Object(tool.input_schema.as_ref().clone()),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolCatalog {
    pub mode: &'static str,
    pub tools: Vec<ToolDoc>,
}

fn built_in_tools(heap: bool, fs: bool) -> Vec<Tool> {
    if heap || fs {
        let mut tools = McpService::tool_router().list_all();
        filter_tools_by_capability(&mut tools, heap, fs);
        tools
    } else {
        StatelessMcpService::tool_router().list_all()
    }
}

pub fn built_in_tool_catalog(heap: bool, fs: bool) -> ToolCatalog {
    ToolCatalog {
        mode: match (heap, fs) {
            (true, true) => "heap+fs",
            (true, false) => "heap",
            (false, true) => "fs",
            (false, false) => "stateless",
        },
        tools: built_in_tools(heap, fs)
            .into_iter()
            .map(ToolDoc::from_tool)
            .collect(),
    }
}

/// The capability-filtered core tool list for the engine's current mode, used
/// by the legacy SSE handler (`mcp_sse.rs`). Excludes the upstream-MCP / WASM
/// discovery stubs (a Streamable-HTTP convenience); SSE clients drive modules
/// from `run_js` directly.
pub fn mode_tool_list(engine: &Engine) -> Vec<Tool> {
    let mut tools = if engine.session_capable() {
        let mut tools = McpService::tool_router().list_all();
        filter_tools_by_capability(&mut tools, engine.heap_enabled(), engine.fs_enabled());
        tools
    } else {
        StatelessMcpService::tool_router().list_all()
    };
    apply_run_js_description_override(&mut tools, engine.run_js_description_override());
    tools
}

/// Build the list of static documentation resources exposed via MCP.
fn doc_resources(_heap: bool, _fs: bool) -> Vec<Resource> {
    vec![
        Resource::new("docs://readme", "README")
            .with_description("Full mcp-v8 README with usage, CLI flags, and examples (Markdown)")
            .with_mime_type("text/markdown")
            .with_size(README_MD.len() as u64),
        Resource::new("docs://llms-txt", "llms.txt")
            .with_description(
                "Machine-readable agent guide: connection options, tools, REST API (Markdown)",
            )
            .with_mime_type("text/markdown")
            .with_size(LLMS_TXT.len() as u64),
        Resource::new("docs://openapi", "OpenAPI spec")
            .with_description(
                "OpenAPI 3.0 JSON spec for the REST API (/api/exec, /api/executions/*, etc.)",
            )
            .with_mime_type("application/json"),
        Resource::new("docs://tools", "MCP tool list")
            .with_description("JSON list of available MCP tools with descriptions, mode-aware")
            .with_mime_type("application/json"),
    ]
}

/// Read a single documentation resource by URI.
/// Returns `None` when the URI is not recognised.
fn read_doc_resource(
    uri: &str,
    heap: bool,
    fs: bool,
    extra: Vec<Tool>,
) -> Option<ReadResourceResult> {
    use crate::api::ApiDoc;
    use utoipa::OpenApi as _;

    let openapi_json = serde_json::to_string_pretty(&ApiDoc::openapi()).unwrap_or_default();
    let mut catalog = built_in_tool_catalog(heap, fs);
    catalog
        .tools
        .extend(extra.into_iter().map(ToolDoc::from_tool));
    let tools_json = serde_json::to_string_pretty(&catalog).unwrap_or_default();

    let text = match uri {
        "docs://readme" => (README_MD.to_string(), "text/markdown"),
        "docs://llms-txt" => (LLMS_TXT.to_string(), "text/markdown"),
        "docs://openapi" => (openapi_json, "application/json"),
        "docs://tools" => (tools_json, "application/json"),
        _ => return None,
    };

    Some(ReadResourceResult::new(vec![
        ResourceContents::TextResourceContents {
            uri: uri.to_string(),
            mime_type: Some(text.1.into()),
            text: text.0,
            meta: None,
        },
    ]))
}

// ── Tool result helpers ─────────────────────────────────────────────────

async fn invoke_runtime_tool(
    runtime: &Engine,
    name: &str,
    arguments_json: String,
    session_id: Option<String>,
    mcp_headers: Option<&McpRequestHeaders>,
) -> crate::mcp_dispatch::ToolResponse {
    runtime
        .invoke_tool_response(ToolCallRequest {
            name: name.to_string(),
            arguments_json,
            session_id,
            mcp_headers: mcp_headers.cloned(),
            host_tools: None,
        })
        .await
        .unwrap_or_else(|error| json!({ "error": error.to_string() }).into())
}

/// Map a rendered artifact payload to the matching rmcp content block:
/// image/* → `ImageContent`, audio/* → `AudioContent` (the MCP-spec blocks
/// for returning media to the model), everything else → `TextContent`.
fn artifact_block(artifact: crate::engine::artifacts::ArtifactContent) -> ContentBlock {
    use crate::engine::artifacts::ArtifactContent as AC;
    match artifact {
        AC::Image {
            data_base64,
            mime_type,
        } => ContentBlock::image(data_base64, mime_type),
        AC::Audio {
            data_base64,
            mime_type,
        } => ContentBlock::audio(data_base64, mime_type),
        AC::Text(text) | AC::Base64(text) => ContentBlock::text(text),
    }
}

/// Wrap a dispatch `ToolResponse` as a successful `CallToolResult`: the JSON
/// body first, then one content block per rendered artifact.
fn tool_result(response: crate::mcp_dispatch::ToolResponse) -> Result<CallToolResult, McpError> {
    let mut contents = vec![match ContentBlock::json(response.json) {
        Ok(content) => content,
        Err(e) => ContentBlock::text(format!("Failed to serialize response: {e}")),
    }];
    contents.extend(response.artifacts.into_iter().map(artifact_block));
    Ok(CallToolResult::success(contents))
}

/// Retention bound for `run_js` tasks on the shared `TaskManager`: a task
/// (and its held result) is discarded this long after creation, so results
/// cannot accumulate in the long-lived manager. rmcp sweeps expired entries
/// on every task-store access.
const RUN_JS_TASK_TTL_MS: u64 = 300_000;

/// Suggested `tasks/get` polling interval advertised to clients.
const RUN_JS_TASK_POLL_INTERVAL_MS: u64 = 1_000;

/// Execute a `run_js` call as an SEP-2663 task on the shared `TaskManager`,
/// returning the seed task state for a `CreateTaskResult`. Cancellation is
/// cooperative: `tasks/cancel` settles the task as `cancelled`, while the
/// underlying V8 execution stays bounded by the engine's execution timeout
/// and its `--max-concurrent-executions` semaphore.
fn spawn_run_js_task(
    tasks: &TaskManager,
    caller: Caller,
    runtime: Arc<Engine>,
    arguments_json: String,
    session_id: Option<String>,
    mcp_headers: Option<McpRequestHeaders>,
) -> Task {
    let options = TaskOptions::new()
        .with_ttl_ms(RUN_JS_TASK_TTL_MS)
        .with_poll_interval_ms(RUN_JS_TASK_POLL_INTERVAL_MS);
    tasks.spawn(options, move |ctx| {
        Box::pin(async move {
            let invoke = async {
                runtime
                    .invoke_tool_response(ToolCallRequest {
                        name: "run_js".to_string(),
                        arguments_json,
                        session_id,
                        mcp_headers,
                        host_tools: None,
                    })
                    .await
                    .unwrap_or_else(|error| json!({ "error": error.to_string() }).into())
            };
            tokio::select! {
                _ = ctx.cancelled() => Err(TaskExit::Cancelled),
                response = JS_CALLER.scope(caller, invoke) => tool_result(response).map_err(TaskExit::Error),
            }
        })
    })
}

/// Serialize `tools/call` arguments for the dispatcher.
fn arguments_to_json(arguments: Option<&JsonObject>) -> String {
    arguments
        .map(|args| serde_json::Value::Object(args.clone()).to_string())
        .unwrap_or_else(|| "{}".to_string())
}

// ── Tool argument structs ─────────────────────────────────────────────────
//
// These exist for the rmcp tool macros' input-schema generation. The actual
// Tool logic lives behind `Engine`, so the tool methods only serialize
// their arguments and invoke the canonical library surface.

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct RunJsArgs {
    /// JavaScript or TypeScript code to run. Provide either `code` or `file`, not both (passing both is an error).
    #[serde(default)]
    pub code: Option<String>,
    /// Path to a JavaScript/TypeScript file on the server's own filesystem to read and execute instead of inline `code`. Disabled by default: the server must be started with `--allow-run-js-file` or a `run_js_file` policy, otherwise the call is rejected.
    #[serde(default)]
    pub file: Option<String>,
    /// Heap snapshot content hash (SHA-256 hex), as returned by a completed run_js execution or query_heaps_by_tags. Omit for a fresh session.
    #[serde(default)]
    pub heap: Option<String>,
    /// Filesystem snapshot to mount at /work: a label name or a CA id (hex),
    /// e.g. from fs_ls/fs_pull or a previous execution's `fs` result. Omit to
    /// continue this session's filesystem, which is mounted automatically.
    #[serde(default)]
    pub fs: Option<String>,
    /// Wait for execution and snapshot persistence before returning. Useful for
    /// request-scoped hosts such as Lambda; false preserves asynchronous mode.
    #[serde(default)]
    pub wait: bool,
    /// Maximum V8 heap memory in megabytes for this execution (minimum 4, default 8), overriding the server default.
    #[serde(default)]
    pub heap_memory_max_mb: Option<usize>,
    /// Maximum execution time in seconds for this execution (1-300, default 30), overriding the server default.
    #[serde(default)]
    pub execution_timeout_secs: Option<u64>,
    /// Key-value string pairs to associate with the resulting heap snapshot,
    /// for later retrieval via query_heaps_by_tags.
    #[serde(default)]
    pub tags: Option<HashMap<String, String>>,
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct StatelessRunJsArgs {
    /// JavaScript or TypeScript code to run. Provide either `code` or `file`, not both (passing both is an error).
    #[serde(default)]
    pub code: Option<String>,
    /// Path to a JavaScript/TypeScript file on the server's own filesystem to read and execute instead of inline `code`. Disabled by default: the server must be started with `--allow-run-js-file` or a `run_js_file` policy, otherwise the call is rejected.
    #[serde(default)]
    pub file: Option<String>,
    /// Maximum V8 heap memory in megabytes for this execution (minimum 4, default 8), overriding the server default.
    #[serde(default)]
    pub heap_memory_max_mb: Option<usize>,
    /// Maximum execution time in seconds for this execution (1-300, default 30), overriding the server default.
    #[serde(default)]
    pub execution_timeout_secs: Option<u64>,
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct ExecutionIdArg {
    /// ID returned by run_js when the execution was submitted.
    pub execution_id: String,
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct GetExecutionOutputArgs {
    /// ID returned by run_js when the execution was submitted.
    pub execution_id: String,
    /// Line-based paging: one-based console-output line number to start
    /// reading from (1 is the first line; the default). Use
    /// next_line_offset from a previous response to resume.
    #[serde(default)]
    pub line_offset: Option<u64>,
    /// Maximum number of console-output lines to return in line-based mode.
    #[serde(default)]
    pub line_limit: Option<u64>,
    /// Byte-based paging: byte offset into the console output to start
    /// reading from. If provided, byte mode takes precedence over line mode.
    /// Use next_byte_offset from a previous response to resume.
    #[serde(default)]
    pub byte_offset: Option<u64>,
    /// Maximum number of console-output bytes to return in byte-based mode.
    #[serde(default)]
    pub byte_limit: Option<u64>,
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct ListSessionSnapshotsArgs {
    /// Comma-separated fields to include per entry: index, input_heap,
    /// output_heap, code, timestamp. Omit for all fields.
    #[serde(default)]
    pub fields: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct ArtifactKeyArg {
    /// Artifact key, as passed to `artifact(key, mime, bytes)` in JS.
    pub key: String,
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct ExecutionWorkerArtifactArg {
    /// Artifact key to store the payload under (same key overwrites).
    pub key: String,
    /// Mime type to store with the artifact, e.g. "image/png".
    pub mime_type: String,
    /// Artifact payload bytes, base64-encoded.
    pub data_base64: String,
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct ArtifactUploadUrlArgs {
    /// Key the uploaded file will be stored under (same key overwrites).
    pub key: String,
    /// Mime type to store, e.g. "application/pdf". When omitted, the upload
    /// request's Content-Type is used ("application/octet-stream" if none).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    /// How long the URL stays valid, in seconds (default 600, max 3600).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in_secs: Option<u64>,
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct HeapArg {
    /// Heap snapshot content hash (SHA-256 hex), as returned by a completed run_js execution or query_heaps_by_tags.
    pub heap: String,
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct SetHeapTagsArgs {
    /// Heap snapshot content hash (SHA-256 hex), as returned by a completed run_js execution or query_heaps_by_tags.
    pub heap: String,
    /// Key-value string pairs to set as the heap's tags. Replaces all
    /// existing tags.
    pub tags: HashMap<String, String>,
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct DeleteHeapTagsArgs {
    /// Heap snapshot content hash (SHA-256 hex), as returned by a completed run_js execution or query_heaps_by_tags.
    pub heap: String,
    /// Comma-separated tag keys to delete. Omit to delete all tags.
    #[serde(default)]
    pub keys: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct TagsArg {
    /// Key-value string pairs to match. Returns heaps whose tags contain all
    /// of these pairs.
    pub tags: HashMap<String, String>,
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct FsPullArgs {
    /// Filesystem snapshot label name to resolve to its head CA id (see fs_ls).
    pub label: String,
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct FsLabelArgs {
    /// Label name to create or repoint.
    pub name: String,
    /// Filesystem snapshot content-addressed ID (hex), e.g. the `fs` value returned by run_js or fs_ls/fs_pull.
    pub ca_id: String,
    /// Optional commit-style note recorded on the label's reflog entry (max 4096 bytes).
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct FsLogArgs {
    /// Filesystem snapshot label name whose reflog (move history) to show.
    pub label: String,
    /// Return only the most recent N reflog entries. Omit for the full history.
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct FsPushArgs {
    /// Filesystem snapshot content-addressed ID (hex), e.g. the `fs` value returned by run_js or fs_ls/fs_pull.
    pub ca_id: String,
    /// Label to advance to `ca_id`. Required unless detach=true.
    #[serde(default)]
    pub label: Option<String>,
    /// The label head you pulled (CA id, hex). The push is rejected if the
    /// label moved since (reject-and-rebase). Omit only when creating a new
    /// label: pushing to an existing label without `expected` is rejected
    /// unless force=true.
    #[serde(default)]
    pub expected: Option<String>,
    /// Move the label to `ca_id` unconditionally, overriding the
    /// reject-and-rebase check (even if it advanced since `expected`, or
    /// `expected` was omitted).
    #[serde(default)]
    pub force: Option<bool>,
    /// Return the CA id without touching any label (status=detached).
    #[serde(default)]
    pub detach: Option<bool>,
    /// Optional commit-style note recorded on the label's reflog entry (max 4096 bytes).
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct FsResetArgs {
    /// Filesystem snapshot label name to reset (rollback).
    pub label: String,
    /// Filesystem snapshot content-addressed ID (hex), e.g. the `fs` value returned by run_js or fs_ls/fs_pull.
    pub ca_id: String,
    /// Allow resetting to a CA id that does not appear in the label's
    /// reflog. Default false: the CA id must appear in the reflog (see fs_log).
    #[serde(default)]
    pub allow_unlogged: Option<bool>,
    /// Optional commit-style note recorded on the label's reflog entry (max 4096 bytes).
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Deserialize, Serialize, schemars::JsonSchema)]
pub struct FsMergeArgs {
    /// CA id (hex) of one filesystem snapshot to merge (the "ours" side).
    pub ours: String,
    /// CA id (hex) of the other filesystem snapshot to merge (the "theirs" side).
    pub theirs: String,
    /// CA id (hex) of the snapshot both sides diverged from, so only paths
    /// both sides changed conflict. Omit for a 2-way merge.
    #[serde(default)]
    pub base: Option<String>,
    /// Auto-resolve remaining conflicts to this side: "ours" or "theirs".
    /// Omit to get conflict details back instead.
    #[serde(default)]
    pub prefer: Option<String>,
}

/// Replace the `run_js` tool's description with an operator-provided override,
/// if one was configured via `--run-js-description`. Other tools are left
/// untouched.
fn apply_run_js_description_override(tools: &mut [Tool], override_desc: Option<Arc<str>>) {
    if let Some(desc) = override_desc {
        for tool in tools.iter_mut() {
            if tool.name.as_ref() == "run_js" {
                tool.description = Some(desc.to_string().into());
            }
        }
    }
}

/// `run_js` description for a session-capable server WITHOUT heap persistence
/// (fs-only): it must not claim JS globals persist between calls.
const RUN_JS_FS_ONLY_DESC: &str = include_str!("run_js_tool_fs_only.md");

/// Heap-only tools (heap-tag management). Hidden when heap persistence is off.
const HEAP_ONLY_TOOLS: &[&str] = &[
    "get_heap_tags",
    "set_heap_tags",
    "delete_heap_tags",
    "query_heaps_by_tags",
];

/// Filesystem snapshot tools. Hidden when fs persistence is off.
const FS_TOOLS: &[&str] = &[
    "fs_ls", "fs_pull", "fs_label", "fs_log", "fs_push", "fs_reset", "fs_merge",
];

/// True if `name` is a tool that requires a capability the engine doesn't have.
fn tool_requires_missing_capability(name: &str, heap: bool, fs: bool) -> bool {
    (!heap && HEAP_ONLY_TOOLS.contains(&name)) || (!fs && FS_TOOLS.contains(&name))
}

/// Strip heap-specific `run_js` parameters (`heap`, `tags`) from a tool's input
/// schema when heap persistence is off, so the surface matches the capabilities.
fn strip_run_js_heap_params(tool: &mut Tool) {
    let schema = Arc::make_mut(&mut tool.input_schema);
    if let Some(props) = schema.get_mut("properties").and_then(|v| v.as_object_mut()) {
        props.remove("heap");
        props.remove("tags");
    }
    if let Some(required) = schema.get_mut("required").and_then(|v| v.as_array_mut()) {
        required.retain(|v| v.as_str() != Some("heap") && v.as_str() != Some("tags"));
    }
}

/// Restrict the McpService tool surface to the engine's enabled capabilities:
/// drop heap-only tools when heap is off and fs tools when fs is off, and pick a
/// `run_js` description / schema that matches (no "globals persist" when heap is
/// off). `run_js`, execution, and session tools are always kept.
fn filter_tools_by_capability(tools: &mut Vec<Tool>, heap: bool, fs: bool) {
    tools.retain(|t| {
        t.name.as_ref() != "execution_worker_seed_artifact"
            && !tool_requires_missing_capability(t.name.as_ref(), heap, fs)
    });
    if !heap {
        for tool in tools.iter_mut() {
            if tool.name.as_ref() == "run_js" {
                if fs {
                    tool.description = Some(RUN_JS_FS_ONLY_DESC.into());
                }
                strip_run_js_heap_params(tool);
            }
        }
    }
}

// ── McpService ──────────────────────────────────────────────────────────

#[derive(Clone)]
pub struct McpService {
    runtime: Arc<Engine>,
    skills: Option<Arc<Catalog>>,
    verifier: Option<Arc<SessionVerifier>>,
    /// Set once during `initialize` from X-MCP-Session-Id header.
    session_id: Arc<OnceLock<String>>,
    /// X-MCP-* headers from the initialize request, available for policy evaluation.
    mcp_headers: Arc<OnceLock<McpRequestHeaders>>,
    legacy: Arc<mcp_proxy::subscriptions::legacy::Connection>,
    /// Tool registry generated by `#[tool_router]`.
    tool_router: ToolRouter<McpService>,
    /// Authorizes private setup tools only on a disposable worker's stdio
    /// service. Long-lived public services always leave this false.
    execution_worker: bool,
    /// Backing store for asynchronous task execution (SEP-2663). Shared
    /// across service instances (see `with_task_manager`) so session-less
    /// clients can poll `tasks/get` from later requests.
    tasks: TaskManager,
}

impl McpService {
    /// Forward a tool call to the transport-agnostic dispatcher and wrap the
    /// result as a `CallToolResult`.
    async fn dispatch<T: Serialize>(
        &self,
        name: &str,
        args: &T,
    ) -> Result<CallToolResult, McpError> {
        let arguments_json = serde_json::to_string(args).unwrap_or_else(|_| "{}".to_string());
        let result = invoke_runtime_tool(
            &self.runtime,
            name,
            arguments_json,
            self.session_id.get().cloned(),
            self.mcp_headers.get(),
        )
        .await;
        tool_result(result)
    }
}

#[tool_router]
impl McpService {
    pub fn new(runtime: Arc<Engine>, verifier: Option<Arc<SessionVerifier>>) -> Self {
        Self {
            runtime,
            verifier,
            skills: None,
            session_id: Arc::new(OnceLock::new()),
            mcp_headers: Arc::new(OnceLock::new()),
            legacy: Arc::default(),
            tool_router: Self::tool_router(),
            execution_worker: false,
            tasks: TaskManager::new(),
        }
    }

    /// Pre-seed the session id (from `--session-id`/`MCP_V8_SESSION_ID`). Used
    /// for the stdio transport, where there is no X-MCP-Session-Id header. Over
    /// HTTP the header still sets the id during `initialize`; there the OnceLock
    /// is already filled here, so an explicit id takes precedence.
    pub fn with_session_id(self, session_id: Option<String>) -> Self {
        if let Some(sid) = session_id {
            let _ = self.session_id.set(sid);
        }
        self
    }

    /// Pre-seed request headers for the private stdio execution-worker
    /// transport, which has no HTTP initialize request to carry them.
    #[doc(hidden)]
    pub fn with_mcp_headers(self, headers: Option<McpRequestHeaders>) -> Self {
        if let Some(headers) = headers {
            let _ = self.mcp_headers.set(headers);
        }
        self
    }

    /// Enable private setup calls on a disposable execution worker.
    #[doc(hidden)]
    pub fn with_execution_worker_mode(mut self) -> Self {
        self.execution_worker = true;
        self.skills = None;
        self
    }

    pub fn with_skills(mut self, skills: Option<Arc<Catalog>>) -> Self {
        self.skills = skills;
        self
    }

    /// Share a `TaskManager` across service instances. The Streamable HTTP
    /// transport creates a fresh service per session — and per request for
    /// session-less (2026-07-28) clients — so task state must live outside
    /// the instance for `tasks/get` to find a task created by an earlier
    /// request.
    pub fn with_task_manager(mut self, tasks: TaskManager) -> Self {
        self.tasks = tasks;
        self
    }

    #[doc = include_str!("run_js_tool_description.md")]
    #[tool]
    pub async fn run_js(
        &self,
        Parameters(args): Parameters<RunJsArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.dispatch("run_js", &args).await
    }

    #[tool(
        description = "Get the status and result of an execution. Returns execution_id, status (running/completed/failed/cancelled/timed_out), result (if completed), heap (if stateful), fs (resulting filesystem snapshot CA id, if a mount was attached), error (if failed), started_at, and completed_at."
    )]
    pub async fn get_execution(
        &self,
        Parameters(args): Parameters<ExecutionIdArg>,
    ) -> Result<CallToolResult, McpError> {
        self.dispatch("get_execution", &args).await
    }

    #[tool(
        description = "Get paginated console output for an execution. Supports two modes: line-based (line_offset + line_limit) or byte-based (byte_offset + byte_limit). If byte_offset is provided, byte mode takes precedence. Response includes both line and byte coordinates for cross-referencing. Use next_line_offset or next_byte_offset from a previous response to resume reading."
    )]
    pub async fn get_execution_output(
        &self,
        Parameters(args): Parameters<GetExecutionOutputArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.dispatch("get_execution_output", &args).await
    }

    #[tool(
        description = "Cancel a running execution. Terminates the V8 isolate; cancellation is terminal — the execution ends with status cancelled and produces no result or heap snapshot. Cancelling an execution that is not running is an error. Returns { ok: true } on success."
    )]
    pub async fn cancel_execution(
        &self,
        Parameters(args): Parameters<ExecutionIdArg>,
    ) -> Result<CallToolResult, McpError> {
        self.dispatch("cancel_execution", &args).await
    }

    #[tool(
        description = "List all executions known to the server with their status. Returns { executions: [{ execution_id, status, started_at, completed_at }] }; use get_execution for a single execution's result."
    )]
    pub async fn list_executions(&self) -> Result<CallToolResult, McpError> {
        self.dispatch("list_executions", &json!({})).await
    }

    #[tool(
        description = "Fetch an artifact stored by run_js code via the artifact(key, mime, bytes) global. The payload is returned as a content block matching its mime type: image/* as an MCP image block (visible to the model), audio/* as an audio block, UTF-8 payloads as text, and other binary as base64 text. A JSON metadata block (key, mime_type, size_bytes, created_at, execution_id, encoding) comes first."
    )]
    pub async fn get_artifact(
        &self,
        Parameters(args): Parameters<ArtifactKeyArg>,
    ) -> Result<CallToolResult, McpError> {
        self.dispatch("get_artifact", &args).await
    }

    #[tool(
        description = "Get a one-time URL for uploading a file as an artifact over plain HTTP, so the file's bytes never pass through a tool call. Returns { url, method: \"PUT\", expires_at, max_bytes }: send the raw file as the request body, e.g. `curl -fsS -T ./file '<url>'`. The URL needs no other credentials, works once, and expires (default 10 minutes); max 16 MiB. Afterwards run_js code reads the file with `artifact.get(key)`. If `url` is absent the server has no public URL configured: append the returned `path` to the origin you reach the server at."
    )]
    pub async fn get_artifact_upload_url(
        &self,
        Parameters(args): Parameters<ArtifactUploadUrlArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.dispatch("get_artifact_upload_url", &args).await
    }

    #[tool(
        description = "List metadata (key, mime_type, size_bytes, created_at, execution_id) for all artifacts stored via the artifact(key, mime, bytes) global. Use get_artifact to fetch a payload."
    )]
    pub async fn list_artifacts(&self) -> Result<CallToolResult, McpError> {
        self.dispatch("list_artifacts", &json!({})).await
    }

    #[tool(description = "Internal execution-worker artifact setup")]
    pub async fn execution_worker_seed_artifact(
        &self,
        Parameters(args): Parameters<ExecutionWorkerArtifactArg>,
    ) -> Result<CallToolResult, McpError> {
        if !self.execution_worker {
            return tool_result(json!({ "error": "execution worker setup is unavailable" }).into());
        }
        let bytes = match base64::engine::general_purpose::STANDARD.decode(&args.data_base64) {
            Ok(bytes) => bytes,
            Err(error) => {
                return tool_result(
                    json!({ "error": format!("invalid execution worker artifact: {error}") })
                        .into(),
                );
            }
        };
        match self
            .runtime
            .put_artifact(&args.key, &args.mime_type, &bytes)
        {
            Ok(meta) => tool_result(json!({ "artifact": meta }).into()),
            Err(error) => tool_result(json!({ "error": error }).into()),
        }
    }

    #[tool(
        description = "List all named sessions (stateful mode only). Returns an array of session names that have been used via REST session fields or the X-MCP-Session-Id header."
    )]
    pub async fn list_sessions(&self) -> Result<CallToolResult, McpError> {
        self.dispatch("list_sessions", &json!({})).await
    }

    #[tool(
        description = "List all log entries for the current session (stateful mode only). Each entry contains the input heap hash, output heap hash, code executed, and timestamp. Use the fields parameter to select specific fields (comma-separated: index,input_heap,output_heap,code,timestamp)."
    )]
    pub async fn list_session_snapshots(
        &self,
        Parameters(args): Parameters<ListSessionSnapshotsArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.dispatch("list_session_snapshots", &args).await
    }

    #[tool(
        description = "Get tags for a heap snapshot (stateful mode only). Returns a map of key-value tags associated with the given heap content hash."
    )]
    pub async fn get_heap_tags(
        &self,
        Parameters(args): Parameters<HeapArg>,
    ) -> Result<CallToolResult, McpError> {
        self.dispatch("get_heap_tags", &args).await
    }

    #[tool(
        description = "Set or replace tags on a heap snapshot (stateful mode only). Provide a map of key-value string pairs. This replaces all existing tags for the heap."
    )]
    pub async fn set_heap_tags(
        &self,
        Parameters(args): Parameters<SetHeapTagsArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.dispatch("set_heap_tags", &args).await
    }

    #[tool(
        description = "Delete tags from a heap snapshot (stateful mode only). If keys is provided (comma-separated), only those tag keys are removed. If keys is omitted, all tags are deleted."
    )]
    pub async fn delete_heap_tags(
        &self,
        Parameters(args): Parameters<DeleteHeapTagsArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.dispatch("delete_heap_tags", &args).await
    }

    #[tool(
        description = "Query heap snapshots by tags (stateful mode only). Provide a map of key-value pairs to match. Returns all heaps whose tags contain all the specified key-value pairs."
    )]
    pub async fn query_heaps_by_tags(
        &self,
        Parameters(args): Parameters<TagsArg>,
    ) -> Result<CallToolResult, McpError> {
        self.dispatch("query_heaps_by_tags", &args).await
    }

    // ── fs snapshot tools ────────────────────────────────────────────────

    #[tool(
        description = "List filesystem snapshot labels. Returns each label name and its current head CA id (hex)."
    )]
    pub async fn fs_ls(&self) -> Result<CallToolResult, McpError> {
        self.dispatch("fs_ls", &json!({})).await
    }

    #[tool(
        description = "Resolve a filesystem snapshot label to its current head CA id (hex). Use this as the `fs` argument to run_js to mount it."
    )]
    pub async fn fs_pull(
        &self,
        Parameters(args): Parameters<FsPullArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.dispatch("fs_pull", &args).await
    }

    #[tool(
        description = "Create or repoint a filesystem snapshot label to a CA id (hex). Pass an optional `message` (a commit-style note) to record on the reflog entry."
    )]
    pub async fn fs_label(
        &self,
        Parameters(args): Parameters<FsLabelArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.dispatch("fs_label", &args).await
    }

    #[tool(
        description = "Show the reflog (move history) for a filesystem snapshot label, oldest first. Each entry has at, from, to (CA ids), op (create/push/reset/force), and an optional message. Use a `to` value as the ca_id for fs_reset. Pass `limit` to return only the most recent N entries (bounding the scan over long histories)."
    )]
    pub async fn fs_log(
        &self,
        Parameters(args): Parameters<FsLogArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.dispatch("fs_log", &args).await
    }

    #[tool(
        description = "Advance a filesystem snapshot label to a CA id (typically the `fs` value returned by a completed run_js execution). Default is reject-and-rebase: pass `expected` (the head you pulled) and the push fails if the label moved since. Set force=true to override, or detach=true to just return the CA id without touching the label. Pass an optional `message` (a commit-style note, max 4096 bytes) to record on the reflog entry."
    )]
    pub async fn fs_push(
        &self,
        Parameters(args): Parameters<FsPushArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.dispatch("fs_push", &args).await
    }

    #[tool(
        description = "Reset a filesystem snapshot label to an earlier CA id from its reflog (rollback). The CA id must appear in the label's reflog (see fs_log) unless allow_unlogged=true. Pass an optional `message` (a commit-style note) to record on the reflog entry."
    )]
    pub async fn fs_reset(
        &self,
        Parameters(args): Parameters<FsResetArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.dispatch("fs_reset", &args).await
    }

    #[tool(
        description = "Three-way merge two filesystem snapshots (CA ids) into a new snapshot. Pass `base` — the snapshot both sides diverged from (e.g. the label head you mounted before two runs) — so only paths BOTH sides changed conflict; omit it for a 2-way merge. Text files are merged at line level: edits to different lines of the same file auto-merge cleanly. On success returns the merged snapshot's ca_id (push it to a label separately). On conflict returns status=conflict with, per path: each side's content id (null = absent), kind (text/binary/sqlite/modify-delete), and for text the diff3 conflict `markers` plus unified `diff_ours`/`diff_theirs` so you can resolve at line level (edit the markers, write the file back, push). Set prefer=ours|theirs to auto-resolve remaining conflicts to that side."
    )]
    pub async fn fs_merge(
        &self,
        Parameters(args): Parameters<FsMergeArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.dispatch("fs_merge", &args).await
    }
}

impl McpService {
    fn skill_session(&self) -> Option<&str> {
        self.session_id.get().map(String::as_str)
    }
}

// A local skill URI always resolves in the catalog that owns it. A failed
// local lookup must never fall through to an upstream with the same name.
fn local_skill(runtime: &Engine, uri: &str) -> bool {
    runtime.mcp_client_manager().is_none()
        || uri
            .strip_prefix("skill://")
            .and_then(|rest| rest.split('/').next())
            .is_some_and(crate::skills::reserved_alias)
}

// In a mixed catalog, finish the local pages first. The last local page
// includes the first upstream page. A continuation then resumes only the
// proxy, whose cursor still authenticates the caller, method and position.
fn resume_proxy(request: &mut Option<PaginatedRequestParams>) -> bool {
    let Some(cursor) = request.as_mut().and_then(|p| p.cursor.as_mut()) else {
        return false;
    };
    let Some(id) = cursor.strip_prefix("proxy:") else {
        return false;
    };
    *cursor = id.to_owned();
    true
}

fn mark_proxy(cursor: &mut Option<String>) {
    if let Some(id) = cursor {
        id.insert_str(0, "proxy:");
    }
}

// Keep both primary adapters identical. The SDK uses concrete handler
// methods and the default implementations do not delegate to a common base.
macro_rules! proxy_methods {
    () => {
        async fn on_initialized(&self, _: rmcp::service::NotificationContext<RoleServer>) {
            self.legacy.ready();
        }

        #[allow(deprecated)]
        async fn set_level(
            &self,
            request: SetLevelRequestParams,
            mut context: RequestContext<RoleServer>,
        ) -> Result<(), McpError> {
            self.legacy.attach(&mut context)?;
            mcp_proxy::logging::set_level(&self.runtime, &context, request.level).await
        }

        async fn subscribe(
            &self,
            request: SubscribeRequestParams,
            mut context: RequestContext<RoleServer>,
        ) -> Result<(), McpError> {
            self.legacy.attach(&mut context)?;
            Box::pin(mcp_proxy::subscriptions::legacy::subscribe(
                &self.runtime,
                context,
                request.uri,
            ))
            .await
        }

        async fn unsubscribe(
            &self,
            request: UnsubscribeRequestParams,
            mut context: RequestContext<RoleServer>,
        ) -> Result<(), McpError> {
            self.legacy.attach(&mut context)?;
            mcp_proxy::subscriptions::legacy::unsubscribe(context, request.uri).await
        }

        async fn discover(
            &self,
            context: RequestContext<RoleServer>,
        ) -> Result<DiscoverResult, McpError> {
            if let Some(catalog) = &self.skills {
                catalog.caller(&context, self.skill_session())?;
            }
            let mut info = self.get_info();
            if mcp_proxy::progress::logging_available(
                self.runtime.mcp_client_manager().as_deref(),
                &context,
            ) {
                info.capabilities.logging = Some(Default::default());
            }
            Ok(DiscoverResult::from_server_info(
                self.supported_protocol_versions().into_owned(),
                info,
            ))
        }

        #[allow(deprecated)]
        async fn on_roots_list_changed(
            &self,
            context: rmcp::service::NotificationContext<RoleServer>,
        ) {
            if let Some(manager) = self.runtime.mcp_client_manager() {
                mcp_proxy::legacy::roots_changed(&manager, context);
            }
        }

        async fn on_custom_request(
            &self,
            request: CustomRequest,
            context: RequestContext<RoleServer>,
        ) -> Result<CustomResult, McpError> {
            if request.method.starts_with("events/") {
                let manager = self
                    .runtime
                    .mcp_client_manager()
                    .ok_or_else(mcp_proxy::unavailable)?;
                let router = ProxyRouter::native(&manager, &context);
                if !context
                    .protocol_version()
                    .is_some_and(|v| !v.has_initialize())
                    || !mcp_proxy::events::available(&manager)
                {
                    return Err(mcp_proxy::unavailable());
                }
                if request.method == "events/stream" {
                    return Box::pin(mcp_proxy::events::stream::dispatch(&router, request)).await;
                }
                return router
                    .run(mcp_proxy::events::dispatch(&router, request))
                    .await;
            }
            Box::pin(mcp_proxy::subscriptions::custom(
                &self.runtime,
                request,
                context,
            ))
            .await
        }

        async fn list_resources(
            &self,
            request: Option<PaginatedRequestParams>,
            context: RequestContext<RoleServer>,
        ) -> Result<ListResourcesResult, McpError> {
            let mut docs = if self.runtime.is_gateway_view() {
                Vec::new()
            } else {
                doc_resources(self.runtime.heap_enabled(), self.runtime.fs_enabled())
            };
            let manager = self.runtime.mcp_client_manager();
            let local = self.skills.as_ref().filter(|_| inline(&context));
            let mut request = request;
            if let Some(catalog) = local {
                let caller = catalog.caller(&context, self.skill_session())?;
                if manager.is_none() || !resume_proxy(&mut request) {
                    let cursor = request.take().and_then(|p| p.cursor);
                    let page = catalog
                        .view(&caller, None)
                        .await?
                        .resources(docs, None, cursor)?;
                    if page.next_cursor.is_some() || manager.is_none() {
                        return Ok(page);
                    }
                    docs = page.resources;
                }
            }
            let Some(manager) = manager else {
                return Ok(ListResourcesResult::with_all_items(docs));
            };
            let router = ProxyRouter::native(&manager, &context);
            let mut page = router
                .run(mcp_proxy::apps::bridge::list(
                    &self.runtime,
                    &router,
                    request,
                    docs,
                ))
                .await?;
            if local.is_some() {
                mark_proxy(&mut page.next_cursor);
            }
            Ok(page)
        }

        async fn list_resource_templates(
            &self,
            request: Option<PaginatedRequestParams>,
            context: RequestContext<RoleServer>,
        ) -> Result<ListResourceTemplatesResult, McpError> {
            let Some(manager) = self.runtime.mcp_client_manager() else {
                return Ok(ListResourceTemplatesResult::default());
            };
            let router = ProxyRouter::native(&manager, &context);
            router.run(router.list(request, Vec::new())).await
        }

        async fn read_resource(
            &self,
            request: ReadResourceRequestParams,
            mut context: RequestContext<RoleServer>,
        ) -> Result<ReadResourceResponse, McpError> {
            self.legacy.attach(&mut context)?;
            let docs = |extra| {
                read_doc_resource(
                    &request.uri,
                    self.runtime.heap_enabled(),
                    self.runtime.fs_enabled(),
                    extra,
                )
            };
            let is_doc = request.uri.starts_with("docs://");
            if is_doc && self.runtime.is_gateway_view() {
                return Err(McpError::resource_not_found("Unknown resource URI", None));
            }
            if let Some(catalog) = &self.skills
                && ((is_doc && inline(&context))
                    || (!is_doc && local_skill(&self.runtime, &request.uri)))
            {
                let caller = catalog.caller(&context, self.skill_session())?;
                if !is_doc {
                    return catalog
                        .view(&caller, Some(&request.uri))
                        .await?
                        .read(&request.uri)
                        .map(Into::into);
                }
                let extra = if request.uri == "docs://tools" {
                    catalog.author_tools(&caller).await?
                } else {
                    vec![]
                };
                let result = docs(extra)
                    .ok_or_else(|| McpError::invalid_params("Unknown resource URI", None))?;
                return Ok(result
                    .with_ttl_ms(0)
                    .with_cache_scope(CacheScope::Private)
                    .into());
            }
            if is_doc {
                return docs(vec![]).map(Into::into).ok_or_else(|| {
                    McpError::resource_not_found("Unknown local resource URI", None)
                });
            }
            let manager = self
                .runtime
                .mcp_client_manager()
                .ok_or_else(|| McpError::resource_not_found("Unknown resource URI", None))?;
            let router = ProxyRouter::native(&manager, &context);
            if request.uri.starts_with("ui://") {
                return router
                    .run(mcp_proxy::apps::bridge::read(
                        &self.runtime,
                        &router,
                        request,
                    ))
                    .await;
            }
            router.run(router.read(request)).await
        }

        async fn read_resource_directory(
            &self,
            request: ReadResourceDirectoryRequestParams,
            context: RequestContext<RoleServer>,
        ) -> Result<ReadResourceDirectoryResult, McpError> {
            if let Some(catalog) = &self.skills
                && local_skill(&self.runtime, &request.uri)
            {
                let caller = catalog.caller(&context, self.skill_session())?;
                return catalog.view(&caller, Some(&request.uri)).await?.resources(
                    vec![],
                    Some(&request.uri),
                    request.cursor,
                );
            }
            let manager = self
                .runtime
                .mcp_client_manager()
                .ok_or_else(mcp_proxy::unavailable)?;
            let router = ProxyRouter::native(&manager, &context);
            router.run(router.directory(request)).await
        }

        async fn list_skills(
            &self,
            request: Option<PaginatedRequestParams>,
            context: RequestContext<RoleServer>,
        ) -> Result<ListSkillsResult, McpError> {
            let manager = self.runtime.mcp_client_manager();
            let mut request = request;
            let mut skills = Vec::new();
            if let Some(catalog) = &self.skills {
                let caller = catalog.caller(&context, self.skill_session())?;
                let remote =
                    mcp_proxy::capabilities(manager.as_deref(), true, false).supports_skills();
                if !remote || !resume_proxy(&mut request) {
                    let cursor = request.take().and_then(|p| p.cursor);
                    let page = catalog.view(&caller, None).await?.list(cursor)?;
                    if page.next_cursor.is_some() || !remote {
                        return Ok(page);
                    }
                    skills = page.skills;
                }
            }
            let manager = manager.ok_or_else(mcp_proxy::unavailable)?;
            let router = ProxyRouter::native(&manager, &context);
            let mut page: ListSkillsResult = router.run(router.list(request, skills)).await?;
            if self.skills.is_some() {
                mark_proxy(&mut page.next_cursor);
            }
            Ok(page)
        }

        async fn get_skill(
            &self,
            request: GetSkillRequestParams,
            context: RequestContext<RoleServer>,
        ) -> Result<GetSkillResult, McpError> {
            if let Some(catalog) = &self.skills
                && local_skill(&self.runtime, &request.uri)
            {
                let caller = catalog.caller(&context, self.skill_session())?;
                return catalog
                    .view(&caller, Some(&request.uri))
                    .await?
                    .get(&request.uri);
            }
            let manager = self
                .runtime
                .mcp_client_manager()
                .ok_or_else(mcp_proxy::unavailable)?;
            let router = ProxyRouter::native(&manager, &context);
            router.run(router.skill(request)).await
        }

        async fn list_prompts(
            &self,
            request: Option<PaginatedRequestParams>,
            context: RequestContext<RoleServer>,
        ) -> Result<ListPromptsResult, McpError> {
            let manager = self
                .runtime
                .mcp_client_manager()
                .ok_or_else(mcp_proxy::unavailable)?;
            let router = ProxyRouter::native(&manager, &context);
            router.run(router.list(request, Vec::new())).await
        }

        async fn get_prompt(
            &self,
            request: GetPromptRequestParams,
            mut context: RequestContext<RoleServer>,
        ) -> Result<GetPromptResponse, McpError> {
            self.legacy.attach(&mut context)?;
            let manager = self
                .runtime
                .mcp_client_manager()
                .ok_or_else(mcp_proxy::unavailable)?;
            let router = ProxyRouter::native(&manager, &context);
            router.run(router.prompt(request)).await
        }

        async fn complete(
            &self,
            request: CompleteRequestParams,
            context: RequestContext<RoleServer>,
        ) -> Result<CompleteResult, McpError> {
            let manager = self
                .runtime
                .mcp_client_manager()
                .ok_or_else(mcp_proxy::unavailable)?;
            let router = ProxyRouter::native(&manager, &context);
            router.run(router.complete(request)).await
        }

        // rmcp's synchronous schema lookup has no verified request context.
        // Authoring tools are resolved only by the guarded handlers above.
        fn get_tool(&self, name: &str) -> Option<Tool> {
            if self.runtime.is_gateway_view() {
                return mcp_proxy::tools::get(&self.runtime, name);
            }
            self.tool_router
                .get(name)
                .cloned()
                .or_else(|| mcp_proxy::tools::get(&self.runtime, name))
                .or_else(|| {
                    self.runtime.http_functions.get()?;
                    crate::http_functions::tools()
                        .into_iter()
                        .find(|tool| tool.name.as_ref() == name)
                })
        }

        async fn list_tools(
            &self,
            _request: Option<PaginatedRequestParams>,
            context: RequestContext<RoleServer>,
        ) -> Result<ListToolsResult, McpError> {
            let mut page = mcp_proxy::tools::list(&self.runtime, &context).await?;
            if let Some(catalog) = &self.skills {
                page.tools
                    .retain(|t| !matches!(t.name.as_ref(), "register_skill" | "edit_skill"));
                if inline(&context) {
                    let caller = catalog.caller(&context, self.skill_session())?;
                    page.tools.extend(catalog.author_tools(&caller).await?);
                }
            }
            Ok(page)
        }
    };
}

fn inline(context: &RequestContext<RoleServer>) -> bool {
    context.meta.protocol_version() == Some(ProtocolVersion::V_2026_07_28)
}

async fn call_author_tool(
    catalog: Option<&Catalog>,
    context: &RequestContext<RoleServer>,
    session: Option<&str>,
    request: CallToolRequestParams,
) -> Result<CallToolResponse, McpError> {
    let catalog = catalog
        .filter(|c| c.allows_edits())
        .ok_or_else(|| McpError::invalid_params("Unknown tool", None))?;
    let caller = catalog.caller(context, session)?;
    let args = serde_json::Value::Object(request.arguments.unwrap_or_default());
    let result =
        match crate::mcp_dispatch::author_skill(catalog, &caller, &request.name, args).await {
            Ok(value) => CallToolResult::success(vec![ContentBlock::json(value)?]),
            Err(error) => CallToolResult::error(vec![ContentBlock::text(error)]),
        };
    Ok(result.into())
}

impl ServerHandler for McpService {
    fn get_info(&self) -> ServerConfig {
        let instructions = self.runtime.instructions_override()
            .map(|s| s.to_string())
            .unwrap_or_else(|| {
                let mode = match (self.runtime.heap_enabled(), self.runtime.fs_enabled()) {
                    (true, true) => "with per-session V8 heap persistence (globals persist across calls) and a per-session content-addressed filesystem at /work",
                    (true, false) => "with per-session V8 heap persistence (globals persist across calls)",
                    (false, true) => "with a per-session content-addressed filesystem at /work (files persist across calls; JS globals do NOT)",
                    (false, false) => "stateless (no state persists between calls)",
                };
                format!(
                    "JavaScript execution service {mode}. \
                     Use resources/list and resources/read to explore docs://readme, \
                     docs://llms-txt, docs://openapi, and docs://tools before calling tools."
                )
            });
        ServerConfig::new(mcp_proxy::capabilities(
            self.runtime.mcp_client_manager().as_deref(),
            true,
            self.skills.is_some(),
        ))
        .with_instructions(instructions)
    }

    proxy_methods!();

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        mut context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        self.legacy.attach(&mut context)?;
        // Session-less (2026-07-28) clients never send `initialize`, but each
        // of their requests gets a fresh service instance, so first-call
        // capture here sees that request's own headers.
        if self.mcp_headers.get().is_none() && self.session_id.get().is_none() {
            capture_mcp_headers(
                &context,
                Some(&self.session_id),
                &self.mcp_headers,
                self.verifier.as_ref(),
            )
            .await;
        }
        if self.runtime.is_gateway_view() {
            return Box::pin(mcp_proxy::tools::call(&self.runtime, &request, &context))
                .await
                .unwrap_or_else(|| Err(McpError::invalid_params("Unknown tool", None)));
        }
        if self.skills.is_some() && matches!(request.name.as_ref(), "register_skill" | "edit_skill")
        {
            return call_author_tool(
                self.skills.as_deref(),
                &context,
                self.skill_session(),
                request,
            )
            .await;
        }
        if crate::http_functions::is_management_tool(&request.name) {
            let args = request
                .arguments
                .clone()
                .map(serde_json::Value::Object)
                .unwrap_or_else(|| serde_json::json!({}));
            let value = crate::http_functions::call_tool(&self.runtime, &request.name, args).await;
            let failed = value.get("error").is_some();
            let content = vec![ContentBlock::json(value)?];
            let result = if failed {
                CallToolResult::error(content)
            } else {
                CallToolResult::success(content)
            };
            return Ok(result.into());
        }
        if let Some(result) = self
            .runtime
            .upstream_mcp_stub_call_response(&request.name, request.arguments.as_ref())
        {
            return Ok(result.into());
        }
        // WASM module stubs return run_js usage instructions instead of dispatching.
        if let Some(result) = self
            .runtime
            .wasm_stub_call_response(&request.name, request.arguments.as_ref())
        {
            return Ok(result.into());
        }
        if let Some(result) =
            Box::pin(mcp_proxy::tools::call(&self.runtime, &request, &context)).await
        {
            return result;
        }
        // SEP-2663: run_js (the long-running tool) executes as a task when
        // the client declared the tasks extension capability, unless it asked
        // to hold this invocation open with wait=true.
        if request.name.as_ref() == "run_js"
            && !request
                .arguments
                .as_ref()
                .and_then(|args| args.get("wait"))
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false)
            && context
                .client_capabilities()
                .is_some_and(|caps| caps.supports_tasks())
        {
            let task = spawn_run_js_task(
                &self.tasks,
                Caller::new(&context),
                self.runtime.clone(),
                arguments_to_json(request.arguments.as_ref()),
                self.session_id.get().cloned(),
                self.mcp_headers.get().cloned(),
            );
            return Ok(CallToolResponse::Task(CreateTaskResult::new(task)));
        }
        JS_CALLER
            .scope(
                Caller::new(&context),
                self.tool_router
                    .call(ToolCallContext::new(self, request, context)),
            )
            .await
    }

    async fn get_task(
        &self,
        request: GetTaskParams,
        context: RequestContext<RoleServer>,
    ) -> Result<GetTaskResult, McpError> {
        if mcp_proxy::tasks::is_remote(&request.task_id) {
            return mcp_proxy::tasks::get(&self.runtime, &context, request).await;
        }
        Ok(GetTaskResult::new(self.tasks.get_task(&request.task_id)?))
    }

    async fn update_task(
        &self,
        request: UpdateTaskParams,
        context: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        if mcp_proxy::tasks::is_remote(&request.task_id) {
            return mcp_proxy::tasks::update(&self.runtime, &context, request).await;
        }
        self.tasks
            .update_task(&request.task_id, request.input_responses)
    }

    async fn cancel_task(
        &self,
        request: CancelTaskParams,
        context: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        if mcp_proxy::tasks::is_remote(&request.task_id) {
            return mcp_proxy::tasks::cancel(&self.runtime, &context, request).await;
        }
        self.tasks.cancel_task(&request.task_id)
    }

    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, McpError> {
        capture_mcp_headers(
            &context,
            Some(&self.session_id),
            &self.mcp_headers,
            self.verifier.as_ref(),
        )
        .await;
        context.peer.set_peer_info(request.clone());
        let mut response = self.negotiate_initialize(&request)?;
        response.capabilities =
            mcp_proxy::capabilities(self.runtime.mcp_client_manager().as_deref(), false, false);
        self.legacy
            .initialize(&self.runtime, context, &mut response.capabilities)
            .await?;
        Ok(response)
    }
}

// ── StatelessMcpService ─────────────────────────────────────────────────
//
// Stateless shell mode: single `run_js` tool that executes code and returns
// console output directly. No execution IDs are exposed to callers — session
// isolation is automatic.

#[derive(Clone)]
pub struct StatelessMcpService {
    runtime: Arc<Engine>,
    skills: Option<Arc<Catalog>>,
    verifier: Option<Arc<SessionVerifier>>,
    /// X-MCP-* headers from the initialize request, available for policy evaluation.
    mcp_headers: Arc<OnceLock<McpRequestHeaders>>,
    legacy: Arc<mcp_proxy::subscriptions::legacy::Connection>,
    tool_router: ToolRouter<StatelessMcpService>,
    /// Backing store for asynchronous task execution (SEP-2663). Shared
    /// across service instances (see `with_task_manager`).
    tasks: TaskManager,
}

#[tool_router]
impl StatelessMcpService {
    pub fn new(runtime: Arc<Engine>, verifier: Option<Arc<SessionVerifier>>) -> Self {
        Self {
            runtime,
            verifier,
            skills: None,
            mcp_headers: Arc::new(OnceLock::new()),
            legacy: Arc::default(),
            tool_router: Self::tool_router(),
            tasks: TaskManager::new(),
        }
    }

    pub fn with_skills(mut self, skills: Option<Arc<Catalog>>) -> Self {
        self.skills = skills;
        self
    }

    /// Share a `TaskManager` across service instances (see
    /// `McpService::with_task_manager`).
    pub fn with_task_manager(mut self, tasks: TaskManager) -> Self {
        self.tasks = tasks;
        self
    }

    #[doc = include_str!("run_js_tool_stateless.md")]
    #[tool]
    pub async fn run_js(
        &self,
        Parameters(args): Parameters<StatelessRunJsArgs>,
    ) -> Result<CallToolResult, McpError> {
        let arguments_json = serde_json::to_string(&args).unwrap_or_else(|_| "{}".to_string());
        let result = invoke_runtime_tool(
            &self.runtime,
            "run_js",
            arguments_json,
            None,
            self.mcp_headers.get(),
        )
        .await;
        tool_result(result)
    }

    #[tool(
        description = "Fetch an artifact stored by run_js code via the artifact(key, mime, bytes) global. The payload is returned as a content block matching its mime type: image/* as an MCP image block (visible to the model), audio/* as an audio block, UTF-8 payloads as text, and other binary as base64 text. A JSON metadata block (key, mime_type, size_bytes, created_at, execution_id, encoding) comes first."
    )]
    pub async fn get_artifact(
        &self,
        Parameters(args): Parameters<ArtifactKeyArg>,
    ) -> Result<CallToolResult, McpError> {
        let result = invoke_runtime_tool(
            &self.runtime,
            "get_artifact",
            serde_json::to_string(&args).unwrap_or_else(|_| "{}".to_string()),
            None,
            self.mcp_headers.get(),
        )
        .await;
        tool_result(result)
    }

    #[tool(
        description = "Get a one-time URL for uploading a file as an artifact over plain HTTP, so the file's bytes never pass through a tool call. Returns { url, method: \"PUT\", expires_at, max_bytes }: send the raw file as the request body, e.g. `curl -fsS -T ./file '<url>'`. The URL needs no other credentials, works once, and expires (default 10 minutes); max 16 MiB. Afterwards run_js code reads the file with `artifact.get(key)`. If `url` is absent the server has no public URL configured: append the returned `path` to the origin you reach the server at."
    )]
    pub async fn get_artifact_upload_url(
        &self,
        Parameters(args): Parameters<ArtifactUploadUrlArgs>,
    ) -> Result<CallToolResult, McpError> {
        let result = invoke_runtime_tool(
            &self.runtime,
            "get_artifact_upload_url",
            serde_json::to_string(&args).unwrap_or_else(|_| "{}".to_string()),
            None,
            self.mcp_headers.get(),
        )
        .await;
        tool_result(result)
    }

    #[tool(
        description = "List metadata (key, mime_type, size_bytes, created_at, execution_id) for all artifacts stored via the artifact(key, mime, bytes) global. Use get_artifact to fetch a payload."
    )]
    pub async fn list_artifacts(&self) -> Result<CallToolResult, McpError> {
        let result = invoke_runtime_tool(
            &self.runtime,
            "list_artifacts",
            "{}".to_string(),
            None,
            self.mcp_headers.get(),
        )
        .await;
        tool_result(result)
    }
}

impl StatelessMcpService {
    fn skill_session(&self) -> Option<&str> {
        None
    }
}

impl ServerHandler for StatelessMcpService {
    fn get_info(&self) -> ServerConfig {
        let instructions = self
            .runtime
            .instructions_override()
            .map(|s| s.to_string())
            .unwrap_or_else(|| {
                "JavaScript execution service (stateless mode — no heap persistence). \
                 Use resources/list and resources/read to explore docs://readme, \
                 docs://llms-txt, docs://openapi, and docs://tools before calling tools."
                    .to_string()
            });
        ServerConfig::new(mcp_proxy::capabilities(
            self.runtime.mcp_client_manager().as_deref(),
            true,
            self.skills.is_some(),
        ))
        .with_instructions(instructions)
    }

    proxy_methods!();

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        mut context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        self.legacy.attach(&mut context)?;
        // Session-less (2026-07-28) clients never send `initialize`; capture
        // this request's headers on the fresh per-request service instance.
        if self.mcp_headers.get().is_none() {
            capture_mcp_headers(&context, None, &self.mcp_headers, self.verifier.as_ref()).await;
        }
        if self.runtime.is_gateway_view() {
            return Box::pin(mcp_proxy::tools::call(&self.runtime, &request, &context))
                .await
                .unwrap_or_else(|| Err(McpError::invalid_params("Unknown tool", None)));
        }
        if self.skills.is_some() && matches!(request.name.as_ref(), "register_skill" | "edit_skill")
        {
            return call_author_tool(
                self.skills.as_deref(),
                &context,
                self.skill_session(),
                request,
            )
            .await;
        }
        if crate::http_functions::is_management_tool(&request.name) {
            let args = request
                .arguments
                .clone()
                .map(serde_json::Value::Object)
                .unwrap_or_else(|| serde_json::json!({}));
            let value = crate::http_functions::call_tool(&self.runtime, &request.name, args).await;
            let failed = value.get("error").is_some();
            let content = vec![ContentBlock::json(value)?];
            let result = if failed {
                CallToolResult::error(content)
            } else {
                CallToolResult::success(content)
            };
            return Ok(result.into());
        }
        if let Some(result) = self
            .runtime
            .upstream_mcp_stub_call_response(&request.name, request.arguments.as_ref())
        {
            return Ok(result.into());
        }
        if let Some(result) = self
            .runtime
            .wasm_stub_call_response(&request.name, request.arguments.as_ref())
        {
            return Ok(result.into());
        }
        if let Some(result) =
            Box::pin(mcp_proxy::tools::call(&self.runtime, &request, &context)).await
        {
            return result;
        }
        // SEP-2663: run_js executes as a task when the client declared the
        // tasks extension capability.
        if request.name.as_ref() == "run_js"
            && context
                .client_capabilities()
                .is_some_and(|caps| caps.supports_tasks())
        {
            let task = spawn_run_js_task(
                &self.tasks,
                Caller::new(&context),
                self.runtime.clone(),
                arguments_to_json(request.arguments.as_ref()),
                None,
                self.mcp_headers.get().cloned(),
            );
            return Ok(CallToolResponse::Task(CreateTaskResult::new(task)));
        }
        JS_CALLER
            .scope(
                Caller::new(&context),
                self.tool_router
                    .call(ToolCallContext::new(self, request, context)),
            )
            .await
    }

    async fn get_task(
        &self,
        request: GetTaskParams,
        context: RequestContext<RoleServer>,
    ) -> Result<GetTaskResult, McpError> {
        if mcp_proxy::tasks::is_remote(&request.task_id) {
            return mcp_proxy::tasks::get(&self.runtime, &context, request).await;
        }
        Ok(GetTaskResult::new(self.tasks.get_task(&request.task_id)?))
    }

    async fn update_task(
        &self,
        request: UpdateTaskParams,
        context: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        if mcp_proxy::tasks::is_remote(&request.task_id) {
            return mcp_proxy::tasks::update(&self.runtime, &context, request).await;
        }
        self.tasks
            .update_task(&request.task_id, request.input_responses)
    }

    async fn cancel_task(
        &self,
        request: CancelTaskParams,
        context: RequestContext<RoleServer>,
    ) -> Result<(), McpError> {
        if mcp_proxy::tasks::is_remote(&request.task_id) {
            return mcp_proxy::tasks::cancel(&self.runtime, &context, request).await;
        }
        self.tasks.cancel_task(&request.task_id)
    }

    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, McpError> {
        capture_mcp_headers(&context, None, &self.mcp_headers, self.verifier.as_ref()).await;
        context.peer.set_peer_info(request.clone());
        let mut response = self.negotiate_initialize(&request)?;
        response.capabilities =
            mcp_proxy::capabilities(self.runtime.mcp_client_manager().as_deref(), false, false);
        self.legacy
            .initialize(&self.runtime, context, &mut response.capabilities)
            .await?;
        Ok(response)
    }
}

struct McpHeaderLogSummary<'a> {
    header_names: Vec<&'a str>,
    header_count: usize,
}

fn mcp_header_log_summary(headers: &HashMap<String, String>) -> McpHeaderLogSummary<'_> {
    let mut header_names: Vec<&str> = headers.keys().map(String::as_str).collect();
    header_names.sort_unstable();
    McpHeaderLogSummary {
        header_count: header_names.len(),
        header_names,
    }
}

/// Shared initialize-time header handling: authenticated-principal propagation,
/// X-MCP-* header capture, and (optionally) the session id.
pub(crate) async fn capture_mcp_headers(
    context: &RequestContext<RoleServer>,
    session_id: Option<&Arc<OnceLock<String>>>,
    mcp_headers: &Arc<OnceLock<McpRequestHeaders>>,
    verifier: Option<&Arc<SessionVerifier>>,
) {
    let Some(http_request_part) = context.extensions.get::<axum::http::request::Parts>() else {
        return;
    };
    let request_headers = &http_request_part.headers;
    let request_uri = &http_request_part.uri;
    // Log header NAMES only: values can carry credentials (Authorization,
    // Cookie, agent-session), which must not reach logs at any level.
    let request_header_names: Vec<&str> =
        request_headers.keys().map(|name| name.as_str()).collect();
    tracing::debug!(
        ?request_header_names,
        %request_uri,
        "capturing MCP request headers"
    );

    if verifier.is_some() {
        match http_request_part.extensions.get::<AuthenticatedPrincipal>() {
            Some(principal) => tracing::info!(
                issuer = principal.issuer(),
                "authenticated JWT principal propagated to MCP handler"
            ),
            None => tracing::warn!("authenticated JWT principal missing from MCP request"),
        }
    }

    let mut mcp_header_map = HashMap::new();
    for (name, value) in request_headers.iter() {
        if let Some(key) = name.as_str().strip_prefix("x-mcp-") {
            if let Ok(v) = value.to_str() {
                mcp_header_map.insert(key.to_string(), v.to_string());
            }
        }
    }

    if let Some(session_id) = session_id {
        if let Some(sid) = mcp_header_map.get("session-id") {
            tracing::info!("Session ID captured from X-MCP-Session-Id header");
            let _ = session_id.set(sid.clone());
        }
    }

    if !mcp_header_map.is_empty() {
        let header_summary = mcp_header_log_summary(&mcp_header_map);
        tracing::info!(
            header_names = ?header_summary.header_names,
            header_count = header_summary.header_count,
            "X-MCP-* headers captured"
        );
        let _ = mcp_headers.set(McpRequestHeaders {
            values: mcp_header_map,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{apply_run_js_description_override, mcp_header_log_summary};
    use rmcp::model::Tool;
    use std::collections::HashMap;
    use std::sync::Arc;

    fn tool(name: &'static str, desc: &'static str) -> Tool {
        Tool::new(name, desc, Arc::new(serde_json::Map::new()))
    }

    #[test]
    fn override_replaces_only_run_js_description() {
        let mut tools = vec![tool("run_js", "original"), tool("get_execution", "other")];
        apply_run_js_description_override(&mut tools, Some(Arc::from("custom description")));

        assert_eq!(tools[0].description.as_deref(), Some("custom description"));
        // Non-run_js tools are untouched.
        assert_eq!(tools[1].description.as_deref(), Some("other"));
    }

    #[test]
    fn no_override_leaves_descriptions_unchanged() {
        let mut tools = vec![tool("run_js", "original")];
        apply_run_js_description_override(&mut tools, None);
        assert_eq!(tools[0].description.as_deref(), Some("original"));
    }

    #[test]
    fn mcp_header_log_summary_omits_values() {
        let headers = HashMap::from([
            (
                "session-id".to_string(),
                "sentinel-session-secret".to_string(),
            ),
            ("tenant".to_string(), "sentinel-tenant-secret".to_string()),
        ]);

        let summary = mcp_header_log_summary(&headers);
        assert_eq!(summary.header_count, 2);
        assert_eq!(summary.header_names, vec!["session-id", "tenant"]);

        let formatted_names = format!("{:?}", summary.header_names);
        assert!(!formatted_names.contains("sentinel-session-secret"));
        assert!(!formatted_names.contains("sentinel-tenant-secret"));
    }

    use super::filter_tools_by_capability;

    fn run_js_with_heap_param() -> Tool {
        let mut schema = serde_json::Map::new();
        let mut props = serde_json::Map::new();
        props.insert("code".to_string(), serde_json::json!({"type": "string"}));
        props.insert("heap".to_string(), serde_json::json!({"type": "string"}));
        props.insert("fs".to_string(), serde_json::json!({"type": "string"}));
        props.insert("tags".to_string(), serde_json::json!({"type": "object"}));
        schema.insert("properties".to_string(), serde_json::Value::Object(props));
        Tool::new("run_js", "heapy", Arc::new(schema))
    }

    fn names(tools: &[Tool]) -> Vec<String> {
        tools.iter().map(|t| t.name.to_string()).collect()
    }

    fn full_surface() -> Vec<Tool> {
        vec![
            run_js_with_heap_param(),
            tool("get_execution", "x"),
            tool("get_heap_tags", "x"),
            tool("set_heap_tags", "x"),
            tool("query_heaps_by_tags", "x"),
            tool("fs_ls", "x"),
            tool("fs_push", "x"),
        ]
    }

    fn run_js_props(tools: &[Tool]) -> Vec<String> {
        let rj = tools.iter().find(|t| t.name.as_ref() == "run_js").unwrap();
        rj.input_schema
            .get("properties")
            .and_then(|v| v.as_object())
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default()
    }

    #[test]
    fn fs_only_hides_heap_tools_and_params() {
        let mut tools = full_surface();
        filter_tools_by_capability(&mut tools, false, true);
        let n = names(&tools);
        assert!(n.contains(&"run_js".to_string()));
        assert!(n.contains(&"fs_ls".to_string()));
        // Heap-tag tools gone.
        assert!(!n.contains(&"get_heap_tags".to_string()));
        assert!(!n.contains(&"query_heaps_by_tags".to_string()));
        // run_js loses heap/tags params but keeps code/fs.
        let props = run_js_props(&tools);
        assert!(props.contains(&"code".to_string()));
        assert!(props.contains(&"fs".to_string()));
        assert!(!props.contains(&"heap".to_string()));
        assert!(!props.contains(&"tags".to_string()));
        // Description must not promise globals persist.
        let rj = tools.iter().find(|t| t.name.as_ref() == "run_js").unwrap();
        assert!(rj.description.as_deref().unwrap().contains("globals"));
    }

    #[test]
    fn heap_only_hides_fs_tools_keeps_heap_params() {
        let mut tools = full_surface();
        filter_tools_by_capability(&mut tools, true, false);
        let n = names(&tools);
        assert!(n.contains(&"get_heap_tags".to_string()));
        assert!(!n.contains(&"fs_ls".to_string()));
        assert!(!n.contains(&"fs_push".to_string()));
        // heap param retained when heap is on.
        assert!(run_js_props(&tools).contains(&"heap".to_string()));
    }

    #[test]
    fn both_keeps_everything() {
        let mut tools = full_surface();
        filter_tools_by_capability(&mut tools, true, true);
        let n = names(&tools);
        assert!(n.contains(&"get_heap_tags".to_string()));
        assert!(n.contains(&"fs_ls".to_string()));
        assert!(run_js_props(&tools).contains(&"heap".to_string()));
    }
}
