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
