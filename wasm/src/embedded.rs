//! Synchronous QuickJS host for applications that already own a transport.
//! One instance owns one caller's history. Build it on the thread that uses it.
use serde_json::Value;
use std::{env, rc::Rc};

use crate::{
    MAX_REQUEST,
    executions::{Error, Executions},
    host::{Host, Profile},
    mcp,
};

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
    pub imports: Option<String>,
    /// Optional trusted PEM certificate for outgoing TLS.
    pub ca_cert: Option<String>,
}

pub(crate) struct Settings {
    pub config: Config,
    #[cfg(feature = "network")]
    pub transport: &'static str,
    pub filesystem: Option<String>,
}

impl Settings {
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
                imports: read("MCP_JS_IMPORTS")?,
                ca_cert: read("MCP_JS_CA_CERT")?,
            },
            #[cfg(feature = "network")]
            transport: _transport,
            filesystem: read("MCP_JS_FS")?,
        }))
    }
}

/// A reusable in-process tool provider. Each `run_js` gets a fresh context.
/// Calls are blocking and the instance is thread-confined. Async hosts can
/// send requests to its owner without sharing a JS heap across threads.
pub struct QuickJs {
    service: Executions,
}

impl QuickJs {
    /// Validate operator configuration without contacting the downstream.
    pub fn new(config: Config) -> Result<Self, String> {
        if config.servers.is_some() && config.policy.is_none() {
            return Err("Managed MCP servers require an explicit policy".into());
        }
        let service = Executions::embedded(Rc::new(Settings {
            config,
            #[cfg(feature = "network")]
            transport: "embedded",
            filesystem: None,
        }));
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
