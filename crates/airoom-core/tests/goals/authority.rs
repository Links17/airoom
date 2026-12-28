use super::*;
use airoom_core::db::goals::GoalSnapshot;
use airoom_core::execution::{
    self, Attempt, Failure, Observation, Operation, Policy, Probe, Reply, Route, Routes,
    TextTransport,
};
use tokio_util::sync::CancellationToken;

struct WaitForExit;
#[async_trait::async_trait]
impl TextTransport for WaitForExit {
    async fn probe(&self, _: Probe<'_>, _: &CancellationToken) -> Result<Observation, Failure> {
        std::future::pending().await
    }
    async fn generate(
        &self,
        _: &Attempt,
        _: &str,
        _: &CancellationToken,
    ) -> Result<Reply, Failure> {
        panic!("no provider calls in this test")
    }
}

fn policy(version: u64) -> Policy {
    let route = |model: &str| Route {
        provider: "fixture".into(),
        model: model.into(),
        profile: "team".into(),
    };
    Policy::new(
        "fixture-project".into(),
        version,
        Routes {
            plan: route("planner"),
            architecture: route("architect"),
            implement: route(&format!("worker-{version}")),
            critique: route("critique"),
            review: route("review"),
        },
    )
    .unwrap()
}

fn attempt(goal: &GoalSnapshot, version: u64) -> Attempt {
    policy(version)
        .pin_goal(
            goal,
            "fixture-project",
            Operation::Implement,
            Operation::Implement,
        )
        .unwrap()
}

use airoom_core::db::goals::authority::{HostKind, Status};
use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus};
use std::thread;
use std::time::{Duration, Instant};

const DB_ENV: &str = "AIROOM_AUTHORITY_DB";
const READY_ENV: &str = "AIROOM_AUTHORITY_READY";
const RELEASE_ENV: &str = "AIROOM_AUTHORITY_RELEASE";

fn wait_file(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    path.exists()
}

fn wait_exit(child: &mut Child, timeout: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(status) = child.try_wait().expect("try_wait") {
            return Some(status);
        }
        thread::sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

#[tokio::test]
#[ignore = "invoked directly by two_process_authority"]
async fn crash_child() {
    if env::var_os(DB_ENV).is_none() {
        return;
    }
    let db_path = PathBuf::from(env::var(DB_ENV).unwrap());
    let ready = PathBuf::from(env::var(READY_ENV).unwrap());
    let release = PathBuf::from(env::var(RELEASE_ENV).unwrap());
    let db = open_db(&db_path);
    let host = db
        .acquire_goal_host(HostKind::Headless)
        .expect("child acquire");
    let goal = host.list_goals().unwrap().pop().unwrap();
    let cancel = CancellationToken::new();
    let mut pending = Box::pin(execution::run_recorded(
        &host,
        &goal,
        &WaitForExit,
        attempt(&goal, 1),
        "test",
        &cancel,
    ));
    assert!(futures::poll!(&mut pending).is_pending());
    fs::write(&ready, b"ready").expect("ready");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !release.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert!(release.exists(), "parent release timed out");
    std::process::exit(0);
}

#[tokio::test]
async fn two_process_authority() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("airoom.sqlite3");
    let ready = dir.path().join("ready");
    let release = dir.path().join("release");
    let db = open_db(&db_path);

    let goal = db.create_goal(spec(&["interrupted"])).unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .arg("--ignored")
        .arg("--exact")
        .arg("authority::crash_child")
        .arg("--nocapture")
        .env(DB_ENV, &db_path)
        .env(READY_ENV, &ready)
        .env(RELEASE_ENV, &release)
        .spawn()
        .unwrap();

    assert!(
        wait_file(&ready, Duration::from_secs(10)),
        "child handshake timeout"
    );
    let stamp = match db.goal_authority().unwrap() {
        Status::Active(s) => s,
        _ => panic!("expected active"),
    };
    assert!(
        db.acquire_goal_host(HostKind::Embedded).is_err(),
        "competing acquire succeeded"
    );
    assert!(
        db.reconcile_goal_host(stamp).is_err(),
        "reconciled live host"
    );

    let live = db.goal_frame(None).unwrap();
    assert_eq!(live.authority, Status::Active(stamp));
    assert_eq!(db.goal_attempts(&goal.id, 1).unwrap().len(), 1);
    fs::write(&release, b"release").unwrap();
    let exit = wait_exit(&mut child, Duration::from_secs(10)).expect("child exit timeout");
    assert!(exit.success(), "child failed");

    match db.goal_authority().unwrap() {
        Status::Unconfirmed(s) => assert_eq!(s, stamp),
        _ => panic!("expected unconfirmed"),
    }
    assert!(
        db.acquire_goal_host(HostKind::Embedded).is_err(),
        "stole unconfirmed host"
    );

    let lost = db.goal_frame(Some(&live.cursor)).unwrap();
    assert_eq!(lost.authority, Status::Unconfirmed(stamp));
    assert!(lost.events.is_empty());
    let mut wrong = stamp;
    wrong.generation += 1;
    assert!(
        db.reconcile_goal_host(wrong).is_err(),
        "accepted wrong stamp"
    );
    db.reconcile_goal_host(stamp).expect("exact reconcile");

    let next = db
        .acquire_goal_host(HostKind::Embedded)
        .expect("next acquire");
    assert!(next.reconcile_goal_host(stamp).is_err());
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(execution::run_recorded(
        &next,
        &goal,
        &WaitForExit,
        attempt(&goal, 2),
        "test",
        &cancel
    )
    .await
    .is_err());
    assert_eq!(next.goal_attempts(&goal.id, 1).unwrap().len(), 1);
    let other = next.create_goal(spec(&["unrelated"])).unwrap();
    let result = execution::run_recorded(
        &next,
        &other,
        &WaitForExit,
        attempt(&other, 1),
        "test",
        &cancel,
    )
    .await
    .unwrap();
    assert_eq!(result.text(), Err(Failure::Cancelled));
    match next.goal_authority().unwrap() {
        Status::Active(s) => assert!(s.generation > stamp.generation),
        _ => panic!("expected next active"),
    }
}

