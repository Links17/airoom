use super::*;
#[test]
fn choose_cases() {
    let a = Uuid::new_v4();
    let b = Uuid::new_v4();
    let c = Uuid::new_v4();
    let nil = Uuid::nil();

    // duplicate mentions collapse to one unique mention
    assert_eq!(choose(&[a, b], &[a, a]).unwrap(), Some(a));

    // foreign mention errors
    assert!(choose(&[a, b], &[c]).is_err());

    // no mention, one eligible selects it
    assert_eq!(choose(&[a], &[]).unwrap(), Some(a));

    // no mention, multiple eligible returns None
    assert_eq!(choose(&[a, b], &[]).unwrap(), None);

    // two uniquely mentioned return None
    assert_eq!(choose(&[a, b, c], &[a, b]).unwrap(), None);

    // single unique mention selects
    assert_eq!(choose(&[a, b], &[b]).unwrap(), Some(b));

    // empty roster errors
    assert!(choose(&[], &[]).is_err());
    assert!(choose(&[], &[a]).is_err());

    // nil rejected
    assert!(choose(&[a], &[nil]).is_err());
    assert!(choose(&[nil], &[]).is_err());
}

use crate::{
    db::goals::{
        residents::{Change, Completion, Editor, Escalation, Handoff, Mission, Role},
        GoalSnapshot, GoalSpec,
    },
    models::{CreateRoomInput, GlobalConfig, Message, RoutingMode, SenderKind},
};

