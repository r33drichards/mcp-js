//! Authorization for operations with fixed inputs (including live handles).
use super::{HookChain, PostOutcome, PreOutcome};
use deno_core::OpState;
use deno_error::JsErrorBox;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::sync::Arc;

pub use super::inventory::IoHooks;
pub(crate) use super::inventory::mcp_proxy_feature;
use super::inventory::{FIXED_ACTIONS, IoOperation};

/// One approval of one registered operation. Only this module can issue
/// a grant. A backend consumes it and reads targets from the approved
/// metadata, keeping payload bytes out of the policy document.
#[must_use]
pub(crate) struct Authorized<O: IoOperation> {
    input: Value,
    operation: std::marker::PhantomData<fn(O) -> O>,
}

impl<O: IoOperation> Authorized<O> {
    pub(crate) fn into_input<T: DeserializeOwned>(self) -> Result<T, JsErrorBox> {
        serde_json::from_value(self.input).map_err(|error| {
            JsErrorBox::generic(format!(
                "{}.{}: invalid approved input: {error}",
                O::KEY,
                O::ACTION
            ))
        })
    }
}

/// Capture the chain before borrowing mutable op state or awaiting the backend.
#[must_use]
pub(crate) struct Request<O: IoOperation> {
    chain: Option<Arc<HookChain>>,
    input: Value,
    operation: std::marker::PhantomData<fn(O) -> O>,
}

impl<O: IoOperation> Request<O> {
    pub fn new(state: &OpState, op: O, input: Value) -> Self {
        Self::from_hooks(state.try_borrow::<IoHooks>(), op, input)
    }

    pub fn from_hooks(hooks: Option<&IoHooks>, op: O, mut input: Value) -> Self {
        input["operation"] = Value::from(O::ACTION);
        Self {
            chain: hooks.and_then(|hooks| op.chain(hooks)),
            input,
            operation: std::marker::PhantomData,
        }
    }

    pub fn run_sync<T: Serialize + DeserializeOwned + Send + Sync>(
        self,
        execute: impl FnOnce(Authorized<O>) -> Result<T, JsErrorBox>,
    ) -> Result<T, JsErrorBox> {
        // Avoid starting a sync policy worker for a disabled operation.
        if self.chain.is_none() {
            return Err(missing_approval(O::KEY, O::ACTION));
        }
        let (grant, attempt) = wait(self.begin())?;
        let result = execute(grant)?;
        if !attempt.chain.has_post() {
            return Ok(result);
        }
        wait(attempt.finish(result))
    }

    pub async fn begin(self) -> Result<(Authorized<O>, Attempt), JsErrorBox> {
        let attempt = Attempt::begin(self.chain, O::KEY, self.input).await?;
        let grant = Authorized {
            input: attempt.input.clone(),
            operation: self.operation,
        };
        Ok((grant, attempt))
    }

    pub async fn run<T: Serialize + DeserializeOwned>(
        self,
        execute: impl AsyncFnOnce(Authorized<O>) -> Result<T, JsErrorBox>,
    ) -> Result<T, JsErrorBox> {
        let (grant, attempt) = self.begin().await?;
        attempt.finish(execute(grant).await?).await
    }
}

impl IoHooks {
    /// The future must be lazy. No backend work runs until the host policy approves.
    pub(crate) async fn runtime<T>(
        &self,
        input: Value,
        work: impl Future<Output = Result<T, String>>,
    ) -> Result<T, String> {
        let attempt = Attempt::begin(self.runtime.clone(), "runtime", input)
            .await
            .map_err(|e| e.to_string())?;
        let result = work.await?;
        attempt
            .chain
            .check_post(&attempt.input, json!({"completed":true}))
            .await?;
        Ok(result)
    }
}

fn missing_approval(key: &str, action: &str) -> JsErrorBox {
    JsErrorBox::generic(format!(
        "{key}.{action} denied because no pre-hook approved the operation"
    ))
}

/// Pin the same chain through both phases, without holding OpState across await.
pub(crate) struct Attempt {
    chain: Arc<HookChain>,
    input: Value,
}

impl Attempt {
    pub async fn begin(
        chain: Option<Arc<HookChain>>,
        key: &str,
        input: Value,
    ) -> Result<Self, JsErrorBox> {
        let operation = input["operation"].as_str().unwrap_or("unknown");
        let classified = FIXED_ACTIONS
            .iter()
            .any(|(category, actions)| *category == key && actions.contains(&operation));
        if !classified {
            return Err(JsErrorBox::generic(format!(
                "unclassified operation {key}.{operation}"
            )));
        }
        let chain = chain.ok_or_else(|| missing_approval(key, operation))?;
        let effective = if chain.has_stack() {
            chain
                .run_stack_gate(input.clone(), |_| Ok(()))
                .await
                .map_err(JsErrorBox::generic)?
        } else {
            match chain
                .run_pre(input.clone())
                .await
                .map_err(JsErrorBox::generic)?
            {
                PreOutcome::Allow(value) => value,
                PreOutcome::Deny(reason) => {
                    return Err(JsErrorBox::generic(format!("{key}.{operation}: {reason}")));
                }
            }
        };
        if effective != input {
            return Err(JsErrorBox::generic(format!(
                "{key}.{operation}: cannot rewrite fixed inputs"
            )));
        }
        Ok(Self { chain, input })
    }

