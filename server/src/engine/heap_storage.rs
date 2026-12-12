use aws_sdk_s3::Client as S3Client;
use aws_sdk_s3::primitives::ByteStream;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use async_trait::async_trait;
use mcp_metadata_store::blob::BlobStaging;
use aws_config;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};

/// Compatibility name for the shared blob backend used by heaps, filesystems and runtime payloads.
pub use mcp_metadata_store::blob::BlobStorage as HeapStorage;

fn validate_blob_key(name: &str) -> Result<(), String> {
    // Blob keys use slash separators on every backend. Path::components alone
    // normalizes repeated separators, embedded dots, and trailing separators.
    if name.contains('\\')
        || name.split('/').any(|part| matches!(part, "" | "." | ".."))
        || Path::new(name)
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err("invalid blob key".into());
    }
    Ok(())
}

/// Consumer-side ceilings for the two filesystem object kinds. Chunk writers
/// emit at most 4 MiB of plaintext and retain compressed bytes only when they
/// are smaller; tree writers enforce the matching serialized-node ceiling.
pub const MAX_FS_CHUNK_BLOB_BYTES: usize = 4 * 1024 * 1024 + 1;
pub const MAX_FS_TREE_BLOB_BYTES: usize = 4 * 1024 * 1024;

fn fs_blob_size_limit(name: &str) -> Option<usize> {
    if name.starts_with("fschunk:") {
        Some(MAX_FS_CHUNK_BLOB_BYTES)
    } else if name.starts_with("fstree:") {
        Some(MAX_FS_TREE_BLOB_BYTES)
    } else {
        None
    }
}

fn ensure_blob_size(name: &str, size: u64) -> Result<(), String> {
    if let Some(limit) = fs_blob_size_limit(name) {
        if size > limit as u64 {
            return Err(format!(
                "filesystem blob exceeds size limit: {name} is {size} bytes (max {limit})"
            ));
        }
    }
    Ok(())
}

fn ensure_requested_size(name: &str, size: usize, max_bytes: usize) -> Result<(), String> {
    if size > max_bytes {
        return Err(format!(
            "blob exceeds requested size limit: {name} is {size} bytes (max {max_bytes})"
        ));
    }
    Ok(())
}

fn effective_blob_limit(name: &str, requested: Option<usize>) -> Option<usize> {
    match (fs_blob_size_limit(name), requested) {
        (Some(kind), Some(requested)) => Some(kind.min(requested)),
        (kind, requested) => kind.or(requested),
    }
}

fn read_blob_file_with_limit(
    name: &str,
    path: &std::path::Path,
    requested: Option<usize>,
) -> Result<Vec<u8>, String> {
    let Some(limit) = effective_blob_limit(name, requested) else {
        return std::fs::read(path).map_err(|e| e.to_string());
    };
    let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let announced = file.metadata().map_err(|e| e.to_string())?.len();
    ensure_blob_size(name, announced)?;
    if announced > limit as u64 {
        return Err(format!(
            "blob exceeds requested size limit: {name} is {announced} bytes (max {limit})"
        ));
    }
    let announced = usize::try_from(announced)
        .map_err(|_| format!("blob size is unsupported on this platform: {name}"))?;
    let mut out = Vec::with_capacity(announced);
    file.take(limit as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|e| e.to_string())?;
    ensure_blob_size(name, out.len() as u64)?;
    ensure_requested_size(name, out.len(), limit)?;
    Ok(out)
}

fn read_blob_file(name: &str, path: &std::path::Path) -> Result<Vec<u8>, String> {
    read_blob_file_with_limit(name, path, None)
}

async fn collect_s3_body(
    name: &str,
    body: ByteStream,
    content_length: Option<i64>,
    requested: Option<usize>,
) -> Result<Vec<u8>, String> {
    let Some(limit) = effective_blob_limit(name, requested) else {
        let data = body.collect().await.map_err(|e| e.to_string())?;
        return Ok(data.into_bytes().to_vec());
    };
    if let Some(size) = content_length {
        if size < 0 {
            return Err(format!(
                "invalid Content-Length for filesystem blob: {name}"
            ));
        }
        ensure_blob_size(name, size as u64)?;
        let size = usize::try_from(size)
            .map_err(|_| format!("blob size is unsupported on this platform: {name}"))?;
        ensure_requested_size(name, size, limit)?;
    }

    let mut body = body;
    let mut out = Vec::with_capacity(
        content_length
            .and_then(|size| usize::try_from(size).ok())
            .unwrap_or(0),
    );
    while let Some(part) = body.try_next().await.map_err(|e| e.to_string())? {
        let next = out
            .len()
            .checked_add(part.len())
            .ok_or_else(|| format!("filesystem blob size overflow: {name}"))?;
        ensure_blob_size(name, next as u64)?;
        ensure_requested_size(name, next, limit)?;
        out.extend_from_slice(&part);
    }
    Ok(out)
}

/// In-memory blob backend. Primarily for tests and the `FsStore::in_memory`
/// constructor, but kept in the normal build so integration test crates (which
/// compile the lib without `--cfg test`) can use it.
#[derive(Clone, Default)]
pub struct MemoryHeapStorage {
    map: Arc<std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>>,
}

impl MemoryHeapStorage {
    pub fn new() -> Self {
        Self::default()
    }

    // Used only by the dedicated embedded artifact backend after the policy
    // drops the last metadata reference to this object.
    pub(super) fn remove_exclusive_object(&self, name: &str) {
        self.map.lock().unwrap().remove(name);
    }
}

#[async_trait]
impl HeapStorage for MemoryHeapStorage {
    async fn put_immutable(&self, name: &str, data: &[u8]) -> Result<(), String> {
        let mut map = self.map.lock().unwrap();
        match map.get(name) {
            Some(existing) if existing != data => Err("immutable object conflict".into()),
            Some(_) => Ok(()),
            None => {
                map.insert(name.into(), data.to_vec());
                Ok(())
            }
        }
    }

    async fn put(&self, name: &str, data: &[u8]) -> Result<(), String> {
        self.map
            .lock()
            .unwrap()
            .insert(name.to_string(), data.to_vec());
        Ok(())
    }
    async fn get(&self, name: &str) -> Result<Vec<u8>, String> {
        let map = self.map.lock().unwrap();
        let data = map.get(name).ok_or_else(|| format!("not found: {name}"))?;
        ensure_blob_size(name, data.len() as u64)?;
        Ok(data.clone())
    }
    async fn get_bounded(&self, name: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        let map = self.map.lock().unwrap();
        let data = map.get(name).ok_or_else(|| format!("not found: {name}"))?;
        ensure_blob_size(name, data.len() as u64)?;
        ensure_requested_size(name, data.len(), max_bytes)?;
        Ok(data.clone())
    }
    async fn list(&self) -> Result<Vec<String>, String> {
        Ok(self.map.lock().unwrap().keys().cloned().collect())
    }
    async fn delete(&self, name: &str) -> Result<(), String> {
        self.map.lock().unwrap().remove(name);
        Ok(())
    }
    async fn contains(&self, name: &str) -> Result<bool, String> {
        Ok(self.map.lock().unwrap().contains_key(name))
    }
    async fn warm(&self, _name: &str) -> Result<(), String> {
        Ok(()) // already local
    }
}

