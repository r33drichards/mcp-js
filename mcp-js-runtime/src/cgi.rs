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
    // CGI servers can keep stdin open until the response is complete, so
    // never read past CONTENT_LENGTH. Absent/invalid means no body: on
    // Wasmer Edge proxy mode there is no CGI env at all, and reading stdin
    // to EOF deadlocks the request.
    let length = content_length(env::var("CONTENT_LENGTH").ok().as_deref());
    io::stdin()
        .take(length.min(MAX_REQUEST + 1))
        .read_to_end(&mut body)?;
    let path = request_path(
        env::var("PATH_INFO").ok().as_deref(),
        env::var("REQUEST_URI").ok().as_deref(),
    );
    let endpoint = endpoint(&path);
    let Response(status, result) = route(&body, &path, endpoint.as_deref());
    let mut out = io::stdout().lock();
    write!(out, "Status: {status}\r\nCache-Control: no-store\r\n")?;
    match (status, endpoint.as_deref()) {
        ("401 Unauthorized", _) => write!(out, "WWW-Authenticate: Bearer\r\n")?,
        ("405 Method Not Allowed", Some(route)) => write!(out, "Allow: {}\r\n", route.method())?,
        _ => {}
    }
    result.send(&mut out)?;
    out.flush()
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

/// Absent or invalid CONTENT_LENGTH means an empty body (see serve()).
fn content_length(value: Option<&str>) -> u64 {
    value.and_then(|n| n.parse().ok()).unwrap_or(0)
}

/// PATH_INFO wins; REQUEST_URI (query stripped) is the fallback for hosts
/// that do not set PATH_INFO.
fn request_path(path_info: Option<&str>, request_uri: Option<&str>) -> String {
    match path_info.filter(|p| !p.is_empty()) {
        Some(p) => p.to_string(),
        None => request_uri
            .unwrap_or_default()
            .split('?')
            .next()
            .unwrap_or_default()
            .to_string(),
    }
}

/// Proxy HTTP server mode for hosts that run the package as a long-lived
/// server instead of WCGI (Wasmer Edge proxy mode sets no CGI env and does
/// not close stdin, so the CGI entrypoint cannot serve there). Binds PORT
/// via WASIX sockets and reuses the same route() as CGI, one request per
/// connection, Connection: close.
#[cfg(all(target_os = "wasi", feature = "network"))]
pub fn serve_http() -> io::Result<()> {
    use std::os::fd::FromRawFd;
    let port: u16 = env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8080);
    let fd = unsafe {
        wasix::sock_open(
            wasix::ADDRESS_FAMILY_INET4,
            wasix::SOCK_TYPE_SOCKET_STREAM,
            wasix::SOCK_PROTO_TCP,
        )
    }
    .map_err(|e| io::Error::from_raw_os_error(i32::from(e.raw())))?;
    let addr = wasix::AddrPort {
        tag: wasix::ADDRESS_FAMILY_INET4.raw(),
        u: wasix::AddrPortU {
            inet4: wasix::AddrIp4Port {
                port,
                addr: wasix::AddrIp4 {
                    n0: 0,
                    n1: 0,
                    h0: 0,
                    h1: 0,
                },
            },
        },
    };
    unsafe { wasix::sock_bind(fd, &addr) }
        .map_err(|e| io::Error::from_raw_os_error(i32::from(e.raw())))?;
    unsafe { wasix::sock_listen(fd, 128) }
        .map_err(|e| io::Error::from_raw_os_error(i32::from(e.raw())))?;
    eprintln!("mcp-js http listening on {port}");
    loop {
        let (conn, _) = unsafe { wasix::sock_accept_v2(fd, 0) }
            .map_err(|e| io::Error::from_raw_os_error(i32::from(e.raw())))?;
        let mut file = unsafe { std::fs::File::from_raw_fd(conn as _) };
        if let Err(e) = handle_http(&mut file) {
            eprintln!("http error: {e}");
        }
    }
}

#[cfg(not(all(target_os = "wasi", feature = "network")))]
pub fn serve_http() -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "--http requires the network (WASIX) build",
    ))
}

struct HttpRequest {
    method: String,
    uri: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

/// Parse one HTTP/1.1 request: request line, headers, Content-Length body
/// (capped at MAX_REQUEST + 1 so route() can reject oversize). Returns
/// None on a clean EOF before any request line.
fn parse_http_request(reader: &mut impl io::BufRead) -> io::Result<Option<HttpRequest>> {
    let mut request_line = String::new();
    if reader.read_line(&mut request_line)? == 0 {
        return Ok(None);
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let uri = parts.next().unwrap_or_default().to_string();
    let mut headers = Vec::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            let name = name.trim().to_ascii_uppercase().replace('-', "_");
            let value = value.trim().to_string();
            if name == "CONTENT_LENGTH" {
                content_length = value.parse().unwrap_or(0);
            }
            headers.push((name, value));
        }
    }
    let mut body = vec![0u8; content_length.min((MAX_REQUEST + 1) as usize)];
    reader.read_exact(&mut body)?;
    Ok(Some(HttpRequest {
        method,
        uri,
        headers,
        body,
    }))
}

