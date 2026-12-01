//! Tests for stateless shell mode. The dispatcher executes code and returns
//! console output directly without exposing execution IDs.
//!
//! With the Bun image available on a Docker host that enforces cgroup limits:
//! `MCP_V8_RUNTIME=bun cargo test --locked -p server --test stateless_shell -- --include-ignored --test-threads=1`

use std::sync::{Arc, Once};
use server::engine::{initialize_v8, Engine};
use server::engine::execution::ExecutionRegistry;
use server::engine::run_js_file::RunJsFilePolicy;

static INIT: Once = Once::new();

fn rand_id() -> u64 {
    use std::time::SystemTime;
    SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_nanos() as u64
}

/// Create a stateless engine with an execution registry for async tests.
fn create_test_engine_base() -> Engine {
    let tmp = std::env::temp_dir().join(format!("mcp-stateless-shell-test-{}-{}", std::process::id(), rand_id()));
    let registry = ExecutionRegistry::new(tmp.to_str().unwrap()).expect("Failed to create test registry");
    Engine::new_stateless(8 * 1024 * 1024, 30, 4)
        .with_execution_registry(Arc::new(registry))
}

fn create_bun_test_engine() -> Engine {
    create_test_engine_base().with_bun_runtime()
}

/// Select the runtime for the shared stateless shell tests in this binary.
fn create_test_engine() -> Engine {
    match std::env::var("MCP_V8_RUNTIME").as_deref() {
        Ok("bun") => create_bun_test_engine(),
        Ok("v8") | Err(std::env::VarError::NotPresent) => {
            INIT.call_once(initialize_v8);
            create_test_engine_base()
        }
        Ok(runtime) => panic!("Unsupported MCP_V8_RUNTIME: {runtime}"),
        Err(error) => panic!("Could not read MCP_V8_RUNTIME: {error}"),
    }
}

/// Like `create_test_engine`, but with `run_js` file-path reads allowed for
/// any path (`--allow-run-js-file` equivalent).
fn create_test_engine_allow_file() -> Engine {
    create_test_engine().with_run_js_file_policy(RunJsFilePolicy::AllowAll)
}

/// Run stateless run_js via the shared dispatcher and return its JSON body
/// (`{output, error?}`), matching the old `StatelessMcpService::run_js` shape.
async fn run_js(
    engine: &Engine,
    code: Option<String>,
    file: Option<String>,
    max_mb: Option<usize>,
    timeout: Option<u64>,
) -> serde_json::Value {
    let mut args = serde_json::Map::new();
    if let Some(c) = code { args.insert("code".into(), serde_json::Value::String(c)); }
    if let Some(f) = file { args.insert("file".into(), serde_json::Value::String(f)); }
    if let Some(m) = max_mb { args.insert("heap_memory_max_mb".into(), serde_json::json!(m)); }
    if let Some(t) = timeout { args.insert("execution_timeout_secs".into(), serde_json::json!(t)); }
    server::mcp_dispatch::run_js_blocking(engine, None, &serde_json::Value::Object(args)).await.json
}

fn parse_response(resp: serde_json::Value) -> serde_json::Value {
    resp
}

#[tokio::test]
#[ignore = "requires Docker with oven/bun:1.4.4-alpine already pulled"]
async fn bun_runtime_runs_typescript_in_a_stateless_container() {
    let engine = Engine::from_engine(create_bun_test_engine());
    let host_dir = tempfile::tempdir().unwrap();
    let host_file = host_dir.path().join("host.txt");
    std::fs::write(&host_file, "host-side file").unwrap();
    let host_path = serde_json::to_string(&host_file).unwrap();
    let code = format!(
        r#"
            const answer: number = await Promise.resolve(42);
            const hostFileVisible = await Bun.file({host_path}).exists();
            const imageWritable = await Bun.write("/mcp-v8-test.txt", "x")
                .then(() => true, () => false);
            console.log(Bun.version, answer, hostFileVisible, imageWritable);
            console.error("stderr captured");
        "#
    );
    let result = run_js(&engine, Some(code), None, None, None).await;
    assert!(result["error"].is_null(), "{result}");
    let output = result["output"].as_str().unwrap();
    assert!(output.contains("1.4.4 42 false false"), "{output}");
    assert!(output.contains("stderr captured"), "{output}");
}

