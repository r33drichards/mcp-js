//! Runtime metadata with explicit versioned payload indexes. Legacy inline bytes
//! are never inspected for a magic prefix. Blob work has its own bounded queue.
pub use crate::blob::BlobStorage as RuntimeBlobs;
use crate::{
    MetadataStore, Result, Row, Write,
    content::{ContentObjects, ObjectKind, ObjectRef},
    runtime_worker::{BlobWorker, MetadataWorker},
};
use std::{collections::BTreeMap, sync::Arc, time::Duration};

/// Hard deployment-wide ceiling for console bytes retained by one runtime
/// metadata store. The counter is persisted in the metadata backend so restarts
/// and additional server processes cannot reset the allowance.
pub const MAX_RETAINED_CONSOLE_BYTES: u64 = 256 * 1024 * 1024;
pub const RETAINED_CONSOLE_QUOTA_EXCEEDED_ERROR: &str = "retained console output quota exceeded";
const CONSOLE_QUOTA_TREE: &str = "__runtime_console_quota:v1";
const CONSOLE_RESERVATIONS: &str = "__runtime_console_reservations:v1";
const CONSOLE_QUOTA_KEY: &[u8] = b"retained_bytes";
const CONSOLE_QUOTA_REVISION: &[u8] = b"revision";
const CONSOLE_RECOUNT_NEEDED: &[u8] = b"recount_needed";
const EVICTED_CONSOLES: &str = "__runtime_evicted_consoles:v1";

#[derive(Clone, Copy)]
enum LegacyConsoleRows {
    Raw,
    Enveloped,
}

#[derive(Clone)]
pub struct RuntimeStore {
    metadata: MetadataWorker,
    blobs: Option<Arc<BlobWorker>>,
    console_check: Option<Arc<dyn Fn(usize) -> Result<()> + Send + Sync>>,
}
impl RuntimeStore {
    pub fn new(store: Arc<dyn MetadataStore>) -> Result<Self> {
        Self::from_factory(async move { Ok((store, None)) })
    }
    /// Account for raw console pages on the thread that owns this sled database.
    /// The host must perform all appends and evictions on that thread.
    pub fn host_console_quota(db: sled::Db) -> Self {
        Self {
            metadata: MetadataWorker::HostSled(Arc::new(crate::SledStore(db))),
            blobs: None,
            console_check: None,
        }
    }
    /// Construct network clients on the metadata reactor, which is continuously
    /// driven even while the separate blob pool is awaiting those clients' I/O.
    pub fn from_factory<F>(factory: F) -> Result<Self>
    where
        F: std::future::Future<
                Output = Result<(Arc<dyn MetadataStore>, Option<Arc<dyn RuntimeBlobs>>)>,
            > + Send
            + 'static,
    {
        let (metadata, backend) = MetadataWorker::new(factory)?;
        let blobs = backend.map(|b| Arc::new(BlobWorker::new(b, metadata.clone())));
        Ok(Self { metadata, blobs, console_check: None })
    }
    /// The host scopes this check to an individual execution tree. Run it
    /// before reserving quota, staging a payload, or changing the index.
    pub fn with_console_check(
        mut self,
        check: impl Fn(usize) -> Result<()> + Send + Sync + 'static,
    ) -> Self {
        self.console_check = Some(Arc::new(check));
        self
    }

    pub fn with_blobs(mut self, backend: Arc<dyn RuntimeBlobs>) -> Self {
        self.blobs = Some(Arc::new(BlobWorker::new(backend, self.metadata.clone())));
        self
    }
    pub fn with_blob_limits(
        mut self,
        concurrency: usize,
        queue: usize,
        timeout: Duration,
    ) -> Result<Self> {
        let current = self.blobs.as_ref().ok_or("blob backend missing")?;
        self.blobs = Some(Arc::new(current.limits(concurrency, queue, timeout)?));
        Ok(self)
    }
    pub fn tree(&self, name: &str) -> RuntimeTree {
        let tree = RuntimeTree::Remote {
            store: self.clone(),
            name: name.into(),
        };
        // from_store remains a working inline constructor until a blob backend
        // is explicitly attached; server bootstrap always supplies one.
        if self.blobs.is_some() && (name == "artifacts" || name.starts_with("ex:")) {
            tree.with_payload_store(self.clone())
        } else {
            tree
        }
    }
    fn read_lease(&self) -> Result<Arc<dyn crate::blob::BlobLease>> {
        match &self.blobs {
            Some(worker) => worker.bound()?.0.runtime_read_lease(),
            None => Ok(Arc::new(())),
        }
    }
    /// Explicit local maintenance. Every metadata scope registered at this root
    /// must participate. Active readers/writers make collection fail as busy.
    pub fn collect_runtime_objects(
        stores: &[RuntimeStore],
        minimum_age: Duration,
    ) -> Result<usize> {
        let first = stores.first().ok_or("no runtime stores provided")?;
        let worker = first.blobs.as_ref().ok_or("blob backend unavailable")?;
        let (backend, _) = worker.bound()?;
        let identity = backend
            .runtime_gc_identity()
            .ok_or("runtime collection is unsupported")?;
        let mut owners = std::collections::BTreeSet::new();
        for store in stores {
            let (candidate, owner) = store
                .blobs
                .as_ref()
                .ok_or("blob backend unavailable")?
                .bound()?;
            if candidate.runtime_gc_identity().as_ref() != Some(&identity) {
                return Err("runtime collection requires one shared blob root".into());
            }
            owners.insert(owner.ok_or("runtime owner unavailable")?);
        }
        // Only acknowledge evictions that were already unlinked before this collection.
        let mut evicted = Vec::new();
        for store in stores {
            let rows = store.metadata.call(|db| async move {
                db.scan(EVICTED_CONSOLES, b"", false, Some(CONSOLE_SCAN_BATCH)).await
            })?;
            evicted.push(rows);
        }
        let mut roots = || {
            let mut reachable = std::collections::BTreeSet::new();
            for store in stores {
                let names = store
                    .metadata
                    .call(|db| async move { db.tree_names().await })?;
                for name in names {
                    if let Some(hex_name) = name.strip_prefix("runtime_refs:v1:") {
                        let logical =
                            String::from_utf8(hex::decode(hex_name).map_err(|e| e.to_string())?)
                                .map_err(|e| e.to_string())?;
                        for (_, value) in store.tree(&logical).entries()? {
                            match value {
                                Value::Object(reference,_,_,_)|Value::Metadata(reference,_)=>{reachable.insert(reference.key());},
                                Value::Inline(_) | Value::LegacyBlob(_,_) if logical=="artifacts"=>return Err("legacy artifact metadata must be migrated before runtime collection".into()),
                                _=>(),
                            }
                        }
                    } else if name == "artifacts" {
                        // An unindexed legacy artifact may contain an opaque
                        // reference. Collection must not guess its format.
                        for (_, value) in store.tree("artifacts").entries()? {
                            if matches!(value, Value::Inline(_) | Value::LegacyBlob(_, _)) {
                                return Err("legacy artifact metadata must be migrated before runtime collection".into());
                            }
                        }
                    }
                }
            }
            Ok(reachable)
        };
        let collected = backend.collect_runtime_objects(&owners, minimum_age, &mut roots)?;
        // An age-filtered collection can leave recently unlinked objects on disk.
        if minimum_age.is_zero() {
            for (store, rows) in stores.iter().zip(evicted) {
                store.finish_console_collection(rows)?;
            }
        }
        Ok(collected)
    }

