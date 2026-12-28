use super::{
    resident_tests::{resident, task},
    scheduled_fixture::*,
    *,
};
use crate::{
    db::goals::{
        residents::{wake::*, Binding, Editor},
        supervision::{Action, Decision, Observation as Seen},
    },
    runtime::scheduler::wake::{Activity, Admission},
};

fn configure(
    a: &Project,
    b: &Binding,
    version: Option<i64>,
    offset: i32,
    enable: bool,
) -> Schedule {
    a.host
        .configure_engineering_wake(
            &Editor {
                actor: Uuid::new_v4(),
                can_edit: true,
            },
            b,
            version,
            "fixture",
            100,
            offset,
            enable,
        )
        .unwrap()
}
fn item(a: &Project, revision: i64, access: Access) -> Assignment {
    let mut spec = a.goal.spec.clone();
    spec.title = format!("task revision {revision}");
    Assignment {
        item: "work-1".into(),
        revision,
        access,
        spec,
    }
}
fn page(s: &Schedule, items: Vec<Assignment>) -> Scan {
    Scan::Page(Page {
        source: s.source.clone(),
        from: s.cursor,
        through: s.cursor + 1,
        items,
    })
}
fn load(a: &Project, b: &Binding) -> Schedule {
    a.host.resident_schedule(b.id).unwrap().unwrap()
}

