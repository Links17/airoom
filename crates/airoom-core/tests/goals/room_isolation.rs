//! Two live DM turns and a pending goal decision share a temporary workspace.
//! The local script speaks the stream protocol without invoking a model.
use super::*;
use airoom_core::{
    config::ConfigStore,
    db::goals::decisions::{DecisionKey, Kind},
    models::{RuntimeEvent, UpsertAgentInput},
    runtime::{goal_client::Request, AppRuntime},
};
use std::{fs, os::unix::fs::PermissionsExt};
use tokio::time::{timeout, Duration};

const PROVIDER: &str = r#"#!/usr/bin/env python3
import json, pathlib, sys, time
prompt = json.loads(sys.stdin.readline())["message"]["content"]
if "ASK_FIXTURE" in prompt:
    print(json.dumps({"type":"control_request","request_id":"fixture","request":{
        "subtype":"can_use_tool","tool_name":"FixtureOnly","input":{}}}), flush=True)
    response = json.loads(sys.stdin.readline())["response"]
    if response["request_id"] != "fixture" or response["response"]["behavior"] != "deny":
        sys.exit(1)
    reply = "fixture denied"
elif "RESUME_A" in prompt:
    reply = "room A recovered"
else:
    print(json.dumps({"type":"stream_event","event":{"type":"content_block_delta",
          "delta":{"type":"text_delta","text":"stream started"}}}), flush=True)
    gate = pathlib.Path(__file__).with_name("release-b")
    end = time.monotonic() + 30
    while "KEEP_B" not in prompt or not gate.exists():
        if time.monotonic() >= end:
            sys.exit(1)
        time.sleep(0.02)
    reply = "room B finished"
print(json.dumps({"type":"result","subtype":"success","is_error":False,"result":reply}), flush=True)
"#;

async fn wait_for(
    rt: &AppRuntime,
    action: impl AsyncFnOnce(),
    matches: impl Fn(&RuntimeEvent) -> bool,
) {
    let mut events = rt.subscribe();
    timeout(Duration::from_secs(10), async {
        action().await;
        loop {
            let event = events.recv().await.unwrap();
            if let RuntimeEvent::Error { message, .. } = &event {
                panic!("{message}");
            }
            if matches(&event) {
                break;
            }
        }
    })
    .await
    .expect("expected room event");
}

fn fixture() -> (tempfile::TempDir, AppRuntime, String, WorkspaceDb) {
    let dir = tempdir().unwrap();
    let root = dir.path().join("workspace");
    fs::create_dir(&root).unwrap();
    let provider = dir.path().join("provider.py");
    fs::write(&provider, PROVIDER).unwrap();
    fs::set_permissions(&provider, fs::Permissions::from_mode(0o700)).unwrap();
    let store = ConfigStore::with_global_dir(dir.path().join("config")).unwrap();
    let rt = AppRuntime::with_config_store(store).unwrap();
    let mut cfg = rt.get_global_config().unwrap();
    cfg.providers
        .iter_mut()
        .find(|p| p.id == "claude-cli")
        .unwrap()
        .base_url = provider.to_str().unwrap().into();
    rt.save_global_config(cfg).unwrap();
    let workspace = rt.open_workspace(&root).unwrap().workspace;

    let db = open_db(&ConfigStore::workspace_db_path(&workspace.path));
    (dir, rt, workspace.id, db)
}

fn room(rt: &AppRuntime, id: &str, name: &str) -> String {
    rt.upsert_agent(
        id,
        UpsertAgentInput {
            id: None,
            name: name.into(),
            role: "Tester".into(),
            avatar: "T".into(),
            color: "#f97316".into(),
            system_prompt: "local fixture".into(),
            skill_ids: vec![],
            provider_id: "claude-cli".into(),
            model: "fixture".into(),
            extra_cli_args: String::new(),
            reasoning_effort: String::new(),
            can_use_fs: false,
            can_use_shell: false,
            can_use_serial: false,
            require_approval_for_write: true,
        },
    )
    .unwrap()
    .dm_room_id
}