use tokio::sync::{mpsc, oneshot};

enum HostBlobRequest {
    Put(String, Vec<u8>, oneshot::Sender<Result<(), String>>),
    PutImmutable(String, Vec<u8>, oneshot::Sender<Result<(), String>>),
    Get(String, oneshot::Sender<Result<Vec<u8>, String>>),
    GetBounded(String, usize, oneshot::Sender<Result<Vec<u8>, String>>),
    List(oneshot::Sender<Result<Vec<String>, String>>),
    Delete(String, oneshot::Sender<Result<(), String>>),
    Contains(String, oneshot::Sender<Result<bool, String>>),
}

/// V8-worker-safe blob handle. Only the pump owns the actual backend; dropping
/// it on host crash closes this generation's channel and fences old workers.
#[derive(Clone)]
pub struct HostBlobStorage {
    tx: mpsc::Sender<HostBlobRequest>,
}

impl HostBlobStorage {
    /// Spawn the returned pump on the owning host's Tokio executor. Never run
    /// the pump on a blocking worker or retain it across a host incarnation.
    pub fn bridge(
        storage: Arc<dyn HeapStorage>,
    ) -> (Self, impl std::future::Future<Output = ()> + Send + 'static) {
        let (tx, mut rx) = mpsc::channel(16);
        let pump = async move {
            while let Some(request) = rx.recv().await {
                match request {
                    HostBlobRequest::Put(name, data, reply) => {
                        let _ = reply.send(storage.put(&name, &data).await);
                    }
                    HostBlobRequest::PutImmutable(name, data, reply) => {
                        let _ = reply.send(storage.put_immutable(&name, &data).await);
                    }
                    HostBlobRequest::Get(name, reply) => {
                        let _ = reply.send(storage.get(&name).await);
                    }
                    HostBlobRequest::GetBounded(name, max_bytes, reply) => {
                        let _ = reply.send(storage.get_bounded(&name, max_bytes).await);
                    }
                    HostBlobRequest::List(reply) => {
                        let _ = reply.send(storage.list().await);
                    }
                    HostBlobRequest::Delete(name, reply) => {
                        let _ = reply.send(storage.delete(&name).await);
                    }
                    HostBlobRequest::Contains(name, reply) => {
                        let _ = reply.send(storage.contains(&name).await);
                    }
                }
            }
        };
        (Self { tx }, pump)
    }

    async fn call<T>(
        &self,
        request: impl FnOnce(oneshot::Sender<Result<T, String>>) -> HostBlobRequest,
    ) -> Result<T, String> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(request(tx))
            .await
            .map_err(|_| "host blob service is no longer running".to_string())?;
        rx.await
            .map_err(|_| "host blob service stopped during request".to_string())?
    }
}

#[async_trait]
impl HeapStorage for HostBlobStorage {
    async fn put_immutable(&self, name: &str, data: &[u8]) -> Result<(), String> {
        self.call(|reply| {
            HostBlobRequest::PutImmutable(name.to_owned(), data.to_vec(), reply)
        })
        .await
    }

    async fn put(&self, name: &str, data: &[u8]) -> Result<(), String> {
        self.call(|reply| HostBlobRequest::Put(name.to_owned(), data.to_vec(), reply))
            .await
    }
    async fn get(&self, name: &str) -> Result<Vec<u8>, String> {
        self.call(|reply| HostBlobRequest::Get(name.to_owned(), reply))
            .await
    }
    async fn get_bounded(&self, name: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        self.call(|reply| HostBlobRequest::GetBounded(name.to_owned(), max_bytes, reply))
            .await
    }
    async fn list(&self) -> Result<Vec<String>, String> {
        self.call(HostBlobRequest::List).await
    }
    async fn delete(&self, name: &str) -> Result<(), String> {
        self.call(|reply| HostBlobRequest::Delete(name.to_owned(), reply))
            .await
    }
    async fn contains(&self, name: &str) -> Result<bool, String> {
        self.call(|reply| HostBlobRequest::Contains(name.to_owned(), reply))
            .await
    }
}
/// Persistent blob storage backed by a host-owned sled database.
/// Under Turmoil, invoke this only on the owning simulated host; V8 workers
/// must use a host-command bridge rather than this sled handle.
#[derive(Clone)]
pub struct SledHeapStorage {
    db: sled::Db,
    blobs: sled::Tree,
}

impl SledHeapStorage {
    pub fn new(db: sled::Db) -> Result<Self, String> {
        let blobs = db.open_tree("fs_blobs").map_err(|e| e.to_string())?;
        Ok(Self { db, blobs })
    }
}

#[async_trait]
impl HeapStorage for SledHeapStorage {
    async fn put_immutable(&self, name: &str, data: &[u8]) -> Result<(), String> {
        loop {
            match self
                .blobs
                .get(name.as_bytes())
                .map_err(|e| e.to_string())?
            {
                Some(existing) if existing.as_ref() == data => {
                    self.db.flush().map_err(|e| e.to_string())?;
                    return Ok(());
                }
                Some(_) => return Err("immutable object conflict".into()),
                None => match self
                    .blobs
                    .compare_and_swap(
                        name.as_bytes(),
                        None as Option<&[u8]>,
                        Some(data),
                    )
                    .map_err(|e| e.to_string())?
                {
                    Ok(()) => {
                        self.db.flush().map_err(|e| e.to_string())?;
                        return Ok(());
                    }
                    Err(_) => continue,
                },
            }
        }
    }

    async fn put(&self, name: &str, data: &[u8]) -> Result<(), String> {
        self.blobs
            .insert(name.as_bytes(), data)
            .map_err(|e| e.to_string())?;
        self.db.flush().map_err(|e| e.to_string())?;
        Ok(())
    }

    async fn get(&self, name: &str) -> Result<Vec<u8>, String> {
        let data = self
            .blobs
            .get(name.as_bytes())
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("not found: {name}"))?;
        ensure_blob_size(name, data.len() as u64)?;
        Ok(data.to_vec())
    }

    async fn get_bounded(&self, name: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        let data = self
            .blobs
            .get(name.as_bytes())
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("not found: {name}"))?;
        ensure_blob_size(name, data.len() as u64)?;
        ensure_requested_size(name, data.len(), max_bytes)?;
        Ok(data.to_vec())
    }

    async fn list(&self) -> Result<Vec<String>, String> {
        self.blobs
            .iter()
            .map(|result| {
                let (name, _) = result.map_err(|e| e.to_string())?;
                String::from_utf8(name.to_vec()).map_err(|e| e.to_string())
            })
            .collect()
    }

    async fn delete(&self, name: &str) -> Result<(), String> {
        self.blobs
            .remove(name.as_bytes())
            .map_err(|e| e.to_string())?;
        self.db.flush().map_err(|e| e.to_string())?;
        Ok(())
    }

    async fn contains(&self, name: &str) -> Result<bool, String> {
        self.blobs
            .contains_key(name.as_bytes())
            .map_err(|e| e.to_string())
    }
}
#[derive(Clone)]
pub struct FileHeapStorage {
    dir: PathBuf,
    creation: Arc<Mutex<()>>,
    runtime_owner: Option<String>,
}

