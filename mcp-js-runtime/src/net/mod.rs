//! Opt-in networking and tool adapters. Capabilities are scoped to one invocation.
//! Only the Rust adapter can open sockets. The guest sees only the configured APIs.
mod credentials;
pub use credentials::{FetchCredential, FetchHeader};
mod guest;
mod http_client;
mod managed;
mod session;
#[cfg_attr(not(target_os = "wasi"), path = "native_socket.rs")]
mod socket;

pub use managed::ExecutionTools;

use std::collections::HashSet;
use std::rc::Rc;
use std::time::Instant;

use base64::{Engine, engine::general_purpose::STANDARD};
use rquickjs::loader::{ImportAttributes, Loader};
use rquickjs::module::Declared;
use rquickjs::{Ctx, Error, Exception, Function, Module, TypedArray};
use serde_json::{Value, json};
use ureq_proto::http::{HeaderName, HeaderValue, StatusCode};
use url::{Origin, Url};

use crate::engine::typescript::strip_typescript_types;
use crate::host::Profile;
use crate::mcp::ToolProvider;
use crate::policy::Policy;

const MAX_URL: usize = 8192;
const MAX_UPLOAD: usize = 256 * 1024;

pub type Host = Network;

#[derive(Clone)]
pub struct Network(Rc<Settings>);

struct Settings {
    fetch: HashSet<Origin>,
    rules: Vec<credentials::Rule>,
    imports: HashSet<Origin>,
    policy: Policy,
    deadline: Instant,
}

fn web_url(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
        && url.as_str().len() <= MAX_URL
}

fn origins(var: &str, value: Option<&str>) -> Result<HashSet<Origin>, String> {
    let invalid = || format!("{var} requires comma-separated HTTP(S) origins");
    let Some(value) = value else {
        return Ok(HashSet::new());
    };
    value
        .split(',')
        .map(|item| origin(item.trim()).map(|u| u.origin()).ok_or_else(invalid))
        .collect()
}

fn origin(item: &str) -> Option<Url> {
    let url = Url::parse(item).ok()?;
    (web_url(&url)
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none()
        && !item.contains('*'))
    .then_some(url)
}

fn check_headers(json: &str) -> Result<Vec<(String, String)>, String> {
    if json.len() > 16 * 1024 {
        return Err("Request headers exceed 16 KiB".into());
    }
    let headers: Vec<(String, String)> =
        serde_json::from_str(json).map_err(|_| "Invalid request headers")?;
    for (name, value) in &headers {
        check_header(name, value)?;
    }
    Ok(headers)
}

fn check_header(name: &str, value: &str) -> Result<(), String> {
    let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| "Invalid header name")?;
    HeaderValue::from_str(value).map_err(|_| "Invalid header value")?;
    if matches!(
        name.as_str(),
        "host"
            | "connection"
            | "keep-alive"
            | "content-length"
            | "upgrade"
            | "transfer-encoding"
            | "trailer"
            | "te"
            | "expect"
            | "accept-encoding"
    ) || name.as_str().starts_with("proxy-")
    {
        return Err("Reserved HTTP request header".into());
    }
    Ok(())
}

fn input(url: &Url, method: &str) -> Value {
    json!({
        "url": url.as_str(), "method": method,
        "url_parsed": {
            "scheme": url.scheme(), "host": url.host_str(), "path": url.path(),
            "port": url.port_or_known_default(), "query": url.query()
        }
    })
}

impl Network {
    fn new(policy: Policy, deadline: Instant) -> Result<Self, String> {
        let config = &policy.settings.config;
        let fetch = origins("MCP_JS_FETCH", config.fetch.as_deref())?;
        let rules = config
            .fetch_headers
            .iter()
            .map(|rule| credentials::Rule::new(rule, &fetch))
            .collect::<Result<_, _>>()?;
        Ok(Self(Rc::new(Settings {
            fetch,
            rules,
            imports: origins("MCP_JS_IMPORTS", policy.settings.config.imports.as_deref())?,
            policy,
            deadline,
        })))
    }

    fn send(
        &self,
        url: &Url,
        method: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<http_client::Response, String> {
        self.send_before(url, method, headers, body, self.0.deadline)
    }

    fn send_before(
        &self,
        url: &Url,
        method: &str,
        headers: &[(String, String)],
        body: &[u8],
        deadline: Instant,
    ) -> Result<http_client::Response, String> {
        let deadline = self.0.deadline.min(deadline);
        if let Some(host) = &self.0.policy.settings.tool_host {
            if Instant::now() >= deadline {
                return Err("HTTP request timed out".into());
            }
            host.before_http_send(deadline)
                .map_err(|_| "HTTP request refused by host")?;
        }
        http_client::send(
            url,
            method,
            headers,
            body,
            deadline,
            self.0.policy.settings.config.ca_cert.as_deref(),
        )
    }

    fn fetch(&self, raw: &str, method: &str, headers: &str, body: &[u8]) -> Result<String, String> {
        let mut url = Url::parse(raw).map_err(|_| "Invalid fetch URL")?;
        url.set_fragment(None);
        if !web_url(&url) || !self.0.fetch.contains(&url.origin()) {
            return Err("Fetch origin denied".into());
        }
        if !matches!(
            method,
            "GET" | "HEAD" | "POST" | "PUT" | "PATCH" | "DELETE" | "OPTIONS"
        ) || (matches!(method, "GET" | "HEAD") && !body.is_empty())
        {
            return Err("Unsupported HTTP method or body".into());
        }
        let mut headers = check_headers(headers)?;
        let mut details = input(&url, method);
        details["data_length"] = body.len().into();
        if !self.0.policy.allow("fetch", &details) {
            return Err("Fetch denied by policy".into());
        }
        for rule in &self.0.rules {
            rule.apply(self, &url, method, &mut headers)?;
        }
        let response = self.send(&url, method, &headers, body)?;
        let status_text = StatusCode::from_u16(response.status)
            .ok()
            .and_then(|s| s.canonical_reason())
            .unwrap_or("");
        Ok(json!({
            "status": response.status, "statusText": status_text,
            "headers": response.headers, "url":url.as_str(), "body":STANDARD.encode(response.body)
        })
        .to_string())
    }

    fn install_fetch(self, ctx: &Ctx<'_>) -> rquickjs::Result<()> {
        if self.0.fetch.is_empty() {
            return Ok(());
        }
        let request = Function::new(
            ctx.clone(),
            move |ctx: Ctx<'_>,
                  url: String,
                  method: String,
                  headers: String,
                  bytes: TypedArray<'_, u8>| {
                // SAFETY: Copy from the rooted view before any further JS calls.
                let body = unsafe { bytes.as_bytes() }
                    .filter(|b| b.len() <= MAX_UPLOAD)
                    .map(<[u8]>::to_vec)
                    .ok_or_else(|| {
                        Exception::throw_type(&ctx, "Missing buffer or upload exceeds 256 KiB")
                    })?;
                self.fetch(&url, &method, &headers, &body)
                    .map_err(|message| Exception::throw_type(&ctx, &message))
            },
        )?;
        let install: Function = ctx.eval(include_str!("../fetch.js"))?;
        install.call((request,))
    }
}

