//! Dedicated scheduled-only worker router. No legacy execution or MCP fallback.
use crate::scheduled_protocol::{Admission, Dispatch, Payload, Permit};
use crate::service_io::ServiceIo;
use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{future::Future, pin::Pin, sync::Arc};

pub trait Runtime: Send + Sync + 'static {
    fn submit(
        &self,
        payload: Payload,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + '_>>;
    fn status(&self, id: String) -> Result<Value, String>;
    fn cancel(&self, _id: String) -> Result<(), String> {
        Err("runtime does not support cancellation".into())
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub namespace: String,
    pub worker_id: String,
    pub data_dir: String,
    pub bearer_env: String,
    pub admission_bearer_env: String,
    pub admission_urls: Vec<String>,
}
pub fn validate_origin(origin: &str) -> Result<(), String> {
    let url = reqwest::Url::parse(origin).map_err(|e| e.to_string())?;
    if (url.scheme() != "https"
        && !(url.scheme() == "http"
            && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))))
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err("require HTTPS origin or loopback HTTP without credentials".into());
    }
    Ok(())
}
pub fn secret(reference: &str) -> Result<String, String> {
    std::env::var(reference)
        .ok()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "credential reference unavailable".into())
}
pub struct Worker {
    io: ServiceIo,
    config: Config,
    db: sled::Db,
    incarnation: String,
    bearer: String,
    admission_bearer: String,
    client: reqwest::Client,
    execution_gate: tokio::sync::Mutex<()>,
    /// Fault-injection hook for scheduler-runner admission replay: when set,
    /// worker flushes fail. Never set in production.
    #[cfg(test)]
    fail_flush: std::sync::atomic::AtomicBool,
}

/// An owned, non-cloneable launch capability. No reconstruction from a receipt.
pub struct Launch {
    io: ServiceIo,
    payload: Payload,
}
impl Launch {
    pub async fn run(self, runtime: &dyn Runtime) -> Result<String, String> {
        self.io.check("scheduler_submit", json!({"heap_mb": self.payload.heap_mb, "timeout_seconds": self.payload.timeout_seconds}))?;
        runtime.submit(self.payload).await
    }
}
impl Worker {
    #[cfg(test)]
    pub fn new(config: Config) -> Result<Arc<Self>, String> {
        Self::new_for_owner(config, None)
    }

    #[cfg(test)]
    pub(crate) fn new_for_owner(config: Config, owner: Option<&str>) -> Result<Arc<Self>, String> {
        Self::new_with_io(config, owner, ServiceIo::for_tests())
    }

    pub fn new_with_io(
        config: Config,
        owner: Option<&str>,
        io: ServiceIo,
    ) -> Result<Arc<Self>, String> {
        if config.namespace.is_empty()
            || config.worker_id.is_empty()
            || config.admission_urls.is_empty()
        {
            return Err("worker identity, namespace and admission endpoints required".into());
        }
        for url in &config.admission_urls {
            validate_origin(url)?;
        }
        io.check("scheduler_secret", json!({"reference":config.bearer_env}))?;
        let bearer = secret(&config.bearer_env)?;
        io.check(
            "scheduler_secret",
            json!({"reference":config.admission_bearer_env}),
        )?;
        let admission_bearer = secret(&config.admission_bearer_env)?;
        let path = std::path::Path::new(&config.data_dir);
        io.check("scheduler_read", json!({"store":"data_directory"}))?;
        if path.exists()
            && std::fs::read_dir(path)
                .map_err(|e| e.to_string())?
                .next()
                .is_some()
            && !path.join("conf").is_file()
        {
            return Err("worker requires a fresh directory or bound sled store".into());
        }
        io.check("scheduler_open", json!({"worker":config.worker_id}))?;
        let db = sled::open(&config.data_dir).map_err(|e| e.to_string())?;
        // Keep the scheduler's replay ledger tied to its original identity.
        // Restarting with another owner must never forget an existing receipt.
        let binding = if let Some(owner) = owner {
            serde_json::to_vec(&(2, &config.namespace, &config.worker_id, owner))
        } else {
            serde_json::to_vec(&(1, &config.namespace, &config.worker_id))
        }
        .map_err(|error| error.to_string())?;
        io.check("scheduler_read", json!({"store":"binding"}))?;
        match db.get("binding").map_err(|e| e.to_string())? {
            Some(old) if old.as_ref() != binding => {
                return Err("worker store identity/version mismatch".into());
            }
            None => {
                io.check("scheduler_read", json!({"store":"trees"}))?;
                for name in db.tree_names() {
                    io.check("scheduler_read", json!({"store":"tree_empty"}))?;
                    if !db.open_tree(name).map_err(|e| e.to_string())?.is_empty() {
                        return Err("worker requires a fresh or bound store".into());
                    }
                }
                io.check("scheduler_write", json!({"store":"binding"}))?;
                db.insert("binding", binding).map_err(|e| e.to_string())?;
                io.check("scheduler_flush", json!({"store":"binding"}))?;
                db.flush().map_err(|e| e.to_string())?;
            }
            _ => (),
        }
        io.check("scheduler_entropy", json!({"purpose":"incarnation"}))?;
        Ok(Arc::new(Self {
            io,
            execution_gate: tokio::sync::Mutex::new(()),
            #[cfg(test)]
            fail_flush: std::sync::atomic::AtomicBool::new(false),
            config,
            db,
            incarnation: format!("{:032x}", rand::random::<u128>()),
            bearer,
            admission_bearer,
            client: reqwest::Client::builder()
                .retry(reqwest::retry::never())
                .redirect(reqwest::redirect::Policy::none())
                .timeout(std::time::Duration::from_secs(10))
                .build()
                .map_err(|e| e.to_string())?,
        }))
    }
    fn flush(&self) -> Result<(), String> {
        #[cfg(test)]
        if self.fail_flush.load(std::sync::atomic::Ordering::SeqCst) {
            return Err("injected worker flush failure".to_string());
        }
        self.io
            .check("scheduler_flush", json!({"store":"replay_ledger"}))?;
        self.db.flush().map(|_| ()).map_err(|e| e.to_string())
    }