impl FileHeapStorage {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            creation: Arc::new(Mutex::new(())),
            runtime_owner: None,
        }
    }

    fn ensure_directory(path: &std::path::Path) -> Result<(), String> {
        match std::fs::create_dir(path) {
            Ok(()) => Self::sync_directory(
                path.parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(std::path::Path::new(".")),
            ),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if path.is_dir() {
                    Ok(())
                } else {
                    Err("blob parent is not a directory".into())
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let parent = path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(std::path::Path::new("."));
                Self::ensure_directory(parent)?;
                // Another writer may create it while we synchronize its parent.
                match std::fs::create_dir(path) {
                    Ok(()) => Self::sync_directory(parent),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && path.is_dir() => {
                        Self::sync_directory(parent)
                    }
                    Err(e) => Err(e.to_string()),
                }
            }
            Err(e) => Err(e.to_string()),
        }
    }
    fn sync_directory(path: &std::path::Path) -> Result<(), String> {
        std::fs::File::open(path)
            .and_then(|f| f.sync_all())
            .map_err(|e| e.to_string())
    }
    #[cfg(unix)]
    fn runtime_lock(&self, exclusive: bool) -> Result<std::fs::File, String> {
        use std::os::fd::AsRawFd;
        Self::ensure_directory(&self.dir)?;
        let path = self.dir.join(".runtime.lock");
        let file = match std::fs::File::open(&path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path)
                .map_err(|e| e.to_string())?,
            Err(e) => return Err(e.to_string()),
        };
        let operation = if exclusive {
            libc::LOCK_EX
        } else {
            libc::LOCK_SH
        };
        if unsafe { libc::flock(file.as_raw_fd(), operation | libc::LOCK_NB) } != 0 {
            return Err(format!(
                "runtime storage maintenance is busy; retry: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(file)
    }
    fn mark_unmanaged_runtime(&self, name: &str) -> Result<(), String> {
        if self.runtime_owner.is_none()
            && name.starts_with("runtime/v2/")
            && !self.dir.join(".runtime-unmanaged").exists()
        {
            self.atomic_write(".runtime-unmanaged", b"unmanaged runtime objects", true)?;
        }
        Ok(())
    }
    fn runtime_files(&self) -> Result<Vec<(String, std::path::PathBuf)>, String> {
        fn visit(
            root: &std::path::Path,
            path: &std::path::Path,
            out: &mut Vec<(String, std::path::PathBuf)>,
        ) -> Result<(), String> {
            let metadata = match path.symlink_metadata() {
                Ok(metadata) => metadata,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                Err(e) => return Err(e.to_string()),
            };
            if metadata.file_type().is_symlink() {
                return Err("runtime collection refuses symlinked object directories".into());
            }
            for entry in std::fs::read_dir(path).map_err(|e| e.to_string())? {
                let entry = entry.map_err(|e| e.to_string())?;
                let ty = entry.file_type().map_err(|e| e.to_string())?;
                if ty.is_dir() {
                    visit(root, &entry.path(), out)?
                } else if ty.is_file() {
                    out.push((
                        entry
                            .path()
                            .strip_prefix(root)
                            .map_err(|e| e.to_string())?
                            .to_str()
                            .ok_or("non-UTF8 runtime key")?
                            .replace('\\', "/"),
                        entry.path(),
                    ));
                }
            }
            Ok(())
        }
        let runtime = self.dir.join("runtime");
        match runtime.symlink_metadata() {
            Ok(m) if m.file_type().is_symlink() => {
                return Err("runtime collection refuses symlinked object directories".into());
            }
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.to_string()),
            _ => (),
        }
        let mut out = Vec::new();
        visit(&self.dir, &runtime.join("v2"), &mut out)?;
        Ok(out)
    }
    fn atomic_write(&self, name: &str, data: &[u8], immutable: bool) -> Result<(), String> {
        self.publish_blob(name, data, immutable, true)
    }

    fn publish_blob(
        &self,
        name: &str,
        data: &[u8],
        immutable: bool,
        durable: bool,
    ) -> Result<(), String> {
        use std::io::Write;
        if name.is_empty()
            || std::path::Path::new(name)
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return Err("invalid blob key".into());
        }
        let path = self.dir.join(name);
        let parent = path.parent().ok_or("invalid blob parent")?;
        if durable {
            // Root provisioning and newly created descendants must be durable
            // before a sibling writer can publish an object below them.
            let _creation = self
                .creation
                .lock()
                .map_err(|_| "blob directory lock poisoned")?;
            Self::ensure_directory(&self.dir)?;
            let mut directory = self.dir.clone();
            for component in parent
                .strip_prefix(&self.dir)
                .map_err(|e| e.to_string())?
                .components()
            {
                let child = directory.join(component);
                match std::fs::create_dir(&child) {
                    Ok(()) => (),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && child.is_dir() => (),
                    Err(e) => return Err(e.to_string()),
                }
                // Sync within the configured root, also covering a directory
                // that a concurrent instance has just created. Never walk above
                // an existing root to reopen unrelated ancestors.
                Self::sync_directory(&directory)?;
                directory = child;
            }
        } else {
            // Cache data is reconstructible. Create the directory lazily and
            // publish atomically without syncing the local cache to disk.
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let temp = parent.join(format!(".object-{}", uuid::Uuid::new_v4()));
        let result = (|| {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp)
                .map_err(|e| e.to_string())?;
            file.write_all(data).map_err(|e| e.to_string())?;
            if durable {
                file.sync_all().map_err(|e| e.to_string())?;
            }
            if immutable {
                match std::fs::hard_link(&temp, &path) {
                    Ok(()) => (),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                        if read_blob_file(name, &path)? != data {
                            return Err("immutable object conflict".into());
                        }
                        std::fs::File::open(&path)
                            .and_then(|f| f.sync_all())
                            .map_err(|e| e.to_string())?;
                    }
                    Err(e) => return Err(e.to_string()),
                }
            } else {
                std::fs::rename(&temp, &path).map_err(|e| e.to_string())?;
            }
            if durable {
                Self::sync_directory(parent)?;
            }
            Ok(())
        })();
        let _ = std::fs::remove_file(temp);
        result
    }
}