#[test]
fn overlapping_wakes_survive_restart_and_missed_ticks_without_replaying_work() {
    let (dir, rt) = setup();
    let mut a = Project::open(&rt, dir.path(), "a");
    let owner = resident(&a.host);
    let s = configure(&a, &owner, None, 480, true);
    let run = |trigger| {
        let scheduler = rt.goal_scheduler(budget()).unwrap();
        scheduler
            .wake(
                &a.workspace,
                &a.host,
                &s,
                100,
                trigger,
                page(&s, vec![item(&a, 1, Access::Claimable)]),
            )
            .unwrap()
    };
    let barrier = std::sync::Barrier::new(2);
    let wins = std::thread::scope(|scope| {
        let one = scope.spawn(|| {
            barrier.wait();
            run(Trigger::Manual(Uuid::new_v4()))
        });
        barrier.wait();
        let two = run(Trigger::Scheduled);
        usize::from(one.join().unwrap().is_some()) + usize::from(two.is_some())
    });
    assert_eq!(wins, 1);
    let pending = a.host.pending_wakes(owner.id).unwrap();
    assert_eq!(pending.len(), 1);
    let s = load(&a, &owner);
    assert_eq!(s.cursor, 1);
    assert_eq!(s.due_ms, 100 + CADENCE_MS);
    let mut scheduler = rt.goal_scheduler(budget()).unwrap();
    assert!(scheduler
        .wake(
            &a.workspace,
            &a.host,
            &s,
            101,
            Trigger::Scheduled,
            page(&s, vec![])
        )
        .unwrap()
        .is_none());
    assert_eq!(
        scheduler
            .queue_wake(&a.workspace, &a.host, &pending[0], "p", 102)
            .unwrap(),
        Admission::Queued
    );
    let paused = configure(&a, &owner, Some(s.version), -240, false);
    assert_eq!(paused.next_wake_ms(), None);
    drop(scheduler);
    let Project {
        workspace,
        goal,
        host,
    } = a;
    drop(host);
    let cold = rt
        .goal_connection(&workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .unwrap();
    let cold = WorkspaceDb::goal_host_connection(cold);
    let mut scheduler = rt.goal_scheduler(budget()).unwrap();
    assert!(scheduler
        .wake(
            &workspace,
            &cold,
            &paused,
            1000,
            Trigger::Manual(Uuid::new_v4()),
            page(&paused, vec![])
        )
        .is_err());
    assert_eq!(
        cold.resident_schedule(owner.id).unwrap(),
        Some(paused.clone())
    );
    drop(cold);
    let host = rt
        .acquire_goal_host(&workspace, HostKind::Headless)
        .unwrap();
    a = Project {
        workspace,
        goal,
        host,
    };
    assert!(scheduler.reserve(&[a.route()]).unwrap().is_none());
    let now = 100 + 20 * CADENCE_MS;
    assert!(scheduler
        .wake(
            &a.workspace,
            &a.host,
            &paused,
            now,
            Trigger::Scheduled,
            page(&paused, vec![])
        )
        .unwrap()
        .is_none());
    let resumed = configure(&a, &owner, Some(paused.version), -300, true);
    let empty = scheduler
        .wake(
            &a.workspace,
            &a.host,
            &resumed,
            now,
            Trigger::Scheduled,
            page(&resumed, vec![item(&a, 1, Access::Assigned(owner.id))]),
        )
        .unwrap()
        .unwrap();
    assert_eq!((empty.created, empty.updated), (0, 0));
    let s = load(&a, &owner);
    assert_eq!(s.next_wake_ms(), Some(now + CADENCE_MS));
    assert_eq!(s.offset_minutes, -300);
    assert_eq!(
        scheduler
            .queue_wake(&a.workspace, &a.host, &pending[0], "p", now)
            .unwrap(),
        Admission::Queued
    );
    let p = scheduler.reserve(&[a.route()]).unwrap().unwrap();
    assert_eq!(
        scheduler
            .queue_wake(&a.workspace, &a.host, &pending[0], "p", now)
            .unwrap(),
        Admission::Held(p.id)
    );
    assert_eq!(scheduler.entries().unwrap().len(), 1);
    scheduler
        .settle(&a.host, &p, clean(), Outcome::Aborted)
        .unwrap();
    assert_eq!(
        scheduler
            .queue_wake(&a.workspace, &a.host, &pending[0], "p", now)
            .unwrap(),
        Admission::Reconcile(p.id)
    );
    assert!(scheduler.reserve(&[a.route()]).unwrap().is_none());
}

#[test]
fn page_failure_rolls_back_goal_cursor_and_event_and_ignores_unassigned_work() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let owner = resident(&a.host);
    let s = configure(&a, &owner, None, 0, true);
    let scheduler = rt.goal_scheduler(budget()).unwrap();
    let trigger = Trigger::Event(Uuid::new_v4());
    let mut corrupt = item(&a, 1, Access::Claimable);
    corrupt.item = "bad".into();
    corrupt.spec.criteria.clear();
    assert!(scheduler
        .wake(
            &a.workspace,
            &a.host,
            &s,
            100,
            trigger,
            page(&s, vec![item(&a, 1, Access::Claimable), corrupt])
        )
        .is_err());
    assert_eq!(load(&a, &owner), s);
    assert!(a.host.pending_wakes(owner.id).unwrap().is_empty());
    let run = scheduler
        .wake(
            &a.workspace,
            &a.host,
            &s,
            100,
            trigger,
            page(&s, vec![item(&a, 1, Access::Assigned(Uuid::new_v4()))]),
        )
        .unwrap()
        .unwrap();
    assert_eq!(run.created, 0);
    let s = load(&a, &owner);
    assert!(scheduler
        .wake(
            &a.workspace,
            &a.host,
            &s,
            102,
            trigger,
            page(&s, vec![item(&a, 1, Access::Claimable)])
        )
        .unwrap()
        .is_none());
    let failed = scheduler
        .wake(
            &a.workspace,
            &a.host,
            &s,
            103,
            Trigger::Manual(Uuid::new_v4()),
            Scan::Failed(SourceFailure::Unavailable),
        )
        .unwrap()
        .unwrap();
    assert_eq!(failed.failure, Some(SourceFailure::Unavailable));
    let state = load(&a, &owner);
    assert_eq!(state.cursor, s.cursor);
    assert_eq!(state.due_ms, s.due_ms);
    assert!(scheduler.entries().unwrap().is_empty());
    assert!(a.host.pending_wakes(owner.id).unwrap().is_empty());
}

