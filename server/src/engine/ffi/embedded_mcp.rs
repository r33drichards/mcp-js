//! In-process hosts share the server's managed connections, catalog, policy
//! checks and no-replay dispatcher. A foreign call has its own transport
//! identity. Only host configuration can introduce a source or credential.
use super::{
    Engine, RuntimeBootstrap, RuntimeError, ToolCallRequest, ToolDefinition, parse_json_object,
};
use crate::engine::mcp_client::{
    McpClientManager, McpServerAuth, McpServerConfig, McpServerTransport, StubConfig,
};
use crate::mcp_dispatch::ToolResponse;
use crate::mcp_proxy::{Caller, JS_CALLER, Router, tools};
use async_trait::async_trait;
use rmcp::model::{CallToolRequestParams, CallToolResponse, CallToolResult, Tool};
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;
use std::time::Duration;

// Keep the foreign-host schema strict. In particular, never silently drop
// misspelled credentials or restrictions on an operator's source.
#[derive(Deserialize)]
#[serde(tag = "transport", rename_all = "lowercase", deny_unknown_fields)]
enum Source {
    Http {
        name: String,
        url: String,
        bearer_token: Option<String>,
    },
    Stdio {
        name: String,
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: HashMap<String, String>,
    },
}

fn invalid() -> RuntimeError {
    RuntimeError::InvalidConfig {
        message: "Expected a nonempty array of named HTTP or stdio MCP servers".into(),
    }
}

impl Source {
    fn config(self) -> Result<McpServerConfig, RuntimeError> {
        let config = match self {
            Self::Http {
                name,
                url,
                bearer_token,
            } => {
                let endpoint = url::Url::parse(&url).map_err(|_| invalid())?;
                if !matches!(endpoint.scheme(), "http" | "https")
                    || !endpoint.has_host()
                    || !endpoint.username().is_empty()
                    || endpoint.password().is_some()
                    || endpoint.fragment().is_some()
                {
                    return Err(invalid());
                }
                McpServerConfig {
                    name,
                    transport: McpServerTransport::Http { url },
                    auth: bearer_token.map(|token| McpServerAuth::EmbeddedBearer { token }),
                }
            }
            Self::Stdio {
                name,
                command,
                args,
                env,
            } => McpServerConfig {
                name,
                transport: McpServerTransport::Stdio { command, args, env },
                auth: None,
            },
        };
        if !crate::bootstrap::valid_alias(&config.name) || config.name.len() > 125 {
            return Err(invalid());
        }
        config.validate_for_connection().map_err(|_| invalid())?;
        Ok(config)
    }
}

pub(super) fn sources(input: &str) -> Result<Vec<McpServerConfig>, RuntimeError> {
    let sources = serde_json::from_str::<Vec<Source>>(input).map_err(|_| invalid())?;
    if sources.is_empty() {
        return Err(invalid());
    }
    sources.into_iter().map(Source::config).collect()
}

pub(super) async fn connect(
    bootstrap: RuntimeBootstrap,
    servers: Vec<McpServerConfig>,
) -> Result<RuntimeBootstrap, RuntimeError> {
    let stubs = StubConfig {
        enabled: false,
        ..Default::default()
    };
    tokio::time::timeout(
        Duration::from_secs(30),
        bootstrap.with_upstream_mcp_config(servers, stubs),
    )
    .await
    .map_err(|_| RuntimeError::Initialization {
        message: "Timed out connecting embedded MCP servers".into(),
    })?
}

fn failed(error: rmcp::ErrorData) -> RuntimeError {
    RuntimeError::ToolCall {
        message: error.message.into_owned(),
    }
}

// The existing Engine API returns local JSON bodies, whereas an MCP host
// needs the envelope. Never wrap a forwarded result inside a text block.
pub(super) trait Reply: Send {
    fn json(self: Box<Self>) -> Result<Value, RuntimeError>;
    fn mcp(self: Box<Self>) -> Result<CallToolResult, RuntimeError>;
}

impl Reply for ToolResponse {
    fn json(self: Box<Self>) -> Result<Value, RuntimeError> {
        Ok(self.json)
    }

    fn mcp(self: Box<Self>) -> Result<CallToolResult, RuntimeError> {
        crate::mcp::tool_result(*self).map_err(failed)
    }
}

impl Reply for CallToolResult {
    fn json(self: Box<Self>) -> Result<Value, RuntimeError> {
        serde_json::to_value(*self).map_err(|error| RuntimeError::ToolCall {
            message: error.to_string(),
        })
    }

    fn mcp(self: Box<Self>) -> Result<CallToolResult, RuntimeError> {
        Ok(*self)
    }
}

