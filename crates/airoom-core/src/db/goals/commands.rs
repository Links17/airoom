//! Shared command ledger and workspace change feed. All mutations originate
//! at a trusted host. Reading a frame never reserves an execution slot.
mod feed;
mod pending;
pub use pending::Prompt;
pub(super) use pending::{pending as pending_in, prompt_id};
mod receipts;
use super::{
    load_snapshot, stale_goal,
    supervision::{self, Control, Dispatch, Settings},
    validate_spec, GoalSnapshot, GoalSpec, WorkspaceDb,
};
use crate::error::{AiRoomError, Result};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Command {
    pub id: Uuid,
    pub goal: String,
    pub expected_version: i64,
    pub expected_control: i64,
    pub change: Change,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Change {
    AppendContext { text: String },
    Revise { spec: GoalSpec },
    Pause,
    Resume,
    Cancel,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Receipt {
    pub id: Uuid,
    pub goal: String,
    pub version: i64,
    pub control_version: i64,
    pub revision: i64,
    pub cursor: Cursor,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Cursor {
    pub stream: Uuid,
    pub seq: i64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub seq: i64,
    pub goal: String,
    pub version: i64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct State {
    pub snapshot: GoalSnapshot,
    pub settings: Settings,
    pub context: Vec<String>,
    pub prompts: Vec<Prompt>,
    /// Durable acknowledgements only. A disconnected client must not infer liveness.
    pub dispatch: Option<Dispatch>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Frame {
    /// Sampled on every read, even if the event cursor has not changed.
    pub authority: super::authority::Status,
    pub cursor: Cursor,
    pub reset: bool,
    pub events: Vec<Event>,
    pub goals: Vec<State>,
}

fn invalid(msg: &str) -> AiRoomError {
    AiRoomError::InvalidInput(msg.into())
}

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    receipts::migrate(conn)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS goal_stream(
            singleton INTEGER PRIMARY KEY CHECK(singleton=1), stream TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS goal_context(
            seq INTEGER PRIMARY KEY,goal TEXT NOT NULL,revision INTEGER NOT NULL,body TEXT NOT NULL,
            FOREIGN KEY(goal,revision) REFERENCES goal_revisions(goal_id,revision)
        );
        CREATE INDEX IF NOT EXISTS goal_context_lookup ON goal_context(goal,revision,seq);
        CREATE TABLE IF NOT EXISTS goal_events(
            seq INTEGER PRIMARY KEY AUTOINCREMENT,goal TEXT NOT NULL,version INTEGER NOT NULL
        );
        CREATE TRIGGER IF NOT EXISTS goal_event_create AFTER INSERT ON goals BEGIN
            INSERT INTO goal_events(goal,version) VALUES(NEW.id,NEW.version);
        END;
        CREATE TRIGGER IF NOT EXISTS goal_event_change AFTER UPDATE OF version ON goals
        WHEN NEW.version<>OLD.version BEGIN
            INSERT INTO goal_events(goal,version) VALUES(NEW.id,NEW.version);
        END;
        CREATE TRIGGER IF NOT EXISTS goal_event_room_detach AFTER DELETE ON goal_rooms BEGIN
            INSERT INTO goal_events(goal,version) SELECT id,version FROM goals WHERE id=OLD.goal_id;
        END;
        CREATE TRIGGER IF NOT EXISTS goal_event_writer_detach AFTER DELETE ON resident_writers BEGIN
            INSERT INTO goal_events(goal,version)
                SELECT id,version FROM goals WHERE id=OLD.goal_id AND revision=OLD.revision;
        END;
        CREATE TRIGGER IF NOT EXISTS goal_event_decision_removed AFTER DELETE ON goal_decisions BEGIN
            INSERT INTO goal_events(goal,version)
                SELECT id,version FROM goals WHERE id=OLD.goal_id AND revision=OLD.revision;
        END;
        CREATE TRIGGER IF NOT EXISTS goal_event_deadline_removed AFTER DELETE ON goal_decision_deadlines BEGIN
            INSERT INTO goal_events(goal,version)
                SELECT id,version FROM goals WHERE id=OLD.goal_id AND revision=OLD.revision;
        END;
        CREATE TRIGGER IF NOT EXISTS goal_event_retention AFTER INSERT ON goal_events BEGIN
            DELETE FROM goal_events WHERE seq<=NEW.seq-256;
        END;",
    )?;
    // Internal host writes and client commands share a timeline. The SQL
    // fragments are fixed constants and never use client-provided identifiers.
    for (name, table, select) in [
        (
            "control",
            "goal_supervision",
            "SELECT id,version FROM goals WHERE id=NEW.goal_id AND revision=NEW.revision",
        ),
        (
            "decision",
            "goal_decisions",
            "SELECT id,version FROM goals WHERE id=NEW.goal_id AND revision=NEW.revision",
        ),
        (
            "deadline",
            "goal_decision_deadlines",
            "SELECT id,version FROM goals WHERE id=NEW.goal_id AND revision=NEW.revision",
        ),
        (
            "room_request",
            "goal_room_intake",
            "SELECT id,version FROM goals WHERE id=NEW.goal AND revision=NEW.revision",
        ),
        (
            "room_run",
            "goal_room_runs",
            "SELECT g.id,g.version FROM goals g JOIN goal_room_intake i
             ON g.id=i.goal AND g.revision=i.revision WHERE i.source=NEW.source",
        ),
        (
            "worker",
            "goal_dispatches",
            "SELECT g.id,g.version FROM goals g JOIN resident_writers w
             ON w.goal_id=g.id AND w.revision=g.revision WHERE w.trace=NEW.trace",
        ),
    ] {
        for op in ["INSERT", "UPDATE"] {
            conn.execute_batch(&format!(
                "CREATE TRIGGER IF NOT EXISTS goal_event_{name}_{op} AFTER {op} ON {table}
                 BEGIN INSERT INTO goal_events(goal,version) {select}; END;"
            ))?;
        }
    }
    conn.execute(
        "INSERT INTO goal_stream(singleton,stream) VALUES(1,?1) ON CONFLICT(singleton) DO NOTHING",
        [Uuid::new_v4().to_string()],
    )?;
    Ok(())
}

fn state(conn: &Connection, id: &str) -> Result<State> {
    let snapshot = load_snapshot(conn, id, None)?;
    let settings = supervision::settings(conn, id, snapshot.revision)?;
    let mut stmt =
        conn.prepare("SELECT body FROM goal_context WHERE goal=?1 AND revision=?2 ORDER BY seq")?;
    let context = stmt
        .query_map(params![id, snapshot.revision], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let writer: Option<String> = conn
        .query_row(
            "SELECT trace FROM resident_writers WHERE goal_id=?1 AND revision=?2",
            params![id, snapshot.revision],
            |r| r.get(0),
        )
        .optional()?;
    let dispatch = match writer {
        Some(trace) => supervision::dispatch_in(conn, &trace)?,
        None => None,
    };
    let prompts = pending::pending(conn, id, snapshot.revision)?;
    Ok(State {
        prompts,
        snapshot,
        settings,
        context,
        dispatch,
    })
}

pub(crate) fn apply(conn: &mut Connection, cmd: &Command) -> Result<Receipt> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    apply_in(tx, cmd, None)
}

// A room can use this ledger only after revalidating its own source and
// action permission under this same write lock, including on replay.
pub(super) fn apply_in(
    tx: rusqlite::Transaction<'_>,
    cmd: &Command,
    room: Option<(&str, i64)>,
) -> Result<Receipt> {
    if cmd.id.is_nil() {
        return Err(invalid("a unique command ID is required"));
    }
    let hash = receipts::request_hash(cmd, room)?;
    if let Some(receipt) = receipts::replay(&tx, cmd, &hash)? {
        return Ok(receipt);
    }
    let goal = load_snapshot(&tx, &cmd.goal, None)?;
    let current = supervision::settings(&tx, &goal.id, goal.revision)?;
    if goal.version != cmd.expected_version || current.version != cmd.expected_control {
        return Err(stale_goal());
    }
    if current.control == Control::Cancelled {
        return Err(invalid("cancelled revision"));
    }
    match &cmd.change {
        Change::AppendContext { text } => {
            if text.trim().is_empty() || text.len() > 16 * 1024 || text.contains('\0') {
                return Err(invalid("expected 1 to 16384 bytes of context"));
            }
            let version = goal.version.checked_add(1).ok_or_else(stale_goal)?;
            tx.execute(
                "INSERT INTO goal_context(goal,revision,body) VALUES(?1,?2,?3)",
                params![goal.id, goal.revision, text],
            )?;
            if tx.execute(
                "UPDATE goals SET version=?1 WHERE id=?2 AND version=?3",
                params![version, goal.id, goal.version],
            )? != 1
            {
                return Err(stale_goal());
            }
        }
        Change::Revise { spec } => {
            if current.control != Control::Running || &goal.spec == spec {
                return Err(invalid("revision requires changed scope on a running goal"));
            }
            validate_spec(spec)?;
            let revised = WorkspaceDb::revise_in(&tx, &goal.id, goal.version, spec.clone())?;
            if current.limits != supervision::Limits::default() {
                WorkspaceDb::configure_in(&tx, &revised, 0, Control::Running, current.limits)?;
            }
        }
        change => {
            let next = match (change, current.control) {
                (Change::Pause, Control::Running) => Control::Paused,
                (Change::Resume, Control::Paused) => Control::Running,
                (Change::Cancel, _) => Control::Cancelled,
                _ => return Err(invalid("invalid control transition")),
            };
            WorkspaceDb::configure_in(&tx, &goal, current.version, next, current.limits)?;
        }
    }
    let (version, revision) = super::current_version(&tx, &goal.id)?;
    let receipt = Receipt {
        id: cmd.id,
        goal: goal.id.clone(),
        version,
        revision,
        control_version: supervision::settings(&tx, &goal.id, revision)?.version,
        cursor: feed::cursor(&tx)?,
    };
    receipts::record(&tx, cmd, &receipt, &hash)?;
    tx.commit()?;
    Ok(receipt)
}

impl WorkspaceDb {
    pub fn apply_goal_command(&self, cmd: &Command) -> Result<Receipt> {
        let mut conn = self.goals_mutex()?;
        apply(&mut conn, cmd)
    }
    pub fn goal_frame(&self, after: Option<&Cursor>) -> Result<Frame> {
        let mut conn = self.goals_mutex()?;
        frame(&mut conn, after)
    }
}

pub(crate) fn frame(conn: &mut Connection, after: Option<&Cursor>) -> Result<Frame> {
    let tx = conn.transaction()?;
    let frame = feed::frame(&tx, after)?;
    tx.commit()?;
    Ok(frame)
}