#[tokio::test]
async fn owner_changes_are_not_inferred_and_lost_results_remain_visible() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let owner = resident(&a.host);
    let other = resident(&a.host);
    let s = configure(&a, &owner, None, 0, true);
    let other_s = configure(&a, &other, None, 0, true);
    let mut scheduler = rt.goal_scheduler(budget()).unwrap();
    scheduler
        .wake(
            &a.workspace,
            &a.host,
            &s,
            100,
            Trigger::Scheduled,
            page(&s, vec![item(&a, 1, Access::Assigned(owner.id))]),
        )
        .unwrap();
    let prior = a.host.pending_wakes(owner.id).unwrap().remove(0);
    scheduler
        .queue_wake(&a.workspace, &a.host, &prior, "p", 101)
        .unwrap();
    let change = scheduler
        .wake(
            &a.workspace,
            &a.host,
            &other_s,
            102,
            Trigger::Scheduled,
            page(&other_s, vec![item(&a, 2, Access::Claimable)]),
        )
        .unwrap()
        .unwrap();
    assert_eq!((change.created, change.updated), (0, 1));
    assert!(a.host.pending_wakes(other.id).unwrap().is_empty());
    let p = scheduler.reserve(&[a.route()]).unwrap().unwrap();
    let policy = policy(&a, "p");
    let worker = Worker(tokio::sync::Notify::new(), AtomicUsize::new(0));
    let cancel = CancellationToken::new();
    let mut grant = task(&a, &owner, &policy);
    grant.job.now_ms = 103;
    let mut execution = Box::pin(scheduler.dispatch_resident(&a.host, &p, grant, &worker, &cancel));
    assert!(futures::poll!(&mut execution).is_pending());
    let follow = a.host.pending_wakes(owner.id).unwrap().remove(0);
    assert_eq!(follow.goal, prior.goal);
    assert!(!follow.initial);
    assert_eq!(follow.revision, 2);
    let mut second = rt.goal_scheduler(budget()).unwrap();
    let trace = second.attempt_trace(p.id).unwrap().unwrap();
    let watch = a.host.watch_dispatch(&trace).unwrap();
    let late = watch.dispatch.ack_ms.unwrap() + watch.dispatch.limits.progress_ms + 1;
    let early = second
        .supervision_plan(&a.workspace, &a.host, owner.id, late - 1, |_| {
            panic!("early inspection")
        })
        .unwrap();
    assert_eq!(early.next_ms, Some(late));
    assert!(early.due.is_empty() && early.failures.is_empty());
    let unrelated = second
        .supervision_plan(&a.workspace, &a.host, other.id, late, |_| {
            panic!("wrong resident")
        })
        .unwrap();
    assert_eq!(unrelated.next_ms, None);
    assert!(unrelated.due.is_empty());
    let reader = WorkspaceDb::goal_host_connection(
        rt.goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap(),
    );
    assert!(second
        .supervision_plan(&a.workspace, &reader, owner.id, late, |_| panic!(
            "reader cannot inspect"
        ))
        .is_err());
    let waiting = second
        .supervision_plan(&a.workspace, &a.host, owner.id, late, |w| {
            assert_eq!(w, &watch);
            Ok((Seen::Running(w.key), Some(late + 100)))
        })
        .unwrap();
    assert!(waiting.due.is_empty());
    assert_eq!(waiting.next_ms, Some(late + 100));
    let due = second
        .supervision_plan(&a.workspace, &a.host, owner.id, late + 100, |w| {
            Ok((Seen::Running(w.key), Some(late + 100)))
        })
        .unwrap();
    assert_eq!(due.due.len(), 1);
    assert_eq!(due.due[0].watch, watch);
    assert_eq!(due.due[0].status.recommendation, Action::RequestStop);
    assert!(futures::poll!(&mut execution).is_pending());
    assert_eq!(a.host.watch_dispatch(&trace).unwrap(), watch);
    let failed = second
        .supervision_plan(&a.workspace, &a.host, owner.id, late, |_| {
            Err(invalid("fixture inspection unavailable"))
        })
        .unwrap();
    assert_eq!(failed.failures.len(), 1);
    assert_eq!(failed.failures[0].0, watch.dispatch.id);
    assert!(failed.due.is_empty());
    let on_time = watch.wake_status(late - 1, Seen::Unknown, None);
    assert!(!on_time.overdue);
    assert_eq!(on_time.next_ms, Some(late));
    let stalled = watch.wake_status(late, Seen::Unknown, None);
    assert!(stalled.overdue);
    assert_eq!(stalled.next_ms, None);
    let stopped = watch.wake_status(late, Seen::Stopped(watch.key), Some(late + 100));
    assert_eq!(stopped.activity, Activity::Working);
    assert!(stopped.overdue);
    let mut backoff = watch.clone();
    backoff.next_ms = Some(late);
    assert_eq!(
        backoff.wake_status(late - 1, Seen::Unknown, None).next_ms,
        Some(late)
    );
    assert_eq!(
        backoff.wake_status(late, Seen::Unknown, None).next_ms,
        Some(late + 1)
    );
    assert_eq!(
        watch.wake_status(late, Seen::Unknown, None).recommendation,
        Action::Inspect
    );
    assert_eq!(
        watch
            .wake_status(late, Seen::Unknown, Some(late + 100))
            .activity,
        Activity::ExternalWait(late + 100)
    );
    a.host
        .record_worker_evidence(&trace, &"a".repeat(64))
        .unwrap();
    let refreshed = second
        .supervision_plan(&a.workspace, &a.host, owner.id, i64::MAX, |w| {
            a.host.record_worker_evidence(&trace, &"b".repeat(64))?;
            Ok((Seen::Running(w.key), None))
        })
        .unwrap();
    assert_eq!(refreshed.due.len(), 1);
    assert_eq!(refreshed.due[0].status.recommendation, Action::Inspect);
    let live = a.host.watch_dispatch(&trace).unwrap();
    assert_eq!(refreshed.due[0].watch, live);
    assert_eq!(
        live.wake_status(live.dispatch.progress_ms.unwrap(), Seen::Unknown, None)
            .recommendation,
        Action::Wait
    );
    worker.0.notify_one();
    execution.await.unwrap();
    let recovered = a.host.watch_dispatch(&trace).unwrap();
    let notice = recovered.wake_status(i64::MAX, Seen::Unknown, Some(i64::MAX));
    assert_eq!(notice.activity, Activity::RecoverResult);
    assert_eq!(notice.recommendation, Action::Redeliver);
    let reopened = rt.goal_scheduler(budget()).unwrap();
    let results = reopened
        .supervision_plan(&a.workspace, &a.host, owner.id, i64::MAX, |_| {
            panic!("must recover from the journal")
        })
        .unwrap();
    assert_eq!(results.due.len(), 1);
    assert_eq!(results.due[0].watch, recovered);
    assert_eq!(results.due[0].status.recommendation, Action::Redeliver);
    assert_eq!(a.host.watch_dispatch(&trace).unwrap(), recovered);
    assert!(second
        .queue_wake(&a.workspace, &a.host, &follow, "p", 104)
        .is_err());
    assert!(!second
        .acknowledge_wake_update(&a.workspace, &a.host, &follow, "wrong", 105)
        .unwrap());
    assert!(second
        .acknowledge_wake_update(&a.workspace, &a.host, &follow, &trace, 106)
        .unwrap());
    assert!(!second
        .acknowledge_wake_update(&a.workspace, &a.host, &follow, &trace, 107)
        .unwrap());
    assert!(a.host.pending_wakes(owner.id).unwrap().is_empty());
    a.host.confirm_owner_delivery(&trace, owner.id).unwrap();
    a.host
        .decide_worker_output(&trace, owner.id, Decision::Accepted)
        .unwrap();
    assert_eq!(
        a.host
            .watch_dispatch(&trace)
            .unwrap()
            .wake_status(i64::MAX, Seen::Unknown, None)
            .activity,
        Activity::Settled
    );
    second.settle(&a.host, &p, clean(), complete()).unwrap();
    assert_eq!(
        second
            .queue_wake(&a.workspace, &a.host, &prior, "p", 108)
            .unwrap(),
        Admission::Recorded(p.id)
    );
    assert_eq!(worker.1.load(Ordering::SeqCst), 1);
    assert!(second.reserve(&[a.route()]).unwrap().is_none());
    assert_eq!(
        a.host.goal_snapshot(&prior.goal, None).unwrap().spec.title,
        "task revision 1"
    );
}

