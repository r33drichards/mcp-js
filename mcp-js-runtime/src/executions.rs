//! One execution service for inline and queued submissions. Stored inputs
//! and heap data are private to the host and never part of lookup results.
#[cfg(feature = "network")]
pub(crate) mod heap;
#[cfg(feature = "network")]
pub(crate) mod interactive;
#[cfg(all(feature = "network", feature = "command"))]
pub(crate) mod wasix;
use std::sync::Arc;

#[cfg(feature = "command")]
use std::env;
use std::rc::Rc;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::artifact_service::{Artifact, ArtifactMeta, ArtifactService};
#[cfg(any(feature = "command", not(feature = "network")))]
use crate::artifact_store;
use crate::artifact_store::Store;
use crate::artifacts::{Access, Artifacts};
use crate::console_page::OutputQuery;
use crate::embedded::Settings;
use crate::engine::{self, RunJs, StatelessResult};
use crate::execution_service::{
    ExecutionDetails, ExecutionOutput, ExecutionService, ExecutionSummary, Submit,
};
use crate::history::History;
#[cfg(any(feature = "command", not(feature = "network")))]
use crate::history::Memory;
use crate::policy::{self, Policy};

#[derive(Clone, Serialize, Deserialize)]
pub struct Record {
    pub info: ExecutionDetails,
    pub(crate) owner: [u8; 32],
    pub(crate) console: String,
    #[cfg(feature = "network")]
    #[serde(skip)]
    pub(crate) observer: Option<Arc<interactive::Live>>,
    #[cfg(all(feature = "network", feature = "command"))]
    #[serde(default)]
    pub(crate) revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    snapshot: Option<String>,
    #[cfg(all(feature = "network", feature = "command"))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    work: Option<wasix::Work>,
}

impl Record {
    fn new(owner: [u8; 32], status: &str) -> Self {
        Self {
            info: ExecutionDetails {
                execution_id: Uuid::new_v4().to_string(),
                status: status.to_owned(),
                result: None,
                heap: None,
                fs: None,
                error: None,
                started_at: Timestamp::now().to_string(),
                completed_at: None,
                artifacts: json!([]),
            },
            owner,
            console: String::new(),
            #[cfg(feature = "network")]
            observer: None,
            #[cfg(all(feature = "network", feature = "command"))]
            revision: 0,
            snapshot: None,
            #[cfg(all(feature = "network", feature = "command"))]
            work: None,
        }
    }

    fn finish(&mut self, run: &mut engine::Finished) {
        self.info.status = run.status.to_owned();
        self.info.error = run.error.clone();
        self.info.completed_at = Some(Timestamp::now().to_string());
        self.info.artifacts = json!(run.artifacts.metadata());
        self.console.clone_from(&run.output);
        #[cfg(not(feature = "network"))]
        if let Some(image) = run.image.take() {
            self.info.heap = Some(image.id);
            self.snapshot = Some(image.encoded);
        }
    }

