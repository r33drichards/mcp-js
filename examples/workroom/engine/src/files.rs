use anyhow::{Context, Result, bail, ensure};
use rustix::fd::OwnedFd;
use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags};
use serde::Deserialize;
use serde_json::{Value, json};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Component, Path};

const MAX_BYTES: usize = 64 * 1024;
const MAX_ENTRIES: usize = 200;

#[derive(Deserialize)]
#[serde(
    tag = "name",
    content = "arguments",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum Request {
    ListFiles { path: Option<String> },
    ReadFile { path: String },
    WriteFile { path: String, content: String },
}

pub fn run() -> Result<()> {
    let root = std::env::var_os("COWORK_WORKSPACE").context("No workspace selected")?;
    // Allow for JSON escaping six bytes per input byte.
    let max_request = 6 * MAX_BYTES + 32 * 1024;
    let mut bytes = Vec::new();
    io::stdin()
        .take(max_request as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= max_request,
        "Workspace request exceeds size limit"
    );
    let response = execute(Path::new(&root), serde_json::from_slice(&bytes)?)?;
    serde_json::to_writer(io::stdout().lock(), &response)?;
    Ok(())
}

fn dir_flags() -> OFlags {
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

fn components(path: &str) -> Result<Vec<&str>> {
    ensure!(!path.is_empty(), "Missing workspace path");
    let mut names = Vec::new();
    for component in Path::new(path).components() {
        match component {
            Component::Normal(name) => {
                let name = name.to_str().context("Expected a UTF-8 path")?;
                ensure!(!name.starts_with('.'), "Hidden paths are unavailable");
                names.push(name);
            }
            Component::CurDir => (),
            _ => bail!("Expected a relative path inside the selected workspace"),
        }
    }
    Ok(names)
}

fn open_directory(mut fd: OwnedFd, names: &[&str]) -> Result<OwnedFd> {
    for name in names {
        // Every lookup starts from an open directory. No component can redirect
        // the next lookup through a symlink to a different tree.
        fd = fs::openat(&fd, *name, dir_flags(), Mode::empty())
            .with_context(|| format!("Cannot open directory {name}"))?;
    }
    Ok(fd)
}

fn open_parent(root: OwnedFd, path: &str) -> Result<(OwnedFd, &str)> {
    let names = components(path)?;
    let (&name, parents) = names.split_last().context("Expected a filename")?;
    Ok((open_directory(root, parents)?, name))
}

fn open_root(path: &Path) -> Result<OwnedFd> {
    // The engine gives us the canonical absolute path selected by the user.
    // Refuse redirection if an ancestor was replaced since the selection.
    ensure!(path.is_absolute(), "Expected an absolute workspace path");
    let mut dir = fs::open("/", dir_flags(), Mode::empty())?;
    for component in path.components() {
        match component {
            Component::RootDir | Component::CurDir => (),
            Component::Normal(name) => dir = fs::openat(&dir, name, dir_flags(), Mode::empty())?,
            _ => bail!("Invalid workspace root"),
        }
    }
    Ok(dir)
}

fn execute(root: &Path, request: Request) -> Result<Value> {
    let root = open_root(root).context("Cannot open selected workspace")?;
    match request {
        Request::ListFiles { path } => {
            let names = components(path.as_deref().unwrap_or("."))?;
            let fd = open_directory(root, &names)?;
            let mut entries = Vec::new();
            let mut truncated = false;
            for entry in Dir::read_from(&fd)? {
                let entry = entry?;
                let Ok(name) = entry.file_name().to_str() else {
                    continue;
                };
                if name.starts_with('.') {
                    continue;
                }
                let ty = match entry.file_type() {
                    FileType::Unknown => match fs::statat(&fd, name, AtFlags::SYMLINK_NOFOLLOW) {
                        Ok(stat) => FileType::from_raw_mode(stat.st_mode),
                        Err(rustix::io::Errno::NOENT) => continue,
                        Err(error) => return Err(error.into()),
                    },
                    ty => ty,
                };
                let kind = match ty {
                    FileType::Directory => "directory",
                    FileType::RegularFile => "file",
                    _ => continue,
                };
                if entries.len() == MAX_ENTRIES {
                    truncated = true;
                    break;
                }
                entries.push((name.to_owned(), kind));
            }
            entries.sort_unstable();
            let entries: Vec<_> = entries
                .into_iter()
                .map(|(name, kind)| json!({ "name": name, "kind": kind }))
                .collect();
            Ok(json!({ "entries": entries, "truncated": truncated }))
        }
        Request::ReadFile { path } => {
            let (parent, name) = open_parent(root, &path)?;
            ensure!(
                FileType::from_raw_mode(
                    fs::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW)?.st_mode
                ) == FileType::RegularFile,
                "Expected a regular file"
            );
            let flags = OFlags::RDONLY
                | OFlags::NOFOLLOW
                | OFlags::CLOEXEC
                | OFlags::NONBLOCK
                | OFlags::NOCTTY;
            let file = File::from(fs::openat(parent, name, flags, Mode::empty())?);
            let metadata = file.metadata()?;
            ensure!(metadata.is_file(), "Expected a regular file");
            ensure!(metadata.len() <= MAX_BYTES as u64, "File exceeds 64 KiB");
            let mut content = String::new();
            file.take(MAX_BYTES as u64 + 1)
                .read_to_string(&mut content)
                .context("Expected a UTF-8 text file")?;
            ensure!(content.len() <= MAX_BYTES, "File exceeds 64 KiB");
            Ok(json!({ "path": path, "content": content }))
        }
        Request::WriteFile { path, content } => {
            ensure!(content.len() <= MAX_BYTES, "Content exceeds 64 KiB");
            let (parent, name) = open_parent(root, &path)?;
            publish(&parent, name, content.as_bytes())?;
            Ok(json!({ "path": path, "bytesWritten": content.len() }))
        }
    }
}

