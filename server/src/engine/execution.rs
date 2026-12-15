//! Execution registry — tracks in-flight and completed V8 executions.
//!
//! Each execution is assigned a UUID, tracked in an in-memory `DashMap`, and
//! has its console pages indexed by a per-execution runtime tree (`"ex:{id}"`).
//! Server registries store those payloads in the S3/filesystem blob backend.
//! Supports querying console output by line offset or byte offset, and
//! cancellation via V8's `IsolateHandle::terminate_execution()`.

use dashmap::DashMap;
use deno_core::v8;
use tokio_util::sync::CancellationToken;
use mcp_metadata_store::{MetadataStore, RuntimeStore, RuntimeTree};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

use super::artifacts::ArtifactMeta;

// ── Types ────────────────────────────────────────────────────────────────

pub type ExecutionId = String;

/// Maximum bytes assembled into one console-output response.
pub const MAX_CONSOLE_OUTPUT_PAGE_BYTES: u64 = 1024 * 1024;
/// Maximum logical lines selected by one console-output response.
pub const MAX_CONSOLE_OUTPUT_PAGE_LINES: u64 = 10_000;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
    TimedOut,
}

impl std::fmt::Display for ExecutionStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Running => write!(f, "running"),
            Self::Completed => write!(f, "completed"),
            Self::Failed => write!(f, "failed"),
            Self::Cancelled => write!(f, "cancelled"),
            Self::TimedOut => write!(f, "timed_out"),
        }
    }
}

/// In-memory record for an execution.
pub struct ExecutionRecord {
    pub id: ExecutionId,
    pub status: ExecutionStatus,
    pub isolate_handle: Option<v8::IsolateHandle>,
    // Wakes an idle isolate awaiting guest I/O. Never persisted.
    cancellation: CancellationToken,
    /// True only after the background task has joined its V8 execution.
    pub stopped: bool,
    pub result: Option<String>,
    pub heap: Option<String>,
    /// Resulting filesystem snapshot CA id (hex), independent of the heap.
    pub fs: Option<String>,
    pub error: Option<String>,
    pub started_at: String,
    pub completed_at: Option<String>,
    /// Artifacts emitted by this execution via `artifact(key, mime, bytes)`.
    pub artifacts: Vec<ArtifactMeta>,
}

/// Summary returned by `list()`.
#[derive(Debug, Clone, Serialize, uniffi::Record)]
pub struct ExecutionSummary {
    #[serde(rename = "execution_id")]
    pub id: ExecutionId,
    pub status: String,
    pub started_at: String,
    pub completed_at: Option<String>,
}

/// A page of console output, including both line and byte coordinates.
#[derive(Debug, Clone, Serialize, uniffi::Record)]
pub struct ConsoleOutputPage {
    pub data: String,

    // Line coordinates
    pub start_line: u64,
    pub end_line: u64,
    pub next_line_offset: u64,
    pub total_lines: u64,

    // Byte coordinates
    pub start_byte: u64,
    pub end_byte: u64,
    pub next_byte_offset: u64,
    pub total_bytes: u64,

    pub has_more: bool,
}

// ── ExecutionRegistry ────────────────────────────────────────────────────

/// Maximum number of execution records and console trees retained at once.
/// Admission evicts the oldest stopped terminal execution before accepting
/// another record; running work is never selected for eviction.
pub const MAX_RETAINED_EXECUTIONS: usize = 1_024;

#[derive(Clone)]
pub struct ExecutionRegistry {
    policy: crate::owner_storage::StorePolicy,
    executions: Arc<DashMap<ExecutionId, ExecutionRecord>>,
    db: Option<sled::Db>,
    remote: Option<RuntimeStore>,
    console_quota: Option<RuntimeStore>,
    payloads: Option<RuntimeStore>,
    artifact_payloads: Option<RuntimeStore>,
    persistence_errors: Arc<DashMap<String, String>>,
    retention_lock: Arc<Mutex<()>>,
    retention_limit: usize,
}

impl ExecutionRegistry {
    /// A stateless engine needs queues and console indexes for pure evaluation,
    /// but must not open a local directory or contact a backend to obtain them.
    pub fn in_memory() -> Result<Self, String> {
        Self::from_store(Arc::new(mcp_metadata_store::SqliteStore::in_memory("runtime")?))
    }

    pub fn new(db_path: &str) -> Result<Self, String> {
        Self::open(db_path, Default::default())
    }

    pub fn new_with_service_io(
        db_path: &str,
        service: crate::service_io::ServiceIo,
    ) -> Result<Self, String> {
        Self::open(db_path, crate::owner_storage::StorePolicy::runtime(service))
    }

    pub fn with_service_io(mut self, service: crate::service_io::ServiceIo) -> Self {
        self.policy = crate::owner_storage::StorePolicy::runtime(service);
        self
    }

