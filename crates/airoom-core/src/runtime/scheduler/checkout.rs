//! Durable provider intent precedes any operation outside the ledger.
//! Interrupted operations must be inspected, never retried blindly.
use super::*;
use crate::db::goals::{
    leases::{self, Lease},
    worktrees::provider::{Capability, SupervisorProof, WorkspaceProvider},
};
use rusqlite::OptionalExtension;

pub(super) fn validate_binding(p: &Permit, baseline: &str, lease: &Lease) -> Result<()> {
    if lease.owner != p.id.to_string() {
        return Err(invalid("lease owner mismatch"));
    }
    if lease.output != format!("admission/{}", p.id) {
        return Err(invalid("lease output mismatch"));
    }
    if lease.generation <= 0 {
        return Err(invalid("lease generation must be positive"));
    }
    let id = &lease.identity;
    if id.baseline != baseline || id.expected_head != baseline {
        return Err(invalid("lease identity baseline mismatch"));
    }
    let fields = [
        ("workspace", &id.workspace),
        ("repository", &id.repository),
        ("provider", &id.provider),
        ("branch", &id.branch),
        ("path", &id.path),
    ];
    for (name, value) in fields {
        if value.is_empty() || value.trim() != value.as_str() {
            return Err(invalid(name));
        }
    }
    Ok(())
}

