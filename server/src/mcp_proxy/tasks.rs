//! Remote task handles use the operator's guarded metadata store. Each of
//! 256 slots has a random occupant. A CAS, including the full random ID,
//! prevents both double admission and stale writes after slot reuse.
use super::store::Backend;
use super::*;
use crate::engine::Engine;
use chrono::{DateTime, Utc};
use mcp_metadata_store::Write;
use std::collections::BTreeSet;
use uuid::Uuid;

const TREE: &str = "remote-tasks-v1";
const PREFIX: &str = "remote-";
const RETENTION_MS: u64 = 24 * 60 * 60 * 1000;
const RESERVATION_MS: i64 = 60_000;
pub(crate) fn is_remote(id: &str) -> bool {
    id.starts_with(PREFIX)
}

fn key(id: &str) -> Result<[u8; 1], ErrorData> {
    let uuid =
        Uuid::parse_str(id.strip_prefix(PREFIX).ok_or_else(invalid)?).map_err(|_| invalid())?;
    Ok([uuid.as_bytes()[0]])
}

fn store_error() -> ErrorData {
    ErrorData::internal_error(
        "MCP task store unavailable or changed. Poll to reconcile.",
        None,
    )
}

fn indeterminate() -> ErrorData {
    tracing::error!("Failed to record remote MCP task after dispatch");
    ErrorData::internal_error(
        "Remote tool outcome indeterminate. Do not replay the call.",
        None,
    )
}

fn owner(caller: &Caller) -> String {
    // Handles carry no subject, source information or credentials.
    blake3::hash(&serde_json::to_vec(caller).expect("serializable caller"))
        .to_hex()
        .to_string()
}

#[derive(Serialize, Deserialize)]
struct Record {
    handle: String,
    owner: String,
    alias: String,
    identity: String,
    name: String,
    arguments: Option<JsonObject>,
    expires: i64,
    task: Option<Task>,
    pending: InputRequests,
    answered: BTreeSet<String>,
    cancelled: bool,
}

impl Record {
    fn observe(&mut self, task: &mut Task) -> Result<(), ErrorData> {
        if task.task_id.is_empty() || task.task_id.len() > 4096 {
            return Err(invalid());
        }
        let now = Utc::now().timestamp_millis();
        let created = timestamp(&task.created_at)?;
        let updated = timestamp(&task.last_updated_at)?;
        if updated < created {
            return Err(invalid());
        }
        if let Some(previous) = &self.task {
            if previous.task_id != task.task_id || timestamp(&previous.created_at)? != created {
                return Err(invalid());
            }
            if (previous.status.is_terminal() && previous.status != task.status)
                || updated < timestamp(&previous.last_updated_at)?
            {
                return Err(store_error());
            }
        }
        let ttl = task.ttl_ms.unwrap_or(RETENTION_MS).min(RETENTION_MS);
        self.expires = created
            .saturating_add(ttl as i64)
            .min(now + RETENTION_MS as i64);
        if self.expires <= now || created > now.saturating_add(60_000) {
            return Err(invalid());
        }
        task.ttl_ms = Some((self.expires - created) as u64);
        self.task = Some(task.clone());
        task.task_id.clone_from(&self.handle);
        Ok(())
    }

    async fn write(
        &self,
        store: &Backend,
        previous: Option<Vec<u8>>,
    ) -> Result<Vec<u8>, ErrorData> {
        let bytes = serde_json::to_vec(self).map_err(|_| store_error())?;
        if bytes.len() > 256 * 1024 {
            return Err(store_error());
        }
        let write = Write::new(TREE, key(&self.handle)?, bytes.clone());
        if store
            .compare_and_swap(write, previous, vec![])
            .await
            .map_err(|_| store_error())?
        {
            Ok(bytes)
        } else {
            Err(store_error())
        }
    }
}

fn timestamp(value: &str) -> Result<i64, ErrorData> {
    DateTime::parse_from_rfc3339(value)
        .map(|t| t.timestamp_millis())
        .map_err(|_| invalid())
}

