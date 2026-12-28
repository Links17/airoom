use super::*;
use crate::db::goals::{
    leases::Lease,
    verification::{digest, verify_tree, Batch, Invocation, Plan, Report, ResultRecord, Status},
    worktrees::provider::{GitProvider, WorkspaceProvider},
};
use std::path::Path;

impl Scheduler<'_> {
    fn settled_checks(
        &self,
        workspace: &str,
        plan: &Plan,
    ) -> Result<(BTreeMap<Uuid, String>, BTreeSet<Uuid>)> {
        let mut aborted = BTreeSet::new();
        let mut finished = BTreeMap::new();
        for entry in self.entries()? {
            let job = entry.job;
            if job.workspace == workspace
                && (job.goal.as_str(), job.revision) == plan.goal()
                && job.unit.role == Role::Verify
            {
                match entry.state {
                    State::Finished { ticket, digest, .. } => {
                        finished.insert(ticket, digest);
                    }
                    State::Aborted { ticket } => {
                        aborted.insert(ticket);
                    }
                    _ => {}
                }
            }
        }
        Ok((finished, aborted))
    }
    /// Only settled successes can survive a change to a different check.
    /// An unfinished or aborted check must run again in the new generation.
    pub fn begin_verification(
        &self,
        workspace: &str,
        host: &WorkspaceDb,
        goal: &GoalSnapshot,
        plan: Plan,
        expected: Option<Uuid>,
        checkout: &Path,
    ) -> Result<Batch> {
        check_host(self.runtime, workspace, host)?;
        plan.check_checkout(goal, checkout)?;
        // Serialize generation changes with settlement. A result cannot
        // finish against a superseded batch between the two database reads.
        let guard = rusqlite::Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let (settled, aborted) = self.settled_checks(workspace, &plan)?;
        let batch = host.install_verification(goal, plan, expected, &settled, &aborted)?;
        guard.commit()?;
        Ok(batch)
    }

    /// A platform finding is a request for an independent reproducer.
    /// Reuse the host admission path and require a new definition for the
    /// affected criterion. Never manufacture a failed check or reset a ledger.
    pub fn begin_feedback_verification(
        &self,
        workspace: &str,
        host: &WorkspaceDb,
        goal: &GoalSnapshot,
        feedback: &crate::db::goals::delivery::Feedback,
        plan: Plan,
        checkout: &Path,
    ) -> Result<Batch> {
        use crate::db::goals::delivery::FeedbackRoute;
        check_host(self.runtime, workspace, host)?;
        let pin = &feedback.pin;
        let prior = host
            .verification_batch(&goal.id, goal.revision)?
            .ok_or_else(|| invalid("missing delivery batch"))?;
        let i = feedback.criterion;
        if pin.goal != goal.id
            || pin.revision != goal.revision
            || pin.version != goal.version
            || prior.id() != pin.batch
            || prior.plan().candidate() != plan.candidate()
            || feedback.route != FeedbackRoute::Reproduce
            || feedback.remaining == 0
            || !host
                .delivery_feedback(&goal.id, goal.revision)?
                .contains(feedback)
            || host
                .repair_state(&goal.id, goal.revision, i)?
                .is_some_and(|(_, l)| {
                    l.terminal().is_some() || l.is_pending() || l.remaining() != feedback.remaining
                })
        {
            return Err(invalid("stale, exhausted or unrecognized review feedback"));
        }
        let mut expected = prior.plan().checks().to_vec();
        let original = expected
            .get_mut(i)
            .ok_or_else(|| invalid("unknown feedback criterion"))?;
        let next = plan
            .checks()
            .get(i)
            .ok_or_else(|| invalid("missing reproducer"))?;
        if original.definition_digest == next.definition_digest {
            return Err(invalid("feedback requires an independent reproducer"));
        }
        original
            .definition_digest
            .clone_from(&next.definition_digest);
        if expected != plan.checks() {
            return Err(invalid("reproducer changed unrelated requirements"));
        }
        self.begin_verification(workspace, host, goal, plan, Some(pin.batch), checkout)
    }

    /// Join the exact reviewer and verifier results in one workspace
    /// transaction. A caller may repeat this after losing the response.
    pub fn reconcile_candidate(
        &self,
        workspace: &str,
        host: &WorkspaceDb,
        batch: &Batch,
        checkout: &Path,
        budget: u8,
    ) -> Result<crate::db::goals::verification::reconcile::Reconciliation> {
        check_host(self.runtime, workspace, host)?;
        let (goal, rev) = batch.plan().goal();
        if !host.scheduler_ready(goal, rev)? {
            return Err(invalid("inactive goal"));
        }
        batch
            .plan()
            .check_checkout(&host.goal_snapshot(goal, None)?, checkout)?;
        let guard = rusqlite::Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let (finished, aborted) = self.settled_checks(workspace, batch.plan())?;
        let result = host.reconcile_checks(batch, budget, &finished, &aborted)?;
        guard.commit()?;
        Ok(result)
    }

    /// Technical gate only. Review and delivery require their own checks.
    pub fn verified_candidate(
        &self,
        workspace: &str,
        host: &WorkspaceDb,
        batch: &Batch,
        checkout: &Path,
    ) -> Result<Status> {
        check_host(self.runtime, workspace, host)?;
        let plan = batch.plan();
        let (goal, rev) = plan.goal();
        verify_tree(checkout, plan.candidate())?;
        let (settled, _) = self.settled_checks(workspace, plan)?;
        let status = host.verification_status(batch)?;
        if !host.scheduler_ready(goal, rev)?
            || !status.technically_passed()
            || status
                .records
                .iter()
                .any(|r| settled.get(&r.ticket) != Some(&r.evidence.digest))
        {
            return Err(invalid(
                "required verification incomplete, failed or unsettled",
            ));
        }
        Ok(status)
    }

    /// The host supplies the check definition and runner. Never resolve
    /// executable code or trust a reported runtime from the candidate.
    /// A failure still leaves the lease and charge for explicit cleanup.
    pub fn run_verification(
        &mut self,
        host: &WorkspaceDb,
        p: &Permit,
        provider: &GitProvider<'_>,
        batch: &Batch,
        criterion: usize,
        definition: &[u8],
        run: impl FnOnce(&Path, &[u8], &Invocation) -> Result<Report>,
    ) -> Result<(Lease, ResultRecord)> {
        let job = &p.job;
        let plan = batch.plan();
        let check = plan
            .checks()
            .get(criterion)
            .ok_or_else(|| invalid("unknown verification criterion"))?;
        if job.unit.role != Role::Verify
            || !job.unit.outputs.is_empty()
            || !job.unit.refs.contains(&batch.reference(criterion))
            || !job.unit.refs.contains(&plan.candidate().snapshot)
            || plan.goal() != (job.goal.as_str(), job.revision)
            || definition.is_empty()
            || digest(definition) != check.definition_digest
            || check.criterion != criterion
            || (check.risk == crate::db::goals::verification::Risk::Hardware
                && !job
                    .unit
                    .exclusive
                    .contains(&Resource::Device(check.environment.clone())))
        {
            return Err(invalid(
                "verification route, pins or trusted definition changed",
            ));
        }
        check_host(self.runtime, &job.workspace, host)?;
        let remaining = |host: &WorkspaceDb| -> Result<()> {
            if host
                .verification_status(batch)?
                .records
                .iter()
                .any(|r| r.evidence.criterion == criterion)
            {
                return Err(invalid("check already recorded in this batch"));
            }
            Ok(())
        };
        remaining(host)?;
        self.acquire_at(host, p, provider, plan.candidate().sha.clone())?;
        let lease = self.start_checkout(host, p, provider)?;
        let _active = launch::Active::begin(p.id)?;
        let path = provider.validate(&lease)?;
        verify_tree(&path, plan.candidate())?;
        remaining(host)?;
        host.claim_verification(batch, criterion, p.id)?;
        let invocation = Invocation::new(batch, criterion, p.id, &lease)?;
        let report = run(&path, definition, &invocation)?;
        provider.validate(&lease)?;
        verify_tree(&path, plan.candidate())?;
        if !host.scheduler_ready(&job.goal, job.revision)? {
            return Err(invalid("host lost verification authority"));
        }
        let record = host.record_verification(batch, criterion, p.id, &lease, report)?;
        Ok((lease, record))
    }
}

