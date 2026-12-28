//! Only a trusted host supplies business context and answers. Tickets are
//! not tool grants. A scope change invalidates the previous generation, even
//! when the original constraints are restored later.
mod expiry;
use super::{load_snapshot, stale_goal, GoalSnapshot, WorkspaceDb};
use crate::error::{AiRoomError, Result};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DecisionKey {
    pub criterion: usize,
    pub question: String,
    pub scope: String,
    pub risk: String,
    pub authority: String,
    pub constraints: String,
    pub kind: Kind,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Kind {
    Business,
    Ux,
    ToolApproval,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Answer {
    Choice(String),
    Declined,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Ticket {
    pub goal_id: String,
    pub revision: i64,
    pub generation: i64,
    pub key: DecisionKey,
    pub answer: Option<Answer>,
}

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS goal_decisions (
            goal_id TEXT NOT NULL,
            revision INTEGER NOT NULL,
            criterion INTEGER NOT NULL,
            question TEXT NOT NULL,
            generation INTEGER NOT NULL CHECK(generation > 0),
            key_json TEXT NOT NULL,
            answer_json TEXT,
            PRIMARY KEY (goal_id, revision, criterion, question),
            FOREIGN KEY (goal_id, revision)
                REFERENCES goal_revisions(goal_id, revision)
                ON DELETE CASCADE
        );
        "#,
    )?;
    expiry::migrate(conn)
}

fn invalid(msg: &str) -> AiRoomError {
    AiRoomError::InvalidInput(msg.to_string())
}

fn validate_key(key: &DecisionKey) -> Result<()> {
    if matches!(&key.kind, Kind::ToolApproval) {
        return Err(invalid("tool approval decisions are not accepted"));
    }
    for (name, value) in [
        ("question", &key.question),
        ("scope", &key.scope),
        ("risk", &key.risk),
        ("authority", &key.authority),
        ("constraints", &key.constraints),
    ] {
        if value.trim().is_empty() {
            return Err(invalid(&format!("blank decision field: {name}")));
        }
    }
    Ok(())
}

fn validate_answer(answer: &Answer) -> Result<()> {
    if let Answer::Choice(choice) = answer {
        if choice.trim().is_empty() {
            return Err(invalid("empty decision choice"));
        }
    }
    Ok(())
}

impl WorkspaceDb {
    pub fn request_decision(&self, goal: &GoalSnapshot, key: DecisionKey) -> Result<Ticket> {
        self.request_with_deadline(goal, key, None)
    }

    /// Bind a host deadline to a pending interaction. A repeated poll never
    /// extends the deadline. Renewal after expiry creates a fresh generation.
    pub fn request_decision_until(
        &self,
        goal: &GoalSnapshot,
        key: DecisionKey,
        expires_ms: i64,
    ) -> Result<Ticket> {
        self.request_with_deadline(goal, key, Some(expires_ms))
    }

    /// The host re-derives the current policy key independently of the
    /// returned ticket, even before another planning cycle observes a change.
    pub fn answer_decision(
        &self,
        goal: &GoalSnapshot,
        current_key: &DecisionKey,
        ticket: &Ticket,
        answer: Answer,
    ) -> Result<Ticket> {
        let mut conn = self.goals_mutex()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::answer_in(tx, goal, current_key, ticket, answer)
    }

    // The caller may have checked a room binding in this same transaction.
    // Changed policy retires the previous generation even on a rejected reply.
    pub(super) fn answer_in(
        tx: rusqlite::Transaction<'_>,
        goal: &GoalSnapshot,
        current_key: &DecisionKey,
        ticket: &Ticket,
        answer: Answer,
    ) -> Result<Ticket> {
        if ticket.goal_id != goal.id || ticket.revision != goal.revision {
            return Err(invalid("decision belongs to another goal or revision"));
        }
        let live = load_snapshot(&tx, &goal.id, None)?;
        if live.revision != goal.revision || live.version != goal.version {
            return Err(stale_goal());
        }
        super::supervision::running(&tx, &live.id, live.revision)?;
        if current_key != &ticket.key {
            // The host may be the first observer of a changed policy. Retire
            // only the exact stored generation, never a newer decision or an
            // unrelated question supplied by a delayed callback.
            if current_key.criterion == ticket.key.criterion
                && current_key.question == ticket.key.question
            {
                let saved: Option<String> = tx
                    .query_row(
                        "SELECT key_json FROM goal_decisions WHERE goal_id=?1 AND revision=?2
                     AND criterion=?3 AND question=?4 AND generation=?5",
                        params![
                            goal.id,
                            goal.revision,
                            ticket.key.criterion,
                            ticket.key.question,
                            ticket.generation
                        ],
                        |r| r.get(0),
                    )
                    .optional()?;
                if let Some(json) = saved {
                    if serde_json::from_str::<DecisionKey>(&json)? == ticket.key {
                        resolve(&tx, &live, current_key.clone(), None)?;
                        tx.commit()?;
                    }
                }
            }
            return Err(invalid("decision context changed"));
        }
        validate_answer(&answer)?;
        let receipt = resolve(
            &tx,
            &live,
            ticket.key.clone(),
            Some((ticket.generation, answer)),
        )?;
        tx.commit()?;
        Ok(receipt)
    }

    fn request_with_deadline(
        &self,
        goal: &GoalSnapshot,
        key: DecisionKey,
        expires_ms: Option<i64>,
    ) -> Result<Ticket> {
        let mut conn = self.goals_mutex()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let live = load_snapshot(&tx, &goal.id, None)?;
        if live.version != goal.version || live.revision != goal.revision {
            return Err(stale_goal());
        }
        super::supervision::running(&tx, &live.id, live.revision)?;
        let mut ticket = resolve(&tx, &live, key, None)?;
        if let Some(expires) = expires_ms {
            ticket = expiry::bind(&tx, &ticket, expires, chrono::Utc::now().timestamp_millis())?;
        }
        tx.commit()?;
        Ok(ticket)
    }
}

// Call within the same immediate transaction as the supervisor snapshot.
pub(super) fn resolve(
    tx: &rusqlite::Transaction<'_>,
    goal: &GoalSnapshot,
    key: DecisionKey,
    submitted: Option<(i64, Answer)>,
) -> Result<Ticket> {
    validate_key(&key)?;
    if key.criterion >= goal.spec.criteria.len() {
        return Err(invalid("decision criterion out of range"));
    }
    let row: Option<(i64, String, Option<String>)> = tx
        .query_row(
            "SELECT generation,key_json,answer_json FROM goal_decisions
         WHERE goal_id=?1 AND revision=?2 AND criterion=?3 AND question=?4",
            params![goal.id, goal.revision, key.criterion, key.question],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let mut ticket = Ticket {
        goal_id: goal.id.clone(),
        revision: goal.revision,
        generation: 1,
        key,
        answer: None,
    };
    if let Some((generation, json, answer)) = row {
        if serde_json::from_str::<DecisionKey>(&json)? == ticket.key {
            ticket.generation = generation;
            ticket.answer = answer.as_deref().map(serde_json::from_str).transpose()?;
            if let Some(choice) = &ticket.answer {
                validate_answer(choice)?
            }
            let Some((expected, new)) = submitted else {
                return Ok(ticket);
            };
            if expected != generation {
                return Err(invalid("stale decision ticket"));
            }
            if let Some(old) = &ticket.answer {
                if old != &new {
                    return Err(invalid("conflicting decision answer"));
                }
                return Ok(ticket);
            }
            if expiry::deadline(tx, &ticket)?
                .is_some_and(|end| chrono::Utc::now().timestamp_millis() >= end)
            {
                return Err(invalid("interaction expired"));
            }
            ticket.answer = Some(new);
        } else {
            if submitted.is_some() {
                return Err(invalid("decision scope changed"));
            }
            ticket.generation = generation
                .checked_add(1)
                .ok_or_else(|| invalid("decision generation exhausted"))?;
        }
    } else if submitted.is_some() {
        return Err(invalid("unknown decision ticket"));
    }

    let changed = tx.execute(
        "INSERT INTO goal_decisions(goal_id,revision,criterion,question,generation,key_json,answer_json)
         VALUES (?1,?2,?3,?4,?5,?6,?7)
         ON CONFLICT(goal_id,revision,criterion,question) DO UPDATE SET
         generation=excluded.generation,key_json=excluded.key_json,answer_json=excluded.answer_json",
        params![goal.id,goal.revision,ticket.key.criterion,ticket.key.question,ticket.generation,
            serde_json::to_string(&ticket.key)?,ticket.answer.as_ref().map(serde_json::to_string).transpose()?]
    )?;
    if changed != 1 {
        return Err(invalid("decision was not recorded"));
    }
    // Only actual changes reach this point. Polling an existing question or
    // replaying its recorded answer must preserve any later, fresh signoff.
    super::residents::rooms::decision_changed(tx, goal)?;
    Ok(ticket)
}
