use super::*;
use crate::db::goals::{
    delivery::backports::{Grant, Record, Stage},
    leases::Lease,
    worktrees::provider::{GitProvider, WorkspaceProvider},
};
impl Scheduler<'_> {
    /// Reserve one ordinary writer and one isolated checkout per target.
    /// The host settles conflicts as aborted after preserving their evidence.
    pub fn prepare_backport(
        &mut self,
        host: &WorkspaceDb,
        p: &Permit,
        provider: &GitProvider<'_>,
        grant: Grant<'_>,
    ) -> Result<(Lease, Record)> {
        if check_host(self.runtime, &p.job.workspace, host)? != p.authority {
            return Err(invalid("release authority changed"));
        }
        let r = host.backport_preflight(&grant)?;
        let unit = &p.job.unit;
        if p.job.goal != grant.child.id
            || p.job.revision != grant.child.revision
            || unit.role != Role::Worker
            || unit.refs != [r.request.reference()]
            || unit.outputs != grant.child.spec.allowed_scope
            || unit.mounts != 1
            || unit.bytes == 0
        {
            return Err(invalid("dedicated release permit required"));
        }
        self.acquire_checkout(host, p, provider)?;
        let lease = self.start_checkout(host, p, provider)?;
        let _active = launch::Active::begin(p.id)?;
        let path = provider.validate(&lease)?;
        let result = host.prepare_patch(&path, &grant, p.id, p.authority.generation)?;
        provider.validate(&lease)?;
        Ok((lease, result))
    }
}

pub(super) fn validate_result(host: &WorkspaceDb, p: &Permit, outcome: &Outcome) -> Result<()> {
    let Outcome::Complete { digest, .. } = outcome else {
        return Ok(());
    };
    let Some(id) = p
        .job
        .unit
        .refs
        .iter()
        .find_map(|s| s.strip_prefix("backport/"))
    else {
        return Ok(());
    };
    let r = host.backport(Uuid::parse_str(id).map_err(|_| invalid("bad backport reference"))?)?;
    let a = r
        .assignment
        .as_ref()
        .ok_or_else(|| invalid("missing release assignment"))?;
    if p.job.unit.refs != [r.request.reference()]
        || a.ticket != p.id
        || a.generation != p.authority.generation
        || a.child != p.job.goal
        || a.revision != p.job.revision
        || r.fingerprint()? != *digest
        || !matches!(
            r.stage,
            Stage::Candidate { .. } | Stage::AlreadyPresent { .. }
        )
    {
        return Err(invalid("unconfirmed backport outcome"));
    }
    Ok(())
}
