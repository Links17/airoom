use super::*;
use crate::db::goals::delivery::{backports::*, MergeMethod};

#[derive(Default)]
struct Inbox {
    writes: Vec<Uuid>,
    lookups: usize,
}
impl Tracker for Inbox {
    fn request(&mut self, r: &Request) -> Result<Option<Acknowledgement>> {
        assert!(!self.writes.contains(&r.id));
        self.writes.push(r.id);
        Ok(None)
    }
    fn lookup(&mut self, r: &Request) -> Result<Option<Acknowledgement>> {
        self.lookups += 1;
        Ok(Some(Acknowledgement {
            request: r.id,
            number: 100 + self.writes.iter().position(|v| *v == r.id).unwrap() as u64,
        }))
    }
}
fn allowlist(operation: Uuid) -> Allowlist {
    Allowlist {
        repository: "fixture/demo".into(),
        operation,
        version: 1,
        targets: ["release/a", "release/b", "release/c"]
            .into_iter()
            .map(|s| {
                (
                    s.into(),
                    Target {
                        owner: "team".into(),
                        checks: BTreeSet::from(["c1".into()]),
                    },
                )
            })
            .collect(),
    }
}
fn schedule(s: &mut Scheduler<'_>, a: &Project, g: &GoalSnapshot, r: &Record, id: &str) -> Permit {
    let mut u = unit(id, id, Role::Worker);
    u.mounts = 1;
    u.bytes = 1000;
    u.refs = vec![r.request.reference()];
    u.outputs = g.spec.allowed_scope.clone();
    s.submit(&a.workspace, &a.host, g, &[u]).unwrap();
    s.reserve(&[a.route()]).unwrap().unwrap()
}
fn finish(s: &mut Scheduler<'_>, a: &Project, provider: &GitProvider<'_>, p: &Permit, r: &Record) {
    s.release_checkout(&a.host, p, provider, clean().release, true)
        .unwrap();
    assert!(s.settle(&a.host, p, clean(), complete()).is_err());
    let done = success(r.fingerprint().unwrap());
    if matches!(r.stage, Stage::Conflict { .. }) {
        assert!(s.settle(&a.host, p, clean(), done).is_err());
        s.settle(&a.host, p, clean(), Outcome::Aborted).unwrap();
    } else {
        s.settle(&a.host, p, clean(), done).unwrap()
    }
}
fn request(
    a: &Project,
    source: &GoalSnapshot,
    allow: &Allowlist,
    inbox: &mut Inbox,
    target: &str,
) -> Record {
    let claim = |f: &mut Inbox| {
        a.host
            .request_backport(&source.id, source.revision, allow, target, f)
            .unwrap()
    };
    let pending = claim(inbox);
    assert_eq!(pending.stage, Stage::AwaitReceipt);
    let r = claim(inbox);
    assert_eq!(r.stage, Stage::Requested);
    assert_eq!(r.request, pending.request);
    assert_eq!(r, claim(inbox));
    assert!(r.request_url().unwrap().contains("/issues/"));
    assert_eq!(
        r.request.source_url(),
        "https://github.com/fixture/demo/pull/12"
    );
    assert_eq!(r.merged_url(), None);
    r
}
fn range(method: MergeMethod) {
    let (dir, rt) = setup();
    let (a, repo, pool) = fixture(dir.path(), &rt);
    let base = &a.goal.spec.baseline_commit;
    std::fs::write(repo.join("answer"), "42").unwrap();
    git(&repo, &["commit", "-qam", "fix"]);
    let head = git(&repo, &["rev-parse", "HEAD"]);
    let tree = git(&repo, &["rev-parse", "HEAD^{tree}"]);
    let merged = match method {
        MergeMethod::Squash => git(&repo, &["commit-tree", &tree, "-p", base, "-m", "squash"]),
        MergeMethod::Rebase => head.clone(),
        MergeMethod::Merge => git(
            &repo,
            &["commit-tree", &tree, "-p", base, "-p", &head, "-m", "merge"],
        ),
        _ => unreachable!(),
    };
    let conflict = git(&repo, &["rev-parse", "HEAD^"]);
    let equivalent = git(
        &repo,
        &["commit-tree", &tree, "-p", base, "-m", "independent"],
    );
    git(&repo, &["branch", "release/a", &conflict]);
    git(&repo, &["branch", "release/b", base]);
    git(&repo, &["branch", "release/c", &equivalent]);
    let mut inbox = Inbox::default();
    let missing = allowlist(Uuid::new_v4());
    assert!(a
        .host
        .request_backport(
            &a.goal.id,
            a.goal.revision,
            &missing,
            "release/b",
            &mut inbox
        )
        .is_err());
    let allow = allowlist(source_fixture(&a.host, &a.goal, &head, &merged, method));
    for unsafe_target in ["", "release/z", "integration"] {
        assert!(a
            .host
            .request_backport(
                &a.goal.id,
                a.goal.revision,
                &allow,
                unsafe_target,
                &mut inbox
            )
            .is_err());
    }
    assert!(inbox.writes.is_empty());
    let mut s = rt.goal_scheduler(budget()).unwrap();
    let db = rt
        .goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .unwrap();
    if method == MergeMethod::Squash {
        db.execute_batch("CREATE TRIGGER skip_request BEFORE INSERT ON goal_backports BEGIN SELECT RAISE(IGNORE); END;").unwrap();
        let result =
            a.host
                .request_backport(&a.goal.id, a.goal.revision, &allow, "release/b", &mut inbox);
        assert!(
            inbox.writes.is_empty(),
            "sent an unrecorded backport request"
        );
        assert!(result.is_err());
        assert!(a
            .host
            .backports(&a.goal.id, a.goal.revision)
            .unwrap()
            .is_empty());
        db.execute_batch("DROP TRIGGER skip_request").unwrap();
    }
    let provider = GitProvider::new(&db, &repo, &pool);
    let mut active = Vec::new();
    for (target, baseline, id) in [
        ("release/a", &conflict, "conflict"),
        ("release/b", base, "clean"),
        ("release/c", &equivalent, "present"),
    ] {
        let r = request(&a, &a.goal, &allow, &mut inbox, target);
        let mut spec = a.goal.spec.clone();
        spec.title = target.into();
        spec.baseline_commit = baseline.clone();
        spec.allowed_scope = vec!["answer".into()];
        let child = a.host.create_goal(spec).unwrap();
        let p = schedule(&mut s, &a, &child, &r, id);
        let grant = |can_prepare| Grant {
            can_prepare,
            allow: &allow,
            request: r.request.id,
            child: &child,
            method,
        };
        assert!(s
            .prepare_backport(&a.host, &p, &provider, grant(false))
            .is_err());
        let (lease, result) = if id == "clean" && method == MergeMethod::Squash {
            // A conflicting private ref must survive untouched. A dropped
            // acknowledgement after the correct pin is found is lookup-only.
            let name = format!("refs/airoom/backports/{}", p.id);
            git(&repo, &["update-ref", &name, base]);
            assert!(s
                .prepare_backport(&a.host, &p, &provider, grant(true))
                .is_err());
            let pending = a.host.backport(r.request.id).unwrap();
            let Stage::Preparing { sha } = &pending.stage else {
                panic!()
            };
            assert!(a.host.resume_backport_pin(&repo, &grant(false)).is_err());
            assert_eq!(git(&repo, &["rev-parse", &name]), *base);
            git(&repo, &["update-ref", &name, sha, base]);
            let result = a.host.resume_backport_pin(&repo, &grant(true)).unwrap();
            assert_eq!(
                result,
                a.host.resume_backport_pin(&repo, &grant(true)).unwrap()
            );
            let Some(checkout::Checkout::Bound(lease)) = s.checkout_status(p.id).unwrap() else {
                panic!()
            };
            (lease, result)
        } else {
            s.prepare_backport(&a.host, &p, &provider, grant(true))
                .unwrap()
        };
        assert_eq!(git(&repo, &["rev-parse", target]), *baseline);
        assert_eq!(git(&repo, &["rev-parse", "HEAD"]), head);
        assert!(git(&repo, &["status", "--porcelain"]).is_empty());
        match &result.stage {
            Stage::Candidate { sha } if id == "clean" => {
                assert_eq!(git(&repo, &["rev-parse", &format!("{sha}^")]), *base);
                assert_eq!(git(&repo, &["show", &format!("{sha}:answer")]), "42")
            }
            Stage::Conflict {
                diagnostic, diff, ..
            } if id == "conflict" => {
                assert!(diagnostic.contains("CONFLICT"));
                assert!(String::from_utf8_lossy(diff).contains("answer"));
            }
            Stage::AlreadyPresent { tree: t } if id == "present" => assert_eq!(*t, tree),
            other => panic!("unexpected {other:?}"),
        }
        active.push((lease.identity.path.clone(), p, result));
    }
    assert_eq!(
        active.iter().map(|x| &x.0).collect::<BTreeSet<_>>().len(),
        3
    );
    assert!(active.iter().all(|x| Path::new(&x.0).exists()));
    for (_, p, r) in active {
        finish(&mut s, &a, &provider, &p, &r)
    }
    assert_eq!(
        a.host.backports(&a.goal.id, a.goal.revision).unwrap().len(),
        3
    );
    assert_eq!(
        a.host
            .delivery_history(&a.goal.id, a.goal.revision)
            .unwrap()
            .len(),
        1
    );
    assert_eq!((inbox.writes.len(), inbox.lookups), (3, 3));
}
#[test]
fn squash() {
    range(MergeMethod::Squash)
}
#[test]
fn rebase() {
    range(MergeMethod::Rebase)
}
#[test]
fn merge() {
    range(MergeMethod::Merge)
}

