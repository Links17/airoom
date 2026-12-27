use super::*;
use std::fs;
use std::path::Path;

fn run(dir: &Path, args: &[&str]) -> String {
    let out = super::command(dir).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn commit(dir: &Path, msg: &str) {
    run(
        dir,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            msg,
        ],
    );
}

pub(in crate::db::goals) fn advance_candidate(repo: &Path) {
    fs::write(repo.join("a.txt"), "later").unwrap();
    run(repo, &["add", "a.txt"]);
    commit(repo, "later");
}

pub(in crate::db::goals) fn init(repo: &Path) -> (String, String) {
    fs::create_dir_all(repo).unwrap();
    run(repo, &["init", "-q"]);
    fs::write(repo.join("a.txt"), "one").unwrap();
    run(repo, &["add", "a.txt"]);
    commit(repo, "one");
    let old = run(repo, &["rev-parse", "HEAD"]);
    fs::write(repo.join("a.txt"), "two").unwrap();
    run(repo, &["add", "a.txt"]);
    commit(repo, "two");
    (old, run(repo, &["rev-parse", "HEAD"]))
}

#[test]
fn checkout_old_commit_keeps_dirty_main_and_rejects_stale_lease() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let (old, head) = init(&repo);
    let pool = tmp.path().join("pool");
    fs::create_dir_all(&pool).unwrap();
    let out = tmp.path().join("lease");
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    super::super::leases::migrate(&conn).unwrap();
    fs::write(repo.join("a.txt"), "dirty").unwrap();
    let lease = checkout(&conn, &repo, &pool, &old, out.to_str().unwrap(), "owner").unwrap();
    assert!(!out.exists());
    let path = checked_path(&conn, &lease).unwrap();
    assert_eq!(path.parent().unwrap(), pool.canonicalize().unwrap());
    assert_eq!(fs::read_to_string(path.join("a.txt")).unwrap(), "one");
    assert_eq!(run(&path, &["rev-parse", "HEAD"]), old);
    assert_eq!(run(&repo, &["rev-parse", "HEAD"]), head);
    assert_eq!(fs::read_to_string(repo.join("a.txt")).unwrap(), "dirty");
    let mut stale = lease.clone();
    stale.generation = lease.generation + 1;
    assert!(checked_path(&conn, &stale).is_err());
}

#[test]
fn branch_switch_in_lease_fails_checked_path() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let (old, _) = init(&repo);
    let pool = tmp.path().join("pool");
    fs::create_dir_all(&pool).unwrap();
    let out = tmp.path().join("lease");
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    super::super::leases::migrate(&conn).unwrap();
    let lease = checkout(&conn, &repo, &pool, &old, out.to_str().unwrap(), "owner").unwrap();
    let path = checked_path(&conn, &lease).unwrap();
    assert!(path.join("a.txt").exists());
    run(&path, &["checkout", "-q", "-b", "other"]);
    assert!(checked_path(&conn, &lease).is_err());
}

#[test]
fn refuses_non_commit_and_symbolic_inputs_before_checkout() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("source root");
    let (old, _) = init(&repo);
    let pool = tmp.path().join("managed pool");
    fs::create_dir(&pool).unwrap();
    let conn = Connection::open_in_memory().unwrap();
    leases::migrate(&conn).unwrap();
    let tree = run(&repo, &["rev-parse", "HEAD^{tree}"]);
    for invalid in ["HEAD", &old[..10], &tree] {
        assert!(checkout(&conn, &repo, &pool, invalid, "out", "worker").is_err());
    }
    assert!(checkout(&conn, &repo, &repo, &old, "out", "worker").is_err());
    assert_eq!(fs::read_dir(&pool).unwrap().count(), 0);
}

#[test]
fn missing_checkout_or_marker_and_wrong_head_never_fall_back() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("source root");
    let (old, head) = init(&repo);
    let pool = tmp.path().join("managed pool");
    fs::create_dir(&pool).unwrap();
    let conn = Connection::open_in_memory().unwrap();
    leases::migrate(&conn).unwrap();
    let lease = checkout(&conn, &repo, &pool, &old, "ui/view", "worker").unwrap();
    let path = checked_path(&conn, &lease).unwrap();
    let moved = pool.join("saved");
    fs::rename(&path, &moved).unwrap();
    assert!(checked_path(&conn, &lease).is_err());
    fs::rename(&moved, &path).unwrap();
    fs::rename(path.join(".git"), path.join("saved")).unwrap();
    assert!(checked_path(&conn, &lease).is_err());
    fs::rename(path.join("saved"), path.join(".git")).unwrap();
    assert_eq!(checked_path(&conn, &lease).unwrap(), path);
    fs::write(path.join("a.txt"), "worker change").unwrap();
    run(&path, &["add", "a.txt"]);
    commit(&path, "external change");
    assert!(checked_path(&conn, &lease).is_err());
    assert_eq!(run(&repo, &["rev-parse", "HEAD"]), head);
    assert_eq!(fs::read_to_string(repo.join("a.txt")).unwrap(), "two");
}

