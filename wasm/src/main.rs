mod artifacts;
mod auth;
mod cgi;
mod engine;
mod files;
mod mcp;
mod modules;
#[cfg(feature = "wasix")]
mod net;
mod policy;
mod web;

use std::io::{self, BufRead, Read, Write};

const MAX_REQUEST: u64 = 256 * 1024;

fn main() -> io::Result<()> {
    if std::env::args().nth(1).as_deref() == Some("--cgi")
        || std::env::var_os("REQUEST_METHOD").is_some()
    {
        return cgi::serve();
    }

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
            mcp::handle(&line, &serde_json::json!({}))
        };
        if let Some(value) = reply {
            writeln!(output, "{value}")?;
            output.flush()?;
        }
    }
}
