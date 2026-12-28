//! One local engineering writer per goal revision. A lost receipt retains
//! the claim for reconciliation. Models cannot write repositories or declare
//! success through this interface.
use super::super::{
    attempts::{self, Completion, Pin},
    load_snapshot,
    reports::{import_report, Expected},
    stale_goal, supervision, GoalSnapshot, Outcome,
};
use super::super::{
    decisions::Ticket,
    leases::Lease,
    plan::{Context, Step},
    repair::Terminal,
    repair_store::{self, Event},
    worktrees::provider::{
        text_patch::{Grant, PatchError, Preview},
        GitProvider,
    },
    worktrees::review_head,
};
use super::{store, Handoff, Role, WorkspaceDb};
use crate::error::{AiRoomError, Result};
use crate::execution::{self, Operation, Policy, Receipt, TextTransport};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::path::Path;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS resident_writers (
            goal_id TEXT NOT NULL, revision INTEGER NOT NULL,
            binding_id TEXT NOT NULL, binding_version INTEGER NOT NULL,
            mission_revision INTEGER NOT NULL, memory_revision INTEGER NOT NULL,
            trace TEXT UNIQUE NOT NULL REFERENCES goal_attempts(trace),
            check_offset INTEGER, candidate TEXT,
            PRIMARY KEY(goal_id,revision),
            FOREIGN KEY(binding_id,binding_version) REFERENCES resident_history(id,version),
            FOREIGN KEY(goal_id,revision) REFERENCES goal_revisions(goal_id,revision)
        );
        CREATE TABLE IF NOT EXISTS resident_handoffs (
            previous TEXT PRIMARY KEY NOT NULL REFERENCES goal_attempts(trace),
            successor TEXT UNIQUE NOT NULL REFERENCES goal_attempts(trace) DEFERRABLE INITIALLY DEFERRED,
            criterion INTEGER NOT NULL, repair_seq INTEGER NOT NULL,
            workspace TEXT NOT NULL, lease_generation INTEGER NOT NULL, approved_path TEXT NOT NULL,
            candidate TEXT NOT NULL, check_offset INTEGER NOT NULL,
            binding_version INTEGER NOT NULL, mission_revision INTEGER NOT NULL,
            memory_revision INTEGER NOT NULL, CHECK(previous<>successor)
        );",
    )?;
    Ok(())
}

/// Supplied only by the trusted host. Imported text is never used as policy.
pub struct BugJob<'a> {
    pub owner: Uuid,
    pub binding_version: i64,
    pub project: &'a str,
    pub now_ms: i64,
    pub approved_input: &'a str,
}

/// Report pins and artifact contents from an independent verifier, never
/// from the implementation receipt or a resident's memory.
pub struct Verification<'a> {
    pub pin: Expected<'a>,
    pub artifact: &'a [u8],
}

/// The trusted host supplies current policy and the independent verifier's
/// failed report. The claim revalidates the exact proposed patch step.
pub struct RepairRequest<'a> {
    pub checkout: &'a Path,
    pub provider: &'a GitProvider<'a>,
    pub lease: &'a Lease,
    pub path: &'a str,
    pub previous: &'a str,
    pub criterion: usize,
    pub seq: i64,
    pub context: Context<'a>,
    pub decision: Option<&'a Ticket>,
    pub failure: Verification<'a>,
}

/// Newly returned text is still untrusted. Application requires an
/// independent review of the preview digest and a live, unchanged lease.
pub struct RepairOutput {
    db: WorkspaceDb,
    receipt: Receipt,
    grant: Grant,
}

impl RepairOutput {
    pub fn receipt(&self) -> &Receipt {
        &self.receipt
    }
    pub fn preview(self) -> std::result::Result<RepairPreview, PatchError> {
        let trace = self.receipt.attempt().trace_id().to_owned();
        let preview = self.grant.preview(&self.receipt)?;
        Ok(RepairPreview {
            db: self.db,
            trace,
            preview,
        })
    }
}

/// An opaque, single-attempt review. Only a successful, digest-checked
/// application to the leased file can produce a pinning proof.
pub struct RepairPreview {
    db: WorkspaceDb,
    trace: String,
    preview: Preview,
}
pub struct AppliedRepair {
    trace: String,
    path: String,
    after: String,
}

