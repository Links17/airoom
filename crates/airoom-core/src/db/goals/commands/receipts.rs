use super::*;
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS goal_command_receipts (
            id TEXT PRIMARY KEY NOT NULL,
            request_hash TEXT NOT NULL,
            receipt_json TEXT NOT NULL
        )",
    )?;
    Ok(())
}

pub(super) fn replay(conn: &Connection, cmd: &Command, hash: &str) -> Result<Option<Receipt>> {
    let id = cmd.id.to_string();

    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT request_hash, receipt_json
             FROM goal_command_receipts
             WHERE id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;

    let Some((stored_hash, receipt_json)) = row else {
        return Ok(None);
    };

    if stored_hash != hash {
        return Err(invalid("goal command id reused with a different payload"));
    }

    let receipt: Receipt = serde_json::from_str(&receipt_json)
        .map_err(|_| invalid("stored goal command receipt is invalid"))?;

    if receipt.id != cmd.id || receipt.goal != cmd.goal {
        return Err(invalid("stored receipt does not match command id and goal"));
    }

    Ok(Some(receipt))
}

pub(super) fn record(
    conn: &Connection,
    cmd: &Command,
    receipt: &Receipt,
    hash: &str,
) -> Result<()> {
    if receipt.id != cmd.id || receipt.goal != cmd.goal {
        return Err(invalid("receipt does not match command id and goal"));
    }

    let id = cmd.id.to_string();
    let receipt_json = serde_json::to_string(receipt)
        .map_err(|_| invalid("could not encode goal command receipt"))?;

    conn.execute(
        "INSERT INTO goal_command_receipts (id, request_hash, receipt_json)
         VALUES (?1, ?2, ?3)",
        params![id, hash, receipt_json],
    )?;

    Ok(())
}

pub(super) fn request_hash(cmd: &Command, room: Option<(&str, i64)>) -> Result<String> {
    let bytes = match room {
        // The immutable fingerprint already covers room, source ID, actor
        // and message. Do not let another source reuse its command receipt.
        Some((fingerprint, revision)) => {
            serde_json::to_vec(&("room-control-v1", fingerprint, revision, cmd))?
        }
        // Preserve existing workspace receipts byte for byte.
        None => serde_json::to_vec(cmd)?,
    };
    Ok(format!("{:x}", Sha256::digest(bytes)))
}