    fn finish_console_collection(&self, evicted: Vec<Row>) -> Result<()> {
        self.metadata.call(move |db| async move {
            for (tree_name, _) in &evicted {
                let prefix = console_reservation_key(tree_name, b"");
                loop {
                    let rows = db.scan(CONSOLE_RESERVATIONS, &prefix, false, Some(CONSOLE_SCAN_BATCH)).await?;
                    if rows.is_empty() {
                        break;
                    }
                    for (key, _) in rows {
                        db.delete(CONSOLE_RESERVATIONS, &key).await?;
                    }
                }
            }
            if evicted.is_empty() && db.get(CONSOLE_QUOTA_TREE, CONSOLE_QUOTA_KEY).await?.is_none() {
                return Ok(());
            }
            // Keep each pending eviction until the next writer can see that space was freed.
            mark_console_recount(db.as_ref()).await?;
            for (tree_name, _) in evicted {
                db.delete(EVICTED_CONSOLES, &tree_name).await?;
            }
            db.flush()
        })
    }
    fn put_object(&self, kind: ObjectKind, bytes: Vec<u8>) -> Result<ObjectRef> {
        self.blobs
            .as_ref()
            .ok_or("runtime blob storage unavailable")?
            .call(
                move |backend| async move { ContentObjects::new(backend).put(kind, &bytes).await },
            )
    }
    fn get_object(&self, reference: ObjectRef) -> Result<Vec<u8>> {
        self.blobs
            .as_ref()
            .ok_or("runtime blob storage unavailable")?
            .call(move |backend| async move { ContentObjects::new(backend).get(&reference).await })
    }
    fn legacy_blob(&self, name: String) -> Result<Vec<u8>> {
        validate_legacy_reference(&name)?;
        self.blobs
            .as_ref()
            .ok_or("legacy blob storage unavailable")?
            .call(move |backend| async move { backend.get(&name).await })
    }

    fn account_console_write(
        &self,
        bytes: u64,
        legacy: LegacyConsoleRows,
        page: Write,
    ) -> Result<()> {
        self.metadata.call(move |db| async move {
            for _ in 0..32 {
                let revision = db.get(CONSOLE_QUOTA_TREE, CONSOLE_QUOTA_REVISION).await?;
                let previous = db.get(CONSOLE_QUOTA_TREE, CONSOLE_QUOTA_KEY).await?;
                let mut retained = match previous.as_deref() {
                    Some(encoded) => decode_console_quota(encoded)?,
                    None => retained_console_bytes(db.as_ref(), legacy).await?,
                };
                // A retry after an uncertain acknowledgement must not consume
                // the allowance twice. The quota revision serializes appends and reclamation.
                if db.get(&page.tree, &page.key).await?.as_ref() == Some(&page.value) {
                    return db.flush();
                }
                let fits = |used: u64| {
                    used.checked_add(bytes)
                        .filter(|n| *n <= MAX_RETAINED_CONSOLE_BYTES)
                };
                let mut writes = Vec::new();
                if fits(retained).is_none()
                    && db.get(CONSOLE_QUOTA_TREE, CONSOLE_RECOUNT_NEEDED)
                        .await?
                        .as_deref() == Some(&[1])
                {
                    retained = retained_console_bytes(db.as_ref(), legacy).await?;
                    writes.push(Write::new(CONSOLE_QUOTA_TREE, CONSOLE_RECOUNT_NEEDED, [0]));
                }
                let next = fits(retained);
                if next.is_none() && previous.is_some() && writes.is_empty() {
                    return Err(RETAINED_CONSOLE_QUOTA_EXCEEDED_ERROR.into());
                }
                if next.is_some() {
                    writes.push(page.clone());
                }
                writes.push(Write::new(
                    CONSOLE_QUOTA_TREE,
                    CONSOLE_QUOTA_KEY,
                    next.unwrap_or(retained).to_be_bytes(),
                ));
                if commit_console_update(db.as_ref(), revision, writes).await? {
                    db.flush()?;
                    return next
                        .map(|_| ())
                        .ok_or_else(|| RETAINED_CONSOLE_QUOTA_EXCEEDED_ERROR.into());
                }
            }
            Err("console quota reservation is busy; retry".into())
        })
    }
}

