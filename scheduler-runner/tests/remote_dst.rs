//! Deterministic simulation tests for the remote execution/cancellation path.
//!
//! The production [`RemoteExecutor`] runs in-process on a turmoil client host
//! and talks HTTP over simulated TCP to a worker host, so partitions and
//! worker crashes exercise the real classification code — and count under
//! llvm-cov, unlike a subprocess or loopback-only stub. Cancellation must
//! stay `Unknown` whenever the stop cannot be confirmed; it must never be
//! reported `Cancelled` on a guess, and a lost submission must never retry.

use chrono::{Duration as Delta, Utc};
use mcp_js_scheduler_core::Outcome;
use mcp_js_scheduler_runner::{
    RemoteConfig, RemoteExecutor, RemoteResponse, RemoteTransport,
    scheduled_protocol::{Dispatch, Payload, digest},
    service_io::ServiceIo,
};
use std::{
    future::Future,
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use turmoil::net::{TcpListener, TcpStream};

const PORT: u16 = 4000;

/// Transport that maps the configured loopback origin onto the simulated
/// worker host. The executor's config validation stays in force; only how
/// the origin is reached changes.
struct TurmoilTransport;

impl RemoteTransport for TurmoilTransport {
    fn request<'a>(
        &'a self,
        method: &'a str,
        url: String,
        token: String,
        body: Option<serde_json::Value>,
    ) -> Pin<Box<dyn Future<Output = Result<RemoteResponse, String>> + Send + 'a>> {
        // Mirror the production reqwest client's 10s timeout: a crashed
        // worker never refuses the connection, it just stops answering.
        Box::pin(async move {
            tokio::time::timeout(Duration::from_secs(10), async move {
            let path = url
                .split_once("://")
                .and_then(|(_, rest)| rest.find('/').map(|i| &rest[i..]))
                .ok_or_else(|| format!("bad worker url {url}"))?
                .to_owned();
            let body = body.map(|b| b.to_string()).unwrap_or_default();
            let mut stream = TcpStream::connect(("worker", PORT))
                .await
                .map_err(|e| e.to_string())?;
            let request = format!(
                "{method} {path} HTTP/1.1\r\nHost: worker\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream
                .write_all(request.as_bytes())
                .await
                .map_err(|e| e.to_string())?;
            // Read headers only; the body read is deferred behind the
            // executor's scheduler_read gate, like production reqwest.
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let (head, mut response_body) = loop {
                let n = stream.read(&mut buf).await.map_err(|e| e.to_string())?;
                if n == 0 {
                    return Err("missing HTTP body".to_owned());
                }
                raw.extend_from_slice(&buf[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break (
                        String::from_utf8_lossy(&raw[..pos]).into_owned(),
                        raw[pos + 4..].to_vec(),
                    );
                }
            };
            let status: u16 = head
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse().ok())
                .ok_or_else(|| format!("bad HTTP status line: {head}"))?;
            Ok(RemoteResponse {
                status,
                body: Box::pin(async move {
                    tokio::time::timeout(Duration::from_secs(10), async move {
                        stream
                            .read_to_end(&mut response_body)
                            .await
                            .map_err(|e| e.to_string())?;
                        Ok(response_body)
                    })
                    .await
                    .map_err(|_| "worker request timed out".to_owned())?
                }),
            })
            })
            .await
            .map_err(|_| "worker request timed out".to_owned())?
        })
    }
}

#[derive(Default)]
struct WorkerCounts {
    submits: AtomicUsize,
    cancels: AtomicUsize,
}

