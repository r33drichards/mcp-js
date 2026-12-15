//! One bounded representation for host files, immutable snapshots and proposed edits.
use anyhow::{Result, bail, ensure};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use rmcp::model::{SKILL_MD, Skill, SkillFrontmatter, SkillResource, SkillResources};
use std::{collections::BTreeMap, sync::Arc};
use unicode_normalization::UnicodeNormalization;

pub(super) const FILES: usize = 512;
pub(super) const BYTES: usize = 16 * 1024 * 1024;
pub(super) const ENTRIES: usize = 4096;
const TOTAL_BYTES: usize = 64 * 1024 * 1024;
const METADATA: usize = 8 * 1024 * 1024;
const FRONTMATTER: usize = 64 * 1024;
const ESCAPE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~')
    .remove(b'/');

pub(super) fn uri(prefix: &str, path: &str) -> String {
    if path.is_empty() {
        return prefix.to_owned();
    }
    format!("{prefix}/{}", utf8_percent_encode(path, ESCAPE))
}

pub(super) fn check_path(path: &str) -> Result<()> {
    ensure!(
        path.len() <= 1024 && path.split('/').count() <= 32,
        "skill path limit exceeded"
    );
    for part in path.split('/') {
        ensure!(
            !matches!(part, "" | "." | "..")
                && part.len() <= 255
                && !part.contains(['\\', '%'])
                && !part.chars().any(char::is_control)
                && part.nfkc().eq(part.chars()),
            "invalid or noncanonical skill path"
        );
    }
    Ok(())
}

#[derive(Clone)]
pub(super) enum Node {
    Directory,
    File(Arc<[u8]>),
    // A denied subtree invalidates every enclosing manifest, even if the
    // denied file is empty or the denied directory has no visible children.
    Denied,
}

#[derive(Default, Clone)]
pub(super) struct Tree {
    pub nodes: BTreeMap<String, Node>,
    bytes: usize,
}

impl Tree {
    pub fn remaining(&self) -> usize {
        BYTES.min(TOTAL_BYTES - self.bytes)
    }

    pub fn insert(&mut self, path: String, node: Node) -> Result<()> {
        check_path(&path)?;
        ensure!(
            self.nodes.len() < ENTRIES,
            "skill catalog entry limit exceeded"
        );
        ensure!(!self.nodes.contains_key(&path), "duplicate skill path");
        if let Some((parent, _)) = path.rsplit_once('/') {
            ensure!(
                matches!(self.nodes.get(parent), Some(Node::Directory)),
                "invalid parent directory"
            );
        }
        if let Node::File(bytes) = &node {
            ensure!(bytes.len() <= self.remaining(), "skill byte limit exceeded");
            self.bytes += bytes.len();
        }
        self.nodes.insert(path, node);
        Ok(())
    }

    pub fn replace(&mut self, path: String, bytes: Arc<[u8]>) -> Result<()> {
        check_path(&path)?;
        for (i, _) in path.match_indices('/') {
            let dir = &path[..i];
            match self.nodes.get(dir) {
                None => self.insert(dir.into(), Node::Directory)?,
                Some(Node::Directory) => (),
                _ => bail!("file/directory conflict"),
            }
        }
        match self.nodes.remove(&path) {
            Some(Node::File(old)) => self.bytes -= old.len(),
            None => (),
            _ => bail!("file/directory conflict"),
        }
        self.insert(path, Node::File(bytes))
    }

    pub fn below<'a>(&'a self, dir: &str) -> impl Iterator<Item = (&'a String, &'a Node)> {
        let prefix = format!("{dir}/");
        self.nodes
            .range(prefix.clone()..)
            .take_while(move |(key, _)| key.starts_with(&prefix))
    }
}

pub(super) struct Index {
    pub tree: Tree,
    // Indexed by the unescaped directory path, never by frontmatter name.
    pub skills: BTreeMap<String, Skill>,
}

