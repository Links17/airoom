use super::*;
use crate::db::goals::{
    leases::{Lease, WorkspaceIdentity},
    recovery::{Claim, Kind, Recovery},
};
use std::collections::HashMap;

pub(super) fn fake_lease(goal: &GoalSnapshot) -> Lease {
    Lease {
        output: "result".into(),
        generation: 1,
        owner: "test".into(),
        identity: WorkspaceIdentity {
            provider: "fixture".into(),
            workspace: "checkout-1".into(),
            repository: "fixture".into(),
            baseline: goal.spec.baseline_commit.clone(),
            expected_head: goal.spec.baseline_commit.clone(),
            path: "fixture".into(),
            branch: "test".into(),
        },
    }
}

#[test]
fn interrupted_external_and_checkpoint_calls_are_looked_up_once() {
    for kind in [Kind::External, Kind::Checkpoint] {
        let (dir, db, goal) = fixture();
        let writer = attempt(&goal, 1);
        db.start_goal_attempt(&goal, &writer).unwrap();
        let trace = writer.trace_id();
        let lease = fake_lease(&goal);
        let digest = "c".repeat(64);
        let mut stale = lease.clone();
        stale.identity.baseline = "f".repeat(40);
        assert!(db
            .claim_goal_operation(trace, kind, &stale, &digest)
            .is_err());
        let Claim::Execute(first) = db
            .claim_goal_operation(trace, kind, &lease, &digest)
            .unwrap()
        else {
            panic!("expected new intent")
        };
        drop(db);
        // Crash before the call. Absence of a receipt alone is not permission to retry.
        let db = reopen(&dir);
        let mut service = HashMap::new();
        assert!(
            matches!(db.claim_goal_operation(trace,kind,&lease,&digest).unwrap(),Claim::Reconcile(ref e) if e==&first)
        );
        assert!(service.get(&first.id).is_none());
        assert!(db.start_goal_attempt(&goal, &attempt(&goal, 2)).is_err());
        let unrelated = db.create_goal(goal.spec.clone()).unwrap();
        db.start_goal_attempt(&unrelated, &attempt(&unrelated, 1))
            .unwrap();
        // Simulate the original call settling remotely just before host exit.
        service.insert(first.id.clone(), "d".repeat(64));
        drop(db);

        let db = reopen(&dir);
        let Claim::Reconcile(saved) = db
            .claim_goal_operation(trace, kind, &lease, &digest)
            .unwrap()
        else {
            panic!("must not reissue")
        };
        assert!(db
            .goal_recovery_queue()
            .unwrap()
            .contains(&Recovery::Reconcile(saved.clone())));
        let receipt = service.get(&saved.id).unwrap();
        let done = db.finish_goal_operation(&saved.id, receipt).unwrap();
        assert_eq!(db.finish_goal_operation(&saved.id, receipt).unwrap(), done);
        assert!(db
            .finish_goal_operation(&saved.id, &"e".repeat(64))
            .is_err());
        assert_eq!(
            db.claim_goal_operation(trace, kind, &lease, &digest)
                .unwrap(),
            Claim::Finished(done)
        );
        assert_eq!(service.len(), 1);
        let notices = db.pending_goal_notices(0).unwrap();
        assert_eq!(notices.len(), 2);
        db.mark_goal_notice_delivered(notices[0].seq).unwrap();
        drop(db);
        let db = reopen(&dir);
        assert_eq!(db.pending_goal_notices(0).unwrap(), notices[1..]);
        assert_eq!(db.goal_snapshot(&goal.id, None).unwrap(), goal);
    }
}

#[test]
fn stale_callback_never_completes_a_new_revision() {
    let (_dir, db, goal) = fixture();
    let writer = attempt(&goal, 1);
    db.start_goal_attempt(&goal, &writer).unwrap();
    let lease = fake_lease(&goal);
    let Claim::Execute(entry) = db
        .claim_goal_operation(writer.trace_id(), Kind::External, &lease, &"e".repeat(64))
        .unwrap()
    else {
        panic!()
    };
    let mut spec = goal.spec.clone();
    spec.title = "new scope".into();
    let newer = db.revise_goal(&goal.id, goal.version, spec).unwrap();
    assert!(db
        .finish_goal_operation(&entry.id, &"f".repeat(64))
        .is_err());
    assert_eq!(db.unfinished_goal_operations().unwrap(), vec![entry]);
    assert_eq!(db.goal_snapshot(&goal.id, None).unwrap(), newer);
    assert_eq!(db.pending_goal_notices(0).unwrap().len(), 1);
}
