use super::*;
use airoom_core::db::goals::{
    decisions::{Answer, DecisionKey, Kind},
    plan::{Availability, Blocker, Condition, Context, Step},
    repair_store::Event,
};

fn key(criterion: usize) -> DecisionKey {
    DecisionKey {
        criterion,
        question: "q".into(),
        scope: "s".into(),
        risk: "r".into(),
        authority: "a".into(),
        constraints: "c".into(),
        kind: Kind::Ux,
    }
}
fn ctx<'a>(candidate: &'a str, conditions: &'a [Condition], now_ms: i64) -> Context<'a> {
    Context {
        candidate,
        environment: "test",
        verifier_version: "1",
        now_ms,
        conditions,
    }
}

#[test]
fn pending_wait_does_not_burn_budget_and_running_work_blocks() {
    let dir = tempdir().unwrap();
    let db = open_db(&dir.path().join("workspace.db"));
    let g = db.create_goal(spec(&["one", "two"])).unwrap();
    let g = db
        .record_goal_check(&g.id, g.version, g.revision, evidence(0, Outcome::Failed))
        .unwrap();
    db.advance_repair(&g, 0, 0, Event::Start { budget: None })
        .unwrap();
    let conds = [
        Condition {
            availability: Availability::Wait {
                retry_ms: 10,
                reason: "later".into(),
            },
            decision: None,
        },
        Condition {
            availability: Availability::Active {
                trace: "run".into(),
            },
            decision: None,
        },
    ];
    let b = "b".repeat(40);
    let p = db.plan_goal(&g, ctx(&b, &conds, 5)).unwrap();
    assert_eq!(p.next, None);
    assert_eq!(p.blocked.len(), 2);
    assert!(matches!(
        &p.blocked[0],
        (0, Blocker::Wait { retry_ms: 10, .. })
    ));
    assert!(matches!(&p.blocked[1],(1,Blocker::Active(t)) if t=="run"));
    assert_eq!(db.plan_goal(&g, ctx(&b, &conds, 5)).unwrap(), p);
    let (seq, ledger) = db.repair_state(&g.id, 1, 0).unwrap().unwrap();
    assert_eq!((seq, ledger.rounds_used()), (1, 0));
    let due = db.plan_goal(&g, ctx(&b, &conds, 10)).unwrap();
    assert_eq!(due.next, Some(Step::Recheck { criterion: 0 }));
}

#[test]
fn independent_decisions_choices_denial_and_reconnect() {
    let dir = tempdir().unwrap();
    let db = open_db(&dir.path().join("workspace.db"));
    let g = db.create_goal(spec(&["one", "two"])).unwrap();
    let g = db
        .record_goal_check(&g.id, g.version, g.revision, evidence(0, Outcome::Failed))
        .unwrap();
    let g = db
        .record_goal_check(&g.id, g.version, g.revision, evidence(1, Outcome::Failed))
        .unwrap();
    let conds = [
        Condition {
            availability: Availability::Ready,
            decision: Some(key(0)),
        },
        Condition {
            availability: Availability::Ready,
            decision: Some(key(1)),
        },
    ];
    let b = "b".repeat(40);
    let p = db.plan_goal(&g, ctx(&b, &conds, 0)).unwrap();
    assert_eq!(p.next, None);
    let t0 = p
        .blocked
        .iter()
        .find_map(|(i, b)| match b {
            Blocker::Decision(t) if *i == 0 => Some(t.clone()),
            _ => None,
        })
        .unwrap();
    let t1 = p
        .blocked
        .iter()
        .find_map(|(i, b)| match b {
            Blocker::Decision(t) if *i == 1 => Some(t.clone()),
            _ => None,
        })
        .unwrap();
    db.answer_decision(&g, &t0.key, &t0, Answer::Declined)
        .unwrap();
    db.answer_decision(&g, &t1.key, &t1, Answer::Choice("two".into()))
        .unwrap();
    let p = db.plan_goal(&g, ctx(&b, &conds, 0)).unwrap();
    assert_eq!(p.next, Some(Step::OpenRepair { criterion: 1 }));
    assert!(p
        .blocked
        .iter()
        .any(|(i, b)| *i == 0 && matches!(b, Blocker::Declined(_))));
    db.advance_repair(&g, 1, 0, Event::Start { budget: None })
        .unwrap();
    drop(db);
    let db = open_db(&dir.path().join("workspace.db"));
    let p = db.plan_goal(&g, ctx(&b, &conds, 0)).unwrap();
    assert!(
        matches!(p.next,Some(Step::Patch{criterion:1,seq:1,decision:Some(t)}) if t.answer==Some(Answer::Choice("two".into())))
    );
    db.advance_repair(
        &g,
        1,
        1,
        Event::Begin {
            attempt: "one".into(),
            candidate: b.clone(),
        },
    )
    .unwrap();
    let c = "c".repeat(40);
    let p = db.plan_goal(&g, ctx(&c, &conds, 0)).unwrap();
    assert!(p.blocked.iter().any(|(i, b)| *i == 1
        && matches!(b,Blocker::Stopped(s) if s.contains("reconcile pending repair"))));
}

