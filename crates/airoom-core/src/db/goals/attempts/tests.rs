use super::*;
use crate::execution::{self, Observation, Policy, Probe, Reply, Routes, TextTransport};
use crate::models::GlobalConfig;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio_util::sync::CancellationToken;

fn reopen(dir: &tempfile::TempDir) -> WorkspaceDb {
    WorkspaceDb::open(
        &dir.path().join("goal.db"),
        &GlobalConfig::default().agent_templates,
        4,
        "en",
    )
    .unwrap()
}

fn fixture() -> (tempfile::TempDir, WorkspaceDb, GoalSnapshot) {
    let dir = tempfile::tempdir().unwrap();
    let db = reopen(&dir);
    let goal = db
        .create_goal(crate::db::goals::GoalSpec {
            title: "attempt fixture".into(),
            baseline_commit: "a".repeat(40),
            allowed_scope: vec!["src".into()],
            delivery_boundary: "local".into(),
            criteria: vec!["unit check".into()],
        })
        .unwrap();
    (dir, db, goal)
}

fn policy(version: u64) -> Policy {
    let route = |model: &str| Route {
        provider: "fixture".into(),
        model: model.into(),
        profile: "team".into(),
    };
    Policy::new(
        "fixture-project".into(),
        version,
        Routes {
            plan: route("planner"),
            architecture: route("architect"),
            implement: route(&format!("worker-{version}")),
            critique: route("critique"),
            review: route("review"),
        },
    )
    .unwrap()
}

fn attempt(goal: &GoalSnapshot, version: u64) -> Attempt {
    policy(version)
        .pin_goal(
            goal,
            "fixture-project",
            Operation::Implement,
            Operation::Implement,
        )
        .unwrap()
}

#[test]
fn duplicate_start_is_denied_and_pending_survives_reopen() {
    let (dir, db, goal) = fixture();
    let a = attempt(&goal, goal.version as u64);
    db.start_goal_attempt(&goal, &a).unwrap();

    let duplicate = db.start_goal_attempt(&goal, &a);
    assert!(matches!(duplicate, Err(AiRoomError::InvalidInput(_))));

    drop(db);
    let reopened = reopen(&dir);
    let got = reopened.goal_attempts(&goal.id, goal.revision).unwrap();
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].pin, Pin::from(&a));
    assert!(got[0].completion.is_none());
    assert!(reopened.goal_snapshot(&goal.id, None).unwrap() == goal);
}

#[test]
fn old_snapshot_cannot_start_after_revision() {
    let (_dir, db, goal) = fixture();
    let mut spec = goal.spec.clone();
    spec.title = "revised".into();

    let revised = db.revise_goal(&goal.id, goal.version, spec).unwrap();
    assert!(revised != goal);

    let old = attempt(&goal, goal.version as u64);
    assert!(db.start_goal_attempt(&goal, &old).is_err());
}

#[test]
fn new_policy_version_appends_trace_and_preserves_older_pin() {
    let (_dir, db, goal) = fixture();
    let first = attempt(&goal, goal.version as u64);
    db.start_goal_attempt(&goal, &first).unwrap();

    let second = attempt(&goal, 2);
    db.start_goal_attempt(&goal, &second).unwrap();
    let got = db.goal_attempts(&goal.id, goal.revision).unwrap();
    assert_eq!(got.len(), 2);
    assert_eq!(got[0].pin, Pin::from(&first));
    assert_eq!(got[1].pin, Pin::from(&second));
}

struct Local {
    calls: AtomicUsize,
    switched: bool,
}
impl Local {
    fn new(switched: bool) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            switched,
        }
    }
}
fn identity(route: &Route) -> Observation {
    Observation {
        route: Some(route.clone()),
        mcp: false,
        simulated: false,
        tools: vec![],
    }
}

#[async_trait::async_trait]
impl TextTransport for Local {
    async fn probe(
        &self,
        p: Probe<'_>,
        _: &CancellationToken,
    ) -> std::result::Result<Observation, Failure> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(identity(p.route))
    }
    async fn generate(
        &self,
        a: &Attempt,
        _: &str,
        _: &CancellationToken,
    ) -> std::result::Result<Reply, Failure> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let mut r = a.requested().clone();
        if self.switched {
            r.profile = "untrusted-profile-identifier".into();
        }
        Ok(Reply {
            observed: identity(&r),
            text: "never-store-answer".into(),
            usage: TokenUsage {
                total_tokens: 45,
                ..Default::default()
            },
        })
    }
}

