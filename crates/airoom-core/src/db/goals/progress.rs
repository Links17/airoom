use super::{Evidence, GoalSnapshot, Outcome};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactState {
    Verified,
    Missing,
    Unconfirmed,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Passed,
    Failed,
    NotRun,
    Missing,
    Stale,
    MissingArtifact,
    Unconfirmed,
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct Check {
    pub index: usize,
    pub name: String,
    pub evidence: Option<Evidence>,
    pub status: Status,
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NextAction {
    AllVerified,
    AddCriteria,
    Run { criteria: Vec<usize> },
    Refresh { criteria: Vec<usize> },
    Fix { criteria: Vec<usize> },
    SupplyArtifacts { criteria: Vec<usize> },
    ConfirmArtifacts { criteria: Vec<usize> },
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    pub goal_id: String,
    pub title: String,
    pub revision: i64,
    pub version: i64,
    pub candidate_sha: Option<String>,
    pub candidate_confirmed: bool,
    pub checks: Vec<Check>,
    pub all_verified: bool,
    pub next_action: NextAction,
    pub last_artifact: Option<ArtifactState>,
    pub last_artifact_ref: Option<String>,
}

pub fn project(
    snapshot: &GoalSnapshot,
    candidate: Option<&str>,
    artifact: impl Fn(&Evidence) -> ArtifactState,
) -> Progress {
    let explicit = candidate.filter(|sha| !sha.is_empty());
    let display_sha = explicit
        .map(str::to_string)
        .or_else(|| snapshot.checks.last().map(|e| e.candidate_sha.clone()));
    let mut checks = Vec::with_capacity(snapshot.spec.criteria.len());
    for (index, name) in snapshot.spec.criteria.iter().enumerate() {
        let historical = latest(&snapshot.checks, index);
        let matched = display_sha
            .as_deref()
            .and_then(|sha| latest_matching(&snapshot.checks, index, sha));
        let (evidence, status) = match matched {
            Some(e) => (Some(e.clone()), status_for(e, &artifact)),
            None => match historical {
                Some(e) => (Some(e.clone()), Status::Stale),
                None => (None, Status::Missing),
            },
        };
        checks.push(Check {
            index,
            name: name.clone(),
            evidence,
            status,
        });
    }
    let all_verified = explicit.is_some()
        && !checks.is_empty()
        && checks.iter().all(|c| {
            c.status == Status::Passed
                && c.evidence
                    .as_ref()
                    .is_some_and(|e| Some(e.candidate_sha.as_str()) == explicit)
        });
    let next_action = next_action(&checks, all_verified);
    let last = snapshot
        .checks
        .iter()
        .rev()
        .find(|e| Some(&e.candidate_sha) == display_sha.as_ref());
    let last_artifact = last.map(artifact);
    Progress {
        goal_id: snapshot.id.clone(),
        title: snapshot.spec.title.clone(),
        revision: snapshot.revision,
        version: snapshot.version,
        candidate_sha: display_sha,
        candidate_confirmed: explicit.is_some(),
        last_artifact_ref: last.map(|e| e.artifact_ref.clone()),
        checks,
        all_verified,
        next_action,
        last_artifact,
    }
}

fn latest<'a>(checks: &'a [Evidence], index: usize) -> Option<&'a Evidence> {
    checks.iter().rev().find(|e| e.criterion == index)
}

fn latest_matching<'a>(checks: &'a [Evidence], index: usize, sha: &str) -> Option<&'a Evidence> {
    checks
        .iter()
        .rev()
        .find(|e| e.criterion == index && e.candidate_sha == sha)
}

fn status_for(e: &Evidence, artifact: &impl Fn(&Evidence) -> ArtifactState) -> Status {
    match e.outcome {
        Outcome::Failed => Status::Failed,
        Outcome::NotRun => Status::NotRun,
        Outcome::Passed => match artifact(e) {
            ArtifactState::Verified => Status::Passed,
            ArtifactState::Missing => Status::MissingArtifact,
            ArtifactState::Unconfirmed => Status::Unconfirmed,
        },
    }
}

