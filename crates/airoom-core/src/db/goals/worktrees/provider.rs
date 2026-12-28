//! The supervisor supplies trusted repository paths, confirms worker exit,
//! preserves the checkpoint and obtains independent review of its digest.
//! Capabilities concern storage only. They grant no process permissions.
mod durable;
pub mod text_patch;

use super::{
    checked_path, checkout, common_dir, ensure_commit, git, leases, patch, validate_sha, Lease,
    ObservedLease,
};
use crate::error::{AiRoomError, Result};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capability {
    Inspect,
    Checkpoint,
    Restore,
    ReviewedExport,
    Release,
    PreparedSnapshot,
}

fn denied(reason: &str) -> AiRoomError {
    AiRoomError::Permission(reason.into())
}
fn unsupported() -> AiRoomError {
    AiRoomError::InvalidInput("unsupported workspace capability".into())
}

/// Immutable working-file patch, including new files eligible for Git tracking.
/// Ignores build products and local files excluded by Git. These are never
/// exported and still prevent cleanup. Index staging state is not reproduced.
/// The digest is review-specific: restoration into a different lease requires
/// fresh approval even when the patch bytes are identical.
pub struct Checkpoint {
    source: Lease,
    bytes: Vec<u8>,
    digest: String,
}

impl Checkpoint {
    pub(in crate::db::goals) fn new(source: &Lease, bytes: Vec<u8>) -> Self {
        let id = &source.identity;
        let mut hash = Sha256::new();
        hash.update(b"airoom/workspace-checkpoint/v1");
        for part in [
            &id.provider,
            &id.repository,
            &id.workspace,
            &id.baseline,
            &id.expected_head,
            &id.branch,
            &id.path,
            &source.output,
            &source.owner,
        ] {
            hash.update((part.len() as u64).to_be_bytes());
            hash.update(part.as_bytes());
        }
        hash.update(source.generation.to_be_bytes());
        hash.update(&bytes);
        Self {
            source: source.clone(),
            bytes,
            digest: format!("{:x}", hash.finalize()),
        }
    }

    pub fn digest(&self) -> &str {
        &self.digest
    }
    pub fn diff(&self) -> &[u8] {
        &self.bytes
    }
    pub fn source(&self) -> &Lease {
        &self.source
    }
}

/// Unsupported operations must fail before acquiring a workspace or dispatching
/// a writer. Always revalidate at the point of use.
pub trait WorkspaceProvider {
    fn supports(&self, capability: Capability) -> bool;
    fn prepare(&self, baseline: &str) -> Result<()>;
    fn acquire(&self, baseline: &str, output: &str, owner: &str) -> Result<Lease>;
    fn validate(&self, lease: &Lease) -> Result<PathBuf>;

    fn acquire_for(
        &self,
        required: &[Capability],
        baseline: &str,
        output: &str,
        owner: &str,
    ) -> Result<Lease> {
        if !required.iter().all(|op| self.supports(*op)) {
            return Err(unsupported());
        }
        self.prepare(baseline)?;
        self.acquire(baseline, output, owner)
    }

    fn inspect(&self, _lease: &Lease) -> Result<Vec<u8>> {
        Err(unsupported())
    }
    fn checkpoint(&self, _lease: &Lease) -> Result<Checkpoint> {
        Err(unsupported())
    }
    fn restore(&self, _snapshot: &Checkpoint, _output: &str, _owner: &str) -> Result<Lease> {
        Err(unsupported())
    }
    fn export(&self, _lease: &Lease, _reviewed_digest: &str) -> Result<Vec<u8>> {
        Err(unsupported())
    }
    fn release(&self, _lease: &Lease, _proof: SupervisorProof) -> Result<()> {
        Err(unsupported())
    }
}

/// Attestations from the trusted supervisor, never from worker messages.
/// Cleanliness and the exact workspace identity are checked independently.
#[derive(Clone, Copy)]
pub struct SupervisorProof {
    pub writer_stopped: bool,
    pub handoff_preserved: bool,
}

pub struct GitProvider<'a> {
    conn: &'a Connection,
    repo: &'a Path,
    pool: &'a Path,
}
impl<'a> GitProvider<'a> {
    pub fn new(conn: &'a Connection, repo: &'a Path, pool: &'a Path) -> Self {
        Self { conn, repo, pool }
    }

    fn check_origin(&self, lease: &Lease) -> Result<()> {
        let id = &lease.identity;
        let pool = self.pool.canonicalize()?;
        let root = Path::new(&id.path);
        let key = root
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| denied("missing checkout name"))?;
        if id.provider != "git"
            || common_dir(self.repo)? != Path::new(&id.repository)
            || root.parent() != Some(pool.as_path())
            || uuid::Uuid::parse_str(key).is_err()
            || id.branch != format!("refs/heads/airoom/{key}")
            || Path::new(&id.repository).join("worktrees").join(key) != Path::new(&id.workspace)
        {
            return Err(denied("workspace outside assigned repository or pool"));
        }
        Ok(())
    }
}

