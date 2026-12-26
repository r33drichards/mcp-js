//! Operator credentials are resolved only after the fetch policy approves a request.
use super::{
    Network, check_header, origin,
    session::{OAuth, secure_or_loopback},
    web_url,
};
use crate::fetch_headers::{Target, inject, should_inject};
use std::collections::HashSet;
use url::{Origin, Url};

#[derive(Clone)]
pub enum FetchCredential {
    Static {
        value: String,
        override_existing: bool,
    },
    /// RFC 6749 client_secret_post. The token endpoint is independent of guest grants.
    OAuth {
        token_url: String,
        client_id: String,
        client_secret: String,
        scope: Option<String>,
    },
}

#[derive(Clone)]
pub struct FetchHeader {
    pub origin: String,
    /// Empty matches all methods. This filter does not grant network access.
    pub methods: Vec<String>,
    pub header: String,
    pub credential: FetchCredential,
}

pub(super) struct Rule {
    url: Url,
    name: String,
    methods: Vec<String>,
    source: Source,
}

enum Source {
    Static(String, bool),
    OAuth(Box<OAuth>),
}

impl Rule {
    pub(super) fn new(rule: &FetchHeader, allowed: &HashSet<Origin>) -> Result<Self, String> {
        let invalid = "Invalid fetch credential configuration";
        let url = origin(&rule.origin).ok_or(invalid)?;
        if !secure_or_loopback(&url) || !allowed.contains(&url.origin()) {
            return Err(invalid.into());
        }
        let source = match &rule.credential {
            FetchCredential::Static {
                value,
                override_existing,
            } => {
                if value.trim().is_empty() {
                    return Err(invalid.into());
                }
                check_header(&rule.header, value)?;
                Source::Static(value.clone(), *override_existing)
            }
            FetchCredential::OAuth {
                token_url,
                client_id,
                client_secret,
                scope,
            } => {
                check_header(&rule.header, "Bearer token")?;
                let endpoint = Url::parse(token_url).map_err(|_| invalid)?;
                if !web_url(&endpoint)
                    || !secure_or_loopback(&endpoint)
                    || endpoint.fragment().is_some()
                    || client_id.is_empty()
                    || client_secret.is_empty()
                {
                    return Err(invalid.into());
                }
                Source::OAuth(Box::new(OAuth::at_endpoint(
                    endpoint,
                    client_id.clone(),
                    client_secret.clone(),
                    scope.clone(),
                )))
            }
        };
        Ok(Self {
            url,
            name: rule.header.to_ascii_lowercase(),
            methods: rule.methods.clone(),
            source,
        })
    }

    pub(super) fn apply(
        &self,
        network: &Network,
        url: &Url,
        method: &str,
        headers: &mut Vec<(String, String)>,
    ) -> Result<(), String> {
        let target = Target {
            scheme: self.url.scheme(),
            host: self.url.host_str().unwrap(),
            port: self.url.port_or_known_default().unwrap(),
            methods: &self.methods,
        };
        if !target.matches(
            url.scheme(),
            url.host_str().unwrap_or_default(),
            url.port_or_known_default(),
            method,
        ) {
            return Ok(());
        }
        match &self.source {
            Source::Static(value, replace) => {
                inject(headers, &self.name, value, *replace);
            }
            Source::OAuth(oauth) => {
                if should_inject(headers, &self.name, false) {
                    let token = oauth
                        .token(network)
                        .map_err(|_| "Fetch OAuth token request failed")?;
                    inject(headers, &self.name, &format!("Bearer {token}"), false);
                }
            }
        }
        Ok(())
    }
}
