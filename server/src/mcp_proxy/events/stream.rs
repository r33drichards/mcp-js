//! One independent request per push stream. rmcp routes typed catalog
//! subscriptions internally. Custom event frames need their own bounded,
//! ordered handoff before the SDK dispatches per-notification callbacks.
use super::{Endpoint, PendingRequest, STREAM, endpoint};
use crate::mcp_proxy::{
    DEADLINE, MAX_RESPONSE_BYTES, Router, bounded, cancelled, invalid, subscriptions, unavailable,
    upstream,
};
use rmcp::{ErrorData, RoleServer, model::*, service::RequestContext};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashMap, num::NonZeroU64, sync::Mutex, time::Duration};
use tokio::{sync::mpsc, time::Instant};
use tokio_util::sync::CancellationToken;

const PREFIX: &str = "notifications/events/";
const QUEUE: usize = 8;

fn interrupted() -> ErrorData {
    ErrorData::internal_error("Event stream interrupted", None)
}

#[derive(Clone)]
struct Binding {
    frames: mpsc::Sender<Frame>,
    stopped: CancellationToken,
}

struct Frame {
    method: String,
    params: Value,
    received: Instant,
}

/// One table per live connection. A reconnect cannot deliver data into a
/// previous subscription, even when the SDK reuses its JSON-RPC request ID.
#[derive(Default)]
pub(crate) struct Streams {
    active: Mutex<HashMap<RequestId, Binding>>,
}

impl Streams {
    pub(crate) fn bind(&self, item: &ClientJsonRpcMessage) {
        if let ClientJsonRpcMessage::Request(request) = item
            && let ClientRequest::CustomRequest(custom) = &request.request
            && custom.method == STREAM
            && let Some(binding) = custom.extensions.get::<Binding>()
        {
            let mut active = self.active.lock().unwrap();
            if !binding.stopped.is_cancelled() {
                active.insert(request.id.clone(), binding.clone());
            }
        }
    }

    pub(crate) fn receive(&self, item: &ServerJsonRpcMessage) {
        let id = match item {
            ServerJsonRpcMessage::Response(response) => &response.id,
            ServerJsonRpcMessage::Error(error) => {
                let Some(id) = &error.id else { return };
                id
            }
            ServerJsonRpcMessage::Notification(message) => {
                if let ServerNotification::CustomNotification(custom) = &message.notification
                    && let Some(method) = custom.method.strip_prefix(PREFIX)
                    && method != "list_changed"
                    && let Some(id) = custom.get_meta().subscription_id()
                {
                    let binding = self.active.lock().unwrap().get(&id).cloned();
                    if let Some(binding) = binding {
                        binding.receive(method, custom.params.as_ref());
                    }
                }
                return;
            }
            _ => return,
        };
        self.active.lock().unwrap().remove(id);
    }
}

impl Binding {
    fn receive(&self, method: &str, params: Option<&Value>) {
        // Do not wait in the shared reader. Losing a frame would make the
        // following cursor unsafe to persist, so end this stream on overflow.
        if matches!(
            method,
            "active" | "heartbeat" | "event" | "error" | "terminated"
        ) && let Some(params) = params.filter(|p| p.is_object())
            && let Ok(slot) = self.frames.try_reserve()
            && bounded(params, MAX_RESPONSE_BYTES).is_ok()
        {
            slot.send(Frame {
                method: method.to_owned(),
                params: params.clone(),
                received: Instant::now(),
            });
        } else {
            self.stopped.cancel();
        }
    }
}

/// Dropping the request future (including an HTTP disconnect during policy
/// revalidation) retires both our route and the SDK's in-flight request.
struct Registration<'a> {
    streams: &'a Streams,
    id: RequestId,
    stopped: CancellationToken,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.stopped.cancel();
        self.streams.active.lock().unwrap().remove(&self.id);
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Active {
    heartbeat_ms: NonZeroU64,
    truncated: bool,
}

#[derive(Deserialize)]
struct Failure {
    error: ErrorData,
}

fn notification(method: &str, params: Value) -> ServerNotification {
    ServerNotification::CustomNotification(CustomNotification::new(
        format!("{PREFIX}{method}"),
        Some(params),
    ))
}

