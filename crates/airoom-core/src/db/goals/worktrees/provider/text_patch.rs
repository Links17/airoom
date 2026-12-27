//! Host-side proposal review for one existing tracked text file. The caller
//! owns the project-to-provider mapping and must keep the workspace quiescent.
//! No model output is passed to a shell, a command line or Git's patch parser.
mod parser;

use super::{git, GitProvider, Lease, WorkspaceProvider};
use crate::execution::{Attempt, Operation, Receipt};
use rusqlite::{Transaction, TransactionBehavior};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Write};
use std::path::PathBuf;
use tokio_util::sync::CancellationToken;

const MAX_TEXT: usize = 1024 * 1024;
const MAX_PATCH: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PatchError {
    Malformed,
    Scope,
    Baseline,
    Content,
    TooLarge,
    Unauthorized,
    Workspace,
    Review,
    Cancelled,
    /// Rename completed but directory persistence could not be confirmed.
    /// Inspect the checkout before considering another attempt.
    DurabilityUnknown,
}

/// Bind the approved path and input state before requesting a proposal.
pub struct Grant {
    lease: Lease,
    attempt: String,
    project: String,
    path: String,
    before: String,
    input: String,
}

/// A preview cannot mutate the checkout. Keep the independent review decision
/// separate from both the model response and these contents.
pub struct Preview {
    grant: Grant,
    after: String,
    digest: String,
}

fn workspace<T>(_: T) -> PatchError {
    PatchError::Workspace
}

fn read_target(
    provider: &GitProvider<'_>,
    lease: &Lease,
    path: &str,
) -> Result<(PathBuf, String), PatchError> {
    inspect_target(provider, lease, path, None)
}

pub(in crate::db::goals) fn inspect_applied(
    provider: &GitProvider<'_>,
    lease: &Lease,
    path: &str,
    expected_sha256: &str,
) -> Result<String, PatchError> {
    if !parser::valid_path(path) {
        return Err(PatchError::Scope);
    }
    let (_, text) = inspect_target(provider, lease, path, Some(expected_sha256))?;
    Ok(text)
}

fn overlay_status(root: &std::path::Path) -> Result<String, PatchError> {
    git(
        root,
        [
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignored",
            "--no-renames",
            "--ignore-submodules=none",
        ],
    )
    .map_err(workspace)
}

// The same pathname, index and metadata checks apply on both sides of
// a write. Recovery only reads and never restores over a newer overlay.
fn inspect_target(
    provider: &GitProvider<'_>,
    lease: &Lease,
    path: &str,
    applied: Option<&str>,
) -> Result<(PathBuf, String), PatchError> {
    let root = provider.validate(lease).map_err(workspace)?;
    let target = root.join(path);
    if target.canonicalize().map_err(workspace)?.as_os_str() != target.as_os_str() {
        return Err(PatchError::Scope);
    }
    let info = target.symlink_metadata().map_err(workspace)?;
    if !info.is_file() {
        return Err(PatchError::Scope);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if info.nlink() != 1 || info.mode() & 0o7000 != 0 {
            return Err(PatchError::Scope);
        }
    }
    if info.len() > MAX_TEXT as u64 {
        return Err(PatchError::TooLarge);
    }
    // A clean tracked blob, never an untracked file or a link stored in Git.
    let listing = git(
        &root,
        [
            "--literal-pathspecs",
            "ls-tree",
            "--full-tree",
            &lease.identity.baseline,
            "--",
            path,
        ],
    )
    .map_err(workspace)?;
    let (header, name) = listing.split_once('\t').ok_or(PatchError::Scope)?;
    if name != path || !(header.starts_with("100644 blob ") || header.starts_with("100755 blob ")) {
        return Err(PatchError::Scope);
    }
    let oid = header
        .split_whitespace()
        .last()
        .ok_or(PatchError::Baseline)?;
    if applied.is_none()
        && git(&root, ["hash-object", "--no-filters", "--", path]).map_err(workspace)? != oid
    {
        return Err(PatchError::Baseline);
    }
    // Check the real index separately. Checkpoint capture intentionally
    // ignores staging, so an intervening staged edit could otherwise hide.
    let staged = git(
        &root,
        [
            "--literal-pathspecs",
            "ls-files",
            "-v",
            "--stage",
            "--",
            path,
        ],
    )
    .map_err(workspace)?;
    let mode = header
        .split_whitespace()
        .next()
        .ok_or(PatchError::Baseline)?;
    if staged != format!("H {mode} {oid} 0\t{path}") {
        return Err(PatchError::Baseline);
    }
    let mut text = String::new();
    fs::File::open(&target)
        .map_err(workspace)?
        .take(MAX_TEXT as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|_| PatchError::Content)?;
    if text.len() > MAX_TEXT || text.contains('\0') {
        return Err(PatchError::Content);
    }
    if let Some(expected) = applied {
        if format!("{:x}", Sha256::digest(text.as_bytes())) != expected {
            return Err(PatchError::Content);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if (info.mode() & 0o111 != 0) != (mode == "100755") {
                return Err(PatchError::Scope);
            }
        }
        let status = overlay_status(&root)?;
        if status != format!(" M {path}\0") {
            return Err(PatchError::Workspace);
        }
        provider.validate(lease).map_err(workspace)?;
    }
    Ok((target, text))
}

