use super::super::super::resident_tests::setup_room;
use super::*;
use crate::db::goals::residents::rooms::{Access, DispatchGrant, Phase as RoomPhase};
use crate::db::goals::residents::ux::{Capture, VisualReport};
use crate::db::goals::{
    plan::Condition, repair::Terminal, reports::Expected, residents::Verification,
    verification::reconcile::Action, worktrees::provider::WorkspaceProvider,
};

struct Fix<'a>(&'a str, &'a str);
#[async_trait::async_trait]
impl TextTransport for Fix<'_> {
    async fn probe(
        &self,
        p: Probe<'_>,
        _: &CancellationToken,
    ) -> std::result::Result<Observation, Failure> {
        Ok(observed(p.route))
    }
    async fn generate(
        &self,
        a: &Attempt,
        input: &str,
        _: &CancellationToken,
    ) -> std::result::Result<Reply, Failure> {
        let v: serde_json::Value = serde_json::from_str(input).unwrap();
        assert_eq!(a.operation(), Operation::Implement);
        assert_eq!(v["unit"], "worker1");
        assert_eq!(v["finding"]["finding"], "Counterexample");
        assert_eq!(v["finding"]["criterion"], 1);
        assert_eq!(v["finding"]["line"], 2);
        assert!(v["evidence_digest"].as_str().unwrap().len() == 64);
        assert!(!input.contains("private-owner-evidence"));
        Ok(Reply {
            observed: observed(a.requested()),
            usage: Default::default(),
            text: serde_json::json!({
                "version":1,"baseline":v["baseline"],"path":v["path"],"find":self.0,"replace":self.1
            })
            .to_string(),
        })
    }
}
fn artifact(b: &Batch, i: usize, answer: &str, pass: bool) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "schema_version":1,"criterion":i,"candidate_sha":b.plan().candidate().sha,
        "environment":"mac","verifier_version":"1","executed":1,
        "passed":usize::from(pass),"failed":usize::from(!pass),
        "reason":if pass{None}else{Some(format!("expected 42, got {answer}"))}
    }))
    .unwrap()
}

#[tokio::test]
async fn reject_repair_and_review_the_new_head() {
    cycle(&["41", "42"], false, false).await
}
#[tokio::test]
async fn failed_last_attempt_escalates_with_both_evidence_digests() {
    cycle(&["41", "43", "44"], false, false).await
}
#[tokio::test]
async fn reviewer_rejection_alone_never_starts_a_repair() {
    cycle(&["41"], true, false).await
}

#[tokio::test]
async fn room_repair_keeps_both_runs_and_requires_a_new_signoff() {
    cycle(&["41", "42"], false, true).await
}

#[tokio::test]
async fn ux_mismatch_with_passing_technical_and_model_checks_requires_reproduction() {
    cycle(&["42"], true, true).await
}

