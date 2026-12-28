use super::super::{
    resident_tests::{resident, task},
    scheduled_fixture::*,
};
use super::*;
use crate::db::goals::{
    supervision::Decision,
    verification::critique::{Block, Finding, Identity, Initial, Verdict},
};

struct Reviewer<'a> {
    host: &'a WorkspaceDb,
    batch: &'a Batch,
    mode: &'a str,
    probes: AtomicUsize,
}
fn observed(route: &Route) -> Observation {
    Observation {
        route: Some(route.clone()),
        tools: vec![],
        mcp: false,
        simulated: false,
    }
}
#[async_trait::async_trait]
impl TextTransport for Reviewer<'_> {
    async fn probe(
        &self,
        p: Probe<'_>,
        _: &CancellationToken,
    ) -> std::result::Result<Observation, Failure> {
        let prior = self.host.candidate_critique(self.batch).unwrap();
        assert_eq!(
            prior.owner.evidence_digest,
            digest(b"private-owner-evidence")
        );
        assert_eq!(prior.request.unwrap().reviewer.trace, p.trace_id);
        assert!(prior.verdict.is_none());
        self.probes.fetch_add(1, Ordering::SeqCst);
        Ok(observed(p.route))
    }
    async fn generate(
        &self,
        a: &Attempt,
        input: &str,
        _: &CancellationToken,
    ) -> std::result::Result<Reply, Failure> {
        assert_eq!(a.operation(), Operation::Critique);
        let value: serde_json::Value = serde_json::from_str(input).unwrap();
        assert_eq!(value.as_object().unwrap().len(), 5);
        assert_eq!(value["criteria"], serde_json::json!(["parse", "boundary"]));
        let diff = value["diff"].as_str().unwrap();
        if self.mode != "behavior" {
            assert!(diff.contains("+41"))
        }
        let rejected = self.mode == "reject"
            || (self.mode == "behavior" && !diff.lines().any(|line| line == "+42"));
        assert!(!input.contains(&digest(b"private-owner-evidence")));
        assert!(!input.contains("predicted_failures"));
        if self.mode == "pending" {
            return std::future::pending().await;
        }
        let mut obs = observed(a.requested());
        if self.mode == "mismatch" {
            obs.route.as_mut().unwrap().model = "different".into();
        }
        let mut response = serde_json::json!({
            "batch":value["batch"],
            "candidate":value["candidate"],
            "findings":[
                {"criterion":0,"finding":"Pass","line":1},
                {"criterion":if self.mode=="duplicate"{0}else{1},"finding":if rejected{"Counterexample"}else{"Pass"},"line":2}
            ]
        });
        if self.mode == "extra" {
            response["unexpected"] = true.into();
        }
        let text = response.to_string();
        Ok(Reply {
            observed: obs,
            text,
            usage: Default::default(),
        })
    }
}
fn identity(model: &str, family: &str, backend: &str) -> Identity {
    Identity {
        route: Route {
            provider: "fixture".into(),
            model: model.into(),
            profile: "p".into(),
        },
        family: family.into(),
        backend: backend.into(),
    }
}