    pub fn summary(&self, owner: &[u8; 32]) -> Option<ExecutionSummary> {
        (&self.owner == owner).then(|| ExecutionSummary {
            id: self.info.execution_id.clone(),
            status: self.info.status.clone(),
            started_at: self.info.started_at.clone(),
            completed_at: self.info.completed_at.clone(),
        })
    }
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum Summary {
    Inline {
        #[serde(skip_serializing_if = "Option::is_none")]
        execution_id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        heap: Option<String>,
        #[serde(flatten)]
        result: StatelessResult,
    },
    #[cfg(all(feature = "network", feature = "command"))]
    Queued {
        execution_id: String,
        status: &'static str,
    },
}

#[derive(Serialize)]
pub struct Receipt {
    #[serde(flatten)]
    pub summary: Summary,
    #[serde(skip_serializing_if = "Artifacts::is_empty")]
    pub artifacts: Artifacts,
}

#[derive(Debug)]
pub enum Error {
    ArtifactStorage,
    ArtifactFull,
    ArtifactMissing,
    InvalidKey,
    #[cfg(feature = "network")]
    InvalidHeap,
    #[cfg(all(feature = "network", feature = "command"))]
    JobUnavailable,
    #[cfg(all(feature = "network", feature = "command"))]
    NotActive,
    #[cfg(feature = "network")]
    HeapMissing,
    InvalidId,
    InvalidRange,
    NotFound,
    Denied,
    Policy,
    Storage,
    Commit,
}

impl From<policy::Error> for Error {
    fn from(error: policy::Error) -> Self {
        match error {
            policy::Error::Denied => Self::Denied,
            policy::Error::Config => Self::Policy,
        }
    }
}

impl Error {
    pub fn message(&self) -> &'static str {
        match self {
            Self::ArtifactStorage => "Artifact storage unavailable",
            Self::ArtifactFull => "Artifact storage is full",
            Self::ArtifactMissing => "Artifact not found",
            Self::InvalidKey => "Expected an artifact key of 1 to 256 bytes",
            Self::InvalidId => "Expected a canonical UUID v4 execution_id",
            Self::InvalidRange => "line_offset, line_limit and byte_limit must be positive",
            Self::NotFound => "Execution not found",
            Self::Denied => policy::Error::Denied.message(),
            Self::Policy => policy::Error::Config.message(),
            #[cfg(feature = "network")]
            Self::InvalidHeap => {
                "Expected a lower-case SHA-256 heap ID and enabled execution history"
            }
            #[cfg(all(feature = "network", feature = "command"))]
            Self::JobUnavailable => {
                "Background execution requires a WASIX worker and volume history"
            }
            #[cfg(all(feature = "network", feature = "command"))]
            Self::NotActive => "Execution is no longer active",
            #[cfg(feature = "network")]
            Self::HeapMissing => "Heap snapshot not found",
            Self::Storage => "Execution history unavailable",
            Self::Commit => {
                "Execution finished but saving its history failed. Check side effects before retrying."
            }
        }
    }
}

pub struct Executions {
    pub settings: Rc<Settings>,
    pub claims: Value,
    owner: [u8; 32],
    history: Option<Arc<dyn History>>,
    #[cfg(feature = "network")]
    heaps: Option<Arc<dyn heap::HeapStore>>,
    artifacts: Option<Arc<dyn Store>>,
    #[cfg(all(feature = "network", feature = "command"))]
    queue: Option<wasix::Queue>,
}

impl Executions {
    #[cfg(not(feature = "network"))]
    pub fn embedded(settings: Rc<Settings>) -> Self {
        Self {
            settings,
            claims: json!({}),
            owner: [0; 32],
            history: Some(Arc::new(Memory::default())),
            artifacts: Some(Arc::new(artifact_store::Memory::default())),
            #[cfg(all(feature = "network", feature = "command"))]
            queue: None,
        }
    }

    pub fn policy(&self) -> Result<Policy, Error> {
        Ok(Policy::load(&self.claims, self.settings.clone())?)
    }

    #[cfg(feature = "command")]
    pub fn stdio() -> Result<Self, Error> {
        Self::open(
            "stdio",
            json!({}),
            [0; 32],
            Some(Arc::new(Memory::default())),
            Some(Arc::new(artifact_store::Memory::default())),
        )
    }

    #[cfg(feature = "command")]
    pub fn http(claims: Value, owner: [u8; 32]) -> Result<Self, Error> {
        Self::open("http", claims, owner, None, None)
    }

