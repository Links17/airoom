//! Durable action claims. Blank or lost acknowledgements are never a
//! second execution grant. A queue entry stays open until terminal proof.
use super::*;
use crate::db::goals::{repair_store, verification::digest, GoalSnapshot};
use rusqlite::{params, Connection, OptionalExtension};

pub(in crate::db::goals) fn migrate(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS goal_delivery_operations(
        seq INTEGER PRIMARY KEY, operation TEXT UNIQUE NOT NULL,
        goal TEXT NOT NULL, revision INTEGER NOT NULL,
        identity TEXT UNIQUE NOT NULL, request TEXT NOT NULL,
        receipt TEXT, pending INTEGER NOT NULL,
        FOREIGN KEY(goal,revision) REFERENCES goal_revisions(goal_id,revision));
        CREATE UNIQUE INDEX IF NOT EXISTS one_unresolved_delivery
        ON goal_delivery_operations(goal) WHERE pending=1;
        CREATE TABLE IF NOT EXISTS goal_review_feedback(
        seq INTEGER PRIMARY KEY, goal TEXT NOT NULL, revision INTEGER NOT NULL,
        identity TEXT UNIQUE NOT NULL, record TEXT NOT NULL,
        FOREIGN KEY(goal,revision) REFERENCES goal_revisions(goal_id,revision));",
    )?;
    Ok(())
}
pub(super) fn invalid(s: &str) -> AiRoomError {
    AiRoomError::InvalidInput(s.into())
}
fn hash(s: &impl Serialize) -> Result<String> {
    Ok(digest(&serde_json::to_vec(s)?))
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Pin {
    pub goal: String,
    pub revision: i64,
    pub version: i64,
    pub batch: Uuid,
    pub writer: String,
    pub evidence: Vec<String>,
    pub decisions: Vec<String>,
    pub policy: Policy,
}
impl Pin {
    pub(super) fn new(
        db: &Connection,
        g: &GoalSnapshot,
        r: &reconcile::Reconciliation,
        p: &Policy,
    ) -> Result<Self> {
        let mut stmt=db.prepare("SELECT generation,key_json,answer_json FROM goal_decisions
            WHERE goal_id=?1 AND revision=?2 AND answer_json IS NOT NULL ORDER BY criterion,question")?;
        let mut decisions = Vec::new();
        for row in stmt.query_map(params![g.id, g.revision], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })? {
            decisions.push(hash(&row?)?);
        }
        Ok(Self {
            goal: g.id.clone(),
            revision: g.revision,
            version: g.version,
            batch: r.batch,
            writer: r.writer.clone(),
            evidence: r
                .criteria
                .iter()
                .map(|a| a.evidence.digest.clone())
                .collect(),
            decisions,
            policy: p.clone(),
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Operation {
    pub id: Uuid,
    pub pin: Pin,
    pub action: Action,
    pub pull: Option<u64>,
    pub integration: Option<Integration>,
    pub approval: Option<Review>,
}
impl Operation {
    /// Stable across retries, reconnects, and refreshed approval policies.
    /// A policy change alone must never authorize a duplicate write.
    fn identity(&self) -> Result<String> {
        let r = &self.pin.policy.route;
        hash(&(
            &r.repository.to_ascii_lowercase(),
            &r.source,
            &r.target,
            &r.head,
            self.action,
            self.pull,
        ))
    }
    pub fn fingerprint(&self) -> Result<String> {
        hash(self)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ResultKind {
    Published,
    Opened { number: u64 },
    ReviewRequested { reviewer: String },
    Queued,
    Integrated { merge_sha: String },
    Denied,
}
/// The adapter must authenticate the provider, verify every observed
/// identity against the original request and echo its exact fingerprint.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Receipt {
    pub operation: Uuid,
    pub fingerprint: String,
    pub result: ResultKind,
}
impl Receipt {
    fn validate(&self, op: &Operation) -> Result<()> {
        use ResultKind::*;
        let ok = match (&self.result, op.action) {
            (Denied, _) => true,
            (Published, Action::Publish) => op.pull.is_none(),
            (Opened { number }, Action::Open) => *number > 0 && op.pull.is_none(),
            (ReviewRequested { reviewer }, Action::RequestReview) => {
                op.pull.is_some_and(|n| n > 0) && reviewer == &op.pin.policy.reviewer
            }
            (Queued, Action::Merge) => op.pin.policy.method == MergeMethod::Queue,
            (Integrated { merge_sha }, Action::Merge) => {
                valid_sha(merge_sha)
                    && merge_sha.len() == op.pin.policy.route.head.len()
                    && merge_sha != &op.pin.policy.route.base
            }
            _ => false,
        };
        if op.action == Action::Merge
            && (!op.pull.is_some_and(|n| n > 0)
                || op.integration.is_none()
                || !matches!(&op.approval,Some(Review::Approved{reviewer,head}) if reviewer==&op.pin.policy.reviewer && head==&op.pin.policy.route.head))
        {
            return Err(invalid("missing merge evidence"));
        }
        if !ok || self.operation != op.id || self.fingerprint != op.fingerprint()? {
            return Err(invalid(
                "platform acknowledgement does not match delivery operation",
            ));
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Recorded {
    pub operation: Operation,
    pub receipt: Option<Receipt>,
}
impl Recorded {
    pub fn pull_number(&self) -> Option<u64> {
        match self.receipt.as_ref().map(|r| &r.result) {
            Some(ResultKind::Opened { number }) => Some(*number),
            _ => self.operation.pull,
        }
    }
    pub fn pull_url(&self) -> Option<String> {
        self.pull_number().map(|n| {
            format!(
                "https://github.com/{}/pull/{n}",
                self.operation.pin.policy.route.repository
            )
        })
    }
    pub fn result(&self) -> Option<&ResultKind> {
        self.receipt.as_ref().map(|r| &r.result)
    }
}
fn decode(r: (String, Option<String>)) -> Result<Recorded> {
    Ok(Recorded {
        operation: serde_json::from_str(&r.0)?,
        receipt: r.1.map(|s| serde_json::from_str(&s)).transpose()?,
    })
}
fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<(String, Option<String>)> {
    Ok((r.get(0)?, r.get(1)?))
}
pub(super) fn pending(db: &Connection, id: &str) -> Result<Option<Recorded>> {
    db.query_row(
        "SELECT request,receipt FROM goal_delivery_operations WHERE goal=?1 AND pending=1",
        [id],
        row,
    )
    .optional()?
    .map(decode)
    .transpose()
}
pub(super) fn history(db: &Connection, id: &str, revision: i64) -> Result<Vec<Recorded>> {
    let mut stmt=db.prepare("SELECT request,receipt FROM goal_delivery_operations WHERE goal=?1 AND revision=?2 ORDER BY seq")?;
    let rows = stmt.query_map(params![id, revision], row)?;
    rows.map(|r| decode(r?)).collect()
}

pub(super) enum Claim {
    First(Operation),
    Existing(Recorded),
}
pub(super) fn claim(tx: &Connection, op: Operation) -> Result<Claim> {
    let key = op.identity()?;
    let added = tx.execute(
        "INSERT INTO goal_delivery_operations(operation,goal,revision,identity,request,pending)
        VALUES(?1,?2,?3,?4,?5,1) ON CONFLICT(identity) DO NOTHING",
        params![
            op.id.to_string(),
            op.pin.goal,
            op.pin.revision,
            key,
            serde_json::to_string(&op)?
        ],
    )?;
    if added == 1 {
        return Ok(Claim::First(op));
    }
    let prior = decode(tx.query_row(
        "SELECT request,receipt FROM goal_delivery_operations WHERE identity=?1",
        [key],
        row,
    )?)?;
    if prior.operation.pin.goal != op.pin.goal || prior.operation.pin.revision != op.pin.revision {
        return Err(invalid("another goal already owns this delivery action"));
    }
    Ok(Claim::Existing(prior))
}

impl WorkspaceDb {
    pub fn delivery_history(&self, goal: &str, revision: i64) -> Result<Vec<Recorded>> {
        let db = self.goals_mutex()?;
        history(&db, goal, revision)
    }

    pub(super) fn acknowledge(&self, receipt: Receipt) -> Result<Recorded> {
        let mut db = self.goals_mutex()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = receipt.operation.to_string();
        let mut prior = decode(tx.query_row(
            "SELECT request,receipt FROM goal_delivery_operations WHERE operation=?1",
            [&id],
            row,
        )?)?;
        receipt.validate(&prior.operation)?;
        if prior.receipt.as_ref() == Some(&receipt) {
            return Ok(prior);
        }
        if !matches!(prior.result(), None | Some(ResultKind::Queued)) {
            return Err(invalid("delivery already has a different terminal receipt"));
        }
        let changed = tx.execute(
            "UPDATE goal_delivery_operations SET receipt=?1,pending=?2 WHERE operation=?3",
            params![
                serde_json::to_string(&receipt)?,
                receipt.result == ResultKind::Queued,
                id
            ],
        )?;
        if changed != 1 {
            return Err(invalid("delivery acknowledgement was not recorded"));
        }
        prior.receipt = Some(receipt);
        tx.commit()?;
        Ok(prior)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum FeedbackRoute {
    Reproduce,
    Escalate,
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Feedback {
    pub pin: Pin,
    pub pull: u64,
    pub criterion: usize,
    pub finding_digest: String,
    pub remaining: u8,
    pub route: FeedbackRoute,
}
/// Persist a request to reproduce, not a failed technical check. A model
/// observation cannot change or reopen a terminal repair ledger.
pub(super) fn feedback(db: &Connection, pin: Pin, pull: u64, f: Finding) -> Result<Feedback> {
    if f.criterion >= pin.evidence.len() || f.digest.len() != 64 || !valid_sha(&f.digest) {
        return Err(invalid(
            "review feedback must identify a criterion and finding digest",
        ));
    }
    let key = hash(&(
        &pin.goal,
        pin.revision,
        &pin.policy.route.repository,
        &pin.policy.route.head,
        pull,
        f.criterion,
        &f.digest,
    ))?;
    let (remaining, route) = match repair_store::load(db, &pin.goal, pin.revision, f.criterion)? {
        None => (3, FeedbackRoute::Reproduce),
        Some((_, l, _)) => (
            l.remaining(),
            if l.terminal().is_some() || l.is_pending() || l.remaining() == 0 {
                FeedbackRoute::Escalate
            } else {
                FeedbackRoute::Reproduce
            },
        ),
    };
    let item = Feedback {
        pin,
        pull,
        criterion: f.criterion,
        finding_digest: f.digest,
        remaining,
        route,
    };
    let record = serde_json::to_string(&item)?;
    let changed = db.execute(
        "INSERT INTO goal_review_feedback(goal,revision,identity,record) VALUES(?1,?2,?3,?4)
         ON CONFLICT(identity) DO UPDATE SET record=excluded.record WHERE record<>excluded.record",
        params![item.pin.goal, item.pin.revision, key, record],
    )?;
    if changed == 0 {
        // The conditional upsert also skips an exact replay. Only that case
        // can report the feedback as available for a later repair.
        let same: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM goal_review_feedback
             WHERE goal=?1 AND revision=?2 AND identity=?3 AND record=?4)",
            params![item.pin.goal, item.pin.revision, key, record],
            |row| row.get(0),
        )?;
        if !same {
            return Err(invalid("review feedback was not recorded"));
        }
    }
    Ok(item)
}
impl WorkspaceDb {
    pub fn delivery_feedback(&self, goal: &str, revision: i64) -> Result<Vec<Feedback>> {
        let db = self.goals_mutex()?;
        let mut stmt = db.prepare(
            "SELECT record FROM goal_review_feedback WHERE goal=?1 AND revision=?2 ORDER BY seq",
        )?;
        let rows = stmt.query_map(params![goal, revision], |r| r.get::<_, String>(0))?;
        rows.map(|r| Ok(serde_json::from_str(&r?)?)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> Operation {
        Operation {
            id: Uuid::new_v4(),
            action: Action::Open,
            pull: None,
            integration: None,
            approval: None,
            pin: Pin {
                goal: "goal".into(),
                revision: 1,
                version: 2,
                batch: Uuid::new_v4(),
                writer: "writer".into(),
                evidence: vec!["a".repeat(64)],
                decisions: vec![],
                policy: Policy {
                    route: Route {
                        repository: "fixture/repo".into(),
                        target: "integration".into(),
                        source: "goals/test".into(),
                        head: "b".repeat(40),
                        base: "a".repeat(40),
                        risk: "low".into(),
                        policy_version: 1,
                    },
                    reviewer: "eng".into(),
                    allowed: BTreeSet::from([Action::Open]),
                    required: BTreeSet::new(),
                    method: MergeMethod::Merge,
                },
            },
        }
    }
    #[test]
    fn receipt_for_another_pull_or_action_is_rejected() {
        let mut op = sample();
        let make = |o: &Operation| Receipt {
            operation: o.id,
            fingerprint: o.fingerprint().unwrap(),
            result: ResultKind::Opened { number: 8 },
        };
        make(&op).validate(&op).unwrap();
        op.pull = Some(9);
        assert!(make(&op).validate(&op).is_err());
        op.action = Action::Merge;
        assert!(make(&op).validate(&op).is_err());
    }
    #[test]
    fn independent_claimants_cannot_repeat_one_operation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db");
        let db = Connection::open(&path).unwrap();
        db.execute_batch("CREATE TABLE goal_revisions(goal_id TEXT,revision INTEGER,PRIMARY KEY(goal_id,revision));INSERT INTO goal_revisions VALUES('goal',1);").unwrap();
        migrate(&db).unwrap();
        let op = sample();
        let claim_once = || {
            let mut conn = Connection::open(&path).unwrap();
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            let mut request = op.clone();
            request.id = Uuid::new_v4();
            let claim = claim(&tx, request).unwrap();
            tx.commit().unwrap();
            match claim {
                Claim::First(op) => (op.id, true),
                Claim::Existing(r) => (r.operation.id, false),
            }
        };
        let (a, b) = std::thread::scope(|s| {
            let a = s.spawn(claim_once);
            let b = s.spawn(claim_once);
            (a.join().unwrap(), b.join().unwrap())
        });
        assert_eq!(a.0, b.0);
        assert_ne!(a.1, b.1);
    }
}
