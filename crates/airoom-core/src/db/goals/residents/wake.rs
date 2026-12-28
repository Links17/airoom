//! Engineering intake from a trusted, local synthetic source. The host
//! supplies assignment eligibility and a preapproved local goal specification.
//! Neither source text nor a schedule grants permission to run a model.
mod intake;
mod queue;
mod report;
use super::{store, Binding, Editor, Handoff, Role, WorkspaceDb};
use crate::{
    db::goals::{
        authority::{self, Stamp},
        GoalSpec,
    },
    error::{AiRoomError, Result},
};
pub use intake::{Access, Assignment, Page, Scan};
pub(super) use queue::claim;
pub use queue::Pending;
pub use report::AssignedReport;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const CADENCE_MS: i64 = 15 * 60 * 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Trigger {
    Scheduled,
    Manual(Uuid),
    Event(Uuid),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceFailure {
    Offline,
    Unavailable,
    Unauthorized,
    RateLimited,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastRun {
    pub at_ms: i64,
    pub trigger: Trigger,
    pub created: usize,
    pub updated: usize,
    pub failure: Option<SourceFailure>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Schedule {
    pub binding: Uuid,
    pub binding_version: i64,
    pub source: String,
    pub enabled: bool,
    /// The host supplies the current offset for local display. Calendar
    /// changes never move a fixed-interval UTC deadline.
    pub offset_minutes: i32,
    pub due_ms: i64,
    pub cursor: i64,
    pub version: i64,
    pub last: Option<LastRun>,
}
impl Schedule {
    pub fn next_wake_ms(&self) -> Option<i64> {
        self.enabled.then_some(self.due_ms)
    }
}
fn next_deadline(due: i64, now: i64) -> Option<i64> {
    if now < due {
        return Some(due);
    }
    let step = i128::from(CADENCE_MS);
    let intervals = (i128::from(now) - i128::from(due)) / step + 1;
    i64::try_from(i128::from(due) + intervals * step).ok()
}
fn invalid(msg: &str) -> AiRoomError {
    AiRoomError::InvalidInput(msg.into())
}
fn key(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
}
fn inc(v: i64) -> Result<i64> {
    v.checked_add(1)
        .ok_or_else(|| invalid("schedule version exhausted"))
}

pub(super) fn migrate(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS resident_schedules(
        binding TEXT PRIMARY KEY NOT NULL, state TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS resident_wake_keys(
        binding TEXT NOT NULL REFERENCES resident_schedules(binding),
        id TEXT NOT NULL,PRIMARY KEY(binding,id));
    CREATE TABLE IF NOT EXISTS resident_assignments(
        source TEXT NOT NULL, item TEXT NOT NULL,
        owner TEXT NOT NULL REFERENCES resident_schedules(binding),
        goal TEXT NOT NULL UNIQUE REFERENCES goals(id),
        first_seen INTEGER NOT NULL, latest INTEGER NOT NULL, fingerprint TEXT NOT NULL,
        eligible INTEGER NOT NULL DEFAULT 1 CHECK(eligible IN (0,1)),
        acknowledged INTEGER NOT NULL,PRIMARY KEY(source,item));
    CREATE INDEX IF NOT EXISTS resident_assignments_owner ON resident_assignments(owner,goal);",
    )?;
    Ok(())
}
pub(super) fn require_host(db: &Connection, stamp: Stamp) -> Result<()> {
    if authority::status(db)? != authority::Status::Active(stamp) {
        return Err(invalid("wake requires the live execution host"));
    }
    Ok(())
}
fn load(db: &Connection, id: Uuid) -> Result<Option<Schedule>> {
    let row: Option<String> = db
        .query_row(
            "SELECT state FROM resident_schedules WHERE binding=?1",
            [id.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    row.map(|s| Ok(serde_json::from_str(&s)?)).transpose()
}
fn save(db: &Connection, s: &Schedule) -> Result<()> {
    db.execute(
        "INSERT INTO resident_schedules(binding,state) VALUES(?1,?2)
        ON CONFLICT(binding) DO UPDATE SET state=excluded.state",
        params![s.binding.to_string(), serde_json::to_string(s)?],
    )?;
    Ok(())
}
fn enabled(db: &Connection, s: &Schedule, now: i64) -> Result<bool> {
    let b = store::latest(db, s.binding)?;
    Ok(s.enabled
        && b.version == s.binding_version
        && b.enabled
        && b.mission.role == Role::Engineering
        && b.mission.handoff == Handoff::Engineering
        && b.expires_ms.is_none_or(|expiry| now < expiry))
}

fn ready(db: &Connection, expected: &Schedule, now: i64, trigger: Trigger) -> Result<bool> {
    let s = load(db, expected.binding)?.ok_or_else(|| invalid("missing schedule"))?;
    if &s != expected || !enabled(db, &s, now)? || s.last.as_ref().is_some_and(|r| now < r.at_ms) {
        return Ok(false);
    }
    match trigger {
        Trigger::Scheduled => Ok(now >= s.due_ms),
        Trigger::Manual(id) | Trigger::Event(id) => {
            if id.is_nil() {
                return Err(invalid("missing trigger identity"));
            }
            Ok(!db.query_row(
                "SELECT EXISTS(SELECT 1 FROM resident_wake_keys WHERE binding=?1 AND id=?2)",
                params![s.binding.to_string(), id.to_string()],
                |r| r.get::<_, bool>(0),
            )?)
        }
    }
}

impl WorkspaceDb {
    pub(crate) fn can_scan(
        &self,
        stamp: Stamp,
        expected: &Schedule,
        now: i64,
        trigger: Trigger,
    ) -> Result<bool> {
        let mut db = self.goals_mutex()?;
        let tx = db.transaction()?;
        require_host(&tx, stamp)?;
        ready(&tx, expected, now, trigger)
    }

    pub fn resident_schedule(&self, id: Uuid) -> Result<Option<Schedule>> {
        let db = self.goals_mutex()?;
        load(&db, id)
    }
    /// An editor may pause, resume or refresh the same binding. Preserve
    /// the original source, cadence anchor and cursor on reconfiguration.
    pub fn configure_engineering_wake(
        &self,
        editor: &Editor,
        binding: &Binding,
        expected: Option<i64>,
        source: &str,
        now_ms: i64,
        offset_minutes: i32,
        enable: bool,
    ) -> Result<Schedule> {
        store::ensure_editor(editor)?;
        if !key(source) || !(-840..=840).contains(&offset_minutes) {
            return Err(invalid("invalid source or UTC offset"));
        }
        let mut db = self.goals_mutex()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if store::latest(&tx, binding.id)? != *binding
            || binding.mission.role != Role::Engineering
            || binding.mission.handoff != Handoff::Engineering
        {
            return Err(invalid("expected current engineering binding"));
        }
        let old = load(&tx, binding.id)?;
        if old.as_ref().map(|s| s.version) != expected
            || old.as_ref().is_some_and(|s| s.source != source)
        {
            return Err(invalid("schedule or source changed"));
        }
        let mut state = old.unwrap_or_else(|| Schedule {
            binding: binding.id,
            binding_version: binding.version,
            source: source.into(),
            enabled: false,
            offset_minutes,
            due_ms: now_ms,
            cursor: 0,
            version: 0,
            last: None,
        });
        state.binding_version = binding.version;
        state.enabled = enable;
        state.offset_minutes = offset_minutes;
        state.version = inc(state.version)?;
        if enable && !enabled(&tx, &state, now_ms)? {
            return Err(invalid("binding is disabled or expired"));
        }
        save(&tx, &state)?;
        tx.commit()?;
        Ok(state)
    }

    pub(crate) fn commit_wake(
        &self,
        stamp: Stamp,
        expected: &Schedule,
        now: i64,
        trigger: Trigger,
        scan: Scan,
    ) -> Result<Option<LastRun>> {
        let mut db = self.goals_mutex()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_host(&tx, stamp)?;
        if !ready(&tx, expected, now, trigger)? {
            return Ok(None);
        }
        let mut s = expected.clone();
        if let Trigger::Manual(id) | Trigger::Event(id) = trigger {
            tx.execute(
                "INSERT INTO resident_wake_keys(binding,id) VALUES(?1,?2)",
                params![s.binding.to_string(), id.to_string()],
            )?;
        }
        let mut run = LastRun {
            at_ms: now,
            trigger,
            created: 0,
            updated: 0,
            failure: None,
        };
        match scan {
            Scan::Report(approved) => report::record(&tx, &mut s, approved, &mut run)?,
            Scan::Failed(code) => run.failure = Some(code),
            Scan::Page(page) => intake::ingest(&tx, &mut s, page, &mut run)?,
        }
        s.due_ms = next_deadline(s.due_ms, now).ok_or_else(|| invalid("wake clock overflow"))?;
        s.version = inc(s.version)?;
        s.last = Some(run.clone());
        save(&tx, &s)?;
        tx.commit()?;
        Ok(Some(run))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{FixedOffset, TimeZone};

    fn local_ms(hour: u32, minute: u32, offset: i32) -> i64 {
        FixedOffset::east_opt(offset * 3600)
            .unwrap()
            .with_ymd_and_hms(2031, 11, 2, hour, minute, 0)
            .single()
            .unwrap()
            .timestamp_millis()
    }

    #[test]
    fn repeated_hour_and_offset_change_keep_the_utc_anchor() {
        let first = local_ms(1, 30, -6);
        let second = local_ms(1, 30, -7);
        assert_eq!(second - first, 4 * CADENCE_MS);
        assert_eq!(next_deadline(first, first - 1), Some(first));
        assert_eq!(next_deadline(first, first), Some(first + CADENCE_MS));
        assert_eq!(next_deadline(first, second + 1), Some(second + CADENCE_MS));
        let moved = local_ms(12, 15, 0);
        assert_eq!(next_deadline(first, moved), Some(moved + CADENCE_MS));
        assert_eq!(next_deadline(i64::MIN, i64::MAX), None);
        assert_eq!(next_deadline(i64::MAX, i64::MAX), None);
    }
}
