//! Bind the configured backing stores to one deployment owner before serving.
use crate::cli::{Cli, StoreKind};
use crate::cluster::ClusterNode;
use crate::engine::heap_storage::{S3DeploymentMarker, S3HeapStorage};
use crate::owner_storage::OwnerStorage;
use anyhow::{Context, Result, bail};
use mcp_metadata_store::{MetadataStore, Write};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

const MARKER: &str = ".mcp-js-owner-v1";
const MISMATCH: &str =
    "storage owner mismatch: use the original JWT issuer and subject or fresh storage";
const MAX_MARKER: usize = 128;
const UNPROTECTED: &str = "unprotected";

pub(crate) fn prepare_marker_dir(root: &Path) -> Result<PathBuf> {
    let directory = root.join(".mcp-js-deployment");
    if !directory.is_dir() {
        fs::create_dir_all(&directory)?;
        #[cfg(unix)]
        File::open(root)?.sync_all()?;
    }
    Ok(directory)
}

impl OwnerStorage {
    pub(crate) fn expected_marker(&self) -> Option<String> {
        self.is_authenticated().then(|| self.key(""))
    }

    fn verify_marker(&self, value: &[u8]) -> Result<()> {
        match self.expected_marker() {
            Some(expected) if value == expected.as_bytes() => Ok(()),
            _ => bail!(MISMATCH),
        }
    }

