//! Live observation for the existing QuickJS execution service. Each worker
//! borrows the same history, artifact and heap stores as the MCP tool worker.
mod live;

use super::{Error, Executions, Immediate, Record, Settings, heap};
use crate::{
    BlobStorage, RuntimeError, ToolHost, artifact_store, engine,
    history::{History, Memory},
};
pub(crate) use live::Live;
use live::Monitor;
use serde_json::{Value, json};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

/// Inputs for one fresh execution. Limits have the same units and bounds as run_js.
#[derive(Clone, Default)]
pub struct ExecutionRequest {
    pub code: String,
    /// Restore this engine's content ID and save a new branch on success.
    pub heap: Option<String>,
    /// Request a fresh snapshot. V8 with a heap store saves automatically.
    pub snapshot: bool,
    /// A tool catalog, dispatcher and notification sink for this execution.
    pub host: Option<Arc<dyn ExecutionHost>>,
    /// Opaque host correlation ID carried through nested tool calls.
    pub call_id: String,
    pub heap_memory_max_mb: Option<usize>,
    pub execution_timeout_secs: Option<u64>,
}

/// Information a host can retain while waiting on an asynchronous dispatcher.
#[derive(Clone)]
pub struct ExecutionContext {
    pub execution_id: String,
    pub call_id: String,
    pub deadline: Instant,
    /// Shared signal for pending operations. Hosts should only read this flag.
    pub cancelled: Arc<AtomicBool>,
}

impl ExecutionContext {
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub(crate) fn dispatcher(&self, host: Arc<dyn ExecutionHost>) -> Arc<dyn ToolHost> {
        Arc::new(Delegate {
            host,
            id: self.execution_id.clone(),
            call_id: self.call_id.clone(),
            cancelled: self.cancelled.clone(),
        })
    }
}

/// One execution's authorized tool catalog and dispatcher. Calls run on
/// worker threads and may be concurrent. Enforce the deadline and observe cancellation
/// while waiting for I/O or approvals. Do not wait on the calling execution.
pub trait ExecutionHost: Send + Sync {
    fn name(&self) -> &str {
        "host"
    }

    /// Called immediately on the worker, even between waits. Return true
    /// when delivered to suppress the corresponding [Event::Notify].
    fn notify(&self, _message: &str, _context: &ExecutionContext) -> bool {
        false
    }

    /// Per-execution counterpart of [ToolHost::before_http_send].
    fn before_http_send(&self, _context: &ExecutionContext) -> Result<(), String> {
        Ok(())
    }

    fn list_tools(&self, context: &ExecutionContext) -> Result<Vec<Value>, String>;

    fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        context: &ExecutionContext,
    ) -> Result<Value, String>;
}

struct Delegate {
    host: Arc<dyn ExecutionHost>,
    id: String,
    call_id: String,
    cancelled: Arc<AtomicBool>,
}

impl Delegate {
    fn context(&self, deadline: Instant) -> Result<ExecutionContext, String> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err("Execution cancelled".into());
        }
        Ok(ExecutionContext {
            execution_id: self.id.clone(),
            call_id: self.call_id.clone(),
            deadline,
            cancelled: self.cancelled.clone(),
        })
    }
}

impl ToolHost for Delegate {
    fn name(&self) -> &str {
        self.host.name()
    }

    fn before_http_send(&self, deadline: Instant) -> Result<(), String> {
        let context = self.context(deadline)?;
        self.host.before_http_send(&context)?;
        if context.is_cancelled() {
            return Err("Execution cancelled".into());
        }
        Ok(())
    }

    fn list_tools(&self, deadline: Instant) -> Result<Vec<Value>, String> {
        self.host.list_tools(&self.context(deadline)?)
    }

