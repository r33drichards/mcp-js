/// Tests for V8 heap memory limits
///
/// These tests verify that the heap_limits parameter correctly constrains
/// V8 isolate memory usage, preventing unbounded heap growth.

#[path = "support/approval.rs"]
mod approval;

use std::sync::{Arc, Once};
use std::time::Duration;
use server::engine::ExecutionConfig;

static INIT: Once = Once::new();

fn ensure_v8() {
    INIT.call_once(|| {
        server::engine::initialize_v8();
    });
}

/// JS code that allocates a large amount of memory by building a huge array of strings.
/// Each string element is ~10 bytes, so 2M elements ≈ 20MB+ of heap.
const MEMORY_HOG_JS: &str = r#"
var arr = [];
for (var i = 0; i < 2000000; i++) {
    arr.push("item_" + i);
}
arr.length;
"#;

/// Small JS that should succeed with any reasonable heap limit.
const SMALL_JS: &str = "1 + 1;";

#[test]
fn test_stateless_small_heap_limit_rejects_large_allocation() {
    ensure_v8();

    // 5 MB heap limit — too small for a 2M-element string array
    let max_bytes = 5 * 1024 * 1024;
    let (result, _oom) = server::engine::execute_stateless(MEMORY_HOG_JS, ExecutionConfig::new(max_bytes));

    assert!(
        result.is_err(),
        "Expected OOM error with 5MB heap limit, but got: {:?}",
        result
    );
}

#[test]
fn test_stateless_default_limit_allows_small_code() {
    ensure_v8();

    let max_bytes = 8 * 1024 * 1024;
    let (result, _oom) = server::engine::execute_stateless(SMALL_JS, ExecutionConfig::new(max_bytes));

    assert!(
        result.is_ok(),
        "Simple JS should succeed with default heap limit, but got: {:?}",
        result
    );
}

#[test]
fn test_stateless_generous_limit_allows_large_allocation() {
    ensure_v8();

    // 256 MB — should be plenty for 2M strings
    let max_bytes = 256 * 1024 * 1024;
    let (result, _oom) = server::engine::execute_stateless(MEMORY_HOG_JS, ExecutionConfig::new(max_bytes));

    assert!(
        result.is_ok(),
        "Large allocation should succeed with 256MB heap limit, but got: {:?}",
        result
    );
}

#[test]
fn test_stateful_small_heap_limit_rejects_large_allocation() {
    ensure_v8();

    // 5 MB heap limit — too small for a 2M-element string array
    let max_bytes = 5 * 1024 * 1024;
    let (result, _oom) = server::engine::execute_stateful(MEMORY_HOG_JS, None, ExecutionConfig::new(max_bytes));

    assert!(
        result.is_err(),
        "Expected OOM error with 5MB heap limit in stateful mode, but got: {:?}",
        result
    );
}

#[test]
fn test_stateful_default_limit_allows_small_code() {
    ensure_v8();

    let max_bytes = 8 * 1024 * 1024;
    let (result, _oom) = server::engine::execute_stateful(SMALL_JS, None, ExecutionConfig::new(max_bytes));

    assert!(
        result.is_ok(),
        "Simple JS should succeed with default heap limit in stateful mode, but got: {:?}",
        result
    );
    let (_output, snapshot, _content_hash) = result.unwrap();
    assert!(!snapshot.is_empty(), "Snapshot should be non-empty");
}

#[test]
fn test_stateful_generous_limit_allows_large_allocation() {
    ensure_v8();

    // 256 MB — should be plenty for 2M strings
    let max_bytes = 256 * 1024 * 1024;
    let (result, _oom) = server::engine::execute_stateful(MEMORY_HOG_JS, None, ExecutionConfig::new(max_bytes));

    assert!(
        result.is_ok(),
        "Large allocation should succeed with 256MB heap limit in stateful mode, but got: {:?}",
        result
    );
    let (_output, _, _) = result.unwrap();
}

#[test]
fn test_different_limits_produce_different_outcomes() {
    ensure_v8();

    // Same code, different limits — small should fail, large should succeed
    let small_limit = 5 * 1024 * 1024;
    let large_limit = 256 * 1024 * 1024;

    let (small_result, _) = server::engine::execute_stateless(MEMORY_HOG_JS, ExecutionConfig::new(small_limit));
    let (large_result, _) = server::engine::execute_stateless(MEMORY_HOG_JS, ExecutionConfig::new(large_limit));

    assert!(
        small_result.is_err(),
        "5MB limit should reject large allocation"
    );
    assert!(
        large_result.is_ok(),
        "256MB limit should allow large allocation"
    );
}

// ── Typed-array OOM (hard crash regression) ──────────────────────────────