fn publish(parent: &OwnedFd, name: &str, data: &[u8]) -> Result<()> {
    // Write to a private, exclusively created staging file. linkat publishes
    // the complete inode only if the destination name does not already exist.
    let staging = format!(".cowork-{:032x}.tmp", rand::random::<u128>());
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = fs::openat(parent, staging.as_str(), flags, Mode::RUSR | Mode::WUSR)?;
    let result = (|| -> Result<()> {
        let mut file = File::from(fd);
        file.write_all(data)?;
        file.sync_all()?;
        fs::linkat(parent, staging.as_str(), parent, name, AtFlags::empty())
            .context("Cannot create file; choose a new filename in an existing directory")?;
        Ok(())
    })();
    let cleanup = fs::unlinkat(parent, staging.as_str(), AtFlags::empty());
    result?;
    cleanup.context("File created, but the temporary name could not be removed")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    struct Fixture(std::path::PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("cowork-files-{:032x}", rand::random::<u128>()));
            fs::create_dir(&path).unwrap();
            Self(path.canonicalize().unwrap())
        }
        fn tool(&self, name: &str, args: Value) -> Result<Value> {
            execute(
                &self.0,
                serde_json::from_value(json!({"name":name,"arguments":args}))?,
            )
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn writes_and_reads_utf8_creates_once() {
        let root = Fixture::new();
        fs::create_dir(root.0.join("drafts")).unwrap();
        let args = json!({"path":"drafts/a b.txt","content":"café"});
        assert_eq!(
            root.tool("write_file", args.clone()).unwrap()["bytesWritten"],
            5
        );
        assert!(root.tool("write_file", args).is_err());
        assert_eq!(
            root.tool("read_file", json!({"path":"drafts/a b.txt"}))
                .unwrap()["content"],
            "café"
        );
        assert_eq!(
            root.tool("list_files", json!({"path":"drafts"})).unwrap(),
            json!({"entries":[{"name":"a b.txt","kind":"file"}],"truncated":false})
        );
    }

    #[test]
    fn blocked_paths_and_size_limits() {
        let root = Fixture::new();
        let outside = Fixture::new();
        fs::write(outside.0.join("private"), "secret").unwrap();
        symlink(&outside.0, root.0.join("link")).unwrap();
        symlink(outside.0.join("private"), root.0.join("filelink")).unwrap();
        for p in [
            "../file",
            "/file",
            "link/private",
            "filelink",
            ".git/config",
            ".secret",
        ] {
            assert!(root.tool("read_file", json!({"path":p})).is_err());
            assert!(
                root.tool("write_file", json!({"path":p,"content":"new"}))
                    .is_err()
            );
        }
        assert_eq!(fs::read(outside.0.join("private")).unwrap(), b"secret");
        assert_eq!(
            root.tool("list_files", json!({})).unwrap()["entries"],
            json!([])
        );
        let large = "x".repeat(MAX_BYTES + 1);
        fs::write(root.0.join("large"), &large).unwrap();
        assert!(root.tool("read_file", json!({"path":"large"})).is_err());
        assert!(
            root.tool("write_file", json!({"path":"too-big","content":large}))
                .is_err()
        );
        assert!(!root.0.join("too-big").exists());
    }

    #[test]
    fn rejects_replaced_workspace_ancestor() {
        let root = Fixture::new();
        let outside = Fixture::new();
        fs::create_dir(outside.0.join("child")).unwrap();
        symlink(&outside.0, root.0.join("moved")).unwrap();
        let input = json!({"name":"write_file","arguments":{"path":"new","content":"text"}});
        assert!(
            execute(
                &root.0.join("moved/child"),
                serde_json::from_value(input).unwrap()
            )
            .is_err()
        );
        assert!(!outside.0.join("child/new").exists());
    }

    #[test]
    fn competing_creates_publish_one_complete_file() {
        let root = Fixture::new();
        let content_a = "a".repeat(MAX_BYTES);
        let content_b = "b".repeat(MAX_BYTES);
        let winners = std::thread::scope(|scope| {
            let a =
                scope.spawn(|| root.tool("write_file", json!({"path":"out","content":content_a})));
            let b =
                scope.spawn(|| root.tool("write_file", json!({"path":"out","content":content_b})));
            [a.join().unwrap(), b.join().unwrap()]
                .into_iter()
                .filter(Result::is_ok)
                .count()
        });
        assert_eq!(winners, 1);
        let stored = fs::read_to_string(root.0.join("out")).unwrap();
        assert!(stored == content_a || stored == content_b);
        assert_eq!(fs::read_dir(&root.0).unwrap().count(), 1);
    }

    #[test]
    fn listing_signals_omitted_entries() {
        let root = Fixture::new();
        for i in 0..=MAX_ENTRIES {
            fs::write(root.0.join(format!("entry-{i}")), "").unwrap();
        }
        let result = root.tool("list_files", json!({})).unwrap();
        assert_eq!(result["truncated"], true);
        assert_eq!(result["entries"].as_array().unwrap().len(), MAX_ENTRIES);
    }
}
