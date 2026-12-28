use airoom_core::db::goals::{Evidence, GoalSpec, Outcome};
use airoom_core::db::WorkspaceDb;
use airoom_core::models::GlobalConfig;
use rusqlite::{Connection, OpenFlags};
use std::path::Path;
use tempfile::tempdir;

fn open_db(path: &Path) -> WorkspaceDb {
    WorkspaceDb::open(path, &GlobalConfig::default().agent_templates, 4, "en").unwrap()
}

fn spec(criteria: &[&str]) -> GoalSpec {
    GoalSpec {
        title: "ship goal".into(),
        baseline_commit: "a".repeat(40),
        allowed_scope: vec!["crates/airoom-core".into()],
        delivery_boundary: "local".into(),
        criteria: criteria.iter().map(|s| s.to_string()).collect(),
    }
}

fn evidence(criterion: usize, outcome: Outcome) -> Evidence {
    Evidence {
        criterion,
        candidate_sha: "b".repeat(40),
        environment: "test".into(),
        verifier_version: "1".into(),
        digest: "c".repeat(64),
        artifact_ref: "artifact://test".into(),
        reason: None,
        outcome,
    }
}

#[test]
fn goal_persists_across_reopen_without_changing_rooms() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("workspace.db");
    let db = open_db(&path);
    let rooms = db.list_rooms().unwrap();
    assert!(!rooms.is_empty());
    let room_ids: Vec<String> = rooms.iter().map(|r| r.id.clone()).collect();

    let created = db.create_goal(spec(&["tests pass"])).unwrap();
    assert_eq!((created.version, created.revision), (1, 1));
    let linked = db
        .set_goal_room(&created.id, created.version, &room_ids[0], true)
        .unwrap();
    assert_eq!(linked.version, 2);
    let checked = db
        .record_goal_check(
            &created.id,
            linked.version,
            linked.revision,
            evidence(0, Outcome::Passed),
        )
        .unwrap();
    drop(db);

    let db = open_db(&path);
    let got = db.goal_snapshot(&created.id, None).unwrap();
    assert_eq!(got, checked);
    assert_eq!(db.list_goals().unwrap(), vec![got]);
    let after_ids: Vec<String> = db
        .list_rooms()
        .unwrap()
        .iter()
        .map(|r| r.id.clone())
        .collect();
    assert_eq!(after_ids, room_ids);
}

#[test]
fn two_goals_share_discussion_and_detach_preserves_goals() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("workspace.db");
    let db = open_db(&path);
    let room = db.list_rooms().unwrap()[0].id.clone();

    let g1 = db.create_goal(spec(&["a"])).unwrap();
    let g2 = db.create_goal(spec(&["b"])).unwrap();
    let g1 = db.set_goal_room(&g1.id, g1.version, &room, true).unwrap();
    let g1_idem = db.set_goal_room(&g1.id, g1.version, &room, true).unwrap();
    assert_eq!(g1_idem.version, g1.version);
    let g2 = db.set_goal_room(&g2.id, g2.version, &room, true).unwrap();

    let detached = db.set_goal_room(&g1.id, g1.version, &room, false).unwrap();
    assert_eq!(detached.version, g1.version + 1);
    assert!(!detached.rooms.contains(&room));
    assert!(g2.rooms.contains(&room));
    let goals = db.list_goals().unwrap();
    assert_eq!(goals.len(), 2);
    assert!(goals.iter().any(|g| g.id == g1.id));
    assert!(goals.iter().any(|g| g.id == g2.id));
}

#[test]
fn stale_version_and_revision_are_rejected() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("workspace.db");
    let db = open_db(&path);
    let room = db.list_rooms().unwrap()[0].id.clone();
    let g = db.create_goal(spec(&["x"])).unwrap();

    assert!(db.revise_goal(&g.id, 0, spec(&["y"])).is_err());
    assert!(db.set_goal_room(&g.id, 0, &room, true).is_err());
    assert!(db
        .record_goal_check(&g.id, 0, 1, evidence(0, Outcome::Passed))
        .is_err());
    assert!(db
        .record_goal_check(&g.id, 1, 2, evidence(0, Outcome::Passed))
        .is_err());
    let linked = db.set_goal_room(&g.id, g.version, &room, true).unwrap();
    assert!(db.set_goal_room(&g.id, g.version, &room, false).is_err());
    let current = db.goal_snapshot(&g.id, None).unwrap();
    assert_eq!(current.version, linked.version);
    assert_eq!(current.revision, 1);
}

