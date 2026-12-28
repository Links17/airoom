use super::{
    resident_tests::{resident, task},
    scheduled_fixture::{policy, AtomicUsize, CancellationToken, Ordering, Worker},
    *,
};
use crate::db::goals::intake::ownership::TransferGrant;
use crate::db::goals::{
    intake::{
        ownership::{Assignment, Match, Phase, Platform, Proof, Route, Transition},
        Payload, ShadowAccess, VerifiedSource,
    },
    recovery::effects::{Claim, Destination, Evidence as Ack, Grant, Intent},
    Evidence, Outcome as Check,
};

fn source() -> ShadowAccess<'static> {
    ShadowAccess {
        enabled: true,
        read: true,
        repository: "org/example",
        audience: Uuid::new_v4(),
        delivery: "in-1",
        source: VerifiedSource::GitHub { issue: 4 },
    }
}
fn report(a: &Project, access: &ShadowAccess<'_>) -> String {
    a.host
        .observe_report(
            access,
            Payload::Issue {
                repository: "org/example",
                number: 4,
                body: "test",
            },
        )
        .unwrap()
        .suggestion
}
fn proof(r: &Route) -> Proof {
    let Phase::Frozen { transfer, .. } = r.phase else {
        panic!()
    };
    Proof {
        transfer,
        stopped: Uuid::new_v4(),
        artifacts: Uuid::new_v4(),
        reconciled: Uuid::new_v4(),
    }
}

#[test]
fn engineering_and_triage_compete_for_one_assignment() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let access = source();
    let id = report(&a, &access);
    let gate = std::sync::Barrier::new(2);
    let add = || {
        let mut scheduler = rt.goal_scheduler(budget()).unwrap();
        gate.wait();
        scheduler
            .assign_report(
                &a.workspace,
                &a.host,
                &access,
                Assignment {
                    report: &id,
                    target: Match::Create(&a.goal.spec),
                    platform: Platform::Local,
                },
            )
            .unwrap()
    };
    let (one, two) = std::thread::scope(|scope| {
        let other = scope.spawn(add);
        let x = add();
        (x, other.join().unwrap())
    });
    assert_eq!(one, two);
    assert_ne!(one.goal, a.goal.id);
    assert_eq!(one.epoch, 1);
    assert_eq!(one.phase, Phase::Owned(Platform::Local));
    let mut scheduler = rt.goal_scheduler(budget()).unwrap();
    assert!(scheduler
        .assign_report(
            &a.workspace,
            &a.host,
            &access,
            Assignment {
                report: &id,
                target: Match::Existing(&a.goal),
                platform: Platform::Local
            }
        )
        .is_err());
    assert_eq!(a.host.report_route(&access, &id).unwrap(), Some(one));
    assert!(scheduler.entries().unwrap().is_empty());
}