impl RepairPreview {
    pub fn proposal(&self) -> &Preview {
        &self.preview
    }
    pub fn apply(
        self,
        git: &GitProvider<'_>,
        digest: &str,
        cancel: &CancellationToken,
    ) -> std::result::Result<AppliedRepair, PatchError> {
        if self.preview.digest() != digest {
            return Err(PatchError::Review);
        }
        if cancel.is_cancelled() {
            return Err(PatchError::Cancelled);
        }
        // Only journal writes for which recovery can verify the entire overlay.
        self.preview.check_repair_input(git)?;
        let lease = self.preview.lease().clone();
        self.db
            .start_reviewed_write(
                &self.trace,
                &lease,
                self.preview.path(),
                self.preview.after(),
                digest,
            )
            .map_err(|_| PatchError::Workspace)?;
        self.preview.apply(git, digest, cancel)?;
        self.db
            .recover_resident_repair(&self.trace, git, &lease)
            .map_err(|_| PatchError::DurabilityUnknown)
    }
}

fn denied(message: &str) -> AiRoomError {
    AiRoomError::Permission(message.into())
}

impl WorkspaceDb {
    /// Recover only from the quiescent, still-leased checkout. A missing
    /// or divergent file is left untouched for explicit reconciliation.
    pub fn recover_resident_repair(
        &self,
        trace: &str,
        git: &GitProvider<'_>,
        lease: &Lease,
    ) -> Result<AppliedRepair> {
        let (path, after) = self.inspect_reviewed_write(trace, git, lease)?;
        Ok(AppliedRepair {
            trace: trace.into(),
            path,
            after,
        })
    }

    pub async fn dispatch_bug(
        &self,
        goal: &GoalSnapshot,
        job: BugJob<'_>,
        policy: &Policy,
        transport: &dyn TextTransport,
        cancel: &CancellationToken,
    ) -> Result<Receipt> {
        let (attempt, _, host) =
            self.claim_writer(goal, &job, None, policy, None, None, |_| Ok(()))?;
        self.run_claimed(attempt, job.approved_input, transport, cancel, host)
            .await
    }

