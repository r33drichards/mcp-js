//! Content-addressed object store for the snapshottable filesystem.
//!
//! Three object kinds live in the blob backend (shared with the heap store):
//!   * **chunks** — the bytes of large files, keyed by their plaintext hash;
//!   * **tree nodes** — one directory level of a snapshot, keyed by the hash of
//!     its `bincode` encoding (see [`crate::engine::fs_tree`]);
//!   * a snapshot **root** is just the hash of its top-level tree node.
//!
//! All are immutable and idempotent: a content-addressed id always names the
//! same bytes, so they can be written from any node with no coordination.
//!
//! The flat [`Manifest`] type is retained as a convenience view (used by merge,
//! GC roots, and tests): [`FsStore::put_manifest`] builds a tree from it and
//! [`FsStore::get_manifest`] flattens a tree back. The mount itself never
//! materialises a whole `Manifest`; it walks the tree lazily so a multi-TB
//! snapshot costs O(touched paths), not O(total).

use crate::engine::fs_chunker::{MAX, SMALL_FILE_MAX, chunk_refs, decompress, maybe_compress};
use crate::engine::fs_tree::{TreeChild, TreeNode, components_of, path_of, tree_key};
use crate::engine::heap_storage::{
    HeapStorage, MAX_FS_CHUNK_BLOB_BYTES, MAX_FS_TREE_BLOB_BYTES, MemoryHeapStorage,
};
use bincode::Options;
use blake3::Hash;
use mcp_metadata_store::blob::BlobStaging;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Blob-name prefix keeps chunk blobs from colliding with heap blobs in the
/// shared backend and lets GC recognise what it is scanning.
const CHUNK_PREFIX: &str = "fschunk:";

// Snapshot readers return whole files, so stored metadata must not select an
// unbounded host allocation. The ceiling retains the documented multi-GB file
// use case while making every read and prefetch finite.
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024 * 1024;
const MAX_MATERIALIZED_FILE_BYTES: u64 = 256 * 1024 * 1024;
const FILE_READ_LIMIT: usize = 4;
const MAX_CHUNKS_PER_FILE: usize = 32 * 1024;
const MAX_TREE_CHILDREN: usize = 16 * 1024;
const MAX_NAME_BYTES: usize = 255;
const MAX_SYMLINK_BYTES: usize = 4096;
const MAX_SNAPSHOT_DEPTH: usize = 1024;
const MAX_SNAPSHOT_NODES: usize = 16 * 1024;
const MAX_SNAPSHOT_ENTRIES: usize = 100 * 1024;
const MAX_PREFETCH_CHUNKS: usize = 32 * 1024;
const MAX_PREFETCH_BYTES: u64 = MAX_FILE_BYTES;
const MAX_PREFETCH_TREE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_NODE_CACHE_BYTES: usize = 256 * 1024 * 1024;

pub fn chunk_key(hash: &[u8; 32]) -> String {
    format!("{CHUNK_PREFIX}{}", hex(hash))
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
pub enum Content {
    /// Tiny files: bytes live directly in the manifest entry.
    Inline(Vec<u8>),
    /// Ordered list of chunk hashes; each chunk is a blob in the store.
    Chunks(Vec<[u8; 32]>),
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
pub struct Entry {
    pub mode: u32,
    pub size: u64,
    pub content: Content,
    pub symlink: Option<PathBuf>,
}

/// PURE CONTENT — no parent/lineage field. Identical trees => identical id.
/// Lineage lives only in the pointer plane (labels + reflog). This flat form is
/// a view over the on-disk recursive tree (see module docs).
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug, Default)]
pub struct Manifest {
    pub entries: BTreeMap<PathBuf, Entry>,
}

fn validate_entry(entry: &Entry) -> anyhow::Result<()> {
    if entry.size > MAX_FILE_BYTES {
        anyhow::bail!("corrupt filesystem entry: file size exceeds limit");
    }
    if let Some(target) = &entry.symlink {
        if target.as_os_str().as_encoded_bytes().len() > MAX_SYMLINK_BYTES {
            anyhow::bail!("corrupt filesystem entry: symlink target exceeds limit");
        }
    }
    match &entry.content {
        Content::Inline(bytes) => {
            if bytes.len() > SMALL_FILE_MAX {
                anyhow::bail!("corrupt filesystem entry: inline content exceeds limit");
            }
            if entry.size != bytes.len() as u64 {
                anyhow::bail!("corrupt filesystem entry: inline size mismatch");
            }
        }
        Content::Chunks(hashes) => {
            if hashes.is_empty() {
                anyhow::bail!("corrupt filesystem entry: chunk list is empty");
            }
            if hashes.len() > MAX_CHUNKS_PER_FILE {
                anyhow::bail!("corrupt filesystem entry: chunk count exceeds limit");
            }
        }
    }
    Ok(())
}