impl WorkspaceProvider for GitProvider<'_> {
    fn supports(&self, cap: Capability) -> bool {
        matches!(
            cap,
            Capability::Inspect
                | Capability::Checkpoint
                | Capability::Restore
                | Capability::ReviewedExport
                | Capability::Release
        )
    }
    fn prepare(&self, baseline: &str) -> Result<()> {
        ensure_commit(self.repo, &validate_sha(baseline)?)
    }
    fn acquire(&self, baseline: &str, output: &str, owner: &str) -> Result<Lease> {
        checkout(self.conn, self.repo, self.pool, baseline, output, owner)
    }
    fn validate(&self, lease: &Lease) -> Result<PathBuf> {
        self.check_origin(lease)?;
        checked_path(self.conn, lease)
    }
    fn inspect(&self, lease: &Lease) -> Result<Vec<u8>> {
        let path = self.validate(lease)?;
        let bytes = patch::capture(&path, &lease.identity.baseline)?;
        self.validate(lease)?;
        Ok(bytes)
    }
    fn checkpoint(&self, lease: &Lease) -> Result<Checkpoint> {
        Ok(Checkpoint::new(lease, self.inspect(lease)?))
    }
    fn restore(&self, snapshot: &Checkpoint, output: &str, owner: &str) -> Result<Lease> {
        let source = snapshot.source();
        self.check_origin(source)?;
        // A failed apply or verification must not leave an active writer
        // with no handle. Retain the unclaimed checkout for inspection.
        let tx = self.conn.unchecked_transaction()?;
        let fresh = self.acquire(&source.identity.baseline, output, owner)?;
        let path = self.validate(&fresh)?;
        if fresh.identity.repository != source.identity.repository
            || fresh.identity.workspace == source.identity.workspace
        {
            return Err(denied("restore target identity mismatch"));
        }
        patch::apply(&path, snapshot.diff())?;
        if self.inspect(&fresh)? != snapshot.diff() {
            return Err(denied("restored workspace differs from checkpoint"));
        }
        tx.commit()?;
        Ok(fresh)
    }
    fn export(&self, lease: &Lease, reviewed_digest: &str) -> Result<Vec<u8>> {
        let current = self.checkpoint(lease)?;
        if current.digest() != reviewed_digest {
            return Err(denied("reviewed checkpoint changed"));
        }
        Ok(current.bytes)
    }
    fn release(&self, lease: &Lease, proof: SupervisorProof) -> Result<()> {
        if !proof.writer_stopped || !proof.handoff_preserved {
            return Err(denied("stop writer and preserve artifacts before cleanup"));
        }
        let path = self.validate(lease)?;
        // Status alone can hide tracked edits under assume-unchanged or
        // skip-worktree. Decline nonstandard index entries and independently
        // compare the actual working files with the pinned commit.
        if git(&path, ["ls-files", "-v", "-z"])?
            .split_terminator('\0')
            .any(|entry| !entry.starts_with("H "))
            || !git(
                &path,
                [
                    "status",
                    "--porcelain=v1",
                    "--ignored",
                    "--untracked-files=all",
                    "--ignore-submodules=none",
                ],
            )?
            .is_empty()
            || !patch::capture(&path, &lease.identity.baseline)?.is_empty()
        {
            return Err(denied("retaining dirty checkout"));
        }
        // Fence reassignment until Git succeeds. Never use --force. A Git
        // rejection leaves the lease active, including for locked worktrees.
        // Acquire the writer lock before reading. Two parallel checkouts
        // cannot both upgrade deferred read transactions during cleanup.
        let tx = rusqlite::Transaction::new_unchecked(
            self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        self.validate(lease)?;
        let observed = ObservedLease {
            identity: lease.identity.clone(),
            output: lease.output.clone(),
            generation: lease.generation,
            owner: lease.owner.clone(),
        };
        leases::release(
            &tx,
            &observed,
            leases::ReleaseEvidence {
                writer_stopped: true,
                handoff_preserved: true,
                workspace_clean: true,
            },
        )?;
        git(
            self.repo,
            ["worktree", "remove", "--", &lease.identity.path],
        )?;
        tx.commit()?;
        Ok(())
    }
}

/// An operation ID addresses one immutable artifact and at most one fresh
/// restore. An uncertain write must be inspected on retry, never replayed.
pub trait DurableProvider: WorkspaceProvider {
    fn validate_restore(&self, lease: &Lease, expected: &Checkpoint) -> Result<()> {
        self.validate(lease)?;
        if self.inspect(lease)? != expected.diff() {
            return Err(denied("restored working files changed"));
        }
        self.validate(lease)?;
        Ok(())
    }
    fn lookup(&self, op: &str) -> Result<Option<Checkpoint>>;
    fn save_once(&self, op: &str, source: &Lease, expected: &str) -> Result<Checkpoint>;
    fn restore_once(&self, op: &str, cp: &Checkpoint, output: &str, owner: &str) -> Result<Lease>;
}
