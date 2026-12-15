//! One live channel per guest Promise. The suspended invocation owns its
//! opaque handle. Dropping the future retires both ends, including a parked
//! legacy request, without replaying the guest program.
use super::*;
use crate::engine::{
    hooks::HookChain,
    mcp_client::{model_visible, transport_failed},
};
use std::sync::atomic::{AtomicU32, Ordering};
use tokio::sync::{mpsc, oneshot};

#[derive(Deserialize, Default, Clone, Copy)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct GuestOptions {
    pub progress: bool,
    pub form: bool,
    pub url: bool,
}

pub(crate) struct GuestEvent {
    pub value: Value,
    pub reply: oneshot::Sender<Value>,
}

pub(crate) struct GuestCallbacks {
    pub options: GuestOptions,
    pub hooks: Option<Arc<HookChain>>,
    sender: mpsc::Sender<GuestEvent>,
    round: AtomicU32,
    last: Mutex<Option<(f64, Instant)>>,
}

impl GuestCallbacks {
    // Keep bad callback results distinct from a missing resource, which
    // the proxy also reports with the protocol's invalid-params code.
    pub(crate) fn invalid_answer() -> ErrorData {
        ErrorData::invalid_params("Invalid MCP callback answer", None)
    }

    pub(crate) fn new(
        options: GuestOptions,
        hooks: Option<Arc<HookChain>>,
    ) -> (Self, mpsc::Receiver<GuestEvent>) {
        let (sender, receiver) = mpsc::channel(1);
        (
            Self {
                options,
                hooks,
                sender,
                round: AtomicU32::new(0),
                last: Mutex::new(None),
            },
            receiver,
        )
    }

    pub(super) fn input_context(&self) -> Option<(RequestId, ClientCapabilities)> {
        if !self.options.form && !self.options.url {
            return None;
        }
        let mut host = ClientCapabilities::default();
        let mut capability = ElicitationCapability::new();
        if self.options.form {
            capability.form = Some(FormElicitationCapability::new().with_schema_validation(true));
        }
        if self.options.url {
            capability.url = Some(UrlElicitationCapability::new());
        }
        host.elicitation = Some(capability);
        // Handles never leave this future. IDs distinguish its own retries.
        let id = self.round.fetch_add(1, Ordering::Relaxed);
        Some((RequestId::Number(id.into()), host))
    }

    async fn emit(&self, value: Value) -> Result<Value, ErrorData> {
        bounded(&value, MAX_REQUEST_BYTES)?;
        let (reply, waiting) = oneshot::channel();
        self.sender
            .send(GuestEvent { value, reply })
            .await
            .map_err(|_| cancelled())?;
        waiting.await.map_err(|_| cancelled())
    }

    pub(crate) async fn report(&self, params: ProgressNotificationParam) -> Result<(), ErrorData> {
        // Each input round gets a fresh child token, but its parent Promise
        // stays subject to the same rate and monotonicity checks.
        {
            let mut last = self.last.lock().unwrap();
            if last.is_some_and(|(previous, when)| {
                params.progress <= previous || when.elapsed() < progress::INTERVAL
            }) {
                return Ok(());
            }
            *last = Some((params.progress, Instant::now()));
        }
        let mut update = json!({"progress":params.progress});
        if let Some(total) = params.total {
            update["total"] = json!(total)
        }
        if let Some(message) = params.message {
            update["message"] = json!(message)
        }
        self.emit(json!({"kind":"progress","update":update}))
            .await?;
        Ok(())
    }
}

struct Handle<'a> {
    registry: &'a Pending,
    token: String,
}

impl Drop for Handle<'_> {
    fn drop(&mut self) {
        self.registry.0.lock().unwrap().remove(&self.token);
    }
}

