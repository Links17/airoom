//! One platform per goal. The scheduler serializes changes with reservations.
//! The workspace transaction fences unscheduled launches and report effects.
use super::*;
use crate::db::goals::{load_snapshot, recovery, GoalSnapshot, GoalSpec};
use serde::{Deserialize, Serialize};

pub(super) fn migrate(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS goal_report_routes(
        report TEXT PRIMARY KEY NOT NULL REFERENCES goal_suggestions(id),
        goal TEXT NOT NULL REFERENCES goals(id), scope TEXT NOT NULL);
        CREATE INDEX IF NOT EXISTS reports_by_goal ON goal_report_routes(goal);
        CREATE TABLE IF NOT EXISTS goal_platform_history(
        goal TEXT NOT NULL REFERENCES goals(id), epoch INTEGER NOT NULL, phase TEXT NOT NULL,
        evidence TEXT, PRIMARY KEY(goal,epoch));",
    )?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Platform {
    Local,
    External(Uuid),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Phase {
    Owned(Platform),
    Frozen {
        transfer: Uuid,
        from: Platform,
        to: Platform,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub goal: String,
    pub revision: i64,
    pub epoch: i64,
    pub phase: Phase,
    /// A host must reverify this candidate before any acceptance decision.
    pub candidate: Option<String>,
}

pub enum Match<'a> {
    Existing(&'a GoalSnapshot),
    Create(&'a GoalSpec),
}

/// Host grant for an exact, already reviewed target. No assignment or
/// execution permission is implied by a read-only observation.
pub struct Assignment<'a> {
    pub report: &'a str,
    pub target: Match<'a>,
    pub platform: Platform,
}

/// The host must independently authorize platform administration for this
/// report. A read-only observation or a target platform is insufficient.
#[derive(Clone, Copy)]
pub struct TransferGrant<'a> {
    pub report: &'a str,
    pub repository: &'a str,
    pub audience: Uuid,
}

fn scope(repo: &str, audience: Uuid) -> String {
    digest(
        "platform-scope",
        &[&repo.to_ascii_lowercase(), &audience.to_string()],
    )
}

pub enum Transition {
    Freeze(Platform),
    Finish(Proof),
    Rollback(Proof),
}

/// Independent host evidence for the exact transfer. The receipts identify
/// the archived checks of all external side effects and surviving artifacts.
pub struct Proof {
    pub transfer: Uuid,
    pub stopped: Uuid,
    pub artifacts: Uuid,
    pub reconciled: Uuid,
}

fn current(db: &Connection, goal: &str) -> Result<Option<(i64, Phase)>> {
    let row: Option<(i64, String)> = db
        .query_row(
            "SELECT epoch,phase FROM goal_platform_history
        WHERE goal=?1 ORDER BY epoch DESC LIMIT 1",
            [goal],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    row.map(|(epoch, s)| Ok((epoch, serde_json::from_str(&s)?)))
        .transpose()
}

pub(in crate::db::goals) fn local(db: &Connection, goal: &str) -> Result<bool> {
    Ok(matches!(
        current(db, goal)?,
        None | Some((_, Phase::Owned(Platform::Local)))
    ))
}

pub(in crate::db::goals) fn allow_effect(db: &Connection, report: &str) -> Result<bool> {
    let goal: Option<String> = db
        .query_row(
            "SELECT goal FROM goal_report_routes WHERE report=?1",
            [report],
            |r| r.get(0),
        )
        .optional()?;
    match goal {
        None => Ok(true),
        Some(id) => local(db, &id),
    }
}

pub(in crate::db::goals) fn route(db: &Connection, goal: &str) -> Result<Route> {
    let (epoch, phase) = current(db, goal)?.ok_or_else(|| invalid("missing report owner"))?;
    let snapshot = load_snapshot(db, goal, None)?;
    let candidate:Option<String>=db.query_row(
        "SELECT candidate FROM resident_writers WHERE goal_id=?1 AND revision=?2 AND candidate IS NOT NULL",
        params![goal,snapshot.revision],|r|r.get(0)).optional()?;
    let batch: Option<String> = db
        .query_row(
            "SELECT json_extract(plan,'$.candidate.sha') FROM technical_batches
        WHERE goal=?1 AND revision=?2 ORDER BY seq DESC LIMIT 1",
            params![goal, snapshot.revision],
            |r| r.get(0),
        )
        .optional()?;
    Ok(Route {
        goal: goal.into(),
        epoch,
        phase,
        revision: snapshot.revision,
        candidate: candidate
            .or(batch)
            .or_else(|| snapshot.checks.last().map(|e| e.candidate_sha.clone())),
    })
}

fn idle(db: &Connection, goal: &str) -> Result<()> {
    let busy:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM goal_attempts a
         WHERE a.goal_id=?1 AND a.completion_json IS NULL
         AND NOT EXISTS(SELECT 1 FROM goal_replacements r WHERE r.previous=a.trace))
         OR EXISTS(SELECT 1 FROM goal_attempts a JOIN goal_operations o ON o.trace=a.trace
         JOIN goal_leases l ON l.workspace_id=json_extract(o.intent_json,'$.workspace')
         WHERE a.goal_id=?1 AND l.state='active')
         OR EXISTS(SELECT 1 FROM goal_report_routes r JOIN goal_report_effects e ON e.report=r.report
         WHERE r.goal=?1 AND e.object IS NULL)",[goal],|r|r.get(0))?;
    if busy || recovery::unresolved(db, goal)?.is_some() {
        return Err(invalid(
            "reconcile pending attempts, leases and effects first",
        ));
    }
    Ok(())
}

fn push(
    db: &Connection,
    goal: &str,
    epoch: i64,
    phase: Phase,
    evidence: Option<String>,
) -> Result<Route> {
    db.execute(
        "INSERT INTO goal_platform_history(goal,epoch,phase,evidence) VALUES(?1,?2,?3,?4)",
        params![goal, epoch, serde_json::to_string(&phase)?, evidence],
    )?;
    route(db, goal)
}

fn valid(platform: Platform) -> bool {
    !matches!(platform,Platform::External(id) if id.is_nil())
}

impl WorkspaceDb {
    pub fn report_route(&self, access: &ShadowAccess<'_>, report: &str) -> Result<Option<Route>> {
        let mut db = self.goals_mutex()?;
        let tx = db.transaction()?;
        require_report(&tx, access, report)?;
        let id: Option<String> = tx
            .query_row(
                "SELECT goal FROM goal_report_routes WHERE report=?1",
                [report],
                |r| r.get(0),
            )
            .optional()?;
        id.map(|goal| route(&tx, &goal)).transpose()
    }

    pub(crate) fn attach_report(
        &self,
        access: &ShadowAccess<'_>,
        grant: Assignment<'_>,
    ) -> Result<Route> {
        let mut db = self.goals_mutex()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        self.require_intake_host(&tx)?;
        require_report(&tx, access, grant.report)?;
        if !valid(grant.platform) {
            return Err(invalid("missing execution platform"));
        }
        let existing: Option<String> = tx
            .query_row(
                "SELECT goal FROM goal_report_routes WHERE report=?1",
                [grant.report],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = existing {
            let registered = route(&tx, &id)?;
            if let Match::Existing(goal) = grant.target {
                if goal.id != id {
                    return Err(invalid("report already assigned elsewhere"));
                }
            }
            // Replay can only return the authoritative assignment.
            return Ok(registered);
        }
        let id = match grant.target {
            Match::Existing(goal) => {
                if grant.platform != Platform::Local && current(&tx, &goal.id)?.is_none() {
                    return Err(invalid("existing local goal requires an explicit transfer"));
                }
                if load_snapshot(&tx, &goal.id, None)? != *goal {
                    return Err(invalid("match changed"));
                }
                goal.id.clone()
            }
            Match::Create(spec) => {
                if spec.delivery_boundary != "local" {
                    return Err(invalid("synthetic assignment must stay local"));
                }
                Self::create_goal_in(&tx, spec.clone())?.id
            }
        };
        let authorized_scope = scope(access.repository, access.audience);
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM goal_report_routes WHERE goal=?1 AND scope<>?2)",
            params![id, authorized_scope],
            |r| r.get::<_, bool>(0),
        )? {
            return Err(invalid("goal already assigned in a different scope"));
        }
        tx.execute(
            "INSERT INTO goal_report_routes(report,goal,scope) VALUES(?1,?2,?3)",
            params![grant.report, id, authorized_scope],
        )?;
        let result = match current(&tx, &id)? {
            Some((_, Phase::Owned(p))) if p == grant.platform => route(&tx, &id)?,
            Some(_) => return Err(invalid("conflicting owner or transfer in progress")),
            None => {
                if grant.platform != Platform::Local {
                    idle(&tx, &id)?;
                }
                push(&tx, &id, 1, Phase::Owned(grant.platform), None)?
            }
        };
        tx.commit()?;
        Ok(result)
    }

    pub(crate) fn transition_platform(
        &self,
        grant: TransferGrant<'_>,
        expected: &Route,
        action: Transition,
    ) -> Result<Route> {
        let mut db = self.goals_mutex()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        self.require_intake_host(&tx)?;
        if !tx.query_row("SELECT EXISTS(SELECT 1 FROM goal_report_routes WHERE goal=?1 AND report=?2 AND scope=?3)",
             params![expected.goal,grant.report,scope(grant.repository,grant.audience)],|r|r.get::<_,bool>(0))? {
            return Err(invalid("platform transfer scope mismatch"));
        }
        if route(&tx, &expected.goal)? != *expected {
            return Err(invalid("stale transfer request"));
        }
        idle(&tx, &expected.goal)?;
        let finish = matches!(action, Transition::Finish(_));
        let (phase, evidence) = match (expected.phase, action) {
            (Phase::Owned(from), Transition::Freeze(to)) if valid(to) && from != to => (
                Phase::Frozen {
                    transfer: Uuid::new_v4(),
                    from,
                    to,
                },
                None,
            ),
            (
                Phase::Frozen { transfer, from, to },
                Transition::Finish(p) | Transition::Rollback(p),
            ) if p.transfer == transfer
                && !p.stopped.is_nil()
                && !p.artifacts.is_nil()
                && !p.reconciled.is_nil() =>
            {
                (
                    Phase::Owned(if finish { to } else { from }),
                    Some(serde_json::to_string(&[
                        transfer,
                        p.stopped,
                        p.artifacts,
                        p.reconciled,
                    ])?),
                )
            }
            _ => return Err(invalid("invalid platform transition or missing evidence")),
        };
        let next = expected
            .epoch
            .checked_add(1)
            .ok_or_else(|| invalid("owner version exhausted"))?;
        let result = push(&tx, &expected.goal, next, phase, evidence)?;
        tx.commit()?;
        Ok(result)
    }
}