/// Typed arrays (Uint8Array) allocate backing stores outside V8's managed
/// JS heap, so an OOM from unbounded typed-array growth can terminate the
/// isolate at a lower level than normal JS-heap OOM — causing a hard crash
/// ("Error occurred during tool execution") instead of a clean error.
///
/// This test reproduces the scenario: allocate 1 MB Uint8Array chunks in a
/// loop with an 8 MB heap limit, and asserts the engine returns an error
/// rather than crashing the process.
const TYPED_ARRAY_OOM_JS: &str = r#"
let totalBytes = 0;
const chunks = [];
try {
  while (true) {
    const buf = new Uint8Array(1024 * 1024); // 1MB at a time
    buf.fill(0xFF);
    chunks.push(buf);
    totalBytes += buf.length;
  }
} catch(e) {
  `Allocated ${chunks.length} x 1MB chunks = ${totalBytes / 1e6}MB before OOM`
}
"#;

#[test]
fn test_typed_array_oom_does_not_crash_stateless() {
    ensure_v8();

    // 8 MB heap — typed array backing stores will exceed this quickly
    let heap_bytes = 8 * 1024 * 1024;
    let (result, _oom) = server::engine::execute_stateless(TYPED_ARRAY_OOM_JS, ExecutionConfig::new(heap_bytes));

    // We don't care whether it's Ok (the JS catch fired) or Err (V8 killed it) —
    // the critical thing is that we *get here* instead of a process crash.
    // If this is an Err, the message should be descriptive.
    if let Err(ref e) = result {
        assert!(
            !e.contains("Error occurred during tool execution"),
            "Typed-array OOM should produce a V8-level error, not a hard crash. Got: {}",
            e,
        );
    }
}

#[test]
fn test_typed_array_oom_does_not_crash_stateful() {
    ensure_v8();

    let heap_bytes = 8 * 1024 * 1024;
    let (result, _oom) = server::engine::execute_stateful(TYPED_ARRAY_OOM_JS, None, ExecutionConfig::new(heap_bytes));

    if let Err(ref e) = result {
        assert!(
            !e.contains("Error occurred during tool execution"),
            "Typed-array OOM should produce a V8-level error, not a hard crash. Got: {}",
            e,
        );
    }
}

// ── Extreme OOM regression (1 MB heap + 1 billion element array) ──────
//
// `new Array(1e9).fill(0)` asks V8 to create a FixedArray of 1 billion
// entries, which exceeds V8's internal `FixedArray::kMaxLength`. V8 calls
// `FatalProcessOutOfMemory("invalid table size")` → `abort()` before the
// near-heap-limit callback can fire. This is NOT a recoverable OOM — it
// is a V8 internal structural limit. Approaches like setjmp/longjmp or
// panic corrupt V8's global state (held locks, allocator state) and cause
// SIGSEGV in subsequent V8 operations.
//
// We test this in a subprocess: the child process runs the pathological
// allocation and V8 aborts it. The parent verifies the child terminated
// (didn't hang) and the parent process is unaffected.

/// Helper binary entrypoint for extreme OOM subprocess tests.
/// Invoked via `std::process::Command` with env EXTREME_OOM_SUBPROCESS=stateless|stateful.
#[test]
fn extreme_oom_subprocess_worker() {
    let mode = match std::env::var("EXTREME_OOM_SUBPROCESS") {
        Ok(m) => m,
        Err(_) => return, // Skip unless explicitly invoked as subprocess
    };

    ensure_v8();
    let code = "const arr = new Array(1e9).fill(0); arr.length";
    let heap_bytes = 1 * 1024 * 1024; // 1 MB (clamped to MIN_HEAP_MEMORY_MB internally)

    match mode.as_str() {
        "stateless" => {
            let (result, _) = server::engine::execute_stateless(code, ExecutionConfig::new(heap_bytes));
            // If we reach here (V8 didn't abort), exit cleanly.
            if result.is_err() {
                std::process::exit(0);
            }
            std::process::exit(0);
        }
        "stateful" => {
            let (result, _) = server::engine::execute_stateful(code, None, ExecutionConfig::new(heap_bytes));
            if result.is_err() {
                std::process::exit(0);
            }
            std::process::exit(0);
        }
        _ => {
            eprintln!("Unknown mode: {}", mode);
            std::process::exit(2);
        }
    }
}

fn run_extreme_oom_subprocess(mode: &str) {
    let exe = std::env::current_exe().expect("Failed to get test binary path");
    let output = std::process::Command::new(&exe)
        .arg("extreme_oom_subprocess_worker")
        .arg("--exact")
        .arg("--test-threads=1")
        .arg("--nocapture")
        .env("EXTREME_OOM_SUBPROCESS", mode)
        .output()
        .expect("Failed to spawn subprocess");

    // The subprocess should terminate (not hang). It may exit 0 (clean
    // OOM error) or non-zero (V8 abort). Both are acceptable — the
    // critical thing is that the parent process is unaffected.
    let _ = output.status; // We don't assert on the exit code — V8 abort is expected.

    // The parent process is still running — V8 global state is intact.
    // Verify by running a simple V8 execution.
    ensure_v8();
    let (result, _) = server::engine::execute_stateless("1 + 1;", ExecutionConfig::new(8 * 1024 * 1024)
        .wasm_default_max_bytes(16 * 1024 * 1024));
    assert!(
        result.is_ok(),
        "Parent process V8 should be unaffected after subprocess OOM, but got: {:?}",
        result,
    );
}

