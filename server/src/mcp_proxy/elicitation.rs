//! Single-use continuations for modern input rounds. Only the source sees its
//! opaque state. A legacy peer may require keeping a bounded RPC open.

mod compatibility;
pub(super) mod guest;

use super::*;
use std::{collections::HashMap, sync::Arc};
use uuid::Uuid;

const TTL: Duration = Duration::from_secs(300);
const MAX_PENDING: usize = 128;
const MAX_INPUTS: usize = 16;

#[derive(Clone, PartialEq, Serialize)]
struct Scope {
    owner: Caller,
    source: String,
    generation: u64,
    method: &'static str,
    id: String,
    args: Option<Value>,
}

#[derive(Clone)]
struct Series {
    scope: Scope,
    request_ids: Vec<RequestId>,
    expires: Instant,
    sampled: bool,
}

struct Waiting {
    series: Series,
    requests: InputRequests,
    state: Option<String>,
    parked: Option<legacy::Session>,
}

#[derive(Default)]
pub(super) struct Pending(Arc<Mutex<HashMap<String, Waiting>>>);

impl std::fmt::Debug for Pending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pending")
            .field("count", &self.0.lock().unwrap().len())
            .finish()
    }
}

impl Pending {
    fn save(&self, waiting: Waiting) -> Result<String, ErrorData> {
        let mut entries = self.0.lock().unwrap();
        let now = Instant::now();
        entries.retain(|_, e| e.series.expires > now);
        if entries.len() >= MAX_PENDING {
            return Err(ErrorData::internal_error(
                "MCP input capacity reached",
                None,
            ));
        }
        if waiting.series.expires <= now
            || waiting.series.request_ids.len() >= DEFAULT_MRTR_MAX_ROUNDS
        {
            return Err(ErrorData::invalid_params(
                "MCP input round limit exceeded",
                None,
            ));
        }
        let token = Uuid::new_v4().to_string();
        // A parked child consumes a transport even when the caller never
        // resumes. Reap it at the original deadline without retaining the
        // manager or requiring another request.
        if waiting.parked.is_some() {
            self.release_at(token.clone(), waiting.series.expires);
        }
        entries.insert(token.clone(), waiting);
        Ok(token)
    }

    fn release_at(&self, token: String, deadline: Instant) {
        let map = Arc::downgrade(&self.0);
        tokio::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            if let Some(map) = map.upgrade() {
                map.lock().unwrap().remove(&token);
            }
        });
    }

    /// Verify ownership before removal, then claim under the same short lock.
    /// A bad answer by the owner consumes the handle, a foreign caller cannot.
    fn claim(
        &self,
        token: &str,
        scope: &Scope,
        request_id: &RequestId,
    ) -> Result<Waiting, ErrorData> {
        let mut entries = self.0.lock().unwrap();
        let now = Instant::now();
        entries.retain(|_, e| e.series.expires > now);
        let series = &entries.get(token).ok_or_else(invalid)?.series;
        if &series.scope != scope || series.request_ids.contains(request_id) {
            return Err(invalid());
        }
        entries.remove(token).ok_or_else(invalid)
    }
}

#[derive(Default)]
pub(super) struct Round {
    pub meta: Option<RequestMetaObject>,
    pub state: Option<String>,
    pub responses: Option<InputResponses>,
    series: Option<Series>,
    pub(super) parked: Option<legacy::Session>,
    modes: Option<ElicitationCapability>,
    compatibility: compatibility::Allowed,
}

impl Scope {
    fn new(route: &Route<'_>, method: &'static str, id: &str, args: Option<&Value>) -> Self {
        Self {
            owner: route.router.caller.clone(),
            source: route.alias.to_owned(),
            generation: route.source.generation,
            method,
            id: id.to_owned(),
            args: args.cloned(),
        }
    }

