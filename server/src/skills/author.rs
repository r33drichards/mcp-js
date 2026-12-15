use super::{
    Caller, Catalog, Source,
    index::{self, Index, Node, check_path, uri},
    revision,
};
use anyhow::{Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use rmcp::{
    model::{JsonObject, Tool},
    schemars::{self, JsonSchema},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Register {
    /// Skill directory name, matching the name in SKILL.md.
    name: String,
    /// Complete initial bundle including SKILL.md.
    files: Vec<File>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Edit {
    /// The full managed SKILL.md URI.
    uri: String,
    /// Revision returned by the previous publication or skills/get.
    expected_revision: String,
    /// Files to add or replace atomically. Other files are retained.
    files: Vec<File>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
enum File {
    Text {
        /// Relative path within the skill.
        path: String,
        /// Exact UTF-8 file contents.
        text: String,
    },
    Blob {
        /// Relative path within the skill.
        path: String,
        /// Standard base64-encoded bytes.
        blob: String,
    },
}

pub fn tools() -> [Tool; 2] {
    [
        Tool::new("register_skill", "Create a skill on the configured agent label. Returns its URI and revision.", JsonObject::new()).with_input_schema::<Register>(),
        Tool::new("edit_skill", "Publish a batch of files for an existing agent skill at the expected revision. Refresh skills/get on conflict.", JsonObject::new()).with_input_schema::<Edit>(),
    ]
}

#[derive(Debug, thiserror::Error)]
enum Failure {
    #[error("Unknown or unauthorized skill operation")]
    Denied,
    #[error("Invalid skill or file batch")]
    Invalid,
    #[error("Skill already exists or revision changed. Refresh skills/get before retrying.")]
    Conflict,
    #[error("Publication outcome unknown. Read skills/get before retrying.")]
    Ambiguous,
}

fn decode(name: &str, files: Vec<File>, create: bool) -> Result<BTreeMap<String, Arc<[u8]>>> {
    ensure!(!name.contains('/'), Failure::Invalid);
    check_path(name).map_err(|_| Failure::Invalid)?;
    ensure!((1..=index::FILES).contains(&files.len()), Failure::Invalid);
    let mut batch = BTreeMap::new();
    let mut left = index::BYTES;
    for file in files {
        let (path, bytes) = match file {
            File::Text { path, text } => (path, text.into_bytes()),
            File::Blob { path, blob } => {
                ensure!(blob.len() <= index::BYTES.div_ceil(3) * 4, Failure::Invalid);
                (path, STANDARD.decode(blob).map_err(|_| Failure::Invalid)?)
            }
        };
        check_path(&path).map_err(|_| Failure::Invalid)?;
        ensure!(!path.ends_with("/SKILL.md"), Failure::Invalid);
        left = left.checked_sub(bytes.len()).ok_or(Failure::Invalid)?;
        ensure!(
            batch
                .insert(format!("{name}/{path}"), bytes.into())
                .is_none(),
            Failure::Invalid
        );
    }
    ensure!(
        !create || batch.contains_key(&format!("{name}/SKILL.md")),
        Failure::Invalid
    );
    Ok(batch)
}

impl Catalog {
    pub fn allows_edits(&self) -> bool {
        self.edits
    }

    fn agent(&self, caller: &Caller) -> Option<&Source> {
        if !self.edits || !caller.trusted {
            return None;
        }
        self.sources.iter().find(|s| s.kind == "agent")
    }

    pub(crate) async fn author_tools(&self, caller: &Caller) -> Result<Vec<Tool>, rmcp::ErrorData> {
        let Some(source) = self.agent(caller) else {
            return Ok(vec![]);
        };
        let mut allowed = Vec::new();
        for (tool, op) in tools().into_iter().zip(["register", "edit"]) {
            if self
                .allowed(caller, source, op, &source.prefix)
                .await
                .map_err(super::internal)?
            {
                allowed.push(tool);
            }
        }
        Ok(allowed)
    }

    pub(crate) async fn publish(
        &self,
        caller: &Caller,
        name: &str,
        args: Value,
    ) -> Result<Value, String> {
        let operation = match name {
            "register_skill" => "register",
            "edit_skill" => "edit",
            _ => return Err(Failure::Denied.to_string()),
        };
        match self.commit(caller, operation, args).await {
            Ok(value) => {
                tracing::info!(operation, source="agent", outcome="published", revision=%value["revision"], "skill publication");
                Ok(value)
            }
            Err(error) => {
                let reason = error
                    .downcast_ref::<Failure>()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "Skill storage or policy operation failed".into());
                tracing::warn!(operation, source="agent", outcome=%reason, "skill publication");
                Err(reason)
            }
        }
    }

    async fn authorize_bundle(
        &self,
        caller: &Caller,
        source: &Source,
        op: &str,
        index: &Index,
        name: &str,
    ) -> Result<()> {
        for path in std::iter::once(name).chain(index.tree.below(name).map(|(p, _)| p.as_str())) {
            let member = uri(&source.prefix, path);
            ensure!(
                self.visible(caller, source, &member).await?
                    && self.allowed(caller, source, op, &member).await?,
                Failure::Denied
            );
        }
        Ok(())
    }

    async fn commit(&self, caller: &Caller, op: &str, args: Value) -> Result<Value> {
        let source = self.agent(caller).ok_or(Failure::Denied)?;
        ensure!(
            self.allowed(caller, source, op, &source.prefix).await?
                && self.visible(caller, source, &source.prefix).await?,
            Failure::Denied
        );
        let _permit = self.scans.acquire().await?;
        let _guard = self.engine.fs_store().unwrap().gc_roots.read().await;
        let snapshot = self.load(source, caller).await?.ok_or(Failure::Denied)?;
        ensure!(
            !snapshot
                .index
                .tree
                .nodes
                .values()
                .any(|n| matches!(n, Node::Denied)),
            Failure::Denied
        );
        let (name, files) = if op == "register" {
            let Register { name, files } =
                serde_json::from_value(args).map_err(|_| Failure::Invalid)?;
            if snapshot.index.tree.nodes.contains_key(&name) {
                self.authorize_bundle(caller, source, op, &snapshot.index, &name)
                    .await?;
                return Err(Failure::Conflict.into());
            }
            (name, files)
        } else {
            let Edit {
                uri,
                expected_revision,
                files,
            } = serde_json::from_value(args).map_err(|_| Failure::Invalid)?;
            let (dir, _) = snapshot
                .index
                .skills
                .iter()
                .find(|(dir, s)| !dir.contains('/') && s.uri == uri)
                .ok_or(Failure::Denied)?;
            self.authorize_bundle(caller, source, op, &snapshot.index, dir)
                .await?;
            ensure!(
                snapshot
                    .head
                    .is_some_and(|id| revision(&id, &uri) == expected_revision),
                Failure::Conflict
            );
            (dir.clone(), files)
        };
        let batch = decode(&name, files, op == "register")?;
        let mut tree = snapshot.index.tree.clone();
        for (path, bytes) in &batch {
            tree.replace(path.clone(), bytes.clone())
                .map_err(|_| Failure::Invalid)?;
        }
        let candidate = Index::build(tree, &source.prefix).map_err(|_| Failure::Invalid)?;
        let skill = candidate.skills.get(&name).ok_or(Failure::Invalid)?;
        self.authorize_bundle(caller, source, op, &candidate, &name)
            .await?;
        for (path, bytes) in batch {
            let path = format!("{}/{path}", source.root);
            snapshot.fs.write_file(&path, &bytes).await?;
            ensure!(
                snapshot.fs.read_file(&path).await? == bytes.as_ref(),
                Failure::Invalid
            );
        }
        // Check the effective directory and metadata policies for new paths
        // too. A post hook must not publish an incomplete directory.
        snapshot.verify_candidate(&source.root, &candidate).await?;
        let new = *snapshot.mount.0.lock().await.push().await?.as_bytes();
        ensure!(Some(new) != snapshot.head, Failure::Conflict);
        let label = source.label.as_deref().expect("managed label");
        ensure!(
            self.engine
                .skill_snapshot_allowed(
                    caller.snapshot_context(),
                    Some(label),
                    snapshot.head.map(hex::encode).as_deref(),
                    Some(&hex::encode(new))
                )
                .await
                .map_err(anyhow::Error::msg)?,
            Failure::Denied
        );
        let labels = self.engine.label_store().unwrap();
        match labels
            .cas(label, snapshot.head, new, Some(format!("{op}_skill")))
            .await
        {
            Ok(true) => (),
            Ok(false) => return Err(Failure::Conflict.into()),
            Err(_) => {
                // Never replay an uncertain CAS. A matching immutable root
                // and manifest establish that the requested state is live.
                let observed = self
                    .load(source, caller)
                    .await
                    .ok()
                    .flatten()
                    .ok_or(Failure::Ambiguous)?;
                ensure!(
                    observed.head == Some(new) && observed.index.skills.get(&name) == Some(skill),
                    Failure::Ambiguous
                );
            }
        }
        // A stdio client may terminate the server immediately after the reply.
        // A visible head (including a reconciled CAS) can still be buffered.
        labels.flush_local().map_err(|_| Failure::Ambiguous)?;
        Ok(json!({"uri":skill.uri,"revision":revision(&new,&skill.uri)}))
    }
}
