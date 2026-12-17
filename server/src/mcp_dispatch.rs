//! Transport-agnostic MCP tool dispatch.
//!
//! Both the primary rmcp handler (`mcp.rs`, Streamable HTTP + stdio + native
//! tasks) and the legacy SSE handler (`mcp_sse.rs`, backed by the vendored rmcp
//! 0.1.5 SSE server transport) route tool calls through here, so the actual
//! tool logic lives in exactly one place regardless of which rmcp version
//! frames the request/response.
//!
//! Each function takes the tool arguments as a `serde_json::Value` object and
//! returns the tool's result as a `ToolResponse` (a JSON body plus any
//! rendered artifact content blocks); the per-transport handlers map that
//! into their respective `CallToolResult` types.

use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{Value, json};

use crate::engine::{Engine, FsSnapshotPolicyContext};
use crate::engine::artifacts::{
    ArtifactContent, ArtifactMeta, DEFAULT_UPLOAD_TTL_SECS, MAX_ARTIFACT_BYTES,
};
use crate::engine::guest::StatelessResult;
use crate::engine::heap_tags::HeapTagEntry;
use crate::engine::host_tools::HostToolRun;

/// Transport-agnostic tool result: a JSON body plus extra content blocks
/// (rendered artifacts) the transport appends after the JSON. Image and audio
/// artifacts become MCP `ImageContent`/`AudioContent` blocks — the spec's way
/// to put an image in front of the model — everything else becomes text.
pub struct ToolResponse {
    pub json: Value,
    pub artifacts: Vec<ArtifactContent>,
}

impl From<Value> for ToolResponse {
    fn from(json: Value) -> Self {
        Self {
            json,
            artifacts: Vec::new(),
        }
    }
}

/// This entry point requires a caller constructed by the public transport.
/// Native ToolCallRequest fields cannot establish an agent identity.
pub(crate) async fn author_skill(
    catalog: &crate::skills::Catalog,
    caller: &crate::skills::Caller,
    name: &str,
    args: Value,
) -> Result<Value, String> {
    catalog.publish(caller, name, args).await
}

/// Dispatch a tool call by name. `args` is the arguments object (may be null).
pub async fn call_tool(
    runtime: &Engine,
    session_id: Option<&str>,
    mcp_headers: Option<&Value>,
    name: &str,
    args: &Value,
) -> ToolResponse {
    let fs_context = FsSnapshotPolicyContext::new(session_id, mcp_headers);
    match name {
        "run_js" => run_js(runtime, session_id, mcp_headers, args).await.into(),
        "get_execution" => get_execution(runtime, args).into(),
        "get_execution_output" => get_execution_output(runtime, args).into(),
        "cancel_execution" => cancel_execution(runtime, args).into(),
        "list_executions" => list_executions(runtime).into(),
        "list_sessions" => list_sessions(runtime).await.into(),
        "list_session_snapshots" => list_session_snapshots(runtime, session_id, args)
            .await
            .into(),
        "get_artifact" => get_artifact(runtime, args),
        "get_artifact_upload_url" => get_artifact_upload_url(runtime, args).into(),
        "list_artifacts" => list_artifacts(runtime).into(),
        "get_heap_tags" => get_heap_tags(runtime, args).await.into(),
        "set_heap_tags" => set_heap_tags(runtime, args).await.into(),
        "delete_heap_tags" => delete_heap_tags(runtime, args).await.into(),
        "query_heaps_by_tags" => query_heaps_by_tags(runtime, args).await.into(),
        "fs_ls" => fs_ls(runtime, fs_context).await.into(),
        "fs_pull" => fs_pull(runtime, fs_context, args).await.into(),
        "fs_label" => fs_label(runtime, fs_context, args).await.into(),
        "fs_log" => fs_log(runtime, fs_context, args).await.into(),
        "fs_push" => fs_push(runtime, fs_context, args).await.into(),
        "fs_reset" => fs_reset(runtime, fs_context, args).await.into(),
        "fs_merge" => fs_merge(runtime, fs_context, args).await.into(),
        other => json!({ "error": format!("unknown tool: {other}") }).into(),
    }
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(Value::as_str)
}