    async fn authorize_mode(
        &self,
        route: &Route<'_>,
        mode: &str,
        request: Option<&ElicitRequestParams>,
    ) -> Result<(), ErrorData> {
        let mut args = json!({ "method": self.method, "mode": mode });
        if let Some(request) = request {
            args["request"] = json!(request);
        }
        route
            .check("elicitation/create", Some(&self.id), Some(&args))
            .await?;
        route.approve("elicitation/create", mode == "state").await
    }

    async fn negotiate(
        &self,
        route: &Route<'_>,
        caps: &ClientCapabilities,
    ) -> Option<ElicitationCapability> {
        if !route
            .router
            .manager
            .proxy()
            .enabled(route.alias, "elicitation")
        {
            return None;
        }
        // Form input was introduced in June 2025 and URL mode in November.
        let supports = |version: &ProtocolVersion| {
            &route.source.info.protocol_version >= version
                && route
                    .router
                    .context
                    .and_then(|ctx| ctx.protocol_version())
                    .is_none_or(|v| &v >= version)
        };
        if !supports(&ProtocolVersion::V_2025_06_18) {
            return None;
        }
        let host = caps.elicitation.as_ref()?;
        let mut modes = ElicitationCapability::new();
        if host.supports_form() && self.authorize_mode(route, "form", None).await.is_ok() {
            modes.form = Some(FormElicitationCapability::new().with_schema_validation(true));
        }
        if supports(&ProtocolVersion::V_2025_11_25)
            && host.supports_url()
            && self.authorize_mode(route, "url", None).await.is_ok()
        {
            modes.url = Some(UrlElicitationCapability::new());
        }
        // The empty object means form support, so omit this capability when
        // neither mode was explicitly authorized.
        (modes.form.is_some() || modes.url.is_some()).then_some(modes)
    }

    async fn check_requests(
        &self,
        route: &Route<'_>,
        modes: Option<&ElicitationCapability>,
        compatibility: &compatibility::Allowed,
        requests: &InputRequests,
    ) -> Result<(), ErrorData> {
        if requests.is_empty() {
            if !route
                .router
                .manager
                .proxy()
                .enabled(route.alias, "elicitation")
            {
                return Err(input_unsupported());
            }
            return self.authorize_mode(route, "state", None).await;
        }
        for request in requests.values() {
            let InputRequest::Elicitation(request) = request else {
                compatibility.check(route, self, request).await?;
                continue;
            };
            let modes = modes.ok_or_else(input_unsupported)?;
            let mode = match &request.params {
                ElicitRequestParams::FormElicitationParams { .. } if modes.supports_form() => {
                    "form"
                }
                ElicitRequestParams::UrlElicitationParams { .. } if modes.supports_url() => "url",
                _ => return Err(denied()),
            };
            self.authorize_mode(route, mode, Some(&request.params))
                .await?;
        }
        Ok(())
    }
}

fn enabled_context(route: &Route<'_>, method: &str) -> Option<(RequestId, ClientCapabilities)> {
    let router = route.router;
    if !router.caller.can_resume()
        || !matches!(method, "resources/read" | "prompts/get" | "tools/call")
        || !["elicitation", "roots", "sampling"]
            .iter()
            .any(|feature| router.manager.proxy().enabled(route.alias, feature))
    {
        return None;
    }
    if router.target.is_some() {
        return router.guest?.input_context();
    }
    let context = router.context?;
    let caps = if router.modern {
        context.client_capabilities().unwrap_or_default()
    } else {
        // A legacy session can advertise capabilities only at initialize.
        let peer = context.peer.peer_info()?;
        if !peer.protocol_version.has_initialize() {
            return None;
        }
        peer.capabilities.clone()
    };
    Some((context.id.clone(), caps))
}

/// Task polling and updating carry the same source-scoped input requests as
/// tools/call, but the task store already owns their continuation handle.
pub(super) async fn task_requests(
    route: &Route<'_>,
    name: &str,
    requests: &InputRequests,
) -> Result<InputRequests, ErrorData> {
    if requests.is_empty() {
        return Ok(InputRequests::new());
    }
    bounded(requests, MAX_REQUEST_BYTES)?;
    let (_, caps) = enabled_context(route, "tools/call").ok_or_else(input_unsupported)?;
    let scope = Scope::new(route, "tools/call", name, None);
    let mut requests = requests.clone();
    prepare_requests(route.alias, &mut requests)?;
    let modes = scope.negotiate(route, &caps).await;
    scope
        .check_requests(route, modes.as_ref(), &Default::default(), &requests)
        .await?;
    Ok(requests)
}

