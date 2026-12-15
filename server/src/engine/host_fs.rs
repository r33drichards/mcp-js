//! Descriptor-bound host filesystem operations.
//!
//! Policy evaluation happens before these helpers are called.  Policy paths are
//! first normalized with [`normalize_follow`] or [`normalize_nofollow`]; every
//! helper then opens that normalized object (or its parent directory), verifies
//! the descriptor's effective path, and performs the operation through the same
//! descriptor.  This prevents a pathname from being redirected by `..`, a
//! symlink replacement, or an ancestor replacement between policy and use.

use std::fs::{File, Metadata};
use std::io;

#[cfg(unix)]
mod imp {
    use super::*;
    use std::ffi::{CStr, CString, OsStr, OsString};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    #[cfg(target_os = "macos")]
    use std::os::unix::ffi::OsStringExt;
    use std::path::{Path, PathBuf};

    fn invalid_path(message: impl Into<String>) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidInput, message.into())
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn unsupported_platform() -> io::Error {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "descriptor-bound host filesystem access is supported on Linux and macOS",
        )
    }

    fn absolute(path: &str) -> io::Result<PathBuf> {
        let path = Path::new(path);
        if path.is_absolute() {
            Ok(path.to_path_buf())
        } else {
            Ok(std::env::current_dir()?.join(path))
        }
    }

    fn path_string(path: PathBuf) -> io::Result<String> {
        path.into_os_string()
            .into_string()
            .map_err(|_| invalid_path("resolved filesystem path is not valid UTF-8"))
    }

    fn canonical_candidate(path: &Path) -> io::Result<PathBuf> {
        let mut probe = path.to_path_buf();
        let mut suffix = Vec::<OsString>::new();
        loop {
            match std::fs::canonicalize(&probe) {
                Ok(mut canonical) => {
                    for component in suffix.iter().rev() {
                        canonical.push(component);
                    }
                    return Ok(canonical);
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let component = probe.file_name().ok_or_else(|| {
                        invalid_path(format!(
                            "cannot resolve missing filesystem path {}",
                            path.display()
                        ))
                    })?;
                    if component == OsStr::new(".") || component == OsStr::new("..") {
                        return Err(invalid_path(format!(
                            "unresolved filesystem path contains {}",
                            component.to_string_lossy()
                        )));
                    }
                    suffix.push(component.to_os_string());
                    if !probe.pop() {
                        return Err(error);
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn normalize_follow_inner(path: &Path, symlink_depth: usize) -> io::Result<PathBuf> {
        if symlink_depth > 40 {
            return Err(io::Error::from_raw_os_error(libc::ELOOP));
        }
        match std::fs::canonicalize(path) {
            Ok(canonical) => Ok(canonical),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // Preserve normal follow semantics for a dangling final symlink:
                // policy receives the target candidate, not the link's pathname.
                if let Ok(metadata) = std::fs::symlink_metadata(path) {
                    if metadata.file_type().is_symlink() {
                        let target = std::fs::read_link(path)?;
                        let target = if target.is_absolute() {
                            target
                        } else {
                            path.parent().unwrap_or_else(|| Path::new("/")).join(target)
                        };
                        return normalize_follow_inner(&target, symlink_depth + 1);
                    }
                }
                canonical_candidate(path)
            }
            Err(error) => Err(error),
        }
    }

    /// Resolve `..` and every currently existing symlink.  A missing suffix is
    /// appended only after its deepest existing ancestor has been canonicalized.
    pub fn normalize_follow(path: &str) -> io::Result<String> {
        path_string(normalize_follow_inner(&absolute(path)?, 0)?)
    }

    /// Resolve the parent directory but retain the final component itself.
    /// This matches lstat/readlink/remove/rename and creation semantics.
    pub fn normalize_nofollow(path: &str) -> io::Result<String> {
        let absolute = absolute(path)?;
        let Some(name) = absolute.file_name() else {
            return path_string(std::fs::canonicalize(absolute)?);
        };
        let parent = absolute.parent().ok_or_else(|| {
            invalid_path(format!("filesystem path has no parent directory: {path}"))
        })?;
        let parent = canonical_candidate(parent)?;
        path_string(parent.join(name))
    }

    /// Resolve a symlink target using the directory containing the link, while
    /// retaining the caller's original target string for the eventual symlink.
    pub fn normalize_symlink_target(link: &str, target: &str) -> io::Result<String> {
        let target = Path::new(target);
        let candidate = if target.is_absolute() {
            target.to_path_buf()
        } else {
            Path::new(link)
                .parent()
                .ok_or_else(|| invalid_path("symlink path has no parent directory"))?
                .join(target)
        };
        path_string(normalize_follow_inner(&candidate, 0)?)
    }

    fn c_path(path: &Path) -> io::Result<CString> {
        CString::new(path.as_os_str().as_bytes())
            .map_err(|_| invalid_path(format!("filesystem path contains NUL: {}", path.display())))
    }

    fn c_name(name: &OsStr) -> io::Result<CString> {
        CString::new(name.as_bytes()).map_err(|_| invalid_path("filesystem name contains NUL"))
    }

    #[cfg(target_os = "linux")]
    fn descriptor_path(file: &File) -> io::Result<PathBuf> {
        std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
    }

    #[cfg(target_os = "macos")]
    fn descriptor_path(file: &File) -> io::Result<PathBuf> {
        let mut buffer = vec![0_i8; libc::PATH_MAX as usize];
        // SAFETY: `buffer` is writable for PATH_MAX bytes and `file` owns a
        // valid descriptor for the duration of the fcntl call.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, buffer.as_mut_ptr()) } == -1 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: F_GETPATH writes a NUL-terminated path on success.
        let bytes = unsafe { CStr::from_ptr(buffer.as_ptr()) }.to_bytes();
        Ok(PathBuf::from(OsString::from_vec(bytes.to_vec())))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn descriptor_path(_file: &File) -> io::Result<PathBuf> {
        Err(unsupported_platform())
    }

    fn verify_descriptor(file: &File, expected: &Path) -> io::Result<()> {
        let actual = descriptor_path(file)?;
        if actual == expected {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "filesystem path changed after policy evaluation: expected {}, resolved {}",
                    expected.display(),
                    actual.display()
                ),
            ))
        }
    }

    fn open_raw(path: &Path, flags: libc::c_int) -> io::Result<File> {
        let path = c_path(path)?;
        // SAFETY: the path is NUL-terminated and callers only open existing files.
        let fd = unsafe {
            libc::open(
                path.as_ptr(),
                flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        if fd == -1 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: open returned a new owned descriptor.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    fn open_verified(path: &Path, flags: libc::c_int) -> io::Result<File> {
        let file = open_raw(path, flags)?;
        verify_descriptor(&file, path)?;
        Ok(file)
    }

    fn open_verified_dir(path: &Path) -> io::Result<File> {
        open_verified(path, libc::O_RDONLY | libc::O_DIRECTORY)
    }

    #[cfg(target_os = "linux")]
    fn parent_dir_flags() -> libc::c_int {
        libc::O_PATH | libc::O_DIRECTORY
    }

    #[cfg(not(target_os = "linux"))]
    fn parent_dir_flags() -> libc::c_int {
        libc::O_RDONLY | libc::O_DIRECTORY
    }

    fn open_verified_parent_dir(path: &Path) -> io::Result<File> {
        open_verified(path, parent_dir_flags())
    }

    #[cfg(target_os = "linux")]
    fn metadata_flags(follow: bool) -> libc::c_int {
        if follow {
            libc::O_PATH
        } else {
            libc::O_PATH | libc::O_NOFOLLOW
        }
    }

    #[cfg(target_os = "macos")]
    fn metadata_flags(follow: bool) -> libc::c_int {
        if follow {
            libc::O_EVTONLY
        } else {
            libc::O_SYMLINK
        }
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn metadata_flags(_follow: bool) -> libc::c_int {
        libc::O_RDONLY
    }

    fn open_parent(path: &Path) -> io::Result<(File, CString)> {
        let parent = path.parent().ok_or_else(|| {
            invalid_path(format!("filesystem path has no parent: {}", path.display()))
        })?;
        let name = path.file_name().ok_or_else(|| {
            invalid_path(format!("filesystem path has no name: {}", path.display()))
        })?;
        Ok((open_verified_parent_dir(parent)?, c_name(name)?))
    }

    fn openat_file(
        parent: &File,
        name: &CStr,
        flags: libc::c_int,
        mode: libc::c_int,
    ) -> io::Result<File> {
        // SAFETY: `parent` and `name` remain valid for the call; O_NOFOLLOW
        // prevents a raced final symlink from redirecting the operation.
        let fd = unsafe {
            libc::openat(
                parent.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_CLOEXEC | libc::O_NOFOLLOW,
                mode,
            )
        };
        if fd == -1 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: openat returned a new owned descriptor.
        Ok(unsafe { File::from_raw_fd(fd) })
    }

    pub fn open_read(path: &str) -> io::Result<File> {
        open_verified(Path::new(path), libc::O_RDONLY)
    }

    pub fn open_write(path: &str, append: bool) -> io::Result<File> {
        let path = Path::new(path);
        let flags = libc::O_WRONLY | if append { libc::O_APPEND } else { 0 };
        let file = match open_verified(path, flags) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let (parent, name) = open_parent(path)?;
                let file = openat_file(&parent, &name, flags | libc::O_CREAT, 0o666)?;
                verify_descriptor(&file, path)?;
                file
            }
            Err(error) => return Err(error),
        };
        if !append {
            file.set_len(0)?;
        }
        Ok(file)
    }

    pub fn metadata(path: &str, follow: bool) -> io::Result<Metadata> {
        open_verified(Path::new(path), metadata_flags(follow))?.metadata()
    }

    fn raw_directory_names(file: &File) -> io::Result<Vec<CString>> {
        bounded_names(file, usize::MAX)
    }

    fn bounded_names(file: &File, limit: usize) -> io::Result<Vec<CString>> {
        // SAFETY: dup returns a separate descriptor owned by fdopendir below.
        let fd = unsafe { libc::dup(file.as_raw_fd()) };
        if fd == -1 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: fd is an owned directory descriptor. fdopendir takes
        // ownership on success.
        let dir = unsafe { libc::fdopendir(fd) };
        if dir.is_null() {
            let error = io::Error::last_os_error();
            // SAFETY: fdopendir failed, so `fd` is still ours.
            unsafe { libc::close(fd) };
            return Err(error);
        }

        let mut names = Vec::new();
        loop {
            set_errno(0);
            // SAFETY: `dir` is live until closed below.
            let entry = unsafe { libc::readdir(dir) };
            if entry.is_null() {
                let error = errno();
                // SAFETY: `dir` is live and closed exactly once.
                unsafe { libc::closedir(dir) };
                return if error == 0 {
                    Ok(names)
                } else {
                    Err(io::Error::from_raw_os_error(error))
                };
            }
            // SAFETY: d_name is NUL-terminated for every successful readdir.
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
            if name.to_bytes() != b"." && name.to_bytes() != b".." {
                if names.len() == limit {
                    // SAFETY: this exits the loop and relinquishes the stream.
                    unsafe { libc::closedir(dir) };
                    return Err(invalid_path("too many directory entries"));
                }
                names.push(name.to_owned());
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn errno() -> libc::c_int {
        // SAFETY: libc exposes thread-local errno through this pointer.
        unsafe { *libc::__errno_location() }
    }

    #[cfg(target_os = "linux")]
    fn set_errno(value: libc::c_int) {
        // SAFETY: libc exposes thread-local errno through this pointer.
        unsafe { *libc::__errno_location() = value };
    }

    #[cfg(target_os = "macos")]
    fn errno() -> libc::c_int {
        // SAFETY: libc exposes thread-local errno through this pointer.
        unsafe { *libc::__error() }
    }

    #[cfg(target_os = "macos")]
    fn set_errno(value: libc::c_int) {
        // SAFETY: libc exposes thread-local errno through this pointer.
        unsafe { *libc::__error() = value };
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn errno() -> libc::c_int {
        0
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    fn set_errno(_value: libc::c_int) {}

    // All paths below this handle are single names returned by readdir.
    // The opened root and child descriptors remain pinned during descent.
    pub(crate) fn skill_root(path: &Path) -> io::Result<File> {
        use std::path::Component;
        let mut directory = open_raw(Path::new("/"), parent_dir_flags())?;
        for component in path.components() {
            match component {
                Component::RootDir => continue,
                Component::Normal(name) => {
                    directory = openat_file(&directory, &c_name(name)?, parent_dir_flags(), 0)?;
                }
                _ => return Err(invalid_path("invalid skill root")),
            }
        }
        openat_file(&directory, c".", libc::O_RDONLY | libc::O_DIRECTORY, 0)
    }

    pub(crate) fn skill_children(dir: &File, limit: usize) -> io::Result<Vec<(String, bool)>> {
        bounded_names(dir, limit)?
            .into_iter()
            .map(|name| {
                let mut stat = std::mem::MaybeUninit::uninit();
                // SAFETY: live descriptor, NUL-terminated child name and writable stat.
                if unsafe {
                    libc::fstatat(
                        dir.as_raw_fd(),
                        name.as_ptr(),
                        stat.as_mut_ptr(),
                        libc::AT_SYMLINK_NOFOLLOW,
                    )
                } != 0
                {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: fstatat initialized stat on success.
                let kind = unsafe { stat.assume_init() }.st_mode & libc::S_IFMT;
                if !matches!(kind, libc::S_IFREG | libc::S_IFDIR) {
                    return Err(invalid_path("skills require regular files and directories"));
                }
                Ok((
                    name.into_string()
                        .map_err(|_| invalid_path("non-UTF-8 skill path"))?,
                    kind == libc::S_IFDIR,
                ))
            })
            .collect()
    }

    pub(crate) fn skill_child(dir: &File, name: &str, directory: bool) -> io::Result<File> {
        let flags =
            libc::O_RDONLY | libc::O_NONBLOCK | if directory { libc::O_DIRECTORY } else { 0 };
        let file = openat_file(dir, &c_name(OsStr::new(name))?, flags, 0)?;
        if !directory && !file.metadata()?.is_file() {
            return Err(invalid_path("skill file changed type"));
        }
        Ok(file)
    }

    pub fn read_dir(path: &str) -> io::Result<Vec<String>> {
        let directory = open_verified_dir(Path::new(path))?;
        Ok(raw_directory_names(&directory)?
            .into_iter()
            .filter_map(|name| name.into_string().ok())
            .collect())
    }

    pub fn read_link(path: &str) -> io::Result<String> {
        let (parent, name) = open_parent(Path::new(path))?;
        let mut size = 256_usize;
        loop {
            let mut buffer = vec![0_u8; size];
            // SAFETY: the parent/name pair is valid and buffer is writable for
            // its declared length.
            let read = unsafe {
                libc::readlinkat(
                    parent.as_raw_fd(),
                    name.as_ptr(),
                    buffer.as_mut_ptr().cast(),
                    buffer.len(),
                )
            };
            if read == -1 {
                return Err(io::Error::last_os_error());
            }
            let read = read as usize;
            if read < buffer.len() {
                buffer.truncate(read);
                return String::from_utf8(buffer)
                    .map_err(|_| invalid_path("symlink target is not valid UTF-8"));
            }
            size = size
                .checked_mul(2)
                .ok_or_else(|| invalid_path("symlink target is too long"))?;
        }
    }

    pub fn symlink(target: &str, link: &str) -> io::Result<()> {
        let (parent, name) = open_parent(Path::new(link))?;
        let target = c_path(Path::new(target))?;
        // SAFETY: all descriptors and C strings remain valid for the call.
        if unsafe { libc::symlinkat(target.as_ptr(), parent.as_raw_fd(), name.as_ptr()) } == -1 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    pub fn mkdir(path: &str, recursive: bool) -> io::Result<()> {
        let path = Path::new(path);
        if !recursive {
            let (parent, name) = open_parent(path)?;
            // SAFETY: parent/name are valid and mkdirat does not follow the
            // final component.
            return if unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o777) } == -1 {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            };
        }

        if open_verified_parent_dir(path).is_ok() {
            return Ok(());
        }

        let mut probe = path.to_path_buf();
        let mut suffix = Vec::<CString>::new();
        let mut directory = loop {
            match open_verified_parent_dir(&probe) {
                Ok(directory) => break directory,
                Err(error)
                    if error.kind() == io::ErrorKind::NotFound
                        || error.kind() == io::ErrorKind::NotADirectory =>
                {
                    let Some(name) = probe.file_name() else {
                        return Err(error);
                    };
                    suffix.push(c_name(name)?);
                    if !probe.pop() {
                        return Err(error);
                    }
                }
                Err(error) => return Err(error),
            }
        };

        for name in suffix.iter().rev() {
            // SAFETY: directory/name are valid. EEXIST is handled by opening
            // the component without following symlinks.
            if unsafe { libc::mkdirat(directory.as_raw_fd(), name.as_ptr(), 0o777) } == -1 {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::AlreadyExists {
                    return Err(error);
                }
            }
            directory = openat_file(&directory, name, parent_dir_flags(), 0)?;
        }
        Ok(())
    }

    fn remove_entry(parent: &File, name: &CStr, recursive: bool) -> io::Result<()> {
        if !recursive {
            // Try the non-directory form first so removing an unreadable file
            // or symlink needs only the parent-directory capability. If the
            // entry is a directory, retry with AT_REMOVEDIR without opening it.
            // SAFETY: parent/name are descriptor-bound and flags=0 never
            // follows a final symlink.
            if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), 0) } == 0 {
                return Ok(());
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::IsADirectory
                && error.raw_os_error() != Some(libc::EPERM)
            {
                return Err(error);
            }
            // SAFETY: AT_REMOVEDIR removes only the named directory entry.
            return if unsafe {
                libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR)
            } == -1
            {
                Err(io::Error::last_os_error())
            } else {
                Ok(())
            };
        }

        let directory = openat_file(parent, name, libc::O_RDONLY | libc::O_DIRECTORY, 0);
        match directory {
            Ok(directory) => {
                for child in raw_directory_names(&directory)? {
                    remove_entry(&directory, &child, true)?;
                }
                // SAFETY: parent/name remain descriptor-bound and valid.
                if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) }
                    == -1
                {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            }
            Err(error)
                if error.kind() == io::ErrorKind::NotADirectory
                    || error.raw_os_error() == Some(libc::ELOOP) =>
            {
                // SAFETY: unlinkat with flags=0 removes the entry itself and
                // never follows a final symlink.
                if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), 0) } == -1 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            }
            Err(error) => Err(error),
        }
    }

    pub fn remove(path: &str, recursive: bool) -> io::Result<()> {
        let (parent, name) = open_parent(Path::new(path))?;
        remove_entry(&parent, &name, recursive)
    }

    pub fn rename(from: &str, to: &str) -> io::Result<()> {
        let (from_parent, from_name) = open_parent(Path::new(from))?;
        let (to_parent, to_name) = open_parent(Path::new(to))?;
        // SAFETY: both parent descriptors and names are valid and remain bound
        // for the complete rename operation.
        if unsafe {
            libc::renameat(
                from_parent.as_raw_fd(),
                from_name.as_ptr(),
                to_parent.as_raw_fd(),
                to_name.as_ptr(),
            )
        } == -1
        {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    pub fn open_copy(from: &str, to: &str) -> io::Result<(File, File)> {
        Ok((open_read(from)?, open_write(to, false)?))
    }

    pub fn exists(path: &str) -> io::Result<bool> {
        match open_verified(Path::new(path), metadata_flags(true)) {
            Ok(_) => Ok(true),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound
                        | io::ErrorKind::PermissionDenied
                        | io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }
}

#[cfg(not(unix))]
mod imp {
    use super::*;

    fn unsupported<T>() -> io::Result<T> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "descriptor-bound host filesystem access requires Linux or macOS",
        ))
    }

    pub fn normalize_follow(_path: &str) -> io::Result<String> {
        unsupported()
    }
    pub fn normalize_nofollow(_path: &str) -> io::Result<String> {
        unsupported()
    }
    pub fn normalize_symlink_target(_link: &str, _target: &str) -> io::Result<String> {
        unsupported()
    }
    pub fn open_read(_path: &str) -> io::Result<File> {
        unsupported()
    }
    pub fn open_write(_path: &str, _append: bool) -> io::Result<File> {
        unsupported()
    }
    pub fn metadata(_path: &str, _follow: bool) -> io::Result<Metadata> {
        unsupported()
    }
    pub fn read_dir(_path: &str) -> io::Result<Vec<String>> {
        unsupported()
    }
    pub fn read_link(_path: &str) -> io::Result<String> {
        unsupported()
    }
    pub fn symlink(_target: &str, _link: &str) -> io::Result<()> {
        unsupported()
    }
    pub fn mkdir(_path: &str, _recursive: bool) -> io::Result<()> {
        unsupported()
    }
    pub fn remove(_path: &str, _recursive: bool) -> io::Result<()> {
        unsupported()
    }
    pub fn rename(_from: &str, _to: &str) -> io::Result<()> {
        unsupported()
    }
    pub fn open_copy(_from: &str, _to: &str) -> io::Result<(File, File)> {
        unsupported()
    }
    pub fn exists(_path: &str) -> io::Result<bool> {
        unsupported()
    }
}

pub use imp::*;

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn traversal_and_symlinks_resolve_before_policy() {
        let root = tempfile::tempdir().unwrap();
        let allowed = root.path().join("allowed");
        let outside = root.path().join("outside");
        std::fs::create_dir_all(&allowed).unwrap();
        std::fs::create_dir_all(allowed.join("child")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret"), b"secret").unwrap();
        std::os::unix::fs::symlink(&outside, allowed.join("escape")).unwrap();

        let traversed =
            normalize_follow(allowed.join("child/../../outside/secret").to_str().unwrap()).unwrap();
        let linked = normalize_follow(allowed.join("escape/secret").to_str().unwrap()).unwrap();
        let expected = outside.join("secret").canonicalize().unwrap();
        assert_eq!(traversed, expected.to_str().unwrap());
        assert_eq!(linked, expected.to_str().unwrap());
    }

    #[test]
    fn ancestor_symlink_swap_cannot_redirect_read() {
        let root = tempfile::tempdir().unwrap();
        let allowed = root.path().join("allowed");
        let moved = root.path().join("moved");
        let outside = root.path().join("outside");
        std::fs::create_dir_all(&allowed).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(allowed.join("value"), b"allowed").unwrap();
        std::fs::write(outside.join("value"), b"outside").unwrap();

        let authorized = normalize_follow(allowed.join("value").to_str().unwrap()).unwrap();
        std::fs::rename(&allowed, &moved).unwrap();
        std::os::unix::fs::symlink(&outside, &allowed).unwrap();

        assert!(open_read(&authorized).is_err());
    }

    #[test]
    fn parent_symlink_swap_cannot_redirect_create() {
        let root = tempfile::tempdir().unwrap();
        let allowed = root.path().join("allowed");
        let moved = root.path().join("moved");
        let outside = root.path().join("outside");
        std::fs::create_dir_all(&allowed).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let authorized = normalize_follow(allowed.join("new").to_str().unwrap()).unwrap();
        std::fs::rename(&allowed, &moved).unwrap();
        std::os::unix::fs::symlink(&outside, &allowed).unwrap();

        assert!(open_write(&authorized, false).is_err());
        assert!(!outside.join("new").exists());
    }

    #[test]
    fn destination_symlink_swap_cannot_redirect_rename() {
        let root = tempfile::tempdir().unwrap();
        let source_dir = root.path().join("source");
        let destination = root.path().join("destination");
        let moved = root.path().join("moved");
        let outside = root.path().join("outside");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::create_dir_all(&destination).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(source_dir.join("value"), b"allowed").unwrap();

        let from = normalize_nofollow(source_dir.join("value").to_str().unwrap()).unwrap();
        let to = normalize_nofollow(destination.join("value").to_str().unwrap()).unwrap();
        std::fs::rename(&destination, &moved).unwrap();
        std::os::unix::fs::symlink(&outside, &destination).unwrap();

        assert!(rename(&from, &to).is_err());
        assert!(source_dir.join("value").exists());
        assert!(!outside.join("value").exists());
    }

    #[test]
    fn recursive_remove_never_follows_child_symlink() {
        let root = tempfile::tempdir().unwrap();
        let tree = root.path().join("tree");
        let outside = root.path().join("outside");
        std::fs::create_dir_all(&tree).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret"), b"secret").unwrap();
        std::os::unix::fs::symlink(&outside, tree.join("escape")).unwrap();

        let authorized = normalize_nofollow(tree.to_str().unwrap()).unwrap();
        remove(&authorized, true).unwrap();

        assert!(!tree.exists());
        assert_eq!(std::fs::read(outside.join("secret")).unwrap(), b"secret");
    }

    #[test]
    fn ordinary_descriptor_operations_preserve_behavior() {
        use std::io::{Read, Write};

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("value");
        let normalized = normalize_follow(path.to_str().unwrap()).unwrap();
        let mut created = open_write(&normalized, false).unwrap();
        created.write_all(b"hello").unwrap();
        drop(created);
        open_write(&normalized, true).unwrap().write_all(b"!").unwrap();

        let mut opened = open_read(&normalized).unwrap();
        let mut contents = String::new();
        opened.read_to_string(&mut contents).unwrap();
        assert_eq!(contents, "hello!");
        open_write(&normalized, false).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
    }
}
