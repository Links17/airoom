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
    pub fn matches(&self) -> bool {
        self.desktop.mismatch.is_none() && self.mobile.mismatch.is_none()
    }
}
fn saved(db: &Connection, id: Uuid) -> Result<Option<VisualReport>> {
    let row: Option<String> = db
        .query_row(
            "SELECT report FROM goal_visual_reports WHERE batch=?1",
            [id.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    row.map(|s| Ok(serde_json::from_str(&s)?)).transpose()
}

impl WorkspaceDb {
    /// Authenticate the UX actor and retain both captures before calling.
    /// A changed verdict requires a fresh verification batch.
    pub fn record_visual(&self, b: &Batch, actor: Uuid, report: &VisualReport) -> Result<()> {
        let mut db = self.goals_mutex()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        ledger::require(&tx, b)?;
        let (id, rev) = b.plan().goal();
        let goal = load_snapshot(&tx, id, None)?;
        supervision::running(&tx, id, rev)?;
        let (trace,owner):(String,String)=tx.query_row("SELECT trace,binding_id FROM resident_writers WHERE goal_id=?1 AND revision=?2 AND candidate=?3",params![id,rev,report.candidate],|r|Ok((r.get(0)?,r.get(1)?)))?;
        let r = writer(&tx, &goal, &trace)?.ok_or_else(|| invalid("not a design writer"))?;
        if actor != r.resident
            || actor.to_string() == owner
            || !r.visible
            || report.review != r
            || report.batch != b.id()
            || report.candidate != b.plan().candidate().sha
            || !report.desktop.valid()
            || !report.mobile.valid()
            || report.desktop.width < 1024
            || !(240..=600).contains(&report.mobile.width)
            || report.desktop.screenshot == report.mobile.screenshot
        {
            return Err(invalid(
                "wrong UX reviewer, candidate, selection or captures",
            ));
        }
        if let Some(prior) = saved(&tx, b.id())? {
            if &prior != report {
                return Err(invalid("visual report already recorded"));
            }
            return Ok(());
        }
        tx.execute(
            "INSERT INTO goal_visual_reports(batch,trace,report) VALUES(?1,?2,?3)",
            params![b.id().to_string(), trace, serde_json::to_string(report)?],
        )?;
        tx.commit()?;
        Ok(())
    }
    pub fn visual_report(&self, batch: Uuid) -> Result<Option<VisualReport>> {
        let db = self.goals_mutex()?;
        saved(&db, batch)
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
    let report = saved(db, b.id())?.ok_or_else(|| invalid("missing independent UX evidence"))?;
    if report.review != r || report.candidate != b.plan().candidate().sha {
        return Err(invalid("stale UX report"));
    }
    Ok((!report.matches()).then_some(r.criterion))
}
