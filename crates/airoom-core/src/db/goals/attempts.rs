//! Immutable goal attempt pins and at most one terminal receipt per trace.
//! No raw input, response, provider diagnostics or tool arguments enter this table.
use super::{current_version, stale_goal, GoalSnapshot, WorkspaceDb};
use crate::error::{AiRoomError, Result};
use crate::execution::{Attempt, Failure, Operation, Receipt, Route};
use crate::models::TokenUsage;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Pin {
    pub trace: String,
    pub project: String,
    pub policy_version: u64,
    pub operation: Operation,
    pub requested: Route,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
/// Different carries flags for the fields which differed from the pin.
pub enum Observed {
    Unknown,
    Matched,
    Different {
        provider: bool,
        model: bool,
        profile: bool,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Completion {
    pub probes: u8,
    pub probed: Observed,
    pub observed: Observed,
    pub failure: Option<Failure>,
    pub usage: Option<TokenUsage>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecordedAttempt {
    pub started_ms: i64,
    pub completed_ms: Option<i64>,
    pub pin: Pin,
    pub completion: Option<Completion>,
}

impl From<&Attempt> for Pin {
    fn from(a: &Attempt) -> Self {
        Self {
            trace: a.trace_id().to_owned(),
            project: a.project().to_owned(),
            policy_version: a.policy_version(),
            operation: a.operation(),
            requested: a.requested().clone(),
        }
    }
}

impl Observed {
    // A matching value is already available in the trusted pin. Never persist
    // arbitrary identifiers echoed by an unexpected provider or account.
    fn classify(requested: &Route, actual: Option<&Route>) -> Self {
        match actual {
            None => Self::Unknown,
            Some(r) if r == requested => Self::Matched,
            Some(r) => Self::Different {
                provider: r.provider != requested.provider,
                model: r.model != requested.model,
                profile: r.profile != requested.profile,
            },
        }
    }
}

impl From<&Receipt> for Completion {
    fn from(receipt: &Receipt) -> Self {
        let requested = receipt.attempt().requested();
        Self {
            probes: receipt.probe_count(),
            probed: Observed::classify(requested, receipt.probed_route()),
            observed: Observed::classify(requested, receipt.observed_route()),
            failure: receipt.text().err(),
            usage: receipt.usage().cloned(),
        }
    }
}

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS goal_attempts (
            sequence INTEGER PRIMARY KEY,
            trace TEXT NOT NULL UNIQUE,
            goal_id TEXT NOT NULL,
            revision INTEGER NOT NULL,
            started_ms INTEGER NOT NULL,
            completed_ms INTEGER,
            pin_json TEXT NOT NULL,
            completion_json TEXT,
            CHECK ((completion_json IS NULL) = (completed_ms IS NULL)),
            FOREIGN KEY (goal_id, revision) REFERENCES goal_revisions(goal_id, revision)
        );
        CREATE INDEX IF NOT EXISTS goal_attempt_history
            ON goal_attempts(goal_id,revision,sequence);",
    )?;
    Ok(())
}

pub(super) fn insert_attempt(
    owner: &super::authority::Owner,
    tx: &rusqlite::Transaction<'_>,
    goal: &GoalSnapshot,
    attempt: &Attempt,
) -> Result<()> {
    owner.check(tx, &goal.id)?;
    if attempt.goal_revision() != Some((goal.id.as_str(), goal.revision)) {
        return Err(stale_goal());
    }
    let (version, revision) = current_version(tx, &goal.id)?;
    if version != goal.version || revision != goal.revision {
        return Err(stale_goal());
    }
    super::supervision::running(tx, &goal.id, goal.revision)?;
    if attempt.operation() == Operation::Implement {
        if super::recovery::unresolved(tx, &goal.id)?.is_some() {
            return Err(AiRoomError::InvalidInput(
                "reconcile outstanding operation before writing".into(),
            ));
        }
        let taken: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM resident_writers w
             JOIN goal_attempts a ON w.trace=a.trace
             WHERE w.goal_id=?1 AND (w.revision=?2 OR a.completion_json IS NULL)
             AND NOT EXISTS (SELECT 1 FROM resident_handoffs h
                  WHERE h.previous=w.trace AND h.successor=?3 AND a.completion_json IS NOT NULL))",
            params![goal.id, goal.revision, attempt.trace_id()],
            |r| r.get(0),
        )?;
        if taken {
            return Err(AiRoomError::InvalidInput(
                "resident writer already assigned".into(),
            ));
        }
    }
    let pin = Pin::from(attempt);
    let pin_json = serde_json::to_string(&pin)?;
    let inserted = tx.execute(
        "INSERT INTO goal_attempts (goal_id, revision, trace, pin_json, started_ms)
         VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(trace) DO NOTHING",
        params![
            goal.id,
            goal.revision,
            pin.trace,
            pin_json,
            chrono::Utc::now().timestamp_millis()
        ],
    )?;
    if inserted != 1 {
        return Err(AiRoomError::InvalidInput("trace already started".into()));
    }
    Ok(())
}

