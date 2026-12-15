//! Keyed artifact store — lets sandboxed JS hand results of any content type
//! back to the MCP client: images, audio, CSVs, JSON, arbitrary binary.
//!
//! JS calls `artifact(key, mime, bytes)` to store (or overwrite) an artifact
//! under a caller-chosen key. Server registries store artifact payloads in S3 or files,
//! with references in the runtime tree (`"artifacts"`), so they can be fetched
//! later with the `get_artifact` MCP tool. The flow also runs the other way:
//! a client asks the `get_artifact_upload_url` MCP tool for a one-time URL,
//! sends a file's bytes to it over plain HTTP (or uses
//! `PUT /api/artifacts/{key}` with its own credentials), and JS reads the
//! file back with `artifact.get(key)` / `artifact.list()`. The MCP layer renders each
//! artifact as the closest MCP-spec content block for its mime type —
//! `image/*` → `ImageContent` and `audio/*` → `AudioContent` (base64 data +
//! mimeType, the spec's way to put images/audio in front of a model), UTF-8
//! payloads → `TextContent`, and other binary → base64 text.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use super::hooks::{
    inventory as ops,
    io::{Authorized, Request},
};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use deno_core::{JsRuntime, OpState, op2};
use deno_error::JsErrorBox;
use serde::Serialize;

// ── Limits ───────────────────────────────────────────────────────────────

/// Maximum payload size for a single artifact. Generous for model-bound
/// images (Claude caps images at ~5 MB) while still bounding stored payloads.
pub const MAX_ARTIFACT_BYTES: usize = 16 * 1024 * 1024;

/// Default aggregate logical retention budget for the ordinary engine store.
/// Operators embedding the engine may select a different positive budget.
pub const DEFAULT_ARTIFACT_MAX_TOTAL_BYTES: u64 = 256 * 1024 * 1024;

/// Maximum keyed artifacts retained by the ordinary and embedded stores.
pub const DEFAULT_ARTIFACT_MAX_ENTRIES: usize = 4_096;

/// Maximum artifact key length in bytes.
pub const MAX_KEY_BYTES: usize = 256;

/// Maximum mime-type length in bytes.
pub const MAX_MIME_BYTES: usize = 128;

// ── Types ────────────────────────────────────────────────────────────────

/// Artifact metadata (everything except the payload bytes).
#[derive(Debug, Clone, Serialize, serde::Deserialize, uniffi::Record)]
pub struct ArtifactMeta {
    pub key: String,
    pub mime_type: String,
    pub size_bytes: u64,
    pub created_at: String,
    /// Execution that (last) wrote this artifact, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<String>,
}

/// A stored artifact: metadata plus payload bytes.
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct Artifact {
    pub meta: ArtifactMeta,
    pub bytes: Vec<u8>,
}

/// Transport-agnostic rendering of an artifact payload, keyed off the stored
/// mime type. Artifacts are generic containers — any mime type, any bytes —
/// and the MCP handlers map each variant to the closest MCP-spec content
/// block: `Image` → `ImageContent`, `Audio` → `AudioContent` (both base64
/// data + mimeType per the spec), everything else → `TextContent`.
#[derive(Debug, Clone)]
pub enum ArtifactContent {
    /// `image/*` artifact → MCP `ImageContent` (base64 data + mime type).
    Image {
        data_base64: String,
        mime_type: String,
    },
    /// `audio/*` artifact → MCP `AudioContent` (base64 data + mime type).
    Audio {
        data_base64: String,
        mime_type: String,
    },
    /// UTF-8 payload of any other mime type → MCP `TextContent` (raw text).
    Text(String),
    /// Any other binary payload → MCP `TextContent` carrying base64.
    Base64(String),
}

impl ArtifactContent {
    /// Label for JSON metadata so callers know what they're getting.
    pub fn encoding(&self) -> &'static str {
        match self {
            ArtifactContent::Image { .. } => "image",
            ArtifactContent::Audio { .. } => "audio",
            ArtifactContent::Text(_) => "utf-8",
            ArtifactContent::Base64(_) => "base64",
        }
    }
}

impl Artifact {
    /// Render the payload for an MCP tool result.
    pub fn content(&self) -> ArtifactContent {
        if self.meta.mime_type.starts_with("image/") {
            ArtifactContent::Image {
                data_base64: BASE64.encode(&self.bytes),
                mime_type: self.meta.mime_type.clone(),
            }
        } else if self.meta.mime_type.starts_with("audio/") {
            ArtifactContent::Audio {
                data_base64: BASE64.encode(&self.bytes),
                mime_type: self.meta.mime_type.clone(),
            }
        } else {
            match std::str::from_utf8(&self.bytes) {
                Ok(s) => ArtifactContent::Text(s.to_string()),
                Err(_) => ArtifactContent::Base64(BASE64.encode(&self.bytes)),
            }
        }
    }

    /// How `content()` will encode the payload, computed without rendering
    /// (no base64 allocation — `content()` can be up to 16 MiB of encoding).
    pub fn encoding(&self) -> &'static str {
        if self.meta.mime_type.starts_with("image/") {
            "image"
        } else if self.meta.mime_type.starts_with("audio/") {
            "audio"
        } else if std::str::from_utf8(&self.bytes).is_ok() {
            "utf-8"
        } else {
            "base64"
        }
    }
}

// ── Store ────────────────────────────────────────────────────────────────

/// Backend-independent keyed artifact store. Values are encoded as
/// `[u32 BE header_len][JSON header][payload bytes]` where the header carries
/// the metadata (mime type, timestamp, writing execution).
#[derive(Clone)]
pub struct ArtifactStore {
    tree: mcp_metadata_store::RuntimeTree,
    lru: Option<Arc<Mutex<ArtifactLru>>>,
}

const EVICTION_QUEUE_LIMIT: usize = 128;

#[derive(Clone, Debug, uniffi::Record)]
pub struct ArtifactEviction {
    pub key: String,
    pub size_bytes: u64,
    pub reason: String,
}

impl ArtifactEviction {
    fn execution_warning(&self) -> String {
        format!(
            "artifact evicted: key={:?} size_bytes={} reason={}",
            self.key, self.size_bytes, self.reason
        )
    }

    fn log(&self) {
        tracing::info!(artifact_key = ?self.key, size_bytes = self.size_bytes,
            reason = %self.reason, "artifact evicted");
    }
}

#[derive(Clone, Debug, Default, uniffi::Record)]
pub struct ArtifactEvictions {
    pub events: Vec<ArtifactEviction>,
    pub dropped_events: u64,
}

struct LruEntry {
    rank: u64,
    size: u64,
    object: Option<String>,
}

struct ArtifactLru {
    limit: u64,
    max_entries: usize,
    used: u64,
    rank: u64,
    worker_seed_rank: Option<u64>,
    entries: HashMap<String, LruEntry>,
    oldest: BTreeMap<u64, String>,
    refs: HashMap<String, usize>,
    // Only the private artifact-memory override is exclusively owned here.
    // Shared/durable payloads retain their existing GC policy.
    memory: Option<Arc<super::heap_storage::MemoryHeapStorage>>,
    events: VecDeque<ArtifactEviction>,
    dropped_events: u64,
    gc_pending: bool,
}