pub(super) fn release(
    s: &mut Scheduler<'_>,
    a: &Project,
    repo: &Path,
    provider: &GitProvider<'_>,
) -> (Allowlist, Record) {
    let mut spec = a.goal.spec.clone();
    spec.title = "source".into();
    let source = a.host.create_goal(spec).unwrap();
    let base = &source.spec.baseline_commit;
    git(repo, &["branch", "release/b", base]);
    let head = git(repo, &["rev-parse", "HEAD"]);
    let tree = git(repo, &["rev-parse", "HEAD^{tree}"]);
    let merged = git(repo, &["commit-tree", &tree, "-p", base, "-m", "squash"]);
    let allow = allowlist(source_fixture(
        &a.host,
        &source,
        &head,
        &merged,
        MergeMethod::Squash,
    ));
    let mut inbox = Inbox::default();
    let r = request(a, &source, &allow, &mut inbox, "release/b");
    let p = schedule(s, a, &a.goal, &r, "backport");
    let grant = Grant {
        can_prepare: true,
        allow: &allow,
        request: r.request.id,
        child: &a.goal,
        method: MergeMethod::Squash,
    };
    let (_, result) = s.prepare_backport(&a.host, &p, provider, grant).unwrap();
    finish(s, a, provider, &p, &result);
    let Stage::Candidate { sha } = &result.stage else {
        panic!()
    };
    assert_ne!(*sha, merged);
    git(repo, &["checkout", "-q", "--detach", sha]);
    (allow, result)
}