#[tokio::test]
async fn reassignment_revokes_admission_without_transferring_writer_authority() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let owner = resident(&a.host);
    let other = resident(&a.host);
    let s = configure(&a, &owner, None, 0, true);
    let mut scheduler = rt.goal_scheduler(budget()).unwrap();
    scheduler
        .wake(
            &a.workspace,
            &a.host,
            &s,
            100,
            Trigger::Scheduled,
            page(&s, vec![item(&a, 1, Access::Claimable)]),
        )
        .unwrap();
    let pending = a.host.pending_wakes(owner.id).unwrap().remove(0);
    scheduler
        .queue_wake(&a.workspace, &a.host, &pending, "p", 101)
        .unwrap();
    let p = scheduler.reserve(&[a.route()]).unwrap().unwrap();
    let state = load(&a, &owner);
    scheduler
        .wake(
            &a.workspace,
            &a.host,
            &state,
            102,
            Trigger::Event(Uuid::new_v4()),
            page(&state, vec![item(&a, 2, Access::Assigned(other.id))]),
        )
        .unwrap();
    let blocked = a.host.pending_wakes(owner.id).unwrap().remove(0);
    assert!(!blocked.eligible);
    assert_eq!(blocked.goal, pending.goal);
    assert!(a.host.pending_wakes(other.id).unwrap().is_empty());
    let policy = policy(&a, "p");
    let worker = Worker(tokio::sync::Notify::new(), AtomicUsize::new(0));
    worker.0.notify_one();
    let result = scheduler
        .dispatch_resident(
            &a.host,
            &p,
            task(&a, &owner, &policy),
            &worker,
            &CancellationToken::new(),
        )
        .await;
    assert!(result.is_err());
    assert_eq!(worker.1.load(Ordering::SeqCst), 0);
    assert!(a.host.goal_attempts(&pending.goal, 1).unwrap().is_empty());
    assert_eq!(a.host.pending_wakes(owner.id).unwrap(), vec![blocked]);
    scheduler.observe(&a.host, &p, Phase::Unconfirmed).unwrap();
    scheduler
        .settle(&a.host, &p, clean(), Outcome::Aborted)
        .unwrap();
}

