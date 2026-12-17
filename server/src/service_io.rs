//! Service-side decisions never inherit authority from the guest that caused
//! the work. Each send to the evaluator represents one backend attempt.
pub mod transport;
use crate::engine::{
    RuntimeError,
    hooks::{HookCaps, HookChain},
    opa::OperationPolicies,
};
use serde_json::{Value, json};
use std::sync::{Arc, RwLock, mpsc};

pub(crate) const TRUST_ORIGIN: &str = "identity.trustOrigin";

// This list is also the source for the service reference and inventory test.
pub const OPERATIONS: &[&str] = &[
    "transport.resolve",
    "transport.bind",
    "transport.accept",
    "transport.read",
    "transport.write",
    "transport.flush",
    "transport.close",
    "transport.request",
    "transport.respond",
    "diagnostics.log",
    "diagnostics.status",
    "runtime.environment",
    "runtime.executable",
    "runtime.signal",
    "runtime.entropy",
    "skills.readdir",
    "skills.read",
    "functions.open",
    "functions.read",
    "functions.write",
    "functions.flush",
    "identity.jwks",
    "identity.discover",
    TRUST_ORIGIN,
    "identity.register",
    "identity.exchange",
    "identity.refresh",
    "identity.readCredential",
    "identity.writeCredential",
    "identity.clearCredential",
    "identity.cachePath",
    "identity.listen",
    "identity.accept",
    "identity.readCallback",
    "identity.writeCallback",
    "identity.launch",
    "identity.prompt",
    "identity.nonce",
    "mcp.connect",
    "mcp.attachCredential",
    "mcp.discover",
    "mcp.proxy",
    "mcp.webhookResolve",
    "mcp.webhookReceive",
    "mcp.webhookDeliver",
    "mcp.call",
    "mcp.receive",
    "mcp.listStubs",
    "mcp.stub",
    "mcp.send",
    "cluster_open",
    "cluster_read",
    "cluster_scan",
    "cluster_write",
    "cluster_flush",
    "cluster_bind",
    "cluster_accept",
    "cluster_receive",
    "cluster_respond",
    "cluster_rpc",
    "cluster_entropy",
    "scheduler_reserve",
    "scheduler_submit",
    "scheduler_admit",
    "scheduler_cancel",
    "scheduler_status",
    "scheduler_read",
    "scheduler_write",
    "scheduler_flush",
    "scheduler_open",
    "scheduler_secret",
    "scheduler_entropy",
    "worker_prepare",
    "worker_launch",
    "worker_request",
    "worker_response",
    "worker_read",
    "worker_write",
    "blobRead",
    "blobWrite",
    "blobDelete",
    "blobList",
    "blobScope",
    "blobCollect",
    "blobLease",
    "metadataGet",
    "metadataPut",
    "metadataDelete",
    "metadataScan",
    "metadataCompareAndSwap",
    "metadataGenerateId",
    "metadataTreeNames",
    "metadataFlush",
    "storageOpen",
    "storageCredentials",
    "storageRequest",
    "execution.register",
    "execution.read",
    "execution.persist",
    "execution.list",
    "execution.retention",
    "execution.evict",
    "execution.collect",
    "console.persist",
    "console.read",
    "artifact.open",
    "artifact.grants",
    "session.append",
    "session.list",
    "session.read",
    "session.fork",
    "session.retention",
    "session.flush",
    "tags.read",
    "tags.write",
    "tags.merge",
    "tags.delete",
    "tags.query",
    "snapshot.create",
    "snapshot.resolve",
    "snapshot.push",
    "snapshot.reset",
    "snapshot.log",
    "snapshot.list",
    "snapshot.pull",
    "snapshot.warm",
    "snapshot.commit",
    "snapshot.merge",
    "snapshot.collect",
    "ownerRead",
    "ownerClaim",
    "ownerFlush",
];