#[async_trait]
impl HeapStorage for FileHeapStorage {
    fn runtime_gc_identity(&self) -> Option<Vec<u8>> {
        #[cfg(unix)]
        {
            Some(
                self.dir
                    .canonicalize()
                    .unwrap_or_else(|_| self.dir.clone())
                    .as_os_str()
                    .as_encoded_bytes()
                    .to_vec(),
            )
        }
        #[cfg(not(unix))]
        {
            None
        }
    }
    fn runtime_scope(&self, owner: &str) -> Result<Arc<dyn HeapStorage>, String> {
        #[cfg(unix)]
        {
            let id = uuid::Uuid::parse_str(owner).map_err(|e| e.to_string())?;
            if id.to_string() != owner {
                return Err("invalid runtime owner".into());
            }
            let owner_key = format!(".runtime-owners/{owner}");
            if !self.dir.join(&owner_key).exists() {
                let _exclusive = self.runtime_lock(true)?;
                if !self.dir.join(".runtime-owners").exists()
                    && !self.dir.join(".runtime-unmanaged").exists()
                    && !self.runtime_files()?.is_empty()
                {
                    self.atomic_write(
                        ".runtime-unmanaged",
                        b"legacy runtime objects require explicit adoption",
                        true,
                    )?;
                }
                self.atomic_write(&owner_key, b"runtime metadata owner", true)?;
            }
            let mut scoped = self.clone();
            scoped.runtime_owner = Some(owner.into());
            Ok(Arc::new(scoped))
        }
        #[cfg(not(unix))]
        {
            let _ = owner;
            Err("local runtime collection requires filesystem locking".into())
        }
    }
    fn runtime_read_lease(&self) -> Result<Arc<dyn mcp_metadata_store::blob::BlobLease>, String> {
        #[cfg(unix)]
        {
            Ok(Arc::new(self.runtime_lock(false)?))
        }
        #[cfg(not(unix))]
        {
            Ok(Arc::new(()))
        }
    }
    fn collect_runtime_objects(
        &self,
        owners: &std::collections::BTreeSet<String>,
        minimum_age: std::time::Duration,
        roots: &mut dyn FnMut() -> Result<std::collections::BTreeSet<String>, String>,
    ) -> Result<usize, String> {
        #[cfg(unix)]
        {
            let _exclusive = self.runtime_lock(true)?;
            if self.dir.join(".runtime-unmanaged").exists() {
                return Err(
                    "runtime root contains unmanaged/legacy objects; collection is disabled".into(),
                );
            }
            let registered = std::fs::read_dir(self.dir.join(".runtime-owners"))
                .map_err(|e| e.to_string())?
                .map(|e| {
                    e.map_err(|e| e.to_string()).and_then(|e| {
                        e.file_name()
                            .into_string()
                            .map_err(|_| "invalid runtime owner".into())
                    })
                })
                .collect::<Result<std::collections::BTreeSet<_>, String>>()?;
            if &registered != owners {
                return Err(
                    "all registered metadata owners must participate in runtime collection".into(),
                );
            }
            let reachable = roots()?;
            let mut removed = 0;
            for (key, path) in self.runtime_files()? {
                let parts: Vec<_> = key.split('/').collect();
                if parts.len() != 4
                    || !matches!(parts[2], "artifact" | "console")
                    || parts[3].len() != 64
                    || !parts[3]
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                {
                    continue;
                }
                if reachable.contains(&key) {
                    continue;
                }
                let age = path
                    .metadata()
                    .and_then(|m| m.modified())
                    .map_err(|e| e.to_string())?
                    .elapsed();
                if minimum_age.is_zero() && age.is_err() {
                    return Err("runtime object is dated in the future; collection is incomplete".into());
                }
                if age.is_ok_and(|age| age >= minimum_age) {
                    std::fs::remove_file(&path).map_err(|e| e.to_string())?;
                    Self::sync_directory(path.parent().ok_or("invalid runtime object parent")?)?;
                    removed += 1;
                }
            }
            Ok(removed)
        }
        #[cfg(not(unix))]
        {
            let _ = (owners, minimum_age, roots);
            Err("local runtime collection requires filesystem locking".into())
        }
    }