fn next_action(checks: &[Check], all_verified: bool) -> NextAction {
    if checks.is_empty() {
        return NextAction::AddCriteria;
    }
    if all_verified {
        return NextAction::AllVerified;
    }
    let (mut run, mut refresh, mut fix, mut artifacts, mut confirm) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for c in checks {
        match c.status {
            Status::Missing | Status::NotRun => run.push(c.index),
            Status::Stale => refresh.push(c.index),
            Status::Failed => fix.push(c.index),
            Status::MissingArtifact => artifacts.push(c.index),
            Status::Unconfirmed => confirm.push(c.index),
            Status::Passed => {}
        }
    }
    if !run.is_empty() {
        NextAction::Run { criteria: run }
    } else if !refresh.is_empty() {
        NextAction::Refresh { criteria: refresh }
    } else if !fix.is_empty() {
        NextAction::Fix { criteria: fix }
    } else if !artifacts.is_empty() {
        NextAction::SupplyArtifacts {
            criteria: artifacts,
        }
    } else if !confirm.is_empty() {
        NextAction::ConfirmArtifacts { criteria: confirm }
    } else {
        NextAction::Refresh {
            criteria: checks.iter().map(|c| c.index).collect(),
        }
    }
}

// Only content-addressed local artifacts are resolved. Never dereference an
// arbitrary path or URL from a report during a read.
fn local_artifact(root: &std::path::Path, e: &Evidence) -> ArtifactState {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    if !super::is_hex(&e.digest, 64) || e.artifact_ref != format!("artifact://sha256/{}", e.digest)
    {
        return ArtifactState::Unconfirmed;
    }
    let target = root.join("goals").join("artifacts").join(&e.digest);
    let path = match target.canonicalize() {
        Ok(p) if p == target => p,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return ArtifactState::Missing,
        _ => return ArtifactState::Unconfirmed,
    };
    const MAX: u64 = 8 * 1024 * 1024;
    if !path.metadata().is_ok_and(|m| m.is_file() && m.len() <= MAX) {
        return ArtifactState::Unconfirmed;
    }
    let Ok(file) = std::fs::File::open(&path) else {
        return ArtifactState::Unconfirmed;
    };
    let mut sha = Sha256::new();
    match std::io::copy(&mut file.take(MAX + 1), &mut sha) {
        Ok(n) if n <= MAX && format!("{:x}", sha.finalize()) == e.digest => ArtifactState::Verified,
        _ => ArtifactState::Unconfirmed,
    }
}

