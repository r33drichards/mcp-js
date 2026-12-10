use server::engine::fs_chunker::{
    Chunked, MAX, SMALL_FILE_MAX, chunk_bytes, decompress, maybe_compress,
};

/// Deterministic high-entropy bytes (xorshift64) so FastCDC finds real content
/// boundaries — a periodic pattern would only ever hit the MAX-size cap.
fn pseudo_random(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed | 1;
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 24) as u8
        })
        .collect()
}

#[test]
fn small_file_is_stored_inline_not_chunked() {
    let data = b"hello world";
    match chunk_bytes(data) {
        Chunked::Inline(bytes) => assert_eq!(bytes, data),
        _ => panic!("small file should be inlined"),
    }
}

#[test]
fn boundary_file_at_threshold_is_inlined() {
    let data = vec![7u8; SMALL_FILE_MAX];
    assert!(matches!(chunk_bytes(&data), Chunked::Inline(_)));
}

#[test]
fn large_file_chunks_are_deterministic() {
    let data = pseudo_random(4 * 1024 * 1024, 0x31);
    let a = chunk_bytes(&data);
    let b = chunk_bytes(&data);
    assert_eq!(a, b, "chunking must be deterministic");
    assert!(matches!(a, Chunked::Chunks(_)));
}

#[test]
fn single_byte_edit_changes_few_chunks() {
    let mut data = pseudo_random(8 * 1024 * 1024, 0x17);
    let before = match chunk_bytes(&data) {
        Chunked::Chunks(c) => c,
        _ => panic!(),
    };
    data[4 * 1024 * 1024] ^= 0xFF; // flip one byte in the middle
    let after = match chunk_bytes(&data) {
        Chunked::Chunks(c) => c,
        _ => panic!(),
    };
    let shared = before.iter().filter(|h| after.contains(h)).count();
    assert!(
        shared >= before.len() - 3,
        "a 1-byte edit should re-store at most a few chunks, shared={shared} of {}",
        before.len()
    );
}

use server::engine::fs_store::{chunk_key, Content, Entry, FsStore, Manifest};
use server::engine::fs_tree::{tree_key, TreeChild, TreeNode};
use server::engine::heap_storage::{HeapStorage, MemoryHeapStorage};
use std::collections::BTreeMap;

#[tokio::test]
async fn identical_trees_produce_identical_manifest_ids() {
    let store = FsStore::in_memory();
    let mut a = Manifest {
        entries: BTreeMap::new(),
    };
    a.entries
        .insert("a.txt".into(), store.put_file(b"x").await.unwrap());
    a.entries
        .insert("b.txt".into(), store.put_file(b"y").await.unwrap());

    let mut b = Manifest {
        entries: BTreeMap::new(),
    };
    b.entries
        .insert("b.txt".into(), store.put_file(b"y").await.unwrap());
    b.entries
        .insert("a.txt".into(), store.put_file(b"x").await.unwrap());

    assert_eq!(
        store.put_manifest(&a).await.unwrap(),
        store.put_manifest(&b).await.unwrap(),
        "insertion order must not affect the manifest id"
    );
}

#[tokio::test]
async fn manifest_round_trips_and_reads_file_content() {
    let store = FsStore::in_memory();
    let mut m = Manifest {
        entries: BTreeMap::new(),
    };
    m.entries
        .insert("dir/f".into(), store.put_file(b"payload").await.unwrap());
    let id = store.put_manifest(&m).await.unwrap();

    let got = store.get_manifest(&id).await.unwrap();
    let entry = got.entries.get(std::path::Path::new("dir/f")).unwrap();
    assert_eq!(store.read_file(entry).await.unwrap(), b"payload");
}

#[tokio::test]
async fn large_file_round_trips_through_chunk_store() {
    let store = FsStore::in_memory();
    let data: Vec<u8> = {
        let mut s = 0x99u64 | 1;
        (0..(3 * 1024 * 1024))
            .map(|_| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                (s >> 24) as u8
            })
            .collect()
    };
    let entry = store.put_file(&data).await.unwrap();
    assert!(matches!(entry.content, Content::Chunks(_)));
    assert_eq!(entry.size, data.len() as u64);
    assert_eq!(store.read_file(&entry).await.unwrap(), data);
}

#[tokio::test]
async fn tiny_file_is_inline_entry() {
    let store = FsStore::in_memory();
    let entry: Entry = store.put_file(b"small").await.unwrap();
    assert!(matches!(entry.content, Content::Inline(_)));
}

