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
#[cfg(target_os = "wasi")]
const MAX_ENTRIES: usize = 256;

struct Stat {
    directory: bool,
    size: u64,
}

trait Storage {
    fn stat(&self, path: &str) -> io::Result<Stat>;
    fn read_file(&self, path: &str, limit: usize) -> io::Result<Vec<u8>>;
    fn read_dir(&self, path: &str) -> io::Result<Vec<String>>;

    // Request the write capability before decoding or charging a guest buffer.
    fn writer(&mut self) -> Option<&mut dyn Writer>;
}

trait Writer {
    fn write_file(&mut self, path: &str, data: Vec<u8>) -> io::Result<()>;
    fn mkdir(&mut self, path: &str) -> io::Result<()>;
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
    let mut storage: Box<dyn Storage> = match policy.settings.filesystem.as_deref() {
        Some("memory") => Box::new(Memory(BTreeMap::from([(ROOT.to_owned(), None)]))),
        Some("read") => Box::new(Mounted(None)),
        Some("readwrite") => Box::new(Mounted(Some(MountWriter))),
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
            let failed = |err: io::Error| fail(&format!("fs.{op}: {err}"));
            let readonly = || fail("Filesystem is read-only");
            let limit = remaining.min(MAX_FILE);
            match op.as_str() {
                "mkdir" => {
                    let writer = storage.writer().ok_or_else(readonly)?;
                    writer.mkdir(&path).map_err(failed)?;
                    ().into_js(&ctx)
                }
                "writeFile" => {
                    let writer = storage.writer().ok_or_else(readonly)?;
                    let bytes = if let Some(text) = arg.as_string() {
                        text.to_string()?.into_bytes()
                    } else {
                        let array = TypedArray::<u8>::from_value(arg)?;
                        // SAFETY: Copy immediately, without re-entering JS while borrowed.
                        unsafe { array.as_bytes() }
                            .filter(|bytes| bytes.len() <= limit)
                            .map(<[u8]>::to_vec)
                            .ok_or_else(|| {
                                fail("Filesystem byte limit exceeded or buffer detached")
                            })?
                    };
                    remaining -= bytes.len().min(remaining);
                    if bytes.len() > limit {
                        return Err(fail("Filesystem byte limit exceeded"));
                    }
                    writer.write_file(&path, bytes).map_err(failed)?;
                    ().into_js(&ctx)
                }
                "readdir" => storage.read_dir(&path).map_err(failed)?.into_js(&ctx),
                "stat" => {
                    let stat = storage.stat(&path).map_err(failed)?;
                    let info = rquickjs::Object::new(ctx.clone())?;
                    info.set("directory", stat.directory)?;
                    info.set("size", stat.size)?;
                    Ok(info.into_value())
                }
                "readFile" => {
                    let bytes = storage.read_file(&path, limit).map_err(failed)?;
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
                _ => Err(failed(ErrorKind::InvalidInput.into())),
            }
        },
    );
    let bootstrap: Function = ctx.eval(include_str!("files.js"))?;
    bootstrap.call((Function::new(ctx.clone(), access)?,))
}

// None marks a directory.
struct Memory(BTreeMap<String, Option<Vec<u8>>>);

impl Memory {
    fn node(&self, path: &str) -> io::Result<&Option<Vec<u8>>> {
        self.0.get(path).ok_or(ErrorKind::NotFound.into())
    }

    fn insert(&mut self, path: &str, data: Option<Vec<u8>>) -> io::Result<()> {
        if self.0.get(path) == Some(&None) {
            return Err(ErrorKind::IsADirectory.into());
        }
        if data.is_none() && self.0.contains_key(path) {
            return Err(ErrorKind::AlreadyExists.into());
        }
        let parent = path.rsplit_once('/').ok_or(ErrorKind::InvalidInput)?.0;
        if self.0.get(parent) != Some(&None) {
            return Err(ErrorKind::NotADirectory.into());
        }
        self.0.insert(path.to_owned(), data);
        Ok(())
    }
}

impl Storage for Memory {
    fn stat(&self, path: &str) -> io::Result<Stat> {
        let node = self.node(path)?;
        Ok(Stat {
            directory: node.is_none(),
            size: node.as_ref().map_or(0, |b| b.len() as u64),
        })
    }

    fn read_file(&self, path: &str, _limit: usize) -> io::Result<Vec<u8>> {
        self.node(path)?
            .clone()
            .ok_or(ErrorKind::IsADirectory.into())
    }