    #[cfg(feature = "command")]
    fn open(
        transport: &'static str,
        claims: Value,
        owner: [u8; 32],
        default_history: Option<Arc<dyn History>>,
        default_artifacts: Option<Arc<dyn Store>>,
    ) -> Result<Self, Error> {
        let history: Option<Arc<dyn History>> = match env::var("MCP_JS_EXECUTIONS").as_deref() {
            Err(env::VarError::NotPresent) => default_history,
            Ok("off") => None,
            Ok("volume") => Some(Arc::new(crate::history::Volume::open()?)),
            _ => return Err(Error::Storage),
        };
        let artifacts: Option<Arc<dyn Store>> = match env::var("MCP_JS_ARTIFACTS").as_deref() {
            Err(env::VarError::NotPresent) => default_artifacts,
            Ok("off") => None,
            Ok("volume") => Some(Arc::new(artifact_store::Volume::open(owner)?)),
            _ => return Err(Error::ArtifactStorage),
        };
        Ok(Self {
            settings: Settings::command(transport)?,
            claims,
            owner,
            #[cfg(feature = "network")]
            heaps: history.clone().map(|h| heap::history_store(h, owner)),
            history,
            artifacts,
            #[cfg(feature = "network")]
            queue: wasix::Queue::configured()?,
        })
    }

    pub fn has_history(&self) -> bool {
        self.history.is_some()
    }

    pub fn has_artifacts(&self) -> bool {
        self.artifacts.is_some()
    }

    fn artifact_access(&self) -> Result<Access, Error> {
        let store = self.artifacts.clone().ok_or(Error::ArtifactMissing)?;
        Ok(Access::new(store, self.policy()?))
    }

    fn read(&self, capability: &str, id: &str) -> Result<(Record, Policy), Error> {
        let history = self.history.as_deref().ok_or(Error::NotFound)?;
        let uuid = Uuid::parse_str(id).map_err(|_| Error::InvalidId)?;
        if uuid.get_version_num() != 4
            || uuid.get_variant() != uuid::Variant::RFC4122
            || uuid.to_string() != id
        {
            return Err(Error::InvalidId);
        }
        let policy = self.policy()?;
        if !policy.allow(capability, &json!({"execution_id": id})) {
            return Err(Error::Denied);
        }
        let record = history.find(id)?;
        (record.owner == self.owner)
            .then_some((record, policy))
            .ok_or(Error::NotFound)
    }

    pub fn schema(&self) -> Value {
        #[cfg(all(feature = "network", feature = "command"))]
        {
            self.command_schema()
        }
        #[cfg(all(feature = "network", not(feature = "command")))]
        {
            let mut schema = engine::input_schema();
            heap::Heap::schema(&mut schema);
            schema
        }
        #[cfg(not(feature = "network"))]
        engine::input_schema()
    }

    pub fn run(&self, input: RunJs) -> Result<Receipt, Error> {
        futures::executor::block_on(self.submit(input))
    }
}

#[async_trait::async_trait(?Send)]
trait Dispatch {
    async fn dispatch(
        self: Box<Self>,
        service: &Executions,
        input: RunJs,
        policy: Policy,
    ) -> Result<Receipt, Error>;
}

struct Immediate(Option<Box<dyn engine::Checkpoint>>);

impl Submit<RunJs> for Executions {
    type Receipt = Receipt;
    type SubmitError = Error;

    async fn submit(&self, input: RunJs) -> Result<Receipt, Error> {
        let policy = self.policy()?.authorize(input.code_bytes())?;
        #[cfg(all(feature = "network", feature = "command"))]
        let dispatcher = self.plan(&input, &policy).await?;
        #[cfg(all(feature = "network", not(feature = "command")))]
        let dispatcher = Box::new(Immediate(
            heap::Heap::load(self, &input, &policy)
                .await?
                .map(heap::Heap::boxed),
        ));
        #[cfg(not(feature = "network"))]
        let dispatcher = Box::new(Immediate(None));
        dispatcher.dispatch(self, input, policy).await
    }
}

impl Immediate {
    fn evaluate(
        self,
        service: &Executions,
        input: RunJs,
        policy: Policy,
        id: Option<String>,
        observer: Rc<dyn engine::Observer>,
    ) -> engine::Finished {
        let outputs = Artifacts::new(service.artifacts.clone(), id);
        engine::run_js(input, policy, outputs, observer, self.0)
    }

