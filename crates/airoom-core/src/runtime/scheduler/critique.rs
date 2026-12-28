use super::*;
use crate::{
    db::goals::{
        attempts::Pin,
        verification::{
            critique::{Identity, Verdict},
            digest, Batch,
        },
    },
    execution::{Operation, Policy, TextTransport},
};
use std::path::Path;
use tokio_util::sync::CancellationToken;

pub struct CritiqueTask<'a> {
    pub batch: &'a Batch,
    pub checkout: &'a Path,
    pub approved_diff_digest: &'a str,
    pub registry: &'a [Identity],
    pub policy: &'a Policy,
}

impl Scheduler<'_> {
    /// Run a single blinded first pass with the assigned policy. An owner
    /// assessment must already exist. There is no substitution or vote.
    pub async fn critique(
        &mut self,
        host: &WorkspaceDb,
        p: &Permit,
        task: CritiqueTask<'_>,
        transport: &dyn TextTransport,
        cancel: &CancellationToken,
    ) -> Result<Verdict> {
        let _active = launch::Active::begin(p.id)?;
        let job = &p.job;
        let b = task.batch;
        let (phase, launched) = ledger::held(&self.db, p)?;
        if phase != Phase::Starting
            || launched
            || check_host(self.runtime, &job.workspace, host)? != p.authority
            || job.unit.role != Role::Verify
            || !job.unit.outputs.is_empty()
            || job.unit.mounts != 0
            || job.unit.refs != [b.critique_ref()]
            || b.plan().goal() != (job.goal.as_str(), job.revision)
        {
            return Err(invalid("invalid critique reservation"));
        }
        let review = host.candidate_critique(b)?;
        if review.request.is_some() {
            return Err(invalid("critique already claimed"));
        }
        let goal = host.goal_snapshot(&job.goal, None)?;
        let (input, lines) = b.blind_input(&goal, task.checkout, task.approved_diff_digest)?;
        let attempt = task
            .policy
            .pin_goal(
                &goal,
                &job.workspace,
                Operation::Critique,
                Operation::Critique,
            )
            .map_err(|_| invalid("critique policy denied"))?;
        if attempt.requested().profile != job.unit.pool {
            return Err(invalid("critique profile mismatch"));
        }
        let trace = attempt.trace_id().to_owned();
        if let Some(reason) = host.request_critique(
            b,
            p.id,
            Pin::from(&attempt),
            task.registry,
            digest(input.as_bytes()),
        )? {
            return Ok(Verdict::Blocked(reason));
        }
        let receipt = self
            .execute_active(host, p, attempt, transport, &input, cancel)
            .await?;
        b.plan().check_checkout(&goal, task.checkout)?;
        if check_host(self.runtime, &job.workspace, host)? != p.authority {
            return Err(invalid("critique authority changed"));
        }
        host.finish_critique(b, p.id, &trace, receipt.text().ok(), lines)
    }
}

pub(super) fn validate_result(host: &WorkspaceDb, p: &Permit, outcome: &Outcome) -> Result<()> {
    let Outcome::Complete { digest, .. } = outcome else {
        return Ok(());
    };
    if !p.job.unit.refs.iter().any(|r| r.starts_with("critique/")) {
        return Ok(());
    }
    let b = host
        .verification_batch(&p.job.goal, p.job.revision)?
        .ok_or_else(|| invalid("missing review batch"))?;
    let review = host.candidate_critique(&b)?;
    if p.job.unit.refs != [b.critique_ref()]
        || !review.request.is_some_and(|r| r.ticket == p.id)
        || !matches!(review.verdict,Some(Verdict::Assessed{assessment,digest:recorded}) if assessment.recommends() && recorded==*digest)
    {
        return Err(invalid("no independent recommendation for this candidate"));
    }
    Ok(())
}
