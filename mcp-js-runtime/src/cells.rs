//! In-process QuickJS sessions. Each cell has a fresh JS global object and a
//! dedicated worker. Only explicitly stored JSON values cross cell boundaries.
//! A wait observes a slice of output; it does not control the execution budget.

mod guest;
mod live;

use crate::{Config, QuickJs, ToolHost, embedded, engine};
use guest::Store;
use live::Live;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

const MAX_WORKERS: usize = 8;
const MAX_CELLS: usize = 64;

/// Inputs for one fresh execution. Limits have the same units and bounds as run_js.
#[derive(Clone, Debug, Default)]
pub struct CellRequest {
    pub code: String,
    /// Opaque host correlation ID carried through nested tool calls.
    pub call_id: String,
    pub heap_memory_max_mb: Option<usize>,
    pub execution_timeout_secs: Option<u64>,
}

/// Information a host can retain while waiting on an asynchronous dispatcher.
#[derive(Clone)]
pub struct CellContext {
    pub cell_id: String,
    pub call_id: String,
    pub deadline: Instant,
    /// Shared signal for pending operations. Hosts should only read this flag.
    pub cancelled: Arc<AtomicBool>,
}

impl CellContext {
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

/// One cell's authorized tool catalog and dispatcher. As with [ToolHost], calls
/// run on the worker thread. Enforce the deadline and observe cancellation
/// while waiting for I/O or approvals. Do not wait on the calling cell.
pub trait CellHost: Send + Sync {
    fn name(&self) -> &str {
        "host"
    }

    /// Called immediately on the worker, even between waits. Return true
    /// when delivered to suppress the corresponding [Event::Notify].
    fn notify(&self, _message: &str, _context: &CellContext) -> bool {
        false
    }

    fn list_tools(&self, context: &CellContext) -> Result<Vec<Value>, String>;

