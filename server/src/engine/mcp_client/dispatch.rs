//! Shared tool authorization. Keep the effective input through completion so
//! post hooks see exactly the request approved by the last pre hook.

use crate::engine::hooks::{HookChain, PostOutcome, PreOutcome, StackExecutor, verify_operation};
use rmcp::model::JsonObject;
use serde_json::{Value, json};
use std::sync::Arc;

use super::McpToolProvider;

#[derive(serde::Deserialize)]
pub(crate) struct EffectiveCall {
    pub server: String,
    pub tool: String,
    pub arguments: Option<JsonObject>,
}

fn input(server: &str, tool: &str, arguments: Option<JsonObject>) -> Value {
    json!({"operation":"mcp_call_tool", "server":server, "tool":tool, "arguments":arguments})
}

fn decode(value: Value) -> Result<EffectiveCall, String> {
    verify_operation(&value, "mcp_call_tool", "mcp.callTool")?;
    serde_json::from_value(value).map_err(|e| format!("mcp.callTool: invalid effective input: {e}"))
}

pub(crate) struct AuthorizedCall {
    pub request: EffectiveCall,
    hooks: Arc<HookChain>,
    effective: Value,
}

impl AuthorizedCall {
    pub(crate) async fn prepare(
        hooks: Arc<HookChain>,
        server: &str,
        tool: &str,
        arguments: Option<JsonObject>,
    ) -> Result<Self, String> {
        let input = input(server, tool, arguments);
        let effective = if hooks.has_stack() {
            // Direct calls require one real execution. Gate mode allows
            // argument rewrites while excluding retries and synthetic output.
            hooks.run_stack_gate(input, |_| Ok(())).await?
        } else {
            match hooks.run_pre(input).await? {
                PreOutcome::Allow(v) => v,
                PreOutcome::Deny(reason) => {
                    return Err(format!(
                        "mcp.callTool {reason}: {server}.{tool} is not allowed"
                    ));
                }
            }
        };
        let request = decode(effective.clone())?;
        Ok(Self {
            request,
            hooks,
            effective,
        })
    }

    pub(crate) async fn finish(self, result: Value) -> Result<Value, String> {
        if !self.hooks.has_post() {
            return Ok(result);
        }
        match self.hooks.run_post(&self.effective, result).await? {
            PostOutcome::Allow(value) => Ok(value),
            PostOutcome::Deny(reason) => Err(format!(
                "mcp.callTool result {reason}: {}.{}",
                self.request.server, self.request.tool
            )),
        }
    }
}

pub(super) async fn guest(
    provider: McpToolProvider,
    hooks: Arc<HookChain>,
    server: &str,
    tool: &str,
    arguments: Option<JsonObject>,
) -> Result<Value, String> {
    // JS intentionally supports the existing full middleware contract.
    if hooks.has_stack() {
        let executor: StackExecutor = Arc::new(move |value| {
            let provider = provider.clone();
            Box::pin(async move {
                let call = decode(value)?;
                provider
                    .call_tool(&call.server, &call.tool, call.arguments)
                    .await
            })
        });
        return hooks
            .run_stack_full(input(server, tool, arguments), |_| Ok(()), executor)
            .await;
    }
    let mut call = AuthorizedCall::prepare(hooks, server, tool, arguments).await?;
    let request = &mut call.request;
    let result = provider
        .call_tool(&request.server, &request.tool, request.arguments.take())
        .await?;
    call.finish(result).await
}
