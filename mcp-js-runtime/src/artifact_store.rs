//! Caller-scoped artifact storage. The key namespace is independent of
//! execution history so evicting a run never invalidates its artifacts.
use std::collections::BTreeMap;
use std::sync::Mutex;

pub use crate::artifact_service::{Artifact as Stored, ArtifactMeta as Meta};
use crate::executions::Error;

pub(crate) const MAX_BYTES: usize = 256 * 1024;
const CAPACITY: usize = 128;

pub trait Store: Send + Sync {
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
pub struct Memory(Mutex<BTreeMap<String, Stored>>);

impl Store for Memory {
    fn put(&self, artifact: Stored) -> Result<(), Error> {
        validate(&artifact.meta, artifact.bytes.len() as u64)?;
        let mut records = self.0.lock().map_err(|_| Error::ArtifactStorage)?;
        if records.len() >= CAPACITY && !records.contains_key(&artifact.meta.key) {
            return Err(Error::ArtifactFull);
        }
        records.insert(artifact.meta.key.clone(), artifact);
        Ok(())
    }

    fn get(&self, key: &str) -> Result<Option<Stored>, Error> {
        Ok(self
            .0
            .lock()
            .map_err(|_| Error::ArtifactStorage)?
            .get(key)
            .cloned())
    }

    fn list(&self) -> Result<Vec<Meta>, Error> {
        Ok(self
            .0
            .lock()
            .map_err(|_| Error::ArtifactStorage)?
            .values()
            .map(|a| a.meta.clone())
            .collect())
    }
}

#[cfg(feature = "command")]
mod volume;
#[cfg(feature = "command")]
pub(crate) use volume::Volume;
