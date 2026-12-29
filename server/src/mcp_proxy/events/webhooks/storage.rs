//! Each encrypted row contains one registration and its bounded FIFO. CAS
//! protects concurrent receiver, refresh, delivery and cleanup operations.
//! AAD prevents moving a row between source slots or tenants.
use super::*;
use crate::mcp_proxy::store::Backend;
use mcp_metadata_store::Write;
use ring::aead::{Aad, LessSafeKey, Nonce};

const TREE: &str = "mcp-webhook-registrations-v1";
pub(super) const LIMIT: usize = 64;
const MAX_ROW: usize = 340 * 1024;

fn db_error() -> ErrorData {
    ErrorData::internal_error("Webhook storage unavailable", None)
}

pub(super) struct Row {
    pub key: String,
    bytes: Option<Vec<u8>>,
    pub sub: Option<Record>,
}

fn seal(key: &LessSafeKey, slot: &str, sub: &Record) -> Result<Vec<u8>, ErrorData> {
    let mut bytes = serde_json::to_vec(sub).map_err(|_| db_error())?;
    if bytes.len() > MAX_ROW {
        return Err(exhausted("webhookBytes", MAX_ROW as u64));
    }
    let nonce = rand::random::<[u8; 12]>();
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce),
        Aad::from(slot.as_bytes()),
        &mut bytes,
    )
    .map_err(|_| db_error())?;
    bytes.extend(nonce);
    Ok(bytes)
}

fn open(key: &LessSafeKey, slot: &str, mut bytes: Vec<u8>) -> Result<Record, ErrorData> {
    let end = bytes.len().checked_sub(12).ok_or_else(db_error)?;
    let (ct, nonce) = bytes.split_at_mut(end);
    let plain = key
        .open_in_place(
            Nonce::try_assume_unique_for_key(nonce).map_err(|_| db_error())?,
            Aad::from(slot.as_bytes()),
            ct,
        )
        .map_err(|_| db_error())?;
    serde_json::from_slice(plain).map_err(|_| db_error())
}

impl Row {
    fn decode(gateway: &Gateway, key: String, bytes: Option<Vec<u8>>) -> Result<Self, ErrorData> {
        let sub = bytes
            .as_ref()
            .filter(|b| !b.is_empty())
            .map(|b| open(&gateway.key, &key, b.clone()))
            .transpose()?;
        Ok(Self { key, bytes, sub })
    }

    pub async fn load(store: &Backend, gateway: &Gateway, key: &str) -> Result<Self, ErrorData> {
        let bytes = store
            .get(TREE, key.as_bytes())
            .await
            .map_err(|_| db_error())?;
        Self::decode(gateway, key.into(), bytes)
    }

