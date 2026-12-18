use super::*;
use serde::{Deserialize, de::DeserializeOwned};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
const ROOT: &str = "/executions";
const MAX_RECORD: usize = 2 * 1024 * 1024;
const ID_BYTES: usize = 36;
const HEADER_BYTES: usize = size_of::<u64>() + ID_BYTES;

/// Fixed slots bound both disk usage and lookup work across WCGI instances.
/// Only numeric storage counters enter paths. Each file starts with a little-endian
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
    file: BufReader<File>,
}

// Ignore console strings, errors and artifact metadata when listing history.
#[derive(Deserialize)]
struct CatalogRecord {
    owner: [u8; 32],
    info: ExecutionSummary,
}

#[derive(Deserialize)]
struct Index {
    #[serde(flatten)]
    info: ExecutionSummary,
    #[cfg(all(feature = "network", feature = "command"))]
    heap: Option<String>,
}

impl Index {
    fn active(&self) -> bool {
        matches!(
            self.info.status.as_str(),
            "queued" | "running" | "cancelling"
        )
    }

    /// The compact Record serializer writes this metadata before
    /// artifacts, console, snapshot and queued source. Use only a complete
    /// prefix. A different field order or a short read takes the full path.
    fn from_prefix(bytes: &[u8]) -> Option<Self> {
        let info = bytes.strip_prefix(br#"{"info":"#)?;
        let marker = br#","artifacts":"#;
        let end = info.windows(marker.len()).position(|w| w == marker)?;
        let heap = br#","heap":"#;
        if !info[..end].windows(heap.len()).any(|w| w == heap) {
            return None;
        }
        let mut prefix = info[..end].to_vec();
        prefix.push(b'}');
        serde_json::from_slice(&prefix).ok()
    }
}

/// An active job cannot be evicted. Reopen just its slot to notice
/// cancellation without scanning other jobs or loading the queued script.
#[cfg(all(feature = "network", feature = "command"))]
pub(crate) struct Watch {
    slot: usize,
    sequence: u64,
    id: [u8; ID_BYTES],
}

#[cfg(all(feature = "network", feature = "command"))]
impl Watch {
    fn open(&self) -> Result<Entry, Error> {
        Entry::open(self.slot)?
            .filter(|entry| entry.sequence == self.sequence && entry.id == self.id)
            .ok_or(Error::NotFound)
    }

    pub fn running(&self) -> Result<bool, Error> {
        Ok(self.open()?.index()?.info.status == "running")
    }

    fn current(&self) -> Result<Record, Error> {
        self.open()?.read(|row: &Record| &row.info.execution_id)
    }

    // Wasmer can cache an exclusive-create collision in the losing instance
    // even after the other process renamed the file. Give each committed
    // revision a fresh reservation name, shared by all competing writers.
    fn update_path(&self, revision: u64) -> String {
        format!("{ROOT}/{}.{}.{revision}.pending", self.slot, self.sequence)
    }

    /// Offline recovery only, after stopping every writer on this volume.
    /// A job update reuses the committed sequence and UUID. A new
    /// submission has a different sequence and must be inspected by hand.
    pub fn clear_abandoned_update(&self) -> Result<bool, Error> {
        let path = self.update_path(self.current()?.revision);
        match fs::symlink_metadata(&path) {
            Ok(meta) if !meta.is_file() => return Ok(false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(_) => return Err(Error::Storage),
            Ok(_) => {}
        }
        let Some((mut file, len)) = open_volume_file(&path).map_err(|_| Error::Storage)? else {
            return Ok(false);
        };
        // create_new writes the sequence first, then the UUID and JSON.
        // Only unlink a recognizable update, including a partial UUID.
        let seq = self.sequence.to_le_bytes();
        if len < seq.len() as u64 || len > (HEADER_BYTES + MAX_RECORD) as u64 {
            return Ok(false);
        }
        let mut header = [0; HEADER_BYTES];
        let n = header.len().min(len as usize);
        file.read_exact(&mut header[..n])
            .map_err(|_| Error::Storage)?;
        if header[..seq.len()] != seq || header[seq.len()..n] != self.id[..n - seq.len()] {
            return Ok(false);
        }
        drop(file);
        fs::remove_file(path).map_err(|_| Error::Storage)?;
        Ok(true)
    }
}

#[cfg(all(feature = "network", feature = "command"))]
impl Volume {
    pub fn watch(&self, id: &str) -> Result<Watch, Error> {
        for slot in 0..CAPACITY {
            if let Some(entry) = Entry::open(slot)?
                && entry.id == id.as_bytes()
            {
                return Ok(Watch {
                    slot,
                    sequence: entry.sequence,
                    id: entry.id,
                });
            }
        }
        Err(Error::NotFound)
    }

    /// Workers claim the oldest waiting jobs across all callers. Never
    /// expose this unfiltered catalog on a client-facing transport.
    pub fn active(&self) -> Result<Vec<ExecutionSummary>, Error> {
        let mut rows = Vec::new();
        for slot in 0..CAPACITY {
            let Some(mut entry) = Entry::open(slot)? else {
                continue;
            };
            let index = entry.index()?;
            if index.active() {
                rows.push((entry.sequence, index.info));
            }
        }
        rows.sort_unstable_by_key(|(seq, _)| *seq);
        Ok(rows.into_iter().map(|(_, row)| row).collect())
    }

