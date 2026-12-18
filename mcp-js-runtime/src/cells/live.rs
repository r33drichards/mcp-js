use super::{CellStatus, Event, Observation, Store, lock};
use crate::engine::Finished;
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
    status: Option<CellStatus>,
    error: Option<String>,
}

impl Output {
    fn boundary(&mut self) {
        self.ready.push_back(std::mem::take(&mut self.current));
    }

    fn drain(&mut self) -> Observation {
        if let Some(output) = self.ready.pop_front() {
            return Observation {
                status: CellStatus::Yielded,
                output,
                error: None,
            };
        }
        let status = self.status.unwrap_or(CellStatus::Yielded);
        if self.status.is_some() {
            self.status = Some(CellStatus::Unknown);
        }
        Observation {
            status,
            output: std::mem::take(&mut self.current),
            error: self.error.take(),
        }
    }
}

pub(super) struct Live {
    pub(super) cancelled: Arc<AtomicBool>,
    pub(super) store: Arc<Mutex<Store>>,
    output: Mutex<Output>,
    changed: Condvar,
}

impl Live {
    pub(super) fn new(store: Arc<Mutex<Store>>) -> Self {
        Self {
            cancelled: Arc::default(),
            store,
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
        if state.status.is_some() {
            return false;
        }
        state.events += 1;
        state.bytes += bytes;
        if state.bytes > MAX_OUTPUT || state.events > MAX_EVENTS {
            state.status = Some(CellStatus::Failed);
            state.error = Some("Cell output exceeded 256 KiB or 4096 events".into());
            self.cancelled.store(true, Ordering::Release);
            self.changed.notify_all();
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

    pub(super) fn is_finished(&self) -> bool {
        matches!(
            lock(&self.output).status,
            Some(CellStatus::Completed | CellStatus::Failed)
        )
    }

    pub(super) fn finish(&self, result: Result<Finished, String>) {
        let mut state = lock(&self.output);
        if state.status.is_some() {
            return;
        }
        let (status, error) = match result {
            Ok(done) => match done.status {
                "completed" => (CellStatus::Completed, None),
                "cancelled" => (CellStatus::Terminated, None),
                _ => (CellStatus::Failed, done.error),
            },
            Err(error) => (CellStatus::Failed, Some(error)),
        };
        state.status = Some(status);
        state.error = error;
        self.changed.notify_all();
    }

    pub(super) fn terminate(&self) -> Observation {
        let mut state = lock(&self.output);
        if state.status.is_none() {
            self.cancelled.store(true, Ordering::Release);
            state.status = Some(CellStatus::Terminated);
        }
        let mut output: Vec<Event> = state.ready.drain(..).flatten().collect();
        output.append(&mut state.current);
        state.current = output;
        self.changed.notify_all();
        state.drain()
    }

    /// Serialize commits with termination so that a stopped cell can never
    /// change the session after the host has received its terminal result.
    pub(super) fn commit(&self, key: String, value: String) -> Result<(), &'static str> {
        let state = lock(&self.output);
        if state.status.is_some() {
            return Err("Cell terminated");
        }
        lock(&self.store).insert(key, value)
    }
}