impl Index {
    pub fn build(tree: Tree, prefix: &str) -> Result<Self> {
        let mut skills = BTreeMap::new();
        let mut metadata = 0;
        let mut resources = BTreeMap::new();
        for (path, node) in &tree.nodes {
            if let Node::File(bytes) = node {
                resources.insert(path, SkillResource::from_bytes(uri(prefix, path), bytes));
            }
        }
        for (path, node) in &tree.nodes {
            let Node::File(bytes) = node else { continue };
            ensure!(path != SKILL_MD, "SKILL.md needs a named directory");
            let Some(parent) = path.strip_suffix("/SKILL.md") else {
                continue;
            };
            let frontmatter = frontmatter(bytes)?;
            ensure!(
                parent.rsplit('/').next() == Some(&frontmatter.name),
                "skill name does not match directory"
            );
            let mut files = Vec::new();
            let mut size = 0;
            let mut denied = false;
            for (child, node) in tree.below(parent) {
                match node {
                    Node::File(data) => {
                        size += data.len();
                        ensure!(
                            files.len() < FILES && size <= BYTES,
                            "skill exceeds 512 files or 16 MiB"
                        );
                        files.push(resources[child].clone());
                    }
                    Node::Denied => denied = true,
                    Node::Directory => (),
                }
            }
            if denied {
                continue;
            }
            files.sort_by(|a, b| a.uri.cmp(&b.uri));
            let skill = Skill::new(uri(prefix, path), frontmatter, SkillResources::Files(files));
            skill.validate()?;
            metadata += serde_json::to_vec(&skill)?.len();
            ensure!(metadata <= METADATA, "skill metadata limit exceeded");
            skills.insert(parent.to_owned(), skill);
        }
        Ok(Self { tree, skills })
    }
}

fn frontmatter(bytes: &[u8]) -> Result<SkillFrontmatter> {
    let text = std::str::from_utf8(bytes)?;
    let mut lines = text.split_inclusive('\n');
    ensure!(
        lines
            .next()
            .is_some_and(|l| l.trim_end_matches(['\r', '\n']) == "---"),
        "missing YAML frontmatter"
    );
    let mut yaml = String::new();
    for line in lines {
        if line.trim_end_matches(['\r', '\n']) == "---" {
            let value = super::yaml::parse(&yaml, FRONTMATTER)?;
            let meta: SkillFrontmatter = serde_json::from_value(value)?;
            ensure!(
                !meta.description.trim().is_empty() && meta.description.chars().count() <= 1024,
                "invalid skill description"
            );
            if let Some(s) = meta.extra.get("compatibility") {
                ensure!(
                    s.as_str()
                        .is_some_and(|s| !s.trim().is_empty() && s.chars().count() <= 500),
                    "invalid compatibility"
                );
            }
            if let Some(s) = meta.extra.get("license") {
                ensure!(s.is_string(), "invalid license");
            }
            if let Some(m) = meta.extra.get("metadata") {
                ensure!(
                    m.as_object()
                        .is_some_and(|m| m.values().all(|v| v.is_string())),
                    "invalid metadata"
                );
            }
            return Ok(meta);
        }
        ensure!(
            yaml.len() + line.len() <= FRONTMATTER,
            "frontmatter too large"
        );
        yaml.push_str(line);
    }
    bail!("unterminated YAML frontmatter")
}

#[cfg(unix)]
pub(super) fn host(root: &str, service: &crate::service_io::ServiceIo) -> Result<Index> {
    use crate::engine::host_fs;
    use std::io::Read;
    use std::path::Path;
    let root = std::path::absolute(root)?;
    fn visit(
        tree: &mut Tree,
        dir: std::fs::File,
        root: &Path,
        parent: &str,
        service: &crate::service_io::ServiceIo,
    ) -> Result<()> {
        for (name, directory) in host_fs::skill_children(&dir, ENTRIES - tree.nodes.len())? {
            let path = if parent.is_empty() {
                name.clone()
            } else {
                format!("{parent}/{name}")
            };
            check_path(&path)?;
            let op = if directory {
                "skills.readdir"
            } else {
                "skills.read"
            };
            service
                .check(op, serde_json::json!({"path":root.join(&path)}))
                .map_err(anyhow::Error::msg)?;
            let file = host_fs::skill_child(&dir, &name, directory)?;
            if directory {
                tree.insert(path.clone(), Node::Directory)?;
                visit(tree, file, root, &path, service)?;
            } else {
                let limit = tree.remaining() as u64;
                ensure!(file.metadata()?.len() <= limit, "skill file too large");
                let mut bytes = Vec::new();
                file.take(limit + 1).read_to_end(&mut bytes)?;
                tree.insert(path, Node::File(bytes.into()))?;
            }
        }
        Ok(())
    }
    service
        .check("skills.readdir", serde_json::json!({"path":root}))
        .map_err(anyhow::Error::msg)?;
    let mut tree = Tree::default();
    visit(&mut tree, host_fs::skill_root(&root)?, &root, "", service)?;
    Index::build(tree, "skill://host")
}

