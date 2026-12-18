//! Adapter over the existing V8 scheduler and indexed execution registry.
use super::artifact_service::{Artifact, ArtifactMeta, ArtifactService};
use super::console_page::OutputQuery;
use super::execution_service::{
    ExecutionDetails, ExecutionOutput, ExecutionService, ExecutionSummary, Submit,
};
use super::{Engine, ExecutionRequest, NativeExecution, RuntimeError};

impl Submit<NativeExecution> for Engine {
    type Receipt = String;
    type SubmitError = String;

    async fn submit(&self, request: NativeExecution) -> Result<String, String> {
        self.run_js_inner(request).await
    }
}

// The public REST and FFI request goes through lifecycle checks and validation
// before the scheduler receives its native input.
impl Submit<ExecutionRequest> for Engine {
    type Receipt = String;
    type SubmitError = RuntimeError;

    async fn submit(&self, request: ExecutionRequest) -> Result<String, RuntimeError> {
        self.submit_execution(request).await
    }
}

impl ExecutionService for Engine {
    type Error = RuntimeError;

    fn execution_summaries(&self) -> Result<Vec<ExecutionSummary>, RuntimeError> {
        self.list_executions()
    }

    fn execution_info(&self, id: &str) -> Result<ExecutionDetails, RuntimeError> {
        let info = self.get_execution(id.to_owned())?;
        Ok(ExecutionDetails {
            execution_id: info.id,
            status: info.status,
            result: info.result,
            heap: info.heap,
            fs: info.fs,
            error: info.error,
            started_at: info.started_at,
            completed_at: info.completed_at,
            artifacts: serde_json::json!(info.artifacts),
        })
    }

    fn execution_output(
        &self,
        id: &str,
        query: OutputQuery,
    ) -> Result<ExecutionOutput, RuntimeError> {
        let status = self
            .get_execution(id.to_owned())
            .map(|info| info.status)
            .unwrap_or_else(|_| "unknown".to_owned());
        let page = self.get_execution_output(
            id.to_owned(),
            query.line_offset,
            query.line_limit,
            query.byte_offset,
            query.byte_limit,
        )?;
        Ok(ExecutionOutput {
            execution_id: id.to_owned(),
            status,
            page,
        })
    }
}

impl ArtifactService for Engine {
    type Error = String;

    fn stored_artifact(&self, key: &str) -> Result<Artifact, String> {
        self.get_artifact(key)
    }

    fn artifact_catalog(&self) -> Result<Vec<ArtifactMeta>, String> {
        self.list_artifacts()
    }
}