struct Slot {
    store: Backend,
    record: Record,
    bytes: Vec<u8>,
}

impl Slot {
    async fn clear(self) {
        if let Ok(key) = key(&self.record.handle) {
            // Replace only our own occupant. Never delete a concurrent reservation.
            let _ = self
                .store
                .compare_and_swap(Write::new(TREE, key, vec![]), Some(self.bytes), vec![])
                .await;
        }
    }
}

pub(super) struct Reservation(Option<Slot>);

impl Drop for Reservation {
    fn drop(&mut self) {
        if let Some(slot) = self.0.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(slot.clear());
        }
    }
}

pub(super) async fn reserve(
    route: &Route<'_>,
    params: &mut CallToolRequestParams,
) -> Result<Option<Reservation>, ErrorData> {
    let router = route.router;
    if !router.modern
        || !router.caller.can_resume()
        || !router
            .context
            .and_then(|c| c.client_capabilities())
            .is_some_and(|c| c.supports_tasks())
        || !supports(router.manager, route.alias, &route.source.info, "tasks/get")
    {
        return Ok(None);
    }
    let args = json!(params.arguments);
    if route
        .check("tasks/get", Some(&params.name), Some(&args))
        .await
        .is_err()
    {
        return Ok(None);
    }
    let store = router.manager.state().store.backend().await?;
    let now = Utc::now().timestamp_millis();
    // Probe each slot at most once. A random start keeps independent
    // admissions spread out even when the table is nearly full.
    let initial = rand::random::<u8>();
    for offset in 0..=u8::MAX {
        let mut id = Uuid::new_v4().into_bytes();
        id[0] = initial.wrapping_add(offset);
        let handle = format!("{PREFIX}{}", Uuid::from_bytes(id));
        let previous = store
            .get(TREE, &key(&handle)?)
            .await
            .map_err(|_| store_error())?;
        if let Some(bytes) = &previous
            && !bytes.is_empty()
            && serde_json::from_slice::<Record>(bytes)
                .map_err(|_| store_error())?
                .expires
                > now
        {
            continue;
        }
        let record = Record {
            handle,
            owner: owner(&router.caller),
            alias: route.alias.to_owned(),
            identity: route.source.identity.clone(),
            name: params.name.to_string(),
            arguments: params.arguments.clone(),
            expires: now + RESERVATION_MS,
            task: None,
            pending: Default::default(),
            answered: Default::default(),
            cancelled: false,
        };
        let bytes = record.write(store, previous).await?;
        let meta = params.meta.get_or_insert_default();
        let mut caps = meta.client_capabilities().unwrap_or_default();
        caps.extensions
            .get_or_insert_default()
            .insert(TASKS_EXTENSION_ID.to_owned(), JsonObject::new());
        meta.set_client_capabilities(caps);
        return Ok(Some(Reservation(Some(Slot {
            store: store.clone(),
            record,
            bytes,
        }))));
    }
    Err(ErrorData::internal_error(
        "Remote task capacity reached",
        None,
    ))
}

pub(super) async fn release(mut reservation: Option<Reservation>) {
    if let Some(slot) = reservation.as_mut().and_then(|r| r.0.take()) {
        slot.clear().await;
    }
}

pub(super) async fn save(
    mut reservation: Option<Reservation>,
    mut result: CreateTaskResult,
) -> Result<CreateTaskResult, ErrorData> {
    let mut slot = reservation
        .as_mut()
        .and_then(|r| r.0.take())
        .ok_or_else(indeterminate)?;
    slot.record
        .observe(&mut result.task)
        .map_err(|_| indeterminate())?;
    if slot
        .record
        .write(&slot.store, Some(slot.bytes))
        .await
        .is_err()
    {
        // The original reservation is still in storage on a rejected
        // write. Correlate it for operators without logging the handle,
        // upstream task ID, principal or effective arguments.
        let reference = blake3::hash(slot.record.handle.as_bytes())
            .to_hex()
            .to_string();
        tracing::error!(%reference, "Remote task persistence failed after dispatch");
        return Err(ErrorData::internal_error(
            "Remote tool outcome indeterminate. Do not replay the call.",
            Some(json!({"reference":reference})),
        ));
    }
    Ok(CreateTaskResult::new(result.task))
}

