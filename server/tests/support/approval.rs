//! Explicit grants for isolated integration fixtures.
#![allow(dead_code)]
use server::engine::{
    hooks::{HookChain, io::IoHooks},
    opa::{EvalMode, LocalPolicyEvaluator, PolicyChain, PolicyEvaluatorKind},
};
use std::sync::Arc;

pub fn policy() -> Arc<PolicyChain> {
    let evaluator = LocalPolicyEvaluator::from_source(
        "fixture.rego".into(),
        "package fixture\ndefault allow = true\n".into(),
        "data.fixture.allow".into(),
    )
    .unwrap();
    Arc::new(PolicyChain::new(
        vec![PolicyEvaluatorKind::Local(evaluator)],
        EvalMode::All,
    ))
}

#[allow(dead_code)]
pub fn network() -> IoHooks {
    let policy = policy();
    let grant = |name| Some(Arc::new(HookChain::from_policy(name, policy.clone())));
    IoHooks {
        console: grant("console"),
        timers: grant("timers"),
        entropy: grant("entropy"),
        tcp: grant("tcp"),
        udp: grant("udp"),
        ..Default::default()
    }
}

/// Only fixture effects are enabled. An explicit category always wins, including
/// deliberately empty or denying chains in tests of the decision contract.
pub fn merge(config: serde_json::Value) -> String {
    let grant = serde_json::json!({"policies":[{
        "url":"inline:rego:package fixture\ndefault allow = true",
        "rule":"data.fixture.allow"
    }]});
    let mut policies = serde_json::json!({
        "service": grant, "runtime":grant, "console":grant,
        "timers":grant, "entropy":grant, "artifacts":grant
    });
    policies
        .as_object_mut()
        .unwrap()
        .extend(config.as_object().unwrap().clone());
    policies.to_string()
}

pub fn cli() -> String {
    merge(serde_json::json!({}))
}

pub fn io() -> IoHooks {
    let policy = policy();
    let grant = |name| Some(Arc::new(HookChain::from_policy(name, policy.clone())));
    IoHooks {
        runtime: grant("runtime"),
        console: grant("console"),
        timers: grant("timers"),
        entropy: grant("entropy"),
        artifacts: grant("artifacts"),
        ..Default::default()
    }
}

pub fn service() -> server::service_io::ServiceIo {
    server::service_io::ServiceIo::from_chain(Arc::new(HookChain::from_policy("service", policy())))
        .unwrap()
}
