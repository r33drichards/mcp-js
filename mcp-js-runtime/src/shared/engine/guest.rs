//! The portable part of a guest execution. Host capabilities, cancellation
//! and scheduling belong to the runner and never enter the guest program.

use std::time::Duration;

use super::typescript::strip_typescript_types;

pub(crate) struct GuestProgram {
    pub code: String,
    pub memory_bytes: usize,
    pub timeout: Duration,
}

impl GuestProgram {
    /// V8 and QuickJS both take JavaScript. Resolve and authorize any file
    /// source on the host before handing its contents to the compiler.
    pub fn javascript(source: &str, (memory_bytes, seconds): (usize, u64)) -> Result<Self, String> {
        Ok(Self {
            code: strip_typescript_types(source)?,
            memory_bytes,
            timeout: Duration::from_secs(seconds),
        })
    }
}

/// Common stateless MCP payload before adding any host-specific artifacts.
/// A failed native run can have no diagnostic, in which case error is null.
#[derive(serde::Serialize)]
#[serde(untagged)]
pub(crate) enum StatelessResult {
    Completed {
        output: String,
    },
    Failed {
        output: String,
        error: Option<String>,
    },
}
