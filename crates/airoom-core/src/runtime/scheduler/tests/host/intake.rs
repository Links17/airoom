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
