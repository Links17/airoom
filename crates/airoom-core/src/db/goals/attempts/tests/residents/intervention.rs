use super::*;
use crate::db::goals::supervision::{
    Action, Observation as WorkerState, Replacement, RunKey, Watch,
};

fn expired_job(owner: &Binding, watch: &Watch) -> BugJob<'static> {
    let mut j = job(owner);
    j.now_ms = watch
        .dispatch
        .inspect(0)
        .deadline_ms
        .or(watch.dispatch.decided_ms)
        .unwrap()
        + 1;
    j
}

fn stopped<'a>(watch: &'a Watch, proof: &'a str) -> Replacement<'a> {
    Replacement {
        watch,
        observation: WorkerState::Stopped(watch.key),
        proof,
    }
}

#[tokio::test]
async fn intervention_stops_only_the_exact_future_and_needs_exit_and_rejection() {
    let (dir, db, goal) = fixture();
    let one = owner(&db);
    let worker = SlowWriter(tokio::sync::Notify::new());
    let cancel = CancellationToken::new();
    let route = policy(1);
    let mut f = Box::pin(db.dispatch_bug(&goal, job(&one), &route, &worker, &cancel));
    assert!(futures::poll!(&mut f).is_pending());
    let trace = db.pending_dispatches().unwrap().pop().unwrap().trace;
    let other = reopen(&dir);
    let first = other.watch_dispatch(&trace).unwrap();
    let observation = first.local_observation().unwrap();
    assert_eq!(observation, WorkerState::Running(first.key));
    let independent = db.create_goal(goal.spec.clone()).unwrap();
    let sibling = SlowWriter(tokio::sync::Notify::new());
    let mut second_future =
        Box::pin(db.dispatch_bug(&independent, job(&one), &route, &sibling, &cancel));
    assert!(futures::poll!(&mut second_future).is_pending());
    let proof = "a".repeat(64);
    let exit = "b".repeat(64);
    let local = Local::new(false);
    let late = first.next_ms.unwrap() + 1;
    let recycled = RunKey {
        instance: Uuid::new_v4(),
        ..first.key
    };
    assert_eq!(
        other
            .intervene(&first, WorkerState::Running(recycled), &proof, late)
            .unwrap(),
        Action::Inspect
    );
    db.record_worker_evidence(&trace, &"c".repeat(64)).unwrap();
    assert!(other.intervene(&first, observation, &proof, late).is_err());
    assert!(futures::poll!(&mut f).is_pending());
    let current = other.watch_dispatch(&trace).unwrap();
    let late = current.next_ms.unwrap() + 1;
    let journal = rusqlite::Connection::open(dir.path().join("goal.db")).unwrap();
    journal.execute_batch("CREATE TRIGGER skip_stop BEFORE INSERT ON goal_interventions BEGIN SELECT RAISE(IGNORE); END;").unwrap();
    let ignored = other.intervene(&current, observation, &proof, late);
    assert!(
        futures::poll!(&mut f).is_pending(),
        "worker stopped before the intervention was recorded"
    );
    assert!(ignored.is_err());
    assert_eq!(other.watch_dispatch(&trace).unwrap(), current);
    journal.execute_batch("DROP TRIGGER skip_stop").unwrap();

    // The row can also be inserted successfully and fail at commit.
    other.goals_mutex().unwrap().execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TEMP TABLE valid_claim(id INTEGER PRIMARY KEY);
         CREATE TEMP TABLE deferred_check(id INTEGER REFERENCES valid_claim(id) DEFERRABLE INITIALLY DEFERRED);
         CREATE TEMP TRIGGER fail_commit AFTER INSERT ON main.goal_interventions
         BEGIN INSERT INTO deferred_check VALUES(1); END;"
    ).unwrap();
    assert!(other
        .intervene(&current, observation, &proof, late)
        .is_err());
    assert!(futures::poll!(&mut f).is_pending());
    assert_eq!(other.watch_dispatch(&trace).unwrap(), current);
    other
        .goals_mutex()
        .unwrap()
        .execute_batch("DROP TRIGGER fail_commit")
        .unwrap();
    assert_eq!(
        other
            .intervene(&current, observation, &proof, late)
            .unwrap(),
        Action::RequestStop
    );
    assert!(other
        .intervene(&current, observation, &proof, late)
        .is_err());
    assert!(!cancel.is_cancelled());
    let waiting = other.watch_dispatch(&trace).unwrap();
    assert_eq!(waiting.issued, 1);
    assert!(other
        .retry_resident_bug(
            &goal,
            expired_job(&one, &waiting),
            stopped(&waiting, &exit),
            &route,
            &local,
            &cancel
        )
        .await
        .is_err());
    let returned = f.await.unwrap();
    assert_eq!(returned.text().unwrap_err(), Failure::Cancelled);
    assert!(futures::poll!(&mut second_future).is_pending());
    sibling.0.notify_one();
    let sibling_receipt = second_future.await.unwrap();
    assert!(sibling_receipt.text().is_ok());
    accept(&db, sibling_receipt.attempt().trace_id());
    let terminal = other.watch_dispatch(&trace).unwrap();
    assert_eq!(terminal.local_observation().unwrap(), WorkerState::Unknown);
    assert!(other
        .retry_resident_bug(
            &goal,
            expired_job(&one, &terminal),
            stopped(&terminal, &exit),
            &route,
            &local,
            &cancel
        )
        .await
        .is_err());
    db.confirm_owner_delivery(&trace, one.id).unwrap();
    db.decide_worker_output(&trace, one.id, Decision::Rejected)
        .unwrap();
    let closed = other.watch_dispatch(&trace).unwrap();
    assert_eq!(
        reopen(&dir).current_worker_watches().unwrap(),
        vec![closed.clone()]
    );
    let second = other
        .retry_resident_bug(
            &goal,
            expired_job(&one, &closed),
            stopped(&closed, &exit),
            &route,
            &local,
            &cancel,
        )
        .await
        .unwrap();
    assert_ne!(second.attempt().trace_id(), trace);
    assert_eq!(local.calls.load(Ordering::SeqCst), 2);
    assert_eq!(db.goal_attempts(&goal.id, 1).unwrap().len(), 2);
}

