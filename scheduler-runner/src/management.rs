//! Opt-in operator transports. All commands are serialized by the runner loop.
//! Neither a transport timeout nor a dropped response cancels an accepted command.
use crate::{
    Replicated,
    cluster::{ClusterNode, Role},
    scheduled_worker::secret,
};
use axum::{
    Json, Router,
    extract::{Request, State},
    http::{HeaderMap, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::Utc;
use mcp_js_scheduler_core::Definition;
use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, ListToolsResult,
        PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    },
    service::RequestContext,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub addr: std::net::SocketAddr,
    pub bearer_env: String,
    /// Optional, separate credential for human-attested recovery.
    pub recovery_bearer_env: Option<String>,
}
#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Status,
    List,
    Create {
        definition: Definition,
    },
    Disable {
        id: u64,
    },
    Cancel {
        occurrence_id: u64,
    },
    Delete {
        id: u64,
    },
    AcknowledgeStopped {
        occurrence_id: u64,
        dispatcher_and_work_quiesced: bool,
    },
}
impl Command {
    fn recovery(&self) -> bool {
        matches!(self, Self::AcknowledgeStopped { .. })
    }
}

fn parse_command(value: Value) -> Result<Command, ()> {
    fn keys(value: &Value, allowed: &[&str]) -> Result<(), ()> {
        let object = value.as_object().ok_or(())?;
        if object.keys().any(|k| !allowed.contains(&k.as_str())) {
            return Err(());
        }
        Ok(())
    }
    let action = value.get("action").and_then(Value::as_str).ok_or(())?;
    let allowed: &[&str] = match action {
        "status" | "list" => &["action"],
        "create" => &["action", "definition"],
        "disable" | "delete" => &["action", "id"],
        "cancel" => &["action", "occurrence_id"],
        "acknowledge_stopped" => &["action", "occurrence_id", "dispatcher_and_work_quiesced"],
        _ => return Err(()),
    };
    keys(&value, allowed)?;
    if action == "create" {
        let definition = &value["definition"];
        keys(definition, &["name", "code", "cron", "timezone", "policy"])?;
        keys(&definition["policy"], &["missed", "overlap", "retry"])?;
        keys(
            &definition["policy"]["retry"],
            &["max_retries", "delay_seconds"],
        )?;
        if let Some(catch_up) = definition["policy"]["missed"].get("CatchUp") {
            keys(&definition["policy"]["missed"], &["CatchUp"])?;
            keys(catch_up, &["cap"])?;
        }
    }
    serde_json::from_value(value).map_err(|_| ())
}

/// Shared with stdin; remote adapters replace internal errors with safe categories.
pub async fn execute(
    command: Command,
    node: &Arc<ClusterNode>,
    owner: &mut Option<Replicated>,
) -> Result<Value, String> {
    if matches!(command, Command::Status) {
        let status = node.status().await;
        let acquired = status.role == Role::Leader
            && owner
                .as_ref()
                .is_some_and(|a| a.is_valid() && a.term() == status.term);
        return Ok(json!({"cluster": status, "owner_acquired": acquired}));
    }
    let active = owner
        .as_mut()
        .ok_or("no acquired leader; send command to current leader")?;
    match command {
        Command::Status => unreachable!(),
        Command::List => Ok(
            json!({"schedules": active.view().schedules(), "occurrences": active.view().occurrences(), "stale_local_view": true}),
        ),
        Command::Create { definition } => active
            .create(definition, Utc::now())
            .await
            .map(|id| json!({"id":id})),
        Command::Disable { id } => active.disable(id).await.map(|_| json!({"ok":true})),
        Command::Cancel { occurrence_id } => active
            .request_cancel(occurrence_id)
            .await
            .map(|_| json!({"ok":true,"cancellation_requested":true})),
        Command::Delete { id } => active.delete(id).await.map(|_| json!({"ok":true})),
        Command::AcknowledgeStopped {
            occurrence_id,
            dispatcher_and_work_quiesced: true,
        } => active
            .acknowledge_stopped(occurrence_id)
            .await
            .map(|_| json!({"ok":true})),
        Command::AcknowledgeStopped { .. } => {
            Err("must establish old dispatcher cannot submit and in-flight work is resolved".into())
        }
    }
}

