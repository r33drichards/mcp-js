use super::{
    Caller, Catalog, REVISION, Source,
    index::{Index, Node, uri},
    internal, invalid, revision,
};
use anyhow::Result;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use rmcp::{ErrorData, model::*};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

const PAGE: usize = 32;

#[derive(Default)]
pub(crate) struct View {
    skills: BTreeMap<String, Skill>,
    files: BTreeMap<String, Arc<[u8]>>,
    directories: BTreeSet<String>,
    version: blake3::Hasher,
}

impl Catalog {
    pub(crate) async fn view(
        &self,
        caller: &Caller,
        target: Option<&str>,
    ) -> Result<View, ErrorData> {
        let _permit = self.scans.acquire().await.map_err(internal)?;
        let mut view = View::default();
        view.version.update(caller.fingerprint.as_bytes());
        for source in &self.sources {
            if target.is_some_and(|u| !source.contains(u)) {
                continue;
            }
            if !self
                .visible(caller, source, &source.prefix)
                .await
                .map_err(internal)?
            {
                continue;
            }
            let (index, head) = if let Some(index) = &source.host {
                (index.clone(), None)
            } else {
                let _guard = self.engine.fs_store().unwrap().gc_roots.read().await;
                let Some(snapshot) = self.load(source, caller).await.map_err(internal)? else {
                    continue;
                };
                (snapshot.index, snapshot.head)
            };
            self.include(&mut view, caller, source, &index, head.as_ref())
                .await
                .map_err(internal)?;
        }
        view.version
            .update(&serde_json::to_vec(&(&view.skills, &view.directories)).map_err(internal)?);
        Ok(view)
    }

    pub(super) async fn visible(
        &self,
        caller: &Caller,
        source: &Source,
        uri: &str,
    ) -> Result<bool> {
        Ok(self.allowed(caller, source, "discover", uri).await?
            && self.allowed(caller, source, "read", uri).await?)
    }

    async fn include(
        &self,
        view: &mut View,
        caller: &Caller,
        source: &Source,
        index: &Index,
        head: Option<&[u8; 32]>,
    ) -> Result<()> {
        let prefix = &source.prefix;
        view.directories.insert(prefix.clone());
        let mut denied = BTreeSet::new();
        for (path, node) in &index.tree.nodes {
            if matches!(node, Node::Denied)
                || !self.visible(caller, source, &uri(prefix, path)).await?
            {
                denied.insert(path.as_str());
            }
        }
        for (dir, skill) in &index.skills {
            // A denial anywhere below the entry or along its ancestry hides
            // the whole bundle from lists, directory walks and direct access.
            if denied.contains(dir.as_str())
                || dir
                    .match_indices('/')
                    .any(|(i, _)| denied.contains(&dir[..i]))
                || index
                    .tree
                    .below(dir)
                    .any(|(p, _)| denied.contains(p.as_str()))
            {
                continue;
            }
            let mut skill = skill.clone();
            if let Some(head) = head {
                view.version.update(head);
                if source.kind == "agent" {
                    let mut meta = MetaObject::new();
                    meta.insert(
                        REVISION.to_string(),
                        revision(&skill.uri, &skill.resources).into(),
                    );
                    skill.meta = Some(meta);
                }
            }
            view.skills.insert(skill.uri.clone(), skill);
            for (i, _) in dir.match_indices('/') {
                view.directories.insert(uri(prefix, &dir[..i]));
            }
            view.directories.insert(uri(prefix, dir));
            for (path, node) in index.tree.below(dir) {
                match node {
                    Node::File(data) => {
                        view.files.insert(uri(prefix, path), data.clone());
                    }
                    Node::Directory => {
                        view.directories.insert(uri(prefix, path));
                    }
                    Node::Denied => unreachable!(),
                }
            }
        }
        Ok(())
    }
}

fn mime(uri: &str, data: &[u8]) -> &'static str {
    if uri.ends_with("/SKILL.md") {
        return "text/markdown";
    }
    mime_guess::from_path(uri).first_raw().unwrap_or_else(|| {
        if !data.contains(&0) && std::str::from_utf8(data).is_ok() {
            "text/plain"
        } else {
            "application/octet-stream"
        }
    })
}