impl ArtifactLru {
    fn reserve_rank(&mut self) -> Result<u64, String> {
        self.rank = self
            .rank
            .checked_add(1)
            .ok_or("artifact LRU rank exhausted")?;
        Ok(self.rank)
    }

    fn record(&mut self, key: &str, size: u64, rank: u64, object: Option<String>) {
        if self.memory.is_some() {
            if let Some(object) = &object {
                *self.refs.entry(object.clone()).or_default() += 1;
            }
        }
        self.remove(key);
        self.used += size.max(1);
        self.oldest.insert(rank, key.into());
        self.entries
            .insert(key.into(), LruEntry { rank, size, object });
    }

    fn remove(&mut self, key: &str) -> Option<LruEntry> {
        let entry = self.entries.remove(key)?;
        self.used -= entry.size.max(1);
        self.oldest.remove(&entry.rank);
        if let (Some(memory), Some(object)) = (&self.memory, &entry.object) {
            if let Some(count) = self.refs.get_mut(object) {
                *count -= 1;
                if *count == 0 {
                    self.refs.remove(object);
                    memory.remove_exclusive_object(object);
                }
            }
        }
        Some(entry)
    }

    fn trim(
        &mut self,
        tree: &mcp_metadata_store::RuntimeTree,
        mut on_eviction: impl FnMut(&ArtifactEviction),
    ) -> Result<usize, String> {
        let mut evicted = 0usize;
        while self.used > self.limit || self.entries.len() > self.max_entries {
            let (_, key) = self
                .oldest
                .first_key_value()
                .ok_or("artifact LRU index is empty")?;
            let key = key.clone();
            // Only publish an eviction after the backend removes its metadata.
            tree.remove(key.as_bytes())?;
            let entry = self.remove(&key).ok_or("artifact LRU key is missing")?;
            let event = ArtifactEviction {
                key,
                size_bytes: entry.size,
                reason: "capacity".into(),
            };
            on_eviction(&event);
            if self.events.len() == EVICTION_QUEUE_LIMIT {
                self.events.pop_front();
                self.dropped_events = self.dropped_events.saturating_add(1);
            }
            self.events.push_back(event);
            evicted += 1;
        }
        Ok(evicted)
    }
}

#[derive(Serialize, serde::Deserialize)]
struct StoredHeader {
    mime_type: String,
    created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    execution_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    payload: Option<mcp_metadata_store::content::ObjectRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    access_rank: Option<u64>,
}

impl ArtifactStore {
    pub fn new(tree: impl Into<mcp_metadata_store::RuntimeTree>) -> Self {
        let tree = tree.into();
        Self { tree, lru: None }
    }

    /// Wrap an artifact index with logical LRU retention. The byte budget is
    /// caller-selected and the entry-count budget is always enforced. All
    /// users of the index in this process must share this handle; independently
    /// constructed handles do not form a distributed budget.
    pub(crate) fn with_lru(
        mut self,
        max_bytes: u64,
        memory: Option<Arc<super::heap_storage::MemoryHeapStorage>>,
    ) -> Result<Self, String> {
        if max_bytes == 0 {
            return Err("artifact LRU byte budget must be positive".into());
        }
        let mut items = Vec::new();
        for item in self.tree.iter_with_objects() {
            let (key, value, reference) = item?;
            let key = String::from_utf8(key).map_err(|e| e.to_string())?;
            let (meta, _, header) = decode_header(&key, &value)?;
            let object = reference.or(header.payload);
            let size = object.as_ref().map_or(meta.size_bytes, |r| r.size_bytes);
            items.push((header.access_rank, header.created_at, key, size, object));
        }
        // Old records lack a rank and are ordered by creation time until read.
        items.sort_by(|a, b| (&a.0, &a.1, &a.2).cmp(&(&b.0, &b.1, &b.2)));
        let mut state = ArtifactLru {
            limit: max_bytes,
            max_entries: DEFAULT_ARTIFACT_MAX_ENTRIES,
            used: 0,
            rank: 0,
            worker_seed_rank: None,
            entries: HashMap::new(),
            oldest: BTreeMap::new(),
            refs: HashMap::new(),
            memory,
            events: VecDeque::new(),
            dropped_events: 0,
            gc_pending: false,
        };
        let latest = items.last().and_then(|item| item.0).unwrap_or(0);
        for (_, _, key, size, object) in items {
            let rank = state.reserve_rank()?;
            state.record(&key, size, rank, object.map(|r| r.key()));
        }
        state.rank = state.rank.max(latest);
        let evicted = state.trim(&self.tree, ArtifactEviction::log)?;
        if evicted > 0 && self.tree.has_objects() {
            state.gc_pending = !self.collect_unreferenced_payloads();
        }
        self.lru = Some(Arc::new(Mutex::new(state)));
        Ok(self)
    }

    fn collect_unreferenced_payloads(&self) -> bool {
        if let Err(error) = self
            .tree
            .collect_runtime_objects(std::time::Duration::ZERO)
        {
            tracing::warn!(%error, "artifact payload collection deferred");
            return false;
        }
        true
    }

    pub(crate) fn take_evictions(&self) -> Result<ArtifactEvictions, String> {
        let Some(state) = &self.lru else {
            return Ok(ArtifactEvictions::default());
        };
        let mut state = state.lock().map_err(|_| "artifact LRU lock poisoned")?;
        Ok(ArtifactEvictions {
            events: state.events.drain(..).collect(),
            dropped_events: std::mem::take(&mut state.dropped_events),
        })
    }

    #[cfg(test)]
    pub(crate) fn retention_limit_for_test(&self) -> Result<Option<u64>, String> {
        self.lru
            .as_ref()
            .map(|state| {
                state
                    .lock()
                    .map(|state| state.limit)
                    .map_err(|_| "artifact LRU lock poisoned".to_string())
            })
            .transpose()
    }

    /// Validate and store an artifact, overwriting any previous value under
    /// the same key. Returns the stored metadata.
    pub fn put(
        &self,
        key: &str,
        mime_type: &str,
        bytes: &[u8],
        execution_id: Option<&str>,
    ) -> Result<ArtifactMeta, String> {
        self.put_with_evictions(key, mime_type, bytes, execution_id, ArtifactEviction::log)
    }