#[cfg(not(unix))]
pub(super) fn host(_: &str, _: &crate::service_io::ServiceIo) -> Result<Index> {
    bail!("host skills require descriptor-bound filesystem support")
}

#[cfg(test)]
mod tests {
    use super::*;
    const ENTRY: &[u8] = b"---\nname: daily\ndescription: Notes\n---\n";

    fn bundle() -> Tree {
        let mut tree = Tree::default();
        tree.replace("daily/SKILL.md".into(), ENTRY.into()).unwrap();
        tree
    }

    #[test]
    fn inclusive_file_and_byte_limits() {
        let mut tree = bundle();
        for i in 1..FILES {
            tree.replace(format!("daily/{i}"), Arc::from([])).unwrap();
        }
        assert!(Index::build(tree.clone(), "skill://host").is_ok());
        tree.replace("daily/overflow".into(), Arc::from([]))
            .unwrap();
        assert!(Index::build(tree, "skill://host").is_err());

        let mut tree = bundle();
        tree.replace("daily/data".into(), vec![1; BYTES - ENTRY.len()].into())
            .unwrap();
        assert!(Index::build(tree.clone(), "skill://host").is_ok());
        tree.replace("daily/overflow".into(), Arc::from([2]))
            .unwrap();
        assert!(Index::build(tree, "skill://host").is_err());
    }

    #[test]
    fn reject_invalid_metadata_and_paths() {
        for yaml in [
            "name: daily\ndescription: [",
            "name: daily\ndescription: '   '",
            "name: daily\ndescription: notes\nname: daily",
            "name: Daily\ndescription: notes",
            "name: other\ndescription: notes",
            "name: daily\ndescription: notes\nfoo: .nan",
            "name: daily\ndescription: notes\nrecursive: &a [*a]",
        ] {
            let mut tree = Tree::default();
            tree.replace(
                "daily/SKILL.md".into(),
                format!("---\n{yaml}\n---\n").into_bytes().into(),
            )
            .unwrap();
            assert!(Index::build(tree, "skill://host").is_err(), "{yaml}");
        }
        for invalid in [
            "", "a/..", "../x", "/a", "x//y", "x/./y", "a%2Fb", "a%5cb", "a\\b", "a\0b", "e\u{301}",
        ] {
            assert!(check_path(invalid).is_err(), "{invalid}");
        }
        let mut tree = bundle();
        assert!(
            tree.insert("daily/SKILL.md".into(), Node::Directory)
                .is_err()
        );
        assert!(
            tree.replace("daily/SKILL.md/other".into(), Arc::from([]))
                .is_err()
        );
        assert!(tree.replace("daily".into(), Arc::from([])).is_err());
        assert!(frontmatter(b"---\nname: daily\ndescription: x\n---\n\xff").is_err());
        assert!(
            frontmatter(
                format!("---\nname: daily\ndescription: {}\n---\n", "x".repeat(1025)).as_bytes()
            )
            .is_err()
        );
    }

    #[test]
    fn empty_nodes_and_depth_are_bounded() {
        let mut tree = Tree::default();
        for i in 0..ENTRIES {
            tree.insert(i.to_string(), Node::Directory).unwrap();
        }
        assert!(tree.insert("extra".into(), Node::Directory).is_err());
        assert!(check_path(&format!("{}x", "a/".repeat(32))).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn nofollow_even_after_a_directory_entry_is_swapped() {
        use crate::engine::host_fs;
        use std::{fs, os::unix::fs::symlink};
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("host");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("member"), b"original").unwrap();
        let dir = host_fs::skill_root(&root).unwrap();
        let (name, directory) = host_fs::skill_children(&dir, 1).unwrap().pop().unwrap();
        fs::rename(root.join("member"), tmp.path().join("outside")).unwrap();
        symlink(tmp.path().join("outside"), root.join("member")).unwrap();
        assert!(host_fs::skill_child(&dir, &name, directory).is_err());
        assert!(
            host(
                root.to_str().unwrap(),
                &crate::service_io::ServiceIo::for_tests()
            )
            .is_err()
        );
    }
}