    fn call_tool(&self, name: &str, arguments: Value, deadline: Instant) -> Result<Value, String> {
        self.host
            .call_tool(name, arguments, &self.context(deadline)?)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExecutionStatus {
    Yielded,
    Completed,
    Failed,
    Terminated,
    /// Unknown, already consumed, or discarded by shutdown.
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Event {
    /// A execution.emit() call or a formatted console line without its trailing newline.
    Text(String),
    Notify(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Observation {
    pub status: ExecutionStatus,
    pub output: Vec<Event>,
    pub error: Option<String>,
}

impl Observation {
    pub fn unknown() -> Self {
        Self {
            status: ExecutionStatus::Unknown,
            output: Vec::new(),
            error: None,
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Bounds worker threads even when a cancelled host callback is winding down.
/// Execution records, status and observations all belong to the regular history.
#[derive(Default)]
struct Workers {
    active: usize,
    closed: bool,
}

#[derive(Clone)]
pub(crate) struct Resources {
    settings: Settings,
    history: Arc<Memory>,
    artifacts: Arc<artifact_store::Memory>,
    heaps: Arc<dyn heap::HeapStore>,
    workers: Arc<Mutex<Workers>>,
}

impl Resources {
    pub(crate) fn new(settings: Settings, storage: Arc<dyn BlobStorage>) -> Self {
        Self {
            settings,
            history: Arc::default(),
            artifacts: Arc::default(),
            heaps: heap::external_store(storage),
            workers: Arc::default(),
        }
    }

    pub(crate) fn service(&self) -> Executions {
        Executions {
            settings: Rc::new(self.settings.clone()),
            claims: json!({}),
            owner: [0; 32],
            history: Some(self.history.clone()),
            artifacts: Some(self.artifacts.clone()),
            heaps: Some(self.heaps.clone()),
            #[cfg(feature = "command")]
            queue: None,
        }
    }

    pub(crate) fn start(&self, request: ExecutionRequest) -> Result<String, RuntimeError> {
        if request.code.len() > crate::MAX_REQUEST as usize || request.call_id.len() > 4096 {
            return Err(RuntimeError::Operation(
                "Code or correlation ID exceeds limit".into(),
            ));
        }
        if request.host.is_some()
            && (self.settings.tool_host.is_some()
                || self.settings.config.servers.is_some()
                || self.settings.config.policy.is_none())
        {
            return Err(RuntimeError::Configuration(
                "Per-execution tools require an explicit policy and no other tool source".into(),
            ));
        }
        let mut workers = lock(&self.workers);
        if workers.closed || workers.active >= 8 {
            return Err(RuntimeError::Operation(
                "Execution workers unavailable".into(),
            ));
        }
        let mut row = Record::new([0; 32], "running");
        let id = row.info.execution_id.clone();
        let live = Arc::new(Live::new());
        row.observer = Some(live.clone());
        self.history
            .prepare()
            .and_then(|slot| slot.save(row.clone()))
            .map_err(operation)?;
        let mut resources = self.clone();
        let spawn = std::thread::Builder::new()
            .name("mcp-js-execution".into())
            .stack_size(4 * 1024 * 1024)
            .spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(|| {
                    resources.execute(request, &mut row, live)
                }))
                .unwrap_or_else(|_| Err("Execution worker stopped".into()));
                if let Err(message) = result {
                    row.fail(message);
                }
                resources.publish(row);
                lock(&resources.workers).active -= 1;
            });
        match spawn {
            Ok(_) => {
                workers.active += 1;
                Ok(id)
            }
            Err(e) => {
                self.history.update(&id, |row| {
                    row.fail("Execution worker unavailable".into());
                    row.observer = None;
                });
                Err(RuntimeError::Operation(e.to_string()))
            }
        }
    }

    fn execute(
        &mut self,
        request: ExecutionRequest,
        row: &mut Record,
        live: Arc<Live>,
    ) -> Result<(), String> {
        let delegate = request.host.map(|host| {
            Arc::new(Delegate {
                host,
                id: row.info.execution_id.clone(),
                call_id: request.call_id,
                cancelled: live.cancelled.clone(),
            })
        });
        if let Some(host) = &delegate {
            self.settings.tool_host = Some(host.clone());
        }
        let service = self.service();
        let input = engine::RunJs {
            code: request.code,
            heap: request.heap,
            snapshot: request.snapshot,
            heap_memory_max_mb: request.heap_memory_max_mb,
            execution_timeout_secs: request.execution_timeout_secs,
            #[cfg(feature = "command")]
            wait: None,
        };
        let observer = Rc::new(Monitor {
            live: live.clone(),
            delegate,
        });
        futures::executor::block_on(async {
            let policy = service.policy()?.authorize(input.code_bytes())?;
            let heap = heap::Heap::load(&service, &input, &policy).await?;
            Immediate(heap.map(heap::Heap::boxed))
                .execute(&service, input, policy, Some(row), observer)
                .await
        })
        .map_err(|e| e.message().to_owned())?;
        live.check_output()
    }

    fn publish(&self, finished: Record) {
        let id = finished.info.execution_id.clone();
        self.history.update(&id, |row| {
            // A cancellation committed while the host was busy wins.
            if row.info.completed_at.is_none() {
                *row = finished;
                if let Some(live) = &row.observer {
                    live.finish(&row.info.status, row.info.error.clone());
                }
            }
        });
    }

    fn observer(&self, id: &str) -> Option<Arc<Live>> {
        self.history.find(id).ok()?.observer
    }

    pub(crate) fn wait(&self, id: &str, timeout: Duration) -> Observation {
        let Some(live) = self.observer(id) else {
            return Observation::unknown();
        };
        let result = live.wait(timeout);
        if result.status != ExecutionStatus::Yielded {
            self.history.update(id, |row| row.observer = None);
        }
        result
    }

    pub(crate) fn preempt(&self, id: &str) {
        if let Some(live) = self.observer(id) {
            live.preempt();
        }
    }

    pub(crate) fn cancel(&self, id: &str) -> Result<(), RuntimeError> {
        self.service()
            .read("cancel_execution", id)
            .map_err(operation)?;
        self.history.update(id, Record::cancel);
        Ok(())
    }

    pub(crate) fn shutdown(&self) {
        lock(&self.workers).closed = true;
        self.history.stop_all(Record::cancel);
    }
}

pub(crate) fn operation(e: Error) -> RuntimeError {
    RuntimeError::Operation(e.message().into())
}

impl Record {
    pub(super) fn with_live_console(mut self) -> Self {
        if self.info.completed_at.is_none()
            && let Some(live) = &self.observer
        {
            self.console = live.console_text();
        }
        self
    }

    fn fail(&mut self, message: String) {
        self.info.status = "failed".into();
        self.info.completed_at = Some(jiff::Timestamp::now().to_string());
        self.info.error = Some(message);
        self.info.heap = None;
        if let Some(live) = &self.observer {
            self.console = live.console_text();
        }
    }

    fn cancel(&mut self) {
        if self.info.completed_at.is_none()
            && let Some(live) = &self.observer
        {
            self.info.status = "cancelled".into();
            self.info.completed_at = Some(jiff::Timestamp::now().to_string());
            self.console = live.console_text();
            live.cancel();
        }
    }
}
