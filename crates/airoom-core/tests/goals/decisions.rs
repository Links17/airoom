use super::*;
use airoom_core::db::goals::decisions::{Answer, DecisionKey, Kind};

fn key(
    criterion: usize,
    question: &str,
    scope: &str,
    risk: &str,
    authority: &str,
    constraints: &str,
    kind: Kind,
) -> DecisionKey {
    DecisionKey {
        criterion,
        question: question.into(),
        scope: scope.into(),
        risk: risk.into(),
        authority: authority.into(),
        constraints: constraints.into(),
        kind,
    }
}

#[test]
fn answers_survive_reopen_and_conflicts() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let db = open_db(&path);
    let g = db.create_goal(spec(&["one", "two"])).unwrap();
    let k = key(0, "q", "s", "low", "user", "c", Kind::Business);
    let t = db.request_decision(&g, k.clone()).unwrap();
    assert!(t.answer.is_none());
    let mut forged = t.clone();
    forged.answer = Some(Answer::Choice("forged".into()));
    let answered = db
        .answer_decision(&g, &forged.key, &forged, Answer::Choice("yes".into()))
        .unwrap();
    assert_eq!(answered.answer, Some(Answer::Choice("yes".into())));
    assert_eq!(
        db.answer_decision(&g, &t.key, &t, Answer::Choice("yes".into()))
            .unwrap()
            .answer,
        Some(Answer::Choice("yes".into()))
    );
    assert!(db
        .answer_decision(&g, &t.key, &t, Answer::Choice("no".into()))
        .is_err());
    let k2 = key(1, "q2", "s", "low", "user", "c", Kind::Ux);
    let t2 = db.request_decision(&g, k2.clone()).unwrap();
    assert!(db
        .answer_decision(&g, &t2.key, &t2, Answer::Declined)
        .is_ok());
    drop(db);
    let db = open_db(&path);
    assert_eq!(
        db.request_decision(&g, k).unwrap().answer,
        Some(Answer::Choice("yes".into()))
    );
    assert_eq!(
        db.request_decision(&g, k2).unwrap().answer,
        Some(Answer::Declined)
    );
}

#[test]
fn validation_and_stale_contexts() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let db = open_db(&path);
    let g = db.create_goal(spec(&["one", "two"])).unwrap();
    let good = key(0, "q", "s", "low", "user", "c", Kind::Business);
    assert!(db
        .request_decision(&g, key(2, "q", "s", "low", "user", "c", Kind::Business))
        .is_err());
    assert!(db
        .request_decision(&g, key(0, "", "s", "low", "user", "c", Kind::Business))
        .is_err());
    assert!(db
        .request_decision(&g, key(0, "q", "s", "low", "user", "c", Kind::ToolApproval))
        .is_err());
    let t = db.request_decision(&g, good.clone()).unwrap();
    assert!(db
        .answer_decision(&g, &t.key, &t, Answer::Choice(String::new()))
        .is_err());
    let t_b = db
        .request_decision(&g, key(0, "q", "B", "low", "user", "c", Kind::Business))
        .unwrap();
    assert_eq!(t_b.generation, t.generation + 1);
    assert!(t_b.answer.is_none());
    let t_a = db.request_decision(&g, good.clone()).unwrap();
    assert_eq!(t_a.generation, t_b.generation + 1);
    assert!(t_a.answer.is_none());
    assert!(db
        .answer_decision(&g, &t.key, &t, Answer::Choice("yes".into()))
        .is_err());
    let mut sv = g.clone();
    sv.version += 1;
    assert!(db.request_decision(&sv, good.clone()).is_err());
    let mut sr = g.clone();
    sr.revision += 1;
    assert!(db.request_decision(&sr, good.clone()).is_err());
    let g2 = db.create_goal(spec(&["one", "two"])).unwrap();
    let k2 = key(1, "q2", "s", "low", "user", "c", Kind::Ux);
    let t2 = db.request_decision(&g2, k2.clone()).unwrap();
    let g3 = db
        .revise_goal(&g2.id, g2.version, spec(&["new", "two"]))
        .unwrap();
    assert!(db.request_decision(&g2, k2.clone()).is_err());
    assert!(db
        .answer_decision(&g2, &t2.key, &t2, Answer::Choice("yes".into()))
        .is_err());
    assert!(db.request_decision(&g3, k2).unwrap().answer.is_none());
}

#[test]
fn two_connections_and_criterion_isolation() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("db");
    let db1 = open_db(&path);
    let g = db1.create_goal(spec(&["one", "two"])).unwrap();
    let k0 = key(0, "q0", "s", "low", "user", "c", Kind::Business);
    let k1 = key(1, "q1", "s", "low", "user", "c", Kind::Ux);
    let t0 = db1.request_decision(&g, k0.clone()).unwrap();
    let t1 = db1.request_decision(&g, k1.clone()).unwrap();
    let db2 = open_db(&path);
    let seen = db2.request_decision(&g, k0.clone()).unwrap();
    assert!(seen.answer.is_none());
    assert!(db2
        .answer_decision(&g, &seen.key, &seen, Answer::Choice("yes".into()))
        .is_ok());
    let replay = db1.request_decision(&g, k0.clone()).unwrap();
    assert_eq!(replay.answer, Some(Answer::Choice("yes".into())));
    let k0b = key(0, "q0", "other", "low", "user", "c", Kind::Business);
    let t0b = db1.request_decision(&g, k0b).unwrap();
    assert_eq!(t0b.generation, t0.generation + 1);
    assert!(t0b.answer.is_none());
    assert!(db2
        .answer_decision(&g, &t0.key, &t0, Answer::Choice("no".into()))
        .is_err());
    assert!(db2
        .answer_decision(&g, &t1.key, &t1, Answer::Declined)
        .is_ok());
    assert_eq!(
        db1.request_decision(&g, k1).unwrap().answer,
        Some(Answer::Declined)
    );
}

