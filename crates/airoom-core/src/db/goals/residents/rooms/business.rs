//! Trusted adapter for answers to ordinary business questions. UX selection,
//! external delivery, worker approval and tool permissions have separate gates.
use super::{denied, Access, TransactionBehavior, WorkspaceDb};
use crate::{
    db::goals::{
        commands,
        decisions::{Answer, DecisionKey, Kind, Ticket},
        GoalSnapshot,
    },
    error::Result,
};

/// Rebuild this grant for each answer, including retries. The adapter must
/// authenticate the original requester for this specific ticket and derive
/// current policy from the live project, never from the submitted choice.
pub struct BusinessGrant<'a> {
    pub source: &'a str,
    pub goal: &'a GoalSnapshot,
    pub ticket: &'a Ticket,
    pub current_key: &'a DecisionKey,
    pub can_decide: bool,
}

impl Access<'_> {
    /// Only the prompt ID and answer are client input. Replaying an identical
    /// answer recovers the ticket even if the prompt has left the pending list.
    pub fn answer_business(
        &self,
        grant: BusinessGrant<'_>,
        prompt_id: &str,
        answer: Answer,
    ) -> Result<Ticket> {
        let ticket = grant.ticket;
        if !grant.can_decide
            || ticket.key.kind != Kind::Business
            || grant.current_key.kind != Kind::Business
            || ticket.goal_id != grant.goal.id
            || ticket.revision != grant.goal.revision
            || commands::prompt_id(
                &ticket.goal_id,
                ticket.revision,
                ticket.key.criterion,
                &ticket.key.question,
                ticket.generation,
            )? != prompt_id
        {
            return Err(denied());
        }
        let mut db = self.workspace.goals_mutex()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        self.live_request(&tx, grant.source, &ticket.goal_id, ticket.revision)?;
        WorkspaceDb::answer_in(tx, grant.goal, grant.current_key, ticket, answer)
    }
}