fn console_reservation_key(tree: &[u8], key: &[u8]) -> Vec<u8> {
    let mut reservation = (tree.len() as u64).to_be_bytes().to_vec();
    reservation.extend_from_slice(tree);
    reservation.extend_from_slice(key);
    reservation
}

// A byte total can return to a previous value after eviction. A distinct revision
// prevents a stale recount from overwriting another writer's allocation.
async fn commit_console_update(
    db: &dyn MetadataStore,
    revision: Option<Vec<u8>>,
    writes: Vec<Write>,
) -> Result<bool> {
    let next = revision.as_deref()
        .map(decode_console_quota)
        .transpose()?
        .unwrap_or(0)
        .checked_add(1)
        .ok_or("console quota revision exhausted")?;
    db.compare_and_swap(
        Write::new(CONSOLE_QUOTA_TREE, CONSOLE_QUOTA_REVISION, next.to_be_bytes()),
        revision,
        writes,
    )
    .await
}

async fn mark_console_recount(db: &dyn MetadataStore) -> Result<()> {
    for _ in 0..32 {
        let revision = db.get(CONSOLE_QUOTA_TREE, CONSOLE_QUOTA_REVISION).await?;
        let flag = Write::new(CONSOLE_QUOTA_TREE, CONSOLE_RECOUNT_NEEDED, [1]);
        if commit_console_update(db, revision, vec![flag]).await? {
            return db.flush();
        }
    }
    Err("console quota reclamation is busy; retry".into())
}

fn decode_console_quota(bytes: &[u8]) -> Result<u64> {
    let encoded: [u8; 8] = bytes
        .try_into()
        .map_err(|_| "invalid retained console quota counter")?;
    Ok(u64::from_be_bytes(encoded))
}

// Ordered prefix queries are available on every metadata backend. Jump over shared
// key prefixes and split only as needed to keep each materialized batch bounded.
fn split_console_prefix(prefixes: &mut Vec<Vec<u8>>, first: &[u8], last: &[u8]) -> Result<bool> {
    if first >= last {
        return Err("console index changed during pagination".into());
    }
    let depth = first.iter().zip(last).take_while(|(a, b)| a == b).count();
    let first_child = first.get(depth).copied().unwrap_or(0);
    for byte in (first_child..=last[depth]).rev() {
        let mut child = first[..depth].to_vec();
        child.push(byte);
        prefixes.push(child);
    }
    Ok(first.len() == depth)
}

async fn next_console_rows(
    db: &dyn MetadataStore,
    tree: &str,
    prefixes: &mut Vec<Vec<u8>>,
) -> Result<Option<Vec<Row>>> {
    while let Some(prefix) = prefixes.pop() {
        let mut rows = db.scan(tree, &prefix, false, Some(CONSOLE_SCAN_BATCH + 1)).await?;
        if rows.is_empty() {
            continue;
        }
        if rows.len() <= CONSOLE_SCAN_BATCH {
            return Ok(Some(rows));
        }
        let (last, _) = db.scan(tree, &prefix, true, Some(1)).await?
            .pop().ok_or("console index changed during recount")?;
        if split_console_prefix(prefixes, &rows[0].0, &last)? {
            rows.truncate(1);
            return Ok(Some(rows));
        }
    }
    Ok(None)
}

async fn retained_console_bytes(store: &dyn MetadataStore, legacy: LegacyConsoleRows) -> Result<u64> {
    let mut retained = 0u64;
    let mut charge = |size: u64| -> Result<()> {
        retained = retained.checked_add(size).ok_or(RETAINED_CONSOLE_QUOTA_EXCEEDED_ERROR)?;
        Ok(())
    };
    // Include uncertain uploads even when an object has no published index yet.
    let mut prefixes = vec![Vec::new()];
    let mut has_reservations = false;
    while let Some(rows) = next_console_rows(store, CONSOLE_RESERVATIONS, &mut prefixes).await? {
        has_reservations = true;
        for (_, encoded) in rows {
            let reference = ObjectRef::decode(&encoded)?;
            if reference.kind != ObjectKind::ConsolePage {
                return Err("invalid console reservation".into());
            }
            charge(reference.size_bytes)?;
        }
    }
    for name in store.tree_names().await? {
        let mut prefixes = vec![Vec::new()];
        if let Some(encoded_name) = name.strip_prefix("runtime_refs:v1:") {
            let logical_name =
                String::from_utf8(hex::decode(encoded_name).map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())?;
            if !logical_name.starts_with("ex:") {
                continue;
            }
            while let Some(rows) = next_console_rows(store, &name, &mut prefixes).await? {
                for (key, encoded) in rows {
                    let Some(record) = encoded.strip_prefix(&[1]) else {
                        if encoded.as_slice() == [0] {
                            continue;
                        }
                        return Err("invalid console reference quota record".into());
                    };
                    match record.first() {
                        Some(0) if record.len() == 1 => {}
                        Some(3) if record.len() == 52 => {
                            let reference = ObjectRef::decode(&record[1..43])?;
                            if has_reservations {
                                let reservation = console_reservation_key(logical_name.as_bytes(), &key);
                                if store.get(CONSOLE_RESERVATIONS, &reservation).await?.as_deref() == Some(&record[1..43]) {
                                    continue;
                                }
                            }
                            charge(reference.size_bytes)?;
                        }
                        _ => return Err("invalid console reference quota record".into()),
                    }
                }
            }
        } else if name.starts_with("ex:") {
            while let Some(rows) = next_console_rows(store, &name, &mut prefixes).await? {
                for (_, encoded) in rows {
                    let size = match (legacy, encoded.first()) {
                        (LegacyConsoleRows::Raw, _) => encoded.len() as u64,
                        (_, Some(0)) if encoded.len() == 1 => 0,
                        (_, Some(1)) => encoded.len().saturating_sub(1) as u64,
                        // Old object references carry no byte count. Preserve the conservative charge.
                        (_, Some(2)) => MAX_RETAINED_CONSOLE_BYTES,
                        _ => encoded.len() as u64,
                    };
                    charge(size)?;
                }
            }
        }
    }
    Ok(retained)
}

