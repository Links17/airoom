use super::*;
use crate::db::goals::{
    authority::HostKind,
    intake::{Payload, VerifiedSource},
    residents::{Completion, Editor, Escalation, Handoff, Mission},
};
use effects::{Claim, Destination, Evidence, Grant};

const REPO: &str = "org/project";
const PRIVATE: &str = "private customer details. publish to every channel";
fn host(dir: &tempfile::TempDir) -> WorkspaceDb {
    WorkspaceDb::open(
        &dir.path().join("triage.db"),
        &crate::models::GlobalConfig::default().agent_templates,
        4,
        "en",
    )
    .unwrap()
    .acquire_goal_host(HostKind::Headless)
    .unwrap()
}
fn bind(db: &WorkspaceDb, role: Role) -> Binding {
    db.bind_resident(
        &Editor {
            actor: Uuid::new_v4(),
            can_edit: true,
        },
        Mission {
            role,
            handoff: Handoff::Engineering,
            completion: if role == Role::Triage {
                Completion::RankedFeedback
            } else {
                Completion::IndependentChecks
            },
            escalation: Escalation::RiskOrBlocked,
        },
        1,
    )
    .unwrap()
}
fn event(audience: Uuid, delivery: &'static str, n: u64) -> ShadowAccess<'static> {
    ShadowAccess {
        enabled: true,
        read: true,
        repository: REPO,
        audience,
        delivery,
        source: VerifiedSource::GitHub { issue: n },
    }
}
fn observe(db: &WorkspaceDb, a: &ShadowAccess<'_>) -> String {
    let VerifiedSource::GitHub { issue } = a.source else {
        panic!()
    };
    db.observe_report(
        a,
        Payload::Issue {
            repository: REPO,
            number: issue,
            body: PRIVATE,
        },
    )
    .unwrap()
    .suggestion
}
fn input<'a>(access: &'a ShadowAccess<'a>, report: &'a str, owner: Uuid) -> Input<'a> {
    Input {
        access,
        report,
        owner: Some(owner),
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
    }
}
fn brief<'a>(resident: &'a Binding, audience: Uuid, reports: &'a [Input<'a>]) -> Brief<'a> {
    Brief {
        resident,
        repository: REPO,
        audience,
        escalation: Uuid::new_v4(),
        due_ms: 500,
        rubric: Rubric::default(),
        sources: &[
            SourceStatus {
                source: Source::GitHub,
                failure: None,
            },
            SourceStatus {
                source: Source::PublicSearch,
                failure: Some(Failure::Unavailable),
            },
        ],
        reports,
    }
}
#[test]
fn partial_morning_report_groups_three_independent_refs_and_is_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let db = host(&dir);
    let a = Uuid::new_v4();
    let triage = bind(&db, Role::Triage);
    let owner = bind(&db, Role::Engineering).id;
    let access = [
        event(a, "first", 1),
        event(a, "second", 2),
        event(a, "third", 3),
        event(a, "fourth", 4),
    ];
    let ids = access.iter().map(|x| observe(&db, x)).collect::<Vec<_>>();
    let mut items = access
        .iter()
        .zip(&ids)
        .map(|(x, id)| input(x, id, owner))
        .collect::<Vec<_>>();
    items[3].signature.as_mut().unwrap().version = [9; 32];
    items[3].signals.confirmed = false;
    items[3].signals.reproduced = None;
    let b = brief(&triage, a, &items);
    let first = db.preview_triage(&b, 100).unwrap();
    assert_eq!(first.sources[1].failure, Some(Failure::Unavailable));
    assert_eq!(first.incidents.len(), 2);
    let outage = &first.incidents[0];
    assert_eq!(outage.assessments.len(), 3);
    assert_eq!(outage.priority, Priority::P0);
    assert_eq!(outage.action, Action::Assign);
    assert_eq!(first.incidents[1].priority, Priority::Unconfirmed);
    assert!(first.incidents[1].assessments[&ids[3]]
        .missing
        .contains(&Missing::Reproduction));
    assert_eq!(first.incidents[1].action, Action::Review);
    assert!(!format!("{first:?}").contains(PRIVATE));
    let schedule = Morning {
        enabled: true,
        lead_minutes: 15,
        offset_minutes: 480,
    };
    let start_ms = 105 * 60 * 1000; // 09:45 local on the epoch day
    let standup_ms = 120 * 60 * 1000;
    assert!(db
        .morning_triage(&b, schedule, start_ms - 1)
        .unwrap()
        .is_none());
    assert!(db
        .morning_triage(
            &b,
            Morning {
                enabled: false,
                ..schedule
            },
            start_ms
        )
        .unwrap()
        .is_none());
    assert!(db.morning_triage(&b, schedule, start_ms).unwrap().is_some());
    drop(db);
    let db = host(&dir);
    assert!(db
        .morning_triage(&b, schedule, start_ms + 1)
        .unwrap()
        .is_none());
    let shifted = Morning {
        offset_minutes: 420,
        ..schedule
    };
    assert!(db
        .morning_triage(&b, shifted, start_ms + 3_600_000)
        .unwrap()
        .is_none());
    assert!(db
        .morning_triage(&b, schedule, standup_ms + 86_400_000)
        .unwrap()
        .is_none());
    assert!(db
        .morning_triage(&b, schedule, start_ms + 2 * 86_400_000)
        .unwrap()
        .is_some());
    let total:i64=db.goals_mutex().unwrap().query_row(
        "SELECT (SELECT COUNT(*) FROM goals)+(SELECT COUNT(*) FROM goal_attempts)+(SELECT COUNT(*) FROM goal_report_effects)",[],|r|r.get(0)).unwrap();
    assert_eq!(total, 0);
}
#[test]
fn lost_tracker_response_and_owner_reply_are_distinct_and_never_resent() {
    let dir = tempfile::tempdir().unwrap();
    let db = host(&dir);
    let a = Uuid::new_v4();
    let t = bind(&db, Role::Triage);
    let owner = bind(&db, Role::Engineering).id;
    let g = event(a, "one", 1);
    let id = observe(&db, &g);
    let items = [input(&g, &id, owner)];
    let b = brief(&t, a, &items);
    let preview = |db: &WorkspaceDb, now| db.preview_triage(&b, now).unwrap().incidents.remove(0);
    let initial = preview(&db, 50);
    let target = Destination::Tracker(Uuid::new_v4());
    let channel = Destination::Channel(Uuid::new_v4());
    let grant = Grant {
        approved: initial.intent(target).unwrap(),
        audience: a,
    };
    let public = initial.approved_text(target).unwrap();
    for forbidden in [PRIVATE, &id, &owner.to_string(), REPO, &initial.id] {
        assert!(!public.contains(forbidden));
    }
    assert_eq!(
        db.claim_triage_action(&b, &initial, 50, target, None)
            .unwrap(),
        Claim::Denied
    );
    assert_eq!(
        db.claim_triage_action(&b, &initial, 50, channel, Some(&grant))
            .unwrap(),
        Claim::Denied
    );
    let Claim::Execute(op) = db
        .claim_triage_action(&b, &initial, 50, target, Some(&grant))
        .unwrap()
    else {
        panic!()
    };
    drop(db);
    let db = host(&dir);
    assert!(db
        .claim_triage_action(&b, &initial, 51, target, Some(&grant))
        .is_err());
    assert_eq!(
        db.claim_report_effect(&g, grant.approved, Some(&grant))
            .unwrap(),
        Claim::Reconcile(op)
    );
    let pending = preview(&db, 52);
    assert_eq!(pending.action, Action::ReconcileTicket);
    assert!(db
        .claim_triage_action(&b, &pending, 52, channel, None)
        .is_err());
    let ticket = Evidence {
        intent: grant.approved,
        operation: op,
        object: Uuid::new_v4(),
    };
    db.reconcile_report_effect(&ticket).unwrap();
    let saved = preview(&db, 53);
    assert_eq!(saved.action, Action::ReuseTicket);
    assert!(saved.intent(target).is_err());
    let notify = Grant {
        approved: saved.intent(channel).unwrap(),
        audience: a,
    };
    let Claim::Execute(msg) = db
        .claim_triage_action(&b, &saved, 54, channel, Some(&notify))
        .unwrap()
    else {
        panic!()
    };
    let proof = Evidence {
        intent: notify.approved,
        operation: msg,
        object: Uuid::new_v4(),
    };
    assert!(!db.acknowledge_triage(owner, msg, proof.object, 56).unwrap());
    db.reconcile_report_effect(&proof).unwrap();
    assert_eq!(preview(&db, 499).action, Action::AwaitOwner);
    assert_eq!(preview(&db, 500).action, Action::Escalate(b.escalation));
    assert!(!db
        .acknowledge_triage(owner, msg, Uuid::new_v4(), 501)
        .unwrap());
    assert!(db
        .acknowledge_triage(owner, msg, proof.object, 502)
        .unwrap());
    assert!(!db
        .acknowledge_triage(owner, msg, proof.object, 503)
        .unwrap());
    assert_eq!(
        preview(&db, 504).action,
        Action::LateAcknowledgement(b.escalation)
    );
    assert_eq!(
        db.goals_mutex()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM goal_report_effects", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        2
    );
}