/// Only a matching technical pass can satisfy a downstream dependency.
/// A failure, unavailable environment or interrupted run is settled aborted.
pub(super) fn validate_result(host: &WorkspaceDb, p: &Permit, outcome: &Outcome) -> Result<()> {
    let Outcome::Complete { digest, .. } = outcome else {
        return Ok(());
    };
    if !p
        .job
        .unit
        .refs
        .iter()
        .any(|r| r.starts_with("verification/"))
    {
        return Ok(());
    }
    let batch = host
        .verification_batch(&p.job.goal, p.job.revision)?
        .ok_or_else(|| invalid("verification batch missing"))?;
    let status = host.verification_status(&batch)?;
    if !status.records.iter().any(|r| {
        r.ticket == p.id
            && r.origin == batch.id()
            && r.evidence.outcome == crate::db::goals::Outcome::Passed
            && r.evidence.digest == *digest
            && p.job
                .unit
                .refs
                .contains(&batch.reference(r.evidence.criterion))
    }) {
        return Err(invalid("check failed or its evidence is stale"));
    }
    Ok(())
}

use crate::db::goals::residents::quality::Track;
impl Scheduler<'_> {
    /// Project only results from the host's shared verification slots, after
    /// checkout cleanup. Missing environments remain explicitly unverified.
    pub fn record_quality(
        &self,
        workspace: &str,
        host: &WorkspaceDb,
        expected: &Track,
        batch: &Batch,
        checkout: &Path,
        now_ms: i64,
    ) -> Result<Track> {
        check_host(self.runtime, workspace, host)?;
        let (goal, rev) = batch.plan().goal();
        if !host.scheduler_ready(goal, rev)? {
            return Err(invalid("inactive inspection goal"));
        }
        batch
            .plan()
            .check_checkout(&host.goal_snapshot(goal, None)?, checkout)?;
        let guard = rusqlite::Transaction::new_unchecked(&self.db, TransactionBehavior::Immediate)?;
        let (finished, aborted) = self.settled_checks(workspace, batch.plan())?;
        let result = host.credit_quality(expected, batch, &finished, &aborted, now_ms)?;
        guard.commit()?;
        Ok(result)
    }
}