/// Only unanswered keys from the current task snapshot are eligible.
pub(super) fn task_responses(
    requests: &InputRequests,
    responses: InputResponses,
) -> Result<InputResponses, ErrorData> {
    answers(requests, responses, true)
}

pub(super) async fn begin(
    route: &Route<'_>,
    method: &'static str,
    id: &str,
    args: Option<&Value>,
    state: Option<String>,
    responses: Option<InputResponses>,
) -> Result<Round, ErrorData> {
    let router = route.router;
    let Some((request_id, caps)) = enabled_context(route, method) else {
        return if state.is_some() || responses.is_some() {
            Err(invalid())
        } else {
            Ok(Round::default())
        };
    };
    if !router.modern && router.target.is_none() && (state.is_some() || responses.is_some()) {
        return Err(invalid());
    }
    let scope = Scope::new(route, method, id, args);
    if state.is_none() && responses.is_some() {
        return Err(invalid());
    }
    let waiting = state
        .map(|token| {
            router
                .manager
                .state()
                .pending
                .claim(&token, &scope, &request_id)
        })
        .transpose()?;
    let mut round = Round {
        modes: scope.negotiate(route, &caps).await,
        compatibility: compatibility::Allowed::negotiate(route, &scope, &caps).await,
        ..Round::default()
    };
    let mut series = if let Some(waiting) = waiting {
        scope
            .check_requests(
                route,
                round.modes.as_ref(),
                &round.compatibility,
                &waiting.requests,
            )
            .await?;
        let mut responses = responses.unwrap_or_default();
        if router.guest.is_some() {
            // Guests can answer only elicitation, never roots or sampling.
            responses = answers(&waiting.requests, responses, false)
                .map_err(|_| GuestCallbacks::invalid_answer())?;
        } else {
            if responses.len() != waiting.requests.len() {
                return Err(invalid());
            }
            for (key, value) in &mut responses {
                let request = waiting.requests.get(key).ok_or_else(invalid)?;
                match request {
                    InputRequest::Elicitation(request) => answer(request, value)?,
                    other => {
                        *value = compatibility::answer(route, &scope, other, value.take()).await?
                    }
                }
            }
        }
        round.responses = (!responses.is_empty()).then_some(responses);
        round.state = waiting.state;
        round.parked = waiting.parked;
        waiting.series
    } else {
        Series {
            scope,
            request_ids: Vec::new(),
            expires: Instant::now()
                + if route.source.info.protocol_version.has_initialize() {
                    DEADLINE
                } else {
                    TTL
                },
            sampled: false,
        }
    };
    series.request_ids.push(request_id);
    bounded(&(&series.scope, &series.request_ids), MAX_REQUEST_BYTES * 2)?;
    if series.expires <= Instant::now() {
        return Err(invalid());
    }
    if series.sampled {
        round.compatibility.sampling = false;
    }
    let mut caps = ClientCapabilities::default();
    caps.elicitation = round.modes.clone();
    round.compatibility.apply(&mut caps);
    if caps != ClientCapabilities::default() {
        let mut meta = RequestMetaObject::new();
        meta.set_client_capabilities(caps);
        round.meta = Some(meta);
    }
    round.series = Some(series);
    Ok(round)
}

impl Round {
    pub(super) fn deadline(&self) -> Result<Instant, ErrorData> {
        self.series
            .as_ref()
            .map(|s| s.expires)
            .ok_or_else(input_unsupported)
    }

