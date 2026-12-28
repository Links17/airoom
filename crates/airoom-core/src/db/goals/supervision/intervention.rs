//! Deadline interventions for local resident writers. A dispatch owns an
//! individual future, never an entire process or a reusable numeric PID.
use super::super::{
    attempts::{Completion, Pin},
    residents::BugJob,
};
use super::*;
use crate::execution::{Attempt, Failure};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct RunKey {
    pub host: Uuid,
    pub instance: Uuid,
}

/// The trusted host must inspect the exact incarnation independently.
/// An absent local handle or a disconnected host is Unknown.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Observation {
    Unknown,
    Running(RunKey),
    Stopped(RunKey),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Action {
    Wait,
    Inspect,
    RequestStop,
    Retry,
    Redeliver,
    RequestDecision,
    Escalate,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Watch {
    pub dispatch: Dispatch,
    pub key: RunKey,
    pub settings: Settings,
    pub replacements: u8,
    pub issued: u8,
    pub next_ms: Option<i64>,
    pub last_action: Option<Action>,
    pub last_proof: Option<String>,
    pub stop_requested: bool,
}

pub struct Replacement<'a> {
    pub watch: &'a Watch,
    pub observation: Observation,
    /// Digest of independent host evidence of termination.
    pub proof: &'a str,
}

static HOST: LazyLock<Uuid> = LazyLock::new(Uuid::new_v4);
static ACTIVE: LazyLock<Mutex<HashMap<RunKey, CancellationToken>>> =
    LazyLock::new(Default::default);

pub(in crate::db::goals) struct Active {
    key: RunKey,
    pub(in crate::db::goals) cancel: CancellationToken,
}

impl Drop for Active {
    fn drop(&mut self) {
        self.cancel.cancel();
        if let Ok(mut map) = ACTIVE.lock() {
            map.remove(&self.key);
        }
    }
}

pub(in crate::db::goals) fn activate(
    db: &WorkspaceDb,
    trace: &str,
    parent: &CancellationToken,
) -> Result<Active> {
    // Serialize activation and reassignment even across separate DB handles.
    // Publish the child handle before making the local acknowledgement visible.
    let mut conn = db.goals_mutex()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut watch = load(&tx, trace)?;
    if watch.settings.control != Control::Running
        || watch.dispatch.ack_ms.is_some()
        || watch.issued != 0
    {
        return Err(invalid("worker already started or held for inspection"));
    }
    let key = watch.key;
    watch.dispatch.apply(Event::Acknowledge, now())?;
    store::save(&tx, &watch.dispatch)?;
    let mut map = ACTIVE
        .lock()
        .map_err(|_| invalid("worker registry unavailable"))?;
    if key.host != *HOST || map.contains_key(&key) {
        return Err(invalid("worker already owned"));
    }
    let cancel = parent.child_token();
    map.insert(key, cancel.clone());
    drop(map);
    let active = Active { key, cancel };
    tx.commit()?;
    Ok(active)
}

fn local(key: RunKey) -> Result<Option<CancellationToken>> {
    Ok(ACTIVE
        .lock()
        .map_err(|_| invalid("worker registry unavailable"))?
        .get(&key)
        .cloned())
}

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    replacements::migrate(conn)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS goal_runs(
            trace TEXT PRIMARY KEY NOT NULL REFERENCES goal_dispatches(trace),
            run_json TEXT NOT NULL UNIQUE, input_digest TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS goal_interventions(
            trace TEXT NOT NULL REFERENCES goal_runs(trace),
            stage TEXT NOT NULL, ordinal INTEGER NOT NULL,
            issued_ms INTEGER NOT NULL, next_ms INTEGER NOT NULL,
            action_json TEXT NOT NULL, proof TEXT NOT NULL,
            PRIMARY KEY(trace,stage,ordinal), UNIQUE(trace,proof)
        );",
    )?;
    Ok(())
}

fn digest(input: &str) -> String {
    format!("{:x}", Sha256::digest(input.as_bytes()))
}

pub(super) fn register(tx: &Transaction<'_>, trace: &str, input: &str) -> Result<()> {
    let key = RunKey {
        host: *HOST,
        instance: Uuid::new_v4(),
    };
    tx.execute(
        "INSERT INTO goal_runs(trace,run_json,input_digest) VALUES(?1,?2,?3)",
        params![trace, serde_json::to_string(&key)?, digest(input)],
    )?;
    Ok(())
}

fn stage_key(stage: Stage) -> &'static str {
    match stage {
        Stage::Acknowledge => "ack",
        Stage::Work => "work",
        Stage::Deliver => "delivery",
        Stage::Verify => "verification",
        Stage::Settled => "settled",
    }
}

