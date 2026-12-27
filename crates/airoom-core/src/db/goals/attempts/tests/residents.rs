use super::*;
use crate::db::goals::{
    reports::{import_report, Expected},
    residents::{
        Binding, BugJob, Change, Completion as Criterion, Design, Editor, Escalation, Handoff,
        Memory, Mission, Role, Verification,
    },
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

fn editor() -> Editor {
    Editor {
        actor: Uuid::new_v4(),
        can_edit: true,
    }
}
fn owner(db: &WorkspaceDb) -> Binding {
    db.bind_resident(
        &editor(),
        Mission {
            role: Role::Engineering,
            handoff: Handoff::Engineering,
            completion: Criterion::IndependentChecks,
            escalation: Escalation::RiskOrBlocked,
        },
        1,
    )
    .unwrap()
}
fn job(b: &Binding) -> BugJob<'static> {
    BugJob {
        owner: b.id,
        binding_version: b.version,
        project: "fixture-project",
        now_ms: 10,
        approved_input: "synthetic fixture",
    }
}

#[tokio::test]
async fn only_one_resident_can_pin_a_disposable_writer() {
    let (dir, db, goal) = fixture();
    let other = reopen(&dir);
    let one = owner(&db);
    let two = owner(&other);
    let local = Local::new(false);
    let policy = policy(1);
    let cancel = CancellationToken::new();
    let first = db
        .dispatch_bug(&goal, job(&one), &policy, &local, &cancel)
        .await
        .unwrap();
    assert_eq!(first.attempt().operation(), Operation::Implement);
    assert!(first.attempt().allowed_tools().is_empty());
    assert!(other
        .dispatch_bug(&goal, job(&two), &policy, &local, &cancel)
        .await
        .is_err());
    assert!(other.start_goal_attempt(&goal, &attempt(&goal, 2)).is_err());
    assert_eq!(local.calls.load(Ordering::SeqCst), 2);
    assert_eq!(db.goal_attempts(&goal.id, 1).unwrap().len(), 1);
    let changed = other
        .edit_resident(
            &editor(),
            one.id,
            one.version,
            Change::Memory(vec![Memory::Design(Design::Compact)]),
            11,
        )
        .unwrap();
    assert_eq!(changed.memory_revision, 2);
    let mut mission = changed.mission;
    mission.handoff = Handoff::None;
    let updated = other
        .edit_resident(
            &editor(),
            one.id,
            changed.version,
            Change::Mission(mission),
            12,
        )
        .unwrap();
    assert_eq!(updated.mission_revision, 2);
    let conn = db.goals_mutex().unwrap();
    let pinned:(i64,i64,i64)=conn.query_row(
        "SELECT binding_version,mission_revision,memory_revision FROM resident_writers WHERE trace=?1",
        [first.attempt().trace_id()],|row|Ok((row.get(0)?,row.get(1)?,row.get(2)?))).unwrap();
    assert_eq!(pinned, (1, 1, 1));
}

#[tokio::test]
async fn disabled_expired_stale_and_wrong_role_never_probe() {
    let (_dir, db, goal) = fixture();
    let one = owner(&db);
    let expired = db
        .edit_resident(&editor(), one.id, 1, Change::Expiry(Some(10)), 2)
        .unwrap();
    let disabled = db
        .edit_resident(&editor(), one.id, 2, Change::Enabled(false), 3)
        .unwrap();
    let local = Local::new(false);
    let policy = policy(1);
    let cancel = CancellationToken::new();
    for binding in [&one, &disabled] {
        assert!(db
            .dispatch_bug(&goal, job(binding), &policy, &local, &cancel)
            .await
            .is_err());
    }
    let active = db
        .edit_resident(
            &editor(),
            one.id,
            disabled.version,
            Change::Enabled(true),
            4,
        )
        .unwrap();
    assert_eq!(expired.expires_ms, active.expires_ms);
    assert!(db
        .dispatch_bug(&goal, job(&active), &policy, &local, &cancel)
        .await
        .is_err());
    let triage = db
        .bind_resident(
            &editor(),
            Mission {
                role: Role::Triage,
                handoff: Handoff::Engineering,
                completion: Criterion::RankedFeedback,
                escalation: Escalation::Blocked,
            },
            2,
        )
        .unwrap();
    assert!(db
        .dispatch_bug(&goal, job(&triage), &policy, &local, &cancel)
        .await
        .is_err());
    let mut wrong = job(&owner(&db));
    wrong.project = "other-project";
    assert!(db
        .dispatch_bug(&goal, wrong, &policy, &local, &cancel)
        .await
        .is_err());
    assert_eq!(local.calls.load(Ordering::SeqCst), 0);
    assert!(db.goal_attempts(&goal.id, 1).unwrap().is_empty());
}

