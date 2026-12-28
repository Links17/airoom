//! Disabled-by-default hourly release inspection on a trusted local ref.
//! No fetch, background model call, issue mutation or delivery authority.
mod range;
mod record;
use super::{store, Editor, Handoff, Role, WorkspaceDb};
use crate::{
    db::goals::{
        verification::{Check, ResultRecord},
        Outcome,
    },
    error::{AiRoomError, Result},
};
pub use range::Group;
use rusqlite::{params, Connection, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::{Path, PathBuf},
};
use uuid::Uuid;

const HOUR: i64 = 3_600_000;
fn invalid(reason: &str) -> AiRoomError {
    AiRoomError::InvalidInput(reason.into())
}
fn next_hour(now: i64) -> Result<i64> {
    now.div_euclid(HOUR)
        .checked_add(1)
        .and_then(|v| v.checked_mul(HOUR))
        .ok_or_else(|| invalid("hour out of range"))
}
pub(super) fn migrate(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS release_quality(
        id TEXT PRIMARY KEY NOT NULL,repo TEXT NOT NULL,branch TEXT NOT NULL,state TEXT NOT NULL,
        UNIQUE(repo,branch));",
    )?;
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
pub enum Surface {
    Desktop,
    Mobile,
    ClaudeCode,
    Codex,
}
pub const ALL: [Surface; 4] = [
    Surface::Desktop,
    Surface::Mobile,
    Surface::ClaudeCode,
    Surface::Codex,
];

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Rule {
    pub check: Check,
    /// Display only. The runner and definition bytes come from the host.
    pub command: String,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Checklist {
    pub version: u64,
    pub owner: Uuid,
    pub rules: BTreeMap<Surface, Rule>,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Incident {
    pub id: Uuid,
    pub surface: Surface,
    pub failed: Vec<String>,
    pub resolved: Option<String>,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LocalHandoff {
    pub owner: Uuid,
    pub incident: Incident,
    pub command: String,
    pub evidence: Report,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub surface: Surface,
    pub batch: Uuid,
    pub result: ResultRecord,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Rebaseline {
    pub actor: Uuid,
    pub reason: String,
    pub previous: String,
    pub abandoned: VecDeque<Group>,
    pub baseline: String,
    pub at_ms: i64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Track {
    pub id: Uuid,
    pub binding: Uuid,
    pub binding_version: i64,
    pub enabled: bool,
    pub repo: PathBuf,
    pub branch: String,
    pub checklist: Checklist,
    pub due_ms: i64,
    pub inspected: String,
    pub rewrites: Vec<Rebaseline>,
    report_start: usize,
    pub passing: Option<String>,
    pub queue: VecDeque<Group>,
    pub history: Vec<Group>,
    pub reports: Vec<Report>,
    /// Local records only. External tracker and notification adapters are disabled.
    pub incidents: Vec<Incident>,
    pub version: u64,
}
impl Track {
    fn active(&self, db: &Connection, now: i64) -> Result<()> {
        let b = store::latest(db, self.binding)?;
        if b.version != self.binding_version
            || b.mission.role != Role::ReleaseQuality
            || b.mission.handoff != Handoff::Verification
            || !b.enabled
            || b.expires_ms.is_some_and(|t| now >= t)
        {
            return Err(invalid("quality reviewer inactive or changed"));
        }
        Ok(())
    }
    fn selected(&self) -> BTreeSet<Surface> {
        self.queue
            .front()
            .map(|g| g.surfaces.clone())
            .unwrap_or_default()
    }
    fn include_open(&mut self) {
        if let Some(g) = self.queue.front_mut() {
            g.surfaces.extend(
                self.incidents
                    .iter()
                    .filter(|i| i.resolved.is_none())
                    .map(|i| i.surface),
            );
        }
    }
    /// Freeze these definitions as one technical verification plan. Prior
    /// results on the same integrated revision survive an interrupted batch.
    pub fn checks(&self) -> Vec<Check> {
        if !self.enabled {
            return vec![];
        }
        self.selected()
            .into_iter()
            .enumerate()
            .map(|(criterion, s)| {
                let mut c = self.checklist.rules[&s].check.clone();
                c.criterion = criterion;
                c
            })
            .collect()
    }
    pub fn pending(&self) -> BTreeSet<Surface> {
        if !self.enabled {
            return BTreeSet::new();
        }
        let Some(g) = self.queue.front() else {
            return BTreeSet::new();
        };
        let mut remaining = g.surfaces.clone();
        for report in self.reports[self.report_start..]
            .iter()
            .rev()
            .take_while(|r| r.result.evidence.candidate_sha == g.sha)
        {
            if report.result.evidence.outcome != Outcome::NotRun {
                remaining.remove(&report.surface);
            }
        }
        remaining
    }
}
fn load(db: &Connection, id: Uuid) -> Result<Track> {
    let json: String = db.query_row(
        "SELECT state FROM release_quality WHERE id=?1",
        [id.to_string()],
        |r| r.get(0),
    )?;
    Ok(serde_json::from_str(&json)?)
}
fn save(db: &Connection, s: &mut Track) -> Result<()> {
    s.version = s
        .version
        .checked_add(1)
        .ok_or_else(|| invalid("quality version exhausted"))?;
    db.execute(
        "INSERT INTO release_quality(id,repo,branch,state) VALUES(?1,?2,?3,?4)
        ON CONFLICT(id) DO UPDATE SET state=excluded.state",
        params![
            s.id.to_string(),
            s.repo
                .to_str()
                .ok_or_else(|| invalid("UTF-8 repository path required"))?,
            s.branch,
            serde_json::to_string(s)?
        ],
    )?;
    Ok(())
}
impl WorkspaceDb {
    pub fn quality_track(&self, id: Uuid) -> Result<Track> {
        let db = self.goals_mutex()?;
        load(&db, id)
    }

    /// Start from the observed branch tip. Enrollment never credits a pass.
    pub fn enroll_quality(
        &self,
        editor: &Editor,
        binding: Uuid,
        repo: &Path,
        branch: &str,
        checklist: Checklist,
        now: i64,
    ) -> Result<Track> {
        store::ensure_editor(editor)?;
        if checklist.version == 0
            || checklist.owner.is_nil()
            || checklist.rules.len() != 4
            || checklist
                .rules
                .values()
                .map(|r| &r.check.name)
                .collect::<BTreeSet<_>>()
                .len()
                != 4
            || checklist.rules.values().any(|r| {
                r.command.trim().is_empty()
                    || r.command.len() > 512
                    || r.command.chars().any(char::is_control)
            })
        {
            return Err(invalid(
                "need four named checks, commands and a responsible owner",
            ));
        }
        let definitions: Vec<_> = ALL
            .into_iter()
            .map(|surface| checklist.rules[&surface].check.clone())
            .collect();
        crate::db::goals::verification::validate_checks(&definitions, 4)?;
        let repo = repo.canonicalize()?;
        let inspected = range::head(&repo, branch)?;
        let mut db = self.goals_mutex()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        engineering(&tx, checklist.owner, now)?;
        let binding_version = store::latest(&tx, binding)?.version;
        let mut track = Track {
            id: Uuid::new_v4(),
            binding,
            binding_version,
            repo,
            branch: branch.into(),
            enabled: false,
            checklist,
            inspected,
            rewrites: vec![],
            report_start: 0,
            passing: None,
            due_ms: next_hour(now)?,
            version: 0,
            queue: VecDeque::new(),
            history: vec![],
            reports: vec![],
            incidents: vec![],
        };
        track.active(&tx, now)?;
        save(&tx, &mut track)?;
        tx.commit()?;
        Ok(track)
    }

    pub fn enable_quality(
        &self,
        editor: &Editor,
        expected: &Track,
        enabled: bool,
        now: i64,
    ) -> Result<Track> {
        store::ensure_editor(editor)?;
        let mut db = self.goals_mutex()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut track = load(&tx, expected.id)?;
        if &track != expected {
            return Err(invalid("quality schedule changed"));
        }
        if enabled {
            track.binding_version = store::latest(&tx, track.binding)?.version;
            track.active(&tx, now)?
        }
        track.enabled = enabled;
        save(&tx, &mut track)?;
        tx.commit()?;
        Ok(track)
    }

    /// An editor must pause the watch and identify a full new baseline on
    /// the current first-parent chain. Preserve prior evidence and open incidents.
    pub fn reconcile_quality(
        &self,
        editor: &Editor,
        expected: &Track,
        baseline: &str,
        reason: &str,
        now: i64,
    ) -> Result<Track> {
        store::ensure_editor(editor)?;
        if expected.enabled
            || reason.trim().is_empty()
            || reason.len() > 512
            || reason.chars().any(char::is_control)
            || !matches!(baseline.len(), 40 | 64)
            || !baseline.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(invalid("pause and provide an explicit baseline and reason"));
        }
        let mut db = self.goals_mutex()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut s = load(&tx, expected.id)?;
        if &s != expected {
            return Err(invalid("stale branch reconciliation"));
        }
        let tip = range::head(&s.repo, &s.branch)?;
        let ancestry =
            crate::db::goals::worktrees::git(&s.repo, ["rev-list", "--first-parent", &tip])?;
        let old = s.queue.back().map_or(s.inspected.as_str(), |g| &g.sha);
        if ancestry.lines().any(|sha| sha == old) || !ancestry.lines().any(|sha| sha == baseline) {
            return Err(invalid("branch still current or new baseline unrelated"));
        }
        s.rewrites.push(Rebaseline {
            actor: editor.actor,
            reason: reason.into(),
            previous: s.inspected.clone(),
            abandoned: std::mem::take(&mut s.queue),
            baseline: baseline.into(),
            at_ms: now,
        });
        s.report_start = s.reports.len();
        s.passing = None;
        s.inspected = baseline.into();
        s.due_ms = now;
        save(&tx, &mut s)?;
        tx.commit()?;
        Ok(s)
    }

    /// Called by the trusted timer. Resolve a pinned range outside the write
    /// transaction, then compare-and-swap. Two overlapping ticks cannot append it twice.
    pub fn tick_quality(&self, id: Uuid, now: i64) -> Result<Track> {
        let mut s = self.quality_track(id)?;
        if !s.enabled || now < s.due_ms {
            return Ok(s);
        }
        let tip = range::head(&s.repo, &s.branch)?;
        let last = s.queue.back().map_or(s.inspected.as_str(), |g| &g.sha);
        let groups = range::groups(&s.repo, last, &tip)?;
        let mut db = self.goals_mutex()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if load(&tx, id)? != s {
            return Err(invalid("quality cursor changed"));
        }
        s.active(&tx, now)?;
        if range::head(&s.repo, &s.branch)? != tip {
            return Err(invalid("integration ref moved during scan"));
        }
        s.queue.extend(groups);
        s.include_open();
        s.due_ms = next_hour(now)?;
        save(&tx, &mut s)?;
        tx.commit()?;
        Ok(s)
    }
}

fn engineering(db: &Connection, owner: Uuid, now: i64) -> Result<()> {
    let b = store::latest(db, owner)?;
    if b.mission.role != Role::Engineering
        || b.mission.handoff != Handoff::Engineering
        || !b.enabled
        || b.expires_ms.is_some_and(|end| now >= end)
    {
        return Err(invalid(
            "quality incident needs an active engineering owner",
        ));
    }
    Ok(())
}
impl WorkspaceDb {
    /// Authenticated engineering inbox. A read creates no external action,
    /// implementation grant or duplicate message. Closed incidents leave the inbox.
    pub fn quality_handoffs(&self, id: Uuid, owner: Uuid, now: i64) -> Result<Vec<LocalHandoff>> {
        let mut db = self.goals_mutex()?;
        let tx = db.transaction()?;
        let s = load(&tx, id)?;
        if owner != s.checklist.owner {
            return Err(invalid("wrong incident owner"));
        }
        engineering(&tx, owner, now)?;
        s.incidents
            .iter()
            .filter(|i| i.resolved.is_none())
            .map(|i| {
                let report = s
                    .reports
                    .iter()
                    .rev()
                    .find(|r| {
                        r.surface == i.surface
                            && r.result.evidence.outcome == Outcome::Failed
                            && Some(&r.result.evidence.candidate_sha) == i.failed.last()
                    })
                    .ok_or_else(|| invalid("missing incident evidence"))?;
                Ok(LocalHandoff {
                    owner,
                    incident: i.clone(),
                    command: s.checklist.rules[&i.surface].command.clone(),
                    evidence: report.clone(),
                })
            })
            .collect()
    }
}
