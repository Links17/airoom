use super::{
    journal::{self, invalid, Claim},
    *,
};

/// Trusted host boundary. A missing response is ambiguous, never a negative
/// lookup. Implementations must inspect both refs and existing pull requests,
/// publish only the pinned commit, and use conditional writes against the exact
/// route, policy, expected head and validated integration from the operation.
pub trait GitHub {
    fn observe(&mut self, route: &Route) -> Result<Observation>;
    fn execute(&mut self, operation: &Operation) -> Result<Option<Receipt>>;
    fn lookup(&mut self, operation: &Operation) -> Result<Option<Receipt>>;
    fn finding(&mut self, _route: &Route, _pull: u64) -> Result<Option<Finding>> {
        Ok(None)
    }
}
pub struct Finding {
    pub criterion: usize,
    pub digest: String,
}
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Progress {
    Waiting(Preview),
    Reconcile(Uuid),
    AwaitObservation(Uuid),
    Queued(Uuid),
    Denied(Uuid),
    Repair(Feedback),
    Integrated(Recorded),
}
enum Step {
    Return(Progress),
    Lookup(Recorded),
    First(Operation),
}
fn state(record: Recorded) -> Option<Progress> {
    let id = record.operation.id;
    match record.result() {
        None => Some(Progress::Reconcile(id)),
        Some(ResultKind::Queued) => Some(Progress::Queued(id)),
        Some(ResultKind::Denied) => Some(Progress::Denied(id)),
        Some(ResultKind::Integrated { .. }) => Some(Progress::Integrated(record)),
        _ => None,
    }
}
fn existing(db: &rusqlite::Connection, pin: &Pin) -> Result<Option<Step>> {
    if let Some(pending) = journal::pending(db, &pin.goal)? {
        if pending.operation.pin != *pin {
            return Ok(Some(Step::Return(Progress::Reconcile(
                pending.operation.id,
            ))));
        }
        return Ok(Some(Step::Lookup(pending)));
    }
    for record in journal::history(db, &pin.goal, pin.revision)? {
        if matches!(record.result(), Some(ResultKind::Denied)) && record.operation.pin == *pin {
            return Ok(Some(Step::Return(Progress::Denied(record.operation.id))));
        }
        if matches!(record.result(), Some(ResultKind::Integrated { .. })) {
            if record.operation.pin != *pin {
                return Ok(Some(Step::Return(Progress::Waiting(Preview::Blocked(
                    "different delivery already integrated",
                )))));
            }
            return Ok(Some(Step::Return(Progress::Integrated(record))));
        }
    }
    Ok(None)
}

impl WorkspaceDb {
    /// Explicit read-only recovery after a policy change or interrupted run.
    /// Stored outcomes remain tied to the original goal revision and policy.
    pub fn reconcile_delivery(
        &self,
        goal: &str,
        operation: Uuid,
        adapter: &mut impl GitHub,
    ) -> Result<Recorded> {
        let _owner = self.execution_owner()?;
        let record = {
            let db = self.goals_mutex()?;
            journal::pending(&db, goal)?
                .filter(|r| r.operation.id == operation)
                .ok_or_else(|| invalid("missing pending operation for this goal"))?
        };
        self.lookup_delivery(record, adapter)
    }
    fn lookup_delivery(&self, r: Recorded, adapter: &mut impl GitHub) -> Result<Recorded> {
        match adapter.lookup(&r.operation)? {
            Some(receipt) if receipt.operation == r.operation.id => self.acknowledge(receipt),
            Some(_) => Err(invalid("lookup returned another operation")),
            None => Ok(r),
        }
    }

    /// Drive at most one publication, open, review request and merge. A fresh
    /// observation precedes each next action. Queue and final outcomes
    /// come only from authenticated provider receipts.
    pub fn advance_delivery(
        &self,
        b: &Batch,
        checkout: &Path,
        p: &Policy,
        adapter: &mut impl GitHub,
    ) -> Result<Progress> {
        self.advance_scoped(b, checkout, p, adapter, None)
    }