fn open(path: &std::path::Path) -> WorkspaceDb {
    WorkspaceDb::open(path, &GlobalConfig::default().agent_templates, 4, "en").unwrap()
}
fn editor() -> Editor {
    Editor {
        actor: Uuid::new_v4(),
        can_edit: true,
    }
}
fn setup() -> (tempfile::TempDir, WorkspaceDb, GoalSnapshot, [Uuid; 2]) {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir.path().join("test.db"));
    let room = db
        .create_room(CreateRoomInput {
            name: "Test".into(),
            topic: "".into(),
            member_ids: vec![],
            routing_mode: RoutingMode::MentionsOnly,
            max_auto_turns: None,
            create_worktree: false,
            worktree_branch: None,
        })
        .unwrap();
    let bind = || {
        db.bind_resident(
            &editor(),
            Mission {
                role: Role::Engineering,
                handoff: Handoff::Engineering,
                completion: Completion::IndependentChecks,
                escalation: Escalation::RiskOrBlocked,
            },
            1,
        )
        .unwrap()
        .id
    };
    let roster = [bind(), bind()];
    let goal = db
        .create_goal(GoalSpec {
            title: "Ticket".into(),
            criteria: vec!["test".into()],
            baseline_commit: "a".repeat(40),
            allowed_scope: vec!["src".into()],
            delivery_boundary: "local".into(),
        })
        .unwrap();
    let goal = db
        .set_goal_room(&goal.id, goal.version, &room.id, true)
        .unwrap();
    db.insert_message(&Message {
        id: "m".into(),
        room_id: room.id,
        sender_kind: SenderKind::User,
        sender_id: None,
        sender_name: "User".into(),
        content: "Test request".into(),
        tool_calls: vec![],
        attachments: vec![],
        reply_to_id: None,
        created_at: "2026-01-01T01:00:00Z".into(),
    })
    .unwrap();
    (dir, db, goal, roster)
}
fn access<'a>(db: &'a WorkspaceDb, g: &'a GoalSnapshot, ids: &'a [Uuid]) -> Access<'a> {
    Access {
        workspace: db,
        room: &g.rooms[0],
        actor: None,
        member: true,
        can_request: true,
        roster: ids,
    }
}
fn replies(db: &WorkspaceDb) -> usize {
    db.goals_mutex()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM messages WHERE reply_to_id='m'",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

#[test]
fn duplicate_request_reopens_without_chat_or_lifecycle_side_effects() {
    let (dir, db, g, ids) = setup();
    let a = access(&db, &g, &ids);
    let receipt = a.receive("m", &g.id, 1, &[ids[0], ids[0]], 10).unwrap();
    assert_eq!(receipt.owner.as_ref().unwrap().id, ids[0]);
    assert!(receipt.question.is_none());
    assert!(receipt.acknowledgement.is_some());
    assert_eq!(a.receive("m", &g.id, 1, &[ids[1]], 11).unwrap(), receipt);
    drop(db);
    let db = open(&dir.path().join("test.db"));
    let mut a = access(&db, &g, &ids);
    a.can_request = false;
    for _ in 0..4 {
        assert_eq!(a.receipt(&g.id, "m").unwrap(), Some(receipt.clone()));
    }
    assert_eq!(db.goal_snapshot(&g.id, None).unwrap(), g);
    assert_eq!(replies(&db), 1);
    assert!(db.goal_attempts(&g.id, 1).unwrap().is_empty());
    assert!(a.receive("m", &g.id, 1, &[], 12).is_err());
    a.member = false;
    assert!(a.receipt(&g.id, "m").is_err());
}

#[test]
fn ambiguity_is_one_question_with_one_current_answer() {
    let (_dir, db, g, ids) = setup();
    let a = access(&db, &g, &ids);
    let pending = a.receive("m", &g.id, 1, &ids, 2).unwrap();
    let q = pending.question.unwrap();
    assert!(pending.owner.is_none());
    assert_eq!(a.receive("m", &g.id, 1, &[], 2).unwrap(), pending);
    assert_eq!(replies(&db), 1);
    assert!(a.select_owner("m", Uuid::new_v4(), ids[0], 3).is_err());
    assert!(a.select_owner("m", q, Uuid::new_v4(), 3).is_err());
    let resolved = a.select_owner("m", q, ids[1], 4).unwrap();
    assert_eq!(resolved.owner.as_ref().unwrap().id, ids[1]);
    assert_eq!(a.select_owner("m", q, ids[1], 5).unwrap(), resolved);
    assert!(a.select_owner("m", q, ids[0], 5).is_err());
    assert_eq!(replies(&db), 2);
}

#[test]
fn revision_change_preserves_history_but_rejects_old_answer() {
    let (_dir, db, g, ids) = setup();
    let a = access(&db, &g, &ids);
    let pending = a.receive("m", &g.id, 1, &ids, 2).unwrap();
    let mut spec = g.spec.clone();
    spec.title = "Changed".into();
    let updated = db.revise_goal(&g.id, g.version, spec).unwrap();
    assert!(a
        .select_owner("m", pending.question.unwrap(), ids[0], 3)
        .is_err());
    assert_eq!(a.receive("m", &g.id, 1, &ids, 4).unwrap(), pending);
    assert!(a.receive("m", &g.id, updated.revision, &ids, 4).is_err());
    assert_eq!(replies(&db), 1);
}

#[test]
fn detach_preserves_goal_and_does_not_reactivate_old_questions() {
    let (_dir, db, g, ids) = setup();
    let a = access(&db, &g, &ids);
    let pending = a.receive("m", &g.id, 1, &ids, 2).unwrap();
    let detached = db.set_goal_room(&g.id, g.version, a.room, false).unwrap();
    assert_eq!(db.goal_snapshot(&g.id, None).unwrap(), detached);
    assert!(a.receipt(&g.id, "m").is_err());
    db.set_goal_room(&g.id, detached.version, a.room, true)
        .unwrap();
    assert!(a
        .select_owner("m", pending.question.unwrap(), ids[0], 3)
        .is_err());
    assert_eq!(replies(&db), 1);
}

#[test]
fn inactive_resident_never_redirects_a_named_request() {
    let (_dir, db, g, ids) = setup();
    let a = access(&db, &g, &ids);
    db.edit_resident(&editor(), ids[1], 1, Change::Enabled(false), 2)
        .unwrap();
    assert!(a.receive("m", &g.id, 1, &[ids[1]], 3).is_err());
    assert_eq!(replies(&db), 0);
    let receipt = a.receive("m", &g.id, 1, &[], 3).unwrap();
    assert_eq!(receipt.owner.unwrap().id, ids[0]);
}

#[test]
fn immediate_receipt_rolls_back_with_thread_reply() {
    let (_dir, db, g, ids) = setup();
    let mut a = access(&db, &g, &ids);
    a.actor = Some("wrong");
    assert!(a.receive("m", &g.id, 1, &ids, 3).is_err());
    a.actor = None;
    db.goals_mutex()
        .unwrap()
        .execute_batch(
            "CREATE TEMP TRIGGER fail_ack BEFORE INSERT ON messages
       WHEN NEW.sender_kind='system' BEGIN SELECT RAISE(ABORT,'lost message'); END;",
        )
        .unwrap();
    assert!(a.receive("m", &g.id, 1, &ids, 3).is_err());
    assert!(a.receipt(&g.id, "m").unwrap().is_none());
    db.goals_mutex()
        .unwrap()
        .execute_batch("DROP TRIGGER fail_ack")
        .unwrap();
    a.receive("m", &g.id, 1, &ids, 3).unwrap();
    assert_eq!(replies(&db), 1);
}

#[test]
fn competing_deliveries_on_two_connections_agree_on_one_assigned_owner() {
    let (dir, db, g, ids) = setup();
    let other = open(&dir.path().join("test.db"));
    let barrier = std::sync::Barrier::new(2);
    let request = |db: &WorkspaceDb, who: Uuid| {
        let a = access(db, &g, &ids);
        barrier.wait();
        a.receive("m", &g.id, 1, &[who], 3).unwrap()
    };
    std::thread::scope(|scope| {
        let first = scope.spawn(|| request(&db, ids[0]));
        let second = scope.spawn(|| request(&other, ids[1]));
        let receipt = first.join().unwrap();
        assert_eq!(receipt, second.join().unwrap());
        assert!(receipt.owner.is_some());
    });
    assert_eq!(replies(&db), 1);
    assert_eq!(
        db.goals_mutex()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM messages_fts WHERE sender_name='Goals' AND room_id=?1",
                [&g.rooms[0]],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
        1
    );
}

#[test]
fn edited_message_changed_binding_and_foreign_group_cannot_redirect() {
    let (_dir, db, g, ids) = setup();
    let a = access(&db, &g, &ids);
    let r = a.receive("m", &g.id, 1, &ids, 2).unwrap();
    let question = r.question.unwrap();
    db.edit_resident(&editor(), ids[1], 1, Change::Expiry(Some(5000)), 3)
        .unwrap();
    assert!(a.select_owner("m", question, ids[1], 4).is_err());
    let mut foreign = access(&db, &g, &ids);
    foreign.room = "foreign";
    assert!(foreign.receipt(&g.id, "m").is_err());
    assert!(foreign.select_owner("m", question, ids[0], 4).is_err());
    db.goals_mutex()
        .unwrap()
        .execute("UPDATE messages SET content='unrelated' WHERE id='m'", [])
        .unwrap();
    assert!(a.receive("m", &g.id, 1, &[ids[0]], 4).is_err());
    assert!(a.select_owner("m", question, ids[0], 4).is_err());
    assert_eq!(replies(&db), 1);
}

#[test]
fn a_message_cannot_assign_a_second_goal_or_turn_system_replies_into_work() {
    let (_dir, db, g, ids) = setup();
    let a = access(&db, &g, &ids);
    let another = db.create_goal(g.spec.clone()).unwrap();
    db.set_goal_room(&another.id, another.version, a.room, true)
        .unwrap();
    let r = a.receive("m", &g.id, 1, &[ids[0]], 2).unwrap();
    assert!(a.receive("m", &another.id, 1, &[ids[1]], 2).is_err());
    assert!(a.receipt(&another.id, "m").unwrap().is_none());
    assert!(a
        .receive(&r.acknowledgement.unwrap().to_string(), &g.id, 1, &[], 3)
        .is_err());
    assert_eq!(replies(&db), 1);
}

#[test]
fn recorded_answer_remains_readable_but_is_not_reauthorized_after_disable() {
    let (_dir, db, g, ids) = setup();
    let a = access(&db, &g, &ids);
    let q = a.receive("m", &g.id, 1, &ids, 2).unwrap().question.unwrap();
    let history = a.select_owner("m", q, ids[0], 3).unwrap();
    db.edit_resident(&editor(), ids[0], 1, Change::Enabled(false), 4)
        .unwrap();
    assert!(a.select_owner("m", q, ids[0], 5).is_err());
    assert_eq!(a.receipt(&g.id, "m").unwrap(), Some(history));
    assert_eq!(replies(&db), 2);
}

mod controls {
    use super::*;
    use crate::db::goals::commands::{Change as Action, Command};
    fn command(db: &WorkspaceDb, change: Action) -> Command {
        let state = db.goal_frame(None).unwrap().goals.remove(0);
        Command {
            id: Uuid::new_v4(),
            goal: state.snapshot.id,
            expected_version: state.snapshot.version,
            expected_control: state.settings.version,
            change,
        }
    }

    #[test]
    fn room_control_context_is_scoped_across_restart() {
        let (dir, db, g, ids) = setup();
        let a = access(&db, &g, &ids);
        a.receive("m", &g.id, 1, &[ids[0]], 1).unwrap();
        let cmd = command(
            &db,
            Action::AppendContext {
                text: "Check mobile layout".into(),
            },
        );
        let first = a.control("m", 1, &cmd, ControlGrant::Context).unwrap();
        assert_eq!(first.version, g.version + 1);
        drop(db);
        let db = open(&dir.path().join("test.db"));
        let mut a = access(&db, &g, &ids);
        assert_eq!(
            a.control("m", 1, &cmd, ControlGrant::Context).unwrap(),
            first
        );
        assert!(db.apply_goal_command(&cmd).is_err());
        let mut altered = cmd.clone();
        altered.change = Action::AppendContext {
            text: "other".into(),
        };
        assert!(a.control("m", 1, &altered, ControlGrant::Context).is_err());
        assert_eq!(
            db.goal_frame(None).unwrap().goals[0].context,
            ["Check mobile layout"]
        );
        assert_eq!(replies(&db), 1);
        a.member = false;
        assert!(a.control("m", 1, &cmd, ControlGrant::Context).is_err());
        a.member = true;
        a.can_request = false;
        assert!(a.control("m", 1, &cmd, ControlGrant::Context).is_err());
        a.can_request = true;
        a.actor = Some("someone-else");
        assert!(a.control("m", 1, &cmd, ControlGrant::Context).is_err());
        a.actor = None;
        db.goals_mutex()
            .unwrap()
            .execute("UPDATE messages SET content='changed' WHERE id='m'", [])
            .unwrap();
        assert!(a.control("m", 1, &cmd, ControlGrant::Context).is_err());
    }

    #[test]
    fn room_control_rechecks_action_and_source_before_replay() {
        let (_dir, db, g, ids) = setup();
        let a = access(&db, &g, &ids);
        let pause = command(&db, Action::Pause);
        assert!(a.control("m", 1, &pause, ControlGrant::Pause).is_err());
        a.receive("m", &g.id, 1, &[ids[0]], 1).unwrap();
        assert!(a.control("m", 1, &pause, ControlGrant::Cancel).is_err());
        assert!(a.control("m", 2, &pause, ControlGrant::Pause).is_err());
        let mut spec = g.spec.clone();
        spec.title = "other".into();
        let revise = command(&db, Action::Revise { spec });
        assert!(a.control("m", 1, &revise, ControlGrant::Context).is_err());
        let stale = command(&db, Action::Cancel);
        let first = a.control("m", 1, &pause, ControlGrant::Pause).unwrap();
        assert_eq!(
            a.control("m", 1, &pause, ControlGrant::Pause).unwrap(),
            first
        );
        assert!(a.control("m", 1, &stale, ControlGrant::Cancel).is_err());
        let resume = command(&db, Action::Resume);
        db.goals_mutex()
            .unwrap()
            .execute("UPDATE rooms SET is_paused=1 WHERE id=?1", [a.room])
            .unwrap();
        assert!(a.control("m", 1, &pause, ControlGrant::Pause).is_err());
        assert!(a.control("m", 1, &resume, ControlGrant::Resume).is_err());
        db.goals_mutex()
            .unwrap()
            .execute("UPDATE rooms SET is_paused=0 WHERE id=?1", [a.room])
            .unwrap();
        a.control("m", 1, &resume, ControlGrant::Resume).unwrap();
        let cancel = command(&db, Action::Cancel);
        let done = a.control("m", 1, &cancel, ControlGrant::Cancel).unwrap();
        assert_eq!(
            a.control("m", 1, &cancel, ControlGrant::Cancel).unwrap(),
            done
        );
        assert_eq!(replies(&db), 1);
    }

    #[test]
    fn room_control_old_receipt_cannot_survive_rebinding_or_revision() {
        for revise in [true, false] {
            let (_dir, db, g, ids) = setup();
            let a = access(&db, &g, &ids);
            a.receive("m", &g.id, 1, &[ids[0]], 1).unwrap();
            let cmd = command(
                &db,
                Action::AppendContext {
                    text: "note".into(),
                },
            );
            let first = a.control("m", 1, &cmd, ControlGrant::Context).unwrap();
            if revise {
                let mut spec = g.spec.clone();
                spec.title = "revised".into();
                db.revise_goal(&g.id, first.version, spec).unwrap();
            } else {
                let unbound = db
                    .set_goal_room(&g.id, first.version, a.room, false)
                    .unwrap();
                db.set_goal_room(&g.id, unbound.version, a.room, true)
                    .unwrap();
            }
            assert!(a.control("m", 1, &cmd, ControlGrant::Context).is_err());
            assert!(a
                .control("m", 1, &command(&db, Action::Pause), ControlGrant::Pause)
                .is_err());
        }
    }

    #[test]
    fn room_control_concurrent_retry_is_bound_to_exact_source() {
        let (dir, db, g, ids) = setup();
        db.insert_message(&Message {
            id: "n".into(),
            room_id: g.rooms[0].clone(),
            sender_kind: SenderKind::User,
            sender_id: None,
            sender_name: "User".into(),
            content: "Test request".into(),
            tool_calls: vec![],
            attachments: vec![],
            reply_to_id: None,
            created_at: "2026-01-01T01:00:00Z".into(),
        })
        .unwrap();

        let a = access(&db, &g, &ids);
        for source in ["m", "n"] {
            a.receive(source, &g.id, 1, &[ids[0]], 1).unwrap();
        }
        let other = open(&dir.path().join("test.db"));
        let cmd = command(
            &db,
            Action::AppendContext {
                text: "once".into(),
            },
        );
        let barrier = std::sync::Barrier::new(2);
        let send = |db: &WorkspaceDb| {
            let room = access(db, &g, &ids);
            barrier.wait();
            room.control("m", 1, &cmd, ControlGrant::Context).unwrap()
        };
        std::thread::scope(|scope| {
            let first = scope.spawn(|| send(&db));
            let second = scope.spawn(|| send(&other));
            assert_eq!(first.join().unwrap(), second.join().unwrap());
        });
        assert!(a.control("n", 1, &cmd, ControlGrant::Context).is_err());
        let plain = command(
            &db,
            Action::AppendContext {
                text: "workspace".into(),
            },
        );
        let receipt = db.apply_goal_command(&plain).unwrap();
        assert!(a.control("m", 1, &plain, ControlGrant::Context).is_err());
        assert_eq!(other.apply_goal_command(&plain).unwrap(), receipt);
        assert_eq!(
            db.goal_frame(None).unwrap().goals[0].context,
            ["once", "workspace"]
        );
    }
}

mod business_cases;
