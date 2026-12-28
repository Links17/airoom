//! A confirmed delivery is immutable. Release requests, their grants and
//! candidate evidence have independent identities for each selected target.
mod patch;
pub use patch::Grant;
mod verification;
use super::{
    journal::{history, invalid},
    *,
};
use crate::db::goals::{verification::digest, GoalSnapshot};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::BTreeMap;

pub(super) fn migrate(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS goal_backports(
        seq INTEGER PRIMARY KEY,id TEXT UNIQUE NOT NULL,
        repository TEXT NOT NULL,change_sha TEXT NOT NULL,target TEXT NOT NULL,
        goal TEXT NOT NULL,revision INTEGER NOT NULL,record TEXT NOT NULL,
        UNIQUE(repository,change_sha,target),
        FOREIGN KEY(goal,revision) REFERENCES goal_revisions(goal_id,revision));
        CREATE UNIQUE INDEX IF NOT EXISTS one_backport_per_child
        ON goal_backports(json_extract(record, '$.assignment.child'));",
    )?;
    Ok(())
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Target {
    pub owner: String,
    pub checks: BTreeSet<String>,
}
/// Explicit request authority. Empty by default. Never grants a checkout.
#[derive(Default)]
pub struct Allowlist {
    pub repository: String,
    pub operation: Uuid,
    pub version: u64,
    pub targets: BTreeMap<String, Target>,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub id: Uuid,
    pub source: Uuid,
    pub repository: String,
    pub pull: u64,
    pub merged: String,
    pub target: String,
    pub requirements: Target,
    pub version: u64,
}
impl Request {
    pub fn source_url(&self) -> String {
        format!("https://github.com/{}/pull/{}", self.repository, self.pull)
    }
    pub fn reference(&self) -> String {
        format!("backport/{}", self.id)
    }
    pub fn branch(&self) -> String {
        format!("goals/backport-{}", self.id)
    }
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Acknowledgement {
    pub request: Uuid,
    pub number: u64,
}
/// A trusted tracker searches the stable request ID. Lookup has no write authority.
pub trait Tracker {
    fn request(&mut self, r: &Request) -> Result<Option<Acknowledgement>>;
    fn lookup(&mut self, r: &Request) -> Result<Option<Acknowledgement>>;
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Stage {
    AwaitReceipt,
    Requested,
    Preparing {
        sha: String,
    },
    Conflict {
        tree: String,
        diagnostic: String,
        diff: Vec<u8>,
    },
    AlreadyPresent {
        tree: String,
    },
    Candidate {
        sha: String,
    },
    Verified {
        sha: String,
        batch: Uuid,
    },
    Merged {
        sha: String,
        pull: u64,
        operation: Uuid,
    },
    Declined {
        reason: String,
    },
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Assignment {
    pub ticket: Uuid,
    pub generation: i64,
    pub child: String,
    pub revision: i64,
    pub base: String,
    pub method: MergeMethod,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub goal: String,
    pub revision: i64,
    pub request: Request,
    pub acknowledgement: Option<Acknowledgement>,
    pub assignment: Option<Assignment>,
    pub stage: Stage,
}
impl Record {
    pub fn fingerprint(&self) -> Result<String> {
        Ok(digest(&serde_json::to_vec(self)?))
    }
}

// A valid payload for a sibling target is still wrong for this row. Read
// the selection key and payload in one snapshot, including on tracker retry.
const SELECT_RECORD: &str =
    "SELECT id,repository,change_sha,target,goal,revision,record FROM goal_backports";

fn decode(row: &rusqlite::Row<'_>) -> Result<Record> {
    let record: Record = serde_json::from_str(&row.get::<_, String>("record")?)?;
    let request = &record.request;
    if row.get::<_, String>("id")? != request.id.to_string()
        || row.get::<_, String>("repository")? != request.repository.to_ascii_lowercase()
        || row.get::<_, String>("change_sha")? != request.merged
        || row.get::<_, String>("target")? != request.target
        || row.get::<_, String>("goal")? != record.goal
        || row.get::<_, i64>("revision")? != record.revision
    {
        return Err(invalid("release record does not match its target key"));
    }
    let unassigned = matches!(
        record.stage,
        Stage::AwaitReceipt | Stage::Requested | Stage::Declined { .. }
    );
    if record.assignment.is_none() != unassigned {
        return Err(invalid("inconsistent release assignment"));
    }
    match (&record.stage, &record.acknowledgement) {
        (Stage::AwaitReceipt, None) => {}
        (Stage::AwaitReceipt, _) | (_, None) => {
            return Err(invalid("inconsistent release receipt state"))
        }
        (_, Some(ack)) if ack.request != request.id || ack.number == 0 => {
            return Err(invalid("unexpected request acknowledgement"));
        }
        _ => {}
    }
    Ok(record)
}

fn load(db: &Connection, id: Uuid) -> Result<Record> {
    let mut stmt = db.prepare(&format!("{SELECT_RECORD} WHERE id=?1"))?;
    let mut rows = stmt.query([id.to_string()])?;
    decode(rows.next()?.ok_or(rusqlite::Error::QueryReturnedNoRows)?)
}
fn save(db: &Connection, r: &Record) -> Result<()> {
    let req = &r.request;
    let changed = db.execute(
        "INSERT INTO goal_backports(id,repository,change_sha,target,goal,revision,record)
        VALUES(?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(id) DO UPDATE SET record=excluded.record",
        params![
            req.id.to_string(),
            req.repository.to_ascii_lowercase(),
            req.merged,
            req.target,
            r.goal,
            r.revision,
            serde_json::to_string(r)?
        ],
    )?;
    if changed != 1 {
        return Err(invalid("backport state was not recorded"));
    }
    Ok(())
}
fn source(db: &Connection, goal: &str, revision: i64, operation: Uuid) -> Result<Recorded> {
    history(db, goal, revision)?
        .into_iter()
        .find(|r| {
            r.operation.id == operation
                && r.operation.action == Action::Merge
                && matches!(r.result(), Some(ResultKind::Integrated { .. }))
        })
        .ok_or_else(|| invalid("confirmed integration required"))
}
fn authorized<'a>(allow: &'a Allowlist, r: &Request) -> Result<&'a Target> {
    let target = allow
        .targets
        .get(&r.target)
        .ok_or_else(|| invalid("target is not explicitly authorized"))?;
    if allow.operation != r.source
        || allow.repository != r.repository
        || allow.version != r.version
        || target != &r.requirements
    {
        return Err(invalid("release request authorization changed"));
    }
    Ok(target)
}
impl WorkspaceDb {
    pub fn backport(&self, id: Uuid) -> Result<Record> {
        let db = self.goals_mutex()?;
        load(&db, id)
    }
    pub fn backports(&self, goal: &str, revision: i64) -> Result<Vec<Record>> {
        let db = self.goals_mutex()?;
        let mut stmt = db.prepare(&format!(
            "{SELECT_RECORD} WHERE goal=?1 AND revision=?2 ORDER BY seq"
        ))?;
        let mut rows = stmt.query(params![goal, revision])?;
        let mut records = Vec::new();
        while let Some(row) = rows.next()? {
            records.push(decode(row)?);
        }
        Ok(records)
    }
    /// Commit before the first call. A dropped response, concurrent caller or
    /// restart may only look up the already assigned request.
    pub fn request_backport(
        &self,
        goal: &str,
        revision: i64,
        allow: &Allowlist,
        target: &str,
        tracker: &mut impl Tracker,
    ) -> Result<Record> {
        let _owner = self.execution_owner()?;
        let requirements = allow
            .targets
            .get(target)
            .ok_or_else(|| invalid("target missing from allowlist"))?;
        if allow.version == 0
            || !key(target)
            || target.starts_with("refs/")
            || target == "HEAD"
            || target.starts_with("goals/")
            || !key(&requirements.owner)
            || requirements.checks.is_empty()
            || requirements
                .checks
                .iter()
                .any(|c| c.trim().is_empty() || c.len() > 256 || c.chars().any(char::is_control))
        {
            return Err(invalid(
                "explicit target owner and required checks expected",
            ));
        }
        let (r, first) = {
            let mut db = self.goals_mutex()?;
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let origin = source(&tx, goal, revision, allow.operation)?;
            let route = &origin.operation.pin.policy.route;
            if route.repository != allow.repository
                || route.target == target
                || route.source == target
            {
                return Err(invalid("incorrect backport destination"));
            }
            let Some(ResultKind::Integrated { merge_sha }) = origin.result() else {
                return Err(invalid("no integration"));
            };
            let existing = {
                let mut stmt = tx.prepare(&format!(
                    "{SELECT_RECORD} WHERE repository=?1 AND change_sha=?2 AND target=?3"
                ))?;
                let mut rows = stmt.query(params![
                    route.repository.to_ascii_lowercase(),
                    merge_sha,
                    target
                ])?;
                rows.next()?.map(decode).transpose()?
            };
            if let Some(row) = existing {
                authorized(allow, &row.request)?;
                if origin.pull_number() != Some(row.request.pull) {
                    return Err(invalid("release request belongs to a different source PR"));
                }
                if row.goal != goal || row.revision != revision {
                    return Err(invalid("request belongs to a different goal"));
                }
                if row.stage != Stage::AwaitReceipt {
                    return Ok(row);
                }
                (row, false)
            } else {
                let row = Record {
                    goal: goal.into(),
                    revision,
                    request: Request {
                        id: Uuid::new_v4(),
                        source: allow.operation,
                        repository: allow.repository.clone(),
                        pull: origin
                            .pull_number()
                            .ok_or_else(|| invalid("missing source PR"))?,
                        merged: merge_sha.clone(),
                        target: target.into(),
                        requirements: requirements.clone(),
                        version: allow.version,
                    },
                    assignment: None,
                    acknowledgement: None,
                    stage: Stage::AwaitReceipt,
                };
                save(&tx, &row)?;
                tx.commit()?;
                (row, true)
            }
        };
        let reply = if first {
            tracker.request(&r.request)?
        } else {
            tracker.lookup(&r.request)?
        };
        let Some(ack) = reply else {
            return self.backport(r.request.id);
        };
        if ack.request != r.request.id || ack.number == 0 {
            return Err(invalid("unexpected request acknowledgement"));
        }
        let mut db = self.goals_mutex()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut current = load(&tx, r.request.id)?;
        if current.acknowledgement.as_ref() == Some(&ack) {
            return Ok(current);
        }
        if current != r {
            return Err(invalid("conflicting release request receipt"));
        }
        current.acknowledgement = Some(ack);
        current.stage = Stage::Requested;
        save(&tx, &current)?;
        tx.commit()?;
        Ok(current)
    }