    fn local_metadata(
        db: sled::Db, policy: &crate::owner_storage::StorePolicy,
    ) -> Arc<dyn MetadataStore> {
        let store = Arc::new(mcp_metadata_store::SledStore(db));
        match policy.service() {
            Some(service) => super::heap_storage::guard_metadata(store, service.clone(), "sled", "runtime"),
            None => store,
        }
    }

    fn open(db_path: &str, policy: crate::owner_storage::StorePolicy) -> Result<Self, String> {
        policy.check("storageOpen", serde_json::json!({"backend":"sled","domain":"runtime"}))?;
        let db = sled::open(db_path)
            .map_err(|e| format!("Failed to open execution db at {}: {}", db_path, e))?;
        let backend = super::heap_storage::FileHeapStorage::new(
            std::path::Path::new(db_path).join("runtime-blobs"),
        );
        let backend = match policy.service() {
            Some(service) => backend.with_service_io(service.clone(), "runtime"),
            None => backend,
        };
        let payloads = RuntimeStore::new(Self::local_metadata(db.clone(), &policy))?
            .with_blobs(Arc::new(backend));
        Ok(Self {
            policy,
            executions: Arc::new(DashMap::new()),
            db: Some(db),
            remote: None,
            console_quota: None,
            payloads: Some(payloads),
            artifact_payloads: None,
            persistence_errors: Arc::new(DashMap::new()),
            retention_lock: Arc::new(Mutex::new(())),
            retention_limit: MAX_RETAINED_EXECUTIONS,
        })
    }

    /// Reuse a host-owned sled database instead of opening a second path.
    /// The caller guarantees exclusive ownership for this host incarnation.
    pub fn from_db(db: sled::Db) -> Result<Self, String> {
        // Host-owned mode: no registry-level payload store. Blobs live in the
        // host-owned SledHeapStorage/FsStore; console pages stay inline in the
        // existing ex:<id> trees, while a RuntimeStore on the same database
        // persists deployment-wide quota accounting without changing their
        // legacy raw-page encoding.
        let console_quota =
            RuntimeStore::new(Arc::new(mcp_metadata_store::SledStore(db.clone())))?;
        Ok(Self {
            policy: Default::default(),
            executions: Arc::new(DashMap::new()),
            db: Some(db),
            remote: None,
            console_quota: Some(console_quota),
            payloads: None,
            artifact_payloads: None,
            persistence_errors: Arc::new(DashMap::new()),
            retention_lock: Arc::new(Mutex::new(())),
            retention_limit: MAX_RETAINED_EXECUTIONS,
        })
    }

    /// Append one WAL console page on the owning host, never from a V8 worker.
    pub fn write_console_page(&self, id: &str, seq: u64, bytes: &[u8]) -> Result<(), String> {
        let tree = self.tree(&format!("ex:{}", id))?;
        tree.insert(seq.to_be_bytes(), bytes)
            .map_err(|e| format!("Failed to write console page: {}", e))?;
        Ok(())
    }

    pub fn from_store(store: Arc<dyn MetadataStore>) -> Result<Self, String> {
        Ok(Self {
            policy: Default::default(),
            executions: Arc::new(DashMap::new()),
            db: None,
            remote: Some(RuntimeStore::new(store)?),
            console_quota: None,
            payloads: None,
            artifact_payloads: None,
            persistence_errors: Arc::new(DashMap::new()),
            retention_lock: Arc::new(Mutex::new(())),
            retention_limit: MAX_RETAINED_EXECUTIONS,
        })
    }

    pub fn from_runtime(remote: RuntimeStore) -> Self {
        Self {
            policy: Default::default(),
            executions: Arc::new(DashMap::new()),
            db: None,
            remote: Some(remote),
            console_quota: None,
            payloads: None,
            artifact_payloads: None,
            persistence_errors: Arc::new(DashMap::new()),
            retention_lock: Arc::new(Mutex::new(())),
            retention_limit: MAX_RETAINED_EXECUTIONS,
        }
    }

    #[cfg(test)]
    fn with_retention_limit(mut self, limit: usize) -> Self {
        self.retention_limit = limit;
        self
    }

    pub fn with_blobs(
        mut self,
        blobs: Arc<dyn mcp_metadata_store::runtime_tree::RuntimeBlobs>,
    ) -> Self {
        self.remote = self.remote.map(|store| store.with_blobs(blobs.clone()));
        self.payloads = self.payloads.map(|store| store.with_blobs(blobs));
        self
    }

    /// Keep local sled metadata encodings while storing payloads in the selected blob backend.
    pub fn with_local_blob_factory<F>(mut self, factory: F) -> Result<Self, String>
    where
        F: std::future::Future<
                Output = Result<
                    Option<Arc<dyn mcp_metadata_store::runtime_tree::RuntimeBlobs>>,
                    String,
                >,
            > + Send
            + 'static,
    {
        let db = self
            .db
            .clone()
            .ok_or("local execution database unavailable")?;
        let store = Self::local_metadata(db, &self.policy);
        self.payloads = Some(RuntimeStore::from_factory(async move {
            let blobs = factory.await?;
            Ok((store, blobs))
        })?);
        Ok(self)
    }