    fn put_with_evictions(
        &self,
        key: &str,
        mime_type: &str,
        bytes: &[u8],
        execution_id: Option<&str>,
        on_eviction: impl FnMut(&ArtifactEviction),
    ) -> Result<ArtifactMeta, String> {
        validate(key, mime_type, bytes.len())?;

        let mut lru = self
            .lru
            .as_ref()
            .map(|lru| lru.lock())
            .transpose()
            .map_err(|_| "artifact LRU lock poisoned")?;
        let size = bytes.len() as u64;
        let access_rank = if let Some(lru) = lru.as_mut() {
            if size.max(1) > lru.limit {
                return Err(format!(
                    "artifact: payload exceeds the LRU byte budget of {} bytes (got {size})",
                    lru.limit
                ));
            }
            Some(lru.reserve_rank()?)
        } else {
            None
        };
        let lease = self.tree.read_lease()?;
        let payload = if self.tree.has_objects() {
            Some(
                self.tree
                    .put_object(mcp_metadata_store::content::ObjectKind::Artifact, bytes)?,
            )
        } else {
            None
        }; // Explicit raw-tree callers retain legacy encodings.
        let header = StoredHeader {
            mime_type: mime_type.to_string(),
            created_at: chrono::Utc::now().to_rfc3339(),
            execution_id: execution_id.map(str::to_string),
            payload: None,
            access_rank,
        };
        let value = encode_header(&header, if payload.is_none() { bytes } else { &[] })?;
        let object = payload.as_ref().map(|r| r.key());
        self.tree
            .insert_object_metadata(key.as_bytes(), value, payload)
            .map_err(|error| format!("artifact: failed to store '{key}': {error}"))?;
        drop(lease);
        let mut collect = false;
        if let (Some(lru), Some(rank)) = (lru.as_mut(), access_rank) {
            let replaced = lru.entries.get(key).is_some_and(|old| old.object != object);
            lru.record(key, size, rank, object);
            // A partial trim can retire some metadata before a later removal fails.
            let over_budget = lru.used > lru.limit || lru.entries.len() > lru.max_entries;
            lru.gc_pending |= replaced || over_budget;
            lru.trim(&self.tree, on_eviction)?;
            collect = std::mem::take(&mut lru.gc_pending);
        }
        drop(lru);
        if collect && self.tree.has_objects() && !self.collect_unreferenced_payloads() {
            if let Some(lru) = &self.lru {
                lru.lock().map_err(|_| "artifact LRU lock poisoned")?.gc_pending = true;
            }
        }

        Ok(ArtifactMeta {
            key: key.to_string(),
            mime_type: header.mime_type,
            size_bytes: bytes.len() as u64,
            created_at: header.created_at,
            execution_id: header.execution_id,
        })
    }

    /// Fetch an artifact by key. `Ok(None)` when the key doesn't exist.
    pub fn get(&self, key: &str) -> Result<Option<Artifact>, String> {
        self.read_with_recency(key, |_| true)
    }

    /// Private worker copies must preserve the parent's eviction order.
    pub(super) fn read_with_recency(
        &self,
        key: &str,
        promote: impl FnOnce(&ArtifactMeta) -> bool,
    ) -> Result<Option<Artifact>, String> {
        let mut lru = self
            .lru
            .as_ref()
            .map(|lru| lru.lock())
            .transpose()
            .map_err(|_| "artifact LRU lock poisoned")?;
        let _lease = self.tree.read_lease()?;
        let Some((value, reference)) = self
            .tree
            .get_with_object(key.as_bytes())
            .map_err(|e| format!("artifact: failed to read '{}': {}", key, e))?
        else {
            return Ok(None);
        };
        let (mut meta, payload_start, mut header) = decode_header(key, &value)?;
        let reference = reference.or_else(|| header.payload.clone());
        if let Some(reference) = &reference {
            meta.size_bytes = reference.size_bytes;
        }
        let bytes = match &reference {
            Some(reference) => self.tree.get_object(reference.clone())?,
            None => value[payload_start..].to_vec(),
        };
        if let Some(lru) = lru.as_mut().filter(|_| promote(&meta)) {
            let rank = lru.reserve_rank()?;
            header.access_rank = Some(rank);
            header.payload = None;
            let value = encode_header(&header, if reference.is_none() { &bytes } else { &[] })?;
            let object = reference.as_ref().map(|r| r.key());
            self.tree
                .insert_object_metadata(key.as_bytes(), value, reference)?;
            lru.record(key, meta.size_bytes, rank, object);
        }
        Ok(Some(Artifact { meta, bytes }))
    }

    pub(super) fn worker_seed_keys(&self) -> Result<Vec<String>, String> {
        if let Some(lru) = &self.lru {
            let state = lru.lock().map_err(|_| "artifact LRU lock poisoned")?;
            return Ok(state.oldest.values().cloned().collect());
        }
        Ok(self.list()?.into_iter().map(|meta| meta.key).collect())
    }

    pub(crate) fn mark_worker_seeded(&self) -> Result<(), String> {
        if let Some(lru) = &self.lru {
            let mut state = lru.lock().map_err(|_| "artifact LRU lock poisoned")?;
            state.worker_seed_rank = Some(state.rank);
        }
        Ok(())
    }

    pub(crate) fn worker_accessed_keys(&self) -> Result<Vec<String>, String> {
        use std::ops::Bound::{Excluded, Unbounded};
        let Some(lru) = &self.lru else {
            return Ok(Vec::new());
        };
        let state = lru.lock().map_err(|_| "artifact LRU lock poisoned")?;
        let Some(rank) = state.worker_seed_rank else {
            return Ok(Vec::new());
        };
        Ok(state.oldest.range((Excluded(rank), Unbounded))
            .map(|(_, key)| key.clone()).collect())
    }

    /// List metadata for all stored artifacts, sorted by key.
    pub fn list(&self) -> Result<Vec<ArtifactMeta>, String> {
        let _guard = self
            .lru
            .as_ref()
            .map(|lru| lru.lock())
            .transpose()
            .map_err(|_| "artifact LRU lock poisoned")?;
        let mut out = Vec::new();
        for item in self.tree.iter_with_objects() {
            let (k, value, reference) =
                item.map_err(|e| format!("artifact: failed to iterate store: {}", e))?;
            let key = String::from_utf8_lossy(&k).to_string();
            let (mut meta, _, _) = decode_header(&key, &value)?;
            if let Some(reference) = reference {
                meta.size_bytes = reference.size_bytes;
            }
            out.push(meta);
        }
        Ok(out)
    }
}

/// Check a prospective artifact against the store's rules. `put` runs this
/// itself; callers that need to tell a bad request from a storage failure
/// (the REST upload handlers) run it first, so anything `put` then reports
/// is the store's fault.
pub fn validate(key: &str, mime_type: &str, size_bytes: usize) -> Result<(), String> {
    validate_key(key)?;
    validate_mime(mime_type)?;
    if size_bytes > MAX_ARTIFACT_BYTES {
        return Err(format!(
            "artifact: payload exceeds {} bytes (got {})",
            MAX_ARTIFACT_BYTES, size_bytes
        ));
    }
    Ok(())
}

fn validate_key(key: &str) -> Result<(), String> {
    if key.is_empty() {
        return Err("artifact: key must be a non-empty string".to_string());
    }
    if key.len() > MAX_KEY_BYTES {
        return Err(format!(
            "artifact: key exceeds {} bytes (got {})",
            MAX_KEY_BYTES,
            key.len()
        ));
    }
    Ok(())
}