#[tokio::test]
async fn lost_future_needs_exact_exit_proof_and_two_replacements_are_the_limit() {
    let (dir, db, goal) = fixture();
    let one = owner(&db);
    let worker = SlowWriter(tokio::sync::Notify::new());
    let cancel = CancellationToken::new();
    let route = policy(1);
    let mut f = Box::pin(db.dispatch_bug(&goal, job(&one), &route, &worker, &cancel));
    assert!(futures::poll!(&mut f).is_pending());
    drop(f);
    let local = Local::new(false);
    for depth in 0..=2 {
        let other = reopen(&dir);
        let pending = other.pending_dispatches().unwrap();
        assert_eq!(pending.len(), 1);
        let old = &pending[0].trace;
        let w = other.watch_dispatch(old).unwrap();
        assert_eq!(w.replacements, depth);
        assert_eq!(w.local_observation().unwrap(), WorkerState::Unknown);
        let exit = format!("{:064x}", depth + 1);
        let late = w.next_ms.unwrap() + 1;
        assert_eq!(w.advise(WorkerState::Unknown, late), Action::Inspect);
        let try_again = |j: BugJob<'static>, obs| {
            other.retry_resident_bug(
                &goal,
                j,
                Replacement {
                    watch: &w,
                    observation: obs,
                    proof: &exit,
                },
                &route,
                &local,
                &cancel,
            )
        };
        let stopped_run = WorkerState::Stopped(w.key);
        assert!(try_again(expired_job(&one, &w), WorkerState::Unknown)
            .await
            .is_err());
        assert!(try_again(
            expired_job(&one, &w),
            WorkerState::Stopped(RunKey {
                host: Uuid::new_v4(),
                ..w.key
            })
        )
        .await
        .is_err());
        let mut altered = expired_job(&one, &w);
        altered.approved_input = "new work";
        assert!(try_again(altered, stopped_run).await.is_err());
        assert!(other
            .retry_resident_bug(
                &goal,
                expired_job(&one, &w),
                stopped(&w, &exit),
                &policy(2),
                &local,
                &cancel
            )
            .await
            .is_err());
        if depth == 2 {
            assert_eq!(w.advise(stopped_run, late), Action::Escalate);
            assert!(try_again(expired_job(&one, &w), stopped_run).await.is_err());
            break;
        }
        if depth == 0 {
            other
                .goals_mutex()
                .unwrap()
                .execute_batch(
                    "CREATE TEMP TRIGGER fail_new_dispatch BEFORE INSERT ON goal_dispatches
                 BEGIN SELECT RAISE(ABORT,'simulated interruption'); END;",
                )
                .unwrap();
            assert!(try_again(expired_job(&one, &w), stopped_run).await.is_err());
            assert_eq!(db.current_worker_watches().unwrap(), vec![w.clone()]);
            assert_eq!(db.goal_attempts(&goal.id, 1).unwrap().len(), 1);
            other
                .goals_mutex()
                .unwrap()
                .execute_batch("DROP TRIGGER fail_new_dispatch")
                .unwrap();
        }
        let mut retry = Box::pin(other.retry_resident_bug(
            &goal,
            expired_job(&one, &w),
            stopped(&w, &exit),
            &route,
            &worker,
            &cancel,
        ));
        assert!(futures::poll!(&mut retry).is_pending());
        drop(retry);
        assert!(try_again(expired_job(&one, &w), stopped_run).await.is_err());
        assert!(db.record_worker_evidence(old, &"e".repeat(64)).is_err());
        assert!(db.watch_dispatch(old).is_err());
        assert_eq!(db.goal_recovery_queue().unwrap().len(), 1);
    }
    assert_eq!(local.calls.load(Ordering::SeqCst), 0);
    let history = db.goal_attempts(&goal.id, 1).unwrap();
    assert_eq!(history.len(), 3);
    assert!(history.iter().all(|a| a.completion.is_none()));
}

