//! Policy stays attached to the backend, including on the metadata worker and
//! each SDK retry. Raw keys, owner names, row values and credentials stay local.
use crate::service_io::ServiceIo;
use async_trait::async_trait;
use aws_sdk_s3::config::{
    ConfigBag, Intercept, RuntimeComponents, interceptors::BeforeTransmitInterceptorContextRef,
};
use mcp_metadata_store::{MetadataStore, Result, Row, Write};
use serde_json::json;
use std::sync::Arc;

#[derive(Clone, Debug)]
pub(crate) struct StorageGuard {
    service: ServiceIo,
    backend: &'static str,
    domain: &'static str,
}

fn reference(key: &[u8]) -> String {
    blake3::hash(key).to_hex().to_string()
}

impl StorageGuard {
    pub(crate) fn new(service: ServiceIo, backend: &'static str, domain: &'static str) -> Self {
        Self {
            service,
            backend,
            domain,
        }
    }

    pub(crate) fn check(&self, operation: &'static str) -> Result<()> {
        self.service.check(
            operation,
            json!({"backend":self.backend,"domain":self.domain}),
        )
    }

    pub(super) fn blob(&self, operation: &'static str, key: &str) -> Result<()> {
        self.service.check(
            operation,
            json!({
                "backend":self.backend,
                "domain":self.domain,
                "key_hash":reference(key.as_bytes()),
            }),
        )
    }

    fn row(&self, operation: &'static str, tree: &str, key: &[u8]) -> Result<()> {
        self.service.check(
            operation,
            json!({
                "backend":self.backend,
                "domain":self.domain,
                "tree_hash":reference(tree.as_bytes()),
                "key_hash":reference(key),
            }),
        )
    }
}

// The Smithy runtime calls this for every *attempt*, including pagination,
// conditional verification reads and retries internal to the SDK.
impl Intercept for StorageGuard {
    fn name(&self) -> &'static str {
        "StorageGuard"
    }

    fn read_before_signing(
        &self,
        _: &BeforeTransmitInterceptorContextRef<'_>,
        _: &RuntimeComponents,
        _: &mut ConfigBag,
    ) -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.check("storageCredentials")?;
        Ok(())
    }

    fn read_before_transmit(
        &self,
        context: &BeforeTransmitInterceptorContextRef<'_>,
        _: &RuntimeComponents,
        _: &mut ConfigBag,
    ) -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let request = context.request();
        let origin = url::Url::parse(request.uri())?
            .origin()
            .ascii_serialization();
        self.service.check(
            "storageRequest",
            json!({
                "backend":self.backend,
                "domain":self.domain,
                "method":request.method(),
                "origin":origin,
            }),
        )?;
        Ok(())
    }
}

pub(crate) async fn dynamo_client(
    service: &ServiceIo,
    domain: &'static str,
) -> Result<aws_sdk_dynamodb::Client> {
    let guard = StorageGuard::new(service.clone(), "dynamodb", domain);
    guard.check("storageCredentials")?;
    let sdk = aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await;
    let config = aws_sdk_dynamodb::config::Builder::from(&sdk)
        .interceptor(guard)
        .build();
    Ok(aws_sdk_dynamodb::Client::from_conf(config))
}

struct GuardedMetadata {
    store: Arc<dyn MetadataStore>,
    guard: StorageGuard,
}

pub(crate) fn guard_metadata(
    store: Arc<dyn MetadataStore>,
    service: ServiceIo,
    backend: &'static str,
    domain: &'static str,
) -> Arc<dyn MetadataStore> {
    Arc::new(GuardedMetadata {
        store,
        guard: StorageGuard::new(service, backend, domain),
    })
}

#[async_trait]
impl MetadataStore for GuardedMetadata {
    fn supports_linearizable_reads(&self) -> bool {
        self.store.supports_linearizable_reads()
    }
    fn provisional_conflicts(&self) -> bool {
        self.store.provisional_conflicts()
    }
    fn validate_transaction(
        &self,
        primary: &Write,
        expected: Option<&[u8]>,
        companions: &[Write],
    ) -> Result<()> {
        self.store
            .validate_transaction(primary, expected, companions)
    }

    async fn get(&self, tree: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.guard.row("metadataGet", tree, key)?;
        self.store.get(tree, key).await
    }
    async fn put(&self, write: Write) -> Result<()> {
        self.guard.row("metadataPut", &write.tree, &write.key)?;
        self.store.put(write).await
    }
    async fn delete(&self, tree: &str, key: &[u8]) -> Result<()> {
        self.guard.row("metadataDelete", tree, key)?;
        self.store.delete(tree, key).await
    }
    async fn scan(
        &self,
        tree: &str,
        prefix: &[u8],
        reverse: bool,
        limit: Option<usize>,
    ) -> Result<Vec<Row>> {
        self.guard.row("metadataScan", tree, prefix)?;
        self.store.scan(tree, prefix, reverse, limit).await
    }
    async fn compare_and_swap(
        &self,
        primary: Write,
        expected: Option<Vec<u8>>,
        companions: Vec<Write>,
    ) -> Result<bool> {
        self.guard
            .row("metadataCompareAndSwap", &primary.tree, &primary.key)?;
        // Authorize every affected row before the first mutation can happen.
        for row in &companions {
            self.guard.row("metadataPut", &row.tree, &row.key)?;
        }
        self.store
            .compare_and_swap(primary, expected, companions)
            .await
    }
    async fn generate_id(&self) -> Result<u64> {
        self.guard.check("metadataGenerateId")?;
        self.store.generate_id().await
    }
    async fn tree_names(&self) -> Result<Vec<String>> {
        self.guard.check("metadataTreeNames")?;
        self.store.tree_names().await
    }
    fn flush(&self) -> Result<()> {
        self.guard.check("metadataFlush")?;
        self.store.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        FileHeapStorage, HeapStorage, MemoryHeapStorage, WriteThroughCacheHeapStorage,
    };
    use super::*;
    use std::sync::Mutex;