#[test]
fn simultaneous_host_claims_have_one_winner_and_clean_release() {
    use std::sync::{Arc, Barrier};
    let dir = tempdir().unwrap();
    let path = dir.path().join("race.db");
    let observer = open_db(&path);
    let barrier = Arc::new(Barrier::new(2));
    let start = |kind| {
        let db = open_db(&path);
        let gate = barrier.clone();
        thread::spawn(move || {
            gate.wait();
            db.acquire_goal_host(kind).ok()
        })
    };
    let embedded = start(HostKind::Embedded);
    let headless = start(HostKind::Headless);
    let holders = [embedded.join().unwrap(), headless.join().unwrap()];
    assert_eq!(holders.iter().flatten().count(), 1);
    assert!(matches!(
        observer.goal_authority().unwrap(),
        Status::Active(_)
    ));
    drop(holders);
    assert_eq!(observer.goal_authority().unwrap(), Status::Available);
}

#[cfg(unix)]
#[test]
fn missing_or_substituted_sidecar_cannot_authorize_takeover() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("host.db");
    let db = open_db(&path);
    let host = db.acquire_goal_host(HostKind::Embedded).unwrap();
    let Status::Active(stamp) = host.goal_authority().unwrap() else {
        panic!("host unavailable")
    };
    let marker = dir
        .path()
        .join(format!("host.db.goals-{}.lock", stamp.instance));
    let moved = dir.path().join("moved");
    fs::rename(&marker, &moved).unwrap();
    assert_eq!(db.goal_authority().unwrap(), Status::Unconfirmed(stamp));
    assert!(db.reconcile_goal_host(stamp).is_err());
    fs::write(&marker, [0u8; 16]).unwrap();
    assert!(db.reconcile_goal_host(stamp).is_err());
    assert!(db.acquire_goal_host(HostKind::Headless).is_err());
    fs::rename(&moved, &marker).unwrap();
    assert_eq!(db.goal_authority().unwrap(), Status::Active(stamp));
    drop(host);
    assert!(!marker.exists());
}
