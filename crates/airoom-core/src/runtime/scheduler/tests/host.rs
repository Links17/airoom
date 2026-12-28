use super::*;
use crate::{
    config::ConfigStore,
    db::goals::{authority::HostKind, GoalSpec},
    models::GlobalConfig,
};

struct Project {
    workspace: String,
    goal: GoalSnapshot,
    host: WorkspaceDb,
}
impl Project {
    fn open(rt: &AppRuntime, root: &std::path::Path, name: &str) -> Self {
        Self::with_baseline(rt, root, name, "b".repeat(40))
    }
    fn with_baseline(
        rt: &AppRuntime,
        root: &std::path::Path,
        name: &str,
        baseline_commit: String,
    ) -> Self {
        let dir = root.join(name);
        std::fs::create_dir(&dir).unwrap();
        let info = rt.config_store.register_or_open_workspace(&dir).unwrap();
        let db = WorkspaceDb::open(
            &ConfigStore::workspace_db_path(&info.path),
            &GlobalConfig::default().agent_templates,
            4,
            "en",
        )
        .unwrap();
        let goal = db
            .create_goal(GoalSpec {
                title: name.into(),
                criteria: vec!["test".into()],
                allowed_scope: vec!["src".into()],
                baseline_commit,
                delivery_boundary: "local".into(),
            })
            .unwrap();
        let host = rt.acquire_goal_host(&info.id, HostKind::Headless).unwrap();
        Self {
            workspace: info.id,
            goal,
            host,
        }
    }
    fn route(&self) -> (&str, &WorkspaceDb) {
        (&self.workspace, &self.host)
    }
    fn add(&self, s: &mut Scheduler<'_>, units: &[Unit]) {
        s.submit(&self.workspace, &self.host, &self.goal, units)
            .unwrap()
    }
}
fn setup() -> (tempfile::TempDir, AppRuntime) {
    let dir = tempfile::tempdir().unwrap();
    let store = ConfigStore::with_global_dir(dir.path().join("config")).unwrap();
    (dir, AppRuntime::with_config_store(store).unwrap())
}
fn jobs(count: usize, role: Role) -> Vec<Unit> {
    (0..count)
        .map(|i| unit(&format!("u{i}"), "main", role))
        .collect()
}
fn clean() -> Settlement {
    Settlement {
        release: ReleaseEvidence {
            writer_stopped: true,
            handoff_preserved: true,
            workspace_clean: true,
        },
        mounts_gone: true,
        exports_settled: true,
    }
}
fn complete() -> Outcome {
    Outcome::Complete {
        digest: "a".repeat(64),
        retain: false,
    }
}

#[test]
fn fifty_slots_across_projects_and_a_nested_request_survive_restart() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let b = Project::open(&rt, dir.path(), "b");
    let c = Project::open(&rt, dir.path(), "c");
    let mut s = rt.goal_scheduler(budget()).unwrap();
    a.add(&mut s, &jobs(30, Role::Worker));
    b.add(&mut s, &jobs(20, Role::Verify));
    let routes = [a.route(), b.route(), c.route()];
    let first = s.reserve(&routes).unwrap().unwrap();
    assert_eq!(first.job.workspace, a.workspace);
    s.observe(&a.host, &first, Phase::Running).unwrap();
    assert!(s.observe(&a.host, &first, Phase::Running).is_err());
    s.observe(&a.host, &first, Phase::Unconfirmed).unwrap();
    let second = s.reserve(&routes).unwrap().unwrap();
    assert_eq!(second.job.workspace, b.workspace);
    for _ in 2..50 {
        s.reserve(&routes).unwrap().unwrap();
    }
    c.add(&mut s, &jobs(1, Role::Nested));
    assert!(s.reserve(&routes).unwrap().is_none());
    drop(s);
    let restarted = AppRuntime::with_config_store(rt.config_store.clone()).unwrap();
    let mut s = restarted.goal_scheduler(budget()).unwrap();
    assert!(s.reserve(&routes).unwrap().is_none());
    let mut proof = clean();
    proof.release.handoff_preserved = false;
    assert!(s.settle(&a.host, &first, proof, complete()).is_err());
    assert!(s.reserve(&routes).unwrap().is_none());
    s.settle(&a.host, &first, clean(), complete()).unwrap();
    assert!(s.settle(&a.host, &first, clean(), complete()).is_err());
    assert_eq!(
        s.reserve(&routes).unwrap().unwrap().job.workspace,
        c.workspace
    );
    assert!(s.reserve(&routes).unwrap().is_none());
    assert_eq!(
        s.entries()
            .unwrap()
            .iter()
            .filter(|e| matches!(e.state, State::Held { .. }))
            .count(),
        50
    );
}