    /// Override the blob backend for artifacts without moving console payloads.
    pub(crate) fn with_local_artifact_blobs(
        mut self,
        blobs: Option<Arc<dyn mcp_metadata_store::runtime_tree::RuntimeBlobs>>,
    ) -> Result<Self, String> {
        if let Some(blobs) = blobs {
            let db = mcp_metadata_store::SqliteStore::in_memory("artifacts")?;
            self.artifact_payloads = Some(RuntimeStore::new(Arc::new(db))?.with_blobs(blobs));
        }
        Ok(self)
    }

    fn tree(&self, name: &str) -> Result<RuntimeTree, String> {
        let scoped = |store: &RuntimeStore| {
            let Some(id) = name.strip_prefix("ex:") else {
                return store.clone();
            };
            let Some(service) = self.policy.service().cloned() else {
                return store.clone();
            };
            let id = id.to_owned();
            store.clone().with_console_check(move |length| {
                service.check("console.persist", serde_json::json!({"id": id, "length": length}))
            })
        };
        if let Some(store) = &self.remote {
            return Ok(scoped(store).tree(name));
        }
        self.policy.check("storageOpen", serde_json::json!({"backend":"sled","domain":"runtime","tree":name}))?;
        let tree = self.db
            .as_ref()
            .ok_or("execution store unavailable")?
            .open_tree(name)
            .map_err(|e| e.to_string())?;
        if let Some(quota) = self.console_quota.as_ref().filter(|_| name.starts_with("ex:")) {
            return Ok(RuntimeTree::LocalConsole { tree, quota: quota.clone() });
        }
        let tree = if let Some(service) = self.policy.service() {
            let service = service.clone();
            let name = name.to_owned();
            RuntimeTree::GuardedLocal {
                tree,
                check: Arc::new(move |operation| {
                    service.check(operation, serde_json::json!({"backend":"sled","domain":"runtime","tree":name}))
                }),
            }
        } else {
            RuntimeTree::from(tree)
        };
        Ok(match &self.payloads {
            Some(store) if name == "artifacts" || name.starts_with("ex:") => {
                tree.with_payload_store(scoped(store))
            }
            _ => tree,
        })
    }

    fn persist(&self, id: &str) -> Result<(), String> {
        if self.remote.is_none() {
            return Ok(());
        }
        self.policy.check("execution.persist", serde_json::json!({"id":id}))?;
        if let Some(info) = self.local_info(id) {
            self.tree("execution_records")?
                .insert(id, serde_json::to_vec(&info).map_err(|e| e.to_string())?)?;
        }
        Ok(())
    }

    /// Return every retained execution id, its start time, and whether it is
    /// safe to evict. Local console trees left by a prior process are stale;
    /// durable records are eligible only after reaching a terminal state.
    fn retained_executions(&self) -> Result<Vec<(String, String, bool)>, String> {
        self.policy.check("execution.retention", serde_json::json!({}))?;
        if self.remote.is_some() {
            let mut retained = Vec::new();
            for row in self.tree("execution_records")?.iter() {
                let (key, value) = row?;
                let info: ExecutionInfo =
                    serde_json::from_slice(&value).map_err(|e| e.to_string())?;
                let id = String::from_utf8(key).map_err(|e| e.to_string())?;
                let locally_active = self
                    .executions
                    .get(&id)
                    .is_some_and(|record| !record.stopped);
                retained.push((
                    id,
                    info.started_at,
                    info.status != "running" && !locally_active,
                ));
            }
            return Ok(retained);
        }

        let db = self.db.as_ref().ok_or("execution store unavailable")?;
        self.policy.check("metadataTreeNames", serde_json::json!({"backend":"sled","domain":"runtime"}))?;
        db.tree_names()
            .into_iter()
            .filter_map(|name| {
                name.strip_prefix(b"ex:").map(|id| {
                    let id = String::from_utf8(id.to_vec()).map_err(|e| e.to_string())?;
                    let (started_at, evictable) = self.executions.get(&id).map_or_else(
                        || (String::new(), true),
                        |record| {
                            (
                                record.started_at.clone(),
                                record.stopped
                                    && !matches!(record.status, ExecutionStatus::Running),
                            )
                        },
                    );
                    Ok((id, started_at, evictable))
                })
            })
            .collect()
    }

    fn evict_execution(&self, id: &str) -> Result<(), String> {
        self.policy.check("execution.evict", serde_json::json!({"id":id}))?;
        let tree_name = format!("ex:{id}");
        let tree = self.tree(&tree_name)?;
        tree.evict_console_pages()?;
        if self.remote.is_some() {
            self.tree("execution_records")?.remove(id)?;
        }
        if let Some(db) = &self.db {
            self.policy.check("metadataDelete", serde_json::json!({"backend":"sled","domain":"runtime","id":id}))?;
            db.drop_tree(tree_name.as_bytes())
                .map_err(|e| format!("failed to remove retained execution tree: {e}"))?;
            let refs_tree = format!("runtime_refs:v1:{}", hex::encode(tree_name.as_bytes()));
            self.policy.check("metadataDelete", serde_json::json!({"backend":"sled","domain":"runtime","id":id}))?;
            db.drop_tree(refs_tree.as_bytes())
                .map_err(|e| format!("failed to remove retained execution index: {e}"))?;
        }
        self.executions.remove(id);
        self.persistence_errors.remove(id);
        if let Err(error) = Self::collect_runtime_objects(
            &[self],
            std::time::Duration::ZERO,
        ) {
            tracing::warn!(%error, "execution payload collection deferred");
        }
        tracing::info!(execution_id = %id, reason = "capacity", "execution evicted");
        Ok(())
    }