fn validate_mime(mime_type: &str) -> Result<(), String> {
    // Also restrict to visible ASCII: the mime type is script-controlled
    // and is served back verbatim as an HTTP Content-Type header, so
    // whitespace/control bytes must never reach it.
    if mime_type.is_empty()
        || !mime_type.contains('/')
        || !mime_type.bytes().all(|b| (0x21..=0x7e).contains(&b))
    {
        return Err(format!(
            "artifact: mime must look like \"type/subtype\" (e.g. \"image/png\"), got {:?}",
            mime_type
        ));
    }
    if mime_type.len() > MAX_MIME_BYTES {
        return Err(format!(
            "artifact: mime exceeds {} bytes (got {})",
            MAX_MIME_BYTES,
            mime_type.len()
        ));
    }
    Ok(())
}

fn encode_header(header: &StoredHeader, inline: &[u8]) -> Result<Vec<u8>, String> {
    let header_json = serde_json::to_vec(header)
        .map_err(|e| format!("artifact: failed to encode header: {e}"))?;
    let mut value = Vec::with_capacity(4 + header_json.len() + inline.len());
    value.extend_from_slice(&(header_json.len() as u32).to_be_bytes());
    value.extend_from_slice(&header_json);
    value.extend_from_slice(inline);
    Ok(value)
}

fn decode_header(key: &str, value: &[u8]) -> Result<(ArtifactMeta, usize, StoredHeader), String> {
    if value.len() < 4 {
        return Err(format!("artifact: corrupt entry for '{}'", key));
    }
    let header_len = u32::from_be_bytes([value[0], value[1], value[2], value[3]]) as usize;
    let payload_start = 4 + header_len;
    if value.len() < payload_start {
        return Err(format!("artifact: corrupt entry for '{}'", key));
    }
    let header: StoredHeader = serde_json::from_slice(&value[4..payload_start])
        .map_err(|e| format!("artifact: corrupt header for '{}': {}", key, e))?;
    Ok((
        ArtifactMeta {
            key: key.to_string(),
            mime_type: header.mime_type.clone(),
            size_bytes: header
                .payload
                .as_ref()
                .map(|r| r.size_bytes)
                .unwrap_or((value.len() - payload_start) as u64),
            created_at: header.created_at.clone(),
            execution_id: header.execution_id.clone(),
        },
        payload_start,
        header,
    ))
}

// ── Upload grants ────────────────────────────────────────────────────────

/// Default lifetime of an upload URL.
pub const DEFAULT_UPLOAD_TTL_SECS: u64 = 600;

/// Longest lifetime an upload URL may be given.
pub const MAX_UPLOAD_TTL_SECS: u64 = 3600;

/// Minimum gap between sweeps for expired grants. Issuing a grant must not
/// scan the whole tree every time, or N outstanding URLs cost O(N²).
const UPLOAD_SWEEP_INTERVAL_SECS: i64 = 60;

/// Unix seconds of the last expired-grant sweep (process-wide).
static LAST_UPLOAD_SWEEP: AtomicI64 = AtomicI64::new(0);

/// Permission to upload one artifact, handed out as an unguessable token by
/// the `get_artifact_upload_url` tool and redeemed once over plain HTTP — so
/// a file's bytes travel out-of-band instead of through a tool call.
#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize)]
pub struct UploadGrant {
    /// Key the upload will be stored under.
    pub key: String,
    /// Mime type fixed when the URL was issued; `None` takes the upload
    /// request's `Content-Type`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    /// Unix seconds after which the grant is dead.
    pub expires_at: i64,
    /// Set while an upload is in flight, so a second request with the same
    /// token is turned away before its body is read.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reserved: bool,
}

/// Persistent store of outstanding upload grants, keyed by token.
#[derive(Clone)]
pub struct UploadGrants {
    tree: mcp_metadata_store::RuntimeTree,
}

impl UploadGrants {
    pub fn new(tree: impl Into<mcp_metadata_store::RuntimeTree>) -> Self {
        let tree = tree.into();
        Self { tree }
    }

    /// Issue a grant for `key`, returning its token. The key and mime type
    /// are validated now so a bad request fails before any bytes are sent.
    pub fn issue(
        &self,
        key: &str,
        mime_type: Option<&str>,
        ttl_secs: u64,
    ) -> Result<(String, UploadGrant), String> {
        validate_key(key)?;
        if let Some(mime_type) = mime_type {
            validate_mime(mime_type)?;
        }
        let now = chrono::Utc::now().timestamp();
        self.sweep_if_due(now);

        let grant = UploadGrant {
            key: key.to_string(),
            mime_type: mime_type.map(str::to_string),
            expires_at: now + ttl_secs.clamp(1, MAX_UPLOAD_TTL_SECS) as i64,
            reserved: false,
        };
        // 256 bits from the OS: the token is the only credential on the
        // upload route.
        let mut raw = [0u8; 32];
        rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut raw);
        let token: String = raw.iter().map(|b| format!("{:02x}", b)).collect();

        self.tree
            .insert(token.as_bytes(), encode_grant(&grant)?)
            .map_err(|e| format!("artifact upload: failed to store grant: {}", e))?;
        Ok((token, grant))
    }

    /// Claim a live grant for one in-flight upload. The claim is an atomic
    /// compare-and-swap, so of any number of concurrent requests with the
    /// same token exactly one gets a reservation; the rest see `None`, as do
    /// unknown, expired, and already-used tokens.
    ///
    /// The reservation hands the grant back when dropped, unless
    /// [`UploadReservation::complete`] consumed it — so an upload that is
    /// rejected or abandoned mid-body leaves the URL usable.
    pub fn reserve(&self, token: &str) -> Option<UploadReservation> {
        let current = self.tree.get(token.as_bytes()).ok()??;
        let grant: UploadGrant = serde_json::from_slice(&current).ok()?;
        if grant.reserved || grant.expires_at <= chrono::Utc::now().timestamp() {
            return None;
        }
        let claimed = encode_grant(&UploadGrant {
            reserved: true,
            ..grant.clone()
        })
        .ok()?;
        self.tree
            .compare_and_swap(token.as_bytes(), Some(current), Some(claimed))
            .ok()?
            .ok()?;
        Some(UploadReservation {
            grants: self.clone(),
            token: token.to_string(),
            grant,
            completed: false,
        })
    }

    /// Drop expired grants, at most once per `UPLOAD_SWEEP_INTERVAL_SECS`.
    fn sweep_if_due(&self, now: i64) {
        let last = LAST_UPLOAD_SWEEP.load(Ordering::Relaxed);
        if now - last < UPLOAD_SWEEP_INTERVAL_SECS
            || LAST_UPLOAD_SWEEP
                .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_err()
        {
            return;
        }
        self.purge_expired(now);
    }

    /// Drop grants that expired unused, so abandoned URLs don't accumulate.
    fn purge_expired(&self, now: i64) {
        for (token, value) in self.tree.iter().flatten() {
            let expired = serde_json::from_slice::<UploadGrant>(&value)
                .map(|grant| grant.expires_at <= now)
                .unwrap_or(true);
            if expired {
                let _ = self.tree.remove(token);
            }
        }
    }
}

