use super::{Claim, Entry, Intent, Kind, Notice};
use crate::error::{AiRoomError, Result};
use rusqlite::{params, Connection, OptionalExtension, Transaction};

fn kind_key(kind: Kind) -> &'static str {
    match kind {
        Kind::External => "external",
        Kind::Checkpoint => "checkpoint",
        Kind::Repair => "repair",
    }
}

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS goal_operations (
            id TEXT PRIMARY KEY NOT NULL,
            trace TEXT NOT NULL REFERENCES goal_attempts(trace),
            kind TEXT NOT NULL,
            intent_json TEXT NOT NULL,
            receipt TEXT,
            UNIQUE(trace, kind)
        );
        CREATE TABLE IF NOT EXISTS goal_operation_events (
            seq INTEGER PRIMARY KEY AUTOINCREMENT,
            operation_id TEXT NOT NULL REFERENCES goal_operations(id),
            finished INTEGER NOT NULL CHECK(finished IN (0,1)),
            delivered INTEGER NOT NULL DEFAULT 0 CHECK(delivered IN (0,1)),
            UNIQUE(operation_id, finished)
        );
        "#,
    )?;
    Ok(())
}

pub(super) fn claim(tx: &Transaction<'_>, intent: &Intent) -> Result<Claim> {
    let encoded = serde_json::to_string(intent)?;
    let existing: Option<(String, String, Option<String>)> = tx
        .query_row(
            "SELECT id, intent_json, receipt FROM goal_operations WHERE trace = ?1 AND kind = ?2",
            params![intent.trace.as_str(), kind_key(intent.kind)],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;

    if let Some((id, stored_json, receipt)) = existing {
        let stored_intent: Intent = serde_json::from_str(&stored_json)?;
        if &stored_intent != intent {
            return Err(AiRoomError::InvalidInput(format!(
                "goal operation input changed for trace {} kind {}",
                intent.trace,
                kind_key(intent.kind)
            )));
        }
        let entry = Entry {
            id,
            intent: stored_intent,
            receipt: receipt.clone(),
        };
        return Ok(if receipt.is_some() {
            Claim::Finished(entry)
        } else {
            Claim::Reconcile(entry)
        });
    }

    let id = uuid::Uuid::new_v4().to_string();
    tx.execute(
        "INSERT INTO goal_operations (id, trace, kind, intent_json) VALUES (?1, ?2, ?3, ?4)",
        params![&id, intent.trace.as_str(), kind_key(intent.kind), &encoded],
    )?;
    tx.execute(
        "INSERT INTO goal_operation_events (operation_id, finished) VALUES (?1, 0)",
        params![&id],
    )?;
    Ok(Claim::Execute(Entry {
        id,
        intent: intent.clone(),
        receipt: None,
    }))
}

pub(super) fn finish(tx: &Transaction<'_>, id: &str, receipt: &str) -> Result<Entry> {
    let row: Option<(String, Option<String>)> = tx
        .query_row(
            "SELECT intent_json, receipt FROM goal_operations WHERE id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let (intent_json, existing) =
        row.ok_or_else(|| AiRoomError::InvalidInput(format!("unknown goal operation: {id}")))?;
    let intent: Intent = serde_json::from_str(&intent_json)?;

    if let Some(existing) = existing {
        if existing.as_str() != receipt {
            return Err(AiRoomError::InvalidInput(format!(
                "conflicting receipt for goal operation: {id}"
            )));
        }
        return Ok(Entry {
            id: id.to_string(),
            intent,
            receipt: Some(existing),
        });
    }

    let changed = tx.execute(
        "UPDATE goal_operations SET receipt = ?1 WHERE id = ?2 AND receipt IS NULL",
        params![receipt, id],
    )?;
    if changed != 1 {
        return Err(AiRoomError::InvalidInput("operation changed".into()));
    }

    tx.execute(
        "INSERT INTO goal_operation_events (operation_id, finished) VALUES (?1, 1)",
        params![id],
    )?;
    Ok(Entry {
        id: id.to_string(),
        intent,
        receipt: Some(receipt.to_string()),
    })
}

pub(super) fn unfinished(conn: &Connection) -> Result<Vec<Entry>> {
    let mut stmt = conn.prepare(
        "SELECT id, intent_json, receipt FROM goal_operations \
         WHERE receipt IS NULL ORDER BY rowid",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
        ))
    })?;
    let mut entries = Vec::new();
    for row in rows {
        let (id, intent_json, receipt) = row?;
        entries.push(Entry {
            id,
            intent: serde_json::from_str(&intent_json)?,
            receipt,
        });
    }
    Ok(entries)
}

