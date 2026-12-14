use chrono::Utc;
use mcp_js_scheduler_core::{Definition, Limits, PulseSource};
use mcp_js_scheduler_runner::service_io::{OPERATIONS, ServiceIo};
use mcp_js_scheduler_runner::{
    RemoteConfig, RemoteExecutor, Replicated,
    cluster::{ClusterConfig, ClusterNode, Role},
    management::{self, Command},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::io::BufRead;
use std::sync::Arc;
use tokio::task::JoinSet;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    #[serde(default)]
    service_operations: std::collections::BTreeSet<String>,
    node_id: String,
    advertise_addr: String,
    cluster_port: u16,
    peers: Vec<String>,
    data_dir: String,
    admission_addr: String,
    admission_bearer_env: String,
    cluster_bearer_env: String,
    cluster_signing_key_env: String,
    cluster_public_key_envs: std::collections::HashMap<String, String>,
    #[serde(default)]
    limits: Limits,
    #[serde(default)]
    schedules: Vec<Definition>,
    remote: RemoteConfig,
    #[serde(default)]
    management: Option<management::Config>,
}
#[derive(Serialize)]
struct Contract<'a> {
    limits: &'a Limits,
    schedules: &'a [Definition],
    remote: &'a RemoteConfig,
}
#[tokio::main]
async fn main() -> Result<(), String> {
    let path = std::env::args()
        .nth(1)
        .ok_or("usage: mcp-js-scheduler-runner CONFIG.json")?;
    let config: Config = serde_json::from_slice(&std::fs::read(path).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    let allowed = config.service_operations;
    if allowed.iter().any(|op| !OPERATIONS.contains(&op.as_str())) {
        return Err("unknown scheduler service operation".into());
    }
    let io = ServiceIo::native(move |input| {
        let approved = input["operation"]
            .as_str()
            .is_some_and(|op| allowed.contains(op));
        Ok(Some(json!({"allow":approved})))
    })?;
    macro_rules! report {
        ($($arg:tt)*) => {
            if io.check("diagnostics.log", json!({"sink":"stderr"})).is_ok() {
                eprintln!($($arg)*);
            }
        };
    }
    let credential = |name: &str| {
        io.check("scheduler_secret", json!({"reference":name}))?;
        mcp_js_scheduler_runner::scheduled_worker::secret(name)
    };
    let admission_token = credential(&config.admission_bearer_env)?;
    let (admission_tx, mut admission_rx) = tokio::sync::mpsc::channel::<AdmissionCall>(64);
    io.check("scheduler_bind", json!({"router":"admission"}))?;
    let admission_listener = tokio::net::TcpListener::bind(&config.admission_addr)
        .await
        .map_err(|e| e.to_string())?;
    let admission_router = axum::Router::new()
        .route(
            "/scheduler/v1/admit",
            axum::routing::post(admission_handler),
        )
        .layer(axum::extract::DefaultBodyLimit::max(
            mcp_js_scheduler_runner::scheduled_protocol::MAX_SCHEDULED_BODY_BYTES,
        ))
        .with_state((admission_token, admission_tx));
    let admission_router = guarded_router(admission_router, io.clone(), "admission");
    let admission_server =
        tokio::spawn(async move { axum::serve(admission_listener, admission_router).await });
    let (management_tx, mut management_rx) = tokio::sync::mpsc::channel::<management::Call>(64);
    let management_server = if let Some(settings) = &config.management {
        let worker_token = credential(&config.remote.bearer_env)?;
        let admission_token = credential(&config.admission_bearer_env)?;
        let cluster_token = credential(&config.cluster_bearer_env)?;
        io.check("scheduler_secret", json!({"reference":settings.bearer_env}))?;
        if let Some(reference) = &settings.recovery_bearer_env {
            io.check("scheduler_secret", json!({"reference":reference}))?;
        }
        io.check("scheduler_bind", json!({"router":"management"}))?;
        let router = management::Transport::new(
            settings,
            &admission_token,
            &worker_token,
            &cluster_token,
            management_tx,
        )?
        .router();
        let router = guarded_router(router, io.clone(), "management");
        let listener = tokio::net::TcpListener::bind(settings.addr)
            .await
            .map_err(|e| e.to_string())?;
        Some(tokio::spawn(
            async move { axum::serve(listener, router).await },
        ))
    } else {
        None
    };
    let executor = Arc::new(RemoteExecutor::new_with_io(
        config.remote.clone(),
        io.clone(),
    )?);
    // All replicas must use the same grant reference/expiry, limits and initial definitions.
    let contract = serde_json::to_string(&Contract {
        limits: &config.limits,
        schedules: &config.schedules,
        remote: &config.remote,
    })
    .map_err(|e| e.to_string())?;
    let (peers, peer_addrs) = ClusterConfig::parse_peers(&config.peers);
    let signing_key = credential(&config.cluster_signing_key_env)?;
    let public_keys = config
        .cluster_public_key_envs
        .iter()
        .map(|(node_id, reference)| credential(reference).map(|key| (node_id.clone(), key)))
        .collect::<Result<_, _>>()?;
    let cluster_identity = mcp_js_scheduler_runner::cluster::FixedPeerIdentity::from_base64(
        &signing_key,
        public_keys,
    )?;
    let path = std::path::Path::new(&config.data_dir);
    io.check("cluster_read", json!({"store":"data_directory"}))?;
    let existing = path.exists()
        && std::fs::read_dir(path)
            .map_err(|e| e.to_string())?
            .next()
            .is_some();
    if existing && !path.join("conf").is_file() {
        return Err("existing data directory is not a supported sealed Raft store; explicit migration required".into());
    }
    io.check("cluster_open", json!({"node":config.node_id}))?;
    let db = sled::open(path).map_err(|e| e.to_string())?;
    if existing {
        io.check("cluster_read", json!({"store":"raft_fixed_voters"}))?;
    }
    if existing
        && db
            .get("raft_fixed_voters")
            .map_err(|e| e.to_string())?
            .is_none()
    {
        return Err(
            "existing store is not sealed for fixed voters; explicit migration required".into(),
        );
    }
    let node = ClusterNode::new_fixed_authenticated_with_io(
        ClusterConfig {
            node_id: config.node_id,
            peers,
            peer_addrs,
            advertise_addr: Some(config.advertise_addr),
            cluster_port: config.cluster_port,
            ..Default::default()
        },
        db,
        credential(&config.cluster_bearer_env)?,
        cluster_identity,
        io.clone(),
    )?;
    node.start().await;
    let mut source = PulseSource::start().await?;
    let mut owner: Option<Replicated> = None;
    let mut running: JoinSet<(
        u64,
        mcp_js_scheduler_core::Invocation,
        mcp_js_scheduler_core::Outcome,
    )> = JoinSet::new();
    let mut cancelling: JoinSet<(
        mcp_js_scheduler_runner::scheduled_protocol::Dispatch,
        mcp_js_scheduler_core::Outcome,
    )> = JoinSet::new();
    let mut cancellation_pending = std::collections::HashSet::new();
    // Tokio's stdin reader occupies a blocking-pool thread until EOF, which
    // prevents runtime shutdown while an operator pipe stays open. A detached
    // OS reader can wait for input without holding the Tokio runtime alive.
    let (input_tx, mut input) = tokio::sync::mpsc::channel(64);
    let input_io = io.clone();
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut lines = stdin.lock().lines();
        while input_io
            .check("scheduler_read", json!({"store":"stdin"}))
            .is_ok()
        {
            let Some(line) = lines.next() else {
                break;
            };
            if input_tx.blocking_send(line).is_err() {
                break;
            }
        }
    });
    let mut input_open = true;
    let mut stopping = false;
    io.check("runtime.signal", json!({"signal":"interrupt"}))?;
    let shutdown_signal = tokio::signal::ctrl_c();
    tokio::pin!(shutdown_signal);
    loop {
        if stopping && running.is_empty() && cancelling.is_empty() {
            break;
        }
        tokio::select! {
            Some(result) = cancelling.join_next(), if !cancelling.is_empty() => {
                if let Ok((dispatch, outcome)) = result {
                    cancellation_pending.remove(&dispatch.occurrence_id);
                    if let Some(active) = owner.as_mut()
                        && let Err(error) = active.finish_cancellation(&dispatch, outcome, Utc::now()).await {
                        report!("cancellation result uncertain: {error}"); owner = None;
                    }
                }
            }
            Some((request,reply))=admission_rx.recv() => {
                let result=match owner.as_mut() {
                    Some(active)=>active.admit_classified(request,Utc::now()).await.map_err(|e|(axum::http::StatusCode::SERVICE_UNAVAILABLE,e)),
                    None=>Err((axum::http::StatusCode::CONFLICT,"no acquired owner".into())),
                };
                let _=reply.send(result);
            }
            Some((command, reply)) = management_rx.recv(), if !stopping => {
                // Complete the committed transition even if the remote caller disconnects.
                let result = management::execute(command, &node, &mut owner).await;
                let _ = reply.send(result);
            }
            _ = &mut shutdown_signal, if !stopping => { stopping = true; report!("draining accepted dispatches and cancellations"); }
            completed = running.join_next(), if !running.is_empty() => {
                if let Some(Ok((term, invocation, outcome))) = completed
                    && let Some(active) = owner.as_mut().filter(|active| active.term() == term)
                    && active.view().occurrences().iter().any(|o| o.id == invocation.occurrence_id
                        && matches!(o.status, mcp_js_scheduler_core::Status::Running { attempt }
                            | mcp_js_scheduler_core::Status::Cancelling { attempt } if attempt == invocation.attempt))
                    && let Err(error) = active.finish(&invocation, outcome, Utc::now()).await {
                    report!("completion uncertain: {error}"); owner = None;
                }
            }
            line = input.recv(), if input_open && !stopping => {
                match line.transpose().map_err(|e| e.to_string())? {
                    None => input_open = false,
                    Some(line) => {
                        let response = match serde_json::from_str::<Command>(&line) {
                            Err(error) => Err(error.to_string()),
                            Ok(command) => management::execute(command, &node, &mut owner).await,
                        };
                        io.check("scheduler_write", json!({"store":"stdout"}))?;
                        println!("{}", match response { Ok(value) => value, Err(error) => serde_json::json!({"error":error}) });
                    }
                }
            }
            pulse = source.recv(), if !stopping => {
                pulse?;
                let status = node.status().await;
                if status.role != Role::Leader { owner = None; continue; }
                if owner.as_ref().is_none_or(|active| active.term() != status.term) {
                    match Replicated::acquire(node.clone(), config.limits.clone(), &config.schedules, contract.clone(), Utc::now()).await {
                        Ok(active) => owner = Some(active),
                        Err(error) => { report!("acquisition unavailable: {error}"); continue; }
                    }
                }
                let active = owner.as_mut().unwrap();
                // Cleanup remains available after grant expiry. Every owner
                // retries durable cancellation intent; ambiguous results retain capacity.
                for dispatch in active.cancellations() {
                    if cancellation_pending.insert(dispatch.occurrence_id) {
                        let executor = executor.clone();
                        cancelling.spawn(async move {
                            let outcome = executor.cancel(dispatch.clone()).await;
                            (dispatch, outcome)
                        });
                    }
                }
                if Utc::now() >= config.remote.expires_at { continue; }
                if let Err(error) = active.observe(Utc::now()).await { report!("observation uncertain: {error}"); owner = None; continue; }
                loop {
                    match active.claim_for_worker(Utc::now(), &config.remote).await {
                        Ok(Some((invocation,dispatch))) => {
                            let executor = executor.clone(); let term = active.term();
                            running.spawn(async move { let outcome = executor.execute_authorized(dispatch).await; (term, invocation, outcome) });
                        }
                        Ok(None) => break,
                        Err(error) => { report!("claim unavailable: {error}"); owner = None; break; }
                    }
                }
            }
        }
    }
    source.shutdown().await?;
    admission_server.abort();
    if let Some(server) = management_server {
        server.abort();
    }
    node.shutdown();
    Ok(())
}