    pub(super) fn advance_scoped(
        &self,
        b: &Batch,
        checkout: &Path,
        p: &Policy,
        adapter: &mut impl GitHub,
        release: Option<Uuid>,
    ) -> Result<Progress> {
        let (id, rev) = b.plan().goal();
        for _ in 0..=4 {
            let (pin, prior) = match self.with_candidate(b, checkout, p, |db, g, r| {
                backports::require_scope(db, id, p, release)?;
                let pin = Pin::new(db, g, r, p)?;
                let prior = existing(db, &pin)?;
                Ok((pin, prior))
            })? {
                Err(stop) => return Ok(Progress::Waiting(stop)),
                Ok(pair) => pair,
            };
            if !self.scheduler_ready(id, rev)? {
                return Err(invalid("delivery host inactive"));
            }
            // Validate the route even before a read through the adapter.
            if !valid_policy(p) {
                return Err(invalid("invalid delivery route"));
            }
            let step = if let Some(prior) = prior {
                prior
            } else {
                let observation = adapter.observe(&p.route)?;
                let pull = match &observation.remote {
                    Remote::Pull { number, .. } => Some(*number),
                    _ => None,
                };
                let finding = if let (Some(n), Preview::NeedsRepair) =
                    (pull, assess("github-pr", p, &observation))
                {
                    adapter.finding(&p.route, n)?
                } else {
                    None
                };
                if !self.scheduler_ready(id, rev)? {
                    return Err(invalid("delivery host lost during lookup"));
                }
                match self.with_candidate(b, checkout, p, |db, g, r| {
                    backports::require_scope(db, id, p, release)?;
                    if Pin::new(db, g, r, p)? != pin {
                        return Err(invalid("decision changed during platform lookup"));
                    }
                    if let Some(prior) = existing(db, &pin)? {
                        return Ok(prior);
                    }
                    let intent = assess(&g.spec.delivery_boundary, p, &observation);
                    if let (Some(number), Some(f)) = (pull, finding) {
                        return Ok(Step::Return(Progress::Repair(journal::feedback(
                            db, pin, number, f,
                        )?)));
                    }
                    let Preview::Proposed(action) = intent else {
                        return Ok(Step::Return(Progress::Waiting(intent)));
                    };
                    let integration = match &observation.remote {
                        Remote::Pull { integration, .. } if action == Action::Merge => {
                            integration.clone()
                        }
                        _ => None,
                    };
                    let op = Operation {
                        id: Uuid::new_v4(),
                        pin,
                        action,
                        pull,
                        integration,
                        approval: match &observation.remote {
                            Remote::Pull { review, .. } if action == Action::Merge => {
                                Some(review.clone())
                            }
                            _ => None,
                        },
                    };
                    Ok(match journal::claim(db, op)? {
                        Claim::First(op) => Step::First(op),
                        Claim::Existing(prior) => {
                            let key = prior.operation.id;
                            Step::Return(state(prior).unwrap_or(Progress::AwaitObservation(key)))
                        }
                    })
                })? {
                    Ok(step) => step,
                    Err(stop) => return Ok(Progress::Waiting(stop)),
                }
            };
            let result = match step {
                Step::Return(progress) => return Ok(progress),
                Step::Lookup(prior) => self.lookup_delivery(prior, adapter)?,
                Step::First(operation) => {
                    let Some(receipt) = adapter.execute(&operation)? else {
                        return Ok(Progress::Reconcile(operation.id));
                    };
                    if receipt.operation != operation.id {
                        return Err(invalid("reply belongs to another operation"));
                    }
                    self.acknowledge(receipt)?
                }
            };
            if let Some(progress) = state(result) {
                return Ok(progress);
            }
        }
        Err(invalid("delivery observation limit reached"))
    }
}
