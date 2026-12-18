//! A request never relies on its Wasm instance surviving the response.
//! A separate WASIX command claims jobs from the same private history
//! volume. There is no in-process thread dependency on wasm32-wasip1.
use super::*;
use crate::history::{Volume, Watch};
use sha2::{Digest, Sha256};
use std::cell::Cell;
use std::io;
use std::time::{Duration, Instant};

#[path = "heap.rs"]
mod heap;
use heap::Heap;

pub(super) struct Queue(Volume);

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Work {
    input: RunJs,
    claims: Value,
    transport: String,
    config: [u8; 32],
    source_heap: Option<String>,
}

// Never let a more permissive worker execute another deployment's input.
// No server credentials, environment or caller token go into the job.
fn config_id() -> [u8; 32] {
    let mut hash = Sha256::new();
    for name in [
        "POLICY",
        "FS",
        "INIT_SCRIPT",
        "PRE_RUN_SCRIPT",
        "MODULES",
        "SERVERS",
        "FETCH",
        "IMPORTS",
        "CA_CERT",
        "ARTIFACTS",
    ] {
        let setting = env::var(format!("MCP_JS_{name}")).ok();
        hash.update(serde_json::to_vec(&setting).expect("string is JSON"));
    }
    hash.finalize().into()
}

impl Executions {
    pub(super) fn command_schema(&self) -> Value {
        let mut schema = engine::input_schema();
        let properties = &mut schema["properties"];
        if self.has_history() && self.settings.transport != "embedded" {
            properties["snapshot"] = json!({"type":"boolean","default":false,
                "description":"Save a snapshot of new data properties on globalThis after success. Functions cannot be saved."});
            properties["heap"] = json!({"type":"string","pattern":"^[a-f0-9]{64}$",
                "description":"Restore a retained QuickJS data snapshot, skip initialization and save a new snapshot on success."});
        }
        if self.queue.is_some() {
            properties["wait"] = json!({"type":"boolean","default":true,
                "description":"Pass false to queue the script for the WASIX worker and return its execution_id immediately."});
        }
        schema
    }

    pub(crate) fn has_queue(&self) -> bool {
        self.queue.is_some()
    }

    pub(super) fn plan(&self, input: &RunJs, policy: &Policy) -> Result<Box<dyn Dispatch>, Error> {
        let heap = Heap::load(self, input, policy)?;
        match (input.wait, &self.queue) {
            (Some(false), None) => Err(Error::JobUnavailable),
            (Some(false), Some(_)) => Ok(Box::new(Enqueue(heap))),
            _ => Ok(Box::new(Immediate(heap.map(Heap::boxed)))),
        }
    }

    pub(crate) fn cancel(&self, id: &str) -> Result<Value, Error> {
        let queue = self.queue.as_ref().ok_or(Error::JobUnavailable)?;
        self.read("cancel_execution", id)?;
        queue
            .0
            .update(id, &["queued", "running", "cancelling"], |record| {
                if record.owner != self.owner {
                    return Err(Error::NotFound);
                }
                match record.info.status.as_str() {
                    "queued" => record.stop("cancelled", None),
                    "running" => record.info.status = "cancelling".into(),
                    "cancelling" => {}
                    _ => return Err(Error::NotActive),
                }
                Ok(json!({"ok":true}))
            })
    }
}

impl Record {
    fn stop(&mut self, status: &str, error: Option<String>) {
        self.work = None;
        self.info.status = status.into();
        self.info.completed_at = Some(Timestamp::now().to_string());
        self.info.error = error;
    }
}

struct Enqueue(Option<Heap>);

impl Dispatch for Enqueue {
    fn dispatch(
        self: Box<Self>,
        service: &Executions,
        input: RunJs,
        _: Policy,
    ) -> Result<Receipt, Error> {
        let queue = service.queue.as_ref().ok_or(Error::JobUnavailable)?;
        let mut record = Record::new(service.owner, "queued");
        record.work = Some(Work {
            input,
            transport: service.settings.transport.into(),
            claims: service.claims.clone(),
            config: config_id(),
            source_heap: self.0.and_then(Heap::pin),
        });
        let execution_id = record.info.execution_id.clone();
        queue.0.prepare()?.save(record)?;
        Ok(Receipt {
            summary: Summary::Queued {
                execution_id,
                status: "queued",
            },
            artifacts: Artifacts::default(),
        })
    }
}

impl Queue {
    fn required() -> io::Result<Self> {
        Self::configured()
            .and_then(|queue| queue.ok_or(Error::JobUnavailable))
            .map_err(|e| io::Error::other(e.message()))
    }

    pub(super) fn configured() -> Result<Option<Self>, Error> {
        match env::var("MCP_JS_JOBS").as_deref() {
            Err(env::VarError::NotPresent) | Ok("off") => Ok(None),
            Ok("volume") if env::var("MCP_JS_EXECUTIONS").as_deref() == Ok("volume") => {
                Ok(Some(Self(Volume::open()?)))
            }
            _ => Err(Error::JobUnavailable),
        }
    }

