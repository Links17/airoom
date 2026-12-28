use super::{AppRuntime, BTreeSet, Batch, OpenFlags, Project, Uuid};
use crate::{db::goals::delivery::*, error::Result as HostResult};
use std::{collections::BTreeMap, path::Path};

struct Fake {
    remote: Remote,
    writes: Vec<Action>,
    receipts: BTreeMap<Uuid, Receipt>,
    lose: bool,
    offline: bool,
    criterion: usize,
    corrupt: bool,
    edit: Option<rusqlite::Connection>,
}
impl Fake {
    fn new(lose: bool) -> Self {
        Self {
            remote: Remote::NoBranch,
            writes: vec![],
            receipts: BTreeMap::new(),
            lose,
            offline: false,
            criterion: 1,
            corrupt: false,
            edit: None,
        }
    }
    fn review(&mut self, decision: Review, route: &Route) {
        self.remote = Remote::Pull {
            number: 17,
            review: decision,
            unresolved: false,
            protected_rejection: false,
            integration: Some(Integration {
                head: route.head.clone(),
                base: route.base.clone(),
                sha: "d".repeat(40),
                passed: BTreeSet::from(["desktop".into()]),
            }),
            current_integration: Some("d".repeat(40)),
            platform_ready: true,
            queued: false,
        }
    }
}
impl GitHub for Fake {
    fn observe(&mut self, r: &Route) -> HostResult<Observation> {
        if let Some(db) = self.edit.take() {
            assert_eq!(
                db.execute(
                    "UPDATE messages SET sender_id='other' WHERE id='source' AND sender_id IS NULL",
                    []
                )?,
                1
            );
        }
        Ok(Observation {
            route: r.clone(),
            permissions: all(),
            remote: self.remote.clone(),
        })
    }
    fn execute(&mut self, op: &Operation) -> HostResult<Option<Receipt>> {
        let r = &op.pin.policy.route;
        assert!(
            !self.writes.contains(&op.action),
            "duplicate provider write"
        );
        assert_eq!(op.pin.evidence.len(), 2);
        if r.target == "release/b" {
            assert_eq!(op.pin.policy.required, BTreeSet::from(["c1".into()]));
        } else {
            assert!(!op.pin.decisions.is_empty());
        }
        self.writes.push(op.action);
        let result = match op.action {
            Action::Publish => {
                assert_eq!(self.remote, Remote::NoBranch);
                self.remote = Remote::NoPull;
                ResultKind::Published
            }
            Action::Open => {
                assert_eq!(self.remote, Remote::NoPull);
                self.review(Review::NotRequested, r);
                ResultKind::Opened { number: 17 }
            }
            Action::RequestReview => {
                assert_eq!(op.pull, Some(17));
                self.review(Review::Pending, r);
                ResultKind::ReviewRequested {
                    reviewer: op.pin.policy.reviewer.clone(),
                }
            }
            Action::Merge => {
                assert_eq!(op.pull, Some(17));
                assert_eq!(op.integration.as_ref().unwrap().head, r.head);
                ResultKind::Queued
            }
        };
        let receipt = Receipt {
            operation: op.id,
            fingerprint: op.fingerprint()?,
            result,
        };
        assert!(self.receipts.insert(op.id, receipt.clone()).is_none());
        Ok((!self.lose).then_some(receipt))
    }
    fn lookup(&mut self, op: &Operation) -> HostResult<Option<Receipt>> {
        if self.offline {
            return Ok(None);
        }
        let mut r = self.receipts[&op.id].clone();
        if self.corrupt {
            r.fingerprint = "0".repeat(64);
        }
        Ok(Some(r))
    }
    fn finding(&mut self, _: &Route, pull: u64) -> HostResult<Option<Finding>> {
        assert_eq!(pull, 17);
        Ok(Some(Finding {
            criterion: self.criterion,
            digest: "c".repeat(64),
        }))
    }
}
fn all() -> BTreeSet<Action> {
    BTreeSet::from([
        Action::Publish,
        Action::Open,
        Action::RequestReview,
        Action::Merge,
    ])
}

pub(super) fn local(a: &Project, b: &Batch, repo: &Path) {
    let mut fake = Fake::new(false);
    let p = Policy {
        route: Route {
            repository: "fixture/demo".into(),
            source: "goals/x".into(),
            target: "integration".into(),
            base: a.goal.spec.baseline_commit.clone(),
            head: b.plan().candidate().sha.clone(),
            risk: "low".into(),
            policy_version: 1,
        },
        reviewer: "eng".into(),
        allowed: all(),
        required: BTreeSet::new(),
        method: MergeMethod::Merge,
    };
    assert_eq!(
        a.host.advance_delivery(b, repo, &p, &mut fake).unwrap(),
        Progress::Waiting(Preview::LocalOnly)
    );
    assert!(fake.writes.is_empty());
}