    pub fn decline_backport(&self, expected: &Record, owner: &str, reason: &str) -> Result<Record> {
        let _authority = self.execution_owner()?;
        if owner != expected.request.requirements.owner
            || reason.trim().is_empty()
            || reason.len() > 512
            || reason.chars().any(char::is_control)
            || !matches!(expected.stage, Stage::Requested)
        {
            return Err(invalid("not an outstanding request for this owner"));
        }
        let mut next = expected.clone();
        next.stage = Stage::Declined {
            reason: reason.into(),
        };
        self.update_backport(expected, next)
    }
    fn update_backport(&self, expected: &Record, next: Record) -> Result<Record> {
        let mut db = self.goals_mutex()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if load(&tx, expected.request.id)? != *expected {
            return Err(invalid("target changed"));
        }
        save(&tx, &next)?;
        tx.commit()?;
        Ok(next)
    }
}

/// A release child must not skip the target's allowlist and required checks
/// by calling the ordinary delivery entry point with a different branch.
pub(super) fn require_scope(
    db: &Connection,
    goal: &str,
    p: &Policy,
    release: Option<Uuid>,
) -> Result<()> {
    let request: Option<String> = db
        .query_row(
            "SELECT id FROM goal_backports WHERE json_extract(record, '$.assignment.child')=?1",
            [goal],
            |row| row.get(0),
        )
        .optional()?;
    if request != release.map(|id| id.to_string())
        || (release.is_none() && p.route.source.starts_with("goals/backport-"))
    {
        return Err(invalid("dedicated backport delivery grant required"));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn source_fixture(
    host: &WorkspaceDb,
    goal: &GoalSnapshot,
    head: &str,
    merged: &str,
    method: MergeMethod,
) -> Uuid {
    let id = Uuid::new_v4();
    let base = &goal.spec.baseline_commit;
    let policy = Policy {
        route: Route {
            repository: "fixture/demo".into(),
            target: "integration".into(),
            source: "goals/source".into(),
            base: base.clone(),
            head: head.into(),
            risk: "low".into(),
            policy_version: 1,
        },
        reviewer: "eng".into(),
        allowed: BTreeSet::from([Action::Merge]),
        required: BTreeSet::from(["desktop".into()]),
        method,
    };
    let op = Operation {
        id,
        pin: Pin {
            goal: goal.id.clone(),
            revision: goal.revision,
            version: goal.version,
            batch: Uuid::new_v4(),
            writer: "fixture".into(),
            evidence: vec![],
            decisions: vec![],
            policy,
        },
        action: Action::Merge,
        pull: Some(12),
        integration: Some(Integration {
            head: head.into(),
            base: base.clone(),
            sha: merged.into(),
            passed: BTreeSet::from(["desktop".into()]),
        }),
        approval: Some(Review::Approved {
            reviewer: "eng".into(),
            head: head.into(),
        }),
    };
    let receipt = Receipt {
        operation: id,
        fingerprint: op.fingerprint().unwrap(),
        result: ResultKind::Integrated {
            merge_sha: merged.into(),
        },
    };
    let db = host.goals_mutex().unwrap();
    journal::claim(&db, op).unwrap();
    drop(db);
    host.acknowledge(receipt).unwrap();
    id
}
