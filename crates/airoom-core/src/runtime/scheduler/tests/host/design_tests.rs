use super::*;
use crate::db::goals::residents::{
    ux::{Comparison, Kind, Layout, Panel, Policy},
    Completion, Editor, Escalation, Handoff, Mission, Role as R,
};
fn panel(id: &'static str, layout: Layout) -> Panel<'static> {
    Panel {
        id,
        name: id,
        layout,
        kind: Kind::Alternative,
        impact: "Review tasks",
        keyboard: "Ordered steps",
        narrow: "Single column",
        tradeoff: "More scrolling",
    }
}

#[test]
fn ux_choice_is_scoped_to_a_single_unit_and_design_generation() {
    let (dir, rt) = setup();
    let mut a = Project::open(&rt, dir.path(), "a");
    let mut spec = a.goal.spec.clone();
    spec.allowed_scope = vec!["ui/entry".into(), "backend".into()];
    a.goal = a
        .host
        .revise_goal(&a.goal.id, a.goal.version, spec)
        .unwrap();
    let actor = Uuid::new_v4();
    let designer = a
        .host
        .bind_resident(
            &Editor {
                actor,
                can_edit: true,
            },
            Mission {
                role: R::Ux,
                handoff: Handoff::Prototype,
                completion: Completion::DesignChoice,
                escalation: Escalation::RiskOrBlocked,
            },
            100,
        )
        .unwrap();
    let mut s = rt.goal_scheduler(budget()).unwrap();
    let mut units = jobs(3, Role::Worker);
    units[0].outputs = vec!["ui/entry".into()];
    units[1].outputs = vec!["backend".into()];
    units[2].outputs = units[0].outputs.clone();
    let rule = || Policy {
        unit: &units[0].id,
        paths: &units[0].outputs,
        criterion: 0,
        rationale: "User-visible inbox",
        resident: designer.id,
        authority: actor,
        visible: true,
    };
    let held = s
        .review_design(&a.workspace, &a.host, &a.goal, rule(), 0, None)
        .unwrap();
    assert!(held.ticket.is_none());
    for (unit, version) in [(&units[0], 1), (&units[2], 0)] {
        assert!(s
            .review_design(
                &a.workspace,
                &a.host,
                &a.goal,
                Policy {
                    unit: &unit.id,
                    visible: false,
                    ..rule()
                },
                version,
                None
            )
            .is_err());
    }
    a.add(&mut s, &units);
    assert!(s.reserve(&[a.route()]).unwrap().is_none());
    s.review_design(
        &a.workspace,
        &a.host,
        &a.goal,
        Policy {
            unit: &units[1].id,
            paths: &units[1].outputs,
            rationale: "Internal parsing",
            visible: false,
            ..rule()
        },
        0,
        None,
    )
    .unwrap();
    let backend = s.reserve(&[a.route()]).unwrap().unwrap();
    assert_eq!(backend.job.unit.id, units[1].id);
    s.settle(&a.host, &backend, clean(), Outcome::Aborted)
        .unwrap();
    assert!(s.reserve(&[a.route()]).unwrap().is_none());
    let mut cards = [
        panel("now", Layout::List),
        panel("next", Layout::Focus),
        panel("steps", Layout::Stages),
    ];
    cards[0].kind = Kind::Current;
    let scope = |name| Comparison {
        scope: name,
        baseline: &a.goal.spec.baseline_commit,
        panels: &cards,
    };
    let first = s
        .review_design(
            &a.workspace,
            &a.host,
            &a.goal,
            rule(),
            held.version,
            Some(&scope("Inbox")),
        )
        .unwrap();
    let replay = s
        .review_design(
            &a.workspace,
            &a.host,
            &a.goal,
            rule(),
            first.version,
            Some(&scope("Inbox")),
        )
        .unwrap();
    assert_eq!(first, replay);
    assert!(s.reserve(&[a.route()]).unwrap().is_none());
    assert!(a
        .host
        .choose_design(&a.goal, &first, designer.id, "next")
        .is_err());
    assert!(a
        .host
        .choose_design(&a.goal, &first, actor, "invented")
        .is_err());
    let mut other = first.clone();
    other.ticket.as_mut().unwrap().goal_id = "other".into();
    assert!(a
        .host
        .choose_design(&a.goal, &other, actor, "next")
        .is_err());
    let db = rt
        .goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .unwrap();
    db.execute_batch(
        "CREATE TRIGGER skip_selection BEFORE UPDATE ON goal_decisions
        BEGIN SELECT RAISE(IGNORE); END;",
    )
    .unwrap();
    let skipped = a.host.choose_design(&a.goal, &first, actor, "next");
    db.execute_batch("DROP TRIGGER skip_selection").unwrap();
    assert!(skipped.is_err(), "confirmed an unrecorded design choice");
    assert_eq!(
        a.host
            .design_review(&a.goal.id, a.goal.revision, &first.unit)
            .unwrap()
            .as_ref(),
        Some(&first)
    );
    let answer = a
        .host
        .choose_design(&a.goal, &first, actor, "next")
        .unwrap();
    assert_eq!(
        a.host
            .choose_design(&a.goal, &first, actor, "next")
            .unwrap(),
        answer
    );
    assert!(a
        .host
        .choose_design(&a.goal, &first, actor, "steps")
        .is_err());
    let newer = s
        .review_design(
            &a.workspace,
            &a.host,
            &a.goal,
            rule(),
            first.version,
            Some(&scope("New inbox")),
        )
        .unwrap();
    assert!(newer.invalidation.is_some());
    assert!(newer.ticket.as_ref().unwrap().generation > first.ticket.as_ref().unwrap().generation);
    assert!(a
        .host
        .choose_design(&a.goal, &first, actor, "next")
        .is_err());
    assert!(s.reserve(&[a.route()]).unwrap().is_none());
    let approved = a
        .host
        .choose_design(&a.goal, &newer, actor, "steps")
        .unwrap();
    let p = s.reserve(&[a.route()]).unwrap().unwrap();
    assert_eq!(p.job.unit.id, units[0].id);
    assert!(s
        .review_design(&a.workspace, &a.host, &a.goal, rule(), newer.version, None)
        .is_err());

    db.execute_batch(
        "CREATE TRIGGER skip_design_trace BEFORE INSERT ON goal_design_writers
        BEGIN SELECT RAISE(IGNORE); END;",
    )
    .unwrap();
    let u = &p.job.unit;
    let pin = a.host.design_ready(
        &a.goal.id,
        a.goal.revision,
        &u.id,
        &u.outputs,
        &u.refs,
        Some("test-run"),
    );
    db.execute_batch("DROP TRIGGER skip_design_trace").unwrap();
    assert!(
        pin.is_err(),
        "launched a design writer without a durable trace"
    );
    db.execute_batch(
        "CREATE TRIGGER skip_withdrawal BEFORE UPDATE ON goal_design_reviews
        BEGIN SELECT RAISE(IGNORE); END;",
    )
    .unwrap();
    assert!(
        a.host
            .withdraw_design(&a.goal, &approved, actor, "Layout changed")
            .is_err(),
        "claimed withdrawal while the original grant was still active"
    );
    assert_eq!(
        a.host
            .design_review(&a.goal.id, a.goal.revision, &approved.unit)
            .unwrap()
            .as_ref(),
        Some(&approved)
    );
    db.execute_batch("DROP TRIGGER skip_withdrawal").unwrap();

    let withdrawn = a
        .host
        .withdraw_design(&a.goal, &approved, actor, "Layout changed")
        .unwrap();
    assert_eq!(withdrawn.invalidation.as_deref(), Some("Layout changed"));
    assert!(s.observe(&a.host, &p, Phase::Running).is_err());
    s.settle(&a.host, &p, clean(), Outcome::Aborted).unwrap();
    assert!(s.reserve(&[a.route()]).unwrap().is_none());
}

pub(super) fn approved(
    s: &mut Scheduler<'_>,
    a: &Project,
    unit: &Unit,
) -> crate::db::goals::residents::ux::Review {
    let actor = Uuid::new_v4();
    let designer = a
        .host
        .bind_resident(
            &Editor {
                actor,
                can_edit: true,
            },
            Mission {
                role: R::Ux,
                handoff: Handoff::Prototype,
                completion: Completion::DesignChoice,
                escalation: Escalation::RiskOrBlocked,
            },
            100,
        )
        .unwrap();
    let mut cards = [
        panel("now", Layout::List),
        panel("next", Layout::Focus),
        panel("steps", Layout::Stages),
    ];
    cards[0].kind = Kind::Current;

    let r = s
        .review_design(
            &a.workspace,
            &a.host,
            &a.goal,
            Policy {
                unit: &unit.id,
                paths: &unit.outputs,
                criterion: 1,
                rationale: "Visible result",
                resident: designer.id,
                authority: actor,
                visible: true,
            },
            0,
            Some(&Comparison {
                scope: "Result",
                baseline: &a.goal.spec.baseline_commit,
                panels: &cards,
            }),
        )
        .unwrap();
    a.host.choose_design(&a.goal, &r, actor, "next").unwrap()
}