fn validate_component(name: &str) -> anyhow::Result<()> {
    if name.is_empty() || name.len() > MAX_NAME_BYTES {
        anyhow::bail!("corrupt tree node: invalid child name length");
    }
    let mut components = Path::new(name).components();
    if !matches!(components.next(), Some(Component::Normal(component)) if component.to_str() == Some(name))
        || components.next().is_some()
    {
        anyhow::bail!("corrupt tree node: child name is not one path component");
    }
    Ok(())
}

fn validate_node(node: &TreeNode) -> anyhow::Result<usize> {
    if node.children.len() > MAX_TREE_CHILDREN {
        anyhow::bail!("corrupt tree node: child count exceeds limit");
    }
    // Account conservatively before serialization so producer-controlled maps,
    // inline bytes, and hash lists cannot create a second oversized allocation.
    let mut represented_bytes = node
        .children
        .len()
        .checked_mul(128)
        .ok_or_else(|| anyhow::anyhow!("tree node size overflow"))?;
    for (name, child) in &node.children {
        validate_component(name)?;
        represented_bytes = represented_bytes
            .checked_add(name.len())
            .ok_or_else(|| anyhow::anyhow!("tree node size overflow"))?;
        if child.is_empty() {
            anyhow::bail!("corrupt tree node: empty child");
        }
        if let Some(entry) = &child.file {
            validate_entry(entry)?;
            let content_bytes = match &entry.content {
                Content::Inline(bytes) => bytes.len(),
                Content::Chunks(hashes) => hashes
                    .len()
                    .checked_mul(std::mem::size_of::<[u8; 32]>())
                    .ok_or_else(|| anyhow::anyhow!("tree node size overflow"))?,
            };
            represented_bytes = represented_bytes
                .checked_add(content_bytes)
                .ok_or_else(|| anyhow::anyhow!("tree node size overflow"))?;
            if let Some(target) = &entry.symlink {
                represented_bytes = represented_bytes
                    .checked_add(target.as_os_str().as_encoded_bytes().len())
                    .ok_or_else(|| anyhow::anyhow!("tree node size overflow"))?;
            }
        }
        if represented_bytes > MAX_FS_TREE_BLOB_BYTES {
            anyhow::bail!("tree node contents exceed size limit");
        }
    }
    Ok(represented_bytes)
}

/// Bounded FIFO cache of decoded tree nodes, shared across clones of an
/// `FsStore`. Bounds the resident node set so walking (or building over) a huge
/// tree never pins the whole thing in memory.
struct NodeCache {
    map: HashMap<[u8; 32], (Arc<TreeNode>, usize)>,
    order: VecDeque<[u8; 32]>,
    cap: usize,
    bytes: usize,
    max_bytes: usize,
}

impl NodeCache {
    fn new(cap: usize, max_bytes: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            cap,
            bytes: 0,
            max_bytes,
        }
    }

    fn get(&self, id: &[u8; 32]) -> Option<(Arc<TreeNode>, usize)> {
        self.map.get(id).cloned()
    }

    fn put(&mut self, id: [u8; 32], node: Arc<TreeNode>, resident_len: usize) {
        if self.map.insert(id, (node, resident_len)).is_none() {
            self.bytes = self.bytes.saturating_add(resident_len);
            self.order.push_back(id);
            while self.order.len() > self.cap || self.bytes > self.max_bytes {
                if let Some(old) = self.order.pop_front() {
                    if old != id {
                        if let Some((_, old_len)) = self.map.remove(&old) {
                            self.bytes = self.bytes.saturating_sub(old_len);
                        }
                    }
                }
            }
        }
    }
}

const PREFETCH_IO_LIMIT: usize = 32;

#[derive(Clone)]
pub struct FsStore {
    pub(crate) policy: crate::owner_storage::StorePolicy,
    blobs: Arc<dyn HeapStorage>,
    nodes: Arc<Mutex<NodeCache>>,
    // Cloned mounts share the collector barrier and configured detached roots.
    pub(crate) gc_roots: Arc<tokio::sync::RwLock<HashSet<[u8; 32]>>>,
    prefetch_io: Arc<tokio::sync::Semaphore>,
    lookahead_io: Arc<tokio::sync::Semaphore>,
    file_read_io: Arc<tokio::sync::Semaphore>,
}

impl FsStore {
    pub fn with_service_io(mut self, service: crate::service_io::ServiceIo) -> Self {
        self.policy = crate::owner_storage::StorePolicy::runtime(service);
        self
    }