pub type Call = (Command, oneshot::Sender<Result<Value, String>>);
#[derive(Clone)]
pub struct Transport {
    operator: Arc<str>,
    recovery: Option<Arc<str>>,
    tx: mpsc::Sender<Call>,
}
// Hash to fixed-size values before comparison; credential bytes never appear in errors.
fn same(a: &str, b: &str) -> bool {
    use sha2::{Digest, Sha256};
    use subtle::ConstantTimeEq;
    Sha256::digest(a.as_bytes())
        .ct_eq(&Sha256::digest(b.as_bytes()))
        .into()
}
impl Transport {
    pub fn new(
        config: &Config,
        admission: &str,
        worker: &str,
        cluster: &str,
        tx: mpsc::Sender<Call>,
    ) -> Result<Self, String> {
        let operator = secret(&config.bearer_env)?;
        let recovery = config
            .recovery_bearer_env
            .as_deref()
            .map(secret)
            .transpose()?;
        if same(&operator, admission)
            || same(&operator, worker)
            || same(&operator, cluster)
            || recovery.as_deref().is_some_and(|r| {
                same(r, &operator) || same(r, admission) || same(r, worker) || same(r, cluster)
            })
        {
            return Err("management credentials must be separate from each other and worker/admission/cluster credentials".into());
        }
        // Keep operator authority on loopback even with authenticated Raft.
        // Authenticated TLS proxies may connect locally.
        if !config.addr.ip().is_loopback() {
            return Err("management listener must bind a loopback address".into());
        }
        Ok(Self {
            operator: operator.into(),
            recovery: recovery.map(Into::into),
            tx,
        })
    }
    fn authorized(&self, headers: &HeaderMap, recovery: bool) -> bool {
        let Some(token) = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
        else {
            return false;
        };
        self.recovery.as_deref().is_some_and(|r| same(r, token))
            || (!recovery && same(&self.operator, token))
    }
    async fn call(
        &self,
        command: Command,
        headers: &HeaderMap,
    ) -> Result<Value, (StatusCode, Value)> {
        if !self.authorized(headers, command.recovery()) {
            return Err((
                StatusCode::FORBIDDEN,
                json!({"error":"recovery_authorization_required"}),
            ));
        }
        if matches!(
            command,
            Command::AcknowledgeStopped {
                dispatcher_and_work_quiesced: false,
                ..
            }
        ) {
            return Err((
                StatusCode::BAD_REQUEST,
                json!({"error":"explicit_quiescence_attestation_required"}),
            ));
        }
        let (reply, rx) = oneshot::channel();
        // Bounded admission; reject before enqueue instead of retaining unbounded requests.
        self.tx.try_send((command, reply)).map_err(|_| {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"error":"management_unavailable","accepted":false}),
            )
        })?;
        match rx.await {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(e)) if e == "no acquired leader; send command to current leader" => Err((
                StatusCode::CONFLICT,
                json!({"error":"no_acquired_owner","accepted":false}),
            )),
            // The core returns strings for both validation and uncertain storage errors.
            // Do not leak source/store details or claim a failed command did not commit.
            _ => Err((
                StatusCode::SERVICE_UNAVAILABLE,
                json!({"error":"operation_failed","outcome":"uncertain","retry_safe":false}),
            )),
        }
    }
    pub fn router(self) -> Router {
        let factory = self.clone();
        let mut config = StreamableHttpServerConfig::default().enforce_origin_validation();
        config.legacy_session_mode = false;
        config.json_response = true;
        config.max_request_body_bytes = 72 * 1024;
        let mcp = StreamableHttpService::new(
            move || Ok(factory.clone()),
            LocalSessionManager::default().into(),
            config,
        );
        Router::new()
            .route("/scheduler/v1/status", get(status))
            .route("/scheduler/v1/schedules", get(list))
            .route("/scheduler/v1/commands", post(command))
            .nest_service("/mcp", mcp)
            .layer(axum::extract::DefaultBodyLimit::max(72 * 1024))
            .layer(axum::middleware::from_fn_with_state(
                self.clone(),
                authenticate,
            ))
            .with_state(self)
    }
}
async fn authenticate(State(state): State<Transport>, request: Request, next: Next) -> Response {
    if !state.authorized(request.headers(), false) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"unauthorized"})),
        )
            .into_response();
    }
    // Management has no browser flow. Reject all cross-origin/browser submissions.
    if request.headers().contains_key("origin") {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error":"origin_not_allowed"})),
        )
            .into_response();
    }
    next.run(request).await
}
fn response(result: Result<Value, (StatusCode, Value)>) -> Response {
    match result {
        Ok(value) => Json(value).into_response(),
        Err((status, value)) => (status, Json(value)).into_response(),
    }
}
async fn status(State(state): State<Transport>, headers: HeaderMap) -> Response {
    response(state.call(Command::Status, &headers).await)
}
async fn list(State(state): State<Transport>, headers: HeaderMap) -> Response {
    response(state.call(Command::List, &headers).await)
}
async fn command(
    State(state): State<Transport>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Response {
    let Ok(command) = serde_json::from_slice::<Value>(&body)
        .map_err(|_| ())
        .and_then(parse_command)
    else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error":"invalid_command"})),
        )
            .into_response();
    };
    response(state.call(command, &headers).await)
}
fn definition_schema() -> Value {
    json!({"type":"object","additionalProperties":false,"required":["code","cron","timezone","policy"],"properties":{
        "name":{"type":["string","null"],"maxLength":128},
        "code":{"type":"string","maxLength":65536},
        "cron":{"type":"string","maxLength":256,"description":"Numeric five-field cron"},
        "timezone":{"type":"string","maxLength":128,"description":"IANA timezone"},
        "policy":{"type":"object","additionalProperties":false,"required":["missed","overlap","retry"],"properties":{
            "missed":{"oneOf":[{"enum":["Skip","RunOnce"]},{"type":"object","additionalProperties":false,"required":["CatchUp"],"properties":{"CatchUp":{"type":"object","additionalProperties":false,"required":["cap"],"properties":{"cap":{"type":"integer","minimum":1}}}}}]},
            "overlap":{"enum":["Skip","Queue","Concurrent"]},
            "retry":{"type":"object","additionalProperties":false,"required":["max_retries","delay_seconds"],"properties":{"max_retries":{"type":"integer","minimum":0,"maximum":100},"delay_seconds":{"type":"integer","minimum":0,"maximum":86400}}}
        }}
    }})
}

