//! Trusted UX captures are independent of the engineering writer and the
//! technical runner. The host retains the original content-addressed images.
use super::{invalid, plain, writer, Review};
use crate::{
    db::goals::{
        load_snapshot, supervision,
        verification::{ledger, Batch},
        GoalSnapshot, WorkspaceDb,
    },
    error::Result,
};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Capture {
    pub width: u32,
    pub screenshot: String,
    pub interaction: String,
    /// Missing when both the layout and interaction match the selection.
    pub mismatch: Option<String>,
}
impl Capture {
    /// Compare the exact retained bytes locally. The host still attests to
    /// image provenance, viewport dimensions and interaction results.
    pub fn verify_bytes(&self, bytes: &[u8]) -> Result<()> {
        if bytes.is_empty()
            || self.screenshot != format!("artifact://sha256/{:x}", Sha256::digest(bytes))
        {
            return Err(invalid("screenshot does not match its artifact reference"));
        }
        Ok(())
    }

    fn valid(&self) -> bool {
        self.screenshot
            .strip_prefix("artifact://sha256/")
            .is_some_and(|d| {
                d.len() == 64
                    && d.bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            })
            && plain(&self.interaction)
            && self.mismatch.as_deref().is_none_or(plain)
    }
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VisualReport {
    pub batch: Uuid,
    pub candidate: String,
    pub review: Review,
    pub desktop: Capture,
    pub mobile: Capture,
}
impl VisualReport {
    fn valid_captures(&self) -> bool {
        self.desktop.valid()
            && self.mobile.valid()
            && self.desktop.width >= 1024
            && (240..=600).contains(&self.mobile.width)
            && self.desktop.screenshot != self.mobile.screenshot
    }

    pub fn matches(&self) -> bool {
        self.desktop.mismatch.is_none() && self.mobile.mismatch.is_none()
    }
}
// History is keyed by batch. Active use must additionally match the
// writer trace, which changes when a repair inherits the same review.
fn saved(db: &Connection, id: Uuid, expected_trace: Option<&str>) -> Result<Option<VisualReport>> {
    let row: Option<(String, String)> = db
        .query_row(
            "SELECT trace,report FROM goal_visual_reports WHERE batch=?1",
            [id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((trace, json)) = row else {
        return Ok(None);
    };
    let report: VisualReport = serde_json::from_str(&json)?;
    if expected_trace.is_some_and(|expected| expected != trace)
        || report.batch != id
        || !report.valid_captures()
    {
        return Err(invalid("inconsistent visual report"));
    }
    Ok(Some(report))
}

impl WorkspaceDb {
    /// Verify both retained objects before opening the write transaction.
    /// A failed check must not be retried using the metadata-only method.
    pub fn record_visual_with_artifacts(
        &self,
        b: &Batch,
        actor: Uuid,
        report: &VisualReport,
        desktop: &[u8],
        mobile: &[u8],
    ) -> Result<()> {
        report.desktop.verify_bytes(desktop)?;
        report.mobile.verify_bytes(mobile)?;
        self.record_visual(b, actor, report)
    }

    /// Authenticate the UX actor and retain both captures before calling.
    /// A changed verdict requires a fresh verification batch.
    pub fn record_visual(&self, b: &Batch, actor: Uuid, report: &VisualReport) -> Result<()> {
        let mut db = self.goals_mutex()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        ledger::require(&tx, b)?;
        let (id, rev) = b.plan().goal();
        let goal = load_snapshot(&tx, id, None)?;
        supervision::running(&tx, id, rev)?;
        let (trace, owner): (String, String) = tx.query_row(
            "SELECT trace,binding_id FROM resident_writers
             WHERE goal_id=?1 AND revision=?2 AND candidate=?3",
            params![id, rev, report.candidate],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let r = writer(&tx, &goal, &trace)?.ok_or_else(|| invalid("not a design writer"))?;
        if actor != r.resident
            || actor.to_string() == owner
            || !r.visible
            || report.review != r
            || report.batch != b.id()
            || report.candidate != b.plan().candidate().sha
            || !report.valid_captures()
        {
            return Err(invalid(
                "wrong UX reviewer, candidate, selection or captures",
            ));
        }
        if let Some(prior) = saved(&tx, b.id(), Some(&trace))? {
            if &prior != report {
                return Err(invalid("visual report already recorded"));
            }
            return Ok(());
        }
        let inserted = tx.execute(
            "INSERT INTO goal_visual_reports(batch,trace,report) VALUES(?1,?2,?3)",
            params![b.id().to_string(), trace, serde_json::to_string(report)?],
        )?;
        if inserted != 1 {
            return Err(invalid("visual evidence was not recorded"));
        }
        tx.commit()?;
        Ok(())
    }
    pub fn visual_report(&self, batch: Uuid) -> Result<Option<VisualReport>> {
        let db = self.goals_mutex()?;
        saved(&db, batch, None)
    }
}

pub(in crate::db::goals) fn require_visual(
    db: &Connection,
    goal: &GoalSnapshot,
    trace: &str,
    b: &Batch,
) -> Result<Option<usize>> {
    let Some(r) = writer(db, goal, trace)?.filter(|r| r.visible) else {
        return Ok(None);
    };
    let report = saved(db, b.id(), Some(trace))?
        .ok_or_else(|| invalid("missing independent UX evidence"))?;
    if report.review != r || report.candidate != b.plan().candidate().sha {
        return Err(invalid("stale UX report"));
    }
    Ok((!report.matches()).then_some(r.criterion))
}