#[tokio::test]
async fn progress_reads_and_replacing_one_turn_leave_the_other_room_running() {
    let (dir, rt, workspace, db) = fixture();
    let id = &workspace;
    let a = room(&rt, id, "Alpha");
    let b = room(&rt, id, "Beta");
    assert_ne!(a, b);
    let goal = db.create_goal(spec(&["layout"])).unwrap();
    db.request_decision(
        &goal,
        DecisionKey {
            criterion: 0,
            question: "Choose layout?".into(),
            scope: "screen".into(),
            risk: "low".into(),
            authority: "user".into(),
            constraints: "offline".into(),
            kind: Kind::Business,
        },
    )
    .unwrap();
    let before = db.goal_snapshot(&goal.id, None).unwrap();
    let sync = || {
        rt.desktop_goal_sync(id, Request::Read { after: None })
            .unwrap()
    };
    let initial = sync();
    assert_eq!(
        initial["goals"][0]["prompts"][0]["question"],
        "Choose layout?"
    );
    assert!(initial["goals"][0]["stage"].is_null());

    let trace = |room: &str| {
        rt.get_workspace_activity(id)
            .unwrap()
            .agent_activity
            .into_iter()
            .find(|a| a.room_id == room && a.status == "thinking")
            .map(|a| a.trace_id)
    };
    let start = async |room: &str, text: &str| {
        wait_for(
            &rt,
            async || {
                rt.send_message(id, room, text, None).await.unwrap();
            },
            |e| matches!(e, RuntimeEvent::MessageDelta { room_id, .. } if room_id == room),
        )
        .await;
        trace(room).unwrap()
    };
    let left = start(&a, "HOLD_A").await;
    let right = start(&b, "KEEP_B").await;
    for _ in 0..3 {
        let progress = rt.goal_progress(id).unwrap();
        assert_eq!(progress.len(), 1);
        assert_eq!(progress[0].goal_id, goal.id);
        let frame = sync();
        assert_eq!(frame["cursor"], initial["cursor"]);
        assert_eq!(frame["goals"], initial["goals"]);
        assert_eq!(db.goal_snapshot(&goal.id, None).unwrap(), before);
        assert_eq!(trace(&a).as_ref(), Some(&left));
        assert_eq!(trace(&b).as_ref(), Some(&right));
    }

    let replacement = start(&a, "REPLACE_A").await;
    assert_ne!(replacement, left);
    assert_eq!(trace(&b).as_ref(), Some(&right));
    wait_for(
        &rt,
        async || {
            assert!(rt.cancel_room(id, &a).unwrap());
        },
        |e| {
            matches!(e, RuntimeEvent::AgentStatusChanged { trace_id, status, .. }
            if trace_id == &replacement && status == "idle")
        },
    )
    .await;
    assert_eq!(trace(&a), None);
    assert_eq!(trace(&b).as_ref(), Some(&right));
    wait_for(
        &rt,
        async || {
            fs::write(dir.path().join("release-b"), "go").unwrap();
        },
        |e| {
            matches!(e, RuntimeEvent::MessageCompleted { message, .. }
            if message.room_id == b && message.content.contains("room B finished"))
        },
    )
    .await;
    wait_for(
        &rt,
        async || {
            rt.send_message(id, &a, "RESUME_A", None).await.unwrap();
        },
        |e| {
            matches!(e, RuntimeEvent::MessageCompleted { message, .. }
            if message.room_id == a && message.content.contains("room A recovered"))
        },
    )
    .await;
    assert_eq!(sync()["goals"], initial["goals"]);
}

fn connection(dir: &tempfile::TempDir) -> Connection {
    let root = dir.path().join("workspace");
    Connection::open_with_flags(
        ConfigStore::workspace_db_path(&root.to_string_lossy()),
        OpenFlags::SQLITE_OPEN_READ_WRITE,
    )
    .unwrap()
}

#[tokio::test]
async fn rejected_tool_stays_denied_after_late_resolution() {
    let (dir, rt, id, db) = fixture();
    let a = room(&rt, &id, "Alpha");
    wait_for(
        &rt,
        async || {
            rt.send_message(&id, &a, "ASK_FIXTURE", None).await.unwrap();
        },
        |e| {
            matches!(e, RuntimeEvent::ApprovalRequested { approval }
            if approval.room_id == a && approval.tool_name == "FixtureOnly")
        },
    )
    .await;
    let requests = db.list_pending_approvals().unwrap();
    assert_eq!(requests.len(), 1);
    let pending = &requests[0].id;
    let conn = connection(&dir);
    conn.execute_batch(
        "CREATE TRIGGER skip_answer BEFORE UPDATE ON approvals BEGIN SELECT RAISE(IGNORE); END;",
    )
    .unwrap();
    // A failed save must leave the original interaction available for retry.
    assert!(rt.resolve_approval(&id, pending, true).is_err());
    assert!(rt.goal_progress(&id).unwrap().is_empty());
    rt.desktop_goal_sync(&id, Request::Read { after: None })
        .unwrap();
    assert_eq!(&db.list_pending_approvals().unwrap()[0].id, pending);
    conn.execute_batch("DROP TRIGGER skip_answer").unwrap();
    wait_for(
        &rt,
        async || {
            rt.resolve_approval(&id, pending, false).unwrap();
        },
        |e| {
            matches!(e, RuntimeEvent::MessageCompleted { message, .. }
            if message.room_id == a && message.content.contains("fixture denied"))
        },
    )
    .await;
    assert!(rt.resolve_approval(&id, pending, true).is_err());
    assert!(db.list_pending_approvals().unwrap().is_empty());
    let status: String = connection(&dir)
        .query_row(
            "SELECT status FROM approvals WHERE id = ?1",
            [pending],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "rejected");
}

#[tokio::test]
async fn unrecorded_tool_request_is_denied_without_prompting() {
    let (dir, rt, id, db) = fixture();
    let a = room(&rt, &id, "Alpha");
    connection(&dir).execute_batch(
        "CREATE TRIGGER skip_prompt BEFORE INSERT ON approvals BEGIN SELECT RAISE(IGNORE); END;"
    ).unwrap();
    let mut events = rt.subscribe();
    timeout(Duration::from_secs(10), async {
        rt.send_message(&id, &a, "ASK_FIXTURE", None).await.unwrap();
        let mut reported = false;
        loop {
            match events.recv().await.unwrap() {
                RuntimeEvent::ApprovalRequested { .. } => {
                    panic!("prompt sent without a saved request")
                }
                RuntimeEvent::Error { room_id, .. } if room_id.as_deref() == Some(&a) => {
                    reported = true
                }
                RuntimeEvent::MessageCompleted { message, .. }
                    if message.room_id == a && message.content.contains("fixture denied") =>
                {
                    break
                }
                _ => {}
            }
        }
        assert!(reported);
    })
    .await
    .unwrap();
    assert!(db.list_pending_approvals().unwrap().is_empty());
}
