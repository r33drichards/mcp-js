#[cfg(not(feature = "turmoil-fs"))]
pub(crate) use std::fs::*;
#[cfg(feature = "turmoil-fs")]
pub(crate) use turmoil::fs::shim::std::fs::*;

#[cfg(not(feature = "turmoil-fs"))]
pub(crate) fn exists(path: &std::path::Path) -> bool {
    path.exists()
}

#[cfg(all(target_os = "linux", not(feature = "turmoil-fs")))]
#[allow(unsafe_code)]
pub(crate) fn sync_range(
    file: &File,
    offset: u64,
    len: usize,
) -> std::io::Result<()> {
    use std::convert::TryFrom;
    use std::os::unix::io::AsRawFd;
    let ret = unsafe {
        libc::sync_file_range(
            file.as_raw_fd(),
            i64::try_from(offset).unwrap(),
            i64::try_from(len).unwrap(),
            libc::SYNC_FILE_RANGE_WAIT_BEFORE
                | libc::SYNC_FILE_RANGE_WRITE
                | libc::SYNC_FILE_RANGE_WAIT_AFTER,
        )
    };
    if ret < 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ENOSYS) {
            file.sync_all()
        } else {
            Err(error)
        }
    } else {
        Ok(())
    }
}

#[cfg(any(not(target_os = "linux"), feature = "turmoil-fs"))]
pub(crate) fn sync_range(file: &File, _: u64, _: usize) -> std::io::Result<()> {
    file.sync_all()
}