enum Action {
    Get,
    Update(InputResponses),
    Cancel,
}

use crate::engine::mcp_client::AuthorizedCall;

struct Access<'a> {
    slot: Slot,
    route: Route<'a>,
    call: AuthorizedCall,
}

/// Admission, delivery and polling always resolve the current owner, source,
/// effective arguments and policy. A notification cannot bypass tasks/get
/// checks by supplying a source task ID in place of the public handle.
async fn resolve<'a>(
    runtime: &Engine,
    router: &'a Router<'_>,
    id: &str,
    method: &'static str,
    watching: bool,
) -> Result<Access<'a>, ErrorData> {
    let manager = router.manager;
    if !router.modern
        || !router.caller.can_resume()
        || !router
            .context
            .and_then(|c| c.client_capabilities())
            .is_some_and(|c| c.supports_tasks())
    {
        return Err(denied());
    }
    let store = manager.state().store.backend().await?;
    let bytes = store
        .get(TREE, &key(id)?)
        .await
        .map_err(|_| store_error())?
        .ok_or_else(invalid)?;
    let record: Record = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if id != record.handle || record.owner != owner(&router.caller) {
        return Err(invalid());
    }
    if record.expires <= Utc::now().timestamp_millis() {
        Slot {
            store: store.clone(),
            record,
            bytes,
        }
        .clear()
        .await;
        return Err(invalid());
    }
    let alias = manager
        .proxy()
        .servers()
        .find(|a| *a == record.alias)
        .ok_or_else(invalid)?;
    let route = router.route(alias, method)?;
    if record.identity != route.source.identity {
        return Err(invalid());
    }
    record.task.as_ref().ok_or_else(invalid)?;
    let args = json!(record.arguments);
    route.check(method, Some(&record.name), Some(&args)).await?;
    let call = tools::prepare(runtime, &route, &record.name, record.arguments.clone()).await?;
    if call.request.arguments != record.arguments {
        return Err(denied());
    }
    manager
        .service_io()
        .check("mcp.call", json!({"server":alias, "tool":record.name}))
        .map_err(|_| denied())?;

    if watching {
        route
            .check(
                "subscriptions/listen",
                None,
                Some(&json!({"taskId": id, "tool":record.name})),
            )
            .await?;
        route.approve("tasks/get", false).await?;
    }
    Ok(Access {
        slot: Slot {
            store: store.clone(),
            record,
            bytes,
        },
        route,
        call,
    })
}

async fn validate(
    runtime: &Engine,
    route: &Route<'_>,
    call: AuthorizedCall,
    slot: Slot,
    mut response: DetailedTask,
) -> Result<DetailedTask, ErrorData> {
    let Slot {
        store,
        bytes,
        mut record,
    } = slot;
    bounded(&response, MAX_RESPONSE_BYTES)?;
    record.observe(&mut response.task)?;
    record.pending.clear();
    match &mut response.payload {
        TaskPayload::InputRequired { input_requests } => {
            input_requests.retain(|key, _| !record.answered.contains(key));
            record.pending = input_requests.clone();
            *input_requests =
                elicitation::task_requests(route, &record.name, input_requests).await?;
        }
        TaskPayload::Completed { result } => {
            let raw = serde_json::from_value(Value::Object(std::mem::take(result)))
                .map_err(|_| invalid())?;
            let checked = tools::finish(runtime, route, call, raw).await?;
            *result = serde_json::to_value(checked)
                .map_err(|_| invalid())?
                .as_object_mut()
                .map(std::mem::take)
                .ok_or_else(invalid)?;
        }
        TaskPayload::Failed { error } => {
            serde_json::from_value::<ErrorData>(Value::Object(error.clone()))
                .map_err(|_| invalid())?;
        }
        TaskPayload::Working | TaskPayload::Cancelled => {}
        _ => return Err(invalid()),
    }
    let updated = serde_json::to_vec(&record).map_err(|_| store_error())?;
    if updated != bytes {
        record.write(&store, Some(bytes)).await?;
    }

    Ok(response)
}

