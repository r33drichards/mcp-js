//! Thread-safe runtime handles. Engine selection happens at construction.
use crate::{Config, QuickJs};
use async_trait::async_trait;
use futures::{channel::oneshot, executor::block_on};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::{Arc, mpsc};

/// Host errors. A guest exception is part of the returned execution report.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error("{0}")]
    Configuration(String),
    #[error("{0}")]
    Operation(String),
}

fn failure(error: impl ToString) -> RuntimeError {
    RuntimeError::Operation(error.to_string())
}

/// MCP tool descriptor. The schema stays structured until an FFI boundary.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ToolDefinition {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub input_schema: Value,
}

/// Implement this interface to provide an engine to Rust and UniFFI callers.
/// Methods return MCP descriptors and complete CallToolResult objects.
#[async_trait]
pub trait Backend: Send + Sync {
    /// Reject blocking calls on an executor owned by the backend.
    fn check_blocking(&self) -> Result<(), RuntimeError> {
        Ok(())
    }
    async fn list(&self) -> Result<Vec<ToolDefinition>, RuntimeError>;
    async fn call(&self, name: &str, arguments: Value) -> Result<Value, RuntimeError>;
}

/// Clones share one caller's runtime. Construct a new handle for another caller.
#[derive(Clone)]
pub struct Runtime {
    backend: Arc<dyn Backend>,
}

impl Runtime {
    pub fn new(backend: impl Backend + 'static) -> Self {
        Self {
            backend: Arc::new(backend),
        }
    }

    /// Create one isolated QuickJS worker with explicit host settings.
    pub fn quickjs(config: Config) -> Result<Self, RuntimeError> {
        Worker::start(move || QuickJs::new(config)).map(Self::new)
    }

    /// Use a trusted host's existing tool catalog and dispatcher.
    #[cfg(feature = "network")]
    pub fn with_tools(
        config: Config,
        host: Arc<dyn crate::ToolHost>,
    ) -> Result<Self, RuntimeError> {
        Worker::start(move || QuickJs::with_tools(config, host)).map(Self::new)
    }

    fn wait<T>(
        &self,
        request: impl Future<Output = Result<T, RuntimeError>>,
    ) -> Result<T, RuntimeError> {
        self.backend.check_blocking()?;
        // Nested futures executors panic instead of returning an error.
        drop(
            futures::executor::enter()
                .map_err(|_| failure("Use the asynchronous tool methods inside an executor"))?,
        );
        block_on(request)
    }

    pub fn list_tools(&self) -> Result<Vec<ToolDefinition>, RuntimeError> {
        self.wait(self.list_tools_async())
    }

    pub async fn list_tools_async(&self) -> Result<Vec<ToolDefinition>, RuntimeError> {
        self.backend.list().await
    }

    /// Execute one tool with an object of MCP arguments.
    pub fn call_tool(&self, name: &str, arguments: Value) -> Result<Value, RuntimeError> {
        self.wait(self.call_tool_async(name, arguments))
    }

    /// Await the complete MCP result, including media and structured content.
    pub async fn call_tool_async(
        &self,
        name: &str,
        arguments: Value,
    ) -> Result<Value, RuntimeError> {
        if !arguments.is_object() {
            return Err(failure("Tool arguments must be a JSON object"));
        }
        self.backend.call(name, arguments).await
    }
}

// A worker never transfers QuickJS values across threads. Dropping the last
// handle closes the queue. A canceled queued request must not cause I/O.
type Work = Box<dyn FnOnce(&QuickJs) + Send>;
struct Worker(mpsc::SyncSender<Work>);

impl Worker {
    fn start(
        create: impl FnOnce() -> Result<QuickJs, String> + Send + 'static,
    ) -> Result<Self, RuntimeError> {
        let (tx, requests) = mpsc::sync_channel::<Work>(8);
        let (initialized, ready) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("mcp-js-quickjs".into())
            .stack_size(4 * 1024 * 1024)
            .spawn(move || {
                let engine = create();
                let _ = initialized.send(engine.as_ref().map(|_| ()).map_err(Clone::clone));
                if let Ok(engine) = engine {
                    for request in requests {
                        request(&engine);
                    }
                }
            })
            .map_err(failure)?;
        ready
            .recv()
            .map_err(failure)?
            .map_err(RuntimeError::Configuration)?;
        Ok(Self(tx))
    }

    async fn request<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&QuickJs) -> Result<T, RuntimeError> + Send + 'static,
    ) -> Result<T, RuntimeError> {
        let (send, response) = oneshot::channel();
        self.0
            .try_send(Box::new(move |engine| {
                if !send.is_canceled() {
                    let _ = send.send(operation(engine));
                }
            }))
            .map_err(|error| match error {
                mpsc::TrySendError::Full(_) => failure("QuickJS queue is full"),
                mpsc::TrySendError::Disconnected(_) => failure("QuickJS worker stopped"),
            })?;
        response.await.map_err(failure)?
    }
}

#[async_trait]
impl Backend for Worker {
    async fn list(&self) -> Result<Vec<ToolDefinition>, RuntimeError> {
        self.request(|engine| {
            engine
                .list_tools()
                .map_err(failure)?
                .into_iter()
                .map(|tool| serde_json::from_value(tool).map_err(failure))
                .collect()
        })
        .await
    }
    async fn call(&self, name: &str, arguments: Value) -> Result<Value, RuntimeError> {
        let name = name.to_owned();
        self.request(move |engine| engine.call_tool(&name, arguments).map_err(failure))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;

    #[test]
    fn cancel_before_dispatch_skips_the_operation_and_a_full_queue_fails_fast() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let worker = Worker(sender);
        let request =
            worker.request(|_| -> Result<(), RuntimeError> { panic!("canceled request ran") });
        assert!(request.now_or_never().is_none());
        let full = block_on(worker.request(|_| Ok(()))).unwrap_err();
        assert!(full.to_string().contains("full"));
        let engine = QuickJs::new(Default::default()).unwrap();
        receiver.try_recv().unwrap()(&engine);
        drop(receiver);
        let stopped = block_on(worker.request(|_| Ok(()))).unwrap_err();
        assert!(stopped.to_string().contains("stopped"));
    }
}
