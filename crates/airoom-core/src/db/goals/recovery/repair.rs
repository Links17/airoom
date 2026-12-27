//! A repair intent records only identity and digests. Never infer a
//! successful application from an acknowledgement or a model transcript.
use super::super::{
    leases::Lease,
    worktrees::provider::{text_patch::inspect_applied, GitProvider},
    WorkspaceDb,
};
use super::{invalid, journal, Claim, Intent, Kind};
use crate::error::Result;
use rusqlite::{params, Connection, TransactionBehavior};
use sha2::{Digest, Sha256};

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS goal_repair_reviews (
            operation_id TEXT PRIMARY KEY NOT NULL REFERENCES goal_operations(id),
            review_digest TEXT NOT NULL
        );",
    )?;
    Ok(())
}

fn current_path(conn: &Connection, intent: &Intent) -> Result<String> {
    let path = conn.query_row(
        "SELECT h.approved_path FROM resident_handoffs h
         JOIN resident_writers w ON w.trace=h.successor
         JOIN goals g ON g.id=w.goal_id AND g.revision=w.revision
         JOIN goal_attempts a ON a.trace=w.trace
         WHERE w.trace=?1 AND w.candidate IS NULL AND a.completion_json IS NOT NULL
           AND h.workspace=?2 AND h.lease_generation=?3 AND h.candidate=?4",
        params![
            intent.trace,
            intent.workspace,
            intent.generation,
            intent.baseline
        ],
        |r| r.get(0),
    )?;
    Ok(path)
}

impl WorkspaceDb {
    pub(in crate::db::goals) fn start_reviewed_write(
        &self,
        trace: &str,
        lease: &Lease,
        path: &str,
        after: &str,
        digest: &str,
    ) -> Result<()> {
        let expected = format!("{:x}", Sha256::digest(after.as_bytes()));
        let intent = Intent::new(trace, Kind::Repair, lease, &expected)?;
        let mut conn = self.goals_mutex()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        super::super::supervision::accepted(&tx, trace)?;
        if current_path(&tx, &intent)? != path {
            return Err(invalid("repair path changed"));
        }
        let Claim::Execute(op) = journal::claim(&tx, &intent)? else {
            return Err(invalid(
                "reconcile existing repair before any further write",
            ));
        };
        tx.execute(
            "INSERT INTO goal_repair_reviews(operation_id,review_digest) VALUES (?1,?2)",
            params![op.id, digest],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(in crate::db::goals) fn inspect_reviewed_write(
        &self,
        trace: &str,
        provider: &GitProvider<'_>,
        lease: &Lease,
    ) -> Result<(String, String)> {
        let (id, intent, path) = {
            let conn = self.goals_mutex()?;
            let (id, json): (String, String) = conn.query_row(
                "SELECT o.id,o.intent_json FROM goal_operations o
                 JOIN goal_repair_reviews r ON r.operation_id=o.id
                 WHERE o.trace=?1 AND o.kind='repair'",
                [trace],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let saved: Intent = serde_json::from_str(&json)?;
            let expected = Intent::new(trace, Kind::Repair, lease, &saved.input_digest)?;
            if saved != expected {
                return Err(invalid("repair lease changed"));
            }
            let path = current_path(&conn, &saved)?;
            (id, saved, path)
        };
        // No database transaction across filesystem or provider work.
        let text = inspect_applied(provider, lease, &path, &intent.input_digest).map_err(|_| {
            invalid("cannot confirm the exact reviewed overlay; preserve the workspace")
        })?;
        let mut conn = self.goals_mutex()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if current_path(&tx, &intent)? != path
            || journal::finish(&tx, &id, &intent.input_digest)?.intent != intent
        {
            return Err(invalid("repair changed during reconciliation"));
        }
        tx.commit()?;
        Ok((path, text))
    }
}