impl WorkspaceDb {
    pub(crate) fn start_goal_attempt(
        &self,
        goal: &GoalSnapshot,
        attempt: &Attempt,
    ) -> Result<std::sync::Arc<super::authority::Owner>> {
        let owner = self.execution_owner()?;
        let mut conn = self.goals_mutex()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        insert_attempt(&owner, &tx, goal, attempt)?;
        tx.commit()?;
        Ok(owner)
    }

    /// Persist even a late result as history. A false return means the
    /// revision changed and its response must not advance the current goal.
    pub(crate) fn finish_goal_attempt(&self, receipt: &Receipt) -> Result<bool> {
        let attempt = receipt.attempt();
        let pin = Pin::from(attempt);
        let completion_json = serde_json::to_string(&Completion::from(receipt))?;
        let mut conn = self.goals_mutex()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (goal_id, revision, stored): (String, i64, String) = tx
            .query_row(
                "SELECT goal_id, revision, pin_json FROM goal_attempts
             WHERE trace=?1 AND completion_json IS NULL
             AND NOT EXISTS(SELECT 1 FROM goal_replacements WHERE previous=?1)",
                params![pin.trace],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?
            .ok_or_else(|| AiRoomError::InvalidInput("unknown or completed attempt".into()))?;
        if attempt.goal_revision() != Some((goal_id.as_str(), revision))
            || serde_json::from_str::<Pin>(&stored)? != pin
        {
            return Err(AiRoomError::InvalidInput("attempt pin mismatch".into()));
        }
        let changed = tx.execute(
            "UPDATE goal_attempts SET completion_json=?1, completed_ms=?2
             WHERE trace=?3 AND completion_json IS NULL",
            params![
                completion_json,
                chrono::Utc::now().timestamp_millis(),
                pin.trace
            ],
        )?;
        if changed != 1 {
            return Err(AiRoomError::InvalidInput(
                "attempt already completed".into(),
            ));
        }
        super::supervision::returned(&tx, &pin.trace, receipt.text().is_ok())?;
        let (_, current) = current_version(&tx, &goal_id)?;
        let active = super::supervision::settings(&tx, &goal_id, revision)?.control
            == super::supervision::Control::Running;
        tx.commit()?;
        Ok(current == revision && active)
    }

    pub fn goal_attempts(&self, goal_id: &str, revision: i64) -> Result<Vec<RecordedAttempt>> {
        let conn = self.goals_mutex()?;
        let mut stmt = conn.prepare(
            "SELECT pin_json, completion_json, started_ms, completed_ms FROM goal_attempts
             WHERE goal_id = ?1 AND revision = ?2 ORDER BY sequence",
        )?;
        let mut rows = stmt.query(params![goal_id, revision])?;
        let mut attempts = Vec::new();
        while let Some(row) = rows.next()? {
            let pin = serde_json::from_str(&row.get::<_, String>(0)?)?;
            let completion = row
                .get::<_, Option<String>>(1)?
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?;
            attempts.push(RecordedAttempt {
                pin,
                completion,
                started_ms: row.get(2)?,
                completed_ms: row.get(3)?,
            });
        }
        Ok(attempts)
    }
}

#[cfg(test)]
mod tests;
