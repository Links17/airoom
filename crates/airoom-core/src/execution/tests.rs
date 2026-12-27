use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

struct Fake {
    probe: Result<Observation, Failure>,
    reply: Mutex<Option<Result<Reply, Failure>>>,
    probes: AtomicUsize,
    generates: AtomicUsize,
}

impl Fake {
    fn new(probe: Result<Observation, Failure>, reply: Result<Reply, Failure>) -> Self {
        Self {
            probe,
            reply: Mutex::new(Some(reply)),
            probes: AtomicUsize::new(0),
            generates: AtomicUsize::new(0),
        }
    }
    fn probes(&self) -> usize {
        self.probes.load(Ordering::SeqCst)
    }
    fn generates(&self) -> usize {
        self.generates.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl TextTransport for Fake {
    async fn probe(&self, _: Probe<'_>, _: &CancellationToken) -> Result<Observation, Failure> {
        self.probes.fetch_add(1, Ordering::SeqCst);
        self.probe.clone()
    }
    async fn generate(
        &self,
        _: &Attempt,
        _: &str,
        _: &CancellationToken,
    ) -> Result<Reply, Failure> {
        self.generates.fetch_add(1, Ordering::SeqCst);
        self.reply
            .lock()
            .unwrap()
            .take()
            .unwrap_or(Err(Failure::InvalidResponse))
    }
}

fn route(model: &str) -> Route {
    Route {
        provider: "p".into(),
        model: model.into(),
        profile: "default".into(),
    }
}
fn attempt(model: &str) -> Attempt {
    Attempt {
        goal: None,
        id: "a".into(),
        project: "proj".into(),
        version: 1,
        operation: Operation::Plan,
        requested: route(model),
    }
}
fn obs(route: Option<Route>) -> Observation {
    Observation {
        route,
        tools: vec![],
        mcp: false,
        simulated: false,
    }
}
fn ok_obs(model: &str) -> Observation {
    obs(Some(route(model)))
}
fn reply(observed: Observation) -> Reply {
    Reply {
        observed,
        text: "model text".into(),
        usage: TokenUsage::default(),
    }
}
fn cancel() -> CancellationToken {
    CancellationToken::new()
}

async fn denied(probe: Result<Observation, Failure>, expected: Failure) {
    let t = Fake::new(probe, Err(Failure::InvalidResponse));
    let r = run(&t, attempt("m"), "project input", &cancel()).await;
    assert_eq!(r.result, Err(expected));
    assert_eq!(r.probes, 1);
    assert_eq!(t.probes(), 1);
    assert_eq!(t.generates(), 0);
}

#[tokio::test]
async fn auth_probe_blocks_generation() {
    denied(Err(Failure::Authentication), Failure::Authentication).await;
}

#[tokio::test]
async fn unexpected_tools_probe_blocks_generation() {
    let mut o = ok_obs("m");
    o.tools.push("bash".into());
    denied(Ok(o), Failure::UnexpectedTools).await;
}

#[tokio::test]
async fn mcp_probe_blocks_generation() {
    let mut o = ok_obs("m");
    o.mcp = true;
    denied(Ok(o), Failure::UnexpectedTools).await;
}

#[tokio::test]
async fn mock_probe_blocks_generation() {
    let mut o = ok_obs("m");
    o.simulated = true;
    denied(Ok(o), Failure::MockProvider).await;
}

#[tokio::test]
async fn quota_probe_blocks_generation() {
    denied(Err(Failure::Quota), Failure::Quota).await;
}

#[tokio::test]
async fn unknown_route_probe_blocks_generation() {
    denied(Ok(obs(None)), Failure::UnknownRoute).await;
}

#[tokio::test]
async fn missing_model_probe_blocks_generation() {
    denied(Err(Failure::ModelUnavailable), Failure::ModelUnavailable).await;
    denied(Ok(ok_obs("")), Failure::UnknownRoute).await;
}

#[tokio::test]
async fn changed_final_route_rejected_but_usage_kept() {
    let changed = route("other");
    let t = Fake::new(Ok(ok_obs("m")), Ok(reply(obs(Some(changed.clone())))));
    let r = run(&t, attempt("m"), "project input", &cancel()).await;
    assert_eq!(t.probes(), 1);
    assert_eq!(t.generates(), 1);
    assert_eq!(r.result, Err(Failure::RouteMismatch));
    assert_eq!(r.observed, Some(changed));
    assert!(r.usage.is_some());
}

#[test]
fn strict_policy_and_separate_pins() {
    let mk = || Routes {
        plan: route("synth-plan-a"),
        architecture: route("synth-arch-a"),
        implement: route("synth-impl-a"),
        critique: route("synth-crit-a"),
        review: route("synth-rev-a"),
    };
    for project in ["proj-alpha", "proj-beta"] {
        let routes = mk();
        let expected = [
            (Operation::Plan, routes.plan.clone()),
            (Operation::Architecture, routes.architecture.clone()),
            (Operation::Implement, routes.implement.clone()),
            (Operation::Critique, routes.critique.clone()),
            (Operation::Review, routes.review.clone()),
        ];
        let policy = Policy::new(project.to_string(), 1, routes).unwrap();
        let other = if project == "proj-alpha" {
            "proj-beta"
        } else {
            "proj-alpha"
        };
        assert!(matches!(
            policy.pin(other, Operation::Plan, Operation::Plan),
            Err(Failure::Unauthorized)
        ));
        assert!(matches!(
            policy.pin(project, Operation::Plan, Operation::Implement),
            Err(Failure::Unauthorized)
        ));
        assert!(matches!(
            policy.pin(project, Operation::Implement, Operation::Review),
            Err(Failure::Unauthorized)
        ));
        let mut ids = std::collections::HashSet::new();
        for (op, want) in expected {
            let attempt = policy.pin(project, op, op).unwrap();
            assert_eq!(attempt.operation(), op);
            assert_eq!(attempt.requested(), &want);
            assert!(ids.insert(attempt.trace_id().to_string()));
        }
        assert_eq!(ids.len(), 5);
    }
}

#[test]
fn version_change_makes_new_attempt_without_mutating_old_evidence() {
    let mk = || Routes {
        plan: route("synth-plan-v"),
        architecture: route("synth-arch-v"),
        implement: route("synth-impl-v"),
        critique: route("synth-crit-v"),
        review: route("synth-rev-v"),
    };
    let old_policy = Policy::new("proj-version".to_string(), 1, mk()).unwrap();
    let old = old_policy
        .pin("proj-version", Operation::Plan, Operation::Plan)
        .unwrap();
    let old_id = old.trace_id().to_string();
    let old_route = old.requested().clone();
    let new_policy = Policy::new("proj-version".to_string(), 2, mk()).unwrap();
    let new = new_policy
        .pin("proj-version", Operation::Plan, Operation::Plan)
        .unwrap();
    assert_ne!(new.trace_id(), old_id.as_str());
    assert_eq!(new.policy_version(), 2);
    assert_eq!(old.trace_id(), old_id.as_str());
    assert_eq!(old.policy_version(), 1);
    assert_eq!(old.requested(), &old_route);
    assert_eq!(new.requested(), &old_route);
}
#[tokio::test]
async fn retries_one_transient_probe_on_the_same_attempt_only() {
    struct RetryTransport(Mutex<Vec<(String, Route)>>);
    #[async_trait]
    impl TextTransport for RetryTransport {
        async fn probe(&self, a: Probe<'_>, _: &CancellationToken) -> Result<Observation, Failure> {
            let mut seen = self.0.lock().unwrap();
            let Probe { trace_id, route } = a;
            seen.push((trace_id.into(), route.clone()));
            if seen.len() == 1 {
                Err(Failure::Transient)
            } else {
                Ok(ok_obs("m"))
            }
        }
        async fn generate(
            &self,
            a: &Attempt,
            input: &str,
            _: &CancellationToken,
        ) -> Result<Reply, Failure> {
            assert_eq!(input, "allowed");
            assert_eq!(a.requested(), &route("m"));
            assert!(a.allowed_tools().is_empty());
            Ok(reply(ok_obs("m")))
        }
    }
    let t = RetryTransport(Mutex::new(vec![]));
    let receipt = run(&t, attempt("m"), "allowed", &cancel()).await;
    assert_eq!(receipt.text(), Ok("model text"));
    assert_eq!(receipt.probes, 2);
    assert_eq!(*t.0.lock().unwrap(), vec![("a".to_string(), route("m")); 2]);
    let unsuccessful = Fake::new(Err(Failure::Transient), Err(Failure::InvalidResponse));
    let receipt = run(&unsuccessful, attempt("m"), "allowed", &cancel()).await;
    assert_eq!(receipt.text(), Err(Failure::Transient));
    assert_eq!(unsuccessful.probes(), 2);
    assert_eq!(unsuccessful.generates(), 0);
}

#[tokio::test]
async fn profile_switch_or_tools_in_the_answer_discards_text() {
    let mut other = route("m");
    other.profile = "other".into();
    let mut enabled = ok_obs("m");
    enabled.tools.push("terminal".into());
    for (observation, failure) in [
        (obs(Some(other)), Failure::RouteMismatch),
        (enabled, Failure::UnexpectedTools),
        (obs(None), Failure::UnknownRoute),
    ] {
        let t = Fake::new(Ok(ok_obs("m")), Ok(reply(observation)));
        let receipt = run(&t, attempt("m"), "approved", &cancel()).await;
        assert_eq!(receipt.text(), Err(failure));
        assert_eq!(receipt.probed, Some(route("m")));
        assert!(receipt.usage.is_some());
    }
}

#[tokio::test]
async fn failure_or_cancellation_never_replays_project_input() {
    let t = Fake::new(Ok(ok_obs("m")), Err(Failure::Transient));
    let token = cancel();
    token.cancel();
    let stopped = run(&t, attempt("m"), "sensitive input", &token).await;
    assert_eq!(stopped.text(), Err(Failure::Cancelled));
    assert_eq!((stopped.probes, t.probes(), t.generates()), (0, 0, 0));
    let attempted = run(&t, attempt("m"), "sensitive input", &cancel()).await;
    assert_eq!((attempted.probes, t.generates()), (1, 1));
    assert_eq!(attempted.observed, None);
    assert_eq!(attempted.probed, Some(route("m")));
    let error = attempted.text().unwrap_err();
    assert_eq!(error, Failure::Transient);
    assert!(!error.diagnostic().contains("sensitive input"));
}

#[tokio::test]
async fn cancellation_during_a_failing_probe_wins_without_retry() {
    struct Interrupted;
    #[async_trait]
    impl TextTransport for Interrupted {
        async fn probe(
            &self,
            _: Probe<'_>,
            cancel: &CancellationToken,
        ) -> Result<Observation, Failure> {
            cancel.cancel();
            Err(Failure::Transient)
        }
        async fn generate(
            &self,
            _: &Attempt,
            _: &str,
            _: &CancellationToken,
        ) -> Result<Reply, Failure> {
            panic!("the cancelled probe must stop before sending input")
        }
    }
    let receipt = run(&Interrupted, attempt("m"), "private", &cancel()).await;
    assert_eq!(receipt.probes, 1);
    assert_eq!(receipt.text(), Err(Failure::Cancelled));
}

#[test]
fn changing_only_the_worker_profile_does_not_create_an_independent_reviewer() {
    let mut reviewer = route("implementation");
    reviewer.profile = "review-profile".into();
    let routes = Routes {
        plan: route("planning"),
        architecture: route("architecture"),
        implement: route("implementation"),
        critique: route("critique"),
        review: reviewer,
    };
    assert!(matches!(
        Policy::new("project".into(), 1, routes),
        Err(Failure::Unauthorized)
    ));
}

#[tokio::test]
async fn mismatched_probe_and_malformed_answer_never_authorize_a_result() {
    denied(Ok(ok_obs("different")), Failure::RouteMismatch).await;
    let mut empty = reply(ok_obs("m"));
    empty.text = "   ".into();
    let t = Fake::new(Ok(ok_obs("m")), Ok(empty));
    let r = run(&t, attempt("m"), "project context", &cancel()).await;
    assert_eq!(r.text(), Err(Failure::InvalidResponse));
    assert_eq!(r.attempt().requested(), &route("m"));
    assert_eq!(r.probed_route(), Some(&route("m")));
    assert_eq!(r.observed_route(), Some(&route("m")));
    assert_eq!(r.probe_count(), 1);
    assert!(r.usage().is_some());
}
