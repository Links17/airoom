use super::*;
use crate::db::goals::{
    current_version,
    reports::{import_report, Expected},
    supervision,
};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

pub(in crate::db::goals) fn migrate(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS technical_batches(
        seq INTEGER PRIMARY KEY, id TEXT NOT NULL UNIQUE,
        goal TEXT NOT NULL,revision INTEGER NOT NULL,plan TEXT NOT NULL,
        FOREIGN KEY(goal,revision) REFERENCES goal_revisions(goal_id,revision));
        CREATE INDEX IF NOT EXISTS batches_by_revision ON technical_batches(goal,revision,seq);
        CREATE TABLE IF NOT EXISTS technical_claims(
        batch TEXT NOT NULL REFERENCES technical_batches(id),criterion INTEGER NOT NULL,
        ticket TEXT UNIQUE NOT NULL,PRIMARY KEY(batch,criterion));
        CREATE TABLE IF NOT EXISTS technical_results(
        batch TEXT NOT NULL REFERENCES technical_batches(id),criterion INTEGER NOT NULL,
        record TEXT NOT NULL,PRIMARY KEY(batch,criterion));",
    )?;
    critique::migrate(db)?;
    reconcile::migrate(db)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Batch {
    id: Uuid,
    plan: Plan,
}
impl Batch {
    pub fn id(&self) -> Uuid {
        self.id
    }
    pub fn plan(&self) -> &Plan {
        &self.plan
    }
    pub fn reference(&self, criterion: usize) -> String {
        format!("verification/{}/{}", self.id, criterion)
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResultRecord {
    pub origin: Uuid,
    pub invocation: String,
    pub ticket: Uuid,
    pub checkout: String,
    pub generation: i64,
    pub mode: Mode,
    pub unit: String,
    pub evidence: Evidence,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub records: Vec<ResultRecord>,
    pub missing: BTreeSet<usize>,
    pub failed: BTreeSet<usize>,
}
impl Status {
    /// Observation only. Use Scheduler::verified_candidate to check cleanup and current Git identity.
    pub fn technically_passed(&self) -> bool {
        !self.records.is_empty() && self.missing.is_empty() && self.failed.is_empty()
    }
}

pub(super) fn latest(db: &Connection, goal: &str, revision: i64) -> Result<Option<Batch>> {
    let row:Option<(String,String)>=db.query_row(
        "SELECT id,plan FROM technical_batches WHERE goal=?1 AND revision=?2 ORDER BY seq DESC LIMIT 1",
        params![goal,revision],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
    row.map(|(id, json)| {
        let id = Uuid::parse_str(&id)
            .map_err(|_| AiRoomError::InvalidInput("invalid verification generation".into()))?;
        // Plans are constructed by the host, never deserialized from a client.
        #[derive(Deserialize)]
        struct Stored {
            goal: String,
            revision: i64,
            candidate: Candidate,
            checks: Vec<Check>,
        }
        let saved: Stored = serde_json::from_str(&json)?;
        let plan = Plan {
            goal: saved.goal,
            revision: saved.revision,
            candidate: saved.candidate,
            checks: saved.checks,
        };
        if plan.goal() != (goal, revision) {
            return invalid("verification plan identity changed");
        }
        Ok(Batch { id, plan })
    })
    .transpose()
}

pub(in crate::db::goals) fn require(db: &Connection, b: &Batch) -> Result<()> {
    let (goal, revision) = b.plan.goal();
    if current_version(db, goal)?.1 != revision || latest(db, goal, revision)?.as_ref() != Some(b) {
        return invalid("superseded verification plan");
    }
    Ok(())
}

pub(super) fn records(db: &Connection, b: &Batch) -> Result<Vec<ResultRecord>> {
    let mut stmt =
        db.prepare("SELECT record FROM technical_results WHERE batch=?1 ORDER BY criterion")?;
    let rows = stmt.query_map([b.id.to_string()], |r| r.get::<_, String>(0))?;
    rows.map(|v| Ok(serde_json::from_str(&v?)?)).collect()
}

fn insert(db: &Connection, b: &Batch, r: &ResultRecord) -> Result<()> {
    db.execute(
        "INSERT INTO technical_results(batch,criterion,record) VALUES(?1,?2,?3)",
        params![
            b.id.to_string(),
            r.evidence.criterion,
            serde_json::to_string(r)?
        ],
    )?;
    Ok(())
}

impl WorkspaceDb {
    /// Reopen the most recent host-pinned plan. Never resume an older batch
    /// by SHA alone. A changed environment may invalidate just one check.
    pub fn verification_batch(&self, goal: &str, revision: i64) -> Result<Option<Batch>> {
        let db = self.goals_mutex()?;
        latest(&db, goal, revision)
    }

    /// Supply the last observed batch ID for compare-and-swap. Even a
    /// repeated plan gets a new generation. Only unchanged passing checks
    /// can carry forward, and retain their original ticket and source batch.
    pub(crate) fn install_verification(
        &self,
        goal: &GoalSnapshot,
        plan: Plan,
        expected: Option<Uuid>,
        settled: &std::collections::BTreeMap<Uuid, String>,
        aborted: &BTreeSet<Uuid>,
    ) -> Result<Batch> {
        if plan.goal() != (&goal.id[..], goal.revision)
            || !self.scheduler_ready(&goal.id, goal.revision)?
        {
            return invalid("verification needs an active host and current goal");
        }
        validate_checks(&plan.checks, goal.spec.criteria.len())?;
        let mut guard = self.goals_mutex()?;
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        supervision::running(&tx, &goal.id, goal.revision)?;
        let previous = latest(&tx, &goal.id, goal.revision)?;
        if previous.as_ref().map(Batch::id) != expected
            || crate::db::goals::load_snapshot(&tx, &goal.id, None)? != *goal
        {
            return invalid("verification plan changed during preparation");
        }
        // A room signoff is valid for one verification generation. Keep
        // its historical evidence but require a new verification and event.
        tx.execute(
            "UPDATE goal_room_runs SET verified_version=NULL WHERE trace IN
            (SELECT trace FROM resident_writers WHERE goal_id=?1 AND revision=?2)",
            params![goal.id, goal.revision],
        )?;
        let batch = Batch {
            id: Uuid::new_v4(),
            plan,
        };
        tx.execute(
            "INSERT INTO technical_batches(id,goal,revision,plan) VALUES(?1,?2,?3,?4)",
            params![
                batch.id.to_string(),
                goal.id,
                goal.revision,
                serde_json::to_string(&batch.plan)?
            ],
        )?;
        if let Some(old) = previous {
            critique::supersede(&tx, &old, aborted)?;
            let stale = old.plan.stale(&batch.plan);
            for r in records(&tx, &old)? {
                if settled.get(&r.ticket) == Some(&r.evidence.digest)
                    && !stale.contains(&r.evidence.criterion)
                    && r.evidence.outcome == Outcome::Passed
                {
                    insert(&tx, &batch, &r)?;
                }
            }
        }
        tx.commit()?;
        Ok(batch)
    }

    pub fn verification_status(&self, b: &Batch) -> Result<Status> {
        let mut guard = self.goals_mutex()?;
        let tx = guard.transaction()?;
        require(&tx, b)?;
        let records = records(&tx, b)?;
        let mut missing: BTreeSet<_> = b.plan.checks.iter().map(|c| c.criterion).collect();
        let mut failed = BTreeSet::new();
        for r in &records {
            let e = &r.evidence;
            match e.outcome {
                Outcome::Failed => {
                    failed.insert(e.criterion);
                    missing.remove(&e.criterion);
                }
                Outcome::Passed => {
                    missing.remove(&e.criterion);
                }
                Outcome::NotRun => {}
            }
        }
        Ok(Status {
            records,
            missing,
            failed,
        })
    }

    /// Claim before the first runner call. A lost callback requires a new
    /// batch after supervision, never a second run on the same assignment.
    pub(crate) fn claim_verification(
        &self,
        b: &Batch,
        criterion: usize,
        ticket: Uuid,
    ) -> Result<()> {
        let mut guard = self.goals_mutex()?;
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        require(&tx, b)?;
        supervision::running(&tx, &b.plan.goal, b.plan.revision)?;
        if tx.execute("INSERT INTO technical_claims(batch,criterion,ticket)
            SELECT ?1,?2,?3 WHERE NOT EXISTS(SELECT 1 FROM technical_results WHERE batch=?1 AND criterion=?2)
            ON CONFLICT DO NOTHING",
            params![b.id.to_string(),criterion,ticket.to_string()])?!=1{
            return invalid("verification already claimed or completed")
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn record_verification(
        &self,
        b: &Batch,
        criterion: usize,
        ticket: Uuid,
        lease: &crate::db::goals::leases::Lease,
        report: Report,
    ) -> Result<ResultRecord> {
        let check =
            b.plan.checks.get(criterion).ok_or_else(|| {
                AiRoomError::InvalidInput("unknown verification criterion".into())
            })?;
        let c = &b.plan.candidate;
        if lease.owner != ticket.to_string()
            || lease.identity.baseline != c.sha
            || check.criterion != criterion
        {
            return invalid("verification lease does not match this candidate");
        }
        if Invocation::new(b, criterion, ticket, lease)?.id() != report.invocation {
            return invalid("receipt belongs to a different verification run");
        }
        let pin = Expected {
            criterion,
            candidate_sha: &c.sha,
            environment: &check.environment,
            verifier_version: &check.verifier_version,
            digest: &report.digest,
            artifact_ref: &report.artifact_ref,
        };
        let evidence = import_report(&pin, &report.bytes)?;
        if !supports(check.risk, report.mode)
            && !(report.mode == Mode::Unavailable && evidence.outcome == Outcome::NotRun)
        {
            return invalid("report lacks required live evidence");
        }
        let record = ResultRecord {
            origin: b.id,
            invocation: report.invocation,
            ticket,
            checkout: lease.identity.workspace.clone(),
            generation: lease.generation,
            mode: report.mode,
            unit: check.unit.clone(),
            evidence,
        };
        let mut guard = self.goals_mutex()?;
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        require(&tx, b)?;
        supervision::running(&tx, &b.plan.goal, b.plan.revision)?;
        let owned:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM technical_claims WHERE batch=?1 AND criterion=?2 AND ticket=?3)",
            params![b.id.to_string(),criterion,ticket.to_string()],|r|r.get(0))?;
        if !owned {
            return invalid("verification claim mismatch");
        }
        insert(&tx, b, &record)?;
        tx.commit()?;
        Ok(record)
    }
}