pub(super) async fn watch(
    runtime: &Engine,
    router: &Router<'_>,
    handle: &str,
) -> Result<(String, String), ErrorData> {
    let access = resolve(runtime, router, handle, "tasks/get", true).await?;
    let record = access.slot.record;
    Ok((record.alias, record.task.ok_or_else(invalid)?.task_id))
}

pub(super) async fn notification(
    runtime: &Engine,
    router: &Router<'_>,
    handle: &str,
    task: DetailedTask,
) -> Result<DetailedTask, ErrorData> {
    let Access { slot, route, call } = resolve(runtime, router, handle, "tasks/get", true).await?;
    validate(runtime, &route, call, slot, task).await
}

async fn dispatch(
    runtime: &Engine,
    context: &RequestContext<RoleServer>,
    id: String,
    action: Action,
) -> Result<Option<GetTaskResult>, ErrorData> {
    let manager = runtime.mcp_client_manager().ok_or_else(invalid)?;
    let router = Router::native(&manager, context);
    router
        .run(async {
            let method = match &action {
                Action::Get => "tasks/get",
                Action::Update(_) => "tasks/update",
                Action::Cancel => "tasks/cancel",
            };

            let Access { slot, route, call } =
                resolve(runtime, &router, &id, method, false).await?;
            let task = slot.record.task.as_ref().ok_or_else(invalid)?;
            let source_id = task.task_id.clone();
            let terminal = task.status.is_terminal();
            let peer = &route.source.peer;
            match action {
                Action::Get => {
                    route.approve(method, false).await?;
                    let response = peer
                        .get_task(GetTaskParams::new(source_id))
                        .await
                        .map_err(upstream)?;

                    let task = validate(runtime, &route, call, slot, response.task).await?;
                    Ok(Some(GetTaskResult::new(task)))
                }
                Action::Update(answers) => {
                    let Slot {
                        store,
                        bytes,
                        mut record,
                    } = slot;
                    if terminal {
                        return Ok(None);
                    }
                    bounded(&answers, MAX_REQUEST_BYTES)?;
                    elicitation::task_requests(&route, &record.name, &record.pending).await?;
                    let answers = elicitation::task_responses(&record.pending, answers)?;
                    if answers.is_empty() {
                        return Ok(None);
                    }
                    route.approve(method, false).await?;
                    for key in answers.keys() {
                        record.answered.insert(key.clone());
                        record.pending.remove(key);
                    }
                    // Claim the keys durably before dispatch. An uncertain send
                    // requires reconciliation with tasks/get, never a replay.
                    record.write(&store, Some(bytes)).await?;
                    peer.update_task(UpdateTaskParams::new(source_id, answers))
                        .await
                        .map_err(upstream)?;
                    Ok(None)
                }
                Action::Cancel => {
                    let Slot {
                        store,
                        bytes,
                        mut record,
                    } = slot;
                    if record.cancelled || terminal {
                        return Ok(None);
                    }
                    route.approve(method, false).await?;
                    record.cancelled = true;
                    record.write(&store, Some(bytes)).await?;
                    peer.cancel_task(CancelTaskParams::new(source_id))
                        .await
                        .map_err(upstream)?;
                    Ok(None)
                }
            }
        })
        .await
}

pub(crate) async fn get(
    runtime: &Engine,
    context: &RequestContext<RoleServer>,
    request: GetTaskParams,
) -> Result<GetTaskResult, ErrorData> {
    dispatch(runtime, context, request.task_id, Action::Get)
        .await?
        .ok_or_else(invalid)
}

