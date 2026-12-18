//! Supply the existing engine to the same Rust and UniFFI hosts as QuickJS.
use super::console_page::{MAX_CONSOLE_OUTPUT_PAGE_BYTES, MAX_CONSOLE_OUTPUT_PAGE_LINES};
use super::execution_service::ExecutionService as NativeService;
use super::{EmbeddedRuntime, Engine};
use async_trait::async_trait;
use mcp_js_runtime::{
    Backend, ConsoleOutputPage, Event, ExecutionDetails, ExecutionOutput, ExecutionRequest,
    ExecutionService, ExecutionStatus, ExecutionSummary, Observation, OutputQuery, Runtime,
    RuntimeError, ToolDefinition,
};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

mod callbacks;

#[uniffi::export]
impl EmbeddedRuntime {
    /// Reuse the host's configured engine, including its policies and connections.
    #[uniffi::constructor]
    pub fn v8(engine: Arc<Engine>) -> Arc<Self> {
        Self::new(engine.as_runtime())
    }
}

struct V8 {
    engine: Arc<Engine>,
    // Only observation state belongs to the adapter. V8 owns the scheduler,
    // cancellation, indexed output, execution records and heap storage.
    cursors: Mutex<Option<HashMap<String, Arc<Cursor>>>>,
}

#[derive(Default)]
struct Cursor {
    position: Mutex<Position>,
    changed: Condvar,
    cancelled: Arc<AtomicBool>,
}

#[derive(Default)]
struct Position {
    next_byte: u64,
    // The offset is the number of console bytes accepted before this
    // event. A boundary (None) ends one observation without stopping V8.
    events: VecDeque<(u64, Option<Event>)>,
    event_count: usize,
    event_bytes: usize,
    preempted: bool,
    consumed: bool,
}

impl Position {
    /// Keep partial lines in the indexed store. A line spanning an entire
    /// response must make progress even when there's no separator to return.
    fn drain(
        &mut self,
        page: &super::console_page::ConsoleOutputPage,
        status: ExecutionStatus,
    ) -> (Vec<Event>, bool) {
        let mut output = Vec::new();
        let running = status == ExecutionStatus::Yielded;
        let mut lines = page
            .data
            .split_inclusive('\n')
            .take(MAX_CONSOLE_OUTPUT_PAGE_LINES as usize);
        loop {
            while let Some((_, event)) = self.events.pop_front_if(|(offset, _)| {
                *offset <= self.next_byte || (!running && self.next_byte >= page.total_bytes)
            }) {
                match event {
                    Some(event) => output.push(event),
                    None if status == ExecutionStatus::Terminated => continue,
                    None => return (output, true),
                }
            }
            let Some(part) = lines.next() else { break };
            match part.strip_suffix('\n') {
                Some(line) => {
                    output.push(Event::Text(line.to_owned()));
                    self.next_byte += part.len() as u64;
                }
                None if !running && !page.has_more => {
                    output.push(Event::Text(part.to_owned()));
                    self.next_byte = page.end_byte;
                }
                None if output.is_empty() && page.has_more => {
                    // Byte pagination decodes the last bytes lossily when a
                    // page cuts a UTF-8 character. Read the tail again next
                    // time, starting at a known complete character boundary.
                    let end = part.floor_char_boundary(MAX_CONSOLE_OUTPUT_PAGE_BYTES as usize - 4);
                    output.push(Event::Text(part[..end].to_owned()));
                    self.next_byte += end as u64;
                }
                None => break,
            }
        }
        (output, self.next_byte < page.total_bytes)
    }
}

impl Engine {
    /// Adapt this engine to the engine-independent Rust interface. A configured
    /// V8 heap store saves every successful execution, including submissions
    /// without an explicit snapshot request.
    pub fn as_runtime(self: &Arc<Self>) -> Runtime {
        Runtime::new(V8 {
            engine: self.clone(),
            cursors: Mutex::new(Some(HashMap::new())),
        })
    }
}

fn operation(error: impl ToString) -> RuntimeError {
    RuntimeError::Operation(error.to_string())
}