fn string_arg(args: &Value, key: &str) -> Option<String> {
    str_arg(args, key).map(str::to_string)
}

fn map_arg(args: &Value, key: &str) -> Option<HashMap<String, String>> {
    let obj = args.get(key)?.as_object()?;
    let mut m = HashMap::new();
    for (k, v) in obj {
        if let Some(s) = v.as_str() {
            m.insert(k.clone(), s.to_string());
        }
    }
    Some(m)
}

fn heap_memory_max_mb_arg(args: &Value) -> Result<Option<usize>, String> {
    args.get("heap_memory_max_mb")
        .and_then(Value::as_u64)
        .map(|mb| {
            usize::try_from(mb)
                .map_err(|_| "heap_memory_max_mb is too large for this platform".to_string())
        })
        .transpose()
}

pub(crate) async fn submit_run_js(
    runtime: &Engine,
    session_id: Option<&str>,
    mcp_headers: Option<&Value>,
    args: &Value,
    host_tools: Option<Arc<HostToolRun>>,
) -> Result<String, String> {
    let mut req = runtime.run_js(string_arg(args, "code").unwrap_or_default());
    req = req.maybe_file(string_arg(args, "file"));
    if let Some(h) = string_arg(args, "heap") {
        req = req.heap(h);
    }
    req = req.maybe_fs(string_arg(args, "fs"));
    if let Some(s) = session_id {
        req = req.session(s.to_string());
    }
    if let Some(mb) = heap_memory_max_mb_arg(args)? {
        req = req.heap_memory_max_mb(mb);
    }
    if let Some(secs) = args.get("execution_timeout_secs").and_then(Value::as_u64) {
        req = req.execution_timeout_secs(secs);
    }
    if let Some(tags) = map_arg(args, "tags") {
        req = req.tags(tags);
    }
    req = req.maybe_mcp_headers(mcp_headers.cloned());
    req.maybe_host_tools(host_tools).execute().await
}

pub async fn run_js(
    runtime: &Engine,
    session_id: Option<&str>,
    mcp_headers: Option<&Value>,
    args: &Value,
) -> Value {
    let wait = args.get("wait").and_then(Value::as_bool).unwrap_or(false);
    if runtime.is_execution_worker() {
        if let Err(error) = runtime.artifact_store().and_then(|store| store.mark_worker_seeded()) {
            return json!({ "error": error });
        }
    }
    let execution_id = match submit_run_js(runtime, session_id, mcp_headers, args, None).await {
        Ok(id) => id,
        Err(e) if wait || runtime.is_execution_worker() => return json!({"error": e}),
        Err(e) => format!("error: {}", e),
    };
    if wait {
        return wait_for_execution(runtime, execution_id).await;
    }
    json!({ "execution_id": execution_id })
}

