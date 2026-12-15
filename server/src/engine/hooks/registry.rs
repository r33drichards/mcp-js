use super::{Hook, HookCaps, HookChain, Layer, LocalJsHookEvaluator, PolicyChain};
use crate::engine::opa::LocalPolicyEvaluator;
use std::sync::{Arc, RwLock};

/// Separate policy-only chains keep hook I/O from invoking guest hooks.
#[derive(Clone, Debug, Default)]
pub struct HookPermissions {
    pub filesystem: Option<Arc<PolicyChain>>,
    pub fetch: Option<Arc<PolicyChain>>,
    pub evaluator: Option<Arc<LocalPolicyEvaluator>>,
}

impl HookPermissions {
    fn prepare_js(&self, js: &mut LocalJsHookEvaluator) -> Result<(), String> {
        js.permissions = self.clone();
        js.worker()?;
        Ok(())
    }

    fn prepare(&self, hook: &mut Hook) -> Result<(), String> {
        match hook {
            Hook::LocalJs(js) => self.prepare_js(js)?,
            Hook::Remote(remote) => remote.approval = self.evaluator.clone(),
            Hook::Policy(chain) => {
                if let Some(unique) = Arc::get_mut(chain) {
                    unique.set_evaluator_policy(self.evaluator.clone());
                }
            }
            _ => {}
        }
        Ok(())
    }
}

/// Trusted construction path. Supplied evaluators already own their sources.
pub struct HookBuilder {
    chain: HookChain,
    permissions: HookPermissions,
    caps: HookCaps,
}

impl HookBuilder {
    pub fn new(op: impl Into<String>, caps: HookCaps) -> Self {
        let mut chain = HookChain::permissive(op);
        chain.input_mutation = caps.input_mutation;
        Self::from_chain(chain, caps)
    }

    pub fn from_chain(chain: HookChain, caps: HookCaps) -> Self {
        Self {
            chain,
            caps,
            permissions: HookPermissions::default(),
        }
    }

    pub fn permissions(mut self, permissions: HookPermissions) -> Self {
        self.permissions = permissions;
        self
    }

    pub fn pre(mut self, hook: Hook) -> Self {
        self.chain.insert_pre_before_policy(hook);
        self
    }

    pub fn post(mut self, hook: Hook) -> Self {
        self.chain.post.push(hook);
        self
    }

    pub fn build(mut self) -> Result<HookChain, String> {
        if self.chain.op.is_empty() || (!self.caps.post && self.chain.has_post()) {
            return Err("Invalid operation or unsupported post hook".into());
        }
        if self.chain.has_stack() && (!self.chain.pre.is_empty() || self.chain.has_post()) {
            return Err("A hook stack cannot be combined with pre or post hooks".into());
        }
        if self
            .chain
            .post
            .iter()
            .any(|hook| matches!(hook, Hook::Policy(_) | Hook::FetchHeaderInject(_)))
        {
            return Err("Policy and credential injection hooks are pre-only".into());
        }
        // Validate the assembled chain before starting any hook workers.
        // Only an actual invocation can tell whether a pre-hook will grant.
        if !self.chain.has_pre_authorizer() {
            return Err(format!(
                "{} configuration must declare policies, pre hooks, or an authorizing stack layer",
                self.chain.op
            ));
        }
        for policy in [&self.permissions.filesystem, &self.permissions.fetch]
            .into_iter()
            .flatten()
        {
            if !policy.is_local() {
                return Err("Hook I/O requires nonempty local policies".into());
            }
        }
        for hook in self.chain.pre.iter_mut().chain(&mut self.chain.post) {
            self.permissions.prepare(hook)?;
        }
        for layer in &mut self.chain.stack {
            match layer {
                Layer::Gate(hook) => self.permissions.prepare(hook)?,
                Layer::Js(js) | Layer::VirtualJs(js) => self.permissions.prepare_js(js)?,
                Layer::InjectSlot => {}
            }
        }
        Ok(self.chain)
    }
}

/// Hold one snapshot for the entire attempt, including its post hooks.
pub struct HookRegistry(RwLock<Arc<HookChain>>);

impl HookRegistry {
    pub fn new(builder: HookBuilder) -> Result<Self, String> {
        Ok(Self(RwLock::new(Arc::new(builder.build()?))))
    }

    pub fn snapshot(&self) -> Arc<HookChain> {
        self.0.read().expect("hook registry poisoned").clone()
    }

