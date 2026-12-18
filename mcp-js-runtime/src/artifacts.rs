//! Inline output is always available. An optional keyed store also serves
//! guest, MCP and REST readers. Execution history keeps only the inline metadata.
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use jiff::Timestamp;
use rmcp::model::ContentBlock;
use rquickjs::{Ctx, Exception, Function, TypedArray, Value};
use serde::{Serialize, Serializer};
use serde_json::json;

use crate::artifact_service::ArtifactContent;
use crate::artifact_store::{MAX_BYTES, Meta, Store, Stored, valid_key, valid_mime};
use crate::executions::Error;
use crate::policy::Policy;

const MAX_ARTIFACTS: usize = 16;
const MAX_OPERATIONS: usize = 128;

/// Both guest code and host APIs must pass the same read and visibility
/// checks. A listing grant alone does not make every key visible.
#[derive(Clone)]
pub struct Access {
    store: Arc<dyn Store>,
    policy: Policy,
}

impl Access {
    pub fn new(store: Arc<dyn Store>, policy: Policy) -> Self {
        Self { store, policy }
    }

    pub fn get(&self, key: &str) -> Result<Option<Stored>, Error> {
        if !valid_key(key) {
            return Err(Error::InvalidKey);
        }
        if !self.policy.artifact_visible(key)
            || !self
                .policy
                .allow("artifact", &json!({"operation":"read","key":key}))
        {
            return Err(Error::Denied);
        }
        self.store.get(key)
    }

    pub fn list(&self) -> Result<Vec<Meta>, Error> {
        if !self.policy.allow("artifact", &json!({"operation":"list"})) {
            return Err(Error::Denied);
        }
        let mut items = self.store.list()?;
        items.retain(|meta| self.policy.artifact_visible(&meta.key));
        Ok(items)
    }

    fn install<'js>(self, ctx: &Ctx<'js>, budget: Budget) -> rquickjs::Result<()> {
        let artifact: Function = ctx.globals().get("artifact")?;
        let reader = self.clone();
        let reads = budget.clone();
        artifact.set(
            "get",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>, key: String| {
                reads.charge(&ctx)?;
                let Some(stored) = reader
                    .get(&key)
                    .map_err(|e| Exception::throw_message(&ctx, e.message()))?
                else {
                    return Ok(Value::new_null(ctx));
                };
                let value = ctx.json_parse(json!(stored.meta).to_string())?;
                let object = value
                    .into_object()
                    .ok_or_else(|| Exception::throw_message(&ctx, "Invalid artifact metadata"))?;
                object.set("bytes", TypedArray::<u8>::new_copy(ctx, stored.bytes)?)?;
                Ok::<_, rquickjs::Error>(object.into_value())
            })?,
        )?;
        artifact.set(
            "list",
            Function::new(ctx.clone(), move |ctx: Ctx<'js>| {
                budget.charge(&ctx)?;
                let list = self
                    .list()
                    .map_err(|e| Exception::throw_message(&ctx, e.message()))?;
                ctx.json_parse(json!(list).to_string())
            })?,
        )
    }
}

#[derive(Clone, Default)]
struct Budget(Rc<Cell<usize>>);

impl Budget {
    fn charge(&self, ctx: &Ctx<'_>) -> rquickjs::Result<()> {
        let used = self.0.get();
        if used >= MAX_OPERATIONS {
            return Err(Exception::throw_message(
                ctx,
                "at most 128 artifact operations per run",
            ));
        }
        self.0.set(used + 1);
        Ok(())
    }
}

#[derive(Serialize)]
pub struct Metadata {
    key: String,
    mime_type: String,
    size_bytes: u64,
    inline: bool,
    encoding: &'static str,
}

impl ArtifactContent {
    pub fn block(&self) -> ContentBlock {
        match self {
            Self::Image {
                data_base64,
                mime_type,
            } => ContentBlock::image(data_base64, mime_type),
            Self::Audio {
                data_base64,
                mime_type,
            } => ContentBlock::audio(data_base64, mime_type),
            Self::Text(data) | Self::Base64(data) => ContentBlock::text(data),
        }
    }

    fn inline_data<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(match self {
            Self::Image { data_base64, .. } | Self::Audio { data_base64, .. } => data_base64,
            Self::Text(data) | Self::Base64(data) => data,
        })
    }
}