#[tokio::test]
async fn completed_history_is_redacted_and_write_once_after_reopen() {
    let (dir, db, goal) = fixture();
    for version in 1..=2 {
        let receipt = execution::run_recorded(
            &db,
            &goal,
            &Local::new(version == 1),
            attempt(&goal, version),
            "never-store-input",
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(db.finish_goal_attempt(&receipt).is_err());
    }
    drop(db);
    let db = reopen(&dir);
    let records = db.goal_attempts(&goal.id, goal.revision).unwrap();
    assert_eq!(records.len(), 2);
    let first = records[0].completion.as_ref().unwrap();
    assert_eq!(first.failure, Some(Failure::RouteMismatch));
    assert_eq!(first.probed, Observed::Matched);
    assert_eq!(
        first.observed,
        Observed::Different {
            provider: false,
            model: false,
            profile: true
        }
    );
    assert_eq!(first.usage.as_ref().unwrap().total_tokens, 45);
    assert_eq!(records[1].completion.as_ref().unwrap().failure, None);
    assert_eq!(
        records[1].completion.as_ref().unwrap().observed,
        Observed::Matched
    );
    assert!(records.iter().all(|r| r.completed_ms.is_some()));
    let raw: String = db
        .goals_mutex()
        .unwrap()
        .query_row(
            "SELECT group_concat(pin_json || completion_json) FROM goal_attempts",
            [],
            |row| row.get(0),
        )
        .unwrap();
    for forbidden in [
        "never-store-input",
        "never-store-answer",
        "untrusted-profile-identifier",
    ] {
        assert!(!raw.contains(forbidden));
    }
    assert_eq!(db.goal_snapshot(&goal.id, None).unwrap(), goal);
}

#[tokio::test]
async fn stale_start_blocks_probe_and_late_completion_stays_on_original_revision() {
    let (_dir, db, goal) = fixture();
    let pending = attempt(&goal, 1);
    let owner = db.start_goal_attempt(&goal, &pending).unwrap();
    let mut spec = goal.spec.clone();
    spec.criteria.push("another check".into());
    let next = db.revise_goal(&goal.id, goal.version, spec).unwrap();
    let local = Local::new(false);
    let cancel = CancellationToken::new();
    assert!(
        execution::run_recorded(&db, &goal, &local, attempt(&goal, 2), "input", &cancel)
            .await
            .is_err()
    );
    assert_eq!(local.calls.load(Ordering::SeqCst), 0);
    let late = execution::run_started(&owner, &local, pending, "input", &cancel).await;
    assert!(!db.finish_goal_attempt(&late).unwrap());
    assert!(db
        .goal_attempts(&next.id, next.revision)
        .unwrap()
        .is_empty());
    assert!(db.goal_attempts(&goal.id, goal.revision).unwrap()[0]
        .completion
        .is_some());
    assert_eq!(db.goal_snapshot(&next.id, None).unwrap(), next);
}

#[tokio::test]
async fn cancellation_is_recorded_without_any_observed_identity() {
    let (_dir, db, goal) = fixture();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let local = Local::new(false);
    let receipt =
        execution::run_recorded(&db, &goal, &local, attempt(&goal, 1), "untouched", &cancel)
            .await
            .unwrap();
    assert_eq!(receipt.text(), Err(Failure::Cancelled));
    let rows = db.goal_attempts(&goal.id, goal.revision).unwrap();
    let entry = rows[0].completion.as_ref().unwrap();
    assert_eq!(entry.probes, 0);
    assert_eq!(entry.observed, Observed::Unknown);
    assert_eq!(entry.failure, Some(Failure::Cancelled));
    assert_eq!(local.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn receipt_matches_structured_pin_after_json_reformat() {
    let (_dir, db, goal) = fixture();
    let a = attempt(&goal, 1);
    let owner = db.start_goal_attempt(&goal, &a).unwrap();
    let pretty = serde_json::to_string_pretty(&Pin::from(&a)).unwrap();
    db.goals_mutex()
        .unwrap()
        .execute(
            "UPDATE goal_attempts SET pin_json=?1 WHERE trace=?2",
            params![pretty, a.trace_id()],
        )
        .unwrap();
    let receipt = execution::run_started(
        &owner,
        &Local::new(false),
        a,
        "approved",
        &CancellationToken::new(),
    )
    .await;
    assert!(db.finish_goal_attempt(&receipt).unwrap());
}

#[test]
fn earlier_assignment_cannot_be_rebound_to_new_revision() {
    let (_dir, db, goal) = fixture();
    let a = attempt(&goal, 1);
    let mut spec = goal.spec.clone();
    spec.title = "changed".into();
    let revised = db.revise_goal(&goal.id, goal.version, spec).unwrap();
    assert!(db.start_goal_attempt(&revised, &a).is_err());
}

mod residents;

mod recovery;

mod checkpoints;
