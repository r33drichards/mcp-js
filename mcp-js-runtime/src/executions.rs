//! QuickJS always settles before replying. Only a host with a history
//! backend issues IDs. No guest code or heap is kept with an execution.
#[cfg(feature = "command")]
use std::env;
use std::rc::Rc;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::artifact_service::{Artifact, ArtifactMeta, ArtifactService};
use crate::artifact_store::{self, Store};
use crate::artifacts::{Access, Artifacts};
use crate::console_page::OutputQuery;
use crate::embedded::Settings;
use crate::engine::{self, RunJs, StatelessResult};
use crate::execution_service::{
    ExecutionDetails, ExecutionOutput, ExecutionService, ExecutionSummary, Submit,
};
use crate::history::{History, Memory, Reservation};
use crate::policy::{self, Policy};

#[derive(Clone, Serialize, Deserialize)]
pub struct Record {
    pub info: ExecutionDetails,
    owner: [u8; 32],
    console: String,
}

impl Record {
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
pub struct Summary {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_id: Option<String>,
    #[serde(flatten)]
    pub result: StatelessResult,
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
    history: Option<Box<dyn History>>,
    artifacts: Option<Rc<dyn Store>>,
}

impl Executions {
    pub fn embedded(settings: Rc<Settings>) -> Self {
        Self {
            settings,
            claims: json!({}),
            owner: [0; 32],
            history: Some(Box::new(Memory::default())),
            artifacts: Some(Rc::new(artifact_store::Memory::default())),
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
            Some(Box::new(Memory::default())),
            Some(Rc::new(artifact_store::Memory::default())),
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
        default_history: Option<Box<dyn History>>,
        default_artifacts: Option<Rc<dyn Store>>,
    ) -> Result<Self, Error> {
        let history: Option<Box<dyn History>> = match env::var("MCP_JS_EXECUTIONS").as_deref() {
            Err(env::VarError::NotPresent) => default_history,
            Ok("off") => None,
            Ok("volume") => Some(Box::new(crate::history::Volume::open()?)),
            _ => return Err(Error::Storage),
        };
        let artifacts: Option<Rc<dyn Store>> = match env::var("MCP_JS_ARTIFACTS").as_deref() {
            Err(env::VarError::NotPresent) => default_artifacts,
            Ok("off") => None,
            Ok("volume") => Some(Rc::new(artifact_store::Volume::open(owner)?)),
            _ => return Err(Error::ArtifactStorage),
        };
        Ok(Self {
            settings: Settings::command(transport)?,
            claims,
            owner,
            history,
            artifacts,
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

    pub fn run(&self, input: RunJs) -> Result<Receipt, Error> {
        // Both WASI transports are synchronous. The shared submission
        // interface also supports native futures that schedule work on Tokio.
        futures::executor::block_on(self.submit(input))
    }
}

struct Pending<'a> {
    slot: Box<dyn Reservation + 'a>,
    id: String,
    started_at: Timestamp,
}

impl<'a> Pending<'a> {
    fn begin(history: &'a dyn History) -> Result<Self, Error> {
        Ok(Self {
            slot: history.prepare()?,
            id: Uuid::new_v4().to_string(),
            started_at: Timestamp::now(),
        })
    }

    fn finish(self, owner: [u8; 32], run: &engine::Finished) -> Result<String, Error> {
        self.slot
            .save(Record {
                info: ExecutionDetails {
                    execution_id: self.id.clone(),
                    status: run.status.to_owned(),
                    result: None,
                    heap: None,
                    fs: None,
                    error: run.error.clone(),
                    started_at: self.started_at.to_string(),
                    completed_at: Some(Timestamp::now().to_string()),
                    artifacts: json!(run.artifacts.metadata()),
                },
                owner,
                console: run.output.clone(),
            })
            .map_err(|_| Error::Commit)?;
        Ok(self.id)
    }
}

impl Submit<RunJs> for Executions {
    type Receipt = Receipt;
    type SubmitError = Error;

    async fn submit(&self, input: RunJs) -> Result<Receipt, Error> {
        let policy = self.policy()?.authorize(input.code_bytes())?;
        let pending = self.history.as_deref().map(Pending::begin).transpose()?;
        let outputs = Artifacts::new(
            self.artifacts.clone(),
            pending.as_ref().map(|run| run.id.clone()),
        );
        let finished = engine::run_js(input, policy, outputs);
        let execution_id = pending
            .map(|run| run.finish(self.owner, &finished))
            .transpose()?;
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
            summary: Summary {
                execution_id,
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