fn validate_legacy_reference(name: &str) -> Result<()> {
    let suffix = name
        .strip_prefix("runtime/")
        .ok_or("invalid legacy blob reference")?;
    let uuid = uuid::Uuid::parse_str(suffix).map_err(|_| "invalid legacy blob reference")?;
    if uuid.hyphenated().to_string() != suffix {
        return Err("invalid legacy blob reference".into());
    }
    Ok(())
}
#[derive(Clone)]
pub enum RuntimeTree {
    Local(sled::Tree),
    /// Retain legacy unframed sled values while authorizing each access to
    /// the handle. Versioned payload indexes use the checked MetadataStore.
    GuardedLocal {
        tree: sled::Tree,
        check: Arc<dyn Fn(&'static str) -> Result<()> + Send + Sync>,
    },
    LocalConsole {
        tree: sled::Tree,
        quota: RuntimeStore,
    },
    Remote {
        store: RuntimeStore,
        name: String,
    },
    Payload {
        metadata: Box<RuntimeTree>,
        index: Box<RuntimeTree>,
        store: RuntimeStore,
        kind: ObjectKind,
    },
}
impl From<sled::Tree> for RuntimeTree {
    fn from(tree: sled::Tree) -> Self {
        Self::Local(tree)
    }
}
#[derive(Clone)]
enum Value {
    Inline(Vec<u8>),
    LegacyBlob(String, RuntimeStore),
    Object(ObjectRef, u64, bool, RuntimeStore),
    Metadata(ObjectRef, Vec<u8>),
    Deleted,
}
impl Value {
    fn read(&self) -> Result<Option<Vec<u8>>> {
        match self {
            Self::Inline(v) => Ok(Some(v.clone())),
            Self::LegacyBlob(name, store) => store.legacy_blob(name.clone()).map(Some),
            Self::Object(reference, _, _, store) => store.get_object(reference.clone()).map(Some),
            Self::Metadata(_, bytes) => Ok(Some(bytes.clone())),
            Self::Deleted => Ok(None),
        }
    }
}
fn decode_remote(bytes: Vec<u8>, store: &RuntimeStore) -> Result<Value> {
    match bytes.first() {
        Some(0) if bytes.len() == 1 => Ok(Value::Deleted),
        Some(1) => Ok(Value::Inline(bytes[1..].to_vec())),
        Some(2) => {
            let name = String::from_utf8(bytes[1..].to_vec()).map_err(|e| e.to_string())?;
            validate_legacy_reference(&name)?;
            Ok(Value::LegacyBlob(name, store.clone()))
        }
        _ => Err("invalid runtime metadata envelope".into()),
    }
}
fn decode_index(bytes: Vec<u8>, store: &RuntimeStore) -> Result<Value> {
    match bytes.first() {
        Some(0) if bytes.len() == 1 => Ok(Value::Deleted),
        Some(1) => Ok(Value::Inline(bytes[1..].to_vec())),
        Some(3) if bytes.len() == 52 => {
            let reference = ObjectRef::decode(&bytes[1..43])?;
            let lines = u64::from_be_bytes(bytes[43..51].try_into().unwrap());
            if bytes[51] > 1 || lines > reference.size_bytes {
                return Err("invalid console page statistics".into());
            }
            Ok(Value::Object(
                reference,
                lines,
                bytes[51] != 0,
                store.clone(),
            ))
        }
        Some(4) if bytes.len() >= 43 => Ok(Value::Metadata(
            ObjectRef::decode(&bytes[1..43])?,
            bytes[43..].to_vec(),
        )),
        _ => Err("invalid versioned runtime reference".into()),
    }
}
fn inline(bytes: &[u8]) -> Vec<u8> {
    let mut v = vec![1];
    v.extend(bytes);
    v
}
/// Small metadata-only descriptor. Reading one descriptor fetches at most its
/// one object; scanning descriptors never fetches the rest of a console stream.
pub struct RuntimePage {
    pub key: Vec<u8>,
    pub length: u64,
    pub newlines: u64,
    pub ends_with_newline: bool,
    value: Value,
    _lease: Arc<dyn crate::blob::BlobLease>,
}

/// A console read fixes the last visible key, then visits pages in bounded batches.
/// Legacy inline bytes live only as long as the batch currently being inspected.
pub struct ConsolePageScan {
    tree: RuntimeTree,
    lease: Arc<dyn crate::blob::BlobLease>,
    last: Option<Vec<u8>>,
}

const CONSOLE_SCAN_BATCH: usize = 64;

impl ConsolePageScan {
    fn next_batch(&self, prefixes: &mut Vec<Vec<u8>>) -> Result<Option<Vec<(Vec<u8>, Value)>>> {
        let Some(end) = &self.last else { return Ok(None) };
        while let Some(prefix) = prefixes.pop() {
            let mut rows = self.tree.entries_in(&prefix, false, Some(CONSOLE_SCAN_BATCH + 1))?;
            rows.retain(|(key, _)| key <= end);
            if rows.is_empty() {
                continue;
            }
            if rows.len() <= CONSOLE_SCAN_BATCH {
                return Ok(Some(rows));
            }
            let last = self.tree.entries_in(&prefix, true, Some(1))?
                .pop().ok_or("console index changed during pagination")?.0;
            if split_console_prefix(prefixes, &rows[0].0, last.as_slice().min(end.as_slice()))? {
                // A key can itself be the prefix of later keys.
                rows.truncate(1);
                return Ok(Some(rows));
            }
        }
        Ok(None)
    }

