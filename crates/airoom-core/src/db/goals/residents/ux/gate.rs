//! A host can register a decision before submitting a visible unit.
//! Neither HTML nor a generic answer is a worker grant.
use super::super::{store, Role, WorkspaceDb};
use super::*;
use crate::db::goals::{
    decisions::{self, Answer, DecisionKey, Ticket},
    load_snapshot, supervision, GoalSnapshot,
};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub(in crate::db::goals::residents) fn migrate(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS goal_design_reviews(
        goal TEXT NOT NULL, revision INTEGER NOT NULL, unit TEXT NOT NULL,
        state TEXT NOT NULL,PRIMARY KEY(goal,revision,unit),
        FOREIGN KEY(goal,revision) REFERENCES goal_revisions(goal_id,revision)
    );
    CREATE TABLE IF NOT EXISTS goal_design_writers(
        trace TEXT PRIMARY KEY NOT NULL, goal TEXT NOT NULL, revision INTEGER NOT NULL,
        unit TEXT NOT NULL, version INTEGER NOT NULL,
        FOREIGN KEY(goal,revision,unit) REFERENCES goal_design_reviews(goal,revision,unit)
    );
    CREATE TABLE IF NOT EXISTS goal_visual_reports(
        batch TEXT PRIMARY KEY NOT NULL REFERENCES technical_batches(id),
        trace TEXT NOT NULL REFERENCES goal_design_writers(trace), report TEXT NOT NULL
    );",
    )?;
    Ok(())
}

pub struct Policy<'a> {
    pub unit: &'a str,
    pub paths: &'a [String],
    pub criterion: usize,
    pub rationale: &'a str,
    pub resident: Uuid,
    pub authority: Uuid,
    pub visible: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Review {
    pub unit: String,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub invalidation: Option<String>,
    pub version: u64,
    pub visible: bool,
    pub rationale: String,
    pub resident: Uuid,
    pub binding_version: i64,
    pub authority: Uuid,
    pub criterion: usize,
    pub digest: Option<String>,
    pub options: Vec<String>,
    pub ticket: Option<Ticket>,
    pub selected: Option<String>,
}

pub(super) fn load(
    db: &Connection,
    goal: &str,
    revision: i64,
    unit: &str,
) -> Result<Option<Review>> {
    let json: Option<String> = db
        .query_row(
            "SELECT state FROM goal_design_reviews
         WHERE goal=?1 AND revision=?2 AND unit=?3",
            params![goal, revision, unit],
            |r| r.get(0),
        )
        .optional()?;
    json.map(|j| Ok(serde_json::from_str(&j)?)).transpose()
}
fn save(db: &Connection, goal: &GoalSnapshot, r: &Review) -> Result<()> {
    let changed = db.execute(
        "INSERT INTO goal_design_reviews(goal,revision,unit,state) VALUES(?1,?2,?3,?4)
       ON CONFLICT(goal,revision,unit) DO UPDATE SET state=excluded.state",
        params![goal.id, goal.revision, r.unit, serde_json::to_string(r)?],
    )?;
    if changed != 1 {
        return Err(invalid("design review was not recorded"));
    }
    Ok(())
}
pub(super) fn ux_binding(db: &Connection, id: Uuid) -> Result<i64> {
    let binding = store::latest(db, id)?;
    if binding.mission.role != Role::Ux
        || !binding.enabled
        || binding
            .expires_ms
            .is_some_and(|end| chrono::Utc::now().timestamp_millis() >= end)
    {
        return Err(invalid("inactive UX resident"));
    }
    Ok(binding.version)
}
fn current(db: &Connection, goal: &GoalSnapshot) -> Result<()> {
    if load_snapshot(db, &goal.id, None)? != *goal {
        return Err(invalid("design goal changed"));
    }
    supervision::running(db, &goal.id, goal.revision)
}
impl WorkspaceDb {
    pub fn design_review(&self, goal: &str, revision: i64, unit: &str) -> Result<Option<Review>> {
        let db = self.goals_mutex()?;
        load(&db, goal, revision, unit)
    }
}
pub(super) fn ready(tx: &Connection, goal: &str, revision: i64, r: &Review) -> Result<bool> {
    if r.paths.is_empty() {
        return Ok(false);
    }
    if !r.visible {
        return Ok(true);
    }
    let (Some(t), Some(choice)) = (r.ticket.as_ref(), r.selected.clone()) else {
        return Ok(false);
    };
    if r.options.first() == Some(&choice) || !r.options.contains(&choice) {
        return Ok(false);
    }
    let binding = store::latest(tx, r.resident)?;
    if binding.version != r.binding_version
        || !binding.enabled
        || binding
            .expires_ms
            .is_some_and(|end| chrono::Utc::now().timestamp_millis() >= end)
    {
        return Ok(false);
    }
    Ok(tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM goal_decisions WHERE goal_id=?1 AND revision=?2
            AND criterion=?3 AND question=?4 AND generation=?5 AND key_json=?6 AND answer_json=?7)",
        params![
            goal,
            revision,
            t.key.criterion,
            t.key.question,
            t.generation,
            serde_json::to_string(&t.key)?,
            serde_json::to_string(&Answer::Choice(choice))?
        ],
        |row| row.get(0),
    )?)
}