    pub async fn save(&mut self, store: &Backend, gateway: &Gateway) -> Result<bool, ErrorData> {
        let new = match self.sub.as_ref() {
            Some(sub) => seal(&gateway.key, &self.key, sub)?,
            None => vec![],
        };
        if store
            .compare_and_swap(
                Write::new(TREE, self.key.as_bytes(), new.clone()),
                self.bytes.clone(),
                vec![],
            )
            .await
            .map_err(|_| db_error())?
        {
            self.bytes = Some(new);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub async fn commit(&mut self, store: &Backend, gateway: &Gateway) -> Result<(), ErrorData> {
        if self.save(store, gateway).await? {
            Ok(())
        } else {
            Err(busy())
        }
    }
}

pub(super) async fn rows(store: &Backend, gateway: &Gateway) -> Result<Vec<Row>, ErrorData> {
    let prefix = format!("{}_", gateway.alias);
    let rows = store
        .scan(TREE, prefix.as_bytes(), false, Some(LIMIT))
        .await
        .map_err(|_| db_error())?;
    rows.into_iter()
        .map(|(k, v)| {
            Row::decode(
                gateway,
                String::from_utf8(k).map_err(|_| db_error())?,
                Some(v),
            )
        })
        .collect()
}

pub(super) fn select(gateway: &Gateway, mut rows: Vec<Row>, id: &str) -> Result<Row, ErrorData> {
    if let Some(i) = rows
        .iter()
        .position(|row| row.sub.as_ref().is_some_and(|s| s.id == id))
    {
        return Ok(rows.swap_remove(i));
    }
    for n in 0..LIMIT {
        let key = format!("{}_{n:02}", gateway.alias);
        match rows.iter().position(|row| row.key == key) {
            Some(i) if rows[i].sub.is_none() => return Ok(rows.swap_remove(i)),
            Some(_) => continue,
            None => {
                return Ok(Row {
                    key,
                    bytes: None,
                    sub: None,
                });
            }
        }
    }
    Err(exhausted("webhooks", LIMIT as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(bytes: &[u8; 32]) -> LessSafeKey {
        LessSafeKey::new(UnboundKey::new(&AES_256_GCM, bytes).unwrap())
    }

    #[test]
    fn protected_registration_cannot_move_slots_or_change_key_or_contents() {
        let record: Record = serde_json::from_value(json!({
            "id":"sub_east", "owner":{"transport":"http","subject":"owner"},
            "identity":"stable-source", "receiver":"https://proxy.example/receiver",
            "name":"east__issue", "args":{}, "input_schema":{}, "payload_schema":{},
            "source_id":"private-id", "source_secret":wire::new_secret(),
            "url":"https://consumer.example/", "secret":wire::new_secret(),
            "expires":9000, "renew":7000, "queue":[], "seen":[], "phase":"Active",
            "busy_until":0, "suspended":false, "retry_cleanup":0
        }))
        .unwrap();
        let original = key(&[1; 32]);
        let mut bytes = seal(&original, "east_01", &record).unwrap();
        assert_ne!(bytes, seal(&original, "east_01", &record).unwrap());
        let restored = open(&original, "east_01", bytes.clone()).unwrap();
        assert_eq!(restored.secret, record.secret);
        assert_eq!(restored.source_id, record.source_id);
        assert!(open(&original, "east_00", bytes.clone()).is_err());
        assert!(open(&original, "west_01", bytes.clone()).is_err());
        assert!(open(&key(&[2; 32]), "east_01", bytes.clone()).is_err());
        assert!(open(&original, "east_01", bytes[..10].to_owned()).is_err());
        bytes[0] ^= 1;
        assert!(open(&original, "east_01", bytes).is_err());
    }

    fn gateway(alias: &str) -> Gateway {
        Gateway {
            alias: alias.into(),
            config: WebhookConfig {
                receiver_origin: "https://proxy.example/".into(),
                destinations: vec!["https://consumer.example/".into()],
                key_env: "WEBHOOK_KEY".into(),
                ca_pem: None,
            },
            key: key(&[7; 32]),
            control: tokio::sync::Mutex::new(()),
            wake: tokio::sync::Notify::new(),
            incoming: tokio::sync::Semaphore::new(16),
            verified: std::sync::Mutex::new(std::collections::HashMap::new()),
        }
    }

    fn record(id: &str) -> Record {
        serde_json::from_value(json!({
            "id":id, "owner":{"transport":"http","subject":"owner"},
            "identity":"stable-source", "receiver":"https://proxy.example/receiver",
            "name":"east__issue", "args":{}, "input_schema":{}, "payload_schema":{},
            "source_id":"private-id", "source_secret":wire::new_secret(),
            "url":"https://consumer.example/", "secret":wire::new_secret(),
            "expires":9000, "renew":7000, "queue":[], "seen":[], "phase":"Active",
            "busy_until":0, "suspended":false, "retry_cleanup":0
        }))
        .unwrap()
    }

    fn row(gateway: &Gateway, slot: usize, sub: Option<Record>) -> Row {
        Row {
            key: format!("{}_{slot:02}", gateway.alias),
            bytes: None,
            sub,
        }
    }

    #[test]
    fn select_returns_the_row_holding_the_requested_subscription() {
        let g = gateway("east");
        let rows = vec![
            row(&g, 0, Some(record("sub_other"))),
            row(&g, 1, Some(record("sub_wanted"))),
            row(&g, 2, None),
        ];
        let picked = select(&g, rows, "sub_wanted").unwrap();
        assert_eq!(picked.key, "east_01");
        assert_eq!(picked.sub.unwrap().id, "sub_wanted");
    }

    #[test]
    fn select_reuses_the_first_empty_slot_before_creating_a_new_one() {
        let g = gateway("east");
        let rows = vec![row(&g, 0, Some(record("sub_other"))), row(&g, 1, None)];
        let picked = select(&g, rows, "sub_new").unwrap();
        assert_eq!(picked.key, "east_01");
        assert!(picked.sub.is_none());
    }

    #[test]
    fn select_creates_the_first_missing_slot_after_occupied_ones() {
        let g = gateway("west");
        let rows = vec![
            row(&g, 0, Some(record("sub_a"))),
            row(&g, 1, Some(record("sub_b"))),
        ];
        let picked = select(&g, rows, "sub_new").unwrap();
        assert_eq!(picked.key, "west_02");
        assert!(picked.sub.is_none());
        assert!(picked.bytes.is_none());
    }

    #[test]
    fn select_reports_exhaustion_when_every_slot_is_occupied() {
        let g = gateway("full");
        let rows = (0..LIMIT)
            .map(|slot| row(&g, slot, Some(record(&format!("sub_{slot}")))))
            .collect();
        assert!(select(&g, rows, "sub_new").is_err());
    }

    #[test]
    fn compound_key_canonicalizes_nested_arguments_and_binds_owner_and_destination() {
        let identity = |subject: &str, domain: &str, args: Value| {
            hash(json!([{"subject":subject}, format!("https://{domain}/"), "east__issue", args]))
        };
        let args = json!({"a":1,"b":{"x":1,"y":2}});
        let id = identity("a", "one.example", args.clone());
        assert_eq!(
            id,
            identity("a", "one.example", json!({"b":{"y":2,"x":1},"a":1}))
        );
        assert_ne!(id, identity("b", "one.example", args.clone()));
        assert_ne!(id, identity("a", "two.example", args));
    }
}
