//! One HTTP/1.1 exchange on a fresh, deadline-bound host socket. ureq-proto
//! handles framing only. Never follow redirects or consult ambient proxies.
use std::io::{Read, Write};
use std::sync::Arc;
use std::time::Instant;

use rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
use rustls::{ClientConfig, ClientConnection, RootCertStore, Stream};
use ureq_proto::{
    BodyMode,
    client::{Call, RecvResponseResult, SendRequestResult},
    http::{Request, header},
};
use url::{Host, Position, Url};

const MAX_HEAD: usize = 32 * 1024;
const MAX_BODY: usize = 1024 * 1024;
const BODY_LIMIT: &str = "HTTP response exceeds 1 MiB";
type Error = Box<dyn std::error::Error>;

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

pub fn send(
    url: &Url,
    method: &str,
    headers: &[(String, String)],
    body: &[u8],
    deadline: Instant,
    ca_cert: Option<&str>,
) -> Result<Response, String> {
    send_one(url, method, headers, body, deadline, ca_cert).map_err(|e| e.to_string())
}

fn check_deadline(deadline: Instant) -> Result<(), Error> {
    if Instant::now() >= deadline {
        return Err("HTTP request timed out".into());
    }
    Ok(())
}

fn send_one(
    url: &Url,
    method: &str,
    headers: &[(String, String)],
    body: &[u8],
    deadline: Instant,
    ca_cert: Option<&str>,
) -> Result<Response, Error> {
    check_deadline(deadline)?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("Invalid HTTP URL".into());
    }
    let host = match url.host().ok_or("Missing HTTP host")? {
        // Socket addresses and TLS IP identities omit IPv6 brackets. The HTTP
        // Host field is generated separately from the original URI.
        Host::Ipv6(ip) => ip.to_string(),
        other => other.to_string(),
    };
    let port = url.port_or_known_default().ok_or("Missing HTTP port")?;
    let mut request = Request::builder()
        .method(method)
        .uri(&url[..Position::AfterQuery])
        .header(header::CONNECTION, "close")
        .header(header::ACCEPT_ENCODING, "identity");
    if !body.is_empty() || matches!(method, "POST" | "PUT" | "PATCH") {
        request = request.header(header::CONTENT_LENGTH, body.len());
    }
    for (key, value) in headers {
        request = request.header(key.as_str(), value.as_str());
    }
    let request = request.body(())?;
    let mut tls = (url.scheme() == "https")
        .then(|| tls_client(host.as_str(), ca_cert))
        .transpose()?;
    let mut socket = super::socket::connect(&host, port, deadline)?;
    let mut encrypted;
    let io: &mut dyn Connection = match tls.as_mut() {
        Some(client) => {
            encrypted = Stream::new(client, &mut socket);
            &mut encrypted
        }
        None => &mut socket,
    };
    let response = exchange(io, request, body, deadline)?;
    check_deadline(deadline)?;
    Ok(response)
}

fn tls_client(host: &str, ca_cert: Option<&str>) -> Result<ClientConnection, Error> {
    let mut roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    if let Some(extra) = ca_cert {
        const INVALID: &str = "MCP_JS_CA_CERT must contain one valid PEM CA certificate";
        let pem = extra.trim();
        // PemObject accepts bundles and ignores surrounding prose. The
        // deployment setting is deliberately restricted to a single PEM.
        if !pem.starts_with("-----BEGIN CERTIFICATE-----")
            || !pem.ends_with("-----END CERTIFICATE-----")
            || pem.matches("-----BEGIN").count() != 1
            || pem.matches("-----END").count() != 1
        {
            return Err(INVALID.into());
        }
        let cert = CertificateDer::from_pem_slice(pem.as_bytes()).map_err(|_| INVALID)?;
        roots.add(cert).map_err(|_| INVALID)?;
    }
    #[allow(
        deprecated,
        reason = "ring supports WASI but lacks post-quantum key exchange"
    )]
    let provider = rustls::crypto::ring::default_provider();
    let config = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(ClientConnection::new(
        Arc::new(config),
        ServerName::try_from(host)?.to_owned(),
    )?)
}