pub(crate) async fn update(
    runtime: &Engine,
    context: &RequestContext<RoleServer>,
    request: UpdateTaskParams,
) -> Result<(), ErrorData> {
    dispatch(
        runtime,
        context,
        request.task_id,
        Action::Update(request.input_responses),
    )
    .await
    .map(|_| ())
}

pub(crate) async fn cancel(
    runtime: &Engine,
    context: &RequestContext<RoleServer>,
    request: CancelTaskParams,
) -> Result<(), ErrorData> {
    dispatch(runtime, context, request.task_id, Action::Cancel)
        .await
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> Record {
        Record {
            handle: format!("{PREFIX}{}", Uuid::new_v4()),
            owner: "owner".into(),
            alias: "east".into(),
            identity: "source".into(),
            name: "work".into(),
            arguments: None,
            expires: 0,
            task: None,
            pending: Default::default(),
            answered: Default::default(),
            cancelled: false,
        }
    }

    #[test]
    fn task_identity_terminal_state_and_retention_are_checked_on_every_poll() {
        let mut record = record();
        let now = Utc::now();
        let created = (now - chrono::Duration::seconds(10)).to_rfc3339();
        let mut source = Task::new("source-id", TaskStatus::Working, &created, &created);
        let mut response = source.clone();
        record.observe(&mut response).unwrap();
        assert_eq!(response.task_id, record.handle);
        assert_eq!(response.ttl_ms, Some(RETENTION_MS));
        assert_eq!(record.task.as_ref().unwrap().task_id, "source-id");

        source.ttl_ms = Some(1);
        assert!(record.observe(&mut source).is_err());
        source.ttl_ms = Some(120_000);
        source.status = TaskStatus::Completed;
        source.last_updated_at = now.to_rfc3339();
        record.observe(&mut source.clone()).unwrap();
        assert_eq!(record.expires, timestamp(&created).unwrap() + 120_000);
        let mut wrong_id = source.clone();
        wrong_id.task_id = "other".into();
        assert!(record.observe(&mut wrong_id).is_err());
        let mut stale = source.clone();
        stale.last_updated_at = created;
        assert!(record.observe(&mut stale).is_err());
        source.status = TaskStatus::Working;
        assert!(record.observe(&mut source).is_err());
        assert_eq!(record.task.unwrap().status, TaskStatus::Completed);
    }

    #[tokio::test]
    async fn a_late_task_writer_cannot_erase_a_reused_slot() {
        let directory = tempfile::tempdir().unwrap();
        let store: Backend = std::sync::Arc::new(
            mcp_metadata_store::SqliteStore::open(directory.path().join("db"), "tasks").unwrap(),
        );
        let mut first = record();
        let bytes = first.write(&store, None).await.unwrap();
        let mut next = record();
        let slot = key(&first.handle).unwrap();
        let mut new_id = Uuid::new_v4().into_bytes();
        new_id[0] = slot[0];
        next.handle = format!("{PREFIX}{}", Uuid::from_bytes(new_id));
        let replacement = next.write(&store, Some(bytes.clone())).await.unwrap();
        first.cancelled = true;
        assert!(first.write(&store, Some(bytes.clone())).await.is_err());
        let slot_state = Slot {
            store: store.clone(),
            record: first,
            bytes,
        };
        let handle = slot_state.record.handle.clone();
        let now = Utc::now().to_rfc3339();
        let result = CreateTaskResult::new(Task::new("source-id", TaskStatus::Working, &now, &now));
        let error = save(Some(Reservation(Some(slot_state))), result)
            .await
            .unwrap_err();
        assert!(error.message.contains("indeterminate"));
        let data = error.data.unwrap();
        assert_eq!(
            data["reference"],
            blake3::hash(handle.as_bytes()).to_hex().to_string()
        );
        assert!(!data.to_string().contains("source-id"));
        assert_eq!(store.get(TREE, &slot).await.unwrap(), Some(replacement));
    }
}
