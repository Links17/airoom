use super::*;
use airoom_core::db::goals::commands::{Change, Command, Cursor};
use std::sync::{Arc, Barrier};
use std::thread;
use uuid::Uuid;

#[test]
fn race_is_idempotent_after_reopen_and_rejects_id_reuse() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("goals.db");
    let goal = open_db(&path).create_goal(spec(&["one"])).unwrap().id;

    let pause = Command {
        id: Uuid::new_v4(),
        goal: goal.clone(),
        expected_version: 1,
        expected_control: 0,
        change: Change::Pause,
    };
    let append = Command {
        id: Uuid::new_v4(),
        goal: goal.clone(),
        expected_version: 1,
        expected_control: 0,
        change: Change::AppendContext { text: "ctx".into() },
    };

    let barrier = Arc::new(Barrier::new(2));
    let spawn = |cmd: Command, db: WorkspaceDb, barrier: Arc<Barrier>| {
        thread::spawn(move || {
            barrier.wait();
            db.apply_goal_command(&cmd).map_err(|err| err.to_string())
        })
    };

    let t1 = spawn(pause.clone(), open_db(&path), barrier.clone());
    let t2 = spawn(append.clone(), open_db(&path), barrier);
    let r1 = t1.join().unwrap();
    let r2 = t2.join().unwrap();

    let (accepted, accepted_receipt) = match (r1, r2) {
        (Ok(receipt), Err(err)) if err.contains("stale goal version") => (pause, receipt),
        (Err(err), Ok(receipt)) if err.contains("stale goal version") => (append, receipt),
        _ => panic!("exactly one command must win the race"),
    };

    let db = open_db(&path);
    let newer = Command {
        id: Uuid::new_v4(),
        goal: goal.clone(),
        expected_version: accepted_receipt.version,
        expected_control: accepted_receipt.control_version,
        change: Change::AppendContext {
            text: "newer".into(),
        },
    };
    let newer_receipt = db.apply_goal_command(&newer).unwrap();

    let repeated = db.apply_goal_command(&accepted).unwrap();
    assert_eq!(repeated, accepted_receipt);

    let misuse = Command {
        id: accepted.id,
        goal,
        expected_version: newer_receipt.version,
        expected_control: newer_receipt.control_version,
        change: Change::AppendContext {
            text: "changed-payload".into(),
        },
    };
    assert!(db.apply_goal_command(&misuse).is_err());
}

#[test]
fn receipt_insert_failure_rolls_back_state_and_cursor() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("goals.db");
    let goal = open_db(&path).create_goal(spec(&["one"])).unwrap().id;
    {
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "DROP TRIGGER IF EXISTS abort_goal_command_receipt;
                 CREATE TRIGGER abort_goal_command_receipt
                 BEFORE INSERT ON goal_command_receipts
                 BEGIN
                   SELECT RAISE(ABORT, 'injected receipt failure');
                 END;",
        )
        .unwrap();
    }

    let db = open_db(&path);
    let before = db.goal_frame(None).unwrap();
    let command = Command {
        id: Uuid::new_v4(),
        goal,
        expected_version: 1,
        expected_control: 0,
        change: Change::AppendContext {
            text: "blocked".into(),
        },
    };

    assert!(db
        .apply_goal_command(&command)
        .unwrap_err()
        .to_string()
        .contains("injected receipt failure"));

    let after = db.goal_frame(None).unwrap();
    assert_eq!(after.cursor, before.cursor);
    assert_eq!(after.events, before.events);
    assert_eq!(after.goals, before.goals);
    assert_eq!(after, before);
}

fn command(id: &str, version: i64, control: i64, change: Change) -> Command {
    Command {
        id: Uuid::new_v4(),
        goal: id.to_owned(),
        expected_version: version,
        expected_control: control,
        change,
    }
}

fn append(id: &str, version: i64) -> Command {
    command(
        id,
        version,
        0,
        Change::AppendContext {
            text: format!("note {version}"),
        },
    )
}

