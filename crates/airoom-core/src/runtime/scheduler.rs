//! One opt-in, local admission ledger per host configuration. Each reservation
//! covers one attempt, including nested work and verification. Reservations
//! survive dropped handles. Neither an elapsed timeout nor a failed probe is
//! evidence that a process or mount has disappeared.
mod backport;
pub mod checkout;
mod critique;
pub use critique::CritiqueTask;
mod expansion;
mod graph;
mod intake;
mod launch;
mod ledger;
mod pins;
mod repair;
pub use repair::RepairTask;
mod resident;
pub use resident::ResidentTask;
mod resources;
pub mod simulations;
pub mod wake;

#[cfg(test)]
mod tests;
mod verifier;

use super::AppRuntime;
use crate::{
    db::{
        goals::{authority::Stamp, leases::ReleaseEvidence, GoalSnapshot},
        WorkspaceDb,
    },
    error::{AiRoomError, Result},
};
use graph::validate_graph;
use resources::{conflicts, fits};
use rusqlite::{params, Connection, OpenFlags, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

fn invalid(s: &str) -> AiRoomError {
    AiRoomError::InvalidInput(s.into())
}

/// Host-assigned slice of the organization limit. All independent hosts must
/// use disjoint slices. No default or advisory quota can increase the slice.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Budget {
    pub team: u16,
    pub host: u16,
    pub writers: u16,
    pub verification: u16,
    pub mounts: u16,
    pub storage: u64,
    pub pools: BTreeMap<String, u16>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Role {
    Worker,
    Retry,
    Nested,
    Verify,
}
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub enum Resource {
    Port(u16),
    Device(String),
    Lock(String),
    Publish(String),
}

/// Logical keys come from a trusted planner. Use the same tree for work in
/// one checkout and a global Publish lock for any shared integration target.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Unit {
    pub id: String,
    pub dependencies: Vec<String>,
    pub pool: String,
    pub role: Role,
    pub tree: String,
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
    pub exclusive: Vec<Resource>,
    pub mounts: u16,
    pub bytes: u64,
    pub refs: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub workspace: String,
    pub goal: String,
    pub revision: i64,
    pub unit: Unit,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Permit {
    pub id: Uuid,
    pub authority: Stamp,
    pub job: Job,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Phase {
    Starting,
    Running,
    Unconfirmed,
    Cancelling,
    UnmountFailed,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum State {
    Queued,
    Held {
        ticket: Uuid,
        authority: Stamp,
        phase: Phase,
        launched: bool,
    },
    Finished {
        ticket: Uuid,
        digest: String,
        retained: bool,
    },
    Aborted {
        ticket: Uuid,
    },
    Replaced {
        ticket: Uuid,
        successor: String,
    },
    Split {
        ticket: Uuid,
        children: Vec<String>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Entry {
    pub job: Job,
    pub state: State,
}

impl Entry {
    /// Recover the existing ticket after restart. Never synthesize a fresh
    /// identity for an unconfirmed worker.
    pub fn permit(&self) -> Option<Permit> {
        let State::Held {
            ticket, authority, ..
        } = self.state
        else {
            return None;
        };
        Some(Permit {
            id: ticket,
            authority,
            job: self.job.clone(),
        })
    }
}

/// Trusted supervisor evidence for an exact ticket, never a worker callback.
/// A failed allocation needs the same proof of cleanup as a completed run.
#[derive(Clone, Copy, Debug)]
pub struct Settlement {
    pub release: ReleaseEvidence,
    pub mounts_gone: bool,
    pub exports_settled: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Outcome {
    Complete { digest: String, retain: bool },
    Aborted,
}

struct TracePin<'a> {
    current: &'a str,
    previous: Option<&'a str>,
}

pub struct Scheduler<'a> {
    runtime: &'a AppRuntime,
    db: Connection,
    budget: Budget,
}

impl AppRuntime {
    pub fn goal_scheduler(&self, budget: Budget) -> Result<Scheduler<'_>> {
        if !(1..=50).contains(&budget.team)
            || budget.host == 0
            || budget.pools.is_empty()
            || budget.pools.keys().any(|k| !resources::key(k))
        {
            return Err(invalid(
                "explicit team slice (1..50), host and provider limits required",
            ));
        }
        let path = self
            .global_dir()
            .canonicalize()?
            .join("goal-admission.sqlite3");
        let mut db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_NOFOLLOW
                | OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        ledger::init(&mut db, &budget)?;
        Ok(Scheduler {
            runtime: self,
            db,
            budget,
        })
    }
}

fn check_host(rt: &AppRuntime, workspace: &str, host: &WorkspaceDb) -> Result<Stamp> {
    let conn = rt.goal_connection(workspace, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    host.scheduler_stamp(&conn)
}

impl Scheduler<'_> {
    /// Append independent work without changing the inputs, evidence or
    /// dependency list of previously submitted units. Identical replay is safe.
    pub fn submit(
        &mut self,
        workspace: &str,
        host: &WorkspaceDb,
        goal: &GoalSnapshot,
        units: &[Unit],
    ) -> Result<()> {
        check_host(self.runtime, workspace, host)?;
        if units.is_empty()
            || units.len() > 4096
            || host.goal_snapshot(&goal.id, None)? != *goal
            || !host.scheduler_ready(&goal.id, goal.revision)?
        {
            return Err(invalid("expected a current running goal and 1..4096 units"));
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut graph = ledger::plan(&tx, workspace, &goal.id, goal.revision)?;
        let mut seen = BTreeSet::new();
        for unit in units {
            resources::validate(unit)?;
            if unit.outputs.iter().any(|path| {
                !goal
                    .spec
                    .allowed_scope
                    .iter()
                    .any(|scope| std::path::Path::new(path).starts_with(scope))
            }) {
                return Err(invalid("output outside approved goal scope"));
            }
            if !seen.insert(&unit.id) {
                return Err(invalid("duplicate unit in submission"));
            }
            if let Some(existing) = graph.iter().find(|u| u.id == unit.id) {
                if existing != unit {
                    return Err(invalid("unit identity already bound to another request"));
                }
                continue;
            }
            ledger::enqueue(
                &tx,
                &Job {
                    workspace: workspace.into(),
                    goal: goal.id.clone(),
                    revision: goal.revision,
                    unit: unit.clone(),
                },
            )?;
            graph.push(unit.clone());
        }
        validate_graph(&graph)?;
        tx.commit()?;
        Ok(())
    }

    pub fn entries(&self) -> Result<Vec<Entry>> {
        ledger::entries(&self.db)
    }

    pub fn references(&self, key: &str) -> Result<bool> {
        pins::pinned(&self.db, key)
    }

    /// Poll with all active workspace capabilities. Workspaces with fewer
    /// recent turns win. Within each workspace the first eligible unit wins.
    pub fn reserve(&mut self, hosts: &[(&str, &WorkspaceDb)]) -> Result<Option<Permit>> {
        let mut live = BTreeMap::new();
        for &(id, host) in hosts {
            let stamp = check_host(self.runtime, id, host)?;
            if live.insert(id, (host, stamp)).is_some() {
                return Err(invalid("duplicate workspace host"));
            }
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let entries = ledger::entries(&tx)?;
        let mut held = Vec::new();
        let mut done = BTreeSet::new();
        let mut budget = self.budget.clone();
        // Splits and retries append children in the same workspace. Reverse sequence
        // resolves nested joins without recursion or inventing evidence.
        for e in entries.iter().rev() {
            let j = &e.job;
            match e.state {
                State::Replaced { ref successor, .. }
                    if done.contains(&(&j.workspace, &j.goal, j.revision, successor)) =>
                {
                    done.insert((&j.workspace, &j.goal, j.revision, &j.unit.id));
                }
                State::Split { ref children, .. }
                    if children.iter().all(|child| {
                        done.contains(&(&j.workspace, &j.goal, j.revision, child))
                    }) =>
                {
                    done.insert((&j.workspace, &j.goal, j.revision, &j.unit.id));
                }
                State::Held { .. } => held.push(j.clone()),
                State::Finished { retained, .. } => {
                    done.insert((&j.workspace, &j.goal, j.revision, &j.unit.id));
                    if retained {
                        budget.storage = budget
                            .storage
                            .checked_sub(j.unit.bytes)
                            .ok_or_else(|| invalid("retained storage exceeds budget"))?;
                    }
                }
                _ => {}
            }
        }
        for e in &entries {
            let j = &e.job;
            if e.state != State::Queued {
                continue;
            }
            let Some(&(host, stamp)) = live.get(j.workspace.as_str()) else {
                continue;
            };
            if j.unit.role != Role::Verify
                && !host.design_ready(
                    &j.goal,
                    j.revision,
                    &j.unit.id,
                    &j.unit.outputs,
                    &j.unit.refs,
                    None,
                )?
            {
                continue;
            }
            if !j
                .unit
                .dependencies
                .iter()
                .all(|d| done.contains(&(&j.workspace, &j.goal, j.revision, d)))
                || !fits(&budget, j, &held)
                || !host.scheduler_ready(&j.goal, j.revision)?
                || !wake::eligible(host, j)?
            {
                continue;
            }
            let permit = Permit {
                id: Uuid::new_v4(),
                authority: stamp,
                job: j.clone(),
            };
            ledger::save(
                &tx,
                j,
                &State::Held {
                    ticket: permit.id,
                    authority: stamp,
                    phase: Phase::Starting,
                    launched: false,
                },
            )?;
            ledger::turn(&tx, &j.workspace)?;
            tx.commit()?;
            return Ok(Some(permit));
        }
        Ok(None)
    }

    /// Starting is not permission to run after a restart. Consume once
    /// immediately before launch and recheck both authority and goal state.
    pub fn observe(&mut self, host: &WorkspaceDb, p: &Permit, next: Phase) -> Result<()> {
        self.transition(host, p, next, None, None)
    }

    fn transition(
        &mut self,
        host: &WorkspaceDb,
        p: &Permit,
        next: Phase,
        trace: Option<TracePin<'_>>,
        binding: Option<&crate::db::goals::leases::Lease>,
    ) -> Result<()> {
        let owner = check_host(self.runtime, &p.job.workspace, host)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (old, launched) = ledger::held(&tx, p)?;
        if next == Phase::Unconfirmed {
            ledger::reconcile(&tx, p, owner)?;
        } else {
            ledger::authorize(&tx, p, owner, old)?;
        }
        match next {
            Phase::Starting => return Err(invalid("cannot reset a reservation")),
            Phase::Running
                if old != Phase::Starting
                    || owner != p.authority
                    || !host.scheduler_ready(&p.job.goal, p.job.revision)? =>
            {
                return Err(invalid("stale or already launched ticket"))
            }
            _ => {}
        }
        if next == Phase::Running {
            checkout::require_ready(&tx, p, binding)?;
            let j = &p.job;
            if j.unit.refs.iter().any(|r| r.starts_with("repair/"))
                && (binding.is_none() || trace.is_none() || j.unit.role != Role::Worker)
            {
                return Err(invalid("use a bound candidate repair lease"));
            }
            if j.unit.role != Role::Verify
                && !host.design_ready(
                    &j.goal,
                    j.revision,
                    &j.unit.id,
                    &j.unit.outputs,
                    &j.unit.refs,
                    trace.as_ref().map(|t| t.current),
                )?
            {
                return Err(invalid("implementation design is missing or withdrawn"));
            }
        }
        if let Some(trace) = trace {
            if let Some(previous) = trace.previous {
                resident::link(&tx, p, previous)?;
            }
            let inserted = tx.execute(
                "INSERT INTO admission_traces(ticket,trace) VALUES(?1,?2)",
                params![p.id.to_string(), trace.current],
            )?;
            if inserted != 1 {
                return Err(invalid("scheduled attempt trace was not recorded"));
            }
        }
        ledger::save(
            &tx,
            &p.job,
            &State::Held {
                ticket: p.id,
                authority: p.authority,
                phase: next,
                launched: launched || next == Phase::Running,
            },
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn settle(
        &mut self,
        host: &WorkspaceDb,
        p: &Permit,
        proof: Settlement,
        outcome: Outcome,
    ) -> Result<()> {
        let owner = check_host(self.runtime, &p.job.workspace, host)?;
        checkout::authorize_release(proof)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (phase, launched) = ledger::held(&tx, p)?;
        ledger::authorize(&tx, p, owner, phase)?;
        launch::check_exit(p.id)?;
        checkout::require_released(&tx, p)?;
        simulations::validate_settlement(&tx, p, &outcome)?;
        verifier::validate_result(host, p, &outcome)?;
        critique::validate_result(host, p, &outcome)?;
        repair::validate_result(&tx, host, p, &outcome)?;
        backport::validate_result(host, p, &outcome)?;
        if let Some(trace) = ledger::trace(&tx, p.id)? {
            let attempt = host
                .goal_attempts(&p.job.goal, p.job.revision)?
                .into_iter()
                .find(|a| a.pin.trace == trace);
            if attempt.is_none()
                && phase == Phase::Unconfirmed
                && outcome == Outcome::Aborted
                && p.job.unit.role == Role::Retry
            {
                resident::undo_unclaimed(&tx, p)?;
            }
            let completion = attempt.and_then(|a| a.completion);
            if completion.is_none() && phase != Phase::Unconfirmed {
                return Err(invalid("first reconcile missing scheduled receipt"));
            }
            if matches!(outcome, Outcome::Complete { .. })
                && !completion.is_some_and(|c| c.failure.is_none())
            {
                return Err(invalid("scheduled attempt has no successful receipt"));
            }
        }
        let state = match outcome {
            Outcome::Aborted => State::Aborted { ticket: p.id },
            Outcome::Complete { digest, retain } => {
                if !launched || digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Err(invalid(
                        "completion requires a launched unit and evidence digest",
                    ));
                }
                State::Finished {
                    ticket: p.id,
                    digest,
                    retained: retain,
                }
            }
        };
        ledger::save(&tx, &p.job, &state)?;
        tx.commit()?;
        Ok(())
    }
}

impl Scheduler<'_> {
    /// Register before submitting the affected implementation unit.
    pub fn review_design(
        &mut self,
        workspace: &str,
        host: &WorkspaceDb,
        goal: &GoalSnapshot,
        policy: crate::db::goals::residents::ux::Policy<'_>,
        expected: u64,
        comparison: Option<&crate::db::goals::residents::ux::Comparison<'_>>,
    ) -> Result<crate::db::goals::residents::ux::Review> {
        check_host(self.runtime, workspace, host)?;
        let guard = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if ledger::entries(&guard)?.iter().any(|e| {
            e.job.workspace == workspace
                && e.job.goal == goal.id
                && e.job.revision == goal.revision
                && e.job.unit.id == policy.unit
                && e.state != State::Queued
        }) {
            return Err(invalid("settle the reserved unit before reclassification"));
        }
        host.register_design(goal, policy, expected, comparison)
    }
}