    async fn put_immutable(&self, name: &str, data: &[u8]) -> Result<(), String> {
        validate_blob_key(name)?;
        let _lease = if name.starts_with("runtime/v2/") {
            Some(self.runtime_read_lease()?)
        } else {
            None
        };
        self.mark_unmanaged_runtime(name)?;
        self.atomic_write(name, data, true)
    }
    async fn put(&self, name: &str, data: &[u8]) -> Result<(), String> {
        validate_blob_key(name)?;
        let _lease = if name.starts_with("runtime/v2/") {
            Some(self.runtime_read_lease()?)
        } else {
            None
        };
        self.mark_unmanaged_runtime(name)?;
        self.atomic_write(name, data, false)
    }
    async fn get(&self, name: &str) -> Result<Vec<u8>, String> {
        validate_blob_key(name)?;
        let _lease = if name.starts_with("runtime/v2/") {
            Some(self.runtime_read_lease()?)
        } else {
            None
        };
        let path = self.dir.join(name);
        read_blob_file(name, &path)
    }
    async fn get_bounded(&self, name: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        validate_blob_key(name)?;
        let _lease = if name.starts_with("runtime/v2/") {
            Some(self.runtime_read_lease()?)
        } else {
            None
        };
        let path = self.dir.join(name);
        read_blob_file_with_limit(name, &path, Some(max_bytes))
    }
    async fn list(&self) -> Result<Vec<String>, String> {
        let mut out = Vec::new();
        let entries = match std::fs::read_dir(&self.dir) {
            Ok(e) => e,
            // A backend dir that was never written to has nothing to list.
            Err(ref e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
            Err(e) => return Err(e.to_string()),
        };
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            if entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                if let Some(name) = entry.file_name().to_str() {
                    if !matches!(name, ".runtime.lock" | ".runtime-unmanaged" | ".heap-quota.lock")
                        && !name.starts_with(".object-")
                    {
                        out.push(name.to_string());
                    }
                }
            }
        }
        Ok(out)
    }
    async fn delete(&self, name: &str) -> Result<(), String> {
        validate_blob_key(name)?;
        let path = self.dir.join(name);
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(ref e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
    async fn contains(&self, name: &str) -> Result<bool, String> {
        validate_blob_key(name)?;
        Ok(self.dir.join(name).exists())
    }
    async fn warm(&self, name: &str) -> Result<(), String> {
        validate_blob_key(name)?;
        Ok(()) // this backend IS the local layer
    }
}

#[derive(Clone)]
pub struct S3HeapStorage {
    bucket: String,
    owner: crate::owner_storage::OwnerStorage,
    client: Arc<S3Client>,
    // The runtime the S3 client (and its hyper connection pool / IO reactor)
    // was created on. S3 calls are dispatched here even when invoked from
    // another runtime — e.g. the isolate's current-thread runtime during an
    // fs-snapshot blob fetch. Awaiting the aws future directly on a different
    // runtime hangs because the connection's IO reactor lives on this one.
    runtime: tokio::runtime::Handle,
}

pub(crate) enum S3DeploymentMarker {
    Absent,
    // S3 can return 403 for a missing key when ListBucket is not granted.
    Forbidden,
    Stored { bytes: Vec<u8>, etag: Option<String> },
}

impl S3HeapStorage {
    pub async fn new(bucket: impl Into<String>) -> Self {
        let config = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .load()
            .await;
        let mut s3_builder = aws_sdk_s3::config::Builder::from(&config);

        // Point at an S3-compatible store (MinIO, etc.) when a custom endpoint
        // is configured. The modern SDK also honors AWS_ENDPOINT_URL on its own,
        // but set it explicitly so behavior is independent of loader specifics.
        if let Ok(endpoint) = std::env::var("AWS_ENDPOINT_URL") {
            if !endpoint.is_empty() {
                s3_builder = s3_builder.endpoint_url(endpoint);
            }
        }

        // Path-style addressing — required by most S3-compatible stores
        // (MinIO and friends serve `host/bucket/key`, not `bucket.host/key`).
        // Real AWS uses virtual-hosted style, so this stays off unless asked.
        let force_path_style = std::env::var("AWS_S3_FORCE_PATH_STYLE")
            .map(|v| v == "true" || v == "1")
            .unwrap_or(false);
        if force_path_style {
            s3_builder = s3_builder.force_path_style(true);
        }

        Self::from_client(bucket, S3Client::from_conf(s3_builder.build()))
    }

    /// Explicit clients support embedders and isolated endpoint contract tests.
    pub fn from_client(bucket: impl Into<String>, client: S3Client) -> Self {
        Self {
            bucket: bucket.into(),
            owner: Default::default(),
            client: Arc::new(client),
            runtime: tokio::runtime::Handle::current(),
        }
    }

    pub(crate) async fn read_deployment_marker(
        &self,
        key: &str,
        max_bytes: usize,
    ) -> Result<S3DeploymentMarker, String> {
        match self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
        {
            Ok(output) => {
                let etag = output.e_tag().map(str::to_owned);
                let length = output.content_length();
                let bytes = collect_s3_body(key, output.body, length, Some(max_bytes)).await?;
                Ok(S3DeploymentMarker::Stored { bytes, etag })
            }
            Err(error) => match error.raw_response().map(|r| r.status().as_u16()) {
                Some(404) => Ok(S3DeploymentMarker::Absent),
                Some(403) => Ok(S3DeploymentMarker::Forbidden),
                _ => Err(format!("read S3 deployment binding: {error}")),
            },
        }
    }

    pub(crate) async fn claim_deployment_marker(
        &self,
        key: &str,
        value: &[u8],
        unbound_etag: Option<String>,
    ) -> Result<(), String> {
        let put = self
            .client
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .body(ByteStream::from(value.to_vec()));
        let conditional = match unbound_etag {
            Some(tag) => put.if_match(tag),
            None => put.if_none_match("*"),
        };
        match conditional.send().await {
            Ok(_) => Ok(()),
            // Compare the winning value on readback.
            Err(error)
                if error
                    .raw_response()
                    .is_some_and(|r| r.status().as_u16() == 412) =>
            {
                Ok(())
            }
            Err(error) => Err(format!("claim S3 deployment binding: {error}")),
        }
    }

    fn with_owner(mut self, owner: &crate::owner_storage::OwnerStorage) -> Self {
        self.owner = owner.clone();
        self
    }

    fn object_key(&self, logical: &str) -> Result<String, String> {
        if self.owner.is_authenticated() {
            validate_blob_key(logical)?;
        }
        Ok(self.owner.key(logical))
    }

    async fn on_runtime<T: Send + 'static>(
        &self,
        future: impl std::future::Future<Output = Result<T, String>> + Send + 'static,
    ) -> Result<T, String> {
        struct CancelOnDrop(tokio::task::AbortHandle);
        impl Drop for CancelOnDrop {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let task = self.runtime.spawn(future);
        let _cancel = CancelOnDrop(task.abort_handle());
        task.await.map_err(|e| format!("S3 task failed: {e}"))?
    }

    async fn put_blocking(&self, name: &str, data: &[u8]) -> Result<(), String> {
        let client = self.client.clone();
        let bucket = self.bucket.clone();
        let key = self.object_key(name)?;
        let data = data.to_vec();
        // Run on the S3 client's own runtime (see `runtime` field), awaiting the
        // JoinHandle — which is safe to poll from any runtime.
        self.on_runtime(async move {
            client
                .put_object()
                .bucket(bucket)
                .key(key)
                .body(ByteStream::from(data))
                .send()
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
        .await
    }

    async fn get_blocking(&self, name: &str, max_bytes: Option<usize>) -> Result<Vec<u8>, String> {
        let client = self.client.clone();
        let bucket = self.bucket.clone();
        let key = self.object_key(name)?;
        let name = name.to_string();
        self.on_runtime(async move {
            let output = client
                .get_object()
                .bucket(bucket)
                .key(&key)
                .send()
                .await
                .map_err(|e| e.to_string())?;
            let content_length = output.content_length();
            collect_s3_body(&name, output.body, content_length, max_bytes).await
        })
        .await
    }
}

#[async_trait]
impl HeapStorage for S3HeapStorage {
    async fn put_immutable(&self, name: &str, data: &[u8]) -> Result<(), String> {
        let client = self.client.clone();
        let bucket = self.bucket.clone();
        let key = self.object_key(name)?;
        let name = name.to_owned();
        let data = data.to_vec();
        self.on_runtime(async move {
            match client
                .put_object()
                .bucket(&bucket)
                .key(&key)
                .if_none_match("*")
                .body(ByteStream::from(data.clone()))
                .send()
                .await
            {
                Ok(_) => Ok(()),
                Err(error)
                    if error
                        .raw_response()
                        .is_some_and(|r| r.status().as_u16() == 412) =>
                {
                    let existing = client
                        .get_object()
                        .bucket(&bucket)
                        .key(&key)
                        .send()
                        .await
                        .map_err(|e| format!("immutable object verification: {e}"))?;
                    let content_length = existing.content_length();
                    let existing =
                        collect_s3_body(&name, existing.body, content_length, None).await?;
                    if existing.as_slice() == data.as_slice() {
                        Ok(())
                    } else {
                        Err("immutable object conflict".into())
                    }
                }
                Err(e) => Err(format!("immutable S3 write: {e}")),
            }
        })
        .await
    }

    async fn put(&self, name: &str, data: &[u8]) -> Result<(), String> {
        self.put_blocking(name, data).await
    }
    async fn get(&self, name: &str) -> Result<Vec<u8>, String> {
        self.get_blocking(name, None).await
    }
    async fn get_bounded(&self, name: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        self.get_blocking(name, Some(max_bytes)).await
    }
}

/// Default local-cache capacity (8 GiB). Large enough that small/medium working
/// sets stay fully cached, bounded enough that a multi-TB primary never tries to
/// mirror itself onto local disk.
pub const DEFAULT_CACHE_CAPACITY_BYTES: u64 = 8 * 1024 * 1024 * 1024;

/// Size-bounded record of what currently lives in the local cache. Eviction is
/// FIFO by insertion (a simple, allocation-free approximation of LRU); the
/// primary remains the source of truth, so an evicted blob is simply re-fetched
/// and re-cached on the next `get`.
#[derive(Default)]
struct CacheBound {
    entries: HashMap<String, (u64, u64)>,
    evictable: BTreeMap<u64, String>,
    reserved: BTreeMap<u64, String>,
    total: u64,
    cap: u64,
    next_id: u64,
    pins: HashMap<String, HashSet<u64>>,
    staging: HashMap<u64, HashSet<String>>,
}

impl CacheBound {
    fn allocate_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn record(&mut self, name: &str, size: u64) -> Vec<String> {
        if let Some((old_size, _)) = self.entries.get_mut(name) {
            self.total -= *old_size;
            *old_size = size;
        } else {
            let id = self.allocate_id();
            self.entries.insert(name.to_owned(), (size, id));
            let order = if self.pins.contains_key(name) { &mut self.reserved } else { &mut self.evictable };
            order.insert(id, name.to_owned());
        }
        self.total += size;

        let mut evicted = Vec::new();
        while self.total > self.cap && self.entries.len() > 1 {
            let victim = self.evictable.values().take(2).find(|key| key.as_str() != name)
                .or_else(|| self.evictable.first_key_value().map(|(_, key)| key))
                .or_else(|| self.reserved.values().take(2).find(|key| key.as_str() != name))
                .expect("cache has multiple entries")
                .clone();
            self.forget(&victim);
            evicted.push(victim);
        }
        evicted
    }

    fn forget(&mut self, name: &str) {
        if let Some((size, id)) = self.entries.remove(name) {
            self.total -= size;
            self.evictable.remove(&id);
            self.reserved.remove(&id);
        }
        // Evicted keys are no longer tracked by any staging operation.
        if let Some(owners) = self.pins.remove(name) {
            for owner in owners {
                self.staging.get_mut(&owner).expect("active reservation").remove(name);
            }
        }
    }

    fn pin(&mut self, owner: u64, name: &str) {
        let names = self.staging.get_mut(&owner).expect("active reservation");
        if !names.contains(name) {
            names.insert(name.to_owned());
            self.pins.entry(name.to_owned()).or_default().insert(owner);
            if let Some((_, id)) = self.entries.get(name) {
                if let Some(key) = self.evictable.remove(id) {
                    self.reserved.insert(*id, key);
                }
            }
        }
    }

    fn unpin_all(&mut self, owner: u64) {
        for name in self.staging.remove(&owner).expect("active reservation") {
            let owners = self.pins.get_mut(&name).expect("reserved key");
            owners.remove(&owner);
            if owners.is_empty() {
                self.pins.remove(&name);
                if let Some((_, id)) = self.entries.get(&name) {
                    if let Some(key) = self.reserved.remove(id) {
                        self.evictable.insert(*id, key);
                    }
                }
            }
        }
    }
}

/// Reservations for resident and queued chunks, released when staging ends.
struct CachePins<'a, P: HeapStorage + Clone> {
    cache: &'a WriteThroughCacheHeapStorage<P>,
    owner: u64,
}

#[async_trait]
impl<P: HeapStorage + Clone> BlobStaging for CachePins<'_, P> {
    fn reserve(&mut self, names: &[String]) {
        let mut bound = self.cache.bound.lock().unwrap();
        for name in names {
            bound.pin(self.owner, name);
        }
    }

    async fn warm(&self, name: &str) -> Result<(), String> {
        self.cache.warm_reserved(name, Some(self.owner)).await
    }
}

impl<P: HeapStorage + Clone> Drop for CachePins<'_, P> {
    fn drop(&mut self) {
        self.cache.bound.lock().unwrap().unpin_all(self.owner);
    }
}