    /// Claim one revision and recheck it under the reservation. An active
    /// record can't be evicted until a terminal revision replaces it.
    pub fn update<T>(
        &self,
        id: &str,
        states: &[&str],
        edit: impl FnOnce(&mut Record) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let watch = self.watch(id)?;
        // Retry only before invoking the edit, never a guest or a commit.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        loop {
            if std::time::Instant::now() >= deadline {
                return Err(Error::Storage);
            }
            let mut row = watch.current()?;
            if !states.contains(&row.info.status.as_str()) {
                return Err(Error::NotActive);
            }
            let path = watch.update_path(row.revision);
            let Some(pending) = Pending::reserve(watch.slot, watch.sequence, path.into())? else {
                std::thread::sleep(std::time::Duration::from_millis(5));
                continue;
            };
            if watch.current()?.revision != row.revision {
                continue;
            }
            row.revision = row.revision.checked_add(1).ok_or(Error::Storage)?;
            let owner = row.owner;
            let result = edit(&mut row)?;
            if row.info.execution_id != id || row.owner != owner {
                return Err(Error::Storage);
            }
            Box::new(pending).save(row)?;
            return Ok(result);
        }
    }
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
            file: BufReader::with_capacity(512, file),
        }))
    }

    fn index(&mut self) -> Result<Index, Error> {
        if let Some(index) = Index::from_prefix(self.file.fill_buf().map_err(|_| Error::Storage)?) {
            return (index.info.id.as_bytes() == self.id)
                .then_some(index)
                .ok_or(Error::Storage);
        }
        #[derive(Deserialize)]
        struct Row {
            info: Index,
        }
        let row = self.read(|row: &Row| &row.info.info.id)?;
        self.file
            .seek(SeekFrom::Start(HEADER_BYTES as u64))
            .map_err(|_| Error::Storage)?;
        Ok(row.info)
    }

    fn read<T: DeserializeOwned>(&mut self, id: fn(&T) -> &str) -> Result<T, Error> {
        let mut data = Vec::new();
        self.file
            .by_ref()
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

impl Pending {
    fn acquire(slot: usize, sequence: u64) -> Result<Option<Self>, Error> {
        let path = PathBuf::from(format!("{ROOT}/{slot}.pending"));
        Self::reserve(slot, sequence, path)
    }

    fn reserve(slot: usize, sequence: u64, path: PathBuf) -> Result<Option<Self>, Error> {
        let file = match File::create_new(&path) {
            Ok(file) => file,
            // Wasmer can report EPERM for a racing exclusive create.
            Err(e) => match e.kind() {
                io::ErrorKind::AlreadyExists | io::ErrorKind::PermissionDenied => return Ok(None),
                _ => return Err(Error::Storage),
            },
        };
        let mut pending = Self {
            slot,
            temporary: Some(path),
            file,
        };
        pending
            .file
            .write_all(&sequence.to_le_bytes())
            .map_err(|_| Error::Storage)?;
        Ok(Some(pending))
    }
}

impl History for Volume {
    fn summaries(&self, owner: &[u8; 32]) -> Result<Vec<ExecutionSummary>, Error> {
        // Retain only summaries between iterations. Slot numbers wrap, so
        // sort by the monotonic reservation sequence, newest first.
        let mut rows = Vec::new();
        for slot in 0..CAPACITY {
            let Some(mut entry) = Entry::open(slot)? else {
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
            let Some(pending) = Pending::acquire(slot, sequence)? else {
                continue;
            };
            // Recheck under the reservation. Even portable WASI writers
            // sharing the same volume must leave active WASIX jobs alone.
            if let Some(mut entry) = Entry::open(slot)?
                && (entry.sequence >= sequence || entry.index()?.active())
            {
                continue;
            }
            return Ok(Box::new(pending));
        }
        Err(Error::Storage)
    }

    fn find(&self, id: &str) -> Result<Record, Error> {
        for slot in 0..CAPACITY {
            let Some(mut entry) = Entry::open(slot)? else {
                continue;
            };
            if entry.id == id.as_bytes() {
                return entry.read(|row| &row.info.execution_id);
            }
        }
        Err(Error::NotFound)
    }

    #[cfg(all(feature = "network", feature = "command"))]
    fn find_heap(&self, owner: &[u8; 32], heap: &str) -> Result<Record, Error> {
        for slot in 0..CAPACITY {
            let Some(mut entry) = Entry::open(slot)? else {
                continue;
            };
            if entry.index()?.heap.as_deref() != Some(heap) {
                continue;
            }
            let row = entry.read(|row: &Record| &row.info.execution_id)?;
            if &row.owner == owner && row.info.heap.as_deref() == Some(heap) {
                return Ok(row);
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

#[cfg(all(test, feature = "network", feature = "command"))]
mod tests {
    use super::*;

    #[test]
    fn index_reads_legacy_record_prefix_without_loading_payloads() {
        let id = "c50f66f0-e65b-47ee-b09d-21c441dfc0e1";
        let heap = "e".repeat(64);
        let mut record: Record = serde_json::from_value(serde_json::json!({
            "info": {
                "execution_id": id, "status": "completed", "heap": heap,
                "started_at": "2026-09-02T12:23:00Z", "completed_at": "2026-09-02T12:23:01Z",
                "artifacts": [{"key": "a".repeat(240)}]
            },
            "owner": vec![0u8; 32], "console": "x".repeat(2048)
        }))
        .unwrap();
        for (status, active) in [
            ("completed", false),
            ("cancelled", false),
            ("timed_out", false),
            ("failed", false),
            ("queued", true),
            ("running", true),
            ("cancelling", true),
        ] {
            record.info.status = status.into();
            let bytes = serde_json::to_vec(&record).unwrap();
            let index = Index::from_prefix(&bytes[..512]).unwrap();
            assert_eq!(index.info.id, id);
            assert_eq!(index.info.status, status);
            assert_eq!(index.heap.as_deref(), Some(heap.as_str()));
            assert_eq!(index.active(), active);
            assert!(Index::from_prefix(&bytes[..64]).is_none());
        }
    }
}