    fn make_retention_room(&self) -> Result<(), String> {
        if self.retention_limit == 0 {
            return Err("execution retention limit must be positive".into());
        }
        let mut retained = self.retained_executions()?;
        if retained.len() < self.retention_limit {
            return Ok(());
        }
        retained.sort_by(|a, b| (&a.1, &a.0).cmp(&(&b.1, &b.0)));
        let needed = retained.len() + 1 - self.retention_limit;
        let candidates = retained
            .into_iter()
            .filter(|(_, _, evictable)| *evictable)
            .map(|(id, _, _)| id)
            .collect::<Vec<_>>();
        if candidates.len() < needed {
            return Err(format!(
                "execution retention capacity reached (maximum {}); no stopped terminal execution can be evicted",
                self.retention_limit
            ));
        }
        for id in candidates.into_iter().take(needed) {
            self.evict_execution(&id)?;
        }
        Ok(())
    }

    /// Register a new execution. Returns its backend tree for console output.
    pub fn register(&self, id: &str) -> Result<RuntimeTree, String> {
        self.policy.check("execution.register", serde_json::json!({"id":id}))?;
        let _retention = self
            .retention_lock
            .lock()
            .map_err(|_| "execution retention lock poisoned")?;
        self.make_retention_room()?;
        let tree_name = format!("ex:{}", id);
        let tree = self
            .tree(&tree_name)
            .map_err(|e| format!("Failed to open console tree '{}': {}", tree_name, e))?;

        let record = ExecutionRecord {
            id: id.to_string(),
            status: ExecutionStatus::Running,
            isolate_handle: None,
            cancellation: CancellationToken::new(),
            stopped: false,
            result: None,
            heap: None,
            fs: None,
            error: None,
            started_at: chrono::Utc::now().to_rfc3339(),
            completed_at: None,
            artifacts: Vec::new(),
        };
        self.executions.insert(id.to_string(), record);

        if let Err(error) = self.persist(id) {
            // Failed admission must not leave an unjoinable, permanently
            // running entry consuming a retention slot.
            self.executions.remove(id);
            return Err(error);
        }
        Ok(tree)
    }

    /// Open the tree of outstanding artifact upload grants.
    pub fn artifact_uploads_tree(&self) -> Result<RuntimeTree, String> {
        self.policy.check("artifact.grants", serde_json::json!({}))?;
        self.tree("artifact_uploads")
            .map_err(|e| format!("Failed to open artifact uploads tree: {}", e))
    }

    #[cfg(test)]
    pub(super) fn persistent_artifacts_tree_for_test(&self) -> Result<RuntimeTree, String> {
        self.tree("artifacts")
    }

    /// Open the keyed artifact tree, using the artifact override if configured.
    pub fn artifacts_tree(&self) -> Result<RuntimeTree, String> {
        self.policy.check("artifact.open", serde_json::json!({}))?;
        if let Some(store) = &self.artifact_payloads {
            return Ok(store.tree("artifacts"));
        }
        self.tree("artifacts")
            .map_err(|e| format!("Failed to open artifacts tree: {}", e))
    }

    /// Record the artifacts an execution emitted via `artifact()`.
    pub fn set_artifacts(&self, id: &str, artifacts: Vec<ArtifactMeta>) {
        if let Some(mut record) = self.executions.get_mut(id) {
            record.artifacts = artifacts;
        }
    }

    /// Store the V8 isolate handle for cancellation support.
    pub fn set_isolate_handle(&self, id: &str, handle: v8::IsolateHandle) {
        if let Some(mut record) = self.executions.get_mut(id) {
            if matches!(record.status, ExecutionStatus::Cancelled) {
                // Cancel can race with startup, before a handle is published.
                handle.terminate_execution();
                return;
            }
            if record.stopped {
                return;
            }
            record.isolate_handle = Some(handle);
        }
    }

    pub fn mark_stopped(&self, id: &str) {
        if let Err(error) = self.persist(id) {
            self.persistence_errors.insert(id.into(), error);
        }
        if let Some(mut record) = self.executions.get_mut(id) {
            record.stopped = true;
            record.isolate_handle = None;
        }
    }

    pub fn is_stopped(&self, id: &str) -> bool {
        self.executions.get(id).is_some_and(|record| record.stopped)
    }

    pub(super) fn cancellation(&self, id: &str) -> CancellationToken {
        self.executions.get(id).expect("registered execution").cancellation.clone()
    }