    /// Reuse the same blob backend the heap store already uses.
    pub fn new(blobs: Arc<dyn HeapStorage>) -> Self {
        Self {
            blobs,
            policy: Default::default(),
            nodes: Arc::new(Mutex::new(NodeCache::new(8192, MAX_NODE_CACHE_BYTES))),
            gc_roots: Default::default(),
            // Shared across mounts. At most 32 maximum-size chunk payloads
            // (128 MiB before backend copies) can be fetched at once.
            prefetch_io: Arc::new(tokio::sync::Semaphore::new(PREFETCH_IO_LIMIT)),
            // Leave capacity for required reads while siblings are pending.
            lookahead_io: Arc::new(tokio::sync::Semaphore::new(PREFETCH_IO_LIMIT / 2)),
            // Whole-file reads return a Vec. Bound their combined host-memory
            // exposure independently of chunk prefetch concurrency.
            file_read_io: Arc::new(tokio::sync::Semaphore::new(FILE_READ_LIMIT)),
        }
    }

    /// In-memory backend. Available in normal builds (not just `cfg(test)`) so
    /// integration-test crates, which compile the lib without `--cfg test`, can
    /// construct one.
    pub fn in_memory() -> Self {
        Self::new(Arc::new(MemoryHeapStorage::new()))
    }

    /// Persist file bytes (chunking large files) and return its manifest Entry.
    /// Goes through the same incremental chunker as the streaming paths, so all
    /// write paths produce identical chunk boundaries (consistent dedup).
    pub async fn put_file(&self, data: &[u8]) -> anyhow::Result<Entry> {
        let mut w = FileWriter::new(self.clone());
        w.feed(data).await?;
        w.finish().await
    }

    /// Persist a file from a streaming reader, chunking in bounded memory: the
    /// reader is consumed one block at a time and never fully buffered, so a
    /// multi-GB file is ingested without holding it all at once.
    pub async fn put_file_stream<R: Read>(&self, mut reader: R) -> anyhow::Result<Entry> {
        let mut w = FileWriter::new(self.clone());
        let mut block = vec![0u8; 1024 * 1024];
        loop {
            let n = reader.read(&mut block)?;
            if n == 0 {
                break;
            }
            w.feed(&block[..n]).await?;
        }
        w.finish().await
    }

    pub async fn read_file(&self, entry: &Entry) -> anyhow::Result<Vec<u8>> {
        let _permit = self
            .file_read_io
            .acquire()
            .await
            .expect("file read budget stays open");
        validate_entry(entry)?;
        if entry.size > MAX_MATERIALIZED_FILE_BYTES {
            anyhow::bail!("filesystem file exceeds materialized read limit");
        }
        match &entry.content {
            Content::Inline(b) => Ok(b.clone()),
            Content::Chunks(hashes) => {
                let expected = usize::try_from(entry.size).map_err(|_| {
                    anyhow::anyhow!("corrupt filesystem entry: file size is unsupported")
                })?;
                let mut out = Vec::new();
                for h in hashes {
                    let chunk = self.load_chunk(h).await?;
                    let next = out.len().checked_add(chunk.len()).ok_or_else(|| {
                        anyhow::anyhow!("corrupt filesystem entry: file size overflow")
                    })?;
                    if next > expected {
                        anyhow::bail!("corrupt filesystem entry: chunk data exceeds declared size");
                    }
                    out.try_reserve(chunk.len())
                        .map_err(|_| anyhow::anyhow!("filesystem file allocation failed"))?;
                    out.extend_from_slice(&chunk);
                }
                if out.len() != expected {
                    anyhow::bail!("corrupt filesystem entry: chunk data size mismatch");
                }
                Ok(out)
            }
        }
    }

    async fn load_chunk(&self, hash: &[u8; 32]) -> anyhow::Result<Vec<u8>> {
        let key = chunk_key(hash);
        let stored = self
            .blobs
            .get_bounded(&key, MAX_FS_CHUNK_BLOB_BYTES)
            .await
            .map_err(|e| anyhow::anyhow!("get chunk: {e}"))?;
        let bytes = decompress(&stored)?;
        if bytes.is_empty() {
            anyhow::bail!("corrupt chunk blob: empty chunk");
        }
        if blake3::hash(&bytes).as_bytes() != hash {
            anyhow::bail!("corrupt chunk blob: content id mismatch");
        }
        Ok(bytes)
    }

