//! Crash recovery for host-owned operations. Only Execute permits a first
//! call. A missing receipt always requires reconciliation by operation ID.
//! Provider calls run outside the goal transaction. The operation journal
//! stores no prompts or patch bytes.
mod checkpoints;
pub(super) use checkpoints::ready as checkpoint_ready;
pub use checkpoints::{PendingCheckpoint, RestoreRequest};
pub mod effects;
mod journal;
pub(super) use journal::notices;
mod repair;

use super::{leases::Lease, WorkspaceDb};
use crate::error::{AiRoomError, Result};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    External,
    Checkpoint,
    Repair,
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Intent {
    pub trace: String,
    pub kind: Kind,
    pub workspace: String,
    pub generation: i64,
    pub provider: String,
    pub baseline: String,
    pub input_digest: String,
}

impl Intent {
    fn new(trace: &str, kind: Kind, lease: &Lease, input_digest: &str) -> Result<Self> {
        let id = &lease.identity;
        if trace.trim().is_empty()
            || id.provider.trim().is_empty()
            || id.workspace.trim().is_empty()
            || lease.generation < 1
            || !(super::is_hex(&id.baseline, 40) || super::is_hex(&id.baseline, 64))
            || !super::is_hex(input_digest, 64)
        {
            return Err(invalid("incomplete operation identity"));
        }
        Ok(Self {
            trace: trace.into(),
            kind,
            workspace: id.workspace.clone(),
            generation: lease.generation,
            provider: id.provider.clone(),
            baseline: id.baseline.clone(),
            input_digest: input_digest.to_ascii_lowercase(),
        })
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Entry {
    pub id: String,
    pub intent: Intent,
    pub receipt: Option<String>,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Claim {
    Execute(Entry),
    InspectFailure {
        goal: String,
        revision: i64,
        trace: String,
    },
    InspectCandidate {
        goal: String,
        revision: i64,
        trace: String,
        candidate: String,
    },
    Reconcile(Entry),
    Finished(Entry),
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Notice {
    pub seq: i64,
    pub id: String,
    pub finished: bool,
}

fn invalid(message: &str) -> AiRoomError {
    AiRoomError::InvalidInput(message.into())
}

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    journal::migrate(conn)?;
    effects::migrate(conn)?;
    repair::migrate(conn)?;
    checkpoints::migrate(conn)
}

// The writer remains reserved until both the receipt and the host pin
// exist. The receipt alone says nothing about an accepted candidate.
pub(super) fn unresolved(conn: &Connection, goal_id: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT o.id FROM goal_operations o JOIN goal_attempts a ON a.trace=o.trace
         LEFT JOIN resident_writers w ON w.trace=a.trace
         WHERE a.goal_id=?1 AND (o.receipt IS NULL OR EXISTS(
                SELECT 1 FROM goal_checkpoints c WHERE c.operation=o.id
                AND (c.checking_source=1 OR c.checking_target=1)) OR
            (o.kind='repair' AND w.trace IS NOT NULL AND w.candidate IS NULL))
         ORDER BY o.rowid LIMIT 1",
            [goal_id],
            |r| r.get(0),
        )
        .optional()?)
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum Recovery {
    InspectProcess {
        goal: String,
        revision: i64,
        trace: String,
    },
    InspectProposal {
        goal: String,
        revision: i64,
        trace: String,
    },
    InspectFailure {
        goal: String,
        revision: i64,
        trace: String,
    },
    InspectCandidate {
        goal: String,
        revision: i64,
        trace: String,
        candidate: String,
    },
    Reconcile(Entry),
}

impl WorkspaceDb {
    /// A read-only inventory, including unpolled claims and lost proposal
    /// payloads. Never assume that an incomplete attempt is still running.
    pub fn goal_recovery_queue(&self) -> Result<Vec<Recovery>> {
        let conn = self.goals_mutex()?;
        Self::goal_recovery_queue_in(&conn)
    }

    pub(in crate::db::goals) fn goal_recovery_queue_in(conn: &Connection) -> Result<Vec<Recovery>> {
        let mut stmt = conn.prepare(
            "SELECT a.goal_id,a.revision,a.trace,a.completion_json,o.id,o.intent_json,o.receipt,w.candidate
             FROM goal_attempts a
             JOIN goals g ON g.id=a.goal_id
             LEFT JOIN resident_writers w ON w.trace=a.trace
             LEFT JOIN goal_operations o ON o.trace=a.trace AND
                 (o.receipt IS NULL OR EXISTS(
                SELECT 1 FROM goal_checkpoints c WHERE c.operation=o.id
                AND (c.checking_source=1 OR c.checking_target=1)) OR
                (o.kind='repair' AND w.trace IS NOT NULL AND w.candidate IS NULL))
             WHERE NOT EXISTS(SELECT 1 FROM goal_replacements WHERE previous=a.trace)
             AND (a.completion_json IS NULL OR (w.trace IS NOT NULL AND a.revision=g.revision)
                 OR o.id IS NOT NULL)
             ORDER BY a.sequence,o.rowid"
        )?;
        let mut rows = stmt.query([])?;
        let mut work = Vec::new();
        let mut last = None;
        while let Some(row) = rows.next()? {
            let (goal, revision, trace, completion): (String, i64, String, Option<String>) =
                (row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?);
            let id: Option<String> = row.get(4)?;
            if last.as_ref() != Some(&trace) && completion.is_none() {
                work.push(Recovery::InspectProcess {
                    goal: goal.clone(),
                    revision,
                    trace: trace.clone(),
                });
            }
            last = Some(trace.clone());
            if let Some(id) = id {
                work.push(Recovery::Reconcile(Entry {
                    id,
                    intent: serde_json::from_str(&row.get::<_, String>(5)?)?,
                    receipt: row.get(6)?,
                }));
            } else if let Some(json) = completion {
                let completion: super::attempts::Completion = serde_json::from_str(&json)?;
                let candidate: Option<String> = row.get(7)?;
                work.push(if completion.failure.is_some() {
                    Recovery::InspectFailure {
                        goal,
                        revision,
                        trace,
                    }
                } else if let Some(candidate) = candidate {
                    Recovery::InspectCandidate {
                        goal,
                        revision,
                        trace,
                        candidate,
                    }
                } else {
                    Recovery::InspectProposal {
                        goal,
                        revision,
                        trace,
                    }
                });
            }
        }
        Ok(work)
    }

    /// Resolve notice IDs after a restart without fetching raw worker text.
    pub fn goal_operation(&self, id: &str) -> Result<Entry> {
        let conn = self.goals_mutex()?;
        let (json, receipt): (String, Option<String>) = conn.query_row(
            "SELECT intent_json,receipt FROM goal_operations WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok(Entry {
            id: id.to_owned(),
            intent: serde_json::from_str(&json)?,
            receipt,
        })
    }

    /// The host validates the provider and lease before requesting the
    /// checkpoint or external operation. One operation per kind and trace.
    pub fn claim_goal_operation(
        &self,
        trace: &str,
        kind: Kind,
        lease: &Lease,
        input_digest: &str,
    ) -> Result<Claim> {
        if kind == Kind::Repair {
            return Err(invalid("repairs need a reviewed preview"));
        }
        self.claim_operation(trace, kind, lease, input_digest, false)
    }

    fn claim_operation(
        &self,
        trace: &str,
        kind: Kind,
        lease: &Lease,
        input_digest: &str,
        managed: bool,
    ) -> Result<Claim> {
        let intent = Intent::new(trace, kind, lease, input_digest)?;
        let mut conn = self.goals_mutex()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let row: Option<(String, Option<String>, Option<String>, Option<i64>)> = tx
            .query_row(
                "SELECT r.spec_json,h.candidate,h.workspace,h.lease_generation
             FROM goal_attempts a JOIN goals g ON g.id=a.goal_id AND g.revision=a.revision
             JOIN goal_revisions r ON r.goal_id=g.id AND r.revision=g.revision
             LEFT JOIN resident_handoffs h ON h.successor=a.trace
             WHERE a.trace=?1 AND NOT EXISTS(SELECT 1 FROM resident_handoffs WHERE previous=a.trace)
             AND NOT EXISTS(SELECT 1 FROM goal_replacements WHERE previous=a.trace)",
                [trace],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()?;
        let (json, base, workspace, generation) =
            row.ok_or_else(|| invalid("unknown or stale operation attempt"))?;
        let spec: super::GoalSpec = serde_json::from_str(&json)?;
        if base.as_deref().unwrap_or(&spec.baseline_commit) != intent.baseline
            || workspace.is_some_and(|id| id != intent.workspace)
            || generation.is_some_and(|v| v != intent.generation)
        {
            return Err(invalid("operation differs from the attempt workspace"));
        }
        let claim = journal::claim(&tx, &intent)?;
        if matches!(claim, Claim::Execute(_)) {
            super::supervision::allow_trace(&tx, trace)?;
            checkpoint_ready(&tx, trace)?;
        }
        if managed {
            checkpoints::bind(&tx, &claim, lease)?;
        }
        tx.commit()?;
        Ok(claim)
    }

    /// Record an independently confirmed receipt digest. Late callbacks for
    /// a previous revision cannot advance the current goal.
    pub fn finish_goal_operation(&self, id: &str, receipt_digest: &str) -> Result<Entry> {
        if !super::is_hex(receipt_digest, 64) {
            return Err(invalid("receipt must be a SHA256 digest"));
        }
        let mut conn = self.goals_mutex()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM goal_checkpoints WHERE operation=?1)",
            [id],
            |r| r.get::<_, bool>(0),
        )? {
            return Err(invalid(
                "managed checkpoint requires provider reconciliation",
            ));
        }
        let entry = journal::finish(&tx, id, &receipt_digest.to_ascii_lowercase())?;
        if entry.intent.kind == Kind::Repair {
            return Err(invalid("repair receipt requires workspace validation"));
        }
        let current: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM goal_attempts a JOIN goals g ON g.id=a.goal_id
             WHERE a.trace=?1 AND g.revision=a.revision)",
            params![entry.intent.trace],
            |row| row.get(0),
        )?;
        if !current {
            return Err(invalid("stale operation receipt"));
        }
        tx.commit()?;
        Ok(entry)
    }

    /// Startup reads are independent of rooms and never retry an effect.
    pub fn unfinished_goal_operations(&self) -> Result<Vec<Entry>> {
        let conn = self.goals_mutex()?;
        journal::unfinished(&conn)
    }

    pub fn pending_goal_notices(&self, after: i64) -> Result<Vec<Notice>> {
        let conn = self.goals_mutex()?;
        journal::notices(&conn, after)
    }

    /// Notification delivery never accepts a worker result.
    pub fn mark_goal_notice_delivered(&self, seq: i64) -> Result<()> {
        let conn = self.goals_mutex()?;
        journal::delivered(&conn, seq)
    }
}
