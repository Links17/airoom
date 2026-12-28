use super::{scheduled_fixture::*, *};
use crate::db::goals::residents::{
    Binding, BugJob, Completion, Editor, Escalation, Handoff, Mission, Role as ResidentRole,
};
pub(super) fn resident(host: &WorkspaceDb) -> Binding {
    host.bind_resident(
        &Editor {
            actor: Uuid::new_v4(),
            can_edit: true,
        },
        Mission {
            role: ResidentRole::Engineering,
            handoff: Handoff::Engineering,
            completion: Completion::IndependentChecks,
            escalation: Escalation::RiskOrBlocked,
        },
        11,
    )
    .unwrap()
}

pub(super) fn task<'a>(a: &'a Project, binding: &Binding, policy: &'a Policy) -> ResidentTask<'a> {
    ResidentTask {
        job: BugJob {
            owner: binding.id,
            binding_version: binding.version,
            project: &a.workspace,
            now_ms: 12,
            approved_input: "synthetic",
        },
        policy,
        retry: None,
    }
}

#[tokio::test]
async fn scheduled_resident_uses_one_bound_trace_and_shared_capacity() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let b = Project::open(&rt, dir.path(), "b");
    let binding = resident(&a.host);
    let mut limits = budget();
    limits.host = 1;
    let mut s = rt.goal_scheduler(limits.clone()).unwrap();
    let mut other = rt.goal_scheduler(limits).unwrap();
    a.add(&mut s, &jobs(1, Role::Worker));
    b.add(&mut s, &jobs(1, Role::Worker));
    let routes = [a.route(), b.route()];
    let p = s.reserve(&routes).unwrap().unwrap();
    let worker = Worker(tokio::sync::Notify::new(), AtomicUsize::new(0));
    let cancel = CancellationToken::new();
    let policy_ok = policy(&a, "p");
    let wrong = policy(&a, "wrong");
    let stopped = CancellationToken::new();
    stopped.cancel();
    assert!(s
        .dispatch_resident(
            &a.host,
            &p,
            task(&a, &binding, &policy_ok),
            &worker,
            &stopped
        )
        .await
        .is_err());
    assert!(s
        .dispatch_resident(&a.host, &p, task(&a, &binding, &wrong), &worker, &cancel)
        .await
        .is_err());
    assert_eq!(s.attempt_trace(p.id).unwrap(), None);
    assert_eq!(worker.1.load(Ordering::SeqCst), 0);
    let mut run = Box::pin(s.dispatch_resident(
        &a.host,
        &p,
        task(&a, &binding, &policy_ok),
        &worker,
        &cancel,
    ));
    assert!(futures::poll!(&mut run).is_pending());
    let trace = other.attempt_trace(p.id).unwrap().unwrap();
    assert!(other.reserve(&routes).unwrap().is_none());
    assert!(other
        .dispatch_resident(
            &a.host,
            &p,
            task(&a, &binding, &policy_ok),
            &worker,
            &cancel
        )
        .await
        .is_err());
    assert!(other.settle(&a.host, &p, clean(), complete()).is_err());
    assert_eq!(worker.1.load(Ordering::SeqCst), 1);
    worker.0.notify_one();
    let receipt = run.await.unwrap();
    assert_eq!(receipt.attempt().trace_id(), trace);
    assert_eq!(receipt.text(), Ok("synthetic"));
    assert_eq!(
        a.host
            .goal_attempts(&a.goal.id, a.goal.revision)
            .unwrap()
            .len(),
        1
    );
    assert!(other.reserve(&routes).unwrap().is_none());
    s.settle(&a.host, &p, clean(), complete()).unwrap();
    assert_eq!(
        other.reserve(&routes).unwrap().unwrap().job.workspace,
        b.workspace
    );
}

