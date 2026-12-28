//! Local integration refs only. Never check out, pull or execute a candidate.
use super::{invalid, Result, Surface, ALL};
use crate::db::goals::worktrees::git;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, path::Path};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Group {
    pub sha: String,
    /// Includes merged side commits, in topological order.
    pub commits: Vec<String>,
    pub paths: Vec<String>,
    pub surfaces: BTreeSet<Surface>,
}

fn risks(paths: &[String]) -> BTreeSet<Surface> {
    use Surface::*;
    let mut result = BTreeSet::new();
    if paths.is_empty() {
        result.extend(ALL)
    }
    for path in paths {
        let path = path.to_ascii_lowercase();
        if path.starts_with("ui/src/mobile/") {
            result.insert(Mobile);
        } else if path.starts_with("ui/") {
            result.extend([Desktop, Mobile]);
        } else if path.starts_with("src-tauri/") {
            result.insert(Desktop);
        } else {
            // Unknown paths, core code, shared configuration and protocol
            // changes require every check. A filename is not a risk policy.
            result.extend(ALL);
        }
    }
    result
}
pub(super) fn head(repo: &Path, branch: &str) -> Result<String> {
    if Path::new(&git(repo, ["rev-parse", "--show-toplevel"])?).canonicalize()? != repo {
        return Err(invalid("select a repository root"));
    }
    let name = format!("refs/heads/{branch}");
    git(repo, ["check-ref-format", &name])?;
    git(
        repo,
        ["rev-parse", "--verify", &format!("{name}^{{commit}}")],
    )
}
pub(super) fn groups(repo: &Path, base: &str, tip: &str) -> Result<Vec<Group>> {
    if base == tip {
        return Ok(Vec::new());
    }
    let commits = git(
        repo,
        [
            "rev-list",
            "--reverse",
            "--first-parent",
            &format!("{base}..{tip}"),
        ],
    )?;
    let first = commits
        .lines()
        .next()
        .ok_or_else(|| invalid("reconcile rewritten integration baseline"))?;
    let parents = git(repo, ["rev-list", "--parents", "-1", first])?;
    if parents.split_whitespace().nth(1) != Some(base) {
        return Err(invalid("reconcile rewritten integration baseline"));
    }
    let mut parent = base;
    let mut groups = Vec::new();
    for sha in commits.lines() {
        let members = git(
            repo,
            [
                "rev-list",
                "--topo-order",
                "--reverse",
                &format!("{parent}..{sha}"),
            ],
        )?;
        let changed = git(
            repo,
            [
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--ignore-submodules=none",
                "--no-renames",
                "--name-only",
                "-z",
                parent,
                sha,
                "--",
            ],
        )?;
        let paths: Vec<_> = changed.split_terminator('\0').map(str::to_owned).collect();
        groups.push(Group {
            sha: sha.into(),
            commits: members.lines().map(str::to_owned).collect(),
            surfaces: risks(&paths),
            paths,
        });
        parent = sha;
    }
    Ok(groups)
}
