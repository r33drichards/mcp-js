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
                #[cfg(feature = "network")]
                Some((id, "cancel")) => Some(Box::new(Cancel(id))),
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
        #[cfg(feature = "network")]
        Error::InvalidHeap | Error::JobUnavailable => "400 Bad Request",
        #[cfg(feature = "network")]
        Error::HeapMissing => "404 Not Found",
        #[cfg(feature = "network")]
        Error::NotActive => "409 Conflict",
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

#[cfg(feature = "network")]
struct Cancel<'a>(&'a str);

#[cfg(feature = "network")]
impl Endpoint for Cancel<'_> {
    fn validate(&self, body: &[u8]) -> Result<(), Response> {
        if body.is_empty() || serde_json::from_slice::<Value>(body).ok() == Some(json!({})) {
            return Ok(());
        }
        Err(respond(
            "400 Bad Request",
            self.invalid_request("Expected an empty request"),
        ))
    }

    fn execute(&self, _: &[u8], service: &Executions) -> Response {
        if !service.has_queue() {
            return respond("404 Not Found", json!({"error":"Not found"}));
        }
        match service.cancel(self.0) {
            Ok(value) => respond("200 OK", value),
            Err(error) => execution_error(error),
        }
    }
}

// Both transports use the same typed request, verified claims, execution
// limits and guest bindings. Only a durable enqueue returns 202.
impl Endpoint for Rest {
    fn execute(&self, body: &[u8], service: &Executions) -> Response {
        let Ok(args) = serde_json::from_slice::<engine::RunJs>(body) else {
            return respond(
                "400 Bad Request",
                self.invalid_request("Invalid run_js arguments"),
            );
        };
        match service.run(args) {
            #[cfg(feature = "network")]
            Ok(run) if matches!(run.summary, crate::executions::Summary::Queued { .. }) => {
                respond("202 Accepted", json!(run))
            }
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
        // Bound per-connection I/O: the accept loop is synchronous, so a
        // stalled sender/reader must not block later requests (incl.
        // /health) indefinitely.
        let timeout = wasix::OptionTimestamp {
            tag: 1,
            u: wasix::OptionTimestampU {
                some: HTTP_IO_TIMEOUT.as_nanos() as wasix::Timestamp,
            },
        };
        for opt in [
            wasix::SOCK_OPTION_RECV_TIMEOUT,
            wasix::SOCK_OPTION_SEND_TIMEOUT,
        ] {
            if let Err(e) = unsafe { wasix::sock_set_opt_time(conn, opt, &timeout) } {
                eprintln!("http timeout option failed: {}", e.raw());
            }
        }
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

#[cfg(any(test, all(target_os = "wasi", feature = "network")))]
struct HttpRequest {
    method: String,
    uri: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

/// Per-connection socket receive/send deadline in proxy mode.
#[cfg(all(target_os = "wasi", feature = "network"))]
const HTTP_IO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
#[cfg(any(test, all(target_os = "wasi", feature = "network")))]
const MAX_HEADER_LINE: usize = 8 * 1024;
#[cfg(any(test, all(target_os = "wasi", feature = "network")))]
const MAX_HEADERS: usize = 100;

/// A request that must be rejected with this HTTP status instead of routed.
#[derive(Debug)]
#[cfg(any(test, all(target_os = "wasi", feature = "network")))]
struct HttpReject(&'static str);

#[cfg(any(test, all(target_os = "wasi", feature = "network")))]
fn reject(status: &'static str) -> HttpReject {
    HttpReject(status)
}

/// RFC 7230 token: valid header-name / method characters. Also excludes
/// `=` and NUL, which `env::set_var` panics on.
#[cfg(any(test, all(target_os = "wasi", feature = "network")))]
fn is_token(value: &str) -> bool {
    !value.is_empty()
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

/// Header values / request-line fields copied into the environment must not
/// contain NUL or other controls (CR/LF included); HTAB is allowed.
#[cfg(any(test, all(target_os = "wasi", feature = "network")))]
fn is_env_safe(value: &str) -> bool {
    value
        .bytes()
        .all(|b| b == b'\t' || (0x20..0x7f).contains(&b) || b >= 0x80)
}

#[cfg(any(test, all(target_os = "wasi", feature = "network")))]
fn read_line_capped(reader: &mut impl io::BufRead, line: &mut String) -> Result<usize, HttpReject> {
    line.clear();
    let mut bytes = Vec::new();
    loop {
        let buf = reader.fill_buf().map_err(|_| reject("400 Bad Request"))?;
        if buf.is_empty() {
            break;
        }
        let end = buf
            .iter()
            .position(|&b| b == b'\n')
            .map_or(buf.len(), |i| i + 1);
        let room = (MAX_HEADER_LINE + 1).saturating_sub(bytes.len());
        bytes.extend_from_slice(&buf[..end.min(room)]);
        reader.consume(end);
        if bytes.len() > MAX_HEADER_LINE {
            return Err(reject("431 Request Header Fields Too Large"));
        }
        if bytes.last() == Some(&b'\n') {
            break;
        }
    }
    let n = bytes.len();
    *line = String::from_utf8(bytes).map_err(|_| reject("400 Bad Request"))?;
    Ok(n)
}

/// Parse one HTTP/1.1 request: request line, headers, and a Content-Length
/// or chunked body (capped at MAX_REQUEST + 1 so route() can reject
/// oversize). Returns None on a clean EOF before any request line.
/// Malformed input is rejected before anything reaches the environment.
#[cfg(any(test, all(target_os = "wasi", feature = "network")))]
fn parse_http_request(reader: &mut impl io::BufRead) -> Result<Option<HttpRequest>, HttpReject> {
    let mut request_line = String::new();
    if read_line_capped(reader, &mut request_line)? == 0 {
        return Ok(None);
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let uri = parts.next().unwrap_or_default().to_string();
    let version = parts.next().unwrap_or_default();
    if !is_token(&method)
        || uri.is_empty()
        || !is_env_safe(&uri)
        || !version.starts_with("HTTP/")
        || parts.next().is_some()
    {
        return Err(reject("400 Bad Request"));
    }
    let mut headers = Vec::new();
    let mut content_length: Option<usize> = None;
    let mut chunked = false;
    loop {
        let mut line = String::new();
        if read_line_capped(reader, &mut line)? == 0 {
            break;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if headers.len() >= MAX_HEADERS {
            return Err(reject("431 Request Header Fields Too Large"));
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(reject("400 Bad Request"));
        };
        let name = name.trim();
        let value = value.trim();
        if !is_token(name) || !is_env_safe(value) {
            return Err(reject("400 Bad Request"));
        }
        let name = name.to_ascii_uppercase().replace('-', "_");
        match name.as_str() {
            "CONTENT_LENGTH" => {
                content_length = Some(value.parse().map_err(|_| reject("400 Bad Request"))?);
            }
            "TRANSFER_ENCODING" => {
                let codings: Vec<String> = value
                    .split(',')
                    .map(|c| c.trim().to_ascii_lowercase())
                    .collect();
                if codings.last().map(String::as_str) == Some("chunked")
                    && codings[..codings.len() - 1].iter().all(|c| c == "identity")
                {
                    chunked = true;
                } else {
                    return Err(reject("501 Not Implemented"));
                }
            }
            _ => {}
        }
        headers.push((name, value.to_string()));
    }
    let cap = (MAX_REQUEST + 1) as usize;
    let body = if chunked {
        if content_length.is_some() {
            // Both framings present: ambiguous, reject (smuggling guard).
            return Err(reject("400 Bad Request"));
        }
        read_chunked(reader, cap)?
    } else {
        let mut body = vec![0u8; content_length.unwrap_or(0).min(cap)];
        reader
            .read_exact(&mut body)
            .map_err(|_| reject("400 Bad Request"))?;
        body
    };
    Ok(Some(HttpRequest {
        method,
        uri,
        headers,
        body,
    }))
}

#[cfg(any(test, all(target_os = "wasi", feature = "network")))]
fn read_chunked(reader: &mut impl io::BufRead, cap: usize) -> Result<Vec<u8>, HttpReject> {
    let mut body = Vec::new();
    loop {
        let mut line = String::new();
        if read_line_capped(reader, &mut line)? == 0 {
            return Err(reject("400 Bad Request"));
        }
        let size = line.trim().split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size, 16).map_err(|_| reject("400 Bad Request"))?;
        if size == 0 {
            // Trailer headers until the blank line.
            loop {
                let mut trailer = String::new();
                if read_line_capped(reader, &mut trailer)? == 0 || trailer.trim().is_empty() {
                    break;
                }
            }
            return Ok(body);
        }
        let take = size.min(cap.saturating_sub(body.len()));
        let mut chunk = vec![0u8; take];
        reader
            .read_exact(&mut chunk)
            .map_err(|_| reject("400 Bad Request"))?;
        body.extend_from_slice(&chunk);
        if take < size {
            // Oversize: route() rejects on length; stop reading here.
            return Ok(body);
        }
        let mut crlf = [0u8; 2];
        reader
            .read_exact(&mut crlf)
            .map_err(|_| reject("400 Bad Request"))?;
        if &crlf != b"\r\n" {
            return Err(reject("400 Bad Request"));
        }
    }
}

/// Split a CGI-style response buffer into headers and payload. A headerless
/// body (Value::Null sends only the blank-line delimiter) has neither.
#[cfg(any(test, all(target_os = "wasi", feature = "network")))]
fn split_cgi_response(buf: &[u8]) -> (&[u8], &[u8]) {
    if buf == b"\r\n" || buf == b"\n" {
        return (&[], &[]);
    }
    let split = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| (i, 4))
        .or_else(|| buf.windows(2).position(|w| w == b"\n\n").map(|i| (i, 2)));
    match split {
        Some((i, n)) => (&buf[..i], &buf[i + n..]),
        None => (buf, &[]),
    }
}

#[cfg(all(target_os = "wasi", feature = "network"))]
fn handle_http(stream: &mut std::fs::File) -> io::Result<()> {
    let mut reader = io::BufReader::new(&*stream);
    let request = match parse_http_request(&mut reader) {
        Ok(Some(request)) => request,
        Ok(None) => return Ok(()),
        Err(HttpReject(status)) => {
            write!(
                stream,
                "HTTP/1.1 {status}\r\nCache-Control: no-store\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )?;
            return stream.flush();
        }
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
    let (headers, payload) = split_cgi_response(&buf);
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
    fn parse_http_request_rejects_env_unsafe_fields() {
        for raw in [
            &b"POST /mcp HTTP/1.1\r\nBad=Name: x\r\nContent-Length: 0\r\n\r\n"[..],
            b"POST /mcp HTTP/1.1\r\nX-Test: a\x00b\r\nContent-Length: 0\r\n\r\n",
            b"POST /mcp HTTP/1.1\r\nNoColonHere\r\n\r\n",
            b"PO ST /mcp HTTP/1.1\r\n\r\n",
        ] {
            let mut reader = io::BufReader::new(raw);
            assert!(
                matches!(
                    parse_http_request(&mut reader),
                    Err(HttpReject("400 Bad Request"))
                ),
                "{raw:?}"
            );
        }
    }

    #[test]
    fn parse_http_request_decodes_chunked_body() {
        let raw = b"POST /mcp HTTP/1.1\r\nHost: example\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n3;ext=1\r\nabc\r\n0\r\nX-Trailer: t\r\n\r\n";
        let mut reader = io::BufReader::new(&raw[..]);
        let request = parse_http_request(&mut reader).unwrap().unwrap();
        assert_eq!(request.body, b"{}abc");
    }

    #[test]
    fn parse_http_request_rejects_unsupported_or_ambiguous_framing() {
        for raw in [
            &b"POST /mcp HTTP/1.1\r\nTransfer-Encoding: gzip\r\n\r\n"[..],
            b"POST /mcp HTTP/1.1\r\nTransfer-Encoding: chunked\r\nContent-Length: 2\r\n\r\n2\r\n{}\r\n0\r\n\r\n",
            b"POST /mcp HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n",
        ] {
            let mut reader = io::BufReader::new(raw);
            assert!(parse_http_request(&mut reader).is_err(), "{raw:?}");
        }
    }

    #[test]
    fn split_cgi_response_headerless_and_normal() {
        assert_eq!(split_cgi_response(b"\r\n"), (&[][..], &[][..]));
        assert_eq!(split_cgi_response(b"\n"), (&[][..], &[][..]));
        let (headers, payload) = split_cgi_response(b"Content-Type: application/json\r\n\r\n{}");
        assert_eq!(headers, b"Content-Type: application/json");
        assert_eq!(payload, b"{}");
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
