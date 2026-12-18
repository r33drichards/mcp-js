//! Serializable guest data only. The host never deserializes QuickJS
//! bytecode, process memory, or executable source supplied by a snapshot.
use super::*;
use crate::engine::{Checkpoint, Image};
use base64::{Engine, engine::general_purpose::STANDARD};
use rquickjs::{Ctx, Function};
use sha2::{Digest, Sha256};

const LIMIT: usize = 256 * 1024;

pub(super) struct Heap {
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

impl Heap {
    pub(super) fn authorize(input: &RunJs, policy: &Policy) -> Result<(), Error> {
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

    pub(super) fn load(
        service: &Executions,
        input: &RunJs,
        policy: &Policy,
    ) -> Result<Option<Self>, Error> {
        if !input.snapshot && input.heap.is_none() {
            return Ok(None);
        }
        let history = service.history.as_deref().ok_or(Error::InvalidHeap)?;
        if service.settings.transport == "embedded" {
            return Err(Error::InvalidHeap);
        }
        Self::authorize(input, policy)?;
        let owner = service.owner;
        let data = match &input.heap {
            None => String::new(),
            Some(id) => {
                let record = history.find_heap(&owner, id).map_err(|err| match err {
                    Error::NotFound => Error::HeapMissing,
                    other => other,
                })?;
                let encoded = record.snapshot.ok_or(Error::Storage)?;
                Self::decode(&owner, id, &encoded)?
            }
        };
        Ok(Some(Self { owner, data }))
    }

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
            (Some(id), Some(encoded)) => Self::decode(&owner, id, &encoded)?,
            (None, None) => String::new(),
            _ => return Err(Error::Storage),
        };
        Ok(Some(Self { owner, data }))
    }

    fn decode(owner: &[u8; 32], id: &str, encoded: &str) -> Result<String, Error> {
        let bytes = STANDARD.decode(encoded).map_err(|_| Error::Storage)?;
        let data = String::from_utf8(bytes).map_err(|_| Error::Storage)?;
        if data.is_empty() || data.len() > LIMIT || digest(owner, &data) != id {
            return Err(Error::Storage);
        }
        Ok(data)
    }

    // Pin the input in the queued record so an eviction cannot change which
    // heap is restored between admission and worker startup.
    pub(super) fn pin(self) -> Option<String> {
        self.restoring().then(|| STANDARD.encode(self.data))
    }

    pub(super) fn boxed(self) -> Box<dyn Checkpoint> {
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
            encoded: STANDARD.encode(data),
        })
    }
}
