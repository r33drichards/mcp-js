//! Wasmer Edge starts a fresh WASI command for each WCGI request.
use std::env;
use std::io::{self, Read, Write};

use rmcp::model::ProtocolVersion;
use serde_json::{Value, json};

use crate::{
    MAX_REQUEST, auth, engine,
    execution_service::ExecutionService,
    executions::{Error, Executions},
    mcp,
};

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
    let path = env::var("PATH_INFO").unwrap_or_default();
    let endpoint = endpoint(&path);
    let (status, result) = route(&body, &path, endpoint.as_deref());
    let mut out = io::stdout().lock();
    write!(out, "Status: {status}\r\nCache-Control: no-store\r\n")?;
    match (status, endpoint.as_deref()) {
        ("401 Unauthorized", _) => write!(out, "WWW-Authenticate: Bearer\r\n")?,
        ("405 Method Not Allowed", Some(route)) => write!(out, "Allow: {}\r\n", route.method())?,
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
    fn method(&self) -> &'static str {
        "POST"
    }
    fn validate(&self, body: &[u8]) -> Result<(), Response> {
        self.check_headers()?;
        let content_type = env::var("CONTENT_TYPE").unwrap_or_default();
        let mime = content_type.split(';').next().unwrap_or_default().trim();
        if !mime.eq_ignore_ascii_case("application/json") {
            return Err((
                "415 Unsupported Media Type",
                json!({"error":"Expected application/json"}),
            ));
        }
        if body.len() as u64 > MAX_REQUEST {
            return Err((
                "413 Content Too Large",
                self.invalid_request("Message exceeds 256 KiB"),
            ));
        }
        Ok(())
    }
    fn check_headers(&self) -> Result<(), Response> {
        Ok(())
    }
    fn invalid_request(&self, message: &'static str) -> Value {
        json!({"error":message})
    }
    fn execute(&self, body: &[u8], service: &Executions) -> Response;
}

struct Mcp;
struct Rest;

struct Lookup<'a> {
    id: &'a str,
    read: fn(&Executions, &str) -> Response,
}

fn endpoint(path: &str) -> Option<Box<dyn Endpoint + '_>> {
    match path {
        "/mcp" => Some(Box::new(Mcp)),
        "/api/exec" => Some(Box::new(Rest)),
        _ => {
            let tail = path.strip_prefix("/api/executions/")?;
            let lookup = match tail.split_once('/') {
                None => Lookup {
                    id: tail,
                    read: status,
                },
                Some((id, "output")) => Lookup { id, read: output },
                _ => return None,
            };
            Some(Box::new(lookup))
        }
    }
}

fn route(body: &[u8], path: &str, endpoint: Option<&dyn Endpoint>) -> Response {
    let method = env::var("REQUEST_METHOD").unwrap_or_default();
    if method == "GET" && matches!(path, "" | "/" | "/health") {
        return ("200 OK", json!({"status":"ok","endpoint":"/mcp"}));
    }
    let Some(endpoint) = endpoint else {
        return ("404 Not Found", json!({"error":"Not found"}));
    };
    if method != endpoint.method() {
        return ("405 Method Not Allowed", Value::Null);
    }
    if env::var_os("HTTP_ORIGIN").is_some() {
        return ("403 Forbidden", json!({"error":"Origin not allowed"}));
    }
    let (claims, owner) = match auth::authenticate() {
        Ok(identity) => identity,
        Err(response) => return response,
    };
    if let Err(response) = endpoint.validate(body) {
        return response;
    }
    match Executions::http(claims, owner) {
        Ok(service) => endpoint.execute(body, &service),
        Err(error) => execution_error(error),
    }
}

fn execution_error(error: Error) -> Response {
    let status = match error {
        Error::Denied => "403 Forbidden",
        Error::NotFound => "404 Not Found",
        Error::InvalidId | Error::InvalidRange => "400 Bad Request",
        Error::Policy | Error::Storage | Error::Commit => "503 Service Unavailable",
    };
    (status, json!({"error": error.message()}))
}

impl Endpoint for Lookup<'_> {
    fn method(&self) -> &'static str {
        "GET"
    }

    fn validate(&self, body: &[u8]) -> Result<(), Response> {
        body.is_empty().then_some(()).ok_or((
            "400 Bad Request",
            self.invalid_request("Expected an empty request body"),
        ))
    }

    fn execute(&self, _: &[u8], service: &Executions) -> Response {
        (self.read)(service, self.id)
    }
}

fn status(service: &Executions, id: &str) -> Response {
    match service.execution_info(id) {
        Ok(info) => ("200 OK", json!(info)),
        Err(error) => execution_error(error),
    }
}

fn output(service: &Executions, id: &str) -> Response {
    let raw = env::var("QUERY_STRING").unwrap_or_default();
    let Ok(query) = serde_urlencoded::from_str(&raw) else {
        return ("400 Bad Request", json!({"error":"Invalid output query"}));
    };
    match service.execution_output(id, query) {
        Ok(page) => ("200 OK", json!(page)),
        Err(error) => execution_error(error),
    }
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

    fn execute(&self, body: &[u8], service: &Executions) -> Response {
        match mcp::handle(body, service) {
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
    fn execute(&self, body: &[u8], service: &Executions) -> Response {
        let Ok(args) = serde_json::from_slice::<engine::RunJs>(body) else {
            return (
                "400 Bad Request",
                self.invalid_request("Invalid run_js arguments"),
            );
        };
        match service.run(args) {
            Ok(run) => ("200 OK", json!(run)),
            Err(error) => execution_error(error),
        }
    }
}