/// Wait without holding the engine lifecycle lock. Cancellation changes the
/// visible status before V8 and persistence stop; the activity guard is authoritative.
pub(crate) async fn wait_for_execution(runtime: &Engine, execution_id: String) -> Value {
    let settled = tokio::time::timeout(std::time::Duration::from_secs(305), async {
        loop {
            if runtime.scheduled_execution_stopped(&execution_id)
                || runtime.get_execution(execution_id.clone()).is_err()
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    }).await.is_ok();
    let mut response = get_execution(runtime, &json!({"execution_id": execution_id}));
    response["execution_id"] = json!(execution_id.clone());
    if settled {
        // Byte offset selects byte mode; line mode ignores the byte limit.
        if let Ok(page) = runtime.get_execution_output(
            execution_id, None, None, Some(0), Some(1024 * 1024),
        ) {
            response["output"] = json!(page.data);
            response["output_truncated"] = json!(page.has_more);
        }
    }
    if !settled {
        // Never resubmit: retain the original id on a bounded wait timeout.
        response["wait_timed_out"] = json!(true);
    }
    response
}

/// Cap on artifact payload bytes attached inline to a stateless `run_js`
/// result. Artifacts beyond the cap stay retrievable via `get_artifact`.
const MAX_INLINE_ARTIFACT_BYTES: u64 = 8 * 1024 * 1024;

/// Render an execution's emitted artifacts for inline attachment, up to
/// `MAX_INLINE_ARTIFACT_BYTES` total. Returns the rendered content blocks and
/// a JSON metadata list marking which artifacts were inlined.
fn render_inline_artifacts(
    engine: &Engine,
    metas: &[ArtifactMeta],
) -> (Vec<ArtifactContent>, Vec<Value>) {
    let mut contents = Vec::new();
    let mut meta_json = Vec::new();
    let mut inlined_bytes: u64 = 0;
    for meta in metas {
        let mut entry = json!({
            "key": meta.key,
            "mime_type": meta.mime_type,
            "size_bytes": meta.size_bytes,
        });
        let fits = inlined_bytes.saturating_add(meta.size_bytes) <= MAX_INLINE_ARTIFACT_BYTES;
        match (fits, engine.get_artifact(&meta.key)) {
            (true, Ok(artifact)) => {
                inlined_bytes += meta.size_bytes;
                contents.push(artifact.content());
                entry["inline"] = json!(true);
            }
            _ => {
                entry["inline"] = json!(false);
                entry["note"] = json!("not attached inline; fetch with get_artifact");
            }
        }
        meta_json.push(entry);
    }
    (contents, meta_json)
}

/// Stateless run_js: submit, poll to completion, and return console output
/// directly (used by the stateless MCP service and the stateless SSE handler).
/// Artifacts emitted via `artifact(key, mime, bytes)` are attached as extra
/// content blocks (images as ImageContent, etc.) up to an inline size cap.
pub async fn run_js_blocking(
    runtime: &Engine,
    mcp_headers: Option<&Value>,
    args: &Value,
) -> ToolResponse {
    let mut req = runtime.run_js(string_arg(args, "code").unwrap_or_default());
    req = req.maybe_file(string_arg(args, "file"));
    let heap_memory_max_mb = match heap_memory_max_mb_arg(args) {
        Ok(mb) => mb,
        Err(e) => return json!({ "error": e }).into(),
    };
    if let Some(mb) = heap_memory_max_mb {
        req = req.heap_memory_max_mb(mb);
    }
    if let Some(secs) = args.get("execution_timeout_secs").and_then(Value::as_u64) {
        req = req.execution_timeout_secs(secs);
    }
    req = req.maybe_mcp_headers(mcp_headers.cloned());
    let exec_id = match req.execute().await {
        Ok(id) => id,
        Err(e) => return json!({ "error": e }).into(),
    };

    let poll_interval = tokio::time::Duration::from_millis(50);
    let max_polls = 6000; // 5 minutes at 50ms intervals
    let mut status = String::new();
    let mut error_msg: Option<String> = None;
    let mut artifact_metas: Vec<ArtifactMeta> = Vec::new();
    for _ in 0..max_polls {
        tokio::time::sleep(poll_interval).await;
        match runtime.get_execution(exec_id.clone()) {
            Ok(info) => match info.status.as_str() {
                "completed" => {
                    status = info.status;
                    artifact_metas = info.artifacts;
                    break;
                }
                "failed" | "timed_out" | "cancelled" => {
                    status = info.status;
                    error_msg = info.error;
                    artifact_metas = info.artifacts;
                    break;
                }
                _ => continue,
            },
            Err(_) => continue,
        }
    }

    if status.is_empty() {
        return json!({ "error": "Execution did not complete within polling timeout" }).into();
    }
    let output = runtime
        .get_execution_output(exec_id, None, Some(u64::MAX), None, None)
        .map(|page| page.data)
        .unwrap_or_default();

    let (contents, artifacts_json) = render_inline_artifacts(runtime, &artifact_metas);
    let result = match status.as_str() {
        "completed" => StatelessResult::Completed { output },
        _ => StatelessResult::Failed { output, error: error_msg },
    };
    let mut json = json!(result);
    if !artifacts_json.is_empty() {
        json["artifacts"] = Value::Array(artifacts_json);
    }
    ToolResponse {
        json,
        artifacts: contents,
    }
}

fn get_execution(runtime: &Engine, args: &Value) -> Value {
    let id = string_arg(args, "execution_id").unwrap_or_default();
    let mut response = match runtime.get_execution(id) {
        Ok(info) => json!({
            "execution_id": info.id,
            "status": info.status,
            "result": info.result,
            "heap": info.heap,
            "fs": info.fs,
            "error": info.error,
            "started_at": info.started_at,
            "completed_at": info.completed_at,
            "artifacts": info.artifacts,
        }),
        Err(e) => return json!({ "error": e.message() }),
    };
    if runtime.is_execution_worker() {
        match runtime.artifact_store().and_then(|store| store.worker_accessed_keys()) {
            Ok(keys) => response["worker_artifact_accesses"] = json!(keys),
            Err(error) => return json!({ "error": error }),
        }
    }
    response
}

/// Fetch an artifact by key; the payload is returned as an extra content
/// block (ImageContent for image/*, AudioContent for audio/*, text otherwise).
pub fn get_artifact(runtime: &Engine, args: &Value) -> ToolResponse {
    let key = string_arg(args, "key").unwrap_or_default();
    match runtime.get_artifact(&key) {
        Ok(artifact) => {
            // Render once — content() base64-encodes media payloads.
            let content = artifact.content();
            ToolResponse {
                json: json!({
                    "key": artifact.meta.key,
                    "mime_type": artifact.meta.mime_type,
                    "size_bytes": artifact.meta.size_bytes,
                    "created_at": artifact.meta.created_at,
                    "execution_id": artifact.meta.execution_id,
                    "encoding": content.encoding(),
                }),
                artifacts: vec![content],
            }
        }
        Err(e) => json!({ "error": e }).into(),
    }
}

/// Issue a one-time URL the client can `PUT` a file's raw bytes to, storing
/// them as an artifact without passing them through a tool call.
pub fn get_artifact_upload_url(runtime: &Engine, args: &Value) -> Value {
    let key = string_arg(args, "key").unwrap_or_default();
    let ttl_secs = args
        .get("expires_in_secs")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_UPLOAD_TTL_SECS);
    let (token, grant) =
        match runtime.issue_artifact_upload(&key, str_arg(args, "mime_type"), ttl_secs) {
            Ok(issued) => issued,
            Err(e) => return json!({ "error": e }),
        };

    let path = format!("/api/artifact-uploads/{token}");
    let mut out = json!({
        "key": grant.key,
        "method": "PUT",
        "path": path,
        "expires_at": chrono::DateTime::from_timestamp(grant.expires_at, 0)
            .map(|t| t.to_rfc3339()),
        "max_bytes": MAX_ARTIFACT_BYTES,
        "single_use": true,
    });
    match runtime.public_url() {
        Some(base) => {
            let url = format!("{base}{path}");
            out["upload_example"] = json!(format!("curl -fsS -T ./file '{url}'"));
            out["url"] = json!(url);
        }
        None => {
            out["note"] = json!(
                "No --public-url is configured, so only `path` is returned: \
                 append it to the origin you reach this server at."
            );
        }
    }
    out
}