#[test]
fn ambiguous_parent_and_stale_owner_never_move_a_target() {
    let (dir, rt) = setup();
    let (a, repo, pool) = fixture(dir.path(), &rt);
    let base = &a.goal.spec.baseline_commit;
    let head = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["branch", "release/a", base]);
    let allow = allowlist(source_fixture(
        &a.host,
        &a.goal,
        &head,
        &head,
        MergeMethod::Merge,
    ));
    let mut inbox = Inbox::default();
    let r = request(&a, &a.goal, &allow, &mut inbox, "release/a");
    let mut spec = a.goal.spec.clone();
    spec.title = "release".into();
    spec.allowed_scope = vec!["answer".into()];
    let child = a.host.create_goal(spec).unwrap();
    let mut s = rt.goal_scheduler(budget()).unwrap();
    let db = rt
        .goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .unwrap();
    let provider = GitProvider::new(&db, &repo, &pool);
    let p = schedule(&mut s, &a, &child, &r, "ambiguous");
    let g = Grant {
        can_prepare: true,
        allow: &allow,
        child: &child,
        request: r.request.id,
        method: MergeMethod::Merge,
    };
    assert!(s.prepare_backport(&a.host, &p, &provider, g).is_err());
    assert_eq!(a.host.backport(r.request.id).unwrap(), r);
    s.release_checkout(&a.host, &p, &provider, clean().release, true)
        .unwrap();
    s.settle(&a.host, &p, clean(), Outcome::Aborted).unwrap();
    assert!(a.host.decline_backport(&r, "other", "wrong owner").is_err());
    let declined = a
        .host
        .decline_backport(&r, "team", "ambiguous history")
        .unwrap();
    assert!(matches!(declined.stage, Stage::Declined { .. }));
    assert!(a
        .host
        .decline_backport(&r, "team", "second attempt")
        .is_err());
    assert_eq!(git(&repo, &["rev-parse", "release/a"]), *base);
    assert!(git(&repo, &["for-each-ref", "refs/airoom/backports"]).is_empty());
}

