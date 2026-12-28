use super::{load_snapshot, Binding, Editor, Memory, Mission, WorkspaceDb};
use crate::error::{AiRoomError, Result};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use uuid::Uuid;

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Change {
    Mission(Mission),
    Memory(Vec<Memory>),
    Enabled(bool),
    Expiry(Option<i64>),
    Rollback(i64),
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Audit {
    pub version: i64,
    pub actor: Uuid,
    pub at_ms: i64,
    pub action: String,
}

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS resident_history (
            id TEXT NOT NULL,
            version INTEGER NOT NULL,
            actor TEXT NOT NULL,
            at_ms INTEGER NOT NULL,
            action TEXT NOT NULL,
            snapshot_json TEXT,
            PRIMARY KEY (id, version)
        );",
    )?;
    Ok(())
}

fn invalid<T>(msg: &str) -> Result<T> {
    Err(AiRoomError::InvalidInput(msg.to_string()))
}

fn inc(v: i64) -> Result<i64> {
    v.checked_add(1)
        .ok_or_else(|| AiRoomError::InvalidInput("revision overflow".to_string()))
}

pub(super) fn ensure_editor(editor: &Editor) -> Result<()> {
    if editor.can_edit && !editor.actor.is_nil() {
        Ok(())
    } else {
        invalid("editor lacks permission")
    }
}

fn validate_memory(conn: &Connection, memories: &[Memory]) -> Result<()> {
    if memories.len() > 128 {
        return invalid("resident memory limit exceeded");
    }
    for memory in memories {
        let (goal, revision, criterion) = match memory {
            Memory::Design(_) => continue,
            Memory::Decision {
                goal,
                revision,
                criterion,
                ..
            }
            | Memory::Evidence {
                goal,
                revision,
                criterion,
                ..
            } => (*goal, *revision, *criterion),
        };
        let snapshot = load_snapshot(conn, &goal.to_string(), Some(revision))?;
        if criterion >= snapshot.spec.criteria.len() {
            return invalid("unknown resident criterion");
        }
        if let Memory::Evidence { digest, .. } = memory {
            if digest.len() != 64
                || !digest.bytes().all(|b| matches!(b,b'0'..=b'9'|b'a'..=b'f'))
                || !snapshot
                    .checks
                    .iter()
                    .any(|e| e.criterion == criterion && e.digest == *digest)
            {
                return invalid("evidence is not recorded for this workspace criterion");
            }
        }
    }
    Ok(())
}

fn append(
    conn: &Connection,
    binding: &Binding,
    actor: Uuid,
    at_ms: i64,
    action: &str,
) -> Result<()> {
    let json = serde_json::to_string(binding)?;
    conn.execute(
        "INSERT INTO resident_history
         (id, version, actor, at_ms, action, snapshot_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            binding.id.to_string(),
            binding.version,
            actor.to_string(),
            at_ms,
            action,
            json
        ],
    )?;
    Ok(())
}