/// Read without opening a workspace runtime, seeding templates or applying
/// migrations. A workspace predating goal storage has an empty goal list.
pub(crate) fn read(path: &std::path::Path) -> crate::error::Result<Vec<Progress>> {
    use rusqlite::{Connection, OpenFlags};
    if !path.try_exists()? {
        return Ok(vec![]);
    }
    let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let tx = db.unchecked_transaction()?;
    let initialized: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='goals')",
        [],
        |row| row.get(0),
    )?;
    if !initialized {
        return Ok(vec![]);
    }
    let ids = tx
        .prepare("SELECT id FROM goals ORDER BY id")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let snapshots = ids
        .iter()
        .map(|id| super::load_snapshot(&tx, id, None))
        .collect::<crate::error::Result<Vec<_>>>()?;
    tx.commit()?;
    let root = path
        .canonicalize()?
        .parent()
        .ok_or_else(|| {
            crate::error::AiRoomError::InvalidInput("missing workspace directory".into())
        })?
        .canonicalize()?;
    Ok(snapshots
        .iter()
        .map(|s| project(s, None, |e| local_artifact(&root, e)))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::super::GoalSpec;
    use super::*;

    fn art(e: &Evidence) -> ArtifactState {
        match e.artifact_ref.as_str() {
            "verified" => ArtifactState::Verified,
            "missing" => ArtifactState::Missing,
            _ => ArtifactState::Unconfirmed,
        }
    }

    fn ev(
        criterion: usize,
        sha: &str,
        outcome: Outcome,
        artifact_ref: &str,
        reason: Option<&str>,
    ) -> Evidence {
        Evidence {
            criterion,
            candidate_sha: sha.into(),
            environment: "mobile".into(),
            verifier_version: "1".into(),
            digest: format!("d{criterion}-{sha}"),
            artifact_ref: artifact_ref.into(),
            outcome,
            reason: reason.map(str::to_string),
        }
    }

    fn mobile_snapshot() -> GoalSnapshot {
        GoalSnapshot {
            id: "goal-mobile".into(),
            version: 7,
            revision: 3,
            spec: GoalSpec {
                title: "Mobile release".into(),
                baseline_commit: "base".into(),
                allowed_scope: vec!["app/**".into()],
                delivery_boundary: "mobile".into(),
                criteria: vec![
                    "static checks".into(),
                    "runtime smoke".into(),
                    "legacy compatibility".into(),
                    "artifact bundle".into(),
                ],
            },
            rooms: vec!["mobile".into()],
            checks: vec![
                ev(0, "cand-1", Outcome::Passed, "verified", None),
                ev(
                    1,
                    "cand-1",
                    Outcome::NotRun,
                    "missing",
                    Some("device offline"),
                ),
                ev(2, "old-cand", Outcome::Passed, "verified", None),
                ev(3, "cand-1", Outcome::Passed, "missing", None),
            ],
        }
    }

    #[test]
    fn mobile_fixture_projects_statuses() {
        let p = project(&mobile_snapshot(), Some("cand-1"), art);
        assert_eq!(p.goal_id, "goal-mobile");
        assert_eq!(p.candidate_sha.as_deref(), Some("cand-1"));
        assert!(!p.all_verified);
        let statuses: Vec<Status> = p.checks.iter().map(|c| c.status).collect();
        assert_eq!(
            statuses,
            vec![
                Status::Passed,
                Status::NotRun,
                Status::Stale,
                Status::MissingArtifact
            ]
        );
        assert_eq!(
            p.checks[1].evidence.as_ref().unwrap().reason.as_deref(),
            Some("device offline")
        );
        assert_eq!(
            p.checks[2].evidence.as_ref().unwrap().candidate_sha,
            "old-cand"
        );
        assert_eq!(p.last_artifact, Some(ArtifactState::Missing));
        assert_eq!(p.next_action, NextAction::Run { criteria: vec![1] });
    }

    #[test]
    fn reported_candidate_is_display_only() {
        let p = project(&mobile_snapshot(), None, art);
        assert_eq!(p.candidate_sha.as_deref(), Some("cand-1"));
        assert!(!p.candidate_confirmed);
        assert_eq!(p.checks[0].status, Status::Passed);
        assert!(!p.all_verified);
        assert_eq!(p.next_action, NextAction::Run { criteria: vec![1] });
    }

    fn one_snapshot(sha: &str, outcome: Outcome, artifact_ref: &str) -> GoalSnapshot {
        GoalSnapshot {
            id: "g".into(),
            version: 1,
            revision: 1,
            spec: GoalSpec {
                title: "T".into(),
                baseline_commit: "b".into(),
                allowed_scope: vec![],
                delivery_boundary: "d".into(),
                criteria: vec!["only".into()],
            },
            rooms: vec![],
            checks: vec![ev(0, sha, outcome, artifact_ref, None)],
        }
    }

    #[test]
    fn selected_candidate_never_uses_another_candidates_artifact() {
        let mut s = one_snapshot("a", Outcome::Passed, "verified");
        s.checks.push(ev(0, "b", Outcome::Failed, "missing", None));
        let p = project(&s, Some("a"), art);
        assert_eq!(p.last_artifact_ref.as_deref(), Some("verified"));
        assert_eq!(p.last_artifact, Some(ArtifactState::Verified));
        assert_eq!(project(&s, Some("c"), art).last_artifact, None);
    }

    #[test]
    fn all_verified_requires_explicit_matching_verified_nonempty() {
        let snap = one_snapshot("cand-9", Outcome::Passed, "verified");
        let p = project(&snap, Some("cand-9"), art);
        assert!(p.all_verified);
        assert_eq!(p.next_action, NextAction::AllVerified);
        assert_eq!(p.checks[0].status, Status::Passed);

        let wrong = project(&snap, Some("other"), art);
        assert_eq!(wrong.checks[0].status, Status::Stale);
        assert!(!wrong.all_verified);

        let mut empty = snap.clone();
        empty.spec.criteria.clear();
        let e = project(&empty, Some("cand-9"), art);
        assert!(e.checks.is_empty());
        assert!(!e.all_verified);
        assert_eq!(e.next_action, NextAction::AddCriteria);

        let u = project(
            &one_snapshot("cand-9", Outcome::Passed, "pending"),
            Some("cand-9"),
            art,
        );
        assert_eq!(u.checks[0].status, Status::Unconfirmed);
        assert!(!u.all_verified);
        assert_eq!(
            u.next_action,
            NextAction::ConfirmArtifacts { criteria: vec![0] }
        );
    }
}

