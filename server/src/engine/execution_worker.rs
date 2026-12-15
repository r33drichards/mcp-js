//! Disposable process boundary for untrusted V8 execution.
//!
//! The long-lived server owns admission, metadata, console pages, and
//! artifacts. Each guest execution is sent to a fresh copy of the server over
//! stdio MCP. A V8 fatal OOM therefore terminates only that copy. Worker calls
//! are deliberately never retried.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use rmcp::model::CallToolResult;
use serde_json::{Value, json};

use super::artifacts::{ArtifactMeta, ArtifactStore};
use super::execution::ExecutionRegistry;
use super::mcp_client::EphemeralMcpClient;
use crate::service_io::ServiceIo;

const WORKER_MODE_ENV: &str = "MCP_V8_EXECUTION_WORKER";
const WORKER_DATA_DIR_ENV: &str = "MCP_V8_EXECUTION_WORKER_DATA_DIR";
const WORKER_IO_POOL_ENV: &str = "MCP_V8_EXECUTION_WORKER_NATIVE_IO_POOL";
const WORKER_HEADERS_ENV: &str = "MCP_V8_EXECUTION_WORKER_HEADERS";
const WORKER_CALLER_ENV: &str = "MCP_V8_EXECUTION_WORKER_CALLER";
// Each worker handles exactly one execution. The private stdio connection to
// its supervisor is not the guest's original transport or identity.
pub(super) static WORKER_CALLER: std::sync::OnceLock<crate::mcp_proxy::Caller> =
    std::sync::OnceLock::new();
const WORKER_SESSION_ENV: &str = "MCP_V8_EXECUTION_WORKER_SESSION";
const WORKER_FS_LABEL_ENV: &str = "MCP_V8_EXECUTION_WORKER_FS_LABEL";
const CONSOLE_PAGE_BYTES: u64 = 256 * 1024;
const CRASH_WINDOW: Duration = Duration::from_secs(60);
const PRINCIPAL_CRASH_LIMIT: usize = 3;
const GLOBAL_CRASH_LIMIT: usize = 8;

/// Process-start data consumed before tracing or Tokio create threads. Values
/// are removed from the environment so guest subprocesses and upstream MCP
/// servers cannot accidentally inherit the internal worker mode or request
/// context.
pub struct ChildEnvironment {
    pub data_dir: PathBuf,
    pub headers: Option<Value>,
    pub session: Option<String>,
    pub fs_label: Option<(String, String)>,
}

pub fn take_child_environment() -> Result<Option<ChildEnvironment>, String> {
    if std::env::var_os(WORKER_MODE_ENV).is_none() {
        return Ok(None);
    }
    let data_dir = std::env::var_os(WORKER_DATA_DIR_ENV)
        .map(PathBuf::from)
        .ok_or_else(|| "Execution worker data directory is missing".to_string())?;
    let io_pool = std::env::var_os(WORKER_IO_POOL_ENV)
        .ok_or_else(|| "Execution worker native I/O pool is missing".to_string())?;
    super::native_io::install_child_pool(PathBuf::from(io_pool))?;
    let headers = std::env::var(WORKER_HEADERS_ENV)
        .ok()
        .map(|encoded| {
            serde_json::from_str::<Value>(&encoded)
                .map_err(|error| format!("Execution worker headers are invalid: {error}"))
        })
        .transpose()?;
    if let Ok(encoded) = std::env::var(WORKER_CALLER_ENV) {
        let caller = serde_json::from_str(&encoded)
            .map_err(|_| "Execution worker caller is invalid".to_string())?;
        WORKER_CALLER.set(caller)
            .map_err(|_| "Execution worker caller was already set".to_string())?;
    }
    let session = std::env::var(WORKER_SESSION_ENV).ok();
    let fs_label = std::env::var(WORKER_FS_LABEL_ENV)
        .ok()
        .map(|encoded| {
            serde_json::from_str::<(String, String)>(&encoded)
                .map_err(|error| format!("Execution worker fs label is invalid: {error}"))
        })
        .transpose()?;

    // SAFETY: main calls this before tracing initialization, Tokio, V8, or any
    // application-created thread exists, so no concurrent environment access
    // is possible.
    unsafe {
        std::env::remove_var(WORKER_MODE_ENV);
        std::env::remove_var(WORKER_DATA_DIR_ENV);
        std::env::remove_var(WORKER_HEADERS_ENV);
        std::env::remove_var(WORKER_IO_POOL_ENV);
        std::env::remove_var(WORKER_SESSION_ENV);
        std::env::remove_var(WORKER_CALLER_ENV);
        std::env::remove_var(WORKER_FS_LABEL_ENV);
    }
    Ok(Some(ChildEnvironment {
        data_dir,
        headers,
        session,
        fs_label,
    }))
}