#[test]
fn release_requests_reconcile_only_their_own_target_after_restart() {
    let (dir, rt) = setup();
    let (a, repo, _pool) = fixture(dir.path(), &rt);
    let head = git(&repo, &["rev-parse", "HEAD"]);
    let allow = allowlist(source_fixture(
        &a.host,
        &a.goal,
        &head,
        &head,
        MergeMethod::Squash,
    ));
    let goal = a.goal.id.as_str();
    let revision = a.goal.revision;
    let mut inbox = Inbox::default();
    let [left, right] = ["release/a", "release/b"].map(|target| {
        let pending = a
            .host
            .request_backport(goal, revision, &allow, target, &mut inbox)
            .unwrap();
        assert_eq!(pending.stage, Stage::AwaitReceipt);
        pending
    });
    let id = left.request.id;
    assert_ne!(id, right.request.id);
    drop(a.host);
    let host = rt
        .acquire_goal_host(&a.workspace, HostKind::Embedded)
        .unwrap();
    let db = rt
        .goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .unwrap();
    let replace = |record: &Record| {
        assert_eq!(
            db.execute(
                "UPDATE goal_backports SET record=?1 WHERE id=?2",
                rusqlite::params![serde_json::to_string(record).unwrap(), id.to_string()],
            )
            .unwrap(),
            1
        );
    };
    let retry =
        |inbox: &mut Inbox| host.request_backport(goal, revision, &allow, "release/a", inbox);
    let reject = |record: &Record, inbox: &mut Inbox| {
        let before = (inbox.writes.clone(), inbox.lookups);
        replace(record);
        assert!(retry(inbox).is_err());
        assert_eq!((inbox.writes.clone(), inbox.lookups), before);
        assert!(host.backport(id).is_err());
        assert!(host.backports(goal, revision).is_err());
        assert_eq!(host.backport(right.request.id).unwrap(), right);
    };
    reject(&right, &mut inbox);
    let mut crossed = left.clone();
    crossed.request.target = right.request.target.clone();
    reject(&crossed, &mut inbox);
    let mut mismatched = left.clone();
    mismatched.request.merged = "0".repeat(40);
    reject(&mismatched, &mut inbox);
    // The branch key is unchanged, but its policy must still be authorized.
    let mut changed = left.clone();
    changed.request.requirements.owner = "different-team".into();
    replace(&changed);
    assert!(retry(&mut inbox).is_err());
    changed.request.requirements = left.request.requirements.clone();
    changed.request.requirements.checks.clear();
    replace(&changed);
    assert!(retry(&mut inbox).is_err());

    // The source PR is pinned by the merge journal rather than a row key.
    let mut wrong_pull = left.clone();
    wrong_pull.request.pull += 1;
    replace(&wrong_pull);
    assert!(retry(&mut inbox).is_err());
    assert_eq!(inbox.lookups, 0);

    replace(&left);
    db.execute_batch(
        "CREATE TRIGGER skip_ack BEFORE UPDATE ON goal_backports
        BEGIN SELECT RAISE(IGNORE); END;",
    )
    .unwrap();
    assert!(retry(&mut inbox).is_err());
    assert_eq!(host.backport(id).unwrap(), left);
    db.execute_batch("DROP TRIGGER skip_ack").unwrap();
    let acknowledged = retry(&mut inbox).unwrap();
    assert_eq!(acknowledged.stage, Stage::Requested);
    assert_eq!(acknowledged.request, left.request);
    assert_eq!(acknowledged, retry(&mut inbox).unwrap());
    assert_eq!(acknowledged.acknowledgement.as_ref().unwrap().number, 100);
    let mut bad = acknowledged.clone();
    bad.acknowledgement.as_mut().unwrap().request = right.request.id;
    reject(&bad, &mut inbox);
    bad.acknowledgement.as_mut().unwrap().request = id;
    bad.acknowledgement.as_mut().unwrap().number = 0;
    reject(&bad, &mut inbox);
    bad.acknowledgement = None;
    reject(&bad, &mut inbox);
    bad = acknowledged.clone();
    bad.stage = Stage::Candidate { sha: head };
    reject(&bad, &mut inbox);
    bad.stage = Stage::AwaitReceipt;
    reject(&bad, &mut inbox);
    // The other target can finish while the first still needs investigation.
    let other = host
        .request_backport(goal, revision, &allow, "release/b", &mut inbox)
        .unwrap();
    assert_eq!(other.request, right.request);
    assert_eq!(other.acknowledgement.as_ref().unwrap().number, 101);
    assert!(host.backport(id).is_err());
    replace(&acknowledged);
    assert_eq!(
        host.backports(goal, revision).unwrap(),
        [acknowledged, other]
    );
    assert_eq!(inbox.writes, [id, right.request.id]);
    assert_eq!(inbox.lookups, 3);
    assert_eq!(host.delivery_history(goal, revision).unwrap().len(), 1);
}
