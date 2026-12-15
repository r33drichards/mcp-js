use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;

use crate::cluster::ClusterNode;
use crate::owner_storage::ClusterStorage;
use mcp_metadata_store::{MetadataStore, Row, SledStore, Write};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionLogEntry {
    pub input_heap: Option<String>,
    pub output_heap: String,
    /// Resulting filesystem snapshot CA id (hex), independent of the heap.
    /// `None` for executions that ran without a mount. Defaults for entries
    /// written before fs snapshots existed.
    #[serde(default)]
    pub output_fs: Option<String>,
    pub code: String,
    pub timestamp: String, // ISO 8601 UTC
}

/// One session-log entry with its position in the log, for API/FFI/CLI
/// responses. This is the typed shape `list_entries` returns; the MCP tool
/// layer serializes it to JSON (and applies any `fields` projection) itself.
#[derive(Debug, Clone, Serialize, uniffi::Record)]
pub struct SessionSnapshotView {
    pub index: u64,
    pub input_heap: Option<String>,
    pub output_heap: String,
    /// Resulting filesystem snapshot CA id (hex), independent of the heap.
    pub output_fs: Option<String>,
    pub code: String,
    pub timestamp: String,
}

impl SessionSnapshotView {
    fn new(index: u64, entry: SessionLogEntry) -> Self {
        Self {
            index,
            input_heap: entry.input_heap,
            output_heap: entry.output_heap,
            output_fs: entry.output_fs,
            code: entry.code,
            timestamp: entry.timestamp,
        }
    }
}

/// Result of [`SessionLog::fork`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForkOutcome {
    /// Forked: the target session now starts from these heap/fs snapshots.
    Forked { heap: String, fs: Option<String> },
    /// Target already had history; nothing was changed.
    TargetExists,
    /// Source session had no history to fork from.
    SourceEmpty,
}

fn now_iso8601() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// Key prefixes used when storing session log data in the Raft-replicated
/// data tree.
const SL_SESSION_PREFIX: &str = "sl:s:";
const SL_ENTRY_PREFIX: &str = "sl:e:";
const SL_RETENTION_PREFIX: &str = "sl:q:";
const LOCAL_RETENTION_TREE: &str = "__mcp_session_retention";

/// Aggregate session history is bounded by the product of these defaults:
/// at most 256 sessions, each retaining at most 1,024 entries or 64 MiB.
pub const MAX_RETAINED_SESSIONS: usize = 256;
pub const MAX_SESSION_ENTRIES: u64 = 1_024;
pub const MAX_SESSION_HISTORY_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_SESSION_ID_BYTES: usize = 256;

#[derive(Clone, Copy)]
struct SessionRetentionLimits {
    sessions: usize,
    entries: u64,
    bytes: u64,
}

