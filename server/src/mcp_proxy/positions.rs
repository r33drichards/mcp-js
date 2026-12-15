//! One durable random key per deployment. Replay is intentional, so there is
//! no per-position row to overwrite or garbage collect. The authenticated
//! binding distinguishes short-lived catalog pages and durable event replay.
use super::*;
use base64::{Engine, prelude::BASE64_URL_SAFE_NO_PAD};
use mcp_metadata_store::{MetadataStore, Write};
use ring::{
    aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    rand::{SecureRandom, SystemRandom},
};

const TREE: &str = "mcp-proxy-positions-v1";
const KEY: &[u8] = b"key";
const MAX_CURSOR_BYTES: usize = 16 * 1024;

fn unavailable_key() -> ErrorData {
    ErrorData::internal_error("MCP position store unavailable", None)
}

fn random<const N: usize>() -> Result<[u8; N], ErrorData> {
    let mut bytes = [0; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| unavailable_key())?;
    Ok(bytes)
}

async fn key(store: &dyn MetadataStore) -> Result<Vec<u8>, ErrorData> {
    if let Some(bytes) = store.get(TREE, KEY).await.map_err(|_| unavailable_key())? {
        return Ok(bytes);
    }
    let bytes = random::<32>()?.to_vec();
    let init = Write::new(TREE, KEY, bytes.clone());
    if store
        .compare_and_swap(init, None, vec![])
        .await
        .map_err(|_| unavailable_key())?
    {
        store.flush().map_err(|_| unavailable_key())?;
        return Ok(bytes);
    }
    // Another replica initialized the key between our read and CAS.
    store
        .get(TREE, KEY)
        .await
        .map_err(|_| unavailable_key())?
        .ok_or_else(unavailable_key)
}

pub(super) struct Positions {
    key: LessSafeKey,
    binding: [u8; 32],
}

impl Positions {
    pub async fn new(route: &Route<'_>, name: &str, args: &Value) -> Result<Self, ErrorData> {
        let store = route.router.manager.state().store.backend().await?;
        let scope = json!([
            "events",
            &route.router.caller,
            route.alias,
            &route.source.identity,
            name,
            args
        ]);
        Self::for_scope(store.as_ref(), scope).await
    }

    pub(super) async fn for_scope(
        store: &dyn MetadataStore,
        scope: Value,
    ) -> Result<Self, ErrorData> {
        Self::bound(&key(store).await?, scope)
    }

    fn bound(key: &[u8], mut scope: Value) -> Result<Self, ErrorData> {
        scope.sort_all_objects();
        let binding = *blake3::hash(&serde_json::to_vec(&scope).map_err(|_| invalid())?).as_bytes();
        let key = UnboundKey::new(&AES_256_GCM, key).map_err(|_| unavailable_key())?;
        Ok(Self {
            key: LessSafeKey::new(key),
            binding,
        })
    }

    pub fn seal(&self, position: String) -> Result<String, ErrorData> {
        if position.len() > MAX_CURSOR_BYTES {
            return Err(invalid());
        }
        let nonce = random::<12>()?;
        let mut bytes = position.into_bytes();
        self.key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(self.binding),
                &mut bytes,
            )
            .map_err(|_| unavailable_key())?;
        bytes.extend(nonce);
        Ok(BASE64_URL_SAFE_NO_PAD.encode(bytes))
    }

    pub fn open(&self, cursor: &str) -> Result<String, ErrorData> {
        if cursor.len() > 2 * MAX_CURSOR_BYTES {
            return Err(invalid());
        }
        let mut bytes = BASE64_URL_SAFE_NO_PAD
            .decode(cursor)
            .map_err(|_| invalid())?;
        if bytes.len() < 28 || bytes.len() > MAX_CURSOR_BYTES + 28 {
            return Err(invalid());
        }
        let end = bytes.len() - 12;
        let (ciphertext, nonce) = bytes.split_at_mut(end);
        let plain = self
            .key
            .open_in_place(
                Nonce::try_assume_unique_for_key(nonce).map_err(|_| invalid())?,
                Aad::from(self.binding),
                ciphertext,
            )
            .map_err(|_| invalid())?;
        String::from_utf8(plain.to_vec()).map_err(|_| invalid())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mcp_metadata_store::SqliteStore;

    #[tokio::test]
    async fn replay_after_reopening_requires_same_scope_and_authentic_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let db = directory.path().join("events.db");
        let scope = json!([
            "events","alice","east","generation-independent","issue",{"region":"en","id":1}]);
        let cursor = {
            let store = SqliteStore::open(&db, "events").unwrap();
            let positions = Positions::bound(&key(&store).await.unwrap(), scope.clone()).unwrap();
            positions.seal("after:1".into()).unwrap()
        };
        let store = SqliteStore::open(&db, "events").unwrap();
        let key = key(&store).await.unwrap();
        let reordered = json!(["events","alice","east","generation-independent","issue",{"id":1,"region":"en"}]);
        let positions = Positions::bound(&key, reordered).unwrap();
        assert_eq!(positions.open(&cursor).unwrap(), "after:1");
        assert_eq!(positions.open(&cursor).unwrap(), "after:1");
        assert_eq!(
            positions
                .open(&positions.seal(String::new()).unwrap())
                .unwrap(),
            ""
        );
        for i in 0..scope.as_array().unwrap().len() {
            let mut wrong = scope.clone();
            wrong[i] = json!("changed");
            assert!(
                Positions::bound(&key, wrong)
                    .unwrap()
                    .open(&cursor)
                    .is_err()
            );
        }
        let mut bytes = BASE64_URL_SAFE_NO_PAD.decode(cursor).unwrap();
        bytes[0] ^= 1;
        assert!(
            positions
                .open(&BASE64_URL_SAFE_NO_PAD.encode(bytes))
                .is_err()
        );
    }
}