type AdmissionCall = (
    mcp_js_scheduler_runner::scheduled_protocol::Admission,
    tokio::sync::oneshot::Sender<
        Result<mcp_js_scheduler_runner::AdmissionDecision, (axum::http::StatusCode, String)>,
    >,
);
async fn admission_handler(
    axum::extract::State((token, tx)): axum::extract::State<(
        String,
        tokio::sync::mpsc::Sender<AdmissionCall>,
    )>,
    headers: axum::http::HeaderMap,
    axum::Json(request): axum::Json<mcp_js_scheduler_runner::scheduled_protocol::Admission>,
) -> (axum::http::StatusCode, axum::Json<serde_json::Value>) {
    use axum::http::StatusCode;
    if !mcp_js_scheduler_runner::cluster::bearer_matches(
        headers.get("authorization").and_then(|h| h.to_str().ok()),
        &token,
    ) {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(serde_json::json!({"error":"unauthorized"})),
        );
    }
    let invocation = request.dispatch.key();
    let (reply, rx) = tokio::sync::oneshot::channel();
    if tx.send((request, reply)).await.is_err() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({"error":"runner stopped"})),
        );
    }
    match rx.await {
        Ok(Ok(mcp_js_scheduler_runner::AdmissionDecision::NotLaunched)) => (
            StatusCode::GONE,
            axum::Json(serde_json::json!({"not_launched":true,"invocation":invocation})),
        ),
        Ok(Ok(mcp_js_scheduler_runner::AdmissionDecision::Granted(permit))) => (
            StatusCode::CREATED,
            axum::Json(serde_json::to_value(permit).unwrap()),
        ),
        Ok(Err((status, error))) => (status, axum::Json(serde_json::json!({"error":error}))),
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            axum::Json(serde_json::json!({"error":"admission uncertain"})),
        ),
    }
}

/// HTTP requests are checked independently, even on a persistent connection.
fn guarded_router(router: axum::Router, io: ServiceIo, resource: &'static str) -> axum::Router {
    router.layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let io = io.clone();
            async move {
                use axum::response::IntoResponse;
                let metadata = json!({"store":resource});
                if io.check("scheduler_read", metadata.clone()).is_err()
                    || io.check("scheduler_write", metadata).is_err()
                {
                    return axum::http::StatusCode::FORBIDDEN.into_response();
                }
                next.run(request).await
            }
        },
    ))
}
