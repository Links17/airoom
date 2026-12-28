use super::*;
use crate::db::goals::{
    leases,
    worktrees::{
        provider::{GitProvider, WorkspaceProvider},
        tests::init,
    },
};
use std::fs;

#[test]
fn checkpoint_failure_is_idempotent_and_restorable() {
    let (dir, db, mut goal) = fixture();
    let repo = dir.path().join("repo");
    let (base, _) = init(&repo);
    goal.spec.baseline_commit = base.clone();
    let goal = db.create_goal(goal.spec).unwrap();

    let writer = attempt(&goal, 1);
    db.start_goal_attempt(&goal, &writer).unwrap();
    let trace = writer.trace_id();

    let pool = dir.path().join("pool");
    fs::create_dir_all(&pool).unwrap();

    let conn = rusqlite::Connection::open(dir.path().join("leases.db")).unwrap();
    leases::migrate(&conn).unwrap();
    let git = GitProvider::new(&conn, &repo, &pool);

    let out1 = dir.path().join("out1");
    let lease = git
        .acquire(&base, out1.to_str().unwrap(), "owner1")
        .unwrap();
    let ws = git.validate(&lease).unwrap();
    fs::write(ws.join("a.txt"), "changed").unwrap();
    fs::write(ws.join("zero.bin"), [0u8]).unwrap();

    let id = db.begin_workspace_checkpoint(trace, &git, &lease).unwrap();

    db.goals_mutex()
        .unwrap()
        .execute_batch(
            "CREATE TEMP TRIGGER fail_receipt \
             BEFORE UPDATE OF receipt ON goal_operations \
             BEGIN SELECT RAISE(ABORT, 'receipt blocked'); END;",
        )
        .unwrap();

    assert!(db.resume_workspace_checkpoint(&id, &git).is_err());

    drop(conn);
    drop(db);

    let db = reopen(&dir);
    let conn = rusqlite::Connection::open(dir.path().join("leases.db")).unwrap();
    leases::migrate(&conn).unwrap();
    let git = GitProvider::new(&conn, &repo, &pool);

    let n: i64 = conn
        .query_row("SELECT count(*) FROM workspace_artifacts", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 1);

    fs::write(ws.join("a.txt"), "newer").unwrap();
    assert!(db.resume_workspace_checkpoint(&id, &git).is_err());
    assert_eq!(fs::read_to_string(ws.join("a.txt")).unwrap(), "newer");

    fs::write(ws.join("a.txt"), "changed").unwrap();
    fs::write(ws.join("zero.bin"), [0u8]).unwrap();

    let receipt1 = db.resume_workspace_checkpoint(&id, &git).unwrap();
    let receipt2 = db.resume_workspace_checkpoint(&id, &git).unwrap();
    assert_eq!(receipt1, receipt2);

    // Interrupt at the provider boundary after acquiring a durable fresh
    // lease. Retrying must reuse the same checkout and recheck cleanliness.
    conn.execute_batch(
        "CREATE TEMP TRIGGER stop_after_checkout BEFORE UPDATE OF applying
        ON workspace_restores BEGIN SELECT RAISE(ABORT,'lost host'); END;",
    )
    .unwrap();
    assert!(db
        .restore_workspace_checkpoint(&id, &git, "fresh", "worker2")
        .is_err());
    drop(conn);
    drop(db);
    let db = reopen(&dir);
    let pending = db.pending_workspace_checkpoints().unwrap();
    assert_eq!(db.recovery_inventory().unwrap().checkpoints, pending);
    assert_eq!(pending.len(), 1);
    assert!(!pending[0].check_source);
    assert_eq!(pending[0].restore.as_ref().unwrap().output, "fresh");
    let conn = rusqlite::Connection::open(dir.path().join("leases.db")).unwrap();
    let git = GitProvider::new(&conn, &repo, &pool);
    let target: String = conn
        .query_row("SELECT target_json FROM workspace_restores", [], |r| {
            r.get(0)
        })
        .unwrap();
    let reserved: Lease = serde_json::from_str(&target).unwrap();
    let checkout = git.validate(&reserved).unwrap();
    fs::write(checkout.join("extra.txt"), "user changes").unwrap();
    for _ in 0..2 {
        assert!(db
            .restore_workspace_checkpoint(&id, &git, "fresh", "worker2")
            .is_err());
        assert!(!conn
            .query_row("SELECT applying FROM workspace_restores", [], |r| r
                .get::<_, bool>(0))
            .unwrap());
    }
    assert_eq!(
        fs::read_to_string(checkout.join("extra.txt")).unwrap(),
        "user changes"
    );
    fs::remove_file(checkout.join("extra.txt")).unwrap();

    // Application succeeds, but the goal ledger never receives its proof.
    db.goals_mutex()
        .unwrap()
        .execute_batch(
            "CREATE TEMP TRIGGER lose_restored BEFORE UPDATE OF restored_json
        ON goal_checkpoints BEGIN SELECT RAISE(ABORT,'lost restore receipt'); END;",
        )
        .unwrap();
    assert!(db
        .restore_workspace_checkpoint(&id, &git, "fresh", "worker2")
        .is_err());
    assert_eq!(fs::read(checkout.join("zero.bin")).unwrap(), vec![0]);
    drop(db);
    let db = reopen(&dir);
    let fresh1 = db
        .restore_workspace_checkpoint(&id, &git, "fresh", "worker2")
        .unwrap();
    drop(db);
    let db = reopen(&dir);
    let fresh2 = db
        .restore_workspace_checkpoint(&id, &git, "fresh", "worker2")
        .unwrap();
    assert_eq!(fresh1, fresh2);
    assert_eq!(fresh1, reserved);
    assert!(db.pending_workspace_checkpoints().unwrap().is_empty());
    assert_ne!(fresh1, lease);

    let ws2 = git.validate(&fresh1).unwrap();
    assert_eq!(fs::read_to_string(ws2.join("a.txt")).unwrap(), "changed");
    assert_eq!(fs::read(ws2.join("zero.bin")).unwrap(), vec![0u8]);

    assert!(db
        .restore_workspace_checkpoint(&id, &git, "third", "worker2")
        .is_err());
    fs::write(ws2.join("a.txt"), "newer target").unwrap();
    assert!(db
        .restore_workspace_checkpoint(&id, &git, "fresh", "worker2")
        .is_err());
    assert_eq!(
        fs::read_to_string(ws2.join("a.txt")).unwrap(),
        "newer target"
    );
    assert_eq!(fs::read_dir(&pool).unwrap().count(), 2);
    assert_eq!(fs::read_to_string(ws.join("a.txt")).unwrap(), "changed");
}

