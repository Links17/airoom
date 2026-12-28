use super::*;
use crate::execution::{self, Attempt, Operation, Receipt, TextTransport};
use tokio_util::sync::CancellationToken;

// Negative evidence only. Absence from this process never releases a ticket.
// The durable ledger and the workspace authority still gate every transition.
static IN_FLIGHT: std::sync::Mutex<BTreeSet<Uuid>> = std::sync::Mutex::new(BTreeSet::new());
pub(super) struct Active(Uuid);
impl Active {
    pub(super) fn begin(ticket: Uuid) -> Result<Self> {
        if !IN_FLIGHT
            .lock()
            .map_err(|_| invalid("launch registry unavailable"))?
            .insert(ticket)
        {
            return Err(invalid("scheduled worker already running"));
        }
        Ok(Self(ticket))
    }
}
impl Drop for Active {
    fn drop(&mut self) {
        if let Ok(mut active) = IN_FLIGHT.lock() {
            active.remove(&self.0);
        }
    }
}
pub(super) fn check_exit(ticket: Uuid) -> Result<()> {
    if IN_FLIGHT
        .lock()
        .map_err(|_| invalid("launch registry unavailable"))?
        .contains(&ticket)
    {
        return Err(invalid("scheduled worker has not exited"));
    }
    Ok(())
}

impl Scheduler<'_> {
    pub fn attempt_trace(&self, ticket: Uuid) -> Result<Option<String>> {
        ledger::trace(&self.db, ticket)
    }

    /// One recorded, text-only worker. Bind the exact trace before probing,
    /// exit the admission transaction before awaiting the adapter, and leave
    /// capacity held for explicit supervisor handoff even on error or drop.
    pub async fn execute(
        &mut self,
        host: &WorkspaceDb,
        permit: &Permit,
        attempt: Attempt,
        transport: &dyn TextTransport,
        input: &str,
        cancel: &CancellationToken,
    ) -> Result<Receipt> {
        if permit
            .job
            .unit
            .refs
            .iter()
            .any(|r| r.starts_with("critique/"))
        {
            return Err(invalid(
                "use the blinded critique path for this reservation",
            ));
        }
        let _active = Active::begin(permit.id)?;
        self.execute_active(host, permit, attempt, transport, input, cancel)
            .await
    }

    // Caller holds the active guard through any follow-up receipt recording.
    pub(super) async fn execute_active(
        &mut self,
        host: &WorkspaceDb,
        permit: &Permit,
        attempt: Attempt,
        transport: &dyn TextTransport,
        input: &str,
        cancel: &CancellationToken,
    ) -> Result<Receipt> {
        let job = &permit.job;
        let verification = matches!(attempt.operation(), Operation::Review | Operation::Critique);
        if attempt.goal_revision() != Some((job.goal.as_str(), job.revision))
            || attempt.project() != job.workspace
            || attempt.requested().profile != job.unit.pool
            || verification != (job.unit.role == Role::Verify)
            || job.unit.mounts != 0
        {
            return Err(invalid(
                "recorded route or workspace does not match reservation",
            ));
        }
        let goal = host.goal_snapshot(&job.goal, None)?;
        self.transition(
            host,
            permit,
            Phase::Running,
            Some(TracePin {
                current: attempt.trace_id(),
                previous: None,
            }),
            None,
        )?;
        execution::run_recorded(host, &goal, transport, attempt, input, cancel).await
    }
}