fn encode_grant(grant: &UploadGrant) -> Result<Vec<u8>, String> {
    serde_json::to_vec(grant).map_err(|e| format!("artifact upload: failed to encode grant: {}", e))
}

/// One in-flight upload's exclusive hold on a grant. See
/// [`UploadGrants::reserve`].
pub struct UploadReservation {
    grants: UploadGrants,
    token: String,
    grant: UploadGrant,
    completed: bool,
}

impl UploadReservation {
    /// The grant being redeemed.
    pub fn grant(&self) -> &UploadGrant {
        &self.grant
    }

    /// Consume the grant for good: the upload was stored.
    pub fn complete(mut self) {
        let _ = self.grants.tree.remove(self.token.as_bytes());
        self.completed = true;
    }
}

impl Drop for UploadReservation {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        // Hand the grant back. (If it expired meanwhile it stays dead:
        // `reserve` checks the expiry.)
        if let Ok(value) = encode_grant(&self.grant) {
            let _ = self.grants.tree.insert(self.token.as_bytes(), value);
        }
    }
}

// ── Per-execution OpState entry ──────────────────────────────────────────

/// Stored in deno_core's `OpState`; connects the `artifact()` op to the store
/// and records what the current execution emitted (shared with the spawning
/// task, which files it on the execution record after the run).
#[derive(Clone)]
pub struct ArtifactState {
    pub store: ArtifactStore,
    pub execution_id: Option<String>,
    pub emitted: Arc<Mutex<Vec<ArtifactMeta>>>,
    pending_read: Option<Artifact>,
}

impl ArtifactState {
    pub fn new(store: ArtifactStore, execution_id: Option<String>) -> Self {
        Self {
            store,
            execution_id,
            emitted: Arc::new(Mutex::new(Vec::new())),
            pending_read: None,
        }
    }
}

#[derive(serde::Deserialize)]
struct ArtifactKey {
    key: String,
}

#[derive(serde::Deserialize)]
struct WriteInput {
    key: String,
    mime: String,
    data_length: usize,
}

impl WriteInput {
    fn approved(grant: Authorized<ops::ArtifactWrite>, data: &[u8]) -> Result<Self, JsErrorBox> {
        let input: Self = grant.into_input()?;
        if input.data_length != data.len() {
            return Err(JsErrorBox::generic("artifact: unexpected payload length"));
        }
        Ok(input)
    }
}

// Embedded callers share the grant types and metadata checks with JS.
// Open the store only after authorization.
pub(super) fn host_read(
    engine: &super::Engine,
    grant: Authorized<ops::ArtifactRead>,
) -> Result<Artifact, JsErrorBox> {
    let ArtifactKey { key } = grant.into_input()?;
    engine
        .artifact_store()
        .map_err(JsErrorBox::generic)?
        .get(&key)
        .map_err(JsErrorBox::generic)?
        .ok_or_else(|| JsErrorBox::generic(format!("artifact '{key}' not found")))
}

pub(super) fn host_write(
    engine: &super::Engine,
    grant: Authorized<ops::ArtifactWrite>,
    data: &[u8],
) -> Result<ArtifactMeta, JsErrorBox> {
    let input = WriteInput::approved(grant, data)?;
    engine
        .artifact_store()
        .map_err(JsErrorBox::generic)?
        .put(&input.key, &input.mime, data, None)
        .map_err(JsErrorBox::generic)
}

pub(super) fn host_list(
    engine: &super::Engine,
    _grant: Authorized<ops::ArtifactList>,
) -> Result<Vec<ArtifactMeta>, JsErrorBox> {
    engine
        .artifact_store()
        .map_err(JsErrorBox::generic)?
        .list()
        .map_err(JsErrorBox::generic)
}

// ── Op definition ────────────────────────────────────────────────────────

/// Sync op: validate and store one artifact. Called from JS via the
/// `artifact(key, mime, bytes)` global.
#[op2(fast)]
fn op_artifact_write(
    state: &mut OpState,
    #[string] key: &str,
    #[string] mime: &str,
    #[buffer(copy)] data: Vec<u8>,
) -> Result<(), JsErrorBox> {
    let input = serde_json::json!({"key": key, "mime": mime, "data_length": data.len()});
    Request::new(state, ops::ArtifactWrite, input)
        .run_sync(|grant| artifact_write(state, grant, &data))
}

fn artifact_write(
    state: &mut OpState,
    grant: Authorized<ops::ArtifactWrite>,
    data: &[u8],
) -> Result<(), JsErrorBox> {
    let input = WriteInput::approved(grant, data)?;
    let artifact_state = state.borrow::<ArtifactState>();
    let console = state.try_borrow::<super::console::ConsoleLogState>();
    let mut warnings = Vec::new();
    let result = artifact_state.store.put_with_evictions(
        &input.key,
        &input.mime,
        data,
        artifact_state.execution_id.as_deref(),
        |eviction| {
            if console.is_some() {
                warnings.push(eviction.execution_warning());
            } else {
                eviction.log();
            }
        },
    );
    // These events came from this write, not a drain of the engine-wide queue.
    // Emit after the store lock is released, even if a later removal failed.
    if let Some(console) = console {
        for warning in warnings {
            console.write_message(&warning, 2);
        }
    }
    let meta = result.map_err(JsErrorBox::generic)?;
    let mut emitted = artifact_state.emitted.lock().unwrap();
    emitted.retain(|m| m.key != meta.key);
    if emitted.len() == DEFAULT_ARTIFACT_MAX_ENTRIES {
        emitted.remove(0);
    }
    emitted.push(meta);
    Ok(())
}

/// Sync op: metadata for one artifact as a JSON string (`"null"` when the key
/// doesn't exist). Backs `artifact.get(key)`.
#[op2]
#[string]
fn op_artifact_meta(state: &mut OpState, #[string] key: &str) -> Result<String, JsErrorBox> {
    let input = serde_json::json!({"key": key});
    Request::new(state, ops::ArtifactMeta, input).run_sync(|grant| artifact_meta(state, grant))
}

fn artifact_meta(
    state: &mut OpState,
    grant: Authorized<ops::ArtifactMeta>,
) -> Result<String, JsErrorBox> {
    let ArtifactKey { key } = grant.into_input()?;
    let artifact_state = state.borrow_mut::<ArtifactState>();
    artifact_state.pending_read = artifact_state
        .store
        .get(&key)
        .map_err(JsErrorBox::generic)?;
    let meta = artifact_state
        .pending_read
        .as_ref()
        .map(|artifact| &artifact.meta);
    serde_json::to_string(&meta).map_err(|e| JsErrorBox::generic(e.to_string()))
}

