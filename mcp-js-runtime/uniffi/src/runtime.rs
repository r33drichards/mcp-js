//! The foreign language boundary adapts the ordinary Rust API. The V8
//! bundle compiles this same adapter in the native server's UniFFI namespace.
use super::ToolDefinition;
use mcp_js_runtime::{Config, Runtime, RuntimeError};
use std::sync::Arc;

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum EmbeddedError {
    #[error("{message}")]
    Configuration { message: String },
    #[error("{message}")]
    Operation { message: String },
}

/// Settings belong to this handle. Server endpoints and credentials are
/// operator input, never arguments supplied by a model or JavaScript guest.
#[derive(Default, Clone, uniffi::Record)]
pub struct QuickJsConfig {
    #[uniffi(default = None)]
    pub policy: Option<String>,
    #[uniffi(default = None)]
    pub servers: Option<String>,
    #[uniffi(default = None)]
    pub init_script: Option<String>,
    #[uniffi(default = None)]
    pub pre_run_script: Option<String>,
}

type Result<T> = std::result::Result<T, EmbeddedError>;

impl From<RuntimeError> for EmbeddedError {
    fn from(value: RuntimeError) -> Self {
        match value {
            RuntimeError::Configuration(message) => Self::Configuration { message },
            RuntimeError::Operation(message) => Self::Operation { message },
        }
    }
}

fn catalog(tools: Vec<mcp_js_runtime::ToolDefinition>) -> Vec<ToolDefinition> {
    tools
        .into_iter()
        .map(|tool| ToolDefinition {
            name: tool.name,
            description: tool.description,
            input_schema_json: tool.input_schema.to_string(),
        })
        .collect()
}

fn arguments(input: &str) -> Result<serde_json::Value> {
    if input.len() > 256 * 1024 {
        return Err(EmbeddedError::Operation {
            message: "Tool arguments exceed 256 KiB".into(),
        });
    }
    serde_json::from_str(input).map_err(|e| EmbeddedError::Operation {
        message: e.to_string(),
    })
}

/// One caller's MCP tool catalog and invocation service.
#[derive(uniffi::Object)]
pub struct EmbeddedRuntime(Runtime);

impl EmbeddedRuntime {
    /// Expose any configured Rust runtime through the same exported methods.
    pub fn new(runtime: Runtime) -> Arc<Self> {
        Arc::new(Self(runtime))
    }
}

#[uniffi::export]
impl EmbeddedRuntime {
    #[uniffi::constructor]
    pub fn quickjs(config: QuickJsConfig) -> Result<Arc<Self>> {
        Ok(Self::new(Runtime::quickjs(Config {
            policy: config.policy,
            servers: config.servers,
            init_script: config.init_script,
            pre_run_script: config.pre_run_script,
            ..Default::default()
        })?))
    }

    pub fn list_tools(&self) -> Result<Vec<ToolDefinition>> {
        Ok(catalog(self.0.list_tools()?))
    }

    pub async fn list_tools_async(&self) -> Result<Vec<ToolDefinition>> {
        Ok(catalog(self.0.list_tools_async().await?))
    }

    /// Returns the entire MCP CallToolResult as JSON, including media blocks.
    pub fn call_tool(&self, name: String, arguments_json: String) -> Result<String> {
        Ok(self
            .0
            .call_tool(&name, arguments(&arguments_json)?)?
            .to_string())
    }

    pub async fn call_tool_async(&self, name: String, arguments_json: String) -> Result<String> {
        Ok(self
            .0
            .call_tool_async(&name, arguments(&arguments_json)?)
            .await?
            .to_string())
    }
}