fn tools() -> Vec<Tool> {
    let mut result = Vec::new();
    for (name, description, properties, required) in [
        (
            "status",
            "Inspect runner ownership; election alone does not confer ownership.",
            json!({}),
            json!([]),
        ),
        (
            "list",
            "Inspect schedules and occurrences. Explicitly a stale local view.",
            json!({}),
            json!([]),
        ),
        (
            "create",
            "Create a schedule using existing core policies. Never retry an uncertain result automatically.",
            json!({"definition": definition_schema()}),
            json!(["definition"]),
        ),
        (
            "disable",
            "Disable future occurrences without cancelling accepted work.",
            json!({"id":{"type":"integer","minimum":1}}),
            json!(["id"]),
        ),
        (
            "cancel",
            "Request cancellation of one occurrence, independently of schedule enablement. Capacity remains reserved until confirmed stopped.",
            json!({"occurrence_id":{"type":"integer","minimum":1}}),
            json!(["occurrence_id"]),
        ),
        (
            "delete",
            "Delete a schedule using existing core semantics; this does not establish stopped external effects.",
            json!({"id":{"type":"integer","minimum":1}}),
            json!(["id"]),
        ),
        (
            "acknowledge_stopped",
            "Privileged operator recovery. Requires separate recovery authorization and explicit human evidence that the old dispatcher cannot submit and accepted work is quiesced. Never infer or auto-approve this attestation. Does not cancel a permit or undo external effects.",
            json!({"occurrence_id":{"type":"integer","minimum":1},"dispatcher_and_work_quiesced":{"type":"boolean","const":true}}),
            json!(["occurrence_id", "dispatcher_and_work_quiesced"]),
        ),
    ] {
        let schema = json!({"type":"object","properties":properties,"required":required,"additionalProperties":false});
        result.push(Tool::new(
            format!("scheduler_{name}"),
            description,
            Arc::new(schema.as_object().unwrap().clone()),
        ));
    }
    result
}
impl ServerHandler for Transport {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_instructions("Operator-owned scheduler management. Uncertain mutations must not be automatically retried. Recovery requires a human quiescence attestation and a separate credential.")
    }
    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let recovery = context
            .extensions
            .get::<axum::http::request::Parts>()
            .is_some_and(|p| self.authorized(&p.headers, true));
        Ok(ListToolsResult::with_all_items(
            tools()
                .into_iter()
                .filter(|t| recovery || t.name != "scheduler_acknowledge_stopped")
                .collect(),
        ))
    }
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let name = request
            .name
            .strip_prefix("scheduler_")
            .ok_or_else(|| McpError::invalid_params("unknown tool", None))?;
        if !tools().iter().any(|t| t.name == request.name) {
            return Err(McpError::invalid_params("unknown tool", None));
        }
        let mut args = request.arguments.unwrap_or_default();
        if args.contains_key("action") {
            return Err(McpError::invalid_params("invalid arguments", None));
        }
        args.insert("action".into(), json!(name));
        let command = parse_command(Value::Object(args))
            .map_err(|_| McpError::invalid_params("invalid arguments", None))?;
        let headers = context
            .extensions
            .get::<axum::http::request::Parts>()
            .map(|p| p.headers.clone())
            .unwrap_or_default();
        let result = match self.call(command, &headers).await {
            Ok(value) => CallToolResult::success(vec![ContentBlock::text(value.to_string())]),
            Err((status, mut value)) => {
                value["status"] = json!(status.as_u16());
                CallToolResult::error(vec![ContentBlock::text(value.to_string())])
            }
        };
        Ok(result.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_are_separate_and_management_is_loopback_only() {
        let value = std::env::var("PATH").unwrap();
        let (tx, _) = mpsc::channel(1);
        let mut config = Config {
            addr: "127.0.0.1:0".parse().unwrap(),
            bearer_env: "PATH".into(),
            recovery_bearer_env: None,
        };
        assert!(Transport::new(&config, &value, "different", "cluster", tx.clone()).is_err());
        assert!(Transport::new(&config, "different", &value, "cluster", tx.clone()).is_err());
        assert!(Transport::new(&config, "different", "another", &value, tx.clone()).is_err());
        config.recovery_bearer_env = Some("PATH".into());
        assert!(Transport::new(&config, "different", "another", "cluster", tx.clone()).is_err());
        config.bearer_env = "HOME".into();
        assert!(Transport::new(&config, "different", "another", &value, tx.clone()).is_err());
        config.recovery_bearer_env = None;
        config.addr = "0.0.0.0:0".parse().unwrap();
        assert!(Transport::new(&config, "different", "another", "cluster", tx).is_err());
    }

    #[tokio::test]
    async fn bounded_queue_and_lost_reply_have_distinct_safe_errors() {
        let (tx, mut rx) = mpsc::channel(1);
        let state = Transport {
            operator: "operator".into(),
            recovery: None,
            tx,
        };
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer operator".parse().unwrap());
        let (reply, _) = oneshot::channel();
        state.tx.try_send((Command::Status, reply)).unwrap();
        let full = state.call(Command::Status, &headers).await.unwrap_err();
        assert_eq!(full.0, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(full.1["accepted"], false);
        rx.recv().await.unwrap();
        let call = state.call(Command::Status, &headers);
        let lost_reply = async {
            let (_, reply) = rx.recv().await.unwrap();
            drop(reply);
        };
        let (result, _) = tokio::join!(call, lost_reply);
        assert_eq!(
            result.unwrap_err().1,
            json!({"error":"operation_failed","outcome":"uncertain","retry_safe":false})
        );
        let call = state.call(Command::Status, &headers);
        let no_owner = async {
            let (_, reply) = rx.recv().await.unwrap();
            let _ = reply.send(Err(
                "no acquired leader; send command to current leader".into()
            ));
        };
        let (result, _) = tokio::join!(call, no_owner);
        assert_eq!(
            result.unwrap_err(),
            (
                StatusCode::CONFLICT,
                json!({"error":"no_acquired_owner","accepted":false})
            )
        );
        assert_eq!(
            state
                .call(
                    Command::AcknowledgeStopped {
                        occurrence_id: 1,
                        dispatcher_and_work_quiesced: true
                    },
                    &headers
                )
                .await
                .unwrap_err()
                .0,
            StatusCode::FORBIDDEN
        );
        assert!(rx.try_recv().is_err(), "denied recovery must never enqueue");
    }

    #[test]
    fn remote_schema_rejects_unknown_nested_fields() {
        let definition = json!({"code":"1","cron":"* * * * *","timezone":"UTC","policy":{"missed":"Skip","overlap":"Skip","retry":{"max_retries":0,"delay_seconds":0}}});
        let mut value = json!({"action":"create","definition":definition});
        assert!(parse_command(value.clone()).is_ok());
        value["definition"]["policy"]["retry"]["unexpected"] = json!(true);
        assert!(parse_command(value).is_err());
        assert!(parse_command(json!({"action":"status","unexpected":true})).is_err());
    }

    fn definition() -> Value {
        json!({"name":"nightly","code":"1+1","cron":"0 0 * * *","timezone":"UTC","policy":{"missed":"Skip","overlap":"Queue","retry":{"max_retries":2,"delay_seconds":30}}})
    }

    #[test]
    fn parse_command_accepts_every_action_and_rejects_malformed_input() {
        assert!(matches!(
            parse_command(json!({"action":"status"})),
            Ok(Command::Status)
        ));
        assert!(matches!(
            parse_command(json!({"action":"list"})),
            Ok(Command::List)
        ));
        match parse_command(json!({"action":"create","definition":definition()})).unwrap() {
            Command::Create { definition } => {
                assert_eq!(definition.name.as_deref(), Some("nightly"));
                assert_eq!(definition.code, "1+1");
            }
            other => panic!("expected create, got {other:?}"),
        }
        assert!(matches!(
            parse_command(json!({"action":"disable","id":7})),
            Ok(Command::Disable { id: 7 })
        ));
        assert!(matches!(
            parse_command(json!({"action":"delete","id":7})),
            Ok(Command::Delete { id: 7 })
        ));
        assert!(matches!(
            parse_command(json!({"action":"cancel","occurrence_id":9})),
            Ok(Command::Cancel { occurrence_id: 9 })
        ));
        let recovery = parse_command(json!({
            "action":"acknowledge_stopped","occurrence_id":9,
            "dispatcher_and_work_quiesced":true
        }))
        .unwrap();
        assert!(recovery.recovery());
        assert!(!Command::Status.recovery());

        // Missing, mistyped, or unknown actions never parse.
        for value in [
            json!(null),
            json!("status"),
            json!([]),
            json!({}),
            json!({"action":42}),
            json!({"action":"restart"}),
            json!({"action":"Status"}),
        ] {
            assert!(parse_command(value.clone()).is_err(), "{value}");
        }
        // Extra keys are rejected per action, including keys that belong to
        // a different action.
        for value in [
            json!({"action":"list","id":1}),
            json!({"action":"disable","id":1,"occurrence_id":2}),
            json!({"action":"cancel","id":1}),
            json!({"action":"acknowledge_stopped","occurrence_id":1,"dispatcher_and_work_quiesced":true,"id":2}),
            json!({"action":"create","definition":definition(),"id":1}),
        ] {
            assert!(parse_command(value.clone()).is_err(), "{value}");
        }
        // Missing or mistyped payload fields are rejected.
        for value in [
            json!({"action":"disable"}),
            json!({"action":"disable","id":"7"}),
            json!({"action":"disable","id":-1}),
            json!({"action":"disable","id":1.5}),
            json!({"action":"cancel","occurrence_id":null}),
            json!({"action":"acknowledge_stopped","occurrence_id":1}),
            json!({"action":"acknowledge_stopped","occurrence_id":1,"dispatcher_and_work_quiesced":"yes"}),
            json!({"action":"create"}),
            json!({"action":"create","definition":null}),
            json!({"action":"create","definition":{"code":"1"}}),
        ] {
            assert!(parse_command(value.clone()).is_err(), "{value}");
        }
    }

    #[test]
    fn parse_command_validates_nested_definition_keys() {
        // CatchUp missed policy, with and without a name.
        let mut value = json!({"action":"create","definition":definition()});
        value["definition"]["policy"]["missed"] = json!({"CatchUp":{"cap":3}});
        assert!(parse_command(value.clone()).is_ok());
        value["definition"]["name"] = json!(null);
        assert!(parse_command(value.clone()).is_ok());

        // Unknown keys at every nesting level are rejected.
        let mut bad = json!({"action":"create","definition":definition()});
        bad["definition"]["unexpected"] = json!(true);
        assert!(parse_command(bad).is_err());
        let mut bad = json!({"action":"create","definition":definition()});
        bad["definition"]["policy"]["unexpected"] = json!(true);
        assert!(parse_command(bad).is_err());
        let mut bad = json!({"action":"create","definition":definition()});
        bad["definition"]["policy"]["missed"] = json!({"CatchUp":{"cap":3},"Skip":null});
        assert!(parse_command(bad).is_err());
        let mut bad = json!({"action":"create","definition":definition()});
        bad["definition"]["policy"]["missed"] = json!({"CatchUp":{"cap":3,"extra":1}});
        assert!(parse_command(bad).is_err());
        // A non-object definition/policy/retry cannot smuggle fields past
        // the key checks; deserialization rejects it.
        let mut bad = json!({"action":"create","definition":definition()});
        bad["definition"]["policy"] = json!("Skip");
        assert!(parse_command(bad).is_err());
        let mut bad = json!({"action":"create","definition":definition()});
        bad["definition"]["policy"]["retry"] = json!(0);
        assert!(parse_command(bad).is_err());
    }

    fn transport(recovery: Option<&str>) -> (Transport, mpsc::Receiver<Call>) {
        let (tx, rx) = mpsc::channel(4);
        (
            Transport {
                operator: "operator-token".into(),
                recovery: recovery.map(Into::into),
                tx,
            },
            rx,
        )
    }

    fn bearer(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
        headers
    }

    #[test]
    fn authorized_separates_operator_and_recovery_credentials() {
        let (state, _rx) = transport(Some("recovery-token"));
        assert!(state.authorized(&bearer("operator-token"), false));
        assert!(!state.authorized(&bearer("operator-token"), true));
        assert!(state.authorized(&bearer("recovery-token"), false));
        assert!(state.authorized(&bearer("recovery-token"), true));
        assert!(!state.authorized(&bearer("wrong"), false));
        assert!(!state.authorized(&bearer("operator-token "), false));
        assert!(!state.authorized(&HeaderMap::new(), false));

        // Non-Bearer schemes and non-UTF8 header values are never authorized.
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Basic operator-token".parse().unwrap());
        assert!(!state.authorized(&headers, false));
        headers.insert("authorization", "bearer operator-token".parse().unwrap());
        assert!(!state.authorized(&headers, false));
        headers.insert(
            "authorization",
            axum::http::HeaderValue::from_bytes(&[0xff]).unwrap(),
        );
        assert!(!state.authorized(&headers, false));

        // Without a recovery credential, recovery is impossible and the
        // operator token does not gain recovery authority.
        let (state, _rx) = transport(None);
        assert!(state.authorized(&bearer("operator-token"), false));
        assert!(!state.authorized(&bearer("operator-token"), true));
        assert!(!state.authorized(&bearer("recovery-token"), true));

        assert!(same("secret", "secret"));
        assert!(!same("secret", "secreT"));
        assert!(!same("secret", "secret-longer"));
    }

    #[test]
    fn transport_new_accepts_separate_loopback_credentials() {
        let (tx, _rx) = mpsc::channel(1);
        let config = Config {
            addr: "127.0.0.1:0".parse().unwrap(),
            bearer_env: "PATH".into(),
            recovery_bearer_env: Some("HOME".into()),
        };
        let state = Transport::new(&config, "admission", "worker", "cluster", tx.clone())
            .expect("separate loopback credentials");
        assert!(state.recovery.is_some());
        // A missing credential reference is an error, never an empty token.
        let missing = Config {
            addr: "127.0.0.1:0".parse().unwrap(),
            bearer_env: "MCP_JS_COVERAGE_TEST_MISSING_CREDENTIAL".into(),
            recovery_bearer_env: None,
        };
        assert_eq!(
            Transport::new(&missing, "a", "w", "c", tx).err().as_deref(),
            Some("credential reference unavailable")
        );
    }

    #[tokio::test]
    async fn call_returns_reply_and_rejects_unattested_recovery_before_enqueue() {
        let (state, mut rx) = transport(Some("recovery-token"));
        let headers = bearer("operator-token");
        let call = state.call(Command::Disable { id: 5 }, &headers);
        let responder = async {
            let (command, reply) = rx.recv().await.unwrap();
            assert!(matches!(command, Command::Disable { id: 5 }));
            let _ = reply.send(Ok(json!({"ok":true})));
        };
        let (result, _) = tokio::join!(call, responder);
        assert_eq!(result.unwrap(), json!({"ok":true}));

        // A false attestation is rejected even with the recovery credential,
        // and nothing is enqueued.
        let denied = state
            .call(
                Command::AcknowledgeStopped {
                    occurrence_id: 1,
                    dispatcher_and_work_quiesced: false,
                },
                &bearer("recovery-token"),
            )
            .await
            .unwrap_err();
        assert_eq!(
            denied,
            (
                StatusCode::BAD_REQUEST,
                json!({"error":"explicit_quiescence_attestation_required"})
            )
        );
        assert!(rx.try_recv().is_err());

        // A generic backend error is reported as uncertain without leaking
        // the backend message.
        let headers = bearer("operator-token");
        let call = state.call(Command::List, &headers);
        let responder = async {
            let (_, reply) = rx.recv().await.unwrap();
            let _ = reply.send(Err("store path /secret/detail".into()));
        };
        let (result, _) = tokio::join!(call, responder);
        let error = result.unwrap_err();
        assert_eq!(error.0, StatusCode::SERVICE_UNAVAILABLE);
        assert!(!error.1.to_string().contains("secret"), "{error:?}");
    }

    #[test]
    fn tools_and_definition_schema_describe_the_operator_surface() {
        let tools = tools();
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
        assert_eq!(
            names,
            [
                "scheduler_status",
                "scheduler_list",
                "scheduler_create",
                "scheduler_disable",
                "scheduler_cancel",
                "scheduler_delete",
                "scheduler_acknowledge_stopped",
            ]
        );
        for tool in &tools {
            assert_eq!(tool.input_schema["type"], "object", "{}", tool.name);
            assert_eq!(tool.input_schema["additionalProperties"], false);
            assert!(
                tool.description.as_deref().is_some_and(|d| !d.is_empty()),
                "{}",
                tool.name
            );
        }
        let by_name = |name: &str| tools.iter().find(|t| t.name == name).unwrap();
        assert_eq!(
            by_name("scheduler_status").input_schema["required"],
            json!([])
        );
        assert_eq!(
            by_name("scheduler_create").input_schema["required"],
            json!(["definition"])
        );
        assert_eq!(
            by_name("scheduler_disable").input_schema["properties"]["id"]["minimum"],
            1
        );
        let recovery = by_name("scheduler_acknowledge_stopped");
        assert_eq!(
            recovery.input_schema["required"],
            json!(["occurrence_id", "dispatcher_and_work_quiesced"])
        );
        assert_eq!(
            recovery.input_schema["properties"]["dispatcher_and_work_quiesced"]["const"],
            true
        );

        let schema = definition_schema();
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(
            schema["required"],
            json!(["code", "cron", "timezone", "policy"])
        );
        assert_eq!(
            schema["properties"]["policy"]["required"],
            json!(["missed", "overlap", "retry"])
        );
        assert_eq!(
            schema["properties"]["policy"]["properties"]["retry"]["properties"]["max_retries"]["maximum"],
            100
        );
    }

    #[tokio::test]
    async fn execute_without_acquired_owner_reports_status_and_rejects_mutations() {
        use crate::cluster::ClusterConfig;
        let db = sled::Config::new().temporary(true).open().unwrap();
        let node = ClusterNode::new(ClusterConfig::default(), db);
        let mut owner: Option<Replicated> = None;

        let status = execute(Command::Status, &node, &mut owner).await.unwrap();
        assert_eq!(status["owner_acquired"], false);
        assert_eq!(status["cluster"]["node_id"], "node1");

        for command in [
            Command::List,
            Command::Disable { id: 1 },
            Command::Cancel { occurrence_id: 1 },
            Command::Delete { id: 1 },
            Command::AcknowledgeStopped {
                occurrence_id: 1,
                dispatcher_and_work_quiesced: true,
            },
            // Ownership is checked before the attestation, so even a false
            // attestation reports the missing owner here; the transport
            // layer rejects false attestations before enqueue.
            Command::AcknowledgeStopped {
                occurrence_id: 1,
                dispatcher_and_work_quiesced: false,
            },
        ] {
            assert_eq!(
                execute(command, &node, &mut owner).await.unwrap_err(),
                "no acquired leader; send command to current leader"
            );
        }
        let definition: Definition = serde_json::from_value(definition()).unwrap();
        assert_eq!(
            execute(Command::Create { definition }, &node, &mut owner)
                .await
                .unwrap_err(),
            "no acquired leader; send command to current leader"
        );
    }

    /// In-process router: the integration suite drives the real binary as a
    /// subprocess, so these handler paths need in-process coverage too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn router_enforces_auth_origin_and_command_validation() {
        let (state, mut rx) = transport(Some("recovery-token"));
        let responder = tokio::spawn(async move {
            while let Some((command, reply)) = rx.recv().await {
                let result = match command {
                    Command::Status => Ok(json!({"owner_acquired":true})),
                    Command::List => Ok(json!({"schedules":[],"stale_local_view":true})),
                    Command::Disable { id: 999 } => Err("backend detail".into()),
                    _ => Ok(json!({"ok":true})),
                };
                let _ = reply.send(result);
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(axum::serve(listener, state.router()).into_future());
        let client = reqwest::Client::new();
        let base = format!("http://{addr}");

        let response = client
            .get(format!("{base}/scheduler/v1/status"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 401);
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"error":"unauthorized"})
        );
        let response = client
            .get(format!("{base}/scheduler/v1/status"))
            .bearer_auth("wrong")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 401);

        let response = client
            .get(format!("{base}/scheduler/v1/status"))
            .bearer_auth("operator-token")
            .header("origin", "https://example.org")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 403);
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"error":"origin_not_allowed"})
        );

        let response = client
            .get(format!("{base}/scheduler/v1/status"))
            .bearer_auth("operator-token")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"owner_acquired":true})
        );
        // The recovery credential also satisfies ordinary operator routes.
        let response = client
            .get(format!("{base}/scheduler/v1/schedules"))
            .bearer_auth("recovery-token")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(
            response.json::<Value>().await.unwrap()["stale_local_view"],
            true
        );

        for body in [
            "not json",
            "{\"action\":\"restart\"}",
            "{\"action\":\"disable\"}",
        ] {
            let response = client
                .post(format!("{base}/scheduler/v1/commands"))
                .bearer_auth("operator-token")
                .body(body)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), 400, "{body}");
            assert_eq!(
                response.json::<Value>().await.unwrap(),
                json!({"error":"invalid_command"})
            );
        }
        let command = |token: &'static str, body: Value| {
            let client = client.clone();
            let base = base.clone();
            async move {
                let response = client
                    .post(format!("{base}/scheduler/v1/commands"))
                    .bearer_auth(token)
                    .json(&body)
                    .send()
                    .await
                    .unwrap();
                (
                    response.status().as_u16(),
                    response.json::<Value>().await.unwrap(),
                )
            }
        };
        assert_eq!(
            command("operator-token", json!({"action":"disable","id":5})).await,
            (200, json!({"ok":true}))
        );
        assert_eq!(
            command("operator-token", json!({"action":"disable","id":999})).await,
            (
                503,
                json!({"error":"operation_failed","outcome":"uncertain","retry_safe":false})
            )
        );
        assert_eq!(
            command(
                "operator-token",
                json!({"action":"acknowledge_stopped","occurrence_id":1,"dispatcher_and_work_quiesced":true})
            )
            .await,
            (403, json!({"error":"recovery_authorization_required"}))
        );
        assert_eq!(
            command(
                "recovery-token",
                json!({"action":"acknowledge_stopped","occurrence_id":1,"dispatcher_and_work_quiesced":false})
            )
            .await,
            (400, json!({"error":"explicit_quiescence_attestation_required"}))
        );
        assert_eq!(
            command(
                "recovery-token",
                json!({"action":"acknowledge_stopped","occurrence_id":1,"dispatcher_and_work_quiesced":true})
            )
            .await,
            (200, json!({"ok":true}))
        );

        // MCP surface over the same router and auth middleware.
        let rpc = |token: &'static str, method: &'static str, params: Value| {
            let client = client.clone();
            let base = base.clone();
            async move {
                let response = client
                    .post(format!("{base}/mcp"))
                    .bearer_auth(token)
                    .header("accept", "application/json, text/event-stream")
                    .json(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))
                    .send()
                    .await
                    .unwrap();
                assert!(response.status().is_success(), "{}", response.status());
                response.json::<Value>().await.unwrap()
            }
        };
        let initialized = rpc(
            "operator-token",
            "initialize",
            json!({"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"coverage-test","version":"0"}}),
        )
        .await;
        assert!(
            initialized["result"]["instructions"]
                .as_str()
                .is_some_and(|i| i.contains("must not be automatically retried")),
            "{initialized}"
        );
        let listed = rpc("operator-token", "tools/list", json!({})).await;
        let names: Vec<&str> = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names.len(), 6, "{names:?}");
        assert!(!names.contains(&"scheduler_acknowledge_stopped"));
        let listed = rpc("recovery-token", "tools/list", json!({})).await;
        assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 7);

        let called = rpc(
            "operator-token",
            "tools/call",
            json!({"name":"scheduler_status","arguments":{}}),
        )
        .await;
        assert_eq!(called["result"]["isError"], false, "{called}");
        assert!(
            called["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("owner_acquired")
        );
        // Recovery via MCP with only the operator credential is a tool
        // error carrying the HTTP status, not a protocol error.
        let denied = rpc(
            "operator-token",
            "tools/call",
            json!({"name":"scheduler_acknowledge_stopped","arguments":{"occurrence_id":1,"dispatcher_and_work_quiesced":true}}),
        )
        .await;
        assert_eq!(denied["result"]["isError"], true, "{denied}");
        assert!(
            denied["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("\"status\":403")
        );
        for params in [
            json!({"name":"status","arguments":{}}),
            json!({"name":"scheduler_nope","arguments":{}}),
            json!({"name":"scheduler_disable","arguments":{"action":"disable","id":1}}),
            json!({"name":"scheduler_disable","arguments":{"id":"one"}}),
            json!({"name":"scheduler_disable","arguments":{"id":1,"extra":true}}),
        ] {
            let invalid = rpc("operator-token", "tools/call", params.clone()).await;
            assert_eq!(invalid["error"]["code"], -32602, "{params}: {invalid}");
        }

        server.abort();
        responder.abort();
    }
}