#[test]
fn revision_conflict_rolls_back_without_losing_the_original_owner() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let owner = resident(&a.host);
    let s = configure(&a, &owner, None, 0, true);
    let mut scheduler = rt.goal_scheduler(budget()).unwrap();
    scheduler
        .wake(
            &a.workspace,
            &a.host,
            &s,
            100,
            Trigger::Scheduled,
            page(&s, vec![item(&a, 1, Access::Claimable)]),
        )
        .unwrap();
    let pending = a.host.pending_wakes(owner.id).unwrap().remove(0);
    let state = load(&a, &owner);
    let event = Trigger::Event(Uuid::new_v4());
    assert!(scheduler
        .wake(
            &a.workspace,
            &a.host,
            &state,
            101,
            event,
            page(&state, vec![item(&a, 1, Access::Ineligible)])
        )
        .is_err());
    assert_eq!(load(&a, &owner), state);
    scheduler
        .queue_wake(&a.workspace, &a.host, &pending, "p", 101)
        .unwrap();
    scheduler
        .wake(
            &a.workspace,
            &a.host,
            &state,
            102,
            event,
            page(&state, vec![item(&a, 2, Access::Ineligible)]),
        )
        .unwrap();
    assert!(scheduler.reserve(&[a.route()]).unwrap().is_none());
    let state = load(&a, &owner);
    scheduler
        .wake(
            &a.workspace,
            &a.host,
            &state,
            103,
            Trigger::Manual(Uuid::new_v4()),
            page(&state, vec![item(&a, 3, Access::Claimable)]),
        )
        .unwrap();
    assert_eq!(
        scheduler.reserve(&[a.route()]).unwrap().unwrap().job.goal,
        pending.goal
    );
}

