use super::*;

fn request() -> (Unit, Vec<String>, BTreeMap<String, u64>) {
    let mut parent = unit("root", "main", Role::Worker);
    parent.outputs = ["src/d", "src/b", "src/c", "src/a"]
        .map(String::from)
        .to_vec();
    parent.inputs = vec!["src/shared".into()];
    parent.refs = vec!["snapshot/g1".into()];
    let costs = BTreeMap::from([
        ("src/a".into(), 8),
        ("src/b".into(), 7),
        ("src/c".into(), 6),
        ("src/d".into(), 5),
    ]);
    (
        parent,
        ["left", "right", "third", "fourth"]
            .map(String::from)
            .to_vec(),
        costs,
    )
}

fn abort(s: &mut Scheduler<'_>, a: &Project, p: &Permit) {
    s.observe(&a.host, p, Phase::Running).unwrap();
    s.settle(&a.host, p, clean(), Outcome::Aborted).unwrap();
}

#[test]
fn replan_after_restart_counts_held_and_retained_work_across_projects() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let b = Project::open(&rt, dir.path(), "b");
    let mut limits = budget();
    limits.storage = 3;
    let mut s = rt.goal_scheduler(limits.clone()).unwrap();
    let (mut parent, ids, costs) = request();
    parent.bytes = 1;
    let mut downstream = unit("downstream", "main", Role::Worker);
    downstream.dependencies.push(parent.id.clone());
    a.add(&mut s, &[parent, downstream]);
    let p = s.reserve(&[a.route()]).unwrap().unwrap();
    assert!(s.split_adaptive(&a.host, &p, &ids, &costs, 0).is_err());
    abort(&mut s, &a, &p);
    let mut other = jobs(2, Role::Worker);
    for u in &mut other {
        u.bytes = 1
    }
    b.add(&mut s, &other);
    let one = s.reserve(&[b.route()]).unwrap().unwrap();
    let two = s.reserve(&[b.route()]).unwrap().unwrap();
    s.observe(&b.host, &one, Phase::Running).unwrap();
    s.settle(
        &b.host,
        &one,
        clean(),
        Outcome::Complete {
            digest: "a".repeat(64),
            retain: true,
        },
    )
    .unwrap();
    s.observe(&b.host, &two, Phase::Unconfirmed).unwrap();
    let before = s.entries().unwrap();
    drop(s);
    let mut s = rt.goal_scheduler(limits.clone()).unwrap();
    assert_eq!(
        s.split_adaptive(&a.host, &p, &ids, &costs, 0).unwrap(),
        Fanout::CapacityLimited
    );
    assert_eq!(before, s.entries().unwrap());
    s.settle(&b.host, &two, clean(), Outcome::Aborted).unwrap();
    let before = s.entries().unwrap();
    assert_eq!(
        s.split_adaptive(&a.host, &p, &ids, &costs, 13).unwrap(),
        Fanout::NoGain
    );
    assert_eq!(before, s.entries().unwrap());
    assert_eq!(
        s.split_adaptive(&a.host, &p, &ids, &costs, 1).unwrap(),
        Fanout::Split {
            workers: 2,
            serial_ms: 26,
            estimated_ms: 14
        }
    );
    drop(s);
    let mut s = rt.goal_scheduler(limits).unwrap();
    assert!(s.split_adaptive(&a.host, &p, &ids, &costs, 0).is_err());
    let left = s.reserve(&[a.route()]).unwrap().unwrap();
    let right = s.reserve(&[a.route()]).unwrap().unwrap();
    for (permit, id, paths) in [
        (&left, "left", ["src/a", "src/d"]),
        (&right, "right", ["src/b", "src/c"]),
    ] {
        assert_eq!(
            permit.job.unit,
            Unit {
                id: id.into(),
                outputs: paths.map(String::from).to_vec(),
                ..p.job.unit.clone()
            }
        );
        assert!(s.reserve(&[a.route()]).unwrap().is_none());
        s.observe(&a.host, permit, Phase::Running).unwrap();
        s.settle(&a.host, permit, clean(), complete()).unwrap();
    }
    assert_eq!(
        s.reserve(&[a.route()]).unwrap().unwrap().job.unit.id,
        "downstream"
    );
}

