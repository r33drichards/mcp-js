//! Guarded, owner-namespaced metadata shared by request services.
//! Policy-driven defaults must not open a database to serve ordinary reads.
use super::unavailable;
use mcp_metadata_store::MetadataStore;
use rmcp::ErrorData;
use std::sync::{Arc, OnceLock};
use tokio::sync::OnceCell;

pub(super) type Backend = Arc<dyn MetadataStore>;
type Open = dyn Fn() -> futures::future::BoxFuture<'static, Result<Backend, String>> + Send + Sync;

struct Deferred {
    portable: bool,
    open: Box<Open>,
}

#[derive(Default)]
pub(crate) struct Store {
    ready: OnceCell<Backend>,
    deferred: OnceLock<Deferred>,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyStore")
            .field("enabled", &self.available())
            .field("opened", &self.ready.initialized())
            .finish()
    }
}

impl Store {
    #[cfg(test)]
    pub(crate) fn install(&self, store: Backend) {
        let _ = self.ready.set(store);
    }

    pub(crate) fn defer(&self, portable: bool, open: Box<Open>) {
        let _ = self.deferred.set(Deferred { portable, open });
    }

    pub(super) fn available(&self) -> bool {
        self.ready.initialized() || self.deferred.get().is_some()
    }

    pub(super) async fn shared(&self) -> Result<Option<&Backend>, ErrorData> {
        // Opening a local task/event store must not change cursor format
        // halfway through an unrelated catalog traversal.
        match self.deferred.get() {
            Some(deferred) if deferred.portable => self.backend().await.map(Some),
            Some(_) => Ok(None),
            None => Ok(self.ready.get()),
        }
    }

    pub(super) async fn backend(&self) -> Result<&Backend, ErrorData> {
        if let Some(store) = self.ready.get() {
            return Ok(store);
        }
        let deferred = self.deferred.get().ok_or_else(unavailable)?;
        self.ready
            .get_or_try_init(|| (deferred.open)())
            .await
            .map_err(|_| ErrorData::internal_error("MCP proxy storage unavailable", None))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn deferred_storage_opens_once_and_keeps_local_cursors_local() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("proxy.sqlite");
        let attempts = Arc::new(AtomicUsize::new(0));
        let store = Store::default();
        assert!(!store.available());
        let count = attempts.clone();
        store.defer(
            false,
            Box::new(move || {
                let path = path.clone();
                count.fetch_add(1, Ordering::Relaxed);
                Box::pin(async move {
                    tokio::task::yield_now().await;
                    let db = mcp_metadata_store::SqliteStore::open(path, "owner").unwrap();
                    Ok(Arc::new(db) as Backend)
                })
            }),
        );
        assert!(store.available());
        assert!(store.shared().await.unwrap().is_none());
        assert_eq!(attempts.load(Ordering::Relaxed), 0);
        let (first, second) = tokio::join!(store.backend(), store.backend());
        assert!(Arc::ptr_eq(first.unwrap(), second.unwrap()));
        assert_eq!(attempts.load(Ordering::Relaxed), 1);
        assert!(store.shared().await.unwrap().is_none());
    }
}
