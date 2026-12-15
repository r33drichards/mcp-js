//! Bridge input requests across versions without ever installing a host on
//! a shared source. Each legacy call has its own transport and callback queue.
//! A modern caller may resume that exact RPC. A legacy host answers while
//! its original request is active.
#![allow(deprecated)]

use super::{elicitation::Round, *};
use crate::engine::mcp_client::Isolated;
use futures::future::BoxFuture;
use rmcp::{
    ClientHandler, RoleClient,
    service::{NotificationContext, PeerRequestOptions, RequestHandle},
};
use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::{mpsc, oneshot};

const ROOT_CHANGE: &str = "notifications/roots/list_changed";

// One bounded queue per live listener. The allocation of the negotiated
// handshake identifies a connection even when multiple hosts use equal IDs.
#[derive(Debug, Default)]
pub(super) struct RootChanges(Mutex<Vec<Listener>>);

#[derive(Debug)]
struct Listener {
    peer: Weak<InitializeRequestParams>,
    tx: mpsc::Sender<()>,
}

impl RootChanges {
    fn subscribe(&self, host: &Arc<InitializeRequestParams>) -> mpsc::Receiver<()> {
        let (tx, rx) = mpsc::channel(1);
        let mut active = self.0.lock().unwrap();
        active.retain(|w| !w.tx.is_closed());
        active.push(Listener {
            peer: Arc::downgrade(host),
            tx,
        });
        rx
    }

    fn changed(&self, host: &Arc<InitializeRequestParams>) {
        self.0.lock().unwrap().retain(|listener| {
            if listener.tx.is_closed() {
                return false;
            }
            if listener.peer.ptr_eq(&Arc::downgrade(host)) {
                // A root list invalidation is idempotent. Coalesce bursts.
                let _ = listener.tx.try_send(());
            }
            true
        });
    }
}

pub(crate) fn roots_changed(manager: &McpClientManager, context: NotificationContext<RoleServer>) {
    if let Some(host) = context.peer.peer_info()
        && host.protocol_version.has_initialize()
        && host
            .capabilities
            .roots
            .as_ref()
            .is_some_and(|r| r.list_changed == Some(true))
    {
        manager.state().root_changes.changed(&host);
    }
}

struct Question {
    input: InputRequest,
    reply: oneshot::Sender<Value>,
}

/// The SDK handler holds a bounded rendezvous with one live operation. It
/// never holds the caller's peer, security context, or access credentials.
#[derive(Clone)]
pub(crate) struct Callbacks {
    config: ClientConfig,
    tx: Option<mpsc::Sender<Question>>,
    active: Arc<AtomicBool>,
}

impl Callbacks {
    pub(crate) fn disabled() -> Self {
        Self {
            config: ClientConfig::default(),
            tx: None,
            active: Arc::default(),
        }
    }

    async fn ask<T: serde::de::DeserializeOwned>(
        &self,
        input: InputRequest,
        context: RequestContext<RoleClient>,
    ) -> Result<T, ErrorData> {
        if !self.active.load(Ordering::Acquire) {
            return Err(input_unsupported());
        }
        bounded(&input, MAX_REQUEST_BYTES)?;
        let (reply, answer) = oneshot::channel();
        self.tx
            .as_ref()
            .ok_or_else(input_unsupported)?
            .try_send(Question { input, reply })
            .map_err(|_| input_unsupported())?;
        let value = tokio::select! {
            biased;
            _ = context.ct.cancelled() => return Err(cancelled()),
            result = answer => result.map_err(|_| cancelled())?,
        };
        serde_json::from_value(value).map_err(|_| invalid())
    }
}

impl ClientHandler for Callbacks {
    fn get_info(&self) -> ClientConfig {
        self.config.clone()
    }

    async fn create_elicitation(
        &self,
        params: ElicitRequestParams,
        context: RequestContext<RoleClient>,
    ) -> Result<ElicitResult, ErrorData> {
        self.ask(
            InputRequest::Elicitation(ElicitRequest::new(params)),
            context,
        )
        .await
    }

