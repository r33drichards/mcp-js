use std::collections::HashSet;

use crate::engine::fs_labels::{CaId, LabelStore};
use crate::engine::fs_store::{chunk_key, Content, FsStore};
use crate::engine::fs_tree::tree_key;

#[derive(Clone, Copy, Debug)]
pub enum ReflogRetention {
    KeepAll,
    KeepLast(usize),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GcStats {
    pub roots: usize,
    pub marked: usize,
    pub deleted: usize,
}

pub async fn collect(
    store: &FsStore,
    labels: &LabelStore,
    retention: ReflogRetention,
) -> Result<GcStats, String> {
    let mut roots: HashSet<CaId> = HashSet::new();
    for (name, head) in labels.list().await? {
        roots.insert(head);
        let log = labels.log(&name).await?;
        let kept: &[_] = match retention {
            ReflogRetention::KeepAll => &log,
            ReflogRetention::KeepLast(n) => {
                let start = log.len().saturating_sub(n);
                &log[start..]
            }
        };
        for entry in kept {
            roots.insert(entry.to);
        }
    }

    let mut marked: HashSet<String> = HashSet::new();
    for root in &roots {
        mark_tree(store, root, &mut marked).await?;
    }

    let mut deleted = 0usize;
    for key in store.blobs().list().await? {
        if !is_fs_blob(&key) {
            continue;
        }
        if !marked.contains(&key) {
            store
                .blobs()
                .delete(&key)
                .await
                .map_err(|e| format!("gc delete {key}: {e}"))?;
            deleted += 1;
        }
    }

    Ok(GcStats {
        roots: roots.len(),
        marked: marked.len(),
        deleted,
    })
}

async fn mark_tree(
    store: &FsStore,
    id: &CaId,
    marked: &mut HashSet<String>,
) -> Result<(), String> {
    let mut stack: Vec<[u8; 32]> = vec![*id];
    while let Some(node_id) = stack.pop() {
        if !marked.insert(tree_key(&node_id)) {
            continue;
        }
        let node = match store.get_node(&node_id).await {
            Ok(n) => n,
            Err(_) => continue,
        };
        for child in node.children.values() {
            if let Some(entry) = &child.file {
                if let Content::Chunks(hashes) = &entry.content {
                    for h in hashes {
                        marked.insert(chunk_key(h));
                    }
                }
            }
            if let Some(d) = &child.dir {
                stack.push(*d);
            }
        }
    }
    Ok(())
}

fn is_fs_blob(key: &str) -> bool {
    key.starts_with("fschunk:") || key.starts_with("fstree:") || key.starts_with("fsmanifest:")
}
