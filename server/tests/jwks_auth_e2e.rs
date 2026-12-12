//! End-to-end tests for bearer-token enforcement (`--jwks-url`) on the
//! Streamable HTTP transport, covering session-less requests.
//!
//! When a JWKS URL is configured, `enforce_bearer_auth` sits in front of
//! `/mcp` and the REST API and rejects any routed request without a
//! JWKS-verified bearer token with `401 Unauthorized` — before the MCP service
//! (and its header capture) runs. Genuine CORS preflights terminate in the
//! middleware without reaching an application handler. Session-less POSTs
//! (protocol `2026-07-28`) never send `initialize`, so this pins the
//! fail-closed behavior for them specifically: no token and bad token are
//! rejected, a valid token executes.

#[path = "support/s3.rs"]
mod s3;

use jsonwebtoken::{EncodingKey, Header, encode};
use reqwest::Client;
use serde_json::{Value, json};
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::time::{Duration, sleep};

const PROTOCOL_VERSION: &str = "2026-07-28";
const HMAC_SECRET: &[u8] = b"jwks-auth-e2e-shared-secret-0123456789abcdef";
const KEY_ID: &str = "jwks-auth-e2e-key";
const EXPECTED_ISSUER: &str = "https://issuer.example/";
const EXPECTED_AUDIENCE: &str = "mcp-v8";
const EXPECTED_SUBJECT: &str = "service-account-mcp-v8";

// ── Minimal JWKS endpoint ──────────────────────────────────────────────────
//
// Serves one symmetric (oct / HS256) JWK over hand-rolled HTTP/1.1 — enough
// for the server's `JwksKeyStore` (a plain reqwest GET) without pulling a
// web framework into dev-dependencies.

fn jwks_body() -> String {
    use base64::Engine as _;
    let k = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(HMAC_SECRET);
    json!({
        "keys": [{
            "kty": "oct",
            "kid": KEY_ID,
            "alg": "HS256",
            "k": k,
        }]
    })
    .to_string()
}

