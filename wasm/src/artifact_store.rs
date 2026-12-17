//! Caller-scoped artifact storage. The key namespace is independent of
//! execution history so evicting a run never invalidates its artifacts.
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub use crate::artifact_service::{Artifact as Stored, ArtifactMeta as Meta};
use crate::executions::Error;
use crate::history::open_volume_file;

pub(crate) const MAX_BYTES: usize = 256 * 1024;
const CAPACITY: usize = 128;
const ROOT: &str = "/artifacts";
const MAX_HEADER: usize = 4096;

pub trait Store {
    fn put(&self, artifact: Stored) -> Result<(), Error>;
    fn get(&self, key: &str) -> Result<Option<Stored>, Error>;
    fn list(&self) -> Result<Vec<Meta>, Error>;
}

pub fn valid_key(key: &str) -> bool {
    (1..=256).contains(&key.len())
}

pub fn valid_mime(mime: &str) -> bool {
    mime.len() <= 128
        && mime.bytes().all(|b| b.is_ascii_graphic())
        && mime
            .split_once('/')
            .is_some_and(|(a, b)| !a.is_empty() && !b.is_empty())
}

fn validate(meta: &Meta, size: u64) -> Result<(), Error> {
    (valid_key(&meta.key)
        && valid_mime(&meta.mime_type)
        && size == meta.size_bytes
        && size <= MAX_BYTES as u64)
        .then_some(())
        .ok_or(Error::ArtifactStorage)
}

/// A stdio process serves a single caller.
#[derive(Default)]
pub struct Memory(RefCell<BTreeMap<String, Stored>>);

impl Store for Memory {
    fn put(&self, artifact: Stored) -> Result<(), Error> {
        validate(&artifact.meta, artifact.bytes.len() as u64)?;
        let mut records = self.0.borrow_mut();
        if records.len() >= CAPACITY && !records.contains_key(&artifact.meta.key) {
            return Err(Error::ArtifactFull);
        }
        records.insert(artifact.meta.key.clone(), artifact);
        Ok(())
    }

    fn get(&self, key: &str) -> Result<Option<Stored>, Error> {
        Ok(self.0.borrow().get(key).cloned())
    }

    fn list(&self) -> Result<Vec<Meta>, Error> {
        Ok(self.0.borrow().values().map(|a| a.meta.clone()).collect())
    }
}

/// A fixed-size, open-addressed table shared by all callers. Only slot
/// numbers enter paths. Collisions are resolved by comparing the full
/// owner and key. Slots can be replaced but never removed or reassigned.
pub struct Volume {
    owner: [u8; 32],
}

impl Volume {
    pub fn open(owner: [u8; 32]) -> Result<Self, Error> {
        let root = fs::symlink_metadata(ROOT).map_err(|_| Error::ArtifactStorage)?;
        root.is_dir()
            .then_some(Self { owner })
            .ok_or(Error::ArtifactStorage)
    }

    fn slots(&self, key: &str) -> impl Iterator<Item = usize> + use<> {
        let hash = Sha256::new()
            .chain_update(self.owner)
            .chain_update(key)
            .finalize();
        let start = usize::from(hash[0]);
        (start..start + CAPACITY).map(|i| i % CAPACITY)
    }
}

#[derive(Serialize, Deserialize)]
struct Header {
    owner: [u8; 32],
    meta: Meta,
}

struct Entry {
    header: Header,
    file: File,
}

impl Entry {
    /// A little-endian header length, bounded JSON metadata, then raw bytes.
    /// Listing and probing never load the payload into memory.
    fn open(slot: usize) -> Result<Option<Self>, Error> {
        let Some((mut file, len)) = open_volume_file(&format!("{ROOT}/{slot}.artifact"))
            .map_err(|_| Error::ArtifactStorage)?
        else {
            return Ok(None);
        };
        let mut prefix = [0; 4];
        file.read_exact(&mut prefix)
            .map_err(|_| Error::ArtifactStorage)?;
        let size = u32::from_le_bytes(prefix) as usize;
        if size > MAX_HEADER || len < (size + prefix.len()) as u64 {
            return Err(Error::ArtifactStorage);
        }
        let mut data = vec![0; size];
        file.read_exact(&mut data)
            .map_err(|_| Error::ArtifactStorage)?;
        let header: Header = serde_json::from_slice(&data).map_err(|_| Error::ArtifactStorage)?;
        validate(&header.meta, len - (size + prefix.len()) as u64)?;
        Ok(Some(Self { header, file }))
    }

