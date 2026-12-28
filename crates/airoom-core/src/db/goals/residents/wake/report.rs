//! Attach a normalized report to an existing local goal, without re-creating
//! it as a synthetic assignment. The engineering host opts in separately.
use super::*;
use crate::db::goals::intake::{
    ownership::{self, Phase, Platform, Route},
    require_report, ShadowAccess,
};
use sha2::{Digest, Sha256};

/// Only the host can construct this input. It is bound to one schedule
/// version and cannot be deserialized from source or triage output.
pub struct AssignedReport {
    report: String,
    route: Route,
    binding: Uuid,
    version: i64,
}

impl WorkspaceDb {
    pub fn prepare_report_wake(
        &self,
        access: &ShadowAccess<'_>,
        report: &str,
        schedule: &Schedule,
    ) -> Result<AssignedReport> {
        let mut db = self.goals_mutex()?;
        let tx = db.transaction()?;
        self.require_intake_host(&tx)?;
        require_report(&tx, access, report)?;
        if load(&tx, schedule.binding)?.as_ref() != Some(schedule) || !schedule.enabled {
            return Err(invalid("schedule not current"));
        }
        let goal: String = tx
            .query_row(
                "SELECT goal FROM goal_report_routes WHERE report=?1",
                [report],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| invalid("approve a report assignment before waking"))?;
        let route = ownership::route(&tx, &goal)?;
        if !available(&tx, &route)? {
            return Err(invalid("verify or follow existing work first"));
        }
        Ok(AssignedReport {
            report: report.into(),
            route,
            binding: schedule.binding,
            version: schedule.version,
        })
    }
}

fn available(db: &Connection, r: &Route) -> Result<bool> {
    if r.phase != Phase::Owned(Platform::Local) || r.revision != 1 || r.candidate.is_some() {
        return Ok(false);
    }
    Ok(!db.query_row(
        "SELECT EXISTS(SELECT 1 FROM goal_attempts WHERE goal_id=?1)",
        [&r.goal],
        |r| r.get::<_, bool>(0),
    )?)
}
fn fingerprint(r: &Route, s: &Schedule) -> String {
    format!(
        "{:x}",
        Sha256::digest(format!(
            "{}:{}:{}:{}",
            r.goal, r.epoch, s.binding, s.binding_version
        ))
    )
}

fn linked(db: &Connection, report: &str, goal: &str) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM goal_report_routes WHERE report=?1 AND goal=?2)",
        params![report, goal],
        |r| r.get(0),
    )?)
}

pub(super) fn eligible(db: &Connection, goal: &str, s: &Schedule) -> Result<bool> {
    let saved:Option<(String,String)>=db.query_row(
        "SELECT fingerprint,item FROM resident_assignments WHERE source='report/' AND goal=?1 AND acknowledged=0",
        [goal],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    let Some((pin, report)) = saved else {
        return Ok(true);
    };
    if !linked(db, &report, goal)? {
        return Ok(false);
    }
    let r = ownership::route(db, goal)?;
    Ok(pin == fingerprint(&r, s) && available(db, &r)?)
}

pub(super) fn record(
    db: &Connection,
    s: &mut Schedule,
    approval: AssignedReport,
    run: &mut LastRun,
) -> Result<()> {
    let r = approval.route;
    if approval.binding != s.binding
        || approval.version != s.version
        || !linked(db, &approval.report, &r.goal)?
        || ownership::route(db, &r.goal)? != r
        || !available(db, &r)?
    {
        return Err(invalid("stale report wake"));
    }
    // Slash is excluded from ordinary source names. A generic page cannot
    // overwrite this lane. Reapproval can renew an unconsumed epoch only.
    let pin = fingerprint(&r, s);
    let owner = s.binding.to_string();
    let inserted=db.execute("INSERT INTO resident_assignments(source,item,owner,goal,first_seen,latest,fingerprint,acknowledged)
        VALUES('report/',?1,?2,?3,1,1,?4,0) ON CONFLICT(goal) DO NOTHING",
        params![approval.report,owner,r.goal,pin])?;
    if inserted == 1 {
        run.updated = 1;
    } else {
        let old: Option<String> = db
            .query_row(
                "SELECT fingerprint FROM resident_assignments
           WHERE source='report/' AND item=?1 AND owner=?2 AND goal=?3 AND acknowledged=0",
                params![approval.report, owner, r.goal],
                |row| row.get(0),
            )
            .optional()?;
        let Some(old) = old else {
            return Err(invalid("goal already has another writer assignment"));
        };
        if old != pin {
            db.execute(
                "UPDATE resident_assignments SET fingerprint=?1 WHERE goal=?2",
                params![pin, r.goal],
            )?;
            run.updated = 1;
        }
    }
    // The E1 feed owns its cursor. A linked wake does not advance a fixture page.
    Ok(())
}
