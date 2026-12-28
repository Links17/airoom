use super::*;
use crate::db::goals::{
    verification::{digest, Batch, Check, Invocation, Mode, Plan, Report, Risk},
    worktrees::provider::GitProvider,
};
use std::{
    path::{Path, PathBuf},
    sync::mpsc,
    time::Duration,
};

fn git(path: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .current_dir(path)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap().trim().into()
}
fn fixture(dir: &Path, rt: &AppRuntime) -> (Project, PathBuf, PathBuf) {
    let repo = dir.join("candidate");
    let pool = dir.join("leases");
    std::fs::create_dir(&repo).unwrap();
    std::fs::create_dir(&pool).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "--local", "core.hooksPath", "/dev/null"]);
    git(&repo, &["commit", "--allow-empty", "-qm", "base"]);
    let sha = git(&repo, &["rev-parse", "HEAD"]);
    let mut a = Project::with_baseline(rt, dir, "a", sha);
    let mut spec = a.goal.spec.clone();
    spec.criteria = vec!["parse".into(), "boundary".into()];
    a.goal = a
        .host
        .revise_goal(&a.goal.id, a.goal.version, spec)
        .unwrap();
    std::fs::write(repo.join("answer"), "41").unwrap();
    git(&repo, &["add", "answer"]);
    git(&repo, &["commit", "-qm", "candidate"]);
    (a, repo, pool)
}
const DEFINITION: &[u8] = b"trusted-check-v1";
fn checks() -> Vec<Check> {
    (0..2)
        .map(|criterion| Check {
            criterion,
            name: format!("c{criterion}"),
            unit: format!("worker{criterion}"),
            environment: "mac".into(),
            verifier_version: "1".into(),
            definition_digest: digest(DEFINITION),
            risk: Risk::Static,
        })
        .collect()
}
fn plan(a: &Project, repo: &Path) -> Plan {
    Plan::freeze(&a.goal, repo, b"prepare-v1", checks()).unwrap()
}
fn requests(batch: &Batch, prefix: &str) -> Vec<Unit> {
    (0..2)
        .map(|i| {
            let id = format!("{prefix}{i}");
            let mut job = unit(&id, &id, Role::Verify);
            job.mounts = 1;
            job.bytes = 1000;
            job.refs = vec![
                batch.reference(i),
                batch.plan().candidate().snapshot.clone(),
            ];
            job
        })
        .collect()
}
fn result(
    invocation: &Invocation,
    batch: &Batch,
    criterion: usize,
    pass: bool,
    mode: Mode,
) -> Report {
    let check = &batch.plan().checks()[criterion];
    let ran = mode != Mode::Unavailable;
    let bytes=serde_json::to_vec(&serde_json::json!({
        "schema_version":1,"criterion":criterion,"candidate_sha":batch.plan().candidate().sha,
        "environment":check.environment,"verifier_version":check.verifier_version,
        "executed":usize::from(ran),"passed":usize::from(ran && pass),"failed":usize::from(ran && !pass),
        "reason":if !ran{Some("no runtime")}else if !pass{Some("counterexample input 42")}else{None},
    })).unwrap();
    let digest = digest(&bytes);
    invocation
        .attest(
            invocation.id(),
            mode,
            bytes,
            digest.clone(),
            format!("artifact://sha256/{digest}"),
        )
        .unwrap()
}
fn success(digest: String) -> Outcome {
    Outcome::Complete {
        digest,
        retain: false,
    }
}

