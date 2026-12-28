//! Startup inventory is a snapshot for the trusted execution host. Never
//! interpret a pending trace as a live worker, a launch grant or an approval.
use super::{
    recovery::{self, Notice, PendingCheckpoint, Recovery},
    supervision::{self, Dispatch, Settings, Watch},
    WorkspaceDb,
};
use crate::error::Result;
use rusqlite::{Connection, OpenFlags};
use std::{path::Path, time::Duration};

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct RevisionControl {
    pub goal: String,
    pub revision: i64,
    pub settings: Settings,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Interaction {
    pub goal: String,
    pub revision: i64,
    pub criterion: usize,
    pub question: String,
    pub generation: i64,
    pub expires_ms: Option<i64>,
}

impl Interaction {
    pub fn expired(&self, now_ms: i64) -> bool {
        self.expires_ms.is_some_and(|end| now_ms >= end)
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Inventory {
    pub controls: Vec<RevisionControl>,
    pub attempts: Vec<Recovery>,
    pub watches: Vec<Watch>,
    pub pending: Vec<Dispatch>,
    pub checkpoints: Vec<PendingCheckpoint>,
    pub notices: Vec<Notice>,
    pub interactions: Vec<Interaction>,
}

fn has_table(conn: &Connection, table: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        [table],
        |row| row.get(0),
    )?)
}

fn interactions(conn: &Connection) -> Result<Vec<Interaction>> {
    // A workspace from before deadlines still has valid business decisions.
    let query = if has_table(conn, "goal_decision_deadlines")? {
        "SELECT d.goal_id,d.revision,d.criterion,d.question,d.generation,e.expires_ms
         FROM goal_decisions d JOIN goals g ON g.id=d.goal_id AND g.revision=d.revision
         LEFT JOIN goal_decision_deadlines e ON e.goal_id=d.goal_id AND e.revision=d.revision
          AND e.criterion=d.criterion AND e.question=d.question AND e.generation=d.generation
         WHERE d.answer_json IS NULL ORDER BY d.rowid"
    } else {
        "SELECT d.goal_id,d.revision,d.criterion,d.question,d.generation,NULL
         FROM goal_decisions d JOIN goals g ON g.id=d.goal_id AND g.revision=d.revision
         WHERE d.answer_json IS NULL ORDER BY d.rowid"
    };
    let mut stmt = conn.prepare(query)?;
    let rows = stmt.query_map([], |r| {
        Ok(Interaction {
            goal: r.get(0)?,
            revision: r.get(1)?,
            criterion: r.get(2)?,
            question: r.get(3)?,
            generation: r.get(4)?,
            expires_ms: r.get(5)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

impl Inventory {
    /// Do not use WorkspaceDb::open here. It initializes chat data and
    /// upgrades schemas. Read the existing WAL using a bounded lock wait.
    pub(crate) fn read(path: &Path) -> Result<Option<Self>> {
        let mut conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(Duration::from_millis(100))?;
        let tx = conn.transaction()?;
        if !has_table(&tx, "goals")?
            || !tx.query_row("SELECT EXISTS(SELECT 1 FROM goals)", [], |r| {
                r.get::<_, bool>(0)
            })?
        {
            return Ok(None);
        }
        let snapshot = Self::collect(&tx)?;
        tx.commit()?;
        Ok(Some(snapshot))
    }

    fn collect(conn: &Connection) -> Result<Self> {
        let mut stmt = conn.prepare("SELECT id,revision FROM goals ORDER BY rowid")?;
        let mut rows = stmt.query([])?;
        let mut controls = Vec::new();
        while let Some(row) = rows.next()? {
            let goal: String = row.get(0)?;
            let revision = row.get(1)?;
            let settings = supervision::settings(conn, &goal, revision)?;
            controls.push(RevisionControl {
                goal,
                revision,
                settings,
            });
        }
        Ok(Self {
            controls,
            attempts: WorkspaceDb::goal_recovery_queue_in(conn)?,
            watches: WorkspaceDb::current_worker_watches_in(conn)?,
            pending: WorkspaceDb::pending_dispatches_in(conn)?,
            checkpoints: WorkspaceDb::pending_workspace_checkpoints_in(conn)?,
            notices: recovery::notices(conn, 0)?,
            interactions: interactions(conn)?,
        })
    }
}

impl WorkspaceDb {
    /// Refresh the boot snapshot from a workspace the host has already opened.
    pub fn recovery_inventory(&self) -> Result<Inventory> {
        let mut conn = self.goals_mutex()?;
        let tx = conn.transaction()?;
        let inventory = Inventory::collect(&tx)?;
        tx.commit()?;
        Ok(inventory)
    }
}
