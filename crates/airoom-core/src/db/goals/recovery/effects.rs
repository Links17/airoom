//! Pre-goal companion to the attempt journal. Synthetic tracker and channel
//! actions may precede a goal, so they have no worker trace or fake lease.
use super::super::intake::{require_report, ShadowAccess};
use super::{invalid, Connection, OptionalExtension, Result, TransactionBehavior, WorkspaceDb};
use rusqlite::params;
use uuid::Uuid;

pub(super) fn migrate(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS goal_report_effects(
        operation TEXT PRIMARY KEY NOT NULL,
        report TEXT NOT NULL REFERENCES goal_suggestions(id),
        kind TEXT NOT NULL CHECK(kind IN ('ticket','message')),
        destination TEXT NOT NULL,
        digest BLOB NOT NULL CHECK(length(digest)=32),
        object TEXT,
        UNIQUE(report,kind)
    );
    CREATE TABLE IF NOT EXISTS goal_effect_denials(
        report TEXT NOT NULL REFERENCES goal_suggestions(id),
        kind TEXT NOT NULL CHECK(kind IN ('ticket','message')),
        PRIMARY KEY(report,kind)
    );",
    )?;
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Destination {
    Tracker(Uuid),
    Channel(Uuid),
}
impl Destination {
    fn parts(self) -> (&'static str, Uuid) {
        match self {
            Self::Tracker(id) => ("ticket", id),
            Self::Channel(id) => ("message", id),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Intent<'a> {
    pub report: &'a str,
    pub target: Destination,
    pub digest: [u8; 32],
}

/// Constructed from the active host policy independently of the request.
/// A grant for the tracker can never send a channel notification.
pub struct Grant<'a> {
    pub approved: Intent<'a>,
    pub audience: Uuid,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Claim {
    Denied,
    Execute(Uuid),
    Reconcile(Uuid),
    Finished { operation: Uuid, object: Uuid },
}

/// Trusted result of a provider lookup or authenticated acknowledgement.
/// The object is an opaque host reference. Never store message bodies.
pub struct Evidence<'a> {
    pub intent: Intent<'a>,
    pub operation: Uuid,
    pub object: Uuid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Absent,
    Denied,
    Unconfirmed,
    Recorded,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Progress {
    pub ticket: State,
    pub message: State,
}

impl WorkspaceDb {
    /// A read grant exposes status only. No target, content, external object
    /// or execution key is included. Observation never claims an action.
    pub fn report_effects(&self, access: &ShadowAccess<'_>, report: &str) -> Result<Progress> {
        let mut db = self.goals_mutex()?;
        let tx = db.transaction()?;
        require_report(&tx, access, report)?;
        let status = |kind: &str| -> Result<State> {
            let recorded:Option<bool>=tx.query_row(
                "SELECT object IS NOT NULL FROM goal_report_effects WHERE report=?1 AND kind=?2",
                params![report,kind],|r|r.get(0)).optional()?;
            if let Some(done) = recorded {
                return Ok(if done {
                    State::Recorded
                } else {
                    State::Unconfirmed
                });
            }
            let denied: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM goal_effect_denials WHERE report=?1 AND kind=?2)",
                params![report, kind],
                |r| r.get(0),
            )?;
            Ok(if denied { State::Denied } else { State::Absent })
        };
        Ok(Progress {
            ticket: status("ticket")?,
            message: status("message")?,
        })
    }

    pub fn claim_report_effect(
        &self,
        access: &ShadowAccess<'_>,
        request: Intent<'_>,
        grant: Option<&Grant<'_>>,
    ) -> Result<Claim> {
        let mut db = self.goals_mutex()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        self.require_intake_host(&tx)?;
        let result = claim_in(&tx, access, request, grant)?;
        tx.commit()?;
        Ok(result)
    }

    /// Reconciliation can record a late receipt after intake was disabled.
    /// It cannot issue a new action, change targets or overwrite evidence.
    pub fn reconcile_report_effect(&self, proof: &Evidence<'_>) -> Result<()> {
        if proof.object.is_nil() {
            return Err(invalid("missing object reference"));
        }
        let mut db = self.goals_mutex()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        self.require_intake_host(&tx)?;
        let (kind, dest) = proof.intent.target.parts();
        if tx.execute(
            "UPDATE goal_report_effects SET object=?1
            WHERE operation=?2 AND report=?3 AND kind=?4 AND destination=?5 AND digest=?6
            AND (object IS NULL OR object=?1)",
            params![
                proof.object.to_string(),
                proof.operation.to_string(),
                proof.intent.report,
                kind,
                dest.to_string(),
                proof.intent.digest.as_slice()
            ],
        )? != 1
        {
            return Err(invalid("unmatched or conflicting report acknowledgement"));
        }
        tx.commit()?;
        Ok(())
    }
}

/// Used by authorized host workflows that must atomically bind the original
/// operation to a durable local handoff.
pub(in crate::db::goals) fn claim_in(
    tx: &rusqlite::Transaction<'_>,
    access: &ShadowAccess<'_>,
    request: Intent<'_>,
    grant: Option<&Grant<'_>>,
) -> Result<Claim> {
    require_report(tx, access, request.report)?;
    let (kind, dest) = request.target.parts();
    if dest.is_nil()
        || !grant.is_some_and(|g| g.approved == request && g.audience == access.audience)
        || !super::super::intake::ownership::allow_effect(tx, request.report)?
    {
        tx.execute(
            "INSERT INTO goal_effect_denials(report,kind) VALUES(?1,?2) ON CONFLICT DO NOTHING",
            params![request.report, kind],
        )?;

        return Ok(Claim::Denied);
    }
    let operation = Uuid::new_v4();
    let inserted = tx.execute(
        "INSERT INTO goal_report_effects(operation,report,kind,destination,digest)
            VALUES(?1,?2,?3,?4,?5) ON CONFLICT(report,kind) DO NOTHING",
        params![
            operation.to_string(),
            request.report,
            kind,
            dest.to_string(),
            request.digest.as_slice()
        ],
    )?;
    if inserted == 1 {
        return Ok(Claim::Execute(operation));
    }
    let prior: Option<(String, Option<String>)> = tx
        .query_row(
            "SELECT operation,object FROM goal_report_effects
            WHERE report=?1 AND kind=?2 AND destination=?3 AND digest=?4",
            params![
                request.report,
                kind,
                dest.to_string(),
                request.digest.as_slice()
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let (op, object) =
        prior.ok_or_else(|| invalid("report action already bound to different intent"))?;
    let operation = Uuid::parse_str(&op).map_err(|_| invalid("invalid operation"))?;
    match object {
        None => Ok(Claim::Reconcile(operation)),
        Some(id) => Ok(Claim::Finished {
            operation,
            object: Uuid::parse_str(&id).map_err(|_| invalid("invalid external object"))?,
        }),
    }
}
