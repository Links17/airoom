//! Resolve a range only if the recorded strategy explains the exact tree.
//! No checkout, index, tracking branch or user ref is advanced by this code.
use super::*;
use crate::db::goals::worktrees::{command, git};

pub struct Grant<'a> {
    pub allow: &'a Allowlist,
    pub request: Uuid,
    pub child: &'a GoalSnapshot,
    pub method: MergeMethod,
    pub can_prepare: bool,
}
fn tree(repo: &Path, sha: &str) -> Result<String> {
    git(repo, ["rev-parse", "--verify", &format!("{sha}^{{tree}}")])
}
fn tip(repo: &Path, r: &Request) -> Result<String> {
    git(
        repo,
        [
            "rev-parse",
            "--verify",
            &format!("refs/heads/{}^{{commit}}", r.target),
        ],
    )
}
fn scope(repo: &Path, from: &str, to: &str, child: &GoalSnapshot) -> Result<()> {
    let paths = git(
        repo,
        [
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--name-only",
            "-z",
            from,
            to,
            "--",
        ],
    )?;
    if paths.is_empty()
        || paths
            .split_terminator('\0')
            .any(|p| !child.spec.allowed_scope.iter().any(|s| p == s))
    {
        return Err(invalid("empty or out-of-scope patch"));
    }
    Ok(())
}
fn resolve(repo: &Path, policy: &Policy, merged: &str, method: MergeMethod) -> Result<()> {
    let route = &policy.route;
    let base = route.base.as_str();
    let head = route.head.as_str();
    if !valid_policy(policy)
        || !valid_sha(merged)
        || method == MergeMethod::Queue
        || (policy.method != MergeMethod::Queue && policy.method != method)
    {
        return Err(invalid("explicit matching merge strategy required"));
    }
    git(repo, ["merge-base", "--is-ancestor", base, head])?;
    let history = git(
        repo,
        [
            "rev-list",
            "--parents",
            "--reverse",
            &format!("{base}..{merged}"),
        ],
    )?;
    let parents = git(repo, ["rev-list", "--parents", "-1", merged])?;
    let fields = parents.split_whitespace().collect::<Vec<_>>();
    let exact = match method {
        MergeMethod::Merge => fields == [merged, base, head],
        MergeMethod::Squash => fields == [merged, base],
        MergeMethod::Rebase => {
            let mut prev = base;
            for line in history.lines() {
                let row = line.split_whitespace().collect::<Vec<_>>();
                if row.len() != 2 || row[1] != prev {
                    return Err(invalid("ambiguous rebased range"));
                }
                prev = row[0];
            }
            prev == merged && merged != base
        }
        MergeMethod::Queue => false,
    };
    if !exact || tree(repo, head)? != tree(repo, merged)? {
        return Err(invalid(
            "ambiguous integration history or changed source tree",
        ));
    }
    Ok(())
}
impl WorkspaceDb {
    pub(crate) fn backport_preflight(&self, g: &Grant<'_>) -> Result<Record> {
        let r = self.backport(g.request)?;
        authorized(g.allow, &r.request)?;
        if !g.can_prepare
            || g.child.id == r.goal
            || g.method == MergeMethod::Queue
            || r.stage != Stage::Requested
            || self.goal_snapshot(&g.child.id, None)? != *g.child
        {
            return Err(invalid(
                "current independent release goal and preparation grant required",
            ));
        }
        Ok(r)
    }

