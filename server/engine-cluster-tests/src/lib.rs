//! Engine-level integration tests that need the full server crate.

pub mod scenario;

/// Simulations test host revocation after guest approval. Keep the guest
/// policy independent of the simulated storage and console bridges.
pub fn scenario_io() -> server::engine::hooks::io::IoHooks {
    use server::engine::hooks::{HookChain, io::IoHooks};
    use server::engine::opa::PolicyChain;
    use std::sync::Arc;

    let grant = |name| {
        Some(Arc::new(HookChain::from_policy(
            name,
            Arc::new(PolicyChain::allow_all()),
        )))
    };
    IoHooks {
        console: grant("console"),
        runtime: grant("runtime"),
        ..Default::default()
    }
}
