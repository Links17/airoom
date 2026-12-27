//! Local-only fixture. An independent verifier reads immutable Git objects,
//! never the writer's claimed result or its mutable checkout.
use super::{commit, run};
use crate::db::{
    goals::{
        plan::{Blocker, Condition, Context, Step},
        repair::Terminal,
        repair_store::Event,
        reports::{import_report, Expected},
        Evidence, GoalSpec, Outcome,
    },
    WorkspaceDb,
};
use crate::models::GlobalConfig;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{fs, path::Path};

fn verify(repo: &Path, sha: &str, artifacts: &Path) -> Evidence {
    let contents = run(repo, &["show", &format!("{sha}:limits.json")]);
    let parsed: serde_json::Value = serde_json::from_str(&contents).unwrap();
    let ok = parsed["min"] == 0 && parsed["max"] == 100;
    let bytes = serde_json::to_vec(&json!({
        "schema_version":1,"criterion":0,"candidate_sha":sha,
        "environment":"fixture","verifier_version":"limits-v1",
        "executed":1,"passed":u8::from(ok),"failed":u8::from(!ok)
    }))
    .unwrap();
    let digest = format!("{:x}", Sha256::digest(&bytes));
    let path = artifacts.join(&digest);
    fs::write(&path, bytes).unwrap();
    import_report(
        &Expected {
            criterion: 0,
            candidate_sha: sha,
            environment: "fixture",
            verifier_version: "limits-v1",
            digest: &digest,
            artifact_ref: &format!("artifact://sha256/{digest}"),
        },
        &fs::read(path).unwrap(),
    )
    .unwrap()
}

fn exercise(budget: u8, fix: bool) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let main = root.join("repo");
    let worker = root.join("worker");
    let artifacts = root.join("goals/artifacts");
    fs::create_dir_all(&artifacts).unwrap();
    fs::create_dir(&main).unwrap();
    run(&main, &["init", "-q"]);
    fs::write(main.join("limits.json"), r#"{"min":1,"max":99}"#).unwrap();
    run(&main, &["add", "limits.json"]);
    commit(&main, "initial limits");
    let base = run(&main, &["rev-parse", "HEAD"]);
    run(
        &main,
        &[
            "worktree",
            "add",
            "--detach",
            "-q",
            worker.to_str().unwrap(),
            &base,
        ],
    );
    let open = || {
        WorkspaceDb::open(
            &root.join("workspace.db"),
            &GlobalConfig::default().agent_templates,
            4,
            "en",
        )
        .unwrap()
    };
    let mut db = open();
    let mut g = db
        .create_goal(GoalSpec {
            title: "Use inclusive percentage limits".into(),
            baseline_commit: base.clone(),
            allowed_scope: vec!["limits.json".into()],
            delivery_boundary: "local".into(),
            criteria: vec!["range is 0 through 100".into()],
        })
        .unwrap();
    let mut sha = base.clone();
    let mut attempts = 0;
    let conditions = [Condition::default()];
    let mut done = false;
    for _ in 0..20 {
        let plan = db
            .plan_goal(
                &g,
                Context {
                    candidate: &sha,
                    environment: "fixture",
                    verifier_version: "limits-v1",
                    now_ms: 0,
                    conditions: &conditions,
                },
            )
            .unwrap();
        match plan.next {
            Some(Step::Verify { attempt, .. }) => {
                assert_eq!(attempt.is_some(), attempts > 0);
                let check = verify(&main, &sha, &artifacts);
                g = db
                    .record_goal_check(&g.id, g.version, g.revision, check)
                    .unwrap();
            }
            Some(Step::OpenRepair { .. }) => {
                db.advance_repair(
                    &g,
                    0,
                    0,
                    Event::Start {
                        budget: Some(budget),
                    },
                )
                .unwrap();
            }
            Some(Step::Patch { seq, .. }) => {
                attempts += 1;
                assert!(attempts <= budget);
                let max = if fix && attempts == 2 {
                    100
                } else {
                    90 + attempts
                };
                fs::write(
                    worker.join("limits.json"),
                    json!({"min":0,"max":max}).to_string(),
                )
                .unwrap();
                run(&worker, &["add", "limits.json"]);
                commit(&worker, "adjust range");
                sha = run(&worker, &["rev-parse", "HEAD"]);
                db.advance_repair(
                    &g,
                    0,
                    seq,
                    Event::Begin {
                        attempt: format!("repair-{attempts}"),
                        candidate: sha.clone(),
                    },
                )
                .unwrap();
                // Restart between a committed candidate and its independent check.
                drop(db);
                db = open();
                g = db.goal_snapshot(&g.id, None).unwrap();
            }
            Some(Step::Settle { attempt, seq, .. }) => {
                db.advance_repair(&g, 0, seq, Event::Verify { attempt })
                    .unwrap();
            }
            Some(Step::LocalReview) => {
                assert!(fix);
                assert_eq!(attempts, 2);
                assert_eq!(verify(&main, &sha, &artifacts).outcome, Outcome::Passed);
                done = true;
                break;
            }
            None => {
                assert!(!fix);
                assert_eq!(attempts, budget);
                let [(
                    0,
                    Blocker::RepairStopped {
                        ledger,
                        intervention,
                    },
                )] = plan.blocked.as_slice()
                else {
                    panic!("missing stop diagnostics")
                };
                assert_eq!(ledger.terminal(), Some(&Terminal::Exhausted));
                assert_eq!(ledger.history().len(), usize::from(budget));
                assert!(!intervention.is_empty());
                done = true;
                break;
            }
            other => panic!("unexpected step {other:?}"),
        }
    }
    assert!(done);
    assert_eq!(g.checks.len(), usize::from(attempts) + 1);
    assert_eq!(g.checks[0].outcome, Outcome::Failed);
    assert_eq!(g.checks[1].outcome, Outcome::Failed);
    assert_eq!(run(&main, &["rev-parse", "HEAD"]), base);
    assert_eq!(run(&main, &["status", "--porcelain"]), "");
    for check in &g.checks {
        assert!(artifacts.join(&check.digest).is_file());
    }
}

#[test]
fn fresh_goal_restarts_then_reaches_local_review_on_exact_candidate() {
    exercise(3, true);
}

#[test]
fn failed_final_check_stops_repairs_at_two_and_four() {
    exercise(2, false);
    exercise(4, false);
}
