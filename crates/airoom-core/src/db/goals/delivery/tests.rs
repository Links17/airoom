use super::*;
use Action::*;
use Preview::*;
fn setup() -> (Policy, Observation) {
    let route = Route {
        repository: "fixture/demo".into(),
        target: "integration".into(),
        source: "goals/test".into(),
        base: "a".repeat(40),
        head: "b".repeat(40),
        policy_version: 4,
        risk: "low".into(),
    };
    let allowed = BTreeSet::from([Publish, Open, RequestReview, Merge]);
    let p = Policy {
        route: route.clone(),
        reviewer: "engineering".into(),
        allowed: allowed.clone(),
        required: BTreeSet::from(["mobile".into(), "desktop".into()]),
        method: MergeMethod::Queue,
    };
    (
        p,
        Observation {
            route,
            permissions: allowed,
            remote: Remote::NoBranch,
        },
    )
}
fn pull(p: &Policy, review: Review) -> Remote {
    Remote::Pull {
        number: 8,
        review,
        unresolved: false,
        protected_rejection: false,
        queued: false,
        current_integration: Some("d".repeat(40)),
        platform_ready: true,
        integration: Some(Integration {
            head: p.route.head.clone(),
            base: p.route.base.clone(),
            sha: "d".repeat(40),
            passed: p.required.clone(),
        }),
    }
}
fn approval(p: &Policy) -> Review {
    Review::Approved {
        reviewer: p.reviewer.clone(),
        head: p.route.head.clone(),
    }
}

#[test]
fn local_only_and_per_operation_permissions() {
    let (mut p, mut o) = setup();
    for boundary in ["local", "other", "", "github"] {
        assert_eq!(assess(boundary, &p, &o), LocalOnly)
    }
    assert_eq!(assess("github-pr", &p, &o), Proposed(Publish));
    o.remote = Remote::NoPull;
    assert_eq!(assess("github-pr", &p, &o), Proposed(Open));
    o.remote = pull(&p, Review::NotRequested);
    assert_eq!(assess("github-pr", &p, &o), Proposed(RequestReview));
    o.permissions.remove(&RequestReview);
    assert!(matches!(assess("github-pr", &p, &o), Blocked(_)));
    o.remote = pull(&p, approval(&p));
    assert!(matches!(assess("github-pr", &p, &o), Blocked(_)));
    assert_eq!(assess("github-merge", &p, &o), Proposed(Merge));
    p.allowed.remove(&Merge);
    assert!(matches!(assess("github-merge", &p, &o), Blocked(_)));
}
#[test]
fn stale_review_changes_outage_and_wrong_route_block() {
    let (p, mut o) = setup();
    o.remote = pull(&p, Review::ChangesRequested);
    assert_eq!(assess("github-merge", &p, &o), NeedsRepair);
    o.remote = pull(&p, Review::Pending);
    assert_eq!(assess("github-merge", &p, &o), AwaitReview);
    for review in [
        Review::Unavailable,
        Review::Approved {
            reviewer: p.reviewer.clone(),
            head: "c".repeat(40),
        },
        Review::Approved {
            reviewer: "someone-else".into(),
            head: p.route.head.clone(),
        },
    ] {
        o.remote = pull(&p, review);
        assert!(matches!(assess("github-merge", &p, &o), Blocked(_)))
    }
    o.remote = pull(&p, approval(&p));
    o.route.policy_version += 1;
    assert!(matches!(assess("github-merge", &p, &o), Blocked(_)));
    o.route = p.route.clone();
    o.route.repository = "different/repo".into();
    assert!(matches!(assess("github-merge", &p, &o), Blocked(_)));
}
#[test]
fn missing_integration_checks_protection_and_queue_do_not_grant_merge() {
    let (p, mut o) = setup();
    for n in 0..9 {
        o.remote = pull(&p, approval(&p));
        let Remote::Pull {
            integration,
            current_integration,
            platform_ready,
            protected_rejection,
            unresolved,
            queued,
            ..
        } = &mut o.remote
        else {
            unreachable!()
        };
        match n {
            0 => *integration = None,
            1 => integration.as_mut().unwrap().passed.clear(),
            2 => integration.as_mut().unwrap().head = "c".repeat(40),
            3 => integration.as_mut().unwrap().base = "c".repeat(40),
            4 => *protected_rejection = true,
            5 => *unresolved = true,
            6 => *queued = true,
            7 => *current_integration = Some("e".repeat(40)),
            _ => *platform_ready = false,
        }
        let result = assess("github-merge", &p, &o);
        match n {
            5 => assert_eq!(result, NeedsRepair),
            6 => assert_eq!(result, Queued),
            _ => assert!(matches!(result, Blocked(_))),
        }
    }
}
#[test]
fn queued_status_cannot_expand_permissions() {
    let (p, mut o) = setup();
    o.remote = pull(&p, approval(&p));
    if let Remote::Pull { queued, .. } = &mut o.remote {
        *queued = true
    }
    assert!(matches!(assess("github-pr", &p, &o), Blocked(_)));
    o.permissions.remove(&Merge);
    assert!(matches!(assess("github-merge", &p, &o), Blocked(_)));
}
