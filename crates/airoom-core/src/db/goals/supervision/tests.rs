use super::*;

fn dispatch(owner: Uuid) -> Dispatch {
    Dispatch {
        id: Uuid::new_v4(),
        trace: "t".into(),
        owner,
        goal: "g".into(),
        revision: 1,
        generation: None,
        limits: Limits {
            ack_ms: 10,
            progress_ms: 20,
            delivery_ms: 30,
            verification_ms: 40,
        },
        created_ms: 100,
        ack_ms: None,
        evidence: None,
        progress_ms: None,
        terminal_ms: None,
        success: None,
        delivered_ms: None,
        decision: None,
        decided_ms: None,
    }
}
fn digest(c: char) -> String {
    c.to_string().repeat(64)
}

#[test]
fn fake_time_stages_and_stalled_vs_slow_evidence() {
    let owner = Uuid::new_v4();
    let mut d = dispatch(owner);
    assert_eq!(
        d.inspect(105),
        Inspection {
            stage: Stage::Acknowledge,
            deadline_ms: Some(110),
            overdue: false
        }
    );
    assert!(d.inspect(111).overdue);
    assert!(d.apply(Event::Acknowledge, 105).is_ok());
    let a = digest('a');
    let b = digest('b');
    assert!(d.apply(Event::Progress(a.clone()), 106).is_ok());
    assert_eq!(d.inspect(126).deadline_ms, Some(126));
    assert!(d.apply(Event::Progress(a), 120).is_ok());
    assert_eq!(
        d.inspect(126),
        Inspection {
            stage: Stage::Work,
            deadline_ms: Some(126),
            overdue: false
        }
    );
    assert!(d.inspect(127).overdue);
    assert!(d.apply(Event::Progress(b), 120).is_ok());
    assert_eq!(
        d.inspect(140),
        Inspection {
            stage: Stage::Work,
            deadline_ms: Some(140),
            overdue: false
        }
    );
    assert!(d.inspect(141).overdue);
}

#[test]
fn terminal_lost_delivery() {
    let owner = Uuid::new_v4();
    let mut d = dispatch(owner);
    assert!(d.apply(Event::Acknowledge, 105).is_ok());
    assert!(d.apply(Event::Terminal(true), 106).is_ok());
    assert_eq!(
        d.inspect(116),
        Inspection {
            stage: Stage::Deliver,
            deadline_ms: Some(136),
            overdue: false
        }
    );
    assert_eq!(
        d.inspect(137),
        Inspection {
            stage: Stage::Deliver,
            deadline_ms: Some(136),
            overdue: true
        }
    );
    assert_eq!(d.decision, None);
}

#[test]
fn acceptance_lost() {
    let owner = Uuid::new_v4();
    let mut d = dispatch(owner);
    assert!(d.apply(Event::Acknowledge, 105).is_ok());
    assert!(d.apply(Event::Terminal(true), 106).is_ok());
    assert!(d.apply(Event::Deliver(owner), 107).is_ok());
    assert_eq!(
        d.inspect(147),
        Inspection {
            stage: Stage::Verify,
            deadline_ms: Some(147),
            overdue: false
        }
    );
    assert_eq!(
        d.inspect(148),
        Inspection {
            stage: Stage::Verify,
            deadline_ms: Some(147),
            overdue: true
        }
    );
    assert_eq!(d.decision, None);
}

#[test]
fn wrong_owner() {
    let owner = Uuid::new_v4();
    let other = Uuid::new_v4();
    let mut d = dispatch(owner);
    assert!(d.apply(Event::Acknowledge, 105).is_ok());
    assert!(d.apply(Event::Terminal(true), 106).is_ok());
    assert!(d.apply(Event::Deliver(other), 107).is_err());
    assert!(d.apply(Event::Deliver(owner), 107).is_ok());
    assert!(d
        .apply(Event::Decide(other, Decision::Accepted), 108)
        .is_err());
    assert!(d
        .apply(Event::Decide(owner, Decision::Accepted), 108)
        .is_ok());
    assert_eq!(d.inspect(200).stage, Stage::Settled);
}

#[test]
fn rejected_failure() {
    let owner = Uuid::new_v4();
    let mut d = dispatch(owner);
    assert!(d.apply(Event::Acknowledge, 105).is_ok());
    assert!(d.apply(Event::Terminal(false), 106).is_ok());
    assert!(d.apply(Event::Deliver(owner), 107).is_ok());
    assert!(d
        .apply(Event::Decide(owner, Decision::Accepted), 108)
        .is_err());
    assert!(d
        .apply(Event::Decide(owner, Decision::Rejected), 108)
        .is_ok());
    assert_eq!(d.decision, Some(Decision::Rejected));
}

#[test]
fn replay_does_not_reset() {
    let owner = Uuid::new_v4();
    let mut d = dispatch(owner);
    let a = digest('a');
    assert!(d.apply(Event::Acknowledge, 105).is_ok());
    assert!(d.apply(Event::Progress(a.clone()), 106).is_ok());
    assert!(d.apply(Event::Progress(a), 120).is_ok());
    assert!(d.apply(Event::Acknowledge, 130).is_ok());
    assert_eq!(d.ack_ms, Some(105));
    assert_eq!(d.progress_ms, Some(106));
    assert_eq!(d.inspect(127).deadline_ms, Some(126));
    assert!(d.inspect(127).overdue);
}