    /// Claim synchronously so the provider connection is never held across
    /// the await. Dropped claims stay reserved for reconciliation.
    pub fn dispatch_repair<'a>(
        &'a self,
        goal: &GoalSnapshot,
        job: BugJob<'a>,
        request: RepairRequest<'_>,
        policy: &Policy,
        transport: &'a dyn TextTransport,
        cancel: &'a CancellationToken,
    ) -> impl std::future::Future<Output = Result<RepairOutput>> + Send + 'a {
        let input = job.approved_input;
        self.dispatch_bound_repair(
            goal,
            job,
            request,
            policy,
            transport,
            cancel,
            None,
            None,
            input,
            |_| Ok(()),
        )
    }

    pub(crate) fn dispatch_bound_repair<'a>(
        &'a self,
        goal: &GoalSnapshot,
        job: BugJob<'a>,
        request: RepairRequest<'_>,
        policy: &Policy,
        transport: &'a dyn TextTransport,
        cancel: &'a CancellationToken,
        batch: Option<Uuid>,
        room: Option<(&super::rooms::DispatchGrant<'_>, Uuid)>,
        input: &'a str,
        admit: impl FnOnce(&execution::Attempt) -> Result<()>,
    ) -> impl std::future::Future<Output = Result<RepairOutput>> + Send + 'a {
        let claim = self.claim_writer(
            goal,
            &job,
            Some((request, batch, input)),
            policy,
            None,
            room,
            admit,
        );
        async move {
            let (attempt, grant, host) = claim?;
            let grant = grant.ok_or_else(|| denied("missing repair grant"))?;
            let receipt = self
                .run_claimed(attempt, input, transport, cancel, host)
                .await?;
            Ok(RepairOutput {
                db: self.clone(),
                receipt,
                grant,
            })
        }
    }

    /// The supervisor has independently verified that the original, unleased
    /// text task stopped. A retry never applies a patch or reuses its trace.
    pub async fn retry_resident_bug(
        &self,
        goal: &GoalSnapshot,
        job: BugJob<'_>,
        retry: supervision::Replacement<'_>,
        policy: &Policy,
        transport: &dyn TextTransport,
        cancel: &CancellationToken,
    ) -> Result<Receipt> {
        if cancel.is_cancelled() {
            return Err(denied("retry cancelled"));
        }
        let (attempt, _, host) =
            self.claim_writer(goal, &job, None, policy, Some(retry), None, |_| Ok(()))?;
        self.run_claimed(attempt, job.approved_input, transport, cancel, host)
            .await
    }

    /// An opt-in scheduler must bind the exact trace produced by the same
    /// policy pin used for the writer claim. Never run admission while holding
    /// a workspace transaction or start a provider before both commits.
    pub(crate) async fn dispatch_admitted(
        &self,
        goal: &GoalSnapshot,
        job: BugJob<'_>,
        policy: &Policy,
        retry: Option<supervision::Replacement<'_>>,
        transport: &dyn TextTransport,
        cancel: &CancellationToken,
        room: Option<(&super::rooms::DispatchGrant<'_>, Uuid)>,
        admit: impl FnOnce(&execution::Attempt) -> Result<()>,
    ) -> Result<Receipt> {
        if cancel.is_cancelled() {
            return Err(denied("scheduled writer cancelled"));
        }
        let (attempt, _, host) =
            self.claim_writer(goal, &job, None, policy, retry, room, |attempt| {
                admit(attempt)?;
                if cancel.is_cancelled() {
                    return Err(denied("scheduled writer cancelled during admission"));
                }
                Ok(())
            })?;
        self.run_claimed(attempt, job.approved_input, transport, cancel, host)
            .await
    }

    fn claim_writer(
        &self,
        goal: &GoalSnapshot,
        job: &BugJob<'_>,
        repair: Option<(RepairRequest<'_>, Option<Uuid>, &str)>,
        policy: &Policy,
        retry: Option<supervision::Replacement<'_>>,
        room: Option<(&super::rooms::DispatchGrant<'_>, Uuid)>,
        admit: impl FnOnce(&execution::Attempt) -> Result<()>,
    ) -> Result<(
        execution::Attempt,
        Option<Grant>,
        std::sync::Arc<super::super::authority::Owner>,
    )> {
        let host = self.execution_owner()?;
        let attempt = policy
            .pin_goal(
                goal,
                job.project,
                Operation::Implement,
                Operation::Implement,
            )
            .map_err(|_| denied("resident project does not match execution policy"))?;
        admit(&attempt)?;
        // Keep the original approved room request for authorization. Only
        // the typed repair payload is used for execution and its input digest.
        let actual_input = repair
            .as_ref()
            .map_or(job.approved_input, |(_, _, input)| *input);
        let grant = if let Some((r, _, _)) = &repair {
            if !goal.spec.allowed_scope.iter().any(|path| path == r.path)
                || r.lease.identity.baseline != r.context.candidate
                || review_head(r.checkout, &goal.spec.baseline_commit)? != r.context.candidate
            {
                return Err(denied(
                    "repair workspace or path does not match the approved candidate",
                ));
            }
            Some(
                Grant::bind(r.provider, r.lease, &attempt, job.project, r.path)
                    .map_err(|_| denied("repair lease or text input is stale"))?,
            )
        } else {
            None
        };
        {
            let mut conn = self.goals_mutex()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            super::ux::writer(&tx, goal, attempt.trace_id())?;
            let owner = store::latest(&tx, job.owner)?;
            owner.mission.validate()?;
            super::wake::claim(&tx, goal, job)?;
            if owner.version != job.binding_version
                || !owner.enabled
                || owner.expires_ms.is_some_and(|expiry| job.now_ms >= expiry)
                || owner.mission.role != Role::Engineering
                || owner.mission.handoff != Handoff::Engineering
            {
                return Err(denied("an active engineering binding is required"));
            }
            if let Some(request) = retry {
                if repair.is_some() || load_snapshot(&tx, &goal.id, None)? != *goal {
                    return Err(stale_goal());
                }
                supervision::replace(&tx, goal, job, &attempt, request)?;
            }
            // A previous writer from outside the resident workflow also
            // holds its slot until the host reconciles the pending receipt.
            {
                let mut stmt = tx.prepare(
                    "SELECT pin_json FROM goal_attempts
                     WHERE goal_id=?1 AND completion_json IS NULL
                     AND NOT EXISTS(SELECT 1 FROM goal_replacements WHERE previous=goal_attempts.trace)",
                )?;
                let rows = stmt.query_map([&goal.id], |row| row.get::<_, String>(0))?;
                for row in rows {
                    if serde_json::from_str::<Pin>(&row?)?.operation == Operation::Implement {
                        return Err(denied("implementation already in progress"));
                    }
                }
            }
            if let Some((request, batch, _)) = repair {
                let previous = request.previous;
                let live = load_snapshot(&tx, &goal.id, None)?;
                if live != *goal {
                    return Err(stale_goal());
                }
                stage_handoff(&tx, &live, job, request, attempt.trace_id(), batch)?;
                attempts::insert_attempt(&host, &tx, goal, &attempt)?;
                let moved = tx.execute(
                    "UPDATE resident_writers SET trace=?1,binding_version=?2,mission_revision=?3,
                     memory_revision=?4,candidate=NULL,check_offset=NULL
                     WHERE trace=?5 AND binding_id=?6 AND goal_id=?7 AND revision=?8",
                    params![
                        attempt.trace_id(),
                        owner.version,
                        owner.mission_revision,
                        owner.memory_revision,
                        previous,
                        owner.id.to_string(),
                        goal.id,
                        goal.revision
                    ],
                )?;
                if moved != 1 {
                    return Err(denied("stale repair owner"));
                }
            } else {
                attempts::insert_attempt(&host, &tx, goal, &attempt)?;
                tx.execute(
                "INSERT INTO resident_writers
                 (goal_id,revision,binding_id,binding_version,mission_revision,memory_revision,trace)
                 VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params![goal.id,goal.revision,owner.id.to_string(),owner.version,owner.mission_revision,
                    owner.memory_revision,attempt.trace_id()])?;
            }
            supervision::register(&tx, goal, attempt.trace_id(), actual_input)?;
            super::rooms::claim(&tx, room, goal, job, attempt.trace_id())?;
            tx.commit()?;
        }
        Ok((attempt, grant, host))
    }

    async fn run_claimed(
        &self,
        attempt: execution::Attempt,
        input: &str,
        transport: &dyn TextTransport,
        cancel: &CancellationToken,
        host: std::sync::Arc<super::super::authority::Owner>,
    ) -> Result<Receipt> {
        let active = supervision::activate(self, attempt.trace_id(), cancel)?;
        let receipt =
            execution::run_started(&host, transport, attempt, input, &active.cancel).await;
        if !self.finish_goal_attempt(&receipt)? {
            return Err(stale_goal());
        }
        Ok(receipt)
    }

    /// Pin once, after the reviewed patch has been materialized by the
    /// host. Checks already present at this point cannot close the bug.
    pub fn pin_resident_candidate(
        &self,
        goal: &GoalSnapshot,
        trace: &str,
        checkout: &Path,
    ) -> Result<String> {
        self.pin_writer(goal, trace, checkout, None)
    }

    pub fn pin_reviewed_repair(
        &self,
        goal: &GoalSnapshot,
        applied: &AppliedRepair,
        checkout: &Path,
    ) -> Result<String> {
        self.pin_writer(goal, &applied.trace, checkout, Some(applied))
    }

    fn pin_writer(
        &self,
        goal: &GoalSnapshot,
        trace: &str,
        checkout: &Path,
        proof: Option<&AppliedRepair>,
    ) -> Result<String> {
        // The previous candidate is immutable. Git I/O stays outside the transaction.
        let prior: Option<(String, usize, i64)> = {
            let conn = self.goals_mutex()?;
            conn.query_row(
                "SELECT candidate,criterion,repair_seq FROM resident_handoffs WHERE successor=?1",
                [trace],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?
        };
        let baseline = prior
            .as_ref()
            .map_or(&goal.spec.baseline_commit, |row| &row.0);
        let sha = review_head(checkout, baseline)?;
        match (prior.as_ref(), proof) {
            (Some(_), Some(applied)) => super::super::worktrees::verify_repair_tree(
                checkout,
                baseline,
                &sha,
                &applied.path,
                applied.after.as_bytes(),
            )?,
            (None, None) => {}
            _ => return Err(denied("repair pin requires its reviewed application")),
        }
        let mut conn = self.goals_mutex()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        supervision::accepted(&tx, trace)?;
        let live = load_snapshot(&tx, &goal.id, None)?;
        if live != *goal {
            return Err(stale_goal());
        }
        super::ux::check_patch(&tx, goal, trace, checkout, &sha)?;
        let completion: Option<String> = tx.query_row(
            "SELECT completion_json FROM goal_attempts
             WHERE trace=?1 AND goal_id=?2 AND revision=?3",
            params![trace, goal.id, goal.revision],
            |r| r.get(0),
        )?;
        let json = completion.ok_or_else(|| denied("writer still pending"))?;
        if serde_json::from_str::<Completion>(&json)?.failure.is_some() {
            return Err(denied("writer failed"));
        }
        let changed = tx.execute(
            "UPDATE resident_writers SET candidate=?1, check_offset=?2
             WHERE trace=?3 AND goal_id=?4 AND revision=?5 AND candidate IS NULL",
            params![sha, live.checks.len(), trace, goal.id, goal.revision],
        )?;
        if changed != 1 {
            return Err(denied("missing writer or candidate already pinned"));
        }
        if let Some((_, criterion, seq)) = prior {
            Self::advance_in(
                &tx,
                &live,
                criterion,
                seq,
                Event::Begin {
                    attempt: trace.into(),
                    candidate: sha.clone(),
                },
            )?;
        }
        tx.commit()?;
        Ok(sha)
    }

    /// Read-only local review. Require fresh independent reports for every
    /// criterion recorded after the candidate pin. No merge or delivery.
    pub fn review_resident_bug(
        &self,
        goal: &GoalSnapshot,
        trace: &str,
        checkout: &Path,
        checks: &[Verification<'_>],
    ) -> Result<()> {
        let mut conn = self.goals_mutex()?;
        let tx = conn.transaction()?;
        let live = load_snapshot(&tx, &goal.id, None)?;
        if live.version != goal.version || live.revision != goal.revision {
            return Err(stale_goal());
        }
        let (offset, candidate): (usize, String) = tx.query_row(
            "SELECT check_offset,candidate FROM resident_writers
             WHERE goal_id=?1 AND revision=?2 AND trace=?3 AND candidate IS NOT NULL",
            params![goal.id, goal.revision, trace],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        for i in 0..live.spec.criteria.len() {
            if let Some((_, ledger, _)) = repair_store::load(&tx, &goal.id, goal.revision, i)? {
                if ledger.terminal() != Some(&Terminal::Accepted) {
                    return Err(denied("repair verification has not settled successfully"));
                }
            }
        }
        tx.commit()?;
        drop(conn);
        if checks.is_empty() || checks.len() != live.spec.criteria.len() {
            return Err(denied("complete independent checks required"));
        }
        let mut verified_checks = Vec::new();
        let fresh = live
            .checks
            .get(offset..)
            .ok_or_else(|| denied("invalid verification window"))?;
        for (index, check) in checks.iter().enumerate() {
            let parsed = import_report(&check.pin, check.artifact)?;
            if parsed.criterion != index
                || parsed.candidate_sha != candidate
                || parsed.outcome != Outcome::Passed
                || fresh.iter().rev().find(|e| e.criterion == index) != Some(&parsed)
            {
                return Err(denied("missing or inconsistent independent verification"));
            }
            verified_checks.push(parsed);
        }
        if review_head(checkout, &live.spec.baseline_commit)? != candidate {
            return Err(denied("verification checkout changed after pin"));
        }
        let mut conn = self.goals_mutex()?;
        let tx = conn.transaction()?;
        supervision::accepted(&tx, trace)?;
        if super::super::recovery::unresolved(&tx, &live.id)?.is_some() {
            return Err(denied("operation needs reconciliation before review"));
        }
        // Goal versions do not advance on writer transfer. Recheck the
        // current writer and the goal in the same snapshot after Git inspection.
        let current: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM resident_writers w
             JOIN goals g ON g.id=w.goal_id AND g.revision=w.revision
             WHERE g.id=?1 AND g.version=?2 AND g.revision=?3 AND w.trace=?4 AND w.candidate=?5
             AND NOT EXISTS(SELECT 1 FROM resident_handoffs WHERE previous=w.trace))",
            params![live.id, live.version, live.revision, trace, candidate],
            |r| r.get(0),
        )?;
        if !current {
            return Err(stale_goal());
        }
        super::super::verification::reconcile::require_review(&tx, &live, trace, &candidate)?;
        super::rooms::verified(&tx, trace, live.version, &candidate, &verified_checks)?;
        tx.commit()?;
        Ok(())
    }
}

fn stage_handoff(
    tx: &rusqlite::Transaction<'_>,
    goal: &GoalSnapshot,
    job: &BugJob<'_>,
    request: RepairRequest<'_>,
    successor: &str,
    batch: Option<Uuid>,
) -> Result<()> {
    if request.previous == successor {
        return Err(denied("successor must differ from previous writer"));
    }
    let (binding_id, binding_version, mission_revision, memory_revision, candidate, check_offset): (
        String,
        i64,
        i64,
        i64,
        String,
        i64,
    ) = tx
        .query_row(
            "SELECT binding_id,binding_version,mission_revision,memory_revision,candidate,check_offset
             FROM resident_writers
             WHERE goal_id=?1 AND revision=?2 AND trace=?3
               AND candidate IS NOT NULL AND check_offset IS NOT NULL",
            params![goal.id, goal.revision, request.previous],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?.ok_or_else(||denied("previous writer is not the current pinned candidate"))?;
    if binding_id != job.owner.to_string() {
        return Err(denied("previous writer does not match owner"));
    }
    let (pin_json, completion_json): (String, Option<String>) = tx.query_row(
        "SELECT pin_json,completion_json FROM goal_attempts
         WHERE trace=?1 AND goal_id=?2 AND revision=?3",
        params![request.previous, goal.id, goal.revision],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let pin: Pin = serde_json::from_str(&pin_json)?;
    if pin.project != job.project || pin.operation != Operation::Implement {
        return Err(denied(
            "previous writer does not match project or operation",
        ));
    }
    let completion_json =
        completion_json.ok_or_else(|| denied("previous writer has not settled"))?;
    let completion: Completion = serde_json::from_str(&completion_json)?;
    if completion.failure.is_some() {
        return Err(denied("previous writer did not complete successfully"));
    }
    let failed = import_report(&request.failure.pin, request.failure.artifact)?;
    if failed.criterion != request.criterion
        || failed.candidate_sha != candidate
        || failed.outcome != Outcome::Failed
        || request.context.candidate != candidate
        || request.context.now_ms != job.now_ms
    {
        return Err(denied(
            "failure is not an independent failed check of the candidate",
        ));
    }
    let offset =
        usize::try_from(check_offset).map_err(|_| denied("invalid verification window"))?;
    let fresh = goal
        .checks
        .get(offset..)
        .ok_or_else(|| denied("invalid verification window"))?;
    if fresh
        .iter()
        .rev()
        .find(|check| check.criterion == request.criterion)
        != Some(&failed)
    {
        return Err(denied(
            "failure is not the latest independent check for the criterion",
        ));
    }
    super::super::verification::reconcile::require_repair(
        tx,
        goal,
        batch,
        request.previous,
        request.seq,
        &failed,
    )?;
    let plan = WorkspaceDb::plan_in(tx, goal, request.context)?;
    let Some(Step::Patch {
        criterion,
        seq,
        decision,
    }) = plan.next
    else {
        return Err(denied("repair patch is not the current plan step"));
    };
    if criterion != request.criterion || seq != request.seq || decision.as_ref() != request.decision
    {
        return Err(denied("repair patch does not match the current plan step"));
    }
    tx.execute(
        "INSERT INTO resident_handoffs
         (previous,successor,criterion,repair_seq,candidate,check_offset,
          binding_version,mission_revision,memory_revision,workspace,lease_generation,approved_path)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
        params![
            request.previous,
            successor,
            request.criterion,
            request.seq,
            candidate,
            check_offset,
            binding_version,
            mission_revision,
            memory_revision,
            request.lease.identity.workspace,
            request.lease.generation,
            request.path
        ],
    )?;
    Ok(())
}
