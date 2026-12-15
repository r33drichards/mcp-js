//! A short delivery lease acquired by CAS prevents two replicas from
//! initiating the same attempt. A crash leaves the head in place. A retry
//! gets a fresh signature and preserves the original delivery ID.
use super::*;

pub(super) async fn run(
    manager: Arc<McpClientManager>,
    g: Arc<Gateway>,
    shutdown: CancellationToken,
) {
    // On restart, recover outstanding messages immediately. With no work,
    // back off metadata scans. Local producers wake us on registration and
    // enqueue, and a bounded poll covers changes made on another replica.
    let mut delay = Duration::ZERO;
    loop {
        tokio::select! {
            biased;
            _=shutdown.cancelled()=>return,
            _=g.wake.notified()=>{},
            _=tokio::time::sleep(delay)=>{},
        }
        tokio::select! {
            _=shutdown.cancelled()=>return,
            result = sweep(&manager,&g) => {
                delay = result.unwrap_or(Duration::from_secs(5));
            }
        }
    }
}
async fn sweep(manager: &McpClientManager, g: &Gateway) -> Result<Duration, ErrorData> {
    let store = manager.state().store.backend().await?;
    let rows = storage::rows(store, g).await?;
    let mut next = now() + 5_000;
    for mut row in rows {
        let Some(sub) = row.sub.as_ref() else {
            continue;
        };
        if sub.busy_until > now() {
            next = next.min(sub.busy_until);
            continue;
        }
        let Ok(_guard) = g.control.try_lock() else {
            next = next.min(now() + 250);
            continue;
        };
        // tick may reload state after a concurrent receiver write. Make
        // another pass promptly after dispatch or renewal.
        next = next.min(now() + 2_000).min(sub.expires).min(sub.renew);
        if !sub.suspended
            && let Some(head) = sub.queue.front()
        {
            next = next.min(head.due);
        }
        let _ =
            tokio::time::timeout(Duration::from_secs(20), tick(manager, g, store, &mut row)).await;
    }
    Ok(Duration::from_millis(
        (next - now()).clamp(100, 5_000) as u64
    ))
}

pub(super) async fn cleanup(
    store: &Backend,
    g: &Gateway,
    route: &Route<'_>,
    row: &mut Row,
) -> Result<(), ErrorData> {
    let sub = row.sub.as_mut().ok_or_else(not_found)?;
    if sub.phase != Phase::Closing {
        return Err(busy());
    }
    sub.busy_until = now() + RESERVATION;
    row.commit(store, g).await?;
    let sub = row.sub.as_mut().unwrap();
    let reply = sub.source::<Value>(route, false, None).await;
    if reply.is_ok()
        || reply.as_ref().is_err_and(|e| e.code == ErrorCode(-32023))
        || sub.expires + MAX_TTL <= now()
    {
        row.sub = None;
    } else {
        sub.retry_cleanup = sub.retry_cleanup.saturating_add(1);
        sub.busy_until = now() + 1000 * (1 << sub.retry_cleanup.min(8));
    }
    row.commit(store, g).await
}