mod delivery_tests;
mod visual_tests;
#[tokio::test]
async fn delivery_lost_replies_reconcile_before_any_later_action() {
    run_cycle(&["41", "42"], false, true, "github-merge").await;
}
#[tokio::test]
async fn backport_requires_target_checks_and_fresh_review() {
    run_cycle(&["42"], false, false, "github-merge").await;
}
async fn cycle(values: &[&str], technical_pass: bool, in_room: bool) {
    run_cycle(values, technical_pass, in_room, "github-pr").await
}
async fn run_cycle(values: &[&str], technical_pass: bool, in_room: bool, boundary: &str) {
    let (dir, rt) = setup();
    let (mut a, repo, pool) = fixture(dir.path(), &rt);
    if values[0] == "42" {
        std::fs::write(repo.join("answer"), "42").unwrap();
        git(&repo, &["commit", "-qam", "passes technical checks"]);
    }
    let mut spec = a.goal.spec.clone();
    let release = !in_room && boundary == "github-merge";
    if in_room || release {
        spec.delivery_boundary = boundary.into();
    }
    spec.allowed_scope = vec!["answer".into()];
    a.goal = a
        .host
        .revise_goal(&a.goal.id, a.goal.version, spec)
        .unwrap();
    let mut s = rt.goal_scheduler(budget()).unwrap();
    let binding = resident(&a.host);
    let room = if in_room {
        setup_room(&mut a)
    } else {
        String::new()
    };
    let ids = [binding.id];
    let access = Access {
        workspace: &a.host,
        room: &room,
        actor: None,
        member: true,
        can_request: true,
        roster: &ids,
    };
    let grant = if in_room {
        let receipt = access
            .receive("source", &a.goal.id, a.goal.revision, &ids, 12)
            .unwrap();
        Some(DispatchGrant {
            access: &access,
            source: "source",
            acknowledgement: receipt.acknowledgement.unwrap(),
            can_dispatch: true,
            can_retry: true,
        })
    } else {
        None
    };
    let policy = policy(&a, "p");
    let cancel = CancellationToken::new();
    let db = rt
        .goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .unwrap();
    let provider = GitProvider::new(&db, &repo, &pool);
    let release = release.then(|| super::backport_tests::release(&mut s, &a, &repo, &provider));
    let worker = Worker(tokio::sync::Notify::new(), AtomicUsize::new(0));
    worker.0.notify_one();
    let mut units = jobs(1, Role::Worker);
    units[0].outputs = vec!["answer".into()];
    let design =
        in_room.then(|| super::super::super::design_tests::approved(&mut s, &a, &units[0]));
    a.add(&mut s, &units);
    let p = s.reserve(&[a.route()]).unwrap().unwrap();
    let receipt = match &grant {
        Some(g) => {
            s.dispatch_room(&p, g, task(&a, &binding, &policy), &worker, &cancel)
                .await
        }
        None => {
            s.dispatch_resident(&a.host, &p, task(&a, &binding, &policy), &worker, &cancel)
                .await
        }
    }
    .unwrap();
    let mut trace = receipt.attempt().trace_id().to_string();
    a.host.confirm_owner_delivery(&trace, binding.id).unwrap();
    a.host
        .decide_worker_output(&trace, binding.id, Decision::Accepted)
        .unwrap();
    if design.is_some() {
        std::fs::write(repo.join("unexpected.html"), "not approved").unwrap();
        git(&repo, &["add", "unexpected.html"]);
        git(&repo, &["commit", "-qm", "unapproved"]);
        assert!(a
            .host
            .pin_resident_candidate(&a.goal, &trace, &repo)
            .is_err());
        git(&repo, &["revert", "--no-edit", "HEAD"]);
    }
    a.host
        .pin_resident_candidate(&a.goal, &trace, &repo)
        .unwrap();
    s.settle(&a.host, &p, clean(), complete()).unwrap();

    let mut previous: Option<Batch> = None;
    for (round, &value) in values.iter().enumerate() {
        let b = s
            .begin_verification(
                &a.workspace,
                &a.host,
                &a.goal,
                plan(&a, &repo),
                previous.as_ref().map(Batch::id),
                &repo,
            )
            .unwrap();
        if let Some(ref old) = previous {
            assert!(a.host.verification_status(old).is_err());
            assert!(s
                .reconcile_candidate(&a.workspace, &a.host, old, &repo, 2)
                .is_err());
            assert!(a.host.candidate_reconciliation(old).is_err());
            assert!(a.host.verification_status(&b).unwrap().records.is_empty());
        }
        a.add(&mut s, &requests(&b, &format!("check{round}")));
        let mut artifacts = vec![];
        for i in 0..2 {
            let p = s.reserve(&[a.route()]).unwrap().unwrap();
            let (_, record) = s
                .run_verification(
                    &a.host,
                    &p,
                    &provider,
                    &b,
                    i,
                    DEFINITION,
                    |path, _, invocation| {
                        let answer = std::fs::read_to_string(path.join("answer")).unwrap();
                        assert_eq!(answer, value);
                        let pass = if i == 0 {
                            answer.parse::<u32>().is_ok()
                        } else {
                            technical_pass || answer == "42"
                        };
                        let bytes = artifact(&b, i, &answer, pass);
                        let d = digest(&bytes);
                        artifacts.push(bytes.clone());
                        invocation.attest(
                            invocation.id(),
                            Mode::Offline,
                            bytes,
                            d.clone(),
                            format!("artifact://sha256/{d}"),
                        )
                    },
                )
                .unwrap();
            s.release_checkout(&a.host, &p, &provider, clean().release, true)
                .unwrap();
            let outcome = if record.evidence.outcome == crate::db::goals::Outcome::Passed {
                success(record.evidence.digest)
            } else {
                Outcome::Aborted
            };
            s.settle(&a.host, &p, clean(), outcome).unwrap()
        }
        let mut u = unit(&format!("crit{round}"), "blind", Role::Verify);
        u.refs = vec![b.critique_ref()];
        a.add(&mut s, &[u]);
        let p = s.reserve(&[a.route()]).unwrap().unwrap();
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
        a.host
            .initial_assessment(
                &b,
                &trace,
                &Initial {
                    recommend: true,
                    risks: vec![Risk::Static; 2],
                    predicted_failures: BTreeSet::new(),
                    evidence_digest: digest(b"private-owner-evidence"),
                },
            )
            .unwrap();
        let reviewer = Reviewer {
            host: &a.host,
            batch: &b,
            mode: "behavior",
            probes: AtomicUsize::new(0),
        };
        let verdict = s
            .critique(
                &a.host,
                &p,
                CritiqueTask {
                    batch: &b,
                    checkout: &repo,
                    approved_diff_digest: &approved,
                    registry: &[
                        identity("writer", "family-a", "alpha"),
                        identity("critique", "family-b", "beta"),
                    ],
                    policy: &policy,
                },
                &reviewer,
                &cancel,
            )
            .await
            .unwrap();
        let Verdict::Assessed {
            assessment,
            digest: review_digest,
        } = verdict
        else {
            panic!("missing independent verdict")
        };
        assert_eq!(assessment.recommends(), value == "42");
        assert!(s
            .reconcile_candidate(&a.workspace, &a.host, &b, &repo, 2)
            .is_err());
        assert_eq!(a.host.goal_snapshot(&a.goal.id, None).unwrap(), a.goal);
        let outcome = if assessment.recommends() {
            success(review_digest)
        } else {
            Outcome::Aborted
        };
        s.settle(&a.host, &p, clean(), outcome).unwrap();
        if let Some(r) = &design {
            assert!(s
                .reconcile_candidate(&a.workspace, &a.host, &b, &repo, 2)
                .is_err());
            let capture = |width: u32| Capture {
                width,
                screenshot: format!(
                    "artifact://sha256/{}",
                    digest(format!("{value}-{width}").as_bytes())
                ),
                interaction: "Select result using keyboard".into(),
                mismatch: (technical_pass || value != "42").then(|| "Unexpected focus view".into()),
            };
            let report = VisualReport {
                batch: b.id(),
                candidate: b.plan().candidate().sha.clone(),
                review: r.clone(),
                desktop: capture(1440),
                mobile: capture(390),
            };
            let save = |v: &VisualReport| a.host.record_visual(&b, r.resident, v);
            assert!(a.host.record_visual(&b, binding.id, &report).is_err());
            assert!(save(&VisualReport {
                mobile: capture(1000),
                ..report.clone()
            })
            .is_err());
            assert!(save(&VisualReport {
                candidate: "0".repeat(40),
                ..report.clone()
            })
            .is_err());
            let mut forged = report.clone();
            forged.review.selected = Some("steps".into());
            assert!(save(&forged).is_err());
            let mut missing = report.clone();
            missing.mobile.interaction.clear();
            assert!(save(&missing).is_err());
            missing = report.clone();
            missing.mobile.screenshot = report.desktop.screenshot.clone();
            assert!(save(&missing).is_err());
            visual_tests::check_recording(&db, &a, &b, &report, previous.as_ref(), value, || {
                s.reconcile_candidate(&a.workspace, &a.host, &b, &repo, 2)
                    .is_err()
            });
            save(&report).unwrap();
            assert!(save(&VisualReport {
                mobile: capture(400),
                ..report.clone()
            })
            .is_err());
            assert_eq!(a.host.visual_report(b.id()).unwrap(), Some(report));
        }
        let report = s
            .reconcile_candidate(&a.workspace, &a.host, &b, &repo, 2)
            .unwrap();
        s = rt.goal_scheduler(budget()).unwrap();
        assert_eq!(
            s.reconcile_candidate(&a.workspace, &a.host, &b, &repo, 4)
                .unwrap(),
            report
        );
        a.goal = a.host.goal_snapshot(&a.goal.id, None).unwrap();
        assert_eq!(a.goal.checks.len(), 2 * (round + 1));
        assert_eq!(report.writer, trace);
        let checks: Vec<_> = report
            .criteria
            .iter()
            .zip(&artifacts)
            .map(|(c, bytes)| {
                let e = &c.evidence;
                Verification {
                    artifact: bytes,
                    pin: Expected {
                        criterion: e.criterion,
                        candidate_sha: &e.candidate_sha,
                        environment: &e.environment,
                        verifier_version: &e.verifier_version,
                        digest: &e.digest,
                        artifact_ref: &e.artifact_ref,
                    },
                }
            })
            .collect();
        let review = a.host.review_resident_bug(&a.goal, &trace, &repo, &checks);
        let repair = a.host.repair_state(&a.goal.id, a.goal.revision, 1).unwrap();
        if let Some((allow, r)) = &release {
            assert!(report.ready_for_review());
            review.unwrap();
            delivery_tests::backport(&a, &b, &repo, allow, r, &db);
            return;
        }
        if technical_pass {
            assert!(repair.is_none());
            assert!(review.is_err());
            assert_eq!(report.criteria[1].action, Action::Reproduce);
            return;
        }
        let (_, ledger) = repair.unwrap();
        assert_eq!(ledger.budget(), 2);
        assert_eq!(ledger.rounds_used() as usize, round);
        if value == "42" {
            assert_eq!(ledger.terminal(), Some(&Terminal::Accepted));
            assert!(report.ready_for_review());
            review.unwrap();
            if !in_room {
                delivery_tests::local(&a, &b, &repo);
            }
            if in_room {
                let progress = || access.progress(&a.goal.id, "source", 15).unwrap();
                let current = progress();
                assert_eq!(current.runs.len(), 2);
                let old = &current.runs[0];
                let new = &current.runs[1];
                assert!(!old.active_writer);
                assert!(new.active_writer);
                assert_eq!(new.trace, trace);
                assert_eq!(new.phase, RoomPhase::Verified);
                assert_eq!(new.evidence.len(), 2);
                use crate::db::goals::delivery;
                let target = delivery::Route {
                    repository: "fixture/demo".into(),
                    target: "integration".into(),
                    source: "goals/repair".into(),
                    base: a.goal.spec.baseline_commit.clone(),
                    head: b.plan().candidate().sha.clone(),
                    risk: "low".into(),
                    policy_version: 1,
                };
                let policy = delivery::Policy {
                    route: target.clone(),
                    reviewer: "eng".into(),
                    allowed: BTreeSet::from([delivery::Action::Publish]),
                    required: BTreeSet::from(["desktop".into()]),
                    method: delivery::MergeMethod::Queue,
                };
                let observation = delivery::Observation {
                    route: target,
                    permissions: policy.allowed.clone(),
                    remote: delivery::Remote::NoBranch,
                };
                let preview = || {
                    a.host
                        .preview_delivery(&b, &repo, &policy, &observation)
                        .unwrap()
                };
                assert_eq!(
                    preview(),
                    delivery::Preview::Blocked("room acceptance pending")
                );
                assert!(access
                    .accept_verified("source", old.event, a.goal.version, &repo, true, 15)
                    .is_err());
                access
                    .accept_verified("source", new.event, a.goal.version, &repo, true, 15)
                    .unwrap();
                assert_eq!(progress().runs[1].phase, RoomPhase::Accepted);
                let projection = rt
                    .desktop_goal_sync(
                        &a.workspace,
                        crate::runtime::goal_client::Request::RoomProgress {
                            room: room.clone(),
                            goal: a.goal.id.clone(),
                            source: "source".into(),
                        },
                    )
                    .unwrap();
                let attempts = projection["runs"].as_array().unwrap();
                assert_eq!(attempts.len(), 2);
                assert_eq!(attempts[0]["event"], serde_json::json!(old.event));
                assert!(attempts[0]["acceptance"].is_null());
                assert_eq!(attempts[1]["phase"], "Accepted");
                assert_eq!(attempts[1]["event"], serde_json::json!(new.event));
                assert_eq!(attempts[1]["candidate"], b.plan().candidate().sha);
                assert!(attempts[1]["acceptance"].is_string());
                for proof in attempts[1]["evidence"].as_array().unwrap() {
                    assert_eq!(proof["candidate"], b.plan().candidate().sha);
                    assert_eq!(proof["outcome"], "Passed");
                }
                assert_eq!(
                    preview(),
                    delivery::Preview::Proposed(delivery::Action::Publish)
                );
                if boundary == "github-pr" {
                    let original: String = db
                        .query_row("SELECT content FROM messages WHERE id='source'", [], |r| {
                            r.get(0)
                        })
                        .unwrap();
                    let edit = |content: &str| {
                        assert_eq!(
                            db.execute(
                                "UPDATE messages SET content=?1 WHERE id='source'",
                                [content]
                            )
                            .unwrap(),
                            1
                        )
                    };
                    edit("replacement request");
                    assert_eq!(
                        preview(),
                        delivery::Preview::Blocked("room acceptance pending")
                    );
                    edit(&original);
                    let pause = |paused: bool| {
                        assert_eq!(
                            db.execute(
                                "UPDATE rooms SET is_paused=?1 WHERE id=?2",
                                rusqlite::params![paused, room]
                            )
                            .unwrap(),
                            1
                        )
                    };
                    pause(true);
                    assert_eq!(
                        preview(),
                        delivery::Preview::Blocked("room acceptance pending")
                    );
                    pause(false);
                    assert_eq!(
                        preview(),
                        delivery::Preview::Proposed(delivery::Action::Publish)
                    );
                }
                delivery_tests::exercise(&a, &rt, &b, &repo, policy, boundary == "github-merge");
                if boundary == "github-pr" {
                    let items = a
                        .host
                        .delivery_feedback(&a.goal.id, a.goal.revision)
                        .unwrap();
                    let feedback = &items[1];
                    let begin = |f: &delivery::Feedback, plan: Plan| {
                        s.begin_feedback_verification(
                            &a.workspace,
                            &a.host,
                            &a.goal,
                            f,
                            plan,
                            &repo,
                        )
                    };
                    assert!(begin(feedback, plan(&a, &repo)).is_err());
                    let mut definitions = b.plan().checks().to_vec();
                    definitions[0].definition_digest = digest(b"reproducer");
                    let next = Plan::freeze(&a.goal, &repo, b"prepare-v1", definitions).unwrap();
                    assert!(begin(&items[0], next.clone()).is_err());
                    let new = begin(feedback, next.clone()).unwrap();
                    assert!(begin(feedback, next).is_err());
                    assert!(a
                        .host
                        .verification_status(&new)
                        .unwrap()
                        .missing
                        .contains(&0));
                } else {
                    s.begin_verification(
                        &a.workspace,
                        &a.host,
                        &a.goal,
                        plan(&a, &repo),
                        Some(b.id()),
                        &repo,
                    )
                    .unwrap();
                }
                assert!(progress().runs[1].acceptance.is_none());
                assert!(access
                    .accept_verified("source", new.event, a.goal.version, &repo, true, 15)
                    .is_err());
                assert!(a
                    .host
                    .review_resident_bug(&a.goal, &trace, &repo, &checks)
                    .is_err());
                return;
            }
            s.verified_candidate(&a.workspace, &a.host, &b, &repo)
                .unwrap();
            return;
        }
        assert!(review.is_err());
        assert!(!report.ready_for_review());
        let Some(&after) = values.get(round + 1) else {
            let Action::Escalate {
                history,
                intervention,
            } = &report.criteria[1].action
            else {
                panic!("no escalation")
            };
            assert!(intervention.contains("exhausted"));
            assert_eq!(history.terminal(), Some(&Terminal::Exhausted));
            assert_eq!(history.history().len(), 2);
            assert_eq!(
                history.history()[1].evidence_id,
                report.criteria[1].evidence.digest
            );
            return;
        };
        assert!(
            matches!(report.criteria[1].action,Action::Repair{remaining,..} if remaining as usize==2-round)
        );
        let mut u = unit(&format!("fix{round}"), &format!("fix{round}"), Role::Worker);
        u.outputs = vec!["answer".into()];
        u.refs = vec![b.repair_ref(1)];
        u.mounts = 1;
        u.bytes = 1000;
        a.add(&mut s, &[u]);
        let p = s.reserve(&[a.route()]).unwrap().unwrap();
        let conditions = [Condition::default(), Condition::default()];
        let request = || RepairTask {
            batch: &b,
            checkout: &repo,
            job: task(&a, &binding, &policy).job,
            path: "answer",
            criterion: 1,
            conditions: &conditions,
            decision: None,
            artifact: &artifacts[1],
            policy: &policy,
        };
        let mut forged = request();
        forged.artifact = &artifacts[0];
        assert!(s
            .dispatch_candidate_repair(&a.host, &p, &provider, forged, &Fix(value, after), &cancel)
            .await
            .is_err());
        assert!(s.checkout_status(p.id).unwrap().is_none());
        let fix = Fix(value, after);
        let (lease, output) = match &grant {
            Some(g) => {
                assert!(s
                    .dispatch_room_repair(&p, g, false, &provider, request(), &fix, &cancel)
                    .await
                    .is_err());
                let mut bad = request();
                bad.job.approved_input = "swapped";
                assert!(s
                    .dispatch_room_repair(&p, g, true, &provider, bad, &fix, &cancel)
                    .await
                    .is_err());
                assert!(s.checkout_status(p.id).unwrap().is_none());
                s.dispatch_room_repair(&p, g, true, &provider, request(), &fix, &cancel)
                    .await
            }
            None => {
                s.dispatch_candidate_repair(&a.host, &p, &provider, request(), &fix, &cancel)
                    .await
            }
        }
        .unwrap();
        let next = output.receipt().attempt().trace_id().to_owned();
        assert_eq!(
            s.attempt_trace(p.id).unwrap().as_deref(),
            Some(next.as_str())
        );
        a.host.confirm_owner_delivery(&next, binding.id).unwrap();
        a.host
            .decide_worker_output(&next, binding.id, Decision::Accepted)
            .unwrap();
        let preview = output.preview().unwrap();
        assert_eq!(preview.proposal().before(), value);
        assert_eq!(preview.proposal().after(), after);
        let reviewed = preview.proposal().digest().to_owned();
        assert!(a
            .host
            .require_integrated_repair(&next, &b.repair_ref(1), "answer", &reviewed)
            .is_err());
        let applied = preview.apply(&provider, &reviewed, &cancel).unwrap();
        let path = provider.validate(&lease).unwrap();
        assert_eq!(std::fs::read_to_string(repo.join("answer")).unwrap(), value);
        std::fs::copy(path.join("answer"), repo.join("answer")).unwrap();
        git(&repo, &["commit", "-qam", "integrated correction"]);
        a.host
            .pin_reviewed_repair(&a.goal, &applied, &repo)
            .unwrap();
        // Restore only the disposable fixture after transferring its reviewed bytes.
        std::fs::write(path.join("answer"), value).unwrap();
        s.release_checkout(&a.host, &p, &provider, clean().release, true)
            .unwrap();
        assert!(s.settle(&a.host, &p, clean(), complete()).is_err());
        s.settle(&a.host, &p, clean(), success(reviewed)).unwrap();
        previous = Some(b);
        trace = next;
    }
    panic!("missing terminal result")
}