// Native records carry local UniFFI derives. The Rust API uses the same
// wire types without depending on the bindings generator.
impl ExecutionService for V8 {
    type Error = RuntimeError;

    fn execution_summaries(&self) -> Result<Vec<ExecutionSummary>, RuntimeError> {
        Ok(self
            .engine
            .execution_summaries()
            .map_err(operation)?
            .into_iter()
            .map(|row| ExecutionSummary {
                id: row.id,
                status: row.status,
                started_at: row.started_at,
                completed_at: row.completed_at,
            })
            .collect())
    }

    fn execution_info(&self, id: &str) -> Result<ExecutionDetails, RuntimeError> {
        let row = self.engine.execution_info(id).map_err(operation)?;
        Ok(ExecutionDetails {
            execution_id: row.execution_id,
            status: row.status,
            result: row.result,
            heap: row.heap,
            fs: row.fs,
            error: row.error,
            started_at: row.started_at,
            completed_at: row.completed_at,
            artifacts: row.artifacts,
        })
    }

    fn execution_output(
        &self,
        id: &str,
        query: OutputQuery,
    ) -> Result<ExecutionOutput, RuntimeError> {
        let row = self
            .engine
            .execution_output(
                id,
                super::console_page::OutputQuery {
                    line_offset: query.line_offset,
                    line_limit: query.line_limit,
                    byte_offset: query.byte_offset,
                    byte_limit: query.byte_limit,
                },
            )
            .map_err(operation)?;
        let page = row.page;
        Ok(ExecutionOutput {
            execution_id: row.execution_id,
            status: row.status,
            page: ConsoleOutputPage {
                data: page.data,
                start_line: page.start_line,
                end_line: page.end_line,
                next_line_offset: page.next_line_offset,
                total_lines: page.total_lines,
                start_byte: page.start_byte,
                end_byte: page.end_byte,
                next_byte_offset: page.next_byte_offset,
                total_bytes: page.total_bytes,
                has_more: page.has_more,
            },
        })
    }
}

impl V8 {
    fn cursor(&self, id: &str) -> Option<Arc<Cursor>> {
        self.cursors.lock().unwrap().as_ref()?.get(id).cloned()
    }
}

#[async_trait]
impl Backend for V8 {
    fn check_blocking(&self) -> Result<(), RuntimeError> {
        match tokio::runtime::Handle::try_current() {
            Ok(_) => Err(operation("Use the asynchronous methods inside Tokio")),
            Err(_) => Ok(()),
        }
    }

    fn execution_service(
        &self,
    ) -> Result<&dyn ExecutionService<Error = RuntimeError>, RuntimeError> {
        Ok(self)
    }

    async fn submit_execution(&self, request: ExecutionRequest) -> Result<String, RuntimeError> {
        if self.cursors.lock().unwrap().is_none() {
            return Err(operation("Execution adapter is shut down"));
        }
        let cursor = Arc::new(Cursor::default());
        let binding =
            callbacks::Binding::new(&self.engine, request.host, request.call_id, cursor.clone())?;
        if (request.snapshot || request.heap.is_some()) && !self.engine.heap_enabled() {
            return Err(operation("V8 snapshots require EngineConfig.heap_store"));
        }
        let id = self
            .engine
            .submit_bound_execution(
                super::ExecutionRequest {
                    code: request.code,
                    heap: request.heap,
                    heap_memory_max_mb: request.heap_memory_max_mb.map(|mb| mb as u64),
                    execution_timeout_secs: request.execution_timeout_secs,
                    file: None,
                    fs: None,
                    session: None,
                    tags: None,
                    mcp_headers: None,
                },
                Some(Arc::new(binding)),
            )
            .await
            .map_err(operation)?;
        let mut cursors = self.cursors.lock().unwrap();
        let Some(open) = cursors.as_mut() else {
            // A concurrent shutdown won while the native submit was in flight.
            drop(cursors);
            let _ = self.engine.cancel_execution(id);
            return Err(operation("Execution adapter is shut down"));
        };
        // A host may use lookup alone and never consume observations. Drop
        // cursors whose native records the execution registry has evicted.
        if open.len() >= super::execution::MAX_RETAINED_EXECUTIONS
            && let Some(registry) = &self.engine.execution_registry
        {
            open.retain(|id, _| registry.get_status(id).is_some());
        }
        open.insert(id.clone(), cursor);
        Ok(id)
    }