#[test]
fn a_pending_mount_cannot_block_other_resources_and_exports_keep_capacity() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let mut limits = budget();
    limits.mounts = 1;
    limits.storage = 100;
    limits.host = 2;
    let mut s = rt.goal_scheduler(limits.clone()).unwrap();
    let mut tasks = jobs(3, Role::Worker);
    for t in &mut tasks[..2] {
        t.mounts = 1;
        t.bytes = 70;
        t.refs = vec![format!("base/{}", t.id)]
    }
    a.add(&mut s, &tasks);
    let routes = [a.route()];
    let failed = s.reserve(&routes).unwrap().unwrap();
    s.observe(&a.host, &failed, Phase::UnmountFailed).unwrap();
    let other = s.reserve(&routes).unwrap().unwrap();
    assert_eq!(other.job.unit.id, "u2");
    s.observe(&a.host, &other, Phase::Running).unwrap();
    s.settle(&a.host, &other, clean(), complete()).unwrap();
    drop(s);
    let mut s = rt.goal_scheduler(limits).unwrap();
    assert!(s.references("base/u0").unwrap());
    assert!(s.entries().unwrap().iter().any(|e| matches!(
        e.state,
        State::Held {
            phase: Phase::UnmountFailed,
            ..
        }
    )));
    assert!(s.reserve(&routes).unwrap().is_none());
    for proof in [
        Settlement {
            mounts_gone: false,
            ..clean()
        },
        Settlement {
            exports_settled: false,
            ..clean()
        },
    ] {
        assert!(s.settle(&a.host, &failed, proof, Outcome::Aborted).is_err());
    }
    assert!(s.settle(&a.host, &failed, clean(), complete()).is_err());
    s.settle(&a.host, &failed, clean(), Outcome::Aborted)
        .unwrap();
    assert!(!s.references("base/u0").unwrap());
    let next = s.reserve(&routes).unwrap().unwrap();
    assert_eq!(next.job.unit.id, "u1");
    let db = rt
        .goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .unwrap();
    let provider = checkout_tests::fake(&db, dir.path());
    assert!(s.observe(&a.host, &next, Phase::Running).is_err());
    s.acquire_checkout(&a.host, &next, &provider).unwrap();
    s.start_checkout(&a.host, &next, &provider).unwrap();
    s.release_checkout(&a.host, &next, &provider, clean().release, true)
        .unwrap();
    s.settle(
        &a.host,
        &next,
        clean(),
        Outcome::Complete {
            digest: "a".repeat(64),
            retain: true,
        },
    )
    .unwrap();
    assert!(s.references("base/u1").unwrap());
    assert!(s.retire_reference("base/u1").is_err());
    let mut heavy = unit("new", "main", Role::Retry);
    heavy.bytes = 31;
    a.add(&mut s, &[heavy]);
    assert!(s.reserve(&routes).unwrap().is_none());
}