    fn matches(&self, owner: [u8; 32], key: &str) -> bool {
        self.header.owner == owner && self.header.meta.key == key
    }

    fn read(mut self) -> Result<Stored, Error> {
        let meta = self.header.meta;
        let mut bytes = vec![0; meta.size_bytes as usize];
        self.file
            .read_exact(&mut bytes)
            .map_err(|_| Error::ArtifactStorage)?;
        Ok(Stored { meta, bytes })
    }
}

struct Pending {
    temporary: Option<PathBuf>,
    file: File,
}

impl Pending {
    fn reserve(slot: usize) -> Result<Self, Error> {
        let path = PathBuf::from(format!("{ROOT}/{slot}.pending"));
        // Never skip a busy slot. Its writer may be publishing the same
        // (owner, key) and skipping would create two independent copies.
        // Wasmer can report EPERM for a concurrent exclusive create. Only
        // retry this reservation, never a write or an entire execution.
        let mut attempts = 0;
        let file = loop {
            match File::create_new(&path) {
                Ok(file) => break file,
                Err(err)
                    if attempts < 4
                        && matches!(
                            err.kind(),
                            ErrorKind::AlreadyExists | ErrorKind::PermissionDenied
                        ) =>
                {
                    std::thread::sleep(Duration::from_millis(1 << attempts));
                    attempts += 1;
                }
                Err(_) => return Err(Error::ArtifactStorage),
            }
        };
        Ok(Self {
            temporary: Some(path),
            file,
        })
    }

    fn publish(mut self, slot: usize, header: Header, bytes: &[u8]) -> Result<(), Error> {
        let data = serde_json::to_vec(&header).map_err(|_| Error::ArtifactStorage)?;
        if data.len() > MAX_HEADER {
            return Err(Error::ArtifactStorage);
        }
        let source = self.temporary.as_ref().ok_or(Error::ArtifactStorage)?;
        let target = format!("{ROOT}/{slot}.artifact");
        self.file
            .write_all(&(data.len() as u32).to_le_bytes())
            .and_then(|_| self.file.write_all(&data))
            .and_then(|_| self.file.write_all(bytes))
            .and_then(|_| fs::rename(source, target))
            .map_err(|_| Error::ArtifactStorage)?;
        self.temporary = None;
        Ok(())
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(path) = &self.temporary {
            let _ = fs::remove_file(path);
        }
    }
}

impl Store for Volume {
    fn put(&self, artifact: Stored) -> Result<(), Error> {
        validate(&artifact.meta, artifact.bytes.len() as u64)?;
        let available = |slot| {
            Entry::open(slot).map(|entry| {
                entry.is_none_or(|entry| entry.matches(self.owner, &artifact.meta.key))
            })
        };
        for slot in self.slots(&artifact.meta.key) {
            if !available(slot)? {
                continue;
            }
            let pending = Pending::reserve(slot)?;
            // A competing writer may have claimed this slot between the
            // initial probe and our reservation.
            if available(slot)? {
                return pending.publish(
                    slot,
                    Header {
                        owner: self.owner,
                        meta: artifact.meta,
                    },
                    &artifact.bytes,
                );
            }
        }
        Err(Error::ArtifactFull)
    }

    fn get(&self, key: &str) -> Result<Option<Stored>, Error> {
        for slot in self.slots(key) {
            match Entry::open(slot)? {
                Some(entry) if entry.matches(self.owner, key) => return entry.read().map(Some),
                Some(_) => continue,
                None => break,
            }
        }
        Ok(None)
    }

    fn list(&self) -> Result<Vec<Meta>, Error> {
        let mut items = Vec::new();
        for slot in 0..CAPACITY {
            if let Some(entry) = Entry::open(slot)?
                && entry.header.owner == self.owner
            {
                items.push(entry.header.meta);
            }
        }
        items.sort_unstable_by(|a, b| a.key.cmp(&b.key));
        Ok(items)
    }
}