#[test]
fn revisions_isolate_criteria_and_evidence() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("workspace.db");
    let db = open_db(&path);
    let g = db.create_goal(spec(&["one", "two"])).unwrap();

    let first = db
        .record_goal_check(&g.id, g.version, g.revision, evidence(0, Outcome::Passed))
        .unwrap();
    assert_eq!((first.version, first.revision), (2, 1));
    let revised = db
        .revise_goal(&g.id, first.version, spec(&["one"]))
        .unwrap();
    assert_eq!((revised.version, revised.revision), (3, 2));
    assert!(revised.checks.is_empty());

    assert!(db
        .record_goal_check(
            &revised.id,
            revised.version,
            first.revision,
            evidence(0, Outcome::Passed)
        )
        .is_err());
    assert!(db
        .record_goal_check(
            &revised.id,
            revised.version,
            revised.revision,
            evidence(1, Outcome::Passed)
        )
        .is_err());
    let second = db
        .record_goal_check(
            &revised.id,
            revised.version,
            revised.revision,
            evidence(0, Outcome::Failed),
        )
        .unwrap();
    assert_eq!((second.version, second.revision), (4, 2));
    assert_eq!(second.checks.len(), 1);

    let old = db.goal_snapshot(&g.id, Some(1)).unwrap();
    assert_eq!(old.spec.criteria.len(), 2);
    assert_eq!(old.checks.len(), 1);
    assert_eq!(old.checks[0].outcome, Outcome::Passed);
    assert_eq!(old.version, second.version);
    assert_eq!(old.revision, 1);
}

#[test]
fn repeated_status_reads_do_not_mutate_data_version() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("workspace.db");
    let db = open_db(&path);
    let g = db.create_goal(spec(&["one"])).unwrap();
    let g = db
        .record_goal_check(&g.id, g.version, g.revision, evidence(0, Outcome::Passed))
        .unwrap();

    let observer = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let before: i64 = observer
        .query_row("PRAGMA data_version", [], |r| r.get(0))
        .unwrap();
    let s1 = db.goal_snapshot(&g.id, None).unwrap();
    let l1 = db.list_goals().unwrap();
    let s2 = db.goal_snapshot(&g.id, None).unwrap();
    let l2 = db.list_goals().unwrap();
    let after: i64 = observer
        .query_row("PRAGMA data_version", [], |r| r.get(0))
        .unwrap();

    assert_eq!(before, after);
    assert_eq!(s1, s2);
    assert_eq!(l1, l2);
    assert_eq!(s1.version, g.version);
    assert_eq!(s1.revision, g.revision);
}