#[derive(Default)]
struct CrashBudget {
    global: VecDeque<Instant>,
    principals: HashMap<String, VecDeque<Instant>>,
}

impl CrashBudget {
    fn prune(queue: &mut VecDeque<Instant>, now: Instant) {
        while queue
            .front()
            .is_some_and(|seen| now.duration_since(*seen) >= CRASH_WINDOW)
        {
            queue.pop_front();
        }
    }

    fn admit(&mut self, principal: &str) -> Result<(), String> {
        let now = Instant::now();
        Self::prune(&mut self.global, now);
        self.principals.retain(|_, crashes| {
            Self::prune(crashes, now);
            !crashes.is_empty()
        });
        if self.global.len() >= GLOBAL_CRASH_LIMIT {
            return Err(
                "Execution workers are temporarily unavailable after repeated fatal exits"
                    .to_string(),
            );
        }
        if self
            .principals
            .get(principal)
            .is_some_and(|crashes| crashes.len() >= PRINCIPAL_CRASH_LIMIT)
        {
            return Err(
                "Execution worker admission is temporarily paused for this session after repeated fatal exits"
                    .to_string(),
            );
        }
        Ok(())
    }

    fn record(&mut self, principal: &str) {
        let now = Instant::now();
        Self::prune(&mut self.global, now);
        self.global.push_back(now);
        let principal_crashes = self.principals.entry(principal.to_string()).or_default();
        Self::prune(principal_crashes, now);
        principal_crashes.push_back(now);
    }
}

/// The supervisor delegates execution. Its child serves a private stdio protocol.
#[derive(Clone)]
pub(super) enum ExecutionProcess {
    Embedded,
    Supervisor(ExecutionWorkerConfig),
    Worker,
}

/// Launch information shared by every execution submitted to this server.
#[derive(Clone)]
pub struct ExecutionWorkerConfig {
    io: ServiceIo,
    command: String,
    args: Arc<Vec<String>>,
    data_root: Arc<PathBuf>,
    crashes: Arc<Mutex<CrashBudget>>,
    io_pool: Arc<tokio::sync::OnceCell<Arc<tempfile::TempDir>>>,
}

impl ExecutionWorkerConfig {
    pub fn new(
        command: impl Into<String>,
        args: Vec<String>,
        data_root: impl Into<PathBuf>,
    ) -> Self {
        Self {
            io: ServiceIo::default(),
            command: command.into(),
            args: Arc::new(args),
            data_root: Arc::new(data_root.into()),
            crashes: Arc::new(Mutex::new(CrashBudget::default())),
            io_pool: Arc::default(),
        }
    }

    pub fn with_service_io(mut self, io: ServiceIo) -> Self {
        self.io = io;
        self
    }

    fn principal(session: Option<&str>, headers: Option<&Value>) -> String {
        if let Some(session) = session.filter(|value| !value.is_empty()) {
            return format!("session:{session}");
        }
        for name in ["principal", "user-id", "session-id"] {
            if let Some(value) = headers
                .and_then(Value::as_object)
                .and_then(|values| values.get(name))
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
            {
                return format!("header:{name}:{value}");
            }
        }
        "anonymous".to_string()
    }

    fn admit(&self, principal: &str) -> Result<(), String> {
        self.crashes
            .lock()
            .map_err(|_| "Execution worker crash budget lock poisoned".to_string())?
            .admit(principal)
    }

