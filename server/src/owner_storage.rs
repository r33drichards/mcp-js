//! Storage selected by the configured, verified JWT issuer and subject.
//! Unauthenticated and embedded runtimes retain their existing key layout.
use crate::cli::{Cli, StoreKind};
use crate::cluster::ClusterNode;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Direct storage constructors are also used by the trusted host outside of
/// an engine. Runtime bootstrap attaches its immutable service policy to every
/// persistent store, including the empty (deny-all) policy.
#[derive(Clone, Debug, Default)]
pub(crate) struct StorePolicy(Option<crate::service_io::ServiceIo>);

impl StorePolicy {
    pub(crate) fn runtime(service: crate::service_io::ServiceIo) -> Self {
        Self(Some(service))
    }

    pub(crate) fn check(
        &self,
        operation: &'static str,
        metadata: serde_json::Value,
    ) -> Result<(), String> {
        match &self.0 {
            Some(service) => service.check(operation, metadata),
            None => Ok(()),
        }
    }

    pub(crate) fn service(&self) -> Option<&crate::service_io::ServiceIo> {
        self.0.as_ref()
    }
}

#[derive(Clone, Debug, Default)]
pub struct OwnerStorage {
    prefix: String,
    pub(crate) policy: StorePolicy,
}

impl OwnerStorage {
    pub fn with_service_io(mut self, service: crate::service_io::ServiceIo) -> Self {
        self.policy = StorePolicy::runtime(service);
        self
    }

    pub fn from_cli(cli: &Cli) -> Result<Self, String> {
        if cli.jwks_url.is_none() {
            return Ok(Self::default());
        }
        let issuer = cli
            .jwks_issuer
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("--jwks-url requires a non-empty --jwks-issuer")?;
        let subject = cli
            .jwks_subject
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or("--jwks-url requires a non-empty --jwks-subject")?;
        Ok(Self::for_principal(issuer, subject))
    }

    pub(crate) fn for_principal(issuer: &str, subject: &str) -> Self {
        let mut hash = blake3::Hasher::new_derive_key("mcp-js authenticated storage owner v1");
        hash.update(&(issuer.len() as u64).to_be_bytes());
        hash.update(issuer.as_bytes());
        hash.update(subject.as_bytes());
        Self {
            prefix: format!("owners/v1/{}/", hash.finalize().to_hex()),
            policy: StorePolicy::default(),
        }
    }

    pub(crate) fn key(&self, key: &str) -> String {
        format!("{}{key}", self.prefix)
    }

    pub fn directory(&self, base: &Path) -> PathBuf {
        if self.prefix.is_empty() {
            return base.to_owned();
        }
        base.join(self.prefix.trim_end_matches('/'))
    }

    pub(crate) fn metadata(&self, name: &str) -> String {
        if self.prefix.is_empty() {
            return name.to_owned();
        }
        // Keep configured DynamoDB namespaces within its 128-byte limit.
        let scoped = self.key(name);
        format!("owners-v1-{}", blake3::hash(scoped.as_bytes()).to_hex())
    }

    pub(crate) fn is_authenticated(&self) -> bool {
        !self.prefix.is_empty()
    }

    pub(crate) fn local(&self, base: &str) -> String {
        self.directory(Path::new(base))
            .to_string_lossy()
            .into_owned()
    }

    pub(crate) fn heap_dir(&self, kind: StoreKind, path: Option<&str>) -> Option<String> {
        if self.is_authenticated() && kind == StoreKind::Dir {
            return Some(self.local(path.unwrap_or(crate::sandbox::DEFAULT_HEAP_DIR)));
        }
        path.map(str::to_owned)
    }

    pub(crate) fn fs_dir(
        &self,
        kind: StoreKind,
        path: Option<&str>,
        session_dir: &str,
    ) -> Option<String> {
        if self.is_authenticated() && kind == StoreKind::Dir {
            let base = path
                .map(PathBuf::from)
                .unwrap_or_else(|| Path::new(session_dir).join("fs-blobs"));
            return Some(self.directory(&base).to_string_lossy().into_owned());
        }
        path.map(str::to_owned)
    }

    /// Derive the same directory grants used by storage bootstrap.
    pub fn apply_sandbox_paths(&self, cli: &mut Cli) {
        cli.fs_dir = self.fs_dir(cli.fs_store, cli.fs_dir.as_deref(), &cli.session_db_path);
        cli.heap_dir = self.heap_dir(cli.heap_store, cli.heap_dir.as_deref());
        cli.fs_labels_db = cli.fs_labels_db.as_deref().map(|path| self.local(path));
        cli.cache_dir = cli.cache_dir.as_deref().map(|path| self.local(path));
        cli.session_db_path = self.local(&cli.session_db_path);
    }
}