#[test]
fn a_valid_commit_is_not_enough_if_the_lease_baseline_differs() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("project");
    let (old, head) = init(&repo);
    let pool = tmp.path().join("pool");
    fs::create_dir(&pool).unwrap();
    let conn = Connection::open_in_memory().unwrap();
    leases::migrate(&conn).unwrap();
    let lease = checkout(&conn, &repo, &pool, &old, "ui", "worker").unwrap();
    let path = checked_path(&conn, &lease).unwrap();

    // Simulate inconsistent persisted state. The database and caller agree,
    // but the actual checkout doesn't represent the requested input.
    let mut changed = lease.clone();
    changed.identity.baseline = head;
    conn.execute(
        "UPDATE goal_leases SET baseline_sha=?1 WHERE output='ui'",
        [&changed.identity.baseline],
    )
    .unwrap();
    assert_eq!(run(&path, &["rev-parse", "HEAD"]), old);
    assert!(checked_path(&conn, &changed).is_err());
}

#[test]
fn replacing_the_linked_checkout_with_another_instance_is_rejected() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("project");
    let (old, _) = init(&repo);
    let pool = tmp.path().join("pool");
    fs::create_dir(&pool).unwrap();
    let conn = Connection::open_in_memory().unwrap();
    leases::migrate(&conn).unwrap();
    let first = checkout(&conn, &repo, &pool, &old, "ui", "a").unwrap();
    let second = checkout(&conn, &repo, &pool, &old, "api", "b").unwrap();
    let path = checked_path(&conn, &first).unwrap();
    let other = checked_path(&conn, &second).unwrap();
    fs::rename(&path, pool.join("backup")).unwrap();
    fs::rename(other, &path).unwrap();
    assert!(checked_path(&conn, &first).is_err());
    assert!(checked_path(&conn, &second).is_err());
}
#[test]
fn checkpoint_restore_preserves_binary_and_repo_index() {
    use crate::db::goals::worktrees::provider::{GitProvider, WorkspaceProvider};
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let (old, _) = init(&repo);
    let pool = tmp.path().join("pool");
    fs::create_dir_all(&pool).unwrap();
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    super::super::leases::migrate(&conn).unwrap();
    let provider = GitProvider::new(&conn, &repo, &pool);
    let out1 = tmp.path().join("out1");
    let lease = provider
        .acquire(&old, out1.to_str().unwrap(), "owner1")
        .unwrap();
    let ws = super::checked_path(&conn, &lease).unwrap();
    fs::write(ws.join("zero.bin"), [0u8]).unwrap();
    fs::write(ws.join("a.txt"), "changed").unwrap();
    let cp = provider.checkpoint(&lease).unwrap();
    let out2 = tmp.path().join("out2");
    let restored = provider
        .restore(&cp, out2.to_str().unwrap(), "owner2")
        .unwrap();
    let ws2 = super::checked_path(&conn, &restored).unwrap();
    assert_eq!(fs::read_to_string(ws2.join("a.txt")).unwrap(), "changed");
    assert_eq!(fs::read(ws2.join("zero.bin")).unwrap(), vec![0]);
    assert_eq!(run(&repo, &["diff", "--cached"]), "");
    assert_eq!(run(&ws, &["diff", "--cached"]), "");
    assert_ne!(ws, ws2);
    assert_eq!(provider.export(&lease, cp.digest()).unwrap(), cp.diff());
    assert!(provider.export(&restored, cp.digest()).is_err());
}