thread_local! {
    static EVALUATING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

type Call = (Value, mpsc::SyncSender<Result<(), String>>);

type Evaluator = mpsc::SyncSender<Call>;

/// Only the host retains the registry. Cloned ServiceIo handles can check
/// effects but cannot publish new authority to other handles.
pub struct ServiceRegistry(Arc<RwLock<Evaluator>>);

impl ServiceRegistry {
    pub fn new(config: OperationPolicies) -> Result<Self, RuntimeError> {
        Self::from_chain(ServiceIo::compile(config)?)
    }

    pub fn from_chain(chain: Arc<HookChain>) -> Result<Self, RuntimeError> {
        Ok(Self(Arc::new(RwLock::new(ServiceIo::start(chain)?))))
    }

    pub fn service_io(&self) -> ServiceIo {
        ServiceIo {
            evaluator: Some(self.0.clone()),
            ..ServiceIo::default()
        }
    }

    pub fn reload(&self, config: OperationPolicies) -> Result<(), RuntimeError> {
        self.replace_chain(ServiceIo::compile(config)?)
    }

    pub fn replace_chain(&self, chain: Arc<HookChain>) -> Result<(), RuntimeError> {
        let replacement = ServiceIo::start(chain)?;
        *self.0.write().map_err(|_| RuntimeError::Operation {
            message: "service registry poisoned".into(),
        })? = replacement;
        Ok(())
    }
}

/// Engine-scoped authority. The last sender dropping stops the evaluator
/// and releases all of its hooks. No global fallback or grant cache.
#[derive(Clone, Debug)]
pub struct ServiceIo {
    evaluator: Option<Arc<RwLock<Evaluator>>>,
    oauth_max_response_bytes: usize,
}

impl Default for ServiceIo {
    fn default() -> Self {
        Self {
            evaluator: None,
            oauth_max_response_bytes: crate::engine::mcp_oauth::DEFAULT_OAUTH_MAX_RESPONSE_BYTES,
        }
    }
}

impl ServiceIo {
    /// Limit each upstream browser OAuth response to 1 byte through 16 MiB.
    /// Set this before connecting. Clones and reconnects retain the limit
    /// even when the service registry replaces the active policy.
    pub fn with_oauth_max_response_bytes(mut self, bytes: usize) -> Result<Self, RuntimeError> {
        self.oauth_max_response_bytes = crate::engine::mcp_oauth::validate_response_limit(bytes)
            .map_err(|message| RuntimeError::InvalidConfig { message })?;
        Ok(self)
    }

    /// Current per-response limit in bytes. Defaults to 1 MiB.
    pub fn oauth_max_response_bytes(&self) -> usize {
        self.oauth_max_response_bytes
    }

    pub fn new(config: Option<OperationPolicies>) -> Result<Self, RuntimeError> {
        match config {
            Some(config) => Self::from_chain(Self::compile(config)?),
            None => Ok(Self::default()),
        }
    }

    fn compile(config: OperationPolicies) -> Result<Arc<HookChain>, RuntimeError> {
        // Keep service evaluation local and effect-free. In particular an
        // evaluator cannot use a network call to authorize its own connection.
        if !config.stack.is_empty()
            || !config.post.is_empty()
            || config
                .pre
                .iter()
                .any(|s| s.capabilities.as_ref().is_some_and(|v| !v.is_empty()))
            || config
                .pre
                .iter()
                .map(|s| &s.url)
                .chain(config.policies.iter().map(|s| &s.url))
                .any(|s| !s.starts_with("file://") && !s.starts_with("inline:"))
        {
            return Err(RuntimeError::InvalidConfig {
                message:
                    "service requires local pre hooks without I/O capabilities or local policies"
                        .into(),
            });
        }
        crate::engine::initialize_v8();
        let chain = crate::bootstrap::build_op_hooks(
            &Default::default(),
            Some(config),
            "service",
            "mcp/service",
            "data.mcp.service.allow",
            HookCaps {
                input_mutation: false,
                post: false,
            },
        )?
        .expect("configuration supplied");
        Ok(chain)
    }

    pub fn from_chain(chain: Arc<HookChain>) -> Result<Self, RuntimeError> {
        Ok(ServiceRegistry::from_chain(chain)?.service_io())
    }

    fn start(chain: Arc<HookChain>) -> Result<Evaluator, RuntimeError> {
        if chain.has_stack()
            || chain.has_post()
            || !chain.is_service_safe()
            || !chain.has_pre_authorizer()
        {
            return Err(RuntimeError::InvalidConfig {
                message: "invalid service hook chain".into(),
            });
        }
        let (tx, rx) = mpsc::sync_channel::<Call>(64);
        // Callers include synchronous database code, async transports and
        // current-thread isolates. Never block their own runtime on a future
        // needing a timer, or hold a database lock while scheduling on it.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .map_err(|e| RuntimeError::Initialization {
                message: e.to_string(),
            })?;
        std::thread::Builder::new()
            .name("service-policy".into())
            .spawn(move || {
                EVALUATING.set(true);
                let _quiet =
                    tracing::subscriber::set_default(tracing::subscriber::NoSubscriber::default());
                while let Ok((input, reply)) = rx.recv() {
                    // A blanket service allow must never opt a provider into
                    // cross-origin OAuth. Only the host supplies this metadata.
                    let grant = (input["operation"] == TRUST_ORIGIN)
                        .then_some(("trust_origin", &input["metadata"]));
                    let decision = runtime.block_on(chain.run_immutable_pre(&input, grant));
                    let _ = reply.send(decision);
                }
            })
            .map_err(|e| RuntimeError::Initialization {
                message: e.to_string(),
            })?;
        Ok(tx)
    }

    pub fn is_configured(&self) -> bool {
        self.evaluator.is_some()
    }

    pub fn check(&self, operation: &'static str, metadata: Value) -> Result<(), String> {
        if EVALUATING.get() {
            return Err(format!(
                "service.{operation} denied recursive service evaluation"
            ));
        }
        if !OPERATIONS.contains(&operation) {
            return Err(format!("unclassified service operation {operation}"));
        }
        let tx = self.evaluator.as_ref().ok_or_else(|| {
            format!("service.{operation} denied because no pre-hook approved the operation")
        })?;
        // Capture once, then release the lock before queueing or executing.
        // A replacement cannot interrupt an attempt or block behind a callback.
        let tx = tx
            .read()
            .map_err(|_| "service registry poisoned".to_string())?
            .clone();
        let input = json!({"caller":"service","operation":operation,"metadata":metadata});
        let (send, recv) = mpsc::sync_channel(1);
        let stopped = || format!("service.{operation} denied because the evaluator stopped");
        tx.send((input, send)).map_err(|_| stopped())?;
        recv.recv()
            .map_err(|_| stopped())?
            .map_err(|reason| format!("service.{operation}: {reason}"))
    }

    /// Only the embedding host can install a native decision callback.
    pub fn native(
        decide: impl Fn(&Value) -> Result<Option<Value>, String> + Send + Sync + 'static,
    ) -> Result<Self, RuntimeError> {
        use crate::engine::hooks::{Hook, HookBuilder};
        let chain = HookBuilder::new(
            "service",
            HookCaps {
                input_mutation: false,
                post: false,
            },
        )
        .pre(Hook::native(decide))
        .build()
        .map_err(|message| RuntimeError::InvalidConfig { message })?;
        Self::from_chain(Arc::new(chain))
    }

    #[cfg(test)]
    pub fn for_tests() -> Self {
        Self::native(|_| Ok(Some(json!({"allow":true})))).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn service_inventory_requires_independent_grants() {
        let allow = ServiceIo::for_tests();
        let observer = ServiceIo::new(Some(
            serde_json::from_value(json!({
                "pre":[{"url":"inline:rego:package mcp.service\npre := true"}]
            }))
            .unwrap(),
        ))
        .unwrap();
        let mut seen = std::collections::HashSet::new();
        for op in OPERATIONS {
            assert!(seen.insert(op));
            assert!(ServiceIo::default().check(op, Value::Null).is_err());
            assert!(observer.check(op, Value::Null).is_err());
            let result = allow.check(op, Value::Null);
            if *op == TRUST_ORIGIN {
                assert!(result.is_err());
            } else {
                result.unwrap();
            }
        }
        assert!(allow.check("new_io", Value::Null).is_err());
    }

    #[test]
    fn origin_trust_requires_a_scoped_pre_hook_and_respects_reload_and_vetoes() {
        let grant = json!({
            "authorization_server_origin": "https://login.example.com",
            "endpoint": "token",
            "origin": "https://tokens.example.com"
        });
        let policy = |pre: Vec<&str>, allow: bool| {
            serde_json::from_value(json!({
                "pre": pre.into_iter().map(|url| json!({"url":url})).collect::<Vec<_>>(),
                "policies": [{"url":format!("inline:rego:package mcp.service\nallow := {allow}")}]
            }))
            .unwrap()
        };
        let js = r#"inline:js:function pre({operation, metadata}) {
            if (operation === "identity.trustOrigin" &&
                metadata.authorization_server_origin === "https://login.example.com" &&
                metadata.endpoint === "token" && metadata.origin === "https://tokens.example.com")
                return {allow: true, trust_origin: metadata}
        }"#;
        let registry = ServiceRegistry::new(policy(vec![js], true)).unwrap();
        let io = registry.service_io();
        io.check(TRUST_ORIGIN, grant.clone()).unwrap();
        let mut other = grant.clone();
        other["endpoint"] = json!("registration");
        assert!(io.check(TRUST_ORIGIN, other).is_err());

        registry.reload(policy(vec![], true)).unwrap();
        assert!(io.check(TRUST_ORIGIN, grant.clone()).is_err());
        io.check("identity.exchange", json!({"origin": grant["origin"]}))
            .unwrap();

        let rego = format!(
            "inline:rego:package mcp.service\npre := {{\"allow\":true, \"trust_origin\":{grant}}}"
        );
        registry.reload(policy(vec![&rego], true)).unwrap();
        io.check(TRUST_ORIGIN, grant.clone()).unwrap();
        assert!(io.check("identity.exchange", grant.clone()).is_err());
        registry.reload(policy(vec![&rego], false)).unwrap();
        assert!(io.check(TRUST_ORIGIN, grant).is_err());
    }

    #[test]
    fn empty_service_chains_cannot_start_or_replace_a_working_registry() {
        let empty = || Arc::new(HookChain::permissive("service"));
        assert!(ServiceIo::from_chain(empty()).is_err());
        let host = ServiceRegistry::new(
            serde_json::from_value(json!({
                "pre":[{"url":"inline:rego:package mcp.service\npre := {\"allow\":true}"}]
            }))
            .unwrap(),
        )
        .unwrap();
        let service = host.service_io();
        assert!(host.replace_chain(empty()).is_err());
        service.check("transport.read", Value::Null).unwrap();
    }

    #[test]
    fn service_denies_cycles_and_vetoes() {
        for config in [
            json!({}),
            json!({"pre":[{"url":"https://example.org"}]}),
            json!({"policies":[{"url":"https://example.org"}]}),
            json!({"pre":[{"url":"inline:js:function pre(){}","capabilities":["fetch"]}]}),
        ] {
            assert!(ServiceIo::new(Some(serde_json::from_value(config).unwrap())).is_err());
        }
        let gate = ServiceIo::new(Some(serde_json::from_value(json!({
            "pre":[{"url":"inline:js:function pre(i){return {allow:i.caller==='service'}}"},
                   {"url":"inline:js:function pre(i){if(i.operation==='transport.write')return false}"}]
        })).unwrap())).unwrap();
        gate.check("transport.read", Value::Null).unwrap();
        assert!(
            gate.check("transport.write", json!({"operation":"transport.read"}))
                .is_err()
        );
    }
}