    /// Warm the node-local blob cache with every tree node and file chunk
    /// reachable from `root`. Intended to run on the runtime that owns the blob
    /// backend's remote I/O (the server's main runtime), BEFORE the isolate
    /// executes: deno_core ops run on the isolate's own current-thread runtime
    /// and cannot await remote I/O from another runtime, so a lazy in-op fetch
    /// from S3 would deadlock. Pre-staging every reachable blob locally makes
    /// the in-op reads pure local-cache hits. Every cold fetch uses the bounded
    /// object-read contract before it is admitted to that cache.
    pub async fn prefetch(&self, root: [u8; 32]) -> anyhow::Result<()> {
        use futures::stream::{FuturesUnordered, StreamExt};

        const LOOKAHEAD: usize = 128;
        let mut stack = vec![(root, 0usize)];
        let mut ready = HashMap::new();
        let mut scheduled = HashSet::new();
        let mut visited = HashSet::new();
        let mut chunk_sizes = HashMap::new();
        let mut entry_count = 0usize;
        let mut declared_file_bytes = 0u64;
        let mut prefetched_bytes = 0u64;
        let mut prefetched_tree_bytes = 0u64;
        let mut pending = FuturesUnordered::new();
        let mut pins = self.blobs.prefetch_staging();

        while let Some((id, depth)) = stack.pop() {
            if depth > MAX_SNAPSHOT_DEPTH {
                anyhow::bail!("filesystem snapshot exceeds depth limit");
            }
            if !visited.insert(id) {
                continue;
            }
            if visited.len() > MAX_SNAPSHOT_NODES {
                anyhow::bail!("filesystem snapshot exceeds node limit");
            }

            // Queue the current directory first. Speculative reads keep
            // running during chunk staging, independently of traversal.
            for key in std::iter::once(id)
                .chain(stack.iter().rev().take(LOOKAHEAD - 1).map(|(key, _)| *key))
            {
                let speculative = key != id;
                if speculative && scheduled.len() + ready.len() >= LOOKAHEAD {
                    break;
                }
                if (speculative && visited.contains(&key))
                    || ready.contains_key(&key)
                    || !scheduled.insert(key)
                {
                    continue;
                }
                pending.push(async move {
                    let _lookahead = if speculative {
                        Some(
                            self.lookahead_io
                                .acquire()
                                .await
                                .expect("lookahead budget stays open"),
                        )
                    } else {
                        None
                    };
                    self.prefetch_node(&key).await.map(|node| (key, node))
                });
            }

            let (node, resident_len) = loop {
                if let Some(node) = ready.remove(&id) {
                    break node;
                }
                let (key, node) = pending.next().await.expect("current directory is queued")?;
                scheduled.remove(&key);
                ready.insert(key, node);
            };

            prefetched_tree_bytes = prefetched_tree_bytes
                .checked_add(resident_len as u64)
                .ok_or_else(|| anyhow::anyhow!("filesystem snapshot tree size overflow"))?;
            if prefetched_tree_bytes > MAX_PREFETCH_TREE_BYTES {
                anyhow::bail!("filesystem snapshot exceeds tree byte limit");
            }
            for child in node.children.values() {
                if let Some(entry) = &child.file {
                    entry_count = entry_count.checked_add(1).ok_or_else(|| {
                        anyhow::anyhow!("filesystem snapshot entry count overflow")
                    })?;
                    if entry_count > MAX_SNAPSHOT_ENTRIES {
                        anyhow::bail!("filesystem snapshot exceeds entry limit");
                    }
                    declared_file_bytes = declared_file_bytes
                        .checked_add(entry.size)
                        .ok_or_else(|| anyhow::anyhow!("filesystem snapshot file size overflow"))?;
                    if declared_file_bytes > MAX_PREFETCH_BYTES {
                        anyhow::bail!("filesystem snapshot exceeds file byte limit");
                    }
                }
            }

            let chunks =
                self.prefetch_chunks(&node, &mut pins, &mut chunk_sizes, &mut prefetched_bytes);
            tokio::pin!(chunks);
            loop {
                tokio::select! {
                    result = &mut chunks => {
                        result?;
                        break;
                    }
                    result = pending.next(), if !pending.is_empty() => {
                        let (key, node) = result.expect("lookahead request is queued")?;
                        scheduled.remove(&key);
                        ready.insert(key, node);
                    }
                }
            }
            let child_depth = depth
                .checked_add(1)
                .ok_or_else(|| anyhow::anyhow!("filesystem snapshot depth overflow"))?;
            stack.extend(
                node.children
                    .values()
                    .filter_map(|child| child.dir.map(|dir| (dir, child_depth))),
            );
        }
        Ok(())
    }

