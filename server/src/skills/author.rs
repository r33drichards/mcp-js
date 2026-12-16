use super::{
    Caller, Catalog, Source,
    index::{self, Index, Node, check_path, uri},
    revision,
};
use crate::engine::fs_content_merge::{
    ContentKind, ContentMergeResult, default_mergers, detect_kind, merge_content,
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
        Tool::new("edit_skill", "Merge a private file overlay into an agent skill. Independent edits merge automatically. Refresh skills/get on conflict.", JsonObject::new()).with_input_schema::<Edit>(),
    ]
}

#[derive(Debug, thiserror::Error)]
enum Failure {
    #[error("Unknown or unauthorized skill operation")]
    Denied,
    #[error("Invalid skill or file batch")]
    Invalid,
    #[error("Skill already exists. Refresh skills/get before retrying.")]
    Exists,
    #[error(
        "Merge conflict: skill revision changed for {0}. Refresh skills/get and reconcile changes before retrying."
    )]
    Conflict(String),
    #[error("Catalog busy after repeated merge attempts. Refresh skills/get before retrying.")]
    Busy,
    #[error("Publication outcome unknown. Read skills/get before retrying.")]
    Ambiguous,
}

fn decode(name: &str, files: Vec<File>, create: bool) -> Result<Files> {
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

type Files = BTreeMap<String, Arc<[u8]>>;

// Keep the original bytes of touched files across CAS retries. Never use
// the result of a previous merge as the agent's input to the next one.
struct Branch {
    name: String,
    files: Files,
    base: Option<Files>,
}

impl Branch {
    fn overlay(&self, prefix: &str, current: &Index) -> Result<Files> {
        let Some(base) = &self.base else {
            return Ok(self.files.clone());
        };
        let mut overlay = Files::new();
        for (path, ours) in &self.files {
            let original = base.get(path);
            let live = match current.tree.nodes.get(path) {
                Some(Node::File(data)) => Some(data),
                None => None,
                _ => return Err(Failure::Conflict(uri(prefix, path)).into()),
            };
            if live == Some(ours) || original == Some(ours) {
                continue;
            }
            let bytes = if original == live {
                ours.clone()
            } else if let (Some(old), Some(theirs)) = (original, live)
                && [old, ours, theirs]
                    .iter()
                    .all(|data| data.len() <= 64 * 1024 && detect_kind(data) == ContentKind::Text)
                && let ContentMergeResult::Clean(merged) =
                    merge_content(&default_mergers(), Some(old), ours, theirs)
            {
                merged.into()
            } else {
                return Err(Failure::Conflict(uri(prefix, path)).into());
            };
            overlay.insert(path.clone(), bytes);
        }
        Ok(overlay)
    }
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

    // Each edit records the displaced revision in the same atomic reflog
    // write as the label move. A stale agent can recover its base on another
    // server without publishing a branch label or supplying a snapshot ID.
    async fn edit_base(
        &self,
        caller: &Caller,
        source: &Source,
        name: &str,
        expected: &str,
    ) -> Result<Arc<Index>> {
        let label = source.label.as_deref().expect("managed label");
        let conflict = || Failure::Conflict(uri(&source.prefix, &format!("{name}/SKILL.md")));
        ensure!(expected.len() == 64, conflict());
        let message = format!("edit_skill {expected}");
        let head = self
            .engine
            .label_store()
            .unwrap()
            .log_recent(label, 256)
            .await
            .map_err(|_| conflict())?
            .iter()
            .rev()
            .find(|entry| entry.message.as_deref() == Some(message.as_str()))
            .and_then(|entry| entry.from)
            .ok_or_else(conflict)?;
        let base = self
            .load_at(source, caller, Some(head))
            .await
            .map_err(|_| conflict())?
            .ok_or(Failure::Denied)?
            .index;
        let skill = base.skills.get(name).ok_or_else(conflict)?;
        self.authorize_bundle(caller, source, "edit", &base, name)
            .await?;
        ensure!(
            revision(&skill.uri, &skill.resources) == expected,
            conflict()
        );
        Ok(base)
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
        let mut snapshot = self.load(source, caller).await?.ok_or(Failure::Denied)?;
        let branch = if op == "register" {
            let Register { name, files } =
                serde_json::from_value(args).map_err(|_| Failure::Invalid)?;
            Branch {
                files: decode(&name, files, true)?,
                name,
                base: None,
            }
        } else {
            let Edit {
                uri,
                expected_revision,
                files,
            } = serde_json::from_value(args).map_err(|_| Failure::Invalid)?;
            let (dir, skill) = snapshot
                .index
                .skills
                .iter()
                .find(|(dir, s)| !dir.contains('/') && s.uri == uri)
                .ok_or(Failure::Denied)?;
            self.authorize_bundle(caller, source, op, &snapshot.index, dir)
                .await?;
            let files = decode(dir, files, false)?;
            let index = if revision(&uri, &skill.resources) == expected_revision {
                snapshot.index.clone()
            } else {
                self.edit_base(caller, source, dir, &expected_revision)
                    .await?
            };
            let mut base = Files::new();
            for path in files.keys() {
                match index.tree.nodes.get(path) {
                    Some(Node::File(data)) => {
                        base.insert(path.clone(), data.clone());
                    }
                    None => (),
                    _ => return Err(Failure::Conflict(index::uri(&source.prefix, path)).into()),
                }
            }
            Branch {
                name: dir.clone(),
                files,
                base: Some(base),
            }
        };

        for attempt in 0..8 {
            if attempt > 0 {
                ensure!(
                    self.allowed(caller, source, op, &source.prefix).await?
                        && self.visible(caller, source, &source.prefix).await?,
                    Failure::Denied
                );
                snapshot = self.load(source, caller).await?.ok_or(Failure::Denied)?;
            }
            if let Some(result) = self.merge(caller, source, op, &branch, &snapshot).await? {
                return Ok(result);
            }
        }
        Err(Failure::Busy.into())
    }

    // None means a definite CAS loss. Reapply only this branch's writes,
    // checking authorization, conflicts and catalog limits against the new head.
    async fn merge(
        &self,
        caller: &Caller,
        source: &Source,
        op: &str,
        branch: &Branch,
        snapshot: &super::snapshot::Snapshot,
    ) -> Result<Option<Value>> {
        let name = branch.name.as_str();
        ensure!(
            !snapshot
                .index
                .tree
                .nodes
                .values()
                .any(|n| matches!(n, Node::Denied)),
            Failure::Denied
        );
        let message = if snapshot.index.tree.nodes.contains_key(name) {
            self.authorize_bundle(caller, source, op, &snapshot.index, name)
                .await?;
            ensure!(branch.base.is_some(), Failure::Exists);
            let skill = snapshot.index.skills.get(name).ok_or(Failure::Denied)?;
            format!("edit_skill {}", revision(&skill.uri, &skill.resources))
        } else {
            ensure!(branch.base.is_none(), Failure::Conflict(name.to_owned()));
            "register_skill".to_owned()
        };
        let batch = branch.overlay(&source.prefix, &snapshot.index)?;
        let mut tree = snapshot.index.tree.clone();
        for (path, bytes) in &batch {
            if matches!(tree.nodes.get(path), Some(Node::Directory))
                || path
                    .match_indices('/')
                    .any(|(i, _)| matches!(tree.nodes.get(&path[..i]), Some(Node::File(_))))
            {
                return Err(Failure::Conflict(uri(&source.prefix, path)).into());
            }
            tree.replace(path.clone(), bytes.clone())
                .map_err(|_| Failure::Invalid)?;
        }
        let candidate = Index::build(tree, &source.prefix).map_err(|_| Failure::Invalid)?;
        let skill = candidate.skills.get(name).ok_or(Failure::Invalid)?;
        self.authorize_bundle(caller, source, op, &candidate, name)
            .await?;
        for (path, bytes) in &batch {
            let path = format!("{}/{path}", source.root);
            snapshot.fs.write_file(&path, bytes).await?;
            ensure!(
                snapshot.fs.read_file(&path).await? == bytes.as_ref(),
                Failure::Invalid
            );
        }
        // Check the effective directory and metadata policies for new paths
        // too. A post hook must not publish an incomplete directory.
        snapshot.verify_candidate(&source.root, &candidate).await?;
        let new = *snapshot.mount.0.lock().await.push().await?.as_bytes();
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
        if Some(new) == snapshot.head {
            // Identical writes converge without appending a redundant reflog entry.
            if labels.resolve(label).await.map_err(anyhow::Error::msg)? != snapshot.head {
                return Ok(None);
            }
        } else {
            match labels.cas(label, snapshot.head, new, Some(message)).await {
                Ok(true) => (),
                Ok(false) => return Ok(None),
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
                        observed.head == Some(new)
                            && observed.index.skills.get(name) == Some(skill),
                        Failure::Ambiguous
                    );
                }
            }
        }
        // A stdio client may terminate the server immediately after the reply.
        // A visible head (including a reconciled CAS) can still be buffered.
        labels.flush_local().map_err(|_| Failure::Ambiguous)?;
        Ok(Some(
            json!({"uri":skill.uri,"revision":revision(&skill.uri, &skill.resources)}),
        ))
    }
}
