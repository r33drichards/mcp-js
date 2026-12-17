//! Optional guest filesystem. The mounted backend only accepts paths beneath
//! /data. The memory backend belongs to one run_js call, even over stdio.
use std::collections::BTreeMap;
use std::io::{self, Error, ErrorKind};

use rquickjs::{Ctx, Exception, Function, IntoJs, TypedArray, Value, function::MutFn};

use crate::policy::Policy;

const ROOT: &str = "/data";
const MAX_FILE: usize = 256 * 1024;
const MAX_TRANSFER: usize = 1024 * 1024;
const MAX_OPERATIONS: usize = 128;
const MAX_ENTRIES: usize = 256;

enum Storage {
    // None marks a directory.
    Memory(BTreeMap<String, Option<Vec<u8>>>),
    Mounted { writable: bool },
}

enum Reply {
    Done,
    Bytes(Vec<u8>),
    Names(Vec<String>),
    Stat { directory: bool, size: u64 },
}

fn valid_path(path: &str) -> bool {
    if path == ROOT {
        return true;
    }
    let Some(relative) = path.strip_prefix("/data/") else {
        return false;
    };
    path.len() <= 1024
        && !relative.contains(['\\', ':'])
        && !relative.chars().any(char::is_control)
        && relative.split('/').count() <= 16
        && relative
            .split('/')
            .all(|part| !matches!(part, "" | "." | "..") && part.len() <= 255)
}

pub fn install<'js>(ctx: &Ctx<'js>, policy: Policy) -> rquickjs::Result<()> {
    let mut storage = match std::env::var("MCP_JS_FS").as_deref() {
        Ok("memory") => Storage::Memory(BTreeMap::from([(ROOT.to_string(), None)])),
        Ok("read") => Storage::Mounted { writable: false },
        Ok("readwrite") => Storage::Mounted { writable: true },
        _ => return Ok(()),
    };
    let mut operations = MAX_OPERATIONS;
    let mut remaining = MAX_TRANSFER;
    let access = MutFn::new(
        move |ctx: Ctx<'js>, op: String, path: String, arg: Value<'js>| {
            let fail = |message: &str| Exception::throw_message(&ctx, message);
            operations = operations
                .checked_sub(1)
                .ok_or_else(|| fail("Filesystem operation limit exceeded"))?;
            if !valid_path(&path) {
                return Err(fail("Expected a clean absolute path under /data"));
            }
            if !policy.allow(
                "filesystem",
                &serde_json::json!({"operation": op, "path": path}),
            ) {
                return Err(fail("Filesystem operation denied by policy"));
            }
            if matches!(op.as_str(), "writeFile" | "mkdir")
                && matches!(storage, Storage::Mounted { writable: false })
            {
                return Err(fail("Filesystem is read-only"));
            }
            let limit = remaining.min(MAX_FILE);
            let data = if op == "writeFile" {
                let bytes = if let Some(text) = arg.as_string() {
                    text.to_string()?.into_bytes()
                } else {
                    let array = TypedArray::<u8>::from_value(arg.clone())?;
                    // SAFETY: Copy immediately, without re-entering JS while borrowed.
                    unsafe { array.as_bytes() }
                        .filter(|bytes| bytes.len() <= limit)
                        .map(<[u8]>::to_vec)
                        .ok_or_else(|| fail("Filesystem byte limit exceeded or buffer detached"))?
                };
                remaining -= bytes.len().min(remaining);
                if bytes.len() > limit {
                    return Err(fail("Filesystem byte limit exceeded"));
                }
                bytes
            } else {
                Vec::new()
            };
            let response = match &mut storage {
                Storage::Memory(nodes) => memory(nodes, &op, &path, data),
                Storage::Mounted { .. } => mounted::access(&op, &path, &data, limit),
            }
            .map_err(|err| fail(&format!("fs.{op}: {err}")))?;
            match response {
                Reply::Done => ().into_js(&ctx),
                Reply::Names(names) => names.into_js(&ctx),
                Reply::Stat { directory, size } => {
                    let info = rquickjs::Object::new(ctx.clone())?;
                    info.set("directory", directory)?;
                    info.set("size", size)?;
                    Ok(info.into_value())
                }
                Reply::Bytes(bytes) => {
                    remaining -= bytes.len().min(remaining);
                    if bytes.len() > limit {
                        return Err(fail("Filesystem byte limit exceeded"));
                    }
                    if arg.as_bool() == Some(true) {
                        String::from_utf8_lossy(&bytes).as_ref().into_js(&ctx)
                    } else {
                        Ok(TypedArray::<u8>::new_copy(ctx.clone(), &bytes)?.into_value())
                    }
                }
            }
        },
    );
    let bootstrap: Function = ctx.eval(include_str!("files.js"))?;
    bootstrap.call((Function::new(ctx.clone(), access)?,))
}

