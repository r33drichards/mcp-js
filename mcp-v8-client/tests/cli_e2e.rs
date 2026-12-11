use reqwest::blocking::Client;
use serde_json::Value;
use std::{
    env,
    net::TcpListener,
    process::{Child, Command, Stdio},
    thread::sleep,
    time::Duration,
};


fn cli_bin() -> String {
    env!("CARGO_BIN_EXE_mcp-v8-cli").to_string()
}

fn server_bin() -> String {
    if let Ok(bin) = env::var("SERVER_BIN") {
        return bin;
    }
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    let workspace_root = std::path::Path::new(manifest_dir)
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    let candidate = workspace_root
        .join("target")
        .join("release")
        .join("server");
    if candidate.exists() {
        return candidate.to_string_lossy().to_string();
    }
    "target/release/server".to_string()
}


struct TestServer {
    child: Child,
    pub base_url: String,
}

impl TestServer {
    fn start() -> Result<Self, Box<dyn std::error::Error>> {
        let port = free_port();
        let bin = server_bin();

        let child = Command::new(&bin)
            .args(["--http-port", &port.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("Failed to spawn server '{}': {}", bin, e))?;

        let base_url = format!("http://127.0.0.1:{}", port);

        let client = Client::builder()
            .timeout(Duration::from_millis(200))
            .build()?;
        let health = format!("{}/api/executions", base_url);
        for _ in 0..150 {
            if client.get(&health).send().is_ok() {
                return Ok(TestServer { child, base_url });
            }
            sleep(Duration::from_millis(100));
        }

        Err("Server did not become ready within 15 s".into())
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("Failed to bind ephemeral port")
        .local_addr()
        .expect("No local addr")
        .port()
}


fn run_cli(base_url: &str, args: &[&str]) -> (i32, String, String) {
    let bin = cli_bin();
    let output = Command::new(&bin)
        .arg("--url")
        .arg(base_url)
        .args(args)
        .output()
        .unwrap_or_else(|e| panic!("Failed to run CLI '{}': {}", bin, e));

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let code = output.status.code().unwrap_or(-1);
    (code, stdout, stderr)
}

fn extract_uuid(text: &str) -> Option<String> {
    let re = regex_simple(text);
    re
}

fn regex_simple(text: &str) -> Option<String> {
    for word in text.split_whitespace() {
        let w = word.trim_matches(|c: char| !c.is_alphanumeric() && c != '-');
        let parts: Vec<&str> = w.split('-').collect();
        if parts.len() == 5
            && parts[0].len() == 8
            && parts[1].len() == 4
            && parts[2].len() == 4
            && parts[3].len() == 4
            && parts[4].len() == 12
            && parts.iter().all(|p| p.chars().all(|c| c.is_ascii_hexdigit()))
        {
            return Some(w.to_string());
        }
    }
    None
}

fn poll_until_terminal(base_url: &str, id: &str, max_secs: u64) -> Value {
    let deadline = std::time::Instant::now() + Duration::from_secs(max_secs);
    loop {
        assert!(
            std::time::Instant::now() < deadline,
            "Timed out waiting for execution {} to reach terminal state",
            id
        );
        let (code, stdout, _) = run_cli(base_url, &["--json", "executions", "get", id]);
        assert_eq!(code, 0, "executions get should exit 0");
        if let Ok(v) = serde_json::from_str::<Value>(&stdout) {
            let status = v["status"].as_str().unwrap_or("").to_lowercase();
            match status.as_str() {
                "completed" | "failed" | "timedout" | "timed_out" => return v,
                _ => {}
            }
        }
        sleep(Duration::from_millis(500));
    }
}


#[test]
fn test_exec_captures_execution_id() {
    let server = TestServer::start().expect("Failed to start server");

    let (code, stdout, _stderr) = run_cli(&server.base_url, &["exec", "console.log(42)"]);
    assert_eq!(code, 0, "exec should exit 0");

    let id = extract_uuid(&stdout).expect("Should find an execution_id UUID in exec output");
    assert!(!id.is_empty(), "execution_id should be non-empty");
}

#[test]
fn test_executions_list() {
    let server = TestServer::start().expect("Failed to start server");

    run_cli(&server.base_url, &["exec", "1+1"]);

    let (code, stdout, _) = run_cli(&server.base_url, &["executions", "list"]);
    assert_eq!(code, 0, "executions list should exit 0");
    assert!(!stdout.trim().is_empty(), "executions list should produce output");
}

#[test]
fn test_executions_get_has_status() {
    let server = TestServer::start().expect("Failed to start server");

    let (_, submit_out, _) = run_cli(&server.base_url, &["exec", "console.log(99)"]);
    let id = extract_uuid(&submit_out).expect("Should get execution_id from exec");

    let (code, stdout, _) = run_cli(&server.base_url, &["executions", "get", &id]);
    assert_eq!(code, 0, "executions get should exit 0");
    assert!(
        stdout.to_lowercase().contains("status"),
        "executions get output should contain 'status', got: {}",
        stdout
    );
}

#[test]
fn test_executions_output_contains_expected_value() {
    let server = TestServer::start().expect("Failed to start server");

    let (_, submit_out, _) = run_cli(&server.base_url, &["exec", "console.log(42)"]);
    let id = extract_uuid(&submit_out).expect("Should get execution_id from exec");

    poll_until_terminal(&server.base_url, &id, 30);

    let (code, stdout, _) = run_cli(&server.base_url, &["executions", "output", &id]);
    assert_eq!(code, 0, "executions output should exit 0");
    assert!(
        stdout.contains("42"),
        "Output should contain '42', got: {}",
        stdout
    );
}

#[test]
fn test_exec_poll_until_completed() {
    let server = TestServer::start().expect("Failed to start server");

    let (_, submit_out, _) = run_cli(&server.base_url, &["exec", "console.log(2+2)"]);
    let id = extract_uuid(&submit_out).expect("Should get execution_id from exec");

    let final_resp = poll_until_terminal(&server.base_url, &id, 30);
    let status = final_resp["status"].as_str().unwrap_or("").to_lowercase();
    assert_eq!(status, "completed", "Execution should complete successfully");

    let (code, stdout, _) = run_cli(&server.base_url, &["executions", "output", &id]);
    assert_eq!(code, 0, "executions output should exit 0");
    assert!(
        stdout.contains('4'),
        "Output of 2+2 should contain '4', got: {}",
        stdout
    );
}

#[test]
fn test_exec_json_flag_produces_valid_json() {
    let server = TestServer::start().expect("Failed to start server");

    let (code, stdout, _) =
        run_cli(&server.base_url, &["--json", "exec", r#"console.log("json-test")"#]);
    assert_eq!(code, 0, "exec --json should exit 0");

    let parsed: Result<Value, _> = serde_json::from_str(&stdout);
    assert!(
        parsed.is_ok(),
        "exec --json output should be valid JSON, got: {}",
        stdout
    );
}

#[test]
fn test_executions_cancel() {
    let server = TestServer::start().expect("Failed to start server");

    let (_, submit_out, _) = run_cli(&server.base_url, &["exec", "while(true){}"]);
    let id = extract_uuid(&submit_out).expect("Should get execution_id from exec");

    let (cancel_code, _stdout, _stderr) =
        run_cli(&server.base_url, &["executions", "cancel", &id]);
    assert_eq!(cancel_code, 0, "executions cancel should exit 0");
}