#[test]
fn dependencies_and_exclusive_devices_are_atomic_and_old_owners_are_fenced() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let b = Project::open(&rt, dir.path(), "b");
    let mut limits = budget();
    limits.host = 2;
    let mut s = rt.goal_scheduler(limits.clone()).unwrap();
    let mut tasks = jobs(2, Role::Worker);
    tasks[1].dependencies.push("u0".into());
    tasks[0].dependencies.push("u1".into());
    assert!(s.submit(&a.workspace, &a.host, &a.goal, &tasks).is_err());
    assert!(s.entries().unwrap().is_empty());
    tasks[0].dependencies.clear();
    tasks[0].exclusive.push(Resource::Device("fixture".into()));
    a.add(&mut s, &tasks);
    a.add(&mut s, &tasks);
    b.add(&mut s, &tasks[..1]);
    assert_eq!(s.entries().unwrap().len(), 3);
    assert!(s.reserve(&[(&a.workspace, &b.host)]).is_err());
    let first = s.reserve(&[a.route(), b.route()]).unwrap().unwrap();
    assert!(s.reserve(&[a.route(), b.route()]).unwrap().is_none());
    drop(a.host);
    let new_host = rt
        .acquire_goal_host(&a.workspace, HostKind::Embedded)
        .unwrap();
    assert!(s.observe(&new_host, &first, Phase::Running).is_err());
    s.observe(&new_host, &first, Phase::Unconfirmed).unwrap();
    let mut proof = clean();
    proof.release.writer_stopped = false;
    assert!(s
        .settle(&new_host, &first, proof, Outcome::Aborted)
        .is_err());
    s.settle(&new_host, &first, clean(), Outcome::Aborted)
        .unwrap();
    let routes = [(a.workspace.as_str(), &new_host), b.route()];
    assert_eq!(
        s.reserve(&routes).unwrap().unwrap().job.workspace,
        b.workspace
    );
    assert!(s.reserve(&routes).unwrap().is_none());
    limits.host = 4;
    assert!(rt.goal_scheduler(limits).is_err());
}

#[test]
fn a_small_project_gets_the_next_turn_and_unknown_quota_is_never_unlimited() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let b = Project::open(&rt, dir.path(), "b");
    let mut limits = budget();
    limits.host = 4;
    let mut s = rt.goal_scheduler(limits).unwrap();
    let mut tasks = jobs(12, Role::Worker);
    tasks[0].pool = "unknown".into();
    a.add(&mut s, &tasks);
    let routes = [a.route(), b.route()];
    let first = s.reserve(&routes).unwrap().unwrap();
    assert_eq!(first.job.unit.id, "u1");
    for _ in 1..4 {
        s.reserve(&routes).unwrap().unwrap();
    }
    b.add(&mut s, &jobs(1, Role::Retry));
    assert!(s.reserve(&routes).unwrap().is_none());
    s.settle(&a.host, &first, clean(), Outcome::Aborted)
        .unwrap();
    assert_eq!(
        s.reserve(&routes).unwrap().unwrap().job.workspace,
        b.workspace
    );
}

#[test]
fn concurrent_route_reservation_has_one_winner() {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Barrier,
    };

    let (dir, rt) = setup();
    let project = Project::open(&rt, dir.path(), "a");
    let mut b = budget();
    b.host = 1;
    let units = jobs(2, Role::Worker);
    let mut seed = rt.goal_scheduler(b.clone()).unwrap();
    project.add(&mut seed, &units);

    let barrier = Barrier::new(2);
    let winners = AtomicUsize::new(0);

    std::thread::scope(|scope| {
        for _ in 0..2 {
            scope.spawn(|| {
                barrier.wait();
                let mut s = rt.goal_scheduler(b.clone()).unwrap();
                let routes = [project.route()];
                let permit = s.reserve(&routes).unwrap();
                if permit.is_some() {
                    winners.fetch_add(1, Ordering::SeqCst);
                }
            });
        }
    });

    assert_eq!(winners.load(Ordering::SeqCst), 1);
}

