//! Authenticated local project-room intake. The host authenticates the actor
//! and resolves explicit resident mentions. Message text is never authority.
//! Acknowledging a request cannot run a model, interrupt a worker or close a goal.
use super::{store, WorkspaceDb};
use crate::error::{AiRoomError, Result};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

mod business;
pub use business::BusinessGrant;
mod claims;
pub(crate) use claims::{claim, verified};
pub use claims::{DispatchGrant, Phase, Progress, Run};
#[cfg(test)]
mod tests;

fn invalid(s: &str) -> AiRoomError {
    AiRoomError::InvalidInput(s.into())
}
fn denied() -> AiRoomError {
    AiRoomError::Permission("project room access denied".into())
}

pub(super) fn migrate(db: &Connection) -> Result<()> {
    // This journal outlives deletion of a chat message. Recreating a message
    // with an old ID must never create a second assignment.
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS goal_room_intake(
        source TEXT PRIMARY KEY NOT NULL, room TEXT NOT NULL, goal TEXT NOT NULL,
        revision INTEGER NOT NULL, fingerprint TEXT NOT NULL, receipt TEXT NOT NULL,
        detached INTEGER NOT NULL DEFAULT 0,
        FOREIGN KEY(goal,revision) REFERENCES goal_revisions(goal_id,revision)
    );
    CREATE TABLE IF NOT EXISTS goal_room_runs(
        seq INTEGER PRIMARY KEY,
        source TEXT NOT NULL REFERENCES goal_room_intake(source),
        ticket TEXT NOT NULL UNIQUE,
        trace TEXT NOT NULL UNIQUE REFERENCES goal_dispatches(trace),
        predecessor TEXT UNIQUE REFERENCES goal_room_runs(trace),
        verified_version INTEGER, candidate TEXT, evidence TEXT, accepted_event TEXT
    );
    CREATE TABLE IF NOT EXISTS goal_room_notices(
        trace TEXT NOT NULL REFERENCES goal_room_runs(trace),phase TEXT NOT NULL,
        message TEXT NOT NULL UNIQUE,PRIMARY KEY(trace,phase)
    );
    CREATE UNIQUE INDEX IF NOT EXISTS room_first_writer ON goal_room_runs(source)
        WHERE predecessor IS NULL;
    CREATE TRIGGER IF NOT EXISTS invalidate_room_questions AFTER DELETE ON goal_rooms
    BEGIN
        UPDATE goal_room_intake SET detached=1 WHERE room=OLD.room_id AND goal=OLD.goal_id;
    END;",
    )?;
    Ok(())
}

/// A new question or answer supersedes the local signoff for this revision.
/// Keep the verified candidate and its evidence for an explicit fresh decision.
pub(in crate::db::goals) fn decision_changed(
    tx: &rusqlite::Transaction<'_>,
    goal: &crate::db::goals::GoalSnapshot,
) -> Result<()> {
    tx.execute(
        "UPDATE goal_room_runs SET accepted_event=NULL
         WHERE accepted_event IS NOT NULL AND source IN (
             SELECT source FROM goal_room_intake WHERE goal=?1 AND revision=?2 AND detached=0
         )",
        params![goal.id, goal.revision],
    )?;
    Ok(())
}