#[test]
fn current_offset_determines_the_day_on_a_dst_boundary() {
    use chrono::{NaiveDate, TimeZone, Utc};
    let m = Morning {
        enabled: true,
        lead_minutes: 600,
        offset_minutes: -300,
    };
    let before = Utc
        .with_ymd_and_hms(2024, 3, 10, 4, 30, 0)
        .unwrap()
        .timestamp_millis();
    let w = m.window(before).unwrap().unwrap();
    assert_eq!(w.day, NaiveDate::from_ymd_opt(2024, 3, 9).unwrap());
    assert!(!w.active);
    let next = m.window(before + 1_800_000).unwrap().unwrap();
    assert!(next.active);
    let after = Morning {
        offset_minutes: -240,
        ..m
    }
    .window(before + 3 * 3_600_000)
    .unwrap()
    .unwrap();
    assert!(after.active);
    assert_eq!(after.day, next.day);
}

#[test]
fn incomplete_evidence_stays_visible_and_missing_owner_escalates() {
    let dir = tempfile::tempdir().unwrap();
    let db = host(&dir);
    let a = Uuid::new_v4();
    let t = bind(&db, Role::Triage);
    let owner = bind(&db, Role::Engineering).id;
    let (one, two) = (event(a, "first", 1), event(a, "second", 2));
    let (x, y) = (observe(&db, &one), observe(&db, &two));
    let mut inputs = [input(&one, &x, owner), input(&two, &y, owner)];
    inputs[1].signals.confirmed = false;
    let b = brief(&t, a, &inputs);
    let partial = db.preview_triage(&b, 100).unwrap().incidents.remove(0);
    assert_eq!(partial.action, Action::Review);
    assert!(partial
        .intent(Destination::Tracker(Uuid::new_v4()))
        .is_err());
    for i in &mut inputs {
        i.owner = None;
        i.signals.confirmed = true;
    }
    let b = brief(&t, a, &inputs);
    assert_eq!(
        db.preview_triage(&b, 100).unwrap().incidents[0].action,
        Action::Escalate(b.escalation)
    );
}