fn memory(
    nodes: &mut BTreeMap<String, Option<Vec<u8>>>,
    op: &str,
    path: &str,
    data: Vec<u8>,
) -> io::Result<Reply> {
    match op {
        "writeFile" | "mkdir" => {
            if nodes.get(path) == Some(&None) {
                return Err(ErrorKind::IsADirectory.into());
            }
            if op == "mkdir" && nodes.contains_key(path) {
                return Err(ErrorKind::AlreadyExists.into());
            }
            let parent = path.rsplit_once('/').ok_or(ErrorKind::InvalidInput)?.0;
            if nodes.get(parent) != Some(&None) {
                return Err(ErrorKind::NotADirectory.into());
            }
            nodes.insert(path.to_string(), (op == "writeFile").then_some(data));
            Ok(Reply::Done)
        }
        _ => {
            let node = nodes.get(path).ok_or(ErrorKind::NotFound)?;
            match op {
                "stat" => Ok(Reply::Stat {
                    directory: node.is_none(),
                    size: node.as_ref().map_or(0, |b| b.len() as u64),
                }),
                "readFile" => Ok(Reply::Bytes(node.clone().ok_or(ErrorKind::IsADirectory)?)),
                "readdir" if node.is_none() => Ok(Reply::Names(
                    nodes
                        .keys()
                        .filter_map(|key| {
                            let (parent, name) = key.rsplit_once('/')?;
                            (parent == path).then(|| name.to_string())
                        })
                        .collect(),
                )),
                "readdir" => Err(ErrorKind::NotADirectory.into()),
                _ => Err(ErrorKind::InvalidInput.into()),
            }
        }
    }
}

#[cfg(not(target_os = "wasi"))]
mod mounted {
    use super::*;
    pub fn access(_: &str, _: &str, _: &[u8], _: usize) -> io::Result<Reply> {
        Err(Error::other("Mounted storage requires WASI"))
    }
}

#[cfg(target_os = "wasi")]
mod mounted {
    use super::*;
    use std::ffi::{CStr, CString};
    use std::fs::File;
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd};

    const DIRECTORY: i32 = libc::O_DIRECTORY | libc::O_RDONLY;
    const SAFE_OPEN: i32 = libc::O_NOFOLLOW | libc::O_NONBLOCK;

    // Wasmer exposes volumes under a virtual root. Anchor at /data and open
    // each component relative to a directory descriptor, never following links.
    fn opened(fd: i32) -> io::Result<File> {
        if fd < 0 {
            return Err(Error::last_os_error());
        }
        // SAFETY: Called only with newly opened descriptors owned by us.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    fn child(parent: &File, name: &CStr, flags: i32) -> io::Result<File> {
        // SAFETY: fd and NUL-terminated component are live for the call.
        opened(unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags | SAFE_OPEN, 0o600) })
    }

    pub fn access(op: &str, path: &str, data: &[u8], limit: usize) -> io::Result<Reply> {
        // SAFETY: Fixed, NUL-terminated WASI path.
        let mut parent = opened(unsafe { libc::open(c"/data".as_ptr(), DIRECTORY | SAFE_OPEN) })?;
        let mut components = path.split('/');
        // Discard the leading slash and the validated root name.
        components.next();
        components.next();
        let last = components.next_back();
        for component in components {
            parent = child(&parent, &CString::new(component)?, DIRECTORY)?;
        }
        let Some(last) = last else {
            return match op {
                "readdir" => list(parent),
                "stat" => Ok(Reply::Stat {
                    directory: true,
                    size: 0,
                }),
                _ => Err(ErrorKind::IsADirectory.into()),
            };
        };
        let name = CString::new(last)?;
        if op == "mkdir" {
            // SAFETY: Parent fd and single checked name stay live through mkdirat.
            if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
                return Err(Error::last_os_error());
            }
            return Ok(Reply::Done);
        }
        if op == "readdir" {
            return list(child(&parent, &name, DIRECTORY)?);
        }
        let flags = if op == "writeFile" {
            libc::O_WRONLY | libc::O_CREAT
        } else {
            libc::O_RDONLY
        };
        let mut file = child(&parent, &name, flags)?;
        let metadata = file.metadata()?;
        if op == "stat" && metadata.is_dir() {
            return Ok(Reply::Stat {
                directory: true,
                size: 0,
            });
        }
        if !metadata.is_file() {
            return Err(Error::other("Expected a regular file"));
        }
        match op {
            "stat" => Ok(Reply::Stat {
                directory: false,
                size: metadata.len(),
            }),
            "readFile" => {
                let mut bytes = Vec::new();
                file.take((limit + 1) as u64).read_to_end(&mut bytes)?;
                Ok(Reply::Bytes(bytes))
            }
            "writeFile" => {
                file.set_len(0)?;
                file.write_all(data)?;
                Ok(Reply::Done)
            }
            _ => Err(ErrorKind::InvalidInput.into()),
        }
    }

    fn list(dir: File) -> io::Result<Reply> {
        // SAFETY: fdopendir takes ownership only on success. Read each NUL-
        // terminated entry before the next readdir and always close the stream.
        unsafe {
            let stream = libc::fdopendir(dir.as_raw_fd());
            if stream.is_null() {
                return Err(Error::last_os_error());
            }
            let _ = dir.into_raw_fd();
            let mut names = Vec::new();
            let result = loop {
                *libc::__errno_location() = 0;
                let entry = libc::readdir(stream);
                if entry.is_null() {
                    if *libc::__errno_location() != 0 {
                        break Err(Error::last_os_error());
                    }
                    names.sort_unstable();
                    break Ok(Reply::Names(names));
                }
                let name = CStr::from_ptr((*entry).d_name.as_ptr());
                if !matches!(name.to_bytes(), b"." | b"..") {
                    if names.len() >= MAX_ENTRIES || name.to_bytes().len() > 255 {
                        break Err(Error::other("Directory listing limit exceeded"));
                    }
                    names.push(name.to_string_lossy().into_owned());
                }
            };
            libc::closedir(stream);
            result
        }
    }
}
