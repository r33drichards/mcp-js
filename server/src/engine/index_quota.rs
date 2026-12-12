//! Persistent reservations shared by all writers of an owner-scoped index.
//! Charge before writing. An ambiguous or interrupted write may consume a
//! reservation, but cannot leave an unaccounted row after a restart.

use mcp_metadata_store::{MetadataStore, Write};

const QUOTAS: &str = "index_quotas_v1";
const MAX_ROWS: usize = 4096;

pub(super) async fn reserve(
    db: &dyn MetadataStore,
    tree: &str,
    local_prefix: &[u8],
) -> Result<(), String> {
    let key = format!("quota:v1:{tree}");
    for _ in 0..64 {
        let current = db.get(QUOTAS, key.as_bytes()).await?;
        let used = match &current {
            Some(value) => std::str::from_utf8(value).map_err(|_| "invalid index quota")?
                .parse::<usize>().map_err(|_| "invalid index quota")?,
            None => db.scan(tree, local_prefix, false, Some(MAX_ROWS)).await?.len(),
        };
        if used >= MAX_ROWS {
            return Err(format!("{tree} row quota exceeded"));
        }
        let next = (used + 1).to_string();
        let applied = db.compare_and_swap(
            Write::new(QUOTAS, key.as_bytes(), next.into_bytes()),
            current,
            vec![],
        ).await?;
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
    let take = || reserve(&db, "test", b"");
    let (left, right) = tokio::join!(take(), take());
    assert_ne!(left.is_ok(), right.is_ok());
    assert!(take().await.is_err());
}