#[test]
fn tickets_are_bound_to_goal_revision_and_authority() {
    let dir = tempdir().unwrap();
    let db = open_db(&dir.path().join("db"));
    let a = db.create_goal(spec(&["one"])).unwrap();
    let b = db.create_goal(spec(&["one"])).unwrap();
    let k = key(
        0,
        "layout",
        "toolbar",
        "low",
        "designer",
        "desktop",
        Kind::Ux,
    );
    let original = db.request_decision(&a, k.clone()).unwrap();
    db.request_decision(&b, k.clone()).unwrap();
    assert!(db
        .answer_decision(&b, &original.key, &original, Answer::Declined)
        .is_err());
    let revised = db
        .revise_goal(&a.id, a.version, spec(&["changed"]))
        .unwrap();
    let mut t = db.request_decision(&revised, k.clone()).unwrap();
    assert!(db
        .answer_decision(&revised, &original.key, &original, Answer::Declined)
        .is_err());
    assert!(db
        .answer_decision(&revised, &t.key, &t, Answer::Choice(" ".into()))
        .is_err());
    let mut next = k;
    for field in ["authority", "risk", "constraints"] {
        db.answer_decision(&revised, &t.key, &t, Answer::Declined)
            .unwrap();
        match field {
            "authority" => next.authority = "design team".into(),
            "risk" => next.risk = "medium".into(),
            _ => next.constraints = "mobile".into(),
        }
        t = db.request_decision(&revised, next.clone()).unwrap();
        assert!(t.answer.is_none());
    }
}

#[test]
fn expired_reply_cannot_answer_a_renewed_generation_even_after_restart() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("workspace.db");
    let db = open_db(&path);
    let goal = db.create_goal(spec(&["choose"])).unwrap();
    let k = key(0, "layout", "panel", "low", "owner", "compact", Kind::Ux);
    let first_deadline = chrono::Utc::now().timestamp_millis() + 60_000;
    assert!(db.request_decision_until(&goal, k.clone(), 0).is_err());
    assert!(db.recovery_inventory().unwrap().interactions.is_empty());
    let first = db
        .request_decision_until(&goal, k.clone(), first_deadline)
        .unwrap();
    assert_eq!(
        db.request_decision_until(&goal, k.clone(), first_deadline)
            .unwrap(),
        first
    );
    assert!(db
        .request_decision_until(&goal, k.clone(), first_deadline + 1)
        .is_err());
    let pending = db.recovery_inventory().unwrap().interactions.pop().unwrap();
    assert!(!pending.expired(first_deadline - 1));
    assert!(pending.expired(first_deadline));
    drop(db);

    // Advance persisted expiry without sleeping or changing the system clock.
    Connection::open(&path)
        .unwrap()
        .execute("UPDATE goal_decision_deadlines SET expires_ms=1", [])
        .unwrap();
    let db = open_db(&path);
    let answer = Answer::Choice("left".into());
    assert!(db
        .answer_decision(&goal, &k, &first, answer.clone())
        .is_err());
    assert_eq!(db.request_decision(&goal, k.clone()).unwrap(), first);
    let renewed = db
        .request_decision_until(&goal, k.clone(), first_deadline + 2)
        .unwrap();
    assert_eq!(renewed.generation, first.generation + 1);
    assert!(db
        .answer_decision(&goal, &k, &first, answer.clone())
        .is_err());
    let accepted = db
        .answer_decision(&goal, &k, &renewed, answer.clone())
        .unwrap();
    assert!(db.recovery_inventory().unwrap().interactions.is_empty());
    drop(db);
    Connection::open(&path)
        .unwrap()
        .execute("UPDATE goal_decision_deadlines SET expires_ms=1", [])
        .unwrap();
    let db = open_db(&path);
    assert_eq!(
        db.answer_decision(&goal, &k, &renewed, answer).unwrap(),
        accepted
    );
    assert_eq!(
        db.request_decision_until(&goal, k, first_deadline + 3)
            .unwrap(),
        accepted
    );
}

#[test]
fn policy_change_observed_at_reply_retires_only_the_matching_generation() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("workspace.db");
    let db = open_db(&path);
    let g = db.create_goal(spec(&["layout"])).unwrap();
    let k = key(
        0,
        "position",
        "toolbar",
        "low",
        "owner",
        "desktop",
        Kind::Ux,
    );
    let first = db.request_decision(&g, k.clone()).unwrap();
    let mut changed = k.clone();
    changed.constraints = "mobile".into();
    assert!(db
        .answer_decision(&g, &changed, &first, Answer::Declined)
        .is_err());
    drop(db);
    let db = open_db(&path);
    assert!(db
        .answer_decision(&g, &k, &first, Answer::Declined)
        .is_err());
    let fresh = db.request_decision(&g, k.clone()).unwrap();
    assert!(fresh.generation > first.generation);
    let accepted = db
        .answer_decision(&g, &k, &fresh, Answer::Declined)
        .unwrap();
    assert!(db
        .answer_decision(&g, &changed, &first, Answer::Declined)
        .is_err());
    assert_eq!(db.request_decision(&g, k).unwrap(), accepted);
}
