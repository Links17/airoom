use super::*;

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS goal_dispatches(
        trace TEXT PRIMARY KEY NOT NULL REFERENCES goal_attempts(trace),
        id TEXT UNIQUE NOT NULL, state_json TEXT NOT NULL
    );",
    )?;
    Ok(())
}

// All event processing runs in the caller's immediate transaction.
pub(super) fn save(tx: &Transaction<'_>, state: &Dispatch) -> Result<()> {
    // SQLite fires the goal feed trigger even on identical UPDATEs. Skip
    // those writes without treating a lost dispatch as successful replay.
    let json = serde_json::to_string(state)?;
    let changed = tx.execute(
        "UPDATE goal_dispatches SET state_json=?2 WHERE trace=?1 AND state_json<>?2",
        params![state.trace, json],
    )?;
    if changed == 0
        && !tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM goal_dispatches WHERE trace=?1 AND state_json=?2)",
            params![state.trace, json],
            |row| row.get::<_, bool>(0),
        )?
    {
        return Err(invalid("lost writer dispatch"));
    }
    Ok(())
}

pub(super) fn register(tx: &Transaction<'_>, trace: &str, limits: Limits, now: i64) -> Result<()> {
    let row = tx
        .query_row(
            "SELECT w.goal_id,w.revision,w.binding_id,h.lease_generation
             FROM resident_writers w LEFT JOIN resident_handoffs h ON h.successor=w.trace
             WHERE w.trace=?1",
            params![trace],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                ))
            },
        )
        .optional()?;
    let (goal, revision, binding, generation) = row.ok_or_else(|| invalid("writer"))?;
    let owner = Uuid::parse_str(&binding).map_err(|_| invalid("owner"))?;
    let dispatch = Dispatch {
        id: Uuid::new_v4(),
        trace: trace.to_string(),
        owner,
        goal,
        revision,
        generation,
        limits,
        created_ms: now,
        ack_ms: None,
        evidence: None,
        progress_ms: None,
        terminal_ms: None,
        success: None,
        delivered_ms: None,
        decision: None,
        decided_ms: None,
    };
    let state = serde_json::to_string(&dispatch)?;
    tx.execute(
        "INSERT INTO goal_dispatches(trace,id,state_json) VALUES (?1,?2,?3)",
        params![trace, dispatch.id.to_string(), state],
    )?;
    Ok(())
}

pub(in crate::db::goals) fn load(conn: &Connection, trace: &str) -> Result<Option<Dispatch>> {
    let row = conn
        .query_row(
            "SELECT id,trace,state_json FROM goal_dispatches WHERE trace=?1",
            params![trace],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((id, stored_trace, state)) = row else {
        return Ok(None);
    };
    Ok(Some(decode(&id, &stored_trace, &state)?))
}

pub(super) fn decode(id: &str, trace: &str, state: &str) -> Result<Dispatch> {
    let dispatch: Dispatch = serde_json::from_str(state)?;
    if dispatch.id.to_string() != id || dispatch.trace != trace {
        return Err(invalid("dispatch"));
    }
    Ok(dispatch)
}