/// Supplied for this workspace by an authenticated adapter. Never accept
/// these fields from chat, resident memory, or a deserialized client request.
pub struct Access<'a> {
    pub workspace: &'a WorkspaceDb,
    pub room: &'a str,
    /// None is the trusted local desktop user with a null message sender.
    pub actor: Option<&'a str>,
    pub member: bool,
    pub can_request: bool,
    pub roster: &'a [Uuid],
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Owner {
    pub id: Uuid,
    pub binding_version: i64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Receipt {
    pub room: String,
    pub source: String,
    pub goal: String,
    pub revision: i64,
    pub question: Option<Uuid>,
    pub acknowledgement: Option<Uuid>,
    pub owner: Option<Owner>,
    pub candidates: Vec<Owner>,
}

fn choose(eligible: &[Uuid], mentions: &[Uuid]) -> Result<Option<Uuid>> {
    if eligible.is_empty()
        || eligible.len() > 64
        || mentions.len() > 64
        || eligible.iter().any(Uuid::is_nil)
    {
        return Err(invalid("invalid project roster or mention count"));
    }
    let roster: std::collections::BTreeSet<_> = eligible.iter().copied().collect();
    let mut candidates = std::collections::BTreeSet::new();
    if mentions.is_empty() {
        candidates = roster;
    } else {
        for &id in mentions {
            if !roster.contains(&id) {
                return Err(invalid("mention outside roster"));
            }
            candidates.insert(id);
        }
    }

    match candidates.len() {
        0 => Err(invalid("no candidates")),
        1 => Ok(candidates.into_iter().next()),
        _ => Ok(None),
    }
}

fn acknowledge(
    tx: &Connection,
    room: &str,
    source: &str,
    ack: &str,
    owner: Option<Uuid>,
) -> Result<()> {
    let content = match owner {
        Some(id) => format!(
            "Resident {} owns this request. Independent verification is pending.",
            id
        ),
        None => "Which resident should own this request?".to_string(),
    };
    reply(tx, room, source, ack, &content)
}
fn reply(tx: &Connection, room: &str, source: &str, ack: &str, content: &str) -> Result<()> {
    let created_at = chrono::Utc::now().to_rfc3339();
    if tx.execute(
        "INSERT INTO messages (id, room_id, sender_kind, sender_id, sender_name, content, tool_calls_json, attachments_json, reply_to_id, created_at) VALUES (?1, ?2, 'system', NULL, 'Goals', ?3, '[]', '[]', ?4, ?5)",
        rusqlite::params![ack, room, content, source, created_at],
    )? != 1
    {
        return Err(invalid("room reply was not recorded"));
    }
    if tx.execute(
        "INSERT INTO messages_fts (message_id, room_id, sender_name, content) VALUES (?1, ?2, 'Goals', ?3)",
        rusqlite::params![ack, room, content],
    )? != 1
    {
        return Err(invalid("room reply was not indexed"));
    }
    Ok(())
}

fn owner(db: &Connection, id: Uuid, now_ms: i64) -> Result<Option<Owner>> {
    let b = store::latest(db, id)?;
    b.mission.validate()?;
    if !b.enabled || b.expires_ms.is_some_and(|end| now_ms >= end) {
        return Ok(None);
    }
    Ok(Some(Owner {
        id,
        binding_version: b.version,
    }))
}

fn stored(db: &Connection, source: &str) -> Result<Option<(String, Receipt)>> {
    let row: Option<(String, String)> = db
        .query_row(
            "SELECT fingerprint,receipt FROM goal_room_intake WHERE source=?1",
            [source],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    row.map(|(digest, json)| Ok((digest, serde_json::from_str(&json)?)))
        .transpose()
}

// A supervisor can be a different actor. The original sender (including
// a null local user) remains part of the immutable request fingerprint.
fn original_message(db: &Connection, room: &str, source: &str) -> Result<(Option<String>, String)> {
    let (sender, data) = db
        .query_row(
            "SELECT sender_id,content,attachments_json,reply_to_id,created_at FROM messages
             WHERE id=?1 AND room_id=?2 AND sender_kind='user'",
            params![source, room],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    (
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, String>(4)?,
                    ),
                ))
            },
        )
        .optional()?
        .ok_or_else(denied)?;
    if data.0.trim().is_empty() {
        return Err(invalid("expected a project request"));
    }
    let bytes = serde_json::to_vec(&(room, source, &sender, data))?;
    Ok((sender, format!("{:x}", Sha256::digest(bytes))))
}

