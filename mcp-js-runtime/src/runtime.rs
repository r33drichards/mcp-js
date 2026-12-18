//! Thread-safe runtime handles. Engine selection happens at construction.
#[cfg(feature = "network")]
use crate::{
    BlobStorage, ExecutionDetails, ExecutionOutput, ExecutionRequest, ExecutionService,
    ExecutionSummary, MemoryHeapStorage, Observation, OutputQuery, Submit, ToolHost,
    embedded::Settings,
    executions::interactive::{Resources, operation},
};
use crate::{Config, QuickJs};
use async_trait::async_trait;
use futures::{channel::oneshot, executor::block_on};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::{Arc, mpsc};
#[cfg(feature = "network")]
use std::time::Duration;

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
    /// Backends that only publish MCP tools can omit typed execution support.
    #[cfg(feature = "network")]
    fn execution_service(
        &self,
    ) -> Result<&dyn ExecutionService<Error = RuntimeError>, RuntimeError> {
        Err(failure("Execution history unavailable"))
    }
    #[cfg(feature = "network")]
    async fn submit_execution(&self, _request: ExecutionRequest) -> Result<String, RuntimeError> {
        Err(failure("Execution submission unavailable"))
    }
    #[cfg(feature = "network")]
    fn wait_execution(&self, _id: &str, _timeout: Duration) -> Result<Observation, RuntimeError> {
        Err(failure("Execution observation unavailable"))
    }
    #[cfg(feature = "network")]
    fn preempt_execution(&self, _id: &str) -> Result<(), RuntimeError> {
        Err(failure("Execution preemption unavailable"))
    }
    #[cfg(feature = "network")]
    fn cancel_execution(&self, _id: &str) -> Result<(), RuntimeError> {
        Err(failure("Execution cancellation unavailable"))
    }
    #[cfg(feature = "network")]
    fn shutdown_executions(&self) -> Result<(), RuntimeError> {
        Err(failure("Execution shutdown unavailable"))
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
        #[cfg(feature = "network")]
        return Self::quickjs_with_storage(config, Arc::new(MemoryHeapStorage::default()));
        #[cfg(not(feature = "network"))]
        Worker::start(move || QuickJs::new(config)).map(Self::new)
    }

    /// Use a trusted host's existing tool catalog and dispatcher.
    #[cfg(feature = "network")]
    pub fn with_tools(
        config: Config,
        host: Arc<dyn crate::ToolHost>,
    ) -> Result<Self, RuntimeError> {
        Self::open(config, Some(host), Arc::new(MemoryHeapStorage::default()))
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

#[cfg(feature = "network")]
impl Runtime {
    /// Supply a caller-scoped backend supporting immutable writes and bounded
    /// reads. Clones share history. Reopening a store only shares saved heaps.
    pub fn quickjs_with_storage(
        config: Config,
        storage: Arc<dyn BlobStorage>,
    ) -> Result<Self, RuntimeError> {
        Self::open(config, None, storage)
    }

    fn open(
        config: Config,
        host: Option<Arc<dyn ToolHost>>,
        storage: Arc<dyn BlobStorage>,
    ) -> Result<Self, RuntimeError> {
        let settings = Settings::for_host(config, host).map_err(RuntimeError::Configuration)?;
        let resources = Resources::new(settings, storage);
        let shared = resources.clone();
        let tools = Worker::start(move || QuickJs::from_service(shared.service()))?;
        Ok(Self::new(Embedded { tools, resources }))
    }

    pub fn submit_execution(&self, request: ExecutionRequest) -> Result<String, RuntimeError> {
        self.wait(self.submit_execution_async(request))
    }

    pub async fn submit_execution_async(
        &self,
        request: ExecutionRequest,
    ) -> Result<String, RuntimeError> {
        self.submit(request).await
    }

    pub fn list_executions(&self) -> Result<Vec<ExecutionSummary>, RuntimeError> {
        self.execution_summaries()
    }

    pub fn get_execution(&self, id: &str) -> Result<ExecutionDetails, RuntimeError> {
        self.execution_info(id)
    }

    pub fn get_execution_output(
        &self,
        id: &str,
        query: OutputQuery,
    ) -> Result<ExecutionOutput, RuntimeError> {
        self.execution_output(id, query)
    }

    /// Blocking, incremental observation. Run on a blocking thread when using
    /// an asynchronous host. A timeout leaves the execution running.
    pub fn wait_execution(&self, id: &str, timeout: Duration) -> Result<Observation, RuntimeError> {
        self.backend.check_blocking()?;
        self.backend.wait_execution(id, timeout)
    }

    /// End a wait without interrupting JavaScript or pending host operations.
    pub fn preempt_execution(&self, id: &str) -> Result<(), RuntimeError> {
        self.backend.preempt_execution(id)
    }

    /// Request cancellation. A waiter still receives the terminal outcome.
    pub fn cancel_execution(&self, id: &str) -> Result<(), RuntimeError> {
        self.backend.cancel_execution(id)
    }

    pub fn shutdown_executions(&self) -> Result<(), RuntimeError> {
        self.backend.shutdown_executions()
    }
}

#[cfg(feature = "network")]
impl ExecutionService for Runtime {
    type Error = RuntimeError;
    fn execution_summaries(&self) -> Result<Vec<ExecutionSummary>, RuntimeError> {
        self.backend.execution_service()?.execution_summaries()
    }
    fn execution_info(&self, id: &str) -> Result<ExecutionDetails, RuntimeError> {
        self.backend.execution_service()?.execution_info(id)
    }
    fn execution_output(
        &self,
        id: &str,
        query: OutputQuery,
    ) -> Result<ExecutionOutput, RuntimeError> {
        self.backend
            .execution_service()?
            .execution_output(id, query)
    }
}

#[cfg(feature = "network")]
impl Submit<ExecutionRequest> for Runtime {
    type Receipt = String;
    type SubmitError = RuntimeError;
    async fn submit(&self, request: ExecutionRequest) -> Result<String, RuntimeError> {
        self.backend.submit_execution(request).await
    }
}

#[cfg(feature = "network")]
struct Embedded {
    tools: Worker,
    resources: Resources,
}

#[cfg(feature = "network")]
impl Drop for Embedded {
    fn drop(&mut self) {
        self.resources.shutdown();
    }
}

#[cfg(feature = "network")]
impl ExecutionService for Embedded {
    type Error = RuntimeError;
    fn execution_summaries(&self) -> Result<Vec<ExecutionSummary>, RuntimeError> {
        self.resources
            .service()
            .execution_summaries()
            .map_err(operation)
    }
    fn execution_info(&self, id: &str) -> Result<ExecutionDetails, RuntimeError> {
        self.resources
            .service()
            .execution_info(id)
            .map_err(operation)
    }
    fn execution_output(
        &self,
        id: &str,
        query: OutputQuery,
    ) -> Result<ExecutionOutput, RuntimeError> {
        self.resources
            .service()
            .execution_output(id, query)
            .map_err(operation)
    }
}

#[cfg(feature = "network")]
#[async_trait]
impl Backend for Embedded {
    async fn list(&self) -> Result<Vec<ToolDefinition>, RuntimeError> {
        self.tools.list().await
    }
    async fn call(&self, name: &str, args: Value) -> Result<Value, RuntimeError> {
        self.tools.call(name, args).await
    }
    fn execution_service(
        &self,
    ) -> Result<&dyn ExecutionService<Error = RuntimeError>, RuntimeError> {
        Ok(self)
    }
    async fn submit_execution(&self, request: ExecutionRequest) -> Result<String, RuntimeError> {
        self.resources.start(request)
    }
    fn wait_execution(&self, id: &str, timeout: Duration) -> Result<Observation, RuntimeError> {
        Ok(self.resources.wait(id, timeout))
    }
    fn preempt_execution(&self, id: &str) -> Result<(), RuntimeError> {
        self.resources.preempt(id);
        Ok(())
    }
    fn cancel_execution(&self, id: &str) -> Result<(), RuntimeError> {
        self.resources.cancel(id)
    }
    fn shutdown_executions(&self) -> Result<(), RuntimeError> {
        self.resources.shutdown();
        Ok(())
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
