//! One local execution host per workspace. A time limit cannot establish
//! process exit. SQLite serializes handoff and the OS releases the owner's
//! exclusive lock even if that process never runs a destructor.
mod journal;
mod liveness;

use super::WorkspaceDb;
use crate::error::{AiRoomError, Result};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex, Weak};
use uuid::Uuid;

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    journal::migrate(conn)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum HostKind {
    Embedded,
    Headless,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Stamp {
    pub generation: i64,
    pub instance: Uuid,
    pub kind: HostKind,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Status {
    Available,
    Active(Stamp),
    Unconfirmed(Stamp),
}

fn invalid(reason: &str) -> AiRoomError {
    AiRoomError::InvalidInput(reason.into())
}

pub(crate) fn status(conn: &Connection) -> Result<Status> {
    Ok(match journal::current(conn)? {
        None => Status::Available,
        Some(stamp) if matches!(liveness::held(conn, stamp.instance), Ok(true)) => {
            Status::Active(stamp)
        }
        Some(stamp) => Status::Unconfirmed(stamp),
    })
}

#[derive(Default, Clone)]
pub(in crate::db) struct Session {
    // Explicit host handles keep the lease while idle. Ordinary WorkspaceDb
    // handles share only overlapping launches from this same connection.
    host: Option<Arc<Owner>>,
    transient: Arc<Mutex<Weak<Owner>>>,
}

pub(crate) struct Owner {
    conn: Arc<Mutex<Connection>>,
    stamp: Stamp,
    lock: Option<liveness::Liveness>,
}

impl Owner {
    fn acquire(db: &WorkspaceDb, kind: HostKind) -> Result<Arc<Self>> {
        let mut conn = db.goals_mutex()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let stamp = journal::claim(&tx, kind)?;
        let lock = liveness::start(&tx, stamp.instance)?;
        if let Err(err) = tx.commit() {
            lock.remove();
            return Err(err.into());
        }
        Ok(Arc::new(Self {
            conn: db.conn.clone(),
            stamp,
            lock: Some(lock),
        }))
    }

    /// Called inside the same immediate transaction that records a launch.
    pub(super) fn check(&self, conn: &Connection, goal: &str) -> Result<()> {
        if !self.ready(conn, goal)? {
            return Err(invalid(
                "reconcile previous host's pending attempt before dispatch",
            ));
        }
        Ok(())
    }

    fn ready(&self, conn: &Connection, goal: &str) -> Result<bool> {
        if journal::current(conn)? != Some(self.stamp)
            || !liveness::held(conn, self.stamp.instance)?
        {
            return Err(invalid("execution host changed"));
        }
        let blocked:bool=conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM goal_orphaned_attempts o
             JOIN goal_attempts a ON a.trace=o.trace WHERE a.goal_id=?1 AND a.completion_json IS NULL
             AND NOT EXISTS(SELECT 1 FROM goal_replacements r WHERE r.previous=a.trace))",
            [goal],|row|row.get(0))?;
        Ok(!blocked && super::intake::ownership::local(conn, goal)?)
    }

    fn release(&self) -> Result<()> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| invalid("host database unavailable"))?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        journal::clear(&tx, self.stamp)?;
        tx.commit()?;
        Ok(())
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        // Failed cleanup leaves the stamp and the unlocked marker for explicit recovery.
        if self.release().is_ok() {
            if let Some(lock) = self.lock.take() {
                lock.remove()
            }
        }
    }
}

impl WorkspaceDb {
    pub(crate) fn goal_host_connection(conn: Connection) -> Self {
        Self {
            conn: Arc::new(Mutex::new(conn)),
            host: Session::default(),
        }
    }

    /// Only an explicit host may reserve or settle scheduled work. Re-open
    /// the registered database independently to check the opaque host stamp.
    pub(crate) fn scheduler_stamp(&self, registered: &Connection) -> Result<Stamp> {
        let owner = self
            .host
            .host
            .as_ref()
            .ok_or_else(|| invalid("scheduler requires an execution host"))?;
        let conn = self.goals_mutex()?;
        if registered.path() != conn.path() || status(registered)? != Status::Active(owner.stamp) {
            return Err(invalid("workspace execution authority lost"));
        }
        Ok(owner.stamp)
    }

