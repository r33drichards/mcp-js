//! Stored artifacts and MCP content rendering shared by V8 and QuickJS.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};

pub(crate) trait ArtifactService {
    type Error;
    fn stored_artifact(&self, key: &str) -> Result<Artifact, Self::Error>;
    fn artifact_catalog(&self) -> Result<Vec<ArtifactMeta>, Self::Error>;
}

host_record! {
    /// Artifact metadata (everything except the payload bytes).
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct ArtifactMeta {
        pub key: String,
        pub mime_type: String,
        pub size_bytes: u64,
        pub created_at: String,
        /// Execution that (last) wrote this artifact, when known.
        #[serde(skip_serializing_if = "Option::is_none")]
        pub execution_id: Option<String>,
    }
}

/// A stored artifact: metadata plus payload bytes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Artifact {
    pub meta: ArtifactMeta,
    pub bytes: Vec<u8>,
}

/// Transport-agnostic rendering of an artifact payload, keyed off the stored
/// mime type. Artifacts are generic containers — any mime type, any bytes —
/// and the MCP handlers map each variant to the closest MCP-spec content
/// block: `Image` → `ImageContent`, `Audio` → `AudioContent` (both base64
/// data + mimeType per the spec), everything else → `TextContent`.
#[derive(Debug, Clone)]
pub enum ArtifactContent {
    /// `image/*` artifact → MCP `ImageContent` (base64 data + mime type).
    Image {
        data_base64: String,
        mime_type: String,
    },
    /// `audio/*` artifact → MCP `AudioContent` (base64 data + mime type).
    Audio {
        data_base64: String,
        mime_type: String,
    },
    /// UTF-8 payload of any other mime type → MCP `TextContent` (raw text).
    Text(String),
    /// Any other binary payload → MCP `TextContent` carrying base64.
    Base64(String),
}

impl ArtifactContent {
    /// Label for JSON metadata so callers know what they're getting.
    pub fn encoding(&self) -> &'static str {
        match self {
            ArtifactContent::Image { .. } => "image",
            ArtifactContent::Audio { .. } => "audio",
            ArtifactContent::Text(_) => "utf-8",
            ArtifactContent::Base64(_) => "base64",
        }
    }
}

impl Artifact {
    /// Render once, preserving text exactly and binary bytes via Base64.
    pub fn content(&self) -> ArtifactContent {
        match self.encoding() {
            "image" => ArtifactContent::Image {
                data_base64: STANDARD.encode(&self.bytes),
                mime_type: self.meta.mime_type.clone(),
            },
            "audio" => ArtifactContent::Audio {
                data_base64: STANDARD.encode(&self.bytes),
                mime_type: self.meta.mime_type.clone(),
            },
            "utf-8" => ArtifactContent::Text(String::from_utf8_lossy(&self.bytes).into_owned()),
            _ => ArtifactContent::Base64(STANDARD.encode(&self.bytes)),
        }
    }

    /// Determine the wire encoding without allocating an encoded payload.
    pub fn encoding(&self) -> &'static str {
        match self.meta.mime_type.split_once('/') {
            Some(("image", _)) => "image",
            Some(("audio", _)) => "audio",
            _ if std::str::from_utf8(&self.bytes).is_ok() => "utf-8",
            _ => "base64",
        }
    }
}
