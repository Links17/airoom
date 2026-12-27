use super::{
    load_snapshot, repair::RepairError, repair::RepairLedger, stale_goal, GoalSnapshot, Outcome,
    WorkspaceDb,
};
use crate::error::{AiRoomError, Result};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

pub enum Event {
    Start { budget: Option<u8> },
    Begin { attempt: String, candidate: String },
    Verify { attempt: String },
}

fn invalid(msg: impl Into<String>) -> AiRoomError {
    AiRoomError::InvalidInput(msg.into())
}

fn repair_err(e: RepairError) -> AiRoomError {
    AiRoomError::InvalidInput(format!("repair: {e:?}"))
}

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS goal_repairs (
            goal_id TEXT NOT NULL,
            revision INTEGER NOT NULL,
            criterion INTEGER NOT NULL,
            seq INTEGER NOT NULL CHECK(seq BETWEEN 1 AND 9),
            ledger_json TEXT NOT NULL,
            check_count INTEGER NOT NULL CHECK(check_count >= 0),
            PRIMARY KEY (goal_id, revision, criterion),
            FOREIGN KEY (goal_id, revision) REFERENCES goal_revisions (goal_id, revision) ON DELETE CASCADE
        )",
    )?;
    Ok(())
}

// The window is an offset into the append-only, revision-scoped goal_checks.
pub(super) fn load(
    conn: &Connection,
    id: &str,
    revision: i64,
    criterion: usize,
) -> Result<Option<(i64, RepairLedger, usize)>> {
    let row: Option<(i64, String, usize)> = conn
        .query_row(
            "SELECT seq, ledger_json, check_count FROM goal_repairs
             WHERE goal_id=?1 AND revision=?2 AND criterion=?3",
            params![id, revision, criterion],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((seq, json, count)) = row else {
        return Ok(None);
    };
    let ledger: RepairLedger = serde_json::from_str(&json)?;
    if seq != 1 + 2 * i64::from(ledger.rounds_used()) + i64::from(ledger.is_pending()) {
        return Err(invalid("inconsistent repair sequence"));
    }
    Ok(Some((seq, ledger, count)))
}

impl WorkspaceDb {
    pub fn repair_state(
        &self,
        goal_id: &str,
        revision: i64,
        criterion: usize,
    ) -> Result<Option<(i64, RepairLedger)>> {
        let conn = self.goals_mutex()?;
        Ok(load(&conn, goal_id, revision, criterion)?.map(|(seq, l, _)| (seq, l)))
    }

    /// Only the trusted supervisor may supply events. Verification consumes
    /// persisted evidence and never changes the goal's acceptance state.
    pub fn advance_repair(
        &self,
        goal: &GoalSnapshot,
        criterion: usize,
        expected_seq: i64,
        event: Event,
    ) -> Result<(i64, RepairLedger)> {
        let mut guard = self.goals_mutex()?;
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if matches!(event, Event::Begin { .. })
            && tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM resident_writers WHERE goal_id=?1 AND revision=?2)",
                params![goal.id, goal.revision],
                |r| r.get::<_, bool>(0),
            )?
        {
            return Err(invalid("resident repair requires a pinned handoff"));
        }
        let result = Self::advance_in(&tx, goal, criterion, expected_seq, event)?;
        tx.commit()?;
        Ok(result)
    }

    // A resident pin and the corresponding repair attempt must commit together.
    pub(super) fn advance_in(
        tx: &rusqlite::Transaction<'_>,
        goal: &GoalSnapshot,
        criterion: usize,
        expected_seq: i64,
        event: Event,
    ) -> Result<(i64, RepairLedger)> {
        let current = load_snapshot(tx, &goal.id, None)?;
        if current.version != goal.version || current.revision != goal.revision {
            return Err(stale_goal());
        }
        if criterion >= current.spec.criteria.len() {
            return Err(invalid("criterion out of range"));
        }
        let stored = load(tx, &goal.id, goal.revision, criterion)?;
        if stored.as_ref().map_or(0, |row| row.0) != expected_seq {
            return Err(invalid("stale repair sequence"));
        }
        let latest = current
            .checks
            .iter()
            .enumerate()
            .rev()
            .find(|(_, e)| e.criterion == criterion);
        let ledger = match (stored, event) {
            (None, Event::Start { budget }) => {
                let (_, check) = latest
                    .filter(|(_, e)| e.outcome == Outcome::Failed)
                    .ok_or_else(|| invalid("latest check must have failed"))?;
                RepairLedger::new(budget, check.digest.to_ascii_lowercase()).map_err(repair_err)?
            }
            (Some((_, mut ledger, count)), Event::Begin { attempt, candidate }) => {
                if !super::is_hex(&candidate, 40) && !super::is_hex(&candidate, 64) {
                    return Err(invalid("repair needs a full candidate SHA"));
                }
                if !matches!(latest, Some((i, check)) if i < count && check.outcome == Outcome::Failed)
                {
                    return Err(invalid("repair baseline changed"));
                }
                ledger
                    .begin(attempt, candidate.to_ascii_lowercase())
                    .map_err(repair_err)?;
                ledger
            }
            (Some((seq, mut ledger, count)), Event::Verify { attempt }) => {
                let (_, check) = latest
                    .filter(|(i, _)| *i >= count)
                    .ok_or_else(|| invalid("no fresh check after begin"))?;
                verify_result(&current, count, &mut ledger, &attempt, check)?;
                if check.outcome == Outcome::NotRun {
                    return Ok((seq, ledger));
                }
                ledger
            }
            _ => return Err(invalid("invalid repair transition")),
        };
        let seq = expected_seq + 1;
        let json = serde_json::to_string(&ledger)?;
        tx.execute(
            "INSERT INTO goal_repairs (goal_id, revision, criterion, seq, ledger_json, check_count)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(goal_id, revision, criterion) DO UPDATE SET
                    seq=excluded.seq,
                    ledger_json=excluded.ledger_json,
                    check_count=excluded.check_count",
            params![
                goal.id,
                goal.revision,
                criterion,
                seq,
                json,
                current.checks.len()
            ],
        )?;
        Ok((seq, ledger))
    }
}

// Run on a clone during planning, then on the current row under the settlement
// transaction. Impossible settlements must not create an endless retry loop.
pub(super) fn verify_result(
    current: &GoalSnapshot,
    count: usize,
    ledger: &mut RepairLedger,
    attempt: &str,
    check: &super::Evidence,
) -> Result<()> {
    // A later check may retry NotRun, but must never hide a
    // different completed result for this same candidate.
    if current.checks[count..].iter().any(|prior| {
        prior.criterion == check.criterion
            && prior
                .candidate_sha
                .eq_ignore_ascii_case(&check.candidate_sha)
            && prior.outcome != Outcome::NotRun
            && (prior.outcome != check.outcome || !prior.digest.eq_ignore_ascii_case(&check.digest))
    }) {
        return Err(invalid("conflicting repair checks for one attempt"));
    }
    ledger
        .verify(
            attempt,
            &check.candidate_sha.to_ascii_lowercase(),
            &check.digest.to_ascii_lowercase(),
            check.outcome.clone(),
        )
        .map_err(repair_err)?;
    Ok(())
}
