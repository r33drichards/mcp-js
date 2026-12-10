use std::future::Future;
use std::sync::{Arc, LazyLock};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Maximum body returned by `fetch()` or loaded as a network module.
pub(crate) const MAX_NETWORK_BODY_BYTES: usize = 16 * 1024 * 1024;
/// Maximum bytes collected independently from subprocess stdout and stderr.
pub(crate) const MAX_SUBPROCESS_STREAM_BYTES: usize = 4 * 1024 * 1024;

// One network response can retain its raw 16 MiB body, a 22 MiB base64
// representation, and a similarly sized JSON serialization at the same time.
// Reserving the complete peak before reading also covers module decoding and
// the worst-case UTF-8 replacement expansion of the smaller process streams.
const OPERATION_RESERVATION_BYTES: usize = 64 * 1024 * 1024;
const GLOBAL_NATIVE_IO_BUDGET_BYTES: usize = 256 * 1024 * 1024;

static GLOBAL_NATIVE_IO_BUDGET: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(GLOBAL_NATIVE_IO_BUDGET_BYTES)));
static FALLBACK_NATIVE_IO_BUDGET: LazyLock<NativeIoBudget> = LazyLock::new(NativeIoBudget::default);

/// Run the native future on its own Tokio task. If V8 drops the op (for
/// example, when an execution ends), dropping the set also aborts the task
/// and releases any pending or held memory reservation.
pub(crate) async fn run_native_io_task<F>(future: F) -> Result<F::Output, tokio::task::JoinError>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let mut tasks = tokio::task::JoinSet::new();
    tasks.spawn(future);
    tasks.join_next().await.expect("one native I/O task was spawned")
}

/// Native-output budget shared by all fetch, module, and subprocess producers
/// in one JavaScript execution. The process-wide semaphore independently caps
/// the same allocations across concurrent executions.
#[derive(Clone, Debug)]
pub(crate) struct NativeIoBudget {
    execution: Arc<Semaphore>,
}

impl Default for NativeIoBudget {
    fn default() -> Self {
        Self {
            execution: Arc::new(Semaphore::new(OPERATION_RESERVATION_BYTES)),
        }
    }
}

pub(crate) struct NativeIoPermit {
    _execution: OwnedSemaphorePermit,
    _global: OwnedSemaphorePermit,
}

impl NativeIoBudget {
    /// Shared fallback for lower-level runtimes that install an op extension
    /// directly instead of using the normal execution constructors.
    pub(crate) fn fallback() -> Self {
        FALLBACK_NATIVE_IO_BUDGET.clone()
    }

    /// Reserve enough native memory for the producer's bounded raw output and
    /// all encoding/serialization copies. Holding one full execution budget
    /// serializes concurrent producers within an execution instead of letting
    /// many individually bounded outputs exhaust the host together.
    pub(crate) async fn reserve_operation(
        &self,
        operation: &str,
    ) -> Result<NativeIoPermit, String> {
        let permits = u32::try_from(OPERATION_RESERVATION_BYTES)
            .expect("native I/O reservation must fit in u32");
        let execution = self
            .execution
            .clone()
            .acquire_many_owned(permits)
            .await
            .map_err(|_| format!("{operation}: execution native I/O budget closed"))?;
        let global = GLOBAL_NATIVE_IO_BUDGET
            .clone()
            .acquire_many_owned(permits)
            .await
            .map_err(|_| format!("{operation}: global native I/O budget closed"))?;
        Ok(NativeIoPermit {
            _execution: execution,
            _global: global,
        })
    }
}

fn validate_declared_length(
    declared: Option<u64>,
    limit: usize,
    label: &str,
) -> Result<(), String> {
    if declared.is_some_and(|length| length > limit as u64) {
        return Err(format!("{label} exceeds {limit}-byte limit"));
    }
    Ok(())
}

fn append_limited(
    output: &mut Vec<u8>,
    chunk: &[u8],
    limit: usize,
    label: &str,
) -> Result<(), String> {
    if chunk.len() > limit.saturating_sub(output.len()) {
        return Err(format!("{label} exceeds {limit}-byte limit"));
    }
    output.extend_from_slice(chunk);
    Ok(())
}

/// Stream a response into a bounded buffer. Both a declared oversized body and
/// an oversized chunked/incorrectly-declared body are rejected before the
/// complete producer output can be allocated.
pub(crate) async fn read_response_limited(
    mut response: reqwest::Response,
    limit: usize,
    label: &str,
) -> Result<Vec<u8>, String> {
    let declared = response.content_length();
    validate_declared_length(declared, limit, label)?;

    let capacity = declared
        .and_then(|length| usize::try_from(length).ok())
        .unwrap_or(0);
    let mut output = Vec::with_capacity(capacity);
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| format!("failed to read {label}: {error}"))?
    {
        append_limited(&mut output, &chunk, limit, label)?;
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelling_the_op_releases_its_native_reservation() {
        let budget = NativeIoBudget::default();
        let expected_permits = budget.execution.available_permits();
        let operation_budget = budget.clone();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let (stopped_tx, stopped_rx) = tokio::sync::oneshot::channel::<()>();
        let op = tokio::spawn(run_native_io_task(async move {
            // Drop the reservation before signaling that this worker has stopped.
            let _stopped = stopped_tx;
            let _permit = operation_budget.reserve_operation("test").await.unwrap();
            ready_tx.send(()).unwrap();
            std::future::pending::<()>().await;
        }));

        ready_rx.await.unwrap();
        assert_eq!(budget.execution.available_permits(), 0);
        op.abort();
        assert!(op.await.unwrap_err().is_cancelled());
        tokio::time::timeout(std::time::Duration::from_secs(2), stopped_rx)
            .await
            .expect("cancelling the op must also cancel the worker")
            .unwrap_err();
        assert_eq!(budget.execution.available_permits(), expected_permits);
    }

    #[test]
    fn declared_length_above_limit_is_rejected() {
        let error = validate_declared_length(Some(9), 8, "response").unwrap_err();
        assert_eq!(error, "response exceeds 8-byte limit");
        assert!(validate_declared_length(Some(8), 8, "response").is_ok());
    }

    #[test]
    fn streamed_length_above_limit_is_rejected() {
        let mut output = Vec::new();
        append_limited(&mut output, b"abcd", 8, "response").unwrap();
        append_limited(&mut output, b"efgh", 8, "response").unwrap();
        let error = append_limited(&mut output, b"i", 8, "response").unwrap_err();

        assert_eq!(output, b"abcdefgh");
        assert_eq!(error, "response exceeds 8-byte limit");
    }
}
