use crate::scheduled_protocol::Dispatch;
use crate::service_io::ServiceIo;
use chrono::{DateTime, Utc};
use mcp_js_scheduler_core::{Outcome, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

/// Deferred response-body read. The executor polls this only after the
/// `scheduler_read` policy gate passes, so a denied read never buffers
/// (or waits for) the worker's body.
pub type RemoteBody = Pin<Box<dyn Future<Output = Result<Vec<u8>>> + Send>>;

/// One HTTP exchange with the worker, as seen by [`RemoteExecutor`].
/// `Err` means the request or its response was lost in transport; the
/// executor treats that as ambiguous, never as confirmation. The body
/// is deferred: transports must not consume it before returning.
pub struct RemoteResponse {
    pub status: u16,
    pub body: RemoteBody,
}

impl RemoteResponse {
    /// Response whose body is already in hand (simulation transports that
    /// read headers and body as one simulated exchange may still defer
    /// the actual read; this is for bodies with no read left to gate).
    pub fn buffered(status: u16, body: Vec<u8>) -> Self {
        Self {
            status,
            body: Box::pin(async move { Ok(body) }),
        }
    }
}

/// Transport seam for worker HTTP. Production uses reqwest; deterministic
/// simulation tests inject a transport over simulated TCP so cancellation
/// classification runs under partitions and host crashes in-process (and
/// therefore under llvm-cov) instead of only over loopback sockets.
pub trait RemoteTransport: Send + Sync {
    fn request<'a>(
        &'a self,
        method: &'a str,
        url: String,
        token: String,
        body: Option<serde_json::Value>,
    ) -> Pin<Box<dyn Future<Output = Result<RemoteResponse>> + Send + 'a>>;
}

struct ReqwestTransport {
    client: reqwest::Client,
}

impl RemoteTransport for ReqwestTransport {
    fn request<'a>(
        &'a self,
        method: &'a str,
        url: String,
        token: String,
        body: Option<serde_json::Value>,
    ) -> Pin<Box<dyn Future<Output = Result<RemoteResponse>> + Send + 'a>> {
        Box::pin(async move {
            let request = match method {
                "POST" => self.client.post(&url),
                "GET" => self.client.get(&url),
                _ => return Err(format!("unsupported worker method {method}")),
            }
            .bearer_auth(token);
            let request = match &body {
                Some(body) => request.json(body),
                None => request,
            };
            let response = request.send().await.map_err(|e| e.to_string())?;
            let status = response.status().as_u16();
            // Defer the body read: the executor's scheduler_read gate
            // runs before this future is polled.
            Ok(RemoteResponse {
                status,
                body: Box::pin(async move {
                    response
                        .bytes()
                        .await
                        .map(|body| body.to_vec())
                        .map_err(|e| e.to_string())
                }),
            })
        })
    }
}