#[test]
fn settled_split_joins_children_preserves_prior_evidence_and_cannot_bypass_capacity() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let mut limits = budget();
    limits.host = 2;
    limits.writers = 1;
    let mut s = rt.goal_scheduler(limits).unwrap();
    let mut tasks = jobs(3, Role::Worker);
    tasks[1].outputs = vec!["src/a".into(), "src/b".into()];
    tasks[1].dependencies = vec!["u0".into()];
    tasks[2].dependencies = vec!["u1".into()];
    a.add(&mut s, &tasks);
    let routes = [a.route()];
    let first = s.reserve(&routes).unwrap().unwrap();
    s.observe(&a.host, &first, Phase::Running).unwrap();
    s.settle(&a.host, &first, clean(), complete()).unwrap();
    let parent = s.reserve(&routes).unwrap().unwrap();
    let children: Vec<_> = (0..2)
        .map(|i| {
            let mut u = parent.job.unit.clone();
            u.id = format!("part{i}");
            u.outputs = vec![u.outputs[i].clone()];
            u
        })
        .collect();
    s.observe(&a.host, &parent, Phase::Running).unwrap();
    s.observe(&a.host, &parent, Phase::Cancelling).unwrap();
    assert!(s.split(&a.host, &parent, &children).is_err());
    s.settle(&a.host, &parent, clean(), Outcome::Aborted)
        .unwrap();
    let mut malformed = children.clone();
    malformed[0].outputs = malformed[1].outputs.clone();
    assert!(s.split(&a.host, &parent, &malformed).is_err());
    assert_eq!(s.entries().unwrap().len(), 3);
    // No join may be committed if even the last child was silently dropped.
    s.db.execute_batch(
        "CREATE TEMP TRIGGER skip_child BEFORE INSERT ON admission_units
        WHEN NEW.unit='part1' BEGIN SELECT RAISE(IGNORE); END;",
    )
    .unwrap();
    let before = s.entries().unwrap();
    assert!(
        s.split(&a.host, &parent, &children).is_err(),
        "committed a partial split"
    );
    assert_eq!(s.entries().unwrap(), before);
    s.db.execute_batch("DROP TRIGGER skip_child").unwrap();
    s.split(&a.host, &parent, &children).unwrap();
    assert!(s.split(&a.host, &parent, &children).is_err());
    for child in children {
        let permit = s.reserve(&routes).unwrap().unwrap();
        assert_eq!(permit.job.unit, child);
        assert!(s.reserve(&routes).unwrap().is_none());
        s.observe(&a.host, &permit, Phase::Running).unwrap();
        s.settle(&a.host, &permit, clean(), complete()).unwrap();
    }
    assert_eq!(s.reserve(&routes).unwrap().unwrap().job.unit.id, "u2");
    assert!(s
        .entries()
        .unwrap()
        .iter()
        .any(|e| matches!(e.state, State::Finished{ticket,..} if ticket==first.id)));
}

#[test]
fn provider_verification_storage_and_shared_locks_bound_independent_work() {
    let mut b = budget();
    b.verification = 1;
    b.pools.insert("p".into(), 2);
    b.pools.insert("q".into(), 1);
    let mut x = job("a", unit("x", "t", Role::Verify));
    let mut y = job("b", unit("y", "t", Role::Verify));
    assert!(!fits(&b, &x, &[y.clone()]));
    y.unit.role = Role::Retry;
    assert!(fits(&b, &x, &[y.clone()]));
    assert!(!fits(&b, &x, &[y.clone(), y.clone()]));
    x.unit.pool = "q".into();
    assert!(fits(&b, &x, &[y.clone(), y.clone()]));
    x.unit.bytes = u64::MAX;
    y.unit.bytes = 1;
    assert!(!fits(&b, &x, &[y.clone()]));
    y.unit.bytes = 0;
    for r in [Resource::Port(5000), Resource::Lock("cargo.lock".into())] {
        x.unit.exclusive = vec![r.clone()];
        y.unit.exclusive = vec![r];
        assert!(!fits(&b, &x, &[y.clone()]));
    }
}

#[test]
fn invalid_resource_keys_and_out_of_scope_outputs_reject_the_whole_submission() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let mut s = rt.goal_scheduler(budget()).unwrap();
    for output in [
        "other/x",
        "src2/lib",
        "src/../escape",
        "src//a",
        "src/./a",
        "src/A",
    ] {
        let mut tasks = jobs(2, Role::Worker);
        tasks[1].outputs = vec![output.into()];
        assert!(s.submit(&a.workspace, &a.host, &a.goal, &tasks).is_err());
        assert!(s.entries().unwrap().is_empty());
    }
}