    #[cfg(test)]
    pub(crate) fn inject_flush_failure(&self) {
        self.fail_flush
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    /// Reserve before the network operation. Any uncertain/cancelled attempt remains
    /// consumed locally across restart, even if it never obtained quorum admission.
    pub fn reserve(&self, dispatch: Dispatch) -> Result<Admission, String> {
        dispatch.validate()?;
        if dispatch.namespace != self.config.namespace
            || dispatch.worker_id != self.config.worker_id
            || Utc::now() >= dispatch.payload.expires_at
        {
            return Err("wrong worker/namespace or expired authority".into());
        }
        self.io.check("scheduler_reserve", json!({"worker":dispatch.worker_id, "schedule_id":dispatch.schedule_id, "attempt":dispatch.attempt}))?;
        let admission = Admission {
            dispatch,
            worker_incarnation: self.incarnation.clone(),
        };
        let key = format!("invocation/{}", admission.dispatch.key());
        let bytes = serde_json::to_vec(&admission).unwrap();
        self.io
            .check("scheduler_write", json!({"store":"reservation"}))?;
        self.db
            .compare_and_swap(key, None as Option<&[u8]>, Some(bytes))
            .map_err(|e| e.to_string())?
            .map_err(|_| "invocation already reserved; no replay".to_string())?;
        self.io
            .check("scheduler_write", json!({"store":"dispatch"}))?;
        self.db
            .insert(
                format!("dispatch/{}", admission.dispatch.key()),
                serde_json::to_vec(&admission.dispatch).unwrap(),
            )
            .map_err(|e| e.to_string())?;
        self.flush()?;
        Ok(admission)
    }
    pub async fn admit(&self, admission: &Admission) -> Result<Permit, String> {
        self.admit_decision(admission)
            .await?
            .ok_or_else(|| "quorum confirmed not launched".into())
    }
    pub async fn admit_decision(&self, admission: &Admission) -> Result<Option<Permit>, String> {
        for origin in &self.config.admission_urls {
            self.io.check(
                "scheduler_admit",
                json!({"origin":origin, "worker":self.config.worker_id}),
            )?;
            let response = match self
                .client
                .post(format!(
                    "{}/scheduler/v1/admit",
                    origin.trim_end_matches('/')
                ))
                .bearer_auth(&self.admission_bearer)
                .json(admission)
                .send()
                .await
            {
                Ok(response) => response,
                // No request reached this endpoint. Other errors may hide a
                // committed permit, so never fail over after an ambiguous send.
                Err(error) if error.is_connect() => continue,
                Err(_) => return Err("ambiguous admission response".into()),
            };
            if response.status() == reqwest::StatusCode::CONFLICT {
                continue;
            }
            if response.status() == reqwest::StatusCode::GONE {
                self.io.check(
                    "scheduler_read",
                    json!({"store":"rejection", "origin":origin}),
                )?;
                let value: Value = response.json().await.map_err(|_| "invalid rejection ACK")?;
                if value["not_launched"] == true && value["invocation"] == admission.dispatch.key()
                {
                    return Ok(None);
                }
                return Err("unbound rejection ACK".into());
            }
            if response.status() != reqwest::StatusCode::CREATED {
                return Err("admission unavailable or uncertain".into());
            }
            self.io
                .check("scheduler_read", json!({"store":"permit", "origin":origin}))?;
            let permit: Permit = response.json().await.map_err(|_| "invalid admission ACK")?;
            if permit != admission.permit() {
                return Err("admission ACK binding mismatch".into());
            }
            return Ok(Some(permit));
        }
        Err("no current owner admitted invocation".into())
    }
    pub fn consume(&self, admission: Admission, permit: Permit) -> Result<Launch, String> {
        self.io.check("scheduler_read", json!({"store":"cancel"}))?;
        if self
            .db
            .contains_key(format!("cancel/{}", admission.dispatch.key()))
            .map_err(|e| e.to_string())?
        {
            return Err("invocation cancelled before launch".into());
        }
        if permit != admission.permit() || admission.worker_incarnation != self.incarnation {
            return Err("wrong launch binding/incarnation".into());
        }
        let key = format!("invocation/{}", admission.dispatch.key());
        let reservation = serde_json::to_vec(&admission).unwrap();
        self.io
            .check("scheduler_write", json!({"store":"consumed"}))?;
        self.db
            .compare_and_swap(key, Some(reservation), Some(b"consumed".as_slice()))
            .map_err(|e| e.to_string())?
            .map_err(|_| "launch permission already consumed".to_string())?;
        self.flush()?;
        Ok(Launch {
            io: self.io.clone(),
            payload: admission.dispatch.payload,
        })
    }
    pub fn router(self: Arc<Self>, runtime: Arc<dyn Runtime>) -> Router {
        Router::new()
            .route("/api/scheduled/v1/exec", post(execute))
            .route("/api/scheduled/v1/executions/{id}", get(status))
            .route("/api/scheduled/v1/cancel", post(cancel))
            .layer(axum::extract::DefaultBodyLimit::max(
                crate::scheduled_protocol::MAX_SCHEDULED_BODY_BYTES,
            ))
            .with_state((self, runtime))
    }
    fn authorized(&self, headers: &HeaderMap) -> bool {
        crate::cluster::bearer_matches(
            headers.get("authorization").and_then(|h| h.to_str().ok()),
            &self.bearer,
        )
    }
}
type Shared = (Arc<Worker>, Arc<dyn Runtime>);
async fn execute(
    State((worker, runtime)): State<Shared>,
    headers: HeaderMap,
    Json(dispatch): Json<Dispatch>,
) -> (StatusCode, Json<Value>) {
    if !worker.authorized(&headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"unauthorized"})),
        );
    }
    let invocation = dispatch.key();
    let result = async {
        let admission = worker.reserve(dispatch)?;
        let Some(permit) = worker.admit_decision(&admission).await? else {
            return Ok(None);
        };
        // Serializes cancellation with the entire consume -> submit -> receipt
        // boundary. A cancelled reservation can never expose a late launch.
        let _gate = worker.execution_gate.lock().await;
        let key = admission.dispatch.key();
        let launch = worker.consume(admission, permit)?;
        let execution_id = launch.run(runtime.as_ref()).await?;
        worker
            .io
            .check("scheduler_write", json!({"store":"execution"}))?;
        worker
            .db
            .insert(
                format!("execution/{key}"),
                serde_json::to_vec(&(&worker.incarnation, &execution_id)).unwrap(),
            )
            .map_err(|e| e.to_string())?;
        worker.flush()?;
        Ok::<_, String>(Some(execution_id))
    }
    .await;
    match result {
        Ok(None) => (
            StatusCode::GONE,
            Json(json!({"not_launched":true,"invocation":invocation})),
        ),
        Ok(Some(execution_id)) => (
            StatusCode::ACCEPTED,
            Json(json!({"execution_id":execution_id})),
        ),
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":error})),
        ),
    }
}

