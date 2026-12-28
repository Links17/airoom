use super::*;
use crate::db::goals::{authority::HostKind, recovery::effects::*};

#[test]
fn lost_tracker_response_and_delayed_ack_use_the_original_operation_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db = open(&dir);
    let mut g = github(Uuid::new_v4());
    let s = db.observe_report(&g, report()).unwrap().suggestion;
    let target = Uuid::new_v4();
    let ticket = Intent {
        report: &s,
        target: Destination::Tracker(target),
        digest: [8; 32],
    };
    let message_request = Intent {
        target: Destination::Channel(target),
        ..ticket
    };
    let approve = |approved| Grant {
        approved,
        audience: g.audience,
    };
    assert!(db
        .claim_report_effect(&g, ticket, Some(&approve(ticket)))
        .is_err());
    let host = db.acquire_goal_host(HostKind::Headless).unwrap();
    assert_eq!(
        host.claim_report_effect(&g, ticket, None).unwrap(),
        Claim::Denied
    );
    assert_eq!(
        host.claim_report_effect(&g, message_request, Some(&approve(ticket)))
            .unwrap(),
        Claim::Denied
    );
    assert_eq!(count(&db, "goal_report_effects"), 0);
    assert_eq!(
        db.report_effects(&g, &s).unwrap(),
        Progress {
            ticket: State::Denied,
            message: State::Denied
        }
    );
    let Claim::Execute(op) = host
        .claim_report_effect(&g, ticket, Some(&approve(ticket)))
        .unwrap()
    else {
        panic!()
    };
    let Claim::Execute(notification) = host
        .claim_report_effect(&g, message_request, Some(&approve(message_request)))
        .unwrap()
    else {
        panic!()
    };
    assert_ne!(op, notification);
    drop(host);
    drop(db);
    let db = open(&dir);
    let host = db.acquire_goal_host(HostKind::Embedded).unwrap();
    assert_eq!(
        db.report_effects(&g, &s).unwrap(),
        Progress {
            ticket: State::Unconfirmed,
            message: State::Unconfirmed
        }
    );
    let f = message(g.audience, Some(8));
    assert_eq!(db.observe_report(&f, forwarded()).unwrap().suggestion, s);
    assert_eq!(
        host.claim_report_effect(&f, ticket, Some(&approve(ticket)))
            .unwrap(),
        Claim::Reconcile(op)
    );
    let altered = Intent {
        digest: [9; 32],
        ..ticket
    };
    assert!(host
        .claim_report_effect(&g, altered, Some(&approve(altered)))
        .is_err());
    let redirect = Intent {
        target: Destination::Tracker(Uuid::new_v4()),
        ..ticket
    };
    assert!(host
        .claim_report_effect(&g, redirect, Some(&approve(redirect)))
        .is_err());
    let proof = Evidence {
        intent: ticket,
        operation: op,
        object: Uuid::new_v4(),
    };
    assert!(host
        .reconcile_report_effect(&Evidence {
            intent: message_request,
            ..proof
        })
        .is_err());
    host.reconcile_report_effect(&proof).unwrap();
    host.reconcile_report_effect(&proof).unwrap();
    assert!(host
        .reconcile_report_effect(&Evidence {
            object: Uuid::new_v4(),
            ..proof
        })
        .is_err());
    assert_eq!(
        host.claim_report_effect(&g, ticket, Some(&approve(ticket)))
            .unwrap(),
        Claim::Finished {
            operation: op,
            object: proof.object
        }
    );
    assert_eq!(
        db.report_effects(&g, &s).unwrap(),
        Progress {
            ticket: State::Recorded,
            message: State::Unconfirmed
        }
    );
    g.enabled = false;
    assert!(db.report_effects(&g, &s).is_err());
    assert!(host
        .claim_report_effect(&g, message_request, Some(&approve(message_request)))
        .is_err());
    let late = Evidence {
        intent: message_request,
        operation: notification,
        object: Uuid::new_v4(),
    };
    host.reconcile_report_effect(&late).unwrap();
    assert_eq!(
        host.claim_report_effect(&f, message_request, Some(&approve(message_request)))
            .unwrap(),
        Claim::Finished {
            operation: notification,
            object: late.object
        }
    );
    assert_eq!(count(&db, "goal_report_effects"), 2);
    assert_eq!(count(&db, "goal_attempts"), 0);
}

#[test]
fn scope_requires_the_exact_authenticated_delivery_even_for_two_linked_messages() {
    let dir = tempfile::tempdir().unwrap();
    let host = open(&dir).acquire_goal_host(HostKind::Embedded).unwrap();
    let mut first = message(Uuid::new_v4(), Some(8));
    let s = host.observe_report(&first, forwarded()).unwrap().suggestion;
    let second = ShadowAccess {
        delivery: "f-2",
        source: VerifiedSource::Feishu {
            tenant: "t",
            chat: "c",
            message: "other",
            forwarded_issue: Some(8),
        },
        ..message(first.audience, Some(8))
    };
    let p = Payload::Message {
        tenant: "t",
        chat: "c",
        message: "other",
        body: "two",
    };
    assert_eq!(s, host.observe_report(&second, p).unwrap().suggestion);
    let request = Intent {
        report: &s,
        target: Destination::Channel(Uuid::new_v4()),
        digest: [4; 32],
    };
    let grant = Grant {
        approved: request,
        audience: first.audience,
    };
    first.delivery = "f-2";
    assert!(host
        .claim_report_effect(&first, request, Some(&grant))
        .is_err());
    first.delivery = "f-1";
    host.goals_mutex()
        .unwrap()
        .execute("DELETE FROM goal_source_links", [])
        .unwrap();
    assert!(host
        .claim_report_effect(&first, request, Some(&grant))
        .is_err());
    assert_eq!(
        host.observe_report(&first, forwarded()).unwrap().outcome,
        Outcome::Replayed
    );
    let gate = std::sync::Barrier::new(2);
    let claim = || {
        gate.wait();
        host.claim_report_effect(&first, request, Some(&grant))
            .unwrap()
    };
    let (a, b) = std::thread::scope(|scope| {
        let x = scope.spawn(claim);
        let y = claim();
        (x.join().unwrap(), y)
    });
    assert!(
        matches!((a,b),(Claim::Execute(x),Claim::Reconcile(y))|(Claim::Reconcile(y),Claim::Execute(x)) if x==y)
    );
}