#[test]
fn legacy_schema_upgrade_preserves_messages_tasks_and_has_no_cross_goals() {
    use airoom_core::bmad::{Flow, Spec, Task};
    use rusqlite::{params, Connection};
    use std::fs;
    use tempfile::tempdir;

    let dir = tempdir().unwrap();
    let old_path = dir.path().join("legacy.db");
    let copy_path = dir.path().join("copy.db");
    let room_id = "legacy-room";
    let msg_id = "legacy-message";
    let task_id = "legacy-task";
    let now = "2024-01-01T00:00:00Z";

    let conn = Connection::open(&old_path).unwrap();
    conn.execute_batch(
        r#"
        PRAGMA foreign_keys = ON;
        CREATE TABLE IF NOT EXISTS rooms (
            id TEXT PRIMARY KEY,
            kind TEXT NOT NULL,
            name TEXT NOT NULL,
            topic TEXT NOT NULL,
            member_ids_json TEXT NOT NULL,
            routing_mode TEXT NOT NULL,
            max_auto_turns INTEGER NOT NULL,
            is_paused INTEGER NOT NULL DEFAULT 0,
            worktree_path TEXT,
            worktree_branch TEXT,
            created_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS bmad_tasks (
            id TEXT PRIMARY KEY,
            room_id TEXT NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
            version INTEGER NOT NULL,
            closed INTEGER NOT NULL,
            data TEXT NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS bmad_active_room ON bmad_tasks(room_id) WHERE closed = 0;
        CREATE TABLE IF NOT EXISTS messages (
            id TEXT PRIMARY KEY,
            room_id TEXT NOT NULL,
            sender_kind TEXT NOT NULL,
            sender_id TEXT,
            sender_name TEXT NOT NULL,
            content TEXT NOT NULL,
            tool_calls_json TEXT NOT NULL,
            attachments_json TEXT NOT NULL DEFAULT '[]',
            reply_to_id TEXT,
            created_at TEXT NOT NULL,
            FOREIGN KEY(room_id) REFERENCES rooms(id) ON DELETE CASCADE
        );
        "#,
    )
    .unwrap();

    conn.execute(
        "INSERT INTO rooms (id, kind, name, topic, member_ids_json, routing_mode, max_auto_turns, is_paused, worktree_path, worktree_branch, created_at) VALUES (?1, 'group', 'Legacy', 'legacy', '[]', 'mentions_only', 4, 0, NULL, NULL, ?2)",
        params![room_id, now],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO messages (id, room_id, sender_kind, sender_id, sender_name, content, tool_calls_json, attachments_json, reply_to_id, created_at) VALUES (?1, ?2, 'user', NULL, 'Legacy', 'legacy message', '[]', '[]', NULL, ?3)",
        params![msg_id, room_id, now],
    )
    .unwrap();

    let spec = Spec {
        flow: Flow::Feature,
        goal: "legacy task".into(),
        criteria: vec!["ok".into()],
        members: vec!["member".into(); 4],
        extras: vec![],
        extra_positions: vec![],
        preview_before_build: false,
        specialist_roles: vec![],
        specialist_positions: vec![],
        build_serial: false,
        test_serial: false,
        auto_fix_limit: 0,
    };
    let mut legacy = Task::new(room_id, spec);
    legacy.id = task_id.to_owned();
    legacy.version = 1;
    let task_data = serde_json::to_string(&legacy).unwrap();
    conn.execute(
        "INSERT INTO bmad_tasks (id, room_id, version, closed, data) VALUES (?1, ?2, 1, 0, ?3)",
        params![task_id, room_id, task_data],
    )
    .unwrap();
    conn.close().unwrap();
    fs::copy(&old_path, &copy_path).unwrap();

    let db = open_db(&copy_path);
    let messages = db.list_messages(room_id, 10).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].content, "legacy message");
    let tasks = db.bmad_tasks(room_id).unwrap();
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].id, task_id);
    assert_eq!(tasks[0].room_id, room_id);
    assert!(db.list_goals().unwrap().is_empty());
    drop(db);

    let conn = Connection::open(&copy_path).unwrap();
    let (unique, partial): (i64, i64) = conn
        .query_row(
            "SELECT \"unique\", partial FROM pragma_index_list('bmad_tasks') WHERE name = 'bmad_active_room'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(unique, 1);
    assert_eq!(partial, 1);
}

#[test]
fn missing_flutter_config_is_not_a_pass_after_reopen() {
    use airoom_core::db::goals::reports::{import_report, Expected};
    use sha2::{Digest, Sha256};

    let dir = tempdir().unwrap();
    let path = dir.path().join("workspace.db");
    let db = open_db(&path);
    for rev in ["before", "after"] {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../fixtures/mobile")
            .join(rev);
        let manifest: serde_yaml::Value =
            serde_yaml::from_slice(&std::fs::read(root.join("pubspec.yaml")).unwrap()).unwrap();
        assert_eq!(
            manifest["dev_dependencies"]["flutter_test"]["sdk"],
            "flutter"
        );
        assert!(!root
            .join(".dart_tool/package_config.json")
            .try_exists()
            .unwrap());

        let goal = db.create_goal(spec(&["mobile.tests.widget"])).unwrap();
        let sha = if rev == "before" {
            "a".repeat(40)
        } else {
            "b".repeat(40)
        };
        let reason = "declared flutter_test but missing .dart_tool/package_config.json";
        // This simulated runner emits an explicit zero-count report, never a fabricated pass.
        let report = serde_json::to_vec(&serde_json::json!({
            "schema_version":1,"criterion":0,"candidate_sha":sha,"environment":"fixture",
            "verifier_version":"sim-1","executed":0,"passed":0,"failed":0,"reason":reason
        }))
        .unwrap();
        let artifact = dir.path().join(format!("{rev}.json"));
        std::fs::write(&artifact, &report).unwrap();
        let expected = Expected {
            criterion: 0,
            candidate_sha: &sha,
            environment: "fixture",
            verifier_version: "sim-1",
            digest: &format!("{:x}", Sha256::digest(&report)),
            artifact_ref: artifact.to_str().unwrap(),
        };
        let check = import_report(&expected, &std::fs::read(&artifact).unwrap()).unwrap();
        db.record_goal_check(&goal.id, goal.version, goal.revision, check)
            .unwrap();
        let snapshot = open_db(&path).goal_snapshot(&goal.id, None).unwrap();
        assert_eq!(snapshot.checks[0].outcome, Outcome::NotRun);
        assert_eq!(snapshot.checks[0].reason.as_deref(), Some(reason));
    }
}