/// Operator-owned execution authority; only the credential reference is durable.
/// The worker still validates its usual bearer credential and execution policies.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RemoteConfig {
    pub url: String,
    pub namespace: String,
    pub worker_id: String,
    pub bearer_env: String,
    pub expires_at: DateTime<Utc>,
    pub session: String,
    pub timeout_seconds: u64,
    pub heap_mb: usize,
}
pub struct RemoteExecutor {
    io: ServiceIo,
    config: RemoteConfig,
    transport: Arc<dyn RemoteTransport>,
}
impl RemoteExecutor {
    /// Cancel by the durable invocation binding, including when the submit ACK
    /// was lost. Expiry prevents new admission, not cleanup of admitted work.
    pub async fn cancel(&self, dispatch: Dispatch) -> Outcome {
        if let Err(error) = self.io.check(
            "scheduler_secret",
            json!({"origin":self.config.url, "action":"cancel"}),
        ) {
            return Outcome::Unknown(error);
        }
        let Ok(token) = std::env::var(&self.config.bearer_env) else {
            return Outcome::Unknown("cancellation credential unavailable".into());
        };
        if let Err(error) = self.io.check(
            "scheduler_cancel",
            json!({"origin":self.config.url, "action":"cancel"}),
        ) {
            return Outcome::Unknown(error);
        }
        let response = self
            .transport
            .request(
                "POST",
                format!(
                    "{}/api/scheduled/v1/cancel",
                    self.config.url.trim_end_matches('/')
                ),
                token,
                Some(json!(dispatch)),
            )
            .await;
        let Ok(response) = response else {
            return Outcome::Unknown("cancellation unavailable".into());
        };
        if !(200..300).contains(&response.status) {
            return Outcome::Unknown("cancellation not confirmed".into());
        }
        if let Err(error) = self.io.check(
            "scheduler_read",
            json!({"origin":self.config.url, "action":"cancel"}),
        ) {
            return Outcome::Unknown(error);
        }
        let Ok(body) = response.body.await else {
            return Outcome::Unknown("cancellation unavailable".into());
        };
        let Ok(status) = serde_json::from_slice::<serde_json::Value>(&body) else {
            return Outcome::Unknown("invalid cancellation response".into());
        };
        if status.get("stopped").and_then(serde_json::Value::as_bool) != Some(true) {
            return Outcome::Unknown("cancellation pending".into());
        }
        match status["status"].as_str() {
            Some("cancelled") => Outcome::Cancelled,
            Some("completed") => Outcome::Succeeded,
            Some("failed" | "timed_out") => {
                Outcome::Failed("worker confirmed stopped execution".into())
            }
            _ => Outcome::Unknown("unconfirmed cancellation status".into()),
        }
    }
    pub fn new(config: RemoteConfig) -> Result<Self> {
        Self::new_with_io(config, ServiceIo::default())
    }
    pub fn new_with_io(config: RemoteConfig, io: ServiceIo) -> Result<Self> {
        let client = reqwest::Client::builder()
            .retry(reqwest::retry::never())
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| e.to_string())?;
        Self::new_with_transport(config, io, Arc::new(ReqwestTransport { client }))
    }
    /// Executor over a caller-supplied transport (simulation tests, embedded
    /// hosts). Config validation is identical; the transport owns how the
    /// configured origin is reached and must not retry submissions.
    pub fn new_with_transport(
        config: RemoteConfig,
        io: ServiceIo,
        transport: Arc<dyn RemoteTransport>,
    ) -> Result<Self> {
        let url = reqwest::Url::parse(&config.url).map_err(|e| e.to_string())?;
        if url.scheme() != "https"
            && !(url.scheme() == "http"
                && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")))
        {
            return Err("worker must use HTTPS or loopback HTTP".into());
        }
        if !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || url.path() != "/"
        {
            return Err("worker URL must be an origin without credentials".into());
        }
        if config.namespace.is_empty()
            || config.worker_id.is_empty()
            || config.bearer_env.is_empty()
            || config.session.is_empty()
            || config.timeout_seconds == 0
            || config.timeout_seconds > 300
            || config.heap_mb < 16
            || config.heap_mb > 4096
        {
            return Err("invalid execution authority or limits".into());
        }
        Ok(Self {
            config,
            transport,
            io,
        })
    }
    pub async fn execute_authorized(&self, dispatch: Dispatch) -> Outcome {
        if dispatch.validate().is_err()
            || dispatch.namespace != self.config.namespace
            || dispatch.worker_id != self.config.worker_id
        {
            return Outcome::Failed("invalid scheduled dispatch binding".into());
        }
        if Utc::now() >= self.config.expires_at {
            return Outcome::Failed("operator grant expired before submission".into());
        }
        if let Err(error) = self.io.check(
            "scheduler_secret",
            json!({"origin":self.config.url, "action":"submit"}),
        ) {
            return Outcome::Failed(error);
        }
        let token = match std::env::var(&self.config.bearer_env) {
            Ok(token) if !token.is_empty() => token,
            _ => {
                return Outcome::Failed(
                    "credential reference unavailable before submission".into(),
                );
            }
        };
        let origin = self.config.url.trim_end_matches('/');
        // Exactly one submission attempt. Transport errors, non-202 and malformed
        // responses are ambiguous, never a signal to retry an external execution.
        if let Err(error) = self.io.check(
            "scheduler_submit",
            json!({"origin":self.config.url, "action":"submit"}),
        ) {
            return Outcome::Failed(error);
        }
        let response = self
            .transport
            .request(
                "POST",
                format!("{origin}/api/scheduled/v1/exec"),
                token.clone(),
                Some(json!(dispatch)),
            )
            .await;
        let Ok(response) = response else {
            return Outcome::Unknown("submission response lost".into());
        };
        if let Err(error) = self.io.check(
            "scheduler_read",
            json!({"origin":self.config.url, "action":"receipt"}),
        ) {
            return Outcome::Unknown(error);
        }
        let status_code = response.status;
        let Ok(body) = response.body.await else {
            return Outcome::Unknown("submission response lost".into());
        };
        if status_code == 410 {
            if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&body)
                && value["not_launched"] == true
                && value["invocation"] == dispatch.key()
            {
                return Outcome::Failed("quorum fenced an attempt that was never admitted".into());
            }
            return Outcome::Unknown("unbound no-launch response".into());
        }
        if status_code != 202 {
            return Outcome::Unknown("worker did not acknowledge submission".into());
        }
        #[derive(Deserialize)]
        struct Accepted {
            execution_id: String,
        }
        let Ok(accepted) = serde_json::from_slice::<Accepted>(&body) else {
            return Outcome::Unknown("invalid submission acknowledgement".into());
        };
        if accepted.execution_id.is_empty()
            || !accepted
                .execution_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            return Outcome::Unknown("invalid execution identity".into());
        }
        let deadline =
            tokio::time::Instant::now() + Duration::from_secs(self.config.timeout_seconds + 30);
        loop {
            if tokio::time::Instant::now() >= deadline || Utc::now() >= self.config.expires_at {
                return Outcome::Unknown(
                    "observation deadline or grant expiry; execution may continue".into(),
                );
            }
            if let Err(error) = self.io.check(
                "scheduler_status",
                json!({"origin":self.config.url, "action":"poll"}),
            ) {
                return Outcome::Unknown(error);
            }
            let response = self
                .transport
                .request(
                    "GET",
                    format!(
                        "{origin}/api/scheduled/v1/executions/{}",
                        accepted.execution_id
                    ),
                    token.clone(),
                    None,
                )
                .await;
            let Ok(response) = response else {
                return Outcome::Unknown("execution status unavailable".into());
            };
            if !(200..300).contains(&response.status) {
                return Outcome::Unknown("execution status lost or access revoked".into());
            }
            #[derive(Deserialize)]
            struct Status {
                execution_id: String,
                status: String,
                #[serde(default)]
                stopped: bool,
            }
            if let Err(error) = self.io.check(
                "scheduler_read",
                json!({"origin":self.config.url, "action":"poll"}),
            ) {
                return Outcome::Unknown(error);
            }
            let Ok(body) = response.body.await else {
                return Outcome::Unknown("execution status unavailable".into());
            };
            let Ok(status) = serde_json::from_slice::<Status>(&body) else {
                return Outcome::Unknown("invalid execution status".into());
            };
            if status.execution_id != accepted.execution_id {
                return Outcome::Unknown("execution status identity mismatch".into());
            }
            match status.status.as_str() {
                "completed" => return Outcome::Succeeded,
                "failed" => return Outcome::Failed("worker confirmed execution failure".into()),
                "cancelled" if status.stopped => return Outcome::Cancelled,
                "running" | "cancelling" | "cancelled" => {
                    tokio::time::sleep(Duration::from_millis(250)).await
                }
                // Cancellation/timeouts do not establish that arbitrary external effects stopped.
                _ => return Outcome::Unknown("worker reported an uncertain termination".into()),
            }
        }
    }
}