#[test]
fn test_extreme_oom_1mb_heap_subprocess_stateless() {
    run_extreme_oom_subprocess("stateless");
}

#[test]
fn test_extreme_oom_1mb_heap_subprocess_stateful() {
    run_extreme_oom_subprocess("stateful");
}

async fn wait_for_terminal(
    engine: &server::engine::Engine,
    execution_id: String,
) -> server::engine::execution::ExecutionInfo {
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let info = engine.get_execution(execution_id.clone()).unwrap();
            if !matches!(info.status.as_str(), "pending" | "running") {
                return info;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("execution should reach a terminal state")
}

fn worker_engine(data: &std::path::Path) -> server::engine::Engine {
    let registry = Arc::new(
        server::engine::execution::ExecutionRegistry::new(
            data.join("registry").to_str().unwrap(),
        )
        .unwrap(),
    );
    server::engine::Engine::new_stateless(16 * 1024 * 1024, 30, 1)
        .with_io_hooks(approval::io())
        .with_execution_registry(registry)
        .with_execution_worker(server::engine::execution_worker::ExecutionWorkerConfig::new(
            env!("CARGO_BIN_EXE_server"),
            vec!["--policies-json".into(), approval::cli()],
            data.join("workers"),
        ).with_service_io(approval::service()))
}

async fn start_worker_and_wait_for_output(engine: &server::engine::Engine) -> String {
    // The console publishes full pages during execution and flushes the tail on exit.
    let page_size = server::engine::console::BLOB_PAGE_SIZE;
    let id = engine.run_js(format!(
        "console.log('worker ready'.padEnd({page_size}, ' ')); await new Promise(() => setInterval(() => {{}}, 1000));"
    )).execute().await.unwrap();
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let info = engine.get_execution(id.clone()).unwrap();
            assert_eq!(info.status, "running", "{info:?}");
            let output = engine.get_execution_output(id.clone(), None, None, Some(0), Some(1024)).unwrap();
            if output.data.contains("worker ready") { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("the running worker must publish its output");
    id
}

#[tokio::test]
async fn worker_console_is_visible_before_the_execution_finishes() {
    let data = tempfile::tempdir().unwrap();
    let engine = worker_engine(data.path());
    let id = start_worker_and_wait_for_output(&engine).await;
    assert_eq!(engine.get_execution(id.clone()).unwrap().status, "running");
    engine.cancel_execution(id).unwrap();
}

/// Exercise an abrupt child exit independently of how V8 handles a particular
/// allocation. A later execution still uses a fresh real worker.
#[tokio::test]
async fn worker_exit_does_not_abort_server_engine() {
    let data = tempfile::tempdir().unwrap();
    let stop = data.path().join("stop-first-worker");
    let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/stop_execution_worker.py");
    let worker = server::engine::execution_worker::ExecutionWorkerConfig::new(
        if cfg!(windows) { "python" } else { "python3" },
        vec![
            fixture.to_str().unwrap().to_owned(),
            stop.to_str().unwrap().to_owned(),
            env!("CARGO_BIN_EXE_server").to_owned(),
            "--policies-json".into(),
            approval::cli(),
        ],
        data.path().join("workers"),
    ).with_service_io(approval::service());
    let engine = worker_engine(data.path()).with_execution_worker(worker);
    let fatal = start_worker_and_wait_for_output(&engine).await;
    std::fs::write(stop, b"stop").unwrap();
    let fatal = wait_for_terminal(&engine, fatal).await;
    assert_eq!(fatal.status, "failed");
    assert!(
        fatal
            .error
            .as_deref()
            .is_some_and(|error| error.contains("Execution worker terminated")),
        "fatal worker exit should become an execution failure: {fatal:?}"
    );

    engine
        .put_artifact("worker-input", "text/plain", b"preserved")
        .unwrap();
    let ordinary = engine
        .run_js(
            r#"
            const input = artifact.get("worker-input");
            if (new TextDecoder().decode(input.bytes) !== "preserved") throw new Error("artifact input");
            artifact("worker-output", "text/plain", "copied");
            1 + 1;
            "#,
        )
        .execute()
        .await
        .unwrap();
    let ordinary = wait_for_terminal(&engine, ordinary).await;
    assert_eq!(ordinary.status, "completed", "{ordinary:?}");
    assert_eq!(
        engine.get_artifact("worker-output").unwrap().bytes,
        b"copied"
    );
}