#[tokio::test]
async fn tree_read_rejects_substituted_bytes_before_caching() {
    let blobs = MemoryHeapStorage::new();
    let store = FsStore::new(std::sync::Arc::new(blobs.clone()));
    let expected = TreeNode::default();
    let expected_bytes = bincode::serialize(&expected).unwrap();
    let id = *blake3::hash(&expected_bytes).as_bytes();
    let substituted = TreeNode {
        children: BTreeMap::from([(
            "substituted".into(),
            TreeChild {
                file: None,
                dir: Some([7; 32]),
            },
        )]),
    };
    blobs
        .put(&tree_key(&id), &bincode::serialize(&substituted).unwrap())
        .await
        .unwrap();

    let error = store.get_node(&id).await.unwrap_err();
    assert!(error.to_string().contains("content id mismatch"));

    blobs.put(&tree_key(&id), &expected_bytes).await.unwrap();
    assert_eq!(store.get_node(&id).await.unwrap().as_ref(), &expected);
}

#[tokio::test]
async fn chunk_read_verifies_plaintext_hash_and_file_size() {
    let blobs = MemoryHeapStorage::new();
    let store = FsStore::new(std::sync::Arc::new(blobs.clone()));
    let expected = b"expected chunk bytes";
    let hash = *blake3::hash(expected).as_bytes();
    let entry = Entry {
        mode: 0o644,
        size: expected.len() as u64,
        content: Content::Chunks(vec![hash]),
        symlink: None,
    };
    blobs
        .put(&chunk_key(&hash), &maybe_compress(b"substituted bytes"))
        .await
        .unwrap();

    let error = store.read_file(&entry).await.unwrap_err();
    assert!(error.to_string().contains("content id mismatch"));

    blobs
        .put(&chunk_key(&hash), &maybe_compress(expected))
        .await
        .unwrap();
    assert_eq!(store.read_file(&entry).await.unwrap(), expected);

    let wrong_size = Entry {
        size: entry.size + 1,
        ..entry
    };
    let error = store.read_file(&wrong_size).await.unwrap_err();
    assert!(error.to_string().contains("chunk data size mismatch"));
}