#[test]
fn invalid_estimates_or_partial_inserts_leave_the_original_retryable() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let mut s = rt.goal_scheduler(budget()).unwrap();
    let (parent, ids, costs) = request();
    a.add(&mut s, &[parent]);
    let p = s.reserve(&[a.route()]).unwrap().unwrap();
    abort(&mut s, &a, &p);
    let before = s.entries().unwrap();
    for ms in [0, u64::MAX] {
        let mut wrong = costs.clone();
        wrong.insert("src/d".into(), ms);
        assert!(s.split_adaptive(&a.host, &p, &ids, &wrong, 0).is_err());
    }
    let mut forged = costs.clone();
    forged.remove("src/b");
    forged.insert("src/extra".into(), 9);
    assert!(s.split_adaptive(&a.host, &p, &ids, &forged, 0).is_err());
    assert!(s
        .split_adaptive(&a.host, &p, &["a".into(), "a".into()], &costs, 0)
        .is_err());
    s.db.execute_batch("CREATE TEMP TRIGGER skip_last BEFORE INSERT ON admission_units WHEN NEW.unit='fourth' BEGIN SELECT RAISE(IGNORE); END;").unwrap();
    assert!(s.split_adaptive(&a.host, &p, &ids, &costs, 0).is_err());
    assert_eq!(s.entries().unwrap(), before);
    s.db.execute_batch("DROP TRIGGER skip_last").unwrap();
    assert_eq!(
        s.split_adaptive(&a.host, &p, &ids, &costs, 2).unwrap(),
        Fanout::Split {
            workers: 4,
            serial_ms: 26,
            estimated_ms: 14
        }
    );
}

#[test]
fn capacity_charges_each_writer_and_rejects_coupled_paths() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let mut b = budget();
    b.pools.insert("p".into(), 3);
    b.mounts = 5;
    let mut s = rt.goal_scheduler(b).unwrap();
    let (mut parent, ids, costs) = request();
    parent.mounts = 2;
    parent.bytes = 1;
    let mut coupled = parent.clone();
    coupled.id = "coupled".into();
    coupled.inputs.push("src/a/module".into());
    a.add(&mut s, &[coupled, parent]);
    let p = s.reserve(&[a.route()]).unwrap().unwrap();
    s.settle(&a.host, &p, clean(), Outcome::Aborted).unwrap();
    assert!(s.split_adaptive(&a.host, &p, &ids, &costs, 0).is_err());
    let next = s.reserve(&[a.route()]).unwrap().unwrap();
    s.settle(&a.host, &next, clean(), Outcome::Aborted).unwrap();
    assert_eq!(
        s.split_adaptive(&a.host, &next, &ids, &costs, 0).unwrap(),
        Fanout::Split {
            workers: 2,
            serial_ms: 26,
            estimated_ms: 13
        }
    );
}

#[test]
fn a_held_verifier_leaves_at_most_49_writers_across_projects() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let b = Project::open(&rt, dir.path(), "b");
    let mut s = rt.goal_scheduler(budget()).unwrap();
    b.add(&mut s, &jobs(1, Role::Verify));
    let _verifier = s.reserve(&[b.route()]).unwrap().unwrap();
    let mut parent = unit("big", "main", Role::Worker);
    let ids: Vec<_> = (0..50).map(|i| format!("child{i}")).collect();
    let costs: BTreeMap<_, _> = (0..50)
        .map(|i| (format!("src/f{i}"), if i < 48 { 3 } else { 2 }))
        .collect();
    parent.outputs = costs.keys().cloned().collect();
    a.add(&mut s, &[parent]);
    let p = s.reserve(&[a.route()]).unwrap().unwrap();
    abort(&mut s, &a, &p);
    assert_eq!(
        s.split_adaptive(&a.host, &p, &ids, &costs, 0).unwrap(),
        Fanout::Split {
            workers: 49,
            serial_ms: 148,
            estimated_ms: 4
        }
    );
    assert_eq!(
        s.entries()
            .unwrap()
            .iter()
            .filter(|e| matches!(e.state, State::Held { .. }))
            .count(),
        1
    );
    for id in ids.iter().take(49) {
        assert_eq!(&s.reserve(&[a.route()]).unwrap().unwrap().job.unit.id, id);
    }
    b.add(&mut s, &[unit("nested", "main", Role::Nested)]);
    assert!(s.reserve(&[a.route(), b.route()]).unwrap().is_none());
}

#[test]
fn remaining_plan_space_can_still_fit_a_smaller_split() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let mut s = rt.goal_scheduler(budget()).unwrap();
    let (parent, ids, costs) = request();
    a.add(&mut s, &[parent]);
    let p = s.reserve(&[a.route()]).unwrap().unwrap();
    abort(&mut s, &a, &p);
    let mut downstream = jobs(4093, Role::Worker);
    for u in &mut downstream {
        u.dependencies.push(p.job.unit.id.clone());
    }
    a.add(&mut s, &downstream);
    assert_eq!(
        s.split_adaptive(&a.host, &p, &ids, &costs, 0).unwrap(),
        Fanout::Split {
            workers: 2,
            serial_ms: 26,
            estimated_ms: 13
        }
    );
    assert_eq!(s.entries().unwrap().len(), 4096);
}
