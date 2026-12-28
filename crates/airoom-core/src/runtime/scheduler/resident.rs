//! Opt-in, scheduled text writers. Existing deployments keep their original
//! launch policy. The scheduler never changes mission or retry permissions.
use super::*;
use crate::{
    db::goals::{
        residents::{rooms::DispatchGrant, BugJob},
        supervision::Replacement,
    },
    execution::{Attempt, Operation, Policy, Receipt, TextTransport},
};
use tokio_util::sync::CancellationToken;

pub struct ResidentTask<'a> {
    pub job: BugJob<'a>,
    pub policy: &'a Policy,
    pub retry: Option<Replacement<'a>>,
}

fn validate_job(p: &Permit, attempt: &Attempt) -> Result<()> {
    if attempt.project() != p.job.workspace.as_str()
        || attempt.goal_revision() != Some((p.job.goal.as_str(), p.job.revision))
        || attempt.requested().profile != p.job.unit.pool
        || attempt.operation() != Operation::Implement
        || p.job.unit.mounts != 0
    {
        return Err(invalid("route mismatch"));
    }

    Ok(())
}

// Retain the exact resource declaration, including all dependencies.
// Appending successors keeps the scheduler's reverse join traversal valid.
pub(super) fn link(tx: &Connection, p: &Permit, previous: &str) -> Result<()> {
    let ticket: String = tx.query_row(
        "SELECT ticket FROM admission_traces WHERE trace=?1",
        [previous],
        |r| r.get(0),
    )?;
    let ticket = Uuid::parse_str(&ticket).map_err(|_| invalid("invalid prior ticket"))?;
    let entries = ledger::entries(tx)?;
    let parent = entries
        .iter()
        .take_while(|e| e.job != p.job)
        .find(|e| e.state == State::Aborted { ticket })
        .ok_or_else(|| invalid("retry must follow a settled aborted reservation"))?;
    let mut expected = parent.job.clone();
    if !matches!(expected.unit.role, Role::Worker | Role::Retry) {
        return Err(invalid("original was not a resident writer"));
    }
    expected.unit.role = Role::Retry;
    expected.unit.id.clone_from(&p.job.unit.id);
    if expected != p.job {
        return Err(invalid("retry changed the original reservation"));
    }
    ledger::save(
        tx,
        &parent.job,
        &State::Replaced {
            ticket,
            successor: p.job.unit.id.clone(),
        },
    )
}

// The workspace transaction rejected the new attempt, or the process died
// before it committed. Roll back only this still-unclaimed replacement.
pub(super) fn undo_unclaimed(tx: &Connection, p: &Permit) -> Result<()> {
    for e in ledger::entries(tx)? {
        let State::Replaced { ticket, successor } = e.state else {
            continue;
        };
        if e.job.workspace == p.job.workspace
            && e.job.goal == p.job.goal
            && e.job.revision == p.job.revision
            && successor == p.job.unit.id
        {
            ledger::save(tx, &e.job, &State::Aborted { ticket })?;
        }
    }
    Ok(())
}

impl Scheduler<'_> {
    /// Charge one fresh worker or one independently authorized replacement.
    /// If the claim fails after admission, no provider has run. Inspect the
    /// trace and reconcile the held ticket explicitly, never retry it in place.
    pub async fn dispatch_resident(
        &mut self,
        host: &WorkspaceDb,
        p: &Permit,
        task: ResidentTask<'_>,
        transport: &dyn TextTransport,
        cancel: &CancellationToken,
    ) -> Result<Receipt> {
        self.dispatch_for(host, p, task, transport, cancel, None)
            .await
    }

    /// No automatic dispatch from a receipt. Require separate, authenticated
    /// host permission and revalidate inside the writer transaction.
    pub async fn dispatch_room(
        &mut self,
        p: &Permit,
        grant: &DispatchGrant<'_>,
        task: ResidentTask<'_>,
        transport: &dyn TextTransport,
        cancel: &CancellationToken,
    ) -> Result<Receipt> {
        let host = grant.access.workspace;
        check_host(self.runtime, &p.job.workspace, host)?;
        grant.preflight(&p.job.goal, p.job.revision, &task.job, task.retry.is_some())?;
        self.dispatch_for(host, p, task, transport, cancel, Some((grant, p.id)))
            .await
    }

    async fn dispatch_for(
        &mut self,
        host: &WorkspaceDb,
        p: &Permit,
        task: ResidentTask<'_>,
        transport: &dyn TextTransport,
        cancel: &CancellationToken,
        room: Option<(&DispatchGrant<'_>, Uuid)>,
    ) -> Result<Receipt> {
        if task.job.project != p.job.workspace
            || !matches!(
                (p.job.unit.role, task.retry.is_some()),
                (Role::Worker, false) | (Role::Retry, true)
            )
        {
            return Err(invalid(
                "resident project or retry role differs from reservation",
            ));
        }
        let previous = task.retry.as_ref().map(|r| r.watch.dispatch.trace.as_str());
        let _active = launch::Active::begin(p.id)?;
        let goal = host.goal_snapshot(&p.job.goal, None)?;
        host.dispatch_admitted(
            &goal,
            task.job,
            task.policy,
            task.retry,
            transport,
            cancel,
            room,
            |attempt| {
                validate_job(p, attempt)?;
                self.transition(
                    host,
                    p,
                    Phase::Running,
                    Some(TracePin {
                        current: attempt.trace_id(),
                        previous,
                    }),
                    None,
                )
            },
        )
        .await
    }
}
