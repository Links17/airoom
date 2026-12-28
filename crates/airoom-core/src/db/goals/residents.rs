//! Opt-in definitions and workspace-local history. Mission fields and memory
//! are data. Only the trusted host can authenticate an editor or grant a run.
pub mod ux;

mod dispatch;
mod mission;
pub mod quality;
pub mod rooms;
mod store;
pub mod triage;
pub mod wake;

use super::{load_snapshot, WorkspaceDb};
pub use dispatch::{
    AppliedRepair, BugJob, RepairOutput, RepairPreview, RepairRequest, Verification,
};
pub use mission::{Completion, Escalation, Handoff, Mission, Role};
use serde::{Deserialize, Serialize};
pub use store::{Audit, Change};
use uuid::Uuid;

pub(super) fn migrate(conn: &rusqlite::Connection) -> crate::error::Result<()> {
    wake::migrate(conn)?;
    store::migrate(conn)?;
    ux::migrate(conn)?;
    dispatch::migrate(conn)?;
    rooms::migrate(conn)?;
    quality::migrate(conn)?;
    triage::migrate(conn)
}

/// Constructed by the host, never deserialized from a model or imported text.
pub struct Editor {
    pub actor: Uuid,
    pub can_edit: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Design {
    Compact,
    Accessible,
    Responsive,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Decision {
    Accepted,
    Declined,
}

/// No arbitrary issue bodies, worker text, filesystem paths or credentials.
/// Decision annotations cannot be redeemed as approvals.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum Memory {
    Design(Design),
    Decision {
        goal: Uuid,
        revision: i64,
        criterion: usize,
        decision: Decision,
    },
    Evidence {
        goal: Uuid,
        revision: i64,
        criterion: usize,
        digest: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub id: Uuid,
    pub version: i64,
    pub mission_revision: i64,
    pub memory_revision: i64,
    pub mission: Mission,
    pub memory: Vec<Memory>,
    pub enabled: bool,
    pub expires_ms: Option<i64>,
}
