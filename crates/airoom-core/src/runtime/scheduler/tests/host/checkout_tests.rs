use super::*;
use crate::db::goals::{
    leases::{self, Lease},
    worktrees::provider::{Capability, GitProvider, SupervisorProof, WorkspaceProvider},
};
use crate::runtime::scheduler::checkout::Checkout;

pub(super) fn fake<'a>(conn: &'a Connection, root: &std::path::Path) -> Fake<'a> {
    Fake {
        conn,
        root: root.to_path_buf(),
        fail_after: false.into(),
        fail_release: false.into(),
    }
}
fn reserve_tree(s: &mut Scheduler<'_>, a: &Project) -> Permit {
    let mut j = jobs(2, Role::Worker);
    for job in &mut j {
        job.mounts = 1;
        job.bytes = 100;
        job.refs.push("base/g1".into());
        job.outputs.push("src/file".into());
        job.tree = job.id.clone();
    }
    a.add(s, &j);
    s.reserve(&[a.route()]).unwrap().unwrap()
}
pub(super) struct Fake<'a> {
    conn: &'a Connection,
    root: std::path::PathBuf,
    fail_after: std::cell::Cell<bool>,
    fail_release: std::cell::Cell<bool>,
}

impl WorkspaceProvider for Fake<'_> {
    fn supports(&self, _: Capability) -> bool {
        true
    }

    fn prepare(&self, _: &str) -> Result<()> {
        Ok(())
    }

    fn acquire(&self, baseline: &str, output: &str, owner: &str) -> Result<Lease> {
        let dir = self.root.join(owner);
        std::fs::create_dir(&dir)?;
        let path = dir.canonicalize()?.to_string_lossy().into_owned();
        let identity = leases::WorkspaceIdentity {
            provider: "fake".to_string(),
            branch: "test".to_string(),
            workspace: owner.to_string(),
            repository: "repo".to_string(),
            baseline: baseline.to_string(),
            expected_head: baseline.to_string(),
            path,
        };
        let lease = leases::acquire(self.conn, output, &identity, owner)?;
        if self.fail_after.get() {
            Err(invalid("lost"))
        } else {
            Ok(lease)
        }
    }

    fn validate(&self, lease: &Lease) -> Result<std::path::PathBuf> {
        leases::validate_lease(self.conn, &observed(lease))?;
        Ok(std::path::PathBuf::from(&lease.identity.path))
    }

    fn release(&self, lease: &Lease, proof: SupervisorProof) -> Result<()> {
        if self.fail_release.get() {
            return Err(invalid("release failed"));
        }
        leases::validate_lease(self.conn, &observed(lease))?;

        leases::release(
            self.conn,
            &observed(lease),
            leases::ReleaseEvidence {
                writer_stopped: proof.writer_stopped,
                handoff_preserved: proof.handoff_preserved,
                workspace_clean: true,
            },
        )?;
        std::fs::remove_dir(&lease.identity.path)?;
        Ok(())
    }
}

fn observed(l: &Lease) -> leases::ObservedLease {
    leases::ObservedLease {
        output: l.output.clone(),
        owner: l.owner.clone(),
        identity: l.identity.clone(),
        generation: l.generation,
    }
}

#[test]
fn real_checkout() {
    use std::process::Command;
    let (dir, rt) = setup();
    let repo = dir.path().join("repo");
    let pool = dir.path().join("pool");
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::create_dir_all(&pool).unwrap();
    let git_cmd = |cwd: &std::path::Path, args: &[&str]| -> String {
        let out = Command::new("git")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {:?} failed", args);
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    git_cmd(&repo, &["init", "-q"]);
    git_cmd(&repo, &["config", "--local", "core.hooksPath", "/dev/null"]);
    git_cmd(
        &repo,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "commit",
            "--allow-empty",
            "-qm",
            "init",
        ],
    );
    let sha = git_cmd(&repo, &["rev-parse", "HEAD"]);
    let a = Project::with_baseline(&rt, dir.path(), "a", sha);
    let db = rt
        .goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .unwrap();
    let git = GitProvider::new(&db, &repo, &pool);
    let mut s = rt.goal_scheduler(budget()).unwrap();
    let p = reserve_tree(&mut s, &a);
    let lease = s.acquire_checkout(&a.host, &p, &git).unwrap();
    s.start_checkout(&a.host, &p, &git).unwrap();
    let path = std::path::Path::new(&lease.identity.path);
    assert!(path.is_dir());
    assert!(s.settle(&a.host, &p, clean(), complete()).is_err());
    s.release_checkout(&a.host, &p, &git, clean().release, true)
        .unwrap();
    assert!(!path.exists());
    s.settle(&a.host, &p, clean(), complete()).unwrap();
}

