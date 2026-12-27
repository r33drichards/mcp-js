//! Synchronous QuickJS host for applications that already own a transport.
//! One instance owns one caller's history. Build it on the thread that uses it.
use serde_json::Value;
#[cfg(feature = "command")]
use std::env;
#[cfg(any(feature = "command", not(feature = "network")))]
use std::rc::Rc;
#[cfg(feature = "network")]
use std::{sync::Arc, time::Instant};

#[cfg(feature = "command")]
use crate::executions::Error;
use crate::{
    MAX_REQUEST,
    executions::Executions,
    host::{Host, Profile},
    mcp,
};

/// A trusted application's existing tool catalog and dispatcher.
///
/// Expose only authorized tools and enforce the caller's permissions on
/// every invocation. These methods run synchronously on the interpreter's
/// thread. Respect the supplied deadline, including when waiting for an
/// asynchronous host. An in-flight host operation cannot be forcibly stopped.
/// Error strings are private to the host. Return an MCP result with
/// `isError: true` to give a script an intentional, public diagnostic.
#[cfg(feature = "network")]
pub trait ToolHost: Send + Sync {
    /// A stable server alias for policy, `mcp.servers` and direct forwarding.
    fn name(&self) -> &str {
        "host"
    }

    /// Admit one outgoing HTTP request, including credential requests and imports.
    /// Called after policy checks but before opening the socket. No headers,
    /// URLs, or credentials are exposed. An error refuses this request; the
    /// guest can catch the generic failure, so latch terminal errors in the host.
    fn before_http_send(&self, _deadline: Instant) -> Result<(), String> {
        Ok(())
    }

    /// Return MCP tool descriptors, each with a name and object input schema.
    fn list_tools(&self, deadline: Instant) -> Result<Vec<Value>, String>;

    /// Invoke an authorized tool and return an MCP CallToolResult object.
    fn call_tool(&self, name: &str, arguments: Value, deadline: Instant) -> Result<Value, String>;
}

/// Operator settings. No environment, preopened directories or credentials
/// are inherited by an embedded engine. Keep secrets out of debug output.
#[derive(Clone, Default)]
pub struct Config {
    /// Local Rego source defining `data.mcp.wasi.allow`.
    pub policy: Option<String>,
    /// JSON array of managed HTTP servers. Requires a policy and `network`.
    pub servers: Option<String>,
    pub init_script: Option<String>,
    pub pre_run_script: Option<String>,
    /// JSON object of name to ESM source.
    pub modules: Option<String>,
    /// Separate comma-separated origin grants for fetch and imports.
    pub fetch: Option<String>,
    /// Exact-origin rules. Credentials are only applied to approved fetch requests.
    #[cfg(feature = "network")]
    pub fetch_headers: Vec<crate::FetchHeader>,
    pub imports: Option<String>,
    /// Optional trusted PEM certificate for outgoing TLS.
    pub ca_cert: Option<String>,
}

#[derive(Clone)]
pub(crate) struct Settings {
    pub config: Config,
    #[cfg(feature = "network")]
    pub transport: &'static str,
    #[cfg(feature = "network")]
    pub tool_host: Option<Arc<dyn ToolHost>>,
    #[cfg(feature = "command")]
    pub filesystem: Option<String>,
}

impl Settings {
    pub(crate) fn embedded(config: Config) -> Self {
        Self {
            config,
            #[cfg(feature = "network")]
            transport: "embedded",
            #[cfg(feature = "network")]
            tool_host: None,
            #[cfg(feature = "command")]
            filesystem: None,
        }
    }

    #[cfg(feature = "network")]
    pub(crate) fn for_host(
        config: Config,
        host: Option<Arc<dyn ToolHost>>,
    ) -> Result<Self, String> {
        match (host, config.servers.is_some(), config.policy.is_some()) {
            (Some(_), true, _) | (Some(_), _, false) => {
                Err("Host tools require an explicit policy and no HTTP MCP servers".into())
            }
            (None, true, false) => Err("Managed MCP servers require an explicit policy".into()),
            (tool_host, _, _) => Ok(Self {
                tool_host,
                ..Self::embedded(config)
            }),
        }
    }

    #[cfg(feature = "command")]
    pub fn command(_transport: &'static str) -> Result<Rc<Self>, Error> {
        let read = |key| {
            env::var_os(key)
                .map(|s| s.into_string().map_err(|_| Error::Policy))
                .transpose()
        };
        Ok(Rc::new(Self {
            config: Config {
                policy: read("MCP_JS_POLICY")?,
                servers: read("MCP_JS_SERVERS")?,
                init_script: read("MCP_JS_INIT_SCRIPT")?,
                pre_run_script: read("MCP_JS_PRE_RUN_SCRIPT")?,
                modules: read("MCP_JS_MODULES")?,
                fetch: read("MCP_JS_FETCH")?,
                #[cfg(feature = "network")]
                fetch_headers: Vec::new(),
                imports: read("MCP_JS_IMPORTS")?,
                ca_cert: read("MCP_JS_CA_CERT")?,
            },
            #[cfg(feature = "network")]
            transport: _transport,
            #[cfg(feature = "network")]
            tool_host: None,
            filesystem: read("MCP_JS_FS")?,
        }))
    }
}

/// A reusable in-process tool provider. Each `run_js` gets a fresh context.
/// Calls are blocking and the instance is thread-confined. Async hosts can
/// send requests to its owner without sharing a JS heap across threads.
pub struct QuickJs {
    pub(crate) service: Executions,
}

impl QuickJs {
    /// Validate operator configuration without contacting the downstream.
    pub fn new(config: Config) -> Result<Self, String> {
        if config.servers.is_some() && config.policy.is_none() {
            return Err("Managed MCP servers require an explicit policy".into());
        }
        Self::open(Settings::embedded(config))
    }

    /// Reuse an application's tool dispatcher without opening an MCP connection.
    /// Requires an explicit policy. Omit `servers` when providing a host.
    #[cfg(feature = "network")]
    pub fn with_tools(config: Config, host: Arc<dyn ToolHost>) -> Result<Self, String> {
        Self::open(Settings::for_host(config, Some(host))?)
    }

    fn open(settings: Settings) -> Result<Self, String> {
        #[cfg(not(feature = "network"))]
        let service = Executions::embedded(Rc::new(settings));
        #[cfg(feature = "network")]
        let service = crate::executions::interactive::Resources::new(
            settings,
            Arc::new(crate::MemoryHeapStorage::default()),
        )
        .service();
        Self::from_service(service)
    }

    pub(crate) fn from_service(service: Executions) -> Result<Self, String> {
        let policy = service.policy().map_err(|e| e.message())?;
        Host::validate(policy)?;
        Ok(Self { service })
    }

    /// Return MCP tool descriptors after applying the configured catalog grants.
    pub fn list_tools(&self) -> Result<Vec<Value>, String> {
        mcp::list_tools(&self.service).map_err(|e| e.message.into_owned())
    }

    /// Return a complete MCP CallToolResult, preserving all content blocks.
    pub fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, String> {
        if !arguments.is_object() {
            return Err("Tool arguments must be a JSON object".into());
        }
        if name.len() > 256 || arguments.to_string().len() > MAX_REQUEST as usize {
            return Err("Tool request exceeds the embedded limit".into());
        }
        mcp::call_tool(&self.service, name, arguments).map_err(|e| e.message.into_owned())
    }
}
