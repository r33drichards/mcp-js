//! The mutable pointer plane: human-readable labels mapping a name to a current
//! manifest CA id, plus a per-label append-only reflog enabling rollback.
//!
//! This is the only coordinated write in the system — blobs and manifests are
//! immutable and idempotent. Standalone CAS uses a backend transaction for
//! both the head and reflog; in cluster mode (`with_cluster`) pointer moves
//! route through the Raft leader. Sled is the default, DynamoDB is opt-in.

use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::cluster::ClusterNode;
use crate::owner_storage::ClusterStorage;
use mcp_metadata_store::{MetadataStore, SledStore, Write};

pub(crate) const SKILL_PREFIX: &str = "__mcp_skills__/";
pub(crate) fn reserved(label: &str) -> bool {
    label.starts_with(SKILL_PREFIX)
}

pub type CaId = [u8; 32];

/// Upper bound on a reflog message, in bytes. The reflog is append-only and
/// `log()` loads every entry into memory, so an unbounded message would let a
/// single push bloat the log and slow every later scan. 4 KiB is generous for a
/// commit-style note while keeping per-entry cost bounded.
pub const MAX_MESSAGE_LEN: usize = 4096;

/// Reject a reflog message that exceeds [`MAX_MESSAGE_LEN`]. Returns the message
/// unchanged when acceptable so callers can use it inline.
fn check_message(message: Option<String>) -> Result<Option<String>, String> {
    if let Some(m) = &message {
        if m.len() > MAX_MESSAGE_LEN {
            return Err(format!(
                "label message too long: {} bytes (max {MAX_MESSAGE_LEN})",
                m.len()
            ));
        }
    }
    Ok(message)
}

const HEAD_TREE: &str = "fs_label_heads";
const LOG_TREE: &str = "fs_label_log";

// Replicated-KV key prefixes used in cluster mode (mirrors heap_tags style).
const CL_HEAD_PREFIX: &str = "fl:head:";
const CL_LOG_PREFIX: &str = "fl:log:";