    /// Check existing roots first. Only an authenticated server claims an unbound root.
    pub fn local_roots(&self, cli: &Cli) -> BTreeSet<PathBuf> {
        let mut roots = BTreeSet::from([PathBuf::from(&cli.session_db_path)]);
        if cli.heap_store == StoreKind::Dir {
            roots.insert(PathBuf::from(
                cli.heap_dir
                    .as_deref()
                    .unwrap_or(crate::sandbox::DEFAULT_HEAP_DIR),
            ));
        }
        if cli.fs_store == StoreKind::Dir {
            roots.insert(
                cli.fs_dir
                    .as_ref()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| Path::new(&cli.session_db_path).join("fs-blobs")),
            );
        }
        if cli.fs_store != StoreKind::None
            && cli.sqlite_path.is_none()
            && cli.dynamodb_table.is_none()
        {
            roots.extend(cli.fs_labels_db.as_ref().map(PathBuf::from));
        }
        if cli.s3_bucket.is_some() {
            roots.extend(cli.cache_dir.as_ref().map(PathBuf::from));
        }
        if cli.cluster_port.is_none() && !crate::scheduled_worker::configured() {
            roots.extend(std::env::var_os("MCP_V8_HTTP_FUNCTIONS_DIR").map(PathBuf::from));
        }
        roots
    }

    fn check_owner(&self, operation: &'static str, backend: &str) -> Result<()> {
        self.policy
            .check(
                operation,
                serde_json::json!({
                    "backend":backend,
                    "domain":"owner",
                    "authenticated":self.is_authenticated(),
                }),
            )
            .map_err(anyhow::Error::msg)
    }

    pub fn check_local_root(&self, root: &Path) -> Result<bool> {
        self.check_owner("ownerRead", "local")?;
        let path = root.join(".mcp-js-deployment/owner-v1");
        let mut data = Vec::new();
        match File::open(&path) {
            Ok(file) => {
                file.take((MAX_MARKER + 1) as u64).read_to_end(&mut data)?;
                self.verify_marker(&data)
                    .with_context(|| format!("owner binding at {}", root.display()))?;
                Ok(true)
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
        }
    }

    pub fn bind_local_root(&self, root: &Path) -> Result<()> {
        if self.check_local_root(root)? {
            return Ok(());
        }
        let Some(expected) = self.expected_marker() else {
            return Ok(());
        };
        self.check_owner("ownerClaim", "local")?;
        self.check_owner("runtime.entropy", "local")?;
        let directory = prepare_marker_dir(root)?;
        let mut temp = tempfile::NamedTempFile::new_in(&directory)?;
        temp.write_all(expected.as_bytes())?;
        self.check_owner("ownerFlush", "local")?;
        temp.as_file().sync_all()?;
        match temp.persist_noclobber(directory.join("owner-v1")) {
            Ok(_) => (),
            Err(e) if e.error.kind() == ErrorKind::AlreadyExists => {
                if !self.check_local_root(root)? {
                    bail!("owner binding disappeared during startup");
                }
            }
            Err(e) => return Err(e.error.into()),
        }
        #[cfg(unix)]
        {
            self.check_owner("ownerFlush", "local")?;
            File::open(&directory)?.sync_all()?;
        }
        Ok(())
    }

    fn owner_metadata(
        &self,
        store: Arc<dyn MetadataStore>,
        backend: &'static str,
    ) -> Arc<dyn MetadataStore> {
        match self.policy.service() {
            Some(service) => crate::engine::heap_storage::guard_metadata(
                store,
                service.clone(),
                backend,
                "owner",
            ),
            None => store,
        }
    }

    async fn metadata_binding(
        &self,
        cli: &Cli,
    ) -> Result<Option<(Arc<dyn MetadataStore>, &'static str)>> {
        if cli.sqlite_path.is_some() && (cli.dynamodb_table.is_some() || cli.cluster_port.is_some())
        {
            bail!("SQLite metadata cannot be combined with DynamoDB metadata or Raft cluster mode");
        }
        if cli.dynamodb_table.is_some() && cli.cluster_port.is_some() {
            bail!("DynamoDB metadata and Raft cluster mode cannot be combined");
        }
        if let Some(path) = cli.sqlite_path.clone() {
            self.check_owner("storageOpen", "sqlite")?;
            let store = tokio::task::spawn_blocking(move || {
                mcp_metadata_store::SqliteStore::open(path, MARKER)
            })
            .await?
            .map_err(anyhow::Error::msg)?;
            return Ok(Some((
                self.owner_metadata(Arc::new(store), "sqlite"),
                "SQLite deployment binding",
            )));
        }
        if let Some(table) = &cli.dynamodb_table {
            self.check_owner("storageOpen", "dynamodb")?;
            let client = match self.policy.service() {
                Some(service) => crate::engine::heap_storage::dynamo_client(service, "owner")
                    .await
                    .map_err(anyhow::Error::msg)?,
                None => {
                    let sdk =
                        aws_config::load_defaults(aws_config::BehaviorVersion::latest()).await;
                    aws_sdk_dynamodb::Client::new(&sdk)
                }
            };
            let namespace = format!(
                "deployment-v1-{}",
                blake3::hash(cli.dynamodb_namespace.as_bytes()).to_hex()
            );
            let store = mcp_metadata_store::DynamoDbStore::new(client, table, &namespace)
                .map_err(anyhow::Error::msg)?;
            return Ok(Some((
                self.owner_metadata(Arc::new(store), "dynamodb"),
                "DynamoDB deployment binding",
            )));
        }
        Ok(None)
    }

    pub async fn bind_shared_stores(&self, cli: &Cli, cluster: Option<&ClusterNode>) -> Result<()> {
        const TREE: &str = "deployment";
        const KEY: &[u8] = b"owner-v1";
        // Preflight all configured backends before writing a binding to a fresh one.
        let metadata = self.metadata_binding(cli).await?;
        let mut new_metadata = None;
        if let Some((store, label)) = metadata.as_ref() {
            self.check_owner("ownerRead", label)?;
            match store
                .get(TREE, KEY)
                .await
                .map_err(anyhow::Error::msg)
                .context(*label)?
            {
                Some(value) => self.verify_marker(&value).context(*label)?,
                None => new_metadata = Some((store, *label)),
            }
        }
        let mut new_bucket = None;
        if let Some(bucket) = &cli.s3_bucket {
            let storage = match self.policy.service() {
                Some(service) => S3HeapStorage::new_guarded(bucket, service, "owner")
                    .await
                    .map_err(anyhow::Error::msg)?,
                None => S3HeapStorage::new(bucket).await,
            };
            self.check_owner("ownerRead", "s3")?;
            let mut marker = storage
                .read_deployment_marker(MARKER, MAX_MARKER)
                .await
                .map_err(anyhow::Error::msg)?;
            if matches!(marker, S3DeploymentMarker::Forbidden) {
                // Without ListBucket, absence and denied reads can look identical.
                // Probe with a neutral conditional create before binding any other store.
                self.check_owner("ownerClaim", "s3")?;
                storage
                    .claim_deployment_marker(MARKER, UNPROTECTED.as_bytes(), None)
                    .await
                    .map_err(anyhow::Error::msg)?;
                self.check_owner("ownerRead", "s3")?;
                marker = storage
                    .read_deployment_marker(MARKER, MAX_MARKER)
                    .await
                    .map_err(anyhow::Error::msg)?;
                if !matches!(marker, S3DeploymentMarker::Stored { .. }) {
                    bail!("unable to read S3 deployment binding after conditional probe");
                }
            }
            match marker {
                S3DeploymentMarker::Stored { bytes, etag } if bytes == UNPROTECTED.as_bytes() => {
                    if self.is_authenticated() {
                        let tag = etag.context("S3 unprotected marker has no ETag")?;
                        new_bucket = Some((storage, Some(tag)));
                    }
                }
                S3DeploymentMarker::Stored { bytes, .. } => self
                    .verify_marker(&bytes)
                    .context("S3 deployment binding")?,
                S3DeploymentMarker::Absent if !self.is_authenticated() => (),
                S3DeploymentMarker::Absent => new_bucket = Some((storage, None)),
                S3DeploymentMarker::Forbidden => bail!("S3 deployment binding is unreadable"),
            }
        }
        if let Some(node) = cluster {
            self.bind_cluster(node).await?;
        }
        let expected = self.expected_marker().unwrap_or_else(|| UNPROTECTED.into());
        // Confirm access to the bucket before permanently assigning a fresh metadata store.
        if let Some((storage, unbound_etag)) = new_bucket {
            self.check_owner("ownerClaim", "s3")?;
            storage
                .claim_deployment_marker(MARKER, expected.as_bytes(), unbound_etag)
                .await
                .map_err(anyhow::Error::msg)?;
            self.check_owner("ownerRead", "s3")?;
            match storage
                .read_deployment_marker(MARKER, MAX_MARKER)
                .await
                .map_err(anyhow::Error::msg)?
            {
                S3DeploymentMarker::Stored { bytes, .. } if bytes == expected.as_bytes() => (),
                S3DeploymentMarker::Stored { .. } => bail!("S3 deployment binding: {MISMATCH}"),
                _ => bail!("unable to verify S3 deployment binding after conditional write"),
            }
        }
        if let Some((store, label)) = new_metadata.filter(|_| self.is_authenticated()) {
            self.check_owner("ownerClaim", label)?;
            let binding = Write::new(TREE, KEY, expected.as_bytes());
            if store
                .compare_and_swap(binding, None, vec![])
                .await
                .map_err(anyhow::Error::msg)
                .context(label)?
            {
                self.check_owner("ownerFlush", label)?;
                store.flush().map_err(anyhow::Error::msg).context(label)?;
            } else {
                self.check_owner("ownerRead", label)?;
                let winner = store
                    .get(TREE, KEY)
                    .await
                    .map_err(anyhow::Error::msg)?
                    .context("owner binding disappeared")?;
                self.verify_marker(&winner).context(label)?;
            }
        }
        Ok(())
    }

    async fn bind_cluster(&self, node: &ClusterNode) -> Result<()> {
        let expected = self.expected_marker().unwrap_or_else(|| UNPROTECTED.into());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        let bind = async {
            loop {
                let claim = async {
                    self.policy
                        .check("ownerClaim", serde_json::json!({"backend":"raft"}))?;
                    if node
                        .cas_or_forward(MARKER.into(), None, expected.clone())
                        .await?
                    {
                        return Ok(true);
                    }
                    // Allow a legacy unprotected cluster to acquire its first JWT owner.
                    if self.is_authenticated() {
                        self.policy
                            .check("ownerClaim", serde_json::json!({"backend":"raft"}))?;
                        if node
                            .cas_or_forward(
                                MARKER.into(),
                                Some(UNPROTECTED.into()),
                                expected.clone(),
                            )
                            .await?
                        {
                            return Ok(true);
                        }
                    }
                    // A follower's local read can be stale. Confirm the same binding at quorum.
                    self.policy
                        .check("ownerClaim", serde_json::json!({"backend":"raft"}))?;
                    node.cas_or_forward(MARKER.into(), Some(expected.clone()), expected.clone())
                        .await
                }
                .await;
                match claim {
                    Ok(true) => return Ok(()),
                    Ok(false) => bail!(MISMATCH),
                    Err(e)
                        if e == "no leader elected yet"
                            || e.starts_with("unknown leader address")
                            || e == "failed to forward cas to leader" =>
                    {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    Err(e) => return Err(anyhow::Error::msg(e)),
                }
            }
        };
        tokio::time::timeout_at(deadline, bind)
            .await
            .context("timed out confirming the Raft deployment owner")?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    #[test]
    fn only_one_owner_can_claim_a_new_directory() {
        let dir = tempfile::tempdir().unwrap();
        let claims = [
            OwnerStorage::for_principal("idp", "alice"),
            OwnerStorage::for_principal("idp", "bob"),
        ];
        let start = Barrier::new(2);
        let results = std::thread::scope(|scope| {
            let threads = claims
                .iter()
                .map(|claim| {
                    scope.spawn(|| {
                        start.wait();
                        claim.bind_local_root(dir.path()).is_ok()
                    })
                })
                .collect::<Vec<_>>();
            threads
                .into_iter()
                .map(|t| t.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(results.iter().filter(|won| **won).count(), 1);
        for (claim, won) in claims.iter().zip(results) {
            assert_eq!(claim.bind_local_root(dir.path()).is_ok(), won);
        }
        assert!(OwnerStorage::default().bind_local_root(dir.path()).is_err());
        let fresh = tempfile::tempdir().unwrap();
        claims[1].bind_local_root(fresh.path()).unwrap();
    }

    #[tokio::test]
    async fn raft_confirms_the_owner_through_a_committed_proposal() {
        let node = ClusterNode::new(
            Default::default(),
            sled::Config::new().temporary(true).open().unwrap(),
        );
        node.state.write().await.current_term = 1;
        node.sim_install_elected_leader(1).await;
        let pump_node = Arc::clone(&node);
        let pump = tokio::spawn(async move {
            loop {
                pump_node.sim_commit().await;
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
        OwnerStorage::default().bind_cluster(&node).await.unwrap();
        let alice = OwnerStorage::for_principal("idp", "alice");
        alice.bind_cluster(&node).await.unwrap();
        assert!(
            OwnerStorage::for_principal("idp", "bob")
                .bind_cluster(&node)
                .await
                .is_err()
        );
        assert!(OwnerStorage::default().bind_cluster(&node).await.is_err());
        alice.bind_cluster(&node).await.unwrap();
        pump.abort();
    }
}