async fn start_jwks_server() -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind jwks listener");
    let url = format!("http://{}/jwks.json", listener.local_addr().unwrap());
    let body = jwks_body();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let body = body.clone();
            tokio::spawn(async move {
                // Drain the request head; the path doesn't matter.
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    (url, task)
}

fn token(
    issuer: &str,
    audience: &str,
    subject: &str,
    include_expiration: bool,
    algorithm: jsonwebtoken::Algorithm,
) -> String {
    let mut header = Header::new(algorithm);
    header.kid = Some(KEY_ID.to_string());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let mut claims = json!({
        "sub": subject,
        "iss": issuer,
        "aud": audience,
        "iat": now,
        "jti": uuid::Uuid::new_v4().to_string(),
    });
    if include_expiration {
        claims["exp"] = json!(now + 3600);
    }
    encode(&header, &claims, &EncodingKey::from_secret(HMAC_SECRET)).expect("encode jwt")
}

/// Mint an HS256 token bound to this test service's issuer and audience.
fn valid_token() -> String {
    token(
        EXPECTED_ISSUER,
        EXPECTED_AUDIENCE,
        EXPECTED_SUBJECT,
        true,
        jsonwebtoken::Algorithm::HS256,
    )
}

// ── Server harness ─────────────────────────────────────────────────────────

struct TestStorage {
    directory: Arc<tempfile::TempDir>,
    port: u16,
    sqlite: Option<std::path::PathBuf>,
    object_store: Option<Arc<s3::S3>>,
    sandbox: bool,
}

impl TestStorage {
    fn new() -> std::io::Result<Self> {
        Ok(Self {
            directory: Arc::new(tempfile::tempdir()?),
            port: find_available_port(),
            sqlite: None,
            object_store: None,
            sandbox: false,
        })
    }
}

struct HttpServer {
    child: Option<tokio::process::Child>,
    base_url: String,
    _data: Arc<tempfile::TempDir>,
}

impl HttpServer {
    async fn start(jwks_url: &str) -> Result<Self, Box<dyn std::error::Error>> {
        Self::start_mode(jwks_url, false).await
    }

    async fn start_mode(
        jwks_url: &str,
        scheduled: bool,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let storage = TestStorage::new()?;
        Self::start_at(
            jwks_url,
            scheduled,
            EXPECTED_ISSUER,
            EXPECTED_SUBJECT,
            &storage,
        )
        .await
    }

    async fn start_at(
        jwks_url: &str,
        scheduled: bool,
        issuer: &str,
        subject: &str,
        storage: &TestStorage,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let data = storage.directory.clone();
        let port = storage.port;
        let mut command = Command::new(env!("CARGO_BIN_EXE_server"));
        command.args([
            "--http-port",
            &port.to_string(),
            "--allowed-origins",
            "https://client.example",
        ]);
        if !jwks_url.is_empty() {
            command.args([
                "--jwks-url",
                jwks_url,
                "--allow-insecure-loopback-jwks",
                "--jwks-issuer",
                issuer,
                "--jwks-audience",
                EXPECTED_AUDIENCE,
                "--jwks-subject",
                subject,
                "--jwks-algorithm",
                "HS256",
            ]);
        }
        let log = tempfile::tempfile()?;
        let grant = json!({"pre":[{"url":"inline:js:function pre(){return {allow:true}}"}]});
        command
            .arg("--policies-json")
            .arg(json!({"service":grant, "console":grant, "runtime":grant, "artifacts":grant}).to_string())
            .env("MCP_V8_HTTP_FUNCTIONS_DIR", data.path().join("functions"))
            .args(["--heap-store", "none", "--session-db-path"])
            .arg(data.path().join("sessions"))
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::from(log.try_clone()?));
        if storage.sandbox {
            command.args(["--sandbox-manifest", r#"{"version":"0.1.0","network":{"mode":"unrestricted"}}"#]);
        }
        if let Some(objects) = &storage.object_store {
            objects.configure(&mut command);
            command
                .arg("--cache-dir")
                .arg(data.path().join("object-cache"));
        }
        if let Some(path) = &storage.sqlite {
            command.arg("--sqlite-path").arg(path);
        }
        if scheduled {
            let config = data.path().join("worker.json");
            std::fs::write(&config, json!({"namespace":"test", "worker_id":"test-worker",
                "data_dir":data.path().join("worker"), "bearer_env":"HTTP_FUNCTION_TEST_WORKER_TOKEN",
                "admission_bearer_env":"HTTP_FUNCTION_TEST_ADMISSION_TOKEN",
                "admission_urls":["http://127.0.0.1:1"]}).to_string())?;
            command
                .env("MCP_SCHEDULED_WORKER_CONFIG", config)
                .env("HTTP_FUNCTION_TEST_WORKER_TOKEN", "test-worker-token")
                .env("HTTP_FUNCTION_TEST_ADMISSION_TOKEN", "test-admission-token");
        }
        let mut child = command.spawn()?;

        let base_url = format!("http://127.0.0.1:{}", port);
        let client = Client::new();
        // The REST API sits behind auth too: readiness is "the socket
        // answers", whatever the status code.
        let health = format!("{}/api/executions", base_url);
        for _ in 0..150 {
            if let Some(status) = child.try_wait()? {
                use std::io::{Read as _, Seek as _};
                let mut output = String::new();
                let mut log = log;
                log.rewind()?;
                log.read_to_string(&mut output)?;
                return Err(format!("server exited {status}: {output}").into());
            }
            if client
                .get(&health)
                .timeout(Duration::from_millis(100))
                .send()
                .await
                .is_ok()
            {
                return Ok(Self {
                    child: Some(child),
                    base_url,
                    _data: data,
                });
            }
            sleep(Duration::from_millis(100)).await;
        }
        Err("server did not become ready within 15s".into())
    }

    fn mcp_url(&self) -> String {
        format!("{}/mcp", self.base_url)
    }

    async fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            #[cfg(unix)]
            if let Some(pid) = child.id() {
                // Match a normal service shutdown so sled flushes pending writes.
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGINT);
                }
                if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_secs(5), child.wait()).await
                {
                    return;
                }
            }
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.start_kill();
        }
    }
}