    /// Clear the isolate handle (e.g., after execution completes).
    pub fn clear_isolate_handle(&self, id: &str) {
        if let Some(mut record) = self.executions.get_mut(id) {
            record.isolate_handle = None;
        }
    }

    /// Mark execution as completed with its result.
    pub fn complete(&self, id: &str, output: String, heap: Option<String>) {
        if let Some(mut record) = self.executions.get_mut(id) {
            if !matches!(record.status, ExecutionStatus::Running) {
                return;
            }
            record.status = ExecutionStatus::Completed;
            record.result = Some(output);
            record.heap = heap;
            record.isolate_handle = None;
            record.completed_at = Some(chrono::Utc::now().to_rfc3339());
        }
    }

    /// Record the resulting filesystem snapshot CA id (independent of the heap).
    pub fn set_fs(&self, id: &str, fs: Option<String>) {
        if let Some(mut record) = self.executions.get_mut(id) {
            record.fs = fs;
        }
    }

    /// Mark execution as failed.
    pub fn fail(&self, id: &str, error: String) {
        if let Some(mut record) = self.executions.get_mut(id) {
            if !matches!(record.status, ExecutionStatus::Running) {
                return;
            }
            record.status = ExecutionStatus::Failed;
            record.error = Some(error);
            record.isolate_handle = None;
            record.completed_at = Some(chrono::Utc::now().to_rfc3339());
        }
    }

    /// Mark execution as timed out.
    pub fn timed_out(&self, id: &str) {
        if let Some(mut record) = self.executions.get_mut(id) {
            if !matches!(record.status, ExecutionStatus::Running) {
                return;
            }
            record.status = ExecutionStatus::TimedOut;
            record.error = Some("Execution timed out".to_string());
            record.isolate_handle = None;
            record.completed_at = Some(chrono::Utc::now().to_rfc3339());
        }
    }

    /// Cancel a running execution. Terminates V8 isolate.
    pub fn cancel(&self, id: &str) -> Result<(), String> {
        let mut record = self
            .executions
            .get_mut(id)
            .ok_or_else(|| format!("Execution '{}' not found", id))?;

        match record.status {
            ExecutionStatus::Running => {
                record.cancellation.cancel();
                if let Some(ref handle) = record.isolate_handle {
                    handle.terminate_execution();
                }
                record.status = ExecutionStatus::Cancelled;
                record.error = Some("Cancelled by user".to_string());
                record.isolate_handle = None;
                record.completed_at = Some(chrono::Utc::now().to_rfc3339());
                Ok(())
            }
            _ => Err(format!(
                "Execution '{}' is not running (status: {})",
                id, record.status
            )),
        }
    }

    /// Cancel every currently running execution. Returns the number cancelled.
    pub fn cancel_all(&self) -> u64 {
        let running: Vec<ExecutionId> = self
            .executions
            .iter()
            .filter(|entry| matches!(entry.value().status, ExecutionStatus::Running))
            .map(|entry| entry.key().clone())
            .collect();
        running.iter().filter(|id| self.cancel(id).is_ok()).count() as u64
    }

    /// Get execution status and result.
    fn local_info(&self, id: &str) -> Option<ExecutionInfo> {
        self.executions.get(id).map(|r| ExecutionInfo {
            id: r.id.clone(),
            status: r.status.to_string(),
            result: r.result.clone(),
            heap: r.heap.clone(),
            fs: r.fs.clone(),
            error: r.error.clone(),
            started_at: r.started_at.clone(),
            completed_at: r.completed_at.clone(),
            artifacts: r.artifacts.clone(),
        })
    }

    pub fn get(&self, id: &str) -> Result<Option<ExecutionInfo>, String> {
        self.policy.check("execution.read", serde_json::json!({"id":id}))?;
        if let Some(error) = self.persistence_errors.get(id) {
            return Err(format!(
                "execution metadata persistence failed: {}",
                error.value()
            ));
        }
        if let Some(info) = self.local_info(id) {
            return Ok(Some(info));
        }
        if self.remote.is_none() {
            return Ok(None);
        }
        self.tree("execution_records")?
            .get(id)?
            .map(|v| serde_json::from_slice(&v).map_err(|e| e.to_string()))
            .transpose()
    }

    /// List all executions.
    pub fn list(&self) -> Result<Vec<ExecutionSummary>, String> {
        self.policy.check("execution.list", serde_json::json!({}))?;
        let mut entries = std::collections::BTreeMap::new();
        if self.remote.is_some() {
            for row in self.tree("execution_records")?.iter() {
                let (_, value) = row?;
                let info: ExecutionInfo =
                    serde_json::from_slice(&value).map_err(|e| e.to_string())?;
                entries.insert(
                    info.id.clone(),
                    ExecutionSummary {
                        id: info.id,
                        status: info.status,
                        started_at: info.started_at,
                        completed_at: info.completed_at,
                    },
                );
            }
        }
        for entry in self.executions.iter() {
            let r = entry.value();
            entries.insert(
                r.id.clone(),
                ExecutionSummary {
                    id: r.id.clone(),
                    status: r.status.to_string(),
                    started_at: r.started_at.clone(),
                    completed_at: r.completed_at.clone(),
                },
            );
        }
        Ok(entries.into_values().collect())
    }

