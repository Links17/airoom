use super::*;
use serde_json::Value;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

async fn send(
    rt: Arc<AppRuntime>,
    ws: &str,
    token: Option<&'static str>,
    bearer: Option<&str>,
    body: Value,
) -> (u16, Value) {
    let (mut client, server) = tokio::io::duplex(64 * 1024);
    let cancel = CancellationToken::new();
    let task = tokio::spawn(handle_connection(
        server,
        rt,
        token,
        Some(ws.to_string()),
        Arc::new(|_| None),
        cancel.clone(),
    ));

    let payload = body.to_string();
    let auth = bearer
        .map(|b| format!("Authorization: Bearer {b}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "POST /api/workspaces/{ws}/goal_sync HTTP/1.1\r\n\
         Host: localhost\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         {auth}Connection: close\r\n\r\n{payload}",
        payload.len()
    );

    timeout(Duration::from_secs(2), client.write_all(req.as_bytes()))
        .await
        .expect("write timeout")
        .expect("write failed");

    let mut buf = Vec::new();
    timeout(Duration::from_secs(2), client.read_to_end(&mut buf))
        .await
        .expect("read timeout")
        .expect("read failed");

    cancel.cancel();
    task.await.unwrap().unwrap();

    let text = String::from_utf8(buf).expect("response utf8");
    let (head, body) = text.split_once("\r\n\r\n").expect("response headers");
    let status = head
        .lines()
        .next()
        .expect("status line")
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("status parse");
    let value = serde_json::from_str(body).unwrap();
    (status, value)
}

use crate::config::ConfigStore;
use crate::db::{
    goals::{
        decisions::{Answer, DecisionKey, Kind},
        GoalSnapshot, GoalSpec,
    },
    WorkspaceDb,
};
use crate::models::GlobalConfig;

fn fixture() -> (
    tempfile::TempDir,
    Arc<AppRuntime>,
    String,
    WorkspaceDb,
    GoalSnapshot,
) {
    let tmp = tempfile::tempdir().unwrap();
    let store = ConfigStore::with_global_dir(tmp.path().join("config")).unwrap();
    let root = tmp.path().join("workspace");
    std::fs::create_dir(&root).unwrap();
    let info = store.register_or_open_workspace(&root).unwrap();
    let path = ConfigStore::workspace_db_path(&info.path);
    let db = WorkspaceDb::open(&path, &GlobalConfig::default().agent_templates, 4, "en").unwrap();
    let goal = db
        .create_goal(GoalSpec {
            title: "sync".into(),
            baseline_commit: "b".repeat(40),
            allowed_scope: vec!["src".into()],
            delivery_boundary: "local".into(),
            criteria: vec!["build".into()],
        })
        .unwrap();
    let rt = Arc::new(AppRuntime::with_config_store(store).unwrap());
    (tmp, rt, info.id, db, goal)
}

fn read(after: Value) -> Value {
    json!({"op":"read","after":after})
}
fn append(goal: &GoalSnapshot) -> Value {
    json!({
        "op":"submit","command":{"goal":goal.id,"id":Uuid::new_v4(),"expected_version":goal.version,
            "expected_control":0,"change":{"kind":"append_context","text":"private context"}}
    })
}
fn desktop(rt: &AppRuntime, id: &str, body: Value) -> Value {
    rt.desktop_goal_sync(id, serde_json::from_value(body).unwrap())
        .unwrap()
}

#[tokio::test]
async fn bearer_read_is_scoped_and_request_cannot_grant_controls() {
    let (_tmp, rt, id, db, goal) = fixture();
    let token = Some("test-only");
    let cmd = append(&goal);
    assert_eq!(
        send(rt.clone(), &id, token, None, read(Value::Null))
            .await
            .0,
        401
    );
    assert_eq!(
        send(rt.clone(), &id, token, Some("other"), cmd.clone())
            .await
            .0,
        401
    );
    assert_eq!(
        send(rt.clone(), &id, token, token, cmd.clone()).await.0,
        403
    );
    let mut forged = cmd.clone();
    forged["can_control"] = json!(true);
    assert_eq!(send(rt.clone(), &id, token, token, forged).await.0, 400);
    assert_eq!(db.goal_snapshot(&goal.id, None).unwrap(), goal);
    let rights = access(&id, false, &format!("other, {id} "));
    assert!(rights == Access::Control);
    assert!(access(&id, false, &format!("{id}-other")) == Access::Observe);
    rt.client_goal_sync(&id, serde_json::from_value(cmd).unwrap(), rights)
        .unwrap();
    let (status, value) = send(rt, &id, token, token, read(Value::Null)).await;
    assert_eq!(status, 200);
    assert_eq!(value["can_control"], false);
    assert_eq!(value["goals"][0]["version"], 2);
    assert!(value["goals"][0]["spec"].is_null());
    assert!(!value.to_string().contains("private context"));
}

#[tokio::test]
async fn decision_generation_is_stable_across_reconnect_and_removed_on_answer() {
    let (_tmp, rt, id, db, goal) = fixture();
    let start = desktop(&rt, &id, read(Value::Null));
    let key = DecisionKey {
        criterion: 0,
        question: "Which view?".into(),
        scope: "UI".into(),
        authority: "user".into(),
        constraints: "local".into(),
        risk: "low".into(),
        kind: Kind::Ux,
    };
    let deadline = chrono::Utc::now().timestamp_millis() + 60_000;
    let ticket = db
        .request_decision_until(&goal, key.clone(), deadline)
        .unwrap();
    let one = desktop(&rt, &id, read(start["cursor"].clone()));
    let prompts = &one["goals"][0]["prompts"];
    assert_eq!(prompts.as_array().unwrap().len(), 1);
    assert_eq!(prompts[0]["expires_ms"], deadline);
    assert_eq!(prompts[0]["id"].as_str().unwrap().len(), 64);
    assert_eq!(
        desktop(&rt, &id, read(Value::Null))["goals"][0]["prompts"],
        *prompts
    );
    assert_eq!(
        desktop(&rt, &id, read(one["cursor"].clone()))["events"],
        json!([])
    );
    let (_, view) = send(
        rt.clone(),
        &id,
        Some("test"),
        Some("test"),
        read(Value::Null),
    )
    .await;
    assert_eq!(view["goals"][0]["prompts"], json!([]));
    db.answer_decision(&goal, &key, &ticket, Answer::Choice("compact".into()))
        .unwrap();
    let answered = desktop(&rt, &id, read(one["cursor"].clone()));
    assert_eq!(answered["goals"][0]["prompts"], json!([]));
    assert!(db.goal_attempts(&goal.id, 1).unwrap().is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn ssh_socket_and_desktop_share_receipts_and_replay_after_sse_wakeup() {
    let (_tmp, rt, id, db, goal) = fixture();
    let host = rt
        .acquire_goal_host(&id, crate::db::goals::authority::HostKind::Headless)
        .unwrap();
    let start = desktop(&rt, &id, read(Value::Null));
    assert_eq!(start["authority"], "headless");
    let (mut client, server) = tokio::io::duplex(8192);
    let cancel = CancellationToken::new();
    let task = tokio::spawn(handle_connection(
        server,
        rt.clone(),
        Some("test"),
        None,
        Arc::new(|_| None),
        cancel.clone(),
    ));
    client
        .write_all(
            b"GET /api/events HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer test\r\n\r\n",
        )
        .await
        .unwrap();
    let mut reader = BufReader::new(client);
    let mut line = String::new();
    timeout(Duration::from_secs(3), async {
        loop {
            line.clear();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            if line.starts_with(": connected") {
                break;
            }
        }
    })
    .await
    .unwrap();
    let cmd = append(&goal);
    let (status, ack) = send(rt.clone(), &id, None, None, cmd.clone()).await;
    assert_eq!(status, 200);
    assert_eq!(desktop(&rt, &id, cmd), ack);
    timeout(Duration::from_secs(3), async {
        loop {
            line.clear();
            assert!(reader.read_line(&mut line).await.unwrap() > 0);
            if let Some(data) = line.strip_prefix("data: ") {
                assert_eq!(
                    serde_json::from_str::<Value>(data).unwrap(),
                    json!({"type":"goals_changed","workspace_id":id})
                );
                break;
            }
        }
    })
    .await
    .unwrap();
    cancel.cancel();
    task.await.unwrap().unwrap();
    let request = read(start["cursor"].clone());
    let local = desktop(&rt, &id, request.clone());
    let (status, ssh) = send(rt.clone(), &id, None, None, request.clone()).await;
    let (_, browser) = send(rt, &id, Some("test"), Some("test"), request).await;
    assert_eq!(status, 200);
    assert_eq!(ssh["goals"], local["goals"]);
    assert_eq!(ssh["goals"][0]["context"], json!(["private context"]));
    for frame in [local, ssh, browser] {
        assert_eq!(frame["cursor"], ack["cursor"]);
        assert_eq!(frame["events"].as_array().unwrap().len(), 1);
        assert_eq!(frame["goals"][0]["version"], 2);
        assert_eq!(frame["authority"], "headless");
        assert!(!frame.to_string().contains("instance"));
    }
    assert!(db.goal_attempts(&goal.id, 1).unwrap().is_empty());
    drop(host);
}

/// The resident integration test takes its cursor mid-run, disconnects and
/// accepts two workers before this read. Compare the public projection only.
pub(crate) async fn assert_transport_replay(
    runtime: AppRuntime,
    id: &str,
    after: crate::db::goals::commands::Cursor,
) {
    let rt = Arc::new(runtime);
    let request = read(json!(after));
    let snapshot = desktop(&rt, id, read(Value::Null));
    let native = desktop(&rt, id, request.clone());
    assert_eq!(native["reset"], false);
    assert_eq!(native["goals"], snapshot["goals"]);
    assert_eq!(native["goals"].as_array().unwrap().len(), 2);
    assert!(native["events"].as_array().unwrap().len() > 2);
    let mut channels = vec![Some("test")];
    if cfg!(unix) {
        channels.push(None)
    }
    for channel in channels {
        let (status, frame) = send(rt.clone(), id, channel, channel, request.clone()).await;
        assert_eq!(status, 200);
        assert_eq!(frame["cursor"], snapshot["cursor"]);
        assert_eq!(frame["events"], native["events"]);
        assert_eq!(frame["authority"], "headless");
        let goals = frame["goals"].as_array().unwrap();
        assert_eq!(goals.len(), 2);
        for (index, g) in goals.iter().enumerate() {
            assert_eq!(g["stage"], "settled");
            for field in [
                "id",
                "version",
                "revision",
                "control",
                "control_version",
                "stage",
            ] {
                assert_eq!(g[field], snapshot["goals"][index][field]);
            }
        }
        let (_, quiet) = send(
            rt.clone(),
            id,
            channel,
            channel,
            read(frame["cursor"].clone()),
        )
        .await;
        assert_eq!(quiet["events"], json!([]));
        assert_eq!(quiet["goals"], json!([]));
    }
}

pub(crate) async fn assert_room_replay(
    runtime: AppRuntime,
    workspace: &str,
    room: &str,
    goal: &str,
    source: &str,
    expected: &Value,
) {
    let rt = Arc::new(runtime);
    let body = json!({"op":"room_progress","room":room,"goal":goal,"source":source});
    assert_eq!(desktop(&rt, workspace, body.clone()), *expected);
    let web = access(workspace, false, workspace);
    assert_eq!(
        rt.client_goal_sync(
            workspace,
            serde_json::from_value(body.clone()).unwrap(),
            web
        )
        .unwrap(),
        *expected
    );
    let token = Some("test-only");
    assert_eq!(
        send(rt.clone(), workspace, token, token, body.clone())
            .await
            .0,
        403
    );
    for field in ["member", "actor", "can_request", "now_ms"] {
        let mut altered = body.clone();
        altered[field] = json!(true);
        assert_eq!(
            send(rt.clone(), workspace, token, token, altered).await.0,
            400
        );
    }
    if cfg!(unix) {
        let (status, response) = send(rt, workspace, None, None, body).await;
        assert_eq!(status, 200);
        assert_eq!(response, *expected);
    }
}