pub(super) fn authorize_release(proof: Settlement) -> Result<()> {
    let rel = &proof.release;
    if !(rel.writer_stopped
        && rel.handoff_preserved
        && rel.workspace_clean
        && proof.mounts_gone
        && proof.exports_settled)
    {
        return Err(invalid("release proof incomplete"));
    }
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Checkout {
    Acquiring {
        baseline: String,
    },
    Bound(Lease),
    Exporting {
        lease: Lease,
        digest: String,
        operation: Uuid,
    },
    Releasing(Lease),
    Released(Lease),
    Absent,
}

fn record(db: &Connection, ticket: Uuid) -> Result<Option<Checkout>> {
    let json: Option<String> = db
        .query_row(
            "SELECT record FROM admission_checkouts WHERE ticket=?1",
            [ticket.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    Ok(json.map(|s| serde_json::from_str(&s)).transpose()?)
}

fn save(db: &Connection, p: &Permit, value: &Checkout) -> Result<()> {
    let changed = db.execute(
        "INSERT INTO admission_checkouts(ticket,record) VALUES(?1,?2)
        ON CONFLICT(ticket) DO UPDATE SET record=excluded.record",
        params![p.id.to_string(), serde_json::to_string(value)?],
    )?;
    if changed != 1 {
        return Err(invalid("checkout transition was not recorded"));
    }
    Ok(())
}

pub(super) fn require_ready(db: &Connection, p: &Permit, binding: Option<&Lease>) -> Result<()> {
    match (record(db, p.id)?, binding) {
        (None, None) if p.job.unit.mounts == 0 => Ok(()),
        (Some(Checkout::Bound(lease)), Some(observed)) if &lease == observed => Ok(()),
        _ => Err(invalid(
            "scheduled workspace requires an exact live checkout",
        )),
    }
}

pub(super) fn require_released(db: &Connection, p: &Permit) -> Result<()> {
    match record(db, p.id)? {
        None | Some(Checkout::Released(_) | Checkout::Absent) => Ok(()),
        _ => Err(invalid("provider checkout remains unresolved")),
    }
}

impl Scheduler<'_> {
    pub fn checkout_status(&self, ticket: Uuid) -> Result<Option<Checkout>> {
        record(&self.db, ticket)
    }

    // All durable updates compare the complete permit and current authority.
    // The in-process ticket guard spans provider calls without keeping SQLite
    // write transactions open. Successors must first fence the prior process.
    fn change_checkout(
        &mut self,
        host: &WorkspaceDb,
        p: &Permit,
        f: impl FnOnce(Option<Checkout>, Phase, bool) -> Result<Checkout>,
    ) -> Result<Checkout> {
        let owner = check_host(self.runtime, &p.job.workspace, host)?;
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (phase, launched) = ledger::held(&tx, p)?;
        ledger::authorize(&tx, p, owner, phase)?;
        let old = record(&tx, p.id)?;
        let confirming = matches!(old, Some(Checkout::Exporting { .. }));
        let value = f(old, phase, launched)?;
        let export = match &value {
            Checkout::Exporting { lease, .. } => {
                Some((lease, Some((p.job.goal.as_str(), p.job.revision))))
            }
            Checkout::Bound(lease) if confirming => Some((lease, None)),
            _ => None,
        };
        let commit = || {
            save(&tx, p, &value)?;
            tx.commit()?;
            Ok(())
        };
        if let Some((lease, starting)) = export {
            validate_binding(p, &lease.identity.baseline, lease)?;
            host.with_export_lease(lease, starting, commit)?;
        } else {
            commit()?;
        }
        Ok(value)
    }

    fn observed_checkout(&self, p: &Permit) -> Result<Option<(Lease, bool)>> {
        let conn = self
            .runtime
            .goal_connection(&p.job.workspace, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        leases::checkout_record(&conn, &format!("admission/{}", p.id))
    }

    fn verify_checkout(
        &self,
        p: &Permit,
        provider: &dyn WorkspaceProvider,
        lease: &Lease,
    ) -> Result<()> {
        if self.observed_checkout(p)? != Some((lease.clone(), true))
            || provider.validate(lease)?.as_os_str() != std::ffi::OsStr::new(&lease.identity.path)
        {
            return Err(invalid("checkout differs from registered workspace lease"));
        }
        Ok(())
    }

    /// One isolated checkout per ticket. Even a Git checkout consumes a
    /// workspace seat and explicit storage headroom. A failed call does not
    /// authorize a second allocation, including after process loss.
    pub fn acquire_checkout(
        &mut self,
        host: &WorkspaceDb,
        p: &Permit,
        provider: &dyn WorkspaceProvider,
    ) -> Result<Lease> {
        let baseline = host.goal_snapshot(&p.job.goal, None)?.spec.baseline_commit;
        self.acquire_at(host, p, provider, baseline)
    }

    pub(super) fn acquire_at(
        &mut self,
        host: &WorkspaceDb,
        p: &Permit,
        provider: &dyn WorkspaceProvider,
        baseline: String,
    ) -> Result<Lease> {
        let _active = launch::Active::begin(p.id)?;
        let job = &p.job;
        let required = [Capability::Inspect, Capability::Release];
        if job.unit.mounts == 0
            || job.unit.bytes == 0
            || !required.iter().all(|cap| provider.supports(*cap))
        {
            return Err(invalid("workspace budget or provider capability missing"));
        }
        self.change_checkout(host, p, |old, phase, _| {
            if old.is_some()
                || phase != Phase::Starting
                || !host.scheduler_ready(&job.goal, job.revision)?
            {
                return Err(invalid("checkout already attempted or assignment inactive"));
            }
            Ok(Checkout::Acquiring {
                baseline: baseline.clone(),
            })
        })?;
        let lease = provider.acquire_for(
            &required,
            &baseline,
            &format!("admission/{}", p.id),
            &p.id.to_string(),
        )?;
        validate_binding(p, &baseline, &lease)?;
        self.verify_checkout(p, provider, &lease)?;
        self.change_checkout(host, p, |old, _, _| match old {
            Some(Checkout::Acquiring { baseline: b }) if b == baseline => {
                Ok(Checkout::Bound(lease.clone()))
            }
            _ => Err(invalid("checkout intent changed")),
        })?;
        Ok(lease)
    }

    /// The caller must wait for this one-shot transition before starting the
    /// writer, even if the provider already returned a path during allocation.
    pub fn start_checkout(
        &mut self,
        host: &WorkspaceDb,
        p: &Permit,
        provider: &dyn WorkspaceProvider,
    ) -> Result<Lease> {
        let _active = launch::Active::begin(p.id)?;
        if check_host(self.runtime, &p.job.workspace, host)? != p.authority {
            return Err(invalid("only the original authority can launch a checkout"));
        }
        ledger::held(&self.db, p)?;
        let Some(Checkout::Bound(lease)) = record(&self.db, p.id)? else {
            return Err(invalid("checkout not ready"));
        };
        self.verify_checkout(p, provider, &lease)?;
        self.transition(host, p, Phase::Running, None, Some(&lease))?;
        Ok(lease)
    }

    /// Pin a reviewed checkpoint before export. A dropped response leaves
    /// cleanup blocked until the supervisor reconciles this exact digest.
    pub fn begin_export(
        &mut self,
        host: &WorkspaceDb,
        p: &Permit,
        digest: &str,
    ) -> Result<(Uuid, Lease)> {
        let _active = launch::Active::begin(p.id)?;
        let value = self.change_checkout(host, p, |old, phase, started| match old {
            Some(Checkout::Bound(lease))
                if started
                    && phase == Phase::Running
                    && digest.len() == 64
                    && digest.bytes().all(|c| c.is_ascii_hexdigit()) =>
            {
                Ok(Checkout::Exporting {
                    lease,
                    digest: digest.into(),
                    operation: Uuid::new_v4(),
                })
            }
            _ => Err(invalid(
                "expected a running checkout and reviewed checkpoint digest",
            )),
        })?;
        let Checkout::Exporting {
            lease, operation, ..
        } = value
        else {
            return Err(invalid("missing export"));
        };
        Ok((operation, lease))
    }

    /// Only the trusted supervisor may confirm durable handoff. A worker
    /// message or a timeout cannot serve as this acknowledgement.
    pub fn confirm_export(
        &mut self,
        host: &WorkspaceDb,
        p: &Permit,
        operation: Uuid,
        digest: &str,
    ) -> Result<()> {
        let _active = launch::Active::begin(p.id)?;
        self.change_checkout(host, p, |old, _, _| match old {
            Some(Checkout::Exporting {
                lease,
                digest: d,
                operation: op,
            }) if d == digest && op == operation => Ok(Checkout::Bound(lease)),
            _ => Err(invalid("pending export does not match")),
        })?;
        Ok(())
    }

    fn confirm_removed(&self, p: &Permit, lease: &Lease) -> Result<()> {
        let mut released = lease.clone();
        released.owner.clear();
        if self.observed_checkout(p)? != Some((released, false))
            || !matches!(std::fs::symlink_metadata(&lease.identity.path),Err(e) if e.kind()==std::io::ErrorKind::NotFound)
        {
            return Err(invalid("checkout removal not independently confirmed"));
        }
        Ok(())
    }

    /// Cleanup and slot settlement are distinct. The latter still requires
    /// independent confirmation of unmount and all remaining exports.
    pub fn release_checkout(
        &mut self,
        host: &WorkspaceDb,
        p: &Permit,
        provider: &dyn WorkspaceProvider,
        proof: ReleaseEvidence,
        exports_settled: bool,
    ) -> Result<()> {
        let _active = launch::Active::begin(p.id)?;
        if !proof.writer_stopped
            || !proof.handoff_preserved
            || !proof.workspace_clean
            || !exports_settled
        {
            return Err(invalid(
                "cannot release before worker exit, handoff, export and cleanup",
            ));
        }
        let value = self.change_checkout(host, p, |old, _, _| match old {
            Some(Checkout::Bound(l)) => Ok(Checkout::Releasing(l)),
            _ => Err(invalid("no releasable checkout or export still pending")),
        })?;
        let Checkout::Releasing(lease) = value else {
            return Err(invalid("missing release"));
        };
        let cleanup = || -> Result<()> {
            self.verify_checkout(p, provider, &lease)?;
            provider.release(
                &lease,
                SupervisorProof {
                    writer_stopped: proof.writer_stopped,
                    handoff_preserved: proof.handoff_preserved,
                },
            )?;
            self.confirm_removed(p, &lease)
        };
        if let Err(err) = cleanup() {
            if p.authority == check_host(self.runtime, &p.job.workspace, host)? {
                self.observe(host, p, Phase::UnmountFailed)?;
            }
            return Err(err);
        }
        self.change_checkout(host, p, |old, _, _| match old {
            Some(Checkout::Releasing(l)) if l == lease => Ok(Checkout::Released(l)),
            _ => Err(invalid("release intent changed")),
        })?;
        Ok(())
    }

    /// After fencing all prior provider operations, explicitly mark the
    /// ticket Unconfirmed. Inspect the registered lease without acquiring
    /// another checkout. Absence in SQLite alone never proves cleanup.
    pub fn reconcile_checkout(
        &mut self,
        host: &WorkspaceDb,
        p: &Permit,
        provider: &dyn WorkspaceProvider,
        no_residue: Option<Settlement>,
    ) -> Result<Checkout> {
        let _active = launch::Active::begin(p.id)?;
        check_host(self.runtime, &p.job.workspace, host)?;
        let old = record(&self.db, p.id)?;
        let next = match (&old, self.observed_checkout(p)?) {
            (Some(Checkout::Acquiring { baseline }), Some((lease, true))) => {
                validate_binding(p, baseline, &lease)?;
                self.verify_checkout(p, provider, &lease)?;
                Checkout::Bound(lease)
            }
            (Some(Checkout::Acquiring { .. }), None) => {
                authorize_release(
                    no_residue.ok_or_else(|| invalid("inspect pool for partial checkout first"))?,
                )?;
                Checkout::Absent
            }
            (Some(Checkout::Releasing(original)), Some((lease, true))) if original == &lease => {
                self.verify_checkout(p, provider, &lease)?;
                Checkout::Bound(lease)
            }
            (Some(Checkout::Releasing(lease)), Some((_, false))) => {
                self.confirm_removed(p, lease)?;
                Checkout::Released(lease.clone())
            }
            _ => return Err(invalid("no matching interrupted checkout operation")),
        };
        self.change_checkout(host, p, |current, phase, _| {
            if current != old || phase != Phase::Unconfirmed {
                return Err(invalid("fence and reconcile original ticket first"));
            }
            Ok(next)
        })
    }
}