#[cfg(all(target_os = "wasi", feature = "network"))]
fn handle_http(stream: &mut std::fs::File) -> io::Result<()> {
    let mut reader = io::BufReader::new(&*stream);
    let Some(request) = parse_http_request(&mut reader)? else {
        return Ok(());
    };
    // route()/auth read CGI-style env; reset per request so headers from a
    // previous connection cannot leak into this one.
    for (key, _) in env::vars().collect::<Vec<_>>() {
        if key.starts_with("HTTP_")
            || [
                "REQUEST_METHOD",
                "REQUEST_URI",
                "PATH_INFO",
                "QUERY_STRING",
                "CONTENT_TYPE",
                "CONTENT_LENGTH",
            ]
            .contains(&key.as_str())
        {
            unsafe { env::remove_var(&key) };
        }
    }
    for (name, value) in &request.headers {
        match name.as_str() {
            "CONTENT_LENGTH" => {}
            "CONTENT_TYPE" => unsafe { env::set_var("CONTENT_TYPE", value) },
            _ => unsafe { env::set_var(format!("HTTP_{name}"), value) },
        }
    }
    let (path, query) = match request.uri.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (request.uri.clone(), String::new()),
    };
    unsafe {
        env::set_var("REQUEST_METHOD", &request.method);
        env::set_var("REQUEST_URI", &request.uri);
        env::set_var("PATH_INFO", &path);
        env::set_var("QUERY_STRING", &query);
    }
    let endpoint = endpoint(&path);
    let Response(status, result) = route(&request.body, &path, endpoint.as_deref());
    let mut buf: Vec<u8> = Vec::new();
    result.send(&mut buf)?;
    let split = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| (i, 4))
        .or_else(|| buf.windows(2).position(|w| w == b"\n\n").map(|i| (i, 2)));
    let (headers, payload) = match split {
        Some((i, n)) => (&buf[..i], &buf[i + n..]),
        None => (&buf[..], &[][..]),
    };
    write!(stream, "HTTP/1.1 {status}\r\n")?;
    if !headers.is_empty() {
        stream.write_all(headers)?;
        write!(stream, "\r\n")?;
    }
    if status.starts_with("401") {
        write!(stream, "WWW-Authenticate: Bearer\r\n")?;
    }
    write!(
        stream,
        "Cache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    )?;
    stream.write_all(payload)?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_length_absent_or_invalid_is_zero() {
        assert_eq!(content_length(None), 0);
        assert_eq!(content_length(Some("")), 0);
        assert_eq!(content_length(Some("chunked")), 0);
        assert_eq!(content_length(Some("42")), 42);
    }

    #[test]
    fn request_path_prefers_path_info_then_request_uri() {
        assert_eq!(request_path(Some("/mcp"), Some("/other?x=1")), "/mcp");
        assert_eq!(request_path(Some(""), Some("/mcp?x=1")), "/mcp");
        assert_eq!(request_path(None, Some("/api/exec")), "/api/exec");
        assert_eq!(request_path(None, None), "");
    }

    #[test]
    fn parse_http_request_reads_headers_and_body() {
        let raw = b"POST /mcp?x=1 HTTP/1.1\r\nHost: example\r\nAuthorization: Bearer t\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}";
        let mut reader = io::BufReader::new(&raw[..]);
        let request = parse_http_request(&mut reader).unwrap().unwrap();
        assert_eq!(request.method, "POST");
        assert_eq!(request.uri, "/mcp?x=1");
        assert_eq!(request.body, b"{}");
        assert!(
            request
                .headers
                .contains(&("AUTHORIZATION".into(), "Bearer t".into()))
        );
    }

    #[test]
    fn parse_http_request_eof_and_no_body() {
        let mut empty = io::BufReader::new(&b""[..]);
        assert!(parse_http_request(&mut empty).unwrap().is_none());
        let raw = b"GET /health HTTP/1.1\r\nHost: example\r\n\r\n";
        let mut reader = io::BufReader::new(&raw[..]);
        let request = parse_http_request(&mut reader).unwrap().unwrap();
        assert_eq!(request.method, "GET");
        assert!(request.body.is_empty());
    }
}