    pub(crate) fn scheduler_ready(&self, goal: &str, revision: i64) -> Result<bool> {
        let conn = self.goals_mutex()?;
        self.scheduler_ready_on(&conn, goal, revision)
    }

    fn scheduler_ready_on(&self, conn: &Connection, goal: &str, revision: i64) -> Result<bool> {
        if super::current_version(conn, goal)?.1 != revision
            || super::supervision::settings(conn, goal, revision)?.control
                != super::supervision::Control::Running
        {
            return Ok(false);
        }
        let owner = self
            .host
            .host
            .as_ref()
            .ok_or_else(|| invalid("scheduler requires an execution host"))?;
        owner.ready(conn, goal)
    }

    /// Hold the workspace writer reservation until the admission ledger
    /// commits. No provider operation runs here and this DB is not modified.
    /// A receipt may finish a prior export after pause or revision change,
    /// but may never attest a different generation of the workspace.
    pub(crate) fn with_export_lease(
        &self,
        lease: &super::leases::Lease,
        starting: Option<(&str, i64)>,
        commit: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let mut conn = self.goals_mutex()?;
        let guard = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        self.require_intake_host(&guard)?;
        if let Some((goal, revision)) = starting {
            if !self.scheduler_ready_on(&guard, goal, revision)? {
                return Err(invalid("cannot export from an inactive goal revision"));
            }
        }
        super::leases::validate_lease(
            &guard,
            &super::leases::ObservedLease {
                output: lease.output.clone(),
                identity: lease.identity.clone(),
                owner: lease.owner.clone(),
                generation: lease.generation,
            },
        )?;
        commit()
    }

    /// Only a live explicit host can change cross-platform ownership or
    /// commit an outbound intent. Call inside the same immediate transaction.
    pub(super) fn require_intake_host(&self, db: &Connection) -> Result<()> {
        let owner = self
            .host
            .host
            .as_ref()
            .ok_or_else(|| invalid("explicit execution host required"))?;
        if status(db)? != Status::Active(owner.stamp) {
            return Err(invalid("execution host changed"));
        }
        Ok(())
    }

    pub fn goal_authority(&self) -> Result<Status> {
        let conn = self.goals_mutex()?;
        status(&conn)
    }

    /// The caller owns this handle for the host lifetime. Do not share the
    /// returned capability with UI readers.
    pub fn acquire_goal_host(&self, kind: HostKind) -> Result<Self> {
        let owner = Owner::acquire(self, kind)?;
        Ok(Self {
            conn: self.conn.clone(),
            host: Session {
                host: Some(owner),
                ..Session::default()
            },
        })
    }

    pub(super) fn execution_owner(&self) -> Result<Arc<Owner>> {
        if let Some(owner) = &self.host.host {
            return Ok(owner.clone());
        }
        let mut slot = self
            .host
            .transient
            .lock()
            .map_err(|_| invalid("execution session unavailable"))?;
        if let Some(owner) = slot.upgrade() {
            return Ok(owner);
        }
        let owner = Owner::acquire(self, HostKind::Embedded)?;
        *slot = Arc::downgrade(&owner);
        Ok(owner)
    }

    /// Reconcile the process only. This never marks a worker stopped, accepts
    /// output, generates a prompt or reissues a pending operation.
    pub fn reconcile_goal_host(&self, expected: Stamp) -> Result<()> {
        let mut conn = self.goals_mutex()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if journal::current(&tx)? != Some(expected) || liveness::held(&tx, expected.instance)? {
            return Err(invalid("execution host is live or changed"));
        }
        tx.execute(
            "INSERT OR IGNORE INTO goal_orphaned_attempts(trace)
                    SELECT trace FROM goal_attempts WHERE completion_json IS NULL",
            [],
        )?;
        journal::clear(&tx, expected)?;
        tx.commit()?;
        liveness::cleanup(&conn, expected.instance);
        Ok(())
    }
}