impl Profile for Network {
    fn open(policy: Policy, deadline: Instant) -> Result<Self, String> {
        Self::new(policy, deadline)
    }

    fn validate(policy: Policy) -> Result<(), String> {
        let host = Self::new(policy, Instant::now())?;
        Self::forwarding(&host.0.policy.settings)
            .map(|_| managed::Client::new(host))
            .transpose()?;
        Ok(())
    }
    fn instructions(config: &crate::Config) -> String {
        let mut text = String::new();
        for (setting, description) in [
            (
                &config.fetch,
                " fetch() is available for configured origins.",
            ),
            (
                &config.imports,
                " Remote imports are available for configured origins.",
            ),
        ] {
            if setting.is_some() {
                text.push_str(description);
            }
        }
        text
    }

    fn forwarding(settings: &crate::embedded::Settings) -> Option<&'static dyn ToolProvider> {
        let configured = settings.config.servers.is_some() || settings.tool_host.is_some();
        (configured && settings.config.policy.is_some()).then_some(&managed::Forwarder)
    }

    fn register(
        &self,
        runtime: &rquickjs::Runtime,
        resolver: impl rquickjs::loader::Resolver + 'static,
        loader: rquickjs::loader::BuiltinLoader,
    ) {
        runtime.set_loader(resolver, (loader, self.clone()));
    }

    fn install(self, ctx: &Ctx<'_>) -> rquickjs::Result<()> {
        self.install_fetch(ctx)
    }

    fn resolve(&self, base: &str, name: &str) -> rquickjs::Result<String> {
        let fail = |why| Error::new_resolving_message(base, name, why);
        let registries = [("npm", "https://esm.sh/"), ("jsr", "https://esm.sh/jsr/")];
        let (kind, parsed) = match name.split_once(':') {
            _ if name.starts_with('/') || name.starts_with("./") || name.starts_with("../") => {
                ("url", Url::parse(base).and_then(|url| url.join(name)))
            }
            Some((scheme, path)) => registries
                .into_iter()
                .find(|(kind, _)| *kind == scheme)
                .map(|(kind, root)| (kind, Url::parse(&format!("{root}{path}"))))
                .unwrap_or_else(|| ("url", Url::parse(name))),
            None => return Err(fail("Not a bundled module or HTTP(S) URL")),
        };
        let url = parsed.map_err(|_| fail("Not a bundled module or HTTP(S) URL"))?;
        if !web_url(&url) || !self.0.imports.contains(&url.origin()) {
            return Err(fail("Remote module origin denied"));
        }
        let mut details = input(&url, "GET");
        details["specifier"] = name.into();
        details["specifier_type"] = kind.into();
        details["referrer"] = base.into();
        if !self.0.policy.allow("module", &details) {
            return Err(fail("Remote module denied by policy"));
        }
        Ok(url.to_string())
    }
}

impl Loader for Network {
    fn load<'js>(
        &mut self,
        ctx: &Ctx<'js>,
        name: &str,
        _: Option<ImportAttributes<'js>>,
    ) -> rquickjs::Result<Module<'js, Declared>> {
        let fail = |message: String| Error::new_loading_message(name, message);
        let mut url = Url::parse(name).map_err(|_| fail("Invalid module URL".into()))?;
        url.set_fragment(None);
        if !web_url(&url) || !self.0.imports.contains(&url.origin()) {
            return Err(fail("Remote module origin denied".into()));
        }
        let response = self.send(&url, "GET", &[], &[]).map_err(fail)?;
        if !(200..300).contains(&response.status) {
            return Err(fail(format!("Module returned HTTP {}", response.status)));
        }
        let mut source = String::from_utf8(response.body)
            .map_err(|_| fail("Expected UTF-8 module source".into()))?;
        if url.path().ends_with(".ts") || url.path().ends_with(".mts") {
            source = strip_typescript_types(&source).map_err(fail)?;
        }
        let module = Module::declare(ctx.clone(), name, source)?;
        // Keep the full module identity, including any fragment omitted from HTTP.
        module.meta()?.set("url", name)?;
        Ok(module)
    }
}