    /// Inline and observed executions share the evaluator, artifact handling
    /// and heap publication. Only the caller's scheduling policy differs.
    async fn execute(
        self,
        service: &Executions,
        input: RunJs,
        policy: Policy,
        row: Option<&mut Record>,
        observer: Rc<dyn engine::Observer>,
    ) -> Result<engine::Finished, Error> {
        let id = row.as_deref().map(|row| row.info.execution_id.clone());
        let mut finished = self.evaluate(service, input, policy, id, observer);
        if let Some(row) = row {
            #[cfg(feature = "network")]
            heap::Heap::finish(service, row, &mut finished).await?;
            #[cfg(not(feature = "network"))]
            row.finish(&mut finished);
        }
        Ok(finished)
    }
}

#[async_trait::async_trait(?Send)]
impl Dispatch for Immediate {
    async fn dispatch(
        self: Box<Self>,
        service: &Executions,
        input: RunJs,
        policy: Policy,
    ) -> Result<Receipt, Error> {
        let slot = service
            .history
            .as_deref()
            .map(History::prepare)
            .transpose()?;
        let mut record = slot.as_ref().map(|_| Record::new(service.owner, "running"));
        let execution_id = record.as_ref().map(|r| r.info.execution_id.clone());
        let finished = self
            .execute(
                service,
                input,
                policy,
                record.as_mut(),
                Rc::new(engine::Inline),
            )
            .await?;
        let heap = record.as_ref().and_then(|row| row.info.heap.clone());
        if let (Some(slot), Some(row)) = (slot, record) {
            slot.save(row).map_err(|_| Error::Commit)?;
        }
        let engine::Finished {
            mut output,
            error,
            artifacts,
            ..
        } = finished;

        // Only the inline view drops the final separator. Preserve newlines
        // supplied by the script and the distinction between no output and
        // one empty console.log() in history.
        if output.ends_with('\n') {
            output.pop();
        }
        let result = match error {
            None => StatelessResult::Completed { output },
            Some(error) => StatelessResult::Failed {
                output,
                error: Some(error),
            },
        };
        Ok(Receipt {
            summary: Summary::Inline {
                execution_id,
                heap,
                result,
            },
            artifacts,
        })
    }
}

impl ExecutionService for Executions {
    type Error = Error;

    fn execution_summaries(&self) -> Result<Vec<ExecutionSummary>, Error> {
        let history = self.history.as_deref().ok_or(Error::NotFound)?;
        let policy = self.policy()?;
        if !policy.allow("list_executions", &json!({})) {
            return Err(Error::Denied);
        }
        let mut summaries = history.summaries(&self.owner)?;
        summaries.retain(|row| policy.allow("get_execution", &json!({"execution_id": row.id})));
        Ok(summaries)
    }

    fn execution_info(&self, id: &str) -> Result<ExecutionDetails, Error> {
        let (mut record, policy) = self.read("get_execution", id)?;
        let metadata = record.info.artifacts.as_array_mut().ok_or(Error::Storage)?;
        metadata.retain(|item| {
            item["key"]
                .as_str()
                .is_some_and(|key| policy.artifact_visible(key))
        });
        Ok(record.info)
    }

    fn execution_output(&self, id: &str, query: OutputQuery) -> Result<ExecutionOutput, Error> {
        if [query.line_offset, query.line_limit, query.byte_limit].contains(&Some(0)) {
            return Err(Error::InvalidRange);
        }
        let (record, _) = self.read("get_execution_output", id)?;
        #[cfg(feature = "network")]
        let record = record.with_live_console();
        let page = query
            .read_text(&record.console)
            .map_err(|_| Error::Storage)?;
        Ok(ExecutionOutput {
            execution_id: record.info.execution_id,
            status: record.info.status,
            page,
        })
    }
}

impl ArtifactService for Executions {
    type Error = Error;

    fn stored_artifact(&self, key: &str) -> Result<Artifact, Error> {
        self.artifact_access()?
            .get(key)?
            .ok_or(Error::ArtifactMissing)
    }

    fn artifact_catalog(&self) -> Result<Vec<ArtifactMeta>, Error> {
        self.artifact_access()?.list()
    }
}