    fn record_crash(&self, principal: &str) {
        if let Ok(mut crashes) = self.crashes.lock() {
            crashes.record(principal);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn execute(
        &self,
        registry: &ExecutionRegistry,
        execution_id: &str,
        artifact_store: Result<&ArtifactStore, &str>,
        code: String,
        heap: Option<String>,
        fs: Option<String>,
        fs_label: Option<(String, String)>,
        session: Option<String>,
        heap_memory_max_mb: usize,
        execution_timeout_secs: u64,
        mcp_headers: Option<Value>,
    ) -> Result<WorkerRun, String> {
        let principal = Self::principal(session.as_deref(), mcp_headers.as_ref());
        self.admit(&principal)?;

        self.io.check("worker_prepare", json!({"resource":"data_root"}))?;
        std::fs::create_dir_all(self.data_root.as_ref()).map_err(|error| {
            format!(
                "Failed to prepare execution worker directory '{}': {error}",
                self.data_root.display()
            )
        })?;
        self.io.check("worker_prepare", json!({"resource":"private_directory"}))?;
        let data_dir = private_worker_dir(&self.data_root, "worker-")
            .map_err(|error| format!("Failed to create execution worker directory: {error}"))?;

        let io_pool = self
            .io_pool
            .get_or_try_init(|| async {
                self.io.check("worker_prepare", json!({"resource":"io_pool"}))
                    .map_err(std::io::Error::other)?;
                super::native_io::worker_io_pool(&self.data_root).await
            })
            .await
            .map_err(|error| {
                format!("Failed to prepare execution worker native I/O budget: {error}")
            })?;
        let mut env = HashMap::from([
            (
                WORKER_IO_POOL_ENV.to_string(),
                path_string(io_pool.path())?,
            ),
            (WORKER_MODE_ENV.to_string(), "1".to_string()),
            (
                WORKER_DATA_DIR_ENV.to_string(),
                path_string(data_dir.path())?,
            ),
        ]);
        // Pass only the supervisor's verified identity, independently of the
        // caller-supplied x-mcp-* header map. No bearer token is serialized.
        if let Ok(caller) = crate::mcp_proxy::JS_CALLER.try_with(serde_json::to_string) {
            env.insert(WORKER_CALLER_ENV.to_string(), caller.map_err(|e| e.to_string())?);
        }
        if let Some(headers) = &mcp_headers {
            env.insert(WORKER_HEADERS_ENV.to_string(), headers.to_string());
        }
        if let Some(session) = &session {
            env.insert(WORKER_SESSION_ENV.to_string(), session.clone());
        }
        if let Some(fs_label) = &fs_label {
            env.insert(
                WORKER_FS_LABEL_ENV.to_string(),
                serde_json::to_string(fs_label)
                    .map_err(|error| format!("Failed to encode worker fs label: {error}"))?,
            );
        }

        // Only identify the executable. Arguments and environment can carry
        // private policies, credential references and guest session headers.
        self.io.check("worker_launch", json!({"executable":self.command}))?;
        let client = EphemeralMcpClient::connect_stdio(
            self.command.clone(),
            self.args.as_ref().clone(),
            env,
            self.io.clone(),
        )
        .await?;
        let mut seeded_artifacts = seed_artifacts(&self.io, &client, artifact_store.ok()).await?;
        let request = json!({
            "code": code,
            "heap": heap,
            "fs": fs,
            "wait": false,
            "heap_memory_max_mb": heap_memory_max_mb,
            "execution_timeout_secs": execution_timeout_secs,
        });

        let disconnected = |error: String| {
            self.record_crash(&principal);
            format!("Execution worker terminated before returning a result: {error}")
        };
        let run = async {
            let response = worker_call(&self.io, &client, "run_js", request)
                .await
                .map_err(&disconnected)?;
            let submitted = tool_json(&response)?;
            if let Some(error) = submitted.get("error").and_then(Value::as_str) {
                return Err(error.to_string());
            }
            let child_id = submitted
                .get("execution_id")
                .and_then(Value::as_str)
                .ok_or_else(|| "Execution worker response omitted execution_id".to_string())?;
            copy_console(&self.io, &client, child_id, registry, execution_id, &disconnected).await?;
            let response = worker_call(&self.io, &client, "get_execution", json!({"execution_id": child_id}))
                .await
                .map_err(&disconnected)?;
            let body = tool_json(&response)?;
            if body.get("status").is_none() {
                return Err(body["error"].as_str()
                    .unwrap_or("Execution worker omitted its terminal status").to_owned());
            }
            Ok(body)
        };
        tokio::pin!(run);
        let body = loop {
            tokio::select! {
                result = &mut run => break result?,
                _ = tokio::time::sleep(Duration::from_millis(25)) => {
                    self.io.check("worker_read", json!({"resource":"status"}))?;
                    if registry.get_status(execution_id).as_deref() != Some("running") {
                        return Ok(WorkerRun::Cancelled);
                    }
                }
            }
        };
        if let Ok(store) = artifact_store {
            // Output writes update the parent's recency when copied below.
            for meta in body["artifacts"].as_array().into_iter().flatten() {
                if let Some(key) = meta["key"].as_str() {
                    seeded_artifacts.remove(key);
                }
            }
            let accessed: Vec<String> = serde_json::from_value(body["worker_artifact_accesses"].clone())
                .map_err(|error| format!("Invalid execution worker artifact access list: {error}"))?;
            for key in accessed {
                if let Some(created_at) = seeded_artifacts.get(&key) {
                    self.io.check("worker_read", json!({"resource":"artifact_recency"}))?;
                    store.read_with_recency(&key, |meta| meta.created_at == *created_at)?;
                }
            }
        }
        let artifacts = copy_artifacts(&self.io, &client, &body, artifact_store, execution_id).await?;
        self.io.check("worker_write", json!({"resource":"artifact_list"}))?;
        registry.set_artifacts(execution_id, artifacts);

        Ok(WorkerRun::Finished(WorkerOutcome {
            status: body
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("failed")
                .to_string(),
            result: body
                .get("result")
                .and_then(Value::as_str)
                .map(str::to_string),
            heap: body.get("heap").and_then(Value::as_str).map(str::to_string),
            fs: body.get("fs").and_then(Value::as_str).map(str::to_string),
            error: body
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_string),
        }))
    }
}

/// Check each message, including repeated polls and each paginated body.
async fn worker_call(
    io: &ServiceIo,
    client: &EphemeralMcpClient,
    tool: &'static str,
    params: Value,
) -> Result<CallToolResult, String> {
    io.check("worker_request", json!({"tool":tool}))?;
    io.check("worker_response", json!({"tool":tool}))?;
    client.call_tool(tool, params).await
}

async fn seed_artifacts(
    io: &ServiceIo,
    client: &EphemeralMcpClient,
    artifact_store: Option<&ArtifactStore>,
) -> Result<HashMap<String, String>, String> {
    let mut seeded = HashMap::new();
    let Some(store) = artifact_store else {
        return Ok(seeded);
    };
    io.check("worker_read", json!({"resource":"artifact_list"}))?;
    for key in store.worker_seed_keys()? {
        io.check("worker_read", json!({"resource":"artifact"}))?;
        let Some(artifact) = store.read_with_recency(&key, |_| false)? else {
            continue; // It was evicted after listing.
        };
        let result = worker_call(io, client,
                "execution_worker_seed_artifact",
                json!({
                    "key": key,
                    "mime_type": artifact.meta.mime_type,
                    "data_base64": base64::engine::general_purpose::STANDARD.encode(artifact.bytes),
                }),
            )
            .await?;
        let body = tool_json(&result)?;
        if let Some(error) = body.get("error").and_then(Value::as_str) {
            return Err(format!("Execution worker artifact setup failed: {error}"));
        }
        seeded.insert(key, artifact.meta.created_at);
    }
    Ok(seeded)
}

pub(super) fn private_worker_dir(root: &Path, prefix: &str) -> std::io::Result<tempfile::TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix(prefix);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    builder.tempdir_in(root)
}

