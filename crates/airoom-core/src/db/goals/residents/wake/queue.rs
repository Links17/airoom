use super::*;
use crate::db::goals::{residents::BugJob, GoalSnapshot};

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Pending {
    pub source: String,
    pub item: String,
    pub goal: String,
    pub owner: Uuid,
    pub revision: i64,
    pub fingerprint: String,
    /// False for an update routed to the current owner. Never reissue the
    /// initial writer to handle a subsequent source change.
    pub initial: bool,
    pub eligible: bool,
}
impl Pending {
    pub fn unit(&self) -> String {
        format!("wake-{}", self.goal)
    }
}
fn current(db: &Connection, owner: Uuid, goal: &str) -> Result<Option<Pending>> {
    Ok(db
        .query_row(
            "SELECT source,item,latest,fingerprint,acknowledged,eligible FROM resident_assignments
        WHERE owner=?1 AND goal=?2 AND acknowledged<latest",
            params![owner.to_string(), goal],
            |r| {
                Ok(Pending {
                    source: r.get(0)?,
                    item: r.get(1)?,
                    goal: goal.into(),
                    owner,
                    revision: r.get(2)?,
                    fingerprint: r.get(3)?,
                    initial: r.get::<_, i64>(4)? == 0,
                    eligible: r.get(5)?,
                })
            },
        )
        .optional()?)
}

impl WorkspaceDb {
    /// A lost response can always be recovered from this inbox. Only a
    /// successful workspace claim acknowledges the initial assignment.
    pub fn pending_wakes(&self, owner: Uuid) -> Result<Vec<Pending>> {
        let mut db = self.goals_mutex()?;
        let tx = db.transaction()?;
        let mut stmt=tx.prepare("SELECT goal FROM resident_assignments WHERE owner=?1 AND acknowledged<latest ORDER BY rowid")?;
        let mut result = Vec::new();
        for id in stmt.query_map([owner.to_string()], |r| r.get::<_, String>(0))? {
            if let Some(item) = current(&tx, owner, &id?)? {
                result.push(item)
            }
        }
        Ok(result)
    }

    pub(crate) fn wake_binding_enabled(&self, owner: Uuid, goal: &str, now: i64) -> Result<bool> {
        let mut db = self.goals_mutex()?;
        let tx = db.transaction()?;
        let Some(s) = load(&tx, owner)? else {
            return Ok(false);
        };
        Ok(enabled(&tx,&s,now)? && tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM resident_assignments WHERE owner=?1 AND goal=?2 AND eligible=1)",
            params![owner.to_string(),goal],|r|r.get::<_,bool>(0))?)
    }
    pub(crate) fn wake_ready(&self, owner: Uuid, goal: &str, now: i64) -> Result<bool> {
        let mut db = self.goals_mutex()?;
        let tx = db.transaction()?;
        let Some(s) = load(&tx, owner)? else {
            return Ok(false);
        };
        Ok(enabled(&tx, &s, now)?
            && report::eligible(&tx, goal, &s)?
            && current(&tx, owner, goal)?.is_some_and(|p| p.initial && p.eligible))
    }
    pub(crate) fn acknowledge_update(
        &self,
        stamp: Stamp,
        item: &Pending,
        trace: &str,
        now: i64,
    ) -> Result<bool> {
        let mut db = self.goals_mutex()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_host(&tx, stamp)?;
        let s = load(&tx, item.owner)?.ok_or_else(|| invalid("missing schedule"))?;
        if item.initial
            || current(&tx, item.owner, &item.goal)?.as_ref() != Some(item)
            || !enabled(&tx, &s, now)?
        {
            return Ok(false);
        }
        let changed=tx.execute("UPDATE resident_assignments SET acknowledged=latest WHERE goal=?1
            AND EXISTS(SELECT 1 FROM resident_writers w JOIN goals g ON g.id=w.goal_id AND g.revision=w.revision
            WHERE w.goal_id=?1 AND w.trace=?2 AND w.binding_id=?3)",params![item.goal,trace,item.owner.to_string()])?;
        tx.commit()?;
        Ok(changed == 1)
    }
}

/// Runs inside the existing dispatch transaction. Rollback restores both
/// the inbox and the writer. A later source update survives the first claim.
pub(in crate::db::goals::residents) fn claim(
    db: &Connection,
    goal: &GoalSnapshot,
    job: &BugJob<'_>,
) -> Result<()> {
    let owner: Option<(String, bool)> = db
        .query_row(
            "SELECT owner,eligible FROM resident_assignments WHERE goal=?1",
            [&goal.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((id, eligible)) = owner else {
        return Ok(());
    };
    let s = load(db, job.owner)?.ok_or_else(|| invalid("assignment owner missing"))?;
    if !eligible
        || !report::eligible(db, &goal.id, &s)?
        || id != job.owner.to_string()
        || !enabled(
            db,
            &s,
            job.now_ms.max(chrono::Utc::now().timestamp_millis()),
        )?
        || s.binding_version != job.binding_version
    {
        return Err(invalid("assignment paused or owner changed"));
    }
    db.execute(
        "UPDATE resident_assignments SET acknowledged=first_seen WHERE goal=?1 AND acknowledged=0",
        [&goal.id],
    )?;
    Ok(())
}
