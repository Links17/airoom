use super::*;
use crate::db::goals::decisions::{Answer, DecisionKey, Kind, Ticket};

fn key() -> DecisionKey {
    DecisionKey {
        criterion: 0,
        question: "Which market?".into(),
        scope: "catalog".into(),
        risk: "low".into(),
        authority: "requester".into(),
        constraints: "existing markets".into(),
        kind: Kind::Business,
    }
}

fn grant<'a>(g: &'a GoalSnapshot, t: &'a Ticket, k: &'a DecisionKey) -> BusinessGrant<'a> {
    BusinessGrant {
        source: "m",
        goal: g,
        ticket: t,
        current_key: k,
        can_decide: true,
    }
}

fn issue(a: &Access<'_>, g: &GoalSnapshot, k: &DecisionKey) -> (Ticket, String) {
    a.receive("m", &g.id, g.revision, &[a.roster[0]], 1)
        .unwrap();
    let t = a.workspace.request_decision(g, k.clone()).unwrap();
    let pending = a.progress(&g.id, "m", 2).unwrap().pending;
    assert_eq!(pending.len(), 1);
    (t, pending[0].id.clone())
}

#[test]
fn room_business_reply_reopens_without_duplicate_event_or_prompt() {
    let (dir, db, g, ids) = setup();
    let a = access(&db, &g, &ids);
    let k = key();
    let (t, id) = issue(&a, &g, &k);
    let declined = a
        .answer_business(grant(&g, &t, &k), &id, Answer::Declined)
        .unwrap();
    assert_eq!(declined.answer, Some(Answer::Declined));
    let cursor = db.goal_frame(None).unwrap().cursor;
    drop(db);
    let db = open(&dir.path().join("test.db"));
    let a = access(&db, &g, &ids);
    assert_eq!(
        a.answer_business(grant(&g, &t, &k), &id, Answer::Declined)
            .unwrap(),
        declined
    );
    assert!(a
        .answer_business(grant(&g, &t, &k), &id, Answer::Choice("else".into()))
        .is_err());
    assert_eq!(db.request_decision(&g, k.clone()).unwrap(), declined);
    assert!(a.progress(&g.id, "m", 3).unwrap().pending.is_empty());
    assert_eq!(db.goal_frame(None).unwrap().cursor, cursor);
    assert_eq!(replies(&db), 1);
    let denied = BusinessGrant {
        can_decide: false,
        ..grant(&g, &t, &k)
    };
    assert!(a.answer_business(denied, &id, Answer::Declined).is_err());
}

#[test]
fn room_business_observed_policy_change_retires_exact_generation() {
    let (_dir, db, g, ids) = setup();
    let a = access(&db, &g, &ids);
    let k = key();
    let (t, id) = issue(&a, &g, &k);
    let mut changed = k.clone();
    changed.constraints = "new market".into();
    assert!(a
        .answer_business(grant(&g, &t, &changed), &id, Answer::Declined)
        .is_err());
    let newer = db.request_decision(&g, k.clone()).unwrap();
    assert_eq!(newer.generation, t.generation + 2);
    assert!(a
        .answer_business(grant(&g, &t, &k), &id, Answer::Declined)
        .is_err());
    assert!(a
        .answer_business(grant(&g, &newer, &k), &id, Answer::Declined)
        .is_err());
    let next = a.progress(&g.id, "m", 3).unwrap().pending.remove(0).id;
    assert_ne!(id, next);
    let answer = Answer::Choice("local".into());
    assert_eq!(
        a.answer_business(grant(&g, &newer, &k), &next, answer.clone())
            .unwrap()
            .answer,
        Some(answer)
    );
}

#[test]
fn room_business_needs_specific_permission_and_live_binding() {
    let (_dir, db, g, ids) = setup();
    let mut a = access(&db, &g, &ids);
    let k = key();
    let (t, id) = issue(&a, &g, &k);
    let denied = BusinessGrant {
        can_decide: false,
        ..grant(&g, &t, &k)
    };
    assert!(a.answer_business(denied, &id, Answer::Declined).is_err());
    assert!(a
        .answer_business(grant(&g, &t, &k), &id, Answer::Choice(" ".into()))
        .is_err());
    a.member = false;
    assert!(a
        .answer_business(grant(&g, &t, &k), &id, Answer::Declined)
        .is_err());
    a.member = true;
    a.actor = Some("not-the-requester");
    assert!(a
        .answer_business(grant(&g, &t, &k), &id, Answer::Declined)
        .is_err());
    a.actor = None;
    let detached = db.set_goal_room(&g.id, g.version, a.room, false).unwrap();
    let rebound = db
        .set_goal_room(&g.id, detached.version, a.room, true)
        .unwrap();
    assert!(a
        .answer_business(grant(&rebound, &t, &k), &id, Answer::Declined)
        .is_err());
    assert_eq!(db.request_decision(&rebound, k).unwrap(), t);
}

