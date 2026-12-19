use chrono::{Duration as Delta, Utc};
use http_body_util::{BodyExt, Full};
use hyper::{Response, body::Bytes, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use mcp_js_scheduler_core::Outcome;
use mcp_js_scheduler_runner::{RemoteConfig, RemoteExecutor};
use std::{
    convert::Infallible,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

fn invocation() -> mcp_js_scheduler_runner::scheduled_protocol::Dispatch {
    use mcp_js_scheduler_runner::scheduled_protocol::*;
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
fn config(url: String) -> RemoteConfig {
    RemoteConfig {
        url,
        namespace: "test".into(),
        worker_id: "worker".into(),
        bearer_env: "PATH".into(),
        expires_at: Utc::now() + Delta::hours(1),
        session: "operator-test".into(),
        timeout_seconds: 1,
        heap_mb: 32,
    }
}
#[tokio::test]
async fn accepted_is_not_completion_and_submission_is_never_repeated() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let posts = Arc::new(AtomicUsize::new(0));
    let gets = Arc::new(AtomicUsize::new(0));
    let (p, g) = (posts.clone(), gets.clone());
    let server = tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let (p, g) = (p.clone(), g.clone());
            tokio::spawn(async move {
                http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(socket),
                        service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                            let (p, g) = (p.clone(), g.clone());
                            async move {
                                assert!(req.headers().contains_key("authorization"));
                                let (status, body) = if req.method() == hyper::Method::POST {
                                    assert_eq!(req.uri().path(), "/api/scheduled/v1/exec");
                                    p.fetch_add(1, Ordering::SeqCst);
                                    let body = req.into_body().collect().await.unwrap().to_bytes();
                                    let value: serde_json::Value =
                                        serde_json::from_slice(&body).unwrap();
                                    assert_eq!(value["payload"]["code"], "1+1");
                                    (202, r#"{"execution_id":"work-1"}"#)
                                } else if g.fetch_add(1, Ordering::SeqCst) == 0 {
                                    (200, r#"{"execution_id":"work-1","status":"running"}"#)
                                } else {
                                    (200, r#"{"execution_id":"work-1","status":"completed"}"#)
                                };
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(status)
                                        .body(Full::new(Bytes::from_static(body.as_bytes())))
                                        .unwrap(),
                                )
                            }
                        }),
                    )
                    .await
                    .unwrap();
            });
        }
    });
    let executor = RemoteExecutor::new_with_io(config(url), remote_io()).unwrap();
    assert!(matches!(
        executor.execute_authorized(invocation()).await,
        Outcome::Succeeded
    ));
    assert_eq!(posts.load(Ordering::SeqCst), 1);
    assert_eq!(gets.load(Ordering::SeqCst), 2);
    server.abort();
}
#[tokio::test]
async fn lost_submission_response_is_unknown_without_retry() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = accepted.clone();
    let server = tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0; 8192];
            let _ = socket.read(&mut buffer).await;
            count.fetch_add(1, Ordering::SeqCst);
        }
    });
    assert!(matches!(
        RemoteExecutor::new_with_io(config(url), remote_io())
            .unwrap()
            .execute_authorized(invocation())
            .await,
        Outcome::Unknown(_)
    ));
    assert_eq!(accepted.load(Ordering::SeqCst), 1);
    server.abort();
}
#[tokio::test]
async fn expired_grant_never_contacts_worker() {
    let mut c = config("http://127.0.0.1:1".into());
    c.expires_at = Utc::now() - Delta::seconds(1);
    assert!(matches!(
        RemoteExecutor::new_with_io(c, remote_io())
            .unwrap()
            .execute_authorized(invocation())
            .await,
        Outcome::Failed(_)
    ));
}
#[test]
fn credential_urls_and_remote_plaintext_are_rejected() {
    assert!(RemoteExecutor::new_with_io(config("http://example.com".into()), remote_io()).is_err());
    assert!(
        RemoteExecutor::new_with_io(config("https://secret@example.com".into()), remote_io())
            .is_err()
    );
}

