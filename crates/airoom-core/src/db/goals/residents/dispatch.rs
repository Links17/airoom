//! One local engineering writer per goal revision. A lost receipt retains
//! the claim for reconciliation. Models cannot write repositories or declare
//! success through this interface.
use super::super::worktrees::review_head;
use super::super::{
    attempts::{self, Completion, Pin},
    load_snapshot,
    reports::{import_report, Expected},
    stale_goal, GoalSnapshot, Outcome,
};
use super::{store, Handoff, Role, WorkspaceDb};
use crate::error::{AiRoomError, Result};
use crate::execution::{self, Operation, Policy, Receipt, TextTransport};
use rusqlite::{params, Connection, TransactionBehavior};
use std::path::Path;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS resident_writers (
            goal_id TEXT NOT NULL, revision INTEGER NOT NULL,
            binding_id TEXT NOT NULL, binding_version INTEGER NOT NULL,
            mission_revision INTEGER NOT NULL, memory_revision INTEGER NOT NULL,
            trace TEXT UNIQUE NOT NULL REFERENCES goal_attempts(trace),
            check_offset INTEGER, candidate TEXT,
            PRIMARY KEY(goal_id,revision),
            FOREIGN KEY(binding_id,binding_version) REFERENCES resident_history(id,version),
            FOREIGN KEY(goal_id,revision) REFERENCES goal_revisions(goal_id,revision)
        );",
    )?;
    Ok(())
}

/// Supplied only by the trusted host. Imported text is never used as policy.
pub struct BugJob<'a> {
    pub owner: Uuid,
    pub binding_version: i64,
    pub project: &'a str,
    pub now_ms: i64,
    pub approved_input: &'a str,
}

/// Report pins and artifact contents from an independent verifier, never
/// from the implementation receipt or a resident's memory.
pub struct Verification<'a> {
    pub pin: Expected<'a>,
    pub artifact: &'a [u8],
}

fn denied(message: &str) -> AiRoomError {
    AiRoomError::Permission(message.into())
}

impl WorkspaceDb {
    pub async fn dispatch_bug(
        &self,
        goal: &GoalSnapshot,
        job: BugJob<'_>,
        policy: &Policy,
        transport: &dyn TextTransport,
        cancel: &CancellationToken,
    ) -> Result<Receipt> {
        let attempt = policy
            .pin_goal(
                goal,
                job.project,
                Operation::Implement,
                Operation::Implement,
            )
            .map_err(|_| denied("resident project does not match execution policy"))?;
        {
            let mut conn = self.goals_mutex()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let owner = store::latest(&tx, job.owner)?;
            owner.mission.validate()?;
            if owner.version != job.binding_version
                || !owner.enabled
                || owner.expires_ms.is_some_and(|expiry| job.now_ms >= expiry)
                || owner.mission.role != Role::Engineering
                || owner.mission.handoff != Handoff::Engineering
            {
                return Err(denied("an active engineering binding is required"));
            }
            // A previous writer from outside the resident workflow also
            // holds its slot until the host reconciles the pending receipt.
            {
                let mut stmt = tx.prepare(
                    "SELECT pin_json FROM goal_attempts
                     WHERE goal_id=?1 AND completion_json IS NULL",
                )?;
                let rows = stmt.query_map([&goal.id], |row| row.get::<_, String>(0))?;
                for row in rows {
                    if serde_json::from_str::<Pin>(&row?)?.operation == Operation::Implement {
                        return Err(denied("implementation already in progress"));
                    }
                }
            }
            attempts::insert_attempt(&tx, goal, &attempt)?;
            tx.execute(
                "INSERT INTO resident_writers
                 (goal_id,revision,binding_id,binding_version,mission_revision,memory_revision,trace)
                 VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params![goal.id,goal.revision,owner.id.to_string(),owner.version,owner.mission_revision,
                    owner.memory_revision,attempt.trace_id()])?;
            tx.commit()?;
        }
        let receipt = execution::run(transport, attempt, job.approved_input, cancel).await;
        if !self.finish_goal_attempt(&receipt)? {
            return Err(stale_goal());
        }
        Ok(receipt)
    }

    /// Pin once, after the reviewed patch has been materialized by the
    /// host. Checks already present at this point cannot close the bug.
    pub fn pin_resident_candidate(
        &self,
        goal: &GoalSnapshot,
        trace: &str,
        checkout: &Path,
    ) -> Result<String> {
        let sha = review_head(checkout, &goal.spec.baseline_commit)?;
        let mut conn = self.goals_mutex()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let live = load_snapshot(&tx, &goal.id, None)?;
        if live != *goal {
            return Err(stale_goal());
        }
        let completion: Option<String> = tx.query_row(
            "SELECT completion_json FROM goal_attempts
             WHERE trace=?1 AND goal_id=?2 AND revision=?3",
            params![trace, goal.id, goal.revision],
            |r| r.get(0),
        )?;
        let json = completion.ok_or_else(|| denied("writer still pending"))?;
        if serde_json::from_str::<Completion>(&json)?.failure.is_some() {
            return Err(denied("writer failed"));
        }
        let changed = tx.execute(
            "UPDATE resident_writers SET candidate=?1, check_offset=?2
             WHERE trace=?3 AND goal_id=?4 AND revision=?5 AND candidate IS NULL",
            params![sha, live.checks.len(), trace, goal.id, goal.revision],
        )?;
        if changed != 1 {
            return Err(denied("missing writer or candidate already pinned"));
        }
        tx.commit()?;
        Ok(sha)
    }

    /// Read-only local review. Require fresh independent reports for every
    /// criterion after the pinned worker finished. No merge or delivery.
    pub fn review_resident_bug(
        &self,
        goal: &GoalSnapshot,
        trace: &str,
        checkout: &Path,
        checks: &[Verification<'_>],
    ) -> Result<()> {
        let mut conn = self.goals_mutex()?;
        let tx = conn.transaction()?;
        let live = load_snapshot(&tx, &goal.id, None)?;
        if live.version != goal.version || live.revision != goal.revision {
            return Err(stale_goal());
        }
        let (offset, candidate): (usize, String) = tx.query_row(
            "SELECT check_offset,candidate FROM resident_writers
             WHERE goal_id=?1 AND revision=?2 AND trace=?3 AND candidate IS NOT NULL",
            params![goal.id, goal.revision, trace],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        tx.commit()?;
        drop(conn);
        if checks.is_empty() || checks.len() != live.spec.criteria.len() {
            return Err(denied("complete independent checks required"));
        }
        let fresh = live
            .checks
            .get(offset..)
            .ok_or_else(|| denied("invalid verification window"))?;
        for (index, check) in checks.iter().enumerate() {
            let parsed = import_report(&check.pin, check.artifact)?;
            if parsed.criterion != index
                || parsed.candidate_sha != candidate
                || parsed.outcome != Outcome::Passed
                || fresh.iter().rev().find(|e| e.criterion == index) != Some(&parsed)
            {
                return Err(denied("missing or inconsistent independent verification"));
            }
        }
        if review_head(checkout, &live.spec.baseline_commit)? != candidate {
            return Err(denied("verification checkout changed after pin"));
        }
        let conn = self.goals_mutex()?;
        if super::super::current_version(&conn, &live.id)? != (live.version, live.revision) {
            return Err(stale_goal());
        }
        Ok(())
    }
}