    /// Reclaim unreachable managed local objects. Every registry using the same
    /// directory must participate; active readers/writers make maintenance busy.
    pub fn collect_runtime_objects(
        registries: &[&Self],
        minimum_age: std::time::Duration,
    ) -> Result<usize, String> {
        for registry in registries {
            registry.policy.check("execution.collect", serde_json::json!({}))?;
        }
        let stores = registries
            .iter()
            .map(|r| {
                r.remote
                    .as_ref()
                    .or(r.payloads.as_ref())
                    .cloned()
                    .ok_or("runtime store unavailable".into())
            })
            .collect::<Result<Vec<_>, String>>()?;
        RuntimeStore::collect_runtime_objects(&stores, minimum_age)
    }

    /// Get the execution status string for a given ID.
    pub fn get_status(&self, id: &str) -> Option<String> {
        self.executions.get(id).map(|r| r.status.to_string())
    }

    /// Query console output with dual mode: line-based or byte-based offsets.
    /// If `byte_offset` is provided, byte-offset mode is used (takes precedence).
    /// Otherwise, line-offset mode is used.
    pub fn get_console_output(
        &self,
        id: &str,
        line_offset: Option<u64>,
        line_limit: Option<u64>,
        byte_offset: Option<u64>,
        byte_limit: Option<u64>,
    ) -> Result<ConsoleOutputPage, String> {
        self.policy.check("console.read", serde_json::json!({"id":id}))?;
        let byte_limit = byte_limit.unwrap_or(4096).min(MAX_CONSOLE_OUTPUT_PAGE_BYTES);
        let limit = line_limit.unwrap_or(100).min(MAX_CONSOLE_OUTPUT_PAGE_LINES);
        let tree_name = format!("ex:{}", id);
        let tree = self
            .tree(&tree_name)
            .map_err(|e| format!("Failed to open console tree: {}", e))?;

        let pages = tree.console_page_scan()?;
        let mut total_bytes = 0u64;
        let mut total_lines = 0u64;
        let mut unterminated = false;
        for page in pages.iter() {
            let page = page?;
            total_bytes = total_bytes.checked_add(page.length).ok_or("console length overflow")?;
            total_lines = total_lines.checked_add(page.newlines).ok_or("console line count overflow")?;
            if page.length > 0 {
                unterminated = !page.ends_with_newline;
            }
        }
        if let Some(byte_offset) = byte_offset {
            let start = byte_offset.min(total_bytes);
            let end = start.saturating_add(byte_limit).min(total_bytes);
            let mut offset = 0u64;
            let mut previous_lines = 0u64;
            let mut start_line = total_lines.checked_add(1).ok_or("console line count overflow")?;
            let mut end_line = start_line;
            let mut output = Vec::new();
            let mut found = false;
            for page in pages.iter() {
                let page = page?;
                let page_end = offset + page.length;
                if page_end <= start {
                    previous_lines += page.newlines;
                    offset = page_end;
                    continue;
                }
                if offset >= end && (found || start != end) {
                    break;
                }
                let bytes = page.read()?;
                let left = start.saturating_sub(offset).min(page.length) as usize;
                let right = end.saturating_sub(offset).min(page.length) as usize;
                if !found {
                    start_line = previous_lines
                        + bytes[..left].iter().filter(|&&b| b == b'\n').count() as u64
                        + 1;
                    found = true;
                }
                end_line = previous_lines
                    + bytes[..right].iter().filter(|&&b| b == b'\n').count() as u64
                    + 1;
                output.extend_from_slice(&bytes[left..right]);
                previous_lines += page.newlines;
                offset = page_end;
                if page_end >= end {
                    break;
                }
            }
            return Ok(ConsoleOutputPage {
                data: String::from_utf8_lossy(&output).into_owned(),
                start_line,
                end_line,
                next_line_offset: end_line,
                total_lines,
                start_byte: start,
                end_byte: end,
                next_byte_offset: end,
                total_bytes,
                has_more: end < total_bytes,
            });
        }
        let line_offset = line_offset.unwrap_or(1);
        let skip = line_offset.saturating_sub(1);
        let logical_lines = total_lines.checked_add(u64::from(unterminated)).ok_or("console line count overflow")?;
        if skip >= logical_lines {
            return Ok(ConsoleOutputPage {
                data: String::new(),
                start_line: 0,
                end_line: 0,
                next_line_offset: 1,
                total_lines,
                start_byte: total_bytes,
                end_byte: total_bytes,
                next_byte_offset: total_bytes,
                total_bytes,
                has_more: false,
            });
        }
        let mut remaining = skip;
        let mut offset = 0u64;
        let mut start_byte = None;
        let mut end_byte = 0u64;
        let mut output = Vec::new();
        let mut selected_lines = 0u64;
        let mut response_full = false;
        for page in pages.iter() {
            let page = page?;
            if start_byte.is_none()
                && (remaining > page.newlines
                    || (remaining > 0 && remaining == page.newlines && page.ends_with_newline))
            {
                remaining -= page.newlines;
                offset += page.length;
                continue;
            }
            let bytes = page.read()?;
            let mut local = 0;
            if start_byte.is_none() {
                while remaining > 0 {
                    let next = bytes[local..]
                        .iter()
                        .position(|&b| b == b'\n')
                        .ok_or("invalid console newline index")?;
                    local += next + 1;
                    remaining -= 1;
                }
                start_byte = Some(offset + local as u64);
                end_byte = offset + local as u64;
            }
            if limit == 0 {
                break;
            }
            while local < bytes.len() {
                if output.len() == MAX_CONSOLE_OUTPUT_PAGE_BYTES as usize {
                    response_full = true;
                    break;
                }
                let byte = bytes[local];
                output.push(byte);
                local += 1;
                end_byte = offset + local as u64;
                if byte == b'\n' {
                    selected_lines += 1;
                    if selected_lines == limit {
                        break;
                    }
                }
            }
            if selected_lines == limit {
                break;
            }
            if response_full
                || (output.len() == MAX_CONSOLE_OUTPUT_PAGE_BYTES as usize
                    && end_byte < total_bytes)
            {
                response_full = true;
                break;
            }
            offset += page.length;
        }
        if response_full && output.last() != Some(&b'\n') {
            let Some(last_newline) = output.iter().rposition(|&byte| byte == b'\n') else {
                return Err(format!(
                    "console line exceeds the {} byte response limit; use byte_offset pagination",
                    MAX_CONSOLE_OUTPUT_PAGE_BYTES
                ));
            };
            output.truncate(last_newline + 1);
            end_byte = start_byte.unwrap_or(total_bytes) + output.len() as u64;
            selected_lines = output.iter().filter(|&&byte| byte == b'\n').count() as u64;
        }
        if !output.is_empty() && output.last() != Some(&b'\n') {
            selected_lines += 1;
        }
        if output.last() == Some(&b'\n') {
            output.pop();
        }
        let start_line = if selected_lines == 0 { 0 } else { line_offset };
        let end_line = if selected_lines == 0 {
            0
        } else {
            start_line + selected_lines - 1
        };
        let start_byte = start_byte.unwrap_or(total_bytes);
        Ok(ConsoleOutputPage {
            data: String::from_utf8_lossy(&output).into_owned(),
            start_line,
            end_line,
            next_line_offset: if selected_lines == 0 { 1 } else { end_line + 1 },
            total_lines,
            start_byte,
            end_byte,
            next_byte_offset: end_byte,
            total_bytes,
            has_more: skip + selected_lines < logical_lines,
        })
    }
}