    fn read_dir(&self, path: &str) -> io::Result<Vec<String>> {
        if self.node(path)?.is_some() {
            return Err(ErrorKind::NotADirectory.into());
        }
        Ok(self
            .0
            .keys()
            .filter_map(|key| {
                let (parent, name) = key.rsplit_once('/')?;
                (parent == path).then(|| name.to_string())
            })
            .collect())
    }

    fn writer(&mut self) -> Option<&mut dyn Writer> {
        Some(self)
    }
}

impl Writer for Memory {
    fn write_file(&mut self, path: &str, data: Vec<u8>) -> io::Result<()> {
        self.insert(path, Some(data))
    }

    fn mkdir(&mut self, path: &str) -> io::Result<()> {
        self.insert(path, None)
    }
}

struct Mounted(Option<MountWriter>);
struct MountWriter;

impl Storage for Mounted {
    fn stat(&self, path: &str) -> io::Result<Stat> {
        mounted::stat(path)
    }

    fn read_file(&self, path: &str, limit: usize) -> io::Result<Vec<u8>> {
        mounted::read_file(path, limit)
    }

    fn read_dir(&self, path: &str) -> io::Result<Vec<String>> {
        mounted::read_dir(path)
    }

    fn writer(&mut self) -> Option<&mut dyn Writer> {
        self.0.as_mut().map(|writer| writer as &mut dyn Writer)
    }
}

impl Writer for MountWriter {
    fn write_file(&mut self, path: &str, data: Vec<u8>) -> io::Result<()> {
        mounted::write_file(path, &data)
    }

    fn mkdir(&mut self, path: &str) -> io::Result<()> {
        mounted::mkdir(path)
    }
}

#[cfg(not(target_os = "wasi"))]
mod mounted {
    use super::*;
    fn unsupported() -> Error {
        Error::other("Mounted storage requires WASI")
    }

    pub fn stat(_: &str) -> io::Result<Stat> {
        Err(unsupported())
    }
    pub fn read_file(_: &str, _: usize) -> io::Result<Vec<u8>> {
        Err(unsupported())
    }
    pub fn read_dir(_: &str) -> io::Result<Vec<String>> {
        Err(unsupported())
    }
    pub fn write_file(_: &str, _: &[u8]) -> io::Result<()> {
        Err(unsupported())
    }
    pub fn mkdir(_: &str) -> io::Result<()> {
        Err(unsupported())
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

    fn resolve(path: &str) -> io::Result<(File, Option<CString>)> {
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
        Ok((parent, last.map(CString::new).transpose()?))
    }

    fn regular_file(path: &str, flags: i32) -> io::Result<File> {
        let (parent, name) = resolve(path)?;
        let name = name.ok_or(ErrorKind::IsADirectory)?;
        let file = child(&parent, &name, flags)?;
        if !file.metadata()?.is_file() {
            return Err(Error::other("Expected a regular file"));
        }
        Ok(file)
    }

    pub fn stat(path: &str) -> io::Result<Stat> {
        let (parent, name) = resolve(path)?;
        let Some(name) = name else {
            return Ok(Stat {
                directory: true,
                size: 0,
            });
        };
        let metadata = child(&parent, &name, libc::O_RDONLY)?.metadata()?;
        if metadata.is_dir() {
            return Ok(Stat {
                directory: true,
                size: 0,
            });
        }
        if !metadata.is_file() {
            return Err(Error::other("Expected a regular file"));
        }
        Ok(Stat {
            directory: false,
            size: metadata.len(),
        })
    }

    pub fn read_file(path: &str, limit: usize) -> io::Result<Vec<u8>> {
        let file = regular_file(path, libc::O_RDONLY)?;
        let mut bytes = Vec::new();
        file.take((limit + 1) as u64).read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    pub fn write_file(path: &str, data: &[u8]) -> io::Result<()> {
        let mut file = regular_file(path, libc::O_WRONLY | libc::O_CREAT)?;
        file.set_len(0)?;
        file.write_all(data)
    }

    pub fn mkdir(path: &str) -> io::Result<()> {
        let (parent, name) = resolve(path)?;
        let name = name.ok_or(ErrorKind::IsADirectory)?;
        // SAFETY: Parent fd and single checked name stay live through mkdirat.
        if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o700) } != 0 {
            return Err(Error::last_os_error());
        }
        Ok(())
    }

    pub fn read_dir(path: &str) -> io::Result<Vec<String>> {
        let (parent, name) = resolve(path)?;
        let dir = match name {
            Some(name) => child(&parent, &name, DIRECTORY)?,
            None => parent,
        };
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
                    break Ok(names);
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