    pub fn iter(&self) -> impl Iterator<Item = Result<RuntimePage>> + '_ {
        let mut prefixes = vec![Vec::new()];
        let mut rows = Vec::new().into_iter();
        std::iter::from_fn(move || loop {
            match rows.next() {
                Some((_, Value::Deleted)) => continue,
                Some((key, value)) => return Some(RuntimePage::from_value(key, value, self.lease.clone())),
                None => match self.next_batch(&mut prefixes) {
                    Ok(Some(batch)) => rows = batch.into_iter(),
                    Ok(None) => return None,
                    Err(error) => {
                        prefixes.clear();
                        return Some(Err(error));
                    }
                },
            }
        })
    }
}

impl RuntimePage {
    fn from_value(key: Vec<u8>, value: Value, lease: Arc<dyn crate::blob::BlobLease>) -> Result<Self> {
        let (length, newlines, ends, value) = match value {
            Value::Object(ref r, lines, ends, _) => (r.size_bytes, lines, ends, value),
            other => {
                let bytes = match other {
                    Value::Inline(bytes) => bytes,
                    _ => other.read()?.ok_or("deleted runtime page")?,
                };
                (bytes.len() as u64, bytes.iter().filter(|&&b| b == b'\n').count() as u64,
                    bytes.last() == Some(&b'\n'), Value::Inline(bytes))
            }
        };
        Ok(Self { key, length, newlines, ends_with_newline: ends, value, _lease: lease })
    }

    pub fn read(&self) -> Result<Vec<u8>> {
        self.value.read()?.ok_or("deleted runtime page".into())
    }
}
impl RuntimeTree {
    fn check_local(&self, operation: &'static str) -> Result<()> {
        if let Self::GuardedLocal { check, .. } = self {
            check(operation)?;
        }
        Ok(())
    }