fn path_string(path: &Path) -> Result<String, String> {
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| "Execution worker directory is not valid UTF-8".to_string())
}

fn content_value(result: &CallToolResult, index: usize) -> Result<Value, String> {
    let content = result
        .content
        .get(index)
        .ok_or_else(|| format!("Execution worker response omitted content block {index}"))?;
    serde_json::to_value(content)
        .map_err(|error| format!("Failed to decode execution worker content: {error}"))
}

fn text_content(result: &CallToolResult, index: usize) -> Result<String, String> {
    content_value(result, index)?
        .get("text")
        .and_then(Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("Execution worker content block {index} was not text"))
}

fn tool_json(result: &CallToolResult) -> Result<Value, String> {
    let text = text_content(result, 0)?;
    serde_json::from_str(&text)
        .map_err(|error| format!("Execution worker returned invalid JSON: {error}"))
}

async fn copy_console(
    io: &ServiceIo,
    client: &EphemeralMcpClient,
    child_id: &str,
    registry: &ExecutionRegistry,
    execution_id: &str,
    disconnected: &impl Fn(String) -> String,
) -> Result<(), String> {
    let mut offset = 0u64;
    let mut sequence = 0u64;
    let mut quota_full = false;
    loop {
        let result = worker_call(io, client,
                "get_execution_output",
                json!({
                    "execution_id": child_id,
                    "byte_offset": offset,
                    "byte_limit": CONSOLE_PAGE_BYTES,
                }),
            )
            .await
            .map_err(disconnected)?;
        let body = tool_json(&result)?;
        if let Some(error) = body.get("error").and_then(Value::as_str) {
            return Err(format!("Execution worker console copy failed: {error}"));
        }
        let data = body.get("data").and_then(Value::as_str).unwrap_or_default();
        if !quota_full && !data.is_empty() {
            io.check("worker_write", json!({"resource":"console_page"}))?;
            match registry.write_console_page(execution_id, sequence, data.as_bytes()) {
                Ok(()) => sequence += 1,
                Err(error) if error.contains(
                    mcp_metadata_store::runtime_tree::RETAINED_CONSOLE_QUOTA_EXCEEDED_ERROR,
                ) => quota_full = true,
                Err(error) => return Err(error),
            }
        }
        let next = body
            .get("next_byte_offset")
            .and_then(Value::as_u64)
            .unwrap_or(offset);
        let has_more = body.get("has_more").and_then(Value::as_bool) == Some(true);
        if next < offset || (next == offset && (has_more || !data.is_empty())) {
            return Err("Execution worker console pagination made no progress".to_string());
        }
        offset = next;
        if !has_more {
            let stopped = body
                .get("worker_stopped")
                .and_then(Value::as_bool)
                .ok_or_else(|| {
                    "Execution worker output omitted its completion state".to_string()
                })?;
            if stopped {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }
}

async fn copy_artifacts(
    io: &ServiceIo,
    client: &EphemeralMcpClient,
    body: &Value,
    artifact_store: Result<&ArtifactStore, &str>,
    execution_id: &str,
) -> Result<Vec<ArtifactMeta>, String> {
    let metas: Vec<ArtifactMeta> = serde_json::from_value(
        body.get("artifacts")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new())),
    )
    .map_err(|error| format!("Execution worker returned invalid artifact metadata: {error}"))?;
    if metas.is_empty() {
        return Ok(Vec::new());
    }
    let store = artifact_store.map_err(|error| {
        format!("Execution worker could not store its artifacts: {error}")
    })?;
    let mut stored = Vec::with_capacity(metas.len());
    for meta in metas {
        let result = worker_call(io, client, "get_artifact", json!({ "key": meta.key }))
            .await?;
        let metadata = tool_json(&result)?;
        if let Some(error) = metadata.get("error").and_then(Value::as_str) {
            return Err(format!("Execution worker artifact copy failed: {error}"));
        }
        let encoding = metadata
            .get("encoding")
            .and_then(Value::as_str)
            .ok_or_else(|| "Execution worker artifact omitted its encoding".to_string())?;
        let payload = content_value(&result, 1)?;
        let bytes =
            match encoding {
                "utf-8" => payload
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .as_bytes()
                    .to_vec(),
                "base64" => base64::engine::general_purpose::STANDARD
                    .decode(payload.get("text").and_then(Value::as_str).ok_or_else(|| {
                        "Execution worker artifact omitted base64 text".to_string()
                    })?)
                    .map_err(|error| {
                        format!("Execution worker artifact base64 was invalid: {error}")
                    })?,
                "image" | "audio" => base64::engine::general_purpose::STANDARD
                    .decode(payload.get("data").and_then(Value::as_str).ok_or_else(|| {
                        "Execution worker media artifact omitted data".to_string()
                    })?)
                    .map_err(|error| {
                        format!("Execution worker media base64 was invalid: {error}")
                    })?,
                other => {
                    return Err(format!(
                        "Execution worker returned unknown artifact encoding '{other}'"
                    ));
                }
            };
        io.check("worker_write", json!({"resource":"artifact"}))?;
        stored.push(store.put(&meta.key, &meta.mime_type, &bytes, Some(execution_id))?);
    }
    Ok(stored)
}

pub enum WorkerRun {
    Finished(WorkerOutcome),
    Cancelled,
}

pub struct WorkerOutcome {
    pub status: String,
    pub result: Option<String>,
    pub heap: Option<String>,
    pub fs: Option<String>,
    pub error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::{CrashBudget, GLOBAL_CRASH_LIMIT, PRINCIPAL_CRASH_LIMIT};

    #[test]
    fn repeated_fatal_exits_pause_principal_and_global_admission() {
        let mut budget = CrashBudget::default();
        for _ in 0..PRINCIPAL_CRASH_LIMIT {
            budget.record("session-a");
        }
        assert!(budget.admit("session-a").is_err());
        assert!(budget.admit("session-b").is_ok());

        for index in PRINCIPAL_CRASH_LIMIT..GLOBAL_CRASH_LIMIT {
            budget.record(&format!("session-{index}"));
        }
        assert!(budget.admit("otherwise-healthy").is_err());
    }
}