#[tokio::test]
async fn rejected_resident_claim_cannot_be_reported_as_success_or_replayed() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let binding = resident(&a.host);
    let mut limits = budget();
    limits.host = 1;
    let mut s = rt.goal_scheduler(limits).unwrap();
    let mut plan = jobs(2, Role::Worker);
    plan[1].role = Role::Retry;
    a.add(&mut s, &plan);
    let p = s.reserve(&[a.route()]).unwrap().unwrap();
    let worker = Worker(tokio::sync::Notify::new(), AtomicUsize::new(0));
    let cancel = CancellationToken::new();
    let policy = policy(&a, "p");
    let mut stale = task(&a, &binding, &policy);
    stale.job.binding_version += 1;
    assert!(s
        .dispatch_resident(&a.host, &p, stale, &worker, &cancel)
        .await
        .is_err());
    assert!(s.attempt_trace(p.id).unwrap().is_some());
    assert!(s
        .dispatch_resident(&a.host, &p, task(&a, &binding, &policy), &worker, &cancel)
        .await
        .is_err());
    assert!(s.reserve(&[a.route()]).unwrap().is_none());
    assert!(s.settle(&a.host, &p, clean(), complete()).is_err());
    s.observe(&a.host, &p, Phase::Unconfirmed).unwrap();
    assert!(s.settle(&a.host, &p, clean(), complete()).is_err());
    s.settle(&a.host, &p, clean(), Outcome::Aborted).unwrap();
    let retry = s.reserve(&[a.route()]).unwrap().unwrap();
    assert!(s
        .dispatch_resident(
            &a.host,
            &retry,
            task(&a, &binding, &policy),
            &worker,
            &cancel
        )
        .await
        .is_err());
    assert!(s.attempt_trace(retry.id).unwrap().is_none());
    assert_eq!(worker.1.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn replacement_consumes_a_fresh_slot_without_dropping_shared_resource_locks() {
    use crate::db::goals::supervision::{Observation as WorkerState, Replacement};
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let binding = resident(&a.host);
    let mut limits = budget();
    limits.host = 1;
    let mut s = rt.goal_scheduler(limits.clone()).unwrap();
    let mut plan = jobs(5, Role::Worker);
    plan[0].exclusive.push(Resource::Lock("package".into()));
    plan[1].role = Role::Retry;
    plan[2].role = Role::Retry;
    plan[2].exclusive = plan[0].exclusive.clone();
    plan[3].role = Role::Retry;
    plan[3].exclusive = plan[0].exclusive.clone();
    plan[4].dependencies = vec![plan[0].id.clone()];
    a.add(&mut s, &plan);
    let first = s.reserve(&[a.route()]).unwrap().unwrap();
    let worker = Worker(tokio::sync::Notify::new(), AtomicUsize::new(0));
    let cancel = CancellationToken::new();
    let policy = policy(&a, "p");
    let mut run = Box::pin(s.dispatch_resident(
        &a.host,
        &first,
        task(&a, &binding, &policy),
        &worker,
        &cancel,
    ));
    assert!(futures::poll!(&mut run).is_pending());
    drop(run);
    drop(s);
    let mut s = rt.goal_scheduler(limits).unwrap();
    let trace = s.attempt_trace(first.id).unwrap().unwrap();
    let watch = a.host.watch_dispatch(&trace).unwrap();
    assert_eq!(watch.local_observation().unwrap(), WorkerState::Unknown);
    assert!(s.reserve(&[a.route()]).unwrap().is_none());
    let proof = "d".repeat(64);
    let replacement = || {
        let mut t = task(&a, &binding, &policy);
        t.job.now_ms = watch.next_ms.unwrap() + 1;
        t.retry = Some(Replacement {
            watch: &watch,
            observation: WorkerState::Stopped(watch.key),
            proof: &proof,
        });
        t
    };
    s.observe(&a.host, &first, Phase::Unconfirmed).unwrap();
    s.settle(&a.host, &first, clean(), Outcome::Aborted)
        .unwrap();
    let cheaper = s.reserve(&[a.route()]).unwrap().unwrap();
    assert!(s
        .dispatch_resident(&a.host, &cheaper, replacement(), &worker, &cancel)
        .await
        .is_err());
    assert!(s.attempt_trace(cheaper.id).unwrap().is_none());
    s.settle(&a.host, &cheaper, clean(), Outcome::Aborted)
        .unwrap();
    let rejected = s.reserve(&[a.route()]).unwrap().unwrap();
    let mut stale = replacement();
    stale.job.binding_version += 1;
    assert!(s
        .dispatch_resident(&a.host, &rejected, stale, &worker, &cancel)
        .await
        .is_err());
    assert!(matches!(
        s.entries().unwrap()[0].state,
        State::Replaced { .. }
    ));
    s.observe(&a.host, &rejected, Phase::Unconfirmed).unwrap();
    s.settle(&a.host, &rejected, clean(), Outcome::Aborted)
        .unwrap();
    assert_eq!(
        s.entries().unwrap()[0].state,
        State::Aborted { ticket: first.id }
    );
    let retry = s.reserve(&[a.route()]).unwrap().unwrap();
    worker.0.notify_one();
    let receipt = s
        .dispatch_resident(&a.host, &retry, replacement(), &worker, &cancel)
        .await
        .unwrap();
    assert_eq!(receipt.text(), Ok("synthetic"));
    assert_ne!(receipt.attempt().trace_id(), trace);
    assert_eq!(worker.1.load(Ordering::SeqCst), 2);
    assert_eq!(
        a.host
            .watch_dispatch(receipt.attempt().trace_id())
            .unwrap()
            .replacements,
        1
    );
    s.settle(&a.host, &retry, clean(), complete()).unwrap();
    let downstream = s.reserve(&[a.route()]).unwrap().unwrap();
    assert_eq!(downstream.job.unit.id, "u4");
}

use crate::models::{CreateRoomInput, Message, RoutingMode, SenderKind};

pub(super) fn setup_room(a: &mut Project) -> String {
    let room = a
        .host
        .create_room(CreateRoomInput {
            name: "Test".into(),
            topic: String::new(),
            member_ids: vec![],
            routing_mode: RoutingMode::MentionsOnly,
            max_auto_turns: None,
            create_worktree: false,
            worktree_branch: None,
        })
        .unwrap();

    a.goal = a
        .host
        .set_goal_room(&a.goal.id, a.goal.version, &room.id, true)
        .unwrap();

    a.host
        .insert_message(&Message {
            id: "source".into(),
            room_id: room.id.clone(),
            sender_kind: SenderKind::User,
            sender_id: None,
            sender_name: "User".into(),
            content: "synthetic".into(),
            tool_calls: vec![],
            attachments: vec![],
            reply_to_id: None,
            created_at: "2026-01-01T01:00:00Z".into(),
        })
        .unwrap();

    room.id
}

use crate::db::goals::{
    reports::{import_report, Expected},
    residents::{
        rooms::{Access, DispatchGrant, Phase as RoomPhase},
        Verification,
    },
    supervision::Decision,
};

fn access<'a>(a: &'a Project, room: &'a str, ids: &'a [Uuid]) -> Access<'a> {
    Access {
        workspace: &a.host,
        room,
        actor: None,
        member: true,
        can_request: true,
        roster: ids,
    }
}

fn git(dir: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap().trim().into()
}

