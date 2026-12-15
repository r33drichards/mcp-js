#[path = "support/approval.rs"]
mod approval;
use mcp_metadata_store::{
    RuntimeStore, SledStore,
    blob::BlobStorage,
    content::{ObjectKind, ObjectRef},
};
use server::engine::{
    console::{
        BLOB_PAGE_SIZE, CONSOLE_TRUNCATION_MARKER, ConsoleLogState, MAX_CONSOLE_OUTPUT_BYTES,
    },
    execution::{ExecutionRegistry, MAX_CONSOLE_OUTPUT_PAGE_BYTES, MAX_CONSOLE_OUTPUT_PAGE_LINES},
    heap_storage::{FileHeapStorage, MemoryHeapStorage, WriteThroughCacheHeapStorage},
};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
#[derive(Default)]
struct Counting {
    inner: MemoryHeapStorage,
    gets: AtomicUsize,
    puts: AtomicUsize,
}
#[async_trait::async_trait]
impl BlobStorage for Counting {
    async fn put(&self, k: &str, v: &[u8]) -> Result<(), String> {
        self.inner.put(k, v).await
    }
    async fn get(&self, k: &str) -> Result<Vec<u8>, String> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        self.inner.get(k).await
    }
    async fn put_immutable(&self, k: &str, v: &[u8]) -> Result<(), String> {
        self.puts.fetch_add(1, Ordering::SeqCst);
        self.inner.put_immutable(k, v).await
    }
}
fn registry(blobs: Arc<Counting>) -> ExecutionRegistry {
    ExecutionRegistry::from_store(Arc::new(SledStore(
        sled::Config::new().temporary(true).open().unwrap(),
    )))
    .unwrap()
    .with_blobs(blobs)
}
#[tokio::test]
async fn console_batches_one_megabyte_into_four_blob_writes() {
    let blobs = Arc::new(Counting::default());
    let registry = registry(blobs.clone());
    let tree = registry.register("batch").unwrap();
    let state = ConsoleLogState::new(tree);
    state.write(&vec![b'x'; 1024 * 1024]);
    state.flush().unwrap();
    assert_eq!(BLOB_PAGE_SIZE, 256 * 1024);
    assert_eq!(blobs.puts.load(Ordering::SeqCst), 4);
    let result = registry
        .get_console_output("batch", None, None, Some(0), Some(16))
        .unwrap();
    assert_eq!(result.data, "x".repeat(16));
    assert_eq!(result.total_bytes, 1024 * 1024);
    assert_eq!(blobs.gets.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn console_capture_stops_at_the_per_execution_byte_budget() {
    let blobs = Arc::new(Counting::default());
    let registry = registry(blobs);
    let tree = registry.register("bounded").unwrap();
    let state = ConsoleLogState::new(tree);

    state.write(&vec![b'x'; MAX_CONSOLE_OUTPUT_BYTES + 1024]);
    state.write(b"ignored after truncation");
    state.flush().unwrap();

    let marker_start = MAX_CONSOLE_OUTPUT_BYTES - CONSOLE_TRUNCATION_MARKER.len();
    let marker = registry
        .get_console_output(
            "bounded",
            None,
            None,
            Some(marker_start as u64),
            Some(CONSOLE_TRUNCATION_MARKER.len() as u64),
        )
        .unwrap();
    assert_eq!(marker.total_bytes, MAX_CONSOLE_OUTPUT_BYTES as u64);
    assert_eq!(marker.data.as_bytes(), CONSOLE_TRUNCATION_MARKER);
    assert!(!marker.has_more);
}

#[tokio::test]
async fn console_reads_cap_caller_selected_byte_and_line_limits() {
    let blobs = Arc::new(Counting::default());
    let registry = registry(blobs);
    let bytes_tree = registry.register("bounded-bytes").unwrap();
    bytes_tree
        .insert(
            0u64.to_be_bytes(),
            vec![b'x'; MAX_CONSOLE_OUTPUT_PAGE_BYTES as usize + 1],
        )
        .unwrap();

    let bytes = registry
        .get_console_output("bounded-bytes", None, None, Some(0), Some(u64::MAX))
        .unwrap();
    assert_eq!(bytes.data.len(), MAX_CONSOLE_OUTPUT_PAGE_BYTES as usize);
    assert!(bytes.has_more);
    assert!(
        registry
            .get_console_output("bounded-bytes", Some(1), Some(u64::MAX), None, None)
            .unwrap_err()
            .contains("use byte_offset pagination")
    );

    let lines_tree = registry.register("bounded-lines").unwrap();
    let lines = "x\n".repeat(MAX_CONSOLE_OUTPUT_PAGE_LINES as usize + 1);
    lines_tree.insert(0u64.to_be_bytes(), lines).unwrap();
    let page = registry
        .get_console_output("bounded-lines", Some(1), Some(u64::MAX), None, None)
        .unwrap();
    assert_eq!(page.end_line, MAX_CONSOLE_OUTPUT_PAGE_LINES);
    assert!(page.has_more);
}

#[test]
fn pagination_over_legacy_pages_preserves_totals_and_offsets() {
    let db = sled::Config::new().temporary(true).open().unwrap();
    let raw = db.open_tree("ex:legacy-pages").unwrap();
    for index in 0..350u64 {
        raw.insert(index.to_be_bytes(), format!("row {index:03}\n").as_bytes()).unwrap();
    }
    let registry = ExecutionRegistry::from_db(db).unwrap();
    let page = registry.get_console_output("legacy-pages", Some(256), Some(3), None, None).unwrap();
    assert_eq!(page.data, "row 255\nrow 256\nrow 257");
    assert_eq!((page.total_lines, page.total_bytes), (350, 2800));
    assert_eq!((page.start_byte, page.next_byte_offset), (2040, 2064));
    assert!(page.has_more);
    let tail = registry.get_console_output("legacy-pages", None, None, Some(2792), Some(8)).unwrap();
    assert_eq!(tail.data, "row 349\n");
    assert!(!tail.has_more);
}

#[test]
fn host_owned_quota_keeps_existing_raw_console_pages_readable() {
    let db = sled::Config::new().temporary(true).open().unwrap();
    db.open_tree("ex:legacy")
        .unwrap()
        .insert(0u64.to_be_bytes(), b"legacy raw page\n")
        .unwrap();

    db.open_tree("ex:control")
        .unwrap()
        .insert(0u64.to_be_bytes(), &[2, 1, 0])
        .unwrap();
    let registry = ExecutionRegistry::from_db(db.clone()).unwrap();
    let tree = registry.register("new").unwrap();
    tree.insert(0u64.to_be_bytes(), b"new").unwrap();
    registry.write_console_page("new", 0, b"new").unwrap();
    let total = db
        .open_tree("__runtime_console_quota:v1")
        .unwrap()
        .get(b"retained_bytes")
        .unwrap()
        .unwrap();
    assert_eq!(
        u64::from_be_bytes(total.as_ref().try_into().unwrap()),
        b"legacy raw page\n".len() as u64 + 3 + 3
    );
    let page = registry
        .get_console_output("legacy", Some(1), Some(1), None, None)
        .unwrap();
    assert_eq!(page.data, "legacy raw page");
}

#[tokio::test]
async fn full_console_quota_preserves_worker_results() {
    use mcp_metadata_store::runtime_tree::MAX_RETAINED_CONSOLE_BYTES;
    use server::engine::{Engine, execution_worker::ExecutionWorkerConfig};

    let data = tempfile::tempdir().unwrap();
    let db = sled::Config::new().temporary(true).open().unwrap();
    db.open_tree("__runtime_console_quota:v1")
        .unwrap()
        .insert(b"retained_bytes", &MAX_RETAINED_CONSOLE_BYTES.to_be_bytes())
        .unwrap();
    let registry = Arc::new(ExecutionRegistry::from_db(db).unwrap());
    let engine = Engine::new_stateless(16 * 1024 * 1024, 30, 1)
        .with_execution_registry(registry.clone())
        .with_io_hooks(approval::io())
        .with_execution_worker(ExecutionWorkerConfig::new(
            env!("CARGO_BIN_EXE_server"),
            vec!["--policies-json".to_string(), approval::cli()],
            data.path().join("workers"),
        ).with_service_io(approval::service()));
    let id = engine
        .run_js("console.log('ordinary log'); artifact('answer', 'text/plain', String(6 * 7));")
        .execute()
        .await
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let result = engine.get_execution(id.clone()).unwrap();
            if !matches!(result.status.as_str(), "pending" | "running") {
                break result;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(result.status, "completed", "{result:?}");
    assert_eq!(engine.get_artifact("answer").unwrap().bytes, b"42");
    assert_eq!(
        registry
            .get_console_output(&id, None, None, Some(0), Some(16))
            .unwrap()
            .total_bytes,
        0
    );
}

#[tokio::test]
async fn early_console_windows_do_not_fetch_missing_later_objects() {
    let blobs = Arc::new(Counting::default());
    let registry = registry(blobs.clone());
    let tree = registry.register("pages").unwrap();
    tree.insert(0u64.to_be_bytes(), b"first\nsecond\n").unwrap();
    let later = b"later\n".repeat(50_000);
    tree.insert(1u64.to_be_bytes(), &later).unwrap();
    blobs
        .inner
        .delete(&ObjectRef::identify(ObjectKind::ConsolePage, &later).key())
        .await
        .unwrap();
    let bytes = registry
        .get_console_output("pages", None, None, Some(0), Some(5))
        .unwrap();
    assert_eq!(bytes.data, "first");
    assert_eq!(bytes.total_lines, 50_002);
    assert_eq!(blobs.gets.load(Ordering::SeqCst), 1);
    let lines = registry
        .get_console_output("pages", Some(1), Some(1), None, None)
        .unwrap();
    assert_eq!(lines.data, "first");
    assert_eq!(lines.end_byte, 6);
    assert_eq!(blobs.gets.load(Ordering::SeqCst), 2);
}
#[tokio::test]
async fn console_windows_cross_pages_and_preserve_line_coordinates() {
    let blobs = Arc::new(Counting::default());
    let registry = registry(blobs.clone());
    let tree = registry.register("cross").unwrap();
    tree.insert(0u64.to_be_bytes(), b"alpha\nbe").unwrap();
    tree.insert(1u64.to_be_bytes(), b"ta\ngamma\n").unwrap();
    let line = registry
        .get_console_output("cross", Some(2), Some(1), None, None)
        .unwrap();
    assert_eq!(line.data, "beta");
    assert_eq!((line.start_byte, line.end_byte), (6, 11));
    assert_eq!((line.start_line, line.end_line), (2, 2));
    assert!(line.has_more);
    let bytes = registry
        .get_console_output("cross", None, None, Some(8), Some(4))
        .unwrap();
    assert_eq!(bytes.data, "ta\ng");
    assert_eq!((bytes.start_line, bytes.end_line), (2, 3));
    assert_eq!(
        registry
            .get_console_output("cross", None, None, Some(u64::MAX), Some(u64::MAX))
            .unwrap()
            .data,
        ""
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_cached_immutable_rewrites_never_expose_partial_bytes() {
    let root = tempfile::tempdir().unwrap();
    let store = Arc::new(WriteThroughCacheHeapStorage::new(
        MemoryHeapStorage::new(),
        root.path(),
    ));
    let bytes = Arc::new(vec![42; 1024 * 1024]);
    store
        .put_immutable("objects/content", &bytes)
        .await
        .unwrap();
    let done = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicUsize::new(0));
    let reader = {
        let store = store.clone();
        let bytes = bytes.clone();
        let done = done.clone();
        let reads = reads.clone();
        tokio::spawn(async move {
            while !done.load(Ordering::SeqCst) {
                assert_eq!(store.get("objects/content").await.unwrap(), *bytes);
                reads.fetch_add(1, Ordering::SeqCst);
                tokio::task::yield_now().await;
            }
        })
    };
    for _ in 0..30 {
        store
            .put_immutable("objects/content", &bytes)
            .await
            .unwrap();
        tokio::task::yield_now().await;
    }
    done.store(true, Ordering::SeqCst);
    reader.await.unwrap();
    assert!(reads.load(Ordering::SeqCst) > 0);
}
#[cfg(unix)]
#[tokio::test]
async fn writable_blob_root_does_not_require_read_access_to_existing_ancestors() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let ancestor = root.path().join("search-only");
    let directory = ancestor.join("writable");
    std::fs::create_dir_all(&directory).unwrap();
    struct Restore(std::path::PathBuf);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
        }
    }
    let _restore = Restore(ancestor.clone());
    std::fs::set_permissions(&ancestor, std::fs::Permissions::from_mode(0o111)).unwrap();
    assert!(
        std::fs::read_dir(&ancestor).is_err(),
        "test must run without directory read privilege"
    );
    let store = FileHeapStorage::new(directory);
    store
        .put_immutable("objects/new/content", b"durable")
        .await
        .unwrap();
    assert_eq!(store.get("objects/new/content").await.unwrap(), b"durable");
}
#[path = "support/s3.rs"]
mod s3;
#[tokio::test]
async fn stalled_s3_put_does_not_block_an_unrelated_metadata_request() {
    let fixture = s3::S3::start().await;
    fixture.objects.hold_put.store(true, Ordering::SeqCst);
    let endpoint = fixture.endpoint.clone();
    let store = RuntimeStore::from_factory(async move {
        let config = aws_sdk_s3::config::Builder::new()
            .behavior_version(aws_config::BehaviorVersion::latest())
            .region(aws_sdk_s3::config::Region::new("us-east-1"))
            .credentials_provider(aws_sdk_s3::config::Credentials::new(
                "test", "test", None, None, "test",
            ))
            .endpoint_url(endpoint)
            .force_path_style(true)
            .build();
        let backend = server::engine::heap_storage::S3HeapStorage::from_client(
            "runtime-test",
            aws_sdk_s3::Client::from_conf(config),
        );
        Ok((
            Arc::new(SledStore(
                sled::Config::new().temporary(true).open().unwrap(),
            )) as Arc<dyn mcp_metadata_store::MetadataStore>,
            Some(Arc::new(backend) as Arc<dyn BlobStorage>),
        ))
    })
    .unwrap();
    store
        .tree("execution_records")
        .insert(b"status", b"ready")
        .unwrap();
    let writer = {
        let page = store.tree("ex:slow-s3");
        tokio::task::spawn_blocking(move || page.insert(b"key", b"payload"))
    };
    tokio::time::timeout(Duration::from_secs(3), async {
        while fixture.objects.put_started.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await
        }
    })
    .await
    .unwrap();
    let status = store.tree("execution_records").get(b"status");
    fixture.objects.hold_put.store(false, Ordering::SeqCst);
    assert_eq!(status.unwrap(), Some(b"ready".to_vec()));
    writer.await.unwrap().unwrap();
}