fn find_available_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

// ── Session-less request helper ────────────────────────────────────────────

fn sessionless_run_js_body() -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": "run_js",
            "arguments": { "code": "console.log(6 * 7)" },
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": PROTOCOL_VERSION,
                "io.modelcontextprotocol/clientInfo": { "name": "jwks-auth-e2e", "version": "1.0.0" },
                "io.modelcontextprotocol/clientCapabilities": {}
            }
        }
    })
}

fn sessionless_request(client: &Client, url: &str, token: Option<&str>) -> reqwest::RequestBuilder {
    management_request(client, url, token, "run_js", sessionless_run_js_body())
}

fn management_request(
    client: &Client,
    url: &str,
    token: Option<&str>,
    name: &str,
    body: Value,
) -> reqwest::RequestBuilder {
    let mut req = client
        .post(url)
        .header("Accept", "application/json, text/event-stream")
        .header("MCP-Protocol-Version", PROTOCOL_VERSION)
        .header("Mcp-Method", "tools/call")
        .header("Mcp-Name", name)
        .json(&body);
    if let Some(token) = token {
        req = req.header("Authorization", format!("Bearer {token}"));
    }
    req
}

// ── Tests ──────────────────────────────────────────────────────────────────

/// With JWKS enforcement on, a session-less POST fails closed: no token and
/// an unverifiable token are both rejected with 401 before any execution,
/// while a JWKS-verified token executes normally.
#[tokio::test]
async fn sessionless_requests_fail_closed_without_valid_token() {
    let (jwks_url, jwks_task) = start_jwks_server().await;
    let mut server = HttpServer::start(&jwks_url).await.expect("server start");
    let client = Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("client");
    let url = server.mcp_url();

    // No token → 401, no JSON-RPC result.
    let resp = sessionless_request(&client, &url, None)
        .send()
        .await
        .expect("request without token");
    assert_eq!(
        resp.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "missing token must be rejected"
    );
    let body = resp.text().await.unwrap_or_default();
    assert!(
        !body.contains("\"result\""),
        "rejected request must not carry a tool result: {body}"
    );

    // Garbage token → 401.
    let resp = sessionless_request(&client, &url, Some("not.a.jwt"))
        .send()
        .await
        .expect("request with invalid token");
    assert_eq!(
        resp.status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "unverifiable token must be rejected"
    );

    // Tokens signed by the same JWKS key but intended for another application
    // or trust domain must not cross the authentication boundary.
    for token in [
        token(
            EXPECTED_ISSUER,
            "other-application",
            EXPECTED_SUBJECT,
            true,
            jsonwebtoken::Algorithm::HS256,
        ),
        token(
            "https://other-issuer.example/",
            EXPECTED_AUDIENCE,
            EXPECTED_SUBJECT,
            true,
            jsonwebtoken::Algorithm::HS256,
        ),
        token(
            EXPECTED_ISSUER,
            EXPECTED_AUDIENCE,
            "service-account-other-client",
            true,
            jsonwebtoken::Algorithm::HS256,
        ),
        token(
            EXPECTED_ISSUER,
            EXPECTED_AUDIENCE,
            EXPECTED_SUBJECT,
            false,
            jsonwebtoken::Algorithm::HS256,
        ),
        token(
            EXPECTED_ISSUER,
            EXPECTED_AUDIENCE,
            EXPECTED_SUBJECT,
            true,
            jsonwebtoken::Algorithm::HS384,
        ),
    ] {
        let resp = sessionless_request(&client, &url, Some(&token))
            .send()
            .await
            .expect("request with mismatched token");
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::UNAUTHORIZED,
            "mismatched trust-domain token must be rejected"
        );
    }

    // A current token with the configured issuer, audience, subject, and
    // algorithm remains authorized and reaches the ordinary execution path.
    let resp = sessionless_request(&client, &url, Some(&valid_token()))
        .send()
        .await
        .expect("request with valid token");
    assert!(
        resp.status().is_success(),
        "valid token should be accepted: {}",
        resp.status()
    );
    let body = resp.text().await.expect("body");
    assert!(
        body.contains("42"),
        "authorized call should carry run_js output 42: {body}"
    );

    let definition_url = format!("{}/api/http-functions/v1/definitions/echo", server.base_url);
    let invoke_url = format!("{}/functions/v1/echo", server.base_url);
    let definition = json!({"version":1,"methods":["POST","OPTIONS"],"export":"handler",
        "source":"async function handler(r) { return {status:200,body:r.method}; }"});
    for token in [None, Some("not.a.jwt")] {
        for (method, endpoint) in [
            ("PUT", &definition_url),
            ("GET", &definition_url),
            ("DELETE", &definition_url),
            ("POST", &invoke_url),
        ] {
            let mut request = client
                .request(method.parse().unwrap(), endpoint)
                .json(&definition);
            if let Some(token) = token {
                request = request.bearer_auth(token);
            }
            assert_eq!(
                request.send().await.unwrap().status().as_u16(),
                401,
                "{method} {endpoint}"
            );
        }
    }
    let token = valid_token();
    let registered = client
        .put(&definition_url)
        .bearer_auth(&token)
        .header("if-none-match", "*")
        .json(&definition)
        .send()
        .await
        .unwrap();
    assert_eq!(registered.status().as_u16(), 200);
    let etag = registered.headers()["etag"].clone();
    let invoked = client
        .post(&invoke_url)
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(invoked.status().as_u16(), 200);
    assert_eq!(invoked.text().await.unwrap(), "POST");
    for token in [None, Some("not.a.jwt")] {
        let mut request = client
            .request(reqwest::Method::OPTIONS, &invoke_url)
            .header("origin", "https://client.example");
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        assert_eq!(request.send().await.unwrap().status().as_u16(), 401);
    }
    let invoked = client
        .request(reqwest::Method::OPTIONS, &invoke_url)
        .header("origin", "https://client.example")
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(invoked.status().as_u16(), 200);
    assert_eq!(invoked.text().await.unwrap(), "OPTIONS");

    // A genuine preflight is answered by auth middleware and never executes
    // the registered OPTIONS handler.
    let preflight = client
        .request(reqwest::Method::OPTIONS, &invoke_url)
        .header("origin", "https://client.example")
        .header("access-control-request-method", "POST")
        .header("access-control-request-headers", "authorization")
        .send()
        .await
        .unwrap();
    assert_eq!(preflight.status().as_u16(), 204);
    assert_eq!(
        preflight.headers()["access-control-allow-origin"],
        "https://client.example"
    );
    assert_eq!(preflight.text().await.unwrap(), "");

    let rejected_origin = client
        .request(reqwest::Method::OPTIONS, &invoke_url)
        .header("origin", "https://attacker.example")
        .header("access-control-request-method", "POST")
        .send()
        .await
        .unwrap();
    assert_eq!(rejected_origin.status().as_u16(), 403);

    for malformed in [
        client
            .request(reqwest::Method::OPTIONS, &invoke_url)
            .header("origin", "https://client.example"),
        client
            .request(reqwest::Method::OPTIONS, &invoke_url)
            .header("origin", "https://client.example")
            .header("access-control-request-method", "not a method"),
    ] {
        assert_eq!(malformed.send().await.unwrap().status().as_u16(), 401);
    }
    assert_eq!(
        client
            .delete(&definition_url)
            .bearer_auth(&token)
            .header("if-match", etag)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        200
    );

    server.stop().await;
    jwks_task.abort();
}