#[derive(Clone, Default)]
struct PrefetchProbe {
    storage: server::engine::heap_storage::MemoryHeapStorage,
    calls: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    slow: Option<String>,
    fail: Option<String>,
    fail_put: Option<String>,
    active: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    peak: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl server::engine::heap_storage::HeapStorage for PrefetchProbe {
    async fn put_immutable(&self, name: &str, data: &[u8]) -> Result<(), String> {
        if self.fail_put.as_deref() == Some(name) {
            return Err("primary rejected write".into());
        }
        self.storage.put_immutable(name, data).await
    }

    async fn put(&self, name: &str, data: &[u8]) -> Result<(), String> {
        if self.fail_put.as_deref() == Some(name) {
            return Err("primary rejected write".into());
        }
        self.storage.put(name, data).await
    }

    async fn get(&self, name: &str) -> Result<Vec<u8>, String> {
        use std::sync::atomic::Ordering::SeqCst;
        self.calls.lock().unwrap().push(name.into());
        if self.slow.as_deref() == Some(name) {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        }
        if self.fail.as_deref() == Some(name) {
            return Err("required chunk missing".into());
        }
        let active = self.active.fetch_add(1, SeqCst) + 1;
        self.peak.fetch_max(active, SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        self.active.fetch_sub(1, SeqCst);
        self.storage.get(name).await
    }

    async fn get_bounded(&self, name: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        let data = self.get(name).await?;
        if data.len() > max_bytes {
            return Err("probe object exceeds requested size limit".into());
        }
        Ok(data)
    }
}

fn test_chunk(value: u8) -> ([u8; 32], Vec<u8>) {
    let bytes = [value];
    (*blake3::hash(&bytes).as_bytes(), maybe_compress(&bytes))
}

async fn put_test_chunk(probe: &PrefetchProbe, value: u8) -> [u8; 32] {
    use server::engine::{fs_store::chunk_key, heap_storage::HeapStorage};
    let (hash, stored) = test_chunk(value);
    probe.put(&chunk_key(&hash), &stored).await.unwrap();
    hash
}

async fn chunk_manifest(store: &FsStore, hashes: Vec<[u8; 32]>) -> [u8; 32] {
    let entries = BTreeMap::from([(
        "file".into(),
        Entry {
            mode: 0o644,
            size: hashes.len() as u64,
            content: Content::Chunks(hashes),
            symlink: None,
        },
    )]);
    *store
        .put_manifest(&Manifest { entries })
        .await
        .unwrap()
        .as_bytes()
}

#[tokio::test]
async fn prefetch_keeps_a_batch_hit_resident_when_a_delayed_miss_arrives() {
    use server::engine::{
        fs_store::chunk_key,
        heap_storage::{HeapStorage, WriteThroughCacheHeapStorage},
    };
    let primary = PrefetchProbe::default();
    let ah = put_test_chunk(&primary, 1).await;
    let bh = test_chunk(2).0;
    let a = chunk_key(&ah);
    let b = chunk_key(&bh);
    let dir = tempfile::tempdir().unwrap();
    let cache = WriteThroughCacheHeapStorage::with_capacity_bytes(primary, dir.path(), 4);
    let store = FsStore::new(std::sync::Arc::new(cache.clone()));
    let root = chunk_manifest(&store, vec![ah, bh]).await;
    cache.put(&b, &test_chunk(2).1).await.unwrap();
    cache.put("unrelated", b"x").await.unwrap();

    store.prefetch(root).await.unwrap();

    assert!(cache.contains(&a).await.unwrap());
    assert!(cache.contains(&b).await.unwrap());
    assert!(!cache.contains("unrelated").await.unwrap());
}

#[tokio::test]
async fn concurrent_cold_prefetches_share_the_io_limit() {
    use std::sync::atomic::Ordering::SeqCst;
    let probe = PrefetchProbe::default();
    let store = FsStore::new(std::sync::Arc::new(probe.clone()));
    let mut hashes = Vec::new();
    for value in 0..80 {
        hashes.push(put_test_chunk(&probe, value).await);
    }
    let first = chunk_manifest(&store, hashes[..40].to_vec()).await;
    let second = chunk_manifest(&store, hashes[40..].to_vec()).await;
    let clone = store.clone();
    let (a, b) = tokio::join!(store.prefetch(first), clone.prefetch(second));
    a.unwrap();
    b.unwrap();
    assert_eq!(probe.peak.load(SeqCst), 32);
}

#[tokio::test]
async fn prefetch_reports_a_missing_chunk_without_waiting_for_an_unrelated_read() {
    use server::engine::fs_store::chunk_key;
    let hashes: Vec<_> = (1..=40).map(|value| test_chunk(value).0).collect();
    let probe = PrefetchProbe {
        slow: Some(chunk_key(&hashes[0])),
        fail: Some(chunk_key(&hashes[1])),
        ..Default::default()
    };
    for value in 3..=40 {
        put_test_chunk(&probe, value).await;
    }
    let store = FsStore::new(std::sync::Arc::new(probe));
    let root = chunk_manifest(&store, hashes).await;
    let error = tokio::time::timeout(std::time::Duration::from_secs(2), store.prefetch(root))
        .await
        .unwrap()
        .unwrap_err();
    assert!(error.to_string().contains("required chunk missing"));
}

#[tokio::test]
async fn prefetch_deduplicates_repeated_chunks_without_flushing_the_batch() {
    use server::engine::fs_store::chunk_key;
    use std::sync::atomic::Ordering::SeqCst;
    let probe = PrefetchProbe::default();
    let ah = put_test_chunk(&probe, 1).await;
    let bh = put_test_chunk(&probe, 2).await;
    let a = chunk_key(&ah);
    let b = chunk_key(&bh);
    let store = FsStore::new(std::sync::Arc::new(probe.clone()));
    let root = chunk_manifest(&store, vec![ah, ah, ah, bh]).await;

    store.prefetch(root).await.unwrap();

    let mut calls = probe.calls.lock().unwrap().clone();
    calls.sort();
    assert_eq!(calls, vec![a, b]);
    assert_eq!(probe.peak.load(SeqCst), 2);
}

#[tokio::test]
async fn cold_prefetch_processes_ready_directory_chunks_while_a_sibling_is_slow() {
    use server::engine::{fs_store::chunk_key, fs_tree::tree_key};
    let probe = PrefetchProbe::default();
    let writer = FsStore::new(std::sync::Arc::new(probe.clone()));
    let missing_hash = test_chunk(1).0;
    let missing = Entry {
        mode: 0o644,
        size: 1,
        content: Content::Chunks(vec![missing_hash]),
        symlink: None,
    };
    let inline = writer.put_file(b"inline").await.unwrap();
    let entries = BTreeMap::from([("a/file".into(), inline), ("z/file".into(), missing)]);
    let root = *writer.put_manifest(&Manifest { entries }).await.unwrap().as_bytes();
    let slow = writer.get_node(&root).await.unwrap().children["a"].dir.unwrap();
    let probe = PrefetchProbe {
        slow: Some(tree_key(&slow)),
        fail: Some(chunk_key(&missing_hash)),
        ..probe
    };
    let calls = probe.calls.clone();
    let cold = FsStore::new(std::sync::Arc::new(probe));
    let error = tokio::time::timeout(std::time::Duration::from_secs(2), cold.prefetch(root))
        .await.unwrap().unwrap_err();
    assert!(error.to_string().contains("required chunk missing"));
    assert!(calls.lock().unwrap().contains(&tree_key(&slow)));
}

#[tokio::test]
async fn rejected_primary_write_does_not_evict_a_resident_blob() {
    use server::engine::heap_storage::{HeapStorage, WriteThroughCacheHeapStorage};
    let primary = PrefetchProbe {
        fail_put: Some("rejected".into()),
        ..Default::default()
    };
    let dir = tempfile::tempdir().unwrap();
    let cache = WriteThroughCacheHeapStorage::with_capacity_bytes(primary, dir.path(), 1);
    cache.put("resident", b"x").await.unwrap();

    assert_eq!(cache.put("rejected", b"y").await.unwrap_err(), "primary rejected write");
    assert!(cache.contains("resident").await.unwrap());
    assert!(!cache.contains("rejected").await.unwrap());
}

#[tokio::test]
async fn malicious_tree_objects_are_rejected_before_decode() {
    use server::engine::{
        fs_tree::{TreeNode, tree_key},
        heap_storage::{HeapStorage, MAX_FS_TREE_BLOB_BYTES, MemoryHeapStorage},
    };
    use std::sync::Arc;

    let oversized_backend = Arc::new(MemoryHeapStorage::new());
    let oversized_id = [3; 32];
    oversized_backend
        .put(
            &tree_key(&oversized_id),
            &vec![0; MAX_FS_TREE_BLOB_BYTES + 1],
        )
        .await
        .unwrap();
    let oversized = FsStore::new(oversized_backend);
    assert!(
        oversized
            .get_node(&oversized_id)
            .await
            .unwrap_err()
            .to_string()
            .contains("size limit")
    );

    let digest_backend = Arc::new(MemoryHeapStorage::new());
    let digest_id = [4; 32];
    digest_backend
        .put(
            &tree_key(&digest_id),
            &bincode::serialize(&TreeNode::default()).unwrap(),
        )
        .await
        .unwrap();
    let digest = FsStore::new(digest_backend);
    assert!(
        digest
            .get_node(&digest_id)
            .await
            .unwrap_err()
            .to_string()
            .contains("content id mismatch")
    );
}

#[tokio::test]
async fn tree_decoder_rejects_unbounded_collection_length() {
    use server::engine::{
        fs_tree::tree_key,
        heap_storage::{HeapStorage, MemoryHeapStorage},
    };
    use std::sync::Arc;

    let encoded = u64::MAX.to_le_bytes();
    let id = *blake3::hash(&encoded).as_bytes();
    let backend = Arc::new(MemoryHeapStorage::new());
    backend.put(&tree_key(&id), &encoded).await.unwrap();
    let store = FsStore::new(backend);
    assert!(store.get_node(&id).await.is_err());
}

#[test]
fn compressed_chunk_output_is_bounded() {
    let stored = maybe_compress(&vec![0; MAX as usize + 1]);
    assert!(decompress(&stored).is_err());
}

#[tokio::test]
async fn chunk_reads_verify_digest_and_declared_file_size() {
    use server::engine::heap_storage::{HeapStorage, MemoryHeapStorage};
    use std::sync::Arc;

    let backend = Arc::new(MemoryHeapStorage::new());
    let store = FsStore::new(backend.clone());
    let payload = b"validated chunk";
    let hash = *blake3::hash(payload).as_bytes();
    backend
        .put(
            &server::engine::fs_store::chunk_key(&hash),
            &maybe_compress(payload),
        )
        .await
        .unwrap();
    let entry = Entry {
        mode: 0o644,
        size: payload.len() as u64,
        content: Content::Chunks(vec![hash]),
        symlink: None,
    };
    assert_eq!(store.read_file(&entry).await.unwrap(), payload);

    let wrong_size = Entry {
        size: entry.size + 1,
        ..entry.clone()
    };
    assert!(
        store
            .read_file(&wrong_size)
            .await
            .unwrap_err()
            .to_string()
            .contains("size mismatch")
    );

    let wrong_hash = [9; 32];
    backend
        .put(
            &server::engine::fs_store::chunk_key(&wrong_hash),
            &maybe_compress(payload),
        )
        .await
        .unwrap();
    let wrong_digest = Entry {
        content: Content::Chunks(vec![wrong_hash]),
        ..entry
    };
    assert!(
        store
            .read_file(&wrong_digest)
            .await
            .unwrap_err()
            .to_string()
            .contains("content id mismatch")
    );
}