impl Grant {
    pub fn bind(
        provider: &GitProvider<'_>,
        lease: &Lease,
        attempt: &Attempt,
        project: &str,
        path: &str,
    ) -> Result<Self, PatchError> {
        if attempt.operation() != Operation::Implement || attempt.project() != project {
            return Err(PatchError::Unauthorized);
        }
        if !parser::valid_path(path) {
            return Err(PatchError::Scope);
        }
        let (_, before) = read_target(provider, lease, path)?;
        let input = provider
            .checkpoint(lease)
            .map_err(workspace)?
            .digest()
            .to_owned();
        Ok(Self {
            lease: lease.clone(),
            attempt: attempt.trace_id().into(),
            project: project.into(),
            path: path.into(),
            before,
            input,
        })
    }

    pub fn preview(self, receipt: &Receipt) -> Result<Preview, PatchError> {
        let a = receipt.attempt();
        if a.operation() != Operation::Implement
            || a.trace_id() != self.attempt
            || a.project() != self.project
        {
            return Err(PatchError::Unauthorized);
        }
        let after = parser::parse(
            receipt.text().map_err(|_| PatchError::Unauthorized)?,
            &self.lease.identity.baseline,
            &self.path,
            &self.before,
        )?;
        let mut hash = Sha256::new();
        hash.update(b"airoom/text-proposal/v1");
        for field in [
            &self.attempt,
            &self.project,
            &self.input,
            &self.path,
            &self.before,
            &after,
        ] {
            hash.update((field.len() as u64).to_be_bytes());
            hash.update(field.as_bytes());
        }
        Ok(Preview {
            grant: self,
            after,
            digest: format!("{:x}", hash.finalize()),
        })
    }
}

impl Preview {
    pub(in crate::db::goals) fn check_repair_input(
        &self,
        provider: &GitProvider<'_>,
    ) -> Result<(), PatchError> {
        let root = provider.validate(self.lease()).map_err(workspace)?;
        if !overlay_status(&root)?.is_empty() {
            return Err(PatchError::Workspace);
        }
        Ok(())
    }

    pub(in crate::db::goals) fn lease(&self) -> &Lease {
        &self.grant.lease
    }

    pub fn before(&self) -> &str {
        &self.grant.before
    }
    pub fn after(&self) -> &str {
        &self.after
    }
    pub fn path(&self) -> &str {
        &self.grant.path
    }
    pub fn digest(&self) -> &str {
        &self.digest
    }

    /// Supply the digest from an independent, trusted review. Hold a SQLite
    /// writer lock across the final lease check and the atomic file rename.
    pub fn apply(
        self,
        provider: &GitProvider<'_>,
        reviewed_digest: &str,
        cancel: &CancellationToken,
    ) -> Result<(), PatchError> {
        if reviewed_digest != self.digest {
            return Err(PatchError::Review);
        }
        if cancel.is_cancelled() {
            return Err(PatchError::Cancelled);
        }
        let g = &self.grant;
        let _fence = Transaction::new_unchecked(provider.conn, TransactionBehavior::Immediate)
            .map_err(workspace)?;
        if provider.checkpoint(&g.lease).map_err(workspace)?.digest() != g.input {
            return Err(PatchError::Baseline);
        }
        let (target, before) = read_target(provider, &g.lease, &g.path)?;
        if before != g.before {
            return Err(PatchError::Baseline);
        }
        let dir = target.parent().ok_or(PatchError::Scope)?;
        #[cfg(unix)]
        let parent = fs::File::open(dir).map_err(workspace)?;
        let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(workspace)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let current = target.metadata().map_err(workspace)?;
            let replacement = tmp.as_file().metadata().map_err(workspace)?;
            if (current.uid(), current.gid()) != (replacement.uid(), replacement.gid()) {
                return Err(PatchError::Scope);
            }
        }
        tmp.write_all(self.after.as_bytes()).map_err(workspace)?;
        tmp.as_file()
            .set_permissions(target.metadata().map_err(workspace)?.permissions())
            .map_err(workspace)?;
        tmp.as_file().sync_all().map_err(workspace)?;
        provider.validate(&g.lease).map_err(workspace)?;
        if cancel.is_cancelled() {
            return Err(PatchError::Cancelled);
        }
        tmp.persist(&target).map_err(workspace)?;
        #[cfg(unix)]
        parent
            .sync_all()
            .map_err(|_| PatchError::DurabilityUnknown)?;
        Ok(())
    }
}