#[tokio::test]
async fn terminal_status_and_malformed_ack_classification() {
    for (status, expected) in [
        ("failed", "failed"),
        ("timed_out", "unknown"),
        ("cancelled", "unknown"),
        ("malformed_ack", "unknown"),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let posts = Arc::new(AtomicUsize::new(0));
        let count = posts.clone();
        let server = tokio::spawn(async move {
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let count = count.clone();
                tokio::spawn(async move {
                    let _ = http1::Builder::new()
                        .serve_connection(
                            TokioIo::new(socket),
                            service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                                let count = count.clone();
                                async move {
                                    let (code, body) = if req.method() == hyper::Method::POST {
                                        count.fetch_add(1, Ordering::SeqCst);
                                        let _ = req.into_body().collect().await;
                                        (
                                            202,
                                            if status == "malformed_ack" {
                                                "{}".into()
                                            } else {
                                                r#"{"execution_id":"work-1"}"#.into()
                                            },
                                        )
                                    } else {
                                        (
                                            200,
                                            format!(
                                                r#"{{"execution_id":"work-1","status":"{status}"}}"#
                                            ),
                                        )
                                    };
                                    Ok::<_, Infallible>(
                                        Response::builder()
                                            .status(code)
                                            .body(Full::new(Bytes::from(body)))
                                            .unwrap(),
                                    )
                                }
                            }),
                        )
                        .await;
                });
            }
        });
        let result = RemoteExecutor::new_with_io(config(url), remote_io())
            .unwrap()
            .execute_authorized(invocation())
            .await;
        assert!(
            match expected {
                "failed" => matches!(result, Outcome::Failed(_)),
                _ => matches!(result, Outcome::Unknown(_)),
            },
            "{status}: {result:?}"
        );
        assert_eq!(posts.load(Ordering::SeqCst), 1);
        server.abort();
    }
}

fn remote_io() -> mcp_js_scheduler_runner::service_io::ServiceIo {
    mcp_js_scheduler_runner::service_io::ServiceIo::native(|_| {
        Ok(Some(serde_json::json!({"allow":true})))
    })
    .unwrap()
}

#[tokio::test]
async fn absent_service_grant_prevents_submission() {
    let executor = RemoteExecutor::new(config("http://127.0.0.1:1".into())).unwrap();
    assert!(matches!(executor.execute_authorized(invocation()).await,
        Outcome::Failed(ref message) if message.contains("scheduler_secret denied")));
}

// --- Cancellation and submission/status error classification ---
//
// Cancellation is only confirmed when the worker reports the execution
// stopped; every gate, transport failure, or ambiguous reply must stay
// Unknown so capacity is not released on a guess.

/// Loopback worker stub. The handler receives (method, path, body) and
/// returns (status, response body). Returns the base URL, a request
/// counter, and the server task.
async fn worker_stub<F>(handler: F) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>)
where
    F: Fn(&str, &str, &str) -> (u16, String) + Send + Sync + 'static,
{
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let count = requests.clone();
    let handler = Arc::new(handler);
    let server = tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let (count, handler) = (count.clone(), handler.clone());
            tokio::spawn(async move {
                let _ = http1::Builder::new()
                    .serve_connection(
                        TokioIo::new(socket),
                        service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                            let (count, handler) = (count.clone(), handler.clone());
                            async move {
                                assert!(req.headers().contains_key("authorization"));
                                let method = req.method().to_string();
                                let path = req.uri().path().to_string();
                                let body = req.into_body().collect().await.unwrap().to_bytes();
                                count.fetch_add(1, Ordering::SeqCst);
                                let (status, body) =
                                    handler(&method, &path, &String::from_utf8_lossy(&body));
                                Ok::<_, Infallible>(
                                    Response::builder()
                                        .status(status)
                                        .body(Full::new(Bytes::from(body)))
                                        .unwrap(),
                                )
                            }
                        }),
                    )
                    .await;
            });
        }
    });
    (url, requests, server)
}

fn io_denying(denied: &'static str) -> mcp_js_scheduler_runner::service_io::ServiceIo {
    mcp_js_scheduler_runner::service_io::ServiceIo::native(move |input| {
        Ok(if input["operation"] == denied {
            None
        } else {
            Some(serde_json::json!({"allow": true}))
        })
    })
    .unwrap()
}

