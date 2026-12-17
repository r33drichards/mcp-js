//! Completed executions only. The guest filesystem never exposes this store.
use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::PathBuf;

use serde::{Deserialize, de::DeserializeOwned};

use crate::execution_service::ExecutionSummary;
use crate::executions::{Error, Record};

const CAPACITY: usize = 64;
const ROOT: &str = "/executions";
const MAX_RECORD: usize = 2 * 1024 * 1024;
const ID_BYTES: usize = 36;
const HEADER_BYTES: usize = size_of::<u64>() + ID_BYTES;

pub trait History {
    /// Reserve storage before the script can cause downstream side effects.
    fn prepare(&self) -> Result<Box<dyn Reservation + '_>, Error>;
    fn find(&self, id: &str) -> Result<Record, Error>;
    fn summaries(&self, owner: &[u8; 32]) -> Result<Vec<ExecutionSummary>, Error>;
}

pub trait Reservation {
    fn save(self: Box<Self>, record: Record) -> Result<(), Error>;
}

#[derive(Default)]
pub struct Memory(RefCell<VecDeque<Record>>);

impl Reservation for &Memory {
    fn save(self: Box<Self>, record: Record) -> Result<(), Error> {
        let mut records = self.0.borrow_mut();
        if records.len() == CAPACITY {
            records.pop_front();
        }
        records.push_back(record);
        Ok(())
    }
}

impl History for Memory {
    fn summaries(&self, owner: &[u8; 32]) -> Result<Vec<ExecutionSummary>, Error> {
        Ok(self
            .0
            .borrow()
            .iter()
            .rev()
            .filter_map(|record| record.summary(owner))
            .collect())
    }

    fn prepare(&self) -> Result<Box<dyn Reservation + '_>, Error> {
        Ok(Box::new(self))
    }

    fn find(&self, id: &str) -> Result<Record, Error> {
        self.0
            .borrow()
            .iter()
            .find(|record| record.info.execution_id == id)
            .cloned()
            .ok_or(Error::NotFound)
    }
}

/// Fixed slots bound both disk usage and lookup work across WCGI instances.
/// Only the slot number enters a path. Each file starts with a little-endian
/// sequence number and canonical UUID so only a matching JSON body is read.
pub struct Volume;

impl Volume {
    pub fn open() -> Result<Self, Error> {
        let root = fs::symlink_metadata(ROOT).map_err(|_| Error::Storage)?;
        root.is_dir().then_some(Self).ok_or(Error::Storage)
    }
}

struct Entry {
    sequence: u64,
    id: [u8; ID_BYTES],
    file: File,
}

// Ignore console strings, errors and artifact metadata when listing history.
#[derive(Deserialize)]
struct CatalogRecord {
    owner: [u8; 32],
    info: ExecutionSummary,
}

/// Open a host-owned execution or artifact slot. Check the size and type on
/// the same descriptor that will supply the bytes, even during replacement.
#[cfg(any(unix, target_os = "wasi"))]
pub(crate) fn open_volume_file(path: &str) -> io::Result<Option<(File, u64)>> {
    use std::ffi::CString;
    use std::os::fd::FromRawFd;

    let path = CString::new(path)?;
    // SAFETY: path is a live NUL-terminated string. Refuse symlinks and
    // avoid blocking on a special file even on a misconfigured mount.
    let fd = unsafe {
        libc::open(
            path.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let error = io::Error::last_os_error();
        return match error.kind() {
            io::ErrorKind::NotFound => Ok(None),
            _ => Err(error),
        };
    }
    // SAFETY: the successful open above returned a new owned descriptor.
    let file = unsafe { File::from_raw_fd(fd) };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Some((file, metadata.len())))
}

// Never follow links via a fallback open on hosts without the required flags.
#[cfg(not(any(unix, target_os = "wasi")))]
pub(crate) fn open_volume_file(_: &str) -> io::Result<Option<(File, u64)>> {
    Err(io::ErrorKind::Unsupported.into())
}

impl Entry {
    fn open(slot: usize) -> Result<Option<Self>, Error> {
        let Some((mut file, len)) =
            open_volume_file(&format!("{ROOT}/{slot}.record")).map_err(|_| Error::Storage)?
        else {
            return Ok(None);
        };
        if len > (MAX_RECORD + HEADER_BYTES) as u64 {
            return Err(Error::Storage);
        }
        let mut sequence = [0; 8];
        let mut id = [0; ID_BYTES];
        file.read_exact(&mut sequence)
            .and_then(|_| file.read_exact(&mut id))
            .map_err(|_| Error::Storage)?;
        Ok(Some(Self {
            sequence: u64::from_le_bytes(sequence),
            id,
            file,
        }))
    }

