use super::*;
use crate::db::goals::{
    reports::{import_report, Expected},
    residents::{
        Binding, BugJob, Change, Completion as Criterion, Design, Editor, Escalation, Handoff,
        Memory, Mission, Role, Verification,
    },
    supervision::{Control, Decision, Limits, Stage},
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

fn accept(db: &WorkspaceDb, trace: &str) {
    let d = db.resident_dispatch(trace).unwrap().unwrap();
    db.confirm_owner_delivery(trace, d.owner).unwrap();
    db.decide_worker_output(trace, d.owner, Decision::Accepted)
        .unwrap();
}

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
    assert!(db.pin_resident_candidate(&goal, trace, &checkout).is_err());
    accept(&db, trace);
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

use crate::db::goals::{
    leases,
    plan::{Condition, Context},
    repair_store::Event,
    residents::RepairRequest,
    worktrees::provider::{GitProvider, WorkspaceProvider},
};

#[tokio::test]
async fn repair_handoff_is_scoped_to_the_live_writer_and_awaits_a_fresh_check() {
    repair_cycle(Stop::Never).await;
}

#[tokio::test]
async fn crash_after_rename_recovers_proof_without_overwriting_later_edits() {
    repair_cycle(Stop::AfterRename).await;
}

#[tokio::test]
async fn dropping_unpolled_worker_keeps_claim_and_never_synthesizes_ack() {
    repair_cycle(Stop::BeforeAck).await;
}

enum Stop {
    Never,
    BeforeAck,
    AfterRename,
}

async fn repair_cycle(stop: Stop) {
    let interrupt = matches!(stop, Stop::AfterRename);
    use crate::db::goals::recovery::{Claim, Kind as OperationKind, Recovery};
    let (dir, db, goal) = fixture();
    let checkout = dir.path().join("repair-independent");
    let (baseline, initial) = crate::db::goals::worktrees::tests::init(&checkout);
    let mut spec = goal.spec.clone();
    spec.baseline_commit = baseline;
    spec.allowed_scope = vec!["a.txt".into()];
    let goal = db.create_goal(spec).unwrap();
    let live = owner(&db);
    let wrong = owner(&db);
    let local = Local::new(false);
    let policy = policy(1);
    let cancel = CancellationToken::new();
    let first = db
        .dispatch_bug(&goal, job(&live), &policy, &local, &cancel)
        .await
        .unwrap();
    let previous = first.attempt().trace_id().to_owned();
    accept(&db, &previous);
    assert_eq!(
        db.pin_resident_candidate(&goal, &previous, &checkout)
            .unwrap(),
        initial
    );
    let pool = dir.path().join("worker-pool");
    std::fs::create_dir(&pool).unwrap();
    let lease_db = rusqlite::Connection::open_in_memory().unwrap();
    leases::migrate(&lease_db).unwrap();
    let git = GitProvider::new(&lease_db, &checkout, &pool);
    let lease = git.acquire(&initial, "repair-output", "writer").unwrap();
    let file = git.validate(&lease).unwrap().join("a.txt");
    use crate::db::goals::decisions::{Answer, DecisionKey, Kind};
    let key = DecisionKey {
        criterion: 0,
        question: "Which format?".into(),
        scope: "a.txt".into(),
        risk: "local".into(),
        authority: "editor".into(),
        constraints: "fixture".into(),
        kind: Kind::Business,
    };
    let conditions = [Condition {
        decision: Some(key.clone()),
        ..Default::default()
    }];
    let failed_bytes = serde_json::to_vec(&serde_json::json!({
        "schema_version": 1,
        "criterion": 0,
        "candidate_sha": initial,
        "environment": "fixture",
        "verifier_version": "v1",
        "executed": 1,
        "passed": 0,
        "failed": 1
    }))
    .unwrap();
    let failed_digest = format!("{:x}", Sha256::digest(&failed_bytes));
    let failed_artifact = format!("artifact://sha256/{failed_digest}");
    let failed_pin = Expected {
        criterion: 0,
        candidate_sha: &initial,
        environment: "fixture",
        verifier_version: "v1",
        digest: &failed_digest,
        artifact_ref: &failed_artifact,
    };
    let failed = import_report(&failed_pin, &failed_bytes).unwrap();
    let goal = db
        .record_goal_check(&goal.id, goal.version, 1, failed.clone())
        .unwrap();
    let stale_checks = [Verification {
        pin: failed_pin,
        artifact: &failed_bytes,
    }];
    assert!(db
        .review_resident_bug(&goal, &previous, &checkout, &stale_checks)
        .is_err());
    let (seq, _) = db
        .advance_repair(&goal, 0, 0, Event::Start { budget: Some(2) })
        .unwrap();
    let unanswered = db.request_decision(&goal, key.clone()).unwrap();
    let choice = db
        .answer_decision(&goal, &key, &unanswered, Answer::Choice("approved".into()))
        .unwrap();
    let request = |seq: i64| RepairRequest {
        checkout: &checkout,
        provider: &git,
        lease: &lease,
        path: "a.txt",
        previous: &previous,
        criterion: 0,
        seq,
        context: Context {
            candidate: &initial,
            environment: "fixture",
            verifier_version: "v1",
            now_ms: 10,
            conditions: &conditions,
        },
        decision: Some(&choice),
        failure: Verification {
            pin: Expected {
                criterion: 0,
                candidate_sha: &initial,
                environment: "fixture",
                verifier_version: "v1",
                digest: &failed_digest,
                artifact_ref: &failed_artifact,
            },
            artifact: &failed_bytes,
        },
    };
    assert!(db
        .dispatch_repair(
            &goal,
            job(&live),
            request(seq - 1),
            &policy,
            &local,
            &cancel
        )
        .await
        .is_err());
    assert!(db
        .dispatch_repair(&goal, job(&wrong), request(seq), &policy, &local, &cancel)
        .await
        .is_err());
    let mut outdated = request(seq);
    outdated.decision = Some(&unanswered);
    assert!(db
        .dispatch_repair(&goal, job(&live), outdated, &policy, &local, &cancel)
        .await
        .is_err());
    let mut changed = request(seq);
    changed.path = "other.txt";
    assert!(db
        .dispatch_repair(&goal, job(&live), changed, &policy, &local, &cancel)
        .await
        .is_err());
    let mut invalid = request(seq);
    invalid.failure.artifact = b"transport success";
    assert!(db
        .dispatch_repair(&goal, job(&live), invalid, &policy, &local, &cancel)
        .await
        .is_err());
    assert_eq!(local.calls.load(Ordering::SeqCst), 2);
    let worker = PatchWriter(initial.clone());
    let in_flight = db.dispatch_repair(&goal, job(&live), request(seq), &policy, &worker, &cancel);
    // The claim is durable before the provider runs. A competing host
    // opening the DB must observe it and cannot launch a second writer.
    let other = reopen(&dir);
    assert!(matches!(
        other.goal_recovery_queue().unwrap().as_slice(),
        [Recovery::InspectProcess { .. }]
    ));
    let queued = other.pending_dispatches().unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].generation, Some(lease.generation));
    assert_eq!(queued[0].owner, live.id);
    assert_eq!(queued[0].inspect(i64::MAX).stage, Stage::Acknowledge);
    assert!(queued[0].inspect(i64::MAX).overdue);
    let waiting = other.plan_goal(&goal, request(seq).context).unwrap();
    assert!(waiting.next.is_none());
    assert!(matches!(
        waiting.blocked.as_slice(),
        [(0, crate::db::goals::plan::Blocker::Active(_))]
    ));
    assert!(other
        .dispatch_repair(&goal, job(&live), request(seq), &policy, &local, &cancel)
        .await
        .is_err());
    assert_eq!(local.calls.load(Ordering::SeqCst), 2);
    if matches!(stop, Stop::BeforeAck) {
        drop(in_flight);
        let restarted = reopen(&dir);
        assert_eq!(restarted.pending_dispatches().unwrap(), queued);
        assert!(restarted
            .record_worker_evidence(&queued[0].trace, &"a".repeat(64))
            .is_err());
        assert!(restarted
            .dispatch_repair(&goal, job(&live), request(seq), &policy, &local, &cancel)
            .await
            .is_err());
        assert_eq!(restarted.goal_attempts(&goal.id, 1).unwrap().len(), 2);
        assert_eq!(local.calls.load(Ordering::SeqCst), 2);
        return;
    }
    let receipt = in_flight.await.unwrap();
    let repaired = receipt.receipt().attempt().trace_id().to_owned();
    assert_ne!(repaired, previous);
    assert!(matches!(
        other.goal_recovery_queue().unwrap().as_slice(),
        [Recovery::InspectProposal { .. }]
    ));
    let review = other.plan_goal(&goal, request(seq).context).unwrap();
    assert_eq!(
        review.next,
        Some(crate::db::goals::plan::Step::ReviewProposal {
            trace: repaired.clone(),
            criterion: Some(0)
        })
    );
    assert!(db
        .dispatch_repair(&goal, job(&live), request(seq), &policy, &local, &cancel)
        .await
        .is_err());
    assert_eq!(db.goal_attempts(&goal.id, 1).unwrap().len(), 2);
    assert!(db
        .advance_repair(
            &goal,
            0,
            seq,
            Event::Begin {
                attempt: repaired.clone(),
                candidate: initial.clone()
            }
        )
        .is_err());
    assert!(db
        .pin_resident_candidate(&goal, &repaired, &checkout)
        .is_err());
    assert_eq!(
        other.resident_dispatch(&repaired).unwrap().unwrap().id,
        queued[0].id
    );
    accept(&other, &repaired);
    let preview = receipt.preview().unwrap();
    assert_eq!(preview.proposal().before(), "two");
    assert_eq!(preview.proposal().after(), "later");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "two");
    let reviewed = preview.proposal().digest().to_string();
    if interrupt {
        db.goals_mutex()
            .unwrap()
            .execute_batch(
                "CREATE TEMP TRIGGER simulate_crash BEFORE UPDATE OF receipt ON goal_operations
             BEGIN SELECT RAISE(ABORT,'simulate lost receipt'); END;",
            )
            .unwrap();
    }
    let result = preview.apply(&git, &reviewed, &cancel);
    drop(other);
    drop(db);
    let db = reopen(&dir);
    let applied = if interrupt {
        use crate::db::goals::worktrees::provider::text_patch::PatchError;
        assert!(matches!(result, Err(PatchError::DurabilityUnknown)));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "later");
        let pending = db.unfinished_goal_operations().unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].intent.trace, repaired);
        let notice = db.pending_goal_notices(0).unwrap();
        assert_eq!(notice.len(), 1);
        assert_eq!(db.goal_operation(&notice[0].id).unwrap(), pending[0]);
        assert_eq!(
            db.plan_goal(&goal, request(seq).context).unwrap().next,
            Some(crate::db::goals::plan::Step::ReconcileOperation {
                id: pending[0].id.clone()
            })
        );
        assert!(db
            .finish_goal_operation(&notice[0].id, &"a".repeat(64))
            .is_err());
        let mut stale = lease.clone();
        stale.generation += 1;
        assert!(db.recover_resident_repair(&repaired, &git, &stale).is_err());
        let unrelated = file.with_file_name("draft.txt");
        std::fs::write(&unrelated, "preserve").unwrap();
        assert!(db.recover_resident_repair(&repaired, &git, &lease).is_err());
        assert_eq!(std::fs::read_to_string(&unrelated).unwrap(), "preserve");
        std::fs::remove_file(unrelated).unwrap();
        std::fs::write(&file, "newer edit").unwrap();
        assert!(db.recover_resident_repair(&repaired, &git, &lease).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "newer edit");
        assert_eq!(db.unfinished_goal_operations().unwrap(), pending);
        // Only the fixture restores the reviewed bytes. Recovery is read-only.
        std::fs::write(&file, "later").unwrap();
        db.recover_resident_repair(&repaired, &git, &lease).unwrap()
    } else {
        result.unwrap()
    };
    assert!(db.unfinished_goal_operations().unwrap().is_empty());
    assert!(
        matches!(db.goal_recovery_queue().unwrap().as_slice(),[Recovery::Reconcile(op)] if op.receipt.is_some())
    );
    db.recover_resident_repair(&repaired, &git, &lease).unwrap();
    assert_eq!(db.pending_goal_notices(0).unwrap().len(), 2);
    assert_eq!(db.goal_attempts(&goal.id, 1).unwrap().len(), 2);
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "later");
    assert_eq!(
        std::fs::read_to_string(checkout.join("a.txt")).unwrap(),
        "two"
    );
    // The host integrates the checked bytes into a separate verification tree.
    crate::db::goals::worktrees::tests::advance_candidate(&checkout);
    assert!(db
        .pin_resident_candidate(&goal, &repaired, &checkout)
        .is_err());
    let second = db.pin_reviewed_repair(&goal, &applied, &checkout).unwrap();
    assert!(db.pin_reviewed_repair(&goal, &applied, &checkout).is_err());
    assert_ne!(second, initial);
    assert!(matches!(db.goal_recovery_queue().unwrap().as_slice(),
        [Recovery::InspectCandidate{candidate,..}] if candidate==&second));
    assert!(db.recover_resident_repair(&repaired, &git, &lease).is_err());
    assert!(db
        .pin_resident_candidate(&goal, &repaired, &checkout)
        .is_err());
    assert!(db
        .review_resident_bug(&goal, &repaired, &checkout, &[])
        .is_err());
    let db = reopen(&dir);
    let (pending_seq, pending) = db.repair_state(&goal.id, 1, 0).unwrap().unwrap();
    assert_eq!(pending.active(), Some((repaired.as_str(), second.as_str())));
    assert_eq!(pending.rounds_used(), 0);
    let passed_bytes = serde_json::to_vec(&serde_json::json!({
        "schema_version": 1,
        "criterion": 0,
        "candidate_sha": second,
        "environment": "fixture",
        "verifier_version": "v1",
        "executed": 1,
        "passed": 1,
        "failed": 0
    }))
    .unwrap();
    let passed_digest = format!("{:x}", Sha256::digest(&passed_bytes));
    let passed_artifact = format!("artifact://sha256/{passed_digest}");
    let passed_pin = Expected {
        criterion: 0,
        candidate_sha: &second,
        environment: "fixture",
        verifier_version: "v1",
        digest: &passed_digest,
        artifact_ref: &passed_artifact,
    };
    let passed = import_report(&passed_pin, &passed_bytes).unwrap();
    let goal = db
        .record_goal_check(&goal.id, goal.version, 1, passed)
        .unwrap();
    let checks = [Verification {
        pin: passed_pin,
        artifact: &passed_bytes,
    }];
    assert!(db
        .review_resident_bug(&goal, &repaired, &checkout, &checks)
        .is_err());
    let (_, done) = db
        .advance_repair(
            &goal,
            0,
            pending_seq,
            Event::Verify {
                attempt: repaired.clone(),
            },
        )
        .unwrap();
    assert_eq!(done.rounds_used(), 1);
    db.review_resident_bug(&goal, &repaired, &checkout, &checks)
        .unwrap();
    let Claim::Execute(operation) = db
        .claim_goal_operation(
            &repaired,
            OperationKind::Checkpoint,
            &lease,
            &"c".repeat(64),
        )
        .unwrap()
    else {
        panic!("expected first checkpoint claim");
    };
    assert!(db
        .review_resident_bug(&goal, &repaired, &checkout, &checks)
        .is_err());
    db.finish_goal_operation(&operation.id, &"d".repeat(64))
        .unwrap();
    db.review_resident_bug(&goal, &repaired, &checkout, &checks)
        .unwrap();
}
struct PatchWriter(String);
#[async_trait::async_trait]
impl TextTransport for PatchWriter {
    async fn probe(
        &self,
        p: Probe<'_>,
        _: &CancellationToken,
    ) -> std::result::Result<Observation, Failure> {
        Ok(identity(p.route))
    }
    async fn generate(
        &self,
        a: &Attempt,
        _: &str,
        _: &CancellationToken,
    ) -> std::result::Result<Reply, Failure> {
        Ok(Reply{observed:identity(a.requested()),usage:Default::default(),
            text:serde_json::json!({"version":1,"baseline":self.0,"path":"a.txt","find":"two","replace":"later"}).to_string()})
    }
}