    fn cancel_execution(&self, id: &str) -> Result<(), RuntimeError> {
        self.engine
            .cancel_execution(id.to_owned())
            .map_err(operation)?;
        if let Some(cursor) = self.cursor(id) {
            cursor.cancelled.store(true, Ordering::Release);
            cursor.changed.notify_all();
        }
        Ok(())
    }

    fn wait_execution(&self, id: &str, timeout: Duration) -> Result<Observation, RuntimeError> {
        let Some(cursor) = self.cursor(id) else {
            return Ok(Observation::unknown());
        };
        let start = Instant::now();
        let mut position = cursor.position.lock().unwrap();
        let (mut status, mut error) = loop {
            if position.consumed {
                return Ok(Observation::unknown());
            }
            let info = self.engine.execution_info(id).map_err(operation)?;
            match info.status.as_str() {
                // Cancellation is recorded before the isolate flushes its
                // console. Keep the cursor until that final page is visible.
                "cancelled" if self.engine.scheduled_execution_stopped(id) => {
                    break (ExecutionStatus::Terminated, None);
                }
                "running" | "pending" | "cancelled" => {
                    let remaining = timeout.saturating_sub(start.elapsed());
                    if std::mem::take(&mut position.preempted)
                        || remaining.is_zero()
                        || (info.status != "cancelled"
                            && position.events.iter().any(|(_, event)| event.is_none()))
                    {
                        break (ExecutionStatus::Yielded, None);
                    }
                    // V8 completion updates its native indexed registry. Poll
                    // it at the same cadence as Engine::await_execution.
                    (position, _) = cursor
                        .changed
                        .wait_timeout(position, remaining.min(Duration::from_millis(25)))
                        .unwrap();
                }
                "completed" => break (ExecutionStatus::Completed, None),
                _ => break (ExecutionStatus::Failed, info.error),
            }
        };
        let query = super::console_page::OutputQuery {
            byte_offset: Some(position.next_byte),
            byte_limit: Some(MAX_CONSOLE_OUTPUT_PAGE_BYTES),
            ..Default::default()
        };
        let page = self
            .engine
            .execution_output(id, query)
            .map_err(operation)?
            .page;
        let (output, more) = position.drain(&page, status);
        if more {
            status = ExecutionStatus::Yielded;
            error = None;
        }
        if status != ExecutionStatus::Yielded {
            position.consumed = true;
            if let Some(open) = self.cursors.lock().unwrap().as_mut() {
                open.remove(id);
            }
            cursor.changed.notify_all();
        }
        Ok(Observation {
            status,
            output,
            error,
        })
    }

    fn preempt_execution(&self, id: &str) -> Result<(), RuntimeError> {
        if let Some(cursor) = self.cursor(id) {
            cursor.position.lock().unwrap().preempted = true;
            cursor.changed.notify_all();
        }
        Ok(())
    }

    fn shutdown_executions(&self) -> Result<(), RuntimeError> {
        // The caller may own other handles to this engine. Cancel only the
        // submissions made through this adapter and leave the engine open.
        let cursors = self.cursors.lock().unwrap().take().unwrap_or_default();
        for (id, cursor) in cursors {
            let _ = self.engine.cancel_execution(id);
            cursor.cancelled.store(true, Ordering::Release);
            cursor.position.lock().unwrap().consumed = true;
            cursor.changed.notify_all();
        }
        Ok(())
    }

    async fn list(&self) -> Result<Vec<ToolDefinition>, RuntimeError> {
        self.engine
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
            .engine
            .invoke_mcp_tool(name.to_owned(), arguments.to_string())
            .await
            .map_err(operation)?;
        serde_json::to_value(result).map_err(operation)
    }
}