/// Recheck room signoff in the transaction that claims the next operation.
/// A missing intake or link must not turn a room run into an unscoped one.
pub(in crate::db::goals) fn permits_delivery(
    db: &Connection,
    trace: &str,
    goal: &crate::db::goals::GoalSnapshot,
    head: &str,
) -> Result<bool> {
    let run = db
        .query_row(
            "SELECT r.source, live.id, i.fingerprint
         FROM goal_room_runs r
         LEFT JOIN goal_room_intake i ON i.source=r.source AND i.goal=?2
            AND i.revision=?3 AND i.detached=0 AND r.accepted_event IS NOT NULL
            AND r.verified_version=?4 AND r.candidate=?5
         LEFT JOIN goal_rooms g ON g.goal_id=i.goal AND g.room_id=i.room
         LEFT JOIN rooms live ON live.id=g.room_id AND live.kind='group'
            AND live.is_paused=0
         WHERE r.trace=?1",
            params![trace, goal.id, goal.revision, goal.version, head],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            },
        )
        .optional()?;
    match run {
        None => Ok(true), // Not a room dispatch.
        Some((source, Some(room), Some(expected))) => match original_message(db, &room, &source) {
            Ok((_, actual)) => Ok(actual == expected),
            Err(AiRoomError::Permission(_) | AiRoomError::InvalidInput(_)) => Ok(false),
            Err(e) => Err(e),
        },
        Some(_) => Ok(false),
    }
}

impl Access<'_> {
    fn require(&self, db: &Connection, goal: &str, write: bool) -> Result<()> {
        if !self.member
            || self.actor.is_some_and(|s| s.trim().is_empty())
            || (write && !self.can_request)
        {
            return Err(denied());
        }
        let linked: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM rooms r JOIN goal_rooms g ON r.id=g.room_id
                WHERE r.id=?1 AND r.kind='group' AND g.goal_id=?2 AND (?3=0 OR r.is_paused=0))",
            params![self.room, goal, write],
            |r| r.get(0),
        )?;
        if !linked {
            return Err(denied());
        }
        Ok(())
    }

    fn verify_source(&self, db: &Connection, source: &str, goal: &str) -> Result<String> {
        self.require(db, goal, true)?;
        self.source_digest(db, source)
    }

    fn source_digest(&self, db: &Connection, source: &str) -> Result<String> {
        let (sender, digest) = original_message(db, self.room, source)?;
        if sender.as_deref() != self.actor {
            return Err(denied());
        }
        Ok(digest)
    }

    /// Read-only, including during a running turn. A disconnected client can
    /// recover the same acknowledgement without generating chat traffic.
    pub fn receipt(&self, goal: &str, source: &str) -> Result<Option<Receipt>> {
        let mut guard = self.workspace.goals_mutex()?;
        let tx = guard.transaction_with_behavior(TransactionBehavior::Deferred)?;
        self.require(&tx, goal, false)?;
        let found = stored(&tx, source)?
            .map(|(_, r)| r)
            .filter(|r| r.goal == goal && r.room == self.room);
        tx.commit()?;
        Ok(found)
    }

    /// One committed record and one local thread reply, even for concurrent
    /// deliveries. A replay is a read of the first assignment, never a grant.
    pub fn receive(
        &self,
        source: &str,
        goal: &str,
        revision: i64,
        mentions: &[Uuid],
        now_ms: i64,
    ) -> Result<Receipt> {
        let mut guard = self.workspace.goals_mutex()?;
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let fingerprint = self.verify_source(&tx, source, goal)?;
        if let Some((old, r)) = stored(&tx, source)? {
            if old != fingerprint || r.goal != goal || r.revision != revision || r.room != self.room
            {
                return Err(invalid("message already bound to a different request"));
            }
            return Ok(r);
        }
        if super::super::current_version(&tx, goal)?.1 != revision {
            return Err(super::super::stale_goal());
        }
        choose(self.roster, mentions)?;
        let ids = if mentions.is_empty() {
            self.roster
        } else {
            mentions
        };
        let mut candidates = Vec::new();
        for id in ids
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>()
        {
            if let Some(active) = owner(&tx, id, now_ms)? {
                candidates.push(active);
            } else if !mentions.is_empty() {
                return Err(invalid("mentioned resident disabled or expired"));
            }
        }
        let selected = choose(&candidates.iter().map(|o| o.id).collect::<Vec<_>>(), &[])?;
        let reply = Uuid::new_v4();
        let receipt = Receipt {
            room: self.room.into(),
            source: source.into(),
            goal: goal.into(),
            revision,
            owner: candidates.iter().find(|o| Some(o.id) == selected).cloned(),
            question: selected.is_none().then_some(reply),
            acknowledgement: selected.map(|_| reply),
            candidates,
        };
        tx.execute(
            "INSERT INTO goal_room_intake(source,room,goal,revision,fingerprint,receipt)
            VALUES(?1,?2,?3,?4,?5,?6)",
            params![
                source,
                self.room,
                goal,
                revision,
                fingerprint,
                serde_json::to_string(&receipt)?
            ],
        )?;
        acknowledge(&tx, self.room, source, &reply.to_string(), selected)?;
        tx.commit()?;
        Ok(receipt)
    }

    /// Resolve only the original, still-current question. Approval to run or
    /// accept work is separate from choosing an accountable resident.
    pub fn select_owner(
        &self,
        source: &str,
        question: Uuid,
        selected: Uuid,
        now_ms: i64,
    ) -> Result<Receipt> {
        let mut guard = self.workspace.goals_mutex()?;
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (digest, mut receipt) = stored(&tx, source)?.ok_or_else(denied)?;
        if receipt.room != self.room
            || receipt.question != Some(question)
            || !self.roster.contains(&selected)
            || self.verify_source(&tx, source, &receipt.goal)? != digest
        {
            return Err(denied());
        }
        if super::super::current_version(&tx, &receipt.goal)?.1 != receipt.revision
            || tx.query_row(
                "SELECT detached FROM goal_room_intake WHERE source=?1",
                [source],
                |r| r.get::<_, bool>(0),
            )?
        {
            return Err(super::super::stale_goal());
        }
        let binding = owner(&tx, selected, now_ms)?.ok_or_else(denied)?;
        if !receipt.candidates.contains(&binding) {
            return Err(invalid("candidate changed"));
        }
        if let Some(existing) = &receipt.owner {
            if existing.id != selected {
                return Err(invalid("owner already assigned"));
            }
            return Ok(receipt);
        }
        let ack = Uuid::new_v4();
        receipt.owner = Some(binding);
        receipt.acknowledgement = Some(ack);
        tx.execute(
            "UPDATE goal_room_intake SET receipt=?1 WHERE source=?2",
            params![serde_json::to_string(&receipt)?, source],
        )?;
        acknowledge(&tx, self.room, source, &ack.to_string(), Some(selected))?;
        tx.commit()?;
        Ok(receipt)
    }
}

