//! Local morning triage. The only scheduling side effect is a daily marker.
//! Preparing a report cannot claim a writer or perform an outbound action.
mod clock;
mod group;
mod handoff;
mod rank;
#[cfg(test)]
mod tests;
use super::{store, Binding, Role, WorkspaceDb};
use crate::{
    db::goals::{
        intake::{self, feed::Failure, ShadowAccess},
        recovery::effects,
    },
    error::{AiRoomError, Result},
};
pub use clock::{Morning, Window};
pub use group::{Action, Incident};
pub use rank::{Assessment, Missing, Priority, Rubric, Signals};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

fn invalid(reason: &str) -> AiRoomError {
    AiRoomError::InvalidInput(reason.into())
}

pub(super) fn migrate(db: &Connection) -> Result<()> {
    db.execute_batch("CREATE TABLE IF NOT EXISTS resident_standups(
        binding TEXT NOT NULL, scope TEXT NOT NULL, day TEXT NOT NULL, PRIMARY KEY(binding,scope,day));
        CREATE TABLE IF NOT EXISTS triage_anchors(
        incident TEXT PRIMARY KEY NOT NULL,
        report TEXT NOT NULL UNIQUE REFERENCES goal_suggestions(id));
        CREATE TABLE IF NOT EXISTS triage_handoffs(
        incident TEXT PRIMARY KEY NOT NULL REFERENCES triage_anchors(incident),
        operation TEXT UNIQUE NOT NULL REFERENCES goal_report_effects(operation),
        owner TEXT NOT NULL, escalation TEXT NOT NULL, issued INTEGER NOT NULL, due INTEGER NOT NULL, acknowledged INTEGER);")?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Source {
    GitHub,
    Feishu,
    Slack,
    Linear,
    PublicSearch,
}

/// Status supplied by trusted source adapters. Optional adapters can report
/// unavailability without sending any content to the configured provider.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceStatus {
    pub source: Source,
    pub failure: Option<Failure>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Signature {
    pub version: [u8; 32],
    pub symptom: [u8; 32],
    pub evidence: [u8; 32],
}

pub struct Input<'a> {
    pub access: &'a ShadowAccess<'a>,
    pub report: &'a str,
    pub signature: Option<Signature>,
    pub signals: Signals,
    /// Host-selected engineering binding. Never derived from a mention.
    pub owner: Option<Uuid>,
}

pub struct Brief<'a> {
    pub resident: &'a Binding,
    pub repository: &'a str,
    pub audience: Uuid,
    pub escalation: Uuid,
    pub due_ms: i64,
    pub rubric: Rubric,
    pub sources: &'a [SourceStatus],
    pub reports: &'a [Input<'a>],
}

#[derive(Debug, PartialEq, Eq)]
pub struct Preview {
    pub sources: Vec<SourceStatus>,
    pub incidents: Vec<Incident>,
}

impl Preview {
    /// Earliest unresolved handoff deadline in this snapshot. Rebuild the
    /// preview on receipt, ownership change, source recovery or timer expiry.
    pub fn next_handoff_ms(&self) -> Option<i64> {
        self.incidents
            .iter()
            .filter(|i| matches!(i.action, Action::ReconcileMessage | Action::AwaitOwner))
            .map(|i| i.due_ms)
            .min()
    }
}

impl Brief<'_> {
    fn scope(&self) -> String {
        format!(
            "{:x}",
            Sha256::digest(format!(
                "{}:{}",
                self.audience,
                self.repository.to_ascii_lowercase()
            ))
        )
    }
    fn preview(&self, db: &Connection, now: i64) -> Result<Preview> {
        let b = self.resident;
        if store::latest(db, b.id)? != *b
            || b.mission.role != Role::Triage
            || !b.enabled
            || b.expires_ms.is_some_and(|t| now >= t)
            || self.audience.is_nil()
            || self.escalation.is_nil()
            || !self.rubric.valid()
            || self.reports.len() > 256
            || self.repository.is_empty()
            || self.sources.is_empty()
            || self.sources.len() > 5
        {
            return Err(invalid("invalid triage binding or configuration"));
        }
        let mut sources = self.sources.to_vec();
        sources.sort_by_key(|s| s.source);
        if sources.windows(2).any(|p| p[0].source == p[1].source) {
            return Err(invalid("duplicate triage source"));
        }
        let incidents = group::build(db, self, now)?;
        Ok(Preview { sources, incidents })
    }
}

impl WorkspaceDb {
    /// Explicit review and recovery can run after the meeting. Read only.
    pub fn preview_triage(&self, brief: &Brief<'_>, now: i64) -> Result<Preview> {
        let mut db = self.goals_mutex()?;
        let tx = db.transaction()?;
        brief.preview(&tx, now)
    }

    /// At most one scheduled preview per local day. Reopen the preview
    /// explicitly if the result was lost. Never catch up yesterday's meeting.
    pub fn morning_triage(
        &self,
        brief: &Brief<'_>,
        schedule: Morning,
        now: i64,
    ) -> Result<Option<Preview>> {
        let Some(window) = schedule.window(now)? else {
            return Ok(None);
        };
        if !window.active {
            return Ok(None);
        }
        let mut db = self.goals_mutex()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        self.require_intake_host(&tx)?;
        if tx.execute(
            "INSERT INTO resident_standups(binding,scope,day) VALUES(?1,?2,?3)
            ON CONFLICT DO NOTHING",
            params![
                brief.resident.id.to_string(),
                brief.scope(),
                window.day.to_string()
            ],
        )? == 0
        {
            return Ok(None);
        }
        let preview = brief.preview(&tx, now)?;
        tx.commit()?;
        Ok(Some(preview))
    }
}