/// Write-through cache that wraps any primary HeapStorage with a **size-bounded**
/// local filesystem cache.
/// On put: writes to both the local FS cache and the primary storage.
/// On get: checks the FS cache first; falls back to the primary and caches the
/// result locally. At capacity, eviction prefers the oldest entry outside
/// any staging reservation. If the staged data exceeds capacity, the cache
/// can still evict reserved entries. The primary remains untouched.
#[derive(Clone)]
pub struct WriteThroughCacheHeapStorage<P: HeapStorage + Clone> {
    primary: P,
    cache: FileHeapStorage,
    bound: Arc<Mutex<CacheBound>>,
}

impl<P: HeapStorage + Clone> WriteThroughCacheHeapStorage<P> {
    pub fn new(primary: P, cache_dir: impl Into<PathBuf>) -> Self {
        Self::with_capacity_bytes(primary, cache_dir, DEFAULT_CACHE_CAPACITY_BYTES)
    }

    /// Build a write-through cache capped at `cap_bytes` of resident local data.
    pub fn with_capacity_bytes(primary: P, cache_dir: impl Into<PathBuf>, cap_bytes: u64) -> Self {
        Self {
            primary,
            cache: FileHeapStorage::new(cache_dir),
            bound: Arc::new(Mutex::new(CacheBound {
                cap: cap_bytes.max(1),
                ..Default::default()
            })),
        }
    }

    /// File cache operations are synchronous. Serialize writes and eviction
    /// accounting so eviction cannot delete a key another task just reinserted.
    fn cache_blob(&self, name: &str, data: &[u8]) -> Result<(), String> {
        validate_blob_key(name)?;
        let mut bound = self.bound.lock().unwrap();
        self.write_cache(&mut bound, name, data)
    }

    fn write_cache(&self, bound: &mut CacheBound, name: &str, data: &[u8]) -> Result<(), String> {
        self.cache.publish_blob(name, data, false, false)?;
        self.record_cached(bound, name, data.len() as u64);
        Ok(())
    }

    fn record_cached(&self, bound: &mut CacheBound, name: &str, size: u64) {
        for key in bound.record(name, size) {
            let _ = std::fs::remove_file(self.cache.dir.join(key));
        }
    }

    async fn warm_reserved(&self, name: &str, owner: Option<u64>) -> Result<(), String> {
        validate_blob_key(name)?;
        {
            let mut bound = self.bound.lock().unwrap();
            if let Some(owner) = owner {
                bound.pin(owner, name);
            }
            if let Ok(meta) = std::fs::metadata(self.cache.dir.join(name)) {
                ensure_blob_size(name, meta.len())?;
                if owner.is_some() && !bound.entries.contains_key(name) {
                    self.record_cached(&mut bound, name, meta.len());
                }
                return Ok(());
            }
        }
        let data = self.primary.get(name).await?;
        let mut bound = self.bound.lock().unwrap();
        if let Some(owner) = owner {
            bound.pin(owner, name);
        }
        self.write_cache(&mut bound, name, &data)
    }
}

#[async_trait]
impl<P: HeapStorage + Clone> HeapStorage for WriteThroughCacheHeapStorage<P> {
    async fn put_immutable(&self, name: &str, data: &[u8]) -> Result<(), String> {
        validate_blob_key(name)?;
        self.primary.put_immutable(name, data).await?;
        // The primary is durable; an unavailable cache must not invalidate it.
        let _ = self.cache_blob(name, data);
        Ok(())
    }

    async fn put(&self, name: &str, data: &[u8]) -> Result<(), String> {
        validate_blob_key(name)?;
        // Write-through: write to both FS cache and primary
        self.primary.put(name, data).await?;
        self.cache_blob(name, data)
    }
    async fn get(&self, name: &str) -> Result<Vec<u8>, String> {
        validate_blob_key(name)?;
        // Check FS cache first
        {
            let _bound = self.bound.lock().unwrap();
            let path = self.cache.dir.join(name);
            match read_blob_file(name, &path) {
                Ok(data) => return Ok(data),
                Err(error) if path.exists() => return Err(error),
                Err(_) => (),
            }
        }
        // Cache miss: fetch from primary and populate cache
        let data = self.primary.get(name).await?;
        // Best-effort cache population; don't fail if local write fails
        if let Err(e) = self.cache_blob(name, &data) {
            tracing::warn!("Failed to populate FS cache for {}: {}", name, e);
        }
        Ok(data)
    }
    async fn get_bounded(&self, name: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        validate_blob_key(name)?;
        {
            let _bound = self.bound.lock().unwrap();
            let path = self.cache.dir.join(name);
            match read_blob_file_with_limit(name, &path, Some(max_bytes)) {
                Ok(data) => {
                    return Ok(data);
                }
                Err(error) if path.exists() => return Err(error),
                Err(_) => (),
            }
        }
        let data = self.primary.get_bounded(name, max_bytes).await?;
        if let Err(e) = self.cache_blob(name, &data) {
            tracing::warn!("Failed to populate FS cache for {}: {}", name, e);
        }
        Ok(data)
    }
    async fn list(&self) -> Result<Vec<String>, String> {
        self.primary.list().await
    }
    async fn delete(&self, name: &str) -> Result<(), String> {
        validate_blob_key(name)?;
        // Remove from both layers; the cache delete is best-effort.
        {
            let mut bound = self.bound.lock().unwrap();
            bound.forget(name);
            let _ = std::fs::remove_file(self.cache.dir.join(name));
        }
        self.primary.delete(name).await
    }
    async fn contains(&self, name: &str) -> Result<bool, String> {
        validate_blob_key(name)?;
        self.cache.contains(name).await
    }
    async fn warm(&self, name: &str) -> Result<(), String> {
        validate_blob_key(name)?;
        self.warm_reserved(name, None).await
    }