#[tokio::test]
#[ignore = "requires Docker with oven/bun:1.4.4-alpine already pulled"]
async fn bun_runtime_enforces_deadlines_and_cancellation() {
    use std::time::Duration;

    let engine = Engine::from_engine(create_bun_test_engine());
    let timed_out = engine
        .run_js("while (true) {}")
        .execution_timeout_secs(2)
        .execute()
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let info = engine.get_execution(timed_out.clone()).unwrap();
            if info.status != "running" {
                assert_eq!(info.status, "timed_out", "{:?}", info.error);
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("Bun deadline must end the run");

    let code = format!(
        "console.log('ready ' + 'x'.repeat({})); await Bun.sleep(60_000);",
        server::engine::console::BLOB_PAGE_SIZE
    );
    let cancelled = engine.run_js(code).execute().await.unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let page = engine
                .get_execution_output(cancelled.clone(), None, None, Some(0), Some(12))
                .unwrap();
            if page.data.starts_with("ready ") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("Bun must stream output while the run is active");
    assert_eq!(engine.get_execution(cancelled.clone()).unwrap().status, "running");
    engine.cancel_execution(cancelled.clone()).unwrap();
    assert_eq!(engine.get_execution(cancelled).unwrap().status, "cancelled");
    engine.shutdown().await;
}

#[tokio::test]
async fn test_stateless_shell_console_log() {
    let engine = Engine::from_engine(create_test_engine());
    let resp = run_js(&engine,Some("console.log('hello world')".to_string()), None, None, None).await;
    let value = parse_response(resp);

    assert!(value["error"].is_null(), "Should not have error: {:?}", value);
    let output = value["output"].as_str().expect("Should have output field");
    assert!(output.contains("hello world"), "Output should contain 'hello world', got: {}", output);
}

#[tokio::test]
async fn test_stateless_shell_multiple_console_logs() {
    let engine = Engine::from_engine(create_test_engine());
    let code = r#"
        console.log("line 1");
        console.log("line 2");
        console.log("line 3");
    "#;

    let resp = run_js(&engine, Some(code.to_string()), None, None, None).await;
    let value = parse_response(resp);

    let output = value["output"].as_str().expect("Should have output");
    assert!(output.contains("line 1"), "Should contain line 1");
    assert!(output.contains("line 2"), "Should contain line 2");
    assert!(output.contains("line 3"), "Should contain line 3");
}

#[tokio::test]
async fn test_stateless_shell_error_handling() {
    let engine = Engine::from_engine(create_test_engine());
    let resp = run_js(&engine,Some("throw new Error('boom')".to_string()), None, None, None).await;
    let value = parse_response(resp);

    assert!(!value["error"].is_null(), "Should have error field: {:?}", value);
    let error = value["error"].as_str().unwrap_or("");
    assert!(error.contains("boom"), "Error should mention 'boom', got: {}", error);
}

#[tokio::test]
async fn test_stateless_shell_no_execution_id_exposed() {
    let engine = Engine::from_engine(create_test_engine());
    let resp = run_js(&engine,Some("console.log('test')".to_string()), None, None, None).await;
    let value = parse_response(resp);

    assert!(value["execution_id"].is_null(), "Should not expose execution_id: {:?}", value);
}

#[tokio::test]
async fn test_stateless_shell_computation_with_output() {
    let engine = Engine::from_engine(create_test_engine());
    let code = r#"
        const sum = [1, 2, 3, 4, 5].reduce((a, b) => a + b, 0);
        console.log("sum is", sum);
    "#;

    let resp = run_js(&engine, Some(code.to_string()), None, None, None).await;
    let value = parse_response(resp);

    let output = value["output"].as_str().expect("Should have output");
    assert!(output.contains("sum is 15"), "Output should contain 'sum is 15', got: {}", output);
}

#[tokio::test]
async fn test_stateless_shell_top_level_await() {
    let engine = Engine::from_engine(create_test_engine());
    let code = r#"
        const result = await Promise.resolve(42);
        console.log("result is", result);
    "#;

    let resp = run_js(&engine, Some(code.to_string()), None, None, None).await;
    let value = parse_response(resp);

    assert!(value["error"].is_null(), "Top-level await should not error: {:?}", value);
    let output = value["output"].as_str().expect("Should have output");
    assert!(output.contains("result is 42"), "Output should contain 'result is 42', got: {}", output);
}

#[tokio::test]
async fn test_stateless_shell_top_level_await_async_chain() {
    let engine = Engine::from_engine(create_test_engine());
    let code = r#"
        const a = await Promise.resolve(10);
        const b = await Promise.resolve(20);
        console.log(a + b);
    "#;

    let resp = run_js(&engine, Some(code.to_string()), None, None, None).await;
    let value = parse_response(resp);

    assert!(value["error"].is_null(), "Chained top-level await should not error: {:?}", value);
    let output = value["output"].as_str().expect("Should have output");
    assert!(output.contains("30"), "Output should contain '30', got: {}", output);
}

// ── run_js `file` parameter (server-side file-path execution) ────────────

#[tokio::test]
async fn test_run_js_file_allow_all_reads_and_runs() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("script.js");
    std::fs::write(&script, "console.log('from a file', 6 * 7);").unwrap();

    let engine = Engine::from_engine(create_test_engine_allow_file());

    // code omitted; file provided.
    let resp = run_js(&engine, None, Some(script.to_str().unwrap().to_string()), None, None).await;
    let value = parse_response(resp);

    assert!(value["error"].is_null(), "file read should not error: {:?}", value);
    let output = value["output"].as_str().expect("Should have output");
    assert!(output.contains("from a file 42"), "got: {}", output);
}

#[tokio::test]
async fn test_run_js_file_disabled_by_default_errors() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("script.js");
    std::fs::write(&script, "console.log('nope');").unwrap();

    // Default engine has no run_js_file policy → file reads are disabled.
    let engine = Engine::from_engine(create_test_engine());

    let resp = run_js(&engine, None, Some(script.to_str().unwrap().to_string()), None, None).await;
    let value = parse_response(resp);

    let error = value["error"].as_str().unwrap_or("");
    assert!(error.contains("disabled"), "expected 'disabled' error, got: {:?}", value);
}

#[tokio::test]
async fn test_run_js_file_and_code_conflict_errors() {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("script.js");
    std::fs::write(&script, "console.log('file');").unwrap();

    let engine = Engine::from_engine(create_test_engine_allow_file());

    // Both code and file supplied → error.
    let resp = run_js(
        &engine,
        Some("console.log('inline')".to_string()),
        Some(script.to_str().unwrap().to_string()),
        None,
        None,
    )
    .await;
    let value = parse_response(resp);

    let error = value["error"].as_str().unwrap_or("");
    assert!(error.contains("either"), "expected 'either ... not both' error, got: {:?}", value);
}