// The peer's granted interval, including a changed grant after a gap,
// determines liveness. There is no ordinary RPC deadline on a live stream.
fn frame(
    endpoint: &Endpoint<'_>,
    interval: &mut Option<Duration>,
    frame: Frame,
) -> Result<(ServerNotification, bool), ErrorData> {
    let Frame {
        method, mut params, ..
    } = frame;
    let terminal = method == "terminated";
    let position = params.as_object_mut().and_then(|p| p.remove("cursor"));
    let mut output = match method.as_str() {
        "active" => {
            let Active {
                heartbeat_ms,
                truncated,
            } = serde_json::from_value(params).map_err(|_| interrupted())?;
            if interval.is_some() && !truncated {
                return Err(interrupted());
            }
            *interval = Some(Duration::from_millis(heartbeat_ms.get()));
            json!({"truncated":truncated,"heartbeatMs":heartbeat_ms})
        }
        _ if interval.is_none() => return Err(interrupted()),
        "heartbeat" => json!({}),
        "event" => {
            endpoint.occurrence(&mut params)?;
            params
        }
        "error" | "terminated" => {
            let Failure { error } = serde_json::from_value(params).map_err(|_| interrupted())?;
            let message = if terminal {
                "Event stream terminated"
            } else {
                "Event source error"
            };
            json!({"error":{"code":error.code,"message":message}})
        }
        _ => return Err(interrupted()),
    };
    if matches!(method.as_str(), "active" | "heartbeat" | "event") {
        let cursor = match position {
            Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s),
            _ => return Err(interrupted()),
        };
        output["cursor"] = json!(endpoint.cursor(cursor)?);
    }
    bounded(&output, MAX_RESPONSE_BYTES)?;
    Ok((notification(&method, output), terminal))
}

async fn refresh(
    endpoint: &Endpoint<'_>,
    catalog: &subscriptions::EventChanges,
) -> Result<(), ErrorData> {
    endpoint.authorize().await?;
    catalog.check(&endpoint.route).await?;
    let current = super::descriptor(&endpoint.route, &endpoint.original).await?;
    if !current.delivery.iter().any(|m| m == "push") || current.contract()? != endpoint.contract {
        return Err(super::missing());
    }
    Ok(())
}

async fn relay(
    router: &Router<'_>,
    context: &RequestContext<RoleServer>,
    params: Value,
) -> Result<(), ErrorData> {
    let mut endpoint = router.run(endpoint(router, STREAM, params)).await?;
    let catalog = subscriptions::EventChanges::open(&endpoint.route);
    let mut catalog = router.run(catalog).await?;
    if catalog.enabled() {
        // Close the gap between descriptor lookup and the upstream ack.
        router.run(refresh(&endpoint, &catalog)).await?;
    }
    let (frames, mut rx) = mpsc::channel(QUEUE);
    let stopped = CancellationToken::new();
    let mut request = endpoint.request.clone();
    request.extensions.insert(Binding {
        frames,
        stopped: stopped.clone(),
    });
    let options = std::mem::take(&mut endpoint.options);
    let source = &endpoint.route.source;
    let handle = router
        .run(async {
            source
                .peer
                .send_request_with_option(ClientRequest::CustomRequest(request), options)
                .await
                .map_err(upstream)
        })
        .await?;
    let mut pending = PendingRequest(Some(handle));
    let child = Registration {
        streams: &source.events,
        id: pending.0.as_ref().unwrap().id.clone(),
        stopped,
    };
    let mut interval: Option<Duration> = None;
    let mut deadline = Instant::now() + DEADLINE;
    loop {
        // All child notifications are queued before a response from the same
        // transport. Drain in that order even when both are ready at once.
        let incoming = tokio::select! {
            biased;
            _ = child.stopped.cancelled() => return Err(interrupted()),
            _ = tokio::time::sleep_until(deadline) => return Err(interrupted()),
            change = catalog.changed() => {
                change?;
                let check = router.run(refresh(&endpoint, &catalog));
                let status = tokio::time::timeout_at(deadline, check).await.map_err(|_| interrupted())?;
                if let Err(error) = status {
                    let revoked = error.code == super::forbidden().code
                        || error.code == crate::mcp_proxy::denied().code;
                    if interval.is_none() || (!revoked && error.code != super::missing().code) {
                        return Err(error);
                    }
                    let reason = if revoked { super::forbidden() } else { super::missing() };
                    let notice = notification("terminated", json!({"error":reason}));
                    subscriptions::send(context, notice).await?;
                    return Ok(());
                }
                continue;
            }
            Some(frame) = rx.recv() => frame,
            result = &mut pending.0.as_mut().unwrap().rx => {
                pending.0 = None;
                let result = result.map_err(|_| interrupted())?.map_err(upstream)?;
                bounded(&result, MAX_RESPONSE_BYTES)?;
                let result = serde_json::to_value(result).map_err(|_| interrupted())?;
                if interval.is_none() || result["resultType"] != "complete"
                    || result["_meta"]["io.modelcontextprotocol/subscriptionId"] != json!(child.id) {
                    return Err(interrupted());
                }
                return Ok(());
            }
        };
        let active = interval.is_some();
        let received = incoming.received;
        let (delivery_frame, terminal) = frame(&endpoint, &mut interval, incoming)?;
        deadline = received
            .checked_add(interval.unwrap().saturating_mul(3))
            .ok_or_else(interrupted)?;
        let delivery = async {
            let permission = router
                .run(async {
                    endpoint.authorize().await?;
                    catalog.check(&endpoint.route).await?;
                    endpoint.route.approve(STREAM, false).await
                })
                .await;
            if let Err(error) = permission {
                if error.code == super::forbidden().code
                    || error.code == crate::mcp_proxy::denied().code
                {
                    // A revocation before the first confirmation rejects
                    // admission. Only an active stream can be terminated.
                    if !active {
                        return Err(super::forbidden());
                    }
                    subscriptions::send(
                        context,
                        notification("terminated", json!({"error":super::forbidden()})),
                    )
                    .await?;
                    return Ok(true);
                }
                return Err(error);
            }
            subscriptions::send(context, delivery_frame).await?;
            Ok(terminal)
        };
        let done = tokio::select! {
            biased;
            _ = child.stopped.cancelled() => return Err(interrupted()),
            result = tokio::time::timeout_at(deadline, delivery) => result.map_err(|_| interrupted())??,
        };
        if done {
            return Ok(());
        }
    }
}

