use super::*;
use std::collections::BTreeSet;

pub(super) fn cursor(conn: &Connection) -> Result<Cursor> {
    let stream: String = conn
        .query_row(
            "SELECT stream FROM goal_stream WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(|| invalid("missing goal stream"))?;
    let stream = Uuid::parse_str(&stream).map_err(|_| invalid("invalid stream"))?;
    let seq: i64 = conn.query_row("SELECT COALESCE(MAX(seq),0) FROM goal_events", [], |r| {
        r.get(0)
    })?;
    Ok(Cursor { stream, seq })
}

pub(super) fn frame(conn: &Connection, after: Option<&Cursor>) -> Result<Frame> {
    let cur = cursor(conn)?;
    let authority = super::super::authority::status(conn)?;
    if let Some(c) = after.filter(|c| c.stream == cur.stream && (0..=cur.seq).contains(&c.seq)) {
        let mut stmt = conn
            .prepare("SELECT seq,goal,version FROM goal_events WHERE seq > ?1 ORDER BY seq ASC")?;
        let events: Vec<Event> = stmt
            .query_map(params![c.seq], |r| {
                Ok(Event {
                    seq: r.get(0)?,
                    goal: r.get(1)?,
                    version: r.get(2)?,
                })
            })?
            .collect::<std::result::Result<_, _>>()?;
        if cur.seq - c.seq == events.len() as i64 {
            let ids: BTreeSet<_> = events.iter().map(|e| e.goal.as_str()).collect();
            let goals = ids
                .into_iter()
                .map(|id| state(conn, id))
                .collect::<Result<_>>()?;
            return Ok(Frame {
                authority,
                cursor: cur,
                reset: false,
                events,
                goals,
            });
        }
    }
    // Unknown workspace generation, invalid cursor or missing history.
    let mut stmt = conn.prepare("SELECT id FROM goals ORDER BY id")?;
    let ids: Vec<String> = stmt
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let goals = ids
        .iter()
        .map(|id| state(conn, id))
        .collect::<Result<_>>()?;
    Ok(Frame {
        authority,
        cursor: cur,
        reset: true,
        events: Vec::new(),
        goals,
    })
}
