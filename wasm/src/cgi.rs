//! Wasmer Edge starts a fresh WASI command for each WCGI request.
use std::env;
use std::io::{self, Read, Write};

use rmcp::model::ProtocolVersion;
use serde_json::{Value, json};

use crate::{MAX_REQUEST, auth, engine, mcp, policy};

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
    match status {
        "401 Unauthorized" => write!(out, "WWW-Authenticate: Bearer\r\n")?,
        "405 Method Not Allowed" => write!(out, "Allow: POST\r\n")?,
        _ => {}
    }
    if result.is_null() {
        write!(out, "\r\n")
    } else {
        write!(out, "Content-Type: application/json\r\n\r\n{result}")
    }
}

type Response = (&'static str, Value);

trait Endpoint {
    fn check_headers(&self) -> Result<(), Response> {
        Ok(())
    }
    fn invalid_request(&self, message: &'static str) -> Value;
    fn execute(&self, body: &[u8], claims: &Value) -> Response;
}

struct Mcp;
struct Rest;

fn route(body: &[u8]) -> Response {
    let path = env::var("PATH_INFO").unwrap_or_default();
    let method = env::var("REQUEST_METHOD").unwrap_or_default();
    let endpoint: &dyn Endpoint = match path.as_str() {
        "" | "/" | "/health" if method == "GET" => {
            return ("200 OK", json!({"status":"ok","endpoint":"/mcp"}));
        }
        "/mcp" => &Mcp,
        "/api/exec" => &Rest,
        _ => return ("404 Not Found", json!({"error":"Not found"})),
    };
    if method != "POST" {
        return ("405 Method Not Allowed", Value::Null);
    }
    // Both endpoints are for non-browser clients.
    if env::var_os("HTTP_ORIGIN").is_some() {
        return ("403 Forbidden", json!({"error":"Origin not allowed"}));
    }
    let claims = match auth::authenticate() {
        Ok(claims) => claims,
        Err(response) => return response,
    };
    if let Err(response) = endpoint.check_headers() {
        return response;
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
            endpoint.invalid_request("Message exceeds 256 KiB"),
        );
    }
    endpoint.execute(body, &claims)
}

impl Endpoint for Mcp {
    fn check_headers(&self) -> Result<(), Response> {
        if let Ok(version) = env::var("HTTP_MCP_PROTOCOL_VERSION")
            && !ProtocolVersion::KNOWN_VERSIONS
                .iter()
                .any(|v| v.as_str() == version)
        {
            return Err((
                "400 Bad Request",
                self.invalid_request("Unsupported MCP-Protocol-Version"),
            ));
        }
        Ok(())
    }

    fn invalid_request(&self, message: &'static str) -> Value {
        mcp::invalid_request(message)
    }

    fn execute(&self, body: &[u8], claims: &Value) -> Response {
        match mcp::handle(body, claims) {
            Some(value) if value["error"].is_object() && value["id"].is_null() => {
                ("400 Bad Request", value)
            }
            Some(value) => ("200 OK", value),
            None => ("202 Accepted", Value::Null),
        }
    }
}

// WCGI responses are synchronous. Both transports use the same typed request,
// verified claims, execution limits and guest bindings.
impl Endpoint for Rest {
    fn invalid_request(&self, message: &'static str) -> Value {
        json!({"error": message})
    }

    fn execute(&self, body: &[u8], claims: &Value) -> Response {
        let Ok(args) = serde_json::from_slice::<engine::RunJs>(body) else {
            return (
                "400 Bad Request",
                self.invalid_request("Invalid run_js arguments"),
            );
        };
        match engine::run_js(args, claims) {
            Ok(run) => ("200 OK", json!(run)),
            Err(error) => {
                let status = match error {
                    policy::Error::Config => "503 Service Unavailable",
                    policy::Error::Denied => "403 Forbidden",
                };
                (status, json!({"error": error.message()}))
            }
        }
    }
}
