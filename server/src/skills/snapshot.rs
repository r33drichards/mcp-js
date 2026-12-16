//! Lazy, pinned snapshot reads on the server runtime. A missing label is
//! distinct from an authorization failure and from an unreadable tree.
use super::{
    Caller, Catalog, Source,
    index::{self, Index, Node, Tree},
};
use crate::engine::{
    FsSnapshotPolicyContext,
    fs::{FsErrorKind, FsMountHandle, FsService},
    fs_labels::CaId,
    fs_mount::SessionMount,
    fs_store::FsStore,
    fs_tree::components_of,
};
use anyhow::{Result, ensure};
use std::{path::Path, sync::Arc};

pub(super) struct Cached {
    head: CaId,
    caller: blake3::Hash,
    index: Arc<Index>,
}

pub(super) struct Snapshot {
    pub head: Option<CaId>,
    pub mount: FsMountHandle,
    pub fs: FsService,
    pub index: Arc<Index>,
}

impl Snapshot {
    pub(super) async fn verify_candidate(&self, root: &str, candidate: &Index) -> Result<()> {
        use std::collections::BTreeMap;
        let mut dirs: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for (path, node) in &candidate.tree.nodes {
            let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
            dirs.entry(dir).or_default().push(name);
            let stat = self.fs.stat(&format!("{root}/{path}"), false).await?;
            ensure!(
                !stat.is_symlink && stat.is_directory == matches!(node, Node::Directory),
                "unexpected skill entry"
            );
        }
        ensure!(
            self.fs.stat(root, false).await?.is_directory,
            "invalid agent root"
        );
        for (dir, names) in dirs {
            let path = if dir.is_empty() {
                root.to_owned()
            } else {
                format!("{root}/{dir}")
            };
            ensure!(
                self.fs.readdir(&path).await? == names,
                "incomplete skill directory"
            );
        }
        Ok(())
    }
}

impl Caller {
    pub(super) fn snapshot_context(&self) -> FsSnapshotPolicyContext<'_> {
        FsSnapshotPolicyContext::new(self.session.as_deref(), Some(&self.headers))
    }
}

impl Catalog {
    // Caller holds the store's collection barrier until the index is captured
    // or the new head has been published.
    pub(super) async fn load(&self, source: &Source, caller: &Caller) -> Result<Option<Snapshot>> {
        let label = source.label.as_deref();
        let head = match label {
            Some(label) => self
                .engine
                .label_store()
                .unwrap()
                .resolve(label)
                .await
                .map_err(anyhow::Error::msg)?,
            None => source.pinned,
        };
        self.load_at(source, caller, head).await
    }

    // Only use roots resolved by the server from this source or its reflog.
    pub(super) async fn load_at(
        &self,
        source: &Source,
        caller: &Caller,
        head: Option<CaId>,
    ) -> Result<Option<Snapshot>> {
        let store = self.engine.fs_store().unwrap();
        let label = source.label.as_deref();
        if !self
            .engine
            .skill_snapshot_allowed(
                caller.snapshot_context(),
                label,
                head.map(hex::encode).as_deref(),
                None,
            )
            .await
            .map_err(anyhow::Error::msg)?
        {
            return Ok(None);
        }
        let mount = FsMountHandle::new(match head {
            Some(id) => SessionMount::pull((**store).clone(), id.into()).await?,
            None => SessionMount::empty((**store).clone()),
        });
        let fs = FsService::skills(
            self.engine.skill_fs_config().unwrap(),
            Some(caller.headers.clone()),
            mount.clone(),
        );
        let index = match head {
            Some(id) => {
                let cached = source
                    .cache
                    .lock()
                    .await
                    .as_ref()
                    .filter(|c| c.head == id && c.caller == caller.fingerprint)
                    .map(|c| c.index.clone());
                if let Some(index) = cached
                    && reauthorize(&fs, source, &index).await
                {
                    return Ok(Some(Snapshot {
                        head,
                        mount,
                        fs,
                        index,
                    }));
                }
                let tree = match scan(&fs, source, store, id).await {
                    Ok(tree) => tree,
                    Err(e) if denied(&e) => return Ok(None),
                    Err(e) => return Err(e),
                };
                let cacheable =
                    fs.can_cache() && tree.nodes.values().all(|n| !matches!(n, Node::Denied));
                let index = Arc::new(Index::build(tree, &source.prefix)?);
                if cacheable {
                    *source.cache.lock().await = Some(Cached {
                        head: id,
                        caller: caller.fingerprint,
                        index: index.clone(),
                    });
                }
                index
            }
            None => Arc::new(Index::build(Tree::default(), &source.prefix)?),
        };
        Ok(Some(Snapshot {
            head,
            mount,
            fs,
            index,
        }))
    }
}