#[tokio::test]
async fn scheduled_execution_pins_once_and_keeps_capacity_until_receipt_and_handoff() {
    use scheduled_fixture::*;
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let mut limits = budget();
    limits.host = 1;
    let mut s = rt.goal_scheduler(limits.clone()).unwrap();
    let mut other = rt.goal_scheduler(limits).unwrap();
    a.add(&mut s, &jobs(2, Role::Worker));
    let permit = s.reserve(&[a.route()]).unwrap().unwrap();
    let pin = |profile: &str| {
        policy(&a, profile)
            .pin_goal(
                &a.goal,
                &a.workspace,
                Operation::Implement,
                Operation::Implement,
            )
            .unwrap()
    };
    let worker = Worker(tokio::sync::Notify::new(), AtomicUsize::new(0));
    let cancel = CancellationToken::new();
    assert!(s
        .execute(&a.host, &permit, pin("wrong"), &worker, "test", &cancel)
        .await
        .is_err());
    s.db.execute_batch(
        "CREATE TEMP TRIGGER skip_trace BEFORE INSERT ON admission_traces
        BEGIN SELECT RAISE(IGNORE); END;",
    )
    .unwrap();
    let probe = Worker(tokio::sync::Notify::new(), AtomicUsize::new(0));
    probe.0.notify_one();
    assert!(
        s.execute(&a.host, &permit, pin("p"), &probe, "test", &cancel)
            .await
            .is_err(),
        "launched without a durable trace"
    );
    assert_eq!(probe.1.load(Ordering::SeqCst), 0);
    assert_eq!(other.attempt_trace(permit.id).unwrap(), None);
    assert!(other.reserve(&[a.route()]).unwrap().is_none());
    s.db.execute_batch("DROP TRIGGER skip_trace").unwrap();
    let attempt = pin("p");
    let trace = attempt.trace_id().to_owned();
    let mut run = Box::pin(s.execute(&a.host, &permit, attempt, &worker, "test", &cancel));
    assert!(futures::poll!(&mut run).is_pending());
    assert_eq!(other.attempt_trace(permit.id).unwrap().unwrap(), trace);
    assert!(other.reserve(&[a.route()]).unwrap().is_none());
    assert!(other.settle(&a.host, &permit, clean(), complete()).is_err());
    other.observe(&a.host, &permit, Phase::Unconfirmed).unwrap();
    assert!(other
        .settle(&a.host, &permit, clean(), Outcome::Aborted)
        .is_err());
    assert!(other
        .execute(&a.host, &permit, pin("p"), &worker, "test", &cancel)
        .await
        .is_err());
    assert_eq!(worker.1.load(Ordering::SeqCst), 1);
    worker.0.notify_one();
    assert_eq!(run.await.unwrap().text(), Ok("synthetic"));
    assert!(other.reserve(&[a.route()]).unwrap().is_none());
    let recovered = other
        .entries()
        .unwrap()
        .into_iter()
        .find_map(|e| e.permit())
        .unwrap();
    assert_eq!(recovered, permit);
    other
        .settle(&a.host, &recovered, clean(), complete())
        .unwrap();
    assert!(s.reserve(&[a.route()]).unwrap().is_some());
}

#[test]
fn failed_turn_commit_rolls_back_reservation_and_two_projects_share_two_slots() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let b = Project::open(&rt, dir.path(), "b");
    let mut limits = budget();
    limits.host = 2;
    let mut s = rt.goal_scheduler(limits.clone()).unwrap();
    a.add(&mut s, &jobs(2, Role::Worker));
    b.add(&mut s, &jobs(1, Role::Nested));
    let routes = [a.route(), b.route()];
    s.db.execute_batch(
        "CREATE TEMP TRIGGER fail_turn BEFORE INSERT ON admission_turns
        BEGIN SELECT RAISE(ABORT,'injected turn failure'); END;",
    )
    .unwrap();
    assert!(s
        .reserve(&routes)
        .unwrap_err()
        .to_string()
        .contains("injected turn failure"));
    assert!(s
        .entries()
        .unwrap()
        .iter()
        .all(|e| e.state == State::Queued));
    drop(s);
    let mut other = rt.goal_scheduler(limits).unwrap();
    let first = other.reserve(&routes).unwrap().unwrap();
    let second = other.reserve(&routes).unwrap().unwrap();
    assert_eq!(first.job.workspace, a.workspace);
    assert_eq!(second.job.workspace, b.workspace);
    assert!(other.reserve(&routes).unwrap().is_none());
    assert!(other
        .settle(&b.host, &first, clean(), Outcome::Aborted)
        .is_err());
    let mut changed = first.clone();
    changed.job.unit.pool = "other".into();
    assert!(other
        .settle(&a.host, &changed, clean(), Outcome::Aborted)
        .is_err());
    assert!(other.reserve(&routes).unwrap().is_none());
    other
        .settle(&a.host, &first, clean(), Outcome::Aborted)
        .unwrap();
    assert_eq!(other.reserve(&routes).unwrap().unwrap().job.unit.id, "u1");
}