    async fn prefetch_chunks(
        &self,
        node: &TreeNode,
        pins: &mut Option<Box<dyn BlobStaging + '_>>,
        chunk_sizes: &mut HashMap<[u8; 32], usize>,
        prefetched_bytes: &mut u64,
    ) -> anyhow::Result<()> {
        const PARALLEL_CHUNKS: usize = 96;
        for child in node.children.values() {
            if let Some(entry) = &child.file {
                if let Content::Chunks(hashes) = &entry.content {
                    let mut active = Vec::new();
                    for hash in hashes {
                        if chunk_sizes.contains_key(hash) || active.contains(hash) {
                            continue;
                        }
                        if chunk_sizes.len() + active.len() >= MAX_PREFETCH_CHUNKS {
                            anyhow::bail!("filesystem snapshot exceeds chunk limit");
                        }
                        if active.len() == PARALLEL_CHUNKS {
                            self.warm_batch(&active, pins, chunk_sizes, prefetched_bytes)
                                .await?;
                            active.clear();
                        }
                        active.push(*hash);
                    }
                    if !active.is_empty() {
                        self.warm_batch(&active, pins, chunk_sizes, prefetched_bytes)
                            .await?;
                    }
                    let actual = hashes.iter().try_fold(0u64, |total, hash| {
                        total
                                .checked_add(
                                    *chunk_sizes.get(hash).expect("chunk was validated") as u64
                                )
                                .ok_or_else(|| anyhow::anyhow!("filesystem file size overflow"))
                    })?;
                    if actual != entry.size {
                        anyhow::bail!("corrupt filesystem entry: chunk data size mismatch");
                    }
                }
            }
        }
        Ok(())
    }

    async fn prefetch_node(&self, id: &[u8; 32]) -> anyhow::Result<(Arc<TreeNode>, usize)> {
        let _permit = self
            .prefetch_io
            .acquire()
            .await
            .expect("prefetch budget stays open");
        self.get_node_with_size(id).await
    }

    async fn warm_batch(
        &self,
        hashes: &[[u8; 32]],
        pins: &mut Option<Box<dyn BlobStaging + '_>>,
        chunk_sizes: &mut HashMap<[u8; 32], usize>,
        prefetched_bytes: &mut u64,
    ) -> anyhow::Result<()> {
        use futures::stream::{FuturesUnordered, TryStreamExt};

        let keys: Vec<_> = hashes.iter().map(|hash| chunk_key(hash)).collect();
        if let Some(pins) = pins.as_deref_mut() {
            pins.reserve(&keys);
        }
        let mut pending: FuturesUnordered<_> = hashes
            .iter()
            .map(|hash| async move {
                let _permit = self
                    .prefetch_io
                    .acquire()
                    .await
                    .expect("prefetch budget stays open");
                self.load_chunk(hash).await.map(|bytes| (*hash, bytes.len()))
            })
            .collect();
        while let Some((hash, size)) = pending.try_next().await? {
            *prefetched_bytes = prefetched_bytes
                .checked_add(size as u64)
                .ok_or_else(|| anyhow::anyhow!("filesystem snapshot chunk size overflow"))?;
            if *prefetched_bytes > MAX_PREFETCH_BYTES {
                anyhow::bail!("filesystem snapshot exceeds prefetched byte limit");
            }
            chunk_sizes.insert(hash, size);
        }
        Ok(())
    }

    // ── Tree nodes ─────────────────────────────────────────────────────────

    /// Fetch and decode a tree node, consulting the shared node cache first.
    pub async fn get_node(&self, id: &[u8; 32]) -> anyhow::Result<Arc<TreeNode>> {
        self.get_node_with_size(id).await.map(|(node, _)| node)
    }

    async fn get_node_with_size(&self, id: &[u8; 32]) -> anyhow::Result<(Arc<TreeNode>, usize)> {
        if let Some(n) = self.nodes.lock().unwrap().get(id) {
            return Ok(n);
        }
        let bytes = self
            .blobs
            .get_bounded(&tree_key(id), MAX_FS_TREE_BLOB_BYTES)
            .await
            .map_err(|e| anyhow::anyhow!("get tree node: {e}"))?;
        if blake3::hash(&bytes).as_bytes() != id {
            anyhow::bail!("corrupt tree node: content id mismatch");
        }
        let node: TreeNode = bincode::DefaultOptions::new()
            .with_fixint_encoding()
            .with_limit(MAX_FS_TREE_BLOB_BYTES as u64)
            .reject_trailing_bytes()
            .deserialize(&bytes)?;
        let represented_len = validate_node(&node)?;
        let arc = Arc::new(node);
        let resident_len = bytes.len().max(represented_len);
        self.nodes
            .lock()
            .unwrap()
            .put(*id, arc.clone(), resident_len);
        Ok((arc, resident_len))
    }

    /// Encode and persist a tree node (idempotent); returns its content id.
    pub async fn put_node(&self, node: &TreeNode) -> anyhow::Result<[u8; 32]> {
        let represented_len = validate_node(node)?;
        let bytes = bincode::serialize(node)?;
        if bytes.len() > MAX_FS_TREE_BLOB_BYTES {
            anyhow::bail!("tree node encoding exceeds size limit");
        }
        let id = *blake3::hash(&bytes).as_bytes();
        self.blobs
            .put_immutable(&tree_key(&id), &bytes)
            .await
            .map_err(|e| anyhow::anyhow!("put tree node: {e}"))?;
        self.nodes.lock().unwrap().put(
            id,
            Arc::new(node.clone()),
            bytes.len().max(represented_len),
        );
        Ok(id)
    }