#[tokio::test]
async fn external_owner_blocks_scheduler_and_direct_writer_until_proven_transfer() {
    let (dir, rt) = setup();
    let mut a = Project::open(&rt, dir.path(), "a");
    let access = source();
    let id = report(&a, &access);
    let mut s = rt.goal_scheduler(budget()).unwrap();
    let external = Platform::External(Uuid::new_v4());
    let original = s
        .assign_report(
            &a.workspace,
            &a.host,
            &access,
            Assignment {
                report: &id,
                target: Match::Create(&a.goal.spec),
                platform: external,
            },
        )
        .unwrap();
    a.goal = a.host.goal_snapshot(&original.goal, None).unwrap();
    let worker = Worker(tokio::sync::Notify::new(), AtomicUsize::new(0));
    let owner = resident(&a.host);
    let policy = policy(&a, "p");
    let cancel = CancellationToken::new();
    let grant = TransferGrant {
        report: &id,
        repository: access.repository,
        audience: access.audience,
    };
    assert!(s
        .change_platform(
            &a.workspace,
            &a.host,
            TransferGrant {
                audience: Uuid::new_v4(),
                ..grant
            },
            &original,
            Transition::Freeze(Platform::Local)
        )
        .is_err());
    let change =
        |s: &mut Scheduler<'_>, r: &Route, x| s.change_platform(&a.workspace, &a.host, grant, r, x);
    let frozen = change(&mut s, &original, Transition::Freeze(Platform::Local)).unwrap();
    assert!(change(&mut s, &original, Transition::Freeze(Platform::Local)).is_err());
    assert!(change(
        &mut s,
        &frozen,
        Transition::Finish(Proof {
            stopped: Uuid::nil(),
            ..proof(&frozen)
        })
    )
    .is_err());
    let restored = change(&mut s, &frozen, Transition::Rollback(proof(&frozen))).unwrap();
    assert_eq!(restored.phase, original.phase);
    assert!(change(&mut s, &frozen, Transition::Finish(proof(&frozen))).is_err());
    assert!(s
        .submit(&a.workspace, &a.host, &a.goal, &jobs(1, Role::Worker))
        .is_err());
    assert!(a
        .host
        .dispatch_bug(
            &a.goal,
            task(&a, &owner, &policy).job,
            &policy,
            &worker,
            &cancel
        )
        .await
        .is_err());
    let next = change(&mut s, &restored, Transition::Freeze(Platform::Local)).unwrap();
    assert!(change(&mut s, &next, Transition::Finish(proof(&frozen))).is_err());
    assert!(a
        .host
        .dispatch_bug(
            &a.goal,
            task(&a, &owner, &policy).job,
            &policy,
            &worker,
            &cancel
        )
        .await
        .is_err());
    assert_eq!(worker.1.load(Ordering::SeqCst), 0);
    let local = change(&mut s, &next, Transition::Finish(proof(&next))).unwrap();
    assert_eq!(local.phase, Phase::Owned(Platform::Local));
    a.add(&mut s, &jobs(1, Role::Worker));
    let pending = change(&mut s, &local, Transition::Freeze(external)).unwrap();
    assert!(s.reserve(&[a.route()]).unwrap().is_none());
    let local = change(&mut s, &pending, Transition::Rollback(proof(&pending))).unwrap();
    let held = s.reserve(&[a.route()]).unwrap().unwrap();
    assert!(change(&mut s, &local, Transition::Freeze(external)).is_err());
    worker.0.notify_one();
    s.dispatch_resident(&a.host, &held, task(&a, &owner, &policy), &worker, &cancel)
        .await
        .unwrap();
    s.settle(&a.host, &held, clean(), complete()).unwrap();
    assert_eq!(worker.1.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn active_ordinary_attempt_and_missing_outbound_ack_prevent_transfer() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let access = source();
    let id = report(&a, &access);
    let mut s = rt.goal_scheduler(budget()).unwrap();
    let route = s
        .assign_report(
            &a.workspace,
            &a.host,
            &access,
            Assignment {
                report: &id,
                target: Match::Existing(&a.goal),
                platform: Platform::Local,
            },
        )
        .unwrap();
    let request = Intent {
        report: &id,
        target: Destination::Tracker(Uuid::new_v4()),
        digest: [7; 32],
    };
    let grant = Grant {
        approved: request,
        audience: access.audience,
    };
    let Claim::Execute(operation) = a
        .host
        .claim_report_effect(&access, request, Some(&grant))
        .unwrap()
    else {
        panic!()
    };
    let mut freeze = || {
        s.change_platform(
            &a.workspace,
            &a.host,
            TransferGrant {
                report: &id,
                repository: access.repository,
                audience: access.audience,
            },
            &route,
            Transition::Freeze(Platform::External(Uuid::new_v4())),
        )
    };
    assert!(freeze().is_err());
    a.host
        .reconcile_report_effect(&Ack {
            intent: request,
            operation,
            object: Uuid::new_v4(),
        })
        .unwrap();
    let worker = Worker(tokio::sync::Notify::new(), AtomicUsize::new(0));
    let owner = resident(&a.host);
    let policy = policy(&a, "p");
    let cancel = CancellationToken::new();
    let mut run = Box::pin(a.host.dispatch_bug(
        &a.goal,
        task(&a, &owner, &policy).job,
        &policy,
        &worker,
        &cancel,
    ));
    assert!(futures::poll!(&mut run).is_pending());
    assert!(freeze().is_err());
    worker.0.notify_one();
    run.await.unwrap();
    let _ = freeze().unwrap();
    let channel = Intent {
        target: Destination::Channel(Uuid::new_v4()),
        ..request
    };
    assert_eq!(
        a.host
            .claim_report_effect(
                &access,
                channel,
                Some(&Grant {
                    approved: channel,
                    audience: access.audience
                })
            )
            .unwrap(),
        Claim::Denied
    );
}

#[test]
fn candidate_match_returns_verification_target_without_new_unit() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let access = source();
    let id = report(&a, &access);
    let mut s = rt.goal_scheduler(budget()).unwrap();
    let candidate = "d".repeat(40);
    let live = a
        .host
        .record_goal_check(
            &a.goal.id,
            a.goal.version,
            a.goal.revision,
            Evidence {
                criterion: 0,
                candidate_sha: candidate.clone(),
                environment: "test".into(),
                verifier_version: "local".into(),
                digest: "c".repeat(64),
                artifact_ref: "host".into(),
                outcome: Check::Passed,
                reason: None,
            },
        )
        .unwrap();
    let mut link = |target| {
        s.assign_report(
            &a.workspace,
            &a.host,
            &access,
            Assignment {
                report: &id,
                target: Match::Existing(target),
                platform: Platform::Local,
            },
        )
    };
    assert!(link(&a.goal).is_err());
    let route = link(&live).unwrap();
    assert_eq!(route.goal, a.goal.id);
    assert_eq!(route.candidate, Some(candidate));
    assert!(s.entries().unwrap().is_empty());
}

