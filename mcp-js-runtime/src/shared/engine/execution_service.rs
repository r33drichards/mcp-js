//! Execution lifecycle shared by the native V8 and WASI QuickJS transports.
//! The service owns scheduling and retention. A receipt can be an immediate
//! handle or include inline output from an already finished execution.
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::console_page::{ConsoleOutputPage, OutputQuery};

pub trait ExecutionService {
    type Error;

    fn execution_summaries(&self) -> Result<Vec<ExecutionSummary>, Self::Error>;
    fn execution_info(&self, id: &str) -> Result<ExecutionDetails, Self::Error>;
    fn execution_output(
        &self,
        id: &str,
        query: OutputQuery,
    ) -> Result<ExecutionOutput, Self::Error>;
}

/// A local execution may own thread-bound engine values across the await.
#[allow(async_fn_in_trait)]
pub trait Submit<Request>: ExecutionService {
    type Receipt;
    type SubmitError;

    async fn submit(&self, request: Request) -> Result<Self::Receipt, Self::SubmitError>;
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ExecutionDetails {
    pub execution_id: String,
    pub status: String,
    pub result: Option<String>,
    pub heap: Option<String>,
    pub fs: Option<String>,
    pub error: Option<String>,
    pub started_at: String,
    pub completed_at: Option<String>,
    pub artifacts: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionOutput {
    pub execution_id: String,
    pub status: String,
    #[serde(flatten)]
    pub page: ConsoleOutputPage,
}

host_record! {
    /// Summary returned by `list()`.
    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct ExecutionSummary {
        #[serde(rename = "execution_id")]
        pub id: String,
        pub status: String,
        pub started_at: String,
        pub completed_at: Option<String>,
    }
}