    /// Resolve the child at `comps` under `root`, walking only the nodes on the
    /// path (lazy). The empty path resolves to the root itself (a directory).
    pub async fn resolve(
        &self,
        root: Option<[u8; 32]>,
        comps: &[String],
    ) -> anyhow::Result<Option<TreeChild>> {
        let Some(root) = root else { return Ok(None) };
        if comps.len() > MAX_SNAPSHOT_DEPTH {
            anyhow::bail!("filesystem path exceeds snapshot depth limit");
        }
        if comps.is_empty() {
            return Ok(Some(TreeChild {
                file: None,
                dir: Some(root),
            }));
        }
        let mut node = self.get_node(&root).await?;
        for (i, name) in comps.iter().enumerate() {
            let Some(child) = node.children.get(name) else {
                return Ok(None);
            };
            if i + 1 == comps.len() {
                return Ok(Some(child.clone()));
            }
            let Some(dir) = child.dir else { return Ok(None) };
            node = self.get_node(&dir).await?;
        }
        Ok(None)
    }

    /// The file `Entry` at `comps`, if any.
    pub async fn resolve_file(
        &self,
        root: Option<[u8; 32]>,
        comps: &[String],
    ) -> anyhow::Result<Option<Entry>> {
        Ok(self.resolve(root, comps).await?.and_then(|c| c.file))
    }

    /// The directory node at `comps` (the root node for the empty path), or
    /// `None` if `comps` does not name a directory.
    pub async fn dir_node_at(
        &self,
        root: Option<[u8; 32]>,
        comps: &[String],
    ) -> anyhow::Result<Option<Arc<TreeNode>>> {
        let Some(root) = root else { return Ok(None) };
        if comps.is_empty() {
            return Ok(Some(self.get_node(&root).await?));
        }
        match self.resolve(Some(root), comps).await? {
            Some(TreeChild { dir: Some(d), .. }) => Ok(Some(self.get_node(&d).await?)),
            _ => Ok(None),
        }
    }

    /// Every file path (as component lists) under the subtree at `comps`. Bounded
    /// to that subtree, so it is O(subtree) — used by `remove`/`rename` of a
    /// directory, which inherently touch the whole subtree.
    pub async fn list_subtree(
        &self,
        root: Option<[u8; 32]>,
        comps: &[String],
    ) -> anyhow::Result<Vec<Vec<String>>> {
        if comps.len() > MAX_SNAPSHOT_DEPTH {
            anyhow::bail!("filesystem path exceeds snapshot depth limit");
        }
        let Some(start) = self.dir_node_at(root, comps).await? else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        let mut nodes = 0usize;
        let mut tree_bytes = 0u64;
        let start_len = validate_node(&start)?;
        let mut stack: Vec<(Vec<String>, Arc<TreeNode>, usize, usize)> =
            vec![(comps.to_vec(), start, comps.len(), start_len)];
        while let Some((prefix, node, depth, resident_len)) = stack.pop() {
            nodes += 1;
            if nodes > MAX_SNAPSHOT_NODES {
                anyhow::bail!("filesystem snapshot exceeds node limit");
            }
            tree_bytes = tree_bytes
                .checked_add(resident_len as u64)
                .ok_or_else(|| anyhow::anyhow!("filesystem snapshot tree size overflow"))?;
            if tree_bytes > MAX_PREFETCH_TREE_BYTES {
                anyhow::bail!("filesystem snapshot exceeds tree byte limit");
            }
            for (name, child) in &node.children {
                let mut p = prefix.clone();
                p.push(name.clone());
                if child.file.is_some() {
                    if out.len() >= MAX_SNAPSHOT_ENTRIES {
                        anyhow::bail!("filesystem snapshot exceeds entry limit");
                    }
                    out.push(p.clone());
                }
                if let Some(d) = child.dir {
                    let child_depth = depth
                        .checked_add(1)
                        .ok_or_else(|| anyhow::anyhow!("filesystem snapshot depth overflow"))?;
                    if child_depth > MAX_SNAPSHOT_DEPTH {
                        anyhow::bail!("filesystem snapshot exceeds depth limit");
                    }
                    let (node, resident_len) = self.get_node_with_size(&d).await?;
                    stack.push((p, node, child_depth, resident_len));
                }
            }
        }
        Ok(out)
    }

