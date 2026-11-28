//! Exercise two real session executions over separate Turmoil connections.

use super::{
    Assertion, Model, Op, Outcome, Program, ScenarioEvent, ScenarioHostClient, ScenarioResult,
    blank,
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::json;
use server::engine::{
    Engine, ToolCallRequest,
    fs_mount::SessionMount,
    fs_store::FsStore,
    fs_tree::{TREE_PREFIX, tree_key},
    heap_storage::{HeapStorage, HostBlobStorage},
};
use std::{
    cell::RefCell,
    collections::BTreeSet,
    path::Path,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Barrier, Notify, oneshot},
    time::timeout,
};

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(super) enum Writer {
    First,
    Second,
}

fn branch_models(initial: &Program, writers: &[Program; 2]) -> (Model, [Model; 2]) {
    let mut base = Model::new();
    initial.apply_model(&mut base, 0);
    let branches = writers.each_ref().map(|writer| {
        let mut branch = base.clone();
        writer.apply_model(&mut branch, 0);
        branch
    });
    (base, branches)
}

async fn snapshot_key(model: &Model) -> Result<String, String> {
    let mut mount = SessionMount::empty(FsStore::in_memory());
    for (path, bytes) in model {
        mount
            .write(Path::new(path), bytes)
            .await
            .map_err(|error| error.to_string())?;
    }
    let snapshot = mount.push().await.map_err(|error| error.to_string())?;
    Ok(tree_key(snapshot.as_bytes()))
}

/// Keep both submissions in flight until each reaches snapshot publication.
/// Waiting at the blob boundary keeps the V8 workers free to finish: a waiting
/// blocking worker would stop Tokio's paused clock from auto-advancing.
pub(super) struct PublicationGate {
    root_keys: [String; 2],
    first_put: [AtomicBool; 2],
    requests_ready: Barrier,
    snapshots_ready: Barrier,
    first_published: Notify,
}

impl PublicationGate {
    pub(super) async fn new(initial: &Program, writers: &[Program; 2]) -> Result<Self, String> {
        let (base, branches) = branch_models(initial, writers);
        let base_key = snapshot_key(&base).await?;
        let root_keys = [
            snapshot_key(&branches[0]).await?,
            snapshot_key(&branches[1]).await?,
        ];
        if root_keys.contains(&base_key) || root_keys[0] == root_keys[1] {
            return Err("concurrent writers must produce two distinct changes to the base".into());
        }
        Ok(Self {
            root_keys,
            first_put: [AtomicBool::new(true), AtomicBool::new(true)],
            requests_ready: Barrier::new(2),
            snapshots_ready: Barrier::new(2),
            first_published: Notify::new(),
        })
    }

    pub(super) fn wrap_storage(self: &Arc<Self>, blobs: HostBlobStorage) -> Arc<dyn HeapStorage> {
        Arc::new(GatedStorage {
            blobs,
            gate: self.clone(),
        })
    }

    pub(super) async fn run_js(
        &self,
        engine: &Engine,
        session: String,
        code: String,
        writer: Option<Writer>,
    ) -> Result<String, String> {
        if writer.is_some() {
            timeout(Duration::from_secs(5), self.requests_ready.wait())
                .await
                .map_err(|_| "both clients did not submit a write")?;
        }
        let request = ToolCallRequest {
            name: "run_js".into(),
            arguments_json: json!({"code": code, "wait": true}).to_string(),
            session_id: Some(session.clone()),
            mcp_headers: None,
            host_tools: None,
        };
        let response = timeout(
            Duration::from_secs(32),
            engine.invoke_tool_response(request),
        )
        .await
        .map_err(|_| "session execution timed out")?
        .map_err(|error| error.to_string())?
        .json;
        if response["status"] != "completed" {
            return Err(format!("session run did not complete: {response}"));
        }
        let head = response["fs"]
            .as_str()
            .ok_or("session run returned no filesystem snapshot")?;
        if let Some(writer) = writer {
            let expected = &self.root_keys[writer as usize];
            if expected.strip_prefix(TREE_PREFIX) != Some(head) {
                return Err(format!(
                    "writer returned snapshot {head}, expected {expected}"
                ));
            }
            let history = engine
                .list_session_snapshots(session)
                .await
                .map_err(|error| error.to_string())?;
            if history.last().and_then(|entry| entry.output_fs.as_deref()) != Some(head) {
                return Err(format!(
                    "writer's snapshot {head} was not published to the session log"
                ));
            }
            if matches!(writer, Writer::First) {
                self.first_published.notify_one();
            }
        }
        Ok(head.to_owned())
    }
}

struct GatedStorage {
    blobs: HostBlobStorage,
    gate: Arc<PublicationGate>,
}