    pub fn reload(&self, builder: HookBuilder) -> Result<(), String> {
        let replacement = Arc::new(builder.build()?);
        let mut active = self.0.write().map_err(|_| "hook registry poisoned")?;
        if active.op != replacement.op {
            return Err("Replacement must target the same operation".into());
        }
        *active = replacement;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::hooks::{LocalHookEvaluator, PreOutcome, io::run_sync};
    use serde_json::{Value, json};
    use std::sync::Mutex;

    fn builder() -> HookBuilder {
        HookBuilder::new(
            "websocket",
            HookCaps {
                input_mutation: true,
                post: true,
            },
        )
    }

    fn reply(value: Value) -> Hook {
        Hook::native(move |_| Ok(Some(value.clone())))
    }

    #[test]
    fn configured_chains_require_a_possible_grant_before_use() {
        for candidate in [builder(), builder().post(reply(json!({"allow":true})))] {
            let error = candidate.build().unwrap_err();
            assert!(
                error.contains("websocket configuration must declare"),
                "{error}"
            );
        }
    }

    #[test]
    fn no_grant_or_any_failure_prevents_execution() {
        for hooks in [
            vec![reply(json!(true))],
            vec![Hook::native(|_| Ok(None))],
            vec![reply(json!({"allow":true})), reply(json!(false))],
            vec![reply(json!({"allow":false})), reply(json!({"allow":true}))],
            vec![reply(json!({"allow":true})), reply(json!({"allow":"yes"}))],
            vec![reply(json!({"allow":true})), reply(json!({"alow":true}))],
            vec![
                reply(json!({"allow":true})),
                Hook::native(|_| Err("failed".into())),
            ],
        ] {
            let chain = hooks
                .into_iter()
                .fold(builder(), HookBuilder::pre)
                .post(reply(json!({"allow":true})))
                .build()
                .unwrap();
            let result: Result<(), _> = run_sync(
                Some(Arc::new(chain)),
                "websocket",
                json!({"operation":"send"}),
                || panic!("executor reached"),
            );
            assert!(result.is_err());
        }
    }

    #[test]
    fn each_handle_operation_requires_approval_and_post_runs_last() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let observe = |stage| {
            let calls = calls.clone();
            Hook::native(move |_| {
                calls.lock().unwrap().push(stage);
                Ok(Some(json!(true)))
            })
        };
        let chain = Arc::new(
            builder()
                .pre(observe("before"))
                .pre(Hook::native(|input| {
                    Ok((input["operation"] == "connect").then(|| json!({"allow":true})))
                }))
                .pre(observe("after"))
                .post(observe("post"))
                .build()
                .unwrap(),
        );
        for op in ["connect", "send", "receive", "close", "drop"] {
            calls.lock().unwrap().clear();
            let result = run_sync(
                Some(chain.clone()),
                "websocket",
                json!({"operation":op}),
                || {
                    calls.lock().unwrap().push("execute");
                    Ok(())
                },
            );
            if op == "connect" {
                result.unwrap();
                assert_eq!(
                    *calls.lock().unwrap(),
                    ["before", "after", "execute", "post"]
                );
            } else {
                assert!(result.is_err());
                assert_eq!(*calls.lock().unwrap(), ["before", "after"]);
            }
        }
    }

    #[tokio::test]
    async fn native_and_preloaded_rego_compose_once_in_order() {
        let rewrite =
            || Hook::native(|v| Ok(Some(json!({"input":{"n":v["n"].as_u64().unwrap()+1}}))));
        for approve_at in [0, 1, 2, 3] {
            let mut chain = builder();
            for i in 0..=2 {
                if i == approve_at {
                    let source =
                        format!("package test\npre := {{\"allow\":true}} if {{ input.n == {i} }}");
                    chain = chain.pre(Hook::Local(
                        LocalHookEvaluator::from_source(
                            "inline.rego".into(),
                            source,
                            "data.test.pre".into(),
                        )
                        .unwrap(),
                    ));
                }
                if i < 2 {
                    chain = chain.pre(rewrite());
                }
            }
            let result = chain
                .build()
                .unwrap()
                .run_pre(json!({"n":0}))
                .await
                .unwrap();
            match result {
                PreOutcome::Allow(value) => {
                    assert_ne!(approve_at, 3);
                    assert_eq!(value["n"], 2);
                }
                PreOutcome::Deny(_) => assert_eq!(approve_at, 3),
            }
        }
    }

    #[tokio::test]
    async fn reload_pins_old_attempt_and_rejects_invalid_replacement() {
        let registry = HookRegistry::new(builder().pre(reply(json!({"allow":true})))).unwrap();
        let old = registry.snapshot();
        assert!(
            registry
                .reload(HookBuilder::new(
                    "",
                    HookCaps {
                        input_mutation: false,
                        post: false
                    }
                ))
                .is_err()
        );
        assert!(Arc::ptr_eq(&old, &registry.snapshot()));
        assert!(registry.reload(builder()).is_err());
        assert!(Arc::ptr_eq(&old, &registry.snapshot()));
        registry
            .reload(builder().pre(reply(json!({"allow":false}))))
            .unwrap();
        assert!(matches!(
            old.run_pre(json!({})).await.unwrap(),
            PreOutcome::Allow(_)
        ));
        assert!(matches!(
            registry.snapshot().run_pre(json!({})).await.unwrap(),
            PreOutcome::Deny(_)
        ));
    }
}