#[async_trait]
trait Provider: Sync {
    fn accepts(&self, name: &str) -> bool;
    async fn catalog(&self, engine: &Engine) -> Result<Vec<Tool>, RuntimeError>;
    async fn call(
        &self,
        engine: &Engine,
        request: ToolCallRequest,
    ) -> Result<Box<dyn Reply>, RuntimeError>;
}

struct Local;

#[async_trait]
impl Provider for Local {
    fn accepts(&self, _: &str) -> bool {
        true
    }

    async fn catalog(&self, engine: &Engine) -> Result<Vec<Tool>, RuntimeError> {
        Ok(engine.mcp_tools())
    }

    async fn call(
        &self,
        engine: &Engine,
        request: ToolCallRequest,
    ) -> Result<Box<dyn Reply>, RuntimeError> {
        let result = JS_CALLER
            .scope(Caller::embedded(), engine.invoke_tool_response(request))
            .await?;
        Ok(Box::new(result))
    }
}

#[async_trait]
impl Provider for McpClientManager {
    fn accepts(&self, name: &str) -> bool {
        name.split_once("__")
            .is_some_and(|(alias, _)| self.proxy().enabled(alias, "direct_tools"))
    }

    async fn catalog(&self, engine: &Engine) -> Result<Vec<Tool>, RuntimeError> {
        engine.ensure_running()?;
        let router = Router::embedded(self);
        let result = tools::list_routed(engine, &router, engine.mcp_tools())
            .await
            .map_err(failed)?;
        Ok(result.tools)
    }

    async fn call(
        &self,
        engine: &Engine,
        request: ToolCallRequest,
    ) -> Result<Box<dyn Reply>, RuntimeError> {
        if request.host_tools.is_some() {
            return Err(RuntimeError::InvalidConfig {
                message: "Host tools can only be attached to run_js".into(),
            });
        }
        let _guard = engine.shutdown_lock.lock().await;
        engine.ensure_running()?;
        let (alias, name) = request
            .name
            .split_once("__")
            .ok_or_else(|| failed(crate::mcp_proxy::unavailable()))?;
        let arguments = parse_json_object("arguments_json", &request.arguments_json)?;
        let mut params = CallToolRequestParams::new(request.name.clone());
        params.arguments = arguments.as_object().cloned();
        let router = Router::embedded(self);
        let response = tools::invoke(engine, &router, alias, name, &params)
            .await
            .map_err(failed)?;
        match response {
            CallToolResponse::Complete(result) => Ok(Box::new(result)),
            _ => Err(RuntimeError::ToolCall {
                message: "Embedded calls require a completed MCP result".into(),
            }),
        }
    }
}

fn downstream(engine: &Engine) -> Option<&dyn Provider> {
    engine
        .mcp_client_manager
        .as_deref()
        .filter(|manager| {
            manager
                .proxy()
                .servers()
                .any(|alias| manager.proxy().enabled(alias, "direct_tools"))
        })
        .map(|manager| manager as &dyn Provider)
}

pub(super) async fn invoke(
    engine: &Engine,
    request: ToolCallRequest,
) -> Result<Box<dyn Reply>, RuntimeError> {
    let provider = downstream(engine)
        .filter(|provider| provider.accepts(&request.name))
        .unwrap_or(&Local);
    provider.call(engine, request).await
}

fn definitions(tools: Vec<Tool>) -> Result<Vec<ToolDefinition>, RuntimeError> {
    tools
        .into_iter()
        .map(|tool| {
            let input_schema_json =
                serde_json::to_string(tool.input_schema.as_ref()).map_err(|error| {
                    RuntimeError::Initialization {
                        message: format!("failed to serialize schema for '{}': {error}", tool.name),
                    }
                })?;
            Ok(ToolDefinition {
                name: tool.name.to_string(),
                description: tool.description.map(|description| description.to_string()),
                input_schema_json,
            })
        })
        .collect()
}

pub(super) async fn catalog(engine: &Engine) -> Result<Vec<ToolDefinition>, RuntimeError> {
    definitions(downstream(engine).unwrap_or(&Local).catalog(engine).await?)
}

pub(super) fn list(engine: &Engine) -> Result<Vec<ToolDefinition>, RuntimeError> {
    // Preserve the no-runtime synchronous path for ordinary native hosts.
    let Some(provider) = downstream(engine) else {
        return definitions(engine.mcp_tools());
    };
    let runtime = engine
        .tokio_runtime
        .as_ref()
        .ok_or_else(|| RuntimeError::Operation {
            message: "Use list_tools_async to evaluate the MCP catalog on your runtime".into(),
        })?;
    let tools = std::thread::scope(|scope| {
        scope
            .spawn(|| runtime.block_on(provider.catalog(engine)))
            .join()
    })
    .map_err(|_| RuntimeError::Operation {
        message: "MCP catalog worker failed".into(),
    })??;
    definitions(tools)
}