#[cfg(unix)]
fn local_store(root: &std::path::Path) -> RuntimeStore {
    RuntimeStore::new(Arc::new(SledStore(
        sled::Config::new().temporary(true).open().unwrap(),
    )))
    .unwrap()
    .with_blobs(Arc::new(FileHeapStorage::new(root.to_path_buf())))
}

#[cfg(unix)]
#[test]
fn local_collection_reclaims_overwrites_but_respects_readers_and_age() {
    use server::engine::artifacts::ArtifactStore;
    let root = tempfile::tempdir().unwrap();
    let store = local_store(root.path());
    let tree = store.tree("artifacts");
    let artifacts = ArtifactStore::new(tree.clone());
    artifacts.put("result", "text/plain", b"old", None).unwrap();
    let lease = tree.read_lease().unwrap();
    let old = tree.get_with_object(b"result").unwrap().unwrap().1.unwrap();
    artifacts.put("result", "text/plain", b"new", None).unwrap();
    assert!(
        RuntimeStore::collect_runtime_objects(&[store.clone()], Duration::ZERO)
            .unwrap_err()
            .contains("busy")
    );
    assert_eq!(tree.get_object(old.clone()).unwrap(), b"old");
    drop(lease);
    let old_file = std::fs::File::open(root.path().join(old.key())).unwrap();
    let now = std::time::SystemTime::now();
    old_file.set_modified(now + Duration::from_secs(3600)).unwrap();
    assert!(RuntimeStore::collect_runtime_objects(&[store.clone()], Duration::ZERO)
        .unwrap_err().contains("dated in the future"));
    old_file.set_modified(now).unwrap();
    assert_eq!(
        RuntimeStore::collect_runtime_objects(&[store.clone()], Duration::from_secs(3600)).unwrap(),
        0
    );
    assert_eq!(
        RuntimeStore::collect_runtime_objects(&[store.clone()], Duration::ZERO).unwrap(),
        1
    );
    assert!(!root.path().join(old.key()).exists());
    assert_eq!(artifacts.get("result").unwrap().unwrap().bytes, b"new");
    assert_eq!(
        RuntimeStore::collect_runtime_objects(&[store], Duration::ZERO).unwrap(),
        0
    );
}

