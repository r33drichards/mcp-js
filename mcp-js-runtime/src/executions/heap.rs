//! QuickJS data snapshots. The codec owns object identity. Storage receives
//! opaque bytes, under a separate namespace from V8 and filesystem objects.
use super::{Error, Executions, Policy, Record, RunJs};
use crate::blob::BlobStorage;
use crate::engine::{Checkpoint, Finished, Image};
use async_trait::async_trait;
#[cfg(feature = "command")]
use base64::{Engine, engine::general_purpose::STANDARD};
use rquickjs::{Ctx, Function};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::Arc;

#[cfg(feature = "command")]
mod history;
#[cfg(feature = "command")]
pub(crate) use history::history_store;
mod memory;
pub use memory::MemoryHeapStorage;

const LIMIT: usize = 256 * 1024;

pub(crate) struct Heap {
    owner: [u8; 32],
    data: String,
}

fn digest(owner: &[u8; 32], data: &str) -> String {
    use std::fmt::Write;
    let digest = Sha256::new()
        .chain_update(b"mcp-js/quickjs/globals/v1\0")
        .chain_update(owner)
        .chain_update(data.as_bytes())
        .finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        write!(hex, "{byte:02x}").unwrap();
    }
    hex
}

fn key(id: &str) -> String {
    format!("quickjs/globals/v1/{id}")
}

/// Embedded hosts publish a blob independently of their execution log.
/// WASIX stages one in the history record for a single atomic publication.
/// Both paths use the same immutable writes and bounded reads.
#[async_trait]
pub(crate) trait HeapStore: Send + Sync {
    async fn read(&self, id: &str) -> Result<Vec<u8>, Error>;
    async fn publish(&self, image: &Image) -> Result<Option<String>, Error>;
}

struct External(Arc<dyn BlobStorage>);

pub(crate) fn external_store(blobs: Arc<dyn BlobStorage>) -> Arc<dyn HeapStore> {
    Arc::new(External(blobs))
}

#[async_trait]
impl HeapStore for External {
    async fn read(&self, id: &str) -> Result<Vec<u8>, Error> {
        self.0
            .get_bounded(&key(id), LIMIT)
            .await
            .map_err(|_| Error::HeapMissing)
    }

    async fn publish(&self, image: &Image) -> Result<Option<String>, Error> {
        Heap::persist(self.0.as_ref(), image).await?;
        Ok(None)
    }
}

impl Heap {
    pub(crate) fn schema(schema: &mut Value) {
        let properties = &mut schema["properties"];
        properties["snapshot"] = json!({"type":"boolean","default":false,
            "description":"Save a snapshot of new data properties on globalThis after success. Functions cannot be saved."});
        properties["heap"] = json!({"type":"string","pattern":"^[a-f0-9]{64}$",
            "description":"Restore a retained QuickJS data snapshot, skip initialization and save a new snapshot on success."});
    }

