//! The host quiesces a writer before capture. The goal journal binds the full
//! lease and observed input digest, while patch bytes live in provider storage.
use super::super::{
    supervision,
    worktrees::provider::{Capability, Checkpoint, DurableProvider},
};
use super::{invalid, journal, Claim, Entry, Intent, Kind, Lease, WorkspaceDb};
use crate::error::Result;
use rusqlite::{params, Connection, Transaction, TransactionBehavior};

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS goal_checkpoints(
            operation TEXT PRIMARY KEY NOT NULL REFERENCES goal_operations(id),
            source_json TEXT NOT NULL,
            checking_source INTEGER NOT NULL DEFAULT 1,
            checking_target INTEGER NOT NULL DEFAULT 0,
            restore_output TEXT, restore_owner TEXT, restored_json TEXT,
            CHECK ((restore_output IS NULL)=(restore_owner IS NULL)),
            CHECK (restored_json IS NULL OR restore_output IS NOT NULL)
        );",
    )?;
    Ok(())
}

fn entry(claim: &Claim) -> Result<&Entry> {
    match claim {
        Claim::Execute(e) | Claim::Reconcile(e) | Claim::Finished(e) => Ok(e),
        _ => Err(invalid("unexpected checkpoint claim")),
    }
}

pub(super) fn bind(tx: &Transaction<'_>, claim: &Claim, source: &Lease) -> Result<()> {
    let id = &entry(claim)?.id;
    if matches!(claim, Claim::Execute(_)) {
        tx.execute(
            "INSERT INTO goal_checkpoints(operation,source_json) VALUES(?1,?2)",
            params![id, serde_json::to_string(source)?],
        )?;
    } else {
        let saved: String = tx.query_row(
            "SELECT source_json FROM goal_checkpoints WHERE operation=?1",
            [id],
            |r| r.get(0),
        )?;
        if serde_json::from_str::<Lease>(&saved)? != *source {
            return Err(invalid("checkpoint source mismatch"));
        }
    }
    Ok(())
}

struct Record {
    entry: Entry,
    source: Lease,
    target: Option<Lease>,
}

fn load(conn: &Connection, id: &str) -> Result<Record> {
    let (json, receipt, source, target): (String, Option<String>, String, Option<String>) = conn
        .query_row(
            "SELECT o.intent_json,o.receipt,c.source_json,c.restored_json
         FROM goal_checkpoints c JOIN goal_operations o ON c.operation=o.id
         JOIN goal_attempts a ON a.trace=o.trace
         JOIN goals g ON g.id=a.goal_id AND g.revision=a.revision
         WHERE o.id=?1 AND o.kind='checkpoint'
         AND NOT EXISTS(SELECT 1 FROM resident_handoffs WHERE previous=a.trace)",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
    let source: Lease = serde_json::from_str(&source)?;
    let intent: Intent = serde_json::from_str(&json)?;
    if intent
        != Intent::new(
            &intent.trace,
            Kind::Checkpoint,
            &source,
            &intent.input_digest,
        )?
        || receipt.as_ref().is_some_and(|d| d != &intent.input_digest)
    {
        return Err(invalid("inconsistent checkpoint record"));
    }
    supervision::allow_trace(conn, &intent.trace)?;
    Ok(Record {
        entry: Entry {
            id: id.into(),
            intent,
            receipt,
        },
        source,
        target: target.as_deref().map(serde_json::from_str).transpose()?,
    })
}

fn inspect(provider: &dyn DurableProvider, source: &Lease) -> Result<Checkpoint> {
    provider.validate(source)?;
    let bytes = provider.inspect(source)?;
    provider.validate(source)?;
    Ok(Checkpoint::new(source, bytes))
}

fn verify(cp: &Checkpoint, record: &Record) -> Result<()> {
    if cp.source() != &record.source || cp.digest() != record.entry.intent.input_digest {
        return Err(invalid(
            "checkpoint or overlay changed, preserve the workspace",
        ));
    }
    Ok(())
}

/// Restart information for a host that has no room or in-memory provider handle.
/// Resolve the provider through the trusted registry, never from model input.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingCheckpoint {
    pub operation: String,
    pub trace: String,
    pub source: Lease,
    pub check_source: bool,
    pub restore: Option<RestoreRequest>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RestoreRequest {
    pub output: String,
    pub owner: String,
}

pub(in crate::db::goals) fn ready(conn: &Connection, trace: &str) -> Result<()> {
    let pending: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM goal_checkpoints c JOIN goal_operations o ON c.operation=o.id
          JOIN goal_attempts a ON a.trace=o.trace
          WHERE a.goal_id=(SELECT goal_id FROM goal_attempts WHERE trace=?1)
          AND (c.checking_source=1 OR c.checking_target=1))",
        [trace],
        |row| row.get(0),
    )?;
    if pending {
        return Err(invalid("reconcile checkpoint before writing"));
    }
    Ok(())
}

impl WorkspaceDb {
    pub fn pending_workspace_checkpoints(&self) -> Result<Vec<PendingCheckpoint>> {
        let conn = self.goals_mutex()?;
        Self::pending_workspace_checkpoints_in(&conn)
    }

