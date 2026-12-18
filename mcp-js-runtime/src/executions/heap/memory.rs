//! Default bounded storage for a single embedded QuickJS caller.
use super::{BlobStorage, LIMIT};
use async_trait::async_trait;
use std::collections::VecDeque;
use std::sync::Mutex;

const CAPACITY: usize = 64;

/// A private in-memory store for the 64 most recently saved QuickJS
/// snapshots, up to 256 KiB each. Share an `Arc` to restore across handles
/// belonging to the same caller. Use a durable backend to survive a restart.
#[derive(Default)]
pub struct MemoryHeapStorage {
    blobs: Mutex<VecDeque<(String, Vec<u8>)>>,
}

impl MemoryHeapStorage {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl BlobStorage for MemoryHeapStorage {
    async fn list(&self) -> Result<Vec<String>, String> {
        let blobs = self.blobs.lock().map_err(|_| "Heap storage unavailable")?;
        Ok(blobs.iter().map(|(name, _)| name.clone()).collect())
    }

    async fn delete(&self, name: &str) -> Result<(), String> {
        let mut blobs = self.blobs.lock().map_err(|_| "Heap storage unavailable")?;
        blobs.retain(|(id, _)| id != name);
        Ok(())
    }

    async fn get(&self, name: &str) -> Result<Vec<u8>, String> {
        self.get_bounded(name, LIMIT).await
    }

    async fn get_bounded(&self, name: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
        let blobs = self.blobs.lock().map_err(|_| "Heap storage unavailable")?;
        let (_, bytes) = blobs
            .iter()
            .find(|(id, _)| id == name)
            .ok_or("Missing heap")?;
        if bytes.len() > max_bytes {
            return Err("Heap exceeds read limit".into());
        }
        Ok(bytes.clone())
    }

    async fn put(&self, name: &str, data: &[u8]) -> Result<(), String> {
        self.put_immutable(name, data).await
    }

    async fn put_immutable(&self, name: &str, data: &[u8]) -> Result<(), String> {
        if name.is_empty() || name.len() > 256 || data.len() > LIMIT {
            return Err("Invalid heap blob".into());
        }
        let mut blobs = self.blobs.lock().map_err(|_| "Heap storage unavailable")?;
        if let Some(index) = blobs.iter().position(|(id, _)| id == name) {
            if blobs[index].1 != data {
                return Err("Immutable heap conflict".into());
            }
            blobs.remove(index);
        }
        if blobs.len() == CAPACITY {
            blobs.pop_front();
        }
        blobs.push_back((name.into(), data.to_vec()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_is_bounded_and_immutable() {
        futures::executor::block_on(async {
            let store = MemoryHeapStorage::new();
            store.put_immutable("first", b"data").await.unwrap();
            assert!(store.put_immutable("first", b"other").await.is_err());
            assert!(store.get_bounded("first", 3).await.is_err());
            assert_eq!(store.get_bounded("first", 4).await.unwrap(), b"data");
            assert!(store.put("too-large", &vec![0; LIMIT + 1]).await.is_err());
            for i in 1..CAPACITY {
                store.put_immutable(&i.to_string(), b"value").await.unwrap();
            }
            store.put_immutable("first", b"data").await.unwrap();
            store.put_immutable("last", b"other").await.unwrap();
            assert!(store.get("1").await.is_err());
            assert_eq!(store.get("first").await.unwrap(), b"data");
            assert_eq!(store.list().await.unwrap().len(), CAPACITY);
            store.delete("first").await.unwrap();
            assert!(store.get("first").await.is_err());
        });
    }
}