    pub async fn finish<T: Serialize + DeserializeOwned>(
        &self,
        result: T,
    ) -> Result<T, JsErrorBox> {
        if !self.chain.has_post() {
            return Ok(result);
        }
        match self
            .chain
            .run_post(&self.input, json!({"result":result}))
            .await
            .map_err(JsErrorBox::generic)?
        {
            PostOutcome::Allow(mut output) => {
                let value = output
                    .get_mut("result")
                    .ok_or_else(|| JsErrorBox::generic("post hook omitted result"))?;
                serde_json::from_value(value.take()).map_err(|e| JsErrorBox::generic(e.to_string()))
            }
            PostOutcome::Deny(reason) => Err(JsErrorBox::generic(reason)),
        }
    }
}

// Sync V8 ops can run inside a current-thread Tokio runtime. Drive just the
// policy on another thread, leaving the isolate and its handles on the caller.
fn wait<T: Send>(
    future: impl Future<Output = Result<T, JsErrorBox>> + Send,
) -> Result<T, JsErrorBox> {
    std::thread::scope(|scope| {
        scope
            .spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| JsErrorBox::generic(e.to_string()))?
                    .block_on(future)
            })
            .join()
            .map_err(|_| JsErrorBox::generic("hook worker failed"))?
    })
}

/// Resolution may run inside a synchronous module loader or a hook normalizer.
/// Use fresh gates without recursively entering a waiting middleware worker.
/// Post hooks can withhold a resolution but cannot substitute another target.
pub(crate) fn resolve_sync<T>(
    chain: &HookChain,
    input: Value,
    operation: &'static str,
    resolve: impl FnOnce() -> Result<T, String>,
    metadata: impl FnOnce(&T) -> Value,
) -> Result<T, String> {
    if !matches!(
        (chain.op.as_str(), operation),
        ("modules", "resolve" | "resolveFile") | ("run_js_file", "resolve")
    ) {
        return Err(format!("unclassified resolution {}.{operation}", chain.op));
    }
    let input = wait(async {
        chain
            .transport_gate(&input, operation)
            .await
            .map_err(JsErrorBox::generic)
    })
    .map_err(|e| e.to_string())?;
    let result = resolve()?;
    if chain.has_post() {
        let output = metadata(&result);
        wait(async {
            chain
                .check_post(&input, output)
                .await
                .map_err(JsErrorBox::generic)
        })
        .map_err(|e| e.to_string())?;
    }
    Ok(result)
}

pub(crate) fn run_sync<T: Serialize + DeserializeOwned + Send + Sync>(
    chain: Option<Arc<HookChain>>,
    key: &str,
    input: Value,
    execute: impl FnOnce() -> Result<T, JsErrorBox>,
) -> Result<T, JsErrorBox> {
    if chain.is_none() {
        return Err(missing_approval(
            key,
            input["operation"].as_str().unwrap_or("unknown"),
        ));
    }
    let attempt = wait(Attempt::begin(chain, key, input))?;
    let result = execute()?;
    if !attempt.chain.has_post() {
        return Ok(result);
    }
    wait(attempt.finish(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{
        hooks::{Hook, HookBuilder, HookCaps},
        opa::PolicyChain,
    };

    #[tokio::test]
    async fn typed_dispatch_defers_work_and_filters_the_result() {
        use super::super::inventory::TimerSleep;
        let mut state = OpState::new(None);
        let request = Request::new(&state, TimerSleep, json!({}));
        assert!(
            request
                .run::<()>(async |_| panic!("unapproved work ran"))
                .await
                .is_err()
        );

        let hooks = HookBuilder::new(
            "timers",
            HookCaps {
                input_mutation: false,
                post: true,
            },
        )
        .pre(Hook::native(|input| {
            Ok(Some(json!({"allow": input["operation"] == "sleep"})))
        }))
        .post(Hook::native(|_| Ok(Some(json!({"output":{"result":42}})))))
        .build()
        .unwrap();
        state.put(IoHooks {
            timers: Some(Arc::new(hooks)),
            ..Default::default()
        });
        let request = Request::new(&state, TimerSleep, json!({}));
        assert_eq!(request.run(async |_| Ok(7)).await.unwrap(), 42);
    }

    #[tokio::test]
    async fn fixed_operations_require_a_decision_per_attempt() {
        for &(key, operations) in FIXED_ACTIONS {
            if operations.is_empty() {
                continue;
            }
            let observer = Arc::new(
                HookBuilder::new(
                    key,
                    HookCaps {
                        input_mutation: false,
                        post: true,
                    },
                )
                .pre(Hook::native(|_| Ok(Some(json!(true)))))
                .post(Hook::native(|_| panic!("post ran without approval")))
                .build()
                .unwrap(),
            );
            let policy = Arc::new(HookChain::from_policy(
                key,
                Arc::new(PolicyChain::allow_all()),
            ));
            for op in operations {
                let input = json!({"operation":op});
                assert!(Attempt::begin(None, key, input.clone()).await.is_err());
                assert!(
                    Attempt::begin(Some(observer.clone()), key, input.clone())
                        .await
                        .is_err()
                );
                let attempt = Attempt::begin(Some(policy.clone()), key, input)
                    .await
                    .unwrap();
                assert_eq!(attempt.finish(42).await.unwrap(), 42);
            }
            assert!(
                Attempt::begin(Some(policy), key, json!({"operation":"unclassified"}))
                    .await
                    .is_err()
            );
        }
    }
}