pub(super) fn load_version(conn: &Connection, id: Uuid, version: i64) -> Result<Binding> {
    let json = conn
        .query_row(
            "SELECT snapshot_json FROM resident_history
             WHERE id = ?1 AND version = ?2",
            params![id.to_string(), version],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten()
        .ok_or_else(|| AiRoomError::InvalidInput("resident revision not found".to_string()))?;
    Ok(serde_json::from_str(&json)?)
}

pub(super) fn latest(conn: &Connection, id: Uuid) -> Result<Binding> {
    let json = conn
        .query_row(
            "SELECT snapshot_json FROM resident_history
             WHERE id = ?1 ORDER BY version DESC LIMIT 1",
            params![id.to_string()],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten()
        .ok_or_else(|| AiRoomError::InvalidInput("resident not found".to_string()))?;
    Ok(serde_json::from_str(&json)?)
}

impl WorkspaceDb {
    pub fn bind_resident(&self, editor: &Editor, mission: Mission, now: i64) -> Result<Binding> {
        ensure_editor(editor)?;
        mission.validate()?;
        let mut guard = self.goals_mutex()?;
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let id = Uuid::new_v4();

        let binding = Binding {
            id,
            version: 1,
            mission_revision: 1,
            memory_revision: 1,
            mission,
            memory: Vec::new(),
            enabled: true,
            expires_ms: None,
        };
        append(&tx, &binding, editor.actor, now, "Bind")?;
        tx.commit()?;
        Ok(binding)
    }

    pub fn edit_resident(
        &self,
        editor: &Editor,
        id: Uuid,
        expected: i64,
        change: Change,
        now: i64,
    ) -> Result<Binding> {
        ensure_editor(editor)?;
        let mut guard = self.goals_mutex()?;
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = latest(&tx, id)?;
        if current.version != expected {
            return invalid("resident version mismatch");
        }

        let mut next = current.clone();
        next.version = inc(current.version)?;

        let action = match change {
            Change::Mission(mission) => {
                mission.validate()?;
                if mission.role != current.mission.role {
                    return invalid("cannot change resident role");
                }
                next.mission = mission;
                next.mission_revision = inc(current.mission_revision)?;
                "Mission"
            }
            Change::Memory(memory) => {
                validate_memory(&tx, &memory)?;
                next.memory = memory;
                next.memory_revision = inc(current.memory_revision)?;
                "Memory"
            }
            Change::Enabled(enabled) => {
                next.enabled = enabled;
                if enabled {
                    "Enable"
                } else {
                    "Disable"
                }
            }
            Change::Expiry(expires_ms) => {
                next.expires_ms = expires_ms;
                "Expiry"
            }
            Change::Rollback(revision) => {
                if revision < 1 || revision >= current.version {
                    return invalid("invalid rollback revision");
                }
                let target = load_version(&tx, id, revision)?;
                if target.mission.role != current.mission.role {
                    return invalid("cannot change resident role");
                }
                target.mission.validate()?;
                validate_memory(&tx, &target.memory)?;
                if current.mission != target.mission {
                    next.mission = target.mission;
                    next.mission_revision = inc(current.mission_revision)?;
                }
                if current.memory != target.memory {
                    next.memory = target.memory;
                    next.memory_revision = inc(current.memory_revision)?;
                }
                "Rollback"
            }
        };

        append(&tx, &next, editor.actor, now, action)?;
        tx.commit()?;
        Ok(next)
    }

    pub fn delete_resident(
        &self,
        editor: &Editor,
        id: Uuid,
        expected: i64,
        now: i64,
    ) -> Result<()> {
        ensure_editor(editor)?;
        let mut guard = self.goals_mutex()?;
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = latest(&tx, id)?;
        if current.version != expected {
            return invalid("resident version mismatch");
        }
        let version = inc(current.version)?;
        tx.execute(
            "UPDATE resident_history SET snapshot_json = NULL WHERE id = ?1",
            params![id.to_string()],
        )?;
        tx.execute(
            "INSERT INTO resident_history
             (id, version, actor, at_ms, action, snapshot_json)
             VALUES (?1, ?2, ?3, ?4, 'Delete', NULL)",
            params![id.to_string(), version, editor.actor.to_string(), now],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Restore local missions without opening a room or starting an agent.
    /// Dispatch rechecks eligibility inside its claim transaction.
    pub fn active_residents(&self, now_ms: i64) -> Result<Vec<Binding>> {
        let conn = self.goals_mutex()?;
        let mut stmt = conn.prepare(
            "SELECT h.snapshot_json FROM resident_history h
             JOIN (SELECT id,MAX(version) AS version FROM resident_history GROUP BY id) head
             ON h.id=head.id AND h.version=head.version
             WHERE h.snapshot_json IS NOT NULL ORDER BY h.id",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut active = Vec::new();
        for row in rows {
            let binding: Binding = serde_json::from_str(&row?)?;
            if binding.enabled && binding.expires_ms.is_none_or(|end| now_ms < end) {
                binding.mission.validate()?;
                active.push(binding);
            }
        }
        Ok(active)
    }

    pub fn resident_revision(&self, id: Uuid, version: i64) -> Result<Binding> {
        let conn = self.goals_mutex()?;
        load_version(&conn, id, version)
    }

    pub fn resident(&self, id: Uuid) -> Result<Binding> {
        let conn = self.goals_mutex()?;
        latest(&conn, id)
    }

    pub fn resident_audit(&self, id: Uuid) -> Result<Vec<Audit>> {
        let conn = self.goals_mutex()?;
        let mut stmt = conn.prepare(
            "SELECT version, actor, at_ms, action FROM resident_history
             WHERE id = ?1 ORDER BY version ASC",
        )?;
        let rows = stmt.query_map(params![id.to_string()], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;

        let mut audits = Vec::new();
        for row in rows {
            let (version, actor, at_ms, action) = row?;
            let actor = Uuid::parse_str(&actor)
                .map_err(|_| AiRoomError::InvalidInput("invalid audit actor".to_string()))?;
            audits.push(Audit {
                version,
                actor,
                at_ms,
                action,
            });
        }
        Ok(audits)
    }
}