    async fn create_message(
        &self,
        params: CreateMessageRequestParams,
        context: RequestContext<RoleClient>,
    ) -> Result<CreateMessageResult, ErrorData> {
        self.ask(
            InputRequest::CreateMessage(CreateMessageRequest::new(params)),
            context,
        )
        .await
    }

    async fn list_roots(
        &self,
        context: RequestContext<RoleClient>,
    ) -> Result<ListRootsResult, ErrorData> {
        self.ask(
            InputRequest::ListRoots(ListRootsRequest::default()),
            context,
        )
        .await
    }
}

// The outer request may be dropped by a disconnect or absolute deadline
// before the SDK handler observes cancellation. Retire its live host prompt.
struct HostCall(Option<RequestHandle<RoleServer>>);
impl Drop for HostCall {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            tokio::spawn(async move {
                let _ = handle.cancel(None).await;
            });
        }
    }
}

pub(super) async fn ask_host(
    route: &Route<'_>,
    request: &InputRequest,
) -> Result<Value, ErrorData> {
    let context = route.router.context.ok_or_else(input_unsupported)?;
    if route.router.modern
        || !context
            .peer
            .peer_info()
            .is_some_and(|p| p.protocol_version.has_initialize())
    {
        return Err(input_unsupported());
    }
    let outbound = match request {
        InputRequest::ListRoots(r) => ServerRequest::ListRootsRequest(r.clone()),
        InputRequest::CreateMessage(r) => ServerRequest::CreateMessageRequest(r.clone()),
        InputRequest::Elicitation(r) => ServerRequest::ElicitRequest(r.clone()),
        _ => return Err(input_unsupported()),
    };
    let pending = context
        .peer
        .send_cancellable_request(outbound, PeerRequestOptions::no_options())
        .await
        .map_err(upstream)?;
    let mut pending = HostCall(Some(pending));
    let result = tokio::select! {
        biased;
        _ = context.ct.cancelled() => return Err(cancelled()),
        result = &mut pending.0.as_mut().unwrap().rx => result,
    };
    pending.0 = None;
    let result = result.map_err(|_| cancelled())?.map_err(upstream)?;
    match (request, result) {
        (InputRequest::ListRoots(_), ClientResult::ListRootsResult(r)) => Ok(json!(r)),
        (InputRequest::CreateMessage(_), ClientResult::CreateMessageResult(r)) => Ok(json!(r)),
        (InputRequest::Elicitation(_), ClientResult::ElicitResult(r)) => Ok(json!(r)),
        _ => Err(invalid()),
    }
}

pub(super) trait Operation: RequestParamsMeta + Clone + Send + 'static {
    type Response: From<InputRequiredResult> + Into<ServerResult> + Send;
    fn once(
        self,
        source: ProxySource,
    ) -> impl Future<Output = Result<Self::Response, ServiceError>> + Send;
    fn retry(&mut self, round: &Round, state: Option<String>, responses: Option<InputResponses>);
    fn input(result: &Self::Response) -> Option<InputRequiredResult>;
    fn complete(result: ServerResult) -> Result<Self::Response, ServiceError>;
}

macro_rules! operation {
    ($params:ty, $once:ident, $response:ident, $result:ident) => {
        impl Operation for $params {
            type Response = $response;
            async fn once(self, source: ProxySource) -> Result<Self::Response, ServiceError> {
                source.peer.$once(self).await
            }
            fn retry(
                &mut self,
                round: &Round,
                state: Option<String>,
                responses: Option<InputResponses>,
            ) {
                self.meta = round.meta.clone();
                self.request_state = state;
                self.input_responses = responses;
            }
            fn input(result: &Self::Response) -> Option<InputRequiredResult> {
                if let $response::InputRequired(input) = result {
                    Some(input.clone())
                } else {
                    None
                }
            }
            fn complete(result: ServerResult) -> Result<Self::Response, ServiceError> {
                match result {
                    ServerResult::$result(done) => Ok($response::Complete(done)),
                    _ => Err(ServiceError::UnexpectedResponse),
                }
            }
        }
    };
}
operation!(
    ReadResourceRequestParams,
    read_resource_once,
    ReadResourceResponse,
    ReadResourceResult
);
operation!(
    GetPromptRequestParams,
    get_prompt_once,
    GetPromptResponse,
    GetPromptResult
);
operation!(
    CallToolRequestParams,
    call_tool_once,
    CallToolResponse,
    CallToolResult
);