impl Default for SessionRetentionLimits {
    fn default() -> Self {
        Self {
            sessions: MAX_RETAINED_SESSIONS,
            entries: MAX_SESSION_ENTRIES,
            bytes: MAX_SESSION_HISTORY_BYTES,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct SessionRetention {
    session: String,
    entries: u64,
    bytes: u64,
    last_sequence: u64,
}

impl SessionRetention {
    fn reserve(&self, value_len: usize, limits: SessionRetentionLimits) -> Result<Self, String> {
        if self.entries >= limits.entries {
            return Err(format!(
                "session history entry quota exceeded (maximum {})",
                limits.entries
            ));
        }
        let value_len = u64::try_from(value_len).map_err(|_| "session entry is too large")?;
        let bytes = self
            .bytes
            .checked_add(value_len)
            .ok_or("session history byte count overflow")?;
        if bytes > limits.bytes {
            return Err(format!(
                "session history byte quota exceeded (maximum {} bytes)",
                limits.bytes
            ));
        }
        Ok(Self {
            session: self.session.clone(),
            entries: self.entries + 1,
            bytes,
            last_sequence: if self.entries == 0 {
                0
            } else {
                self.last_sequence
                    .checked_add(1)
                    .ok_or("session history sequence exhausted")?
            },
        })
    }
}

#[derive(Clone)]
pub struct SessionLog {
    pub(crate) policy: crate::owner_storage::StorePolicy,
    /// Standalone metadata backend. Cluster errors never fall back locally.
    db: Arc<dyn MetadataStore>,
    /// When set, writes are routed through Raft consensus and reads come
    /// from the cluster's replicated data tree.
    cluster_node: Option<ClusterStorage>,
    limits: SessionRetentionLimits,
}

impl SessionLog {
    pub fn with_service_io(mut self, service: crate::service_io::ServiceIo) -> Self {
        self.policy = crate::owner_storage::StorePolicy::runtime(service);
        self
    }

    pub(crate) fn with_sled_service_io(mut self, service: crate::service_io::ServiceIo) -> Self {
        self.db = super::heap_storage::guard_metadata(self.db, service.clone(), "sled", "sessions");
        self.with_service_io(service)
    }

    pub fn new(path: &str) -> Result<Self, String> {
        let db = sled::open(path).map_err(|e| format!("Failed to open sled db: {}", e))?;
        Ok(Self {
            db: Arc::new(SledStore(db)),
            policy: Default::default(),
            cluster_node: None,
            limits: SessionRetentionLimits::default(),
        })
    }

    pub fn from_config(config: sled::Config) -> Result<Self, String> {
        let db = config.open().map_err(|e| format!("Failed to open sled db: {}", e))?;
        Ok(Self {
            db: Arc::new(SledStore(db)),
            policy: Default::default(),
            cluster_node: None,
            limits: SessionRetentionLimits::default(),
        })
    }

    /// Use an explicitly selected standalone metadata backend.
    pub fn from_store(db: Arc<dyn MetadataStore>) -> Self {
        Self {
            db,
            policy: Default::default(),
            cluster_node: None,
            limits: SessionRetentionLimits::default(),
        }
    }

    pub fn with_cluster(self, node: Arc<ClusterNode>) -> Self {
        self.with_cluster_storage(node.into())
    }

    pub(crate) fn with_cluster_storage(mut self, storage: ClusterStorage) -> Self {
        self.cluster_node = Some(storage);
        self
    }

    #[cfg(test)]
    fn with_retention_limits(mut self, sessions: usize, entries: u64, bytes: u64) -> Self {
        self.limits = SessionRetentionLimits {
            sessions,
            entries,
            bytes,
        };
        self
    }

    // --------------------------------------------------------------------
    // Internal helpers for the cluster key scheme
    // --------------------------------------------------------------------

    fn make_session_key(session: &str) -> String {
        format!("{}{}", SL_SESSION_PREFIX, session)
    }

    fn entry_prefix_for_session(session: &str) -> String {
        format!("{}{}:", SL_ENTRY_PREFIX, session)
    }

    fn cluster_session_rows(cluster: &ClusterStorage, session: &str) -> Result<Vec<(String, String)>, String> {
        let prefix = Self::entry_prefix_for_session(session);
        let mut rows = cluster.scan_prefix(&prefix)?;
        // Session names can contain colons. The suffix for an entry owned by
        // this session is its sequence number, with no further separator.
        rows.retain(|(key, _)| !key[prefix.len()..].contains(':'));
        Ok(rows)
    }

    fn validate_session(session: &str) -> Result<(), String> {
        if session.is_empty() {
            return Err("session name must not be empty".into());
        }
        if session.len() > MAX_SESSION_ID_BYTES {
            return Err(format!(
                "session name exceeds {} bytes",
                MAX_SESSION_ID_BYTES
            ));
        }
        Ok(())
    }

    fn first_slot(session: &str, slots: usize) -> usize {
        let digest = Sha256::digest(session.as_bytes());
        let mut prefix = [0u8; 8];
        prefix.copy_from_slice(&digest[..8]);
        (u64::from_be_bytes(prefix) % slots as u64) as usize
    }

    fn local_slot_key(slot: usize) -> [u8; 9] {
        // Session entries, including historical ones, always have eight-byte keys.
        let mut key = [0; 9];
        key[0] = b'q';
        key[1..].copy_from_slice(&(slot as u64).to_be_bytes());
        key
    }

    fn cluster_slot_key(slot: usize) -> String {
        format!("{SL_RETENTION_PREFIX}{slot:04}")
    }

    async fn local_session_rows(
        &self,
        session: &str,
        reverse: bool,
        limit: Option<usize>,
    ) -> Result<Vec<Row>, String> {
        if session != LOCAL_RETENTION_TREE {
            return self.db.scan(session, b"", reverse, limit).await;
        }
        // This tree may also contain a real session with the same name.
        // Apply the limit after removing the internal quota records.
        let mut rows = self.db.scan(session, b"", reverse, None).await?;
        rows.retain(|(key, _)| key.len() == 8);
        if let Some(limit) = limit {
            rows.truncate(limit);
        }
        Ok(rows)
    }

    async fn existing_local_retention(&self, session: &str) -> Result<SessionRetention, String> {
        let rows = self.local_session_rows(session, false, None).await?;
        let mut bytes = 0u64;
        let mut last_sequence = 0u64;
        for (key, value) in &rows {
            bytes = bytes
                .checked_add(value.len() as u64)
                .ok_or("session history byte count overflow")?;
            let sequence = u64::from_be_bytes(
                key.as_slice()
                    .try_into()
                    .map_err(|_| "Invalid key length")?,
            );
            last_sequence = last_sequence.max(sequence);
        }
        Ok(SessionRetention {
            session: session.into(),
            entries: rows.len() as u64,
            bytes,
            last_sequence,
        })
    }

    fn existing_cluster_retention(cluster: &ClusterStorage, session: &str) -> Result<SessionRetention, String> {
        let prefix = Self::entry_prefix_for_session(session);
        let rows = Self::cluster_session_rows(cluster, session)?;
        let mut bytes = 0u64;
        let mut last_sequence = 0u64;
        for (key, value) in &rows {
            bytes = bytes
                .checked_add(value.len() as u64)
                .ok_or("session history byte count overflow")?;
            let sequence = key[prefix.len()..]
                .parse::<u64>()
                .map_err(|_| "Invalid session entry key")?;
            last_sequence = last_sequence.max(sequence);
        }
        Ok(SessionRetention {
            session: session.into(),
            entries: rows.len() as u64,
            bytes,
            last_sequence,
        })
    }

    fn retention_slots(&self, session: &str) -> impl Iterator<Item = usize> {
        let slots = self.limits.sessions;
        let first = Self::first_slot(session, slots);
        (0..slots).map(move |offset| (first + offset) % slots)
    }

    /// Append the entry and its quota record in one conditional write. A
    /// concurrent writer retries the same slot until its owner is known.
    pub async fn append(&self, session: &str, entry: SessionLogEntry) -> Result<u64, String> {
        self.policy.check("session.append", serde_json::json!({"session":session}))?;
        Self::validate_session(session)?;
        let value = serde_json::to_string(&entry)
            .map_err(|e| format!("Failed to serialize entry: {e}"))?;
        let sequence = if let Some(cluster) = &self.cluster_node {
            self.append_cluster(cluster, session, &value).await?
        } else {
            self.append_local(session, value.as_bytes()).await?
        };
        sequence.ok_or_else(|| {
            format!("session quota exceeded (maximum {} sessions)", self.limits.sessions)
        })
    }

    async fn append_local(&self, session: &str, value: &[u8]) -> Result<Option<u64>, String> {
        for slot in self.retention_slots(session) {
            let key = Self::local_slot_key(slot);
            loop {
                self.policy.check("session.retention", serde_json::json!({"session":session}))?;
                let previous = self.db.get(LOCAL_RETENTION_TREE, &key).await?;
                let current: SessionRetention = match previous.as_deref() {
                    Some(bytes) => serde_json::from_slice(bytes).map_err(|e| e.to_string())?,
                    None => self.existing_local_retention(session).await?,
                };
                if current.session != session {
                    break;
                }
                let updated = current.reserve(value.len(), self.limits)?;
                let sequence = updated.last_sequence;
                let applied = self
                    .db
                    .compare_and_swap(
                        Write::new(
                            LOCAL_RETENTION_TREE,
                            key.to_vec(),
                            serde_json::to_vec(&updated).map_err(|e| e.to_string())?,
                        ),
                        previous,
                        vec![Write::new(session, sequence.to_be_bytes().to_vec(), value.to_vec())],
                    )
                    .await?;
                if applied {
                    return Ok(Some(sequence));
                }
                tokio::task::yield_now().await;
            }
        }
        Ok(None)
    }

    async fn append_cluster(
        &self,
        cluster: &ClusterStorage,
        session: &str,
        value: &str,
    ) -> Result<Option<u64>, String> {
        for slot in self.retention_slots(session) {
            let key = Self::cluster_slot_key(slot);
            loop {
                self.policy.check("session.retention", serde_json::json!({"session":session}))?;
                let previous = cluster.get(&key).await?;
                let current: SessionRetention = match previous.as_deref() {
                    Some(json) => serde_json::from_str(json).map_err(|e| e.to_string())?,
                    None => Self::existing_cluster_retention(cluster, session)?,
                };
                if current.session != session {
                    break;
                }
                let updated = current.reserve(value.len(), self.limits)?;
                let sequence = updated.last_sequence;
                let entry_key = format!("{}{sequence:020}", Self::entry_prefix_for_session(session));
                let applied = cluster
                    .cas_with_or_forward(
                        key.clone(),
                        previous,
                        serde_json::to_string(&updated).map_err(|e| e.to_string())?,
                        vec![
                            (Self::make_session_key(session), "1".into()),
                            (entry_key, value.to_owned()),
                        ],
                    )
                    .await?;
                if applied {
                    return Ok(Some(sequence));
                }
                // The leader may have committed a competing write before this
                // follower has applied it. Re-read the same slot on retry.
                tokio::task::yield_now().await;
            }
        }
        Ok(None)
    }

    /// List all session names.
    pub async fn list_sessions(&self) -> Result<Vec<String>, String> {
        self.policy.check("session.list", serde_json::json!({}))?;
        if let Some(ref cluster) = self.cluster_node {
            let pairs = cluster.scan_prefix(SL_SESSION_PREFIX)?;
            let names: Vec<String> = pairs
                .into_iter()
                .map(|(k, _)| k[SL_SESSION_PREFIX.len()..].to_string())
                .collect();
            return Ok(names);
        }

        let mut names = self.db.tree_names().await?;
        if names.iter().any(|name| name == LOCAL_RETENTION_TREE)
            && self.local_session_rows(LOCAL_RETENTION_TREE, false, Some(1)).await?.is_empty()
        {
            names.retain(|name| name != LOCAL_RETENTION_TREE);
        }
        Ok(names)
    }

    /// List all entries for a session, oldest first.
    pub async fn list_entries(
        &self,
        session: &str,
    ) -> Result<Vec<SessionSnapshotView>, String> {
        self.policy.check("session.read", serde_json::json!({"session":session,"latest":false}))?;
        if let Some(ref cluster) = self.cluster_node {
            let pairs = Self::cluster_session_rows(cluster, session)?;
            let mut results = Vec::new();
            for (idx, (_key, val)) in pairs.into_iter().enumerate() {
                let entry: SessionLogEntry = serde_json::from_str(&val)
                    .map_err(|e| format!("Failed to deserialize entry: {}", e))?;
                results.push(SessionSnapshotView::new(idx as u64, entry));
            }
            return Ok(results);
        }

        self.local_session_rows(session, false, None).await?.into_iter().map(|(key, value)| {
            let index = u64::from_be_bytes(key.try_into().map_err(|_| "Invalid key length")?);
            let entry = serde_json::from_slice(&value).map_err(|e| e.to_string())?;
            Ok(SessionSnapshotView::new(index, entry))
        }).collect()
    }

    /// Get the latest entry for a session, if any.
    pub async fn get_latest(&self, session: &str) -> Result<Option<SessionLogEntry>, String> {
        self.policy.check("session.read", serde_json::json!({"session":session,"latest":true}))?;
        if let Some(ref cluster) = self.cluster_node {
            let pairs = Self::cluster_session_rows(cluster, session)?;
            return match pairs.last() {
                Some((_key, val)) => {
                    let entry: SessionLogEntry = serde_json::from_str(val)
                        .map_err(|e| format!("Failed to deserialize entry: {}", e))?;
                    Ok(Some(entry))
                }
                None => Ok(None),
            };
        }

        self.local_session_rows(session, true, Some(1)).await?.first()
            .map(|(_,v)| serde_json::from_slice(v).map_err(|e| e.to_string())).transpose()
    }

    /// Seed session `to` from session `from`'s latest snapshot (copy-on-write
    /// session fork). Copies `from`'s most recent entry as `to`'s first entry,
    /// so `to` resumes `from`'s heap+fs on its next execution but writes
    /// subsequent snapshots under its own id — `from` is never modified.
    ///
    /// Idempotent: if `to` already has history, returns [`ForkOutcome::TargetExists`]
    /// without changing anything. If `from` has no history, returns
    /// [`ForkOutcome::SourceEmpty`].
    pub async fn fork(&self, from: &str, to: &str) -> Result<ForkOutcome, String> {
        self.policy.check("session.fork", serde_json::json!({"from":from,"to":to}))?;
        if self.get_latest(to).await?.is_some() {
            return Ok(ForkOutcome::TargetExists);
        }
        match self.get_latest(from).await? {
            Some(src) => {
                let entry = SessionLogEntry {
                    input_heap: Some(src.output_heap.clone()),
                    output_heap: src.output_heap.clone(),
                    output_fs: src.output_fs.clone(),
                    code: format!("// forked from session {from}"),
                    timestamp: now_iso8601(),
                };
                self.append(to, entry).await?;
                Ok(ForkOutcome::Forked {
                    heap: src.output_heap,
                    fs: src.output_fs,
                })
            }
            None => Ok(ForkOutcome::SourceEmpty),
        }
    }

    /// Flush all pending writes to disk.
    pub fn flush(&self) -> Result<(), String> {
        self.policy.check("session.flush", serde_json::json!({}))?;
        self.db.flush()
    }

    // --------------------------------------------------------------------
    // Shared formatting helper
    // --------------------------------------------------------------------

}

#[cfg(test)]
mod fork_tests {
    use super::*;
    use tempfile::TempDir;

    fn entry(heap: &str, fs: Option<&str>) -> SessionLogEntry {
        SessionLogEntry {
            input_heap: None,
            output_heap: heap.to_string(),
            output_fs: fs.map(String::from),
            code: "run".to_string(),
            timestamp: "2026-01-01T00:00:00Z".to_string(),
        }
    }

    fn log() -> (SessionLog, TempDir) {
        let dir = TempDir::new().expect("temp dir");
        let log = SessionLog::new(dir.path().to_str().unwrap()).expect("session log");
        (log, dir)
    }

    #[tokio::test]
    async fn fork_seeds_target_from_source_latest_snapshot() {
        let (log, _d) = log();
        log.append("parent", entry("heap1", Some("fs1"))).await.unwrap();
        log.append("parent", entry("heap2", Some("fs2"))).await.unwrap();

        let outcome = log.fork("parent", "child").await.unwrap();
        assert_eq!(
            outcome,
            ForkOutcome::Forked { heap: "heap2".into(), fs: Some("fs2".into()) }
        );
        // The child resumes the parent's LATEST heap+fs.
        let latest = log.get_latest("child").await.unwrap().unwrap();
        assert_eq!(latest.output_heap, "heap2");
        assert_eq!(latest.output_fs, Some("fs2".to_string()));
        assert_eq!(latest.input_heap, Some("heap2".to_string()));
    }

    #[tokio::test]
    async fn fork_is_copy_on_write_source_untouched() {
        let (log, _d) = log();
        log.append("parent", entry("heap1", None)).await.unwrap();
        log.fork("parent", "child").await.unwrap();

        // Advance the child independently.
        log.append("child", entry("heap-child", None)).await.unwrap();

        assert_eq!(log.get_latest("child").await.unwrap().unwrap().output_heap, "heap-child");
        // Parent is unchanged by the child's writes.
        assert_eq!(log.get_latest("parent").await.unwrap().unwrap().output_heap, "heap1");
    }

    #[tokio::test]
    async fn fork_into_existing_session_is_noop() {
        let (log, _d) = log();
        log.append("parent", entry("heap1", None)).await.unwrap();
        log.append("child", entry("existing", None)).await.unwrap();

        let outcome = log.fork("parent", "child").await.unwrap();
        assert_eq!(outcome, ForkOutcome::TargetExists);
        // Existing child history preserved.
        assert_eq!(log.get_latest("child").await.unwrap().unwrap().output_heap, "existing");
    }

    #[tokio::test]
    async fn fork_from_empty_source_is_noop() {
        let (log, _d) = log();
        let outcome = log.fork("nope", "child").await.unwrap();
        assert_eq!(outcome, ForkOutcome::SourceEmpty);
        assert!(log.get_latest("child").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn cluster_retention_counts_only_the_named_sessions_history() {
        let db = sled::Config::new().temporary(true).open().unwrap();
        let data = db.open_tree("data").unwrap();
        for session in ["team", "team:build"] {
            let key = format!("{}{:020}", SessionLog::entry_prefix_for_session(session), 1_u64);
            data.insert(key.as_bytes(), serde_json::to_vec(&entry(session, None)).unwrap()).unwrap();
        }
        let (log, _d) = log();
        let cluster = ClusterNode::new(Default::default(), db);
        assert_eq!(SessionLog::existing_cluster_retention(&cluster.clone().into(), "team").unwrap().entries, 1);
        let log = log.with_cluster(cluster);
        assert_eq!(log.list_entries("team").await.unwrap().len(), 1);
        assert_eq!(log.get_latest("team").await.unwrap().unwrap().output_heap, "team");
    }

    #[tokio::test]
    async fn session_reads_leave_missing_trees_absent() {
        let (log, _d) = log();
        assert!(log.get_latest("missing").await.unwrap().is_none());
        assert!(log.list_entries("another").await.unwrap().is_empty());
        assert!(log.list_sessions().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn quota_records_coexist_with_a_session_named_after_the_table() {
        let (log, _d) = log();
        let name = LOCAL_RETENTION_TREE;
        log.db.put(Write::new(name, 0_u64.to_be_bytes().to_vec(),
            serde_json::to_vec(&entry("old", None)).unwrap())).await.unwrap();
        log.append("other", entry("other", None)).await.unwrap();
        assert_eq!(log.append(name, entry("new", None)).await.unwrap(), 1);
        assert_eq!(log.list_entries(name).await.unwrap().len(), 2);
        assert_eq!(log.get_latest(name).await.unwrap().unwrap().output_heap, "new");
        assert!(log.list_sessions().await.unwrap().iter().any(|n| n == name));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_first_appends_share_one_quota_record() {
        let (log, _dir) = log();
        let log = log.with_retention_limits(2, 8, 16_384);
        let gate = Arc::new(tokio::sync::Barrier::new(8));
        let mut writers = tokio::task::JoinSet::new();
        for index in 0..8 {
            let log = log.clone();
            let gate = gate.clone();
            writers.spawn(async move {
                gate.wait().await;
                log.append("shared", entry(&index.to_string(), None)).await
            });
        }
        let mut sequences = Vec::new();
        while let Some(result) = writers.join_next().await {
            sequences.push(result.unwrap().unwrap());
        }
        sequences.sort_unstable();
        assert_eq!(sequences, (0..8).collect::<Vec<_>>());
        assert_eq!(log.list_entries("shared").await.unwrap().len(), 8);
        assert_eq!(log.append("another", entry("first", None)).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn rejected_first_append_preserves_session_capacity() {
        let first = entry("heap", None);
        let first_bytes = serde_json::to_vec(&first).unwrap().len() as u64;
        let (log, _dir) = log();
        let log = log.with_retention_limits(1, 1, first_bytes);
        assert!(
            log.append("oversize", entry("longer heap value", None))
                .await.unwrap_err().contains("byte quota")
        );
        assert!(log.list_sessions().await.unwrap().is_empty());
        assert_eq!(log.append("kept", first).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn retention_limits_session_and_entry_counts() {
        let (log, _d) = log();
        let log = log.with_retention_limits(1, 2, u64::MAX);
        log.append("kept", entry("heap1", None)).await.unwrap();
        log.append("kept", entry("heap2", None)).await.unwrap();

        assert!(
            log.append("kept", entry("heap3", None))
                .await
                .unwrap_err()
                .contains("entry quota")
        );
        assert!(
            log.append("other", entry("heap", None))
                .await
                .unwrap_err()
                .contains("session quota")
        );
        assert_eq!(log.list_entries("kept").await.unwrap().len(), 2);
        assert_eq!(log.list_sessions().await.unwrap(), vec!["kept"]);
    }

    #[tokio::test]
    async fn retention_byte_limit_preserves_existing_history() {
        let first = entry("heap1", None);
        let first_bytes = serde_json::to_vec(&first).unwrap().len() as u64;
        let (log, _d) = log();
        let log = log.with_retention_limits(1, 10, first_bytes);
        log.append("kept", first).await.unwrap();

        assert!(
            log.append("kept", entry("heap2", None))
                .await
                .unwrap_err()
                .contains("byte quota")
        );
        assert_eq!(
            log.get_latest("kept")
                .await
                .unwrap()
                .unwrap()
                .output_heap,
            "heap1"
        );
    }
}