/// Execution info returned to callers.
#[derive(Debug, Clone, Serialize, Deserialize, uniffi::Record)]
pub struct ExecutionInfo {
    pub id: ExecutionId,
    pub status: String,
    pub result: Option<String>,
    pub heap: Option<String>,
    /// Resulting filesystem snapshot CA id (hex), independent of the heap.
    pub fs: Option<String>,
    pub error: Option<String>,
    pub started_at: String,
    pub completed_at: Option<String>,
    /// Artifacts emitted by this execution via `artifact(key, mime, bytes)`.
    pub artifacts: Vec<ArtifactMeta>,
}

#[cfg(test)]
mod service_tests;

#[cfg(test)]
mod tests {
    use super::ExecutionRegistry;

    #[test]
    fn cancel_all_only_cancels_running_executions() {
        let dir = tempfile::tempdir().unwrap();
        let registry = ExecutionRegistry::new(dir.path().to_str().unwrap()).unwrap();
        registry.register("running").unwrap();
        registry.register("completed").unwrap();
        registry.complete("completed", "done".to_string(), None);

        assert_eq!(registry.cancel_all(), 1);
        assert_eq!(registry.get_status("running").as_deref(), Some("cancelled"));
        assert_eq!(
            registry.get_status("completed").as_deref(),
            Some("completed")
        );
        registry.fail("running", "late failure".to_string());
        registry.complete("running", "late completion".to_string(), None);
        assert_eq!(registry.get_status("running").as_deref(), Some("cancelled"));
        assert_eq!(registry.cancel_all(), 0);
    }

    #[test]
    fn retention_evicts_oldest_stopped_terminal_execution() {
        let dir = tempfile::tempdir().unwrap();
        let registry = ExecutionRegistry::new(dir.path().to_str().unwrap())
            .unwrap()
            .with_retention_limit(2);
        registry.register("oldest").unwrap();
        registry.complete("oldest", "done".into(), None);
        registry.mark_stopped("oldest");
        registry.register("running").unwrap();

        registry.register("newest").unwrap();

        assert!(registry.get("oldest").unwrap().is_none());
        assert_eq!(registry.get_status("running").as_deref(), Some("running"));
        assert_eq!(registry.get_status("newest").as_deref(), Some("running"));
        assert_eq!(registry.list().unwrap().len(), 2);
    }