#[tokio::test]
async fn scheduled_only_transport_does_not_mount_function_or_legacy_routes() {
    let (jwks_url, jwks_task) = start_jwks_server().await;
    let mut server = HttpServer::start_mode(&jwks_url, true).await.unwrap();
    let client = Client::new();
    let token = valid_token();
    for (method, path) in [
        ("POST", "/functions/v1/echo"),
        ("PUT", "/api/http-functions/v1/definitions/echo"),
        ("GET", "/api/http-functions/v1/definitions"),
        ("POST", "/api/exec"),
        ("POST", "/mcp"),
    ] {
        let reply = client
            .request(
                method.parse().unwrap(),
                format!("{}{path}", server.base_url),
            )
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(reply.status().as_u16(), 404, "{method} {path}");
    }
    server.stop().await;
    jwks_task.abort();
}

#[tokio::test]
async fn function_mcp_management_requires_transport_authorization_for_every_tool() {
    let (jwks_url, jwks_task) = start_jwks_server().await;
    let mut server = HttpServer::start(&jwks_url).await.unwrap();
    let client = Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap();
    let definition = json!({"version":1,"methods":["POST"],"export":"handler",
        "source":"function handler(){return {status:200,body:'authorized'}}",
        "limits":{"timeout_seconds":3,"heap_mb":32}});
    for (name, arguments) in [
        (
            "http_function_create",
            json!({"name":"protected","definition":definition}),
        ),
        ("http_function_list", json!({})),
        ("http_function_lookup", json!({"name":"protected"})),
        (
            "http_function_update",
            json!({"name":"protected","revision":"00000000-0000-0000-0000-000000000000","definition":definition}),
        ),
        (
            "http_function_delete",
            json!({"name":"protected","revision":"00000000-0000-0000-0000-000000000000"}),
        ),
        (
            "http_function_invoke",
            json!({"name":"protected","method":"POST"}),
        ),
    ] {
        let mut body = sessionless_run_js_body();
        body["params"]["name"] = json!(name);
        body["params"]["arguments"] = arguments;
        for token in [None, Some("unverifiable-token")] {
            let response =
                management_request(&client, &server.mcp_url(), token, name, body.clone())
                    .send()
                    .await
                    .unwrap();
            assert_eq!(response.status().as_u16(), 401, "{name}");
            assert!(!response.text().await.unwrap().contains("function handler"));
        }
    }
    // Denied create did not mutate the shared registry.
    let token = valid_token();
    let url = format!(
        "{}/api/http-functions/v1/definitions/protected",
        server.base_url
    );
    assert_eq!(
        client
            .get(&url)
            .bearer_auth(&token)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16(),
        404
    );
    let mut body = sessionless_run_js_body();
    body["params"]["name"] = json!("http_function_create");
    body["params"]["arguments"] = json!({"name":"protected","definition":definition});
    let response = management_request(
        &client,
        &server.mcp_url(),
        Some(&token),
        "http_function_create",
        body,
    )
    .send()
    .await
    .unwrap();
    assert!(response.status().is_success());
    let text = response.text().await.unwrap();
    assert!(!text.contains("\"isError\":true"), "{text}");
    let metadata = client.get(&url).bearer_auth(&token).send().await.unwrap();
    assert_eq!(metadata.status().as_u16(), 200);
    assert!(
        metadata
            .json::<Value>()
            .await
            .unwrap()
            .get("source")
            .is_none()
    );
    server.stop().await;
    jwks_task.abort();
}