#[tokio::test]
async fn triage_follows_existing_goal_and_only_approved_engineering_wake_dispatches() {
    use crate::db::goals::residents::{
        triage::{Action, Brief, Input, Rubric, Signals, Signature, Source, SourceStatus},
        wake::{Scan, Trigger},
        Completion, Editor, Escalation, Handoff, Mission, Role as ResidentRole,
    };
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "morning");
    let editor = Editor {
        actor: Uuid::new_v4(),
        can_edit: true,
    };
    let triage = a
        .host
        .bind_resident(
            &editor,
            Mission {
                role: ResidentRole::Triage,
                handoff: Handoff::Engineering,
                completion: Completion::RankedFeedback,
                escalation: Escalation::RiskOrBlocked,
            },
            1,
        )
        .unwrap();
    let owner = resident(&a.host);
    assert!(a
        .host
        .configure_engineering_wake(&editor, &triage, None, "feed", 100, 0, true)
        .is_err());
    let schedule = a
        .host
        .configure_engineering_wake(&editor, &owner, None, "feed", 100, 0, true)
        .unwrap();
    let access = source();
    let id = report(&a, &access);
    let reports = [Input {
        access: &access,
        report: &id,
        owner: Some(owner.id),
        signature: Some(Signature {
            version: [1; 32],
            symptom: [2; 32],
            evidence: [3; 32],
        }),
        signals: Signals {
            widespread: Some(true),
            reproduced: Some(true),
            urgent: Some(true),
            workaround: Some(false),
            confirmed: true,
        },
    }];
    let brief = Brief {
        resident: &triage,
        repository: access.repository,
        audience: access.audience,
        escalation: Uuid::new_v4(),
        due_ms: 1000,
        rubric: Rubric::default(),
        sources: &[SourceStatus {
            source: Source::GitHub,
            failure: None,
        }],
        reports: &reports,
    };
    let initial = a
        .host
        .preview_triage(&brief, 110)
        .unwrap()
        .incidents
        .remove(0);
    assert_eq!(initial.action, Action::Assign);
    assert!(a.host.prepare_report_wake(&access, &id, &schedule).is_err());
    let mut s = rt.goal_scheduler(budget()).unwrap();
    let route = s
        .assign_report(
            &a.workspace,
            &a.host,
            &access,
            Assignment {
                report: &id,
                target: Match::Existing(&a.goal),
                platform: Platform::Local,
            },
        )
        .unwrap();
    let follow = a
        .host
        .preview_triage(&brief, 112)
        .unwrap()
        .incidents
        .remove(0);
    assert_eq!(follow.action, Action::FollowGoal);
    assert_eq!(follow.goal.as_deref(), Some(a.goal.id.as_str()));
    assert!(a
        .host
        .claim_triage_action(
            &brief,
            &initial,
            113,
            Destination::Tracker(Uuid::new_v4()),
            None
        )
        .is_err());
    assert!(s.entries().unwrap().is_empty());
    let scan = || {
        let schedule = a.host.resident_schedule(owner.id).unwrap().unwrap();
        let input = a.host.prepare_report_wake(&access, &id, &schedule).unwrap();
        (schedule, Scan::Report(input))
    };
    let event = Trigger::Event(Uuid::new_v4());
    // Simulate an out-of-band restore between preparation and commit.
    let restore = rt
        .goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .unwrap();
    let other = a.host.create_goal(a.goal.spec.clone()).unwrap();
    let map = |goal: &str| {
        assert_eq!(
            restore
                .execute(
                    "UPDATE goal_report_routes SET goal=?1 WHERE report=?2",
                    params![goal, id]
                )
                .unwrap(),
            1
        )
    };
    let (state, stale) = scan();
    map(&other.id);
    assert!(s
        .wake(&a.workspace, &a.host, &state, 114, event, stale)
        .is_err());
    assert_eq!(a.host.resident_schedule(owner.id).unwrap(), Some(state));
    map(&a.goal.id);
    let (state, approval) = scan();
    let run = s
        .wake(&a.workspace, &a.host, &state, 114, event, approval)
        .unwrap()
        .unwrap();
    assert_eq!((run.created, run.updated), (0, 1));
    let (state, approval) = scan();
    assert!(s
        .wake(&a.workspace, &a.host, &state, 115, event, approval)
        .unwrap()
        .is_none());
    let queued = s
        .queue_pending_wakes(&a.workspace, &a.host, owner.id, "p", 116)
        .unwrap();
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].0.goal, a.goal.id);
    assert!(queued[0].1.is_ok());
    map(&other.id);
    assert!(s.reserve(&[a.route()]).unwrap().is_none());
    map(&a.goal.id);
    let grant = TransferGrant {
        report: &id,
        repository: access.repository,
        audience: access.audience,
    };
    let lock = s
        .change_platform(
            &a.workspace,
            &a.host,
            grant,
            &route,
            Transition::Freeze(Platform::External(Uuid::new_v4())),
        )
        .unwrap();
    assert!(s.reserve(&[a.route()]).unwrap().is_none());
    s.change_platform(
        &a.workspace,
        &a.host,
        grant,
        &lock,
        Transition::Rollback(proof(&lock)),
    )
    .unwrap();
    assert!(s.reserve(&[a.route()]).unwrap().is_none());
    let (state, approval) = scan();
    s.wake(
        &a.workspace,
        &a.host,
        &state,
        117,
        Trigger::Manual(Uuid::new_v4()),
        approval,
    )
    .unwrap()
    .unwrap();
    let p = s.reserve(&[a.route()]).unwrap().unwrap();
    let w = Worker(tokio::sync::Notify::new(), AtomicUsize::new(0));
    w.0.notify_one();
    let policy = policy(&a, "p");
    s.dispatch_resident(
        &a.host,
        &p,
        task(&a, &owner, &policy),
        &w,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    s.settle(&a.host, &p, clean(), complete()).unwrap();
    assert!(a.host.pending_wakes(owner.id).unwrap().is_empty());
    let latest = a.host.resident_schedule(owner.id).unwrap().unwrap();
    assert!(a.host.prepare_report_wake(&access, &id, &latest).is_err());
    assert_eq!(w.1.load(Ordering::SeqCst), 1);
    assert_eq!(s.entries().unwrap().len(), 1);
}
