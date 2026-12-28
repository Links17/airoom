use super::*;

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS goal_decision_deadlines (
            goal_id TEXT NOT NULL,
            revision INTEGER NOT NULL,
            criterion INTEGER NOT NULL,
            question TEXT NOT NULL,
            generation INTEGER NOT NULL,
            expires_ms INTEGER NOT NULL,
            PRIMARY KEY (goal_id, revision, criterion, question),
            FOREIGN KEY (goal_id, revision, criterion, question)
                REFERENCES goal_decisions (goal_id, revision, criterion, question)
                ON DELETE CASCADE
        );
        "#,
    )?;
    Ok(())
}

pub(super) fn deadline(conn: &Connection, t: &Ticket) -> Result<Option<i64>> {
    let expires: Option<i64> = conn
        .query_row(
            "SELECT expires_ms FROM goal_decision_deadlines \
             WHERE goal_id=?1 AND revision=?2 AND criterion=?3 AND question=?4 AND generation=?5",
            params![
                &t.goal_id,
                t.revision,
                t.key.criterion,
                &t.key.question,
                t.generation
            ],
            |r| r.get(0),
        )
        .optional()?;
    Ok(expires)
}

pub(super) fn bind(
    tx: &rusqlite::Transaction<'_>,
    t: &Ticket,
    expires_ms: i64,
    now: i64,
) -> Result<Ticket> {
    if t.answer.is_some() {
        return Ok(t.clone());
    }
    if expires_ms <= now {
        return Err(invalid("deadline must be in the future"));
    }
    let existing: Option<(i64, i64)> = tx
        .query_row(
            "SELECT generation, expires_ms FROM goal_decision_deadlines \
             WHERE goal_id=?1 AND revision=?2 AND criterion=?3 AND question=?4",
            params![&t.goal_id, t.revision, t.key.criterion, &t.key.question],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let mut rotate = false;
    if let Some((generation, exp)) = existing {
        if generation > t.generation {
            return Err(invalid("stale ticket generation"));
        }
        if generation == t.generation {
            if exp == expires_ms {
                return Ok(t.clone());
            }
            if now < exp {
                return Err(invalid("deadline immutable until expiry"));
            }
            rotate = true;
        }
    }
    let mut out = t.clone();
    if rotate {
        let next = t
            .generation
            .checked_add(1)
            .ok_or_else(|| invalid("generation overflow"))?;
        let changed = tx.execute(
            "UPDATE goal_decisions SET generation=?1 \
             WHERE goal_id=?2 AND revision=?3 AND criterion=?4 AND question=?5 AND generation=?6 AND answer_json IS NULL",
            params![
                next,
                &t.goal_id,
                t.revision,
                t.key.criterion,
                &t.key.question,
                t.generation
            ],
        )?;
        if changed != 1 {
            return Err(invalid("generation changed concurrently"));
        }
        out.generation = next;
    }
    tx.execute(
        "INSERT INTO goal_decision_deadlines \
         (goal_id, revision, criterion, question, generation, expires_ms) \
         VALUES (?1,?2,?3,?4,?5,?6) \
         ON CONFLICT(goal_id, revision, criterion, question) \
         DO UPDATE SET generation=excluded.generation, expires_ms=excluded.expires_ms",
        params![
            &out.goal_id,
            out.revision,
            out.key.criterion,
            &out.key.question,
            out.generation,
            expires_ms
        ],
    )?;
    Ok(out)
}
