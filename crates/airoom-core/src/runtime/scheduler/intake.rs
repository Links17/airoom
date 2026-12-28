//! Serialize platform changes with admission. No operation mutates the
//! scheduler ledger, so a crash can only leave the workspace transaction.
use super::*;
use crate::db::goals::intake::{
    ownership::{Assignment, Match, Route, TransferGrant, Transition},
    ShadowAccess,
};

fn unreserved(db: &Connection, workspace: &str, goal: &str) -> Result<()> {
    if ledger::entries(db)?.iter().any(|e| {
        e.job.workspace == workspace && e.job.goal == goal && matches!(e.state, State::Held { .. })
    }) {
        return Err(invalid(
            "settle outstanding reservations before changing ownership",
        ));
    }
    Ok(())
}
impl Scheduler<'_> {
    pub fn assign_report(
        &mut self,
        workspace: &str,
        host: &WorkspaceDb,
        access: &ShadowAccess<'_>,
        grant: Assignment<'_>,
    ) -> Result<Route> {
        check_host(self.runtime, workspace, host)?;
        let guard = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Match::Existing(goal) = &grant.target {
            unreserved(&guard, workspace, &goal.id)?;
        }
        host.attach_report(access, grant)
    }

    pub fn change_platform(
        &mut self,
        workspace: &str,
        host: &WorkspaceDb,
        grant: TransferGrant<'_>,
        expected: &Route,
        action: Transition,
    ) -> Result<Route> {
        check_host(self.runtime, workspace, host)?;
        let guard = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        unreserved(&guard, workspace, &expected.goal)?;
        host.transition_platform(grant, expected, action)
    }
}