    pub(crate) fn prepare_patch(
        &self,
        repo: &Path,
        g: &Grant<'_>,
        ticket: Uuid,
        generation: i64,
    ) -> Result<Record> {
        let _owner = self.execution_owner()?;
        let r = self.backport_preflight(g)?;
        let origin = {
            let db = self.goals_mutex()?;
            source(&db, &r.goal, r.revision, r.request.source)?
        };
        let policy = &origin.operation.pin.policy;
        let merged = &r.request.merged;
        let base = &g.child.spec.baseline_commit;
        if tip(repo, &r.request)? != *base || git(repo, ["rev-parse", "HEAD"])? != *base {
            return Err(invalid("release tip moved"));
        }
        resolve(repo, policy, merged, g.method)?;
        scope(repo, &policy.route.base, merged, g.child)?;
        // A three-tree merge applies the complete integrated delta without
        // advancing HEAD or attempting to cherry-pick an arbitrary parent.
        let out = command(repo)
            .args([
                "merge-tree",
                "--write-tree",
                "--messages",
                "--name-only",
                &format!("--merge-base={}", policy.route.base),
                base,
                merged,
            ])
            .output()?;
        let messages = String::from_utf8_lossy(&out.stdout);
        let result = messages
            .lines()
            .next()
            .ok_or_else(|| invalid("merge-tree unavailable"))?;
        if !valid_sha(result) {
            return Err(invalid("expected a result tree"));
        }
        let stage = match out.status.code() {
            Some(1) => {
                let diff = command(repo)
                    .args([
                        "diff",
                        "--binary",
                        "--no-ext-diff",
                        "--no-textconv",
                        base,
                        result,
                        "--",
                    ])
                    .output()?;
                if !diff.status.success() {
                    return Err(invalid("conflict evidence unavailable"));
                }
                Stage::Conflict {
                    tree: result.into(),
                    diagnostic: messages.into_owned(),
                    diff: diff.stdout,
                }
            }
            Some(0) if result == tree(repo, base)? => Stage::AlreadyPresent {
                tree: result.into(),
            },
            Some(0) => {
                scope(repo, base, result, g.child)?;
                let sha = git(
                    repo,
                    [
                        "-c",
                        "user.name=AIroom",
                        "-c",
                        "user.email=backport@example.invalid",
                        "-c",
                        "commit.gpgsign=false",
                        "commit-tree",
                        result,
                        "-p",
                        base,
                        "-m",
                        &format!("Backport {merged} for {}", r.request.id),
                    ],
                )?;
                if !valid_sha(&sha) {
                    return Err(invalid("invalid candidate object"));
                }
                Stage::Candidate { sha }
            }
            _ => return Err(invalid("could not construct backport")),
        };
        if tip(repo, &r.request)? != *base || self.backport_preflight(g)? != r {
            return Err(invalid("target changed"));
        }
        let mut next = r.clone();
        next.assignment = Some(Assignment {
            ticket,
            generation,
            child: g.child.id.clone(),
            revision: g.child.revision,
            base: base.clone(),
            method: g.method,
        });
        next.stage = stage;
        if let Stage::Candidate { sha } = next.stage {
            next.stage = Stage::Preparing { sha };
            self.update_backport(&r, next)?;
            return self.resume_backport_pin(repo, g);
        }
        self.update_backport(&r, next)
    }

    /// Recover a private object pin with the original assignment. The host
    /// supplies a trusted checkout of the same repository after fencing the
    /// original writer. Never rewrite a different ref or create a new commit.
    pub fn resume_backport_pin(&self, repo: &Path, g: &Grant<'_>) -> Result<Record> {
        let _owner = self.execution_owner()?;
        let r = self.backport(g.request)?;
        authorized(g.allow, &r.request)?;
        let assignment = r
            .assignment
            .as_ref()
            .ok_or_else(|| invalid("missing release assignment"))?;
        if !g.can_prepare
            || assignment.child != g.child.id
            || assignment.revision != g.child.revision
            || assignment.method != g.method
            || self.goal_snapshot(&g.child.id, None)? != *g.child
            || tip(repo, &r.request)? != assignment.base
        {
            return Err(invalid("release assignment changed"));
        }
        let sha = match &r.stage {
            Stage::Preparing { sha } => sha,
            Stage::Candidate { .. } => return Ok(r),
            _ => return Err(invalid("expected pending private pin")),
        };
        let name = format!("refs/airoom/backports/{}", assignment.ticket);
        if git(repo, ["rev-parse", "--verify", &format!("{sha}^")])? != assignment.base {
            return Err(invalid("candidate parent changed"));
        }
        if git(repo, ["rev-parse", "--verify", &name]).as_ref().ok() != Some(sha) {
            git(
                repo,
                [
                    "update-ref",
                    "--no-deref",
                    &name,
                    sha,
                    &"0".repeat(sha.len()),
                ],
            )?;
        }
        let mut next = r.clone();
        next.stage = Stage::Candidate { sha: sha.clone() };
        self.update_backport(&r, next)
    }
}
