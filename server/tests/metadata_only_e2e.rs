/// End-to-end tests for metadata-only mode (`--metadata-only`).
///
/// A metadata-only node serves Raft replication of session metadata (session
/// log, heap tags, fs labels) under a service policy. Guest execution, MCP
/// and REST are disabled. Each test spawns the real server
/// binary and observes the Raft HTTP surface on `--cluster-port`, which in
/// this mode is the node's entire surface.

use std::process::Stdio;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::process::{Child, Command};

const SERVICE_POLICY: &str = r#"{"service":{"policies":[{"url":"inline:rego:package mcp.service\ndefault allow = true"}]}}"#;
const CLUSTER_TOKEN: &str = "metadata-e2e-cluster-token";

/// Reserve a free localhost port (released before the server binds it).
async fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind to an ephemeral port");
    listener.local_addr().unwrap().port()
}

fn temp_dir(tag: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("mcp-metadata-e2e-{tag}-"))
        .tempdir()
        .expect("create temp dir")
}

fn spawn_server(args: &[&str]) -> Child {
    Command::new(env!("CARGO_BIN_EXE_server"))
        .env("MCP_V8_POLICIES_JSON", SERVICE_POLICY)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn server binary")
}

/// Poll `/raft/status` on a cluster port until the node reports the expected
/// role, returning the final status JSON.
async fn wait_for_role(port: u16, role: &str) -> serde_json::Value {
    let url = format!("http://127.0.0.1:{port}/raft/status");
    let client = reqwest::Client::new();
    for _ in 0..150 {
        if let Ok(response) = client.get(&url).bearer_auth(CLUSTER_TOKEN).send().await {
            if let Ok(status) = response.json::<serde_json::Value>().await {
                if status["role"] == role {
                    return status;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("node on cluster port {port} never reached role {role}");
}

#[tokio::test]
async fn metadata_only_node_leads_and_replicates_data() {
    let dir = temp_dir("leader");
    let port = free_port().await;
    let port_str = port.to_string();
    let advertise = format!("127.0.0.1:{port}");
    let db_path = dir.path().join("sessions").to_string_lossy().to_string();

    let _node = spawn_server(&[
        "--metadata-only",
        "--cluster-port", &port_str,
        "--cluster-token", CLUSTER_TOKEN,
        "--node-id", "meta1",
        "--advertise-addr", &advertise,
        "--session-db-path", &db_path,
    ]);

    // A single voter elects itself leader.
    let status = wait_for_role(port, "Leader").await;
    assert_eq!(status["node_id"], "meta1");

    // The replicated data API works: a put commits (single-voter majority)
    // and reads back.
    let client = reqwest::Client::new();
    let put = client
        .post(format!("http://127.0.0.1:{port}/data/put"))
        .bearer_auth(CLUSTER_TOKEN)
        .json(&serde_json::json!({"key": "session:abc", "value": "heap-123"}))
        .send()
        .await
        .expect("put request");
    assert!(put.status().is_success(), "put failed: {:?}", put.text().await);

    let get: serde_json::Value = client
        .get(format!("http://127.0.0.1:{port}/data/get/session:abc"))
        .bearer_auth(CLUSTER_TOKEN)
        .send()
        .await
        .expect("get request")
        .json()
        .await
        .expect("get response json");
    assert_eq!(get["value"], "heap-123");
}

#[tokio::test]
async fn full_node_joins_metadata_leader_as_learner() {
    let meta_dir = temp_dir("meta");
    let worker_dir = temp_dir("worker");

    let meta_port = free_port().await;
    let worker_cluster_port = free_port().await;
    let worker_http_port = free_port().await;

    let meta_port_str = meta_port.to_string();
    let meta_advertise = format!("127.0.0.1:{meta_port}");
    let meta_db = meta_dir.path().join("sessions").to_string_lossy().to_string();

    // The metadata-only node is the sole voter: the stable anchor for the
    // cluster's session/heap metadata.
    let _meta = spawn_server(&[
        "--metadata-only",
        "--cluster-port", &meta_port_str,
        "--cluster-token", CLUSTER_TOKEN,
        "--node-id", "meta1",
        "--advertise-addr", &meta_advertise,
        "--session-db-path", &meta_db,
    ]);
    wait_for_role(meta_port, "Leader").await;

    // A full (JS-executing) node joins as a non-voting learner, so its churn
    // never affects the metadata quorum.
    let worker_cluster_str = worker_cluster_port.to_string();
    let worker_http_str = worker_http_port.to_string();
    let worker_advertise = format!("127.0.0.1:{worker_cluster_port}");
    let worker_db = worker_dir.path().join("sessions").to_string_lossy().to_string();
    let heap_dir = worker_dir.path().join("heaps").to_string_lossy().to_string();

    let _worker = spawn_server(&[
        "--http-port", &worker_http_str,
        "--heap-store", "dir",
        "--heap-dir", &heap_dir,
        "--cluster-port", &worker_cluster_str,
        "--cluster-token", CLUSTER_TOKEN,
        "--node-id", "worker1",
        "--advertise-addr", &worker_advertise,
        "--join", &meta_advertise,
        "--join-as-learner",
        "--session-db-path", &worker_db,
    ]);
    wait_for_role(worker_cluster_port, "Follower").await;

    // The leader classifies the worker as a learner.
    let client = reqwest::Client::new();
    let mut saw_learner = false;
    for _ in 0..100 {
        let status: serde_json::Value = client
            .get(format!("http://127.0.0.1:{meta_port}/raft/status"))
            .bearer_auth(CLUSTER_TOKEN)
            .send()
            .await
            .expect("leader status")
            .json()
            .await
            .expect("leader status json");
        let learners = status["learners"].as_array().cloned().unwrap_or_default();
        if learners.iter().any(|l| l == &serde_json::json!(worker_advertise.clone())) {
            saw_learner = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(saw_learner, "leader never classified worker1 as a learner");

    // A write submitted to the worker forwards to the metadata leader,
    // commits there, and replicates back to the worker. Retry until the
    // worker has learned the leader's address from a heartbeat.
    let mut forwarded = false;
    for _ in 0..100 {
        let put = client
            .post(format!("http://127.0.0.1:{worker_cluster_port}/data/put"))
            .bearer_auth(CLUSTER_TOKEN)
            .json(&serde_json::json!({"key": "session:xyz", "value": "heap-456"}))
            .send()
            .await
            .expect("forwarded put");
        if put.status().is_success() {
            forwarded = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(forwarded, "put via the learner never reached the metadata leader");

    let leader_get: serde_json::Value = client
        .get(format!("http://127.0.0.1:{meta_port}/data/get/session:xyz"))
        .bearer_auth(CLUSTER_TOKEN)
        .send()
        .await
        .expect("leader get")
        .json()
        .await
        .expect("leader get json");
    assert_eq!(leader_get["value"], "heap-456");

    let mut replicated = false;
    for _ in 0..100 {
        let worker_get: serde_json::Value = client
            .get(format!("http://127.0.0.1:{worker_cluster_port}/data/get/session:xyz"))
            .bearer_auth(CLUSTER_TOKEN)
            .send()
            .await
            .expect("worker get")
            .json()
            .await
            .expect("worker get json");
        if worker_get["value"] == "heap-456" {
            replicated = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(replicated, "committed write never replicated to the learner");
}

/// Run the binary and capture its exit status and stderr (for validation
/// failures, which exit before any server starts). Bounded by a timeout so a
/// regression that starts serving instead of failing cannot hang the suite;
/// `kill_on_drop` reaps the child if the timeout fires.
async fn run_expecting_failure(args: &[&str]) -> (bool, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_server"))
        .env("MCP_V8_POLICIES_JSON", SERVICE_POLICY)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn server binary");

    // Drain stderr concurrently so a chatty child cannot fill the pipe and
    // deadlock before exiting.
    let mut stderr_pipe = child.stderr.take().expect("stderr is piped");
    let stderr_task = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut buf = String::new();
        let _ = stderr_pipe.read_to_string(&mut buf).await;
        buf
    });

    let status = tokio::time::timeout(Duration::from_secs(30), child.wait())
        .await
        .expect("server binary did not exit within 30s — validation should fail fast")
        .expect("wait on server binary");
    let stderr = stderr_task.await.expect("collect stderr");
    (status.success(), stderr)
}

#[tokio::test]
async fn metadata_only_requires_cluster_port() {
    let (success, stderr) = run_expecting_failure(&["--metadata-only"]).await;
    assert!(!success, "--metadata-only without --cluster-port should fail");
    assert!(
        stderr.contains("--cluster-port"),
        "error should point at the missing --cluster-port, got: {stderr}"
    );
}

#[tokio::test]
async fn cluster_port_requires_cluster_token() {
    let (success, stderr) = run_expecting_failure(&["--cluster-port", "39905"]).await;
    assert!(!success, "--cluster-port without --cluster-token should fail");
    assert!(
        stderr.contains("--cluster-token"),
        "error should point at the missing --cluster-token, got: {stderr}"
    );
}

#[tokio::test]
async fn metadata_only_conflicts_with_mcp_transports_and_js_config() {
    for conflicting in [
        vec!["--http-port", "39901"],
        vec!["--sse-port", "39902"],
        vec!["--allow-run-js-file"],
    ] {
        let mut args = vec![
            "--metadata-only",
            "--cluster-port",
            "39900",
            "--cluster-token",
            CLUSTER_TOKEN,
        ];
        args.extend(conflicting.iter().copied());
        let (success, stderr) = run_expecting_failure(&args).await;
        assert!(
            !success,
            "--metadata-only with {conflicting:?} should be rejected"
        );
        assert!(
            stderr.contains("cannot be used with"),
            "expected a clap conflict error for {conflicting:?}, got: {stderr}"
        );
    }
}

#[tokio::test]
async fn metadata_only_rejects_conflicting_config_file_values() {
    // Config-file values are folded in as clap per-arg defaults, which do not
    // trigger the declared conflicts — the runtime check in main.rs must
    // reject them instead.
    let dir = temp_dir("config-conflict");
    let config_path = dir.path().join("server.toml");
    std::fs::write(&config_path, "http_port = 39903\n").expect("write config file");
    let config = config_path.to_string_lossy().to_string();

    let (success, stderr) = run_expecting_failure(&[
        "--metadata-only",
        "--cluster-port", "39904",
        "--cluster-token", CLUSTER_TOKEN,
        "--config", &config,
    ])
    .await;
    assert!(!success, "--metadata-only with http_port in --config should fail");
    assert!(
        stderr.contains("--metadata-only cannot be combined with --http-port"),
        "expected the runtime conflict error, got: {stderr}"
    );
}


#[tokio::test]
async fn metadata_only_observer_does_not_open_the_cluster_store() {
    let data = temp_dir("no-approval");
    let path = data.path().join("sessions");
    let (success, stderr) = run_expecting_failure(&[
        "--metadata-only",
        "--cluster-port", "39907",
        "--cluster-token", CLUSTER_TOKEN,
        "--session-db-path", path.to_str().unwrap(),
        "--policies-json", r#"{"service":{"pre":[{"url":"inline:js:function pre(){return true}"}]}}"#,
    ]).await;
    assert!(!success);
    assert!(stderr.contains("cluster_open") && stderr.contains("denied"), "{stderr}");
    assert!(!path.exists());
}