    fn read<T: DeserializeOwned>(self, id: fn(&T) -> &str) -> Result<T, Error> {
        let mut data = Vec::new();
        self.file
            .take((MAX_RECORD + 1) as u64)
            .read_to_end(&mut data)
            .map_err(|_| Error::Storage)?;
        if data.len() > MAX_RECORD {
            return Err(Error::Storage);
        }
        let record: T = serde_json::from_slice(&data).map_err(|_| Error::Storage)?;
        (id(&record).as_bytes() == self.id)
            .then_some(record)
            .ok_or(Error::Storage)
    }
}

struct Pending {
    slot: usize,
    temporary: Option<PathBuf>,
    file: File,
}

impl History for Volume {
    fn summaries(&self, owner: &[u8; 32]) -> Result<Vec<ExecutionSummary>, Error> {
        // Retain only summaries between iterations. Slot numbers wrap, so
        // sort by the monotonic reservation sequence, newest first.
        let mut rows = Vec::new();
        for slot in 0..CAPACITY {
            let Some(entry) = Entry::open(slot)? else {
                continue;
            };
            let sequence = entry.sequence;
            let row = entry.read(|row: &CatalogRecord| &row.info.id)?;
            if &row.owner == owner {
                rows.push((sequence, row.info));
            }
        }
        rows.sort_unstable_by_key(|(seq, _)| std::cmp::Reverse(*seq));
        Ok(rows.into_iter().map(|(_, row)| row).collect())
    }

    fn prepare(&self) -> Result<Box<dyn Reservation + '_>, Error> {
        let mut next = 0;
        for slot in 0..CAPACITY {
            if let Some(entry) = Entry::open(slot)? {
                next = next.max(entry.sequence.checked_add(1).ok_or(Error::Storage)?);
            }
        }
        for offset in 0..CAPACITY {
            let sequence = next.checked_add(offset as u64).ok_or(Error::Storage)?;
            let slot = sequence as usize % CAPACITY;
            let path = PathBuf::from(format!("{ROOT}/{slot}.pending"));
            let file = match File::create_new(&path) {
                Ok(file) => file,
                // Wasmer 7.6 can report EPERM for a racing exclusive create.
                // Try each slot at most once. A read-only volume still fails
                // before execution because no reservation can be obtained.
                Err(e) => match e.kind() {
                    io::ErrorKind::AlreadyExists | io::ErrorKind::PermissionDenied => continue,
                    _ => return Err(Error::Storage),
                },
            };
            let mut pending = Pending {
                slot,
                temporary: Some(path),
                file,
            };
            // Another writer may have committed this slot since our scan.
            if Entry::open(slot)?.is_some_and(|entry| entry.sequence >= sequence) {
                continue;
            }
            pending
                .file
                .write_all(&sequence.to_le_bytes())
                .map_err(|_| Error::Storage)?;
            return Ok(Box::new(pending));
        }
        Err(Error::Storage)
    }

    fn find(&self, id: &str) -> Result<Record, Error> {
        for slot in 0..CAPACITY {
            let Some(entry) = Entry::open(slot)? else {
                continue;
            };
            if entry.id == id.as_bytes() {
                return entry.read(|row| &row.info.execution_id);
            }
        }
        Err(Error::NotFound)
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(path) = &self.temporary {
            let _ = fs::remove_file(path);
        }
    }
}

impl Reservation for Pending {
    fn save(mut self: Box<Self>, record: Record) -> Result<(), Error> {
        let id = record.info.execution_id.as_bytes();
        let data = serde_json::to_vec(&record).map_err(|_| Error::Storage)?;
        if id.len() != ID_BYTES || data.len() > MAX_RECORD {
            return Err(Error::Storage);
        }
        let source = self.temporary.as_ref().ok_or(Error::Storage)?;
        let target = format!("{ROOT}/{}.record", self.slot);
        self.file
            .write_all(id)
            .and_then(|_| self.file.write_all(&data))
            .and_then(|_| fs::rename(source, target))
            .map_err(|_| Error::Storage)?;
        // The rename released the reservation. Never unlink a later writer's file.
        self.temporary = None;
        Ok(())
    }
}