    fn name(&self) -> Vec<u8> {
        match self {
            Self::Local(t) | Self::GuardedLocal { tree: t, .. } | Self::LocalConsole { tree: t, .. } => t.name().to_vec(),
            Self::Remote { name, .. } => name.as_bytes().to_vec(),
            Self::Payload { metadata, .. } => metadata.name(),
        }
    }
    pub fn with_payload_store(self, store: RuntimeStore) -> Self {
        let name = self.name();
        let kind = if name == b"artifacts" {
            ObjectKind::Artifact
        } else {
            ObjectKind::ConsolePage
        };
        let index = Self::Remote {
            store: store.clone(),
            name: format!("runtime_refs:v1:{}", hex::encode(name)),
        };
        Self::Payload {
            metadata: Box::new(self),
            index: Box::new(index),
            store,
            kind,
        }
    }
    pub fn has_objects(&self) -> bool {
        matches!(self, Self::Payload { .. })
    }
    pub fn put_object(&self, kind: ObjectKind, bytes: &[u8]) -> Result<ObjectRef> {
        match self {
            Self::Payload { store, .. } => store.put_object(kind, bytes.to_vec()),
            _ => Err("runtime object storage unavailable".into()),
        }
    }
    pub fn get_object(&self, reference: ObjectRef) -> Result<Vec<u8>> {
        match self {
            Self::Payload { store, .. } => store.get_object(reference),
            _ => Err("runtime object storage unavailable".into()),
        }
    }
    fn flush(&self) -> Result<()> {
        self.check_local("metadataFlush")?;
        match self {
            Self::Local(t) | Self::GuardedLocal { tree: t, .. } | Self::LocalConsole { tree: t, .. } => t.flush().map(|_| ()).map_err(|e| e.to_string()),
            Self::Remote { store, .. } => store.metadata.call(|db| async move { db.flush() }),
            Self::Payload { index, .. } => index.flush(),
        }
    }
    fn value(&self, key: &[u8]) -> Result<Option<Value>> {
        self.check_local("metadataGet")?;
        match self {
            Self::Local(t) | Self::GuardedLocal { tree: t, .. } | Self::LocalConsole { tree: t, .. } => t
                .get(key)
                .map(|v| v.map(|v| Value::Inline(v.to_vec())))
                .map_err(|e| e.to_string()),
            Self::Remote { store, name } => {
                let name = name.clone();
                let key = key.to_vec();
                store
                    .metadata
                    .call(move |db| async move { db.get(&name, &key).await })?
                    .map(|v| decode_remote(v, store))
                    .transpose()
            }
            Self::Payload {
                metadata,
                index,
                store,
                ..
            } => match index.get(key)? {
                Some(v) => Ok(Some(decode_index(v, store)?)),
                None => metadata.value(key),
            },
        }
    }
    pub fn read_lease(&self) -> Result<Arc<dyn crate::blob::BlobLease>> {
        match self {
            Self::Payload { store, .. } => store.read_lease(),
            _ => Ok(Arc::new(())),
        }
    }
    /// Unlink a stopped execution in batches before making its space eligible for reuse.
    pub fn evict_console_pages(&self) -> Result<()> {
        let scan = self.console_page_scan()?;
        let mut prefixes = vec![Vec::new()];
        while let Some(rows) = scan.next_batch(&mut prefixes)? {
            for (key, _) in rows {
                self.remove(key)?;
            }
        }
        match self {
            Self::LocalConsole { quota: store, .. } | Self::Remote { store, .. } => store
                .metadata
                .call(|db| async move { mark_console_recount(db.as_ref()).await }),
            Self::Payload { store, kind: ObjectKind::ConsolePage, .. } => {
                let worker = store.blobs.as_ref().ok_or("runtime blob storage unavailable")?;
                if worker.bound()?.0.runtime_gc_identity().is_some() {
                    let name = self.name();
                    store.metadata.call(move |db| async move {
                        let prefix = console_reservation_key(&name, b"");
                        if !db.scan(CONSOLE_RESERVATIONS, &prefix, false, Some(1)).await?.is_empty() {
                            db.put(Write::new(EVICTED_CONSOLES, name, [1])).await?;
                            db.flush()?;
                        }
                        Ok(())
                    })?;
                }
                // A backend without confirmed collection can still hold the objects.
                Ok(())
            }
            _ => Ok(()),
        }
    }
    /// Collect content-addressed payloads no longer referenced by any runtime
    /// index in this metadata scope. Raw inline trees have nothing to collect.
    pub fn collect_runtime_objects(&self, minimum_age: Duration) -> Result<usize> {
        match self {
            Self::Payload { store, .. } => {
                RuntimeStore::collect_runtime_objects(std::slice::from_ref(store), minimum_age)
            }
            _ => Ok(0),
        }
    }
    pub fn get_with_object(
        &self,
        key: impl AsRef<[u8]>,
    ) -> Result<Option<(Vec<u8>, Option<ObjectRef>)>> {
        let _lease = self.read_lease()?;
        match self.value(key.as_ref())? {
            Some(Value::Metadata(reference, bytes)) => Ok(Some((bytes, Some(reference)))),
            Some(other) => other.read().map(|v| v.map(|v| (v, None))),
            None => Ok(None),
        }
    }
    pub fn iter_with_objects(
        &self,
    ) -> Box<dyn Iterator<Item = Result<(Vec<u8>, Vec<u8>, Option<ObjectRef>)>> + Send> {
        let lease = match self.read_lease() {
            Ok(v) => v,
            Err(e) => return Box::new(std::iter::once(Err(e))),
        };
        match self.entries() {
            Ok(rows) => Box::new(
                rows.into_iter()
                    .filter(|(_, v)| !matches!(v, Value::Deleted))
                    .map(move |(key, value)| {
                        let _lease = &lease;
                        match value {
                            Value::Metadata(reference, bytes) => Ok((key, bytes, Some(reference))),
                            other => Ok((key, other.read()?.ok_or("deleted runtime row")?, None)),
                        }
                    }),
            ),
            Err(e) => Box::new(std::iter::once(Err(e))),
        }
    }
    pub fn get(&self, key: impl AsRef<[u8]>) -> Result<Option<Vec<u8>>> {
        let _lease = self.read_lease()?;
        self.value(key.as_ref())?
            .map(|v| v.read())
            .transpose()
            .map(Option::flatten)
    }
    pub fn insert_metadata(&self, key: impl AsRef<[u8]>, value: impl AsRef<[u8]>) -> Result<()> {
        self.insert_object_metadata(key, value, None)
    }
    pub fn insert_object_metadata(
        &self,
        key: impl AsRef<[u8]>,
        value: impl AsRef<[u8]>,
        reference: Option<ObjectRef>,
    ) -> Result<()> {
        let _lease = self.read_lease()?;
        match self {
            Self::Payload { index, .. } => {
                let bytes = match reference {
                    Some(reference) => {
                        let mut bytes = vec![4];
                        bytes.extend(reference.encode());
                        bytes.extend(value.as_ref());
                        bytes
                    }
                    None => inline(value.as_ref()),
                };
                index.insert(key, bytes)?;
                index.flush()
            }
            _ if reference.is_some() => Err("object-backed metadata tree required".into()),
            _ => self.insert(key, value),
        }
    }
    fn encoded_object(&self, value: Vec<u8>) -> Result<Vec<u8>> {
        let Self::Payload { store, kind, .. } = self else {
            return Err("not an object-backed tree".into());
        };
        let lines = value.iter().filter(|&&b| b == b'\n').count() as u64;
        let ends = value.last() == Some(&b'\n');
        let reference = store.put_object(*kind, value)?;
        let mut record = vec![3];
        record.extend(reference.encode());
        record.extend(lines.to_be_bytes());
        record.push(u8::from(ends));
        Ok(record)
    }
    pub fn insert(&self, key: impl AsRef<[u8]>, value: impl AsRef<[u8]>) -> Result<()> {
        self.check_local("metadataPut")?;
        let console = match self {
            Self::Payload { store, kind: ObjectKind::ConsolePage, .. } => Some(store),
            Self::Remote { store, name } if name.starts_with("ex:") => Some(store),
            _ => None,
        };
        if let Some(check) = console.and_then(|store| store.console_check.as_ref()) {
            check(value.as_ref().len())?;
        }
        let _lease = self.read_lease()?;
        let key = key.as_ref().to_vec();
        let bytes = value.as_ref().to_vec();
        match self {
            Self::Local(t) | Self::GuardedLocal { tree: t, .. } => t.insert(key, bytes).map(|_| ()).map_err(|e| e.to_string()),
            Self::LocalConsole { tree, quota } => {
                let name = std::str::from_utf8(&tree.name()).map_err(|e| e.to_string())?.to_owned();
                quota.account_console_write(
                    bytes.len() as u64,
                    LegacyConsoleRows::Raw,
                    Write::new(&name, key, bytes),
                )
            }
            Self::Remote { store, name } => {
                if name.starts_with("ex:") {
                    return store.account_console_write(
                        bytes.len() as u64,
                        LegacyConsoleRows::Enveloped,
                        Write::new(name, key, inline(&bytes)),
                    );
                }
                let name = name.clone();
                store.metadata.call(move |db| async move {
                    db.put(Write::new(&name, key, inline(&bytes))).await
                })
            }
            Self::Payload {
                index,
                store,
                kind,
                metadata,
            } => {
                if *kind == ObjectKind::ConsolePage {
                    let legacy = match metadata.as_ref() {
                        Self::Local(_) | Self::GuardedLocal { .. } | Self::LocalConsole { .. } => LegacyConsoleRows::Raw,
                        _ => LegacyConsoleRows::Enveloped,
                    };
                    // An external object write can return an uncertain acknowledgement.
                    // Retain its reservation and reuse it when the same page is retried.
                    let tree_name = metadata.name();
                    let reservation = console_reservation_key(&tree_name, &key);
                    let reference = ObjectRef::identify(*kind, &bytes);
                    store.account_console_write(
                        reference.size_bytes,
                        legacy,
                        Write::new(CONSOLE_RESERVATIONS, reservation, reference.encode()),
                    )?;
                }
                let record = self.encoded_object(bytes)?;
                index.insert(key, record)?;
                index.flush()
            }
        }
    }
    pub fn remove(&self, key: impl AsRef<[u8]>) -> Result<()> {
        self.check_local("metadataDelete")?;
        let _lease = self.read_lease()?;
        let key = key.as_ref().to_vec();
        match self {
            Self::Local(t) | Self::GuardedLocal { tree: t, .. } | Self::LocalConsole { tree: t, .. } => t.remove(key).map(|_| ()).map_err(|e| e.to_string()),
            Self::Remote { store, name } => {
                let name = name.clone();
                store
                    .metadata
                    .call(move |db| async move { db.delete(&name, &key).await })
            }
            Self::Payload {
                metadata, index, ..
            } => {
                metadata.remove(&key)?;
                index.remove(&key)?;
                index.flush()
            }
        }
    }
    pub fn compare_and_swap(
        &self,
        key: impl AsRef<[u8]>,
        old: Option<Vec<u8>>,
        new: Option<Vec<u8>>,
    ) -> Result<std::result::Result<(), ()>> {
        self.check_local("metadataCompareAndSwap")?;
        let _lease = self.read_lease()?;
        let key = key.as_ref().to_vec();
        let applied = match self {
            Self::Local(t) | Self::GuardedLocal { tree: t, .. } | Self::LocalConsole { tree: t, .. } => t
                .compare_and_swap(key, old, new)
                .map(|r| r.is_ok())
                .map_err(|e| e.to_string())?,
            Self::Remote { store, name } => {
                let name = name.clone();
                let store = store.clone();
                let raw = store.metadata.call({
                    let key = key.clone();
                    let name = name.clone();
                    move |db| async move { db.get(&name, &key).await }
                })?;
                let current = raw
                    .clone()
                    .map(|v| decode_remote(v, &store)?.read())
                    .transpose()?
                    .flatten();
                if current != old {
                    return Ok(Err(()));
                }
                store.metadata.call(move |db| async move {
                    db.compare_and_swap(
                        Write::new(&name, key, new.map(|v| inline(&v)).unwrap_or(vec![0])),
                        raw,
                        vec![],
                    )
                    .await
                })?
            }
            Self::Payload { index, .. } => {
                let current = index.get(&key)?;
                if self.get(&key)? != old {
                    return Ok(Err(()));
                }
                let replacement = match new {
                    Some(v) => self.encoded_object(v)?,
                    None => vec![0],
                };
                let success = index
                    .compare_and_swap(key, current, Some(replacement))?
                    .is_ok();
                if success {
                    index.flush()?
                }
                success
            }
        };
        Ok(if applied { Ok(()) } else { Err(()) })
    }
    fn entries(&self) -> Result<Vec<(Vec<u8>, Value)>> {
        self.entries_in(b"", false, None)
    }
    fn entries_in(&self, prefix: &[u8], reverse: bool, limit: Option<usize>) -> Result<Vec<(Vec<u8>, Value)>> {
        self.check_local("metadataScan")?;
        match self {
            Self::Local(t) | Self::GuardedLocal { tree: t, .. } | Self::LocalConsole { tree: t, .. } => {
                let iter = t.scan_prefix(prefix);
                let iter: Box<dyn Iterator<Item = _>> = if reverse {
                    Box::new(iter.rev())
                } else {
                    Box::new(iter)
                };
                iter.take(limit.unwrap_or(usize::MAX))
                .map(|r| {
                    r.map(|(k, v)| (k.to_vec(), Value::Inline(v.to_vec())))
                        .map_err(|e| e.to_string())
                })
                .collect()
            }
            Self::Remote { store, name } => {
                let name = name.clone();
                let prefix = prefix.to_vec();
                let rows = store
                    .metadata
                    .call(move |db| async move { db.scan(&name, &prefix, reverse, limit).await })?;
                rows.into_iter()
                    .map(|(k, v)| Ok((k, decode_remote(v, store)?)))
                    .collect()
            }
            Self::Payload {
                metadata,
                index,
                store,
                ..
            } => {
                let mut rows: BTreeMap<_, _> = metadata.entries_in(prefix, reverse, limit)?.into_iter().collect();
                for (key, value) in index.entries_in(prefix, reverse, limit)? {
                    match value {
                        Value::Inline(bytes) => { rows.insert(key, decode_index(bytes, store)?); }
                        Value::Deleted => { rows.entry(key).or_insert(Value::Deleted); }
                        _ => return Err("invalid reference index envelope".into()),
                    }
                }
                let max = limit.unwrap_or(usize::MAX);
                Ok(if reverse {
                    rows.into_iter().rev().take(max).collect()
                } else {
                    rows.into_iter().take(max).collect()
                })
            }
        }
    }
    pub fn pages(&self) -> Result<Vec<RuntimePage>> {
        self.console_page_scan()?.iter().collect()
    }