fn child(parent: &str, uri: &str) -> bool {
    uri.rsplit_once('/').is_some_and(|(p, _)| p == parent)
}

impl View {
    fn page<T>(
        &self,
        method: &str,
        directory: &str,
        cursor: Option<String>,
        mut items: Vec<T>,
    ) -> Result<(Vec<T>, Option<String>), ErrorData> {
        let token = |start: usize| {
            let mut h = self.version.clone();
            h.update(method.as_bytes())
                .update(directory.as_bytes())
                .update(&start.to_be_bytes());
            h.finalize().to_hex().to_string()
        };
        let start = match cursor {
            None => 0,
            Some(cursor) => (PAGE..items.len())
                .step_by(PAGE)
                .find(|&i| token(i) == cursor)
                .ok_or_else(invalid)?,
        };
        let next = (start + PAGE < items.len()).then(|| token(start + PAGE));
        items.truncate(start + PAGE);
        Ok((items.split_off(start), next))
    }

    pub(crate) fn list(&self, cursor: Option<String>) -> Result<ListSkillsResult, ErrorData> {
        let (items, next) = self.page(
            "skills/list",
            "",
            cursor,
            self.skills.values().cloned().collect(),
        )?;
        let mut result = ListSkillsResult::with_all_items(items)
            .with_ttl_ms(0)
            .with_cache_scope(CacheScope::Private);
        result.next_cursor = next;
        Ok(result)
    }

    pub(crate) fn get(&self, uri: &str) -> Result<GetSkillResult, ErrorData> {
        let entry = self.skills.get(uri).ok_or_else(invalid)?;
        Ok(GetSkillResult::new(entry.clone())
            .with_ttl_ms(0)
            .with_cache_scope(CacheScope::Private))
    }

    fn resource(&self, uri: &str) -> Resource {
        let name = uri.rsplit('/').next().unwrap();
        let Some(data) = self.files.get(uri) else {
            return Resource::new(uri, name).with_mime_type(DIRECTORY_MIME_TYPE);
        };
        let item = if let Some(skill) = self.skills.get(uri) {
            Resource::new(uri, skill.name()).with_description(&skill.frontmatter.description)
        } else {
            Resource::new(uri, name)
        };
        item.with_mime_type(mime(uri, data))
            .with_size(data.len() as u64)
    }

    pub(crate) fn resources(
        &self,
        mut items: Vec<Resource>,
        directory: Option<&str>,
        cursor: Option<String>,
    ) -> Result<ListResourcesResult, ErrorData> {
        let method = if let Some(dir) = directory {
            if !self.directories.contains(dir) {
                return Err(invalid());
            }
            items.extend(
                self.directories
                    .iter()
                    .chain(self.files.keys())
                    .filter(|uri| child(dir, uri))
                    .map(|uri| self.resource(uri)),
            );
            "resources/directory/read"
        } else {
            items.extend(self.skills.keys().map(|uri| self.resource(uri)));
            "resources/list"
        };
        items.sort_by(|a, b| a.uri.cmp(&b.uri));
        let (items, next) = self.page(method, directory.unwrap_or_default(), cursor, items)?;
        let mut result = ListResourcesResult::with_all_items(items)
            .with_ttl_ms(0)
            .with_cache_scope(CacheScope::Private);
        result.next_cursor = next;
        Ok(result)
    }

    pub(crate) fn read(&self, uri: &str) -> Result<ReadResourceResult, ErrorData> {
        let data = self.files.get(uri).ok_or_else(invalid)?;
        let mime = mime(uri, data);
        let text = mime.starts_with("text/")
            || matches!(
                mime,
                "application/json" | "application/javascript" | "application/xml" | "image/svg+xml"
            );
        let content = match std::str::from_utf8(data) {
            Ok(s) if text => ResourceContents::text(s, uri),
            _ => ResourceContents::blob(STANDARD.encode(data), uri),
        };
        Ok(ReadResourceResult::new(vec![content.with_mime_type(mime)])
            .with_ttl_ms(0)
            .with_cache_scope(CacheScope::Private))
    }
}
