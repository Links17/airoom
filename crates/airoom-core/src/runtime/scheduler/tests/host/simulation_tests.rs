use super::super::super::simulations::{
    Adapter, Capabilities, Deployment, Device, Observation, Plan, Status,
};
use super::*;

fn capabilities() -> Capabilities {
    Capabilities {
        supported: true,
        opted_in: true,
        deployment_plugin: true,
        device_plugin: true,
    }
}
fn fixture(plan: &Plan, id: &str) -> Unit {
    let mut v = unit(id, id, Role::Verify);
    v.refs = vec![plan.reference().unwrap()];
    v.exclusive = vec![plan.resource()];
    v
}
fn deployment() -> Plan {
    Plan::TestDeployment {
        environment: "lab".into(),
        revision: "v2".into(),
    }
}
fn device() -> Plan {
    Plan::DeviceCheck {
        identity: "board1".into(),
        firmware: "v1".into(),
    }
}
#[test]
fn deployment_observation_survives_owner_restart_without_replay() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let mut s = rt.goal_scheduler(budget()).unwrap();
    let plan = deployment();
    a.add(&mut s, &[fixture(&plan, "trial")]);
    let p = s.reserve(&[a.route()]).unwrap().unwrap();
    s.observe(&a.host, &p, Phase::Running).unwrap();
    let c = capabilities();
    let mut fake = Deployment {
        drop_reply: true,
        observed_revision: Some("v2".into()),
        healthy: true,
        rollback_eligible: true,
        ..Default::default()
    };
    let first = s
        .simulate(&a.host, &p, &plan, &c, Adapter::Deployment(&mut fake))
        .unwrap();
    assert_eq!(first.status, Status::Pending);
    assert!(s.settle(&a.host, &p, clean(), Outcome::Aborted).is_err());
    drop(a.host);
    drop(s);
    let host = rt
        .acquire_goal_host(&a.workspace, HostKind::Headless)
        .unwrap();
    let mut s = rt.goal_scheduler(budget()).unwrap();
    assert!(s
        .simulate(&host, &p, &plan, &c, Adapter::Deployment(&mut fake))
        .is_err());
    s.observe(&host, &p, Phase::Unconfirmed).unwrap();
    assert_eq!(s.simulation_receipt(p.id).unwrap().unwrap(), first);
    let record = s
        .simulate(&host, &p, &plan, &c, Adapter::Deployment(&mut fake))
        .unwrap();
    assert_eq!(record.schema, 1);
    assert_eq!(record.status, Status::SimulatedPass);
    assert_eq!(record.observations.len(), 2);
    assert_eq!(record.observations[0], Observation::Lost);
    assert_eq!(
        s.simulate(&host, &p, &plan, &c, Adapter::Deployment(&mut fake))
            .unwrap(),
        record
    );
    assert_eq!(fake.launches, 1);
    assert!(s
        .settle(
            &host,
            &p,
            clean(),
            Outcome::Complete {
                digest: record.digest().unwrap(),
                retain: false
            }
        )
        .is_err());
    s.settle(&host, &p, clean(), Outcome::Aborted).unwrap();
    assert_eq!(s.simulation_receipt(p.id).unwrap().unwrap(), record);
}

#[test]
fn checks_are_isolated_and_fail_closed() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let mut s = rt.goal_scheduler(budget()).unwrap();
    let plan = deployment();
    let trials = [
        ("v1", true, true, Status::RevisionMismatch),
        ("v2", false, true, Status::Unhealthy),
        ("v2", true, false, Status::RollbackUnavailable),
    ];
    a.add(
        &mut s,
        &(0..3)
            .map(|i| fixture(&plan, &format!("trial{i}")))
            .collect::<Vec<_>>(),
    );
    for (revision, healthy, rollback_eligible, expected) in trials {
        let p = s.reserve(&[a.route()]).unwrap().unwrap();
        s.observe(&a.host, &p, Phase::Running).unwrap();
        let mut fake = Deployment {
            observed_revision: Some(revision.into()),
            healthy,
            rollback_eligible,
            ..Default::default()
        };
        for blocked in [
            Capabilities::default(),
            Capabilities {
                supported: false,
                ..capabilities()
            },
            Capabilities {
                deployment_plugin: false,
                ..capabilities()
            },
        ] {
            assert!(s
                .simulate(&a.host, &p, &plan, &blocked, Adapter::Deployment(&mut fake))
                .is_err());
        }
        assert_eq!(fake.launches, 0);
        assert!(s.simulation_receipt(p.id).unwrap().is_none());
        let receipt = s
            .simulate(
                &a.host,
                &p,
                &plan,
                &capabilities(),
                Adapter::Deployment(&mut fake),
            )
            .unwrap();
        assert_eq!(receipt.status, expected);
        assert_eq!(fake.launches, 1);
        s.settle(&a.host, &p, clean(), Outcome::Aborted).unwrap();
    }
}

