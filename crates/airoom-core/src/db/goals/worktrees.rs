//! Git worktrees for supervised goals. The source repository and pool are
//! trusted local inputs. A successful check is a point-in-time observation,
//! not process isolation or permission to skip validation on completion.

mod patch;
pub mod provider;

use super::leases::{self, Lease, ObservedLease, WorkspaceIdentity};
use crate::error::{AiRoomError, Result};
use rusqlite::Connection;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;
use uuid::Uuid;

/// Create a pinned checkout outside the source root. The logical output
/// never becomes a filesystem path. Retain any unclaimed tree for inspection.
pub fn checkout(
    conn: &Connection,
    repo: &Path,
    pool: &Path,
    baseline: &str,
    output: &str,
    owner: &str,
) -> Result<Lease> {
    let baseline = validate_sha(baseline)?;
    if [output, owner]
        .iter()
        .any(|v| v.trim().is_empty() || v.trim() != *v)
    {
        return Err(AiRoomError::InvalidInput(
            "expected output and owner".into(),
        ));
    }
    let repo = repo.canonicalize()?;
    if !repo.is_dir() {
        return Err(AiRoomError::InvalidInput("repo is not a directory".into()));
    }
    let top = PathBuf::from(git(&repo, ["rev-parse", "--show-toplevel"])?).canonicalize()?;
    if top != repo {
        return Err(AiRoomError::InvalidInput(
            "repo must be canonical source root".into(),
        ));
    }
    let pool = pool.canonicalize()?;
    if !pool.is_dir() {
        return Err(AiRoomError::InvalidInput("pool is not a directory".into()));
    }
    if pool.starts_with(&repo) || repo.starts_with(&pool) {
        return Err(AiRoomError::InvalidInput(
            "pool must be outside repo".into(),
        ));
    }
    let source = common_dir(&repo)?;
    if pool.starts_with(&source) {
        return Err(AiRoomError::Permission(
            "pool overlaps repository metadata".into(),
        ));
    }
    let key = Uuid::new_v4().to_string();
    let target = pool.join(&key);
    match std::fs::symlink_metadata(&target) {
        Ok(_) => return Err(AiRoomError::Permission("output collision".into())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    ensure_commit(&repo, &baseline)?;
    let short = format!("airoom/{key}");
    let full = format!("refs/heads/{short}");
    let args = vec![
        OsString::from("worktree"),
        OsString::from("add"),
        OsString::from("--no-guess-remote"),
        OsString::from("-b"),
        OsString::from(short),
        target.as_os_str().to_os_string(),
        OsString::from(baseline.clone()),
    ];
    git(&repo, &args)?;
    let workspace = source.join("worktrees").join(&key);
    let identity = WorkspaceIdentity {
        provider: "git".into(),
        workspace: path_str(&workspace)?,
        repository: path_str(&source)?,
        baseline: baseline.clone(),
        path: path_str(&target)?,
        branch: full,
        expected_head: baseline,
    };
    validate_disk(&identity)?;
    leases::acquire(conn, output, &identity, owner)
}

/// Call before a write and again before accepting a worker result.
pub fn checked_path(conn: &Connection, lease: &Lease) -> Result<PathBuf> {
    let observed = ObservedLease {
        output: lease.output.clone(),
        identity: lease.identity.clone(),
        generation: lease.generation,
        owner: lease.owner.clone(),
    };
    leases::validate_lease(conn, &observed)?;
    let path = validate_disk(&lease.identity)?;
    leases::validate_lease(conn, &observed)?;
    Ok(path)
}

fn validate_disk(id: &WorkspaceIdentity) -> Result<PathBuf> {
    if id.provider != "git" {
        return Err(AiRoomError::Permission("unsupported provider".into()));
    }
    let raw = Path::new(&id.path);
    if !raw.is_absolute() {
        return Err(AiRoomError::InvalidInput(
            "lease path is not absolute".into(),
        ));
    }
    let path = raw.canonicalize()?;
    if path_str(&path)? != id.path {
        return Err(AiRoomError::Permission(
            "lease path is not canonical".into(),
        ));
    }
    if !path.is_dir() {
        return Err(AiRoomError::Permission("workspace missing".into()));
    }
    let baseline = validate_sha(&id.baseline)?;
    if baseline != id.baseline {
        return Err(AiRoomError::Permission("baseline not canonical".into()));
    }
    // This adapter has no checkpoint transition yet. Only the exact pinned
    // input may be the expected HEAD for a newly provisioned workspace.
    if baseline != id.expected_head {
        return Err(AiRoomError::Permission(
            "baseline and expected HEAD differ".into(),
        ));
    }
    let marker = path.join(".git");
    if !marker.symlink_metadata()?.is_file() {
        return Err(AiRoomError::Permission(
            "missing linked checkout metadata".into(),
        ));
    }
    ensure_commit(&path, &baseline)?;
    if !id.branch.starts_with("refs/heads/") {
        return Err(AiRoomError::Permission("branch must be full ref".into()));
    }
    let top = PathBuf::from(git(&path, ["rev-parse", "--show-toplevel"])?).canonicalize()?;
    if path_str(&top)? != id.path {
        return Err(AiRoomError::Permission("top-level mismatch".into()));
    }
    let common = common_dir(&path)?;
    if path_str(&common)? != id.repository {
        return Err(AiRoomError::Permission("common git dir mismatch".into()));
    }
    let workspace =
        PathBuf::from(git(&path, ["rev-parse", "--absolute-git-dir"])?).canonicalize()?;
    if path_str(&workspace)? != id.workspace {
        return Err(AiRoomError::Permission("workspace id mismatch".into()));
    }
    let backlink = std::fs::read_to_string(workspace.join("gitdir"))?;
    if workspace.parent() != Some(common.join("worktrees").as_path())
        || Path::new(backlink.trim_end_matches(['\r', '\n'])).canonicalize()? != marker
    {
        return Err(AiRoomError::Permission("workspace is not linked".into()));
    }
    if git(&path, ["symbolic-ref", "-q", "HEAD"])? != id.branch {
        return Err(AiRoomError::Permission("branch mismatch".into()));
    }
    let head = git(&path, ["rev-parse", "--verify", "HEAD"])?.to_ascii_lowercase();
    if head != id.expected_head {
        return Err(AiRoomError::Permission("HEAD mismatch".into()));
    }
    Ok(path)
}

fn validate_sha(s: &str) -> Result<String> {
    if !(s.len() == 40 || s.len() == 64) || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(AiRoomError::InvalidInput(
            "baseline must be full hex SHA".into(),
        ));
    }
    Ok(s.to_ascii_lowercase())
}

fn ensure_commit(path: &Path, sha: &str) -> Result<()> {
    if git(path, ["rev-parse", "--verify", sha])? != sha
        || git(path, ["cat-file", "-t", sha])? != "commit"
    {
        return Err(AiRoomError::InvalidInput("baseline is not a commit".into()));
    }
    Ok(())
}

fn common_dir(path: &Path) -> Result<PathBuf> {
    let raw = PathBuf::from(git(path, ["rev-parse", "--git-common-dir"])?);
    let p = if raw.is_absolute() {
        raw
    } else {
        path.join(raw)
    };
    Ok(p.canonicalize()?)
}

fn path_str(p: &Path) -> Result<String> {
    p.to_str()
        .map(str::to_string)
        .ok_or_else(|| AiRoomError::Other("path is not UTF-8".into()))
}

pub(super) fn command(cwd: &Path) -> Command {
    let mut c = Command::new("git");
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy().to_ascii_uppercase().starts_with("GIT_") {
            c.env_remove(k);
        }
    }
    let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
    c.env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null)
        .env("GIT_CONFIG_SYSTEM", null)
        .env("GIT_TERMINAL_PROMPT", "0")
        .arg("-C")
        .arg(cwd)
        .arg("-c")
        .arg(format!("core.hooksPath={null}"))
        .arg("-c")
        .arg("core.fsmonitor=false")
        .arg("-c")
        .arg("submodule.recurse=false");
    c
}