pub(crate) async fn dispatch(
    router: &Router<'_>,
    request: CustomRequest,
) -> Result<CustomResult, ErrorData> {
    if !router.modern || request.method != STREAM {
        return Err(unavailable());
    }
    let context = router.context.ok_or_else(unavailable)?;
    let params = request.params.ok_or_else(invalid)?;
    if params
        .get("heartbeatMs")
        .is_some_and(|v| !matches!(v.as_u64(), Some(1..)))
    {
        return Err(invalid());
    }
    let _slot = router
        .manager
        .state()
        .listeners
        .try_acquire()
        .map_err(|_| ErrorData::internal_error("MCP proxy listener capacity reached", None))?;
    let shutdown = subscriptions::shutdown(context);
    tokio::select! {
        biased;
        _ = context.ct.cancelled() => return Err(cancelled()),
        _ = shutdown.cancelled() => (),
        result = Box::pin(relay(router, context, params)) => result?,
    }
    subscriptions::complete(context)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(id: i64, binding: Binding) -> ClientJsonRpcMessage {
        let mut custom = CustomRequest::new(STREAM, None);
        custom.extensions.insert(binding);
        ClientJsonRpcMessage::request(
            ClientRequest::CustomRequest(custom),
            NumberOrString::Number(id),
        )
    }

    fn heartbeat(id: i64) -> ServerJsonRpcMessage {
        serde_json::from_value(json!({
            "jsonrpc":"2.0", "method":"notifications/events/heartbeat",
            "params":{"cursor":"next","_meta":{"io.modelcontextprotocol/subscriptionId":id}}
        }))
        .unwrap()
    }

    fn binding() -> (Binding, mpsc::Receiver<Frame>) {
        let (frames, rx) = mpsc::channel(QUEUE);
        (
            Binding {
                frames,
                stopped: CancellationToken::new(),
            },
            rx,
        )
    }

    #[test]
    fn overflow_stops_only_the_affected_request_on_its_own_connection() {
        let left = Streams::default();
        let right = Streams::default();
        let (a, mut rx_a) = binding();
        let (b, mut rx_b) = binding();
        let (c, mut rx_c) = binding();
        left.bind(&request(1, a.clone()));
        left.bind(&request(2, b.clone()));
        right.bind(&request(1, c.clone()));
        for _ in 0..=QUEUE {
            left.receive(&heartbeat(1));
        }
        assert!(a.stopped.is_cancelled());
        assert_eq!(rx_a.len(), QUEUE);
        assert!(!b.stopped.is_cancelled() && !c.stopped.is_cancelled());
        assert!(rx_b.try_recv().is_err() && rx_c.try_recv().is_err());
        left.receive(&heartbeat(2));
        right.receive(&heartbeat(1));
        assert_eq!(rx_a.try_recv().unwrap().method, "heartbeat");
        assert_eq!(rx_b.try_recv().unwrap().params["cursor"], "next");
        assert_eq!(rx_c.try_recv().unwrap().params["cursor"], "next");

        let response = serde_json::from_value(json!({"jsonrpc":"2.0","id":2,"result":{}})).unwrap();
        left.receive(&response);
        left.receive(&heartbeat(2));
        assert!(rx_b.try_recv().is_err());
    }

    #[test]
    fn a_cancelled_request_cannot_reinstall_a_route_while_queued_for_send() {
        let streams = Streams::default();
        let (binding, _rx) = binding();
        let request = request(3, binding.clone());
        drop(Registration {
            streams: &streams,
            id: NumberOrString::Number(3),
            stopped: binding.stopped,
        });
        streams.bind(&request);
        assert!(streams.active.lock().unwrap().is_empty());
    }
}