#[cfg(test)]
mod intervention_tests {
    use super::*;

    #[test]
    fn recycled_worker_identity_is_not_trusted() {
        let owner = Uuid::new_v4();
        let mut d = dispatch(owner);
        let key = RunKey {
            host: Uuid::new_v4(),
            instance: Uuid::new_v4(),
        };
        let other = RunKey {
            host: Uuid::new_v4(),
            instance: Uuid::new_v4(),
        };
        let now = d.created_ms + d.limits.ack_ms + 1;
        assert_eq!(
            advise(
                &d,
                key,
                Observation::Stopped(other),
                Control::Running,
                0,
                0,
                now
            ),
            Action::Inspect
        );
        assert_eq!(
            advise(
                &d,
                key,
                Observation::Stopped(key),
                Control::Running,
                0,
                0,
                now
            ),
            Action::Retry
        );
        d.generation = Some(1);
        assert_eq!(
            advise(
                &d,
                key,
                Observation::Stopped(key),
                Control::Running,
                0,
                0,
                now
            ),
            Action::Escalate
        );
    }

    #[test]
    fn stalled_work_differs_from_fresh_progress() {
        let key = RunKey {
            host: Uuid::new_v4(),
            instance: Uuid::new_v4(),
        };
        let mut d = dispatch(Uuid::new_v4());
        d.apply(Event::Acknowledge, 100).unwrap();
        d.apply(Event::Progress(digest('a')), 105).unwrap();
        assert_eq!(
            advise(
                &d,
                key,
                Observation::Running(key),
                Control::Running,
                0,
                0,
                106
            ),
            Action::Wait
        );
        let stalled = 106 + d.limits.progress_ms;
        assert_eq!(
            advise(
                &d,
                key,
                Observation::Running(key),
                Control::Running,
                0,
                0,
                stalled
            ),
            Action::RequestStop
        );
        assert_eq!(
            advise(
                &d,
                key,
                Observation::Running(key),
                Control::Running,
                0,
                1,
                stalled
            ),
            Action::Escalate
        );
    }

    #[test]
    fn late_delivery_and_bounded_retries() {
        let key = RunKey {
            host: Uuid::new_v4(),
            instance: Uuid::new_v4(),
        };
        let mut d = dispatch(Uuid::new_v4());
        d.apply(Event::Acknowledge, 100).unwrap();
        d.apply(Event::Terminal(true), 105).unwrap();
        let late = d.terminal_ms.unwrap() + d.limits.delivery_ms + 1;
        assert_eq!(
            advise(&d, key, Observation::Unknown, Control::Running, 0, 0, late),
            Action::Redeliver
        );
        assert_eq!(
            advise(&d, key, Observation::Unknown, Control::Running, 0, 2, late),
            Action::Escalate
        );
        let mut w = dispatch(Uuid::new_v4());
        let now = w.created_ms + w.limits.ack_ms + 1;
        assert_eq!(
            advise(
                &w,
                key,
                Observation::Stopped(key),
                Control::Running,
                MAX_RETRIES,
                0,
                now
            ),
            Action::Escalate
        );
        w.generation = Some(9);
        assert_eq!(
            advise(
                &w,
                key,
                Observation::Stopped(key),
                Control::Running,
                0,
                0,
                now
            ),
            Action::Escalate
        );
    }

    #[test]
    fn unknown_lease_and_controls_override_counters() {
        let key = RunKey {
            host: Uuid::new_v4(),
            instance: Uuid::new_v4(),
        };
        let d = dispatch(Uuid::new_v4());
        let now = d.created_ms + d.limits.ack_ms + 1;
        assert_eq!(
            advise(
                &d,
                key,
                Observation::Unknown,
                Control::Running,
                MAX_RETRIES,
                2,
                now
            ),
            Action::Inspect
        );
        assert_eq!(
            advise(
                &d,
                key,
                Observation::Unknown,
                Control::Paused,
                MAX_RETRIES,
                2,
                now
            ),
            Action::Wait
        );
        assert_eq!(
            advise(
                &d,
                key,
                Observation::Unknown,
                Control::Cancelled,
                MAX_RETRIES,
                2,
                now
            ),
            Action::Wait
        );
    }
}

#[test]
fn replay_does_not_mask_a_missing_dispatch_or_a_suppressed_write() {
    let mut db = rusqlite::Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE goal_attempts(trace TEXT PRIMARY KEY);
        INSERT INTO goal_attempts(trace) VALUES('t');",
    )
    .unwrap();
    store::migrate(&db).unwrap();
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let mut state = dispatch(Uuid::new_v4());
    assert!(store::save(&tx, &state).is_err());
    tx.execute(
        "INSERT INTO goal_dispatches(trace,id,state_json) VALUES(?1,?2,?3)",
        rusqlite::params![
            state.trace,
            state.id.to_string(),
            serde_json::to_string(&state).unwrap()
        ],
    )
    .unwrap();
    let before = tx.total_changes();
    store::save(&tx, &state).unwrap();
    assert_eq!(tx.total_changes(), before);
    tx.execute_batch(
        "CREATE TRIGGER suppress BEFORE UPDATE ON goal_dispatches BEGIN SELECT RAISE(IGNORE); END;",
    )
    .unwrap();
    state.apply(Event::Acknowledge, 101).unwrap();
    assert!(store::save(&tx, &state).is_err());
}