#[tokio::test]
async fn cancel_is_confirmed_only_when_worker_reports_stopped() {
    // (response body, grant already expired, expected outcome description)
    for (body, expired, expected) in [
        (
            r#"{"stopped":true,"status":"cancelled"}"#,
            false,
            "cancelled",
        ),
        // Expiry prevents new admission, not cleanup of admitted work.
        (
            r#"{"stopped":true,"status":"cancelled"}"#,
            true,
            "cancelled",
        ),
        (
            r#"{"stopped":true,"status":"completed"}"#,
            false,
            "succeeded",
        ),
        (r#"{"stopped":true,"status":"failed"}"#, false, "failed"),
        (r#"{"stopped":true,"status":"timed_out"}"#, false, "failed"),
        (
            r#"{"stopped":false,"status":"cancelled"}"#,
            false,
            "pending",
        ),
        (r#"{"status":"cancelled"}"#, false, "pending"),
        (
            r#"{"stopped":true,"status":"running"}"#,
            false,
            "unconfirmed",
        ),
        (r#"{"stopped":true}"#, false, "unconfirmed"),
    ] {
        let (url, requests, server) = worker_stub(move |method, path, request| {
            assert_eq!(method, "POST");
            assert_eq!(path, "/api/scheduled/v1/cancel");
            let dispatch: serde_json::Value = serde_json::from_str(request).unwrap();
            assert_eq!(dispatch["namespace"], "test");
            assert_eq!(dispatch["worker_id"], "worker");
            assert_eq!(dispatch["schedule_id"], 1);
            (200, body.to_string())
        })
        .await;
        let mut c = config(url);
        if expired {
            c.expires_at = Utc::now() - Delta::seconds(1);
        }
        let result = RemoteExecutor::new_with_io(c, remote_io())
            .unwrap()
            .cancel(invocation())
            .await;
        let ok = match expected {
            "cancelled" => matches!(result, Outcome::Cancelled),
            "succeeded" => matches!(result, Outcome::Succeeded),
            "failed" => matches!(&result, Outcome::Failed(message)
                if message == "worker confirmed stopped execution"),
            "pending" => matches!(&result, Outcome::Unknown(message)
                if message == "cancellation pending"),
            _ => matches!(&result, Outcome::Unknown(message)
                if message == "unconfirmed cancellation status"),
        };
        assert!(ok, "{body} expired={expired}: {result:?}");
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        server.abort();
    }
}

#[tokio::test]
async fn cancel_gates_and_transport_failures_stay_unknown() {
    // Policy gates run before any worker contact.
    for denied in ["scheduler_secret", "scheduler_cancel"] {
        let result =
            RemoteExecutor::new_with_io(config("http://127.0.0.1:1".into()), io_denying(denied))
                .unwrap()
                .cancel(invocation())
                .await;
        assert!(
            matches!(&result, Outcome::Unknown(message) if message.contains(denied)),
            "{denied}: {result:?}"
        );
    }

    // A missing credential reference cannot confirm cancellation either.
    let mut c = config("http://127.0.0.1:1".into());
    c.bearer_env = "MCP_JS_COVERAGE_TEST_MISSING_CREDENTIAL".into();
    let result = RemoteExecutor::new_with_io(c, remote_io())
        .unwrap()
        .cancel(invocation())
        .await;
    assert!(matches!(&result, Outcome::Unknown(message)
        if message == "cancellation credential unavailable"));

    // Unreachable worker: the request may or may not have landed.
    let result = RemoteExecutor::new_with_io(config("http://127.0.0.1:1".into()), remote_io())
        .unwrap()
        .cancel(invocation())
        .await;
    assert!(matches!(&result, Outcome::Unknown(message)
        if message == "cancellation unavailable"));

    // Non-success and malformed replies do not confirm a stop.
    for (status, body, expected) in [
        (500, "{}", "cancellation not confirmed"),
        (404, "{}", "cancellation not confirmed"),
        (200, "not json", "invalid cancellation response"),
    ] {
        let (url, _, server) = worker_stub(move |_, _, _| (status, body.to_string())).await;
        let result = RemoteExecutor::new_with_io(config(url), remote_io())
            .unwrap()
            .cancel(invocation())
            .await;
        assert!(
            matches!(&result, Outcome::Unknown(message) if message == expected),
            "{status} {body}: {result:?}"
        );
        server.abort();
    }

    // Even a stopped reply is unusable when reading it is not authorized.
    let (url, _, server) =
        worker_stub(|_, _, _| (200, r#"{"stopped":true,"status":"cancelled"}"#.to_string())).await;
    let result = RemoteExecutor::new_with_io(config(url), io_denying("scheduler_read"))
        .unwrap()
        .cancel(invocation())
        .await;
    assert!(matches!(&result, Outcome::Unknown(message)
        if message.contains("scheduler_read")));
    server.abort();
}

#[tokio::test]
async fn execute_rejects_invalid_binding_and_missing_credential() {
    // Binding mismatches and a tampered payload fail before submission;
    // the unreachable URL proves no worker contact is needed to decide.
    let mut wrong_namespace = invocation();
    wrong_namespace.namespace = "other".into();
    let mut wrong_worker = invocation();
    wrong_worker.worker_id = "other".into();
    let mut tampered = invocation();
    tampered.payload.code = "2+2".into();
    for dispatch in [wrong_namespace, wrong_worker, tampered] {
        let result = RemoteExecutor::new_with_io(config("http://127.0.0.1:1".into()), remote_io())
            .unwrap()
            .execute_authorized(dispatch)
            .await;
        assert!(
            matches!(&result, Outcome::Failed(message)
            if message == "invalid scheduled dispatch binding"),
            "{result:?}"
        );
    }

    let mut c = config("http://127.0.0.1:1".into());
    c.bearer_env = "MCP_JS_COVERAGE_TEST_MISSING_CREDENTIAL".into();
    let result = RemoteExecutor::new_with_io(c, remote_io())
        .unwrap()
        .execute_authorized(invocation())
        .await;
    assert!(matches!(&result, Outcome::Failed(message)
        if message == "credential reference unavailable before submission"));

    // The submit gate is evaluated after the secret gate and credential
    // lookup, and still prevents any submission attempt.
    let result = RemoteExecutor::new_with_io(
        config("http://127.0.0.1:1".into()),
        io_denying("scheduler_submit"),
    )
    .unwrap()
    .execute_authorized(invocation())
    .await;
    assert!(matches!(&result, Outcome::Failed(message)
        if message.contains("scheduler_submit")));
}

#[tokio::test]
async fn execute_submission_response_classification() {
    let key = invocation().key();
    for (status, body, expected) in [
        // A 410 only proves no launch when it binds to this invocation.
        (
            410,
            r#"{"not_launched":true,"invocation":"someone-else"}"#.to_string(),
            "unbound no-launch response",
        ),
        (
            410,
            format!(r#"{{"not_launched":false,"invocation":"{key}"}}"#),
            "unbound no-launch response",
        ),
        (410, "not json".to_string(), "unbound no-launch response"),
        (
            202,
            r#"{"execution_id":""}"#.to_string(),
            "invalid execution identity",
        ),
        (
            202,
            r#"{"execution_id":"work/1"}"#.to_string(),
            "invalid execution identity",
        ),
        (
            202,
            r#"{"execution_id":"work_1"}"#.to_string(),
            "invalid execution identity",
        ),
    ] {
        let response_body = body.clone();
        let (url, requests, server) = worker_stub(move |method, path, _| {
            assert_eq!(method, "POST");
            assert_eq!(path, "/api/scheduled/v1/exec");
            (status, response_body.clone())
        })
        .await;
        let result = RemoteExecutor::new_with_io(config(url), remote_io())
            .unwrap()
            .execute_authorized(invocation())
            .await;
        assert!(
            matches!(&result, Outcome::Unknown(message) if message == expected),
            "{status} {body}: {result:?}"
        );
        assert_eq!(requests.load(Ordering::SeqCst), 1, "never resubmits");
        server.abort();
    }

    // An acknowledgement that may not be read cannot be trusted.
    let (url, _, server) =
        worker_stub(|_, _, _| (202, r#"{"execution_id":"work-1"}"#.to_string())).await;
    let result = RemoteExecutor::new_with_io(config(url), io_denying("scheduler_read"))
        .unwrap()
        .execute_authorized(invocation())
        .await;
    assert!(matches!(&result, Outcome::Unknown(message)
        if message.contains("scheduler_read")));
    server.abort();
}

#[tokio::test]
async fn execute_status_poll_classification() {
    for (get_status, get_body, expected) in [
        (500, "{}", "execution status lost or access revoked"),
        (404, "{}", "execution status lost or access revoked"),
        (200, "not json", "invalid execution status"),
        (
            200,
            r#"{"execution_id":"work-2","status":"completed"}"#,
            "execution status identity mismatch",
        ),
    ] {
        let (url, _, server) = worker_stub(move |method, path, _| {
            if method == "POST" {
                (202, r#"{"execution_id":"work-1"}"#.to_string())
            } else {
                assert_eq!(path, "/api/scheduled/v1/executions/work-1");
                (get_status, get_body.to_string())
            }
        })
        .await;
        let result = RemoteExecutor::new_with_io(config(url), remote_io())
            .unwrap()
            .execute_authorized(invocation())
            .await;
        assert!(
            matches!(&result, Outcome::Unknown(message) if message == expected),
            "{get_status} {get_body}: {result:?}"
        );
        server.abort();
    }

    // Cancelling is not stopped; polling continues until the worker
    // confirms the execution actually stopped.
    let polls = Arc::new(AtomicUsize::new(0));
    let seen = polls.clone();
    let (url, _, server) = worker_stub(move |method, _, _| {
        if method == "POST" {
            (202, r#"{"execution_id":"work-1"}"#.to_string())
        } else if seen.fetch_add(1, Ordering::SeqCst) == 0 {
            (
                200,
                r#"{"execution_id":"work-1","status":"cancelling"}"#.to_string(),
            )
        } else {
            (
                200,
                r#"{"execution_id":"work-1","status":"cancelled","stopped":true}"#.to_string(),
            )
        }
    })
    .await;
    let result = RemoteExecutor::new_with_io(config(url), remote_io())
        .unwrap()
        .execute_authorized(invocation())
        .await;
    assert!(matches!(result, Outcome::Cancelled), "{result:?}");
    assert_eq!(polls.load(Ordering::SeqCst), 2);
    server.abort();

    // Denying the status gate after a successful submission is Unknown:
    // the work was admitted and may still run.
    let (url, requests, server) =
        worker_stub(|_, _, _| (202, r#"{"execution_id":"work-1"}"#.to_string())).await;
    let result = RemoteExecutor::new_with_io(config(url), io_denying("scheduler_status"))
        .unwrap()
        .execute_authorized(invocation())
        .await;
    assert!(matches!(&result, Outcome::Unknown(message)
        if message.contains("scheduler_status")));
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "submitted, never polled"
    );
    server.abort();

    // Denying only the poll's read (the receipt read is allowed) is also
    // Unknown rather than a guessed terminal state.
    let reads = Arc::new(AtomicUsize::new(0));
    let io = mcp_js_scheduler_runner::service_io::ServiceIo::native(move |input| {
        let deny =
            input["operation"] == "scheduler_read" && reads.fetch_add(1, Ordering::SeqCst) > 0;
        Ok(if deny {
            None
        } else {
            Some(serde_json::json!({"allow": true}))
        })
    })
    .unwrap();
    let (url, _, server) = worker_stub(|method, _, _| {
        if method == "POST" {
            (202, r#"{"execution_id":"work-1"}"#.to_string())
        } else {
            (
                200,
                r#"{"execution_id":"work-1","status":"completed"}"#.to_string(),
            )
        }
    })
    .await;
    let result = RemoteExecutor::new_with_io(config(url), io)
        .unwrap()
        .execute_authorized(invocation())
        .await;
    assert!(
        matches!(&result, Outcome::Unknown(message)
        if message.contains("scheduler_read")),
        "{result:?}"
    );
    server.abort();
}

#[tokio::test]
async fn execute_status_connection_loss_is_unknown() {
    // The worker accepts the submission, then drops the status request.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buffer = [0; 8192];
            let read = socket.read(&mut buffer).await.unwrap_or(0);
            if buffer[..read].starts_with(b"POST") {
                let body = r#"{"execution_id":"work-1"}"#;
                let response = format!(
                    "HTTP/1.1 202 Accepted\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
            }
            // GET connections are dropped without a response.
        }
    });
    let result = RemoteExecutor::new_with_io(config(url), remote_io())
        .unwrap()
        .execute_authorized(invocation())
        .await;
    assert!(
        matches!(&result, Outcome::Unknown(message)
        if message == "execution status unavailable"),
        "{result:?}"
    );
    server.abort();
}

#[test]
fn remote_config_limits_and_origin_validation() {
    fn expect_error(c: RemoteConfig, needle: &str) {
        match RemoteExecutor::new_with_io(c, remote_io()) {
            Ok(_) => panic!("config unexpectedly accepted, wanted error containing {needle:?}"),
            Err(error) => assert!(error.contains(needle), "{error} lacks {needle:?}"),
        }
    }

    let base = || config("https://worker.example".into());
    for mutate in [
        (|c: &mut RemoteConfig| c.namespace.clear()) as fn(&mut RemoteConfig),
        |c: &mut RemoteConfig| c.worker_id.clear(),
        |c: &mut RemoteConfig| c.bearer_env.clear(),
        |c: &mut RemoteConfig| c.session.clear(),
        |c: &mut RemoteConfig| c.timeout_seconds = 0,
        |c: &mut RemoteConfig| c.timeout_seconds = 301,
        |c: &mut RemoteConfig| c.heap_mb = 15,
        |c: &mut RemoteConfig| c.heap_mb = 4097,
    ] {
        let mut c = base();
        mutate(&mut c);
        expect_error(c, "invalid execution authority or limits");
    }
    // Boundary values are accepted.
    for (timeout_seconds, heap_mb) in [(1, 16), (300, 4096)] {
        let mut c = base();
        c.timeout_seconds = timeout_seconds;
        c.heap_mb = heap_mb;
        assert!(RemoteExecutor::new_with_io(c, remote_io()).is_ok());
    }

    // The worker URL must be a bare origin: no path, query, fragment, or
    // embedded credentials, and plaintext only on loopback.
    for url in [
        "https://worker.example/path",
        "https://worker.example/?query=1",
        "https://worker.example/#fragment",
        "https://user:pass@worker.example",
        "http://192.0.2.1",
    ] {
        expect_error(config(url.into()), "worker");
    }
    expect_error(config("not a url".into()), "");
    for url in [
        "http://localhost:8080",
        "http://[::1]:8080",
        "https://worker.example",
    ] {
        assert!(
            RemoteExecutor::new_with_io(config(url.into()), remote_io()).is_ok(),
            "{url}"
        );
    }
}

/// Regression (Codex review on #513): a denied `scheduler_read` must return
/// without polling the deferred body future — the gate runs before the
/// body is buffered or waited on, on both cancel and submit paths.
#[tokio::test]
async fn denied_scheduler_read_never_polls_response_body() {
    use mcp_js_scheduler_runner::{RemoteResponse, RemoteTransport};
    use std::{future::Future, pin::Pin, sync::atomic::AtomicBool, task::Poll};

    struct UnreadBodyTransport {
        polled: Arc<AtomicBool>,
        status: u16,
    }
    impl RemoteTransport for UnreadBodyTransport {
        fn request<'a>(
            &'a self,
            _method: &'a str,
            _url: String,
            _token: String,
            _body: Option<serde_json::Value>,
        ) -> Pin<Box<dyn Future<Output = Result<RemoteResponse, String>> + Send + 'a>> {
            let polled = self.polled.clone();
            let status = self.status;
            Box::pin(async move {
                Ok(RemoteResponse {
                    status,
                    body: Box::pin(std::future::poll_fn(move |_| {
                        polled.store(true, Ordering::SeqCst);
                        Poll::Ready(Ok(Vec::new()))
                    })),
                })
            })
        }
    }

    for (status, cancel) in [(200, true), (202, false)] {
        let polled = Arc::new(AtomicBool::new(false));
        let executor = RemoteExecutor::new_with_transport(
            config("http://127.0.0.1:4000".into()),
            io_denying("scheduler_read"),
            Arc::new(UnreadBodyTransport {
                polled: polled.clone(),
                status,
            }),
        )
        .unwrap();
        let result = if cancel {
            executor.cancel(invocation()).await
        } else {
            executor.execute_authorized(invocation()).await
        };
        assert!(
            matches!(&result, Outcome::Unknown(message) if message.contains("scheduler_read")),
            "cancel={cancel}: {result:?}"
        );
        assert!(
            !polled.load(Ordering::SeqCst),
            "cancel={cancel}: body polled despite denied scheduler_read"
        );
    }
}