#[tokio::test]
async fn timer_sleeps_between_pages_and_trusted_events_bypass_the_wait() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "without-room");
    let b = resident(&a.host);
    let s = configure(&a, &b, None, 0, true);
    let mut sched = rt.goal_scheduler(budget()).unwrap();
    let (send, mut events) = tokio::sync::mpsc::channel(2);
    let cancel = tokio_util::sync::CancellationToken::new();
    let first = sched
        .wait_and_scan(
            &a.workspace,
            &a.host,
            b.id,
            &mut events,
            &cancel,
            |schedule, t| {
                assert_eq!(t, Trigger::Scheduled);
                assert_eq!(schedule, &s);
                page(schedule, vec![])
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!((first.created, first.updated), (0, 0));
    assert!(sched.entries().unwrap().is_empty());
    let event = Trigger::Event(Uuid::new_v4());
    {
        let turn = sched.wait_and_scan(
            &a.workspace,
            &a.host,
            b.id,
            &mut events,
            &cancel,
            |schedule, t| {
                assert_eq!(t, event);
                page(schedule, vec![item(&a, 1, Access::Assigned(b.id))])
            },
        );
        tokio::pin!(turn);
        assert!(futures::poll!(&mut turn).is_pending());
        send.send(event).await.unwrap();
        assert_eq!(turn.await.unwrap().unwrap().created, 1);
    }
    let never = |_: &Schedule, _: Trigger| -> Scan { panic!("unexpected source read") };
    send.send(event).await.unwrap();
    assert!(sched
        .wait_and_scan(&a.workspace, &a.host, b.id, &mut events, &cancel, never)
        .await
        .unwrap()
        .is_none());
    for _ in 0..2 {
        let mut work = sched
            .queue_pending_wakes(
                &a.workspace,
                &a.host,
                b.id,
                "p",
                chrono::Utc::now().timestamp_millis(),
            )
            .unwrap();
        assert_eq!(work.len(), 1);
        assert_eq!(work.pop().unwrap().1.unwrap(), Admission::Queued);
    }
    assert_eq!(sched.entries().unwrap().len(), 1);
    {
        let turn = sched.wait_and_scan(&a.workspace, &a.host, b.id, &mut events, &cancel, never);
        tokio::pin!(turn);
        assert!(futures::poll!(&mut turn).is_pending());
        configure(&a, &b, Some(load(&a, &b).version), 0, false);
        send.send(Trigger::Manual(Uuid::new_v4())).await.unwrap();
        assert!(turn.await.unwrap().is_none());
    }
    assert!(sched
        .wait_and_scan(&a.workspace, &a.host, b.id, &mut events, &cancel, never)
        .await
        .unwrap()
        .is_none());
    configure(&a, &b, Some(load(&a, &b).version), 0, true);
    cancel.cancel();
    assert!(sched
        .wait_and_scan(&a.workspace, &a.host, b.id, &mut events, &cancel, never)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn duplicate_notification_does_not_starve_an_overdue_timer() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let owner = resident(&a.host);
    let s = configure(&a, &owner, None, 0, true);
    let mut sched = rt.goal_scheduler(budget()).unwrap();
    let event = Trigger::Manual(Uuid::new_v4());
    sched
        .wake(&a.workspace, &a.host, &s, 100, event, page(&s, vec![]))
        .unwrap()
        .unwrap();
    let (send, mut events) = tokio::sync::mpsc::channel(1);
    send.send(event).await.unwrap();
    let run = sched
        .wait_and_scan(
            &a.workspace,
            &a.host,
            owner.id,
            &mut events,
            &tokio_util::sync::CancellationToken::new(),
            |state, trigger| {
                assert_eq!(trigger, Trigger::Scheduled);
                assert_eq!(state.cursor, 1);
                page(state, vec![])
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(run.trigger, Trigger::Scheduled);
    assert_eq!(load(&a, &owner).cursor, 2);
    assert!(sched.entries().unwrap().is_empty());
}

#[tokio::test]
async fn supervision_timer_parks_until_deadline_change_or_shutdown() {
    use crate::runtime::scheduler::wake::SupervisionPlan;
    let (tx, mut rx) = tokio::sync::watch::channel(());
    let cancel = CancellationToken::new();
    let plan = SupervisionPlan::default();
    {
        let mut parked = Box::pin(plan.wait_for_change(&mut rx, &cancel));
        assert!(futures::poll!(&mut parked).is_pending());
        tx.send(()).unwrap();
        tx.send(()).unwrap();
        assert!(parked.await);
    }
    let immediate = SupervisionPlan {
        next_ms: Some(0),
        ..Default::default()
    };
    assert!(immediate.wait_for_change(&mut rx, &cancel).await);
    {
        let distant = SupervisionPlan {
            next_ms: Some(i64::MAX),
            ..Default::default()
        };
        let stop = CancellationToken::new();
        let mut sleeping = Box::pin(distant.wait_for_change(&mut rx, &stop));
        assert!(futures::poll!(&mut sleeping).is_pending());
        stop.cancel();
        assert!(!sleeping.await);
    }
    drop(tx);
    assert!(!plan.wait_for_change(&mut rx, &cancel).await);
    cancel.cancel();
    assert!(!immediate.wait_for_change(&mut rx, &cancel).await);
}

#[tokio::test]
async fn supervision_retry_keeps_a_sibling_result_visible_without_starting_work() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let owner = resident(&a.host);
    let policy = policy(&a, "p");
    let cancel = CancellationToken::new();
    let pending = Worker(tokio::sync::Notify::new(), AtomicUsize::new(0));
    let mut execution = Box::pin(a.host.dispatch_bug(
        &a.goal,
        task(&a, &owner, &policy).job,
        &policy,
        &pending,
        &cancel,
    ));
    assert!(futures::poll!(&mut execution).is_pending());
    let watch = a.host.current_worker_watches().unwrap().remove(0);
    let sibling = a.host.create_goal(a.goal.spec.clone()).unwrap();
    let done = Worker(tokio::sync::Notify::new(), AtomicUsize::new(0));
    done.0.notify_one();
    let receipt = a
        .host
        .dispatch_bug(
            &sibling,
            task(&a, &owner, &policy).job,
            &policy,
            &done,
            &cancel,
        )
        .await
        .unwrap();
    let recorded = a.host.watch_dispatch(receipt.attempt().trace_id()).unwrap();
    let late = watch.next_ms.unwrap().max(recorded.next_ms.unwrap()) + 1;
    let scheduler = rt.goal_scheduler(budget()).unwrap();
    let plan = scheduler
        .supervision_plan(&a.workspace, &a.host, owner.id, late, |w| {
            assert_eq!(w, &watch);
            Err(invalid("no local inspection available"))
        })
        .unwrap();
    assert_eq!(plan.due.len(), 1);
    assert_eq!(plan.due[0].watch, recorded);
    assert_eq!(plan.due[0].status.recommendation, Action::Redeliver);
    assert_eq!(plan.failures.len(), 1);
    assert_eq!(plan.failures[0].0, watch.dispatch.id);
    assert_eq!(plan.next_ms, Some(late + watch.dispatch.limits.ack_ms));
    let unknown = scheduler
        .supervision_plan(&a.workspace, &a.host, owner.id, late, |w| {
            let mut old = w.key;
            old.instance = Uuid::new_v4();
            Ok((Seen::Running(old), Some(late + 1)))
        })
        .unwrap();
    assert_eq!(unknown.due.len(), 2);
    assert!(unknown
        .due
        .iter()
        .any(|d| d.watch == watch && d.status.recommendation == Action::Inspect));
    assert_eq!(unknown.next_ms, plan.next_ms);
    assert!(unknown.due.iter().all(|d| d.observation == Seen::Unknown));
    assert_eq!(pending.1.load(Ordering::SeqCst), 1);
    assert_eq!(done.1.load(Ordering::SeqCst), 1);
    assert!(futures::poll!(&mut execution).is_pending());
    pending.0.notify_one();
    execution.await.unwrap();
}
