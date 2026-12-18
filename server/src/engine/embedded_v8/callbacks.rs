//! Bind callbacks to the scheduler's execution identity, never to a heap.
use super::{Cursor, Engine, Event, RuntimeError, operation};
use crate::engine::{
    host_tools::{BindExecution, Bindings, GuestTools},
    mcp_client::ExecutionEvents,
};
use async_trait::async_trait;
use mcp_js_runtime::{ExecutionContext, ExecutionHost, ExecutionTools};
use serde_json::{Map, Value};
use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, atomic::Ordering},
    time::{Duration, Instant},
};
use tokio::runtime::Handle;
use tokio_util::sync::CancellationToken;

pub(super) struct Binding {
    host: Option<Arc<dyn ExecutionHost>>,
    call_id: String,
    cursor: Arc<Cursor>,
}

impl Binding {
    pub(super) fn new(
        engine: &Engine,
        host: Option<Arc<dyn ExecutionHost>>,
        call_id: String,
        cursor: Arc<Cursor>,
    ) -> Result<Self, RuntimeError> {
        if call_id.len() > 4096 {
            return Err(operation("Correlation ID exceeds limit"));
        }
        if host.is_some()
            && !engine
                .mcp_tools_hooks
                .as_ref()
                .is_some_and(|h| h.has_pre_authorizer())
        {
            return Err(RuntimeError::Configuration(
                "Per-execution tools require an explicit mcp_tools policy".into(),
            ));
        }
        Ok(Self {
            host,
            call_id,
            cursor,
        })
    }
}

impl BindExecution for Binding {
    fn requires_local_host(&self) -> bool {
        self.host.is_some()
    }

    fn bind(
        self: Arc<Self>,
        id: &str,
        timeout: Duration,
        stopped: CancellationToken,
    ) -> Result<Bindings, String> {
        let context = ExecutionContext {
            execution_id: id.into(),
            call_id: self.call_id.clone(),
            deadline: Instant::now()
                .checked_add(timeout)
                .ok_or("Invalid execution deadline")?,
            cancelled: self.cursor.cancelled.clone(),
        };
        let tools = self
            .host
            .as_ref()
            .map(|host| {
                let tools = catch_unwind(AssertUnwindSafe(|| {
                    ExecutionTools::new(host.clone(), context.clone())
                }))
                .map_err(|_| "Host tool setup failed")??;
                // The registry also signals timeout, Engine::close and native
                // cancellation. Wake callbacks even when no Rust waiter exists.
                let cancelled = context.cancelled.clone();
                let signal = stopped.clone();
                tokio::spawn(async move {
                    signal.cancelled().await;
                    cancelled.store(true, Ordering::Release);
                });
                Ok::<_, String>(Arc::new(Tools {
                    tools: Arc::new(tools),
                    executor: Handle::current(),
                    stopped: stopped.clone(),
                }) as Arc<dyn GuestTools>)
            })
            .transpose()?;
        Ok(Bindings {
            tools,
            events: Some(Arc::new(Events {
                binding: self,
                context,
                stopped,
            })),
        })
    }
}

struct Tools {
    tools: Arc<ExecutionTools>,
    executor: Handle,
    stopped: CancellationToken,
}

#[async_trait]
impl GuestTools for Tools {
    fn servers(&self) -> String {
        self.tools.servers()
    }

    fn list(&self, server: &str) -> Result<String, String> {
        self.tools.list(server)
    }

    fn stop_calls(&self) {
        self.stopped.cancel();
    }

    async fn call(
        &self,
        server: &str,
        name: &str,
        arguments: Map<String, Value>,
    ) -> Result<Value, String> {
        // The callback may block on its host. Keep it off the isolate's
        // current-thread event loop and let cancellation release the op.
        let tools = self.tools.clone();
        let (server, name) = (server.to_owned(), name.to_owned());
        tokio::select! {
            biased;
            _ = self.stopped.cancelled() => Err("Execution cancelled".into()),
            result = async { self.executor.spawn_blocking(move || tools.call(&server, &name, arguments)).await } =>
                result.map_err(|_| "Host tool request failed")?,
        }
    }
}

struct Events {
    binding: Arc<Binding>,
    context: ExecutionContext,
    stopped: CancellationToken,
}

impl Events {
    fn reserve(&self, bytes: usize) -> Result<(), String> {
        if self.stopped.is_cancelled()
            || self.context.is_cancelled()
            || Instant::now() >= self.context.deadline
        {
            return Err("Execution stopped".into());
        }
        let mut position = self.binding.cursor.position.lock().unwrap();
        if position.event_count >= 4096 || position.event_bytes + bytes > 256 * 1024 {
            return Err("Execution output exceeded 256 KiB or 4096 events".into());
        }
        position.event_count += 1;
        position.event_bytes += bytes;
        Ok(())
    }

    fn push(&self, offset: u64, event: Option<Event>) {
        let cursor = &self.binding.cursor;
        cursor
            .position
            .lock()
            .unwrap()
            .events
            .push_back((offset, event));
    }
}

impl ExecutionEvents for Events {
    fn cancellation(&self) -> CancellationToken {
        self.stopped.clone()
    }

    fn emit(&self, text: String, offset: u64) -> Result<(), String> {
        self.reserve(text.len())?;
        self.push(offset, Some(Event::Text(text)));
        Ok(())
    }

    fn notify(&self, text: String, offset: u64) -> Result<(), String> {
        self.reserve(text.len())?;
        // Never enter application code with the observation lock held.
        let delivered = catch_unwind(AssertUnwindSafe(|| {
            self.binding
                .host
                .as_ref()
                .is_some_and(|host| host.notify(&text, &self.context))
        }))
        .map_err(|_| "Host notification failed")?;
        if !delivered {
            self.push(offset, Some(Event::Notify(text)));
        }
        Ok(())
    }

    fn yield_now(&self, offset: u64) -> Result<(), String> {
        self.reserve(0)?;
        self.push(offset, None);
        self.binding.cursor.changed.notify_all();
        Ok(())
    }
}
