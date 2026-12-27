#![doc = include_str!("../README.md")]
#[path = "shared/engine/blob.rs"]
pub mod blob;
pub use blob::BlobStorage;
pub use console_page::{ConsoleOutputPage, OutputQuery};
pub use execution_service::{
    ExecutionDetails, ExecutionOutput, ExecutionService, ExecutionSummary, Submit,
};
#[cfg(feature = "network")]
pub use executions::heap::MemoryHeapStorage;
#[cfg(feature = "network")]
pub use executions::interactive::{
    Event, ExecutionContext, ExecutionHost, ExecutionRequest, ExecutionStatus, Observation,
};
#[cfg(feature = "network")]
#[path = "shared/engine/fetch_headers.rs"]
mod fetch_headers;
#[cfg(feature = "network")]
pub use host::{FetchCredential, FetchHeader};
mod embedded;
mod runtime;
#[cfg(feature = "network")]
pub use embedded::ToolHost;
pub use embedded::{Config, QuickJs};
#[cfg(feature = "network")]
pub use host::ExecutionTools;
pub use runtime::{Backend, Runtime, RuntimeError, ToolDefinition};
mod artifacts;
#[cfg(feature = "command")]
mod auth;
#[cfg(feature = "command")]
mod cgi;
// The native host derives UniFFI bindings for these shared wire types.
macro_rules! host_record {
    ($item:item) => {
        $item
    };
}
#[path = "shared/engine/artifact_service.rs"]
mod artifact_service;
mod artifact_store;
#[path = "shared/engine/console_page.rs"]
mod console_page;
mod engine;
#[path = "shared/engine/execution_service.rs"]
mod execution_service;
mod executions;
#[cfg(feature = "command")]
mod files;
mod history;
mod host;
mod mcp;
mod modules;
mod policy;
mod web;

#[cfg(feature = "command")]
use std::io::{self, BufRead, Read, Write};

const MAX_REQUEST: u64 = 256 * 1024;

#[cfg(feature = "command")]
pub fn serve() -> io::Result<()> {
    #[cfg(feature = "network")]
    match std::env::args().nth(1).as_deref() {
        Some("--recover-jobs") => return executions::wasix::recover_jobs(),
        Some("--worker") => return executions::wasix::worker(false),
        Some("--worker-once") => return executions::wasix::worker(true),
        _ => {}
    }
    if std::env::args().nth(1).as_deref() == Some("--http")
        || std::env::var_os("MCP_JS_HTTP").is_some()
    {
        return cgi::serve_http();
    }
    if std::env::args().nth(1).as_deref() == Some("--cgi")
        || std::env::var_os("REQUEST_METHOD").is_some()
    {
        return cgi::serve();
    }

    let service = executions::Executions::stdio().map_err(|e| io::Error::other(e.message()))?;
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        let count = input
            .by_ref()
            .take(MAX_REQUEST + 1)
            .read_until(b'\n', &mut line)?;
        if count == 0 {
            return Ok(());
        }
        let reply = if line.len() as u64 > MAX_REQUEST && !line.ends_with(b"\n") {
            input.skip_until(b'\n')?;
            Some(mcp::invalid_request("Message exceeds 256 KiB"))
        } else {
            mcp::handle(&line, &service)
        };
        if let Some(value) = reply {
            writeln!(output, "{value}")?;
            output.flush()?;
        }
    }
}
