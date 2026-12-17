//! Select the host once at build time. Guest setup, module resolution and
//! MCP dispatch all use the same profile. Portable builds link no socket code.
use std::time::Instant;

use crate::{mcp::ToolProvider, policy::Policy};
use rquickjs::{
    Ctx, Error, Runtime,
    loader::{BuiltinLoader, Resolver},
};

#[cfg_attr(feature = "wasix", path = "net/mod.rs")]
#[cfg_attr(not(feature = "wasix"), path = "portable.rs")]
mod platform;
pub use platform::Host;

pub trait Profile: Clone + 'static {
    fn open(policy: Policy, deadline: Instant) -> Result<Self, String>;

    fn instructions() -> String {
        String::new()
    }
    fn forwarding() -> Option<&'static dyn ToolProvider> {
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
