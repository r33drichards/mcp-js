//! One API for Rust callers and foreign bindings. This module is also
//! compiled in the native server's UniFFI namespace to retain its ABI.
use super::ToolDefinition;
use async_trait::async_trait;
use futures::{channel::oneshot, executor::block_on};
use mcp_js::QuickJs;
use std::sync::{Arc, mpsc};

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum EmbeddedError {
    #[error("{message}")]
    Configuration { message: String },
    #[error("{message}")]
    Operation { message: String },
}

type Result<T> = std::result::Result<T, EmbeddedError>;

fn failure(error: impl ToString) -> EmbeddedError {
    EmbeddedError::Operation {
        message: error.to_string(),
    }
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

#[async_trait]
pub(crate) trait Backend: Send + Sync {
    fn check_blocking(&self) -> Result<()> {
        Ok(())
    }
    async fn list(&self) -> Result<Vec<ToolDefinition>>;
    async fn call(&self, name: String, arguments: String) -> Result<String>;
}

/// One caller's MCP tool catalog and invocation service.
#[derive(uniffi::Object)]
pub struct EmbeddedRuntime {
    backend: Box<dyn Backend>,
}

impl EmbeddedRuntime {
    fn wait<T>(&self, request: impl Future<Output = Result<T>>) -> Result<T> {
        self.backend.check_blocking()?;
        // Nested futures executors panic instead of returning an error.
        drop(
            futures::executor::enter()
                .map_err(|_| failure("Use the asynchronous tool methods inside an executor"))?,
        );
        block_on(request)
    }

    pub(crate) fn new(backend: impl Backend + 'static) -> Arc<Self> {
        Arc::new(Self {
            backend: Box::new(backend),
        })
    }
}

#[uniffi::export]
impl EmbeddedRuntime {
    #[uniffi::constructor]
    pub fn quickjs(config: QuickJsConfig) -> Result<Arc<Self>> {
        Ok(Self::new(Worker::start(config)?))
    }

    pub fn list_tools(&self) -> Result<Vec<ToolDefinition>> {
        self.wait(self.list_tools_async())
    }

    pub async fn list_tools_async(&self) -> Result<Vec<ToolDefinition>> {
        self.backend.list().await
    }

    /// Returns the entire MCP CallToolResult as JSON, including media blocks.
    pub fn call_tool(&self, name: String, arguments_json: String) -> Result<String> {
        self.wait(self.call_tool_async(name, arguments_json))
    }

    pub async fn call_tool_async(&self, name: String, arguments_json: String) -> Result<String> {
        self.backend.call(name, arguments_json).await
    }
}

// A worker never transfers QuickJS values across threads. Dropping the last
// handle closes the queue. A canceled queued request must not cause I/O.
type Work = Box<dyn FnOnce(&QuickJs) + Send>;
struct Worker(mpsc::SyncSender<Work>);

impl Worker {
    fn start(config: QuickJsConfig) -> Result<Self> {
        let (tx, requests) = mpsc::sync_channel::<Work>(8);
        let (initialized, ready) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("mcp-js-quickjs".into())
            .stack_size(4 * 1024 * 1024)
            .spawn(move || {
                let engine = QuickJs::new(mcp_js::Config {
                    policy: config.policy,
                    servers: config.servers,
                    init_script: config.init_script,
                    pre_run_script: config.pre_run_script,
                    ..Default::default()
                });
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
            .map_err(|message| EmbeddedError::Configuration { message })?;
        Ok(Self(tx))
    }

    async fn request<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&QuickJs) -> Result<T> + Send + 'static,
    ) -> Result<T> {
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
    async fn list(&self) -> Result<Vec<ToolDefinition>> {
        self.request(|engine| {
            engine
                .list_tools()
                .map_err(failure)?
                .into_iter()
                .map(|tool| {
                    Ok(ToolDefinition {
                        name: tool["name"]
                            .as_str()
                            .ok_or_else(|| failure("Missing tool name"))?
                            .to_owned(),
                        description: tool["description"].as_str().map(str::to_owned),
                        input_schema_json: tool["inputSchema"].to_string(),
                    })
                })
                .collect()
        })
        .await
    }

    async fn call(&self, name: String, arguments: String) -> Result<String> {
        if arguments.len() > 256 * 1024 || name.len() > 256 {
            return Err(failure("Tool request exceeds the embedded limit"));
        }
        self.request(move |engine| {
            let args = serde_json::from_str(&arguments).map_err(failure)?;
            let result = engine.call_tool(&name, args).map_err(failure)?;
            Ok(result.to_string())
        })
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
        let request = worker.request(|_| -> Result<()> { panic!("canceled request ran") });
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
