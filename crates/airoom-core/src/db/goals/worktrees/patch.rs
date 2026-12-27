use super::command;
use crate::error::{AiRoomError, Result};
use std::io::Write;
use std::path::Path;

// A gitlink records one commit ID. It cannot represent the nested working
// files. Check both the pinned index and any newly discovered repositories.
fn require_flat_index(path: &Path, index: &Path) -> Result<()> {
    let out = command(path)
        .env("GIT_INDEX_FILE", index)
        .args(["ls-files", "--stage", "-z"])
        .output()?;
    if !out.status.success() {
        return Err(AiRoomError::Other("cannot inspect checkpoint index".into()));
    }
    if out
        .stdout
        .split(|b| *b == 0)
        .any(|line| line.starts_with(b"160000 "))
    {
        return Err(AiRoomError::InvalidInput(
            "checkpoint does not support nested Git worktrees or submodules".into(),
        ));
    }
    Ok(())
}

pub(super) fn capture(path: &Path, baseline: &str) -> Result<Vec<u8>> {
    let tmp = tempfile::tempdir()?;
    let index = tmp.path().join("index");

    let out = command(path)
        .env("GIT_INDEX_FILE", &index)
        .args(["read-tree", baseline])
        .output()?;
    if !out.status.success() {
        return Err(AiRoomError::Other("git read-tree failed".into()));
    }

    require_flat_index(path, &index)?;
    let out = command(path)
        .env("GIT_INDEX_FILE", &index)
        .args(["add", "-A"])
        .output()?;
    if !out.status.success() {
        return Err(AiRoomError::Other("git add failed".into()));
    }

    require_flat_index(path, &index)?;
    let out = command(path)
        .env("GIT_INDEX_FILE", &index)
        .args([
            "diff",
            "--cached",
            "--binary",
            "--full-index",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--no-color",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            baseline,
            "--",
            ".",
        ])
        .output()?;
    if !out.status.success() {
        return Err(AiRoomError::Other("git diff failed".into()));
    }
    Ok(out.stdout)
}

pub(super) fn apply(path: &Path, patch: &[u8]) -> Result<()> {
    if patch.is_empty() {
        return Ok(());
    }
    let mut file = tempfile::NamedTempFile::new()?;
    file.write_all(patch)?;
    file.flush()?;

    let out = command(path)
        .args(["apply", "--binary", "--whitespace=nowarn"])
        .arg(file.path())
        .output()?;
    if !out.status.success() {
        return Err(AiRoomError::Other("git apply failed".into()));
    }
    Ok(())
}