use crate::db::goals::{
    leases::Lease,
    recovery::Recovery,
    worktrees::provider::{Capability, Checkpoint, DurableProvider},
};
use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
};

struct Fake {
    source: Lease,
    bytes: RefCell<Vec<u8>>,
    stored: RefCell<Option<(String, Checkpoint)>>,
    creations: Cell<usize>,
    target: RefCell<Option<Lease>>,
    alias: Cell<bool>,
}

fn denied() -> AiRoomError {
    AiRoomError::InvalidInput("fixture mismatch".into())
}

impl WorkspaceProvider for Fake {
    fn supports(&self, _: Capability) -> bool {
        true
    }
    fn prepare(&self, baseline: &str) -> Result<()> {
        if self.source.identity.baseline != baseline {
            return Err(denied());
        }
        Ok(())
    }
    fn acquire(&self, _: &str, _: &str, _: &str) -> Result<Lease> {
        panic!("no fallback")
    }
    fn validate(&self, lease: &Lease) -> Result<PathBuf> {
        if lease != &self.source && self.target.borrow().as_ref() != Some(lease) {
            return Err(denied());
        }
        Ok(PathBuf::from(&lease.identity.path))
    }
    fn inspect(&self, lease: &Lease) -> Result<Vec<u8>> {
        self.validate(lease)?;
        if lease == &self.source {
            return Ok(self.bytes.borrow().clone());
        }
        Ok(self.stored.borrow().as_ref().unwrap().1.diff().to_vec())
    }
}

impl DurableProvider for Fake {
    fn lookup(&self, op: &str) -> Result<Option<Checkpoint>> {
        Ok(self
            .stored
            .borrow()
            .as_ref()
            .filter(|(id, _)| id == op)
            .map(|(_, cp)| Checkpoint::new(cp.source(), cp.diff().to_vec())))
    }
    fn save_once(&self, op: &str, source: &Lease, expected: &str) -> Result<Checkpoint> {
        assert!(
            self.stored.borrow().is_none(),
            "attempted duplicate capture"
        );
        let cp = Checkpoint::new(source, self.inspect(source)?);
        assert_eq!(cp.digest(), expected);
        self.creations.set(self.creations.get() + 1);
        *self.stored.borrow_mut() = Some((op.to_string(), cp));
        self.lookup(op)?.ok_or_else(denied)
    }
    fn restore_once(&self, op: &str, cp: &Checkpoint, output: &str, owner: &str) -> Result<Lease> {
        assert_eq!(self.lookup(op)?.unwrap().digest(), cp.digest());
        if self.alias.get() {
            return Ok(self.source.clone());
        }
        if let Some(lease) = self.target.borrow().as_ref() {
            return Ok(lease.clone());
        }
        let mut lease = cp.source().clone();
        lease.output = output.into();
        lease.owner = owner.into();
        lease.identity.workspace = "new-workspace".into();
        lease.identity.path = "/fake/new".into();
        lease.identity.branch = "new-branch".into();
        *self.target.borrow_mut() = Some(lease.clone());
        Ok(lease)
    }
}