pub(in crate::db::goals) fn notices(conn: &Connection, after: i64) -> Result<Vec<Notice>> {
    let mut stmt = conn.prepare(
        "SELECT seq, operation_id, finished FROM goal_operation_events \
         WHERE delivered = 0 AND seq > ?1 ORDER BY seq",
    )?;
    let rows = stmt.query_map(params![after], |row| -> rusqlite::Result<Notice> {
        let finished: i64 = row.get(2)?;
        Ok(Notice {
            seq: row.get(0)?,
            id: row.get(1)?,
            finished: finished != 0,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub(super) fn delivered(conn: &Connection, seq: i64) -> Result<()> {
    let updated = conn.execute(
        "UPDATE goal_operation_events SET delivered = 1 WHERE seq = ?1",
        params![seq],
    )?;
    if updated != 1 {
        return Err(AiRoomError::InvalidInput("unknown operation event".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::{Connection, Transaction};
    use std::collections::HashMap;
    use std::path::PathBuf;

    fn open(p: &PathBuf) -> Connection {
        let c = Connection::open(p).unwrap();
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS goal_attempts(trace TEXT PRIMARY KEY);
             INSERT OR IGNORE INTO goal_attempts VALUES('writer');
             INSERT OR IGNORE INTO goal_attempts VALUES('reader');",
        )
        .unwrap();
        migrate(&c).unwrap();
        c
    }

    fn intent(trace: &str, provider: &str, kind: Kind) -> Intent {
        Intent {
            trace: trace.into(),
            kind,
            workspace: "w".into(),
            generation: 1,
            provider: provider.into(),
            baseline: "b".into(),
            input_digest: "d".into(),
        }
    }

    fn exec(tx: &Transaction<'_>, i: &Intent) -> Entry {
        match claim(tx, i).unwrap() {
            Claim::Execute(e) => e,
            _ => panic!("expected execute"),
        }
    }

    fn bad<T>(r: crate::error::Result<T>) {
        assert!(matches!(r, Err(crate::error::AiRoomError::InvalidInput(_))));
    }

    #[test]
    fn recovery_callbacks_and_notices() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("journal.db");
        let mut c = open(&p);
        let i = intent("writer", "p1", Kind::External);
        let id = {
            let tx = c.transaction().unwrap();
            let e = exec(&tx, &i);
            tx.commit().unwrap();
            e.id
        };
        let mut service = HashMap::new();
        service
            .entry(id.clone())
            .or_insert_with(|| "r1".to_string());
        assert_eq!(service.len(), 1);
        drop(c);

        let mut c = open(&p);
        let id2 = {
            let tx = c.transaction().unwrap();
            let e = match claim(&tx, &i).unwrap() {
                Claim::Reconcile(e) => e,
                _ => panic!(),
            };
            assert_eq!(e.id, id);
            tx.commit().unwrap();
            e.id
        };
        assert_eq!(service.get(&id2).map(String::as_str), Some("r1"));
        let e = {
            let tx = c.transaction().unwrap();
            let e = finish(&tx, &id2, service.get(&id2).unwrap()).unwrap();
            tx.commit().unwrap();
            e
        };
        assert_eq!(e.receipt.as_deref(), Some("r1"));
        let dup = {
            let tx = c.transaction().unwrap();
            let e = finish(&tx, &id2, service.get(&id2).unwrap()).unwrap();
            tx.commit().unwrap();
            e
        };
        assert_eq!(dup, e);
        {
            let tx = c.transaction().unwrap();
            bad(finish(&tx, &id2, "r2"));
            tx.rollback().unwrap();
        }
        let done = {
            let tx = c.transaction().unwrap();
            let c0 = claim(&tx, &i).unwrap();
            tx.rollback().unwrap();
            c0
        };
        assert!(
            matches!(done, Claim::Finished(ref x) if x.id == id2 && x.receipt.as_deref() == Some("r1"))
        );

        let n = notices(&c, 0).unwrap();
        assert_eq!(n.len(), 2);
        assert!(!n[0].finished && n[1].finished);
        assert_eq!(n[0].seq + 1, n[1].seq);
        delivered(&c, n[0].seq).unwrap();
        delivered(&c, n[0].seq).unwrap();
        assert_eq!(notices(&c, 0).unwrap().len(), 1);
        bad(delivered(&c, 999999));
    }

    #[test]
    fn ordering_rollback_conflict_and_drop() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("journal.db");
        let mut c = open(&p);
        let a = intent("writer", "p1", Kind::External);
        let b = intent("writer", "p2", Kind::Checkpoint);
        let ida = {
            let tx = c.transaction().unwrap();
            let e = exec(&tx, &a);
            tx.commit().unwrap();
            e.id
        };
        let idb = {
            let tx = c.transaction().unwrap();
            let e = exec(&tx, &b);
            tx.commit().unwrap();
            e.id
        };
        let u = unfinished(&c).unwrap();
        assert_eq!(
            u.iter().map(|e| e.id.clone()).collect::<Vec<_>>(),
            vec![ida, idb]
        );

        let c_intent = intent("reader", "p1", Kind::External);
        let before = unfinished(&c).unwrap().len();
        {
            let tx = c.transaction().unwrap();
            let _ = exec(&tx, &c_intent);
            tx.rollback().unwrap();
        }
        assert_eq!(unfinished(&c).unwrap().len(), before);

        let changed = intent("writer", "changed", Kind::External);
        {
            let tx = c.transaction().unwrap();
            bad(claim(&tx, &changed));
            tx.rollback().unwrap();
        }

        let first = notices(&c, 0).unwrap()[0].seq;
        delivered(&c, first).unwrap();
        assert!(notices(&c, 0).unwrap().iter().all(|n| n.seq != first));
    }
}
