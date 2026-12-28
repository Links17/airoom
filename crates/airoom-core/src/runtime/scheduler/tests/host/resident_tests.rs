use super::{scheduled_fixture::*, *};
use crate::db::goals::residents::{
    Binding, BugJob, Completion, Editor, Escalation, Handoff, Mission, Role as ResidentRole,
};
pub(super) fn resident(host: &WorkspaceDb) -> Binding {
    host.bind_resident(
        &Editor {
            actor: Uuid::new_v4(),
            can_edit: true,
        },
        Mission {
            role: ResidentRole::Engineering,
            handoff: Handoff::Engineering,
            completion: Completion::IndependentChecks,
            escalation: Escalation::RiskOrBlocked,
        },
        11,
    )
    .unwrap()
}

pub(super) fn task<'a>(a: &'a Project, binding: &Binding, policy: &'a Policy) -> ResidentTask<'a> {
    ResidentTask {
        job: BugJob {
            owner: binding.id,
            binding_version: binding.version,
            project: &a.workspace,
            now_ms: 12,
            approved_input: "synthetic",
        },
        policy,
        retry: None,
    }
}

#[tokio::test]
async fn scheduled_resident_uses_one_bound_trace_and_shared_capacity() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let b = Project::open(&rt, dir.path(), "b");
    let binding = resident(&a.host);
    let mut limits = budget();
    limits.host = 1;
    let mut s = rt.goal_scheduler(limits.clone()).unwrap();
    let mut other = rt.goal_scheduler(limits).unwrap();
    a.add(&mut s, &jobs(1, Role::Worker));
    b.add(&mut s, &jobs(1, Role::Worker));
    let routes = [a.route(), b.route()];
    let p = s.reserve(&routes).unwrap().unwrap();
    let worker = Worker(tokio::sync::Notify::new(), AtomicUsize::new(0));
    let cancel = CancellationToken::new();
    let policy_ok = policy(&a, "p");
    let wrong = policy(&a, "wrong");
    let stopped = CancellationToken::new();
    stopped.cancel();
    assert!(s
        .dispatch_resident(
            &a.host,
            &p,
            task(&a, &binding, &policy_ok),
            &worker,
            &stopped
        )
        .await
        .is_err());
    assert!(s
        .dispatch_resident(&a.host, &p, task(&a, &binding, &wrong), &worker, &cancel)
        .await
        .is_err());
    assert_eq!(s.attempt_trace(p.id).unwrap(), None);
    assert_eq!(worker.1.load(Ordering::SeqCst), 0);
    let mut run = Box::pin(s.dispatch_resident(
        &a.host,
        &p,
        task(&a, &binding, &policy_ok),
        &worker,
        &cancel,
    ));
    assert!(futures::poll!(&mut run).is_pending());
    let trace = other.attempt_trace(p.id).unwrap().unwrap();
    assert!(other.reserve(&routes).unwrap().is_none());
    assert!(other
        .dispatch_resident(
            &a.host,
            &p,
            task(&a, &binding, &policy_ok),
            &worker,
            &cancel
        )
        .await
        .is_err());
    assert!(other.settle(&a.host, &p, clean(), complete()).is_err());
    assert_eq!(worker.1.load(Ordering::SeqCst), 1);
    worker.0.notify_one();
    let receipt = run.await.unwrap();
    assert_eq!(receipt.attempt().trace_id(), trace);
    assert_eq!(receipt.text(), Ok("synthetic"));
    assert_eq!(
        a.host
            .goal_attempts(&a.goal.id, a.goal.revision)
            .unwrap()
            .len(),
        1
    );
    assert!(other.reserve(&routes).unwrap().is_none());
    s.settle(&a.host, &p, clean(), complete()).unwrap();
    assert_eq!(
        other.reserve(&routes).unwrap().unwrap().job.workspace,
        b.workspace
    );
}

