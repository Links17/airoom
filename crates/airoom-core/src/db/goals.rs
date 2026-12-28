pub mod attempts;
pub mod authority;
pub mod commands;
pub mod decisions;
pub mod intake;
pub mod leases;
pub mod plan;
pub mod progress;
pub mod recovery;
pub mod repair;
pub mod repair_store;
pub mod reports;
pub mod residents;
pub mod startup;
pub mod supervision;
pub mod verification;
pub mod worktrees;

// Optional delivery preview. No transport is initialized by this module.
pub mod delivery;

use std::sync::MutexGuard;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::WorkspaceDb;
use crate::error::{AiRoomError, Result};

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct GoalSpec {
    pub title: String,
    pub baseline_commit: String,
    pub allowed_scope: Vec<String>,
    pub delivery_boundary: String,
    pub criteria: Vec<String>,
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub enum Outcome {
    Passed,
    Failed,
    NotRun,
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct Evidence {
    pub criterion: usize,
    pub candidate_sha: String,
    pub environment: String,
    pub verifier_version: String,
    pub digest: String,
    pub artifact_ref: String,
    pub outcome: Outcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct GoalSnapshot {
    pub id: String,
    pub version: i64,
    pub revision: i64,
    pub spec: GoalSpec,
    pub rooms: Vec<String>,
    pub checks: Vec<Evidence>,
}

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    leases::migrate(conn)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS goals (
            id TEXT PRIMARY KEY,
            version INTEGER NOT NULL CHECK (version >= 1),
            revision INTEGER NOT NULL CHECK (revision >= 1)
        );
        CREATE TABLE IF NOT EXISTS goal_revisions (
            goal_id TEXT NOT NULL REFERENCES goals(id) ON DELETE CASCADE,
            revision INTEGER NOT NULL CHECK (revision >= 1),
            spec_json TEXT NOT NULL,
            PRIMARY KEY (goal_id, revision)
        );
        CREATE TABLE IF NOT EXISTS goal_rooms (
            goal_id TEXT NOT NULL REFERENCES goals(id) ON DELETE CASCADE,
            room_id TEXT NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
            PRIMARY KEY (goal_id, room_id)
        );
        CREATE INDEX IF NOT EXISTS idx_goal_rooms_room ON goal_rooms(room_id);
        CREATE TABLE IF NOT EXISTS goal_checks (
            goal_id TEXT NOT NULL,
            revision INTEGER NOT NULL,
            seq INTEGER NOT NULL CHECK (seq >= 1),
            evidence_json TEXT NOT NULL,
            PRIMARY KEY (goal_id, revision, seq),
            FOREIGN KEY (goal_id, revision)
                REFERENCES goal_revisions(goal_id, revision) ON DELETE CASCADE
        );",
    )?;
    decisions::migrate(conn)?;
    repair_store::migrate(conn)?;
    attempts::migrate(conn)?;
    residents::migrate(conn)?;
    recovery::migrate(conn)?;
    intake::migrate(conn)?;
    supervision::migrate(conn)?;
    authority::migrate(conn)?;
    verification::migrate(conn)?;
    delivery::migrate(conn)?;
    commands::migrate(conn)
}

fn non_empty(value: &str) -> bool {
    !value.trim().is_empty()
}

fn is_hex(value: &str, len: usize) -> bool {
    value.len() == len && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn validate_spec(spec: &GoalSpec) -> Result<()> {
    if !non_empty(&spec.title) || spec.title.len() > 512 {
        return Err(AiRoomError::InvalidInput(
            "goal title must be 1..=512 bytes".into(),
        ));
    }
    if !is_hex(&spec.baseline_commit, 40) && !is_hex(&spec.baseline_commit, 64) {
        return Err(AiRoomError::InvalidInput(
            "expected full Git commit ID".into(),
        ));
    }
    if !non_empty(&spec.delivery_boundary) || spec.delivery_boundary.len() > 128 {
        return Err(AiRoomError::InvalidInput(
            "delivery_boundary must be non-empty".into(),
        ));
    }
    if spec
        .allowed_scope
        .iter()
        .any(|s| !non_empty(s) || s.len() > 512)
    {
        return Err(AiRoomError::InvalidInput(
            "allowed_scope entries must be non-empty".into(),
        ));
    }
    if spec.criteria.is_empty()
        || spec
            .criteria
            .iter()
            .any(|s| !non_empty(s) || s.len() > 2048)
    {
        return Err(AiRoomError::InvalidInput(
            "criteria must contain non-empty entries".into(),
        ));
    }
    Ok(())
}

fn validate_evidence(check: &Evidence, spec: &GoalSpec) -> Result<()> {
    if check.criterion >= spec.criteria.len() {
        return Err(AiRoomError::InvalidInput(format!(
            "criterion {} is out of range for {} criteria",
            check.criterion,
            spec.criteria.len()
        )));
    }
    if !is_hex(&check.candidate_sha, 40) && !is_hex(&check.candidate_sha, 64) {
        return Err(AiRoomError::InvalidInput(
            "candidate_sha must be a full Git commit ID".into(),
        ));
    }
    if !is_hex(&check.digest, 64) {
        return Err(AiRoomError::InvalidInput(
            "digest must be 64 hex characters".into(),
        ));
    }
    if !non_empty(&check.environment)
        || !non_empty(&check.verifier_version)
        || !non_empty(&check.artifact_ref)
    {
        return Err(AiRoomError::InvalidInput(
            "environment, verifier_version and artifact_ref must be non-empty".into(),
        ));
    }
    Ok(())
}

fn stale_goal() -> AiRoomError {
    AiRoomError::InvalidInput("stale goal version".into())
}

fn current_version(conn: &Connection, id: &str) -> Result<(i64, i64)> {
    conn.query_row(
        "SELECT version, revision FROM goals WHERE id=?1",
        params![id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()?
    .ok_or_else(|| AiRoomError::NotFound(format!("goal {id}")))
}

fn load_snapshot(conn: &Connection, id: &str, revision: Option<i64>) -> Result<GoalSnapshot> {
    let (version, current_revision) = current_version(conn, id)?;
    let target_revision = revision.unwrap_or(current_revision);
    let spec_json: Option<String> = conn
        .query_row(
            "SELECT spec_json FROM goal_revisions WHERE goal_id=?1 AND revision=?2",
            params![id, target_revision],
            |row| row.get(0),
        )
        .optional()?;
    let spec_json = spec_json
        .ok_or_else(|| AiRoomError::NotFound(format!("goal {id} revision {target_revision}")))?;
    let spec: GoalSpec = serde_json::from_str(&spec_json)?;

    let mut rooms = Vec::new();
    {
        let mut stmt =
            conn.prepare("SELECT room_id FROM goal_rooms WHERE goal_id=?1 ORDER BY room_id")?;
        let rows = stmt.query_map(params![id], |row| row.get::<_, String>(0))?;
        for row in rows {
            rooms.push(row?);
        }
    }

    let mut checks = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT evidence_json FROM goal_checks
             WHERE goal_id=?1 AND revision=?2 ORDER BY seq",
        )?;
        let rows = stmt.query_map(params![id, target_revision], |row| row.get::<_, String>(0))?;
        for row in rows {
            checks.push(serde_json::from_str::<Evidence>(&row?)?);
        }
    }

    Ok(GoalSnapshot {
        id: id.to_string(),
        version,
        revision: target_revision,
        spec,
        rooms,
        checks,
    })
}

impl WorkspaceDb {
    fn goals_mutex(&self) -> Result<MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| AiRoomError::Other("goal store mutex poisoned".into()))
    }

    pub fn create_goal(&self, spec: GoalSpec) -> Result<GoalSnapshot> {
        let mut guard = self.goals_mutex()?;
        let tx = guard.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let goal = Self::create_goal_in(&tx, spec)?;
        tx.commit()?;
        Ok(goal)
    }

    fn create_goal_in(tx: &rusqlite::Transaction<'_>, spec: GoalSpec) -> Result<GoalSnapshot> {
        validate_spec(&spec)?;
        let spec_json = serde_json::to_string(&spec)?;
        let id = uuid::Uuid::new_v4().to_string();
        tx.execute(
            "INSERT INTO goals (id, version, revision) VALUES (?1, 1, 1)",
            params![id],
        )?;
        tx.execute(
            "INSERT INTO goal_revisions (goal_id, revision, spec_json) VALUES (?1, 1, ?2)",
            params![id, spec_json],
        )?;
        load_snapshot(tx, &id, None)
    }

    pub fn revise_goal(&self, id: &str, version: i64, spec: GoalSpec) -> Result<GoalSnapshot> {
        validate_spec(&spec)?;
        let mut guard = self.goals_mutex()?;
        let tx = guard.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let snapshot = Self::revise_in(&tx, id, version, spec)?;
        tx.commit()?;
        Ok(snapshot)
    }

    fn revise_in(
        tx: &rusqlite::Transaction<'_>,
        id: &str,
        version: i64,
        spec: GoalSpec,
    ) -> Result<GoalSnapshot> {
        let (cur_version, cur_revision) = current_version(tx, id)?;
        if cur_version != version {
            return Err(stale_goal());
        }
        let prev_json: String = tx.query_row(
            "SELECT spec_json FROM goal_revisions WHERE goal_id=?1 AND revision=?2",
            params![id, cur_revision],
            |row| row.get(0),
        )?;
        let prev: GoalSpec = serde_json::from_str(&prev_json)?;
        if prev == spec {
            let snapshot = load_snapshot(tx, id, None)?;
            return Ok(snapshot);
        }
        let next_revision = cur_revision.checked_add(1).ok_or_else(stale_goal)?;
        let next_version = cur_version.checked_add(1).ok_or_else(stale_goal)?;
        let spec_json = serde_json::to_string(&spec)?;
        tx.execute(
            "INSERT INTO goal_revisions (goal_id, revision, spec_json) VALUES (?1, ?2, ?3)",
            params![id, next_revision, spec_json],
        )?;
        let updated = tx.execute(
            "UPDATE goals SET version=?1, revision=?2 WHERE id=?3 AND version=?4",
            params![next_version, next_revision, id, cur_version],
        )?;
        if updated != 1 {
            return Err(stale_goal());
        }
        let snapshot = load_snapshot(tx, id, None)?;
        Ok(snapshot)
    }

    pub fn set_goal_room(
        &self,
        id: &str,
        version: i64,
        room: &str,
        linked: bool,
    ) -> Result<GoalSnapshot> {
        if !non_empty(room) {
            return Err(AiRoomError::InvalidInput(
                "room id must not be empty".into(),
            ));
        }
        let mut guard = self.goals_mutex()?;
        let tx = guard.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let (cur_version, _) = current_version(&tx, id)?;
        if cur_version != version {
            return Err(stale_goal());
        }
        let room_exists: Option<i64> = tx
            .query_row("SELECT 1 FROM rooms WHERE id=?1", params![room], |row| {
                row.get(0)
            })
            .optional()?;
        if room_exists.is_none() {
            return Err(AiRoomError::NotFound(format!("room {room}")));
        }
        let link_exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM goal_rooms WHERE goal_id=?1 AND room_id=?2",
                params![id, room],
                |row| row.get(0),
            )
            .optional()?;
        if link_exists.is_some() == linked {
            let snapshot = load_snapshot(&tx, id, None)?;
            tx.commit()?;
            return Ok(snapshot);
        }
        if linked {
            tx.execute(
                "INSERT INTO goal_rooms (goal_id, room_id) VALUES (?1, ?2)",
                params![id, room],
            )?;
        } else {
            tx.execute(
                "DELETE FROM goal_rooms WHERE goal_id=?1 AND room_id=?2",
                params![id, room],
            )?;
        }
        tx.execute(
            "UPDATE goals SET version=version+1 WHERE id=?1",
            params![id],
        )?;
        let snapshot = load_snapshot(&tx, id, None)?;
        tx.commit()?;
        Ok(snapshot)
    }

    pub fn record_goal_check(
        &self,
        id: &str,
        version: i64,
        revision: i64,
        check: Evidence,
    ) -> Result<GoalSnapshot> {
        let mut guard = self.goals_mutex()?;
        let tx = guard.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let snapshot = Self::record_check_in(&tx, id, version, revision, check)?;
        tx.commit()?;
        Ok(snapshot)
    }

    fn record_check_in(
        tx: &rusqlite::Transaction<'_>,
        id: &str,
        version: i64,
        revision: i64,
        check: Evidence,
    ) -> Result<GoalSnapshot> {
        let (cur_version, cur_revision) = current_version(tx, id)?;
        if cur_version != version {
            return Err(stale_goal());
        }
        if cur_revision != revision {
            return Err(AiRoomError::InvalidInput("mismatched goal revision".into()));
        }
        let spec_json: String = tx.query_row(
            "SELECT spec_json FROM goal_revisions WHERE goal_id=?1 AND revision=?2",
            params![id, revision],
            |row| row.get(0),
        )?;
        let spec: GoalSpec = serde_json::from_str(&spec_json)?;
        validate_evidence(&check, &spec)?;
        let check_json = serde_json::to_string(&check)?;
        let seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM goal_checks
             WHERE goal_id=?1 AND revision=?2",
            params![id, revision],
            |row| row.get(0),
        )?;
        tx.execute(
            "INSERT INTO goal_checks (goal_id, revision, seq, evidence_json)
             VALUES (?1, ?2, ?3, ?4)",
            params![id, revision, seq, check_json],
        )?;
        tx.execute(
            "UPDATE goals SET version=version+1 WHERE id=?1",
            params![id],
        )?;
        load_snapshot(tx, id, None)
    }

    pub fn goal_snapshot(&self, id: &str, revision: Option<i64>) -> Result<GoalSnapshot> {
        let guard = self.goals_mutex()?;
        let tx = guard.unchecked_transaction()?;
        load_snapshot(&tx, id, revision)
    }

    pub fn list_goals(&self) -> Result<Vec<GoalSnapshot>> {
        let guard = self.goals_mutex()?;
        let tx = guard.unchecked_transaction()?;
        let mut ids = Vec::new();
        {
            let mut stmt = tx.prepare("SELECT id FROM goals ORDER BY id")?;
            let rows = stmt.query_map(params![], |row| row.get::<_, String>(0))?;
            for row in rows {
                ids.push(row?);
            }
        }
        let mut goals = Vec::with_capacity(ids.len());
        for id in ids {
            goals.push(load_snapshot(&tx, &id, None)?);
        }
        Ok(goals)
    }
}