/// List metadata for all stored artifacts.
pub fn list_artifacts(runtime: &Engine) -> Value {
    match runtime.list_artifacts() {
        Ok(artifacts) => json!({ "artifacts": artifacts }),
        Err(e) => json!({ "error": e }),
    }
}

fn get_execution_output(runtime: &Engine, args: &Value) -> Value {
    let id = string_arg(args, "execution_id").unwrap_or_default();
    // Sample before reading the page. Once the activity guard has stopped,
    // this page and its successors include the final persisted output.
    let worker_stopped = runtime
        .is_execution_worker()
        .then(|| runtime.scheduled_execution_stopped(&id));
    let line_offset = args.get("line_offset").and_then(Value::as_u64);
    let line_limit = args.get("line_limit").and_then(Value::as_u64);
    let byte_offset = args.get("byte_offset").and_then(Value::as_u64);
    let byte_limit = args.get("byte_limit").and_then(Value::as_u64);
    let status = runtime
        .get_execution(id.clone())
        .map(|info| info.status)
        .unwrap_or_else(|_| "unknown".to_string());
    let mut response = match runtime.get_execution_output(id.clone(), line_offset, line_limit, byte_offset, byte_limit)
    {
        Ok(page) => json!({
            "execution_id": id,
            "data": page.data,
            "start_line": page.start_line,
            "end_line": page.end_line,
            "next_line_offset": page.next_line_offset,
            "total_lines": page.total_lines,
            "start_byte": page.start_byte,
            "end_byte": page.end_byte,
            "next_byte_offset": page.next_byte_offset,
            "total_bytes": page.total_bytes,
            "has_more": page.has_more,
            "status": status,
        }),
        Err(e) => json!({ "error": e.message() }),
    };
    if let Some(stopped) = worker_stopped {
        response["worker_stopped"] = json!(stopped);
    }
    response
}