#[tokio::test]
async fn rejected_resident_claim_cannot_be_reported_as_success_or_replayed() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let binding = resident(&a.host);
    let mut limits = budget();
    limits.host = 1;
    let mut s = rt.goal_scheduler(limits).unwrap();
    let mut plan = jobs(2, Role::Worker);
    plan[1].role = Role::Retry;
    a.add(&mut s, &plan);
    let p = s.reserve(&[a.route()]).unwrap().unwrap();
    let worker = Worker(tokio::sync::Notify::new(), AtomicUsize::new(0));
    let cancel = CancellationToken::new();
    let policy = policy(&a, "p");
    let mut stale = task(&a, &binding, &policy);
    stale.job.binding_version += 1;
    assert!(s
        .dispatch_resident(&a.host, &p, stale, &worker, &cancel)
        .await
        .is_err());
    assert!(s.attempt_trace(p.id).unwrap().is_some());
    assert!(s
        .dispatch_resident(&a.host, &p, task(&a, &binding, &policy), &worker, &cancel)
        .await
        .is_err());
    assert!(s.reserve(&[a.route()]).unwrap().is_none());
    assert!(s.settle(&a.host, &p, clean(), complete()).is_err());
    s.observe(&a.host, &p, Phase::Unconfirmed).unwrap();
    assert!(s.settle(&a.host, &p, clean(), complete()).is_err());
    s.settle(&a.host, &p, clean(), Outcome::Aborted).unwrap();
    let retry = s.reserve(&[a.route()]).unwrap().unwrap();
    assert!(s
        .dispatch_resident(
            &a.host,
            &retry,
            task(&a, &binding, &policy),
            &worker,
            &cancel
        )
        .await
        .is_err());
    assert!(s.attempt_trace(retry.id).unwrap().is_none());
    assert_eq!(worker.1.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn replacement_consumes_a_fresh_slot_without_dropping_shared_resource_locks() {
    use crate::db::goals::supervision::{Observation as WorkerState, Replacement};
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let binding = resident(&a.host);
    let mut limits = budget();
    limits.host = 1;
    let mut s = rt.goal_scheduler(limits.clone()).unwrap();
    let mut plan = jobs(5, Role::Worker);
    plan[0].exclusive.push(Resource::Lock("package".into()));
    plan[1].role = Role::Retry;
    plan[2].role = Role::Retry;
    plan[2].exclusive = plan[0].exclusive.clone();
    plan[3].role = Role::Retry;
    plan[3].exclusive = plan[0].exclusive.clone();
    plan[4].dependencies = vec![plan[0].id.clone()];
    a.add(&mut s, &plan);
    let first = s.reserve(&[a.route()]).unwrap().unwrap();
    let worker = Worker(tokio::sync::Notify::new(), AtomicUsize::new(0));
    let cancel = CancellationToken::new();
    let policy = policy(&a, "p");
    let mut run = Box::pin(s.dispatch_resident(
        &a.host,
        &first,
        task(&a, &binding, &policy),
        &worker,
        &cancel,
    ));
    assert!(futures::poll!(&mut run).is_pending());
    drop(run);
    drop(s);
    let mut s = rt.goal_scheduler(limits).unwrap();
    let trace = s.attempt_trace(first.id).unwrap().unwrap();
    let watch = a.host.watch_dispatch(&trace).unwrap();
    assert_eq!(watch.local_observation().unwrap(), WorkerState::Unknown);
    assert!(s.reserve(&[a.route()]).unwrap().is_none());
    let proof = "d".repeat(64);
    let replacement = || {
        let mut t = task(&a, &binding, &policy);
        t.job.now_ms = watch.next_ms.unwrap() + 1;
        t.retry = Some(Replacement {
            watch: &watch,
            observation: WorkerState::Stopped(watch.key),
            proof: &proof,
        });
        t
    };
    s.observe(&a.host, &first, Phase::Unconfirmed).unwrap();
    s.settle(&a.host, &first, clean(), Outcome::Aborted)
        .unwrap();
    let cheaper = s.reserve(&[a.route()]).unwrap().unwrap();
    assert!(s
        .dispatch_resident(&a.host, &cheaper, replacement(), &worker, &cancel)
        .await
        .is_err());
    assert!(s.attempt_trace(cheaper.id).unwrap().is_none());
    s.settle(&a.host, &cheaper, clean(), Outcome::Aborted)
        .unwrap();
    let rejected = s.reserve(&[a.route()]).unwrap().unwrap();
    let mut stale = replacement();
    stale.job.binding_version += 1;
    assert!(s
        .dispatch_resident(&a.host, &rejected, stale, &worker, &cancel)
        .await
        .is_err());
    assert!(matches!(
        s.entries().unwrap()[0].state,
        State::Replaced { .. }
    ));
    s.observe(&a.host, &rejected, Phase::Unconfirmed).unwrap();
    s.settle(&a.host, &rejected, clean(), Outcome::Aborted)
        .unwrap();
    assert_eq!(
        s.entries().unwrap()[0].state,
        State::Aborted { ticket: first.id }
    );
    let retry = s.reserve(&[a.route()]).unwrap().unwrap();
    worker.0.notify_one();
    let receipt = s
        .dispatch_resident(&a.host, &retry, replacement(), &worker, &cancel)
        .await
        .unwrap();
    assert_eq!(receipt.text(), Ok("synthetic"));
    assert_ne!(receipt.attempt().trace_id(), trace);
    assert_eq!(worker.1.load(Ordering::SeqCst), 2);
    assert_eq!(
        a.host
            .watch_dispatch(receipt.attempt().trace_id())
            .unwrap()
            .replacements,
        1
    );
    s.settle(&a.host, &retry, clean(), complete()).unwrap();
    let downstream = s.reserve(&[a.route()]).unwrap().unwrap();
    assert_eq!(downstream.job.unit.id, "u4");
}