#[test]
fn export_requires_unchanged_working_tree_after_review() {
    use crate::db::goals::worktrees::provider::{GitProvider, WorkspaceProvider};
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let (_old, head) = init(&repo);
    let pool = tmp.path().join("pool");
    fs::create_dir_all(&pool).unwrap();
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    super::super::leases::migrate(&conn).unwrap();
    let provider = GitProvider::new(&conn, &repo, &pool);
    let out = tmp.path().join("out");
    let lease = provider
        .acquire(&head, out.to_str().unwrap(), "owner")
        .unwrap();
    let cp = provider.checkpoint(&lease).unwrap();
    let reviewed = cp.digest().to_string();
    assert!(provider.export(&lease, &reviewed).is_ok());
    let ws = super::checked_path(&conn, &lease).unwrap();
    fs::write(ws.join("a.txt"), "modified").unwrap();
    assert!(provider.export(&lease, &reviewed).is_err());
}

#[test]
fn provider_contract_rejects_unsupported_work_before_allocating_and_never_falls_back() {
    use super::provider::{Capability, GitProvider, WorkspaceProvider};

    // A synthetic mount with one pinned snapshot. It cannot create Git diffs.
    struct FakeSnapshot<'a> {
        db: &'a Connection,
        root: &'a Path,
        sha: &'a str,
    }
    impl WorkspaceProvider for FakeSnapshot<'_> {
        fn supports(&self, feature: Capability) -> bool {
            feature == Capability::PreparedSnapshot
        }
        fn prepare(&self, sha: &str) -> Result<()> {
            if sha != self.sha {
                return Err(AiRoomError::InvalidInput("unknown snapshot".into()));
            }
            Ok(())
        }
        fn acquire(&self, sha: &str, output: &str, owner: &str) -> Result<Lease> {
            self.prepare(sha)?;
            let identity = WorkspaceIdentity {
                provider: "fake".into(),
                workspace: "snapshot-1".into(),
                repository: "fixture".into(),
                baseline: sha.into(),
                expected_head: sha.into(),
                branch: "snapshot".into(),
                path: path_str(&self.root.canonicalize()?)?,
            };
            leases::acquire(self.db, output, &identity, owner)
        }
        fn validate(&self, lease: &Lease) -> Result<PathBuf> {
            if lease.identity.provider != "fake" || lease.identity.baseline != self.sha {
                return Err(AiRoomError::Permission("provider mismatch".into()));
            }
            leases::validate_lease(
                self.db,
                &ObservedLease {
                    identity: lease.identity.clone(),
                    owner: lease.owner.clone(),
                    generation: lease.generation,
                    output: lease.output.clone(),
                },
            )?;
            Ok(self.root.to_owned())
        }
    }

    fn exercise(provider: &dyn WorkspaceProvider, sha: &str, output: &str) -> Lease {
        assert!(provider
            .acquire_for(
                &[Capability::PreparedSnapshot, Capability::ReviewedExport],
                sha,
                output,
                "worker"
            )
            .is_err());
        let held = provider.acquire_for(&[], sha, output, "worker").unwrap();
        assert_eq!(held.generation, 1);
        assert!(provider.validate(&held).is_ok());
        let mut stale = held.clone();
        stale.generation += 1;
        assert!(provider.validate(&stale).is_err());
        held
    }

    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let (old, _) = init(&repo);
    let pool = tmp.path().join("pool");
    let mount = tmp.path().join("mount");
    fs::create_dir(&pool).unwrap();
    fs::create_dir(&mount).unwrap();
    let conn = Connection::open_in_memory().unwrap();
    leases::migrate(&conn).unwrap();
    let git = GitProvider::new(&conn, &repo, &pool);
    let fake = FakeSnapshot {
        db: &conn,
        root: &mount,
        sha: &old,
    };
    let first = exercise(&git, &old, "first");
    let second = exercise(&fake, &old, "second");
    assert_eq!(fs::read_dir(&pool).unwrap().count(), 1);
    assert!(git.validate(&second).is_err());
    assert!(fake.validate(&first).is_err());
    fs::rename(&mount, tmp.path().join("unmounted")).unwrap();
    assert!(fake.validate(&second).is_err());
    assert!(git.validate(&second).is_err());
    assert!(fake.export(&second, "any").is_err());
}