#[tokio::test]
async fn single_owner_is_permanent_across_restarts() {
    let (jwks_url, jwks_task) = start_jwks_server().await;
    let client = Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    for sqlite in [false, true] {
        // The sled execution registry includes the port in its path. Reuse the entire
        // configuration so only the authenticated identity changes across launches.
        let mut storage = TestStorage::new().unwrap();
        if sqlite {
            storage.sqlite = Some(storage.directory.path().join("metadata.sqlite"));
            let s3 = Arc::new(s3::S3::start().await);
            use std::sync::atomic::Ordering::SeqCst;
            storage.object_store = Some(s3.clone());
            s3.objects.fail_put.store(true, SeqCst);
            for hide_missing in [false, true] {
                s3.objects.hide_missing_owner.store(hide_missing, SeqCst);
                let failed = HttpServer::start_at(
                    &jwks_url, false, EXPECTED_ISSUER, "second-account", &storage,
                )
                .await
                .err()
                .expect("a denied bucket must fail before claiming the new SQLite database");
                assert!(failed.to_string().contains("S3 deployment binding"), "{failed}");
            }
            s3.objects.fail_put.store(false, SeqCst);
            let mut unprotected = HttpServer::start_at("", false, "", "", &storage)
                .await
                .unwrap();
            unprotected.stop().await;
            // The neutral marker is visible, but promoting it can still be denied.
            s3.objects.fail_put.store(true, SeqCst);
            let failed = HttpServer::start_at(
                &jwks_url, false, EXPECTED_ISSUER, "second-account", &storage,
            )
            .await
            .err()
            .expect("a denied owner claim must leave new metadata unbound");
            assert!(failed.to_string().contains("S3 deployment binding"), "{failed}");
            s3.objects.fail_put.store(false, SeqCst);
        }
        if !sqlite {
            let mut legacy = HttpServer::start_at("", false, "", "", &storage)
                .await
                .unwrap();
            let legacy_artifact = format!("{}/api/artifacts/legacy", legacy.base_url);
            assert_eq!(
                client
                    .put(legacy_artifact)
                    .body("unowned before upgrade")
                    .send()
                    .await
                    .unwrap()
                    .status()
                    .as_u16(),
                200
            );
            legacy.stop().await;
        }
        let mut owner = HttpServer::start_at(
            &jwks_url,
            false,
            EXPECTED_ISSUER,
            EXPECTED_SUBJECT,
            &storage,
        )
        .await
        .unwrap();
        let artifact = format!("{}/api/artifacts/report", owner.base_url);
        let functions = format!(
            "{}/api/http-functions/v1/definitions/report",
            owner.base_url
        );
        let owner_token = valid_token();
        if !sqlite {
            let legacy_artifact = format!("{}/api/artifacts/legacy", owner.base_url);
            assert_eq!(
                client
                    .get(legacy_artifact)
                    .bearer_auth(&owner_token)
                    .send()
                    .await
                    .unwrap()
                    .status()
                    .as_u16(),
                404
            );
        }
        let put = client
            .put(&artifact)
            .bearer_auth(&owner_token)
            .body("first account's report")
            .send()
            .await
            .unwrap();
        assert_eq!(put.status().as_u16(), 200);
        let def = json!({"version":1,"methods":["GET"],"export":"handler",
            "source":"function handler(){return {status:200,body:'report'}}"});
        assert!(
            client
                .put(&functions)
                .header("if-none-match", "*")
                .bearer_auth(&owner_token)
                .json(&def)
                .send()
                .await
                .unwrap()
                .status()
                .is_success()
        );
        let accepted = client
            .post(format!("{}/api/exec", owner.base_url))
            .bearer_auth(&owner_token)
            .json(&json!({"code":"1 + 1"}))
            .send()
            .await
            .unwrap();
        assert_eq!(accepted.status().as_u16(), 202);
        let accepted = accepted.json::<Value>().await.unwrap();
        let execution_id = accepted["execution_id"].as_str().unwrap();
        let execution = format!("{}/api/executions/{execution_id}", owner.base_url);
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let entry = client
                    .get(&execution)
                    .bearer_auth(&owner_token)
                    .send()
                    .await
                    .unwrap()
                    .json::<Value>()
                    .await
                    .unwrap();
                if entry["status"] == "completed" {
                    break;
                }
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        owner.stop().await;

        for (jwks, issuer, subject) in [
            (jwks_url.as_str(), EXPECTED_ISSUER, "second-account"),
            (
                jwks_url.as_str(),
                "https://independent.example/",
                EXPECTED_SUBJECT,
            ),
            ("", "", ""),
        ] {
            let err = HttpServer::start_at(jwks, false, issuer, subject, &storage)
                .await
                .err()
                .expect("mismatched or disabled auth must refuse startup");
            assert!(err.to_string().contains("storage owner mismatch"), "{err}");
            assert!(client.get(&artifact).send().await.is_err());
        }

        if sqlite {
            for shared_database in [true, false] {
                let mut fresh = TestStorage::new().unwrap();
                if shared_database {
                    fresh.sqlite = storage.sqlite.clone();
                } else {
                    fresh.object_store = storage.object_store.clone();
                }
                let error = HttpServer::start_at(
                    &jwks_url,
                    false,
                    EXPECTED_ISSUER,
                    "second-account",
                    &fresh,
                )
                .await
                .err()
                .expect(
                    "reconfiguring a shared backend must fail even with fresh local directories",
                );
                let backend = if shared_database {
                    "SQLite deployment binding"
                } else {
                    "S3 deployment binding"
                };
                assert!(error.to_string().contains(backend), "{error}");
                assert!(
                    error.to_string().contains("storage owner mismatch"),
                    "{error}"
                );
            }
        }

        let mut restored = HttpServer::start_at(
            &jwks_url,
            false,
            EXPECTED_ISSUER,
            EXPECTED_SUBJECT,
            &storage,
        )
        .await
        .unwrap();
        let renewed_token = valid_token();
        assert_ne!(renewed_token, owner_token);
        assert_eq!(
            client
                .get(&artifact)
                .bearer_auth(&renewed_token)
                .send()
                .await
                .unwrap()
                .text()
                .await
                .unwrap(),
            "first account's report"
        );
        assert_eq!(
            client
                .get(&functions)
                .bearer_auth(&renewed_token)
                .send()
                .await
                .unwrap()
                .status()
                .as_u16(),
            200
        );
        // SQLite persists execution records. The local sled adapter keeps the status index in memory.
        if sqlite {
            assert_eq!(
                client
                    .get(&execution)
                    .bearer_auth(&renewed_token)
                    .send()
                    .await
                    .unwrap()
                    .status()
                    .as_u16(),
                200
            );
        }
        restored.stop().await;
        if let Some(objects) = &storage.object_store {
            let objects = objects.objects.values.lock().unwrap();
            assert!(objects.contains_key("/runtime-test/.mcp-js-owner-v1"));
            let data_keys: Vec<_> = objects
                .keys()
                .filter(|k| k.as_str() != "/runtime-test/.mcp-js-owner-v1")
                .collect();
            assert!(!data_keys.is_empty());
            assert!(
                data_keys
                    .iter()
                    .all(|k| k.starts_with("/runtime-test/owners/v1/"))
            );
        }
    }
    jwks_task.abort();
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test]
async fn sandboxed_owner_reopens_its_bound_storage_when_the_kernel_supports_confinement() {
    let (jwks_url, jwks_task) = start_jwks_server().await;
    let mut storage = TestStorage::new().unwrap();
    storage.sandbox = true;
    let first = HttpServer::start_at(
        &jwks_url,
        false,
        EXPECTED_ISSUER,
        EXPECTED_SUBJECT,
        &storage,
    )
    .await;
    if !nono::Sandbox::support_info().is_supported {
        let error = first
            .err()
            .expect("unsupported confinement must reject startup");
        assert!(error.to_string().contains("cannot enforce"), "{error}");
    } else {
        let mut first = first.unwrap();
        first.stop().await;
        let mut reopened = HttpServer::start_at(
            &jwks_url,
            false,
            EXPECTED_ISSUER,
            EXPECTED_SUBJECT,
            &storage,
        )
        .await
        .unwrap();
        reopened.stop().await;
        let err = HttpServer::start_at(
            &jwks_url,
            false,
            EXPECTED_ISSUER,
            "second-account",
            &storage,
        )
        .await
        .err()
        .expect("confined startup must reject a different owner");
        assert!(err.to_string().contains("storage owner mismatch"), "{err}");
    }
    jwks_task.abort();
}
