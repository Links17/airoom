//! Plan one local step against an independently pinned candidate. The host
//! owns verifier inputs and availability. No model calls, leases or delivery
//! happen here. A plan is advisory and expires when its inputs change.
use super::{
    decisions::{self, Answer, DecisionKey, Ticket},
    is_hex, load_snapshot,
    repair::{RepairLedger, Terminal},
    repair_store, stale_goal, GoalSnapshot, Outcome, WorkspaceDb,
};
use crate::error::{AiRoomError, Result};
use rusqlite::TransactionBehavior;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum Availability {
    #[default]
    Ready,
    /// Explicit recovery after a NotRun result. A new check consumes this
    /// version pin even if the verifier is still unavailable.
    RetryVerification {
        version: i64,
    },
    Active {
        trace: String,
    },
    Wait {
        retry_ms: i64,
        reason: String,
    },
    Stopped {
        evidence: String,
    },
}

#[derive(Clone, Debug, Default)]
pub struct Condition {
    pub availability: Availability,
    /// Gate implementation and local review. Prototype generation and reads stay separate.
    pub decision: Option<DecisionKey>,
}

pub struct Context<'a> {
    pub candidate: &'a str,
    pub environment: &'a str,
    pub verifier_version: &'a str,
    pub now_ms: i64,
    pub conditions: &'a [Condition],
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Step {
    Verify {
        criterion: usize,
        attempt: Option<String>,
    },
    Settle {
        criterion: usize,
        attempt: String,
        seq: i64,
    },
    Recheck {
        criterion: usize,
    },
    OpenRepair {
        criterion: usize,
    },
    Patch {
        criterion: usize,
        seq: i64,
        decision: Option<Ticket>,
    },
    /// All current results pass. Still requires independent artifact review.
    LocalReview,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Blocker {
    Active(String),
    Wait {
        retry_ms: i64,
        reason: String,
    },
    Decision(Ticket),
    Declined(Ticket),
    Stopped(String),
    RepairStopped {
        ledger: RepairLedger,
        intervention: &'static str,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Plan {
    pub next: Option<Step>,
    pub blocked: Vec<(usize, Blocker)>,
}

fn invalid(message: &str) -> AiRoomError {
    AiRoomError::InvalidInput(message.into())
}

impl WorkspaceDb {
    /// Re-read the current evidence and resolve only relevant decision keys
    /// under one transaction. Repeated polls do not spend a repair round.
    pub fn plan_goal(&self, goal: &GoalSnapshot, ctx: Context<'_>) -> Result<Plan> {
        if (!is_hex(ctx.candidate, 40) && !is_hex(ctx.candidate, 64))
            || ctx.environment.trim().is_empty()
            || ctx.verifier_version.trim().is_empty()
        {
            return Err(invalid("pin a candidate, environment and verifier version"));
        }
        let mut conn = self.goals_mutex()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let live = load_snapshot(&tx, &goal.id, None)?;
        if live.version != goal.version || live.revision != goal.revision {
            return Err(stale_goal());
        }
        if ctx.conditions.is_empty() || ctx.conditions.len() != live.spec.criteria.len() {
            return Err(invalid("supply one condition per goal criterion"));
        }
        let mut blocked = Vec::new();
        let (mut resume, mut check, mut write) = (None, None, None);
        let mut pinned = ctx
            .conditions
            .iter()
            .any(|c| matches!(c.availability, Availability::Active { .. }));
        let mut latest = vec![None; ctx.conditions.len()];
        for (index, evidence) in live.checks.iter().enumerate() {
            let slot = latest
                .get_mut(evidence.criterion)
                .ok_or_else(|| invalid("invalid criterion in stored evidence"))?;
            *slot = Some((index, evidence));
        }
        for (i, condition) in ctx.conditions.iter().enumerate() {
            if condition
                .decision
                .as_ref()
                .is_some_and(|k| k.criterion != i)
            {
                return Err(invalid("decision belongs to another criterion"));
            }
            let saved = repair_store::load(&tx, &goal.id, goal.revision, i)?;
            if let Some((_, ledger, _)) = &saved {
                if matches!(
                    ledger.terminal(),
                    Some(Terminal::RepeatedFailure | Terminal::Exhausted)
                ) {
                    blocked.push((
                        i,
                        Blocker::RepairStopped {
                            ledger: ledger.clone(),
                            intervention:
                                "Review the failed criterion and revise the repair strategy.",
                        },
                    ));
                    continue;
                }
                pinned |= ledger.is_pending();
            }
            match &condition.availability {
                Availability::Active { trace } if !trace.trim().is_empty() => {
                    blocked.push((i, Blocker::Active(trace.clone())));
                    continue;
                }
                Availability::Wait { retry_ms, reason } if !reason.trim().is_empty() => {
                    if *retry_ms <= ctx.now_ms {
                        check.get_or_insert(Step::Recheck { criterion: i });
                    } else {
                        blocked.push((
                            i,
                            Blocker::Wait {
                                retry_ms: *retry_ms,
                                reason: reason.clone(),
                            },
                        ));
                    }
                    continue;
                }
                Availability::Stopped { evidence } if !evidence.trim().is_empty() => {
                    blocked.push((i, Blocker::Stopped(evidence.clone())));
                    continue;
                }
                Availability::Ready => {}
                Availability::RetryVerification { version } if *version == live.version => {}
                Availability::RetryVerification { .. } => return Err(stale_goal()),
                _ => {
                    return Err(invalid(
                        "supply an active trace, wait reason or stop evidence",
                    ))
                }
            }
            let current = latest[i].filter(|(_, e)| {
                e.candidate_sha.eq_ignore_ascii_case(ctx.candidate)
                    && e.environment == ctx.environment
                    && e.verifier_version == ctx.verifier_version
            });
            let retry = matches!(
                condition.availability,
                Availability::RetryVerification { .. }
            );
            if retry && !current.is_some_and(|(_, e)| e.outcome == Outcome::NotRun) {
                return Err(invalid("retry requires a matching NotRun check"));
            }
            let mut pending = None;
            if let Some((seq, ledger, count)) = &saved {
                if let Some((attempt, candidate)) = ledger.active() {
                    if !candidate.eq_ignore_ascii_case(ctx.candidate) {
                        blocked.push((
                            i,
                            Blocker::Stopped(format!(
                                "reconcile pending repair {attempt} on {candidate}"
                            )),
                        ));
                        continue;
                    }
                    pending = Some((attempt, *seq, *count));
                }
            }
            let fresh = current.filter(|(j, _)| pending.is_none_or(|(_, _, start)| *j >= start));
            if let (Some((attempt, _, start)), Some((_, ledger, _)), Some((_, result))) =
                (pending, &saved, fresh)
            {
                if repair_store::verify_result(&live, start, &mut ledger.clone(), attempt, result)
                    .is_err()
                {
                    blocked.push((
                        i,
                        Blocker::RepairStopped {
                            ledger: ledger.clone(),
                            intervention:
                                "Resolve contradictory check evidence for the pending attempt.",
                        },
                    ));
                    continue;
                }
            }
            let Some((index, result)) = fresh.filter(|_| !retry) else {
                let step = Step::Verify {
                    criterion: i,
                    attempt: pending.map(|(id, _, _)| id.into()),
                };
                if pending.is_some() {
                    resume.get_or_insert(step);
                } else {
                    check.get_or_insert(step);
                }
                continue;
            };
            if result.outcome == Outcome::NotRun {
                blocked.push((
                    i,
                    Blocker::Stopped(
                        result
                            .reason
                            .clone()
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or_else(|| {
                                "Verifier did not run. Check the environment before retrying."
                                    .into()
                            }),
                    ),
                ));
                continue;
            }
            if let Some((attempt, seq, _)) = pending {
                resume.get_or_insert(Step::Settle {
                    criterion: i,
                    attempt: attempt.into(),
                    seq,
                });
                continue;
            }
            if result.outcome == Outcome::Failed {
                if let Some((_, ledger, count)) = &saved {
                    if ledger.terminal().is_some() || index >= *count {
                        let intervention = "Reconcile changed evidence with the previous repair.";
                        blocked.push((
                            i,
                            Blocker::RepairStopped {
                                ledger: ledger.clone(),
                                intervention,
                            },
                        ));
                        continue;
                    }
                }
            }
            let mut decision = None;
            if let Some(key) = &condition.decision {
                let ticket = decisions::resolve(&tx, &live, key.clone(), None)?;
                match &ticket.answer {
                    None => {
                        blocked.push((i, Blocker::Decision(ticket)));
                        continue;
                    }
                    Some(Answer::Declined) => {
                        blocked.push((i, Blocker::Declined(ticket)));
                        continue;
                    }
                    Some(Answer::Choice(_)) => decision = Some(ticket),
                }
            }
            if result.outcome == Outcome::Passed {
                continue;
            }
            write.get_or_insert(match saved {
                None => Step::OpenRepair { criterion: i },
                Some((seq, _, _)) => Step::Patch {
                    criterion: i,
                    seq,
                    decision,
                },
            });
        }
        tx.commit()?;
        // A single context cannot be mutated while a writer or verifier owns
        // its candidate. Other independent read-only checks remain eligible.
        let next = resume
            .or(check)
            .or(if pinned { None } else { write })
            .or_else(|| blocked.is_empty().then_some(Step::LocalReview));
        Ok(Plan { next, blocked })
    }
}