#[test]
fn independent_parallel_checkouts_reject_counterexample_and_keep_only_unchanged_passes() {
    let (dir, rt) = setup();
    let (a, repo, pool) = fixture(dir.path(), &rt);
    let mut s = rt.goal_scheduler(budget()).unwrap();
    let frozen = plan(&a, &repo);
    let batch = s
        .begin_verification(&a.workspace, &a.host, &a.goal, frozen.clone(), None, &repo)
        .unwrap();
    a.add(&mut s, &requests(&batch, "first"));
    let one = s.reserve(&[a.route()]).unwrap().unwrap();
    let two = s.reserve(&[a.route()]).unwrap().unwrap();
    let (send1, recv1) = mpsc::channel();
    let (send2, recv2) = mpsc::channel();
    let run = |i: usize, p: Permit, send: mpsc::Sender<PathBuf>, recv: mpsc::Receiver<PathBuf>| {
        let db = rt
            .goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .unwrap();
        let provider = GitProvider::new(&db, &repo, &pool);
        let mut scheduler = rt.goal_scheduler(budget()).unwrap();
        let (lease, r) = scheduler
            .run_verification(
                &a.host,
                &p,
                &provider,
                &batch,
                i,
                DEFINITION,
                |root, definition, invocation| {
                    assert_eq!(definition, DEFINITION);
                    let marker = root.join(format!("build-{i}"));
                    std::fs::write(&marker, "private").unwrap();
                    send.send(root.to_owned()).unwrap();
                    let other = recv.recv_timeout(Duration::from_secs(15)).unwrap();
                    assert_ne!(other, root);
                    assert!(!root.join(format!("build-{}", 1 - i)).exists());
                    assert!(!repo.join(format!("build-{i}")).exists());
                    let value = std::fs::read_to_string(root.join("answer"))
                        .unwrap()
                        .parse::<i32>()
                        .unwrap();
                    std::fs::remove_file(marker).unwrap();
                    Ok(result(
                        invocation,
                        &batch,
                        i,
                        if i == 0 { value > 0 } else { value == 42 },
                        Mode::Offline,
                    ))
                },
            )
            .unwrap();
        assert_eq!(lease.identity.expected_head, batch.plan().candidate().sha);
        scheduler
            .release_checkout(&a.host, &p, &provider, clean().release, true)
            .unwrap();
        assert!(scheduler.settle(&a.host, &p, clean(), complete()).is_err());
        let outcome = success(r.evidence.digest.clone());
        if i == 0 {
            scheduler.settle(&a.host, &p, clean(), outcome).unwrap()
        } else {
            assert!(scheduler.settle(&a.host, &p, clean(), outcome).is_err());
            scheduler
                .settle(&a.host, &p, clean(), Outcome::Aborted)
                .unwrap();
        }
    };
    std::thread::scope(|scope| {
        let left = scope.spawn(|| run(0, one, send1, recv2));
        let right = scope.spawn(|| run(1, two, send2, recv1));
        left.join().unwrap();
        right.join().unwrap();
    });
    let status = a.host.verification_status(&batch).unwrap();
    assert!(!status.technically_passed());
    assert_eq!(status.failed, BTreeSet::from([1]));
    assert_eq!(status.records[1].unit, "worker1");
    assert_eq!(
        status.records[1].evidence.reason.as_deref(),
        Some("counterexample input 42")
    );
    assert_ne!(status.records[0].checkout, status.records[1].checkout);
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
    let mut changed = checks();
    changed[1].environment = "other".into();
    let next = Plan::freeze(&a.goal, &repo, b"prepare-v1", changed).unwrap();
    let next = s
        .begin_verification(
            &a.workspace,
            &a.host,
            &a.goal,
            next,
            Some(batch.id()),
            &repo,
        )
        .unwrap();
    assert!(a.host.verification_status(&batch).is_err());
    assert_eq!(
        a.host.verification_status(&next).unwrap().missing,
        BTreeSet::from([1])
    );
    let exported = frozen.exported(&a.goal, &repo, b"prepare-v1").unwrap();
    let export = s
        .begin_verification(
            &a.workspace,
            &a.host,
            &a.goal,
            exported,
            Some(next.id()),
            &repo,
        )
        .unwrap();
    assert!(a
        .host
        .verification_status(&export)
        .unwrap()
        .records
        .is_empty());
    std::fs::write(repo.join("answer"), "42").unwrap();
    git(&repo, &["commit", "-qam", "correction"]);
    assert!(frozen.exported(&a.goal, &repo, b"prepare-v1").is_err());
    assert!(s
        .begin_verification(
            &a.workspace,
            &a.host,
            &a.goal,
            frozen,
            Some(export.id()),
            &repo
        )
        .is_err());
}