async fn cancel(
    State((worker, runtime)): State<Shared>,
    headers: HeaderMap,
    Json(dispatch): Json<Dispatch>,
) -> (StatusCode, Json<Value>) {
    if !worker.authorized(&headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"unauthorized"})),
        );
    }
    let result = async {
        dispatch.validate()?;
        if dispatch.namespace != worker.config.namespace
            || dispatch.worker_id != worker.config.worker_id
        {
            return Err("cancellation worker binding mismatch".to_string());
        }
        let _gate = worker.execution_gate.lock().await;
        let key = dispatch.key();
        worker
            .io
            .check("scheduler_read", json!({"store":"dispatch"}))?;
        if let Some(bound) = worker
            .db
            .get(format!("dispatch/{key}"))
            .map_err(|e| e.to_string())?
            && bound.as_ref() != serde_json::to_vec(&dispatch).unwrap()
        {
            return Err("cancellation dispatch binding mismatch".into());
        }
        // Durable intent is retained even if a runtime/status call fails.
        worker
            .io
            .check("scheduler_write", json!({"store":"cancel"}))?;
        worker
            .db
            .insert(format!("cancel/{key}"), b"cancelled")
            .map_err(|e| e.to_string())?;
        worker.flush()?;
        worker
            .io
            .check("scheduler_read", json!({"store":"execution"}))?;
        if let Some(receipt) = worker
            .db
            .get(format!("execution/{key}"))
            .map_err(|e| e.to_string())?
        {
            let (incarnation, id): (String, String) =
                serde_json::from_slice(&receipt).map_err(|e| e.to_string())?;
            if incarnation != worker.incarnation {
                return Err("previous worker execution outcome remains unknown".into());
            }
            // Completion may have won. The runtime status below is authoritative;
            // a cancellation request/acknowledgement alone never releases capacity.
            worker.io.check(
                "scheduler_cancel",
                json!({"worker":worker.config.worker_id}),
            )?;
            let _ = runtime.cancel(id.clone());
            worker.io.check(
                "scheduler_status",
                json!({"worker":worker.config.worker_id}),
            )?;
            let status = runtime.status(id)?;
            if status.get("stopped").and_then(Value::as_bool) != Some(true) {
                return Ok(json!({"status":"cancelling"}));
            }
            return Ok(status);
        }
        worker
            .io
            .check("scheduler_read", json!({"store":"invocation"}))?;
        let record = worker
            .db
            .get(format!("invocation/{key}"))
            .map_err(|e| e.to_string())?;
        if record.is_some_and(|r| r.as_ref() == b"consumed") {
            return Err(
                "launch consumed without durable execution receipt; outcome unknown".into(),
            );
        }
        Ok(json!({"status":"cancelled", "stopped":true}))
    }
    .await;
    match result {
        Ok(status) => (StatusCode::OK, Json(status)),
        Err(error) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":error})),
        ),
    }
}
async fn status(
    State((worker, runtime)): State<Shared>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> (StatusCode, Json<Value>) {
    if !worker.authorized(&headers) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"unauthorized"})),
        );
    }
    if let Err(error) = worker.io.check(
        "scheduler_status",
        json!({"worker":worker.config.worker_id}),
    ) {
        return (StatusCode::FORBIDDEN, Json(json!({"error":error})));
    }
    match runtime.status(id) {
        Ok(value) => (StatusCode::OK, Json(value)),
        Err(error) => (StatusCode::NOT_FOUND, Json(json!({"error":error}))),
    }
}

