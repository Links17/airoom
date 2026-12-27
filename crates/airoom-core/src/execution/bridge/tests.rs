use super::CliBridge;
use crate::execution::Failure;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::tempdir;
use tokio_util::sync::CancellationToken;

const FIXTURE: &str = r#"#!/bin/sh
D=${0%/*}
phase="$1"
read -r line
seen=0
case "$line" in *PRIVATE_PROJECT*) seen=1;; esac
printf '%s' "$seen" > "$D/seen-$phase"
read -r mode < "$D/mode"
if [ "$phase" = probe ]; then
 if [ "$mode" = auth ]; then
  printf '{"version":1,"phase":"probe","trace":"%s","status":"authentication"}\n' "$2"
 elif [ "$mode" = tools ]; then
  printf '{"version":1,"phase":"probe","trace":"%s","status":"ok","route":{"provider":"fixture","model":"v1","profile":"default"},"tools":["fixture_tool"],"mcp":false,"simulated":false}\n' "$2"
 else
  printf '{"version":1,"phase":"probe","trace":"%s","status":"ok","route":{"provider":"fixture","model":"v1","profile":"default"},"tools":[],"mcp":false,"simulated":false}\n' "$2"
 fi
else
 printf '{"version":1,"phase":"generate","trace":"%s","status":"ok","route":{"provider":"fixture","model":"v1","profile":"default"},"tools":[],"mcp":false,"simulated":false,"text":"answer","usage":{"total_tokens":9}}\n' "$2"
fi
"#;

fn test_policy() -> crate::execution::Policy {
    use crate::execution::{Policy, Route, Routes};
    let route = |name: &str| Route {
        provider: "fixture".into(),
        model: name.into(),
        profile: "default".into(),
    };
    let policy = Policy::new(
        "PRIVATE_PROJECT".into(),
        1,
        Routes {
            plan: route("plan"),
            architecture: route("architecture"),
            implement: route("v1"),
            critique: route("critique"),
            review: route("review"),
        },
    )
    .unwrap();
    policy
}

fn test_attempt() -> crate::execution::Attempt {
    use crate::execution::Operation;
    test_policy()
        .pin(
            "PRIVATE_PROJECT",
            Operation::Implement,
            Operation::Implement,
        )
        .unwrap()
}

fn fixture(mode: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let script = dir.path().join("fixture.sh");
    fs::write(&script, FIXTURE).unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(dir.path().join("mode"), format!("{}\n", mode)).unwrap();
    (dir, script)
}

fn bridge(script: &Path) -> CliBridge {
    CliBridge::new(script, Duration::from_secs(3)).unwrap()
}

#[tokio::test]
async fn authentication_failure() {
    let (dir, script) = fixture("auth");
    let receipt = bridge(&script)
        .execute(test_attempt(), "PRIVATE_PROJECT", &CancellationToken::new())
        .await;
    assert!(matches!(receipt.text(), Err(Failure::Authentication)));
    assert_eq!(
        fs::read_to_string(dir.path().join("seen-probe")).unwrap(),
        "0"
    );
    assert!(!dir.path().join("seen-generate").exists());
}

#[tokio::test]
async fn tools_are_rejected() {
    let (dir, script) = fixture("tools");
    let receipt = bridge(&script)
        .execute(test_attempt(), "PRIVATE_PROJECT", &CancellationToken::new())
        .await;
    assert!(matches!(receipt.text(), Err(Failure::UnexpectedTools)));
    assert_eq!(
        fs::read_to_string(dir.path().join("seen-probe")).unwrap(),
        "0"
    );
    assert!(!dir.path().join("seen-generate").exists());
}

#[tokio::test]
async fn successful_generation_hides_project_from_probe() {
    let (dir, script) = fixture("success");
    let receipt = bridge(&script)
        .execute(test_attempt(), "PRIVATE_PROJECT", &CancellationToken::new())
        .await;
    assert_eq!(receipt.text().unwrap(), "answer");
    assert_eq!(receipt.usage().unwrap().total_tokens, 9);
    assert_eq!(
        fs::read_to_string(dir.path().join("seen-probe")).unwrap(),
        "0"
    );
    assert_eq!(
        fs::read_to_string(dir.path().join("seen-generate")).unwrap(),
        "1"
    );
}
#[tokio::test]
async fn rejects_stale_trace_id() {
    let (dir, script) = fixture("success");
    let source = fs::read_to_string(&script).unwrap().replace(
        r#""phase":"probe","trace":"%s","status":"ok""#,
        r#""phase":"probe","trace":"stale","status":"ok""#,
    );
    assert!(source.contains(r#""trace":"stale""#));
    fs::write(&script, source).unwrap();
    let receipt = bridge(&script)
        .execute(test_attempt(), "PRIVATE_PROJECT", &CancellationToken::new())
        .await;
    assert!(matches!(receipt.text(), Err(Failure::InvalidResponse)));
    assert!(!dir.path().join("seen-generate").exists());
}

#[tokio::test]
async fn rejects_missing_mcp_field() {
    let (dir, script) = fixture("success");
    let source = fs::read_to_string(&script).unwrap().replace(
        r#""tools":[],"mcp":false,"simulated":false}"#,
        r#""tools":[],"simulated":false}"#,
    );
    assert!(source.contains(r#""tools":[],"simulated":false}"#));
    fs::write(&script, source).unwrap();
    let receipt = bridge(&script)
        .execute(test_attempt(), "PRIVATE_PROJECT", &CancellationToken::new())
        .await;
    assert!(matches!(receipt.text(), Err(Failure::InvalidResponse)));
    assert!(!dir.path().join("seen-generate").exists());
}

#[tokio::test]
async fn rejects_program_changed_after_bridge_construction() {
    let (dir, script) = fixture("success");
    let cli = bridge(&script);
    let source = fs::read_to_string(&script)
        .unwrap()
        .replace(r#""text":"answer""#, r#""text":"changed""#);
    assert!(source.contains(r#""text":"changed""#));
    fs::write(&script, source).unwrap();
    let receipt = cli
        .execute(test_attempt(), "PRIVATE_PROJECT", &CancellationToken::new())
        .await;
    assert!(matches!(receipt.text(), Err(Failure::Unauthorized)));
    assert!(!dir.path().join("seen-generate").exists());
}

#[tokio::test]
async fn changed_profile_on_the_real_call_discards_the_answer() {
    let (dir, script) = fixture("success");
    let (probe, generate) = FIXTURE.rsplit_once("\nelse\n").unwrap();
    let switched = generate.replace(r#""profile":"default""#, r#""profile":"other""#);
    fs::write(&script, format!("{probe}\nelse\n{switched}")).unwrap();
    let receipt = bridge(&script)
        .execute(test_attempt(), "PRIVATE_PROJECT", &CancellationToken::new())
        .await;
    assert_eq!(receipt.text(), Err(Failure::RouteMismatch));
    assert_eq!(receipt.probed_route().unwrap().profile, "default");
    assert_eq!(receipt.observed_route().unwrap().profile, "other");
    assert_eq!(receipt.usage().unwrap().total_tokens, 9);
    assert!(dir.path().join("seen-generate").exists());
}

#[tokio::test]
async fn protocol_failure_never_includes_process_output() {
    let (dir, script) = fixture("success");
    fs::write(&script,"#!/bin/sh\nread -r line\nprintf 'fixture-private-diagnostic' >&2\nprintf 'invalid fixture-private-output'\n").unwrap();
    let receipt = bridge(&script)
        .execute(test_attempt(), "PRIVATE_PROJECT", &CancellationToken::new())
        .await;
    let failure = receipt.text().unwrap_err();
    assert_eq!(failure, Failure::InvalidResponse);
    assert!(!failure.diagnostic().contains("fixture-private"));
    assert!(!dir.path().join("seen-generate").exists());
}

#[tokio::test]
async fn cancellation_stops_a_waiting_child() {
    let (dir, script) = fixture("success");
    // Replace the fixture process rather than starting descendants.
    fs::write(
        &script,
        "#!/bin/sh\nread -r line\nprintf started > \"${0%/*}/ready\"\nexec /bin/sleep 15\n",
    )
    .unwrap();
    let cancel = CancellationToken::new();
    let adapter = bridge(&script);
    let trigger = async {
        for _ in 0..100 {
            if dir.path().join("ready").exists() {
                cancel.cancel();
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("test CLI did not start");
    };
    let (receipt, _) = tokio::join!(
        adapter.execute(test_attempt(), "PRIVATE_PROJECT", &cancel),
        trigger
    );
    assert_eq!(receipt.text(), Err(Failure::Cancelled));
    assert_eq!(receipt.probe_count(), 1);
    assert!(!dir.path().join("seen-generate").exists());
}

#[tokio::test]
async fn oversized_output_is_rejected_before_generation() {
    let (dir, script) = fixture("success");
    fs::write(&script, "#!/bin/sh\nread -r line\nprintf '%1100000s' x\n").unwrap();
    let result = bridge(&script)
        .execute(test_attempt(), "PRIVATE_PROJECT", &CancellationToken::new())
        .await;
    assert_eq!(result.text(), Err(Failure::InvalidResponse));
    assert_eq!(result.probe_count(), 1);
    assert!(!dir.path().join("seen-generate").exists());
}

#[tokio::test]
async fn probe_timeout_is_bounded_and_never_sends_project_input() {
    let (dir, script) = fixture("success");
    fs::write(&script, "#!/bin/sh\nread -r line\nexec /bin/sleep 20\n").unwrap();
    let cli = CliBridge::new(&script, Duration::from_millis(200)).unwrap();
    let receipt = tokio::time::timeout(
        Duration::from_secs(6),
        cli.execute(test_attempt(), "PRIVATE_PROJECT", &CancellationToken::new()),
    )
    .await
    .unwrap();
    assert_eq!(receipt.text(), Err(Failure::Transient));
    assert_eq!(receipt.probe_count(), 2);
    assert!(!dir.path().join("seen-generate").exists());
}

#[tokio::test]
async fn mismatched_probe_profile_is_rejected_before_sending_input() {
    let (dir, script) = fixture("success");
    fs::write(
        &script,
        FIXTURE.replace(r#""profile":"default""#, r#""profile":"unexpected""#),
    )
    .unwrap();
    let receipt = bridge(&script)
        .execute(test_attempt(), "PRIVATE_PROJECT", &CancellationToken::new())
        .await;
    assert_eq!(receipt.text(), Err(Failure::RouteMismatch));
    assert_eq!(receipt.probed_route().unwrap().profile, "unexpected");
    assert!(receipt.observed_route().is_none());
    assert!(!dir.path().join("seen-generate").exists());
}

#[tokio::test]
async fn early_provider_failure_survives_a_closed_input_pipe() {
    let (_dir, script) = fixture("success");
    let source = FIXTURE.replace(
        "read -r line",
        r#"if [ "$phase" = generate ]; then
    printf '{"version":1,"phase":"generate","trace":"%s","status":"authentication"}\n' "$2"
    exit 0
fi
read -r line"#,
    );
    fs::write(&script, source).unwrap();
    let receipt = bridge(&script)
        .execute(
            test_attempt(),
            &"x".repeat(1024 * 1024),
            &CancellationToken::new(),
        )
        .await;
    assert_eq!(receipt.text(), Err(Failure::Authentication));
}

#[tokio::test]
async fn typed_failure_survives_nonzero_exit_but_success_does_not() {
    for (mode, reason) in [
        ("auth", Failure::Authentication),
        ("success", Failure::InvalidResponse),
    ] {
        let (dir, script) = fixture(mode);
        fs::write(&script, format!("{FIXTURE}\nexit 1\n")).unwrap();
        let receipt = bridge(&script)
            .execute(test_attempt(), "PRIVATE_PROJECT", &CancellationToken::new())
            .await;
        assert_eq!(receipt.text(), Err(reason));
        assert!(!dir.path().join("seen-generate").exists());
    }
}

#[tokio::test]
async fn recorded_cli_reopens_with_usage_but_no_delivery_credit() {
    use crate::db::{
        goals::{attempts::Observed, GoalSpec},
        WorkspaceDb,
    };
    use crate::models::GlobalConfig;
    let (dir, script) = fixture("success");
    let db_path = dir.path().join("fixture.db");
    let open =
        || WorkspaceDb::open(&db_path, &GlobalConfig::default().agent_templates, 4, "en").unwrap();
    let db = open();
    let goal = db
        .create_goal(GoalSpec {
            title: "journal".into(),
            baseline_commit: "b".repeat(40),
            allowed_scope: vec!["src".into()],
            delivery_boundary: "local".into(),
            criteria: vec!["independent test".into()],
        })
        .unwrap();
    use crate::execution::Operation;
    let a = test_policy()
        .pin_goal(
            &goal,
            "PRIVATE_PROJECT",
            Operation::Implement,
            Operation::Implement,
        )
        .unwrap();
    let trace = a.trace_id().to_string();
    let receipt = bridge(&script)
        .execute_recorded(&db, &goal, a, "PRIVATE_PROJECT", &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(receipt.text(), Ok("answer"));
    drop(db);
    let db = open();
    let records = db.goal_attempts(&goal.id, goal.revision).unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].pin.trace, trace);
    let result = records[0].completion.as_ref().unwrap();
    assert_eq!(result.observed, Observed::Matched);
    assert_eq!(result.usage.as_ref().unwrap().total_tokens, 9);
    assert_eq!(db.goal_snapshot(&goal.id, None).unwrap(), goal);
}
