#![cfg(unix)]

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(home: &Path) -> Server {
    Server(
        Command::new(env!("CARGO_BIN_EXE_airoom-server"))
            .env("HOME", home)
            .current_dir(home)
            .arg("ssh-serve")
            .spawn()
            .unwrap(),
    )
}

fn request(socket: &Path, path: &str, body: Option<Value>) -> Value {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let method = if body.is_some() { "POST" } else { "GET" };
    let data = body.map(|v| v.to_string()).unwrap_or_default();
    write!(
        stream,
        "{method} /api/{path} HTTP/1.1\r\nContent-Length: {}\r\n\r\n{data}",
        data.len()
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200"));
    serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap()
}

fn wait_until(mut ready: impl FnMut() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(start.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
fn private_service_reuses_one_runtime_and_recovers_after_an_unclean_exit() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".airoom/ssh");
    let socket = dir.join("server.sock");
    let project = home.path().join("project with spaces");
    std::fs::create_dir(&project).unwrap();
    let first = start(home.path());
    wait_until(|| UnixStream::connect(&socket).is_ok());
    for path in [&dir, &socket] {
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o077, 0);
    }
    assert_eq!(
        request(&socket, "ssh/info", None)["version"],
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(request(&socket, "workspaces", None), json!([]));
    let opened = request(&socket, "workspaces/open", Some(json!({"path": project})));
    assert_eq!(opened["workspace"]["name"], "project with spaces");
    let mut duplicate = start(home.path());
    wait_until(|| duplicate.0.try_wait().unwrap().is_some());
    assert!(duplicate.0.wait().unwrap().success());
    assert_eq!(
        request(&socket, "workspaces", None)[0]["id"],
        opened["workspace"]["id"]
    );
    drop(first);
    let _restarted = start(home.path());
    wait_until(|| UnixStream::connect(&socket).is_ok());
    assert_eq!(
        request(&socket, "workspaces", None)[0]["id"],
        opened["workspace"]["id"]
    );
}

#[test]
fn goal_receipt_and_replay_survive_ssh_service_restart() {
    use airoom_core::config::ConfigStore;
    use airoom_core::db::{goals::GoalSpec, WorkspaceDb};
    use airoom_core::models::GlobalConfig;

    let home = tempfile::tempdir().unwrap();
    let socket = home.path().join(".airoom/ssh/server.sock");
    let project = home.path().join("goal fixture");
    std::fs::create_dir(&project).unwrap();
    let first = start(home.path());
    wait_until(|| UnixStream::connect(&socket).is_ok());
    let opened = request(&socket, "workspaces/open", Some(json!({"path": project})));
    let workspace = &opened["workspace"];
    let id = workspace["id"].as_str().unwrap();
    let path = ConfigStore::workspace_db_path(workspace["path"].as_str().unwrap());
    let db = WorkspaceDb::open(&path, &GlobalConfig::default().agent_templates, 4, "en").unwrap();
    let goal = db
        .create_goal(GoalSpec {
            title: "private socket".into(),
            baseline_commit: "a".repeat(40),
            allowed_scope: vec!["src".into()],
            delivery_boundary: "local".into(),
            criteria: vec!["compile".into()],
        })
        .unwrap();
    let endpoint = format!("workspaces/{id}/goal_sync");
    let initial = request(&socket, &endpoint, Some(json!({"op":"read"})));
    assert_eq!(initial["can_control"], true);
    let command = json!({"op":"submit","command":{
        "id":"fc22c180-76b6-42e4-bc18-90f75921d9f7", "goal":goal.id,
        "expected_version":1,"expected_control":0,
        "change":{"kind":"append_context","text":"record only once"}
    }});
    let receipt = request(&socket, &endpoint, Some(command.clone()));
    drop(first);
    let _restart = start(home.path());
    wait_until(|| UnixStream::connect(&socket).is_ok());
    assert_eq!(request(&socket, &endpoint, Some(command)), receipt);
    let after = request(
        &socket,
        &endpoint,
        Some(json!({"op":"read","after":initial["cursor"]})),
    );
    assert_eq!(after["cursor"], receipt["cursor"]);
    assert_eq!(after["reset"], false);
    assert_eq!(after["events"].as_array().unwrap().len(), 1);
    assert_eq!(after["goals"][0]["context"], json!(["record only once"]));
    assert!(db.goal_attempts(&goal.id, 1).unwrap().is_empty());
}
