//! Local eligibility and a receipt-backed delivery adapter boundary.
//! The host supplies current platform facts. No implicit network client.
pub mod backports;
mod drive;
mod journal;
use super::{
    supervision,
    verification::{reconcile, Batch},
    WorkspaceDb,
};
use crate::error::{AiRoomError, Result};
pub use drive::{Finding, GitHub, Progress};
pub(super) fn migrate(db: &rusqlite::Connection) -> Result<()> {
    journal::migrate(db)?;
    backports::migrate(db)
}
pub use journal::{Feedback, FeedbackRoute, Operation, Pin, Receipt, Recorded, ResultKind};
use rusqlite::TransactionBehavior;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, path::Path};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub enum Action {
    Publish,
    Open,
    RequestReview,
    Merge,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum MergeMethod {
    Merge,
    Squash,
    Rebase,
    Queue,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Route {
    pub repository: String,
    pub target: String,
    pub source: String,
    pub base: String,
    pub head: String,
    pub policy_version: u64,
    pub risk: String,
}

/// Supplied from the authenticated workspace separately from the observation.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Policy {
    pub route: Route,
    pub reviewer: String,
    pub allowed: BTreeSet<Action>,
    pub required: BTreeSet<String>,
    pub method: MergeMethod,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Review {
    NotRequested,
    Unavailable,
    Pending,
    ChangesRequested,
    Approved { reviewer: String, head: String },
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Integration {
    pub head: String,
    pub base: String,
    pub sha: String,
    pub passed: BTreeSet<String>,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Remote {
    Unavailable,
    Draft,
    NoBranch,
    NoPull,
    Pull {
        number: u64,
        review: Review,
        unresolved: bool,
        protected_rejection: bool,
        integration: Option<Integration>,
        current_integration: Option<String>,
        platform_ready: bool,
        queued: bool,
    },
}
pub struct Observation {
    pub route: Route,
    pub permissions: BTreeSet<Action>,
    pub remote: Remote,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Preview {
    LocalOnly,
    Blocked(&'static str),
    AwaitReview,
    NeedsRepair,
    Queued,
    Proposed(Action),
}

fn valid_sha(s: &str) -> bool {
    matches!(s.len(), 40 | 64)
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        && s.bytes().any(|b| b != b'0')
}
fn key(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with(['.', '-'])
        && !s.ends_with(['.', '/'])
        && !s.contains("..")
        && s.split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b))
}
fn valid_policy(p: &Policy) -> bool {
    let r = &p.route;
    valid_sha(&r.base)
        && valid_sha(&r.head)
        && r.base.len() == r.head.len()
        && r.base != r.head
        && r.policy_version > 0
        && key(&r.risk)
        && key(&r.repository)
        && r.repository.split('/').count() == 2
        && key(&r.source)
        && r.source.starts_with("goals/")
        && key(&r.target)
        && r.target != r.source
        && key(&p.reviewer)
}
fn assess(boundary: &str, p: &Policy, o: &Observation) -> Preview {
    use Preview::*;
    if !matches!(boundary, "github-pr" | "github-merge") {
        return LocalOnly;
    }
    let r = &p.route;
    if &o.route != r || !valid_policy(p) {
        return Blocked("route or candidate changed");
    }
    let propose = |action| {
        if p.allowed.contains(&action)
            && o.permissions.contains(&action)
            && (action != Action::Merge || boundary == "github-merge")
        {
            Proposed(action)
        } else {
            Blocked("action not authorized")
        }
    };
    match &o.remote {
        Remote::Unavailable => Blocked("platform unavailable"),
        Remote::Draft => Blocked("pull request is not ready for review"),
        Remote::NoBranch => propose(Action::Publish),
        Remote::NoPull => propose(Action::Open),
        Remote::Pull {
            number,
            review,
            unresolved,
            protected_rejection,
            integration,
            current_integration,
            platform_ready,
            queued,
        } => {
            if *number == 0 || *protected_rejection {
                return Blocked("invalid pull or protected branch rejection");
            }
            if *unresolved {
                return NeedsRepair;
            }
            match review {
                Review::ChangesRequested => return NeedsRepair,
                Review::NotRequested if *queued => return Blocked("queued without review"),
                Review::NotRequested => return propose(Action::RequestReview),
                Review::Pending => return AwaitReview,
                Review::Unavailable => return Blocked("formal reviewer unavailable"),
                Review::Approved { reviewer, head }
                    if reviewer != &p.reviewer || head != &r.head =>
                {
                    return Blocked("approval is stale or from another reviewer")
                }
                Review::Approved { .. } => {}
            }
            let Some(i) = integration else {
                return Blocked("no tested integration candidate");
            };
            if !*platform_ready
                || current_integration.as_ref() != Some(&i.sha)
                || i.head != r.head
                || i.base != r.base
                || !valid_sha(&i.sha)
                || i.sha.len() != r.head.len()
                || p.required.is_empty()
                || p.required.iter().any(|c| c.trim().is_empty())
                || !p.required.is_subset(&i.passed)
            {
                return Blocked("integration checks missing or stale");
            }
            if *queued {
                return if p.method == MergeMethod::Queue
                    && propose(Action::Merge) == Proposed(Action::Merge)
                {
                    Queued
                } else {
                    Blocked("unexpected merge queue")
                };
            }
            propose(Action::Merge)
        }
    }
}

impl WorkspaceDb {
    /// This is an eligibility preview, never a reusable approval. The host
    /// supplies the current repository policy and independently fetched facts.
    pub fn preview_delivery(
        &self,
        b: &Batch,
        checkout: &Path,
        policy: &Policy,
        observed: &Observation,
    ) -> Result<Preview> {
        match self.with_candidate(b, checkout, policy, |_, g, _| {
            Ok(assess(&g.spec.delivery_boundary, policy, observed))
        })? {
            Ok(v) | Err(v) => Ok(v),
        }
    }

    /// Claim against precisely the evidence that was checked. Never hold a
    /// SQLite lock while waiting for a provider.
    fn with_candidate<T>(
        &self,
        b: &Batch,
        checkout: &Path,
        policy: &Policy,
        f: impl FnOnce(
            &rusqlite::Connection,
            &super::GoalSnapshot,
            &reconcile::Reconciliation,
        ) -> Result<T>,
    ) -> Result<std::result::Result<T, Preview>> {
        let (id, revision) = b.plan().goal();
        let goal = self.goal_snapshot(id, None)?;
        let boundary = &goal.spec.delivery_boundary;
        if !matches!(boundary.as_str(), "github-pr" | "github-merge") {
            return Ok(Err(Preview::LocalOnly));
        }
        if revision != goal.revision
            || policy.route.head != b.plan().candidate().sha
            || policy.route.base != goal.spec.baseline_commit
        {
            return Ok(Err(Preview::Blocked("wrong local revision or candidate")));
        }
        b.plan().check_checkout(&goal, checkout)?;
        let Some(report) = self.candidate_reconciliation(b)? else {
            return Ok(Err(Preview::Blocked("local review incomplete")));
        };
        if !report.ready_for_review() {
            return Ok(Err(Preview::Blocked("local checks unresolved")));
        }
        let mut db = self.goals_mutex()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        super::verification::ledger::require(&tx, b)?;
        if super::load_snapshot(&tx, id, None)? != goal {
            return Err(AiRoomError::InvalidInput("local decision changed".into()));
        }
        supervision::accepted(&tx, &report.writer)?;
        reconcile::require_review(&tx, &goal, &report.writer, &policy.route.head)?;
        if super::recovery::unresolved(&tx, id)?.is_some() {
            return Ok(Err(Preview::Blocked("reconcile pending actions")));
        }
        let held: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM goal_room_runs r LEFT JOIN goal_room_intake i ON i.source=r.source
            WHERE r.trace=?1 AND (r.accepted_event IS NULL OR r.verified_version IS NOT ?2 OR r.candidate IS NOT ?3
            OR i.goal IS NOT ?4 OR i.revision IS NOT ?5 OR i.detached IS NOT 0))",
            rusqlite::params![report.writer, goal.version, policy.route.head,id,revision],
            |row| row.get(0),
        )?;
        if held {
            return Ok(Err(Preview::Blocked("room acceptance pending")));
        }
        let result = f(&tx, &goal, &report)?;
        tx.commit()?;
        Ok(Ok(result))
    }
}
#[cfg(test)]
mod tests;