async fn tick(
    manager: &McpClientManager,
    g: &Gateway,
    store: &Backend,
    row: &mut Row,
) -> Result<(), ErrorData> {
    let sub = row.sub.as_mut().ok_or_else(not_found)?;
    let router = sub.router(manager);
    let Ok(route) = router.route(&g.alias, SUBSCRIBE) else {
        if sub.expires <= now() {
            row.sub = None;
            row.commit(store, g).await?;
        }
        return Ok(());
    };
    if sub.identity != route.source.identity {
        // A replacement must never receive an old unsubscribe or payload.
        row.sub = None;
        return row.commit(store, g).await;
    }
    if matches!(sub.phase, Phase::Registering | Phase::Closing) || sub.expires <= now() {
        sub.close();
        return cleanup(store, g, &route, row).await;
    }
    let mut reason = None;
    if sub.permitted(&route).await.is_err() {
        reason = Some(-32024);
    } else if sub.phase == Phase::Active && (sub.check_descriptor <= now()) {
        // Check the live contract even on a quiet channel. A transport
        // failure cannot authorize delivery under a possibly stale schema.
        match descriptor(&route, sub.original()).await {
            Ok(event)
                if event.delivery.iter().any(|v| v == "webhook")
                    && event.input_schema == sub.input_schema
                    && event.payload_schema == sub.payload_schema =>
            {
                sub.check_descriptor = now() + 30_000;
                row.commit(store, g).await?;
                return Ok(());
            }
            Ok(_) => reason = Some(-32023),
            Err(e) if matches!(e.code.0, -32023 | -32024 | -32026) => reason = Some(e.code.0),
            Err(_) => return Ok(()),
        }
    }
    if let Some(code) = reason {
        // Revocation forbids further event delivery. A generic control frame
        // is permitted only if the delivery grant itself remains active.
        let allowed = sub.allow(&route, DELIVERY).await.is_ok()
            && route.approve(DELIVERY, false).await.is_ok();
        sub.close();
        sub.busy_until = now() + RESERVATION;
        row.commit(store, g).await?;
        if allowed {
            let message = Message::new(
                json!({"type":"terminated","error":{"code":code,"message":"Event subscription terminated"}}),
            );
            let _ = transport::post(
                manager,
                g,
                row.sub.as_ref().ok_or_else(busy)?,
                &message,
                None,
            )
            .await;
        }
        return cleanup(store, g, &route, row).await;
    }
    let sub = row.sub.as_mut().ok_or_else(busy)?;
    if sub.phase == Phase::Active && sub.renew <= now() {
        sub.busy_until = now() + RESERVATION;
        row.commit(store, g).await?;
        let sub = row.sub.as_ref().unwrap();
        let positions = Positions::new(&route, sub.original(), &sub.args).await?;
        let raw = sub.safe.as_deref().map(|c| positions.open(c)).transpose()?;
        let result = sub.source::<Granted>(&route, true, raw).await;
        let mut latest = Row::load(store, g, &row.key).await?;
        let current = latest
            .sub
            .as_mut()
            .filter(|s| s.receiver == sub.receiver)
            .ok_or_else(busy)?;
        current.busy_until = 0;
        match result {
            Ok(granted) => {
                current.accept(&granted)?;
                let cursor = serde_json::from_value::<Option<String>>(granted.cursor)
                    .map_err(|_| malformed())?
                    .map(|v| positions.seal(v))
                    .transpose()?;
                if granted.truncated {
                    if current.queue.len() >= MAX_QUEUE {
                        return Err(exhausted("webhookQueue", MAX_QUEUE as u64));
                    }
                    current
                        .queue
                        .push_back(Message::new(json!({"type":"gap","cursor":cursor})));
                } else if current.queue.is_empty() {
                    // Keep a quiet subscription inside the source's replay
                    // window without advancing beyond pending deliveries.
                    current.safe = cursor;
                }
            }
            Err(e) if matches!(e.code.0, -32023 | -32024 | -32026) => {
                current.phase = Phase::Terminating;
                current.queue.clear();
                current.queue.push_back(Message::new(json!({"type":"terminated","error":{"code":e.code,"message":"Event subscription terminated"}})));
            }
            Err(_) => current.renew = now() + 2000,
        }
        return latest.commit(store, g).await;
    }
    if sub.suspended || sub.queue.front().is_none_or(|m| m.due > now()) {
        return Ok(());
    }
    if sub
        .previous
        .as_ref()
        .is_some_and(|(_, until)| *until <= now())
    {
        sub.previous = None;
    }
    sub.busy_until = now() + RESERVATION;
    row.commit(store, g).await?;
    let sub = row.sub.as_ref().unwrap();
    let head = sub.queue.front().ok_or_else(busy)?;
    let result = transport::post(manager, g, sub, head, None).await;
    for _ in 0..8 {
        let mut latest = Row::load(store, g, &row.key).await?;
        let live = latest
            .sub
            .as_mut()
            .filter(|v| v.receiver == sub.receiver)
            .ok_or_else(busy)?;
        let msg = live
            .queue
            .front_mut()
            .filter(|m| m.id == head.id)
            .ok_or_else(busy)?;
        live.busy_until = 0;
        match &result {
            Ok(()) => {
                live.last_delivery = Some(now());
                live.failed_since = None;
                live.error = None;
                if let Some(cursor) = msg.body.get("cursor") {
                    live.safe = cursor.as_str().map(str::to_owned);
                }
                let terminal = msg.body["type"] == "terminated";
                live.queue.pop_front();
                if terminal {
                    latest.sub = None;
                }
            }
            Err(failure) => {
                msg.attempts += 1;
                live.failed_since.get_or_insert_with(now);
                live.error = Some(failure.reason.into());
                if !failure.retry {
                    if msg.body["type"] == "terminated" {
                        latest.sub = None;
                    } else {
                        live.queue.pop_front();
                    }
                } else if msg.attempts >= 5 {
                    live.suspended = true;
                } else {
                    msg.due = now() + 1000 * (1 << (msg.attempts - 1));
                }
            }
        }
        if latest.save(store, g).await? {
            if latest
                .sub
                .as_ref()
                .is_some_and(|v| v.queue.front().is_some_and(|m| m.due <= now()) && !v.suspended)
            {
                g.wake.notify_one();
            }
            return Ok(());
        }
    }
    Err(busy())
}
