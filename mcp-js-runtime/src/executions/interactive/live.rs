use super::{Delegate, Event, ExecutionStatus, Observation, lock};
use crate::engine::Observer;
use rquickjs::{Ctx, Function};
use std::time::Instant;
use std::{
    collections::VecDeque,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

const MAX_OUTPUT: usize = 256 * 1024;
const MAX_EVENTS: usize = 4096;

/// Explicit yields delimit observations even when the worker finishes before
/// the host starts waiting. Empty yields count towards the event limit too.
#[derive(Default)]
struct Output {
    ready: VecDeque<Vec<Event>>,
    current: Vec<Event>,
    bytes: usize,
    events: usize,
    overflow: bool,
    status: Option<ExecutionStatus>,
    error: Option<String>,
}

impl Output {
    fn boundary(&mut self) {
        self.ready.push_back(std::mem::take(&mut self.current));
    }

    fn drain(&mut self) -> Observation {
        if let Some(output) = self.ready.pop_front() {
            return Observation {
                status: ExecutionStatus::Yielded,
                output,
                error: None,
            };
        }
        let status = self.status.unwrap_or(ExecutionStatus::Yielded);
        if self.status.is_some() {
            self.status = Some(ExecutionStatus::Unknown);
        }
        Observation {
            status,
            output: std::mem::take(&mut self.current),
            error: self.error.take(),
        }
    }
}

pub(crate) struct Live {
    pub(super) cancelled: Arc<AtomicBool>,
    console: Mutex<String>,
    output: Mutex<Output>,
    changed: Condvar,
}

impl Live {
    pub(super) fn new() -> Self {
        Self {
            cancelled: Arc::default(),
            console: Mutex::default(),
            output: Mutex::default(),
            changed: Condvar::new(),
        }
    }

    // Live notifications consume the same budget as buffered events. Never
    // enter application code holding a lock needed by preempt or terminate.
    pub(super) fn notify(&self, message: String, deliver: impl FnOnce(&str) -> bool) {
        if self.reserve(message.len()) && !deliver(&message) {
            self.push(Some(Event::Notify(message)));
        }
    }

    pub(super) fn emit(&self, event: Option<Event>) {
        let bytes = match &event {
            Some(Event::Text(text) | Event::Notify(text)) => text.len(),
            None => 0,
        };
        if self.reserve(bytes) {
            self.push(event);
        }
    }

    fn reserve(&self, bytes: usize) -> bool {
        let mut state = lock(&self.output);
        if state.status.is_some() || state.overflow {
            return false;
        }
        state.events += 1;
        state.bytes += bytes;
        if state.bytes > MAX_OUTPUT || state.events > MAX_EVENTS {
            // Publish the failure through the execution service before
            // waking a terminal waiter. An interrupt alone means cancelled.
            state.overflow = true;
            self.cancelled.store(true, Ordering::Release);
            return false;
        }
        true
    }

    fn push(&self, event: Option<Event>) {
        let mut state = lock(&self.output);
        if state.status.is_some() {
            return;
        }
        if let Some(event) = event {
            state.current.push(event);
            return;
        } else {
            state.boundary();
        }
        self.changed.notify_all();
    }

    pub(super) fn preempt(&self) {
        let mut state = lock(&self.output);
        if state.status.is_none() && state.ready.is_empty() {
            state.boundary();
            self.changed.notify_all();
        }
    }

    pub(super) fn wait(&self, timeout: Duration) -> Observation {
        let (mut state, _) = self
            .changed
            .wait_timeout_while(lock(&self.output), timeout, |state| {
                state.ready.is_empty() && state.status.is_none()
            })
            .unwrap_or_else(|e| e.into_inner());
        state.drain()
    }

    pub(super) fn sleep(&self, delay: Duration) {
        // Timer sleeps, unlike a foreground wait, must survive preemption.
        drop(
            self.changed
                .wait_timeout_while(lock(&self.output), delay, |state| state.status.is_none())
                .unwrap_or_else(|e| e.into_inner()),
        );
    }

    pub(super) fn console_text(&self) -> String {
        lock(&self.console).clone()
    }

    pub(super) fn check_output(&self) -> Result<(), String> {
        match lock(&self.output).overflow {
            true => Err("Execution output exceeded 256 KiB or 4096 events".into()),
            false => Ok(()),
        }
    }

    pub(super) fn finish(&self, status: &str, error: Option<String>) {
        let mut state = lock(&self.output);
        if state.status.is_some() {
            return;
        }
        state.status = Some(match status {
            "completed" => ExecutionStatus::Completed,
            "cancelled" => ExecutionStatus::Terminated,
            _ => ExecutionStatus::Failed,
        });
        state.error = error;
        self.changed.notify_all();
    }

    pub(super) fn cancel(&self) {
        let mut state = lock(&self.output);
        self.cancelled.store(true, Ordering::Release);
        let mut events: Vec<_> = state.ready.drain(..).flatten().collect();
        events.append(&mut state.current);
        state.current = events;
        state.status = Some(ExecutionStatus::Terminated);
        self.changed.notify_all();
    }
}

pub(super) struct Monitor {
    pub live: Arc<Live>,
    pub delegate: Option<Arc<Delegate>>,
}

impl Observer for Monitor {
    fn interrupted(&self, _: &str) -> bool {
        self.live.cancelled.load(Ordering::Acquire)
    }

    fn sleep(&self, delay: Duration) {
        self.live.sleep(delay);
    }

    fn console(&self, message: &str) {
        let mut text = lock(&self.live.console);
        text.push_str(message);
        text.push('\n');
        drop(text);
        self.live.emit(Some(Event::Text(message.to_owned())));
    }

    fn install<'js>(&self, ctx: &Ctx<'js>, deadline: Instant) -> rquickjs::Result<()> {
        let text = self.live.clone();
        let notify = self.live.clone();
        let delegate = self.delegate.clone();
        let control = self.live.clone();
        let install: Function = ctx.eval(include_str!("events.js"))?;
        install.call((
            Function::new(ctx.clone(), move |message: String| {
                text.emit(Some(Event::Text(message)))
            })?,
            Function::new(ctx.clone(), move |message: String| {
                notify.notify(message, |message| {
                    delegate.as_ref().is_some_and(|host| {
                        host.context(deadline)
                            .is_ok_and(|ctx| host.host.notify(message, &ctx))
                    })
                })
            })?,
            Function::new(ctx.clone(), move || control.emit(None))?,
        ))
    }
}