#[cfg(test)]
mod storage_tests {
    use super::*;
    use crate::db::{goals::GoalSpec, WorkspaceDb};
    use crate::models::GlobalConfig;
    use rusqlite::Connection;
    use sha2::{Digest, Sha256};
    use std::fs;

    #[test]
    fn empty_and_legacy_reads_do_not_initialize_workspace_or_tables() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("chat.db");
        assert!(read(&db).unwrap().is_empty());
        assert!(!db.exists());
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("CREATE TABLE rooms (id TEXT PRIMARY KEY);")
            .unwrap();
        assert!(read(&db).unwrap().is_empty());
        let tables: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='table'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 1);
    }

    #[test]
    fn read_only_projection_rechecks_managed_artifacts_without_crediting_delivery() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("chat.db");
        let ws = WorkspaceDb::open(&db, &GlobalConfig::default().agent_templates, 4, "en").unwrap();
        let mut goal = ws
            .create_goal(GoalSpec {
                title: "Launch".into(),
                baseline_commit: "a".repeat(40),
                allowed_scope: vec!["mobile".into()],
                delivery_boundary: "local".into(),
                criteria: vec!["asset checks".into(), "widget tests".into()],
            })
            .unwrap();
        let dir = tmp.path().join("goals/artifacts");
        fs::create_dir_all(&dir).unwrap();
        let digest = format!("{:x}", Sha256::digest(b"asset checks"));
        let file = dir.join(&digest);
        fs::write(&file, b"asset checks").unwrap();
        for (criterion, outcome, reason) in [
            (0, Outcome::Passed, None),
            (
                1,
                Outcome::NotRun,
                Some("missing package_config.json".to_string()),
            ),
        ] {
            let e = Evidence {
                criterion,
                outcome,
                reason,
                candidate_sha: "b".repeat(40),
                environment: "fixture".into(),
                verifier_version: "1".into(),
                artifact_ref: if criterion == 0 {
                    format!("artifact://sha256/{digest}")
                } else {
                    "artifact://missing".into()
                },
                digest: digest.clone(),
            };
            goal = ws
                .record_goal_check(&goal.id, goal.version, goal.revision, e)
                .unwrap();
        }
        let observer = Connection::open(&db).unwrap();
        let version = || {
            observer
                .query_row("PRAGMA data_version", [], |r| r.get::<_, i64>(0))
                .unwrap()
        };
        let before = version();
        let p = read(&db).unwrap().remove(0);
        assert_eq!(p.checks[0].status, Status::Passed);
        assert_eq!(p.checks[1].status, Status::NotRun);
        assert!(!p.candidate_confirmed && !p.all_verified);
        assert_eq!(p, read(&db).unwrap().remove(0));
        fs::write(&file, b"changed").unwrap();
        assert_eq!(read(&db).unwrap()[0].checks[0].status, Status::Unconfirmed);
        fs::remove_file(&file).unwrap();
        assert_eq!(
            read(&db).unwrap()[0].checks[0].status,
            Status::MissingArtifact
        );
        assert_eq!(before, version());
        assert_eq!(goal, ws.goal_snapshot(&goal.id, None).unwrap());
    }
}
