//! Wasmer Edge starts a fresh WASI command for each WCGI request.
use std::env;
use std::io::{self, Read, Write};

use rmcp::model::ProtocolVersion;
use serde_json::{Value, json};

use crate::{
    MAX_REQUEST,
    artifact_service::{Artifact, ArtifactService},
    auth, engine,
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
    let Response(status, result) = route(&body, &path, endpoint.as_deref());
    let mut out = io::stdout().lock();
    write!(out, "Status: {status}\r\nCache-Control: no-store\r\n")?;
    match (status, endpoint.as_deref()) {
        ("401 Unauthorized", _) => write!(out, "WWW-Authenticate: Bearer\r\n")?,
        ("405 Method Not Allowed", Some(route)) => write!(out, "Allow: {}\r\n", route.method())?,
        _ => {}
    }
    result.send(&mut out)
}

struct Response(&'static str, Box<dyn Body>);

fn respond(status: &'static str, body: impl Body + 'static) -> Response {
    Response(status, Box::new(body))
}

trait Body {
    fn send(&self, out: &mut dyn Write) -> io::Result<()>;
}

impl Body for Value {
    fn send(&self, out: &mut dyn Write) -> io::Result<()> {
        match self {
            Value::Null => write!(out, "\r\n"),
            _ => write!(out, "Content-Type: application/json\r\n\r\n{self}"),
        }
    }
}

impl Body for Artifact {
    fn send(&self, out: &mut dyn Write) -> io::Result<()> {
        // The store validates the MIME header on both write and read. Keep
        // guest-controlled HTML and similar content off the API origin.
        write!(
            out,
            "Content-Type: {}\r\nContent-Disposition: attachment\r\nX-Content-Type-Options: nosniff\r\n\r\n",
            self.meta.mime_type
        )?;
        out.write_all(&self.bytes)
    }
}

trait Endpoint {
    fn method(&self) -> &'static str {
        "POST"
    }
    fn validate(&self, body: &[u8]) -> Result<(), Response> {
        self.check_headers()?;
        let content_type = env::var("CONTENT_TYPE").unwrap_or_default();
        let mime = content_type.split(';').next().unwrap_or_default().trim();
        if !mime.eq_ignore_ascii_case("application/json") {
            return Err(respond(
                "415 Unsupported Media Type",
                json!({"error":"Expected application/json"}),
            ));
        }
        if body.len() as u64 > MAX_REQUEST {
            return Err(respond(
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

struct Lookup<F>(F);

fn endpoint(path: &str) -> Option<Box<dyn Endpoint + '_>> {
    match path {
        "/mcp" => Some(Box::new(Mcp)),
        "/api/exec" => Some(Box::new(Rest)),
        "/api/executions" => Some(Box::new(Lookup(executions))),
        "/api/artifacts" => Some(Box::new(Lookup(artifacts))),
        _ => match path.strip_prefix("/api/")?.split_once('/')? {
            ("artifacts", key) => Some(Box::new(Lookup(move |service: &Executions| {
                artifact(service, key)
            }))),
            ("executions", tail) => match tail.split_once('/') {
                None => Some(Box::new(Lookup(move |service: &Executions| {
                    status(service, tail)
                }))),
                Some((id, "output")) => Some(Box::new(Lookup(move |service: &Executions| {
                    output(service, id)
                }))),
                _ => None,
            },
            _ => None,
        },
    }
}

fn route(body: &[u8], path: &str, endpoint: Option<&dyn Endpoint>) -> Response {
    let method = env::var("REQUEST_METHOD").unwrap_or_default();
    if method == "GET" && matches!(path, "" | "/" | "/health") {
        return respond("200 OK", json!({"status":"ok","endpoint":"/mcp"}));
    }
    let Some(endpoint) = endpoint else {
        return respond("404 Not Found", json!({"error":"Not found"}));
    };
    if method != endpoint.method() {
        return respond("405 Method Not Allowed", Value::Null);
    }
    if env::var_os("HTTP_ORIGIN").is_some() {
        return respond("403 Forbidden", json!({"error":"Origin not allowed"}));
    }
    let (claims, owner) = match auth::authenticate() {
        Ok(identity) => identity,
        Err((status, value)) => return respond(status, value),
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
        Error::NotFound | Error::ArtifactMissing => "404 Not Found",
        Error::InvalidId | Error::InvalidRange | Error::InvalidKey => "400 Bad Request",
        Error::Policy
        | Error::Storage
        | Error::Commit
        | Error::ArtifactStorage
        | Error::ArtifactFull => "503 Service Unavailable",
    };
    respond(status, json!({"error": error.message()}))
}

impl<F: Fn(&Executions) -> Response> Endpoint for Lookup<F> {
    fn method(&self) -> &'static str {
        "GET"
    }

    fn validate(&self, body: &[u8]) -> Result<(), Response> {
        body.is_empty().then_some(()).ok_or(respond(
            "400 Bad Request",
            self.invalid_request("Expected an empty request body"),
        ))
    }

    fn execute(&self, _: &[u8], service: &Executions) -> Response {
        (self.0)(service)
    }
}

fn executions(service: &Executions) -> Response {
    match service.execution_summaries() {
        Ok(entries) => respond("200 OK", json!({"executions":entries})),
        Err(error) => execution_error(error),
    }
}

fn artifacts(service: &Executions) -> Response {
    match service.artifact_catalog() {
        Ok(entries) => respond("200 OK", json!({"artifacts":entries})),
        Err(error) => execution_error(error),
    }
}

fn artifact(service: &Executions, key: &str) -> Response {
    let Ok(key) = percent_encoding::percent_decode_str(key).decode_utf8() else {
        return execution_error(Error::InvalidKey);
    };
    match service.stored_artifact(&key) {
        Ok(file) => respond("200 OK", file),
        Err(error) => execution_error(error),
    }
}

fn status(service: &Executions, id: &str) -> Response {
    match service.execution_info(id) {
        Ok(info) => respond("200 OK", json!(info)),
        Err(error) => execution_error(error),
    }
}

fn output(service: &Executions, id: &str) -> Response {
    let raw = env::var("QUERY_STRING").unwrap_or_default();
    let Ok(query) = serde_urlencoded::from_str(&raw) else {
        return respond("400 Bad Request", json!({"error":"Invalid output query"}));
    };
    match service.execution_output(id, query) {
        Ok(page) => respond("200 OK", json!(page)),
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
            return Err(respond(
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
                respond("400 Bad Request", value)
            }
            Some(value) => respond("200 OK", value),
            None => respond("202 Accepted", Value::Null),
        }
    }
}

// WCGI responses are synchronous. Both transports use the same typed request,
// verified claims, execution limits and guest bindings.
impl Endpoint for Rest {
    fn execute(&self, body: &[u8], service: &Executions) -> Response {
        let Ok(args) = serde_json::from_slice::<engine::RunJs>(body) else {
            return respond(
                "400 Bad Request",
                self.invalid_request("Invalid run_js arguments"),
            );
        };
        match service.run(args) {
            Ok(run) => respond("200 OK", json!(run)),
            Err(error) => execution_error(error),
        }
    }
}