#[test]
fn altered_definition_and_missing_runtime_never_credit_a_required_check() {
    let (dir, rt) = setup();
    let (a, repo, pool) = fixture(dir.path(), &rt);
    let mut s = rt.goal_scheduler(budget()).unwrap();
    git(&repo, &["update-index", "--skip-worktree", "answer"]);
    std::fs::write(repo.join("answer"), "42").unwrap();
    assert!(Plan::freeze(&a.goal, &repo, b"prepare", checks()).is_err());
    std::fs::write(repo.join("answer"), "41").unwrap();
    git(&repo, &["update-index", "--no-skip-worktree", "answer"]);
    let mut required = checks();
    required[0].risk = Risk::Runtime;
    required[1].risk = Risk::Hardware;
    let plan = Plan::freeze(&a.goal, &repo, b"prepare", required).unwrap();
    let batch = s
        .begin_verification(&a.workspace, &a.host, &a.goal, plan, None, &repo)
        .unwrap();
    let db = rt
        .goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .unwrap();
    let provider = GitProvider::new(&db, &repo, &pool);
    let mut assignments = requests(&batch, "check");
    assignments[1]
        .exclusive
        .push(Resource::Device("mac".into()));
    a.add(&mut s, &assignments);
    for i in 0..2 {
        let p = s.reserve(&[a.route()]).unwrap().unwrap();
        assert!(s
            .run_verification(
                &a.host,
                &p,
                &provider,
                &batch,
                i,
                b"weaker",
                |_, _, _| panic!("untrusted checker ran")
            )
            .is_err());
        assert!(s.checkout_status(p.id).unwrap().is_none());
        let mode = if i == 0 {
            Mode::Offline
        } else {
            Mode::Unavailable
        };
        let observed = s.run_verification(
            &a.host,
            &p,
            &provider,
            &batch,
            i,
            DEFINITION,
            |_, _, invocation| Ok(result(invocation, &batch, i, true, mode)),
        );
        if i == 0 {
            assert!(observed.is_err())
        } else {
            assert_eq!(
                observed.unwrap().1.evidence.outcome,
                crate::db::goals::Outcome::NotRun
            )
        }
        s.release_checkout(&a.host, &p, &provider, clean().release, true)
            .unwrap();
        assert!(s.settle(&a.host, &p, clean(), complete()).is_err());
        s.settle(&a.host, &p, clean(), Outcome::Aborted).unwrap();
    }
    let status = a.host.verification_status(&batch).unwrap();
    assert_eq!(status.missing, BTreeSet::from([0, 1]));
    assert!(!status.technically_passed());
}