fn limits() -> Budget {
    let mut b = budget();
    b.mounts = 1;
    b
}

#[test]
fn lost_allocation_reply_recovers_original_lease_without_replay() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let db = rt
        .goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .unwrap();
    let f = fake(&db, dir.path());
    f.fail_after.set(true);
    let mut s = rt.goal_scheduler(limits()).unwrap();
    let p = reserve_tree(&mut s, &a);
    assert!(s.acquire_checkout(&a.host, &p, &f).is_err());
    drop(s);
    let mut s = rt.goal_scheduler(limits()).unwrap();
    assert!(matches!(
        s.checkout_status(p.id).unwrap(),
        Some(Checkout::Acquiring { .. })
    ));
    assert!(s.reserve(&[a.route()]).unwrap().is_none());
    assert!(s.acquire_checkout(&a.host, &p, &f).is_err());
    assert!(s.settle(&a.host, &p, clean(), Outcome::Aborted).is_err());
    assert!(s.reconcile_checkout(&a.host, &p, &f, None).is_err());
    s.observe(&a.host, &p, Phase::Unconfirmed).unwrap();
    let Checkout::Bound(l) = s
        .reconcile_checkout(&a.host, &p, &f, Some(clean()))
        .unwrap()
    else {
        panic!("lost lease")
    };
    assert_eq!(l.owner, p.id.to_string());
    assert!(s.start_checkout(&a.host, &p, &f).is_err());
    assert!(s.settle(&a.host, &p, clean(), Outcome::Aborted).is_err());
    s.release_checkout(&a.host, &p, &f, clean().release, true)
        .unwrap();
    s.settle(&a.host, &p, clean(), Outcome::Aborted).unwrap();
    assert!(s.reserve(&[a.route()]).unwrap().is_some());
}

#[test]
fn missing_lease_requires_explicit_partial_allocation_inspection() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let db = rt
        .goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .unwrap();
    let f = fake(&db, &dir.path().join("missing"));
    let mut s = rt.goal_scheduler(limits()).unwrap();
    let p = reserve_tree(&mut s, &a);
    assert!(s.acquire_checkout(&a.host, &p, &f).is_err());
    s.observe(&a.host, &p, Phase::Unconfirmed).unwrap();
    assert!(s.reconcile_checkout(&a.host, &p, &f, None).is_err());
    let pending = Settlement {
        mounts_gone: false,
        ..clean()
    };
    assert!(s
        .reconcile_checkout(&a.host, &p, &f, Some(pending))
        .is_err());
    assert!(s.reserve(&[a.route()]).unwrap().is_none());
    assert_eq!(
        s.reconcile_checkout(&a.host, &p, &f, Some(clean()))
            .unwrap(),
        Checkout::Absent
    );
    assert!(s.settle(&a.host, &p, clean(), complete()).is_err());
    s.settle(&a.host, &p, clean(), Outcome::Aborted).unwrap();
    assert!(s.reserve(&[a.route()]).unwrap().is_some());
}