    /// Build a new tree from `base_id` with `changes` applied — each `(comps,
    /// Some(entry))` sets a file, each `(comps, None)` clears the file at that
    /// path. Only the nodes on the path-to-root spine of a change are rewritten;
    /// untouched subtrees keep their existing hash (structural sharing). Returns
    /// `None` when the resulting subtree is empty.
    async fn build_node(
        &self,
        base_id: Option<[u8; 32]>,
        changes: Vec<(Vec<String>, Option<Entry>)>,
    ) -> anyhow::Result<Option<[u8; 32]>> {
        let mut node: TreeNode = match base_id {
            Some(id) => (*self.get_node(&id).await?).clone(),
            None => TreeNode::default(),
        };

        // Partition into direct (file at this level) and nested (recurse).
        let mut direct: Vec<(String, Option<Entry>)> = Vec::new();
        let mut nested: BTreeMap<String, Vec<(Vec<String>, Option<Entry>)>> = BTreeMap::new();
        for (mut comps, val) in changes {
            if comps.is_empty() {
                continue;
            }
            if comps.len() == 1 {
                direct.push((comps.pop().unwrap(), val));
            } else {
                let first = comps.remove(0);
                nested.entry(first).or_default().push((comps, val));
            }
        }

        for (name, val) in direct {
            let child = node.children.entry(name.clone()).or_default();
            child.file = val;
            if child.is_empty() {
                node.children.remove(&name);
            }
        }

        for (name, sub) in nested {
            let base_child = node.children.get(&name).and_then(|c| c.dir);
            let new_dir = Box::pin(self.build_node(base_child, sub)).await?;
            let child = node.children.entry(name.clone()).or_default();
            child.dir = new_dir;
            if child.is_empty() {
                node.children.remove(&name);
            }
        }

        if node.children.is_empty() {
            return Ok(None);
        }
        Ok(Some(self.put_node(&node).await?))
    }

    /// Build a snapshot root from `base_id` + `changes`. Always returns a hash
    /// (an empty snapshot becomes the canonical empty-node hash).
    pub async fn build_root(
        &self,
        base_id: Option<[u8; 32]>,
        changes: Vec<(Vec<String>, Option<Entry>)>,
    ) -> anyhow::Result<[u8; 32]> {
        if changes.len() > MAX_SNAPSHOT_ENTRIES {
            anyhow::bail!("filesystem snapshot exceeds entry limit");
        }
        for (comps, entry) in &changes {
            if comps.len() > MAX_SNAPSHOT_DEPTH {
                anyhow::bail!("filesystem path exceeds snapshot depth limit");
            }
            for component in comps {
                validate_component(component)?;
            }
            if let Some(entry) = entry {
                validate_entry(entry)?;
            }
        }
        match self.build_node(base_id, changes).await? {
            Some(h) => Ok(h),
            None => self.put_node(&TreeNode::default()).await,
        }
    }

    // ── Flat-manifest view (compat: merge / GC roots / tests) ────────────────

    /// Build a tree from a flat manifest and return its root id.
    pub async fn put_manifest(&self, m: &Manifest) -> anyhow::Result<Hash> {
        let changes: Vec<(Vec<String>, Option<Entry>)> = m
            .entries
            .iter()
            .map(|(p, e)| (components_of(p), Some(e.clone())))
            .collect();
        let root = self.build_root(None, changes).await?;
        Ok(Hash::from_bytes(root))
    }

    /// Flatten the tree rooted at `id` into a manifest. Errors if the root node
    /// is absent (a never-materialised id), matching the old behaviour.
    pub async fn get_manifest(&self, id: &Hash) -> anyhow::Result<Manifest> {
        let root = *id.as_bytes();
        let (node, resident_len) = self.get_node_with_size(&root).await?;
        let mut entries = BTreeMap::new();
        let mut nodes = 0usize;
        let mut tree_bytes = 0u64;
        let mut stack: Vec<(Vec<String>, Arc<TreeNode>, usize, usize)> =
            vec![(Vec::new(), node, 0, resident_len)];
        while let Some((prefix, node, depth, resident_len)) = stack.pop() {
            nodes += 1;
            if nodes > MAX_SNAPSHOT_NODES {
                anyhow::bail!("filesystem snapshot exceeds node limit");
            }
            tree_bytes = tree_bytes
                .checked_add(resident_len as u64)
                .ok_or_else(|| anyhow::anyhow!("filesystem snapshot tree size overflow"))?;
            if tree_bytes > MAX_PREFETCH_TREE_BYTES {
                anyhow::bail!("filesystem snapshot exceeds tree byte limit");
            }
            for (name, child) in &node.children {
                let mut p = prefix.clone();
                p.push(name.clone());
                if let Some(e) = &child.file {
                    if entries.len() >= MAX_SNAPSHOT_ENTRIES {
                        anyhow::bail!("filesystem snapshot exceeds entry limit");
                    }
                    entries.insert(path_of(&p), e.clone());
                }
                if let Some(d) = child.dir {
                    let child_depth = depth
                        .checked_add(1)
                        .ok_or_else(|| anyhow::anyhow!("filesystem snapshot depth overflow"))?;
                    if child_depth > MAX_SNAPSHOT_DEPTH {
                        anyhow::bail!("filesystem snapshot exceeds depth limit");
                    }
                    let (node, resident_len) = self.get_node_with_size(&d).await?;
                    stack.push((p, node, child_depth, resident_len));
                }
            }
        }
        Ok(Manifest { entries })
    }

