//! Supply the existing engine to the same Rust and UniFFI hosts as QuickJS.
use super::{EmbeddedRuntime, Engine};
use async_trait::async_trait;
use mcp_js_runtime::{Backend, Runtime, RuntimeError, ToolDefinition};
use serde_json::Value;
use std::sync::Arc;

#[uniffi::export]
impl EmbeddedRuntime {
    /// Reuse the host's configured engine, including its policies and connections.
    #[uniffi::constructor]
    pub fn v8(engine: Arc<Engine>) -> Arc<Self> {
        Self::new(engine.as_runtime())
    }
}

struct V8(Arc<Engine>);

impl Engine {
    /// Adapt this engine to the engine-independent Rust interface.
    pub fn as_runtime(self: &Arc<Self>) -> Runtime {
        Runtime::new(V8(self.clone()))
    }
}

fn operation(error: impl ToString) -> RuntimeError {
    RuntimeError::Operation(error.to_string())
}

#[async_trait]
impl Backend for V8 {
    fn check_blocking(&self) -> Result<(), RuntimeError> {
        match tokio::runtime::Handle::try_current() {
            Ok(_) => Err(operation("Use the asynchronous tool methods inside Tokio")),
            Err(_) => Ok(()),
        }
    }

    async fn list(&self) -> Result<Vec<ToolDefinition>, RuntimeError> {
        self.0
            .list_tools_async()
            .await
            .map_err(operation)?
            .into_iter()
            .map(|tool| {
                Ok(ToolDefinition {
                    name: tool.name,
                    description: tool.description,
                    input_schema: serde_json::from_str(&tool.input_schema_json)
                        .map_err(operation)?,
                })
            })
            .collect()
    }

    async fn call(&self, name: &str, arguments: Value) -> Result<Value, RuntimeError> {
        let result = self
            .0
            .invoke_mcp_tool(name.to_owned(), arguments.to_string())
            .await
            .map_err(operation)?;
        serde_json::to_value(result).map_err(operation)
    }
}