/// Simulated worker: accepts executions, reports them completed, and
/// confirms cancellation as stopped. Counts only requests that landed.
async fn worker(counts: Arc<WorkerCounts>) -> Result<(), Box<dyn std::error::Error>> {
    let listener = TcpListener::bind(("0.0.0.0", PORT)).await?;
    loop {
        let (mut stream, _) = listener.accept().await?;
        let counts = counts.clone();
        tokio::spawn(async move {
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            // Read headers, then exactly Content-Length body bytes.
            let (head, mut body) = loop {
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    return;
                }
                raw.extend_from_slice(&buf[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break (
                        String::from_utf8_lossy(&raw[..pos]).into_owned(),
                        raw[pos + 4..].to_vec(),
                    );
                }
            };
            let content_length: usize = head
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .and_then(|v| v.trim().parse().ok())
                })
                .unwrap_or(0);
            while body.len() < content_length {
                let n = stream.read(&mut buf).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                body.extend_from_slice(&buf[..n]);
            }
            assert!(
                head.to_ascii_lowercase().contains("authorization: bearer "),
                "worker request without bearer credential: {head}"
            );
            let mut parts = head.split_whitespace();
            let method = parts.next().unwrap_or_default();
            let path = parts.next().unwrap_or_default();
            let (status, response) = match (method, path) {
                ("POST", "/api/scheduled/v1/exec") => {
                    counts.submits.fetch_add(1, Ordering::SeqCst);
                    (202, r#"{"execution_id":"work-1"}"#)
                }
                ("GET", "/api/scheduled/v1/executions/work-1") => {
                    (200, r#"{"execution_id":"work-1","status":"completed"}"#)
                }
                ("POST", "/api/scheduled/v1/cancel") => {
                    let dispatch: serde_json::Value =
                        serde_json::from_slice(&body).expect("cancel dispatch JSON");
                    assert_eq!(dispatch["namespace"], "test");
                    assert_eq!(dispatch["worker_id"], "worker");
                    counts.cancels.fetch_add(1, Ordering::SeqCst);
                    (200, r#"{"stopped":true,"status":"cancelled"}"#)
                }
                _ => (404, "{}"),
            };
            let response = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                response.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        });
    }
}

fn invocation() -> Dispatch {
    let payload = Payload {
        code: "1+1".into(),
        session: "operator-test".into(),
        timeout_seconds: 1,
        heap_mb: 32,
        expires_at: Utc::now() + Delta::hours(1),
    };
    Dispatch {
        version: 1,
        namespace: "test".into(),
        worker_id: "worker".into(),
        owner: "n1".into(),
        epoch: 1,
        authority: "test".into(),
        schedule_id: 1,
        occurrence_id: 1,
        attempt: 1,
        payload_digest: digest(&payload),
        payload,
    }
}

fn executor() -> RemoteExecutor {
    let config = RemoteConfig {
        // Loopback origin passes production validation; TurmoilTransport
        // reaches the simulated "worker" host instead of a real socket.
        url: format!("http://127.0.0.1:{PORT}"),
        namespace: "test".into(),
        worker_id: "worker".into(),
        bearer_env: "PATH".into(),
        expires_at: Utc::now() + Delta::hours(1),
        session: "operator-test".into(),
        timeout_seconds: 1,
        heap_mb: 32,
    };
    let io = ServiceIo::native(|_| Ok(Some(serde_json::json!({"allow": true})))).unwrap();
    RemoteExecutor::new_with_transport(config, io, Arc::new(TurmoilTransport)).unwrap()
}

#[test]
fn cancel_partition_stays_unknown_until_repair_confirms_stop() {
    let counts = Arc::new(WorkerCounts::default());
    let worker_counts = counts.clone();
    let mut sim = turmoil::Builder::new()
        .rng_seed(42)
        .simulation_duration(Duration::from_secs(30))
        .build();
    sim.host("worker", move || worker(worker_counts.clone()));
    let client_counts = counts.clone();
    sim.client("client", async move {
        let executor = executor();
        // Healthy baseline: the worker confirms the stop.
        assert!(matches!(
            executor.cancel(invocation()).await,
            Outcome::Cancelled
        ));
        assert_eq!(client_counts.cancels.load(Ordering::SeqCst), 1);

        // Partitioned: the request never lands, so the stop is unconfirmed
        // and capacity must not be released on a guess.
        turmoil::partition("client", "worker");
        let result = executor.cancel(invocation()).await;
        assert!(
            matches!(&result, Outcome::Unknown(message) if message == "cancellation unavailable"),
            "partitioned cancel: {result:?}"
        );
        assert_eq!(client_counts.cancels.load(Ordering::SeqCst), 1);

        // After repair the same durable binding confirms the stop.
        turmoil::repair("client", "worker");
        assert!(matches!(
            executor.cancel(invocation()).await,
            Outcome::Cancelled
        ));
        assert_eq!(client_counts.cancels.load(Ordering::SeqCst), 2);
        Ok(())
    });
    sim.run().unwrap();
}

#[test]
fn lost_submission_under_partition_is_unknown_and_never_retried() {
    let counts = Arc::new(WorkerCounts::default());
    let worker_counts = counts.clone();
    let mut sim = turmoil::Builder::new()
        .rng_seed(7)
        .simulation_duration(Duration::from_secs(30))
        .build();
    sim.host("worker", move || worker(worker_counts.clone()));
    let client_counts = counts.clone();
    sim.client("client", async move {
        let executor = executor();
        turmoil::partition("client", "worker");
        let result = executor.execute_authorized(invocation()).await;
        assert!(
            matches!(&result, Outcome::Unknown(message) if message == "submission response lost"),
            "partitioned submit: {result:?}"
        );
        assert_eq!(client_counts.submits.load(Ordering::SeqCst), 0);

        // Exactly one submission after repair; no replay of the lost attempt
        // beyond the caller's explicit new call.
        turmoil::repair("client", "worker");
        assert!(matches!(
            executor.execute_authorized(invocation()).await,
            Outcome::Succeeded
        ));
        assert_eq!(client_counts.submits.load(Ordering::SeqCst), 1);
        Ok(())
    });
    sim.run().unwrap();
}

#[test]
fn cancel_worker_crash_stays_unknown_until_bounce_confirms_stop() {
    let counts = Arc::new(WorkerCounts::default());
    let worker_counts = counts.clone();
    // Client/main handshake: 1 = healthy cancel done, crash the worker;
    // 2 = crashed; 3 = crashed cancel done, bounce the worker; 4 = bounced.
    let phase = Arc::new(AtomicUsize::new(0));
    let client_phase = phase.clone();
    let client_counts = counts.clone();
    let mut sim = turmoil::Builder::new()
        .rng_seed(1)
        .simulation_duration(Duration::from_secs(60))
        .build();
    sim.host("worker", move || worker(worker_counts.clone()));
    sim.client("client", async move {
        let executor = executor();
        assert!(matches!(
            executor.cancel(invocation()).await,
            Outcome::Cancelled
        ));
        client_phase.store(1, Ordering::SeqCst);
        while client_phase.load(Ordering::SeqCst) < 2 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let result = executor.cancel(invocation()).await;
        assert!(
            matches!(&result, Outcome::Unknown(message) if message == "cancellation unavailable"),
            "crashed-worker cancel: {result:?}"
        );
        assert_eq!(client_counts.cancels.load(Ordering::SeqCst), 1);
        client_phase.store(3, Ordering::SeqCst);
        while client_phase.load(Ordering::SeqCst) < 4 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(matches!(
            executor.cancel(invocation()).await,
            Outcome::Cancelled
        ));
        assert_eq!(client_counts.cancels.load(Ordering::SeqCst), 2);
        Ok(())
    });
    // Drive the simulation from the controller so crash/bounce land between
    // client phases deterministically.
    let mut steps = 0;
    loop {
        steps += 1;
        assert!(steps < 1_000_000, "simulation did not converge");
        match phase.load(Ordering::SeqCst) {
            1 => {
                sim.crash("worker");
                phase.store(2, Ordering::SeqCst);
            }
            3 => {
                sim.bounce("worker");
                phase.store(4, Ordering::SeqCst);
            }
            _ => {}
        }
        if sim.step().unwrap() {
            break;
        }
    }
    assert_eq!(counts.cancels.load(Ordering::SeqCst), 2);
}