fn to_hex(id: &CaId) -> String {
    let mut s = String::with_capacity(64);
    for b in id {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

fn from_hex(s: &str) -> Result<CaId, String> {
    if s.len() != 64 {
        return Err(format!("invalid CA id hex length: {}", s.len()));
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16)
            .map_err(|e| format!("invalid CA id hex: {e}"))?;
    }
    Ok(out)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum RefOp {
    Create,
    Push,
    Reset,
    Force,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RefLogEntry {
    /// Unix timestamp (millis) when the move happened.
    pub at: i64,
    pub from: Option<CaId>,
    pub to: CaId,
    pub op: RefOp,
    /// Optional human note recorded with the move, like a commit message.
    /// `#[serde(default)]` keeps reflog entries written before this field
    /// existed deserializable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Clone)]
pub struct LabelStore {
    pub(crate) policy: crate::owner_storage::StorePolicy,
    db: Arc<dyn MetadataStore>,
    /// When set, label pointer moves are coordinated through the Raft leader so
    /// CAS is linearizable cluster-wide; otherwise they are single-node.
    cluster_node: Option<ClusterStorage>,
}

impl LabelStore {
    pub fn with_service_io(mut self, service: crate::service_io::ServiceIo) -> Self {
        self.policy = crate::owner_storage::StorePolicy::runtime(service);
        self
    }

    pub(crate) fn with_sled_service_io(mut self, service: crate::service_io::ServiceIo) -> Self {
        self.db = super::heap_storage::guard_metadata(self.db, service.clone(), "sled", "labels");
        self.with_service_io(service)
    }

    pub fn new(path: &str) -> Result<Self, String> {
        let db = sled::open(path).map_err(|e| format!("Failed to open sled db: {e}"))?;
        Ok(Self {
            db: Arc::new(SledStore(db)),
            policy: Default::default(),
            cluster_node: None,
        })
    }

    pub fn from_db(db: sled::Db) -> Self {
        Self {
            db: Arc::new(SledStore(db)),
            policy: Default::default(),
            cluster_node: None,
        }
    }

    /// Ephemeral in-memory store. Available in normal builds so integration-test
    /// crates can construct one.
    pub fn in_memory() -> Self {
        let db = sled::Config::new()
            .temporary(true)
            .open()
            .expect("open temporary sled db");
        Self::from_db(db)
    }

    /// Construct a label store with an explicitly selected persistence backend.
    pub fn from_store(db: Arc<dyn MetadataStore>) -> Self {
        Self { db, policy: Default::default(), cluster_node: None }
    }

    pub fn with_cluster(self, node: Arc<ClusterNode>) -> Self {
        self.with_cluster_storage(node.into())
    }

    pub(crate) fn with_cluster_storage(mut self, storage: ClusterStorage) -> Self {
        self.cluster_node = Some(storage);
        self
    }

    fn cl_head_key(label: &str) -> String {
        format!("{CL_HEAD_PREFIX}{label}")
    }

    /// Cluster reflog keys sort by time within a label's prefix; a uuid suffix
    /// keeps entries written in the same millisecond (possibly on different
    /// nodes) distinct.
    fn cl_log_key(label: &str, at: i64) -> String {
        format!(
            "{CL_LOG_PREFIX}{label}\u{0}{:020}-{}",
            at.max(0),
            uuid::Uuid::new_v4()
        )
    }

    fn cl_log_prefix(label: &str) -> String {
        format!("{CL_LOG_PREFIX}{label}\u{0}")
    }

    /// The replicated (key, value) pair for a reflog entry. Passed as an `extra`
    /// companion write so the reflog append commits atomically with the head
    /// move it records, never as a separate write (see the
    /// `specs/FsLabelAtomicWrite` TLA+ model).
    fn cl_log_kv(&self, label: &str, entry: &RefLogEntry) -> Result<(String, String), String> {
        self.policy.check("runtime.entropy", serde_json::json!({"purpose":"reflog"}))?;
        let key = Self::cl_log_key(label, entry.at);
        let val = serde_json::to_string(entry).map_err(|e| e.to_string())?;
        Ok((key, val))
    }

    async fn read_head(&self, label: &str) -> Result<Option<CaId>, String> {
        self.db.get(HEAD_TREE, label.as_bytes()).await?.map(|v| to_caid(&v)).transpose()
    }

    async fn move_head(&self, label: &str, expected: Option<CaId>, target: CaId, op: RefOp, message: Option<String>) -> Result<bool, String> {
        let id = self.db.generate_id().await?;
        let entry = RefLogEntry { at: Self::now(), from: expected, to: target, op, message };
        self.db.compare_and_swap(
            Write::new(HEAD_TREE, label.as_bytes(), target.to_vec()),
            expected.map(|v| v.to_vec()),
            vec![Write::new(LOG_TREE, log_key(label, id), serde_json::to_vec(&entry).map_err(|e| e.to_string())?)],
        ).await
    }

    fn now() -> i64 {
        chrono::Utc::now().timestamp_millis()
    }

    /// Create a new label pointing at `head`. Fails if it already exists.
    /// `message` is an optional human note recorded on the reflog entry.
    pub async fn create(
        &self,
        label: &str,
        head: CaId,
        message: Option<String>,
    ) -> Result<(), String> {
        self.policy.check("snapshot.create", serde_json::json!({"label":label,"head":to_hex(&head)}))?;
        let message = check_message(message)?;
        if let Some(cluster) = &self.cluster_node {
            // CAS from "absent" (expected None) creates exclusively cluster-wide.
            // The reflog entry rides along as an atomic companion write so the
            // head and reflog can never diverge across a leader change.
            let entry =
                RefLogEntry { at: Self::now(), from: None, to: head, op: RefOp::Create, message };
            let applied = cluster
                .cas_with_or_forward(
                    Self::cl_head_key(label),
                    None,
                    to_hex(&head),
                    vec![self.cl_log_kv(label, &entry)?],
                )
                .await?;
            if !applied {
                return Err(format!("label already exists: {label}"));
            }
            return Ok(());
        }
        if !self.move_head(label, None, head, RefOp::Create, message).await? {
            return Err(format!("label already exists: {label}"));
        }
        Ok(())
    }

    /// Persist the standalone head and reflog before acknowledging a publication.
    /// Cluster moves commit through Raft and never write the local label store.
    pub(crate) fn flush_local(&self) -> Result<(), String> {
        if self.cluster_node.is_none() {
            self.db.flush()?;
        }
        Ok(())
    }

    pub async fn resolve(&self, label: &str) -> Result<Option<CaId>, String> {
        self.policy.check("snapshot.resolve", serde_json::json!({"label":label}))?;
        if let Some(cluster) = &self.cluster_node {
            return match cluster.get(&Self::cl_head_key(label)).await? {
                Some(hex) => from_hex(&hex).map(Some),
                None => Ok(None),
            };
        }
        self.read_head(label).await
    }

    /// Atomic compare-and-set. Advances `label` to `new` only if its current
    /// head equals `expect`; records a `Push` reflog entry (carrying the
    /// optional `message`) on success.
    pub async fn cas(
        &self,
        label: &str,
        expect: Option<CaId>,
        new: CaId,
        message: Option<String>,
    ) -> Result<bool, String> {
        self.policy.check("snapshot.push", serde_json::json!({"label":label,"new":to_hex(&new),"expect":expect.as_ref().map(to_hex)}))?;
        let message = check_message(message)?;
        if let Some(cluster) = &self.cluster_node {
            // The reflog append is an atomic companion of the head CAS: it is
            // committed in the same replicated entry iff the compare matches.
            let entry =
                RefLogEntry { at: Self::now(), from: expect, to: new, op: RefOp::Push, message };
            let applied = cluster
                .cas_with_or_forward(
                    Self::cl_head_key(label),
                    expect.as_ref().map(to_hex),
                    to_hex(&new),
                    vec![self.cl_log_kv(label, &entry)?],
                )
                .await?;
            return Ok(applied);
        }
        self.move_head(label, expect, new, RefOp::Push, message).await
    }

    /// Unconditionally move `label` to `target` (the `reset` verb). Records a
    /// `Reset` reflog entry (carrying the optional `message`), retaining the
    /// rolled-past id for roll-forward/GC.
    pub async fn force(
        &self,
        label: &str,
        target: CaId,
        message: Option<String>,
    ) -> Result<(), String> {
        self.policy.check("snapshot.reset", serde_json::json!({"label":label,"target":to_hex(&target)}))?;
        let message = check_message(message)?;
        if let Some(cluster) = &self.cluster_node {
            let current = self.resolve(label).await?;
            // Unconditional move: a blind put forwarded to the leader, with the
            // reflog entry as an atomic companion write so the move is always
            // recorded.
            let entry = RefLogEntry {
                at: Self::now(),
                from: current,
                to: target,
                op: RefOp::Reset,
                message,
            };
            cluster
                .put_with_or_forward(
                    Self::cl_head_key(label),
                    to_hex(&target),
                    vec![self.cl_log_kv(label, &entry)?],
                )
                .await?;
            return Ok(());
        }
        // Retry a definite CAS conflict so the reflog's `from` is truthful
        // even with several independent Lambda writers.
        for _ in 0..64 {
            let current = self.read_head(label).await?;
            if self.move_head(label, current, target, RefOp::Reset, message.clone()).await? { return Ok(()); }
        }
        Err("label contention: retry force".into())
    }

    pub async fn log(&self, label: &str) -> Result<Vec<RefLogEntry>, String> {
        self.policy.check("snapshot.log", serde_json::json!({"label":label}))?;
        if let Some(cluster) = &self.cluster_node {
            let mut out = Vec::new();
            // scan_prefix returns entries sorted by key, i.e. by timestamp.
            for (_k, v) in cluster.scan_prefix(&Self::cl_log_prefix(label))? {
                out.push(serde_json::from_str(&v).map_err(|e| e.to_string())?);
            }
            return Ok(out);
        }
        self.db.scan(LOG_TREE, &log_prefix(label), false, None).await?.into_iter()
            .map(|(_,v)| serde_json::from_slice(&v).map_err(|e| e.to_string())).collect()
    }

    /// Return the most recent `limit` reflog entries for `label`, oldest-first
    /// within that window. This bounds the read so a very long history doesn't
    /// force loading every entry — the single-node path walks the prefix
    /// newest-first and stops after `limit`. `limit == 0` yields an empty vec.
    pub async fn log_recent(
        &self,
        label: &str,
        limit: usize,
    ) -> Result<Vec<RefLogEntry>, String> {
        self.policy.check("snapshot.log", serde_json::json!({"label":label,"limit":limit}))?;
        if limit == 0 {
            return Ok(Vec::new());
        }
        if let Some(cluster) = &self.cluster_node {
            // The replicated KV materializes the whole prefix scan; keep the
            // tail so the result still honours `limit`.
            let all = cluster.scan_prefix(&Self::cl_log_prefix(label))?;
            let start = all.len().saturating_sub(limit);
            let mut out = Vec::with_capacity(all.len() - start);
            for (_k, v) in &all[start..] {
                out.push(serde_json::from_str(v).map_err(|e| e.to_string())?);
            }
            return Ok(out);
        }
        let mut entries: Vec<RefLogEntry> = self.db.scan(LOG_TREE, &log_prefix(label), true, Some(limit)).await?.into_iter()
            .map(|(_,v)| serde_json::from_slice(&v).map_err(|e| e.to_string())).collect::<Result<_,_>>()?;
        entries.reverse();
        Ok(entries)
    }

    pub async fn list(&self) -> Result<Vec<(String, CaId)>, String> {
        self.policy.check("snapshot.list", serde_json::json!({}))?;
        if let Some(cluster) = &self.cluster_node {
            let mut out = Vec::new();
            for (k, v) in cluster.scan_prefix(CL_HEAD_PREFIX)? {
                let label = k[CL_HEAD_PREFIX.len()..].to_string();
                out.push((label, from_hex(&v)?));
            }
            return Ok(out);
        }
        self.db.scan(HEAD_TREE, b"", false, None).await?.into_iter()
            .map(|(k,v)| Ok((String::from_utf8(k).map_err(|e| e.to_string())?, to_caid(&v)?))).collect()
    }
}

fn to_caid(bytes: &[u8]) -> Result<CaId, String> {
    bytes
        .try_into()
        .map_err(|_| format!("invalid CA id length: {}", bytes.len()))
}

/// Log keys are `{label}\0{id:020}` so a `scan_prefix` over `{label}\0` yields
/// exactly that label's entries in insertion order. A NUL separator keeps a
/// label name from being a prefix of another (e.g. "main" vs "main2").
fn log_prefix(label: &str) -> Vec<u8> {
    let mut p = label.as_bytes().to_vec();
    p.push(0);
    p
}

fn log_key(label: &str, id: u64) -> Vec<u8> {
    let mut k = log_prefix(label);
    k.extend_from_slice(format!("{id:020}").as_bytes());
    k
}
