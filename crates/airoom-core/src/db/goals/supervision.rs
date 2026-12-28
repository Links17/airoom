//! Durable supervision of resident writer claims. Only the host records
//! receipt transitions. Elapsed time is a reason to inspect, never a lease.
mod clock;
mod intervention;
mod policy;
mod replacements;
pub(super) use intervention::{activate, replace};
pub use intervention::{Action, Observation, Replacement, RunKey, Watch};
use policy::advise;
const MAX_RETRIES: u8 = 2;
impl Watch {
    pub fn remaining_replacements(&self) -> u8 {
        if self.dispatch.generation.is_some() {
            0
        } else {
            MAX_RETRIES.saturating_sub(self.replacements)
        }
    }
}
mod store;
pub(super) use store::load as dispatch_in;
#[cfg(test)]
mod tests;

use super::{GoalSnapshot, WorkspaceDb};
use crate::error::{AiRoomError, Result};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

fn invalid(reason: &str) -> AiRoomError {
    AiRoomError::InvalidInput(reason.into())
}
fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Limits {
    pub ack_ms: i64,
    pub progress_ms: i64,
    pub delivery_ms: i64,
    pub verification_ms: i64,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            ack_ms: 60_000,
            progress_ms: 300_000,
            delivery_ms: 60_000,
            verification_ms: 600_000,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Control {
    Running,
    Paused,
    Cancelled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Decision {
    Accepted,
    Rejected,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Dispatch {
    pub id: Uuid,
    pub trace: String,
    pub owner: Uuid,
    pub goal: String,
    pub revision: i64,
    pub generation: Option<i64>,
    pub limits: Limits,
    pub created_ms: i64,
    pub ack_ms: Option<i64>,
    pub evidence: Option<String>,
    pub progress_ms: Option<i64>,
    pub terminal_ms: Option<i64>,
    pub success: Option<bool>,
    pub delivered_ms: Option<i64>,
    pub decision: Option<Decision>,
    pub decided_ms: Option<i64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stage {
    Acknowledge,
    Work,
    Deliver,
    Verify,
    Settled,
}
enum Event {
    Acknowledge,
    Progress(String),
    Terminal(bool),
    Deliver(Uuid),
    Decide(Uuid, Decision),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Inspection {
    pub stage: Stage,
    pub deadline_ms: Option<i64>,
    pub overdue: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    pub version: i64,
    pub control: Control,
    pub limits: Limits,
}

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    store::migrate(conn)?;
    intervention::migrate(conn)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS goal_supervision(
        goal_id TEXT NOT NULL, revision INTEGER NOT NULL, settings TEXT NOT NULL,
        PRIMARY KEY(goal_id,revision),
        FOREIGN KEY(goal_id,revision) REFERENCES goal_revisions(goal_id,revision)
    );
    CREATE TABLE IF NOT EXISTS dispatch_evidence(
        trace TEXT NOT NULL REFERENCES goal_dispatches(trace), digest TEXT NOT NULL,
        observed_ms INTEGER NOT NULL, PRIMARY KEY(trace,digest)
    );",
    )?;
    Ok(())
}

pub(super) fn settings(conn: &Connection, goal: &str, revision: i64) -> Result<Settings> {
    let saved: Option<String> = conn
        .query_row(
            "SELECT settings FROM goal_supervision WHERE goal_id=?1 AND revision=?2",
            params![goal, revision],
            |r| r.get(0),
        )
        .optional()?;
    Ok(match saved {
        Some(s) => serde_json::from_str(&s)?,
        None => Settings {
            version: 0,
            control: Control::Running,
            limits: Limits::default(),
        },
    })
}

pub(super) fn running(conn: &Connection, goal: &str, revision: i64) -> Result<()> {
    if settings(conn, goal, revision)?.control != Control::Running {
        return Err(invalid("goal revision paused or cancelled"));
    }
    Ok(())
}

fn trace_control(conn: &Connection, trace: &str) -> Result<Control> {
    let (goal, revision): (String, i64) = conn.query_row(
        "SELECT a.goal_id,a.revision FROM goal_attempts a JOIN goals g
        ON g.id=a.goal_id AND g.revision=a.revision WHERE a.trace=?1
         AND NOT EXISTS(SELECT 1 FROM goal_replacements WHERE previous=a.trace)",
        [trace],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(settings(conn, &goal, revision)?.control)
}

pub(super) fn allow_trace(conn: &Connection, trace: &str) -> Result<()> {
    if trace_control(conn, trace)? != Control::Running {
        return Err(invalid("goal revision paused or cancelled"));
    }
    Ok(())
}

pub(super) fn rejected(conn: &Connection, trace: &str) -> Result<bool> {
    Ok(store::load(conn, trace)?.and_then(|d| d.decision) == Some(Decision::Rejected))
}

pub(super) fn accepted(conn: &Connection, trace: &str) -> Result<()> {
    super::recovery::checkpoint_ready(conn, trace)?;
    allow_trace(conn, trace)?;
    if store::load(conn, trace)?.and_then(|d| d.decision) != Some(Decision::Accepted) {
        return Err(invalid(
            "owner acceptance required before applying worker output",
        ));
    }
    Ok(())
}

pub(super) fn register(
    tx: &Transaction<'_>,
    goal: &GoalSnapshot,
    trace: &str,
    input: &str,
) -> Result<()> {
    store::register(
        tx,
        trace,
        settings(tx, &goal.id, goal.revision)?.limits,
        now(),
    )?;
    intervention::register(tx, trace, input)
}

// Save the terminal event in the same transaction as the execution receipt.
// Historical results are retained, but never authorize a new operation.
pub(super) fn returned(tx: &Transaction<'_>, trace: &str, success: bool) -> Result<()> {
    if let Some(mut state) = store::load(tx, trace)? {
        // goal_attempts.completed_ms retains the raw wall clock. A backwards
        // adjustment must not lose a real receipt or move its budget earlier.
        let logical_time = now().max(
            state
                .progress_ms
                .or(state.ack_ms)
                .unwrap_or(state.created_ms),
        );
        state.apply(Event::Terminal(success), logical_time)?;
        store::save(tx, &state)?;
    }
    Ok(())
}

impl WorkspaceDb {
    pub fn supervision_settings(&self, goal: &str, revision: i64) -> Result<Settings> {
        let conn = self.goals_mutex()?;
        settings(&conn, goal, revision)
    }

    /// Changes affect new dispatch budgets. Cancellation is final for this revision.
    pub fn configure_supervision(
        &self,
        goal: &GoalSnapshot,
        expected: i64,
        control: Control,
        limits: Limits,
    ) -> Result<Settings> {
        if [
            limits.ack_ms,
            limits.progress_ms,
            limits.delivery_ms,
            limits.verification_ms,
        ]
        .iter()
        .any(|v| *v <= 0)
        {
            return Err(invalid("positive deadlines required"));
        }
        let mut conn = self.goals_mutex()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if super::current_version(&tx, &goal.id)? != (goal.version, goal.revision) {
            return Err(super::stale_goal());
        }
        let next = Self::configure_in(&tx, goal, expected, control, limits)?;
        tx.commit()?;
        Ok(next)
    }

    pub(super) fn configure_in(
        tx: &Transaction<'_>,
        goal: &GoalSnapshot,
        expected: i64,
        control: Control,
        limits: Limits,
    ) -> Result<Settings> {
        let old = settings(tx, &goal.id, goal.revision)?;
        if old.version != expected || old.control == Control::Cancelled {
            return Err(invalid("stale or cancelled supervision"));
        }
        let next = Settings {
            version: expected
                .checked_add(1)
                .ok_or_else(|| invalid("settings version overflow"))?,
            control,
            limits,
        };
        tx.execute(
            "INSERT INTO goal_supervision(goal_id,revision,settings) VALUES(?1,?2,?3)
            ON CONFLICT(goal_id,revision) DO UPDATE SET settings=excluded.settings",
            params![goal.id, goal.revision, serde_json::to_string(&next)?],
        )?;
        Ok(next)
    }

    /// A room-independent restart inventory, including old unresolved claims.
    pub fn pending_dispatches(&self) -> Result<Vec<Dispatch>> {
        let conn = self.goals_mutex()?;
        Self::pending_dispatches_in(&conn)
    }

    pub(in crate::db::goals) fn pending_dispatches_in(conn: &Connection) -> Result<Vec<Dispatch>> {
        let mut stmt = conn.prepare(
            "SELECT id,trace,state_json FROM goal_dispatches
             WHERE json_extract(state_json,'$.decision') IS NULL
             AND NOT EXISTS(SELECT 1 FROM goal_replacements WHERE previous=goal_dispatches.trace) ORDER BY rowid",
        )?;
        let mut rows = stmt.query([])?;
        let mut pending = Vec::new();
        while let Some(row) = rows.next()? {
            pending.push(store::decode(
                &row.get::<_, String>(0)?,
                &row.get::<_, String>(1)?,
                &row.get::<_, String>(2)?,
            )?);
        }
        Ok(pending)
    }

    pub fn resident_dispatch(&self, trace: &str) -> Result<Option<Dispatch>> {
        let conn = self.goals_mutex()?;
        store::load(&conn, trace)
    }

    fn transition(&self, trace: &str, event: Event) -> Result<()> {
        let mut conn = self.goals_mutex()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        match (trace_control(&tx, trace)?, &event) {
            (Control::Running, _) | (Control::Paused, Event::Progress(_)) => {}
            _ => return Err(invalid("goal revision paused or cancelled")),
        }
        let mut state =
            store::load(&tx, trace)?.ok_or_else(|| invalid("unknown writer dispatch"))?;
        let timestamp = now();
        let progress = matches!(event, Event::Progress(_));
        state.apply(event, timestamp)?;
        if progress {
            let digest = state
                .evidence
                .as_deref()
                .ok_or_else(|| invalid("missing evidence"))?;
            // Repeating an older observation also cannot extend a deadline.
            let changed = tx.execute(
                "INSERT INTO dispatch_evidence(trace,digest,observed_ms)
                VALUES(?1,?2,?3) ON CONFLICT(trace,digest) DO NOTHING",
                params![trace, digest, timestamp],
            )?;
            if changed == 0 {
                return Ok(());
            }
        }
        store::save(&tx, &state)?;
        tx.commit()?;
        Ok(())
    }

    pub fn record_worker_evidence(&self, trace: &str, digest: &str) -> Result<()> {
        self.transition(trace, Event::Progress(digest.into()))
    }
    pub fn confirm_owner_delivery(&self, trace: &str, owner: Uuid) -> Result<()> {
        self.transition(trace, Event::Deliver(owner))
    }
    pub fn decide_worker_output(&self, trace: &str, owner: Uuid, decision: Decision) -> Result<()> {
        self.transition(trace, Event::Decide(owner, decision))
    }
}