    /// Access to the underlying blob backend (used by GC).
    pub fn blobs(&self) -> &Arc<dyn HeapStorage> {
        &self.blobs
    }
}

/// Once the buffered tail exceeds this, [`FileWriter`] flushes the complete
/// content-defined chunks it has accumulated, keeping only a bounded carry. So
/// the writer's resident memory is ~`FLUSH_THRESHOLD` plus the largest single
/// `feed`, never the whole file.
const FLUSH_THRESHOLD: usize = 2 * MAX as usize;

/// Incremental, push-based file writer: bytes are `feed`-ed in arbitrary pieces
/// and chunked on the fly, so a multi-GB file is stored without ever buffering
/// the whole thing. The chunk boundaries match the one-shot chunker (each
/// emitted chunk ends at a real content-defined cut), so dedup is preserved.
pub struct FileWriter {
    store: FsStore,
    buf: Vec<u8>,        // bytes not yet emitted as a chunk (bounded carry)
    hashes: Vec<[u8; 32]>,
    total: u64,
    chunked: bool, // crossed past the inline threshold
}

impl FileWriter {
    pub fn new(store: FsStore) -> Self {
        Self {
            store,
            buf: Vec::new(),
            hashes: Vec::new(),
            total: 0,
            chunked: false,
        }
    }

    async fn put_chunk(&mut self, hash: &[u8; 32], bytes: &[u8]) -> anyhow::Result<()> {
        let stored = maybe_compress(bytes);
        self.store
            .blobs
            .put_immutable(&chunk_key(hash), &stored)
            .await
            .map_err(|e| anyhow::anyhow!("put chunk: {e}"))?;
        self.hashes.push(*hash);
        Ok(())
    }

    /// Append `data`; once enough is buffered, flush the complete chunks and keep
    /// a bounded carry.
    pub async fn feed(&mut self, data: &[u8]) -> anyhow::Result<()> {
        self.total = self
            .total
            .checked_add(data.len() as u64)
            .ok_or_else(|| anyhow::anyhow!("filesystem file size overflow"))?;
        if self.total > MAX_FILE_BYTES {
            anyhow::bail!("filesystem file exceeds size limit");
        }
        self.buf.extend_from_slice(data);
        if self.buf.len() > FLUSH_THRESHOLD {
            self.chunked = true;
            // Emit every complete chunk except the last (which may be a premature
            // end-of-buffer cut); carry the last for the next feed.
            let refs = chunk_refs(&self.buf);
            if refs.len() > 1 {
                let keep_from = refs.last().unwrap().offset;
                let emit: Vec<([u8; 32], usize, usize)> = refs[..refs.len() - 1]
                    .iter()
                    .map(|c| (*c.hash.as_bytes(), c.offset, c.length))
                    .collect();
                for (h, off, len) in emit {
                    let bytes = self.buf[off..off + len].to_vec();
                    self.put_chunk(&h, &bytes).await?;
                }
                self.buf.drain(..keep_from);
            }
        }
        Ok(())
    }

    /// Finish the file: inline if it never grew past the threshold, else flush
    /// the remaining bytes as chunks. Returns the content-addressed entry.
    pub async fn finish(mut self) -> anyhow::Result<Entry> {
        if !self.chunked && self.buf.len() <= SMALL_FILE_MAX {
            return Ok(Entry {
                mode: 0o644,
                size: self.total,
                content: Content::Inline(std::mem::take(&mut self.buf)),
                symlink: None,
            });
        }
        // Flush whatever remains. `chunk_refs` returns empty for a sub-threshold
        // carry, which must still be stored as a (single) chunk.
        let refs = chunk_refs(&self.buf);
        if refs.is_empty() {
            if !self.buf.is_empty() {
                let bytes = std::mem::take(&mut self.buf);
                let h = *blake3::hash(&bytes).as_bytes();
                self.put_chunk(&h, &bytes).await?;
            }
        } else {
            let emit: Vec<([u8; 32], usize, usize)> = refs
                .iter()
                .map(|c| (*c.hash.as_bytes(), c.offset, c.length))
                .collect();
            for (h, off, len) in emit {
                let bytes = self.buf[off..off + len].to_vec();
                self.put_chunk(&h, &bytes).await?;
            }
        }
        Ok(Entry {
            mode: 0o644,
            size: self.total,
            content: Content::Chunks(self.hashes),
            symlink: None,
        })
    }
}
