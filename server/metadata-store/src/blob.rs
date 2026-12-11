use async_trait::async_trait;
use std::{collections::BTreeSet, sync::Arc, time::Duration};
pub trait BlobLease: Send + Sync {}
impl<T: Send + Sync> BlobLease for T {}

#[async_trait]
pub trait BlobStaging: Send + Sync {
    fn reserve(&mut self, names: &[String]);
    async fn warm(&self, name: &str) -> Result<(), String>;
}

#[async_trait]
pub trait BlobStorage: Send + Sync + 'static {
    async fn put(&self, name: &str, data: &[u8]) -> Result<(), String>;
    async fn get(&self, name: &str) -> Result<Vec<u8>, String>;

    async fn get_bounded(&self, _name: &str, _max_bytes: usize) -> Result<Vec<u8>, String> {
        Err("bounded blob reads are unsupported by this backend".into())
    }

    fn runtime_gc_identity(&self) -> Option<Vec<u8>> {
        None
    }
    fn runtime_scope(&self, _owner: &str) -> Result<Arc<dyn BlobStorage>, String> {
        Err("runtime collection is unsupported".into())
    }
    fn runtime_read_lease(&self) -> Result<Arc<dyn BlobLease>, String> {
        Ok(Arc::new(()))
    }
    fn collect_runtime_objects(
        &self,
        _owners: &BTreeSet<String>,
        _minimum_age: Duration,
        _roots: &mut dyn FnMut() -> Result<BTreeSet<String>, String>,
    ) -> Result<usize, String> {
        Err("runtime collection is unsupported for this backend".into())
    }

    async fn put_immutable(&self, _name: &str, _data: &[u8]) -> Result<(), String> {
        Err("immutable object writes are unsupported by this backend".into())
    }

    async fn list(&self) -> Result<Vec<String>, String> {
        Err("list is not supported by this storage backend".to_string())
    }

    async fn delete(&self, _name: &str) -> Result<(), String> {
        Err("delete is not supported by this storage backend".to_string())
    }

    async fn contains(&self, name: &str) -> Result<bool, String> {
        Ok(self.get(name).await.is_ok())
    }

    fn prefetch_staging(&self) -> Option<Box<dyn BlobStaging + '_>> {
        None
    }

    async fn warm(&self, name: &str) -> Result<(), String> {
        self.get(name).await.map(|_| ())
    }
}