/// The trusted host supplies a fresh, action-specific grant for the authenticated
/// requester. Never construct a grant from the message or the requested change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ControlGrant {
    Context,
    Pause,
    Resume,
    Cancel,
}

impl Access<'_> {
    /// Apply or replay a control for the original request. Scope changes,
    /// dispatch retries and approvals have separate policies and are excluded.
    pub fn control(
        &self,
        source: &str,
        revision: i64,
        command: &crate::db::goals::commands::Command,
        granted: ControlGrant,
    ) -> Result<crate::db::goals::commands::Receipt> {
        use crate::db::goals::commands::{self, Change};
        if !matches!(
            (granted, &command.change),
            (ControlGrant::Context, Change::AppendContext { .. })
                | (ControlGrant::Pause, Change::Pause)
                | (ControlGrant::Resume, Change::Resume)
                | (ControlGrant::Cancel, Change::Cancel)
        ) {
            return Err(denied());
        }
        let mut guard = self.workspace.goals_mutex()?;
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let fingerprint = self.live_request(&tx, source, &command.goal, revision)?;
        commands::apply_in(tx, command, Some((&fingerprint, revision)))
    }

    fn live_request(
        &self,
        tx: &rusqlite::Transaction<'_>,
        source: &str,
        goal: &str,
        revision: i64,
    ) -> Result<String> {
        use crate::db::goals::current_version;
        let fingerprint = self.verify_source(tx, source, goal)?;
        let live: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM goal_room_intake
             WHERE source=?1 AND room=?2 AND goal=?3 AND revision=?4
               AND fingerprint=?5 AND detached=0)",
            params![source, self.room, goal, revision, fingerprint],
            |row| row.get(0),
        )?;
        if !live || current_version(tx, goal)?.1 != revision {
            return Err(denied());
        }
        Ok(fingerprint)
    }
}
