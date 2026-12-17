//! Wasmer Edge starts a fresh WASI command for each WCGI request.
use std::env;
use std::io::{self, Read, Write};

use rmcp::model::ProtocolVersion;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;

use crate::{MAX_REQUEST, mcp};

pub fn serve() -> io::Result<()> {
    let mut body = Vec::new();
    // CGI servers can keep stdin open until the response is complete.
    // For chunked uploads WCGI supplies EOF instead of a content length.
    let length = env::var("CONTENT_LENGTH")
        .ok()
        .and_then(|n| n.parse::<u64>().ok())
        .unwrap_or(MAX_REQUEST + 1);
    io::stdin()
        .take(length.min(MAX_REQUEST + 1))
        .read_to_end(&mut body)?;
    let (status, result) = route(&body);
    let mut out = io::stdout().lock();
    write!(out, "Status: {status}\r\nCache-Control: no-store\r\n")?;
    if status == "401 Unauthorized" {
        write!(out, "WWW-Authenticate: Bearer\r\n")?;
    } else if status == "405 Method Not Allowed" {
        write!(out, "Allow: POST\r\n")?;
    }
    if result.is_null() {
        write!(out, "\r\n")
    } else {
        write!(out, "Content-Type: application/json\r\n\r\n{result}")
    }
}

fn route(body: &[u8]) -> (&'static str, Value) {
    let path = env::var("PATH_INFO").unwrap_or_default();
    let method = env::var("REQUEST_METHOD").unwrap_or_default();
    if matches!(path.as_str(), "" | "/" | "/health") && method == "GET" {
        return ("200 OK", json!({"status":"ok","endpoint":"/mcp"}));
    }
    if path != "/mcp" {
        return ("404 Not Found", json!({"error":"Not found"}));
    }
    if method != "POST" {
        return ("405 Method Not Allowed", Value::Null);
    }
    // This endpoint is for non-browser MCP clients.
    if env::var_os("HTTP_ORIGIN").is_some() {
        return ("403 Forbidden", json!({"error":"Origin not allowed"}));
    }
    let token = env::var("MCP_JS_TOKEN").unwrap_or_default();
    if token.trim().len() < 32 {
        return (
            "503 Service Unavailable",
            json!({"error":"Configure MCP_JS_TOKEN"}),
        );
    }
    let auth = env::var("HTTP_AUTHORIZATION").unwrap_or_default();
    let bearer = auth.strip_prefix("Bearer ").unwrap_or_default();
    if !bool::from(bearer.as_bytes().ct_eq(token.as_bytes())) {
        return ("401 Unauthorized", json!({"error":"Unauthorized"}));
    }
    if let Ok(version) = env::var("HTTP_MCP_PROTOCOL_VERSION")
        && !ProtocolVersion::KNOWN_VERSIONS
            .iter()
            .any(|v| v.as_str() == version)
    {
        return (
            "400 Bad Request",
            mcp::invalid_request("Unsupported MCP-Protocol-Version"),
        );
    }
    let content_type = env::var("CONTENT_TYPE").unwrap_or_default();
    let mime = content_type.split(';').next().unwrap_or_default().trim();
    if !mime.eq_ignore_ascii_case("application/json") {
        return (
            "415 Unsupported Media Type",
            json!({"error":"Expected application/json"}),
        );
    }
    if body.len() as u64 > MAX_REQUEST {
        return (
            "413 Content Too Large",
            mcp::invalid_request("Message exceeds 256 KiB"),
        );
    }
    match mcp::handle(body) {
        Some(value) if value["error"].is_object() && value["id"].is_null() => {
            ("400 Bad Request", value)
        }
        Some(value) => ("200 OK", value),
        None => ("202 Accepted", Value::Null),
    }
}
