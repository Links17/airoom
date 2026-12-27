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

fn init(repo: &Path) -> (String, String) {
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