    #[test]
    fn eviction_makes_retained_console_capacity_available_again() {
        use mcp_metadata_store::runtime_tree::{
            MAX_RETAINED_CONSOLE_BYTES, RETAINED_CONSOLE_QUOTA_EXCEEDED_ERROR,
        };
        use std::sync::Arc;

        for mode in [
            "host-sled", "inline-metadata", "local-objects", "busy-local-objects", "external-objects",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (registry, db) = if matches!(mode, "local-objects" | "busy-local-objects") {
                let registry = ExecutionRegistry::new(dir.path().to_str().unwrap()).unwrap();
                let db = registry.db.as_ref().unwrap().clone();
                (registry, db)
            } else {
                let db = sled::open(dir.path()).unwrap();
                let mut registry = if mode == "host-sled" {
                    ExecutionRegistry::from_db(db.clone()).unwrap()
                } else {
                    ExecutionRegistry::from_store(Arc::new(mcp_metadata_store::SledStore(db.clone())))
                        .unwrap()
                };
                if mode == "external-objects" {
                    registry = registry.with_blobs(Arc::new(crate::engine::heap_storage::MemoryHeapStorage::new()));
                }
                (registry, db)
            };
            let registry = registry.with_retention_limit(1);
            let old = registry.register("old").unwrap();
            old.insert(0u64.to_be_bytes(), b"old output").unwrap();
            // Exercise a full deployment without allocating 256 MiB in the fixture.
            db.open_tree("__runtime_console_quota:v1")
                .unwrap()
                .insert(b"retained_bytes", &MAX_RETAINED_CONSOLE_BYTES.to_be_bytes())
                .unwrap();
            assert_eq!(
                old.insert(1u64.to_be_bytes(), b"full").unwrap_err(),
                RETAINED_CONSOLE_QUOTA_EXCEEDED_ERROR,
                "{mode}"
            );
            registry.complete("old", "done".into(), None);
            registry.mark_stopped("old");
            let lease = (mode == "busy-local-objects").then(|| old.read_lease().unwrap());
            let next = registry.register("next").unwrap();
            if mode == "external-objects" || lease.is_some() {
                assert_eq!(
                    next.insert(0u64.to_be_bytes(), b"new output").unwrap_err(),
                    RETAINED_CONSOLE_QUOTA_EXCEEDED_ERROR,
                    "{mode}"
                );
                if mode == "external-objects" {
                    continue;
                }
                drop(lease);
                ExecutionRegistry::collect_runtime_objects(&[&registry], std::time::Duration::ZERO)
                    .unwrap();
            }
            next.insert(0u64.to_be_bytes(), b"new output")
                .unwrap_or_else(|e| panic!("{mode}: {e}"));
            assert_eq!(next.pages().unwrap()[0].read().unwrap(), b"new output");
            assert!(db.open_tree("__runtime_console_reservations:v1").unwrap()
                .iter().all(|row| !row.unwrap().0.windows(6).any(|key| key == b"ex:old")));
        }
    }

    #[test]
    fn retention_never_evicts_running_executions() {
        let dir = tempfile::tempdir().unwrap();
        let registry = ExecutionRegistry::new(dir.path().to_str().unwrap())
            .unwrap()
            .with_retention_limit(2);
        registry.register("one").unwrap();
        registry.register("two").unwrap();

        assert!(registry.register("rejected").err().unwrap().contains("capacity"));
        assert_eq!(registry.list().unwrap().len(), 2);
        assert_eq!(registry.cancel_all(), 2);
    }
}

#[cfg(test)]
mod persistence_tests {
    use super::*;
    #[test]
    fn durable_execution_and_console_recover_without_local_registry() {
        let db = sled::Config::new().temporary(true).open().unwrap();
        let store = Arc::new(mcp_metadata_store::SledStore(db));
        let first = ExecutionRegistry::from_store(store.clone()).unwrap();
        let console = first.register("durable").unwrap();
        console
            .insert(0u64.to_be_bytes(), b"persisted output\n")
            .unwrap();
        first.complete("durable", "42".into(), None);
        first.set_fs("durable", Some("snapshot".into()));
        first.mark_stopped("durable");
        drop(first);
        let second = ExecutionRegistry::from_store(store).unwrap();
        let info = second.get("durable").unwrap().unwrap();
        assert_eq!(info.status, "completed");
        assert_eq!(info.result.as_deref(), Some("42"));
        assert_eq!(info.fs.as_deref(), Some("snapshot"));
        assert_eq!(second.list().unwrap().len(), 1);
        assert_eq!(
            second
                .get_console_output("durable", None, None, Some(0), Some(100))
                .unwrap()
                .data,
            "persisted output\n"
        );
        assert!(second.cancel("durable").is_err()); // A persisted record is not a local isolate.
    }
}