#[tokio::test]
async fn strict_critique_blinds_owner_and_blocks_unverified_or_shared_routes() {
    let (dir, rt) = setup();
    let (a, repo, _) = fixture(dir.path(), &rt);
    let mut s = rt.goal_scheduler(budget()).unwrap();
    let binding = resident(&a.host);
    let policy = policy(&a, "p");
    let cancel = CancellationToken::new();
    a.add(&mut s, &jobs(1, Role::Worker));
    let p = s.reserve(&[a.route()]).unwrap().unwrap();
    let worker = Worker(tokio::sync::Notify::new(), AtomicUsize::new(0));
    worker.0.notify_one();
    let receipt = s
        .dispatch_resident(&a.host, &p, task(&a, &binding, &policy), &worker, &cancel)
        .await
        .unwrap();
    let trace = receipt.attempt().trace_id();
    a.host.confirm_owner_delivery(trace, binding.id).unwrap();
    a.host
        .decide_worker_output(trace, binding.id, Decision::Accepted)
        .unwrap();
    a.host
        .pin_resident_candidate(&a.goal, trace, &repo)
        .unwrap();
    s.settle(&a.host, &p, clean(), complete()).unwrap();
    let plan = plan(&a, &repo);
    let approved = digest(
        git(
            &repo,
            &[
                "diff",
                "--no-color",
                &a.goal.spec.baseline_commit,
                "HEAD",
                "--",
            ],
        )
        .as_bytes(),
    );
    let initial = Initial {
        recommend: true,
        risks: vec![Risk::Runtime, Risk::Static],
        predicted_failures: BTreeSet::from([1]),
        evidence_digest: digest(b"private-owner-evidence"),
    };
    let mut previous: Option<Batch> = None;
    for mode in [
        "unknown",
        "family",
        "backend",
        "ambiguous",
        "mismatch",
        "duplicate",
        "extra",
        "pending",
        "accept",
        "reject",
        "reroll",
    ] {
        let b = s
            .begin_verification(
                &a.workspace,
                &a.host,
                &a.goal,
                plan.clone(),
                previous.as_ref().map(Batch::id),
                &repo,
            )
            .unwrap();
        if let Some(last) = previous.as_ref() {
            assert!(a.host.candidate_critique(last).is_err());
        }
        let mut u = unit(mode, mode, Role::Verify);
        u.refs = vec![b.critique_ref()];
        a.add(&mut s, &[u]);
        let p = s.reserve(&[a.route()]).unwrap().unwrap();
        let mut registry = vec![
            identity("writer", "family-a", "alpha"),
            identity("critique", "family-b", "beta"),
        ];
        match mode {
            "unknown" => registry[1].family = "unknown".into(),
            "family" => registry[1].family = "family-a".into(),
            "backend" => registry[1].backend = "alpha".into(),
            "ambiguous" => registry.push(registry[1].clone()),
            _ => {}
        }
        let review = Reviewer {
            host: &a.host,
            batch: &b,
            mode,
            probes: AtomicUsize::new(0),
        };
        let request = || CritiqueTask {
            batch: &b,
            checkout: &repo,
            approved_diff_digest: &approved,
            registry: &registry,
            policy: &policy,
        };
        assert!(s
            .critique(&a.host, &p, request(), &review, &cancel)
            .await
            .is_err());
        a.host.initial_assessment(&b, trace, &initial).unwrap();
        assert!(a.host.initial_assessment(&b, trace, &initial).is_err());
        let mut bad = request();
        bad.approved_diff_digest = "wrong";
        assert!(s
            .critique(&a.host, &p, bad, &review, &cancel)
            .await
            .is_err());
        assert_eq!(review.probes.load(Ordering::SeqCst), 0);
        if mode == "pending" {
            let mut run = Box::pin(s.critique(&a.host, &p, request(), &review, &cancel));
            assert!(futures::poll!(&mut run).is_pending());
            assert_eq!(review.probes.load(Ordering::SeqCst), 1);
            let mut other = rt.goal_scheduler(budget()).unwrap();
            other.observe(&a.host, &p, Phase::Unconfirmed).unwrap();
            assert!(other
                .settle(&a.host, &p, clean(), Outcome::Aborted)
                .is_err());
            drop(run);
            assert!(other
                .begin_verification(
                    &a.workspace,
                    &a.host,
                    &a.goal,
                    plan.clone(),
                    Some(b.id()),
                    &repo
                )
                .is_err());
            assert!(a.host.candidate_critique(&b).unwrap().verdict.is_none());
            other
                .settle(&a.host, &p, clean(), Outcome::Aborted)
                .unwrap();
            previous = Some(b);
            continue;
        }
        let verdict = s
            .critique(&a.host, &p, request(), &review, &cancel)
            .await
            .unwrap();
        assert!(s
            .critique(&a.host, &p, request(), &review, &cancel)
            .await
            .is_err());
        let state = a.host.candidate_critique(&b).unwrap();
        assert_eq!(state.owner, initial);
        assert_eq!(state.verdict, Some(verdict.clone()));
        assert_eq!(
            review.probes.load(Ordering::SeqCst),
            usize::from(matches!(
                mode,
                "mismatch" | "duplicate" | "extra" | "reject" | "accept"
            ))
        );
        let outcome = match mode {
            "accept" | "reject" => {
                let Verdict::Assessed { assessment, digest } = verdict else {
                    panic!("expected verdict")
                };
                assert_eq!(assessment.recommends(), mode == "accept");
                if mode == "reject" {
                    assert_eq!(assessment.findings[1].finding, Finding::Counterexample);
                    assert!(s.settle(&a.host, &p, clean(), success(digest)).is_err());
                    Outcome::Aborted
                } else {
                    success(digest)
                }
            }
            _ => {
                let expected = match mode {
                    "unknown" | "ambiguous" => Block::IdentityUnknown,
                    "family" => Block::SameFamily,
                    "backend" => Block::SameBackend,
                    "mismatch" => Block::ReceiptFailed,
                    "duplicate" | "extra" => Block::InvalidResponse,
                    "reroll" => Block::RepairRequired,
                    _ => unreachable!(),
                };
                assert_eq!(verdict, Verdict::Blocked(expected));
                Outcome::Aborted
            }
        };
        assert!(s.settle(&a.host, &p, clean(), complete()).is_err());
        s.settle(&a.host, &p, clean(), outcome).unwrap();
        assert!(s
            .verified_candidate(&a.workspace, &a.host, &b, &repo)
            .is_err());
        previous = Some(b);
    }
}

mod candidate_cycle;
