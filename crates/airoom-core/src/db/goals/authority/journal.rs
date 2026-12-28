use super::*;

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS goal_authority (
            singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
            generation INTEGER NOT NULL CHECK (generation >= 0),
            stamp TEXT
        );
        INSERT OR IGNORE INTO goal_authority (singleton, generation, stamp)
        VALUES (1, 0, NULL);
        CREATE TABLE IF NOT EXISTS goal_orphaned_attempts (
            trace TEXT NOT NULL PRIMARY KEY REFERENCES goal_attempts(trace)
        );",
    )?;
    Ok(())
}

pub(super) fn current(conn: &Connection) -> Result<Option<Stamp>> {
    let row: Option<(i64, Option<String>)> = conn
        .query_row(
            "SELECT generation, stamp FROM goal_authority WHERE singleton = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let (generation, encoded) = match row {
        Some(row) => row,
        None => return Err(invalid("goal authority row missing")),
    };
    let Some(encoded) = encoded else {
        return Ok(None);
    };
    let stamp: Stamp = serde_json::from_str(&encoded)?;
    if generation < 1 || stamp.generation != generation || stamp.instance == Uuid::nil() {
        return Err(invalid("invalid goal authority stamp"));
    }
    Ok(Some(stamp))
}

pub(super) fn claim(conn: &Connection, kind: HostKind) -> Result<Stamp> {
    if current(conn)?.is_some() {
        return Err(invalid("goal authority already occupied"));
    }
    let generation: i64 = match conn
        .query_row(
            "SELECT generation FROM goal_authority WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .optional()?
    {
        Some(generation) => generation,
        None => return Err(invalid("goal authority row missing")),
    };
    let Some(next_generation) = generation.checked_add(1) else {
        return Err(invalid("goal authority generation overflow"));
    };
    let stamp = Stamp {
        generation: next_generation,
        instance: Uuid::new_v4(),
        kind,
    };
    let encoded = serde_json::to_string(&stamp)?;
    let changed = conn.execute(
        "UPDATE goal_authority
         SET generation = ?1, stamp = ?2
         WHERE singleton = 1 AND stamp IS NULL AND generation = ?3",
        params![next_generation, encoded, generation],
    )?;
    if changed != 1 {
        return Err(invalid("goal authority claim conflict"));
    }
    Ok(stamp)
}

pub(super) fn clear(conn: &Connection, expected: Stamp) -> Result<()> {
    let Some(stamp) = current(conn)? else {
        return Err(invalid("goal authority is empty"));
    };
    if stamp != expected {
        return Err(invalid("goal authority stamp mismatch"));
    }
    let changed = conn.execute(
        "UPDATE goal_authority
         SET stamp = NULL
         WHERE singleton = 1 AND generation = ?1 AND stamp IS NOT NULL",
        params![expected.generation],
    )?;
    if changed != 1 {
        return Err(invalid("goal authority clear conflict"));
    }
    Ok(())
}