#[tokio::test]
async fn lost_delivery_is_not_worker_failure_or_permission_to_retry() {
    let (dir, db, goal) = fixture();
    let one = owner(&db);
    let local = Local::new(false);
    let policy = policy(1);
    let cancel = CancellationToken::new();
    db.dispatch_bug(&goal, job(&one), &policy, &local, &cancel)
        .await
        .unwrap();
    drop(db);
    let db = reopen(&dir);
    let queue = db.pending_dispatches().unwrap();
    assert_eq!(queue.len(), 1);
    let d = &queue[0];
    assert_eq!(d.inspect(i64::MAX).stage, Stage::Deliver);
    assert_eq!(d.success, Some(true));
    assert!(db
        .decide_worker_output(&d.trace, one.id, Decision::Accepted)
        .is_err());
    assert!(db.confirm_owner_delivery(&d.trace, Uuid::new_v4()).is_err());
    assert!(db
        .dispatch_bug(&goal, job(&one), &policy, &local, &cancel)
        .await
        .is_err());
    assert_eq!(local.calls.load(Ordering::SeqCst), 2);
    assert_eq!(db.pending_dispatches().unwrap(), queue);
}

#[tokio::test]
async fn delivery_survives_lost_decision_and_replays_are_idempotent() {
    let (dir, db, goal) = fixture();
    let one = owner(&db);
    let receipt = db
        .dispatch_bug(
            &goal,
            job(&one),
            &policy(1),
            &Local::new(false),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let trace = receipt.attempt().trace_id();
    let before_delivery = db.goal_frame(None).unwrap().cursor;
    db.confirm_owner_delivery(trace, one.id).unwrap();
    let delivered = db.goal_frame(None).unwrap().cursor;
    assert_eq!(delivered.seq, before_delivery.seq + 1);
    drop(db);
    let db = reopen(&dir);
    let waiting = db.resident_dispatch(trace).unwrap().unwrap();
    assert_eq!(waiting.inspect(i64::MAX).stage, Stage::Verify);
    assert_eq!(waiting.decision, None);
    assert_eq!(db.goal_frame(None).unwrap().cursor, delivered);
    assert!(db.confirm_owner_delivery(trace, Uuid::new_v4()).is_err());
    db.confirm_owner_delivery(trace, one.id).unwrap();
    let replay = db.goal_frame(Some(&delivered)).unwrap();
    assert_eq!(
        replay.cursor, delivered,
        "a duplicate delivery woke clients"
    );
    assert!(replay.events.is_empty() && replay.goals.is_empty());
    assert_eq!(db.pending_dispatches().unwrap(), vec![waiting]);
    assert!(db
        .decide_worker_output(trace, Uuid::new_v4(), Decision::Accepted)
        .is_err());
    db.decide_worker_output(trace, one.id, Decision::Accepted)
        .unwrap();
    let decided = db.goal_frame(None).unwrap().cursor;
    assert_eq!(decided.seq, delivered.seq + 1);
    let other = reopen(&dir);
    let settled = other.resident_dispatch(trace).unwrap().unwrap();
    assert!(other.pending_dispatches().unwrap().is_empty());
    other
        .decide_worker_output(trace, one.id, Decision::Accepted)
        .unwrap();
    assert!(other
        .decide_worker_output(trace, one.id, Decision::Rejected)
        .is_err());
    assert!(other.confirm_owner_delivery(trace, Uuid::new_v4()).is_err());
    assert!(other
        .decide_worker_output(trace, Uuid::new_v4(), Decision::Accepted)
        .is_err());
    assert!(other.pending_dispatches().unwrap().is_empty());
    other.confirm_owner_delivery(trace, one.id).unwrap();
    assert_eq!(db.resident_dispatch(trace).unwrap(), Some(settled));
    let replay = other.goal_frame(Some(&decided)).unwrap();
    assert_eq!(
        replay.cursor, decided,
        "a duplicate owner decision woke clients"
    );
    assert!(replay.events.is_empty() && replay.goals.is_empty());
    assert!(db.goal_snapshot(&goal.id, None).unwrap().checks.is_empty());
}

#[tokio::test]
async fn pause_and_cancellation_survive_restart_and_block_new_work() {
    let (dir, db, goal) = fixture();
    let one = owner(&db);
    let local = Local::new(false);
    let limits = Limits {
        ack_ms: 5,
        ..Limits::default()
    };
    assert!(db
        .configure_supervision(
            &goal,
            0,
            Control::Running,
            Limits {
                delivery_ms: 0,
                ..limits
            }
        )
        .is_err());
    let paused = db
        .configure_supervision(&goal, 0, Control::Paused, limits)
        .unwrap();
    drop(db);
    let db = reopen(&dir);
    assert_eq!(db.supervision_settings(&goal.id, 1).unwrap(), paused);
    assert!(db
        .configure_supervision(&goal, 0, Control::Running, limits)
        .is_err());
    assert!(db
        .dispatch_bug(
            &goal,
            job(&one),
            &policy(1),
            &local,
            &CancellationToken::new()
        )
        .await
        .is_err());
    assert_eq!(local.calls.load(Ordering::SeqCst), 0);
    let resumed = db
        .configure_supervision(&goal, paused.version, Control::Running, limits)
        .unwrap();
    let receipt = db
        .dispatch_bug(
            &goal,
            job(&one),
            &policy(1),
            &local,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let trace = receipt.attempt().trace_id();
    assert_eq!(db.resident_dispatch(trace).unwrap().unwrap().limits, limits);
    let cancelled = db
        .configure_supervision(&goal, resumed.version, Control::Cancelled, limits)
        .unwrap();
    let other = reopen(&dir);
    assert_eq!(other.supervision_settings(&goal.id, 1).unwrap(), cancelled);
    assert!(other
        .configure_supervision(&goal, cancelled.version, Control::Running, limits)
        .is_err());
    assert!(other.confirm_owner_delivery(trace, one.id).is_err());
    assert!(other.start_goal_attempt(&goal, &attempt(&goal, 2)).is_err());
}

struct SlowWriter(tokio::sync::Notify);

#[async_trait::async_trait]
impl TextTransport for SlowWriter {
    async fn probe(
        &self,
        p: Probe<'_>,
        _: &CancellationToken,
    ) -> std::result::Result<Observation, Failure> {
        Ok(identity(p.route))
    }
    async fn generate(
        &self,
        a: &Attempt,
        _: &str,
        _: &CancellationToken,
    ) -> std::result::Result<Reply, Failure> {
        self.0.notified().await;
        Ok(Reply {
            observed: identity(a.requested()),
            usage: Default::default(),
            text: "fixture".into(),
        })
    }
}

#[tokio::test]
async fn replayed_evidence_cannot_mask_stalls_and_cancelled_output_is_history_only() {
    let (dir, db, goal) = fixture();
    let one = owner(&db);
    let worker = SlowWriter(tokio::sync::Notify::new());
    let cancel = CancellationToken::new();
    let policy = policy(1);
    let mut future = Box::pin(db.dispatch_bug(&goal, job(&one), &policy, &worker, &cancel));
    assert!(futures::poll!(&mut future).is_pending());
    let other = reopen(&dir);
    let active = other.pending_dispatches().unwrap().pop().unwrap();
    assert_eq!(active.inspect(i64::MAX).stage, Stage::Work);
    let trace = &active.trace;
    assert!(other.record_worker_evidence(trace, "heartbeat").is_err());
    let a = "a".repeat(64);
    let b = "b".repeat(64);
    assert!(crate::db::goals::supervision::activate(&other, trace, &cancel).is_err());
    other.record_worker_evidence(trace, &a).unwrap();
    let pause = other
        .configure_supervision(&goal, 0, Control::Paused, Limits::default())
        .unwrap();
    other.record_worker_evidence(trace, &b).unwrap();
    let progressed = db.resident_dispatch(trace).unwrap().unwrap();
    assert_eq!(progressed.evidence, Some(b));
    reopen(&dir).record_worker_evidence(trace, &a).unwrap();
    assert_eq!(db.resident_dispatch(trace).unwrap().unwrap(), progressed);
    other
        .configure_supervision(&goal, pause.version, Control::Cancelled, Limits::default())
        .unwrap();
    worker.0.notify_one();
    assert!(future.await.is_err());
    let history = reopen(&dir);
    let result = history.resident_dispatch(trace).unwrap().unwrap();
    assert_eq!(result.success, Some(true));
    assert!(result.decision.is_none());
    assert!(history.confirm_owner_delivery(trace, one.id).is_err());
    assert!(history.goal_attempts(&goal.id, 1).unwrap()[0]
        .completion
        .is_some());
}

#[tokio::test]
async fn closed_worker_rejects_even_previously_valid_progress() {
    let (dir, db, goal) = fixture();
    let one = owner(&db);
    let worker = SlowWriter(tokio::sync::Notify::new());
    let cancel = CancellationToken::new();
    let policy = policy(1);
    let mut future = Box::pin(db.dispatch_bug(&goal, job(&one), &policy, &worker, &cancel));
    assert!(futures::poll!(&mut future).is_pending());
    let trace = db.pending_dispatches().unwrap().pop().unwrap().trace;
    let digest = "c".repeat(64);
    db.record_worker_evidence(&trace, &digest).unwrap();
    worker.0.notify_one();
    future.await.unwrap();
    let other = reopen(&dir);
    assert!(other.record_worker_evidence(&trace, &digest).is_err());
    accept(&db, &trace);
    assert!(other.record_worker_evidence(&trace, &digest).is_err());
    assert!(other.pending_dispatches().unwrap().is_empty());
}

mod intervention;

#[tokio::test]
async fn host_restart_discovers_unfinished_work_without_a_room_or_provider_call() {
    use crate::config::ConfigStore;
    use crate::db::goals::{
        recovery::{Claim, Kind, Recovery},
        supervision::Observation as WorkerState,
    };
    use crate::runtime::{goal_startup::WorkspaceStartup, AppRuntime};
    let (dir, _fixture, example) = fixture();
    let store = ConfigStore::with_global_dir(dir.path().join("app")).unwrap();
    let project = dir.path().join("workspace");
    std::fs::create_dir(&project).unwrap();
    let ws = store.register_or_open_workspace(&project).unwrap();
    let path = ConfigStore::workspace_db_path(&ws.path);
    let open =
        || WorkspaceDb::open(&path, &GlobalConfig::default().agent_templates, 4, "en").unwrap();
    let db = open();
    let goal = db.create_goal(example.spec).unwrap();
    assert!(goal.rooms.is_empty());
    let binding = owner(&db);
    let worker = SlowWriter(tokio::sync::Notify::new());
    let cancel = CancellationToken::new();
    let route = policy(1);
    let mut work = Box::pin(db.dispatch_bug(&goal, job(&binding), &route, &worker, &cancel));
    assert!(futures::poll!(&mut work).is_pending());
    let pending = db.pending_dispatches().unwrap().pop().unwrap();
    let trace = &pending.trace;
    db.record_worker_evidence(trace, &"3".repeat(64)).unwrap();
    let Claim::Execute(operation) = db
        .claim_goal_operation(
            trace,
            Kind::External,
            &super::recovery::fake_lease(&goal),
            &"a".repeat(64),
        )
        .unwrap()
    else {
        panic!("expected new intent")
    };
    drop(work);
    let expected = db.recovery_inventory().unwrap();
    assert_eq!(expected.watches.len(), 1);
    assert_eq!(expected.notices.len(), 1);
    assert!(expected
        .attempts
        .contains(&Recovery::Reconcile(operation.clone())));
    // First pass with a live WAL connection, second after a full reopen.
    for pass in 0..2 {
        let runtime = AppRuntime::with_config_store(store.clone()).unwrap();
        let WorkspaceStartup::Ready(snapshot) = &runtime.goal_startup().workspaces[&ws.id] else {
            panic!("recovery unavailable")
        };
        assert_eq!(snapshot, &expected);
        assert_eq!(
            snapshot.watches[0].local_observation().unwrap(),
            WorkerState::Unknown
        );
        assert_eq!(snapshot.pending[0].evidence, Some("3".repeat(64)));
        assert!(snapshot.pending[0].terminal_ms.is_none());
        if pass == 0 {
            assert_eq!(db.recovery_inventory().unwrap(), expected);
        }
    }
    drop(db);
    let runtime = AppRuntime::with_config_store(store).unwrap();
    let WorkspaceStartup::Ready(start) = &runtime.goal_startup().workspaces[&ws.id] else {
        panic!()
    };
    assert_eq!(start, &expected);
    let db = open();
    let other = Local::new(false);
    assert!(db
        .dispatch_bug(&goal, job(&binding), &route, &other, &cancel)
        .await
        .is_err());
    assert_eq!(other.calls.load(Ordering::SeqCst), 0);
    assert_eq!(db.goal_attempts(&goal.id, 1).unwrap().len(), 1);
    db.finish_goal_operation(&operation.id, &"b".repeat(64))
        .unwrap();
    assert_eq!(db.recovery_inventory().unwrap().notices.len(), 2);
    assert_eq!(start.notices.len(), 1);
}

#[tokio::test]
async fn reconnect_replays_current_dispatch_without_launching_another_worker() {
    let (dir, db, goal) = fixture();
    let one = owner(&db);
    let worker = SlowWriter(tokio::sync::Notify::new());
    let cancel = CancellationToken::new();
    let route = policy(1);
    let start = db.goal_frame(None).unwrap();
    let mut running = Box::pin(db.dispatch_bug(&goal, job(&one), &route, &worker, &cancel));
    assert!(futures::poll!(&mut running).is_pending());
    let frame = reopen(&dir).goal_frame(Some(&start.cursor)).unwrap();
    assert!(!frame.reset);
    assert_eq!(frame.goals.len(), 1);
    let active = frame.goals[0].dispatch.as_ref().unwrap();
    assert_eq!(active.goal, goal.id);
    assert!(active.terminal_ms.is_none());
    db.record_worker_evidence(&active.trace, &"c".repeat(64))
        .unwrap();
    worker.0.notify_one();
    let receipt = running.await.unwrap();
    assert_eq!(receipt.attempt().trace_id(), active.trace);
    accept(&db, &active.trace);
    let latest = reopen(&dir).goal_frame(Some(&frame.cursor)).unwrap();
    assert!(!latest.reset && !latest.events.is_empty());
    assert_eq!(latest.goals.len(), 1);
    let done = latest.goals[0].dispatch.as_ref().unwrap();
    assert_eq!(done.id, active.id);
    assert_eq!(done.decision, Some(Decision::Accepted));
    assert!(db.pending_dispatches().unwrap().is_empty());
    assert_eq!(latest.goals, db.goal_frame(None).unwrap().goals);
}

#[tokio::test]
async fn headless_host_survives_ui_detach_and_fences_all_launch_paths() {
    use crate::config::ConfigStore;
    use crate::db::goals::authority::{HostKind, Status};
    use crate::runtime::AppRuntime;
    let dir = tempfile::tempdir().unwrap();
    let store = ConfigStore::with_global_dir(dir.path().join("global")).unwrap();
    let path = dir.path().join("workspace");
    std::fs::create_dir_all(&path).unwrap();
    let info = store.register_or_open_workspace(&path).unwrap();
    let db = WorkspaceDb::open(
        &ConfigStore::workspace_db_path(&info.path),
        &GlobalConfig::default().agent_templates,
        4,
        "en",
    )
    .unwrap();
    let (_fixture_dir, _fixture_db, example) = fixture();
    let goal = db.create_goal(example.spec).unwrap();
    let sibling = db.create_goal(goal.spec.clone()).unwrap();
    let binding = owner(&db);
    let server = AppRuntime::with_config_store(store.clone()).unwrap();
    let host = server
        .acquire_goal_host(&info.id, HostKind::Headless)
        .unwrap();
    let worker = SlowWriter(tokio::sync::Notify::new());
    let cancel = CancellationToken::new();
    let route = policy(1);
    let mut pending = Box::pin(host.dispatch_bug(&goal, job(&binding), &route, &worker, &cancel));
    assert!(futures::poll!(&mut pending).is_pending());
    let disconnected = server.goal_frame(&info.id, None).unwrap().cursor;
    let stamp = match host.goal_authority().unwrap() {
        Status::Active(s) => s,
        _ => panic!("missing host"),
    };
    assert_eq!(stamp.kind, HostKind::Headless);
    let local = Local::new(false);
    for _ in 0..2 {
        let ui = AppRuntime::with_config_store(store.clone()).unwrap();
        assert_eq!(
            ui.goal_frame(&info.id, None).unwrap().authority,
            Status::Active(stamp)
        );
        assert!(ui.acquire_goal_host(&info.id, HostKind::Embedded).is_err());
        assert!(ui.reconcile_goal_host(&info.id, stamp).is_err());
        drop(ui);
        assert!(futures::poll!(&mut pending).is_pending());
    }
    assert!(db
        .dispatch_bug(&sibling, job(&binding), &route, &local, &cancel)
        .await
        .is_err());
    assert!(
        execution::run_recorded(&db, &sibling, &local, attempt(&sibling, 1), "test", &cancel)
            .await
            .is_err()
    );
    let raw = execution::run(&local, attempt(&sibling, 1), "test", &cancel).await;
    assert_eq!(raw.text(), Err(Failure::Unauthorized));
    assert_eq!(local.calls.load(Ordering::SeqCst), 0);
    assert!(db.goal_attempts(&sibling.id, 1).unwrap().is_empty());
    let parallel = host.clone();
    let second = parallel
        .dispatch_bug(&sibling, job(&binding), &route, &local, &cancel)
        .await
        .unwrap();
    accept(&parallel, second.attempt().trace_id());
    worker.0.notify_one();
    let receipt = pending.await.unwrap();
    accept(&host, receipt.attempt().trace_id());
    crate::web::assert_transport_replay(server, &info.id, disconnected).await;
    let server = AppRuntime::with_config_store(store).unwrap();
    assert_eq!(host.goal_attempts(&sibling.id, 1).unwrap().len(), 1);
    assert_eq!(host.goal_attempts(&goal.id, 1).unwrap().len(), 1);
    drop(host);
    assert_eq!(db.goal_authority().unwrap(), Status::Active(stamp));
    drop(parallel);
    assert_eq!(db.goal_authority().unwrap(), Status::Available);
    let embedded = server
        .acquire_goal_host(&info.id, HostKind::Embedded)
        .unwrap();
    assert!(
        matches!(embedded.goal_authority().unwrap(),Status::Active(s) if s.generation>stamp.generation)
    );
}