#[test]
fn room_business_does_not_consume_ux_or_tool_approval() {
    let (_dir, db, g, ids) = setup();
    let a = access(&db, &g, &ids);
    let k = DecisionKey {
        kind: Kind::Ux,
        ..key()
    };
    let (t, id) = issue(&a, &g, &k);
    assert!(a
        .answer_business(grant(&g, &t, &k), &id, Answer::Declined)
        .is_err());
    let tool = DecisionKey {
        kind: Kind::ToolApproval,
        ..key()
    };
    assert!(a
        .answer_business(grant(&g, &t, &tool), &id, Answer::Declined)
        .is_err());
    assert!(a
        .answer_business(grant(&g, &t, &key()), &id, Answer::Declined)
        .is_err());
    assert_eq!(db.request_decision(&g, k).unwrap(), t);
}

#[test]
fn room_business_expired_ticket_never_answers_renewed_question() {
    let (_dir, db, g, ids) = setup();
    let a = access(&db, &g, &ids);
    let k = key();
    let (t, id) = issue(&a, &g, &k);
    db.request_decision_until(&g, k.clone(), i64::MAX).unwrap();
    // Simulate a deadline crossing between read and reply without a timer.
    let changed = db
        .goals_mutex()
        .unwrap()
        .execute(
            "UPDATE goal_decision_deadlines SET expires_ms=1 WHERE goal_id=?1",
            [&g.id],
        )
        .unwrap();
    assert_eq!(changed, 1);
    assert!(a
        .answer_business(grant(&g, &t, &k), &id, Answer::Declined)
        .is_err());
    let next = db.request_decision_until(&g, k.clone(), i64::MAX).unwrap();
    assert_eq!(next.generation, t.generation + 1);
    assert_eq!(next.answer, None);
    assert!(a
        .answer_business(grant(&g, &next, &k), &id, Answer::Declined)
        .is_err());
    let fresh = a.progress(&g.id, "m", 3).unwrap().pending.remove(0).id;
    assert!(a
        .answer_business(grant(&g, &t, &k), &fresh, Answer::Declined)
        .is_err());
    let result = a
        .answer_business(grant(&g, &next, &k), &fresh, Answer::Declined)
        .unwrap();
    assert_eq!(result.answer, Some(Answer::Declined));
}

#[test]
fn room_business_concurrent_answers_choose_one_value_and_replay_it() {
    let (dir, db, g, ids) = setup();
    let other = open(&dir.path().join("test.db"));
    let k = key();
    let (t, id) = issue(&access(&db, &g, &ids), &g, &k);
    let barrier = std::sync::Barrier::new(2);
    let send = |conn: &WorkspaceDb, answer: Answer| {
        let a = access(conn, &g, &ids);
        barrier.wait();
        a.answer_business(grant(&g, &t, &k), &id, answer)
    };
    let winner = std::thread::scope(|scope| {
        let left = scope.spawn(|| send(&db, Answer::Choice("north".into())));
        let right = scope.spawn(|| send(&other, Answer::Declined));
        let l = left.join().unwrap();
        let r = right.join().unwrap();
        assert_ne!(l.is_ok(), r.is_ok());
        l.or(r).unwrap()
    });
    assert_eq!(db.request_decision(&g, k.clone()).unwrap(), winner);
    assert_eq!(
        access(&other, &g, &ids)
            .answer_business(grant(&g, &t, &k), &id, winner.answer.clone().unwrap())
            .unwrap(),
        winner
    );
    assert_eq!(replies(&db), 1);
}

#[test]
fn room_business_rejects_paused_goal_and_superseded_revision() {
    use crate::db::goals::commands::{Change as Action, Command};
    let (_dir, db, g, ids) = setup();
    let a = access(&db, &g, &ids);
    let k = key();
    let (t, id) = issue(&a, &g, &k);
    let apply = |change| {
        let state = db.goal_frame(None).unwrap().goals.remove(0);
        db.apply_goal_command(&Command {
            id: Uuid::new_v4(),
            goal: g.id.clone(),
            expected_version: state.snapshot.version,
            expected_control: state.settings.version,
            change,
        })
        .unwrap()
    };
    apply(Action::Pause);
    let paused = db.goal_snapshot(&g.id, None).unwrap();
    assert!(a
        .answer_business(grant(&paused, &t, &k), &id, Answer::Declined)
        .is_err());
    apply(Action::Resume);
    let live = db.goal_snapshot(&g.id, None).unwrap();
    assert_eq!(db.request_decision(&live, k.clone()).unwrap(), t);
    let mut spec = g.spec.clone();
    spec.title = "new request".into();
    let revised = db.revise_goal(&g.id, live.version, spec).unwrap();
    assert!(a
        .answer_business(grant(&live, &t, &k), &id, Answer::Declined)
        .is_err());
    let current = db.request_decision(&revised, k.clone()).unwrap();
    assert!(a
        .answer_business(grant(&revised, &current, &k), &id, Answer::Declined)
        .is_err());
    assert_eq!(db.request_decision(&revised, k).unwrap().answer, None);
}