#[test]
fn replay_survives_retention_and_gaps_force_reset() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("workspace.db");
    let db = open_db(&path);
    let id = db.create_goal(spec(&["one"])).unwrap().id;
    let start = db.goal_frame(None).unwrap().cursor;
    let first = append(&id, 1);
    let ack = db.apply_goal_command(&first).unwrap();
    for v in 2..=257 {
        db.apply_goal_command(&append(&id, v)).unwrap();
    }
    drop(db);
    let db = open_db(&path);
    assert_eq!(db.apply_goal_command(&first).unwrap(), ack);
    let full = db.goal_frame(None).unwrap();
    assert!(full.reset);
    assert_eq!(full.goals[0].context.len(), 257);
    for bad in [
        start,
        Cursor {
            seq: -1,
            ..full.cursor
        },
        Cursor {
            seq: full.cursor.seq + 1,
            ..full.cursor
        },
        Cursor {
            stream: Uuid::new_v4(),
            ..full.cursor
        },
    ] {
        assert_eq!(db.goal_frame(Some(&bad)).unwrap(), full);
    }
    let window = db.goal_frame(Some(&ack.cursor)).unwrap();
    assert!(!window.reset);
    assert_eq!(window.events.len(), 256);
    assert_eq!(window.goals, full.goals);
    assert!(window
        .events
        .iter()
        .enumerate()
        .all(|(n, e)| e.seq == ack.cursor.seq + 1 + n as i64));
    Connection::open(&path)
        .unwrap()
        .execute("DELETE FROM goal_events WHERE seq=?1", [ack.cursor.seq + 2])
        .unwrap();
    assert_eq!(db.goal_frame(Some(&ack.cursor)).unwrap(), full);
}

#[test]
fn cold_runtime_three_readers_converge_despite_out_of_order_wakeups() {
    use airoom_core::{config::ConfigStore, db::goals::supervision::Control, runtime::AppRuntime};
    let dir = tempdir().unwrap();
    let global = dir.path().join("global");
    let store = ConfigStore::with_global_dir(global.clone()).unwrap();
    let ws = dir.path().join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    let info = store.register_or_open_workspace(&ws).unwrap();
    let path = ConfigStore::workspace_db_path(&info.path);
    let client = || {
        AppRuntime::with_config_store(ConfigStore::with_global_dir(global.clone()).unwrap())
            .unwrap()
    };
    let workspace = &info.id;
    let host = client();
    assert!(host.goal_frame(workspace, None).is_err());
    assert!(host
        .apply_goal_command(workspace, &append("unknown", 1))
        .is_err());
    assert!(!path.exists());
    let db = open_db(&path);
    let id = db.create_goal(spec(&["one"])).unwrap().id;
    db.create_goal(spec(&["unaffected"])).unwrap();
    let initial = host.goal_frame(workspace, None).unwrap();
    let pause = command(&id, 1, 0, Change::Pause);
    let paused = host.apply_goal_command(workspace, &pause).unwrap();
    assert!(host.apply_goal_command(workspace, &append(&id, 1)).is_err());
    let after_pause = client().goal_frame(workspace, None).unwrap();
    assert_eq!(after_pause.cursor, paused.cursor);
    let note = command(
        &id,
        1,
        1,
        Change::AppendContext {
            text: "only revision one".into(),
        },
    );
    let noted = client().apply_goal_command(workspace, &note).unwrap();
    let after_note = client().goal_frame(workspace, None).unwrap();
    assert_eq!(after_note.cursor, noted.cursor);
    let notes = db.goal_frame(Some(&paused.cursor)).unwrap();
    assert_eq!(notes.goals[0].context, ["only revision one"]);
    assert_eq!(notes.goals[0].settings.control, Control::Paused);
    assert!(db
        .apply_goal_command(&command(
            &id,
            2,
            1,
            Change::Revise {
                spec: spec(&["two"])
            }
        ))
        .is_err());
    db.apply_goal_command(&command(&id, 2, 1, Change::Resume))
        .unwrap();
    let revised = host
        .apply_goal_command(
            workspace,
            &command(
                &id,
                2,
                2,
                Change::Revise {
                    spec: spec(&["two"]),
                },
            ),
        )
        .unwrap();
    assert_eq!(
        (revised.version, revised.revision, revised.control_version),
        (3, 2, 0)
    );
    let cancel = command(&id, 3, 0, Change::Cancel);
    let end = client().apply_goal_command(workspace, &cancel).unwrap();
    assert!(host
        .apply_goal_command(workspace, &command(&id, 3, 1, Change::Resume))
        .is_err());
    assert_eq!(host.apply_goal_command(workspace, &pause).unwrap(), paused);
    let full = db.goal_frame(None).unwrap();
    assert_eq!(full.cursor, end.cursor);
    for start in [initial, after_pause, after_note] {
        // Wakeups only prompt a read. They must never replace the applied cursor.
        let reader = client();
        let mut cursor = start.cursor;
        let mut states = start.goals;
        for _wake in [&end.cursor, &paused.cursor, &end.cursor] {
            let frame = reader.goal_frame(workspace, Some(&cursor)).unwrap();
            assert!(!frame.reset);
            if cursor == end.cursor {
                assert!(frame.goals.is_empty() && frame.events.is_empty());
            } else {
                assert_eq!(frame.goals.len(), 1);
                assert_eq!(frame.events.len() as i64, end.cursor.seq - cursor.seq);
                let state = &frame.goals[0];
                assert_eq!(state.snapshot.id, id);
                assert_eq!(state.settings.control, Control::Cancelled);
                assert!(state.context.is_empty());
                *states.iter_mut().find(|g| g.snapshot.id == id).unwrap() = state.clone();
            }
            cursor = frame.cursor;
        }
        assert_eq!(states, full.goals);
    }
}

