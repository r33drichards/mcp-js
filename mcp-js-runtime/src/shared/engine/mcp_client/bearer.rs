//! The embedded hosts and the server accept the same bearer destinations.
use url::{Host, Url};

pub(crate) fn valid_token(token: &str) -> bool {
    !token.is_empty() && token.len() <= 8192 && token.bytes().all(|b| b.is_ascii_graphic())
}

pub(crate) fn valid_endpoint(endpoint: &Url) -> bool {
    let loopback = match endpoint.host() {
        Some(Host::Domain("localhost")) => true,
        Some(Host::Ipv4(address)) => address.is_loopback(),
        Some(Host::Ipv6(address)) => address.is_loopback(),
        _ => false,
    };
    (endpoint.scheme() == "https" || endpoint.scheme() == "http" && loopback)
        && endpoint.username().is_empty()
        && endpoint.password().is_none()
        && endpoint.fragment().is_none()
}