fn cancel_execution(runtime: &Engine, args: &Value) -> Value {
    let id = string_arg(args, "execution_id").unwrap_or_default();
    match runtime.cancel_execution(id) {
        Ok(()) => json!({ "ok": true }),
        Err(e) => json!({ "ok": false, "error": e.message() }),
    }
}

fn list_executions(runtime: &Engine) -> Value {
    match runtime.list_executions() {
        Ok(executions) => json!({ "executions": executions }),
        Err(e) => json!({ "error": e.message() }),
    }
}

async fn list_sessions(runtime: &Engine) -> Value {
    match runtime.list_sessions().await {
        Ok(sessions) => json!({ "sessions": sessions }),
        Err(e) => json!({ "sessions": [format!("Error: {}", e.message())] }),
    }
}

async fn list_session_snapshots(runtime: &Engine, session_id: Option<&str>, args: &Value) -> Value {
    let session = match session_id {
        Some(id) => id.to_string(),
        None => {
            return json!({
                "entries": [{"error": "no session ID available (send X-MCP-Session-Id header)"}]
            });
        }
    };
    let parsed_fields = string_arg(args, "fields").map(|f| {
        f.split(',')
            .map(|s| s.trim().to_string())
            .collect::<Vec<_>>()
    });
    match runtime.list_session_snapshots(session).await {
        Ok(entries) => {
            let entries: Vec<Value> = entries
                .iter()
                .map(|entry| {
                    let mut value = serde_json::to_value(entry).unwrap_or_default();
                    if let (Some(fields), Value::Object(map)) = (&parsed_fields, &mut value) {
                        map.retain(|key, _| fields.iter().any(|field| field == key));
                    }
                    value
                })
                .collect();
            json!({ "entries": entries })
        }
        Err(e) => json!({ "entries": [{"error": e.message()}] }),
    }
}

async fn get_heap_tags(runtime: &Engine, args: &Value) -> Value {
    let heap = string_arg(args, "heap").unwrap_or_default();
    match runtime.get_heap_tags(heap).await {
        Ok(tags) => json!({ "tags": tags }),
        Err(e) => json!({ "tags": { "error": e.message() } }),
    }
}

async fn set_heap_tags(runtime: &Engine, args: &Value) -> Value {
    let heap = string_arg(args, "heap").unwrap_or_default();
    let tags = map_arg(args, "tags").unwrap_or_default();
    match runtime.set_heap_tags(heap, tags).await {
        Ok(()) => json!({ "ok": true }),
        Err(e) => json!({ "ok": false, "error": e.message() }),
    }
}

async fn delete_heap_tags(runtime: &Engine, args: &Value) -> Value {
    let heap = string_arg(args, "heap").unwrap_or_default();
    let parsed_keys = string_arg(args, "keys").map(|k| {
        k.split(',')
            .map(|s| s.trim().to_string())
            .collect::<Vec<_>>()
    });
    match runtime.delete_heap_tags(heap, parsed_keys).await {
        Ok(()) => json!({ "ok": true }),
        Err(e) => json!({ "ok": false, "error": e.message() }),
    }
}

async fn query_heaps_by_tags(runtime: &Engine, args: &Value) -> Value {
    let tags = map_arg(args, "tags").unwrap_or_default();
    match runtime.query_heaps_by_tags(tags).await {
        Ok(results) => {
            let entries: Vec<Value> = results
                .into_iter()
                .map(|e: HeapTagEntry| json!({ "heap": e.heap, "tags": e.tags }))
                .collect();
            json!({ "results": entries })
        }
        Err(e) => json!({ "results": [{ "heap": "error", "tags": { "error": e.message() } }] }),
    }
}