    fn prefetch_staging(&self) -> Option<Box<dyn BlobStaging + '_>> {
        let mut bound = self.bound.lock().unwrap();
        let owner = bound.allocate_id();
        bound.staging.insert(owner, HashSet::new());
        Some(Box::new(CachePins { cache: self, owner }))
    }
}

/// S3 with local filesystem write-through cache.
pub type S3WithFsCacheHeapStorage = WriteThroughCacheHeapStorage<S3HeapStorage>;

#[derive(Clone)]
pub enum AnyHeapStorage {
    File(FileHeapStorage),
    S3(S3HeapStorage),
    S3WithFsCache(S3WithFsCacheHeapStorage),
}

// Snapshots use bare SHA-256 keys. Do not charge unrelated runtime or filesystem objects.
const MAX_SNAPSHOTS: usize = 4096;
const MAX_SNAPSHOT_BYTES: u64 = 8 * 1024 * 1024 * 1024;
type SnapshotSizes = std::collections::BTreeMap<String, u64>;

fn snapshot_key(name: &str) -> bool {
    name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

fn reserve_snapshot(sizes: &mut SnapshotSizes, name: &str, size: u64) -> Result<(), String> {
    if let Some(previous) = sizes.get(name) {
        return if *previous == size { Ok(()) } else { Err("snapshot size conflict".into()) };
    }
    let total = sizes.values().copied().fold(size, u64::saturating_add);
    if sizes.len() >= MAX_SNAPSHOTS || total > MAX_SNAPSHOT_BYTES {
        return Err("heap snapshot quota exceeded".into());
    }
    sizes.insert(name.to_owned(), size);
    Ok(())
}

impl S3HeapStorage {
    // A conditional manifest update reserves space before publication across
    // independent workers. Failed uploads retain their reservation for retries.
    async fn reserve_heap(&self, name: &str, size: u64) -> Result<(), String> {
        let key = self.owner.key(".heap-quota-v1");
        for attempt in 0..=16 {
            let (mut sizes, etag): (SnapshotSizes, _) =
                match self.read_deployment_marker(&key, 512 * 1024).await? {
                    S3DeploymentMarker::Stored { bytes, etag: Some(tag) } => {
                        (serde_json::from_slice(&bytes).map_err(|e| e.to_string())?, Some(tag))
                    }
                    S3DeploymentMarker::Absent => {
                        // Account for objects written before quotas were introduced.
                        let prefix = self.owner.key("");
                        let mut sizes = SnapshotSizes::new();
                        let mut pages = self.client.list_objects_v2().bucket(&self.bucket)
                            .prefix(&prefix).delimiter("/").into_paginator().send();
                        while let Some(page) = pages.next().await {
                            let page = page.map_err(|e| e.to_string())?;
                            for object in page.contents() {
                                let logical = object.key().and_then(|k| k.strip_prefix(&prefix))
                                    .ok_or("invalid snapshot listing")?;
                                if snapshot_key(logical) {
                                    let bytes = object.size().and_then(|n| u64::try_from(n).ok())
                                        .ok_or("invalid snapshot size")?;
                                    reserve_snapshot(&mut sizes, logical, bytes)?;
                                }
                            }
                        }
                        (sizes, None)
                    }
                    _ => return Err("cannot verify heap quota".into()),
                };
            let reserved = sizes.contains_key(name);
            reserve_snapshot(&mut sizes, name, size)?;
            if reserved {
                return Ok(());
            }
            // The final pass verifies the last conditional update.
            if attempt == 16 {
                break;
            }
            let bytes = serde_json::to_vec(&sizes).map_err(|e| e.to_string())?;
            self.claim_deployment_marker(&key, &bytes, etag).await?;
            // A conditional conflict also returns Ok. Verify our entry on reread.
        }
        Err("heap quota contention".into())
    }
}

impl AnyHeapStorage {
    pub(super) async fn publish_snapshot(&self, name: &str, data: &[u8]) -> Result<(), String> {
        if !snapshot_key(name) {
            return Err("invalid heap digest".into());
        }
        let size = data.len() as u64;
        match self {
            Self::File(store) => {
                FileHeapStorage::ensure_directory(&store.dir)?;
                let lock = std::fs::OpenOptions::new().create(true).truncate(false)
                    .write(true).open(store.dir.join(".heap-quota.lock")).map_err(|e| e.to_string())?;
                lock.lock().map_err(|e| e.to_string())?;
                let mut sizes = SnapshotSizes::new();
                for entry in std::fs::read_dir(&store.dir).map_err(|e| e.to_string())? {
                    let entry = entry.map_err(|e| e.to_string())?;
                    let key = entry.file_name().to_string_lossy().into_owned();
                    if snapshot_key(&key) {
                        sizes.insert(key, entry.metadata().map_err(|e| e.to_string())?.len());
                        if sizes.len() > MAX_SNAPSHOTS {
                            return Err("heap snapshot quota exceeded".into());
                        }
                    }
                }
                reserve_snapshot(&mut sizes, name, size)?;
                return store.atomic_write(name, data, true);
            }
            Self::S3(store) => store.reserve_heap(name, size).await?,
            Self::S3WithFsCache(cache) => cache.primary.reserve_heap(name, size).await?,
        }
        self.put_immutable(name, data).await
    }
}

#[async_trait::async_trait]
impl HeapStorage for AnyHeapStorage {
    fn prefetch_staging(&self) -> Option<Box<dyn BlobStaging + '_>> {
        match self {
            Self::S3WithFsCache(inner) => inner.prefetch_staging(),
            _ => None,
        }
    }

    async fn warm(&self, name: &str) -> Result<(), String> {
        match self {
            Self::File(inner) => inner.warm(name).await,
            Self::S3(inner) => inner.warm(name).await,
            Self::S3WithFsCache(inner) => inner.warm(name).await,
        }
    }

    fn runtime_gc_identity(&self) -> Option<Vec<u8>> {
        match self {
            Self::File(inner) => inner.runtime_gc_identity(),
            _ => None,
        }
    }
    fn runtime_scope(&self, owner: &str) -> Result<Arc<dyn HeapStorage>, String> {
        match self {
            Self::File(inner) => inner.runtime_scope(owner),
            _ => Err("runtime collection unsupported".into()),
        }
    }

    async fn put_immutable(&self, name: &str, data: &[u8]) -> Result<(), String> {
        match self {
            Self::File(inner) => inner.put_immutable(name, data).await,
            Self::S3(inner) => inner.put_immutable(name, data).await,
            Self::S3WithFsCache(inner) => inner.put_immutable(name, data).await,
        }
    }

    async fn put(&self, name: &str, data: &[u8]) -> Result<(), String> {
        match self {
            AnyHeapStorage::File(inner) => inner.put(name, data).await,
            AnyHeapStorage::S3(inner) => inner.put(name, data).await,
            AnyHeapStorage::S3WithFsCache(inner) => inner.put(name, data).await,
        }
    }
    async fn get(&self, name: &str) -> Result<Vec<u8>, String> {
        match self {
            AnyHeapStorage::File(inner) => inner.get(name).await,
            AnyHeapStorage::S3(inner) => inner.get(name).await,
            AnyHeapStorage::S3WithFsCache(inner) => inner.get(name).await,
        }
    }
    async fn get_bounded(&self, name: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        match self {
            AnyHeapStorage::File(inner) => inner.get_bounded(name, max_bytes).await,
            AnyHeapStorage::S3(inner) => inner.get_bounded(name, max_bytes).await,
            AnyHeapStorage::S3WithFsCache(inner) => inner.get_bounded(name, max_bytes).await,
        }
    }
    async fn list(&self) -> Result<Vec<String>, String> {
        match self {
            AnyHeapStorage::File(inner) => inner.list().await,
            AnyHeapStorage::S3(inner) => inner.list().await,
            AnyHeapStorage::S3WithFsCache(inner) => inner.list().await,
        }
    }
    async fn delete(&self, name: &str) -> Result<(), String> {
        match self {
            AnyHeapStorage::File(inner) => inner.delete(name).await,
            AnyHeapStorage::S3(inner) => inner.delete(name).await,
            AnyHeapStorage::S3WithFsCache(inner) => inner.delete(name).await,
        }
    }
}
/// Compatibility adapter; new callers can use the shared blob backend directly.
pub struct RuntimeHeapStorage<T: HeapStorage>(pub T);
#[async_trait]
impl<T: HeapStorage> HeapStorage for RuntimeHeapStorage<T> {
    async fn put(&self, name: &str, data: &[u8]) -> Result<(), String> {
        self.0.put(name, data).await
    }
    async fn get(&self, name: &str) -> Result<Vec<u8>, String> {
        self.0.get(name).await
    }
    async fn get_bounded(&self, name: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        self.0.get_bounded(name, max_bytes).await
    }
    async fn put_immutable(&self, name: &str, data: &[u8]) -> Result<(), String> {
        self.0.put_immutable(name, data).await
    }
}

