use super::*;

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS goal_replacements (
            previous TEXT PRIMARY KEY NOT NULL REFERENCES goal_attempts(trace),
            successor TEXT NOT NULL UNIQUE REFERENCES goal_attempts(trace) DEFERRABLE INITIALLY DEFERRED,
            stopped_ms INTEGER NOT NULL,
            run_json TEXT NOT NULL,
            proof TEXT NOT NULL CHECK(length(proof) = 64),
            depth INTEGER NOT NULL CHECK(depth BETWEEN 1 AND 2),
            CHECK(previous <> successor)
        );
        "#,
    )?;
    Ok(())
}

pub(super) fn depth(conn: &Connection, trace: &str) -> Result<u8> {
    Ok(conn
        .query_row(
            "SELECT depth FROM goal_replacements WHERE successor = ?1",
            params![trace],
            |row| row.get::<_, u8>(0),
        )
        .optional()?
        .unwrap_or(0))
}

pub(super) fn link(
    tx: &Transaction<'_>,
    previous: &str,
    successor: &str,
    key: RunKey,
    proof: &str,
    now: i64,
) -> Result<()> {
    let valid_proof = proof.len() == 64
        && proof
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'));
    if !valid_proof {
        return Err(invalid("proof must be lowercase sha256 hex"));
    }
    if previous == successor {
        return Err(invalid("replacement traces must differ"));
    }
    let d = depth(tx, previous)?;
    if d >= MAX_RETRIES {
        return Err(invalid("replacement depth exceeded"));
    }
    let exists: i64 = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM goal_replacements WHERE previous = ?1 OR successor = ?1)",
        params![successor],
        |row| row.get(0),
    )?;
    if exists != 0 {
        return Err(invalid("successor already exists in replacement chain"));
    }
    let run_json = serde_json::to_string(&key)?;
    tx.execute(
        "INSERT INTO goal_replacements(previous, successor, stopped_ms, run_json, proof, depth) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![previous, successor, now, run_json, proof, i64::from(d) + 1],
    )?;
    Ok(())
}
