use std::process::Stdio;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::process::{Child, Command};

const CLUSTER_TOKEN: &str = "metadata-e2e-cluster-token";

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
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn server binary")
}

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

    let status = wait_for_role(port, "Leader").await;
    assert_eq!(status["node_id"], "meta1");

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

    let _meta = spawn_server(&[
        "--metadata-only",
        "--cluster-port", &meta_port_str,
        "--cluster-token", CLUSTER_TOKEN,
        "--node-id", "meta1",
        "--advertise-addr", &meta_advertise,
        "--session-db-path", &meta_db,
    ]);
    wait_for_role(meta_port, "Leader").await;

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

async fn run_expecting_failure(args: &[&str]) -> (bool, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_server"))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn server binary");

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
        vec!["--policies-json", "{}"],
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
