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

const CHUNK_PREFIX: &str = "fschunk:";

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
    Inline(Vec<u8>),
    Chunks(Vec<[u8; 32]>),
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug)]
pub struct Entry {
    pub mode: u32,
    pub size: u64,
    pub content: Content,
    pub symlink: Option<PathBuf>,
}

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
    blobs: Arc<dyn HeapStorage>,
    nodes: Arc<Mutex<NodeCache>>,
    prefetch_io: Arc<tokio::sync::Semaphore>,
    lookahead_io: Arc<tokio::sync::Semaphore>,
    file_read_io: Arc<tokio::sync::Semaphore>,
}

impl FsStore {
    pub fn new(blobs: Arc<dyn HeapStorage>) -> Self {
        Self {
            blobs,
            nodes: Arc::new(Mutex::new(NodeCache::new(8192, MAX_NODE_CACHE_BYTES))),
            prefetch_io: Arc::new(tokio::sync::Semaphore::new(PREFETCH_IO_LIMIT)),
            lookahead_io: Arc::new(tokio::sync::Semaphore::new(PREFETCH_IO_LIMIT / 2)),
            file_read_io: Arc::new(tokio::sync::Semaphore::new(FILE_READ_LIMIT)),
        }
    }

    pub fn in_memory() -> Self {
        Self::new(Arc::new(MemoryHeapStorage::new()))
    }

    pub async fn put_file(&self, data: &[u8]) -> anyhow::Result<Entry> {
        let mut w = FileWriter::new(self.clone());
        w.feed(data).await?;
        w.finish().await
    }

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

    pub async fn resolve_file(
        &self,
        root: Option<[u8; 32]>,
        comps: &[String],
    ) -> anyhow::Result<Option<Entry>> {
        Ok(self.resolve(root, comps).await?.and_then(|c| c.file))
    }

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

    async fn build_node(
        &self,
        base_id: Option<[u8; 32]>,
        changes: Vec<(Vec<String>, Option<Entry>)>,
    ) -> anyhow::Result<Option<[u8; 32]>> {
        let mut node: TreeNode = match base_id {
            Some(id) => (*self.get_node(&id).await?).clone(),
            None => TreeNode::default(),
        };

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


    pub async fn put_manifest(&self, m: &Manifest) -> anyhow::Result<Hash> {
        let changes: Vec<(Vec<String>, Option<Entry>)> = m
            .entries
            .iter()
            .map(|(p, e)| (components_of(p), Some(e.clone())))
            .collect();
        let root = self.build_root(None, changes).await?;
        Ok(Hash::from_bytes(root))
    }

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

    pub fn blobs(&self) -> &Arc<dyn HeapStorage> {
        &self.blobs
    }
}

const FLUSH_THRESHOLD: usize = 2 * MAX as usize;

pub struct FileWriter {
    store: FsStore,
    buf: Vec<u8>,
    hashes: Vec<[u8; 32]>,
    total: u64,
    chunked: bool,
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

    pub async fn finish(mut self) -> anyhow::Result<Entry> {
        if !self.chunked && self.buf.len() <= SMALL_FILE_MAX {
            return Ok(Entry {
                mode: 0o644,
                size: self.total,
                content: Content::Inline(std::mem::take(&mut self.buf)),
                symlink: None,
            });
        }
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