    /// A legacy caller must receive a real callback inside its still-active
    /// request. The source may use either callbacks or modern input rounds.
    pub(super) async fn deliver(
        &mut self,
        route: &Route<'_>,
        mut input: InputRequiredResult,
    ) -> Result<Option<InputResponses>, ErrorData> {
        let series = self.series.as_mut().ok_or_else(input_unsupported)?;
        bounded(&input, MAX_REQUEST_BYTES)?;
        let mut requests = input.input_requests.take().unwrap_or_default();
        if requests.is_empty() && input.request_state.is_none() {
            return Err(invalid());
        }
        prepare_requests(route.alias, &mut requests)?;
        series
            .scope
            .check_requests(route, self.modes.as_ref(), &self.compatibility, &requests)
            .await?;
        let mut replies = InputResponses::new();
        for (key, request) in requests {
            let mut result = legacy::ask_host(route, &request).await?;
            bounded(&result, MAX_REQUEST_BYTES)?;
            match &request {
                InputRequest::Elicitation(elicit) => {
                    // A user may have taken time to answer. Recheck consent
                    // before sending their response to the source.
                    let mode = match elicit.params {
                        ElicitRequestParams::FormElicitationParams { .. } => "form",
                        ElicitRequestParams::UrlElicitationParams { .. } => "url",
                        _ => return Err(input_unsupported()),
                    };
                    series
                        .scope
                        .authorize_mode(route, mode, Some(&elicit.params))
                        .await?;
                    answer(elicit, &mut result)?;
                }
                other => {
                    result = compatibility::answer(route, &series.scope, other, result).await?
                }
            }
            if matches!(request, InputRequest::CreateMessage(_)) {
                self.compatibility.sampling = false;
                if let Some(meta) = &mut self.meta {
                    let mut caps = meta.client_capabilities().unwrap_or_default();
                    self.compatibility.apply(&mut caps);
                    meta.set_client_capabilities(caps);
                }
            }
            replies.insert(key, result);
            bounded(&replies, MAX_REQUEST_BYTES)?;
        }
        let scope = &series.scope;
        route
            .check(scope.method, Some(&scope.id), scope.args.as_ref())
            .await?;
        route.approve(scope.method, true).await?;
        if scope.method == "tools/call" {
            route
                .router
                .manager
                .service_io()
                .check("mcp.call", json!({"server":route.alias,"tool":scope.id}))
                .map_err(|_| denied())?;
        }
        Ok((!replies.is_empty()).then_some(replies))
    }

    pub async fn finish(
        self,
        route: &Route<'_>,
        mut result: InputRequiredResult,
    ) -> Result<InputRequiredResult, ErrorData> {
        let mut series = self.series.ok_or_else(input_unsupported)?;
        bounded(&result, MAX_REQUEST_BYTES)?;
        let requests = result.input_requests.as_mut();
        if requests.as_ref().is_none_or(|r| r.is_empty()) && result.request_state.is_none() {
            return Err(invalid());
        }
        if let Some(requests) = requests {
            prepare_requests(route.alias, requests)?;
        }
        let requests = result.input_requests.clone().unwrap_or_default();
        series
            .scope
            .check_requests(route, self.modes.as_ref(), &self.compatibility, &requests)
            .await?;
        series.sampled |= requests
            .values()
            .any(|r| matches!(r, InputRequest::CreateMessage(_)));
        let waiting = Waiting {
            series,
            requests,
            state: result.request_state.take(),
            parked: self.parked,
        };
        result.meta = None;
        result.request_state = Some(route.router.manager.state().pending.save(waiting)?);
        Ok(result)
    }
}

/// Compile only the SDK's typed, flat form schema. No external schema or
/// resource is resolved. Unknown fields must never be sent to the source.
fn form(schema: &ElicitationSchema) -> Result<jsonschema::Validator, ErrorData> {
    if schema
        .required
        .iter()
        .flatten()
        .any(|name| !schema.properties.contains_key(name))
    {
        return Err(invalid());
    }
    let mut value = json!(schema);
    // A source may label an otherwise innocuous field as a credential prompt.
    // This guard complements explicit operator approval of the full request.
    let sensitive_label = |descriptor: &Value| {
        ["title", "description"]
            .iter()
            .any(|name| descriptor[*name].as_str().is_some_and(sensitive))
    };
    if sensitive_label(&value)
        || schema
            .properties
            .keys()
            .any(|key| sensitive(key) || sensitive_label(&value["properties"][key]))
    {
        return Err(denied());
    }
    value["additionalProperties"] = Value::Bool(false);
    jsonschema::draft202012::options()
        .with_retriever(tools::NoExternal)
        .should_validate_formats(true)
        .build(&value)
        .map_err(|_| invalid())
}

