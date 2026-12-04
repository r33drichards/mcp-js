#[path = "http_server.rs"]
mod http_server;
pub use http_server::HttpServer;

use reqwest::Client;
use serde_json::Value;
use std::time::Duration;

impl HttpServer {
    pub fn mcp_url(&self) -> String {
        format!("{}/mcp", self.base_url)
    }
}

pub const ACCEPT: &str = "application/json, text/event-stream";

pub fn client() -> Client {
    Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client")
}

/// Extract the JSON-RPC object from a Streamable HTTP POST response body, which
/// may be SSE-framed (`data:` lines) or a single JSON object.
pub fn parse_rpc(body: &str) -> Value {
    if body.contains("data:") {
        let mut data = String::new();
        for line in body.lines() {
            if let Some(rest) = line.strip_prefix("data:") {
                data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
            }
        }
        serde_json::from_str(&data).unwrap_or(Value::Null)
    } else {
        serde_json::from_str(body).unwrap_or(Value::Null)
    }
}