#[cfg(unix)]
#[test]
fn local_collection_requires_every_metadata_owner_and_retains_shared_objects() {
    use server::engine::artifacts::ArtifactStore;
    let root = tempfile::tempdir().unwrap();
    let a = local_store(root.path());
    let b = local_store(root.path());
    let aa = ArtifactStore::new(a.tree("artifacts"));
    let bb = ArtifactStore::new(b.tree("artifacts"));
    aa.put("a", "text/plain", b"shared", None).unwrap();
    bb.put("b", "text/plain", b"shared", None).unwrap();
    aa.put("a", "text/plain", b"replacement a", None).unwrap();
    let error = RuntimeStore::collect_runtime_objects(&[a.clone()], Duration::ZERO).unwrap_err();
    assert!(error.contains("all registered metadata owners"), "{error}");
    assert_eq!(
        RuntimeStore::collect_runtime_objects(&[a.clone(), b.clone()], Duration::ZERO).unwrap(),
        0
    );
    assert_eq!(bb.get("b").unwrap().unwrap().bytes, b"shared");
    bb.put("b", "text/plain", b"replacement b", None).unwrap();
    assert_eq!(
        RuntimeStore::collect_runtime_objects(&[a, b], Duration::ZERO).unwrap(),
        1
    );
}

#[cfg(unix)]
#[tokio::test]
async fn local_collection_refuses_unmanaged_objects() {
    use server::engine::artifacts::ArtifactStore;
    let root = tempfile::tempdir().unwrap();
    let raw = FileHeapStorage::new(root.path().to_path_buf());
    let reference = ObjectRef::identify(ObjectKind::Artifact, b"unknown owner");
    raw.put_immutable(&reference.key(), b"unknown owner")
        .await
        .unwrap();
    let store = local_store(root.path());
    ArtifactStore::new(store.tree("artifacts"))
        .put("a", "text/plain", b"managed", None)
        .unwrap();
    assert!(
        RuntimeStore::collect_runtime_objects(&[store], Duration::ZERO)
            .unwrap_err()
            .contains("unmanaged")
    );
    assert_eq!(raw.get(&reference.key()).await.unwrap(), b"unknown owner");
    assert!(raw.list().await.unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn console_page_snapshots_pin_objects_until_readers_finish() {
    let root = tempfile::tempdir().unwrap();
    let store = local_store(root.path());
    let tree = store.tree("ex:pin");
    tree.insert(b"page", b"old page").unwrap();
    let pages = tree.pages().unwrap();
    tree.insert(b"page", b"new page").unwrap();
    assert!(
        RuntimeStore::collect_runtime_objects(&[store.clone()], Duration::ZERO)
            .unwrap_err()
            .contains("busy")
    );
    assert_eq!(pages[0].read().unwrap(), b"old page");
    drop(pages);
    let iter = tree.iter();
    assert!(
        RuntimeStore::collect_runtime_objects(&[store.clone()], Duration::ZERO)
            .unwrap_err()
            .contains("busy")
    );
    drop(iter);
    assert_eq!(
        RuntimeStore::collect_runtime_objects(&[store], Duration::ZERO).unwrap(),
        1
    );
}

struct FailingBlob;
#[async_trait::async_trait]
impl BlobStorage for FailingBlob {
    async fn put(&self, _: &str, _: &[u8]) -> Result<(), String> {
        Err("injected publication failure".into())
    }
    async fn get(&self, _: &str) -> Result<Vec<u8>, String> {
        Err("missing".into())
    }
    async fn put_immutable(&self, _: &str, _: &[u8]) -> Result<(), String> {
        Err("injected publication failure".into())
    }
}
#[test]
fn console_flush_surfaces_blob_failures_without_publishing_pages() {
    let db = sled::Config::new().temporary(true).open().unwrap();
    let store = RuntimeStore::new(Arc::new(SledStore(db.clone())))
        .unwrap()
        .with_blobs(Arc::new(FailingBlob));
    let tree = store.tree("ex:failed");
    let state = ConsoleLogState::new(tree.clone());
    state.write(b"tail buffered until execution ends");
    assert!(
        state
            .flush()
            .unwrap_err()
            .contains("injected publication failure")
    );
    assert!(tree.pages().unwrap().is_empty());
    state.write(&vec![b'x'; BLOB_PAGE_SIZE]);
    assert!(
        state
            .flush()
            .unwrap_err()
            .contains("injected publication failure")
    );
    assert!(tree.pages().unwrap().is_empty());
    // A retry of an ambiguously failed external blob write reuses its reservation.
    let tail = b"tail buffered until execution ends";
    assert!(
        tree.insert(0u64.to_be_bytes(), tail)
            .unwrap_err()
            .contains("injected publication failure")
    );
    let total = db
        .open_tree("__runtime_console_quota:v1")
        .unwrap()
        .get(b"retained_bytes")
        .unwrap()
        .unwrap();
    assert_eq!(
        u64::from_be_bytes(total.as_ref().try_into().unwrap()),
        tail.len() as u64
    );
}

#[cfg(unix)]
#[test]
fn sqlite_runtime_collection_retains_the_current_artifact_after_restart() {
    use server::engine::artifacts::ArtifactStore;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("blobs");
    let open = || {
        RuntimeStore::new(Arc::new(
            mcp_metadata_store::SqliteStore::open(dir.path().join("metadata.sqlite"), "runtime")
                .unwrap(),
        ))
        .unwrap()
        .with_blobs(Arc::new(FileHeapStorage::new(root.clone())))
    };
    {
        let store = open();
        let artifacts = ArtifactStore::new(store.tree("artifacts"));
        artifacts.put("key", "text/plain", b"before", None).unwrap();
        artifacts.put("key", "text/plain", b"after", None).unwrap();
    }
    let store = open();
    assert_eq!(
        RuntimeStore::collect_runtime_objects(&[store.clone()], Duration::ZERO).unwrap(),
        1
    );
    assert_eq!(
        ArtifactStore::new(store.tree("artifacts"))
            .get("key")
            .unwrap()
            .unwrap()
            .bytes,
        b"after"
    );
}

#[cfg(unix)]
#[test]
fn local_collection_refuses_a_symlinked_runtime_directory() {
    use server::engine::artifacts::ArtifactStore;
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let store = local_store(root.path());
    ArtifactStore::new(store.tree("artifacts"))
        .put("a", "text/plain", b"current", None)
        .unwrap();
    std::fs::rename(
        root.path().join("runtime"),
        root.path().join("saved-runtime"),
    )
    .unwrap();
    let orphan = ObjectRef::identify(ObjectKind::Artifact, b"outside");
    let path = outside
        .path()
        .join("v2/artifact")
        .join(orphan.key().rsplit('/').next().unwrap());
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"outside").unwrap();
    std::os::unix::fs::symlink(outside.path(), root.path().join("runtime")).unwrap();
    assert!(
        RuntimeStore::collect_runtime_objects(&[store], Duration::ZERO)
            .unwrap_err()
            .contains("symlink")
    );
    assert_eq!(std::fs::read(path).unwrap(), b"outside");
}