/// Load only an operator-supplied config. No implicit fallback if it is invalid.
pub fn configured() -> bool {
    std::env::var_os("MCP_SCHEDULED_WORKER_CONFIG").is_some()
}
pub fn from_environment(io: ServiceIo) -> Result<Arc<Worker>, String> {
    from_environment_for_owner(None, io)
}

pub(crate) fn from_environment_for_owner(
    owner: Option<&str>,
    io: ServiceIo,
) -> Result<Arc<Worker>, String> {
    io.check(
        "runtime.environment",
        json!({"reference":"MCP_SCHEDULED_WORKER_CONFIG"}),
    )?;
    let path = std::env::var_os("MCP_SCHEDULED_WORKER_CONFIG").ok_or("worker config missing")?;
    io.check("scheduler_read", json!({"store":"config"}))?;
    let config = serde_json::from_slice(&std::fs::read(path).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    Worker::new_with_io(config, owner, io)
}

#[cfg(test)]
#[test]
fn unapproved_worker_never_reads_credentials_or_creates_ledger() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("worker");
    let config = Config {
        namespace: "test".into(),
        worker_id: "local".into(),
        data_dir: path.display().to_string(),
        bearer_env: "TEST_WORKER".into(),
        admission_bearer_env: "TEST_ADMISSION".into(),
        admission_urls: vec!["http://127.0.0.1:1".into()],
    };
    let result = Worker::new_with_io(config, None, ServiceIo::default());
    assert!(matches!(result, Err(error) if error.contains("scheduler_secret")));
    assert!(!path.exists());
}