#[test]
fn unmount_failure_preserves_charge_until_reconciled_and_clean() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let db = rt
        .goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .unwrap();
    let f = fake(&db, dir.path());
    let mut s = rt.goal_scheduler(limits()).unwrap();
    let p = reserve_tree(&mut s, &a);
    let lease = s.acquire_checkout(&a.host, &p, &f).unwrap();
    assert_eq!(s.start_checkout(&a.host, &p, &f).unwrap(), lease);
    assert!(s.start_checkout(&a.host, &p, &f).is_err());
    f.fail_release.set(true);
    assert!(s
        .release_checkout(&a.host, &p, &f, clean().release, true)
        .is_err());
    assert!(matches!(
        s.entries().unwrap()[0].state,
        State::Held {
            phase: Phase::UnmountFailed,
            ..
        }
    ));
    drop(s);
    let mut s = rt.goal_scheduler(limits()).unwrap();
    assert!(s.reserve(&[a.route()]).unwrap().is_none());
    assert!(s.settle(&a.host, &p, clean(), complete()).is_err());
    assert!(s
        .release_checkout(&a.host, &p, &f, clean().release, true)
        .is_err());
    s.observe(&a.host, &p, Phase::Unconfirmed).unwrap();
    assert_eq!(
        s.reconcile_checkout(&a.host, &p, &f, None).unwrap(),
        Checkout::Bound(lease)
    );
    f.fail_release.set(false);
    s.release_checkout(&a.host, &p, &f, clean().release, true)
        .unwrap();
    assert!(s
        .settle(
            &a.host,
            &p,
            Settlement {
                mounts_gone: false,
                ..clean()
            },
            complete()
        )
        .is_err());
    assert!(s.reserve(&[a.route()]).unwrap().is_none());
    s.settle(&a.host, &p, clean(), complete()).unwrap();
    assert!(s.reserve(&[a.route()]).unwrap().is_some());
}

#[test]
fn unconfirmed_release_after_provider_commit_checks_generation_and_disk() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let db = rt
        .goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .unwrap();
    let f = fake(&db, dir.path());
    let mut s = rt.goal_scheduler(limits()).unwrap();
    let p = reserve_tree(&mut s, &a);
    let lease = s.acquire_checkout(&a.host, &p, &f).unwrap();
    // Simulate interrupted journal write after the provider committed.
    s.db.execute_batch(
        "CREATE TEMP TRIGGER lost AFTER UPDATE ON admission_checkouts
        WHEN NEW.record LIKE '%Released%' BEGIN SELECT RAISE(ABORT,'lost release'); END;",
    )
    .unwrap();
    assert!(s
        .release_checkout(&a.host, &p, &f, clean().release, true)
        .is_err());
    drop(s);
    let mut s = rt.goal_scheduler(limits()).unwrap();
    assert_eq!(
        s.checkout_status(p.id).unwrap(),
        Some(Checkout::Releasing(lease.clone()))
    );
    s.observe(&a.host, &p, Phase::Unconfirmed).unwrap();
    std::fs::create_dir(&lease.identity.path).unwrap();
    assert!(s.reconcile_checkout(&a.host, &p, &f, None).is_err());
    assert!(s.settle(&a.host, &p, clean(), Outcome::Aborted).is_err());
    std::fs::remove_dir(&lease.identity.path).unwrap();
    assert_eq!(
        s.reconcile_checkout(&a.host, &p, &f, None).unwrap(),
        Checkout::Released(lease)
    );
    s.settle(&a.host, &p, clean(), Outcome::Aborted).unwrap();
}

#[test]
fn substituted_lease_never_launches_or_releases() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let db = rt
        .goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .unwrap();
    let f = fake(&db, dir.path());
    let mut s = rt.goal_scheduler(limits()).unwrap();
    let p = reserve_tree(&mut s, &a);
    let lease = s.acquire_checkout(&a.host, &p, &f).unwrap();
    db.execute(
        "UPDATE goal_leases SET generation=generation+1 WHERE output=?1",
        [&lease.output],
    )
    .unwrap();
    assert!(s.start_checkout(&a.host, &p, &f).is_err());
    assert!(s.observe(&a.host, &p, Phase::Running).is_err());
    assert!(s
        .release_checkout(&a.host, &p, &f, clean().release, true)
        .is_err());
    s.observe(&a.host, &p, Phase::Unconfirmed).unwrap();
    assert!(s
        .reconcile_checkout(&a.host, &p, &f, Some(clean()))
        .is_err());
    assert!(s.settle(&a.host, &p, clean(), Outcome::Aborted).is_err());
    assert!(std::path::Path::new(&lease.identity.path).is_dir());
}