#[tokio::test]
async fn room_result_delivery_verified_and_accepted_are_separate_across_reopens() {
    use sha2::{Digest, Sha256};
    let (dir, rt) = setup();
    let repo = dir.path().join("review");
    std::fs::create_dir(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["commit", "--allow-empty", "-qm", "baseline"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);
    let mut a = Project::with_baseline(&rt, dir.path(), "a", base);
    let room = setup_room(&mut a);
    let binding = resident(&a.host);
    let ids = [binding.id];
    let ar = access(&a, &room, &ids);
    let r = ar.receive("source", &a.goal.id, 1, &ids, 10).unwrap();
    use crate::runtime::goal_client::{Access as Rights, Request};
    let query = || Request::RoomProgress {
        room: room.clone(),
        goal: a.goal.id.clone(),
        source: "source".into(),
    };
    let read_client = || {
        let snapshot = rt.goal_frame(&a.workspace, None).unwrap();
        let desktop = rt.desktop_goal_sync(&a.workspace, query()).unwrap();
        let web = rt
            .client_goal_sync(&a.workspace, query(), Rights::Control)
            .unwrap();
        assert_eq!(desktop, web);
        assert_eq!(snapshot, rt.goal_frame(&a.workspace, None).unwrap());
        desktop
    };
    assert!(rt
        .client_goal_sync(&a.workspace, query(), Rights::Observe)
        .is_err());
    assert!(rt
        .desktop_goal_sync(
            &a.workspace,
            Request::RoomProgress {
                room: "other".into(),
                goal: a.goal.id.clone(),
                source: "source".into()
            }
        )
        .is_err());
    let initial = read_client();
    assert_eq!(
        initial["acknowledgement"],
        serde_json::json!(r.acknowledgement)
    );
    assert_eq!(initial["owner"], serde_json::json!(binding.id));
    assert_eq!(initial["runs"], serde_json::json!([]));
    let grant = DispatchGrant {
        access: &ar,
        source: "source",
        acknowledgement: r.acknowledgement.unwrap(),
        can_dispatch: true,
        can_retry: false,
    };
    let mut s = rt.goal_scheduler(budget()).unwrap();
    a.add(&mut s, &jobs(2, Role::Worker));
    let p = s.reserve(&[a.route()]).unwrap().unwrap();
    let policy = policy(&a, "p");
    let worker = Worker(tokio::sync::Notify::new(), AtomicUsize::new(0));
    let cancel = CancellationToken::new();
    let mut run =
        Box::pin(s.dispatch_room(&p, &grant, task(&a, &binding, &policy), &worker, &cancel));
    assert!(futures::poll!(&mut run).is_pending());
    let read = || ar.progress(&a.goal.id, "source", i64::MAX).unwrap();
    let active = read();
    assert_eq!(active.runs.len(), 1);
    assert_eq!(active.runs[0].ticket, p.id);
    assert_eq!(active.runs[0].phase, RoomPhase::Running);
    assert!(!active.runs[0].ack_overdue);
    assert_eq!(active, read());
    assert_eq!(read_client()["runs"][0]["phase"], "Running");
    assert!(ar
        .publish_transition(&a.goal.id, "source", true, 12)
        .unwrap()
        .is_none());
    worker.0.notify_one();
    let result = run.await.unwrap();
    let trace = result.attempt().trace_id();
    assert_eq!(active.runs[0].trace, trace);
    assert!(read().runs[0].owner_delivery_overdue);
    assert_eq!(read().runs[0].phase, RoomPhase::ResultRecorded);
    assert!(read().runs[0].model_confirmed);
    // A new read handle must recover the result even if the notification was lost.
    let db = rt
        .goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .unwrap();
    let reader = WorkspaceDb::goal_host_connection(db);
    let remote = Access {
        workspace: &reader,
        can_request: false,
        ..ar
    };
    let reconnect = || remote.progress(&a.goal.id, "source", i64::MAX).unwrap();
    assert_eq!(reconnect(), read());
    let replay = read_client();
    assert_eq!(replay["runs"][0]["phase"], "ResultRecorded");
    assert_eq!(replay["runs"][0]["acceptance"], serde_json::Value::Null);
    assert_eq!(replay["runs"][0]["trace"], trace);
    // The domain read above advances to i64::MAX. The client uses the
    // trusted server clock and cannot supply a deadline in the request.
    let now = chrono::Utc::now().timestamp_millis();
    let live = remote.progress(&a.goal.id, "source", now).unwrap();
    assert_eq!(
        replay["runs"][0]["owner_delivery_overdue"],
        live.runs[0].owner_delivery_overdue
    );
    assert_eq!(replay["runs"][0]["ack_overdue"], false);

    let writer = rt
        .goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .unwrap();
    writer
        .execute(
            "UPDATE messages SET content='changed' WHERE id='source'",
            [],
        )
        .unwrap();
    assert!(
        ar.publish_transition(&a.goal.id, "source", true, 12)
            .is_err(),
        "edited original still received a result notice"
    );
    writer
        .execute(
            "UPDATE messages SET content='synthetic' WHERE id='source'",
            [],
        )
        .unwrap();
    assert!(ar
        .publish_transition(&a.goal.id, "source", true, 12)
        .unwrap()
        .is_some());
    assert!(ar
        .publish_transition(&a.goal.id, "source", true, 13)
        .unwrap()
        .is_none());
    let second = s.reserve(&[a.route()]).unwrap().unwrap();
    assert!(s
        .dispatch_room(
            &second,
            &grant,
            task(&a, &binding, &policy),
            &worker,
            &cancel
        )
        .await
        .is_err());
    assert!(s.attempt_trace(second.id).unwrap().is_none());
    assert_eq!(worker.1.load(Ordering::SeqCst), 1);
    s.settle(&a.host, &second, clean(), Outcome::Aborted)
        .unwrap();
    s.settle(&a.host, &p, clean(), complete()).unwrap();
    a.host.confirm_owner_delivery(trace, binding.id).unwrap();
    assert_eq!(reconnect().runs[0].phase, RoomPhase::Delivered);
    a.host
        .decide_worker_output(trace, binding.id, Decision::Accepted)
        .unwrap();
    assert_eq!(read().runs[0].phase, RoomPhase::OutputAccepted);
    git(&repo, &["commit", "--allow-empty", "-qm", "candidate"]);
    let sha = a
        .host
        .pin_resident_candidate(&a.goal, trace, &repo)
        .unwrap();
    let event = active.runs[0].event;
    assert!(ar
        .accept_verified("source", event, a.goal.version, &repo, true, 15)
        .is_err());
    let bytes = serde_json::to_vec(&serde_json::json!({
        "schema_version":1,"criterion":0,"candidate_sha":sha,
        "environment":"fixture","verifier_version":"v1","executed":1,"passed":1,"failed":0
    }))
    .unwrap();
    let digest = format!("{:x}", Sha256::digest(&bytes));
    let artifact = format!("artifact://sha256/{digest}");
    let pin = Expected {
        criterion: 0,
        candidate_sha: &sha,
        environment: "fixture",
        verifier_version: "v1",
        digest: &digest,
        artifact_ref: &artifact,
    };
    let passed = import_report(&pin, &bytes).unwrap();
    let fresh = a
        .host
        .record_goal_check(&a.goal.id, a.goal.version, 1, passed)
        .unwrap();
    a.host
        .review_resident_bug(
            &fresh,
            trace,
            &repo,
            &[Verification {
                pin,
                artifact: &bytes,
            }],
        )
        .unwrap();
    assert_eq!(reconnect().runs[0].phase, RoomPhase::Verified);
    assert_eq!(reconnect().runs[0].evidence[0].artifact_ref, artifact);
    let publish = || {
        ar.publish_transition(&fresh.id, "source", true, 16)
            .unwrap()
    };
    let first_verified = publish().unwrap();
    assert!(publish().is_none());
    assert!(ar
        .accept_verified("source", event, fresh.version, &repo, false, 15)
        .is_err());
    assert!(ar
        .accept_verified("source", event, a.goal.version, &repo, true, 15)
        .is_err());
    std::fs::write(repo.join("dirty"), "x").unwrap();
    assert!(ar
        .accept_verified("source", event, fresh.version, &repo, true, 15)
        .is_err());
    std::fs::remove_file(repo.join("dirty")).unwrap();
    let id = ar
        .accept_verified("source", event, fresh.version, &repo, true, 15)
        .unwrap();
    assert_eq!(
        ar.accept_verified("source", event, fresh.version, &repo, true, 16)
            .unwrap(),
        id
    );
    assert_eq!(reconnect().runs[0].phase, RoomPhase::Accepted);
    assert_eq!(reconnect().runs[0].acceptance, Some(id));
    let confirmed = read_client();
    let accepted_notice = publish().unwrap();
    assert_ne!(accepted_notice, first_verified);
    assert!(publish().is_none());
    assert_eq!(confirmed["runs"][0]["phase"], "Accepted");
    assert_eq!(confirmed["runs"][0]["acceptance"], serde_json::json!(id));
    assert_eq!(confirmed["runs"][0]["evidence"][0]["artifact"], artifact);
    assert_eq!(confirmed["runs"][0]["evidence"][0]["digest"], digest);
    assert!(!confirmed.to_string().contains(repo.to_str().unwrap()));
    assert_eq!(reconnect(), read());
    crate::web::assert_room_replay(
        AppRuntime::with_config_store(rt.config_store.clone()).unwrap(),
        &a.workspace,
        &room,
        &a.goal.id,
        "source",
        &confirmed,
    )
    .await;
    // A later business question must not leave an old approval current.
    // Replying is not a signoff, even when the tested commit is unchanged.
    use crate::db::goals::{
        decisions::{Answer, DecisionKey, Kind},
        residents::rooms::BusinessGrant,
    };
    let key = DecisionKey {
        criterion: 0,
        question: "Which market?".into(),
        scope: "catalog".into(),
        risk: "low".into(),
        authority: "requester".into(),
        constraints: "local".into(),
        kind: Kind::Business,
    };
    let ticket = a.host.request_decision(&fresh, key.clone()).unwrap();
    let blocked = read_client();
    assert_eq!(blocked["pending"].as_array().unwrap().len(), 1);
    assert!(
        blocked["runs"][0]["acceptance"].is_null(),
        "new question still displays old approval"
    );
    assert_eq!(blocked["runs"][0]["phase"], "Verified");
    let reopened_notice = publish().expect("old verification suppressed a new request for signoff");
    assert_ne!(reopened_notice, first_verified);
    assert_ne!(reopened_notice, accepted_notice);
    assert!(publish().is_none());
    assert!(ar
        .accept_verified("source", event, fresh.version, &repo, true, 17)
        .is_err());
    // Simulate an older workspace that pre-dates signoff invalidation.
    // The pending prompt still hides that approval, even before answering.
    assert_eq!(
        rt.goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .unwrap()
            .execute(
                "UPDATE goal_room_runs SET accepted_event=?1 WHERE trace=?2 AND accepted_event IS NULL",
                rusqlite::params![id.to_string(), trace],
            )
            .unwrap(),
        1
    );
    assert_eq!(read_client(), blocked);
    let prompt = blocked["pending"][0]["id"].as_str().unwrap();
    let answer = || {
        ar.answer_business(
            BusinessGrant {
                source: "source",
                goal: &fresh,
                ticket: &ticket,
                current_key: &key,
                can_decide: true,
            },
            prompt,
            Answer::Choice("local".into()),
        )
        .unwrap()
    };
    let reply = answer();
    assert_eq!(read_client()["pending"], serde_json::json!([]));
    assert_eq!(reconnect().runs[0].phase, RoomPhase::Verified);
    assert!(reconnect().runs[0].acceptance.is_none());
    let updated = ar
        .accept_verified("source", event, fresh.version, &repo, true, 18)
        .unwrap();
    assert_ne!(id, updated);
    let new_approval = publish().unwrap();
    assert_ne!(new_approval, accepted_notice);
    assert!(publish().is_none());
    assert_eq!(answer(), reply);
    assert_eq!(a.host.request_decision(&fresh, key).unwrap(), reply);
    assert_eq!(reconnect().runs[0].acceptance, Some(updated));
    assert_eq!(worker.1.load(Ordering::SeqCst), 1);
    let mut failed = fresh.checks[0].clone();
    failed.outcome = crate::db::goals::Outcome::Failed;
    failed.digest = "f".repeat(64);
    a.host
        .record_goal_check(&fresh.id, fresh.version, 1, failed)
        .unwrap();
    assert_ne!(reconnect().runs[0].phase, RoomPhase::Accepted);
    assert!(read_client()["runs"][0]["acceptance"].is_null());
    assert!(ar
        .accept_verified("source", event, fresh.version, &repo, true, 17)
        .is_err());
    rt.goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .unwrap()
        .execute(
            "UPDATE messages SET content='changed' WHERE id='source'",
            [],
        )
        .unwrap();
    assert!(rt.desktop_goal_sync(&a.workspace, query()).is_err());
    writer
        .execute("DELETE FROM messages WHERE id='source'", [])
        .unwrap();
    assert!(ar
        .publish_transition(&a.goal.id, "source", true, 20)
        .is_err());
}

#[tokio::test]
async fn room_claim_and_dispatch_roll_back_together_and_reject_replayed_grants() {
    rejected_claim("RAISE(ABORT,'lost link')").await;
    rejected_claim("RAISE(IGNORE)").await;
}

async fn rejected_claim(failure: &str) {
    let (dir, rt) = setup();
    let mut a = Project::open(&rt, dir.path(), "a");
    let room = setup_room(&mut a);
    let binding = resident(&a.host);
    let ids = [binding.id];
    let ar = access(&a, &room, &ids);
    let r = ar.receive("source", &a.goal.id, 1, &ids, 10).unwrap();
    let mut grant = DispatchGrant {
        access: &ar,
        source: "source",
        acknowledgement: r.acknowledgement.unwrap(),
        can_dispatch: false,
        can_retry: false,
    };
    let mut s = rt.goal_scheduler(budget()).unwrap();
    a.add(&mut s, &jobs(2, Role::Worker));
    let p = s.reserve(&[a.route()]).unwrap().unwrap();
    let policy = policy(&a, "p");
    let worker = Worker(tokio::sync::Notify::new(), AtomicUsize::new(0));
    let cancel = CancellationToken::new();
    assert!(s
        .dispatch_room(&p, &grant, task(&a, &binding, &policy), &worker, &cancel)
        .await
        .is_err());
    grant.can_dispatch = true;
    let mut altered = task(&a, &binding, &policy);
    altered.job.approved_input = "different";
    assert!(s
        .dispatch_room(&p, &grant, altered, &worker, &cancel)
        .await
        .is_err());
    assert_eq!(s.attempt_trace(p.id).unwrap(), None);
    let db = rt
        .goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .unwrap();
    db.execute_batch(&format!(
        "CREATE TRIGGER reject_link BEFORE INSERT ON goal_room_runs BEGIN SELECT {failure}; END;"
    ))
    .unwrap();
    worker.0.notify_one();
    assert!(s
        .dispatch_room(&p, &grant, task(&a, &binding, &policy), &worker, &cancel)
        .await
        .is_err());
    assert!(s.attempt_trace(p.id).unwrap().is_some());
    assert!(a.host.goal_attempts(&a.goal.id, 1).unwrap().is_empty());
    assert!(a.host.pending_dispatches().unwrap().is_empty());
    assert!(ar
        .progress(&a.goal.id, "source", 15)
        .unwrap()
        .runs
        .is_empty());
    assert_eq!(worker.1.load(Ordering::SeqCst), 0);
    db.execute_batch("DROP TRIGGER reject_link").unwrap();
    s.observe(&a.host, &p, Phase::Unconfirmed).unwrap();
    s.settle(&a.host, &p, clean(), Outcome::Aborted).unwrap();
    let next = s.reserve(&[a.route()]).unwrap().unwrap();
    let unlinked = a
        .host
        .set_goal_room(&a.goal.id, a.goal.version, &room, false)
        .unwrap();
    a.host
        .set_goal_room(&a.goal.id, unlinked.version, &room, true)
        .unwrap();
    assert!(s
        .dispatch_room(&next, &grant, task(&a, &binding, &policy), &worker, &cancel)
        .await
        .is_err());
    assert!(s.attempt_trace(next.id).unwrap().is_none());
    assert_eq!(worker.1.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn room_retry_needs_fresh_permission_and_keeps_both_event_ids() {
    use crate::db::goals::supervision::{Observation as WorkerState, Replacement};
    let (dir, rt) = setup();
    let mut a = Project::open(&rt, dir.path(), "a");
    let room = setup_room(&mut a);
    let binding = resident(&a.host);
    let ids = [binding.id];
    let ar = access(&a, &room, &ids);
    let r = ar.receive("source", &a.goal.id, 1, &ids, 10).unwrap();
    let mut grant = DispatchGrant {
        access: &ar,
        source: "source",
        acknowledgement: r.acknowledgement.unwrap(),
        can_dispatch: true,
        can_retry: false,
    };
    let mut s = rt.goal_scheduler(budget()).unwrap();
    let mut plan = jobs(2, Role::Worker);
    plan[1].role = Role::Retry;
    a.add(&mut s, &plan);
    let p = s.reserve(&[a.route()]).unwrap().unwrap();
    let policy = policy(&a, "p");
    let worker = Worker(tokio::sync::Notify::new(), AtomicUsize::new(0));
    let cancel = CancellationToken::new();
    let mut run =
        Box::pin(s.dispatch_room(&p, &grant, task(&a, &binding, &policy), &worker, &cancel));
    assert!(futures::poll!(&mut run).is_pending());
    drop(run);
    let trace = s.attempt_trace(p.id).unwrap().unwrap();
    let watch = a.host.watch_dispatch(&trace).unwrap();
    let proof = "a".repeat(64);
    let replacement = || {
        let mut t = task(&a, &binding, &policy);
        t.job.now_ms = watch.next_ms.unwrap() + 1;
        t.retry = Some(Replacement {
            watch: &watch,
            observation: WorkerState::Stopped(watch.key),
            proof: &proof,
        });
        t
    };
    s.observe(&a.host, &p, Phase::Unconfirmed).unwrap();
    s.settle(&a.host, &p, clean(), Outcome::Aborted).unwrap();
    let next = s.reserve(&[a.route()]).unwrap().unwrap();
    assert!(s
        .dispatch_room(&next, &grant, replacement(), &worker, &cancel)
        .await
        .is_err());
    assert!(s.attempt_trace(next.id).unwrap().is_none());
    grant.can_retry = true;
    worker.0.notify_one();
    s.dispatch_room(&next, &grant, replacement(), &worker, &cancel)
        .await
        .unwrap();
    let progress = ar.progress(&a.goal.id, "source", i64::MAX).unwrap();
    assert_eq!(progress.runs.len(), 2);
    assert_eq!(progress.runs[0].trace, trace);
    assert!(!progress.runs[0].active_writer);
    assert!(!progress.runs[0].ack_overdue);
    assert!(progress.runs[1].active_writer);
    assert_ne!(progress.runs[0].event, progress.runs[1].event);
    assert_eq!(progress.runs[1].ticket, next.id);
    assert_eq!(progress.runs[1].phase, RoomPhase::ResultRecorded);
    let removed = Access { roster: &[], ..ar };
    assert!(
        removed
            .publish_transition(&a.goal.id, "source", true, 13)
            .is_err(),
        "removed owner still received a result notice"
    );
    let stamp = crate::runtime::scheduler::check_host(&rt, &a.workspace, &a.host).unwrap();
    let obsolete = a.host.resident_dispatch(&trace).unwrap().unwrap();
    assert!(ar
        .catch_up_transition(stamp, &obsolete, true, 14)
        .unwrap()
        .is_none());
    let current = a
        .host
        .resident_dispatch(&progress.runs[1].trace)
        .unwrap()
        .unwrap();
    let detached = a
        .host
        .set_goal_room(&a.goal.id, a.goal.version, &room, false)
        .unwrap();
    assert!(ar.catch_up_transition(stamp, &current, true, 15).is_err());
    a.host
        .set_goal_room(&a.goal.id, detached.version, &room, true)
        .unwrap();
    assert!(ar.catch_up_transition(stamp, &current, true, 16).is_err());
}

#[test]
fn room_operator_replay_rejects_detached_or_superseded_threads() {
    use crate::runtime::goal_client::Request;
    for revise in [false, true] {
        let (dir, rt) = setup();
        let mut a = Project::open(&rt, dir.path(), "a");
        let room = setup_room(&mut a);
        let binding = resident(&a.host);
        let ids = [binding.id];
        let ar = access(&a, &room, &ids);
        let received = ar
            .receive("source", &a.goal.id, a.goal.revision, &ids, 10)
            .unwrap();
        let read = || {
            rt.desktop_goal_sync(
                &a.workspace,
                Request::RoomProgress {
                    room: room.clone(),
                    goal: a.goal.id.clone(),
                    source: "source".into(),
                },
            )
        };
        let proof = read().unwrap();
        assert_eq!(
            proof["acknowledgement"],
            serde_json::json!(received.acknowledgement)
        );
        let db = rt
            .goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .unwrap();
        db.execute("UPDATE rooms SET is_paused=1 WHERE id=?1", [&room])
            .unwrap();
        assert_eq!(read().unwrap(), proof);
        db.execute("UPDATE rooms SET is_paused=0 WHERE id=?1", [&room])
            .unwrap();
        let latest = a.host.goal_snapshot(&a.goal.id, None).unwrap();
        if revise {
            let mut spec = latest.spec.clone();
            spec.title = "updated".into();
            a.host
                .revise_goal(&latest.id, latest.version, spec)
                .unwrap();
        } else {
            let detached = a
                .host
                .set_goal_room(&latest.id, latest.version, &room, false)
                .unwrap();
            assert!(read().is_err());
            a.host
                .set_goal_room(&latest.id, detached.version, &room, true)
                .unwrap();
        }
        assert!(read().is_err());
        assert!(a.host.goal_snapshot(&latest.id, None).is_ok());
    }
}

// A restarted supervisor has a dispatch, no conversation session and no
// authority to acknowledge an owner delivery.
#[tokio::test]
async fn room_notice_after_restart_is_atomic_and_never_acknowledges_the_owner() {
    use crate::db::goals::residents::Change;
    let (dir, rt) = setup();
    let mut a = Project::open(&rt, dir.path(), "a");
    let room = setup_room(&mut a);
    let binding = resident(&a.host);
    let ids = [binding.id];
    let workspace = a.workspace.clone();
    let connect = || {
        rt.goal_connection(&workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .unwrap()
    };
    let db = connect();
    db.execute(
        "UPDATE messages SET sender_id='requester' WHERE id='source'",
        [],
    )
    .unwrap();
    let request = Access {
        actor: Some("requester"),
        ..access(&a, &room, &ids)
    };
    let r = request.receive("source", &a.goal.id, 1, &ids, 12).unwrap();
    let grant = DispatchGrant {
        access: &request,
        source: "source",
        acknowledgement: r.acknowledgement.unwrap(),
        can_dispatch: true,
        can_retry: false,
    };
    let mut scheduler = rt.goal_scheduler(budget()).unwrap();
    a.add(&mut scheduler, &jobs(1, Role::Worker));
    let permit = scheduler.reserve(&[a.route()]).unwrap().unwrap();
    let policy = policy(&a, "p");
    let worker = Worker(tokio::sync::Notify::new(), AtomicUsize::new(0));
    worker.0.notify_one();
    scheduler
        .dispatch_room(
            &permit,
            &grant,
            task(&a, &binding, &policy),
            &worker,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let reopened = WorkspaceDb::goal_host_connection(connect());
    let observed = reopened.pending_dispatches().unwrap().remove(0);
    assert!(observed.terminal_ms.is_some() && observed.delivered_ms.is_none());
    let stamp = crate::runtime::scheduler::check_host(&rt, &a.workspace, &a.host).unwrap();
    let supervisor = Access {
        workspace: &reopened,
        actor: Some("supervisor"),
        ..request
    };
    let online = Access {
        workspace: &a.host,
        ..supervisor
    };
    let scan = || scheduler.recover_room_notices(&a.workspace, &online, binding.id, true, 14);
    assert!(scheduler
        .recover_room_notices(&a.workspace, &online, binding.id, false, 14)
        .is_err());
    assert!(scheduler
        .recover_room_notices(&a.workspace, &supervisor, binding.id, true, 14)
        .is_err());
    assert!(scheduler
        .recover_room_notices(&a.workspace, &online, Uuid::new_v4(), true, 14)
        .is_err());
    let unrelated = Access {
        room: "other",
        ..online
    };
    assert!(scheduler
        .recover_room_notices(&a.workspace, &unrelated, binding.id, true, 14)
        .unwrap()
        .is_empty());
    use crate::db::goals::supervision::{Control, Limits};
    let paused = a
        .host
        .configure_supervision(&a.goal, 0, Control::Paused, Limits::default())
        .unwrap();
    assert!(scan().unwrap().is_empty());
    a.host
        .configure_supervision(&a.goal, paused.version, Control::Running, Limits::default())
        .unwrap();
    let mut old_stamp = stamp;
    old_stamp.generation += 1;
    assert!(supervisor
        .catch_up_transition(old_stamp, &observed, true, 14)
        .is_err());
    let publish = || supervisor.catch_up_transition(stamp, &observed, true, 14);
    let count = || {
        db.query_row("SELECT count(*) FROM goal_room_notices", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap()
    };
    assert!(supervisor
        .catch_up_transition(stamp, &observed, false, 14)
        .is_err());
    assert!(Access {
        member: false,
        ..supervisor
    }
    .catch_up_transition(stamp, &observed, true, 14)
    .is_err());
    assert!(Access {
        can_request: false,
        ..supervisor
    }
    .catch_up_transition(stamp, &observed, true, 14)
    .is_err());
    let mut stale = observed.clone();
    stale.id = Uuid::new_v4();
    assert!(supervisor
        .catch_up_transition(stamp, &stale, true, 14)
        .unwrap()
        .is_none());
    db.execute(
        "UPDATE messages SET sender_id='other' WHERE id='source'",
        [],
    )
    .unwrap();
    assert!(publish().is_err());
    let mut failed = scan().unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].0, observed.id);
    assert!(failed.remove(0).1.is_err());
    db.execute(
        "UPDATE messages SET sender_id='requester' WHERE id='source'",
        [],
    )
    .unwrap();
    db.execute("UPDATE rooms SET is_paused=1 WHERE id=?1", [&room])
        .unwrap();
    assert!(publish().is_err());
    db.execute("UPDATE rooms SET is_paused=0 WHERE id=?1", [&room])
        .unwrap();
    assert_eq!(count(), 0);
    db.execute_batch("CREATE TRIGGER lose_notice BEFORE INSERT ON messages BEGIN SELECT RAISE(ABORT,'lost notice'); END;").unwrap();
    assert!(publish().is_err());
    assert_eq!(count(), 0);
    db.execute_batch("DROP TRIGGER lose_notice").unwrap();
    db.execute_batch(
        "CREATE TRIGGER ignore_notice BEFORE INSERT ON messages BEGIN SELECT RAISE(IGNORE); END;",
    )
    .unwrap();
    assert!(
        publish().is_err(),
        "suppressed message left a false notice receipt"
    );
    assert_eq!(count(), 0);
    db.execute_batch("DROP TRIGGER ignore_notice").unwrap();
    let before = a.host.goal_frame(None).unwrap();
    let another = WorkspaceDb::goal_host_connection(connect());
    let barrier = std::sync::Barrier::new(2);
    let recover = |host: &WorkspaceDb| {
        let current = Access {
            workspace: host,
            actor: Some("supervisor"),
            room: &room,
            member: true,
            can_request: true,
            roster: &ids,
        };
        barrier.wait();
        current
            .catch_up_transition(stamp, &observed, true, 14)
            .unwrap()
    };
    let message = std::thread::scope(|scope| {
        let left = scope.spawn(|| recover(&reopened));
        let right = scope.spawn(|| recover(&another));
        let ids = [left.join().unwrap(), right.join().unwrap()];
        assert_eq!(ids.iter().flatten().count(), 1);
        ids.into_iter().flatten().next().unwrap()
    });
    assert!(publish().unwrap().is_none());
    assert!(request
        .publish_transition(&a.goal.id, "source", true, 15)
        .unwrap()
        .is_none());
    assert_eq!(count(), 1);
    let summary: String = db
        .query_row(
            "SELECT m.content FROM messages m JOIN messages_fts f ON f.message_id=m.id
         WHERE m.id=?1 AND m.room_id=?2 AND m.reply_to_id='source'
         AND m.sender_kind='system' AND m.content=f.content",
            rusqlite::params![message.to_string(), room],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(summary, "Worker result recorded. Owner delivery pending.");
    assert_eq!(a.host.goal_frame(None).unwrap(), before);
    assert_eq!(reopened.pending_dispatches().unwrap(), [observed.clone()]);
    a.host
        .confirm_owner_delivery(&observed.trace, binding.id)
        .unwrap();
    assert!(publish().unwrap().is_none());
    assert_eq!(count(), 1);
    let current = reopened.pending_dispatches().unwrap().remove(0);
    let mut notices = scan().unwrap();
    assert_eq!(notices.len(), 1);
    let (event, sent) = notices.remove(0);
    assert_eq!(event, current.id);
    assert_ne!(sent.unwrap(), message);
    assert!(scan().unwrap().is_empty());
    assert_eq!(count(), 2);
    a.host
        .edit_resident(
            &Editor {
                actor: Uuid::new_v4(),
                can_edit: true,
            },
            binding.id,
            binding.version,
            Change::Enabled(false),
            17,
        )
        .unwrap();
    assert!(supervisor
        .catch_up_transition(stamp, &current, true, 18)
        .is_err());
    assert_eq!(count(), 2);
    assert_eq!(worker.1.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn split_recovery_preserves_the_supervised_writer_and_its_retry() {
    use crate::db::goals::supervision::{Action, Decision, Observation as Seen, Replacement};
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let binding = resident(&a.host);
    let mut scheduler = rt.goal_scheduler(budget()).unwrap();
    let mut plan = jobs(2, Role::Worker);
    plan[0].outputs = vec!["src/a".into(), "src/b".into()];
    plan[1].dependencies = vec![plan[0].id.clone()];
    a.add(&mut scheduler, &plan);
    let parent = scheduler.reserve(&[a.route()]).unwrap().unwrap();
    let children: Vec<_> = parent
        .job
        .unit
        .outputs
        .iter()
        .enumerate()
        .map(|(n, path)| Unit {
            id: format!("part{n}"),
            outputs: vec![path.clone()],
            ..parent.job.unit.clone()
        })
        .collect();
    let policy = policy(&a, "p");
    let worker = Worker(tokio::sync::Notify::new(), AtomicUsize::new(0));
    let cancel = CancellationToken::new();
    let mut run = Box::pin(scheduler.dispatch_resident(
        &a.host,
        &parent,
        task(&a, &binding, &policy),
        &worker,
        &cancel,
    ));
    assert!(futures::poll!(&mut run).is_pending());
    let mut observer = rt.goal_scheduler(budget()).unwrap();
    let trace = observer.attempt_trace(parent.id).unwrap().unwrap();
    let late = a.host.watch_dispatch(&trace).unwrap().next_ms.unwrap() + 1;
    let mut due = observer
        .supervision_plan(&a.workspace, &a.host, binding.id, late, |w| {
            Ok((w.local_observation()?, None))
        })
        .unwrap();
    assert_eq!(due.due.len(), 1);
    let item = due.due.remove(0);
    assert_eq!(item.status.recommendation, Action::RequestStop);
    assert!(observer.split(&a.host, &parent, &children).is_err());
    assert_eq!(
        a.host
            .intervene(&item.watch, item.observation, &"e".repeat(64), late)
            .unwrap(),
        Action::RequestStop
    );
    assert!(observer
        .settle(&a.host, &parent, clean(), Outcome::Aborted)
        .is_err());
    assert_eq!(run.await.unwrap().text().unwrap_err(), Failure::Cancelled);
    observer
        .settle(&a.host, &parent, clean(), Outcome::Aborted)
        .unwrap();
    drop(observer);
    let mut resumed = rt.goal_scheduler(budget()).unwrap();
    let before = resumed.entries().unwrap();
    assert!(
        resumed.split(&a.host, &parent, &children).is_err(),
        "split severed the resident retry link"
    );
    assert_eq!(resumed.entries().unwrap(), before);
    assert!(resumed.reserve(&[a.route()]).unwrap().is_none());
    let costs = parent
        .job
        .unit
        .outputs
        .iter()
        .map(|p| (p.clone(), 5))
        .collect();
    assert!(resumed
        .split_adaptive(
            &a.host,
            &parent,
            &["left".into(), "right".into()],
            &costs,
            0
        )
        .is_err());
    assert_eq!(resumed.entries().unwrap(), before);
    let pending = a.host.watch_dispatch(&trace).unwrap();
    assert!(pending.dispatch.delivered_ms.is_none());
    assert!(pending.dispatch.decision.is_none());
    a.host.confirm_owner_delivery(&trace, binding.id).unwrap();
    a.host
        .decide_worker_output(&trace, binding.id, Decision::Rejected)
        .unwrap();
    let watch = a.host.watch_dispatch(&trace).unwrap();
    assert!(resumed.split(&a.host, &parent, &children).is_err());
    let retry = Unit {
        id: "retry".into(),
        role: Role::Retry,
        ..parent.job.unit.clone()
    };
    a.add(&mut resumed, &[retry]);
    let permit = resumed.reserve(&[a.route()]).unwrap().unwrap();
    let mut replacement = task(&a, &binding, &policy);
    replacement.job.now_ms = watch.dispatch.decided_ms.unwrap().max(late) + 1;
    let proof = "a".repeat(64);
    replacement.retry = Some(Replacement {
        watch: &watch,
        observation: Seen::Stopped(watch.key),
        proof: &proof,
    });
    worker.0.notify_one();
    let receipt = resumed
        .dispatch_resident(&a.host, &permit, replacement, &worker, &cancel)
        .await
        .unwrap();
    assert!(receipt.text().is_ok());
    assert_ne!(receipt.attempt().trace_id(), trace);
    assert_eq!(worker.1.load(Ordering::SeqCst), 2);
    assert_eq!(
        resumed.attempt_trace(parent.id).unwrap().as_deref(),
        Some(trace.as_str())
    );
    assert!(resumed.reserve(&[a.route()]).unwrap().is_none());
    resumed
        .settle(&a.host, &permit, clean(), complete())
        .unwrap();
    assert_eq!(
        resumed.reserve(&[a.route()]).unwrap().unwrap().job.unit.id,
        "u1"
    );
}