#[test]
fn paused_or_superseded_work_cannot_launch_or_block_an_independent_goal() {
    use crate::db::goals::supervision::{Control, Limits};
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let b = Project::open(&rt, dir.path(), "b");
    let mut s = rt.goal_scheduler(budget()).unwrap();
    a.add(&mut s, &jobs(2, Role::Worker));
    let routes = [a.route(), b.route()];
    let old = s.reserve(&routes).unwrap().unwrap();
    a.host
        .configure_supervision(&a.goal, 0, Control::Paused, Limits::default())
        .unwrap();
    assert!(s.observe(&a.host, &old, Phase::Running).is_err());
    assert!(s.reserve(&routes).unwrap().is_none());
    a.host
        .configure_supervision(&a.goal, 1, Control::Running, Limits::default())
        .unwrap();
    let mut changed = a.goal.spec.clone();
    changed.title = "updated".into();
    a.host
        .revise_goal(&a.goal.id, a.goal.version, changed)
        .unwrap();
    assert!(s.observe(&a.host, &old, Phase::Running).is_err());
    b.add(&mut s, &jobs(1, Role::Verify));
    assert_eq!(
        s.reserve(&routes).unwrap().unwrap().job.workspace,
        b.workspace
    );
    assert!(s.reserve(&routes).unwrap().is_none());
}

#[test]
fn retire_reference_waits_for_queued_and_held_refs() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let mut s = rt.goal_scheduler(budget()).unwrap();
    let mut jobs = jobs(2, Role::Worker);
    jobs[0].refs.push("base/v1".into());
    jobs[1].refs.push("base/v1".into());

    a.add(&mut s, &jobs[..1]);
    assert!(s.retire_reference("base/v1").is_err());

    let p = s.reserve(&[a.route()]).unwrap().unwrap();
    s.observe(&a.host, &p, Phase::Running).unwrap();
    assert!(s.retire_reference("base/v1").is_err());

    s.settle(&a.host, &p, clean(), complete()).unwrap();
    s.retire_reference("base/v1").unwrap();
    s.retire_reference("base/v1").unwrap();

    assert!(s
        .submit(&a.workspace, &a.host, &a.goal, &jobs[1..])
        .is_err());
}

mod checkout_tests;
mod design_tests;

mod wake_tests;

mod scheduled_fixture {
    use super::*;
    pub(super) use crate::execution::{
        Attempt, Failure, Observation, Operation, Policy, Probe, Reply, Route, Routes,
        TextTransport,
    };
    pub(super) use std::sync::atomic::{AtomicUsize, Ordering};
    pub(super) use tokio_util::sync::CancellationToken;
    pub(super) struct Worker(pub(super) tokio::sync::Notify, pub(super) AtomicUsize);
    fn observe(route: &Route) -> Observation {
        Observation {
            route: Some(route.clone()),
            mcp: false,
            simulated: false,
            tools: vec![],
        }
    }
    #[async_trait::async_trait]
    impl TextTransport for Worker {
        async fn probe(
            &self,
            p: Probe<'_>,
            _: &CancellationToken,
        ) -> std::result::Result<Observation, Failure> {
            self.1.fetch_add(1, Ordering::SeqCst);
            Ok(observe(p.route))
        }
        async fn generate(
            &self,
            a: &Attempt,
            _: &str,
            _: &CancellationToken,
        ) -> std::result::Result<Reply, Failure> {
            self.0.notified().await;
            Ok(Reply {
                observed: observe(a.requested()),
                text: "synthetic".into(),
                usage: Default::default(),
            })
        }
    }
    pub(super) fn policy(a: &Project, profile: &str) -> Policy {
        let r = |name: &str| Route {
            provider: "fixture".into(),
            model: name.into(),
            profile: profile.into(),
        };
        Policy::new(
            a.workspace.clone(),
            1,
            Routes {
                plan: r("plan"),
                architecture: r("architecture"),
                implement: r("writer"),
                review: r("review"),
                critique: r("critique"),
            },
        )
        .unwrap()
    }
}
mod resident_tests;