#[test]
fn stale_export_confirmation_and_previous_takeover_cannot_release_a_checkout() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let db = rt
        .goal_connection(&a.workspace, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .unwrap();
    let f = fake(&db, dir.path());
    let mut s = rt.goal_scheduler(limits()).unwrap();
    let p = reserve_tree(&mut s, &a);
    let digest = "c".repeat(64);
    s.acquire_checkout(&a.host, &p, &f).unwrap();
    assert!(s.begin_export(&a.host, &p, &digest).is_err());
    s.start_checkout(&a.host, &p, &f).unwrap();
    let (one, _) = s.begin_export(&a.host, &p, &digest).unwrap();
    s.confirm_export(&a.host, &p, one, &digest).unwrap();
    let (two, _) = s.begin_export(&a.host, &p, &digest).unwrap();
    assert_ne!(one, two);
    assert!(s.confirm_export(&a.host, &p, one, &digest).is_err());
    assert!(s.confirm_export(&a.host, &p, two, &"b".repeat(64)).is_err());
    assert!(s
        .release_checkout(&a.host, &p, &f, clean().release, true)
        .is_err());
    drop(s);
    drop(a.host);
    let mut s = rt.goal_scheduler(limits()).unwrap();
    assert!(
        matches!(s.checkout_status(p.id).unwrap(),Some(Checkout::Exporting{operation,..})if operation==two)
    );
    let next = rt
        .acquire_goal_host(&a.workspace, HostKind::Embedded)
        .unwrap();
    assert!(s.confirm_export(&next, &p, two, &digest).is_err());
    s.observe(&next, &p, Phase::Unconfirmed).unwrap();
    drop(next);
    let third = rt
        .acquire_goal_host(&a.workspace, HostKind::Headless)
        .unwrap();
    assert!(s.confirm_export(&third, &p, two, &digest).is_err());
    s.observe(&third, &p, Phase::Unconfirmed).unwrap();
    assert!(s
        .release_checkout(&third, &p, &f, clean().release, true)
        .is_err());
    s.confirm_export(&third, &p, two, &digest).unwrap();
    assert!(s
        .release_checkout(&third, &p, &f, clean().release, false)
        .is_err());
    s.release_checkout(&third, &p, &f, clean().release, true)
        .unwrap();
    drop(third);
    let last = rt
        .acquire_goal_host(&a.workspace, HostKind::Embedded)
        .unwrap();
    assert!(s.settle(&last, &p, clean(), complete()).is_err());
    s.observe(&last, &p, Phase::Unconfirmed).unwrap();
    s.settle(&last, &p, clean(), complete()).unwrap();
}

#[test]
fn retired_snapshot_cannot_be_resurrected_by_splitting_an_aborted_job() {
    let (dir, rt) = setup();
    let a = Project::open(&rt, dir.path(), "a");
    let mut s = rt.goal_scheduler(limits()).unwrap();
    let mut parent = unit("parent", "tree", Role::Worker);
    parent.refs = vec!["base/v2".into()];
    parent.outputs = vec!["src/a".into(), "src/b".into()];
    a.add(&mut s, &[parent.clone()]);
    let p = s.reserve(&[a.route()]).unwrap().unwrap();
    s.settle(&a.host, &p, clean(), Outcome::Aborted).unwrap();
    let children: Vec<_> = parent
        .outputs
        .iter()
        .enumerate()
        .map(|(i, path)| Unit {
            id: format!("part{i}"),
            outputs: vec![path.clone()],
            ..parent.clone()
        })
        .collect();
    let mut other = rt.goal_scheduler(limits()).unwrap();
    other.retire_reference("base/v2").unwrap();
    assert!(s.split(&a.host, &p, &children).is_err());
    assert_eq!(s.entries().unwrap().len(), 1);
    assert!(s.reserve(&[a.route()]).unwrap().is_none());
}

mod receipts;
