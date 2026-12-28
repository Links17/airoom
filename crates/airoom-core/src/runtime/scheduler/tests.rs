use super::*;

fn unit(id: &str, tree: &str, role: Role) -> Unit {
    Unit {
        id: id.into(),
        dependencies: Vec::new(),
        pool: "p".into(),
        role,
        tree: tree.into(),
        inputs: Vec::new(),
        outputs: Vec::new(),
        exclusive: Vec::new(),
        mounts: 0,
        bytes: 0,
        refs: Vec::new(),
    }
}

fn job(ws: &str, unit: Unit) -> Job {
    Job {
        workspace: ws.into(),
        goal: "g".into(),
        revision: 1,
        unit,
    }
}

fn budget() -> Budget {
    Budget {
        team: 50,
        host: u16::MAX,
        writers: u16::MAX,
        verification: u16::MAX,
        mounts: u16::MAX,
        storage: u64::MAX,
        pools: BTreeMap::from([("p".into(), u16::MAX)]),
    }
}

#[test]
fn rejects_cycle_with_helpful_error() {
    let mut a = unit("a", "t", Role::Worker);
    let mut b = unit("b", "t", Role::Worker);
    a.dependencies.push("b".into());
    b.dependencies.push("a".into());
    let err = validate_graph(&[a, b]).unwrap_err();
    let msg = format!("{:?}", err).to_lowercase();
    assert!(msg.contains("cycle"), "unhelpful error: {msg}");
}

#[test]
fn independent_resources_do_not_conflict() {
    let mut a = job("w", unit("a", "t", Role::Worker));
    let mut b = job("w", unit("b", "t", Role::Worker));
    a.unit.exclusive.push(Resource::Port(1));
    b.unit.exclusive.push(Resource::Port(2));
    assert!(!conflicts(&a, &b));
}

#[test]
fn same_tree_parent_path_conflicts() {
    let mut a = job("w", unit("a", "t", Role::Worker));
    let mut b = job("w", unit("b", "t", Role::Worker));
    a.unit.outputs.push("src".into());
    b.unit.outputs.push("src/lib.rs".into());
    assert!(conflicts(&a, &b));
}

#[test]
fn shared_file_conflicts() {
    let mut a = job("w", unit("a", "t", Role::Worker));
    let mut b = job("w", unit("b", "t", Role::Worker));
    a.unit.outputs.push("src/lib.rs".into());
    b.unit.outputs.push("src/lib.rs".into());
    assert!(conflicts(&a, &b));
}

#[test]
fn divergent_trees_may_edit_same_path() {
    let mut a = job("w", unit("a", "exp-a", Role::Worker));
    let mut b = job("w", unit("b", "exp-b", Role::Worker));
    a.unit.outputs.push("src/lib.rs".into());
    b.unit.outputs.push("src/lib.rs".into());
    assert!(!conflicts(&a, &b));
}

#[test]
fn publish_lock_conflicts_across_workspaces() {
    let mut a = job("w1", unit("a", "t1", Role::Worker));
    let mut b = job("w2", unit("b", "t2", Role::Worker));
    a.unit.exclusive.push(Resource::Publish("pkg".into()));
    b.unit.exclusive.push(Resource::Publish("pkg".into()));
    assert!(conflicts(&a, &b));
}

#[test]
fn shared_reads_do_not_conflict() {
    let mut a = job("w", unit("a", "t", Role::Worker));
    let mut b = job("w", unit("b", "t", Role::Worker));
    a.unit.inputs.push("src/lib.rs".into());
    b.unit.inputs.push("src/lib.rs".into());
    assert!(!conflicts(&a, &b));
}

#[test]
fn fits_counts_nested_and_verification_against_host_limit() {
    let held: Vec<Job> = (0..50)
        .map(|i| {
            let role = if i < 30 { Role::Nested } else { Role::Verify };
            job(&format!("w{i}"), unit(&format!("u{i}"), "t", role))
        })
        .collect();
    let candidate = job("cpe", unit("cp", "t", Role::Worker));

    let mut b = budget();
    b.host = 4;
    assert!(!fits(&b, &candidate, &held));

    b.host = 51;
    assert!(!fits(&b, &candidate, &held));
    assert!(fits(&b, &candidate, &held[..49]));

    b.host = 50;
    assert!(!fits(&b, &candidate, &held));
}

mod host;