trait Connection: Read + Write {}
impl<T: Read + Write> Connection for T {}

fn exchange(
    io: &mut dyn Connection,
    request: Request<()>,
    body: &[u8],
    deadline: Instant,
) -> Result<Response, Error> {
    let mut wire = vec![0; MAX_HEAD];
    let mut call = Call::new(request)?.proceed();
    let head_len = call.write(&mut wire)?;
    let mut call = match call.proceed()? {
        Some(SendRequestResult::RecvResponse(c)) if body.is_empty() => c,
        Some(SendRequestResult::SendBody(mut c)) => {
            c.consume_direct_write(body.len())?;
            c.proceed().ok_or("Invalid HTTP request body")?
        }
        Some(SendRequestResult::Await100(_)) => return Err("Unsupported Expect header".into()),
        _ => return Err("Invalid or oversized HTTP request".into()),
    };
    io.write_all(&wire[..head_len])?;
    io.write_all(body)?;
    io.flush()?;

    // Count informational replies against the same limit. Retain any bytes
    // from the body that arrived alongside the final headers.
    let (mut start, mut end) = (0, 0);
    let head = loop {
        check_deadline(deadline)?;
        let (used, response) = call.try_response(&wire[start..end], false)?;
        start += used;
        if let Some(head) = response {
            break head;
        }
        if used > 0 {
            continue;
        }
        if end == wire.len() {
            return Err("HTTP response headers exceed 32 KiB".into());
        }
        let n = io.read(&mut wire[end..])?;
        if n == 0 {
            return Err("Incomplete HTTP response headers".into());
        }
        end += n;
    };
    if head.status().is_informational() {
        return Err("HTTP upgrade unsupported".into());
    }
    // ureq-proto removes chunk framing. Other transfer codings would leave
    // the bytes in a different representation from the intended payload.
    let mut encodings = head.headers().get_all(header::TRANSFER_ENCODING).iter();
    if let Some(encoding) = encodings.next()
        && (!encoding.as_bytes().eq_ignore_ascii_case(b"chunked")
            || encodings.next().is_some()
            || head.headers().contains_key(header::CONTENT_LENGTH))
    {
        return Err("Unsupported HTTP transfer encoding".into());
    }
    let mut response = Response {
        status: head.status().as_u16(),
        headers: head
            .headers()
            .iter()
            .map(|(k, v)| {
                (
                    k.to_string(),
                    String::from_utf8_lossy(v.as_bytes()).into_owned(),
                )
            })
            .collect(),
        body: Vec::new(),
    };

    // HEAD, 204, 304, and other bodyless replies complete at the header
    // boundary, regardless of the advertised representation length.
    let Some(RecvResponseResult::RecvBody(mut reader)) = call.proceed() else {
        return Ok(response);
    };
    let mode = reader.body_mode();
    if matches!(mode, BodyMode::LengthDelimited(n) if n > MAX_BODY as u64) {
        return Err(BODY_LIMIT.into());
    }
    let mut decoded = vec![0; 8192];
    while mode == BodyMode::CloseDelimited || !reader.can_proceed() {
        check_deadline(deadline)?;
        let (used, written) = reader.read(&wire[start..end], &mut decoded)?;
        if response.body.len() + written > MAX_BODY {
            return Err(BODY_LIMIT.into());
        }
        response.body.extend_from_slice(&decoded[..written]);
        if used > 0 {
            start += used;
            continue;
        }
        // Preserve incomplete chunk headers or trailers across socket reads.
        wire.copy_within(start..end, 0);
        end -= start;
        start = 0;
        if end == wire.len() {
            return Err("Oversized HTTP chunk framing".into());
        }
        let n = io.read(&mut wire[end..])?;
        if n == 0 {
            if mode == BodyMode::CloseDelimited {
                break;
            }
            return Err("Incomplete HTTP response body".into());
        }
        end += n;
    }
    Ok(response)
}