    pub(in crate::db::goals) fn pending_workspace_checkpoints_in(
        conn: &Connection,
    ) -> Result<Vec<PendingCheckpoint>> {
        let mut stmt = conn.prepare(
            "SELECT c.operation,o.trace,c.source_json,c.checking_source,c.checking_target,
             c.restore_output,c.restore_owner FROM goal_checkpoints c
             JOIN goal_operations o ON c.operation=o.id
             WHERE c.checking_source=1 OR c.checking_target=1 ORDER BY c.rowid",
        )?;
        let mut rows = stmt.query([])?;
        let mut items = Vec::new();
        while let Some(row) = rows.next()? {
            items.push(PendingCheckpoint {
                operation: row.get(0)?,
                trace: row.get(1)?,
                source: serde_json::from_str(&row.get::<_, String>(2)?)?,
                check_source: row.get(3)?,
                restore: if row.get(4)? {
                    Some(RestoreRequest {
                        output: row.get(5)?,
                        owner: row.get(6)?,
                    })
                } else {
                    None
                },
            });
        }
        Ok(items)
    }

    /// Inspect only. Persist the request and the operation key together before
    /// the provider receives permission to create a durable checkpoint.
    pub fn begin_workspace_checkpoint(
        &self,
        trace: &str,
        provider: &dyn DurableProvider,
        source: &Lease,
    ) -> Result<String> {
        if !provider.supports(Capability::Checkpoint)
            || !provider.supports(Capability::Inspect)
            || source.identity.expected_head != source.identity.baseline
        {
            return Err(invalid("workspace cannot be checkpointed at this base"));
        }
        let before = inspect(provider, source)?;
        let claim = self.claim_operation(trace, Kind::Checkpoint, source, before.digest(), true)?;
        Ok(entry(&claim)?.id.clone())
    }

    /// Lookup is authoritative. Only a provider supporting a conditional,
    /// idempotent save may fill a missing artifact before its first receipt.
    pub fn resume_workspace_checkpoint(
        &self,
        id: &str,
        provider: &dyn DurableProvider,
    ) -> Result<Entry> {
        let record = {
            let mut conn = self.goals_mutex()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let record = load(&tx, id)?;
            tx.execute(
                "UPDATE goal_checkpoints SET checking_source=1 WHERE operation=?1",
                [id],
            )?;
            tx.commit()?;
            record
        };
        let expected = &record.entry.intent.input_digest;
        let cp = match provider.lookup(id)? {
            Some(cp) => cp,
            None if record.entry.receipt.is_none() => {
                verify(&inspect(provider, &record.source)?, &record)?;
                provider.save_once(id, &record.source, expected)?
            }
            None => return Err(invalid("recorded checkpoint missing from provider")),
        };
        verify(&cp, &record)?;
        verify(&inspect(provider, &record.source)?, &record)?;
        let mut conn = self.goals_mutex()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let live = load(&tx, id)?;
        verify(&cp, &live)?;
        let done = journal::finish(&tx, id, cp.digest())?;
        tx.execute(
            "UPDATE goal_checkpoints SET checking_source=0 WHERE operation=?1",
            [id],
        )?;
        tx.commit()?;
        Ok(done)
    }

    /// Never modify the source overlay. A missing payload or mismatched
    /// restore cannot redirect execution to the project root.
    pub fn restore_workspace_checkpoint(
        &self,
        id: &str,
        provider: &dyn DurableProvider,
        output: &str,
        owner: &str,
    ) -> Result<Lease> {
        if !provider.supports(Capability::Restore)
            || !provider.supports(Capability::Inspect)
            || [output, owner]
                .iter()
                .any(|s| s.is_empty() || s.trim() != *s)
        {
            return Err(invalid("unsupported restore request"));
        }
        let record = {
            let mut conn = self.goals_mutex()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let record = load(&tx, id)?;
            if record.entry.receipt.is_none() || record.source.output == output {
                return Err(invalid(
                    "restore requires a recorded checkpoint and fresh output",
                ));
            }
            let changed = tx.execute(
                "UPDATE goal_checkpoints SET restore_output=?2,restore_owner=?3,checking_target=1
                 WHERE operation=?1 AND (restore_output IS NULL OR (restore_output=?2 AND restore_owner=?3))",
                params![id, output, owner],
            )?;
            if changed != 1 {
                return Err(invalid("restore request already pinned"));
            }
            tx.commit()?;
            record
        };
        let cp = provider
            .lookup(id)?
            .ok_or_else(|| invalid("missing checkpoint artifact"))?;
        verify(&cp, &record)?;
        provider.prepare(&record.source.identity.baseline)?;
        let target = match &record.target {
            Some(lease) => lease.clone(),
            None => provider.restore_once(id, &cp, output, owner)?,
        };
        let src = &record.source.identity;
        let dst = &target.identity;
        if target.output != output
            || target.owner != owner
            || target.generation < 1
            || dst.provider != src.provider
            || dst.repository != src.repository
            || dst.baseline != src.baseline
            || dst.expected_head != src.baseline
            || dst.workspace == src.workspace
            || dst.path == src.path
            || dst.branch == src.branch
        {
            return Err(invalid("different or modified restore target"));
        }
        provider.validate_restore(&target, &cp)?;
        let mut conn = self.goals_mutex()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let live = load(&tx, id)?;
        verify(&cp, &live)?;
        let encoded = serde_json::to_string(&target)?;
        if tx.execute(
            "UPDATE goal_checkpoints SET restored_json=?2,checking_target=0
             WHERE operation=?1 AND restore_output=?3 AND restore_owner=?4
             AND (restored_json IS NULL OR restored_json=?2)",
            params![id, encoded, output, owner],
        )? != 1
        {
            return Err(invalid("another target recorded"));
        }
        tx.commit()?;
        Ok(target)
    }
}