fn fake(goal: &GoalSnapshot) -> Fake {
    Fake {
        source: super::recovery::fake_lease(goal),
        bytes: RefCell::new(vec![0, 1, 2]),
        stored: RefCell::new(None),
        creations: Cell::new(0),
        target: RefCell::new(None),
        alias: Cell::new(false),
    }
}

#[test]
fn interruption_before_save_only_captures_the_original_overlay_once() {
    let (dir, db, goal) = fixture();
    let writer = attempt(&goal, 1);
    db.start_goal_attempt(&goal, &writer).unwrap();
    let mut provider = fake(&goal);
    let id = db
        .begin_workspace_checkpoint(writer.trace_id(), &provider, &provider.source)
        .unwrap();
    let intent = db.goal_operation(&id).unwrap().intent;
    assert!(db.finish_goal_operation(&id, &intent.input_digest).is_err());
    drop(db);
    let db = reopen(&dir);
    provider.bytes.borrow_mut().push(3);
    assert!(db.resume_workspace_checkpoint(&id, &provider).is_err());
    assert_eq!(provider.creations.get(), 0);
    assert_eq!(*provider.bytes.borrow(), vec![0, 1, 2, 3]);
    provider.bytes.borrow_mut().pop();
    provider.source.generation += 1;
    assert!(db.resume_workspace_checkpoint(&id, &provider).is_err());
    provider.source.generation -= 1;
    let saved = db.resume_workspace_checkpoint(&id, &provider).unwrap();
    assert_eq!(saved.receipt, Some(intent.input_digest));
    assert_eq!(
        db.resume_workspace_checkpoint(&id, &provider).unwrap(),
        saved
    );
    assert_eq!(provider.creations.get(), 1);
    assert_eq!(db.pending_goal_notices(0).unwrap().len(), 2);
    provider.stored.take();
    assert!(db.resume_workspace_checkpoint(&id, &provider).is_err());
    assert_eq!(provider.creations.get(), 1);
    assert!(db.pending_workspace_checkpoints().unwrap()[0].check_source);
    assert!(db.start_goal_attempt(&goal, &attempt(&goal, 2)).is_err());
}

#[test]
fn mismatched_provider_or_base_blocks_restore_and_writes_until_reconciled() {
    let (dir, db, goal) = fixture();
    let writer = attempt(&goal, 1);
    db.start_goal_attempt(&goal, &writer).unwrap();
    let provider = fake(&goal);
    let id = db
        .begin_workspace_checkpoint(writer.trace_id(), &provider, &provider.source)
        .unwrap();
    let done = db.resume_workspace_checkpoint(&id, &provider).unwrap();
    assert!(db
        .restore_workspace_checkpoint(&id, &provider, &provider.source.output, "worker")
        .is_err());
    let original = provider.stored.take();
    let mut wrong_provider = provider.source.clone();
    wrong_provider.identity.provider = "other".into();
    let mut wrong_base = provider.source.clone();
    wrong_base.identity.baseline = "b".repeat(40);
    for wrong in [wrong_provider, wrong_base] {
        *provider.stored.borrow_mut() = Some((id.clone(), Checkpoint::new(&wrong, vec![0, 1, 2])));
        assert!(db
            .restore_workspace_checkpoint(&id, &provider, "fresh", "worker")
            .is_err());
        assert!(provider.target.borrow().is_none());
    }
    let db = reopen(&dir);
    assert!(db
        .goal_recovery_queue()
        .unwrap()
        .contains(&Recovery::Reconcile(done)));
    assert!(db.start_goal_attempt(&goal, &attempt(&goal, 2)).is_err());
    *provider.stored.borrow_mut() = original;
    provider.alias.set(true);
    assert!(db
        .restore_workspace_checkpoint(&id, &provider, "fresh", "worker")
        .is_err());
    provider.alias.set(false);
    provider.bytes.borrow_mut().push(7);
    let restored = db
        .restore_workspace_checkpoint(&id, &provider, "fresh", "worker")
        .unwrap();
    assert_eq!(provider.inspect(&restored).unwrap(), vec![0, 1, 2]);
    assert_eq!(*provider.bytes.borrow(), vec![0, 1, 2, 7]);
    db.start_goal_attempt(&goal, &attempt(&goal, 2)).unwrap();
}
