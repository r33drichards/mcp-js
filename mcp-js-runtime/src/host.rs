//! Select the host once at build time. Guest setup, module resolution and
//! MCP dispatch all use the same profile. Portable builds link no socket code.
use std::time::Instant;

use crate::{mcp::ToolProvider, policy::Policy};
use rquickjs::{
    Ctx, Error, Runtime,
    loader::{BuiltinLoader, Resolver},
};

#[cfg_attr(feature = "network", path = "net/mod.rs")]
#[cfg_attr(not(feature = "network"), path = "portable.rs")]
mod platform;
pub use platform::Host;
#[cfg(feature = "network")]
pub use platform::{ExecutionTools, FetchCredential, FetchHeader};

pub trait Profile: Clone + 'static {
    fn open(policy: Policy, deadline: Instant) -> Result<Self, String>;

    fn validate(policy: Policy) -> Result<(), String> {
        let config = &policy.settings.config;
        if config.servers.is_some() || config.fetch.is_some() || config.imports.is_some() {
            return Err("This host has no network adapter".into());
        }
        Ok(())
    }
    fn instructions(_config: &crate::Config) -> String {
        String::new()
    }
    fn forwarding(_settings: &crate::embedded::Settings) -> Option<&'static dyn ToolProvider> {
        None
    }
    fn install(self, _ctx: &Ctx<'_>) -> rquickjs::Result<()> {
        Ok(())
    }
    fn resolve(&self, base: &str, name: &str) -> rquickjs::Result<String> {
        Err(Error::new_resolving_message(
            base,
            name,
            "Not a bundled module",
        ))
    }
    fn register(
        &self,
        runtime: &Runtime,
        resolver: impl Resolver + 'static,
        loader: BuiltinLoader,
    ) {
        runtime.set_loader(resolver, loader);
    }
}