pub(super) fn git<I, S>(cwd: &Path, args: I) -> Result<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let out = command(cwd).args(args).output()?;
    if !out.status.success() {
        return Err(AiRoomError::Other(format!(
            "git command failed ({})",
            out.status
        )));
    }
    String::from_utf8(out.stdout)
        .map(|s| s.trim_end_matches(['\r', '\n']).to_string())
        .map_err(|_| AiRoomError::Other("git output is not UTF-8".into()))
}

/// Observe a trusted local verification checkout, never a path supplied
/// by a resident. Require a clean commit descending from the goal baseline.
pub(super) fn review_head(path: &Path, baseline: &str) -> Result<String> {
    let baseline = validate_sha(baseline)?;
    let repo = path.canonicalize()?;
    let top = PathBuf::from(git(&repo, ["rev-parse", "--show-toplevel"])?).canonicalize()?;
    if top != repo
        || !git(
            &repo,
            [
                "--no-optional-locks",
                "status",
                "--porcelain=v1",
                "--untracked-files=all",
            ],
        )?
        .is_empty()
    {
        return Err(AiRoomError::Permission(
            "verification checkout is not clean".into(),
        ));
    }
    let head = git(&repo, ["rev-parse", "--verify", "HEAD"])?;
    ensure_commit(&repo, &head)?;
    if head == baseline || git(&repo, ["merge-base", &baseline, &head])? != baseline {
        return Err(AiRoomError::Permission(
            "verification needs a new descendant of the baseline".into(),
        ));
    }
    Ok(head)
}

/// Compare immutable Git objects, never checkout text transformed by filters.
/// The initial repair adapter supports a single reviewed text-file change.
pub(super) fn verify_repair_tree(
    repo: &Path,
    baseline: &str,
    head: &str,
    path: &str,
    expected: &[u8],
) -> Result<()> {
    let mismatch =
        || AiRoomError::Permission("repair commit differs from the reviewed patch".into());
    let parents = git(repo, ["rev-list", "--parents", "-n", "1", head])?;
    let changed = git(
        repo,
        [
            "diff-tree",
            "--no-commit-id",
            "--no-renames",
            "--name-only",
            "-r",
            "-z",
            baseline,
            head,
        ],
    )?;
    if parents != format!("{head} {baseline}") || changed != format!("{path}\0") {
        return Err(mismatch());
    }
    let entry = |sha: &str| git(repo, ["--literal-pathspecs", "ls-tree", sha, "--", path]);
    let before = entry(baseline)?;
    let after = entry(head)?;
    let mode = after.split_whitespace().next().ok_or_else(mismatch)?;
    if !matches!(mode, "100644" | "100755") || before.split_whitespace().next() != Some(mode) {
        return Err(mismatch());
    }
    let blob = after.split_whitespace().nth(2).ok_or_else(mismatch)?;
    if git(repo, ["cat-file", "-s", blob])? != expected.len().to_string() {
        return Err(mismatch());
    }
    let bytes = command(repo).args(["cat-file", "blob", blob]).output()?;
    if !bytes.status.success() || bytes.stdout != expected {
        return Err(mismatch());
    }
    Ok(())
}

#[cfg(test)]
pub(super) mod tests;