#[test]
fn receipt_requires_current_invocation_and_settled_ticket_after_export() {
    let (dir, rt) = setup();
    let (a, repo, pool) = fixture(dir.path(), &rt);
    std::fs::write(repo.join("answer"), "42").unwrap();
    git(&repo, &["commit", "-qam", "correction"]);
    let mut s = rt.goal_scheduler(budget()).unwrap();
    let frozen = plan(&a, &repo);
    let batch = s
        .begin_verification(&a.workspace, &a.host, &a.goal, frozen.clone(), None, &repo)
        .unwrap();
    let db = rt
        .goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .unwrap();
    let provider = GitProvider::new(&db, &repo, &pool);
    a.add(&mut s, &requests(&batch, "original"));
    let mut saved = None;
    for i in 0..2 {
        let p = s.reserve(&[a.route()]).unwrap().unwrap();
        let (_, r) = s
            .run_verification(
                &a.host,
                &p,
                &provider,
                &batch,
                i,
                DEFINITION,
                |path, _, invocation| {
                    assert!(invocation
                        .attest("wrong", Mode::Offline, vec![], digest(&[]), "test".into())
                        .is_err());
                    assert!(invocation
                        .attest(
                            invocation.id(),
                            Mode::Offline,
                            vec![1],
                            digest(&[]),
                            "test".into()
                        )
                        .is_err());
                    let pass = std::fs::read_to_string(path.join("answer")).unwrap() == "42";
                    let report = result(invocation, &batch, i, pass, Mode::Offline);
                    if i == 0 {
                        saved = Some(report.clone());
                    }
                    Ok(report)
                },
            )
            .unwrap();
        assert!(s
            .verified_candidate(&a.workspace, &a.host, &batch, &repo)
            .is_err());
        s.release_checkout(&a.host, &p, &provider, clean().release, true)
            .unwrap();
        assert!(s
            .verified_candidate(&a.workspace, &a.host, &batch, &repo)
            .is_err());
        s.settle(&a.host, &p, clean(), success(r.evidence.digest))
            .unwrap();
    }
    drop(s);
    let mut s = rt.goal_scheduler(budget()).unwrap();
    let reopened = a
        .host
        .verification_batch(&a.goal.id, a.goal.revision)
        .unwrap()
        .unwrap();
    assert_eq!(reopened, batch);
    assert_eq!(
        s.verified_candidate(&a.workspace, &a.host, &reopened, &repo)
            .unwrap()
            .records
            .len(),
        2
    );
    let exported = frozen.exported(&a.goal, &repo, b"prepare-v1").unwrap();
    let next = s
        .begin_verification(
            &a.workspace,
            &a.host,
            &a.goal,
            exported.clone(),
            Some(batch.id()),
            &repo,
        )
        .unwrap();
    assert!(s
        .verified_candidate(&a.workspace, &a.host, &batch, &repo)
        .is_err());
    assert!(s
        .verified_candidate(&a.workspace, &a.host, &next, &repo)
        .is_err());
    a.add(&mut s, &requests(&next, "export"));
    for i in 0..2 {
        let p = s.reserve(&[a.route()]).unwrap().unwrap();
        let observed = s.run_verification(
            &a.host,
            &p,
            &provider,
            &next,
            i,
            DEFINITION,
            |_, _, invocation| {
                if i == 0 {
                    Ok(saved.take().unwrap())
                } else {
                    Ok(result(invocation, &next, i, true, Mode::Offline))
                }
            },
        );
        if i == 0 {
            assert!(
                matches!(observed,Err(AiRoomError::InvalidInput(msg)) if msg.contains("different verification run"))
            );
        } else {
            assert!(observed.is_ok());
        }
        s.release_checkout(&a.host, &p, &provider, clean().release, true)
            .unwrap();
        s.settle(&a.host, &p, clean(), Outcome::Aborted).unwrap();
    }
    let retry = s
        .begin_verification(
            &a.workspace,
            &a.host,
            &a.goal,
            exported,
            Some(next.id()),
            &repo,
        )
        .unwrap();
    assert!(a
        .host
        .verification_status(&retry)
        .unwrap()
        .records
        .is_empty());
    a.add(&mut s, &requests(&retry, "retry"));
    for i in 0..2 {
        let p = s.reserve(&[a.route()]).unwrap().unwrap();
        let (_, r) = s
            .run_verification(
                &a.host,
                &p,
                &provider,
                &retry,
                i,
                DEFINITION,
                |path, _, invocation| {
                    let pass = std::fs::read_to_string(path.join("answer")).unwrap() == "42";
                    Ok(result(invocation, &retry, i, pass, Mode::Offline))
                },
            )
            .unwrap();
        s.release_checkout(&a.host, &p, &provider, clean().release, true)
            .unwrap();
        s.settle(&a.host, &p, clean(), success(r.evidence.digest))
            .unwrap();
    }
    s.verified_candidate(&a.workspace, &a.host, &retry, &repo)
        .unwrap();
    git(&repo, &["commit", "--allow-empty", "-qm", "integration"]);
    assert!(s
        .verified_candidate(&a.workspace, &a.host, &retry, &repo)
        .is_err());
}
mod backport_tests;
mod critique;

mod quality;