fn load(conn: &Connection, trace: &str) -> Result<Watch> {
    let dispatch = store::load(conn, trace)?.ok_or_else(|| invalid("unknown dispatch"))?;
    let json: String = conn.query_row(
        "SELECT r.run_json FROM goal_runs r
         JOIN resident_writers w ON w.trace=r.trace
         JOIN goals g ON g.id=w.goal_id AND g.revision=w.revision
         WHERE r.trace=?1 AND w.goal_id=?2 AND w.revision=?3 AND w.binding_id=?4",
        params![
            trace,
            dispatch.goal,
            dispatch.revision,
            dispatch.owner.to_string()
        ],
        |r| r.get(0),
    )?;
    let key = serde_json::from_str(&json)?;
    let settings = settings(conn, &dispatch.goal, dispatch.revision)?;
    let replacements = replacements::depth(conn, trace)?;
    let current = dispatch.inspect(0);
    let latest: Option<(u8, i64, String, String)> = conn
        .query_row(
            "SELECT ordinal,next_ms,action_json,proof FROM goal_interventions
         WHERE trace=?1 AND stage=?2 ORDER BY ordinal DESC LIMIT 1",
            params![trace, stage_key(current.stage)],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let (issued, next_ms, last_action, last_proof) = match latest {
        None => (0, current.deadline_ms, None, None),
        Some((n, time, action, proof)) => (
            n,
            current.deadline_ms.map(|d| d.max(time)),
            Some(serde_json::from_str(&action)?),
            Some(proof),
        ),
    };
    let stop_requested: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM goal_interventions
         WHERE trace=?1 AND stage IN ('ack','work') AND action_json=?2)",
        params![trace, serde_json::to_string(&Action::RequestStop)?],
        |r| r.get(0),
    )?;
    let next_ms = if last_action == Some(Action::Escalate) {
        None
    } else {
        next_ms
    };
    Ok(Watch {
        stop_requested,
        dispatch,
        key,
        settings,
        replacements,
        issued,
        next_ms,
        last_action,
        last_proof,
    })
}

impl Watch {
    pub fn local_observation(&self) -> Result<Observation> {
        Ok(if local(self.key)?.is_some() {
            Observation::Running(self.key)
        } else {
            Observation::Unknown
        })
    }

    pub fn advise(&self, observation: Observation, now_ms: i64) -> Action {
        let action = advise(
            &self.dispatch,
            self.key,
            observation,
            self.settings.control,
            self.replacements,
            self.issued,
            now_ms,
        );
        // An escalation is a durable, once-per-stage handoff. A requested
        // stop with no terminal evidence needs inspection, not a new worker.
        if self.last_action == Some(Action::Escalate) {
            return Action::Wait;
        }
        if self.stop_requested && action == Action::Retry {
            return Action::Inspect;
        }

        if action != Action::Retry && self.next_ms.is_some_and(|t| now_ms <= t) {
            Action::Wait
        } else {
            action
        }
    }
}

impl WorkspaceDb {
    /// Read current claims in a single snapshot at host startup. Include
    /// rejected watchdog cancellations even if owner delivery already settled.
    /// Pre-migration and stale claims remain visible in goal_recovery_queue.
    pub fn current_worker_watches(&self) -> Result<Vec<Watch>> {
        let mut conn = self.goals_mutex()?;
        let tx = conn.transaction()?;
        let watches = Self::current_worker_watches_in(&tx)?;
        tx.commit()?;
        Ok(watches)
    }

    pub(in crate::db::goals) fn current_worker_watches_in(tx: &Connection) -> Result<Vec<Watch>> {
        let mut watches = Vec::new();
        {
            let mut stmt = tx.prepare(
                "SELECT w.trace FROM resident_writers w
                 JOIN goals g ON g.id=w.goal_id AND g.revision=w.revision
                 JOIN goal_runs r ON r.trace=w.trace
                 WHERE w.candidate IS NULL ORDER BY r.rowid",
            )?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            for row in rows {
                let watch = load(tx, &row?)?;
                if watch.dispatch.decision.is_none()
                    || (watch.stop_requested && watch.dispatch.decision == Some(Decision::Rejected))
                {
                    watches.push(watch);
                }
            }
        }
        Ok(watches)
    }

    /// Read before inspecting the provider. No lock is held during inspection.
    pub fn watch_dispatch(&self, trace: &str) -> Result<Watch> {
        let mut conn = self.goals_mutex()?;
        let tx = conn.transaction()?;
        let watch = load(&tx, trace)?;
        tx.commit()?;
        Ok(watch)
    }