/// Shared construction used by all storage domains; callers retain their own
/// enablement and directory defaults. Creating an S3 client must happen on the
/// runtime that will perform its I/O.
pub enum BlobBackendConfig {
    Directory {
        path: PathBuf,
    },
    S3 {
        bucket: String,
        cache_dir: Option<PathBuf>,
    },
}
impl BlobBackendConfig {
    pub async fn build(self) -> AnyHeapStorage {
        self.build_for_owner(&crate::owner_storage::OwnerStorage::default()).await
    }

    pub(crate) async fn build_for_owner(self, owner: &crate::owner_storage::OwnerStorage) -> AnyHeapStorage {
        match self {
            Self::Directory { path } => AnyHeapStorage::File(FileHeapStorage::new(path)),
            Self::S3 {
                bucket,
                cache_dir: Some(path),
            } => AnyHeapStorage::S3WithFsCache(WriteThroughCacheHeapStorage::new(
                S3HeapStorage::new(bucket).await.with_owner(owner),
                path,
            )),
            Self::S3 {
                bucket,
                cache_dir: None,
            } => AnyHeapStorage::S3(S3HeapStorage::new(bucket).await.with_owner(owner)),
        }
    }
}

#[cfg(test)]
mod prefetch_cache_tests {
    use super::*;

    #[tokio::test]
    async fn local_blob_keys_stay_within_the_configured_root() {
        let root = tempfile::tempdir().unwrap();
        let storage = FileHeapStorage::new(root.path());
        storage.put("nested/object", b"inside").await.unwrap();
        assert_eq!(storage.get("nested/object").await.unwrap(), b"inside");

        for invalid in ["", "../outside", "/tmp/outside", "nested/../../outside",
            "nested/./object", "nested//object", "nested/object/", r"nested\object"] {
            assert!(storage.put(invalid, b"data").await.is_err());
            assert!(storage.get(invalid).await.is_err());
            assert!(storage.get_bounded(invalid, 4).await.is_err());
            assert!(storage.delete(invalid).await.is_err());
            assert!(storage.contains(invalid).await.is_err());
            assert!(storage.warm(invalid).await.is_err());
        }
    }

    #[tokio::test]
    async fn filesystem_cache_rejects_non_normal_keys() {
        let root = tempfile::tempdir().unwrap();
        let cache =
            WriteThroughCacheHeapStorage::new(MemoryHeapStorage::new(), root.path().join("cache"));
        for invalid in ["../outside", "/tmp/outside", "nested/../../outside",
            "nested/./object", "nested//object", "nested/object/", r"nested\object"] {
            assert!(cache.put(invalid, b"data").await.is_err());
            assert!(cache.get(invalid).await.is_err());
            assert!(cache.get_bounded(invalid, 4).await.is_err());
            assert!(cache.delete(invalid).await.is_err());
            assert!(cache.contains(invalid).await.is_err());
            assert!(cache.warm(invalid).await.is_err());
        }
    }

    #[test]
    fn reservations_only_track_resident_and_queued_keys() {
        let mut cache = CacheBound { cap: 2, ..Default::default() };
        let owner = cache.allocate_id();
        cache.staging.insert(owner, HashSet::new());
        for start in (0..4096).step_by(32) {
            let keys: Vec<_> = (start..start + 32).map(|i| format!("chunk-{i}")).collect();
            for key in &keys {
                cache.pin(owner, key);
            }
            assert!(cache.pins.len() <= 34);
            assert!(cache.staging[&owner].len() <= 34);
            for key in &keys {
                cache.record(key, 1);
            }
            assert_eq!(cache.pins.len(), 2);
            assert_eq!(cache.staging[&owner].len(), 2);
            assert_eq!(cache.reserved.len(), 2);
        }
        cache.unpin_all(owner);
        assert!(cache.pins.is_empty());
        assert_eq!(cache.evictable.len(), 2);
    }
}

#[cfg(test)]
#[test]
fn security_regression_snapshot_quota_is_idempotent() {
    let mut sizes = SnapshotSizes::new();
    reserve_snapshot(&mut sizes, "a", MAX_SNAPSHOT_BYTES).unwrap();
    reserve_snapshot(&mut sizes, "a", MAX_SNAPSHOT_BYTES).unwrap();
    assert!(reserve_snapshot(&mut sizes, "b", 1).is_err());
    assert!(reserve_snapshot(&mut sizes, "a", 1).is_err());
}