#[test]
fn retry_after_environment_recovery_keeps_the_pending_attempt() {
    let dir = tempdir().unwrap();
    let db = open_db(&dir.path().join("workspace.db"));
    let g = db.create_goal(spec(&["one"])).unwrap();
    let g = db
        .record_goal_check(&g.id, g.version, g.revision, evidence(0, Outcome::Failed))
        .unwrap();
    db.advance_repair(&g, 0, 0, Event::Start { budget: None })
        .unwrap();
    let b = "b".repeat(40);
    let pending = db
        .advance_repair(
            &g,
            0,
            1,
            Event::Begin {
                attempt: "retry".into(),
                candidate: b.clone(),
            },
        )
        .unwrap();
    let mut missing = evidence(0, Outcome::NotRun);
    missing.reason = Some("SDK missing".into());
    let g = db
        .record_goal_check(&g.id, g.version, 1, missing.clone())
        .unwrap();
    let mut conditions = [Condition::default()];
    assert_eq!(
        db.plan_goal(&g, ctx(&b, &conditions, 0)).unwrap().next,
        None
    );
    conditions[0].availability = Availability::RetryVerification { version: g.version };
    assert_eq!(
        db.plan_goal(&g, ctx(&b, &conditions, 0)).unwrap().next,
        Some(Step::Verify {
            criterion: 0,
            attempt: Some("retry".into())
        })
    );
    let g = db.record_goal_check(&g.id, g.version, 1, missing).unwrap();
    assert!(db.plan_goal(&g, ctx(&b, &conditions, 1)).is_err());
    assert_eq!(db.repair_state(&g.id, 1, 0).unwrap(), Some(pending));
}

#[test]
fn changed_context_cannot_answer_an_old_prompt_before_the_next_poll() {
    let dir = tempdir().unwrap();
    let db = open_db(&dir.path().join("workspace.db"));
    let g = db.create_goal(spec(&["one"])).unwrap();
    let ticket = db.request_decision(&g, key(0)).unwrap();
    let mut changed = key(0);
    changed.scope = "different".into();
    assert!(db
        .answer_decision(&g, &changed, &ticket, Answer::Declined)
        .is_err());
    assert_eq!(db.request_decision(&g, key(0)).unwrap().answer, None);
}

#[test]
fn candidate_environment_and_decision_scope_must_still_match_before_review() {
    let dir = tempdir().unwrap();
    let db = open_db(&dir.path().join("workspace.db"));
    let g = db.create_goal(spec(&["one"])).unwrap();
    let g = db
        .record_goal_check(&g.id, g.version, 1, evidence(0, Outcome::Passed))
        .unwrap();
    let mut conditions = [Condition {
        availability: Availability::Ready,
        decision: Some(key(0)),
    }];
    let sha = "b".repeat(40);
    let mut context = ctx(&sha, &conditions, 0);
    context.environment = "different";
    assert!(matches!(
        db.plan_goal(&g, context).unwrap().next,
        Some(Step::Verify { .. })
    ));
    let next = db
        .plan_goal(&g, ctx(&"c".repeat(40), &conditions, 0))
        .unwrap()
        .next;
    assert!(matches!(next, Some(Step::Verify { .. })));
    let p = db.plan_goal(&g, ctx(&sha, &conditions, 0)).unwrap();
    let [(0, Blocker::Decision(t))] = p.blocked.as_slice() else {
        panic!("expected a UX decision")
    };
    db.answer_decision(&g, &key(0), t, Answer::Choice("A".into()))
        .unwrap();
    assert_eq!(
        db.plan_goal(&g, ctx(&sha, &conditions, 0)).unwrap().next,
        Some(Step::LocalReview)
    );
    conditions[0].decision.as_mut().unwrap().risk = "new".into();
    let changed = db.plan_goal(&g, ctx(&sha, &conditions, 0)).unwrap();
    assert_eq!(changed.next, None);
    assert!(
        matches!(changed.blocked.as_slice(),[(0,Blocker::Decision(new))] if new.generation==t.generation+1)
    );
}

#[test]
fn conflict_stops_instead_of_recommending_an_impossible_settlement() {
    let dir = tempdir().unwrap();
    let db = open_db(&dir.path().join("workspace.db"));
    let mut g = db.create_goal(spec(&["one"])).unwrap();
    g = db
        .record_goal_check(&g.id, g.version, 1, evidence(0, Outcome::Failed))
        .unwrap();
    let sha = "b".repeat(40);
    db.advance_repair(&g, 0, 0, Event::Start { budget: None })
        .unwrap();
    db.advance_repair(
        &g,
        0,
        1,
        Event::Begin {
            attempt: "test".into(),
            candidate: sha.clone(),
        },
    )
    .unwrap();
    g = db
        .record_goal_check(&g.id, g.version, 1, evidence(0, Outcome::Passed))
        .unwrap();
    let plan = db
        .plan_goal(&g, ctx(&sha, &[Condition::default()], 0))
        .unwrap();
    assert_eq!(plan.next, None);
    assert!(matches!(
        plan.blocked.as_slice(),
        [(0, Blocker::RepairStopped { .. })]
    ));
}
