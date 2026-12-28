//! Exact paths from the trusted planner. No glob, directory or inferred
//! extension grants. A repair follows the reviewed trace, never its new ID.
use super::{gate, invalid, Review};
use crate::{
    db::goals::{verification::reconcile, worktrees::git, GoalSnapshot, WorkspaceDb},
    error::Result,
};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::path::Path;

fn enabled(db: &Connection, id: &str, rev: i64) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM goal_design_reviews WHERE goal=?1 AND revision=?2)",
        params![id, rev],
        |r| r.get(0),
    )?)
}
fn bound(db: &Connection, id: &str, rev: i64, trace: &str) -> Result<Option<Review>> {
    let row:Option<(String,u64)>=db.query_row("SELECT unit,version FROM goal_design_writers WHERE goal=?1 AND revision=?2 AND trace=?3",params![id,rev,trace],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    let Some((unit, version)) = row else {
        return Ok(None);
    };
    Ok(gate::load(db, id, rev, &unit)?.filter(|r| r.version == version))
}

impl WorkspaceDb {
    /// Inspect before reservation and revalidate at launch. Recording a trace
    /// cannot grant execution by itself. A writer still needs its normal claim.
    pub(crate) fn design_ready(
        &self,
        id: &str,
        rev: i64,
        unit: &str,
        outputs: &[String],
        refs: &[String],
        trace: Option<&str>,
    ) -> Result<bool> {
        let mut db = self.goals_mutex()?;
        let tx = db.transaction_with_behavior(if trace.is_some() {
            TransactionBehavior::Immediate
        } else {
            TransactionBehavior::Deferred
        })?;
        if !enabled(&tx, id, rev)? {
            return Ok(true);
        }
        let review = match refs {
            [reference] if reference.starts_with("repair/") => {
                if gate::load(&tx, id, rev, unit)?.is_some() || outputs.len() != 1 {
                    return Ok(false);
                }
                let Some(previous) = reconcile::repair_source(&tx, id, rev, reference)? else {
                    return Ok(false);
                };
                bound(&tx, id, rev, &previous)?
            }
            _ => gate::load(&tx, id, rev, unit)?,
        };
        let Some(r) = review else { return Ok(false) };
        let repair = matches!(refs,[key] if key.starts_with("repair/"));
        if (!repair && r.paths.iter().any(|p| !outputs.contains(p)))
            || outputs.is_empty()
            || outputs.iter().any(|o| !r.paths.contains(o))
            || !gate::ready(&tx, id, rev, &r)?
        {
            return Ok(false);
        }
        if let Some(trace) = trace {
            let inserted = tx.execute(
                "INSERT INTO goal_design_writers(trace,goal,revision,unit,version)
                 VALUES(?1,?2,?3,?4,?5)",
                params![trace, id, rev, r.unit, r.version],
            )?;
            if inserted != 1 {
                return Err(invalid("design writer trace was not recorded"));
            }
            tx.commit()?;
        }
        Ok(true)
    }
}

pub(in crate::db::goals) fn writer(
    db: &Connection,
    goal: &GoalSnapshot,
    trace: &str,
) -> Result<Option<Review>> {
    let (id, rev) = (&goal.id, goal.revision);
    if !enabled(db, id, rev)? {
        return Ok(None);
    }
    let r =
        bound(db, id, rev, trace)?.ok_or_else(|| invalid("unclassified or stale design writer"))?;
    if !gate::ready(db, id, rev, &r)? {
        return Err(invalid("design permission changed"));
    }
    Ok(Some(r))
}

pub(in crate::db::goals) fn check_patch(
    db: &Connection,
    goal: &GoalSnapshot,
    trace: &str,
    checkout: &Path,
    sha: &str,
) -> Result<()> {
    let Some(r) = writer(db, goal, trace)? else {
        return Ok(());
    };
    // Both endpoints are pinned commits. Keep both sides of a rename,
    // including deletions. Paths with non-UTF-8 bytes fail in the Git helper.
    let paths = git(
        checkout,
        [
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--ignore-submodules=none",
            "--name-only",
            "-z",
            &goal.spec.baseline_commit,
            sha,
            "--",
        ],
    )?;
    if paths.is_empty()
        || !paths.ends_with('\0')
        || paths
            .split_terminator('\0')
            .any(|p| !r.paths.iter().any(|v| v == p))
    {
        return Err(invalid(
            "candidate includes an unapproved change or no covered patch",
        ));
    }
    Ok(())
}
