//! Pin the approved DNS result separately on every HTTPS attempt. A literal
//! address can be used for a private endpoint only by naming its exact URL in
//! the operator's allowlist. No URL or signing header is emitted in errors.
use super::*;
use crate::engine::fetch::is_public_unicast;
use reqwest::{Client, redirect::Policy};
use std::net::{IpAddr, SocketAddr};

pub(super) struct Failure {
    pub reason: &'static str,
    pub retry: bool,
    pub denied: bool,
}

fn failure(reason: &'static str, retry: bool) -> Failure {
    Failure {
        reason,
        retry,
        denied: false,
    }
}

fn denied_delivery() -> Failure {
    Failure {
        denied: true,
        ..failure("connection_refused", false)
    }
}

pub(super) fn url(raw: &str) -> Result<url::Url, ErrorData> {
    let uri = url::Url::parse(raw).map_err(|_| invalid())?;
    if raw.len() > 2048
        || !raw.starts_with("https://")
        || uri.scheme() != "https"
        || uri.host().is_none()
        || !uri.username().is_empty()
        || uri.password().is_some()
        || uri.fragment().is_some()
        || raw.bytes().any(|b| b.is_ascii_control() || b == b'\\')
    {
        return Err(invalid());
    }
    Ok(uri)
}

pub(super) fn authorize(
    manager: &McpClientManager,
    alias: &str,
    operation: &'static str,
    destination: &str,
) -> Result<(), ErrorData> {
    manager
        .service_io()
        .check(
            operation,
            json!({"server":alias, "destination":destination}),
        )
        .map_err(|_| forbidden())
}

async fn client(
    manager: &McpClientManager,
    gateway: &Gateway,
    raw: &str,
) -> Result<Client, Failure> {
    let reject = || failure("connection_refused", false);
    if !gateway.config.destinations.iter().any(|v| v == raw) {
        return Err(reject());
    }
    let url = url(raw).map_err(|_| reject())?;
    let host = url.host_str().ok_or_else(reject)?;
    let port = url.port_or_known_default().ok_or_else(reject)?;
    authorize(manager, &gateway.alias, "mcp.webhookResolve", raw).map_err(|_| denied_delivery())?;
    let addresses: Vec<SocketAddr> = match url.host().ok_or_else(reject)? {
        url::Host::Ipv4(ip) => vec![(IpAddr::V4(ip), port).into()],
        url::Host::Ipv6(ip) => vec![(IpAddr::V6(ip), port).into()],
        url::Host::Domain(domain) => {
            let resolved: Vec<_> = tokio::net::lookup_host((domain, port))
                .await
                .map_err(|_| failure("connection_refused", true))?
                .collect();
            if resolved.is_empty() || !resolved.iter().all(|addr| is_public_unicast(addr.ip())) {
                return Err(reject());
            }
            resolved
        }
    };
    let mut builder = Client::builder()
        .https_only(true)
        .redirect(Policy::none())
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .resolve_to_addrs(host, &addresses);
    if let Some(pem) = &gateway.config.ca_pem {
        let cert = reqwest::Certificate::from_pem(pem.as_bytes())
            .map_err(|_| failure("tls_error", false))?;
        builder = builder.add_root_certificate(cert);
    }
    builder.build().map_err(|_| failure("tls_error", false))
}

pub(super) async fn post(
    manager: &McpClientManager,
    gateway: &Gateway,
    sub: &Record,
    msg: &Message,
    challenge: Option<&str>,
) -> Result<(), Failure> {
    let attempt = async {
        let client = client(manager, gateway, &sub.url).await?;
        authorize(manager, &gateway.alias, "mcp.webhookDeliver", &sub.url)
            .map_err(|_| denied_delivery())?;
        let bytes =
            serde_json::to_vec(&msg.body).map_err(|_| failure("challenge_failed", false))?;
        let old = sub
            .previous
            .as_ref()
            .filter(|(_, until)| *until > now())
            .map(|(key, _)| key.as_str());
        let headers = wire::sign(&sub.id, &msg.id, &bytes, &sub.secret, old, now() / 1000)
            .map_err(|_| failure("challenge_failed", false))?;
        let mut response = client
            .post(&sub.url)
            .headers(headers)
            .body(bytes)
            .send()
            .await
            .map_err(|err| {
                if err.is_timeout() {
                    failure("timeout", true)
                } else if err.is_connect() {
                    use std::error::Error;
                    let mut source = err.source();
                    while let Some(error) = source {
                        if error.is::<tokio_rustls::rustls::Error>()
                            || error
                                .to_string()
                                .to_ascii_lowercase()
                                .contains("certificate")
                        {
                            return failure("tls_error", false);
                        }
                        source = error.source();
                    }
                    failure("connection_refused", true)
                } else {
                    failure("connection_refused", true)
                }
            })?;
        let code = response.status();
        if !code.is_success() {
            return Err(if code.is_server_error() {
                failure("http_5xx", true)
            } else {
                failure("http_4xx", matches!(code.as_u16(), 408 | 425 | 429))
            });
        }
        if let Some(challenge) = challenge {
            let mut bytes = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|_| failure("challenge_failed", false))?
            {
                if bytes.len() + chunk.len() > 4096 {
                    return Err(failure("challenge_failed", false));
                }
                bytes.extend_from_slice(&chunk);
            }
            if !wire::verify_echo(challenge, &bytes) {
                return Err(failure("challenge_failed", false));
            }
        }
        Ok(())
    };
    tokio::time::timeout(Duration::from_secs(6), attempt)
        .await
        .map_err(|_| failure("timeout", true))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_accepts_only_plain_https_destinations() {
        for raw in [
            "https://consumer.example/",
            "https://consumer.example:8443/hook?source=proxy",
            "https://127.0.0.1/hook",
            "https://[::1]/hook",
        ] {
            let parsed = url(raw).unwrap_or_else(|_| panic!("{raw} should be accepted"));
            assert_eq!(parsed.scheme(), "https");
            assert!(parsed.host().is_some());
        }
        assert_eq!(
            url("https://consumer.example:8443/hook").unwrap().port(),
            Some(8443)
        );
    }

    #[test]
    fn url_rejects_credentials_fragments_and_smuggled_separators() {
        for raw in [
            "",
            "not a url",
            "http://consumer.example/",
            "HTTPS://consumer.example/",
            "https://user@consumer.example/",
            "https://user:pass@consumer.example/",
            "https://consumer.example/#fragment",
            "https://consumer.example\\@evil.example/",
            "https://consumer.example/\u{1}",
            "ftp://consumer.example/",
        ] {
            assert!(url(raw).is_err(), "{raw:?} should be rejected");
        }
        let too_long = format!("https://consumer.example/{}", "a".repeat(2048));
        assert!(too_long.len() > 2048);
        assert!(url(&too_long).is_err());
    }

    #[test]
    fn failure_classification_marks_only_denials_as_forbidden() {
        let retryable = failure("timeout", true);
        assert_eq!(retryable.reason, "timeout");
        assert!(retryable.retry);
        assert!(!retryable.denied);

        let fatal = failure("tls_error", false);
        assert_eq!(fatal.reason, "tls_error");
        assert!(!fatal.retry);
        assert!(!fatal.denied);

        let denied = denied_delivery();
        assert!(denied.denied);
        assert_eq!(denied.reason, "connection_refused");
        assert!(!denied.retry);
    }
}
