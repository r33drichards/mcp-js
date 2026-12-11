use crate::engine::fs_store::Entry;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

pub const TREE_PREFIX: &str = "fstree:";

pub fn tree_key(hash: &[u8; 32]) -> String {
    let mut s = String::with_capacity(TREE_PREFIX.len() + 64);
    s.push_str(TREE_PREFIX);
    for b in hash {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug, Default)]
pub struct TreeChild {
    pub file: Option<Entry>,
    pub dir: Option<[u8; 32]>,
}

impl TreeChild {
    pub fn is_empty(&self) -> bool {
        self.file.is_none() && self.dir.is_none()
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq, Debug, Default)]
pub struct TreeNode {
    pub children: BTreeMap<String, TreeChild>,
}

pub fn components_of(p: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for c in p.components() {
        match c {
            Component::Normal(s) => out.push(s.to_string_lossy().into_owned()),
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    out
}

pub fn path_of(comps: &[String]) -> PathBuf {
    let mut p = PathBuf::new();
    for c in comps {
        p.push(c);
    }
    p
}