    fn authorize(input: &RunJs, policy: &Policy) -> Result<(), Error> {
        if let Some(id) = &input.heap {
            if id.len() != 64 || !id.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')) {
                return Err(Error::InvalidHeap);
            }
            if !policy.allow("restore_heap", &json!({"heap": id})) {
                return Err(Error::Denied);
            }
        }
        if !policy.allow("save_heap", &json!({})) {
            return Err(Error::Denied);
        }
        Ok(())
    }

    pub(crate) async fn load(
        service: &Executions,
        input: &RunJs,
        policy: &Policy,
    ) -> Result<Option<Self>, Error> {
        if !input.snapshot && input.heap.is_none() {
            return Ok(None);
        }
        let store = service.heaps.as_deref().ok_or(Error::InvalidHeap)?;
        Self::authorize(input, policy)?;
        let owner = service.owner;
        let data = match &input.heap {
            None => String::new(),
            Some(id) => Self::decode(&owner, id, store.read(id).await?)?,
        };
        Ok(Some(Self { owner, data }))
    }

    async fn persist(store: &dyn BlobStorage, image: &Image) -> Result<(), Error> {
        store
            .put_immutable(&key(&image.id), image.encoded.as_bytes())
            .await
            .map_err(|_| Error::Commit)
    }

    /// Publish before exposing a digest to callers. A failed write must
    /// never leave a completed record pointing to a missing image.
    pub(crate) async fn finish(
        service: &Executions,
        row: &mut Record,
        run: &mut Finished,
    ) -> Result<(), Error> {
        if let Some(image) = run.image.take() {
            let store = service.heaps.as_deref().ok_or(Error::InvalidHeap)?;
            row.snapshot = store.publish(&image).await?;
            row.info.heap = Some(image.id);
        }
        row.finish(run);
        Ok(())
    }

    #[cfg(feature = "command")]
    pub(super) fn from_job(
        owner: [u8; 32],
        input: &RunJs,
        policy: &Policy,
        saved: Option<String>,
    ) -> Result<Option<Self>, Error> {
        if !input.snapshot && input.heap.is_none() {
            return Ok(None);
        }
        Self::authorize(input, policy)?;
        let data = match (&input.heap, saved) {
            (Some(id), Some(encoded)) => {
                Self::decode(&owner, id, history::decode(&encoded, LIMIT)?)?
            }
            (None, None) => String::new(),
            _ => return Err(Error::Storage),
        };
        Ok(Some(Self { owner, data }))
    }

    fn decode(owner: &[u8; 32], id: &str, bytes: Vec<u8>) -> Result<String, Error> {
        let data = String::from_utf8(bytes).map_err(|_| Error::Storage)?;
        if data.is_empty() || data.len() > LIMIT || digest(owner, &data) != id {
            return Err(Error::Storage);
        }
        Ok(data)
    }

    // Pin the input in the queued record so an eviction cannot change which
    // heap is restored between admission and worker startup.
    #[cfg(feature = "command")]
    pub(super) fn pin(self) -> Option<String> {
        self.restoring().then(|| STANDARD.encode(self.data))
    }

    pub(crate) fn boxed(self) -> Box<dyn Checkpoint> {
        Box::new(self)
    }
}

impl Checkpoint for Heap {
    fn restoring(&self) -> bool {
        !self.data.is_empty()
    }

    fn install<'js>(&self, ctx: &Ctx<'js>) -> rquickjs::Result<Function<'js>> {
        let install: Function = ctx.eval(include_str!("../heap.js"))?;
        install.call((self.data.as_str(),))
    }

    fn seal(&self, data: String) -> Result<Image, String> {
        if data.len() > LIMIT {
            return Err("Heap snapshot exceeds 256 KiB".into());
        }
        Ok(Image {
            id: digest(&self.owner, &data),
            encoded: data,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_blobs_are_namespaced_and_verified_before_restore() {
        futures::executor::block_on(async {
            let storage = Arc::new(MemoryHeapStorage::default());
            let backend = external_store(storage.clone());
            let checkpoint = Heap {
                owner: [7; 32],
                data: String::new(),
            };
            let data = r#"[["Global",null,[],true]]"#;
            let image = checkpoint.seal(data.into()).unwrap();
            assert!(backend.publish(&image).await.unwrap().is_none());
            let key = format!("quickjs/globals/v1/{}", image.id);
            assert_eq!(storage.list().await.unwrap(), std::slice::from_ref(&key));
            let bytes = backend.read(&image.id).await.unwrap();
            assert_eq!(bytes, data.as_bytes());
            assert!(Heap::decode(&[8; 32], &image.id, bytes).is_err());
            storage.delete(&key).await.unwrap();
            storage.put(&key, b"[]").await.unwrap();
            let changed = backend.read(&image.id).await.unwrap();
            assert!(Heap::decode(&checkpoint.owner, &image.id, changed).is_err());
        });
    }
}