#[derive(Serialize)]
struct Inline {
    #[serde(flatten)]
    meta: Metadata,
    #[serde(serialize_with = "ArtifactContent::inline_data")]
    data: ArtifactContent,
}

#[derive(Default, Serialize)]
#[serde(transparent)]
pub struct Artifacts {
    inline: Vec<Inline>,
    #[serde(skip)]
    store: Option<Arc<dyn Store>>,
    #[serde(skip)]
    execution_id: Option<String>,
}

impl Artifacts {
    pub fn new(store: Option<Arc<dyn Store>>, execution_id: Option<String>) -> Self {
        Self {
            inline: Vec::new(),
            store,
            execution_id,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.inline.is_empty()
    }

    pub fn metadata(&self) -> Vec<&Metadata> {
        self.inline.iter().map(|a| &a.meta).collect()
    }

    pub fn content(&self) -> Vec<ContentBlock> {
        self.inline.iter().map(|a| a.data.block()).collect()
    }

    fn write(
        &mut self,
        policy: &Policy,
        key: String,
        mime: String,
        bytes: &[u8],
    ) -> Result<(), &'static str> {
        if !valid_key(&key) {
            return Err("artifact key must contain 1 to 256 bytes");
        }
        if !valid_mime(&mime) {
            return Err("artifact MIME type must be type/subtype, at most 128 bytes");
        }
        // Check the replacement before committing to either destination.
        let mut total = 0;
        let mut count = 0;
        for artifact in self.inline.iter().filter(|a| a.meta.key != key) {
            total += artifact.meta.size_bytes as usize;
            count += 1;
        }
        if count >= MAX_ARTIFACTS {
            return Err("at most 16 artifacts per call");
        }
        if bytes.len() > MAX_BYTES - total {
            return Err("artifacts exceed 256 KiB per call");
        }
        if !policy.allow(
            "artifact",
            &json!({"operation":"write", "key":key, "mime":mime, "data_length":bytes.len()}),
        ) {
            return Err("artifact denied by policy");
        }
        let stored = Stored {
            meta: Meta {
                key: key.clone(),
                mime_type: mime.clone(),
                size_bytes: bytes.len() as u64,
                created_at: Timestamp::now().to_string(),
                execution_id: self.execution_id.clone(),
            },
            bytes: bytes.to_vec(),
        };
        let data = stored.content();
        self.store
            .as_ref()
            .map(|store| store.put(stored))
            .transpose()
            .map_err(|e| e.message())?;

        // Inline responses describe media bytes as base64. get_artifact
        // additionally identifies the kind of MCP content block in encoding.
        let encoding = match data.encoding() {
            "image" | "audio" => "base64",
            other => other,
        };
        self.inline.retain(|a| a.meta.key != key);
        self.inline.push(Inline {
            meta: Metadata {
                key,
                mime_type: mime,
                size_bytes: bytes.len() as u64,
                inline: true,
                encoding,
            },
            data,
        });
        Ok(())
    }
}

pub fn install<'js>(
    ctx: &Ctx<'js>,
    policy: Policy,
    outputs: Rc<RefCell<Artifacts>>,
) -> rquickjs::Result<()> {
    let readers = outputs
        .borrow()
        .store
        .clone()
        .map(|store| Access::new(store, policy.clone()));
    let budget = Budget::default();
    let writes = budget.clone();
    let write = Function::new(
        ctx.clone(),
        move |ctx: Ctx<'_>, key: String, mime: String, view: TypedArray<'_, u8>| {
            writes.charge(&ctx)?;
            // SAFETY: write is synchronous and never enters QuickJS. The view
            // stays rooted until its bytes are copied into owned storage.
            let bytes = unsafe { view.as_bytes() }
                .ok_or_else(|| Exception::throw_type(&ctx, "artifact buffer is detached"))?;
            outputs
                .borrow_mut()
                .write(&policy, key, mime, bytes)
                .map_err(|message| Exception::throw_message(&ctx, message))
        },
    )?;
    let install: Function = ctx.eval(include_str!("artifacts.js"))?;
    install.call::<_, ()>((write,))?;
    readers
        .map(|access| access.install(ctx, budget))
        .transpose()?;
    Ok(())
}