impl WorkspaceDb {
    pub(crate) fn register_design(
        &self,
        goal: &GoalSnapshot,
        policy: Policy<'_>,
        expected: u64,
        comparison: Option<&Comparison<'_>>,
    ) -> Result<Review> {
        if !plain(policy.unit)
            || policy.paths.is_empty()
            || policy.paths.iter().collect::<BTreeSet<_>>().len() != policy.paths.len()
            || policy.paths.iter().any(|p| {
                !plain(p)
                    || p.contains('\\')
                    || p.split('/').any(|v| matches!(v, "" | "." | ".."))
                    || !goal.spec.allowed_scope.contains(p)
            })
            || !plain(policy.rationale)
            || policy.authority.is_nil()
            || policy.authority == policy.resident
            || policy.criterion >= goal.spec.criteria.len()
            || comparison
                .is_some_and(|c| !policy.visible || c.baseline != goal.spec.baseline_commit)
        {
            return Err(invalid("invalid UX scope or decision authority"));
        }
        let artifact = comparison.map(Comparison::render).transpose()?;
        let mut db = self.goals_mutex()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        current(&tx, goal)?;
        let prev = load(&tx, &goal.id, goal.revision, policy.unit)?;
        if !policy.visible && prev.as_ref().is_some_and(|p| p.visible) {
            return Err(invalid("re-plan visible work on a new revision"));
        }
        {
            let mut stmt = tx.prepare(
                "SELECT state FROM goal_design_reviews WHERE goal=?1 AND revision=?2 AND unit<>?3",
            )?;
            let rows = stmt.query_map(params![goal.id, goal.revision, policy.unit], |r| {
                r.get::<_, String>(0)
            })?;
            for row in rows {
                let other: Review = serde_json::from_str(&row?)?;
                if other.visible != policy.visible
                    && other.paths.iter().any(|p| policy.paths.contains(p))
                {
                    return Err(invalid("a path cannot be both internal and user-visible"));
                }
            }
        }
        let mut r = Review {
            unit: policy.unit.into(),
            paths: policy.paths.to_vec(),
            invalidation: prev.as_ref().and_then(|r| r.invalidation.clone()),
            version: expected,
            visible: policy.visible,
            rationale: policy.rationale.into(),
            resident: policy.resident,
            binding_version: ux_binding(&tx, policy.resident)?,
            authority: policy.authority,
            criterion: policy.criterion,
            digest: artifact.as_ref().map(|a| a.digest.clone()),
            options: artifact.map(|a| a.options).unwrap_or_default(),
            ticket: None,
            selected: None,
        };
        if prev.as_ref().map_or(0, |p| p.version) != expected {
            return Err(invalid("review changed"));
        }
        if let Some(old) = prev {
            let mut comparable = old.clone();
            comparable.ticket = None;
            comparable.selected = None;
            if r == comparable {
                return Ok(old);
            }
            r.invalidation = Some(format!(
                "Design v{} superseded by a change to its scope, review policy or comparison.",
                old.version
            ));
        }
        r.version = expected
            .checked_add(1)
            .ok_or_else(|| invalid("design version exhausted"))?;
        if let Some(digest) = &r.digest {
            let key = DecisionKey {
                criterion: r.criterion,
                question: format!("Choose a layout for {}", r.unit),
                scope: r.unit.clone(),
                risk: r.rationale.clone(),
                authority: r.authority.to_string(),
                constraints: format!(
                    "{} {digest} {:x}",
                    r.version,
                    Sha256::digest(serde_json::to_vec(&r.paths)?)
                ),
                kind: decisions::Kind::Ux,
            };
            r.ticket = Some(decisions::resolve(&tx, goal, key, None)?);
        }
        save(&tx, goal, &r)?;
        tx.commit()?;
        Ok(r)
    }