fn denied(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<crate::engine::fs::FsError>()
        .is_some_and(|e| e.kind == FsErrorKind::PermissionDenied)
}

async fn reauthorize(fs: &FsService, source: &Source, index: &Index) -> bool {
    if fs.check_cached(&source.root, true).await.is_err() {
        return false;
    }
    for (path, node) in &index.tree.nodes {
        if fs
            .check_cached(
                &format!("{}/{path}", source.root),
                matches!(node, Node::Directory),
            )
            .await
            .is_err()
        {
            return false;
        }
    }
    true
}

async fn scan(fs: &FsService, source: &Source, store: &FsStore, id: CaId) -> Result<Tree> {
    let mut tree = Tree::default();
    let root = components_of(Path::new(&source.root));
    for depth in 1..=root.len() {
        let child = store.resolve(Some(id), &root[..depth]).await?;
        let Some(child) = child else {
            ensure!(source.kind != "agent", "missing managed subtree");
            return Ok(tree);
        };
        ensure!(
            child.file.is_none() && child.dir.is_some(),
            "invalid snapshot subtree"
        );
    }

    let mut pending = vec![String::new()];
    while let Some(relative) = pending.pop() {
        let path = if relative.is_empty() {
            source.root.clone()
        } else {
            format!("{}/{relative}", source.root)
        };
        let result: Result<Node> = async {
            let stat = fs.stat(&path, false).await?;
            ensure!(!stat.is_symlink, "skill symlink");
            if stat.is_directory {
                let children = fs.readdir(&path).await?;
                // TreeChild can represent both a file and a directory. The
                // normal POSIX-style stat API would hide one side. Also reject
                // a post-hook that silently drops a member of the manifest.
                let node = store
                    .dir_node_at(Some(id), &components_of(Path::new(&path)))
                    .await?
                    .ok_or_else(|| anyhow::anyhow!("invalid directory"))?;
                ensure!(
                    children.iter().eq(node.children.keys()),
                    "incomplete skill directory"
                );
                ensure!(
                    children.len() + pending.len() + tree.nodes.len() <= index::ENTRIES,
                    "too many skill entries"
                );
                for (name, child) in &node.children {
                    ensure!(
                        child.file.is_some() != child.dir.is_some(),
                        "file/directory conflict"
                    );
                    if let Some(f) = &child.file {
                        ensure!(
                            f.symlink.is_none()
                                && matches!(f.mode & 0o170000, 0 | 0o100000)
                                && f.size <= index::BYTES as u64,
                            "invalid skill file"
                        );
                    }
                    let key = if relative.is_empty() {
                        name.clone()
                    } else {
                        format!("{relative}/{name}")
                    };
                    index::check_path(&key)?;
                    pending.push(key);
                }
                Ok(Node::Directory)
            } else {
                ensure!(
                    stat.is_file && stat.size <= tree.remaining() as u64,
                    "invalid skill file"
                );
                Ok(Node::File(fs.read_file(&path).await?.into()))
            }
        }
        .await;
        match result {
            Ok(node) if !relative.is_empty() => tree.insert(relative, node)?,
            Ok(Node::Directory) => (),
            Ok(_) => anyhow::bail!("invalid snapshot root"),
            Err(e) if !relative.is_empty() && denied(&e) => tree.insert(relative, Node::Denied)?,
            Err(e) => return Err(e),
        }
    }
    Ok(tree)
}
