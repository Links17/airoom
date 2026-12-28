use crate::error::Result;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Prompt {
    pub id: String,
    pub criterion: usize,
    pub question: String,
    pub expires_ms: Option<i64>,
}

pub(in crate::db::goals) fn prompt_id(
    goal: &str,
    revision: i64,
    criterion: usize,
    question: &str,
    generation: i64,
) -> Result<String> {
    let encoded = serde_json::to_vec(&(goal, revision, criterion, question, generation))?;
    Ok(format!("{:x}", Sha256::digest(encoded)))
}

pub(in crate::db::goals) fn pending(
    conn: &Connection,
    goal: &str,
    revision: i64,
) -> Result<Vec<Prompt>> {
    let mut stmt = conn.prepare(
        "SELECT d.criterion, d.question, d.generation, dl.expires_ms
         FROM goal_decisions d
         LEFT JOIN goal_decision_deadlines dl
           ON dl.goal_id = d.goal_id
          AND dl.revision = d.revision
          AND dl.criterion = d.criterion
          AND dl.question = d.question
          AND dl.generation = d.generation
         WHERE d.goal_id = ?1
           AND d.revision = ?2
           AND d.answer_json IS NULL
         ORDER BY d.criterion, d.question",
    )?;

    let rows = stmt.query_map(params![goal, revision], |row| {
        Ok((
            row.get::<_, usize>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, Option<i64>>(3)?,
        ))
    })?;

    let mut prompts = Vec::new();
    for row in rows {
        let (criterion, question, generation, expires_ms) = row?;
        let id = prompt_id(goal, revision, criterion, &question, generation)?;

        prompts.push(Prompt {
            id,
            criterion,
            question,
            expires_ms,
        });
    }

    Ok(prompts)
}