    /// Only the operator can establish that no worker is still executing
    /// a script. Neither timeouts nor missed heartbeats imply safe replay.
    fn recover(&self) -> Result<Value, Error> {
        let (mut failed, mut cancelled, mut reservations) = (0, 0, 0);
        for row in self.0.active()? {
            let watch = self.0.watch(&row.id)?;
            reservations += usize::from(watch.clear_abandoned_update()?);
            if row.status == "queued" {
                continue;
            }
            self.0.update(&row.id, &["running", "cancelling"], |record| {
                match record.info.status.as_str() {
                    "running" => {
                        record.stop("failed", Some(
                            "Worker stopped before completion. Check side effects before retrying.".into(),
                        ));
                        failed += 1;
                    }
                    "cancelling" => {
                        record.stop("cancelled", None);
                        cancelled += 1;
                    }
                    _ => return Err(Error::NotActive),
                }
                Ok(())
            })?;
        }
        Ok(json!({"failed": failed, "cancelled": cancelled, "reservations": reservations}))
    }

    fn once(&self) -> Result<bool, Error> {
        for row in self.0.active()? {
            let id = &row.id;
            if row.status != "queued" {
                continue;
            }
            // Atomically remove source and claims before performing any I/O
            // on the guest's behalf. A second worker cannot replay this job.
            let (owner, work) = match self.0.update(id, &["queued"], |record| {
                let work = record.work.take().ok_or(Error::Storage)?;
                record.info.status = "running".into();
                record.info.started_at = Timestamp::now().to_string();
                Ok((record.owner, work))
            }) {
                Err(Error::NotActive | Error::NotFound) => continue,
                result => result?,
            };
            let result = self.execute(id, owner, work);
            self.0.update(id, &["running", "cancelling"], |record| {
                match result {
                    Ok(mut run) => {
                        // A cancellation committed before this lock wins
                        // even when the last JS instruction has just run.
                        if record.info.status == "cancelling" {
                            run.status = "cancelled";
                            run.error = None;
                            run.image = None;
                        } else if run.status == "cancelled" {
                            // The observer stopped on an unreadable volume.
                            // No cancellation was committed by the caller.
                            run.status = "failed";
                            run.error = Some(Error::Storage.message().into());
                            run.image = None;
                        }
                        record.finish(&mut run);
                    }
                    Err(_) if record.info.status == "cancelling" => record.stop("cancelled", None),
                    Err(error) => record.stop("failed", Some(error.message().into())),
                }
                Ok(())
            })?;
            return Ok(true);
        }
        Ok(false)
    }

    fn execute(&self, id: &str, owner: [u8; 32], work: Work) -> Result<engine::Finished, Error> {
        if work.config != config_id()
            || work.claims["exp"]
                .as_u64()
                .is_some_and(|expires| expires <= jsonwebtoken::get_current_timestamp())
        {
            return Err(Error::Denied);
        }
        let transport = match work.transport.as_str() {
            "http" => "http",
            "stdio" => "stdio",
            _ => return Err(Error::Storage),
        };
        let service = Executions::open(transport, work.claims, owner, None, None)?;
        let policy = service.policy()?.authorize(work.input.code_bytes())?;
        let heap = Heap::from_job(owner, &work.input, &policy, work.source_heap)?;
        let observer = Progress {
            watch: self.0.watch(id)?,
            id: id.to_owned(),
            next: Cell::new(Instant::now()),
            cancelled: Cell::new(false),
            published: Cell::new(0),
        };
        let outputs = Artifacts::new(service.artifacts, Some(id.to_owned()));
        Ok(engine::run_js(
            work.input,
            policy,
            outputs,
            Rc::new(observer),
            heap.map(Heap::boxed),
        ))
    }
}

struct Progress {
    watch: Watch,
    id: String,
    next: Cell<Instant>,
    cancelled: Cell<bool>,
    published: Cell<usize>,
}

const POLL: Duration = Duration::from_millis(40);

impl engine::Observer for Progress {
    fn interrupted(&self, output: &str) -> bool {
        if self.cancelled.get() {
            return true;
        }
        let now = Instant::now();
        if now < self.next.get() {
            return false;
        }
        self.next.set(now + POLL);
        let running = match self.published.get() == output.len() {
            true => self.watch.running(),
            false => Volume.update(&self.id, &["running"], |record| {
                record.console = output.into();
                self.published.set(output.len());
                Ok(true)
            }),
        };
        self.cancelled.set(!matches!(running, Ok(true)));
        self.cancelled.get()
    }

    fn sleep(&self, delay: Duration) {
        std::thread::sleep(delay.min(POLL));
    }
}

pub(crate) fn recover_jobs() -> io::Result<()> {
    use std::io::Write;
    let counts = Queue::required()?
        .recover()
        .map_err(|e| io::Error::other(e.message()))?;
    writeln!(io::stdout().lock(), "{counts}")
}

pub(crate) fn worker(once: bool) -> io::Result<()> {
    let queue = Queue::required()?;
    loop {
        let claimed = queue.once().map_err(|e| io::Error::other(e.message()))?;
        if once {
            return Ok(());
        }
        if !claimed {
            std::thread::sleep(Duration::from_millis(150));
        }
    }
}
