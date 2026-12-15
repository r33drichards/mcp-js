use std::fs::{File, OpenOptions, TryLockError};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock, Weak};
use std::time::Duration;

use tempfile::TempDir;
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

const WORKER_IO_SLOTS: usize = GLOBAL_NATIVE_IO_BUDGET_BYTES / OPERATION_RESERVATION_BYTES;
static SUPERVISOR_POOL: Mutex<Weak<TempDir>> = Mutex::new(Weak::new());
static CHILD_POOL: OnceLock<PathBuf> = OnceLock::new();

pub(super) fn install_child_pool(path: PathBuf) -> Result<(), String> {
    CHILD_POOL
        .set(path)
        .map_err(|_| "Execution worker native I/O pool already set".to_string())
}

fn supervisor_pool() -> Option<Arc<TempDir>> {
    SUPERVISOR_POOL
        .lock()
        .expect("native I/O pool mutex poisoned")
        .upgrade()
}

/// All supervisor configurations in this process share the same pool. Drain
/// existing in-process reservations before making it visible to workers so
/// embedded executions already in flight also count toward the same limit.
pub(super) async fn worker_io_pool(root: &Path) -> io::Result<Arc<TempDir>> {
    if let Some(pool) = supervisor_pool() {
        return Ok(pool);
    }
    let _drained = GLOBAL_NATIVE_IO_BUDGET
        .acquire_many(GLOBAL_NATIVE_IO_BUDGET_BYTES as u32)
        .await
        .map_err(io::Error::other)?;
    if let Some(pool) = supervisor_pool() {
        return Ok(pool);
    }
    let pool = Arc::new(create_worker_pool(root)?);
    *SUPERVISOR_POOL
        .lock()
        .expect("native I/O pool mutex poisoned") = Arc::downgrade(&pool);
    Ok(pool)
}

fn create_worker_pool(root: &Path) -> io::Result<TempDir> {
    let pool = super::execution_worker::private_worker_dir(root, "native-io-")?;
    for slot in 0..WORKER_IO_SLOTS {
        File::create_new(pool.path().join(slot.to_string()))?;
    }
    Ok(pool)
}

fn try_shared_slot(pool: &Path) -> io::Result<Option<File>> {
    for slot in 0..WORKER_IO_SLOTS {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(pool.join(slot.to_string()))?;
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(TryLockError::WouldBlock) => continue,
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
    Ok(None)
}

/// The open file owns the lease. The OS releases it on cancellation or worker
/// exit, including fatal exits with no Rust destructors. CPU-only work uses no slot.
async fn shared_slot(pool: &Path) -> io::Result<File> {
    loop {
        if let Some(file) = try_shared_slot(pool)? {
            return Ok(file);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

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
    tasks
        .join_next()
        .await
        .expect("one native I/O task was spawned")
}

/// Native-output budget shared by all fetch, module, and subprocess producers
/// in one JavaScript execution. The process semaphore and, for supervised
/// executions, the shared slot pool enforce the aggregate memory ceiling.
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
    _shared_slot: Option<File>,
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
        self.reserve(operation, OPERATION_RESERVATION_BYTES).await
    }

    /// A proxy response is bounded more tightly than a fetch body. Leave
    /// room for concurrent calls while charging parsed and serialized copies.
    pub(crate) async fn reserve_mcp_response(&self) -> Result<NativeIoPermit, String> {
        self.reserve("mcp", 4 * crate::mcp_proxy::MAX_RESPONSE_BYTES).await
    }

    async fn reserve(&self, operation: &str, bytes: usize) -> Result<NativeIoPermit, String> {
        let permits = u32::try_from(bytes)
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
        let supervisor = supervisor_pool();
        let pool = CHILD_POOL
            .get()
            .map(PathBuf::as_path)
            .or_else(|| supervisor.as_ref().map(|dir| dir.path()));
        let shared = match pool {
            Some(path) => Some(shared_slot(path).await.map_err(|error| {
                format!("{operation}: shared native I/O budget unavailable: {error}")
            })?),
            None => None,
        };
        Ok(NativeIoPermit {
            _execution: execution,
            _global: global,
            _shared_slot: shared,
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

    #[tokio::test]
    async fn independent_workers_share_the_limit_and_release_their_slot() {
        const CHILD_PATH: &str = "TEST_NATIVE_IO_SLOT_DIR";
        const EXPECT_CAPACITY: &str = "TEST_NATIVE_IO_SLOT_FREE";
        if let Some(path) = std::env::var_os(CHILD_PATH) {
            let path = PathBuf::from(path);
            install_child_pool(path.clone()).unwrap();
            let budget = NativeIoBudget::default();
            let reservation = budget.reserve_operation("test");
            tokio::pin!(reservation);
            if std::env::var(EXPECT_CAPACITY).unwrap() == "true" {
                let std::task::Poll::Ready(result) = futures::poll!(&mut reservation) else {
                    panic!("one slot should be available");
                };
                let _permit = result.unwrap();
                assert!(try_shared_slot(&path).unwrap().is_none());
            } else {
                assert!(futures::poll!(&mut reservation).is_pending());
            }
            return;
        }

        let root = tempfile::tempdir().unwrap();
        let pool = create_worker_pool(root.path()).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                pool.path().metadata().unwrap().permissions().mode() & 0o077,
                0
            );
        }
        let mut held: Vec<_> = (0..WORKER_IO_SLOTS)
            .map(|_| try_shared_slot(pool.path()).unwrap().unwrap())
            .collect();
        let probe = |capacity: bool| {
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "engine::native_io::tests::independent_workers_share_the_limit_and_release_their_slot"])
                .env(CHILD_PATH, pool.path())
                .env(EXPECT_CAPACITY, capacity.to_string())
                .output().unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stdout)
            );
            assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
        };
        probe(false);
        held.pop();
        probe(true);
        assert!(try_shared_slot(pool.path()).unwrap().is_some());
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