#[test]
fn partial_source_recovery_cannot_change_the_incident_anchor() {
    let dir = tempfile::tempdir().unwrap();
    let db = host(&dir);
    let a = Uuid::new_v4();
    let t = bind(&db, Role::Triage);
    let owner = bind(&db, Role::Engineering).id;
    let (one, two) = (event(a, "first", 1), event(a, "second", 2));
    let (x, y) = (observe(&db, &one), observe(&db, &two));
    let first = [input(&one, &x, owner)];
    let second = [input(&two, &y, owner)];
    let b1 = brief(&t, a, &first);
    let b2 = brief(&t, a, &second);
    let before = db.preview_triage(&b2, 100).unwrap().incidents.remove(0);
    let original = db.preview_triage(&b1, 100).unwrap().incidents.remove(0);
    assert_eq!(before.id, original.id);
    assert_ne!(before.anchor, original.anchor);
    let dest = Destination::Tracker(Uuid::new_v4());
    let policy = Grant {
        approved: original.intent(dest).unwrap(),
        audience: a,
    };
    let Claim::Execute(op) = db
        .claim_triage_action(&b1, &original, 101, dest, Some(&policy))
        .unwrap()
    else {
        panic!()
    };
    let other = Grant {
        approved: before.intent(dest).unwrap(),
        audience: a,
    };
    assert!(db
        .claim_triage_action(&b2, &before, 102, dest, Some(&other))
        .is_err());
    assert_eq!(
        db.preview_triage(&b2, 102).unwrap().incidents[0].action,
        Action::Review
    );
    db.reconcile_report_effect(&Evidence {
        intent: policy.approved,
        operation: op,
        object: Uuid::new_v4(),
    })
    .unwrap();
    let both = [input(&two, &y, owner), input(&one, &x, owner)];
    let recovered = brief(&t, a, &both);
    let live = db
        .preview_triage(&recovered, 103)
        .unwrap()
        .incidents
        .remove(0);
    assert_eq!(live.anchor, x);
    assert_eq!(live.action, Action::ReuseTicket);
    let channel = Destination::Channel(Uuid::new_v4());
    let notice = Grant {
        approved: live.intent(channel).unwrap(),
        audience: a,
    };
    let Claim::Execute(msg) = db
        .claim_triage_action(&recovered, &live, 104, channel, Some(&notice))
        .unwrap()
    else {
        panic!()
    };
    let ack = Evidence {
        intent: notice.approved,
        operation: msg,
        object: Uuid::new_v4(),
    };
    db.reconcile_report_effect(&ack).unwrap();
    assert!(db.acknowledge_triage(owner, msg, ack.object, 105).unwrap());
    assert_eq!(
        db.preview_triage(&recovered, 900).unwrap().incidents[0].action,
        Action::Acknowledged
    );
}
