//! Add the V8 constructor to the same UniFFI object used by WASIX hosts.
use super::{
    Engine, ToolDefinition,
    embedded_runtime::{Backend, EmbeddedError, EmbeddedRuntime},
};
use async_trait::async_trait;
use std::sync::Arc;

#[uniffi::export]
impl EmbeddedRuntime {
    /// Reuse the host's configured engine, including its policies and connections.
    #[uniffi::constructor]
    pub fn v8(engine: Arc<Engine>) -> Arc<Self> {
        Self::new(engine)
    }
}

fn operation(error: impl ToString) -> EmbeddedError {
    EmbeddedError::Operation {
        message: error.to_string(),
    }
}

#[async_trait]
impl Backend for Arc<Engine> {
    fn check_blocking(&self) -> Result<(), EmbeddedError> {
        match tokio::runtime::Handle::try_current() {
            Ok(_) => Err(operation("Use the asynchronous tool methods inside Tokio")),
            Err(_) => Ok(()),
        }
    }

    async fn list(&self) -> Result<Vec<ToolDefinition>, EmbeddedError> {
        self.list_tools_async().await.map_err(operation)
    }

    async fn call(&self, name: String, arguments: String) -> Result<String, EmbeddedError> {
        let result = self
            .invoke_mcp_tool(name, arguments)
            .await
            .map_err(operation)?;
        serde_json::to_string(&result).map_err(operation)
    }
}
