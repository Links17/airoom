use super::*;
pub(super) fn check_refs(db: &Connection, unit: &Unit) -> Result<()> {
    for r in &unit.refs {
        let retired: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM admission_retired WHERE reference = ?1)",
            params![r],
            |row| row.get(0),
        )?;
        if retired {
            return Err(invalid("reference is retired"));
        }
    }
    Ok(())
}

impl Scheduler<'_> {
    /// Atomically bar new pins for this exact immutable snapshot generation.
    /// Only covers this ledger. Physical deletion requires exclusive ownership
    /// and independent checks for non-scheduler references.
    pub fn retire_reference(&mut self, key: &str) -> Result<()> {
        if key.len() > 1024 || !key.split('/').all(resources::key) {
            return Err(invalid("invalid reference key"));
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if pinned(&tx, key)? {
            return Err(invalid("reference is still in use"));
        }
        tx.execute(
            "INSERT OR IGNORE INTO admission_retired(reference) VALUES (?1)",
            params![key],
        )?;
        tx.commit()?;
        Ok(())
    }
}

pub(super) fn pinned(db: &Connection, key: &str) -> Result<bool> {
    Ok(ledger::entries(db)?.iter().any(|e| {
        matches!(
            e.state,
            State::Queued | State::Held { .. } | State::Finished { retained: true, .. }
        ) && e.job.unit.refs.iter().any(|r| r == key)
    }))
}