pub(super) fn exercise(
    a: &Project,
    rt: &AppRuntime,
    b: &Batch,
    repo: &Path,
    mut p: Policy,
    merge: bool,
) {
    p.allowed = all();
    let mut fake = Fake::new(merge);
    let run = |fake: &mut Fake| a.host.advance_delivery(b, repo, &p, fake).unwrap();
    if merge {
        // A second client edits the original while the provider is being queried.
        let client = || {
            rt.goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
                .unwrap()
        };
        fake.edit = Some(client());
        assert_eq!(
            run(&mut fake),
            Progress::Waiting(Preview::Blocked("room acceptance pending"))
        );
        assert!(fake.edit.is_none());
        assert!(fake.writes.is_empty());
        let db = client();
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM goal_delivery_operations WHERE goal=?1",
                [&a.goal.id],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            0
        );
        assert_eq!(
            db.execute(
                "UPDATE messages SET sender_id=NULL WHERE id='source' AND sender_id='other'",
                []
            )
            .unwrap(),
            1
        );
        for (n, action) in [Action::Publish, Action::Open, Action::RequestReview]
            .into_iter()
            .enumerate()
        {
            let Progress::Reconcile(id) = run(&mut fake) else {
                panic!("lost response must require a lookup")
            };
            assert_eq!(fake.writes[n], action);
            let reader = rt
                .goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
            assert_eq!(reader.query_row("SELECT operation FROM goal_delivery_operations WHERE pending=1 AND goal=?1",[&a.goal.id],|r|r.get::<_,String>(0)).unwrap(),id.to_string());
            fake.offline = true;
            assert_eq!(run(&mut fake), Progress::Reconcile(id));
            fake.offline = false;
            fake.corrupt = true;
            assert!(a.host.advance_delivery(b, repo, &p, &mut fake).is_err());
            fake.corrupt = false;
            if action == Action::Publish {
                // The changed request can no longer grant a new write. The
                // original operation still has a receipt we must recover.
                assert_eq!(db.execute("UPDATE messages SET sender_id='other' WHERE id='source' AND sender_id IS NULL", []).unwrap(), 1);
                let blocked = Progress::Waiting(Preview::Blocked("room acceptance pending"));
                assert_eq!(run(&mut fake), blocked);
                let recovered = a
                    .host
                    .reconcile_delivery(&a.goal.id, id, &mut fake)
                    .unwrap();
                assert_eq!(recovered.operation.id, id);
                assert_eq!(recovered.result(), Some(&ResultKind::Published));
                assert_eq!(run(&mut fake), blocked);
                assert_eq!(db.execute("UPDATE messages SET sender_id=NULL WHERE id='source' AND sender_id='other'", []).unwrap(), 1);
            }
            assert_eq!(fake.writes.len(), n + 1);
        }
    } else {
        // Discover an already open PR, request formal review in this call.
        fake.review(Review::NotRequested, &p.route);
    }
    assert_eq!(run(&mut fake), Progress::Waiting(Preview::AwaitReview));
    assert_eq!(fake.writes.last(), Some(&Action::RequestReview));
    if !merge {
        assert_eq!(fake.writes, vec![Action::RequestReview])
    }
    fake.review(Review::ChangesRequested, &p.route);
    let prior = a.host.repair_state(&a.goal.id, a.goal.revision, 1).unwrap();
    let Progress::Repair(f) = run(&mut fake) else {
        panic!("missing feedback")
    };
    assert_eq!(run(&mut fake), Progress::Repair(f.clone()));
    assert_eq!(f.remaining, 1);
    assert_eq!(f.route, FeedbackRoute::Escalate);
    assert_eq!(
        a.host
            .delivery_feedback(&a.goal.id, a.goal.revision)
            .unwrap(),
        vec![f]
    );
    assert_eq!(
        a.host.repair_state(&a.goal.id, a.goal.revision, 1).unwrap(),
        prior
    );
    fake.review(
        Review::Approved {
            head: p.route.head.clone(),
            reviewer: p.reviewer.clone(),
        },
        &p.route,
    );
    if !merge {
        assert!(matches!(
            run(&mut fake),
            Progress::Waiting(Preview::Blocked(_))
        ));
        assert_eq!(fake.writes.len(), 1);
        fake.criterion = 0;
        fake.review(Review::ChangesRequested, &p.route);
        let Progress::Repair(next) = run(&mut fake) else {
            panic!("no reproduction request")
        };
        assert_eq!(next.route, FeedbackRoute::Reproduce);
        assert_eq!(next.remaining, 3);
        assert_eq!(
            a.host.repair_state(&a.goal.id, a.goal.revision, 0).unwrap(),
            None
        );
        return;
    }
    let Progress::Reconcile(id) = run(&mut fake) else {
        panic!("lost queue response")
    };
    assert_eq!(run(&mut fake), Progress::Queued(id));
    assert_eq!(run(&mut fake), Progress::Queued(id));
    fake.receipts.get_mut(&id).unwrap().result = ResultKind::Integrated {
        merge_sha: "e".repeat(40),
    };
    let Progress::Integrated(record) = run(&mut fake) else {
        panic!("no confirmation")
    };
    assert_eq!(
        record.pull_url().unwrap(),
        "https://github.com/fixture/demo/pull/17"
    );
    assert_eq!(run(&mut fake), Progress::Integrated(record));
    let mut changed = p.clone();
    changed.route.repository = "fixture/other".into();
    assert!(matches!(
        a.host
            .advance_delivery(b, repo, &changed, &mut fake)
            .unwrap(),
        Progress::Waiting(Preview::Blocked(_))
    ));
    assert_eq!(fake.writes.len(), 4);
    let history = a
        .host
        .delivery_history(&a.goal.id, a.goal.revision)
        .unwrap();
    assert_eq!(history.len(), 4);
    assert_eq!(history.last().unwrap().operation.pin.policy, p);
    assert_eq!(
        history.last().unwrap().result(),
        Some(&ResultKind::Integrated {
            merge_sha: "e".repeat(40)
        })
    );
}