#[async_trait]
impl HeapStorage for GatedStorage {
    async fn put(&self, name: &str, bytes: &[u8]) -> Result<(), String> {
        if let Some(writer) = self.gate.root_keys.iter().position(|key| key == name)
            && self.gate.first_put[writer].swap(false, Ordering::Relaxed)
        {
            timeout(Duration::from_secs(5), async {
                self.gate.snapshots_ready.wait().await;
                if writer == 1 {
                    self.gate.first_published.notified().await;
                }
            })
            .await
            .map_err(|_| {
                format!("snapshot publication did not reach the expected interleaving: {name}")
            })?;
        }
        self.blobs.put(name, bytes).await
    }

    async fn get(&self, name: &str) -> Result<Vec<u8>, String> {
        self.blobs.get(name).await
    }
}

struct SessionRace {
    node: String,
    session: String,
    events: RefCell<Vec<ScenarioEvent>>,
}

impl SessionRace {
    async fn write(&self, writer: Writer, code: String) -> Result<String, String> {
        let (op_id, client) = match writer {
            Writer::First => (1, "observer"),
            Writer::Second => (2, "writer"),
        };
        self.events.borrow_mut().push(ScenarioEvent::Invoke {
            at_ms: turmoil::elapsed().as_millis() as u64,
            op_id,
            node: self.node.clone(),
            client: Some(client.into()),
        });
        let result = ScenarioHostClient::new(&self.node)
            .run_session_js(&self.session, code, Some(writer))
            .await;
        let outcome = match &result {
            Ok(head) => Outcome::Acked { head: head.clone() },
            Err(error) => Outcome::Failed {
                error: error.clone(),
            },
        };
        self.events.borrow_mut().push(ScenarioEvent::Respond {
            at_ms: turmoil::elapsed().as_millis() as u64,
            op_id,
            node: self.node.clone(),
            outcome,
        });
        result
    }
}

pub(super) struct SecondClient {
    start: oneshot::Sender<Rc<SessionRace>>,
    response: oneshot::Receiver<Result<String, String>>,
}

impl SecondClient {
    pub(super) fn register(sim: &mut turmoil::Sim<'_>, program: &Program) -> Self {
        let (start, ready) = oneshot::channel::<Rc<SessionRace>>();
        let (done, response) = oneshot::channel();
        let code = program.render_js(0);
        sim.client("writer", async move {
            if let Ok(race) = ready.await {
                let _ = done.send(race.write(Writer::Second, code).await);
            }
            Ok(())
        });
        Self { start, response }
    }

    pub(super) async fn observe(
        self,
        op: &Op,
        node: String,
        events: Vec<ScenarioEvent>,
    ) -> ScenarioResult {
        let Op::ConcurrentSessionWrites {
            session,
            initial,
            writers,
            ..
        } = op
        else {
            unreachable!("the second client belongs to the concurrent session workload");
        };
        let race = Rc::new(SessionRace {
            node,
            session: session.clone(),
            events: RefCell::new(events),
        });
        let mut result = blank(Ok("all assertions passed".into()));
        if let Err(error) = self.run(&race, initial, writers, &mut result).await {
            result.failed.push(error.clone());
            result.status = Err(error);
        }
        result.events = race.events.take();
        result.events.push(ScenarioEvent::Assert {
            at_ms: turmoil::elapsed().as_millis() as u64,
            name: format!("{:?}", Assertion::PublishedSnapshotMatchesModel),
            passed: result.status.is_ok(),
        });
        result
    }

    async fn run(
        self,
        race: &Rc<SessionRace>,
        initial: &Program,
        writers: &[Program; 2],
        result: &mut ScenarioResult,
    ) -> Result<(), String> {
        let observer = ScenarioHostClient::new(&race.node);
        observer
            .run_session_js(&race.session, initial.render_js(0), None)
            .await?;
        self.start
            .send(race.clone())
            .map_err(|_| "second client stopped before the race")?;
        let (first, second) = tokio::join!(
            race.write(Writer::First, writers[0].render_js(0)),
            self.response,
        );
        let heads = [
            first?,
            second.map_err(|_| "second client stopped without a response")??,
        ];
        result.acked = heads.to_vec();
        if heads[0] == heads[1] {
            return Err("writers published the same snapshot".into());
        }

        let (_, models) = branch_models(initial, writers);
        let paths: BTreeSet<_> = models.iter().flat_map(|branch| branch.keys()).collect();
        for (head, branch) in heads.iter().zip(&models) {
            for path in &paths {
                let bytes = observer.read_file(head, path).await?;
                if bytes.as_ref() != branch.get(*path) {
                    return Err(format!(
                        "writer snapshot {head} differs from its branch at {path}"
                    ));
                }
            }
        }

        // Resolve the implicit session snapshot again, through a new run.
        let latest = observer
            .run_session_js(&race.session, "void 0;".into(), None)
            .await?;
        result
            .final_heads
            .insert(race.node.clone(), Some(latest.clone()));
        if latest != heads[1] {
            return Err(format!(
                "next run mounted {latest}, expected the second snapshot {}",
                heads[1]
            ));
        }
        let [_, latest_model] = models;
        result.model = latest_model;
        Ok(())
    }
}
