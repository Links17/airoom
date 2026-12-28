use super::*;
use std::collections::BTreeSet;

#[test]
fn stale_plans() {
    let a = plan();
    let mut b = a.clone();

    b.checks.swap(0, 1);
    assert!(a.stale(&b).is_empty());

    b = a.clone();
    b.checks[0].verifier_version.push_str("-drift");
    assert_eq!(a.stale(&b), BTreeSet::from([0]));

    b = a.clone();
    b.candidate.manifest_digest.push_str("-changed");
    assert_eq!(a.stale(&b), BTreeSet::from([0, 1]));

    b = a.clone();
    b.candidate.snapshot.push_str("-changed");
    assert_eq!(a.stale(&b), BTreeSet::from([0, 1]));

    b = a.clone();
    b.candidate.tree.push_str("-changed");
    assert_eq!(a.stale(&b), BTreeSet::from([0, 1]));

    b = a.clone();
    b.candidate.sha.push_str("-changed");
    assert_eq!(a.stale(&b), BTreeSet::from([0, 1]));
}

#[test]
fn risk_requires_live_evidence() {
    let cases = [
        (Risk::Static, Mode::Offline, true),
        (Risk::Runtime, Mode::Offline, false),
        (Risk::Hardware, Mode::Offline, false),
        (Risk::Static, Mode::LiveRuntime, true),
        (Risk::Runtime, Mode::LiveRuntime, true),
        (Risk::Hardware, Mode::LiveRuntime, false),
        (Risk::Static, Mode::LiveDevice, false),
        (Risk::Runtime, Mode::LiveDevice, false),
        (Risk::Hardware, Mode::LiveDevice, true),
        (Risk::Static, Mode::Unavailable, false),
        (Risk::Runtime, Mode::Unavailable, false),
        (Risk::Hardware, Mode::Unavailable, false),
    ];
    for (risk, mode, expected) in cases {
        let msg = format!("{risk:?} on {mode:?}");
        assert_eq!(supports(risk, mode), expected, "{msg}");
    }
}
fn plan() -> Plan {
    let sha = "b".repeat(40);
    Plan {
        goal: "test".into(),
        revision: 1,
        candidate: Candidate {
            provider: "git".into(),
            snapshot: sha.clone(),
            sha,
            tree: "a".repeat(40),
            manifest_digest: "a".repeat(64),
            exported_from: None,
        },
        checks: (0..2)
            .map(|criterion| Check {
                criterion,
                name: format!("check{criterion}"),
                unit: format!("implementation{criterion}"),
                definition_digest: "e".repeat(64),
                risk: Risk::Static,
                environment: "fixture".into(),
                verifier_version: "v1".into(),
            })
            .collect(),
    }
}
#[test]
fn mandatory_checks_cannot_be_omitted_or_replaced_with_empty_definitions() {
    let mut p = plan();
    validate_checks(&p.checks, 2).unwrap();
    assert!(validate_checks(&p.checks[..1], 2).is_err());
    p.checks[1].criterion = 0;
    assert!(validate_checks(&p.checks, 2).is_err());
    p.checks[1].criterion = 1;
    p.checks[0].definition_digest.clear();
    assert!(validate_checks(&p.checks, 2).is_err());
}