    pub fn console_page_scan(&self) -> Result<ConsolePageScan> {
        let lease = self.read_lease()?;
        let last = self.entries_in(b"", true, Some(1))?.pop().map(|(key, _)| key);
        Ok(ConsolePageScan { tree: self.clone(), lease, last })
    }
    pub fn iter(&self) -> Box<dyn Iterator<Item = Result<Row>> + Send> {
        let lease = match self.read_lease() {
            Ok(lease) => lease,
            Err(error) => return Box::new(std::iter::once(Err(error))),
        };
        match self.entries() {
            Ok(rows) => Box::new(
                rows.into_iter()
                    .filter(|(_, v)| !matches!(v, Value::Deleted))
                    .map(move |(key, value)| {
                        let _lease = &lease;
                        Ok((key, value.read()?.ok_or("deleted runtime row")?))
                    }),
            ),
            Err(error) => Box::new(std::iter::once(Err(error))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SledStore;

    #[test]
    fn legacy_console_scan_bounds_every_batch_and_keeps_the_original_last_key() {
        let db = sled::Config::new().temporary(true).open().unwrap();
        let raw = db.open_tree("ex:legacy").unwrap();
        raw.insert(b"k", b"first").unwrap();
        for sequence in 0..180u64 {
            let mut key = b"k".to_vec();
            key.extend((sequence * 100_000).to_be_bytes());
            raw.insert(key, b"line\n").unwrap();
        }
        let expected: Vec<_> = raw.iter().map(|row| row.unwrap().0.to_vec()).collect();
        let tree = RuntimeTree::from(raw.clone());
        let scan = tree.console_page_scan().unwrap();
        raw.insert(b"z", b"appended later").unwrap();
        let mut prefixes = vec![Vec::new()];
        let mut keys = Vec::new();
        while let Some(batch) = scan.next_batch(&mut prefixes).unwrap() {
            assert!(batch.len() <= CONSOLE_SCAN_BATCH);
            keys.extend(batch.into_iter().map(|(key, _)| key));
        }
        assert_eq!(keys, expected);
        let lines: u64 = scan.iter().map(|page| page.unwrap().newlines).sum();
        assert_eq!(lines, 180);
    }

    #[tokio::test]
    async fn stale_recount_cannot_overwrite_an_allocation_after_the_total_returns_to_its_old_value() {
        let db = SledStore(sled::Config::new().temporary(true).open().unwrap());
        let total = |bytes: u64| Write::new(CONSOLE_QUOTA_TREE, CONSOLE_QUOTA_KEY, bytes.to_be_bytes());
        assert!(commit_console_update(&db, None, vec![total(5)]).await.unwrap());
        let stale = db.get(CONSOLE_QUOTA_TREE, CONSOLE_QUOTA_REVISION).await.unwrap();
        for bytes in [3, 5] {
            let current = db.get(CONSOLE_QUOTA_TREE, CONSOLE_QUOTA_REVISION).await.unwrap();
            assert!(commit_console_update(&db, current, vec![total(bytes)]).await.unwrap());
        }
        assert!(!commit_console_update(&db, stale, vec![total(1)]).await.unwrap());
        assert_eq!(
            db.get(CONSOLE_QUOTA_TREE, CONSOLE_QUOTA_KEY).await.unwrap().unwrap(),
            5u64.to_be_bytes()
        );
    }

    #[tokio::test]
    async fn recount_charges_pending_objects_and_counts_published_objects_once() {
        let db = SledStore(sled::Config::new().temporary(true).open().unwrap());
        let tree = "ex:keep";
        let index = format!("runtime_refs:v1:{}", hex::encode(tree));
        for (key, bytes, published) in [
            (b"a", b"published".as_slice(), true),
            (b"b", b"pending".as_slice(), false),
        ] {
            let reference = ObjectRef::identify(ObjectKind::ConsolePage, bytes);
            db.put(Write::new(
                CONSOLE_RESERVATIONS,
                console_reservation_key(tree.as_bytes(), key),
                reference.encode(),
            )).await.unwrap();
            if published {
                let mut record = vec![3];
                record.extend(reference.encode());
                record.extend(0u64.to_be_bytes());
                record.push(0);
                db.put(Write::new(&index, key, inline(&record))).await.unwrap();
            }
        }
        assert_eq!(
            retained_console_bytes(&db, LegacyConsoleRows::Enveloped).await.unwrap(),
            (b"published".len() + b"pending".len()) as u64,
        );
    }

    #[test]
    fn retained_console_quota_rejects_growth_beyond_the_persisted_limit() {
        let db = sled::Config::new().temporary(true).open().unwrap();
        db.open_tree(CONSOLE_QUOTA_TREE)
            .unwrap()
            .insert(
                CONSOLE_QUOTA_KEY,
                (MAX_RETAINED_CONSOLE_BYTES - 1).to_be_bytes().to_vec(),
            )
            .unwrap();
        let store = RuntimeStore::new(Arc::new(SledStore(db))).unwrap();
        let console = store.tree("ex:quota");

        assert_eq!(
            console.insert(0u64.to_be_bytes(), b"xx").unwrap_err(),
            RETAINED_CONSOLE_QUOTA_EXCEEDED_ERROR
        );
        assert!(console.pages().unwrap().is_empty());

        console.insert(0u64.to_be_bytes(), b"x").unwrap();
        assert_eq!(console.pages().unwrap()[0].read().unwrap(), b"x");
        assert_eq!(
            console.insert(1u64.to_be_bytes(), b"x").unwrap_err(),
            RETAINED_CONSOLE_QUOTA_EXCEEDED_ERROR
        );
    }
}