// Router::run applies one deadline and cancellation token across all rounds.
// Retry only on input_required. The shared handler rechecks policies,
// owner, generation, effective arguments and answer schemas.
pub(in crate::mcp_proxy) async fn invoke(
    router: &Router<'_>,
    method: &str,
    params: Value,
) -> Result<Value, ErrorData> {
    let mut handle: Option<Handle<'_>> = None;
    let mut responses = None;
    loop {
        let state = handle.as_ref().map(|h| h.token.clone());
        let result = match method {
            "resources/read" => {
                let mut request: ReadResourceRequestParams =
                    serde_json::from_value(params.clone()).map_err(|_| invalid())?;
                request.request_state = state;
                request.input_responses = responses;
                match router.read(request).await? {
                    ReadResourceResponse::Complete(r) => return Ok(json!({"contents":r.contents})),
                    ReadResourceResponse::InputRequired(r) => r,
                    _ => return Err(input_unsupported()),
                }
            }
            "prompts/get" => {
                let mut request: GetPromptRequestParams =
                    serde_json::from_value(params.clone()).map_err(|_| invalid())?;
                request.request_state = state;
                request.input_responses = responses;
                match router.prompt(request).await? {
                    GetPromptResponse::Complete(r) => return Ok(json!(r)),
                    GetPromptResponse::InputRequired(r) => r,
                    _ => return Err(input_unsupported()),
                }
            }
            "tools/call" => {
                let mut request: CallToolRequestParams =
                    serde_json::from_value(params.clone()).map_err(|_| invalid())?;
                request.request_state = state;
                request.input_responses = responses;
                match tool(router, request).await? {
                    CallToolResponse::Complete(r) => return Ok(json!(r)),
                    CallToolResponse::InputRequired(r) => r,
                    _ => return Err(input_unsupported()),
                }
            }
            _ => return Err(unavailable()),
        };
        handle = Some(Handle {
            registry: &router.manager.state().pending,
            token: result.request_state.ok_or_else(invalid)?,
        });
        let guest = router.guest.ok_or_else(input_unsupported)?;
        let answer = guest
            .emit(json!({
                "kind":"input", "inputRequests":result.input_requests.unwrap_or_default()
            }))
            .await?;
        let answers: InputResponses =
            serde_json::from_value(answer).map_err(|_| GuestCallbacks::invalid_answer())?;
        responses = (!answers.is_empty()).then_some(answers);
    }
}

async fn tool(
    router: &Router<'_>,
    request: CallToolRequestParams,
) -> Result<CallToolResponse, ErrorData> {
    const METHOD: &str = "tools/call";
    let manager = router.manager;
    let alias = router.target.ok_or_else(denied)?;
    let hooks = router
        .guest
        .and_then(|g| g.hooks.clone())
        .ok_or_else(denied)?;
    let route = router.route(alias, METHOD)?;
    let name = request.name.as_ref();
    let mut matching = route.source.tools.iter().filter(|tool| tool.name == name);
    let tool = matching
        .next()
        .filter(|t| model_visible(t))
        .ok_or_else(unavailable)?;
    if matching.next().is_some() {
        return Err(unavailable());
    }
    let call = tools::authorize_call(&route, tool, hooks, name, request.arguments).await?;
    let args = Value::Object(call.request.arguments.clone().unwrap_or_default());
    let continuing = request.request_state.is_some();
    let mut round = begin(
        &route,
        METHOD,
        name,
        Some(&args),
        request.request_state,
        request.input_responses,
    )
    .await?;
    let mut params = CallToolRequestParams::new(name.to_owned());
    params.arguments = call.request.arguments.clone();
    params.meta = round.meta.clone();
    params.request_state = round.state.clone();
    params.input_responses = round.responses.clone();
    manager
        .proxy()
        .approve_guest_tool(alias, continuing)
        .await
        .map_err(|_| denied())?;
    manager
        .service_io()
        .check("mcp.call", json!({"server":alias,"tool":name}))
        .map_err(|_| denied())?;
    let current = manager.source(alias).ok_or_else(unavailable)?;
    if current.generation != route.source.generation
        || !Arc::ptr_eq(&current.tools, &route.source.tools)
    {
        return Err(unavailable());
    }
    match legacy::exchange(&route, METHOD, name, params, &mut round).await {
        Ok(CallToolResponse::Complete(r)) => Ok(tools::finish_call(None, &route, tool, call, r)
            .await?
            .into()),
        Ok(CallToolResponse::InputRequired(r)) => Ok(round.finish(&route, r).await?.into()),
        Ok(_) => Err(input_unsupported()),
        Err(error) => {
            if transport_failed(&error) {
                let _ = manager.reconnect(alias, route.source.generation).await;
            }
            Err(upstream(error))
        }
    }
}
