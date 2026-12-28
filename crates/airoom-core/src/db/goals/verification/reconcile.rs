//! Join independent observations only after the host has settled the exact
//! tickets. No model answer can create technical evidence or reset a budget.
use super::{
    critique::{self, Finding, Observation, Verdict},
    *,
};
use crate::db::goals::{
    load_snapshot,
    repair::{RepairLedger, Terminal},
    repair_store::{self, Event},
};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use std::collections::BTreeMap;

pub(super) fn migrate(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS candidate_reconciliations(
        batch TEXT PRIMARY KEY NOT NULL REFERENCES technical_batches(id),
        result TEXT NOT NULL);",
    )?;
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Action {
    Confirmed,
    Reproduce,
    Repair {
        seq: i64,
        remaining: u8,
    },
    Escalate {
        history: RepairLedger,
        intervention: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Assessment {
    pub unit: String,
    pub evidence: Evidence,
    pub observation: Observation,
    pub action: Action,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Reconciliation {
    pub batch: Uuid,
    pub writer: String,
    pub version: i64,
    pub criteria: Vec<Assessment>,
}
impl Reconciliation {
    /// This permits local inspection only. Platform approval is separate.
    pub fn ready_for_review(&self) -> bool {
        !self.criteria.is_empty() && self.criteria.iter().all(|c| c.action == Action::Confirmed)
    }
}
fn saved(db: &Connection, batch: Uuid) -> Result<Option<Reconciliation>> {
    let row: Option<String> = db
        .query_row(
            "SELECT result FROM candidate_reconciliations WHERE batch=?1",
            [batch.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    row.map(|json| Ok(serde_json::from_str(&json)?)).transpose()
}

fn strict_review(db: &Connection, goal: &GoalSnapshot) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM candidate_critiques c
        JOIN technical_batches b ON c.batch=b.id WHERE b.goal=?1 AND b.revision=?2)",
        params![goal.id, goal.revision],
        |r| r.get(0),
    )?)
}

// Strict mode is sticky for this goal revision. A new batch cannot bypass
// the requirement by simply omitting the owner's assessment.
pub(in crate::db::goals) fn require_review(
    db: &Connection,
    goal: &GoalSnapshot,
    trace: &str,
    candidate: &str,
) -> Result<()> {
    let design = crate::db::goals::residents::ux::writer(db, goal, trace)?;
    let strict = strict_review(db, goal)? || design.is_some_and(|r| r.visible);
    if !strict {
        return Ok(());
    }
    let Some(batch) = ledger::latest(db, &goal.id, goal.revision)? else {
        return invalid("missing strict review");
    };
    if crate::db::goals::residents::ux::require_visual(db, goal, trace, &batch)?.is_some() {
        return invalid("unresolved visual mismatch");
    }
    let Some(result) = saved(db, batch.id())? else {
        return invalid("pending strict review");
    };
    if result.writer != trace
        || result.version != goal.version
        || batch.plan().candidate().sha != candidate
        || !result.ready_for_review()
    {
        return invalid("strict review is stale or unresolved");
    }
    Ok(())
}

fn action(
    tx: &Transaction<'_>,
    goal: &GoalSnapshot,
    writer: &str,
    record: &ResultRecord,
    finding: &Finding,
    budget: u8,
) -> Result<Action> {
    let check = &record.evidence;
    let i = check.criterion;
    let prior = repair_store::load(tx, &goal.id, goal.revision, i)?;
    let verified = if *finding == Finding::Pass {
        Action::Confirmed
    } else {
        Action::Reproduce
    };
    let (seq, history) = match prior {
        None if check.outcome == Outcome::Passed => return Ok(verified),
        None => WorkspaceDb::advance_in(
            tx,
            goal,
            i,
            0,
            Event::Start {
                budget: Some(budget),
            },
        )?,
        Some((seq, history, _)) if history.is_pending() => {
            if history.active() != Some((writer, check.candidate_sha.as_str())) {
                return invalid("repair attempt does not own this candidate");
            }
            WorkspaceDb::advance_in(
                tx,
                goal,
                i,
                seq,
                Event::Verify {
                    attempt: writer.into(),
                },
            )?
        }
        Some((seq, history, count)) => {
            if history.terminal() == Some(&Terminal::Accepted) && check.outcome == Outcome::Passed {
                return Ok(verified);
            }
            if history.terminal().is_none() && goal.checks[count..].iter().any(|e| e.criterion == i)
            {
                return Ok(Action::Escalate {
                    history,
                    intervention: "Reconcile changed evidence before continuing this repair."
                        .into(),
                });
            }
            (seq, history)
        }
    };
    match history.terminal(){
        Some(Terminal::Accepted) if check.outcome==Outcome::Passed=>Ok(verified),
        Some(reason)=>Ok(Action::Escalate{
            intervention:format!("Review the unresolved criterion and last verified candidate ({}) before another attempt.",reason.reason()),history}),
        None=>Ok(Action::Repair{seq,remaining:history.remaining()}),
    }
}

fn settled(
    ticket: Uuid,
    passed: bool,
    digest: &str,
    finished: &BTreeMap<Uuid, String>,
    aborted: &BTreeSet<Uuid>,
) -> Result<()> {
    if (passed && finished.get(&ticket).map(String::as_str) == Some(digest))
        || (!passed && aborted.contains(&ticket))
    {
        return Ok(());
    }
    invalid("missing exact scheduler settlement")
}

impl WorkspaceDb {
    pub fn candidate_reconciliation(&self, b: &Batch) -> Result<Option<Reconciliation>> {
        let mut db = self.goals_mutex()?;
        let tx = db.transaction()?;
        ledger::require(&tx, b)?;
        let result = saved(&tx, b.id())?;
        if let Some(ref r) = result {
            let (id, rev) = b.plan().goal();
            let goal = load_snapshot(&tx, id, Some(rev))?;
            crate::db::goals::residents::ux::require_visual(&tx, &goal, &r.writer, b)?;
            if critique::read(&tx, b)?.writer != r.writer || goal.version != r.version {
                return invalid("candidate reconciliation superseded");
            }
        }
        Ok(result)
    }

    pub(crate) fn reconcile_checks(
        &self,
        b: &Batch,
        budget: u8,
        finished: &BTreeMap<Uuid, String>,
        aborted: &BTreeSet<Uuid>,
    ) -> Result<Reconciliation> {
        let mut db = self.goals_mutex()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        ledger::require(&tx, b)?;
        let review = critique::read(&tx, b)?;
        let (id, rev) = b.plan().goal();
        let mut goal = load_snapshot(&tx, id, Some(rev))?;
        let mismatch =
            crate::db::goals::residents::ux::require_visual(&tx, &goal, &review.writer, b)?;
        if let Some(prior) = saved(&tx, b.id())? {
            if goal.version != prior.version || review.writer != prior.writer {
                return invalid("reconciliation superseded");
            }
            return Ok(prior);
        }
        let (Some(request), Some(Verdict::Assessed { assessment, digest })) =
            (review.request, review.verdict)
        else {
            return invalid("independent critique missing or blocked");
        };
        settled(
            request.ticket,
            assessment.recommends(),
            &digest,
            finished,
            aborted,
        )?;
        let records = ledger::records(&tx, b)?;
        if records.len() != goal.spec.criteria.len()
            || assessment.findings.len() != records.len()
            || !(2..=4).contains(&budget)
        {
            return invalid("all checks and a bounded repair policy required");
        }
        for (i, r) in records.iter().enumerate() {
            let e = &r.evidence;
            if e.criterion != i
                || e.outcome == Outcome::NotRun
                || e.candidate_sha != b.plan().candidate().sha
            {
                return invalid("required check missing or stale");
            }
            settled(
                r.ticket,
                e.outcome == Outcome::Passed,
                &e.digest,
                finished,
                aborted,
            )?;
            if goal.checks.iter().rev().find(|prior| prior.criterion == i) != Some(e) {
                goal = Self::record_check_in(&tx, id, goal.version, rev, e.clone())?;
            }
        }
        let mut criteria = Vec::new();
        for (record, observation) in records.into_iter().zip(assessment.findings) {
            let mut action = action(
                &tx,
                &goal,
                &review.writer,
                &record,
                &observation.finding,
                budget,
            )?;
            // Never synthesize failed technical evidence from a UX report.
            if mismatch == Some(record.evidence.criterion) && action == Action::Confirmed {
                action = Action::Reproduce;
            }
            criteria.push(Assessment {
                unit: record.unit,
                evidence: record.evidence,
                observation,
                action,
            });
        }
        let result = Reconciliation {
            batch: b.id(),
            writer: review.writer,
            version: goal.version,
            criteria,
        };
        tx.execute(
            "INSERT INTO candidate_reconciliations(batch,result) VALUES(?1,?2)",
            params![b.id().to_string(), serde_json::to_string(&result)?],
        )?;
        tx.commit()?;
        Ok(result)
    }
}

impl Batch {
    pub fn repair_ref(&self, criterion: usize) -> String {
        format!("repair/{}/{}", self.id(), criterion)
    }
}
/// Recheck in the worker-transfer transaction. A direct, unscheduled
/// repair must not supersede an unresolved strict review.
pub(in crate::db::goals) fn require_repair(
    db: &Connection,
    goal: &GoalSnapshot,
    expected: Option<Uuid>,
    trace: &str,
    seq: i64,
    check: &Evidence,
) -> Result<()> {
    let strict = strict_review(db, goal)?;
    if !strict && expected.is_none() {
        return Ok(());
    }
    let Some(batch) = ledger::latest(db, &goal.id, goal.revision)? else {
        return invalid("missing repair batch");
    };
    let Some(result) = saved(db, batch.id())? else {
        return invalid("unreconciled repair");
    };
    if expected!=Some(batch.id()) || result.writer!=trace || result.version!=goal.version ||
        !result.criteria.get(check.criterion).is_some_and(|c|c.evidence==*check &&
            matches!(c.action,Action::Repair{seq:chosen,remaining} if chosen==seq && remaining>0)){
        return invalid("repair no longer authorized by this assessment")
    }
    Ok(())
}

impl WorkspaceDb {
    /// A transport receipt alone cannot release downstream dependencies.
    /// The exact reviewed write must have been applied and pinned.
    pub(crate) fn require_integrated_repair(
        &self,
        trace: &str,
        reference: &str,
        path: &str,
        digest: &str,
    ) -> Result<()> {
        let db = self.goals_mutex()?;
        let ok: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM resident_handoffs h
             JOIN resident_writers w ON w.trace=h.successor
             JOIN goals g ON g.id=w.goal_id AND g.revision=w.revision
             JOIN goal_operations o ON o.trace=w.trace AND o.kind='repair'
             JOIN goal_repair_reviews r ON r.operation_id=o.id
             JOIN candidate_critiques c ON c.writer=h.previous
             JOIN candidate_reconciliations a ON a.batch=c.batch
             WHERE w.trace=?1 AND w.candidate IS NOT NULL AND w.candidate<>h.candidate
               AND o.receipt IS NOT NULL AND h.approved_path=?2 AND r.review_digest=?3
               AND ('repair/'||a.batch||'/'||h.criterion)=?4)",
            params![trace, path, digest, reference],
            |r| r.get(0),
        )?;
        if !ok {
            return invalid("repair is not pinned with this reviewed digest");
        }
        Ok(())
    }
}

pub(in crate::db::goals) fn repair_source(
    db: &Connection,
    goal: &str,
    rev: i64,
    reference: &str,
) -> Result<Option<String>> {
    let Some(batch) = ledger::latest(db, goal, rev)? else {
        return Ok(None);
    };
    let Some(result) = saved(db, batch.id())? else {
        return Ok(None);
    };
    if result.criteria.iter().any(|c| {
        batch.repair_ref(c.evidence.criterion) == reference
            && matches!(c.action, Action::Repair { remaining: 1.., .. })
    }) {
        Ok(Some(result.writer))
    } else {
        Ok(None)
    }
}
