use crate::Result;
use chrono::{DateTime, Duration, Utc};
use chrono_tz::Tz;
use croner::{
    Cron,
    parser::{CronParser, Seconds, Year},
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path};

pub type Time = DateTime<Utc>;
pub type ScheduleId = u64;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum MissedRuns {
    #[default]
    Skip,
    RunOnce,
    CatchUp { cap: usize },
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub enum Overlap {
    #[default]
    Skip,
    Queue,
    Concurrent,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Retry {
    pub max_retries: u32,
    pub delay_seconds: u32,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Policy {
    pub missed: MissedRuns,
    pub overlap: Overlap,
    pub retry: Retry,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Limits {
    pub schedules: usize,
    pub records: usize,
    pub outstanding: usize,
    pub running: usize,
    pub grace_seconds: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            schedules: 64,
            records: 4096,
            outstanding: 128,
            running: 16,
            grace_seconds: 5,
        }
    }
}

impl Limits {
    fn validate(&self) -> Result<()> {
        if self.schedules == 0
            || self.schedules > 1024
            || self.records == 0
            || self.records > 65536
            || self.outstanding == 0
            || self.outstanding > self.records
            || self.running == 0
            || self.running > self.outstanding
            || self.grace_seconds >= 60
        {
            return Err("invalid scheduler limits".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Definition {
    pub name: Option<String>,
    pub code: String,
    pub cron: String,
    pub timezone: String,
    pub policy: Policy,
}

impl Definition {
    fn parsed(&self) -> Result<(Cron, Tz)> {
        if self.code.len() > 65536
            || self.name.as_ref().is_some_and(|n| n.len() > 128)
            || self.cron.len() > 256
            || self.timezone.len() > 128
        {
            return Err("schedule payload exceeds size limit".into());
        }
        if self.cron.split_whitespace().count() != 5
            || !self
                .cron
                .chars()
                .all(|c| c.is_ascii_digit() || c.is_ascii_whitespace() || "*,-/".contains(c))
        {
            return Err("expected numeric five-field cron (* , - / supported)".into());
        }
        let cron = CronParser::builder()
            .seconds(Seconds::Disallowed)
            .year(Year::Disallowed)
            .build()
            .parse(&self.cron)
            .map_err(|e| e.to_string())?;
        let tz = self.timezone.parse::<Tz>().map_err(|e| e.to_string())?;
        if self.policy.retry.max_retries > 100 || self.policy.retry.delay_seconds > 86400 {
            return Err("retry limit exceeds 100 retries or 86400 seconds".into());
        }
        Ok((cron, tz))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Schedule {
    pub id: ScheduleId,
    pub definition: Definition,
    pub enabled: bool,
    pub deleted: bool,
    pub next_due: Option<Time>,
    pub rejected: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub enum Status {
    Pending { attempt: u32, ready_at: Time },
    Running { attempt: u32 },
    Cancelling { attempt: u32 },
    Cancelled { attempt: u32 },
    Succeeded { attempt: u32 },
    Failed { attempt: u32, detail: String },
    Unknown { attempt: u32, detail: String },
    Abandoned { attempt: u32, detail: String },
}

impl Status {
    fn terminal(&self) -> bool {
        matches!(
            self,
            Self::Succeeded { .. }
                | Self::Failed { .. }
                | Self::Abandoned { .. }
                | Self::Cancelled { .. }
        )
    }
    fn active(&self) -> bool {
        matches!(
            self,
            Self::Running { .. } | Self::Unknown { .. } | Self::Cancelling { .. }
        )
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Occurrence {
    pub id: u64,
    pub schedule_id: ScheduleId,
    pub due_at: Time,
    pub status: Status,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invocation {
    pub occurrence_id: u64,
    pub schedule_id: ScheduleId,
    pub due_at: Time,
    pub attempt: u32,
    pub code: String,
}

#[derive(Clone, Debug)]
pub enum Outcome {
    Succeeded,
    Cancelled,
    Failed(String),
    Unknown(String),
}

#[derive(Clone, Serialize, Deserialize)]
struct State {
    version: u32,
    limits: Limits,
    next_id: u64,
    watermark: Option<Time>,
    schedules: BTreeMap<ScheduleId, Schedule>,
    occurrences: BTreeMap<u64, Occurrence>,
}

pub struct Core {
    db: Option<sled::Db>,
    tree: Option<sled::Tree>,
    persisted: Option<sled::IVec>,
    state: State,
    poisoned: bool,
    pub(crate) runner_active: bool,
    #[cfg(test)]
    fail_after_insert: bool,
    #[cfg(test)]
    fail_before_insert: bool,
}

fn next(cron: &Cron, tz: Tz, after: Time) -> Result<Time> {
    cron.find_next_occurrence(&after.with_timezone(&tz), false)
        .map(|t| t.with_timezone(&Utc))
        .map_err(|e| e.to_string())
}

fn detail(s: String) -> String {
    s.chars().take(1024).collect()
}

impl Core {
    pub fn open(path: impl AsRef<Path>, limits: Limits) -> Result<Self> {
        Self::from_config(
            sled::Config::default().path(path).flush_every_ms(None),
            limits,
        )
    }

    pub fn from_config(config: sled::Config, limits: Limits) -> Result<Self> {
        limits.validate()?;
        if config.get_path().join("state.sqlite3").exists() {
            return Err("old SQLite comparison store requires explicit migration; refusing an empty sled replacement".into());
        }
        let db = config
            .open()
            .map_err(|e| format!("Failed to open sled db: {e}"))?;
        let tree = db.open_tree("scheduler_state").map_err(|e| e.to_string())?;
        let bytes = tree.get(b"state").map_err(|e| e.to_string())?;
        let persisted = bytes.clone();
        let state = match bytes {
            Some(bytes) => serde_json::from_slice::<State>(&bytes).map_err(|e| e.to_string())?,
            None => State {
                version: 1,
                limits: limits.clone(),
                next_id: 1,
                watermark: None,
                schedules: BTreeMap::new(),
                occurrences: BTreeMap::new(),
            },
        };
        if state.version != 1 {
            return Err("unsupported store version".into());
        }
        if serde_json::to_value(&state.limits).unwrap() != serde_json::to_value(&limits).unwrap() {
            return Err("store limits differ; use its original limits".into());
        }
        let mut core = Self {
            db: Some(db),
            tree: Some(tree),
            persisted,
            state,
            poisoned: false,
            runner_active: false,
            #[cfg(test)]
            fail_after_insert: false,
            #[cfg(test)]
            fail_before_insert: false,
        };
        let mut state = core.state.clone();
        for occurrence in state.occurrences.values_mut() {
            if let Status::Running { attempt } = occurrence.status {
                occurrence.status = Status::Unknown {
                    attempt,
                    detail: "interrupted before durable completion".into(),
                };
            }
        }
        core.commit(state)?;
        Ok(core)
    }

    pub fn from_checkpoint(
        checkpoint: Option<&str>,
        limits: Limits,
        recover: bool,
    ) -> Result<Self> {
        limits.validate()?;
        let mut core = Self {
            db: None,
            tree: None,
            persisted: None,
            state: State {
                version: 1,
                limits: limits.clone(),
                next_id: 1,
                watermark: None,
                schedules: BTreeMap::new(),
                occurrences: BTreeMap::new(),
            },
            poisoned: false,
            runner_active: false,
            #[cfg(test)]
            fail_after_insert: false,
            #[cfg(test)]
            fail_before_insert: false,
        };
        if let Some(checkpoint) = checkpoint {
            let state: State = serde_json::from_str(checkpoint).map_err(|e| e.to_string())?;
            if state.version != 1
                || serde_json::to_value(&state.limits).unwrap()
                    != serde_json::to_value(&limits).unwrap()
            {
                return Err("checkpoint version or limits mismatch".into());
            }
            core.commit(state)?;
        }
        if recover {
            core.interrupt_running()?;
        }
        Ok(core)
    }

    pub fn checkpoint(&self) -> Result<String> {
        if self.poisoned {
            return Err("store poisoned".into());
        }
        serde_json::to_string(&self.state).map_err(|e| e.to_string())
    }

    pub(crate) fn interrupt_running(&mut self) -> Result<()> {
        let mut state = self.state.clone();
        for occurrence in state.occurrences.values_mut() {
            if let Status::Running { attempt } = occurrence.status {
                occurrence.status = Status::Unknown {
                    attempt,
                    detail: "runner interrupted before durable completion".into(),
                };
            }
        }
        self.commit(state)
    }

    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }

    fn commit(&mut self, state: State) -> Result<()> {
        if self.poisoned {
            return Err("store is poisoned; reopen before continuing".into());
        }
        if self.db.is_none() {
            self.state = state;
            return Ok(());
        }
        let bytes = serde_json::to_vec(&state).map_err(|e| e.to_string())?;
        #[cfg(test)]
        if self.fail_before_insert {
            self.poisoned = true;
            return Err("injected storage write failure".into());
        }
        let write = self.tree.as_ref().expect("durable tree").compare_and_swap(
            b"state",
            self.persisted.as_deref(),
            Some(bytes.as_slice()),
        );
        match write {
            Ok(Ok(())) => (),
            Ok(Err(_)) => {
                self.poisoned = true;
                return Err(
                    "scheduler state changed outside this owner; reopen before continuing".into(),
                );
            }
            Err(e) => {
                self.poisoned = true;
                return Err(format!(
                    "sled write failed; no further dispatch permitted: {e}"
                ));
            }
        }
        #[cfg(test)]
        if self.fail_after_insert {
            self.poisoned = true;
            return Err("injected flush failure after atomic write".into());
        }
        if let Err(e) = self.db.as_ref().expect("durable database").flush() {
            self.poisoned = true;
            return Err(format!(
                "sled flush failed; no further dispatch permitted: {e}"
            ));
        }
        self.persisted = Some(bytes.into());
        self.state = state;
        Ok(())
    }

    pub fn schedules(&self) -> Vec<Schedule> {
        self.state
            .schedules
            .values()
            .filter(|s| !s.deleted)
            .cloned()
            .collect()
    }
    pub fn occurrences(&self) -> Vec<Occurrence> {
        self.state.occurrences.values().cloned().collect()
    }
    pub fn definition(&self, id: ScheduleId) -> Option<&Definition> {
        self.state.schedules.get(&id).map(|s| &s.definition)
    }
    pub fn reject_unadmitted(&mut self, id: u64, attempt: u32) -> Result<()> {
        let mut state = self.state.clone();
        let occurrence = state.occurrences.get_mut(&id).ok_or("unknown occurrence")?;
        occurrence.status = match occurrence.status {
            Status::Running { attempt: a } | Status::Unknown { attempt: a, .. } if a == attempt => {
                Status::Failed {
                    attempt,
                    detail: "quorum confirmed attempt was never admitted".into(),
                }
            }
            Status::Cancelling { attempt: a } if a == attempt => Status::Cancelled { attempt },
            _ => return Err("no matching unresolved attempt".into()),
        };
        self.commit(state)
    }
    pub fn limits(&self) -> &Limits {
        &self.state.limits
    }

    pub fn create(&mut self, definition: Definition, now: Time) -> Result<ScheduleId> {
        let (cron, tz) = definition.parsed()?;
        if self.state.watermark.is_some_and(|w| now < w) {
            return Err("creation precedes observed clock".into());
        }
        if let MissedRuns::CatchUp { cap } = definition.policy.missed
            && (cap == 0 || cap > self.state.limits.outstanding)
        {
            return Err("catch-up cap exceeds outstanding limit or is zero".into());
        }
        if self.state.schedules.len() >= self.state.limits.schedules {
            return Err("schedule limit reached (includes tombstones)".into());
        }
        let due = next(&cron, tz, now)?;
        let mut state = self.state.clone();
        let id = state.next_id;
        state.next_id = id.checked_add(1).ok_or("identity exhausted")?;
        state.schedules.insert(
            id,
            Schedule {
                id,
                definition,
                enabled: true,
                deleted: false,
                next_due: Some(due),
                rejected: 0,
            },
        );
        self.commit(state)?;
        Ok(id)
    }

    pub fn disable(&mut self, id: ScheduleId) -> Result<()> {
        self.stop_schedule(id, false)
    }

    pub fn request_cancel(&mut self, id: u64) -> Result<()> {
        let mut state = self.state.clone();
        let occurrence = state.occurrences.get_mut(&id).ok_or("unknown occurrence")?;
        occurrence.status = match occurrence.status {
            Status::Pending { attempt, .. } => Status::Cancelled { attempt },
            Status::Running { attempt } | Status::Unknown { attempt, .. } => {
                Status::Cancelling { attempt }
            }
            _ => return Ok(()),
        };
        self.commit(state)
    }
    pub fn delete(&mut self, id: ScheduleId) -> Result<()> {
        self.stop_schedule(id, true)
    }
    fn stop_schedule(&mut self, id: ScheduleId, delete: bool) -> Result<()> {
        let mut state = self.state.clone();
        let schedule = state.schedules.get_mut(&id).ok_or("unknown schedule")?;
        schedule.enabled = false;
        schedule.deleted |= delete;
        self.commit(state)
    }

    pub fn observe(&mut self, now: Time) -> Result<()> {
        if self.poisoned {
            return Err("store is poisoned".into());
        }
        if self.state.watermark.is_some_and(|w| now <= w) {
            return Ok(());
        }
        let mut state = self.state.clone();
        let ids: Vec<_> = state.schedules.keys().copied().collect();
        for id in ids {
            let schedule = state.schedules[&id].clone();
            let Some(first) = schedule.next_due.filter(|due| *due <= now) else {
                continue;
            };
            let (cron, tz) = schedule.definition.parsed()?;
            state.schedules.get_mut(&id).unwrap().next_due = Some(next(&cron, tz, now)?);
            if !schedule.enabled {
                continue;
            }
            let cap = match schedule.definition.policy.missed {
                MissedRuns::CatchUp { cap } => cap,
                _ => 1,
            };
            let mut cursor = now.with_timezone(&tz);
            let mut selected = Vec::new();
            for n in 0..cap {
                let due = cron
                    .find_previous_occurrence(&cursor, n == 0)
                    .map_err(|e| e.to_string())?;
                let utc = due.with_timezone(&Utc);
                if utc < first {
                    break;
                }
                if schedule.definition.policy.missed == MissedRuns::Skip
                    && now.signed_duration_since(utc)
                        > Duration::seconds(state.limits.grace_seconds.into())
                {
                    break;
                }
                selected.push(utc);
                cursor = due;
            }
            selected.reverse();
            for due in selected {
                let occupied = state
                    .occurrences
                    .values()
                    .any(|o| o.schedule_id == id && !o.status.terminal());
                let outstanding = state
                    .occurrences
                    .values()
                    .filter(|o| !o.status.terminal())
                    .count();
                if (schedule.definition.policy.overlap == Overlap::Skip && occupied)
                    || outstanding >= state.limits.outstanding
                {
                    let schedule = state.schedules.get_mut(&id).unwrap();
                    schedule.rejected = schedule.rejected.saturating_add(1);
                    continue;
                }
                if state.occurrences.len() >= state.limits.records {
                    let old = state
                        .occurrences
                        .iter()
                        .find(|(_, o)| o.status.terminal())
                        .map(|(id, _)| *id);
                    if let Some(old) = old {
                        state.occurrences.remove(&old);
                    } else {
                        let schedule = state.schedules.get_mut(&id).unwrap();
                        schedule.rejected = schedule.rejected.saturating_add(1);
                        continue;
                    }
                }
                let occurrence_id = state.next_id;
                state.next_id = occurrence_id.checked_add(1).ok_or("identity exhausted")?;
                state.occurrences.insert(
                    occurrence_id,
                    Occurrence {
                        id: occurrence_id,
                        schedule_id: id,
                        due_at: due,
                        status: Status::Pending {
                            attempt: 1,
                            ready_at: now,
                        },
                    },
                );
            }
        }
        state.watermark = Some(now);
        self.commit(state)
    }

    pub fn claim(&mut self, now: Time) -> Result<Option<Invocation>> {
        if self.poisoned {
            return Err("store is poisoned".into());
        }
        if self
            .state
            .occurrences
            .values()
            .filter(|o| o.status.active())
            .count()
            >= self.state.limits.running
        {
            return Ok(None);
        }
        let candidate = self.state.occurrences.values().find_map(|o| {
            let Status::Pending { attempt, ready_at } = o.status else {
                return None;
            };
            if ready_at > now {
                return None;
            }
            let schedule = &self.state.schedules[&o.schedule_id];
            if schedule.definition.policy.overlap != Overlap::Concurrent {
                let blocked = self.state.occurrences.values().any(|other| {
                    other.schedule_id == o.schedule_id
                        && other.id != o.id
                        && !other.status.terminal()
                        && (other.status.active() || other.id < o.id)
                });
                if blocked {
                    return None;
                }
            }
            Some((o.id, attempt))
        });
        let Some((id, attempt)) = candidate else {
            return Ok(None);
        };
        let mut state = self.state.clone();
        let occurrence = state.occurrences.get_mut(&id).unwrap();
        occurrence.status = Status::Running { attempt };
        let invocation = Invocation {
            occurrence_id: id,
            schedule_id: occurrence.schedule_id,
            due_at: occurrence.due_at,
            attempt,
            code: state.schedules[&occurrence.schedule_id]
                .definition
                .code
                .clone(),
        };
        self.commit(state)?;
        Ok(Some(invocation))
    }

    pub fn finish(&mut self, invocation: &Invocation, outcome: Outcome, now: Time) -> Result<()> {
        let mut state = self.state.clone();
        let occurrence = state
            .occurrences
            .get_mut(&invocation.occurrence_id)
            .ok_or("unknown occurrence")?;
        if occurrence.schedule_id != invocation.schedule_id
            || occurrence.due_at != invocation.due_at
            || !matches!(occurrence.status,
                Status::Running { attempt } | Status::Cancelling { attempt }
                if attempt == invocation.attempt)
        {
            return Err("stale or mismatched execution completion".into());
        }
        let attempt = invocation.attempt;
        let cancelling = matches!(occurrence.status, Status::Cancelling { .. });
        let retry = &state.schedules[&occurrence.schedule_id]
            .definition
            .policy
            .retry;
        occurrence.status = match outcome {
            Outcome::Succeeded => Status::Succeeded { attempt },
            Outcome::Cancelled => Status::Cancelled { attempt },
            Outcome::Failed(_) if !cancelling && attempt <= retry.max_retries => Status::Pending {
                attempt: attempt + 1,
                ready_at: now
                    .checked_add_signed(Duration::seconds(retry.delay_seconds.into()))
                    .ok_or("retry time overflow")?,
            },
            Outcome::Failed(message) => Status::Failed {
                attempt,
                detail: detail(message),
            },
            Outcome::Unknown(_) if cancelling => Status::Cancelling { attempt },
            Outcome::Unknown(message) => Status::Unknown {
                attempt,
                detail: detail(message),
            },
        };
        self.commit(state)
    }

    pub fn acknowledge_stopped(&mut self, id: u64) -> Result<()> {
        let mut state = self.state.clone();
        let occurrence = state.occurrences.get_mut(&id).ok_or("unknown occurrence")?;
        let (Status::Unknown { attempt, .. } | Status::Cancelling { attempt }) = occurrence.status
        else {
            return Err("occurrence is not unknown or cancelling".into());
        };
        occurrence.status = Status::Abandoned {
            attempt,
            detail: "operator attested stopped; outcome unresolved".into(),
        };
        self.commit(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn config_constructor_preserves_other_named_trees() {
        let dir = tempfile::tempdir().unwrap();
        let config = sled::Config::default()
            .path(dir.path())
            .flush_every_ms(None);
        let core = Core::from_config(config, Limits::default()).unwrap();
        let other = core
            .db
            .as_ref()
            .unwrap()
            .open_tree("session_log_fixture")
            .unwrap();
        other.insert(b"entry", b"existing state").unwrap();
        core.db.as_ref().unwrap().flush().unwrap();
        assert!(core.tree.as_ref().unwrap().get(b"state").unwrap().is_some());
        drop(other);
        drop(core);
        let core = reopen(dir.path());
        assert_eq!(
            core.db
                .as_ref()
                .unwrap()
                .open_tree("session_log_fixture")
                .unwrap()
                .get(b"entry")
                .unwrap()
                .unwrap()
                .as_ref(),
            b"existing state"
        );
    }

    #[test]
    fn unexpected_state_writer_cannot_be_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let mut core = reopen(dir.path());
        let mut other = core.state.clone();
        other.next_id = 100;
        let bytes = serde_json::to_vec(&other).unwrap();
        core.tree
            .as_ref()
            .unwrap()
            .insert(b"state", bytes.clone())
            .unwrap();
        assert!(
            core.observe(DateTime::from_timestamp(1_767_225_600, 0).unwrap())
                .is_err()
        );
        assert!(core.is_poisoned());
        assert_eq!(
            core.tree
                .as_ref()
                .unwrap()
                .get(b"state")
                .unwrap()
                .unwrap()
                .as_ref(),
            bytes
        );
    }

    #[test]
    fn old_prototype_store_is_not_silently_replaced() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("state.sqlite3"), b"old prototype").unwrap();
        assert!(Core::open(dir.path(), Limits::default()).is_err());
        assert!(!dir.path().join("db").exists());
    }
    fn reopen(path: &Path) -> Core {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match Core::open(path, Limits::default()) {
                Ok(core) => return core,
                Err(error)
                    if error.contains("could not acquire lock")
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Err(error) => panic!("reopen failed: {error}"),
            }
        }
    }
    #[test]
    fn failed_write_prevents_dispatch_and_poisons_instance() {
        let dir = tempfile::tempdir().unwrap();
        let mut core = reopen(dir.path());
        let now = DateTime::from_timestamp(1_767_225_600, 0).unwrap();
        core.create(
            Definition {
                name: None,
                code: "payload".into(),
                cron: "* * * * *".into(),
                timezone: "UTC".into(),
                policy: Policy::default(),
            },
            now,
        )
        .unwrap();
        core.observe(now + Duration::minutes(1)).unwrap();
        core.fail_before_insert = true;
        assert!(core.claim(now + Duration::minutes(1)).is_err());
        assert!(core.is_poisoned());
        assert!(core.claim(now + Duration::minutes(1)).is_err());
        drop(core);
        let mut recovered = reopen(dir.path());
        assert!(
            recovered
                .claim(now + Duration::minutes(1))
                .unwrap()
                .is_some()
        );
    }
    #[test]
    fn uncertain_storage_acknowledgement_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let mut core = reopen(dir.path());
        let now = DateTime::from_timestamp(1_767_225_600, 0).unwrap();
        core.create(
            Definition {
                name: None,
                code: "payload".into(),
                cron: "* * * * *".into(),
                timezone: "UTC".into(),
                policy: Policy::default(),
            },
            now,
        )
        .unwrap();
        core.observe(now + Duration::minutes(1)).unwrap();
        core.fail_after_insert = true;
        assert!(core.claim(now + Duration::minutes(1)).is_err());
        assert!(core.is_poisoned());
        assert!(core.claim(now + Duration::minutes(1)).is_err());
        assert!(core.observe(now + Duration::minutes(2)).is_err());
        core.db.as_ref().unwrap().flush().unwrap();
        drop(core);
        let mut recovered = reopen(dir.path());
        assert!(matches!(
            recovered.occurrences()[0].status,
            Status::Unknown { .. }
        ));
        assert!(
            recovered
                .claim(now + Duration::minutes(2))
                .unwrap()
                .is_none()
        );
    }
}