pub(super) fn backport(
    a: &Project,
    b: &Batch,
    repo: &Path,
    allow: &backports::Allowlist,
    r: &backports::Record,
) {
    use backports::Stage;
    let mut fake = Fake::new(true);
    let mut p = Policy {
        route: Route {
            repository: r.request.repository.clone(),
            source: r.request.branch(),
            target: r.request.target.clone(),
            base: a.goal.spec.baseline_commit.clone(),
            head: b.plan().candidate().sha.clone(),
            risk: "low".into(),
            policy_version: 1,
        },
        reviewer: "release-team".into(),
        allowed: all(),
        required: BTreeSet::from(["desktop".into()]),
        method: MergeMethod::Queue,
    };
    let run =
        |p: &Policy, f: &mut Fake| a.host.advance_backport(allow, r.request.id, b, repo, p, f);
    assert!(run(&p, &mut fake).is_err());
    let mut direct = p.clone();
    direct.route.source = "goals/other".into();
    assert!(a
        .host
        .advance_delivery(b, repo, &direct, &mut fake)
        .is_err());
    p.required = r.request.requirements.checks.clone();
    let mut wrong = p.clone();
    wrong.route.head = r.request.merged.clone();
    assert!(run(&wrong, &mut fake).is_err());
    wrong = p.clone();
    wrong.route.target = "release/c".into();
    assert!(run(&wrong, &mut fake).is_err());
    assert!(fake.writes.is_empty());
    for count in 1..=3 {
        assert!(matches!(
            run(&p, &mut fake).unwrap().stage,
            Stage::Verified { .. }
        ));
        assert_eq!(fake.writes.len(), count);
        fake.offline = true;
        run(&p, &mut fake).unwrap();
        assert_eq!(fake.writes.len(), count);
        fake.offline = false;
    }
    run(&p, &mut fake).unwrap();
    fake.review(
        Review::Approved {
            reviewer: p.reviewer.clone(),
            head: p.route.head.clone(),
        },
        &p.route,
    );
    run(&p, &mut fake).unwrap();
    assert_eq!(fake.writes.len(), 3);
    let Remote::Pull {
        integration: Some(i),
        protected_rejection,
        ..
    } = &mut fake.remote
    else {
        panic!()
    };
    i.passed.insert("c1".into());
    *protected_rejection = true;
    run(&p, &mut fake).unwrap();
    assert_eq!(fake.writes.len(), 3);
    let Remote::Pull {
        protected_rejection,
        ..
    } = &mut fake.remote
    else {
        panic!()
    };
    *protected_rejection = false;
    run(&p, &mut fake).unwrap();
    assert_eq!(fake.writes.len(), 4);
    assert!(matches!(
        run(&p, &mut fake).unwrap().stage,
        Stage::Verified { .. }
    ));
    let last = fake
        .receipts
        .values_mut()
        .find(|r| r.result == ResultKind::Queued)
        .unwrap();
    last.result = ResultKind::Integrated {
        merge_sha: "e".repeat(40),
    };
    let done = run(&p, &mut fake).unwrap();
    assert!(matches!(&done.stage,Stage::Merged{sha,..} if sha==&"e".repeat(40)));
    assert_eq!(
        done.merged_url().unwrap(),
        "https://github.com/fixture/demo/pull/17"
    );
    assert_eq!(run(&p, &mut fake).unwrap(), done);
    assert_eq!(fake.writes.len(), 4);
}