/// A parked session holds only a source RPC. Polling this future again
/// continues waiting for that RPC's response and cannot dispatch it twice.
pub(super) struct Session {
    rpc: BoxFuture<'static, Result<ServerResult, ServiceError>>,
    channel: Isolated,
    registration: Option<progress::Registration>,
    active: Arc<AtomicBool>,
    questions: mpsc::Receiver<Question>,
    waiting: Option<(String, oneshot::Sender<Value>)>,
    deadline: Instant,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.active.store(false, Ordering::Release);
        self.channel.close();
    }
}

impl Session {
    fn answer(&mut self, responses: Option<InputResponses>) -> Result<(), ErrorData> {
        let (key, reply) = self.waiting.take().ok_or_else(invalid)?;
        let mut responses = responses.ok_or_else(invalid)?;
        let reply_value = responses.remove(&key).ok_or_else(invalid)?;
        if !responses.is_empty() || reply.send(reply_value).is_err() {
            return Err(invalid());
        }
        Ok(())
    }

    async fn drive<P: Operation>(
        mut self,
        route: &Route<'_>,
        round: &mut Round,
        owner: Option<progress::Forwarding<'_>>,
        changes: Option<mpsc::Receiver<()>>,
    ) -> Result<P::Response, ServiceError> {
        let registration = self.registration.take();
        let response = progress::Progress::relay(
            owner,
            registration.as_ref(),
            self.wait::<P>(route, round, changes),
        )
        .await?;
        if self.waiting.is_some() {
            self.registration = registration;
            round.parked = Some(self);
        }
        Ok(response)
    }

    async fn wait<P: Operation>(
        &mut self,
        route: &Route<'_>,
        round: &mut Round,
        mut changes: Option<mpsc::Receiver<()>>,
    ) -> Result<P::Response, ServiceError> {
        if self.waiting.is_some() {
            self.answer(round.responses.take())
                .map_err(ServiceError::McpError)?;
        }
        for _ in 0..DEFAULT_MRTR_MAX_ROUNDS {
            let question = loop {
                tokio::select! {
                    biased;
                    _ = tokio::time::sleep_until(self.deadline) => return Err(ServiceError::Timeout{timeout:DEADLINE}),
                    done = &mut self.rpc => return P::complete(done?),
                    Some(q) = self.questions.recv() => break q,
                    Some(()) = async { changes.as_mut().unwrap().recv().await }, if changes.is_some() => {
                        if route.check(ROOT_CHANGE,None,None).await.is_ok()
                            && route.approve(ROOT_CHANGE,false).await.is_ok() {
                            self.channel.source.peer.notify_roots_list_changed().await?;
                        }
                    }
                }
            };
            let key = uuid::Uuid::new_v4().to_string();
            let input =
                InputRequiredResult::from_input_requests([(key.clone(), question.input)].into());
            self.waiting = Some((key, question.reply));
            if route.router.modern || route.router.target.is_some() {
                return Ok(input.into());
            }
            let responses = round
                .deliver(route, input)
                .await
                .map_err(ServiceError::McpError)?;
            self.answer(responses).map_err(ServiceError::McpError)?;
        }
        Err(ServiceError::InputRequiredRoundsExceeded {
            max_rounds: DEFAULT_MRTR_MAX_ROUNDS,
        })
    }
}