#[tokio::test]
async fn completion_requires_a_fresh_matching_independent_artifact() {
    let (dir, db, goal) = fixture();
    let checkout = dir.path().join("independent");
    let (baseline, candidate) = crate::db::goals::worktrees::tests::init(&checkout);
    let mut spec = goal.spec.clone();
    spec.baseline_commit = baseline;
    spec.allowed_scope = vec!["a.txt".into()];
    let goal = db.create_goal(spec).unwrap();
    let bytes = serde_json::to_vec(&serde_json::json!({
        "schema_version":1,"criterion":0,"candidate_sha":candidate,
        "environment":"fixture","verifier_version":"v1","executed":1,"passed":1,"failed":0
    }))
    .unwrap();
    let digest = format!("{:x}", Sha256::digest(&bytes));
    let artifact = format!("artifact://sha256/{digest}");
    let pin = Expected {
        criterion: 0,
        candidate_sha: &candidate,
        environment: "fixture",
        verifier_version: "v1",
        digest: &digest,
        artifact_ref: &artifact,
    };
    let passed = import_report(&pin, &bytes).unwrap();
    let goal = db
        .record_goal_check(&goal.id, goal.version, 1, passed.clone())
        .unwrap();
    let receipt = db
        .dispatch_bug(
            &goal,
            job(&owner(&db)),
            &policy(1),
            &Local::new(false),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let trace = receipt.attempt().trace_id();
    drop(db);
    let db = reopen(&dir);
    let mut checks = [Verification {
        pin,
        artifact: &bytes,
    }];
    assert!(db
        .review_resident_bug(&goal, trace, &checkout, &checks)
        .is_err());
    assert_eq!(
        db.pin_resident_candidate(&goal, trace, &checkout).unwrap(),
        candidate
    );
    assert!(db.pin_resident_candidate(&goal, trace, &checkout).is_err());
    assert!(db
        .review_resident_bug(&goal, trace, &checkout, &checks)
        .is_err());
    let fresh = db
        .record_goal_check(&goal.id, goal.version, 1, passed)
        .unwrap();
    assert!(db
        .review_resident_bug(&fresh, trace, &checkout, &[])
        .is_err());
    assert!(db
        .review_resident_bug(&fresh, "wrong-trace", &checkout, &checks)
        .is_err());
    assert!(db
        .review_resident_bug(&goal, trace, &checkout, &checks)
        .is_err());
    db.review_resident_bug(&fresh, trace, &checkout, &checks)
        .unwrap();
    std::fs::write(checkout.join("a.txt"), "unreviewed").unwrap();
    assert!(db
        .review_resident_bug(&fresh, trace, &checkout, &checks)
        .is_err());
    std::fs::write(checkout.join("a.txt"), "two").unwrap();
    checks[0].artifact = b"worker says success";
    assert!(db
        .review_resident_bug(&fresh, trace, &checkout, &checks)
        .is_err());
    checks[0].artifact = &bytes;
    crate::db::goals::worktrees::tests::advance_candidate(&checkout);
    assert!(db
        .review_resident_bug(&fresh, trace, &checkout, &checks)
        .is_err());
}

#[tokio::test]
async fn pending_nonresident_writer_prevents_a_resident_claim() {
    let (_dir, db, goal) = fixture();
    db.start_goal_attempt(&goal, &attempt(&goal, 1)).unwrap();
    let local = Local::new(false);
    assert!(db
        .dispatch_bug(
            &goal,
            job(&owner(&db)),
            &policy(1),
            &local,
            &CancellationToken::new()
        )
        .await
        .is_err());
    assert_eq!(local.calls.load(Ordering::SeqCst), 0);
    assert_eq!(db.goal_attempts(&goal.id, 1).unwrap().len(), 1);
}
