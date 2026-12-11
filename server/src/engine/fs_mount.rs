use crate::engine::fs_store::{Content, Entry, FsStore};
use crate::engine::fs_tree::{components_of, path_of};
use blake3::Hash;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

enum Write {
    Data(Entry),
    Whiteout,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stat {
    pub mode: u32,
    pub size: u64,
    pub is_dir: bool,
    pub symlink: Option<PathBuf>,
}

pub struct SessionMount {
    store: FsStore,
    base_id: Option<Hash>,
    upper: HashMap<PathBuf, Write>,
}

impl SessionMount {
    pub async fn pull(store: FsStore, id: Hash) -> anyhow::Result<Self> {
        Ok(Self {
            store,
            base_id: Some(id),
            upper: HashMap::new(),
        })
    }

    pub fn empty(store: FsStore) -> Self {
        Self {
            store,
            base_id: None,
            upper: HashMap::new(),
        }
    }

    pub fn base_id(&self) -> Option<Hash> {
        self.base_id
    }

    pub async fn warm(&self) -> anyhow::Result<()> {
        if let Some(id) = self.base_id {
            self.store.prefetch(*id.as_bytes()).await?;
        }
        Ok(())
    }

    fn base_root(&self) -> Option<[u8; 32]> {
        self.base_id.map(|h| *h.as_bytes())
    }

    pub fn store_handle(&self) -> FsStore {
        self.store.clone()
    }

    pub fn put_entry(&mut self, p: &Path, entry: Entry) {
        self.upper.insert(path_of(&components_of(p)), Write::Data(entry));
    }

    async fn effective(&self, comps: &[String], key: &Path) -> anyhow::Result<Option<Entry>> {
        match self.upper.get(key) {
            Some(Write::Whiteout) => Ok(None),
            Some(Write::Data(e)) => Ok(Some(e.clone())),
            None => self.store.resolve_file(self.base_root(), comps).await,
        }
    }

    pub async fn read(&self, p: &Path) -> anyhow::Result<Vec<u8>> {
        let comps = components_of(p);
        let key = path_of(&comps);
        match self.effective(&comps, &key).await? {
            Some(e) => self.store.read_file(&e).await,
            None => anyhow::bail!("ENOENT: {}", key.display()),
        }
    }

    pub async fn read_opt(&self, p: &Path) -> anyhow::Result<Option<Vec<u8>>> {
        let comps = components_of(p);
        let key = path_of(&comps);
        match self.effective(&comps, &key).await? {
            Some(e) => Ok(Some(self.store.read_file(&e).await?)),
            None => Ok(None),
        }
    }

    pub async fn write(&mut self, p: &Path, bytes: &[u8]) -> anyhow::Result<()> {
        let entry = self.store.put_file(bytes).await?;
        self.upper.insert(path_of(&components_of(p)), Write::Data(entry));
        Ok(())
    }

    pub async fn copy(&mut self, from: &Path, to: &Path) -> anyhow::Result<()> {
        let from_c = components_of(from);
        let from_k = path_of(&from_c);
        match self.effective(&from_c, &from_k).await? {
            Some(entry) => {
                self.upper.insert(path_of(&components_of(to)), Write::Data(entry));
                Ok(())
            }
            None => anyhow::bail!("ENOENT: {}", from_k.display()),
        }
    }

    pub async fn unlink(&mut self, p: &Path) -> anyhow::Result<()> {
        let comps = components_of(p);
        let key = path_of(&comps);
        if self.effective(&comps, &key).await?.is_none() {
            anyhow::bail!("ENOENT: {}", key.display());
        }
        self.upper.insert(key, Write::Whiteout);
        Ok(())
    }

    pub async fn exists(&self, p: &Path) -> bool {
        let comps = components_of(p);
        let key = path_of(&comps);
        self.effective(&comps, &key).await.ok().flatten().is_some()
            || self.is_implicit_dir(&comps, &key).await.unwrap_or(false)
    }

    pub async fn remove(&mut self, p: &Path, recursive: bool) -> anyhow::Result<()> {
        let comps = components_of(p);
        let key = path_of(&comps);
        if self.effective(&comps, &key).await?.is_some() {
            self.upper.insert(key, Write::Whiteout);
            return Ok(());
        }
        let descendants = self.live_descendants(&comps, &key).await?;
        if descendants.is_empty() {
            anyhow::bail!("ENOENT: {}", key.display());
        }
        if !recursive {
            anyhow::bail!("ENOTEMPTY: {}", key.display());
        }
        for d in descendants {
            self.upper.insert(d, Write::Whiteout);
        }
        Ok(())
    }

    pub async fn stat(&self, p: &Path) -> anyhow::Result<Stat> {
        let comps = components_of(p);
        let key = path_of(&comps);
        if let Some(e) = self.effective(&comps, &key).await? {
            return Ok(Stat {
                mode: e.mode,
                size: e.size,
                is_dir: false,
                symlink: e.symlink.clone(),
            });
        }
        if self.is_implicit_dir(&comps, &key).await? {
            return Ok(Stat {
                mode: 0o755,
                size: 0,
                is_dir: true,
                symlink: None,
            });
        }
        anyhow::bail!("ENOENT: {}", key.display())
    }

    pub async fn mkdir(&mut self, _p: &Path) -> anyhow::Result<()> {
        Ok(())
    }

    pub async fn symlink(&mut self, target: &Path, link: &Path) -> anyhow::Result<()> {
        if self.exists(link).await {
            anyhow::bail!("EEXIST: {}", link.display());
        }
        let target_bytes = target.to_string_lossy().into_owned().into_bytes();
        let entry = Entry {
            mode: 0o120777,
            size: target_bytes.len() as u64,
            content: Content::Inline(target_bytes),
            symlink: Some(target.to_path_buf()),
        };
        self.upper
            .insert(path_of(&components_of(link)), Write::Data(entry));
        Ok(())
    }

