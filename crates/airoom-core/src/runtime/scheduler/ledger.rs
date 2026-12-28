//! Only one SQLite writer may select, account and reserve a unit at a time.
//! Stored plans are immutable. Each update compares the entire assignment.
use super::*;

pub(super) fn init(db: &mut Connection, budget: &Budget) -> Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS admission_config(
           singleton INTEGER PRIMARY KEY CHECK(singleton=1), budget TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS admission_simulations(
           ticket TEXT NOT NULL PRIMARY KEY, record TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS admission_units(
           seq INTEGER PRIMARY KEY, workspace TEXT NOT NULL, goal TEXT NOT NULL,
           revision INTEGER NOT NULL, unit TEXT NOT NULL, job TEXT NOT NULL, state TEXT NOT NULL,
           UNIQUE(workspace,goal,revision,unit));
         CREATE TABLE IF NOT EXISTS admission_retired(reference TEXT PRIMARY KEY NOT NULL);
         CREATE TABLE IF NOT EXISTS admission_reconcilers(
           ticket TEXT PRIMARY KEY NOT NULL, stamp TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS admission_checkouts(
           ticket TEXT PRIMARY KEY NOT NULL, record TEXT NOT NULL);
         CREATE TABLE IF NOT EXISTS admission_traces(
           ticket TEXT NOT NULL PRIMARY KEY, trace TEXT NOT NULL UNIQUE);
         CREATE TABLE IF NOT EXISTS admission_turns(
           workspace TEXT PRIMARY KEY NOT NULL, turn INTEGER NOT NULL CHECK(turn>=0));",
    )?;
    tx.execute(
        "INSERT INTO admission_config VALUES(1,?1) ON CONFLICT(singleton) DO NOTHING",
        [serde_json::to_string(budget)?],
    )?;
    let saved: String = tx.query_row(
        "SELECT budget FROM admission_config WHERE singleton=1",
        [],
        |r| r.get(0),
    )?;
    if &serde_json::from_str::<Budget>(&saved)? != budget {
        return Err(invalid(
            "host admission limits disagree with the existing ledger",
        ));
    }
    tx.commit()?;
    Ok(())
}

pub(super) fn plan(
    db: &Connection,
    workspace: &str,
    goal: &str,
    revision: i64,
) -> Result<Vec<Unit>> {
    let mut stmt=db.prepare("SELECT job FROM admission_units WHERE workspace=?1 AND goal=?2 AND revision=?3 ORDER BY seq")?;
    let rows = stmt.query_map(params![workspace, goal, revision], |r| {
        r.get::<_, String>(0)
    })?;
    rows.map(|row| Ok(serde_json::from_str::<Job>(&row?)?.unit))
        .collect()
}

pub(super) fn enqueue(db: &Connection, j: &Job) -> Result<()> {
    pins::check_refs(db, &j.unit)?;
    let inserted = db.execute("INSERT INTO admission_units(workspace,goal,revision,unit,job,state) VALUES(?1,?2,?3,?4,?5,?6)",
        params![j.workspace,j.goal,j.revision,j.unit.id,serde_json::to_string(j)?,serde_json::to_string(&State::Queued)?])?;
    if inserted != 1 {
        return Err(invalid("scheduler assignment was not recorded"));
    }
    Ok(())
}

pub(super) fn entries(db: &Connection) -> Result<Vec<Entry>> {
    let mut stmt = db.prepare(
        "SELECT u.job,u.state FROM admission_units u
        LEFT JOIN admission_turns t ON u.workspace=t.workspace ORDER BY COALESCE(t.turn,0),u.seq",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    rows.map(|row| {
        let (job, state) = row?;
        Ok(Entry {
            job: serde_json::from_str(&job)?,
            state: serde_json::from_str(&state)?,
        })
    })
    .collect()
}

pub(super) fn turn(db: &Connection, ws: &str) -> Result<()> {
    let current: i64 = db.query_row(
        "SELECT COALESCE(MAX(turn),0) FROM admission_turns",
        [],
        |r| r.get(0),
    )?;
    let next = current
        .checked_add(1)
        .ok_or_else(|| invalid("scheduler clock exhausted"))?;
    db.execute("INSERT INTO admission_turns VALUES(?1,?2) ON CONFLICT(workspace) DO UPDATE SET turn=excluded.turn",
        params![ws,next])?;
    Ok(())
}

pub(super) fn held(db: &Connection, p: &Permit) -> Result<(Phase, bool)> {
    let j = &p.job;
    let encoded:String=db.query_row("SELECT state FROM admission_units WHERE workspace=?1 AND goal=?2 AND revision=?3 AND unit=?4 AND job=?5",
        params![j.workspace,j.goal,j.revision,j.unit.id,serde_json::to_string(j)?],|r|r.get(0))?;
    match serde_json::from_str(&encoded)? {
        State::Held {
            ticket,
            authority,
            phase,
            launched,
        } if ticket == p.id && authority == p.authority => Ok((phase, launched)),
        _ => Err(invalid("reservation no longer held")),
    }
}

pub(super) fn save(db: &Connection, j: &Job, state: &State) -> Result<()> {
    if db.execute("UPDATE admission_units SET state=?1 WHERE workspace=?2 AND goal=?3 AND revision=?4 AND unit=?5 AND job=?6",
        params![serde_json::to_string(state)?,j.workspace,j.goal,j.revision,j.unit.id,serde_json::to_string(j)?])?!=1{
        return Err(invalid("scheduler assignment changed"))
    }
    Ok(())
}

pub(super) fn trace(db: &Connection, ticket: Uuid) -> Result<Option<String>> {
    use rusqlite::OptionalExtension;
    Ok(db
        .query_row(
            "SELECT trace FROM admission_traces WHERE ticket=?1",
            [ticket.to_string()],
            |r| r.get(0),
        )
        .optional()?)
}

// An unconfirmed phase alone is not proof that this particular successor
// observed the ticket. A second takeover must fence the previous one again.
pub(super) fn authorize(db: &Connection, p: &Permit, owner: Stamp, phase: Phase) -> Result<()> {
    if phase != Phase::Unconfirmed && owner == p.authority {
        return Ok(());
    }
    if phase == Phase::Unconfirmed
        && db.query_row(
            "SELECT EXISTS(SELECT 1 FROM admission_reconcilers WHERE ticket=?1 AND stamp=?2)",
            params![p.id.to_string(), serde_json::to_string(&owner)?],
            |r| r.get::<_, bool>(0),
        )?
    {
        return Ok(());
    }
    Err(invalid(
        "successor must first reconcile the original ticket",
    ))
}

pub(super) fn reconcile(db: &Connection, p: &Permit, owner: Stamp) -> Result<()> {
    db.execute(
        "INSERT INTO admission_reconcilers(ticket,stamp) VALUES(?1,?2)
        ON CONFLICT(ticket) DO UPDATE SET stamp=excluded.stamp",
        params![p.id.to_string(), serde_json::to_string(&owner)?],
    )?;
    Ok(())
}