    /// Claim a bounded intervention on the inspected snapshot. No message is
    /// sent here. A Retry recommendation still requires a fenced replacement.
    pub fn intervene(
        &self,
        watch: &Watch,
        observation: Observation,
        proof: &str,
        now_ms: i64,
    ) -> Result<Action> {
        let trace = &watch.dispatch.trace;
        let mut conn = self.goals_mutex()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if load(&tx, trace)? != *watch {
            return Err(invalid("stale inspection"));
        }
        let action = watch.advise(observation, now_ms);
        let budget = match action {
            Action::RequestStop => watch.dispatch.limits.ack_ms,
            Action::Escalate => 0,
            Action::Redeliver => watch.dispatch.limits.delivery_ms,
            Action::RequestDecision => watch.dispatch.limits.verification_ms,
            _ => return Ok(action),
        };
        if !super::super::is_hex(proof, 64) {
            return Err(invalid("inspection evidence required"));
        }
        let stage = stage_key(watch.dispatch.inspect(now_ms).stage);
        let claimed = tx.execute(
            "INSERT INTO goal_interventions(trace,stage,ordinal,issued_ms,next_ms,action_json,proof)
             VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![trace,stage,watch.issued+1,now_ms,now_ms.saturating_add(budget),
                    serde_json::to_string(&action)?,proof.to_ascii_lowercase()],
        )?;
        // A trigger may ignore the write without returning a SQL error.
        // Never cancel a worker or issue a reminder without the durable claim.
        if claimed != 1 {
            return Err(invalid("intervention was not recorded"));
        }
        // Resolve the exact local token while the claim can still roll
        // back. A stop request alone never proves that a worker exited.
        let token = if action == Action::RequestStop {
            local(watch.key)?
        } else {
            None
        };
        tx.commit()?;
        drop(conn);
        if let Some(token) = token {
            token.cancel();
        }
        Ok(action)
    }
}

// Called from the original writer transaction, before inserting a fresh
// attempt. Rollback preserves the old claim on any validation or SQL error.
pub(in crate::db::goals) fn replace(
    tx: &Transaction<'_>,
    goal: &GoalSnapshot,
    job: &BugJob<'_>,
    attempt: &Attempt,
    request: Replacement<'_>,
) -> Result<()> {
    let watch = request.watch;
    let d = &watch.dispatch;
    if d.goal != goal.id
        || d.revision != goal.revision
        || d.owner != job.owner
        || d.generation.is_some()
        || watch.replacements >= MAX_RETRIES
        || load(tx, &d.trace)? != *watch
        || watch.settings.control != Control::Running
        || request.observation != Observation::Stopped(watch.key)
        || local(watch.key)?.is_some()
    {
        return Err(invalid("unconfirmed worker exit or stale owner"));
    }
    let (input, pin, completion): (String, String, Option<String>) = tx.query_row(
        "SELECT r.input_digest,a.pin_json,a.completion_json
         FROM goal_runs r JOIN goal_attempts a ON r.trace=a.trace
         WHERE r.trace=?1 AND NOT EXISTS(SELECT 1 FROM goal_operations WHERE trace=r.trace)",
        [&d.trace],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    if let Some(json) = completion {
        // A watchdog cancellation is a real failed receipt. Require explicit
        // rejection before replacing it. Ordinary failures are never replayed.
        if !watch.stop_requested
            || d.decision != Some(Decision::Rejected)
            || d.decided_ms.is_none_or(|t| t > job.now_ms)
            || serde_json::from_str::<Completion>(&json)?.failure != Some(Failure::Cancelled)
        {
            return Err(invalid("completed writer cannot be retried"));
        }
    } else if watch.advise(request.observation, job.now_ms) != Action::Retry {
        return Err(invalid("writer not eligible for retry"));
    }
    let mut expected: Pin = serde_json::from_str(&pin)?;
    expected.trace = attempt.trace_id().to_owned();
    if input != digest(job.approved_input) || expected != Pin::from(attempt) {
        return Err(invalid("retry must preserve input and execution policy"));
    }
    replacements::link(
        tx,
        &d.trace,
        attempt.trace_id(),
        watch.key,
        request.proof,
        job.now_ms,
    )?;
    if tx.execute(
        "DELETE FROM resident_writers WHERE trace=?1 AND binding_version=?2 AND candidate IS NULL",
        params![d.trace, job.binding_version],
    )? != 1
    {
        return Err(invalid("writer changed before retry"));
    }
    Ok(())
}