#[test]
fn release_validation_and_generation() {
    use super::leases::migrate;
    use super::provider::{GitProvider, SupervisorProof, WorkspaceProvider};
    use rusqlite::Connection;
    use std::fs;
    use tempfile::tempdir;

    let tmp = tempdir().unwrap();
    let repo = tmp.path().join("repo");
    let pool = tmp.path().join("pool");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&pool).unwrap();
    let (baseline, _) = init(&repo);
    let output = "mobile";
    fs::create_dir_all(repo.join(".git/info")).unwrap();
    fs::write(repo.join(".git/info/exclude"), "*.ignored\n").unwrap();

    let conn = Connection::open_in_memory().unwrap();
    migrate(&conn).unwrap();
    let p = GitProvider::new(&conn, &repo, &pool);
    p.prepare(&baseline).unwrap();

    let lease1 = p.acquire(&baseline, output, "owner").unwrap();
    let bad = SupervisorProof {
        writer_stopped: false,
        handoff_preserved: false,
    };
    assert!(p.release(&lease1, bad).is_err());

    let path = p.validate(&lease1).unwrap();
    let ok = SupervisorProof {
        writer_stopped: true,
        handoff_preserved: true,
    };
    assert!(p
        .release(
            &lease1,
            SupervisorProof {
                handoff_preserved: false,
                ..ok
            }
        )
        .is_err());
    run(&repo, &["worktree", "lock", path.to_str().unwrap()]);
    assert!(p.release(&lease1, ok).is_err());
    assert!(p.validate(&lease1).is_ok());
    run(&repo, &["worktree", "unlock", path.to_str().unwrap()]);
    p.release(&lease1, ok).unwrap();
    assert!(!path.exists());
    let lease2 = p.acquire(&baseline, output, "owner").unwrap();
    assert!(p.release(&lease1, ok).is_err());

    let ws = p.validate(&lease2).unwrap();
    let ignored = ws.join("temp.ignored");
    fs::write(&ignored, b"x").unwrap();
    assert!(p.checkpoint(&lease2).unwrap().diff().is_empty());
    assert!(p.release(&lease2, ok).is_err());
    fs::remove_file(&ignored).unwrap();

    let dirty = ws.join("dirty.txt");
    fs::write(&dirty, b"x").unwrap();
    assert!(p.release(&lease2, ok).is_err());
    fs::remove_file(&dirty).unwrap();

    run(&ws, &["update-index", "--assume-unchanged", "a.txt"]);
    fs::write(ws.join("a.txt"), "preserve me").unwrap();
    assert!(p.release(&lease2, ok).is_err());
    assert_eq!(fs::read_to_string(ws.join("a.txt")).unwrap(), "preserve me");
    run(&ws, &["update-index", "--no-assume-unchanged", "a.txt"]);
    fs::write(ws.join("a.txt"), "one").unwrap();
    p.release(&lease2, ok).unwrap();
    let lease3 = p.acquire(&baseline, output, "owner").unwrap();
    assert!(lease3.generation > lease2.generation);
    p.release(&lease3, ok).unwrap();
}

#[test]
fn gitlinks_are_not_representable_as_a_flat_checkpoint() {
    use super::provider::{GitProvider, WorkspaceProvider};
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("project");
    let (old, _) = init(&repo);
    let pool = tmp.path().join("pool");
    fs::create_dir(&pool).unwrap();
    // Synthetic gitlink, no remote or submodule fetch.
    run(
        &repo,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "160000",
            &old,
            "vendor",
        ],
    );
    commit(&repo, "gitlink");
    let head = run(&repo, &["rev-parse", "HEAD"]);
    let conn = Connection::open_in_memory().unwrap();
    leases::migrate(&conn).unwrap();
    let git = GitProvider::new(&conn, &repo, &pool);
    let lease = git.acquire(&head, "nested", "a").unwrap();
    let path = git.validate(&lease).unwrap();
    fs::create_dir_all(path.join("vendor")).unwrap();
    fs::write(path.join("vendor/local.txt"), "not part of the parent repo").unwrap();
    assert!(git.checkpoint(&lease).is_err());
    assert!(path.join("vendor/local.txt").exists());
}

mod proposals;

mod supervision;

#[test]
fn repair_tree_rejects_other_bytes_extra_paths_and_intermediate_commits() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = tmp.path().join("repair");
    let (old, head) = init(&repo);
    verify_repair_tree(&repo, &old, &head, "a.txt", b"two").unwrap();
    assert!(verify_repair_tree(&repo, &old, &head, "a.txt", b"wrong").is_err());
    fs::write(repo.join("other.txt"), "extra").unwrap();
    run(&repo, &["add", "other.txt"]);
    advance_candidate(&repo);
    let later = run(&repo, &["rev-parse", "HEAD"]);
    assert!(verify_repair_tree(&repo, &head, &later, "a.txt", b"later").is_err());
    assert!(verify_repair_tree(&repo, &old, &later, "a.txt", b"later").is_err());
}
