//! Keep the public inventory and the host's fail-closed dispatch table in sync.
use serde_json::json;
use server::service_io::{OPERATIONS, ServiceIo};
use std::collections::BTreeSet;
use std::process::{Command, Stdio};

#[test]
fn published_service_operations_match_runtime() {
    let reference = include_str!("../../site-docs/concepts/policies.md");
    let table = reference.split("## Service operations").nth(1).unwrap();
    let documented = table
        .lines()
        .filter(|line| line.starts_with("| ") && !line.starts_with("| Caller and executor"))
        .flat_map(|row| row.split('|').nth(2).unwrap().split('`').skip(1).step_by(2))
        .collect::<BTreeSet<_>>();
    assert_eq!(documented, OPERATIONS.iter().copied().collect());
}

#[test]
fn cli_rejects_invalid_or_denying_service_before_creating_stores() {
    for policy in [
        json!({"service":null}),
        json!({"service":{}}),
        json!({"servcie":{}}),
        json!({"service":{"pre":[{"url":"inline:js:function pre(){return true}"}]}}),
        json!({"service":{"pre":[{"url":"inline:js:function pre(){return {allow:true}}"},{"url":"inline:js:function pre(){return false}"}]}}),
        json!({"service":{"policies":[{"url":"https://example.org"}]}}),
        json!({"service":{"pre":[{"url":"inline:js:fs.writeFile('unexpected','x');function pre(){}"}]}}),
    ] {
        let root = tempfile::tempdir().unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_server"))
            .current_dir(root.path())
            .args([
                "--heap-store",
                "dir",
                "--heap-dir",
                "heaps",
                "--session-db-path",
                "sessions",
                "--policies-json",
            ])
            .arg(policy.to_string())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(!output.status.success(), "unexpected approval: {policy}");
        assert!(std::fs::read_dir(root.path()).unwrap().next().is_none());
    }
}

#[test]
fn only_the_server_opts_into_trusted_infrastructure() {
    let server = ServiceIo::for_server(None).unwrap();
    let embedded = ServiceIo::new(None).unwrap();
    assert!(!server.is_configured());
    for op in OPERATIONS {
        server.check(op, json!({})).unwrap();
        assert!(embedded.check(op, json!({})).is_err());
    }
    assert!(server.check("unknown", json!({})).is_err());
    let policy = serde_json::from_value(json!({
        "pre":[{"url":"inline:js:function pre(i){return {allow:i.operation !== 'execution.read'}}"}]
    }))
    .unwrap();
    let restricted = ServiceIo::for_server(Some(policy)).unwrap();
    assert!(restricted.is_configured());
    restricted.check("transport.request", json!({})).unwrap();
    let registry = server::engine::execution::ExecutionRegistry::in_memory()
        .unwrap()
        .with_service_io(restricted);
    assert!(
        registry
            .get("123")
            .unwrap_err()
            .contains("service.execution.read")
    );
}

#[test]
fn local_example_restricts_listener_and_backend() {
    let policy = serde_json::from_value(json!({"policies":[{
        "url":format!("inline:rego:{}",include_str!("../../policies/service.rego"))
    }]}))
    .unwrap();
    let io = ServiceIo::new(Some(policy)).unwrap();
    io.check("transport.bind", json!({"address":"127.0.0.1:8080"}))
        .unwrap();
    assert!(
        io.check("transport.bind", json!({"address":"0.0.0.0:8080"}))
            .is_err()
    );
    assert!(io.check("storageOpen", json!({"backend":"s3"})).is_err());
    assert!(io.check("identity.exchange", json!({})).is_err());
}

#[test]
fn native_service_cannot_reenter_its_own_evaluator() {
    let current = std::sync::Arc::new(std::sync::OnceLock::<ServiceIo>::new());
    let weak = std::sync::Arc::downgrade(&current);
    let io = ServiceIo::native(move |_| {
        weak.upgrade()
            .unwrap()
            .get()
            .unwrap()
            .check("transport.read", json!({}))?;
        Ok(Some(json!({"allow":true})))
    })
    .unwrap();
    current.set(io.clone()).unwrap();
    assert!(
        io.check("transport.read", json!({}))
            .unwrap_err()
            .contains("recursive")
    );
}

#[test]
fn service_reload_keeps_inflight_checks_and_rejects_invalid_replacements() {
    use server::engine::hooks::{Hook, HookBuilder, HookCaps};
    use server::service_io::ServiceRegistry;
    use std::sync::{Arc, Barrier};
    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let (start, finish) = (entered.clone(), release.clone());
    let chain = HookBuilder::new(
        "service",
        HookCaps {
            input_mutation: false,
            post: false,
        },
    )
    .pre(Hook::native(move |_| {
        start.wait();
        finish.wait();
        Ok(Some(json!({"allow":true})))
    }))
    .build()
    .unwrap();
    let host = ServiceRegistry::from_chain(Arc::new(chain)).unwrap();
    let io = host.service_io();
    let first = io.clone();
    let pending = std::thread::spawn(move || first.check("transport.read", json!({})));
    entered.wait();
    let policy =
        |source: &str| serde_json::from_value(json!({"policies":[{"url":source}]})).unwrap();
    host.reload(policy(
        "inline:rego:package mcp.service\nallow if { input.operation == \"transport.write\" }",
    ))
    .unwrap();
    assert!(io.check("transport.read", json!({})).is_err());
    assert!(host.reload(policy("inline:rego:invalid rego!")).is_err());
    io.check("transport.write", json!({})).unwrap();
    release.wait();
    pending.join().unwrap().unwrap();
}
