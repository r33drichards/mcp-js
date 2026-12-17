//! In-response artifacts scoped to one run_js call. The first MCP block carries
//! metadata, followed by payloads in the same order. REST embeds both together.
use std::{cell::RefCell, rc::Rc};

use base64::{Engine, engine::general_purpose::STANDARD};
use rmcp::model::ContentBlock;
use rquickjs::{Ctx, Exception, Function, TypedArray};
use serde::Serialize;
use serde_json::json;

use crate::policy::Policy;

const MAX_ARTIFACTS: usize = 16;
const MAX_BYTES: usize = 256 * 1024;

#[derive(Serialize)]
pub struct Metadata {
    key: String,
    mime_type: String,
    size_bytes: usize,
    inline: bool,
    encoding: &'static str,
}

#[derive(Serialize)]
struct Artifact {
    #[serde(flatten)]
    meta: Metadata,
    data: String,
}

#[derive(Default, Serialize)]
pub struct Artifacts(Vec<Artifact>);

impl Artifacts {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn metadata(&self) -> Vec<&Metadata> {
        self.0.iter().map(|a| &a.meta).collect()
    }

    pub fn content(&self) -> Vec<ContentBlock> {
        self.0
            .iter()
            .map(|a| {
                let mime = &a.meta.mime_type;
                if mime.starts_with("image/") {
                    ContentBlock::image(&a.data, mime)
                } else if mime.starts_with("audio/") {
                    ContentBlock::audio(&a.data, mime)
                } else {
                    ContentBlock::text(&a.data)
                }
            })
            .collect()
    }

    fn write(
        &mut self,
        policy: &Policy,
        key: String,
        mime: String,
        bytes: &[u8],
    ) -> Result<(), &'static str> {
        if key.is_empty() || key.len() > 256 {
            return Err("artifact key must contain 1 to 256 bytes");
        }
        if mime.len() > 128
            || !mime.bytes().all(|b| b.is_ascii_graphic())
            || !mime
                .split_once('/')
                .is_some_and(|(a, b)| !a.is_empty() && !b.is_empty())
        {
            return Err("artifact MIME type must be type/subtype, at most 128 bytes");
        }
        // Account for replacement before mutating the collection. A failed
        // write must leave the previous value intact.
        let mut total = 0;
        let mut count = 0;
        for artifact in self.0.iter().filter(|a| a.meta.key != key) {
            total += artifact.meta.size_bytes;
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
            &json!({
                "operation": "write", "key": key, "mime": mime, "data_length": bytes.len()
            }),
        ) {
            return Err("artifact denied by policy");
        }

        // Match the native MCP service. Image and audio blocks always use
        // Base64, even if the underlying bytes happen to be valid UTF-8.
        let (encoding, data) = match std::str::from_utf8(bytes) {
            Ok(text) if !mime.starts_with("image/") && !mime.starts_with("audio/") => {
                ("utf-8", text.to_owned())
            }
            _ => ("base64", STANDARD.encode(bytes)),
        };
        self.0.retain(|a| a.meta.key != key);
        self.0.push(Artifact {
            meta: Metadata {
                key,
                mime_type: mime,
                size_bytes: bytes.len(),
                inline: true,
                encoding,
            },
            data,
        });
        Ok(())
    }
}

pub fn install(
    ctx: &Ctx<'_>,
    policy: Policy,
    outputs: Rc<RefCell<Artifacts>>,
) -> rquickjs::Result<()> {
    let write = Function::new(
        ctx.clone(),
        move |ctx: Ctx<'_>, key: String, mime: String, view: TypedArray<'_, u8>| {
            // SAFETY: write runs synchronously and never enters QuickJS. The view
            // stays rooted until the payload is copied into the owned response.
            let bytes = unsafe { view.as_bytes() }
                .ok_or_else(|| Exception::throw_type(&ctx, "artifact buffer is detached"))?;
            outputs
                .borrow_mut()
                .write(&policy, key, mime, bytes)
                .map_err(|message| Exception::throw_message(&ctx, message))
        },
    )?;
    let install: Function = ctx.eval(include_str!("artifacts.js"))?;
    install.call((write,))
}