    fn call_tool(
        &self,
        name: &str,
        arguments: Value,
        context: &CellContext,
    ) -> Result<Value, String>;
}

struct Delegate {
    host: Arc<dyn CellHost>,
    id: String,
    call_id: String,
    cancelled: Arc<AtomicBool>,
}

impl Delegate {
    fn context(&self, deadline: Instant) -> Result<CellContext, String> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err("Cell terminated".into());
        }
        Ok(CellContext {
            cell_id: self.id.clone(),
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

    fn list_tools(&self, deadline: Instant) -> Result<Vec<Value>, String> {
        self.host.list_tools(&self.context(deadline)?)
    }

    fn call_tool(&self, name: &str, arguments: Value, deadline: Instant) -> Result<Value, String> {
        self.host
            .call_tool(name, arguments, &self.context(deadline)?)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CellStatus {
    Yielded,
    Completed,
    Failed,
    Terminated,
    /// Unknown, already consumed, or discarded by shutdown.
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Event {
    /// A text() call or a formatted console line without its trailing newline.
    Text(String),
    Notify(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Observation {
    pub status: CellStatus,
    pub output: Vec<Event>,
    pub error: Option<String>,
}

impl Observation {
    fn unknown() -> Self {
        Self {
            status: CellStatus::Unknown,
            output: Vec::new(),
            error: None,
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Default)]
struct Registry {
    closed: bool,
    workers: usize,
    cells: HashMap<String, Arc<Live>>,
}

/// Engine-independent lifecycle of a live session. Hosts can use
/// `Arc<dyn CellSession>` and leave construction and restoration to their
/// chosen engine. A session snapshot contains only explicitly stored JSON.
pub trait CellSession: Send + Sync {
    fn snapshot(&self) -> Value;
    fn start(&self, input: CellRequest, host: Option<Arc<dyn CellHost>>) -> Result<String, String>;
    fn is_finished(&self, id: &str) -> bool;
    /// Consume only newly available events. A timed-out wait yields.
    fn wait(&self, id: &str, timeout: Duration) -> Observation;
    /// Wake the observer without cancelling execution.
    fn preempt(&self, id: &str);
    /// Stop the cell and consume any remaining observation.
    fn terminate(&self, id: &str) -> Observation;
    fn shutdown(&self);
}

/// QuickJS implementation for one isolated caller. Use an Arc to share a session across host threads.
/// At most eight workers can run and 64 cells can await observation.
pub struct Session {
    config: Config,
    store: Arc<Mutex<Store>>,
    registry: Arc<Mutex<Registry>>,
}

impl Session {
    pub fn new(config: Config) -> Result<Self, String> {
        Self::restore(config, json!({}))
    }

    /// Restore just the JSON store. No scripts, callbacks or tool calls are replayed.
    pub fn restore(config: Config, snapshot: Value) -> Result<Self, String> {
        QuickJs::new(config.clone())?;
        Ok(Self {
            config,
            store: Arc::new(Mutex::new(Store::restore(snapshot)?)),
            registry: Arc::default(),
        })
    }

    /// An atomic copy of committed values (up to 1024 keys and 256 KiB of JSON).
    /// Credentials, live cells, output and engine heaps are excluded.
    pub fn snapshot(&self) -> Value {
        lock(&self.store).snapshot()
    }

    /// Return an ID as soon as the worker is started. Host tools require
    /// explicit policy and cannot be mixed with configured MCP servers.
    pub fn start(
        &self,
        input: CellRequest,
        host: Option<Arc<dyn CellHost>>,
    ) -> Result<String, String> {
        if host.is_some() && (self.config.servers.is_some() || self.config.policy.is_none()) {
            return Err("Host tools require an explicit policy and no HTTP MCP servers".into());
        }
        if input.code.len() > crate::MAX_REQUEST as usize || input.call_id.len() > 4096 {
            return Err("Cell code or call ID exceeds the size limit".into());
        }
        let program = serde_json::from_value::<engine::RunJs>(json!({
            "code": input.code,
            "heap_memory_max_mb": input.heap_memory_max_mb,
            "execution_timeout_secs": input.execution_timeout_secs,
        }))
        .map_err(|e| e.to_string())?;
        let mut registry = lock(&self.registry);
        if registry.closed {
            return Err("Session is shut down".into());
        }
        if registry.workers >= MAX_WORKERS || registry.cells.len() >= MAX_CELLS {
            return Err("Too many active or unobserved cells".into());
        }
        let id = uuid::Uuid::new_v4().to_string();
        let cell = Arc::new(Live::new(self.store.clone()));
        let delegate = host.map(|host| {
            Arc::new(Delegate {
                host,
                id: id.clone(),
                call_id: input.call_id,
                cancelled: cell.cancelled.clone(),
            })
        });
        let config = self.config.clone();
        let worker = cell.clone();
        let owner = self.registry.clone();
        std::thread::Builder::new()
            .name("mcp-js-cell".into())
            .stack_size(4 * 1024 * 1024)
            .spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(|| {
                    let tools = delegate.clone().map(|host| host as Arc<dyn ToolHost>);
                    let observer = guest::Monitor {
                        cell: worker.clone(),
                        delegate,
                    };
                    embedded::run_cell(config, tools, program, Rc::new(observer))
                }))
                .unwrap_or_else(|_| Err("Cell worker stopped".into()));
                // A terminated cell can still be unwinding a host callback.
                // Release its worker slot only after it has actually returned.
                lock(&owner).workers -= 1;
                worker.finish(result);
            })
            .map_err(|e| e.to_string())?;
        registry.workers += 1;
        registry.cells.insert(id.clone(), cell);
        Ok(id)
    }

    fn cell(&self, id: &str) -> Option<Arc<Live>> {
        lock(&self.registry).cells.get(id).cloned()
    }

    /// True while a terminal observation remains available.
    pub fn is_finished(&self, id: &str) -> bool {
        self.cell(id).is_some_and(|cell| cell.is_finished())
    }

    /// Block until a yield, preemption, completion or observation timeout.
    /// Only new output is returned. Consume the final result exactly once.
    pub fn wait(&self, id: &str, timeout: Duration) -> Observation {
        let Some(cell) = self.cell(id) else {
            return Observation::unknown();
        };
        let observation = cell.wait(timeout);
        if observation.status != CellStatus::Yielded {
            lock(&self.registry).cells.remove(id);
        }
        observation
    }

    /// Yield to the observer without interrupting the cell or its pending calls.
    pub fn preempt(&self, id: &str) {
        if let Some(cell) = self.cell(id) {
            cell.preempt();
        }
    }

    /// Interrupt a running cell and drain its remaining events. A previously
    /// completed result wins over cancellation, even if it has not been read.
    pub fn terminate(&self, id: &str) -> Observation {
        let cell = lock(&self.registry).cells.remove(id);
        cell.map_or_else(Observation::unknown, |cell| cell.terminate())
    }

    /// Reject new cells, forget pending results and signal all running workers.
    /// A callback already in progress must cooperate with cancellation.
    pub fn shutdown(&self) {
        let cells = {
            let mut registry = lock(&self.registry);
            registry.closed = true;
            std::mem::take(&mut registry.cells)
        };
        for cell in cells.into_values() {
            cell.terminate();
        }
    }
}

impl CellSession for Session {
    fn snapshot(&self) -> Value {
        self.snapshot()
    }

    fn start(&self, input: CellRequest, host: Option<Arc<dyn CellHost>>) -> Result<String, String> {
        self.start(input, host)
    }

    fn is_finished(&self, id: &str) -> bool {
        self.is_finished(id)
    }

    fn wait(&self, id: &str, timeout: Duration) -> Observation {
        self.wait(id, timeout)
    }

    fn preempt(&self, id: &str) {
        self.preempt(id)
    }

    fn terminate(&self, id: &str) -> Observation {
        self.terminate(id)
    }

    fn shutdown(&self) {
        self.shutdown()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.shutdown();
    }
}
