//! QuickJS always settles before replying. Only a host with a history
//! backend issues IDs. No guest code or heap is kept with an execution.
use std::env;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::artifacts::Artifacts;
use crate::console_page::OutputQuery;
use crate::engine::{self, RunJs, StatelessResult};
use crate::execution_service::{ExecutionDetails, ExecutionOutput, ExecutionService, Submit};
use crate::history::{History, Memory, Reservation, Volume};
use crate::policy::{self, Policy};

#[derive(Clone, Serialize, Deserialize)]
pub struct Record {
    pub info: ExecutionDetails,
    owner: [u8; 32],
    console: String,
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
    pub claims: Value,
    owner: [u8; 32],
    history: Option<Box<dyn History>>,
}

impl Executions {
    pub fn stdio() -> Result<Self, Error> {
        Self::open(json!({}), [0; 32], Some(Box::new(Memory::default())))
    }

    pub fn http(claims: Value, owner: [u8; 32]) -> Result<Self, Error> {
        Self::open(claims, owner, None)
    }

    fn open(
        claims: Value,
        owner: [u8; 32],
        default: Option<Box<dyn History>>,
    ) -> Result<Self, Error> {
        let history: Option<Box<dyn History>> = match env::var("MCP_JS_EXECUTIONS").as_deref() {
            Err(env::VarError::NotPresent) => default,
            Ok("off") => None,
            Ok("volume") => Some(Box::new(Volume::open()?)),
            _ => return Err(Error::Storage),
        };
        Ok(Self {
            claims,
            owner,
            history,
        })
    }

    pub fn has_history(&self) -> bool {
        self.history.is_some()
    }

    fn read(&self, capability: &str, id: &str) -> Result<Record, Error> {
        let history = self.history.as_deref().ok_or(Error::NotFound)?;
        let uuid = Uuid::parse_str(id).map_err(|_| Error::InvalidId)?;
        if uuid.get_version_num() != 4
            || uuid.get_variant() != uuid::Variant::RFC4122
            || uuid.to_string() != id
        {
            return Err(Error::InvalidId);
        }
        let policy = Policy::load(&self.claims)?;
        if !policy.allow(capability, &json!({"execution_id": id})) {
            return Err(Error::Denied);
        }
        let record = history.find(id)?;
        (record.owner == self.owner)
            .then_some(record)
            .ok_or(Error::NotFound)
    }

    pub fn run(&self, input: RunJs) -> Result<Receipt, Error> {
        // Both WASI transports are synchronous. The shared submission
        // interface also supports native futures that schedule work on Tokio.
        futures_executor::block_on(self.submit(input))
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
        let policy = Policy::authorize(&self.claims, input.code_bytes())?;
        let pending = self.history.as_deref().map(Pending::begin).transpose()?;
        let finished = engine::run_js(input, policy);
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

    fn execution_info(&self, id: &str) -> Result<ExecutionDetails, Error> {
        self.read("get_execution", id).map(|record| record.info)
    }

    fn execution_output(&self, id: &str, query: OutputQuery) -> Result<ExecutionOutput, Error> {
        if [query.line_offset, query.line_limit, query.byte_limit].contains(&Some(0)) {
            return Err(Error::InvalidRange);
        }
        let record = self.read("get_execution_output", id)?;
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