    #[tokio::test]
    async fn metadata_transactions_check_every_companion_before_committing() {
        let store = Arc::new(mcp_metadata_store::SqliteStore::in_memory("fixture").unwrap());
        let service = ServiceIo::native(|input| {
            assert!(!input.to_string().contains("private"));
            Ok(Some(
                json!({"allow":input["operation"] == "metadataCompareAndSwap"}),
            ))
        })
        .unwrap();
        let checked = guard_metadata(store.clone(), service, "sqlite", "sessions");
        let row = Write::new("private-tree", b"private-key", b"private-value");
        let other = Write::new("other", b"key", b"private-content");
        assert!(
            checked
                .compare_and_swap(row.clone(), None, vec![other])
                .await
                .is_err()
        );
        assert!(store.get(&row.tree, &row.key).await.unwrap().is_none());
        assert!(
            checked
                .compare_and_swap(row.clone(), None, vec![])
                .await
                .unwrap()
        );
        assert!(checked.get(&row.tree, &row.key).await.is_err());
        assert_eq!(
            store.get(&row.tree, &row.key).await.unwrap(),
            Some(row.value)
        );
    }

    #[tokio::test]
    async fn denied_file_effects_do_not_create_directories_or_change_bytes() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("data");
        let denied = FileHeapStorage::new(&data).with_service_io(ServiceIo::default(), "heap");
        assert!(
            denied
                .put_immutable("runtime/v2/console/data", b"private")
                .await
                .is_err()
        );
        assert!(denied.put("payload", b"private").await.is_err());
        assert!(!data.exists());
        let granted = FileHeapStorage::new(&data).with_service_io(ServiceIo::for_tests(), "heap");
        granted.put("payload", b"private").await.unwrap();
        assert!(denied.get("payload").await.is_err());
        assert!(denied.get_bounded("payload", 42).await.is_err());
        assert!(denied.contains("payload").await.is_err());
        assert!(denied.list().await.is_err());
        assert!(denied.delete("payload").await.is_err());
        assert_eq!(granted.get("payload").await.unwrap(), b"private");
    }

    #[tokio::test]
    async fn cache_miss_and_repeated_reads_require_fresh_decisions() {
        let root = tempfile::tempdir().unwrap();
        let data = root.path().join("cache");
        let primary = MemoryHeapStorage::new();
        primary
            .put("private-object", b"private-payload")
            .await
            .unwrap();
        let mut cache = WriteThroughCacheHeapStorage::new(primary, &data);
        let observed = Arc::new(Mutex::new(Vec::new()));
        let calls = observed.clone();
        let service = ServiceIo::native(move |input| {
            assert!(!input.to_string().contains("private"));
            calls
                .lock()
                .unwrap()
                .push(input["operation"].as_str().unwrap().to_string());
            Ok(Some(json!({"allow":input["operation"] == "blobRead"})))
        })
        .unwrap();
        cache.cache.guard = Some(StorageGuard::new(service, "cache", "heap"));
        for _ in 0..2 {
            assert_eq!(
                cache.get("private-object").await.unwrap(),
                b"private-payload"
            );
        }
        assert!(!data.exists());
        assert_eq!(
            *observed.lock().unwrap(),
            [
                "blobRead",
                "blobRead",
                "blobWrite",
                "blobRead",
                "blobRead",
                "blobWrite"
            ]
        );
    }

    #[tokio::test]
    async fn cache_eviction_is_rechecked_before_later_fills() {
        let root = tempfile::tempdir().unwrap();
        let mut cache = WriteThroughCacheHeapStorage::with_capacity_bytes(
            MemoryHeapStorage::new(),
            root.path(),
            1,
        );
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = attempts.clone();
        let service = ServiceIo::native(move |input| {
            let allow = input["operation"] != "blobDelete"
                || count.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 2;
            Ok(Some(json!({"allow":allow})))
        })
        .unwrap();
        cache.cache.guard = Some(StorageGuard::new(service, "cache", "heap"));
        cache.put("a", b"a").await.unwrap();
        assert!(cache.put("b", b"b").await.is_err());
        assert!(cache.put("c", b"c").await.is_err());
        assert!(root.path().join("a").exists());
        assert!(!root.path().join("c").exists());
        cache.put("c", b"c").await.unwrap();
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
        assert_eq!(attempts.load(std::sync::atomic::Ordering::SeqCst), 4);
    }
}