/// Sync op: payload bytes for one artifact. Backs `artifact.get(key)`.
#[op2]
#[buffer]
fn op_artifact_read(state: &mut OpState, #[string] key: &str) -> Result<Vec<u8>, JsErrorBox> {
    let input = serde_json::json!({"key": key});
    Request::new(state, ops::ArtifactRead, input).run_sync(|grant| artifact_read(state, grant))
}

fn artifact_read(
    state: &mut OpState,
    grant: Authorized<ops::ArtifactRead>,
) -> Result<Vec<u8>, JsErrorBox> {
    let ArtifactKey { key } = grant.into_input()?;
    let artifact_state = state.borrow_mut::<ArtifactState>();
    // The metadata and payload ops belong to one JS read; another execution
    // may evict or replace the key in between. Preserve the same snapshot.
    artifact_state
        .pending_read
        .take()
        .filter(|artifact| artifact.meta.key == key)
        .map(|artifact| artifact.bytes)
        .ok_or_else(|| JsErrorBox::generic(format!("artifact '{key}' not found")))
}

/// Sync op: metadata for all stored artifacts as a JSON array string. Backs
/// `artifact.list()`.
#[op2]
#[string]
fn op_artifact_list(state: &mut OpState) -> Result<String, JsErrorBox> {
    let input = serde_json::json!({});
    Request::new(state, ops::ArtifactList, input).run_sync(|grant| artifact_list(state, grant))
}

fn artifact_list(
    state: &mut OpState,
    _grant: Authorized<ops::ArtifactList>,
) -> Result<String, JsErrorBox> {
    let artifact_state = state.borrow::<ArtifactState>();
    let metas = artifact_state.store.list().map_err(JsErrorBox::generic)?;
    serde_json::to_string(&metas).map_err(|e| JsErrorBox::generic(e.to_string()))
}

// ── Extension registration ───────────────────────────────────────────────

crate::engine::hooks::inventory::registered_extension!(
    artifacts_ext,
    ops = [
        op_artifact_write,
        op_artifact_meta,
        op_artifact_read,
        op_artifact_list
    ],
);

/// Create the artifacts extension for use in `RuntimeOptions::extensions`.
pub fn create_extension() -> deno_core::Extension {
    artifacts_ext::init()
}

// ── Inject the artifact JS global ────────────────────────────────────────

/// Install the `globalThis.artifact` wrapper. Must run after the runtime is
/// created (with the artifacts extension) but before user code runs.
pub fn inject_artifact(runtime: &mut JsRuntime) -> Result<(), String> {
    runtime
        .execute_script("<artifact-setup>", ARTIFACT_JS_WRAPPER.to_string())
        .map(|_| ())
        .map_err(|e| format!("Failed to install artifact wrapper: {}", e))
}

/// Overload for JsRuntimeForSnapshot (stateful mode).
pub fn inject_artifact_snapshot(
    runtime: &mut deno_core::JsRuntimeForSnapshot,
) -> Result<(), String> {
    runtime
        .execute_script("<artifact-setup>", ARTIFACT_JS_WRAPPER.to_string())
        .map(|_| ())
        .map_err(|e| format!("Failed to install artifact wrapper: {}", e))
}

/// `artifact(key, mime, bytes)` — store an artifact for the MCP client.
/// Accepts a Uint8Array/TypedArray/ArrayBuffer payload, or a string (which is
/// UTF-8 encoded). Same key overwrites.
///
/// `artifact.get(key)` — read an artifact back (e.g. a file uploaded through
/// a `get_artifact_upload_url` URL): `{ key, mime_type, size_bytes, created_at,
/// execution_id?, bytes: Uint8Array }`, or `null` when the key doesn't exist.
/// `artifact.list()` — metadata for every stored artifact.
const ARTIFACT_JS_WRAPPER: &str = r#"
(function() {
    globalThis.artifact = function artifact(key, mime, bytes) {
        if (typeof key !== 'string' || key.length === 0) {
            throw new TypeError('artifact: key must be a non-empty string');
        }
        if (typeof mime !== 'string' || mime.length === 0) {
            throw new TypeError('artifact: mime must be a non-empty string (e.g. "image/png")');
        }
        var u8;
        if (bytes instanceof Uint8Array) {
            u8 = bytes;
        } else if (bytes instanceof ArrayBuffer) {
            u8 = new Uint8Array(bytes);
        } else if (ArrayBuffer.isView(bytes)) {
            u8 = new Uint8Array(bytes.buffer, bytes.byteOffset, bytes.byteLength);
        } else if (typeof bytes === 'string') {
            u8 = new TextEncoder().encode(bytes);
        } else {
            throw new TypeError('artifact: bytes must be a Uint8Array, TypedArray, ArrayBuffer, or string');
        }
        Deno.core.ops.op_artifact_write(key, mime, u8);
    };
    globalThis.artifact.get = function get(key) {
        if (typeof key !== 'string' || key.length === 0) {
            throw new TypeError('artifact.get: key must be a non-empty string');
        }
        var meta = JSON.parse(Deno.core.ops.op_artifact_meta(key));
        if (meta === null) return null;
        meta.bytes = Deno.core.ops.op_artifact_read(key);
        return meta;
    };
    globalThis.artifact.list = function list() {
        return JSON.parse(Deno.core.ops.op_artifact_list());
    };
})();
"#;

// ── Tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lru_warning_uses_stderr_when_the_execution_separates_streams() {
        let db = sled::Config::new().temporary(true).open().unwrap();
        let stdout = db.open_tree("test-stdout").unwrap();
        let stderr = db.open_tree("test-stderr").unwrap();
        let console =
            super::super::console::ConsoleLogState::new_with_stderr(stdout.clone(), stderr.clone());
        let event = ArtifactEviction {
            key: "old\nkey".into(),
            size_bytes: 42,
            reason: "capacity".into(),
        };
        console.write_message(&event.execution_warning(), 2);
        console.flush().unwrap();
        assert!(stdout.is_empty());
        assert_eq!(
            stderr.get(0_u64.to_be_bytes()).unwrap().unwrap().as_ref(),
            b"artifact evicted: key=\"old\\nkey\" size_bytes=42 reason=capacity\n",
        );
    }

    #[test]
    fn worker_snapshot_preserves_recency_and_tracks_guest_reads() {
        let store = temp_store().with_lru(2, None).unwrap();
        for key in ["z", "a"] {
            store.put(key, "text/plain", b"x", None).unwrap();
        }
        assert_eq!(store.worker_seed_keys().unwrap(), ["z", "a"]);
        for key in store.worker_seed_keys().unwrap() {
            store.read_with_recency(&key, |_| false).unwrap();
        }
        store.mark_worker_seeded().unwrap();
        assert!(store.worker_accessed_keys().unwrap().is_empty());
        assert_eq!(store.worker_seed_keys().unwrap(), ["z", "a"]);
        store.get("z").unwrap();
        assert_eq!(store.worker_accessed_keys().unwrap(), ["z"]);
        store.put("b", "text/plain", b"y", None).unwrap();
        assert!(store.get("a").unwrap().is_none());
        assert_eq!(store.worker_seed_keys().unwrap(), ["z", "b"]);
    }

    #[test]
    fn lru_reads_refresh_recency_and_reports_a_bounded_event_stream() {
        let store = temp_store().with_lru(2, None).unwrap();
        for key in ["a", "b"] {
            store.put(key, "text/plain", b"x", None).unwrap();
        }
        let clone = store.clone();
        assert!(clone.get("a").unwrap().is_some());
        store.put("c", "text/plain", b"x", None).unwrap();
        assert!(store.get("b").unwrap().is_none());
        assert_eq!(
            store
                .list()
                .unwrap()
                .iter()
                .map(|m| m.key.as_str())
                .collect::<Vec<_>>(),
            ["a", "c"]
        );
        let mut events = clone.take_evictions().unwrap();
        assert_eq!(events.dropped_events, 0);
        assert_eq!(events.events.len(), 1);
        let eviction = events.events.pop().unwrap();
        assert_eq!(
            (
                eviction.key.as_str(),
                eviction.size_bytes,
                eviction.reason.as_str()
            ),
            ("b", 1, "capacity")
        );
        assert!(store.take_evictions().unwrap().events.is_empty());

        for i in 0..EVICTION_QUEUE_LIMIT + 4 {
            store
                .put(&format!("k{i}"), "text/plain", b"xy", None)
                .unwrap();
        }
        let events = store.take_evictions().unwrap();
        assert_eq!(events.events.len(), EVICTION_QUEUE_LIMIT);
        assert_eq!(events.dropped_events, 5);
    }

    #[test]
    fn lru_caps_zero_byte_artifact_count() {
        let store = temp_store().with_lru(u64::MAX, None).unwrap();
        for index in 0..=DEFAULT_ARTIFACT_MAX_ENTRIES {
            store
                .put(&format!("artifact-{index}"), "text/plain", b"", None)
                .unwrap();
        }

        assert_eq!(store.list().unwrap().len(), DEFAULT_ARTIFACT_MAX_ENTRIES);
        assert!(store.get("artifact-0").unwrap().is_none());
        assert!(
            store
                .get(&format!("artifact-{DEFAULT_ARTIFACT_MAX_ENTRIES}"))
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn lru_preserves_file_backed_recency_across_reopens_and_rejects_oversize() {
        use super::super::execution::ExecutionRegistry;
        let tmp = tempfile::tempdir().unwrap();
        let load = || {
            // RuntimeStore's metadata thread releases its last sled handle
            // asynchronously when the previous wrapper drops.
            let mut retries = 100;
            let registry = loop {
                match ExecutionRegistry::new(tmp.path().to_str().unwrap()) {
                    Ok(registry) => break registry,
                    Err(error) if retries > 0 && error.contains("could not acquire lock") => {
                        retries -= 1;
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(error) => panic!("{error}"),
                }
            };
            ArtifactStore::new(registry.artifacts_tree().unwrap())
                .with_lru(4, None)
                .unwrap()
        };
        {
            let store = load();
            store.put("a", "text/plain", b"aa", None).unwrap();
            store.put("b", "text/plain", b"bb", None).unwrap();
            store.get("a").unwrap().unwrap();
        }
        {
            let store = load();
            assert!(store.put("b", "text/plain", b"large", None).is_err());
            assert_eq!(store.list().unwrap().len(), 2);
            assert!(store.take_evictions().unwrap().events.is_empty());
            store.put("c", "text/plain", b"cc", None).unwrap();
            assert_eq!(store.take_evictions().unwrap().events[0].key, "b");
            assert_eq!(store.get("a").unwrap().unwrap().bytes, b"aa");
            store.put("c", "text/plain", b"c", None).unwrap();
            store.put("d", "text/plain", b"d", None).unwrap();
            assert_eq!(store.list().unwrap().len(), 3);
        }
    }

    #[cfg(unix)]
    #[test]
    fn lru_collects_payload_orphaned_by_overwrite() {
        use super::super::execution::ExecutionRegistry;
        use mcp_metadata_store::content::{ObjectKind, ObjectRef};
        let tmp = tempfile::tempdir().unwrap();
        let registry = ExecutionRegistry::new(tmp.path().to_str().unwrap()).unwrap();
        let store = ArtifactStore::new(registry.artifacts_tree().unwrap())
            .with_lru(1024, None)
            .unwrap();
        let old = ObjectRef::identify(ObjectKind::Artifact, b"old").key();
        let new = ObjectRef::identify(ObjectKind::Artifact, b"new").key();
        store.put("result", "text/plain", b"old", None).unwrap();
        store.put("result", "text/plain", b"new", None).unwrap();

        let blobs = tmp.path().join("runtime-blobs");
        assert!(!blobs.join(old).exists());
        assert!(blobs.join(new).exists());
        assert_eq!(store.get("result").unwrap().unwrap().bytes, b"new");
    }

    #[tokio::test]
    async fn lru_reclaims_only_unreferenced_private_memory_objects() {
        use super::super::heap_storage::{HeapStorage, MemoryHeapStorage};
        use mcp_metadata_store::content::{ObjectKind, ObjectRef};
        let db = sled::Config::new().temporary(true).open().unwrap();
        let memory = Arc::new(MemoryHeapStorage::new());
        let runtime =
            mcp_metadata_store::RuntimeStore::new(Arc::new(mcp_metadata_store::SledStore(db)))
                .unwrap()
                .with_blobs(memory.clone());
        let store = ArtifactStore::new(runtime.tree("artifacts"))
            .with_lru(2, Some(memory.clone()))
            .unwrap();
        let object = ObjectRef::identify(ObjectKind::Artifact, b"x").key();
        store.put("a", "text/plain", b"x", None).unwrap();
        store.put("b", "text/plain", b"x", None).unwrap();
        store.put("c", "text/plain", b"y", None).unwrap();
        assert!(store.get("a").unwrap().is_none());
        assert!(memory.contains(&object).await.unwrap());
        store.put("b", "text/plain", b"z", None).unwrap();
        assert!(!memory.contains(&object).await.unwrap());
        assert_eq!(memory.list().await.unwrap().len(), 2);
    }

    fn temp_store() -> ArtifactStore {
        let db = sled::Config::new().temporary(true).open().unwrap();
        ArtifactStore::new(db.open_tree("artifacts").unwrap())
    }

    #[test]
    fn put_get_roundtrip() {
        let store = temp_store();
        let meta = store
            .put(
                "chart",
                "image/png",
                &[0x89, 0x50, 0x4e, 0x47],
                Some("exec-1"),
            )
            .unwrap();
        assert_eq!(meta.key, "chart");
        assert_eq!(meta.mime_type, "image/png");
        assert_eq!(meta.size_bytes, 4);
        assert_eq!(meta.execution_id.as_deref(), Some("exec-1"));

        let artifact = store.get("chart").unwrap().unwrap();
        assert_eq!(artifact.bytes, vec![0x89, 0x50, 0x4e, 0x47]);
        assert_eq!(artifact.meta.mime_type, "image/png");
        assert!(matches!(
            artifact.content(),
            ArtifactContent::Image { ref mime_type, .. } if mime_type == "image/png"
        ));
    }

    #[test]
    fn same_key_overwrites() {
        let store = temp_store();
        store.put("k", "text/plain", b"one", None).unwrap();
        store.put("k", "text/plain", b"two", None).unwrap();
        let artifact = store.get("k").unwrap().unwrap();
        assert_eq!(artifact.bytes, b"two");
        assert_eq!(store.list().unwrap().len(), 1);
    }

    #[test]
    fn missing_key_is_none() {
        let store = temp_store();
        assert!(store.get("nope").unwrap().is_none());
    }

    #[test]
    fn validation_errors() {
        let store = temp_store();
        assert!(store.put("", "image/png", b"x", None).is_err());
        assert!(store.put("k", "png", b"x", None).is_err());
        assert!(
            store
                .put(&"k".repeat(MAX_KEY_BYTES + 1), "image/png", b"x", None)
                .is_err()
        );
        let big = vec![0u8; MAX_ARTIFACT_BYTES + 1];
        assert!(store.put("k", "image/png", &big, None).is_err());
        // The mime type is served back as an HTTP header — whitespace and
        // control bytes must be rejected (header-injection guard).
        assert!(store.put("k", "image/png\r\nx: y", b"x", None).is_err());
        assert!(store.put("k", "image/ png", b"x", None).is_err());
    }

    #[test]
    fn encoding_matches_content_without_rendering() {
        let store = temp_store();
        store.put("i", "image/png", &[0x89], None).unwrap();
        store.put("a", "audio/wav", &[0x00], None).unwrap();
        store.put("t", "application/json", b"{}", None).unwrap();
        store
            .put("b", "application/octet-stream", &[0xff, 0xfe], None)
            .unwrap();
        for key in ["i", "a", "t", "b"] {
            let artifact = store.get(key).unwrap().unwrap();
            assert_eq!(
                artifact.encoding(),
                artifact.content().encoding(),
                "key {}",
                key
            );
        }
    }

    #[test]
    fn text_and_binary_rendering() {
        let store = temp_store();
        store.put("t", "text/csv", b"a,b\n1,2\n", None).unwrap();
        store
            .put("b", "application/octet-stream", &[0xff, 0xfe, 0x00], None)
            .unwrap();

        let t = store.get("t").unwrap().unwrap();
        assert!(matches!(t.content(), ArtifactContent::Text(ref s) if s == "a,b\n1,2\n"));
        assert_eq!(t.encoding(), "utf-8");

        let b = store.get("b").unwrap().unwrap();
        assert!(matches!(b.content(), ArtifactContent::Base64(_)));
        assert_eq!(b.encoding(), "base64");
    }

    fn temp_grants() -> UploadGrants {
        let db = sled::Config::new().temporary(true).open().unwrap();
        UploadGrants::new(db.open_tree("artifact_uploads").unwrap())
    }

    #[test]
    fn upload_grant_is_single_use() {
        let grants = temp_grants();
        let (token, grant) = grants
            .issue("form.pdf", Some("application/pdf"), 60)
            .unwrap();
        assert_eq!(token.len(), 64);
        assert_eq!(grant.key, "form.pdf");

        let reservation = grants.reserve(&token).unwrap();
        assert_eq!(
            reservation.grant().mime_type.as_deref(),
            Some("application/pdf")
        );
        reservation.complete();
        assert!(grants.reserve(&token).is_none());
        assert!(grants.reserve("not-a-token").is_none());
    }

    #[test]
    fn upload_reservation_is_exclusive_and_released_on_drop() {
        let grants = temp_grants();
        let (token, grant) = grants.issue("k", None, 60).unwrap();

        // While one upload holds the grant, a second request is turned away.
        let first = grants.reserve(&token).unwrap();
        assert!(grants.reserve(&token).is_none());

        // An upload that ends without completing hands the grant back intact.
        drop(first);
        let again = grants.reserve(&token).unwrap();
        assert_eq!(again.grant(), &grant);
    }

    #[test]
    fn upload_reservation_has_one_winner_under_contention() {
        let grants = temp_grants();
        let (token, _) = grants.issue("k", None, 60).unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(16));
        let held: Vec<_> = (0..16)
            .map(|_| {
                let (grants, token, barrier) = (grants.clone(), token.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    grants.reserve(&token)
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        assert_eq!(held.iter().filter(|r| r.is_some()).count(), 1);
    }

    #[test]
    fn upload_grant_validates_and_expires() {
        let grants = temp_grants();
        assert!(grants.issue("", None, 60).is_err());
        assert!(grants.issue("k", Some("pdf"), 60).is_err());

        // A grant already past its expiry can't be reserved, and a sweep
        // removes it while leaving live grants alone.
        let stale = UploadGrant {
            key: "k".into(),
            mime_type: None,
            expires_at: 1,
            reserved: false,
        };
        grants
            .tree
            .insert("stale", serde_json::to_vec(&stale).unwrap())
            .unwrap();
        assert!(grants.reserve("stale").is_none());
        let (live, _) = grants.issue("k", None, 60).unwrap();
        grants.purge_expired(chrono::Utc::now().timestamp());
        assert!(grants.tree.get("stale").unwrap().is_none());
        assert!(grants.reserve(&live).is_some());

        // The lifetime is capped.
        let (_, grant) = grants.issue("k", None, u64::MAX).unwrap();
        assert!(grant.expires_at <= chrono::Utc::now().timestamp() + MAX_UPLOAD_TTL_SECS as i64);
    }

    #[test]
    fn upload_sweep_is_time_gated() {
        let grants = temp_grants();
        let stale = UploadGrant {
            key: "k".into(),
            mime_type: None,
            expires_at: 1,
            reserved: false,
        };
        let insert_stale = || {
            grants
                .tree
                .insert("stale", serde_json::to_vec(&stale).unwrap())
                .unwrap()
        };

        // Far enough past any real sweep that this one is due; an immediate
        // second call is inside the interval and must not scan again.
        let now = chrono::Utc::now().timestamp() + 10 * UPLOAD_SWEEP_INTERVAL_SECS;
        insert_stale();
        grants.sweep_if_due(now);
        assert!(grants.tree.get("stale").unwrap().is_none());
        insert_stale();
        grants.sweep_if_due(now + 1);
        assert!(grants.tree.get("stale").unwrap().is_some());
    }

    #[test]
    fn list_returns_sorted_metadata() {
        let store = temp_store();
        store.put("z", "text/plain", b"z", None).unwrap();
        store.put("a", "image/png", b"aa", None).unwrap();
        let metas = store.list().unwrap();
        assert_eq!(metas.len(), 2);
        assert_eq!(metas[0].key, "a");
        assert_eq!(metas[0].size_bytes, 2);
        assert_eq!(metas[1].key, "z");
    }
}
