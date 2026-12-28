//! Trusted host boundary only. No implicit registration, migrations, room
//! creation or worker start when a client refreshes a frame or sends a command.
use super::{goal_startup::database_path, AppRuntime};
use crate::{
    db::goals::commands::{self, Command, Cursor, Frame, Receipt},
    db::{
        goals::authority::{HostKind, Stamp},
        WorkspaceDb,
    },
    error::{AiRoomError, Result},
};
use rusqlite::{Connection, OpenFlags};

impl AppRuntime {
    pub(super) fn goal_connection(&self, id: &str, flags: OpenFlags) -> Result<Connection> {
        let all = self.config_store.registered_workspaces()?;
        let missing = || AiRoomError::NotFound(format!("Goals workspace {id}"));
        let info = all.iter().find(|info| info.id == id).ok_or_else(missing)?;
        if all
            .iter()
            .filter(|w| w.id == id || w.path == info.path)
            .count()
            != 1
        {
            return Err(AiRoomError::InvalidInput(
                "ambiguous goals workspace".into(),
            ));
        }
        let path = database_path(info)
            .map_err(|_| AiRoomError::InvalidInput("unavailable goals workspace".into()))?
            .ok_or_else(missing)?;
        let conn = Connection::open_with_flags(
            path,
            flags | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        conn.pragma_update(None, "foreign_keys", true)?;
        Ok(conn)
    }

    /// Trusted host API. Never return this handle through the client protocol.
    pub fn acquire_goal_host(&self, workspace_id: &str, kind: HostKind) -> Result<WorkspaceDb> {
        let conn = self.goal_connection(workspace_id, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        WorkspaceDb::goal_host_connection(conn).acquire_goal_host(kind)
    }

    pub fn reconcile_goal_host(&self, workspace_id: &str, stamp: Stamp) -> Result<()> {
        let conn = self.goal_connection(workspace_id, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        WorkspaceDb::goal_host_connection(conn).reconcile_goal_host(stamp)
    }

    pub fn goal_frame(&self, workspace_id: &str, after: Option<&Cursor>) -> Result<Frame> {
        let mut conn = self.goal_connection(workspace_id, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        commands::frame(&mut conn, after)
    }

    pub fn apply_goal_command(&self, workspace_id: &str, command: &Command) -> Result<Receipt> {
        let mut conn = self.goal_connection(workspace_id, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        let receipt = commands::apply(&mut conn, command)?;
        // This is only a wakeup. Receipts may be replayed and broadcasts may lag.
        let _ = self
            .event_tx
            .send(crate::models::RuntimeEvent::GoalsChanged {
                workspace_id: workspace_id.to_owned(),
            });
        Ok(receipt)
    }
}