/// Application reads, scans and atomic companion writes use the same Raft
/// keyspace. Consensus, membership and scheduler keys keep their own layout.
#[derive(Clone)]
pub(crate) struct ClusterStorage {
    node: Arc<ClusterNode>,
    owner: OwnerStorage,
}

impl ClusterStorage {
    pub(crate) fn new(node: Arc<ClusterNode>, owner: OwnerStorage) -> Self {
        Self { node, owner }
    }

    fn writes(&self, writes: Vec<(String, String)>) -> Vec<(String, String)> {
        writes
            .into_iter()
            .map(|(key, value)| (self.owner.key(&key), value))
            .collect()
    }

    pub(crate) async fn get(&self, key: &str) -> Result<Option<String>, String> {
        self.node.get(&self.owner.key(key)).await
    }

    pub(crate) fn scan_prefix(&self, prefix: &str) -> Result<Vec<(String, String)>, String> {
        let mut rows = self.node.scan_prefix(&self.owner.key(prefix))?;
        for (key, _) in &mut rows {
            let logical = key
                .strip_prefix(&self.owner.prefix)
                .ok_or("replicated storage returned a key outside its owner namespace")?;
            *key = logical.to_owned();
        }
        Ok(rows)
    }

    pub(crate) async fn put(&self, key: String, value: String) -> Result<(), String> {
        self.node.put(self.owner.key(&key), value).await
    }

    pub(crate) async fn cas(
        &self,
        key: String,
        expected: Option<String>,
        new: String,
    ) -> Result<bool, String> {
        self.node.cas(self.owner.key(&key), expected, new).await
    }

    pub(crate) async fn put_or_forward(&self, key: String, value: String) -> Result<(), String> {
        self.node.put_or_forward(self.owner.key(&key), value).await
    }

    pub(crate) async fn put_with_or_forward(
        &self,
        key: String,
        value: String,
        extra: Vec<(String, String)>,
    ) -> Result<(), String> {
        self.node
            .put_with_or_forward(self.owner.key(&key), value, self.writes(extra))
            .await
    }

    pub(crate) async fn cas_with_or_forward(
        &self,
        key: String,
        expected: Option<String>,
        new: String,
        extra: Vec<(String, String)>,
    ) -> Result<bool, String> {
        self.node
            .cas_with_or_forward(self.owner.key(&key), expected, new, self.writes(extra))
            .await
    }
}

impl From<Arc<ClusterNode>> for ClusterStorage {
    fn from(node: Arc<ClusterNode>) -> Self {
        Self::new(node, OwnerStorage::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issuer_and_subject_form_one_stable_storage_identity() {
        let owner = OwnerStorage::for_principal("https://issuer.example/a", "bc");
        let other = OwnerStorage::for_principal("https://issuer.example/ab", "c");
        let restored = OwnerStorage::for_principal("https://issuer.example/a", "bc");
        assert_eq!(owner.key("heap"), restored.key("heap"));
        assert_ne!(owner.key("heap"), other.key("heap"));
        assert_ne!(owner.metadata("sessions"), other.metadata("sessions"));
        assert_ne!(owner.metadata("sessions"), owner.metadata("executions"));
        assert!(owner.metadata(&"d".repeat(120)).len() <= 128);
        let legacy = OwnerStorage::default();
        assert_eq!(legacy.metadata("sessions"), "sessions");
        assert_eq!(legacy.directory(Path::new("db")), Path::new("db"));
    }

    #[tokio::test]
    async fn raft_reads_scans_and_companion_writes_remain_in_the_owners_namespace() {
        let db = sled::Config::new().temporary(true).open().unwrap();
        let node = ClusterNode::new(Default::default(), db);
        node.state.write().await.current_term = 1;
        node.sim_install_elected_leader(1).await;
        let pump_node = node.clone();
        let pump = tokio::spawn(async move {
            loop {
                pump_node.sim_commit().await;
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
        });
        let alice = ClusterStorage::new(node.clone(), OwnerStorage::for_principal("idp", "alice"));
        let bob = ClusterStorage::new(node, OwnerStorage::for_principal("idp", "bob"));
        for (owner, value) in [(&alice, "first"), (&bob, "second")] {
            assert!(
                owner
                    .cas_with_or_forward(
                        "labels/report".into(),
                        None,
                        value.into(),
                        vec![("history/report".into(), value.into())]
                    )
                    .await
                    .unwrap()
            );
        }
        for (owner, value) in [(&alice, "first"), (&bob, "second")] {
            assert_eq!(
                owner.get("labels/report").await.unwrap().as_deref(),
                Some(value)
            );
            assert_eq!(
                owner.scan_prefix("history/").unwrap(),
                vec![("history/report".into(), value.into())]
            );
        }
        pump.abort();
    }
}
