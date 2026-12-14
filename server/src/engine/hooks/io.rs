//! Authorization for operations with fixed inputs (including live handles).
use super::{HookChain, PostOutcome, PreOutcome};
use deno_core::OpState;
use deno_error::JsErrorBox;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Clone, Debug, Default)]
pub struct IoHooks {
    pub runtime: Option<Arc<HookChain>>,
    pub timers: Option<Arc<HookChain>>,
    pub tcp: Option<Arc<HookChain>>,
    pub udp: Option<Arc<HookChain>>,
    pub console: Option<Arc<HookChain>>,
    pub artifacts: Option<Arc<HookChain>>,
    pub entropy: Option<Arc<HookChain>>,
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

pub(crate) fn configured(state: &OpState, key: &str) -> Option<Arc<HookChain>> {
    let hooks = state.try_borrow::<IoHooks>()?;
    match key {
        "timers" => hooks.timers.clone(),
        "tcp" => hooks.tcp.clone(),
        "udp" => hooks.udp.clone(),
        "console" => hooks.console.clone(),
        "artifacts" => hooks.artifacts.clone(),
        "entropy" => hooks.entropy.clone(),
        _ => None,
    }
}

/// Fixed proxy operations are classified by their required source grant.
pub(crate) fn mcp_proxy_feature(method: &str) -> Option<&'static str> {
    Some(match method {
        "resources/list" | "resources/templates/list" | "resources/read" => "resources",
        "resources/directory/read" | "skills/list" | "skills/get" => "skills",
        "prompts/list" | "prompts/get" => "prompts",
        "completion/complete" => "completions",
        "tools/list" | "tools/call" => "direct_tools",
        "tasks/get" | "tasks/update" | "tasks/cancel" => "tasks",
        "events/list" | "events/poll" => "events",
        "events/stream" => "event_streams",
        "events/subscribe" | "events/unsubscribe" | "notifications/events/webhook" => "event_webhooks",
        "subscriptions/listen" | "resources/subscribe" | "resources/unsubscribe" => "subscriptions",
        "notifications/progress" => "progress",
        "logging/setLevel" | "notifications/message" => "logging",
        "roots/list" | "notifications/roots/list_changed" => "roots",
        "sampling/createMessage" => "sampling",
        "elicitation/create" => "elicitation",
        _ => return None,
    })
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
        let classified = match key {
            "runtime" => matches!(
                operation,
                "loadHeap"
                    | "saveHeap"
                    | "readSession"
                    | "appendSession"
                    | "setTags"
                    | "pushMount"
                    | "getTags"
                    | "deleteTags"
                    | "queryTags"
                    | "listSessions"
            ),
            "tcp" => matches!(
                operation,
                "listen"
                    | "accept"
                    | "connect"
                    | "read"
                    | "write"
                    | "shutdown"
                    | "close_stream"
                    | "close_listener"
                    | "reset"
            ),
            "udp" => matches!(operation, "bind" | "send" | "receive" | "close"),
            "websocket" => matches!(operation, "send" | "receive" | "close" | "drop" | "connect"),
            "http2" => matches!(
                operation,
                "send_data"
                    | "response"
                    | "read"
                    | "cancel_stream"
                    | "drop_stream"
                    | "ping"
                    | "close_session"
            ),
            "filesystem" => matches!(operation, "writeChunk" | "closeWriteStream"),
            "modules" => operation == "readFile",
            "timers" => operation == "sleep",
            "wasm" => operation == "load",
            "oauth" => matches!(operation, "client_credentials" | "refresh_token"),
            "console" => operation == "write",
            "entropy" => matches!(operation, "get_random_values" | "random_uuid"),
            "artifacts" => matches!(operation, "write" | "list" | "meta" | "read"),
            "mcp_tools" => matches!(operation, "list_servers" | "list_tools"),
            "mcp_proxy" => mcp_proxy_feature(operation).is_some(),
            _ => false,
        };
        if !classified {
            return Err(JsErrorBox::generic(format!(
                "unclassified operation {key}.{operation}"
            )));
        }
        let chain = chain.ok_or_else(|| {
            JsErrorBox::generic(format!(
                "{key}.{operation} denied because no pre-hook approved the operation"
            ))
        })?;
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
        return Err(JsErrorBox::generic(format!(
            "{key}.{} denied because no pre-hook approved the operation",
            input["operation"].as_str().unwrap_or("unknown")
        )));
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
    async fn fixed_operations_require_a_decision_per_attempt() {
        for (key, operations) in [
            ("websocket", "connect send receive close drop"),
            (
                "http2",
                "send_data response read cancel_stream drop_stream ping close_session",
            ),
            (
                "tcp",
                "listen accept connect read write shutdown close_stream close_listener reset",
            ),
            ("udp", "bind send receive close"),
            ("console", "write"),
            ("timers", "sleep"),
            ("artifacts", "list read meta write"),
            ("wasm", "load"),
            ("entropy", "get_random_values random_uuid"),
            ("mcp_tools", "list_servers list_tools"),
            (
                "mcp_proxy",
                concat!(
                    "resources/list resources/templates/list resources/read resources/directory/read ",
                    "skills/list skills/get prompts/list prompts/get completion/complete ",
                    "subscriptions/listen resources/subscribe resources/unsubscribe notifications/progress elicitation/create tools/list tools/call ",
                    "tasks/get tasks/update tasks/cancel events/list events/poll events/stream ",
                    "events/subscribe events/unsubscribe notifications/events/webhook ",
                    "logging/setLevel notifications/message roots/list notifications/roots/list_changed sampling/createMessage",
                ),
            ),
            ("filesystem", "writeChunk closeWriteStream"),
            ("modules", "readFile"),
            (
                "runtime",
                "loadHeap saveHeap readSession appendSession setTags pushMount getTags deleteTags queryTags listSessions",
            ),
        ] {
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
            for op in operations.split_whitespace() {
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