    pub async fn readlink(&self, p: &Path) -> anyhow::Result<PathBuf> {
        let comps = components_of(p);
        let key = path_of(&comps);
        match self.effective(&comps, &key).await? {
            Some(e) => match e.symlink {
                Some(t) => Ok(t),
                None => anyhow::bail!("EINVAL: {} is not a symlink", key.display()),
            },
            None => anyhow::bail!("ENOENT: {}", key.display()),
        }
    }

    pub async fn rename(&mut self, from: &Path, to: &Path) -> anyhow::Result<()> {
        let from_c = components_of(from);
        let from_k = path_of(&from_c);
        let to_c = components_of(to);
        let to_k = path_of(&to_c);
        if from_k == to_k {
            return Ok(());
        }
        if let Some(entry) = self.effective(&from_c, &from_k).await? {
            self.upper.insert(to_k, Write::Data(entry));
            self.upper.insert(from_k, Write::Whiteout);
            return Ok(());
        }
        if child_suffix(&from_k, &to_k).is_some() {
            anyhow::bail!("EINVAL: cannot rename {} into its own subtree", from_k.display());
        }
        if child_suffix(&to_k, &from_k).is_some() {
            anyhow::bail!(
                "ENOTEMPTY: cannot rename {} onto its ancestor {}",
                from_k.display(),
                to_k.display()
            );
        }
        let srcs = self.live_descendants(&from_c, &from_k).await?;
        if srcs.is_empty() {
            anyhow::bail!("ENOENT: {}", from_k.display());
        }
        for d in srcs {
            let rest = match child_suffix(&from_k, &d) {
                Some(r) => r,
                None => continue,
            };
            let d_comps = components_of(&d);
            if let Some(entry) = self.effective(&d_comps, &d).await? {
                self.upper.insert(to_k.join(&rest), Write::Data(entry));
                self.upper.insert(d, Write::Whiteout);
            }
        }
        Ok(())
    }

    pub async fn readdir(&self, dir: &Path) -> anyhow::Result<Vec<String>> {
        let dir_c = components_of(dir);
        let dir_k = path_of(&dir_c);
        let mut names: BTreeSet<String> = BTreeSet::new();

        if let Some(node) = self.store.dir_node_at(self.base_root(), &dir_c).await? {
            for name in node.children.keys() {
                let mut child_c = dir_c.clone();
                child_c.push(name.clone());
                let child_k = path_of(&child_c);
                if self.effective(&child_c, &child_k).await?.is_some()
                    || self.is_implicit_dir(&child_c, &child_k).await?
                {
                    names.insert(name.clone());
                }
            }
        }

        for (k, w) in &self.upper {
            if let Write::Data(_) = w {
                if let Some(rest) = child_suffix(&dir_k, k) {
                    if let Some(first) = rest.components().next() {
                        names.insert(first.as_os_str().to_string_lossy().to_string());
                    }
                }
            }
        }

        if names.is_empty() {
            if dir_c.is_empty() {
                return Ok(Vec::new());
            }
            anyhow::bail!("ENOENT: {}", dir_k.display());
        }
        Ok(names.into_iter().collect())
    }

    pub async fn push(&self) -> anyhow::Result<Hash> {
        let mut changes: Vec<(Vec<String>, Option<Entry>)> = Vec::with_capacity(self.upper.len());
        for (path, w) in &self.upper {
            let comps = components_of(path);
            match w {
                Write::Data(e) => changes.push((comps, Some(e.clone()))),
                Write::Whiteout => changes.push((comps, None)),
            }
        }
        let root = self.store.build_root(self.base_root(), changes).await?;
        Ok(Hash::from_bytes(root))
    }

    async fn is_implicit_dir(&self, dir_comps: &[String], dir_key: &Path) -> anyhow::Result<bool> {
        if self
            .upper
            .iter()
            .any(|(k, w)| matches!(w, Write::Data(_)) && child_suffix(dir_key, k).is_some())
        {
            return Ok(true);
        }
        let has_white = self
            .upper
            .iter()
            .any(|(k, w)| matches!(w, Write::Whiteout) && child_suffix(dir_key, k).is_some());
        if !has_white {
            return Ok(self
                .store
                .dir_node_at(self.base_root(), dir_comps)
                .await?
                .map(|n| !n.children.is_empty())
                .unwrap_or(false));
        }
        for bp in self.store.list_subtree(self.base_root(), dir_comps).await? {
            let key = path_of(&bp);
            if !matches!(self.upper.get(&key), Some(Write::Whiteout)) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn live_descendants(
        &self,
        dir_comps: &[String],
        dir_key: &Path,
    ) -> anyhow::Result<BTreeSet<PathBuf>> {
        let mut set: BTreeSet<PathBuf> = BTreeSet::new();
        for bp in self.store.list_subtree(self.base_root(), dir_comps).await? {
            let key = path_of(&bp);
            if !matches!(self.upper.get(&key), Some(Write::Whiteout)) {
                set.insert(key);
            }
        }
        for (k, w) in &self.upper {
            if let Write::Data(_) = w {
                if child_suffix(dir_key, k).is_some() {
                    set.insert(k.clone());
                }
            }
        }
        Ok(set)
    }
}

fn child_suffix(dir: &Path, path: &Path) -> Option<PathBuf> {
    if dir.as_os_str().is_empty() {
        if path.as_os_str().is_empty() {
            return None;
        }
        return Some(path.to_path_buf());
    }
    path.strip_prefix(dir).ok().and_then(|rest| {
        if rest.as_os_str().is_empty() {
            None
        } else {
            Some(rest.to_path_buf())
        }
    })
}