    /// Revoke an in-flight design without releasing its resources or
    /// pretending the worker stopped. Re-plan held work on a fresh revision.
    pub fn withdraw_design(
        &self,
        goal: &GoalSnapshot,
        expected: &Review,
        actor: Uuid,
        reason: &str,
    ) -> Result<Review> {
        let mut db = self.goals_mutex()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        current(&tx, goal)?;
        let mut r = load(&tx, &goal.id, goal.revision, &expected.unit)?
            .ok_or_else(|| invalid("missing design"))?;
        if &r != expected
            || actor != r.authority
            || !plain(reason)
            || !r.visible
            || r.digest.is_none()
        {
            return Err(invalid("invalid design withdrawal"));
        }
        r.version = r
            .version
            .checked_add(1)
            .ok_or_else(|| invalid("design version exhausted"))?;
        r.ticket = None;
        r.digest = None;
        r.selected = None;
        r.options.clear();
        r.invalidation = Some(reason.into());
        save(&tx, goal, &r)?;
        tx.commit()?;
        Ok(r)
    }

    /// The host authenticates the actor. A repeated answer for the same
    /// generation is idempotent. The current path keeps implementation held.
    pub fn choose_design(
        &self,
        goal: &GoalSnapshot,
        expected: &Review,
        actor: Uuid,
        id: &str,
    ) -> Result<Review> {
        let mut db = self.goals_mutex()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        current(&tx, goal)?;
        let mut r = load(&tx, &goal.id, goal.revision, &expected.unit)?
            .ok_or_else(|| invalid("unknown design"))?;
        if r.authority != actor
            || r.version != expected.version
            || r.digest != expected.digest
            || ux_binding(&tx, r.resident)? != r.binding_version
            || !r.options.iter().any(|v| v == id)
        {
            return Err(invalid("unexpected design, actor or option"));
        }
        let t = r
            .ticket
            .as_ref()
            .ok_or_else(|| invalid("missing comparison"))?;
        let submitted = expected
            .ticket
            .as_ref()
            .ok_or_else(|| invalid("missing expected decision"))?;
        if submitted.goal_id != t.goal_id
            || submitted.revision != t.revision
            || submitted.key != t.key
            || submitted.generation != t.generation
        {
            return Err(invalid("choice belongs to a different decision"));
        }
        r.ticket = Some(decisions::resolve(
            &tx,
            goal,
            t.key.clone(),
            Some((t.generation, Answer::Choice(id.into()))),
        )?);
        r.selected = Some(id.into());
        save(&tx, goal, &r)?;
        tx.commit()?;
        Ok(r)
    }
}