async fn isolated<P: Operation>(
    route: &Route<'_>,
    method: &'static str,
    id: &str,
    mut params: P,
    round: &mut Round,
    mut capabilities: ClientCapabilities,
) -> Result<P::Response, ServiceError> {
    let (tx, questions) = mpsc::channel(8);
    let mut changes = None;
    if let Some(roots) = capabilities.roots.as_mut()
        && !route.router.modern
        && route.router.target.is_none()
        && let Some(host) = route.router.context.and_then(|ctx| ctx.peer.peer_info())
        && host
            .capabilities
            .roots
            .as_ref()
            .is_some_and(|r| r.list_changed == Some(true))
        && route.check(ROOT_CHANGE, None, None).await.is_ok()
        && route.approve(ROOT_CHANGE, false).await.is_ok()
    {
        roots.list_changed = Some(true);
        changes = Some(route.router.manager.state().root_changes.subscribe(&host));
    }
    let mut config =
        ClientConfig::default().with_protocol_version(route.source.info.protocol_version.clone());
    config.capabilities = capabilities;
    let active = Arc::new(AtomicBool::new(false));
    let callbacks = Callbacks {
        config,
        tx: Some(tx),
        active: active.clone(),
    };
    let channel = Box::pin(route.isolated(Some(callbacks), method, id))
        .await
        .map_err(ServiceError::McpError)?;
    let source = channel.source.clone();
    let progress = source.progress.clone();
    let owner = route.progress_context(method, id).await;
    // No modern capability declaration or input state goes on a legacy wire.
    *params.meta_mut() = None;
    let registration = progress.start(owner.as_ref(), &mut params);
    let rpc = Box::pin(async move { params.once(source).await.map(Into::into) });
    active.store(true, Ordering::Release);
    let session = Session {
        rpc,
        channel,
        registration,
        active,
        questions,
        waiting: None,
        deadline: round.deadline().map_err(ServiceError::McpError)?,
    };
    session.drive::<P>(route, round, owner, changes).await
}

/// Keep the connection handshake and nested SDK requests off the stack
/// of every parent handler, including the much larger stdio dispatcher.
pub(super) fn exchange<'a, P: Operation>(
    route: &'a Route<'_>,
    method: &'static str,
    id: &'a str,
    params: P,
    round: &'a mut Round,
) -> BoxFuture<'a, Result<P::Response, ServiceError>> {
    Box::pin(run_exchange(route, method, id, params, round))
}

async fn run_exchange<P: Operation>(
    route: &Route<'_>,
    method: &'static str,
    id: &str,
    mut params: P,
    round: &mut Round,
) -> Result<P::Response, ServiceError> {
    if let Some(session) = round.parked.take() {
        let owner = route.progress_context(method, id).await;
        return session.drive::<P>(route, round, owner, None).await;
    }
    let old_source = route.source.info.protocol_version.has_initialize();
    if old_source
        && let Some(caps) = round
            .meta
            .as_ref()
            .and_then(RequestMetaObject::client_capabilities)
    {
        return Box::pin(isolated(route, method, id, params, round, caps)).await;
    }
    let channel = if route.legacy_logging(method, id).await {
        Some(
            Box::pin(route.isolated(None, method, id))
                .await
                .map_err(ServiceError::McpError)?,
        )
    } else {
        None
    };
    let source = channel.as_ref().map_or(&route.source, |c| &c.source);
    for _ in 0..DEFAULT_MRTR_MAX_ROUNDS {
        let progress = route.progress_context(method, id).await;
        let result = source
            .progress
            .forward(progress, params.clone(), |p| p.once(source.clone()))
            .await?;
        if route.router.modern || route.router.target.is_some() {
            return Ok(result);
        }
        let Some(input) = P::input(&result) else {
            return Ok(result);
        };
        if old_source {
            return Err(ServiceError::UnexpectedResponse);
        }
        let state = input.request_state.clone();
        let replies = round
            .deliver(route, input)
            .await
            .map_err(ServiceError::McpError)?;
        params.retry(round, state, replies);
    }
    Err(ServiceError::InputRequiredRoundsExceeded {
        max_rounds: DEFAULT_MRTR_MAX_ROUNDS,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identical_handshakes_are_distinct_live_connections() {
        let a =
            Arc::new(ClientConfig::default().with_protocol_version(ProtocolVersion::V_2025_11_25));
        let b = Arc::new((*a).clone());
        let changes = RootChanges::default();
        let mut first = changes.subscribe(&a);
        let mut second = changes.subscribe(&b);
        for _ in 0..32 {
            changes.changed(&a);
        }
        assert_eq!(first.try_recv(), Ok(()));
        assert!(first.try_recv().is_err());
        assert!(second.try_recv().is_err());
        drop(first);
        changes.changed(&b);
        assert_eq!(second.try_recv(), Ok(()));
        assert_eq!(changes.0.lock().unwrap().len(), 1);
    }
}
