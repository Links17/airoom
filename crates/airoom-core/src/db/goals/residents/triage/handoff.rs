use super::*;
use effects::{Claim, Destination, Grant, Intent};

impl Incident {
    /// Only the following fixed fields are eligible for the public body.
    /// No source text, ref, digest, person, channel or Link is interpolated.
    pub fn public_summary(&self) -> String {
        format!(
            "Incident priority {:?}. Reproduce and verify the affected release.",
            self.priority
        )
    }

    /// Owner messages stay on an independently authorized internal channel.
    pub fn approved_text(&self, target: Destination) -> Result<String> {
        match target {
            Destination::Tracker(_) if self.action == Action::Assign && !self.ticket => {
                Ok(self.public_summary())
            }
            Destination::Channel(_)
                if matches!(self.action, Action::Assign | Action::ReuseTicket) && !self.message =>
            {
                let owner = self.owner.ok_or_else(|| invalid("missing owner"))?;
                Ok(format!(
                    "Owner {owner}. Incident {}. Confirm by {} UTC ms. {}",
                    self.id,
                    self.due_ms,
                    self.public_summary()
                ))
            }
            _ => Err(invalid("review existing work before requesting an action")),
        }
    }

    pub fn intent(&self, target: Destination) -> Result<Intent<'_>> {
        let text = self.approved_text(target)?;
        Ok(Intent {
            report: &self.anchor,
            target,
            digest: Sha256::digest(text.as_bytes()).into(),
        })
    }
}

impl WorkspaceDb {
    /// A draft is never permission. Recompute the brief and bind the exact
    /// approved outbound intent to its original operation before returning.
    pub fn claim_triage_action(
        &self,
        brief: &Brief<'_>,
        expected: &Incident,
        now: i64,
        target: Destination,
        grant: Option<&Grant<'_>>,
    ) -> Result<Claim> {
        let mut db = self.goals_mutex()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        self.require_intake_host(&tx)?;
        if brief.resident.mission.handoff != super::super::Handoff::Engineering {
            return Err(invalid("triage binding has no engineering handoff"));
        }
        let live = brief.preview(&tx, now)?;
        if !live.incidents.contains(expected) {
            return Err(invalid("triage preview changed"));
        }
        let intent = expected.intent(target)?;
        let access = brief
            .reports
            .iter()
            .find(|r| r.report == expected.anchor)
            .ok_or_else(|| invalid("triage anchor missing"))?
            .access;
        if matches!(target,Destination::Channel(_)) && tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM goal_report_effects WHERE report=?1 AND kind='ticket' AND object IS NULL)",
            [&expected.anchor],|r|r.get::<_,bool>(0))? {
            return Err(invalid("reconcile pending tracker response first"));
        }
        let result = effects::claim_in(&tx, access, intent, grant)?;
        if let Claim::Execute(op) = result {
            tx.execute(
                "INSERT INTO triage_anchors(incident,report) VALUES(?1,?2)
                ON CONFLICT(incident) DO NOTHING",
                params![expected.id, expected.anchor],
            )?;
            // The ticket and the later message share one anchor. A no-op
            // insert is valid only if the exact mapping already exists.
            let anchored: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM triage_anchors WHERE incident=?1 AND report=?2)",
                params![expected.id, expected.anchor],
                |row| row.get(0),
            )?;
            if !anchored {
                return Err(invalid("triage anchor was not recorded"));
            }
            if matches!(target, Destination::Channel(_)) {
                let person = expected.owner.ok_or_else(|| invalid("missing owner"))?;
                let issued = tx.execute(
                    "INSERT INTO triage_handoffs(incident,operation,owner,issued,due,escalation)
                    VALUES(?1,?2,?3,?4,?5,?6)",
                    params![
                        expected.id,
                        op.to_string(),
                        person.to_string(),
                        now,
                        expected.due_ms,
                        brief.escalation.to_string()
                    ],
                )?;
                if issued != 1 {
                    return Err(invalid("triage handoff was not recorded"));
                }
            }
        }
        tx.commit()?;
        Ok(result)
    }

    /// The host authenticates the selected engineering resident separately
    /// from the provider receipt. Recording delivery is not a human reply.
    pub fn acknowledge_triage(
        &self,
        owner: Uuid,
        operation: Uuid,
        object: Uuid,
        now: i64,
    ) -> Result<bool> {
        let mut db = self.goals_mutex()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        self.require_intake_host(&tx)?;
        let current = store::latest(&tx, owner)?;
        if current.mission.role != Role::Engineering
            || !current.enabled
            || current.expires_ms.is_some_and(|t| now >= t)
        {
            return Err(invalid("inactive triage recipient"));
        }
        let changed = tx.execute(
            "UPDATE triage_handoffs SET acknowledged=?1
            WHERE owner=?2 AND operation=?3 AND issued<=?1 AND acknowledged IS NULL AND EXISTS(
            SELECT 1 FROM goal_report_effects WHERE operation=?3 AND kind='message' AND object=?4)",
            params![
                now,
                owner.to_string(),
                operation.to_string(),
                object.to_string()
            ],
        )?;
        tx.commit()?;
        Ok(changed == 1)
    }
}
