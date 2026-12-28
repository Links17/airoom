//! A repair reserves a new writer and checkout. It cannot recreate the
//! original budget, select a different failed artifact, or apply its own output.
use super::*;
use crate::{
    db::goals::{
        decisions::Ticket,
        leases::Lease,
        plan::{Condition, Context},
        reports::{import_report, Expected},
        residents::{rooms::DispatchGrant, BugJob, RepairOutput, RepairRequest, Verification},
        verification::{reconcile::Action, verify_tree, Batch},
        worktrees::provider::{GitProvider, WorkspaceProvider},
    },
    execution::{Operation, Policy, TextTransport},
};
use std::path::Path;
use tokio_util::sync::CancellationToken;

pub struct RepairTask<'a> {
    pub batch: &'a Batch,
    pub checkout: &'a Path,
    pub job: BugJob<'a>,
    pub path: &'a str,
    pub criterion: usize,
    pub conditions: &'a [Condition],
    pub decision: Option<&'a Ticket>,
    pub artifact: &'a [u8],
    pub policy: &'a Policy,
}

impl Scheduler<'_> {
    pub async fn dispatch_candidate_repair(
        &mut self,
        host: &WorkspaceDb,
        p: &Permit,
        provider: &GitProvider<'_>,
        task: RepairTask<'_>,
        transport: &dyn TextTransport,
        cancel: &CancellationToken,
    ) -> Result<(Lease, RepairOutput)> {
        self.dispatch_repair_for(host, p, provider, task, transport, cancel, None)
            .await
    }

    /// A room may transfer its current writer only with a fresh authenticated
    /// grant and explicit authority to use the reviewed repair path.
    pub async fn dispatch_room_repair(
        &mut self,
        p: &Permit,
        grant: &DispatchGrant<'_>,
        can_repair: bool,
        provider: &GitProvider<'_>,
        task: RepairTask<'_>,
        transport: &dyn TextTransport,
        cancel: &CancellationToken,
    ) -> Result<(Lease, RepairOutput)> {
        if !can_repair {
            return Err(invalid("room repair permission required"));
        }
        let host = grant.access.workspace;
        check_host(self.runtime, &p.job.workspace, host)?;
        grant.preflight(&p.job.goal, p.job.revision, &task.job, true)?;
        self.dispatch_repair_for(
            host,
            p,
            provider,
            task,
            transport,
            cancel,
            Some((grant, p.id)),
        )
        .await
    }

    async fn dispatch_repair_for(
        &mut self,
        host: &WorkspaceDb,
        p: &Permit,
        provider: &GitProvider<'_>,
        task: RepairTask<'_>,
        transport: &dyn TextTransport,
        cancel: &CancellationToken,
        room: Option<(&DispatchGrant<'_>, Uuid)>,
    ) -> Result<(Lease, RepairOutput)> {
        let b = task.batch;
        let job = &p.job;
        if job.unit.role != Role::Worker
            || job.unit.outputs != [task.path]
            || job.unit.refs != [b.repair_ref(task.criterion)]
            || b.plan().goal() != (job.goal.as_str(), job.revision)
            || task.job.project != job.workspace
            || cancel.is_cancelled()
            || check_host(self.runtime, &job.workspace, host)? != p.authority
        {
            return Err(invalid("invalid repair reservation"));
        }
        let goal = host.goal_snapshot(&job.goal, None)?;
        b.plan().check_checkout(&goal, task.checkout)?;
        let prior = host
            .candidate_reconciliation(b)?
            .ok_or_else(|| invalid("missing reconciliation"))?;
        let assessment = prior
            .criteria
            .get(task.criterion)
            .ok_or_else(|| invalid("missing criterion"))?;
        let Action::Repair { seq, remaining } = assessment.action else {
            return Err(invalid("no repair authorized"));
        };
        let e = &assessment.evidence;
        let pin = Expected {
            criterion: task.criterion,
            candidate_sha: &e.candidate_sha,
            environment: &e.environment,
            verifier_version: &e.verifier_version,
            digest: &e.digest,
            artifact_ref: &e.artifact_ref,
        };
        if import_report(&pin, task.artifact)? != *e
            || remaining == 0
            || goal.version != prior.version
        {
            return Err(invalid(
                "failed verification artifact or repair version changed",
            ));
        }
        // Never copy raw reviewer text, owner notes or artifact contents.
        let input = serde_json::to_string(&serde_json::json!({
            "approved_input":task.job.approved_input,"baseline":e.candidate_sha,"path":task.path,
            "unit":assessment.unit,"evidence_digest":e.digest,"finding":assessment.observation,
            "remaining":remaining
        }))?;
        let lease = self.acquire_at(host, p, provider, e.candidate_sha.clone())?;
        let _active = launch::Active::begin(p.id)?;
        let path = provider.validate(&lease)?;
        verify_tree(&path, b.plan().candidate())?;
        let request = RepairRequest {
            checkout: task.checkout,
            provider,
            lease: &lease,
            path: task.path,
            previous: &prior.writer,
            criterion: task.criterion,
            seq,
            decision: task.decision,
            context: Context {
                candidate: &e.candidate_sha,
                environment: &e.environment,
                verifier_version: &e.verifier_version,
                now_ms: task.job.now_ms,
                conditions: task.conditions,
            },
            failure: Verification {
                pin,
                artifact: task.artifact,
            },
        };
        let output = host
            .dispatch_bound_repair(
                &goal,
                task.job,
                request,
                task.policy,
                transport,
                cancel,
                Some(b.id()),
                room,
                &input,
                |attempt| {
                    if attempt.project() != job.workspace
                        || attempt.operation() != Operation::Implement
                        || attempt.requested().profile != job.unit.pool
                        || cancel.is_cancelled()
                    {
                        return Err(invalid("repair route mismatch or cancelled"));
                    }
                    self.transition(
                        host,
                        p,
                        Phase::Running,
                        Some(TracePin {
                            current: attempt.trace_id(),
                            previous: None,
                        }),
                        Some(&lease),
                    )
                },
            )
            .await?;
        Ok((lease, output))
    }
}

pub(super) fn validate_result(
    db: &Connection,
    host: &WorkspaceDb,
    p: &Permit,
    outcome: &Outcome,
) -> Result<()> {
    let Outcome::Complete { digest, .. } = outcome else {
        return Ok(());
    };
    if !p.job.unit.refs.iter().any(|r| r.starts_with("repair/")) {
        return Ok(());
    }
    let ([reference], [path]) = (p.job.unit.refs.as_slice(), p.job.unit.outputs.as_slice()) else {
        return Err(invalid("invalid repair declaration"));
    };
    let trace = ledger::trace(db, p.id)?.ok_or_else(|| invalid("missing repair attempt"))?;
    host.require_integrated_repair(&trace, reference, path, digest)
}