async fn fs_ls(runtime: &Engine, context: FsSnapshotPolicyContext<'_>) -> Value {
    match runtime.fs_list_labels_with_context(context).await {
        Ok(labels) => json!({ "labels": labels }),
        Err(e) => json!({ "error": e.message() }),
    }
}

async fn fs_pull(
    runtime: &Engine,
    context: FsSnapshotPolicyContext<'_>,
    args: &Value,
) -> Value {
    let label = string_arg(args, "label").unwrap_or_default();
    match runtime
        .fs_resolve_label_with_context(label.clone(), context)
        .await
    {
        Ok(Some(ca_id)) => json!({ "label": label, "ca_id": ca_id }),
        Ok(None) => json!({ "error": format!("unknown label: {label}") }),
        Err(e) => json!({ "error": e.message() }),
    }
}

async fn fs_label(
    runtime: &Engine,
    context: FsSnapshotPolicyContext<'_>,
    args: &Value,
) -> Value {
    let name = string_arg(args, "name").unwrap_or_default();
    let ca_id = string_arg(args, "ca_id").unwrap_or_default();
    let message = string_arg(args, "message");
    match runtime
        .fs_set_label_with_context(name.clone(), ca_id.clone(), message, context)
        .await
    {
        Ok(()) => json!({ "label": name, "ca_id": ca_id }),
        Err(e) => json!({ "error": e.message() }),
    }
}

async fn fs_log(
    runtime: &Engine,
    context: FsSnapshotPolicyContext<'_>,
    args: &Value,
) -> Value {
    let label = string_arg(args, "label").unwrap_or_default();
    let limit = args.get("limit").and_then(Value::as_u64);
    match runtime
        .fs_label_log_with_context(label.clone(), limit, context)
        .await
    {
        Ok(entries) => json!({ "label": label, "log": entries }),
        Err(e) => json!({ "error": e.message() }),
    }
}

async fn fs_push(
    runtime: &Engine,
    context: FsSnapshotPolicyContext<'_>,
    args: &Value,
) -> Value {
    let ca_id = string_arg(args, "ca_id").unwrap_or_default();
    let detach = args.get("detach").and_then(Value::as_bool).unwrap_or(false);
    if detach {
        return json!({ "status": "detached", "ca_id": ca_id });
    }
    let Some(label) = string_arg(args, "label") else {
        return json!({ "error": "fs_push requires a `label` unless detach=true" });
    };
    let expected = string_arg(args, "expected");
    let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
    let message = string_arg(args, "message");
    match runtime
        .fs_push_with_context(label, ca_id, expected, force, message, context)
        .await
    {
        Ok(outcome) => {
            serde_json::to_value(&outcome).unwrap_or_else(|e| json!({ "error": e.to_string() }))
        }
        Err(e) => json!({ "error": e.message() }),
    }
}

async fn fs_reset(
    runtime: &Engine,
    context: FsSnapshotPolicyContext<'_>,
    args: &Value,
) -> Value {
    let label = string_arg(args, "label").unwrap_or_default();
    let ca_id = string_arg(args, "ca_id").unwrap_or_default();
    let allow_unlogged = args
        .get("allow_unlogged")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let message = string_arg(args, "message");
    match runtime
        .fs_reset_with_context(
            label.clone(),
            ca_id.clone(),
            allow_unlogged,
            message,
            context,
        )
        .await
    {
        Ok(()) => json!({ "label": label, "ca_id": ca_id }),
        Err(e) => json!({ "error": e.message() }),
    }
}

async fn fs_merge(
    runtime: &Engine,
    context: FsSnapshotPolicyContext<'_>,
    args: &Value,
) -> Value {
    let ours = string_arg(args, "ours").unwrap_or_default();
    let theirs = string_arg(args, "theirs").unwrap_or_default();
    let base = string_arg(args, "base");
    let prefer =
        match crate::engine::fs_merge::Prefer::parse(args.get("prefer").and_then(Value::as_str)) {
            Ok(p) => p,
            Err(e) => return json!({ "error": e }),
        };
    match runtime
        .fs_merge_with_context(ours, theirs, base, prefer, context)
        .await
    {
        Ok(result) => {
            serde_json::to_value(&result).unwrap_or_else(|e| json!({ "error": e.to_string() }))
        }
        Err(e) => json!({ "error": e.message() }),
    }
}
