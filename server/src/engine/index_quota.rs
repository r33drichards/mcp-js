//! Persistent reservations shared by all writers of an owner-scoped index.
//! Charge before writing. An ambiguous or interrupted write may consume a
//! reservation, but cannot leave an unaccounted row after a restart.
use crate::owner_storage::ClusterStorage;
use mcp_metadata_store::{MetadataStore, Write};

const QUOTAS: &str = "index_quotas_v1";
const MAX_ROWS: usize = 4096;

pub(super) async fn reserve(
    db: &dyn MetadataStore,
    cluster: Option<&ClusterStorage>,
    tree: &str,
    local_prefix: &[u8],
    cluster_prefix: &str,
) -> Result<(), String> {
    let key = format!("quota:v1:{tree}");
    for _ in 0..64 {
        let current = if let Some(cluster) = cluster {
            cluster.get(&key).await?
        } else {
            db.get(QUOTAS, key.as_bytes()).await?
                .map(String::from_utf8).transpose().map_err(|e| e.to_string())?
        };
        let used = match &current {
            Some(value) => value.parse::<usize>().map_err(|_| "invalid index quota")?,
            None => match cluster {
                Some(cluster) => cluster.scan_prefix(cluster_prefix)?.len(),
                None => db.scan(tree, local_prefix, false, Some(MAX_ROWS)).await?.len(),
            },
        };
        if used >= MAX_ROWS {
            return Err(format!("{tree} row quota exceeded"));
        }
        let next = (used + 1).to_string();
        let applied = if let Some(cluster) = cluster {
            cluster.cas_with_or_forward(key.clone(), current, next, vec![]).await?
        } else {
            db.compare_and_swap(
                Write::new(QUOTAS, key.as_bytes(), next.into_bytes()),
                current.map(String::into_bytes),
                vec![],
            ).await?
        };
        if applied {
            return Ok(());
        }
    }
    Err("index quota contention".into())
}

#[tokio::test]
async fn security_regression_persistent_index_limit() {
    use mcp_metadata_store::SledStore;
    let db = SledStore(sled::Config::new().temporary(true).open().unwrap());
    db.put(Write::new(QUOTAS, b"quota:v1:test".to_vec(), (MAX_ROWS - 1).to_string().into_bytes()))
        .await.unwrap();
    let take = || reserve(&db, None, "test", b"", "test:");
    let (left, right) = tokio::join!(take(), take());
    assert_ne!(left.is_ok(), right.is_ok());
    assert!(take().await.is_err());
}
