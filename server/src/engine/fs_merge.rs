use crate::engine::fs_store::{Entry, FsStore, Manifest};
use crate::engine::fs_tree::{path_of, TreeChild, TreeNode};
use std::collections::BTreeSet;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

#[derive(Clone, Copy, PartialEq, Eq, Debug, uniffi::Enum)]
pub enum Prefer {
    None,
    Ours,
    Theirs,
}

impl Prefer {
    pub fn parse(s: Option<&str>) -> Result<Prefer, String> {
        match s.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
            None | Some("") | Some("none") => Ok(Prefer::None),
            Some("ours") => Ok(Prefer::Ours),
            Some("theirs") => Ok(Prefer::Theirs),
            Some(other) => Err(format!("invalid prefer '{other}': expected ours|theirs|none")),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeConflict {
    pub path: PathBuf,
    pub base: Option<Entry>,
    pub ours: Option<Entry>,
    pub theirs: Option<Entry>,
}

#[derive(Debug, Default)]
pub struct MergeResult {
    pub merged: Manifest,
    pub conflicts: Vec<MergeConflict>,
}

pub fn merge_manifests(
    base: Option<&Manifest>,
    ours: &Manifest,
    theirs: &Manifest,
    prefer: Prefer,
) -> MergeResult {
    let mut paths: BTreeSet<&PathBuf> = BTreeSet::new();
    if let Some(b) = base {
        paths.extend(b.entries.keys());
    }
    paths.extend(ours.entries.keys());
    paths.extend(theirs.entries.keys());

    let mut merged = Manifest::default();
    let mut conflicts = Vec::new();

    for path in paths {
        let b = base.and_then(|m| m.entries.get(path));
        let o = ours.entries.get(path);
        let t = theirs.entries.get(path);

        let chosen: Option<Option<&Entry>> = if o == t {
            Some(o)
        } else if o == b {
            Some(t)
        } else if t == b {
            Some(o)
        } else {
            match prefer {
                Prefer::Ours => Some(o),
                Prefer::Theirs => Some(t),
                Prefer::None => None,
            }
        };

        match chosen {
            Some(Some(e)) => {
                merged.entries.insert(path.clone(), e.clone());
            }
            Some(None) => {   }
            None => conflicts.push(MergeConflict {
                path: path.clone(),
                base: b.cloned(),
                ours: o.cloned(),
                theirs: t.cloned(),
            }),
        }
    }

    MergeResult { merged, conflicts }
}


pub struct TreeMergeOutcome {
    pub root: [u8; 32],
    pub conflicts: Vec<MergeConflict>,
}

pub async fn merge_trees(
    store: &FsStore,
    base: Option<[u8; 32]>,
    ours: Option<[u8; 32]>,
    theirs: Option<[u8; 32]>,
    prefer: Prefer,
) -> anyhow::Result<TreeMergeOutcome> {
    let (root, conflicts) = merge_node(store, base, ours, theirs, prefer, Vec::new()).await?;
    let root = match root {
        Some(h) => h,
        None => store.put_node(&TreeNode::default()).await?,
    };
    Ok(TreeMergeOutcome { root, conflicts })
}

enum FileDecision {
    Take(Option<Entry>),
    Conflict,
}

fn decide_file(
    b: &Option<Entry>,
    o: &Option<Entry>,
    t: &Option<Entry>,
    prefer: Prefer,
) -> FileDecision {
    if o == t {
        FileDecision::Take(o.clone())
    } else if o == b {
        FileDecision::Take(t.clone())
    } else if t == b {
        FileDecision::Take(o.clone())
    } else {
        match prefer {
            Prefer::Ours => FileDecision::Take(o.clone()),
            Prefer::Theirs => FileDecision::Take(t.clone()),
            Prefer::None => FileDecision::Conflict,
        }
    }
}

async fn load_opt(
    store: &FsStore,
    id: Option<[u8; 32]>,
) -> anyhow::Result<Option<Arc<TreeNode>>> {
    match id {
        Some(h) => Ok(Some(store.get_node(&h).await?)),
        None => Ok(None),
    }
}

fn child_of(node: &Option<Arc<TreeNode>>, name: &str) -> TreeChild {
    node.as_ref()
        .and_then(|n| n.children.get(name).cloned())
        .unwrap_or_default()
}

#[allow(clippy::type_complexity)]
fn merge_node<'a>(
    store: &'a FsStore,
    base: Option<[u8; 32]>,
    ours: Option<[u8; 32]>,
    theirs: Option<[u8; 32]>,
    prefer: Prefer,
    prefix: Vec<String>,
) -> Pin<Box<dyn Future<Output = anyhow::Result<(Option<[u8; 32]>, Vec<MergeConflict>)>> + Send + 'a>>
{
    Box::pin(async move {
        if ours == theirs {
            return Ok((ours, Vec::new()));
        }
        if base == ours {
            return Ok((theirs, Vec::new()));
        }
        if base == theirs {
            return Ok((ours, Vec::new()));
        }

        let bn = load_opt(store, base).await?;
        let on = load_opt(store, ours).await?;
        let tn = load_opt(store, theirs).await?;

        let mut names: BTreeSet<String> = BTreeSet::new();
        for n in [bn.as_ref(), on.as_ref(), tn.as_ref()].into_iter().flatten() {
            names.extend(n.children.keys().cloned());
        }

        let mut out = TreeNode::default();
        let mut conflicts = Vec::new();
        for name in names {
            let bc = child_of(&bn, &name);
            let oc = child_of(&on, &name);
            let tc = child_of(&tn, &name);
            let mut child = TreeChild::default();

            match decide_file(&bc.file, &oc.file, &tc.file, prefer) {
                FileDecision::Take(f) => child.file = f,
                FileDecision::Conflict => {
                    let mut p = prefix.clone();
                    p.push(name.clone());
                    conflicts.push(MergeConflict {
                        path: path_of(&p),
                        base: bc.file.clone(),
                        ours: oc.file.clone(),
                        theirs: tc.file.clone(),
                    });
                }
            }

            child.dir = if oc.dir == tc.dir {
                oc.dir
            } else if bc.dir == oc.dir {
                tc.dir
            } else if bc.dir == tc.dir {
                oc.dir
            } else {
                let mut cp = prefix.clone();
                cp.push(name.clone());
                let (d, mut sub) =
                    merge_node(store, bc.dir, oc.dir, tc.dir, prefer, cp).await?;
                conflicts.append(&mut sub);
                d
            };

            if !child.is_empty() {
                out.children.insert(name, child);
            }
        }

        let id = if out.children.is_empty() {
            None
        } else {
            Some(store.put_node(&out).await?)
        };
        Ok((id, conflicts))
    })
}
