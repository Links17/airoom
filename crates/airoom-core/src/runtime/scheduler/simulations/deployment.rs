use super::{Observation, Status, Uuid};

#[derive(Default)]
pub struct Deployment {
    pub drop_reply: bool,
    /// Identity from the simulated provider's independent operation log.
    pub observed_ticket: Option<Uuid>,
    pub observed_revision: Option<String>,
    pub healthy: bool,
    pub rollback_eligible: bool,
    pub launches: usize,
}
impl Deployment {
    pub(super) fn observe(
        &mut self,
        first: bool,
        ticket: Uuid,
        expected: &str,
    ) -> (Observation, Status) {
        self.launches += usize::from(first);
        if first {
            self.observed_ticket = Some(ticket);
        }
        if self.observed_ticket != Some(ticket) || (first && self.drop_reply) {
            return (Observation::Lost, Status::Pending);
        }
        let Some(revision) = &self.observed_revision else {
            return (Observation::Lost, Status::Pending);
        };
        let observed = Observation::Deployment {
            ticket,
            revision: revision.clone(),
            healthy: self.healthy,
            rollback_eligible: self.rollback_eligible,
        };
        let status = if revision != expected {
            Status::RevisionMismatch
        } else if !self.healthy {
            Status::Unhealthy
        } else if !self.rollback_eligible {
            Status::RollbackUnavailable
        } else {
            Status::SimulatedPass
        };
        (observed, status)
    }
}
