//! Pinned technical checks. A technical pass does not confer model-review
//! approval, repository approval or authority to publish.
pub mod critique;
pub(super) mod ledger;
pub mod reconcile;
#[cfg(test)]
mod tests;
use super::{
    worktrees::{git, review_head},
    Evidence, GoalSnapshot, Outcome, WorkspaceDb,
};
use crate::error::{AiRoomError, Result};
pub(super) use ledger::migrate;
pub use ledger::{Batch, ResultRecord, Status};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, path::Path};
use uuid::Uuid;

fn invalid<T>(reason: &str) -> Result<T> {
    Err(AiRoomError::InvalidInput(reason.into()))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub provider: String,
    pub snapshot: String,
    pub sha: String,
    pub tree: String,
    pub manifest_digest: String,
    pub exported_from: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Risk {
    Static,
    Runtime,
    Hardware,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    Offline,
    LiveRuntime,
    LiveDevice,
    Unavailable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub criterion: usize,
    pub unit: String,
    pub name: String,
    pub risk: Risk,
    pub definition_digest: String,
    pub environment: String,
    pub verifier_version: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Plan {
    goal: String,
    revision: i64,
    candidate: Candidate,
    checks: Vec<Check>,
}

pub fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn supports(need: Risk, actual: Mode) -> bool {
    matches!(
        (need, actual),
        (Risk::Static, Mode::Offline | Mode::LiveRuntime)
            | (Risk::Runtime, Mode::LiveRuntime)
            | (Risk::Hardware, Mode::LiveDevice)
    )
}

pub(super) fn validate_checks(checks: &[Check], criteria: usize) -> Result<()> {
    if checks.is_empty() || checks.len() > 256 {
        return invalid("checks must be nonempty and at most 256");
    }
    let printable = |s: &str| {
        !s.is_empty()
            && s.trim() == s
            && s.chars().count() <= 256
            && s.chars().all(|c| c.is_ascii_graphic() || c == ' ')
    };
    let digest_ok = |s: &str| {
        s.len() == 64
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    };
    let mut crits = BTreeSet::new();
    let mut names = BTreeSet::new();
    for c in checks {
        if c.criterion >= criteria {
            return invalid("criterion out of range");
        }
        if !crits.insert(c.criterion) {
            return invalid("duplicate criterion");
        }
        if !printable(&c.unit)
            || !printable(&c.name)
            || !printable(&c.environment)
            || !printable(&c.verifier_version)
        {
            return invalid("invalid printable field");
        }
        if !names.insert(c.name.as_str()) {
            return invalid("duplicate name");
        }
        if !digest_ok(&c.definition_digest) {
            return invalid("invalid definition digest");
        }
    }
    if crits.len() != criteria {
        return invalid("criteria not fully covered");
    }
    Ok(())
}

pub(crate) fn verify_tree(path: &Path, c: &Candidate) -> Result<()> {
    let tree = git(path, ["rev-parse", "--verify", "HEAD^{tree}"])?;
    // Status alone omits tracked entries hidden by assume-unchanged or
    // skip-worktree. The Git verifier requires a full working tree.
    let files = git(path, ["ls-files", "-v", "-z"])?;
    if files
        .split_terminator('\0')
        .any(|entry| !entry.starts_with("H "))
        || std::fs::canonicalize(path)?
            != std::fs::canonicalize(git(path, ["rev-parse", "--show-toplevel"])?)?
        || tree != c.tree
        || git(path, ["rev-parse", "--verify", "HEAD"])? != c.sha
        || !git(
            path,
            [
                "--no-optional-locks",
                "status",
                "--porcelain=v1",
                "--ignored",
                "--untracked-files=all",
                "--ignore-submodules=none",
            ],
        )?
        .is_empty()
    {
        return invalid("expected clean pinned verification tree");
    }
    Ok(())
}

impl Plan {
    pub(crate) fn check_checkout(&self, goal: &GoalSnapshot, checkout: &Path) -> Result<()> {
        if self.candidate.provider != "git"
            || self.candidate.snapshot != self.candidate.sha
            || review_head(checkout, &goal.spec.baseline_commit)? != self.candidate.sha
        {
            return invalid("candidate changed before verification");
        }
        verify_tree(checkout, &self.candidate)
    }

    /// Use a trusted local integration checkout. The preparation manifest
    /// and required definitions must come from outside the candidate.
    pub fn freeze(
        goal: &GoalSnapshot,
        path: &Path,
        manifest: &[u8],
        mut checks: Vec<Check>,
    ) -> Result<Self> {
        validate_checks(&checks, goal.spec.criteria.len())?;
        checks.sort_by_key(|c| c.criterion);
        if manifest.is_empty() {
            return invalid("explicit preparation manifest required");
        }
        let sha = review_head(path, &goal.spec.baseline_commit)?;
        let tree = git(path, ["rev-parse", "--verify", "HEAD^{tree}"])?;
        let candidate = Candidate {
            provider: "git".into(),
            snapshot: sha.clone(),
            sha,
            tree,
            manifest_digest: digest(manifest),
            exported_from: None,
        };
        verify_tree(path, &candidate)?;
        Ok(Self {
            goal: goal.id.clone(),
            revision: goal.revision,
            candidate,
            checks,
        })
    }
    /// Verify the exported Git tree, then require a fresh set of reports.
    /// An export has a different identity even if Git reused the same SHA.
    pub fn exported(&self, goal: &GoalSnapshot, path: &Path, manifest: &[u8]) -> Result<Self> {
        let mut next = Self::freeze(goal, path, manifest, self.checks.clone())?;
        if self.goal != next.goal
            || self.revision != next.revision
            || self.candidate.tree != next.candidate.tree
        {
            return invalid("export does not match the reviewed tree");
        }
        next.candidate.exported_from = Some(digest(&serde_json::to_vec(&self.candidate)?));
        Ok(next)
    }
    pub fn candidate(&self) -> &Candidate {
        &self.candidate
    }
    pub fn checks(&self) -> &[Check] {
        &self.checks
    }
    pub fn goal(&self) -> (&str, i64) {
        (&self.goal, self.revision)
    }
    pub fn stale(&self, new: &Plan) -> BTreeSet<usize> {
        let mut out = BTreeSet::new();

        if self.goal != new.goal || self.revision != new.revision || self.candidate != new.candidate
        {
            for check in &new.checks {
                out.insert(check.criterion);
            }
            return out;
        }

        for check in &new.checks {
            if !self.checks.iter().any(|prior| prior == check) {
                out.insert(check.criterion);
            }
        }

        out
    }
}

/// Per-run input supplied to the trusted checker out of band. The checker
/// must include this value in its receipt, alongside the artifact digest.
/// This identifies a run, it does not authenticate an untrusted runner.
pub struct Invocation(String);
impl Invocation {
    pub(crate) fn new(
        batch: &Batch,
        criterion: usize,
        ticket: Uuid,
        lease: &super::leases::Lease,
    ) -> Result<Self> {
        Ok(Self(digest(&serde_json::to_vec(&(
            "airoom.verification.v1",
            batch.id(),
            batch.plan(),
            criterion,
            ticket,
            lease,
        ))?)))
    }
    pub fn id(&self) -> &str {
        &self.0
    }
    pub fn attest(
        &self,
        observed_id: &str,
        mode: Mode,
        bytes: Vec<u8>,
        expected_digest: String,
        artifact_ref: String,
    ) -> Result<Report> {
        if self.id() != observed_id || digest(&bytes) != expected_digest {
            return invalid("verification receipt does not match invocation or artifact");
        }
        Ok(Report {
            invocation: self.0.clone(),
            mode,
            bytes,
            digest: expected_digest,
            artifact_ref,
        })
    }
}
#[derive(Clone)]
pub struct Report {
    invocation: String,
    mode: Mode,
    bytes: Vec<u8>,
    digest: String,
    artifact_ref: String,
}

/// Quality reporting consumes only current host-pinned verifier evidence.
pub(super) fn quality_records(db: &rusqlite::Connection, b: &Batch) -> Result<Vec<ResultRecord>> {
    ledger::require(db, b)?;
    ledger::records(db, b)
}