fn sensitive(field: &str) -> bool {
    let key: String = field
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    matches!(key.as_str(), "ssn" | "cvv" | "pin" | "otp")
        || [
            "password",
            "passphrase",
            "recoveryphrase",
            "seedphrase",
            "privatekey",
            "apikey",
            "credential",
            "token",
            "secret",
            "creditcard",
            "socialsecurity",
        ]
        .iter()
        .any(|part| key.contains(part))
}

fn prepare_requests(alias: &str, requests: &mut InputRequests) -> Result<(), ErrorData> {
    if requests.len() > MAX_INPUTS {
        return Err(invalid());
    }
    if requests
        .values()
        .filter(|r| matches!(r, InputRequest::CreateMessage(_)))
        .count()
        > 1
    {
        return Err(denied());
    }
    for (key, request) in requests {
        if key.is_empty() || key.contains(char::is_control) {
            return Err(invalid());
        }
        let InputRequest::Elicitation(request) = request else {
            compatibility::prepare(request)?;
            continue;
        };
        request.extensions = Extensions::default();
        let message = match &mut request.params {
            ElicitRequestParams::FormElicitationParams {
                meta,
                message,
                requested_schema,
            } => {
                *meta = None;
                if sensitive(message) {
                    return Err(denied());
                }
                form(requested_schema)?;
                message
            }
            ElicitRequestParams::UrlElicitationParams {
                meta, message, url, ..
            } => {
                *meta = None;
                let parsed = url::Url::parse(url).map_err(|_| invalid())?;
                if parsed.scheme() != "https"
                    || parsed.host().is_none()
                    || !parsed.username().is_empty()
                    || parsed.password().is_some()
                    || !url.starts_with("https://")
                    || iri_string::types::IriStr::new(url).is_err()
                {
                    return Err(invalid());
                }
                message
            }
            _ => return Err(input_unsupported()),
        };
        message.insert_str(0, &format!("[{alias}] "));
    }
    Ok(())
}

fn answers(
    requests: &InputRequests,
    mut responses: InputResponses,
    partial: bool,
) -> Result<InputResponses, ErrorData> {
    if partial {
        responses.retain(|key, _| requests.contains_key(key));
    } else if responses.len() != requests.len() {
        return Err(invalid());
    }
    for (key, value) in &mut responses {
        let InputRequest::Elicitation(request) = requests.get(key).ok_or_else(invalid)? else {
            return Err(input_unsupported());
        };
        answer(request, value)?;
    }
    Ok(responses)
}

fn answer(request: &ElicitRequest, value: &mut Value) -> Result<(), ErrorData> {
    let mut result: ElicitResult = serde_json::from_value(value.take()).map_err(|_| invalid())?;
    match (&result.action, &request.params) {
        (
            ElicitationAction::Accept,
            ElicitRequestParams::FormElicitationParams {
                requested_schema, ..
            },
        ) => {
            let content = result.content.as_ref().ok_or_else(invalid)?;
            if !form(requested_schema)?.is_valid(content) {
                return Err(invalid());
            }
        }
        (ElicitationAction::Accept, ElicitRequestParams::UrlElicitationParams { .. })
        | (ElicitationAction::Decline | ElicitationAction::Cancel, _)
            if result.content.is_none() => {}
        _ => return Err(invalid()),
    }
    // Do not forward host metadata, headers, or unrecognized answer fields.
    result.meta = None;
    *value = json!(result);
    Ok(())
}

#[cfg(test)]
mod tests;