mod verification;

mod intake;
mod simulation_tests;

#[tokio::test]
async fn split_recovery_replans_a_cancelled_worker_and_joins_under_pressure() {
    use scheduled_fixture::*;
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let mut limits = budget();
    limits.storage = 2;
    let mut s = rt.goal_scheduler(limits.clone()).unwrap();
    let mut tasks = jobs(2, Role::Worker);
    tasks[0].outputs = vec!["src/a".into(), "src/b".into(), "src/c".into()];
    tasks[0].bytes = 1;
    tasks[1].dependencies = vec!["u0".into()];
    a.add(&mut s, &tasks);
    let routes = [a.route()];
    let parent = s.reserve(&routes).unwrap().unwrap();
    let children: Vec<_> = tasks[0]
        .outputs
        .iter()
        .enumerate()
        .map(|(i, path)| Unit {
            id: format!("part{i}"),
            outputs: vec![path.clone()],
            ..tasks[0].clone()
        })
        .collect();
    let attempt = policy(&a, "p")
        .pin_goal(
            &a.goal,
            &a.workspace,
            Operation::Implement,
            Operation::Implement,
        )
        .unwrap();
    let trace = attempt.trace_id().to_owned();
    let worker = Worker(tokio::sync::Notify::new(), AtomicUsize::new(0));
    let cancel = CancellationToken::new();
    let mut run = Box::pin(s.execute(&a.host, &parent, attempt, &worker, "test", &cancel));
    assert!(futures::poll!(&mut run).is_pending());
    cancel.cancel();
    assert_eq!(
        run.await.unwrap().text().unwrap_err(),
        crate::execution::Failure::Cancelled
    );
    assert!(s.split(&a.host, &parent, &children).is_err());
    s.settle(&a.host, &parent, clean(), Outcome::Aborted)
        .unwrap();
    let mut oversized = children.clone();
    oversized[1].bytes = 3;
    assert!(
        s.split(&a.host, &parent, &oversized).is_err(),
        "committed a permanently over-budget child"
    );
    s.split(&a.host, &parent, &children).unwrap();
    let first = s.reserve(&routes).unwrap().unwrap();
    let second = s.reserve(&routes).unwrap().unwrap();
    assert!(s.reserve(&routes).unwrap().is_none());
    drop(s);
    let mut s = rt.goal_scheduler(limits).unwrap();
    assert_eq!(
        s.attempt_trace(parent.id).unwrap().as_deref(),
        Some(trace.as_str())
    );
    assert!(s.reserve(&routes).unwrap().is_none());
    let finish = |s: &mut Scheduler<'_>, p: &Permit, index: usize| {
        assert_eq!(p.job.unit, children[index]);
        s.observe(&a.host, p, Phase::Running).unwrap();
        s.settle(&a.host, p, clean(), complete()).unwrap();
    };
    finish(&mut s, &second, 1);
    let third = s.reserve(&routes).unwrap().unwrap();
    finish(&mut s, &third, 2);
    assert!(s.reserve(&routes).unwrap().is_none());
    finish(&mut s, &first, 0);
    assert_eq!(s.reserve(&routes).unwrap().unwrap().job.unit.id, "u1");
}

mod fanout_tests;