mod repairs {
    use super::*;
    use airoom_core::db::goals::{repair::Terminal, repair_store::Event, GoalSnapshot};

    fn record(
        db: &WorkspaceDb,
        g: &GoalSnapshot,
        index: usize,
        outcome: Outcome,
        digest: &str,
    ) -> GoalSnapshot {
        let mut check = evidence(index, outcome);
        check.digest = digest.repeat(64);
        db.record_goal_check(&g.id, g.version, g.revision, check)
            .unwrap()
    }

    fn start() -> Event {
        Event::Start { budget: Some(2) }
    }
    fn begin(id: &str) -> Event {
        Event::Begin {
            attempt: id.into(),
            candidate: "b".repeat(40),
        }
    }
    fn verify(id: &str) -> Event {
        Event::Verify { attempt: id.into() }
    }

    #[test]
    fn only_current_persisted_failure_can_start_a_repair() {
        let dir = tempdir().unwrap();
        let db = open_db(&dir.path().join("workspace.db"));
        let mut g = db.create_goal(spec(&["compile", "runtime"])).unwrap();
        g.checks.push(evidence(0, Outcome::Failed));
        assert!(db.advance_repair(&g, 0, 0, start()).is_err());
        let failed = record(&db, &g, 0, Outcome::Failed, "c");
        assert!(db.advance_repair(&g, 0, 0, start()).is_err());
        assert!(db.advance_repair(&failed, 1, 0, start()).is_err());
        let passed = record(&db, &failed, 0, Outcome::Passed, "d");
        assert!(db.advance_repair(&passed, 0, 0, start()).is_err());
        assert!(db.repair_state(&g.id, 1, 0).unwrap().is_none());
    }

    #[test]
    fn pending_repair_survives_reopen_and_only_consumes_fresh_matching_checks() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("workspace.db");
        let db = open_db(&path);
        let g = db.create_goal(spec(&["compile", "runtime"])).unwrap();
        let g = record(&db, &g, 0, Outcome::Failed, "c");
        db.advance_repair(&g, 0, 0, start()).unwrap();
        assert!(db
            .advance_repair(
                &g,
                0,
                1,
                Event::Begin {
                    attempt: "bad".into(),
                    candidate: "short".into()
                }
            )
            .is_err());
        let pending = db.advance_repair(&g, 0, 1, begin("one")).unwrap();
        assert_eq!(pending.0, 2);
        drop(db);