#[tokio::test]
async fn owner_reminders_have_separate_persistent_budgets_and_never_restart_work() {
    let (dir, db, goal) = fixture();
    let one = owner(&db);
    let local = Local::new(false);
    let receipt = db
        .dispatch_bug(
            &goal,
            job(&one),
            &policy(1),
            &local,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    let trace = receipt.attempt().trace_id();
    for (phase, action) in [Action::Redeliver, Action::RequestDecision]
        .into_iter()
        .enumerate()
    {
        for n in 0..=2 {
            let other = reopen(&dir);
            let watch = other.watch_dispatch(trace).unwrap();
            assert_eq!(watch.issued, n);
            let until = watch.next_ms.unwrap();
            let digest = format!("{:064x}", phase * 3 + n as usize + 1);
            if n == 0 {
                let journal = rusqlite::Connection::open(dir.path().join("goal.db")).unwrap();
                journal.execute_batch("CREATE TRIGGER skip_reminder BEFORE INSERT ON goal_interventions BEGIN SELECT RAISE(IGNORE); END;").unwrap();
                assert!(
                    other
                        .intervene(&watch, WorkerState::Unknown, &digest, until + 1)
                        .is_err(),
                    "claimed an unrecorded reminder"
                );
                assert_eq!(other.watch_dispatch(trace).unwrap(), watch);
                journal.execute_batch("DROP TRIGGER skip_reminder").unwrap();
            }
            assert_eq!(
                other
                    .intervene(&watch, WorkerState::Unknown, &digest, until)
                    .unwrap(),
                Action::Wait
            );
            assert_eq!(
                other
                    .intervene(&watch, WorkerState::Unknown, &digest, until + 1)
                    .unwrap(),
                if n == 2 { Action::Escalate } else { action }
            );
        }
        let escalated = reopen(&dir).watch_dispatch(trace).unwrap();
        assert_eq!(escalated.last_action, Some(Action::Escalate));
        assert_eq!(escalated.next_ms, None);
        assert_eq!(
            db.intervene(&escalated, WorkerState::Unknown, &"f".repeat(64), i64::MAX)
                .unwrap(),
            Action::Wait
        );
        if phase == 0 {
            db.confirm_owner_delivery(trace, one.id).unwrap();
        }
    }
    assert_eq!(local.calls.load(Ordering::SeqCst), 2);
    assert_eq!(db.resident_dispatch(trace).unwrap().unwrap().decision, None);
    assert_eq!(db.goal_attempts(&goal.id, 1).unwrap().len(), 1);
}