#[test]
fn device_disconnect_holds_the_exclusive_identity_across_workspaces() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let b = Project::open(&rt, dir.path(), "b");
    let mut s = rt.goal_scheduler(budget()).unwrap();
    let plan = device();
    a.add(&mut s, &[fixture(&plan, "check")]);
    let p = s.reserve(&[a.route()]).unwrap().unwrap();
    s.observe(&a.host, &p, Phase::Running).unwrap();
    let c = capabilities();
    let mut fake = Device {
        firmware: "v1".into(),
        passed: true,
        ..Default::default()
    };
    let blocked = Capabilities {
        device_plugin: false,
        ..capabilities()
    };
    assert!(s
        .simulate(&a.host, &p, &plan, &blocked, Adapter::Device(&mut fake))
        .is_err());
    let receipt = s
        .simulate(&a.host, &p, &plan, &c, Adapter::Device(&mut fake))
        .unwrap();
    assert_eq!(receipt.status, Status::Incomplete);
    assert!(s.settle(&a.host, &p, clean(), Outcome::Aborted).is_err());
    let mut writer = unit("writer", "device", Role::Worker);
    writer.exclusive = vec![plan.resource()];
    writer.outputs = vec!["src".into()];
    b.add(
        &mut s,
        &[writer, unit("other", "independent", Role::Verify)],
    );
    drop(s);
    let mut s = rt.goal_scheduler(budget()).unwrap();
    fake.connected_identity = Some("another".into());
    let wrong = s
        .simulate(&a.host, &p, &plan, &c, Adapter::Device(&mut fake))
        .unwrap();
    assert_eq!(wrong.status, Status::Incomplete);
    assert!(s.settle(&a.host, &p, clean(), Outcome::Aborted).is_err());
    let routes = [a.route(), b.route()];
    let unrelated = s.reserve(&routes).unwrap().unwrap();
    assert_eq!(unrelated.job.unit.id, "other");
    s.settle(&b.host, &unrelated, clean(), Outcome::Aborted)
        .unwrap();
    assert!(s.reserve(&routes).unwrap().is_none());
    fake.connected_identity = Some("board1".into());
    let done = s
        .simulate(&a.host, &p, &plan, &c, Adapter::Device(&mut fake))
        .unwrap();
    assert_eq!(done.status, Status::IdentityReconciled);
    assert_eq!(done.observations.len(), 3);
    assert_eq!(fake.launches, 1);
    assert!(s
        .settle(
            &a.host,
            &p,
            clean(),
            Outcome::Complete {
                digest: done.digest().unwrap(),
                retain: false
            }
        )
        .is_err());
    s.settle(&a.host, &p, clean(), Outcome::Aborted).unwrap();
    assert_eq!(s.reserve(&routes).unwrap().unwrap().job.unit.id, "writer");
}

#[test]
fn persisted_claim_cannot_certify_an_unrelated_matching_revision() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let mut s = rt.goal_scheduler(budget()).unwrap();
    let plan = deployment();
    a.add(&mut s, &[fixture(&plan, "pending")]);
    let p = s.reserve(&[a.route()]).unwrap().unwrap();
    s.observe(&a.host, &p, Phase::Running).unwrap();
    let pending = super::super::super::simulations::Receipt {
        schema: 1,
        ticket: p.id,
        job: p.job.clone(),
        plan: plan.clone(),
        status: Status::Pending,
        observations: vec![],
    };
    s.db.execute(
        "INSERT INTO admission_simulations VALUES(?1,?2)",
        params![p.id.to_string(), serde_json::to_string(&pending).unwrap()],
    )
    .unwrap();
    let c = capabilities();
    let mut fake = Deployment {
        observed_ticket: Some(Uuid::new_v4()),
        observed_revision: Some("v2".into()),
        healthy: true,
        rollback_eligible: true,
        ..Default::default()
    };
    assert_eq!(
        s.simulate(&a.host, &p, &plan, &c, Adapter::Deployment(&mut fake))
            .unwrap()
            .status,
        Status::Pending
    );
    assert!(s.settle(&a.host, &p, clean(), Outcome::Aborted).is_err());
    fake.observed_ticket = Some(p.id);
    assert_eq!(
        s.simulate(&a.host, &p, &plan, &c, Adapter::Deployment(&mut fake))
            .unwrap()
            .status,
        Status::SimulatedPass
    );
    assert_eq!(fake.launches, 0);
    s.settle(&a.host, &p, clean(), Outcome::Aborted).unwrap();
}

#[test]
fn simulated_device_check_is_versioned_but_never_delivery_credit() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let mut s = rt.goal_scheduler(budget()).unwrap();
    let plan = device();
    a.add(
        &mut s,
        &[
            fixture(&plan, "mismatch"),
            fixture(&plan, "failed"),
            fixture(&plan, "passed"),
        ],
    );
    let mut digests = BTreeSet::new();
    for (firmware, passed, status) in [
        ("v0", true, Status::RevisionMismatch),
        ("v1", false, Status::CheckFailed),
        ("v1", true, Status::SimulatedPass),
    ] {
        let p = s.reserve(&[a.route()]).unwrap().unwrap();
        s.observe(&a.host, &p, Phase::Running).unwrap();
        let c = capabilities();
        let mut fake = Device {
            connected_identity: Some("board1".into()),
            firmware: firmware.into(),
            passed,
            ..Default::default()
        };
        assert!(s
            .simulate(&a.host, &p, &deployment(), &c, Adapter::Device(&mut fake))
            .is_err());
        let receipt = s
            .simulate(&a.host, &p, &plan, &c, Adapter::Device(&mut fake))
            .unwrap();
        assert_eq!(receipt.status, status);
        assert_eq!(receipt.schema, 1);
        assert_eq!(receipt.ticket, p.id);
        assert_eq!(fake.launches, 1);
        let digest = receipt.digest().unwrap();
        assert!(digests.insert(digest.clone()));
        assert!(s
            .settle(
                &a.host,
                &p,
                clean(),
                Outcome::Complete {
                    digest,
                    retain: false
                }
            )
            .is_err());
        s.settle(&a.host, &p, clean(), Outcome::Aborted).unwrap();
    }
}