        let db = open_db(&path);
        assert_eq!(db.repair_state(&g.id, 1, 0).unwrap(), Some(pending.clone()));
        assert!(db.advance_repair(&g, 0, 2, verify("one")).is_err());
        let g = record(&db, &g, 1, Outcome::Passed, "a");
        assert!(db.advance_repair(&g, 0, 2, verify("one")).is_err());
        let mut foreign = evidence(0, Outcome::Passed);
        foreign.candidate_sha = "e".repeat(40);
        let g = db.record_goal_check(&g.id, g.version, 1, foreign).unwrap();
        assert!(db.advance_repair(&g, 0, 2, verify("one")).is_err());
        let g = record(&db, &g, 0, Outcome::NotRun, "c");
        assert_eq!(db.advance_repair(&g, 0, 2, verify("one")).unwrap(), pending);
        let g = record(&db, &g, 0, Outcome::Passed, "d");
        assert!(db.advance_repair(&g, 0, 2, verify("expired")).is_err());
        let (seq, done) = db.advance_repair(&g, 0, 2, verify("one")).unwrap();
        assert_eq!(seq, 3);
        assert_eq!(done.rounds_used(), 1);
        assert_eq!(done.terminal(), Some(&Terminal::Accepted));
        assert_eq!(db.goal_snapshot(&g.id, None).unwrap(), g);
        assert!(db.advance_repair(&g, 0, seq, start()).is_err());
        let revised = db.revise_goal(&g.id, g.version, spec(&["new"])).unwrap();
        assert!(db.advance_repair(&g, 0, seq, begin("two")).is_err());
        assert!(db
            .repair_state(&g.id, revised.revision, 0)
            .unwrap()
            .is_none());
        assert_eq!(db.repair_state(&g.id, 1, 0).unwrap(), Some((seq, done)));
    }

    #[test]
    fn independent_connections_cannot_double_spend_or_reset_budget() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("workspace.db");
        let db = open_db(&path);
        let other = open_db(&path);
        let g = db.create_goal(spec(&["compile", "runtime"])).unwrap();
        let g = record(&db, &g, 0, Outcome::Failed, "c");
        let g = record(&db, &g, 1, Outcome::Failed, "e");
        db.advance_repair(&g, 0, 0, start()).unwrap();
        assert!(other.advance_repair(&g, 0, 0, start()).is_err());
        other.advance_repair(&g, 1, 0, start()).unwrap();
        other.advance_repair(&g, 1, 1, begin("alpha")).unwrap();
        db.advance_repair(&g, 0, 1, begin("one")).unwrap();
        assert!(other.advance_repair(&g, 0, 1, begin("two")).is_err());
        let g = record(&db, &g, 0, Outcome::Failed, "d");
        let (_, l) = other.advance_repair(&g, 0, 2, verify("one")).unwrap();
        assert_eq!(l.remaining(), 1);
        assert!(db.advance_repair(&g, 0, 2, verify("one")).is_err());
        let g = record(&other, &g, 1, Outcome::Failed, "E");
        let (_, l) = db.advance_repair(&g, 1, 2, verify("alpha")).unwrap();
        assert_eq!(l.terminal(), Some(&Terminal::RepeatedFailure));
        db.advance_repair(&g, 0, 3, begin("two")).unwrap();
        let g = record(&db, &g, 0, Outcome::Failed, "f");
        assert!(db.advance_repair(&g, 0, 4, verify("one")).is_err());
        db.advance_repair(&g, 0, 4, verify("two")).unwrap();
        drop(db);
        drop(other);
        let db = open_db(&path);
        let (seq, l) = db.repair_state(&g.id, 1, 0).unwrap().unwrap();
        assert_eq!(seq, 5);
        assert_eq!(l.remaining(), 0);
        assert_eq!(l.terminal(), Some(&Terminal::Exhausted));
        assert!(db.advance_repair(&g, 0, seq, begin("three")).is_err());
        assert!(db.advance_repair(&g, 0, 0, start()).is_err());
    }

    #[test]
    fn conflicting_checks_for_one_attempt_cannot_turn_failure_into_acceptance() {
        let dir = tempdir().unwrap();
        let db = open_db(&dir.path().join("workspace.db"));
        let g = db.create_goal(spec(&["runtime"])).unwrap();
        let g = record(&db, &g, 0, Outcome::Failed, "c");
        db.advance_repair(&g, 0, 0, start()).unwrap();
        let pending = db.advance_repair(&g, 0, 1, begin("one")).unwrap();
        let g = record(&db, &g, 0, Outcome::Failed, "c");
        let g = record(&db, &g, 0, Outcome::Passed, "d");
        assert!(db.advance_repair(&g, 0, 2, verify("one")).is_err());
        assert_eq!(db.repair_state(&g.id, 1, 0).unwrap(), Some(pending));
    }
}

#[path = "goals/decisions.rs"]
mod decisions;
#[path = "goals/planning.rs"]
mod planning;
#[path = "goals/residents.rs"]
mod residents;

#[path = "goals/startup.rs"]
mod startup;

#[path = "goals/commands.rs"]
mod commands;
#[path = "goals/authority.rs"]
mod authority;

#[cfg(unix)]
#[path = "goals/room_isolation.rs"]
mod room_isolation;
