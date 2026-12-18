//! A WASIX execution and its snapshot share one reservation. This adapter
//! preserves the existing record format and retention rules, including
//! eviction, across independent gateway and worker processes.
use super::{BlobStorage, Error, Heap, HeapStore, Image, LIMIT, key};
use crate::history::History;
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use std::sync::{Arc, OnceLock};

struct Retained {
    history: Arc<dyn History>,
    owner: [u8; 32],
}

pub(crate) fn history_store(history: Arc<dyn History>, owner: [u8; 32]) -> Arc<dyn HeapStore> {
    Arc::new(Retained { history, owner })
}

#[async_trait]
impl HeapStore for Retained {
    async fn read(&self, id: &str) -> Result<Vec<u8>, Error> {
        let record = self
            .history
            .find_heap(&self.owner, id)
            .map_err(|err| match err {
                Error::NotFound => Error::HeapMissing,
                other => other,
            })?;
        let blob = RecordBlob {
            name: key(id),
            encoded: OnceLock::from(record.snapshot.ok_or(Error::Storage)?),
        };
        blob.get_bounded(&blob.name, LIMIT)
            .await
            .map_err(|_| Error::Storage)
    }

    async fn publish(&self, image: &Image) -> Result<Option<String>, Error> {
        let blob = RecordBlob {
            name: key(&image.id),
            encoded: OnceLock::new(),
        };
        Heap::persist(&blob, image).await?;
        Ok(blob.encoded.into_inner())
    }
}

/// One immutable slot in an execution record. Stage bytes before the
/// caller's atomic rename. No side file can outlive an evicted record.
struct RecordBlob {
    name: String,
    encoded: OnceLock<String>,
}

pub(super) fn decode(encoded: &str, max_bytes: usize) -> Result<Vec<u8>, Error> {
    let max_bytes = max_bytes.min(LIMIT);
    if encoded.len() > max_bytes.div_ceil(3) * 4 {
        return Err(Error::Storage);
    }
    let bytes = STANDARD.decode(encoded).map_err(|_| Error::Storage)?;
    (bytes.len() <= max_bytes)
        .then_some(bytes)
        .ok_or(Error::Storage)
}

#[async_trait]
impl BlobStorage for RecordBlob {
    async fn get(&self, name: &str) -> Result<Vec<u8>, String> {
        self.get_bounded(name, LIMIT).await
    }

    async fn get_bounded(&self, name: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        let encoded = self
            .encoded
            .get()
            .filter(|_| name == self.name)
            .ok_or("Missing heap")?;
        decode(encoded, max_bytes).map_err(|e| e.message().into())
    }

    async fn put(&self, name: &str, data: &[u8]) -> Result<(), String> {
        self.put_immutable(name, data).await
    }

    async fn put_immutable(&self, name: &str, data: &[u8]) -> Result<(), String> {
        if name != self.name || data.len() > LIMIT {
            return Err("Invalid heap blob".into());
        }
        let encoded = STANDARD.encode(data);
        match self.encoded.set(encoded) {
            Ok(()) => Ok(()),
            Err(value) if self.encoded.get() == Some(&value) => Ok(()),
            Err(_) => Err("Immutable heap conflict".into()),
        }
    }
}