#[test]
fn failed_validation_does_not_advance_either_version() {
    let dir = tempdir().unwrap();
    let db = open_db(&dir.path().join("db"));
    let id = db.create_goal(spec(&["one"])).unwrap().id;
    let before = db.goal_frame(None).unwrap();
    for change in [
        Change::Resume,
        Change::Revise {
            spec: spec(&["one"]),
        },
        Change::Revise { spec: spec(&[]) },
        Change::AppendContext { text: "   ".into() },
        Change::AppendContext {
            text: "x".repeat(16385),
        },
    ] {
        assert!(db.apply_goal_command(&command(&id, 1, 0, change)).is_err());
    }
    assert_eq!(db.goal_frame(None).unwrap(), before);
}

#[test]
fn host_updates_and_custom_deadlines_survive_revision_changes() {
    use airoom_core::db::goals::supervision::{Control, Limits};
    let dir = tempdir().unwrap();
    let db = open_db(&dir.path().join("db"));
    let goal = db.create_goal(spec(&["one"])).unwrap();
    let before = db.goal_frame(None).unwrap();
    let limits = Limits {
        ack_ms: 9191,
        ..Limits::default()
    };
    db.configure_supervision(&goal, 0, Control::Running, limits)
        .unwrap();
    let update = db.goal_frame(Some(&before.cursor)).unwrap();
    assert_eq!(update.goals[0].settings.limits, limits);
    let revised = db
        .apply_goal_command(&command(
            &goal.id,
            1,
            1,
            Change::Revise {
                spec: spec(&["two"]),
            },
        ))
        .unwrap();
    let delta = db.goal_frame(Some(&update.cursor)).unwrap();
    assert_eq!(delta.cursor, revised.cursor);
    assert_eq!(delta.goals[0].settings.limits, limits);
    assert_eq!(delta.goals[0].settings.version, revised.control_version);
    let checked = db
        .record_goal_check(
            &goal.id,
            revised.version,
            revised.revision,
            evidence(0, Outcome::Passed),
        )
        .unwrap();
    let current = db.goal_frame(Some(&revised.cursor)).unwrap();
    assert_eq!(current.goals[0].snapshot, checked);
}
