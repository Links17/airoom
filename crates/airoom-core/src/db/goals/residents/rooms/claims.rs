//! Correlate an explicit room launch with its durable resident dispatch.
//! Only the workspace transaction creates the link. Preflight is advisory.
use super::*;
use crate::db::goals::{
    attempts::{Completion, Observed, Pin},
    authority::Stamp,
    commands,
    residents::BugJob,
    supervision::{self, Decision, Dispatch, Stage},
    Evidence, GoalSnapshot,
};

pub struct DispatchGrant<'a> {
    pub access: &'a Access<'a>,
    pub source: &'a str,
    pub acknowledgement: Uuid,
    pub can_dispatch: bool,
    pub can_retry: bool,
}

impl DispatchGrant<'_> {
    pub(crate) fn preflight(
        &self,
        goal: &str,
        revision: i64,
        job: &BugJob<'_>,
        retry: bool,
    ) -> Result<()> {
        let mut guard = self.access.workspace.goals_mutex()?;
        let tx = guard.transaction()?;
        self.validate(&tx, goal, revision, job, retry)
    }

    fn validate(
        &self,
        db: &Connection,
        goal: &str,
        revision: i64,
        job: &BugJob<'_>,
        retry: bool,
    ) -> Result<()> {
        let a = self.access;
        if !self.can_dispatch || (retry && !self.can_retry) || !a.roster.contains(&job.owner) {
            return Err(denied());
        }
        let (digest, r) = stored(db, self.source)?.ok_or_else(denied)?;
        if r.room != a.room
            || r.goal != goal
            || r.revision != revision
            || r.acknowledgement != Some(self.acknowledgement)
            || r.owner
                != Some(Owner {
                    id: job.owner,
                    binding_version: job.binding_version,
                })
            || owner(db, job.owner, job.now_ms)? != r.owner
            || a.verify_source(db, self.source, goal)? != digest
        {
            return Err(denied());
        }
        // Initial scope is text-only. An acknowledgement does not grant
        // permission to replace the original prompt or supply attachments.
        let valid: bool = db.query_row(
            "SELECT EXISTS(
            SELECT 1 FROM goal_room_intake i JOIN messages m ON m.id=i.source
            JOIN goals g ON g.id=i.goal AND g.revision=i.revision
            WHERE i.source=?1 AND i.detached=0 AND m.content=?2 AND m.attachments_json='[]'
            AND EXISTS(SELECT 1 FROM goal_room_runs WHERE source=i.source)=?3)",
            params![self.source, job.approved_input, retry],
            |r| r.get(0),
        )?;
        if !valid {
            return Err(denied());
        }
        supervision::running(db, goal, revision)
    }
}

pub(crate) fn claim(
    db: &Connection,
    room: Option<(&DispatchGrant<'_>, Uuid)>,
    goal: &GoalSnapshot,
    job: &BugJob<'_>,
    trace: &str,
) -> Result<()> {
    let previous: Option<(String, String)> = db
        .query_row(
            "SELECT r.source,r.trace FROM goal_room_runs r JOIN
        (SELECT previous,successor FROM goal_replacements UNION ALL
         SELECT previous,successor FROM resident_handoffs) h ON h.previous=r.trace
         WHERE h.successor=?1",
            [trace],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((grant, ticket)) = room else {
        // A direct dispatch may not take over an existing room writer.
        return if previous.is_some() {
            Err(denied())
        } else {
            Ok(())
        };
    };
    if previous
        .as_ref()
        .is_some_and(|(source, _)| source != grant.source)
    {
        return Err(denied());
    }
    grant.validate(db, &goal.id, goal.revision, job, previous.is_some())?;
    let current:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM resident_writers WHERE trace=?1 AND goal_id=?2 AND revision=?3 AND binding_id=?4)",params![trace,goal.id,goal.revision,job.owner.to_string()],|r|r.get(0))?;
    if !current {
        return Err(denied());
    }
    // Absence of a room run denotes a direct dispatch at delivery time.
    // Never start the worker when SQLite silently ignored the link.
    let linked = db.execute(
        "INSERT INTO goal_room_runs(source,ticket,trace,predecessor) VALUES(?1,?2,?3,?4)",
        params![
            grant.source,
            ticket.to_string(),
            trace,
            previous.map(|(_, trace)| trace)
        ],
    )?;
    if linked != 1 {
        return Err(invalid("room dispatch link was not recorded"));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub enum Phase {
    Claimed,
    Running,
    ResultRecorded,
    Delivered,
    Rejected,
    OutputAccepted,
    Verified,
    Accepted,
}

fn phase(d: &Dispatch, verified: bool, accepted: bool) -> Phase {
    // A short-lived worker can return before its first heartbeat.
    if d.terminal_ms.is_none() {
        return if d.ack_ms.is_some() {
            Phase::Running
        } else {
            Phase::Claimed
        };
    }
    if d.delivered_ms.is_none() {
        return Phase::ResultRecorded;
    }
    if d.decision == Some(Decision::Rejected) {
        return Phase::Rejected;
    }
    if d.success == Some(true) && d.decision == Some(Decision::Accepted) {
        if verified && accepted {
            return Phase::Accepted;
        }
        if verified {
            return Phase::Verified;
        }
        return Phase::OutputAccepted;
    }
    Phase::Delivered
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Run {
    pub trace: String,
    pub event: Uuid,
    pub ticket: Uuid,
    pub owner: Uuid,
    pub phase: Phase,
    pub active_writer: bool,
    pub ack_overdue: bool,
    pub owner_delivery_overdue: bool,
    pub result_success: Option<bool>,
    pub requested_model: String,
    pub model_confirmed: bool,
    pub candidate: Option<String>,
    pub evidence: Vec<Evidence>,
    pub acceptance: Option<Uuid>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Progress {
    pub receipt: Receipt,
    pub current: bool,
    pub runs: Vec<Run>,
    pub pending: Vec<commands::Prompt>,
}

fn uuid(s: &str) -> Result<Uuid> {
    Uuid::parse_str(s).map_err(|_| invalid("invalid room event identifier"))
}

impl Access<'_> {
    /// Only the authorized workspace operator may reconnect to their own
    /// local message. Check the immutable source and live room binding in the
    /// same snapshot as the result, including when the room is paused.
    pub(crate) fn operator_progress(
        &self,
        goal: &str,
        source: &str,
        now_ms: i64,
    ) -> Result<Progress> {
        if self.actor.is_some() || self.can_request {
            return Err(denied());
        }
        let mut guard = self.workspace.goals_mutex()?;
        let tx = guard.transaction()?;
        self.require(&tx, goal, false)?;
        let (digest, receipt) = stored(&tx, source)?.ok_or_else(denied)?;
        if receipt.room != self.room
            || receipt.source != source
            || receipt.goal != goal
            || self.source_digest(&tx, source)? != digest
        {
            return Err(denied());
        }
        let mut progress = self.read_progress(&tx, goal, source, now_ms)?;
        if !progress.current {
            return Err(denied());
        }
        let settings = supervision::settings(&tx, goal, receipt.revision)?;
        progress.pending.retain(|prompt| {
            settings.control == supervision::Control::Running
                && prompt.expires_ms.is_none_or(|t| t > now_ms)
        });
        Ok(progress)
    }

    /// Read one coherent snapshot. Never invoke a transport or write to chat.
    /// Historical evidence remains attached to its old trace after revision.
    pub fn progress(&self, goal: &str, source: &str, now_ms: i64) -> Result<Progress> {
        let mut guard = self.workspace.goals_mutex()?;
        let tx = guard.transaction()?;
        self.read_progress(&tx, goal, source, now_ms)
    }
    fn read_progress(
        &self,
        tx: &Connection,
        goal: &str,
        source: &str,
        now_ms: i64,
    ) -> Result<Progress> {
        self.require(tx, goal, false)?;
        let (_, receipt) = stored(tx, source)?.ok_or_else(denied)?;
        if receipt.room != self.room || receipt.goal != goal {
            return Err(denied());
        }
        let (version, revision) = crate::db::goals::current_version(tx, goal)?;
        let current = receipt.revision == revision
            && tx.query_row(
                "SELECT detached=0 FROM goal_room_intake WHERE source=?1",
                [source],
                |r| r.get::<_, bool>(0),
            )?;
        let pending = if current {
            commands::pending_in(tx, goal, revision)?
        } else {
            vec![]
        };
        let mut runs = Vec::new();
        let mut stmt=tx.prepare("SELECT r.trace,r.ticket,a.pin_json,a.completion_json,
            r.verified_version,r.candidate,r.evidence,r.accepted_event,
            EXISTS(SELECT 1 FROM resident_writers w WHERE w.trace=r.trace AND w.candidate=r.candidate),
            EXISTS(SELECT 1 FROM resident_writers w WHERE w.trace=r.trace)
            FROM goal_room_runs r JOIN goal_attempts a ON a.trace=r.trace
            WHERE r.source=?1 ORDER BY r.seq")?;
        let mut rows = stmt.query([source])?;
        while let Some(row) = rows.next()? {
            let trace: String = row.get(0)?;
            let d = supervision::dispatch_in(tx, &trace)?.ok_or_else(denied)?;
            if d.goal != goal
                || d.revision != receipt.revision
                || Some(d.owner) != receipt.owner.as_ref().map(|o| o.id)
            {
                return Err(invalid("room run no longer matches owner"));
            }
            let pin: Pin = serde_json::from_str(&row.get::<_, String>(2)?)?;
            if pin.trace != trace {
                return Err(invalid("room run trace mismatch"));
            }
            let completion: Option<Completion> = row
                .get::<_, Option<String>>(3)?
                .map(|s| serde_json::from_str(&s))
                .transpose()?;
            let model_confirmed = completion.is_some_and(|c| c.observed == Observed::Matched);
            let evidence: Vec<Evidence> = row
                .get::<_, Option<String>>(6)?
                .map(|s| serde_json::from_str(&s))
                .transpose()?
                .unwrap_or_default();
            let verified = current
                && row.get::<_, Option<i64>>(4)? == Some(version)
                && !evidence.is_empty()
                && row.get::<_, bool>(8)?;
            // An older workspace may already contain both a pending
            // question and a prior signoff. Never replay that as Accepted.
            let acceptance = row
                .get::<_, Option<String>>(7)?
                .map(|s| uuid(&s))
                .transpose()?
                .filter(|_| verified && pending.is_empty());
            let state = d.inspect(now_ms);
            let active = current && row.get::<_, bool>(9)?;
            runs.push(Run {
                trace,
                ticket: uuid(&row.get::<_, String>(1)?)?,
                event: d.id,
                owner: d.owner,
                phase: phase(&d, verified, acceptance.is_some()),
                result_success: d.success,
                ack_overdue: active && state.overdue && state.stage == Stage::Acknowledge,
                owner_delivery_overdue: active && state.overdue && state.stage == Stage::Deliver,
                requested_model: pin.requested.model,
                model_confirmed,
                candidate: row.get(5)?,
                evidence,
                active_writer: active,
                acceptance,
            });
        }
        Ok(Progress {
            receipt,
            current,
            runs,
            pending,
        })
    }
}

// Invoked only after the existing independent report checks, repair gates,
// final Git inspection and writer ownership recheck. Unrelated writers
// require no room record. Identical verification does not emit a new event.
pub(crate) fn verified(
    db: &Connection,
    trace: &str,
    version: i64,
    candidate: &str,
    evidence: &[Evidence],
) -> Result<()> {
    db.execute(
        "UPDATE goal_room_runs SET verified_version=?2,candidate=?3,evidence=?4,accepted_event=NULL
        WHERE trace=?1 AND (verified_version IS NOT ?2 OR candidate IS NOT ?3 OR evidence IS NOT ?4)",
        params![trace, version, candidate, serde_json::to_string(evidence)?],
    )?;
    Ok(())
}

impl Access<'_> {
    /// Final local signoff is distinct from accepting a worker's text.
    /// Paths and action permissions must come from the trusted host.
    pub fn accept_verified(
        &self,
        source: &str,
        event: Uuid,
        expected_version: i64,
        checkout: &std::path::Path,
        can_accept: bool,
        now_ms: i64,
    ) -> Result<Uuid> {
        if !can_accept {
            return Err(denied());
        }
        let r = {
            let guard = self.workspace.goals_mutex()?;
            let (_, r) = stored(&guard, source)?.ok_or_else(denied)?;
            self.require(&guard, &r.goal, true)?;
            if r.room != self.room {
                return Err(denied());
            }
            r
        };
        let goal = self.workspace.goal_snapshot(&r.goal, None)?;
        if goal.version != expected_version || goal.revision != r.revision {
            return Err(denied());
        }
        let head = crate::db::goals::worktrees::review_head(checkout, &goal.spec.baseline_commit)?;
        let mut guard = self.workspace.goals_mutex()?;
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        self.require(&tx, &r.goal, true)?;
        let status = self.read_progress(&tx, &r.goal, source, now_ms)?;
        let run = status.runs.last().ok_or_else(denied)?;
        let (digest, stored_receipt) = stored(&tx, source)?.ok_or_else(denied)?;
        if !status.current
            || run.event != event
            || !matches!(run.phase, Phase::Verified | Phase::Accepted)
            || run.candidate.as_ref() != Some(&head)
            || !status.pending.is_empty()
            || crate::db::goals::current_version(&tx, &r.goal)?.0 != expected_version
            || !self.roster.contains(&run.owner)
            || owner(&tx, run.owner, now_ms)? != r.owner
            || stored_receipt != r
            || self.verify_source(&tx, source, &r.goal)? != digest
            || crate::db::goals::recovery::unresolved(&tx, &r.goal)?.is_some()
        {
            return Err(denied());
        }
        supervision::accepted(&tx, &run.trace)?;
        crate::db::goals::verification::reconcile::require_review(&tx, &goal, &run.trace, &head)?;
        if let Some(id) = run.acceptance {
            return Ok(id);
        }
        let id = Uuid::new_v4();
        if tx.execute(
            "UPDATE goal_room_runs SET accepted_event=?1
            WHERE trace=?2 AND verified_version=?3 AND accepted_event IS NULL",
            params![id.to_string(), run.trace, expected_version],
        )? != 1
        {
            return Err(denied());
        }
        tx.commit()?;
        Ok(id)
    }

    /// An explicit supervisor action, separate from reads. Publish at most
    /// one fixed local summary per transition. Never copy model output.
    pub fn publish_transition(
        &self,
        goal: &str,
        source: &str,
        can_publish: bool,
        now_ms: i64,
    ) -> Result<Option<Uuid>> {
        if !can_publish {
            return Err(denied());
        }
        let mut guard = self.workspace.goals_mutex()?;
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        self.require(&tx, goal, true)?;
        self.publish_in(tx, goal, source, None, now_ms)
    }

    // Only active, terminal attempts are eligible. Discovery takes no write
    // lock. The exact dispatch and grants are checked again on publication.
    pub(crate) fn notice_dispatches(
        &self,
        stamp: Stamp,
        resident: Uuid,
        now_ms: i64,
    ) -> Result<Vec<Dispatch>> {
        if !self.member
            || !self.can_request
            || self.actor.is_some_and(|id| id.trim().is_empty())
            || !self.roster.contains(&resident)
        {
            return Err(denied());
        }
        let mut db = self.workspace.goals_mutex()?;
        let tx = db.transaction()?;
        super::super::wake::require_host(&tx, stamp)?;
        let active = owner(&tx, resident, now_ms)?.ok_or_else(denied)?;
        let mut stmt = tx.prepare(
            "SELECT w.trace FROM resident_writers w
             JOIN goals g ON g.id=w.goal_id AND g.revision=w.revision
             JOIN goal_room_runs r ON r.trace=w.trace
             JOIN goal_room_intake i ON i.source=r.source AND i.goal=w.goal_id AND i.revision=w.revision
             JOIN goal_rooms l ON l.room_id=i.room AND l.goal_id=i.goal
             JOIN rooms room ON room.id=i.room AND room.kind='group' AND room.is_paused=0
             WHERE i.room=?1 AND w.binding_id=?2 AND w.binding_version=?3 AND i.detached=0
             ORDER BY r.seq",
        )?;
        let rows = stmt.query_map(
            params![self.room, resident.to_string(), active.binding_version],
            |row| row.get::<_, String>(0),
        )?;
        let mut result = Vec::new();
        for trace in rows {
            let dispatch = supervision::dispatch_in(&tx, &trace?)?.ok_or_else(denied)?;
            if dispatch.owner != resident {
                return Err(denied());
            }
            if dispatch.terminal_ms.is_some()
                && supervision::settings(&tx, &dispatch.goal, dispatch.revision)?.control
                    == supervision::Control::Running
            {
                result.push(dispatch);
            }
        }
        Ok(result)
    }

    /// Recover a lost notification on an authorized host without a chat session.
    /// The dispatch is a snapshot, never a permission or an owner receipt.
    pub(crate) fn catch_up_transition(
        &self,
        stamp: Stamp,
        observed: &Dispatch,
        can_publish: bool,
        now_ms: i64,
    ) -> Result<Option<Uuid>> {
        if !can_publish {
            return Err(denied());
        }
        let mut guard = self.workspace.goals_mutex()?;
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        super::super::wake::require_host(&tx, stamp)?;
        self.require(&tx, &observed.goal, true)?;
        if supervision::dispatch_in(&tx, &observed.trace)?.as_ref() != Some(observed) {
            return Ok(None);
        }
        let source: Option<String> = tx
            .query_row(
                "SELECT source FROM goal_room_runs WHERE trace=?1",
                [&observed.trace],
                |row| row.get(0),
            )
            .optional()?;
        let Some(source) = source else {
            return Ok(None);
        };
        self.publish_in(tx, &observed.goal, &source, Some(observed), now_ms)
    }

    fn publish_in(
        &self,
        tx: rusqlite::Transaction<'_>,
        goal: &str,
        source: &str,
        observed: Option<&Dispatch>,
        now_ms: i64,
    ) -> Result<Option<Uuid>> {
        let view = self.read_progress(&tx, goal, source, now_ms)?;
        if !view.current || view.receipt.source != source {
            return Err(denied());
        }
        let Some(run) = view.runs.last() else {
            return Ok(None);
        };
        if observed.is_some_and(|d| {
            d.trace != run.trace || d.id != run.event || d.revision != view.receipt.revision
        }) {
            return Ok(None);
        }
        let (digest, _) = stored(&tx, source)?.ok_or_else(denied)?;
        if !run.active_writer
            || !self.roster.contains(&run.owner)
            || owner(&tx, run.owner, now_ms)? != view.receipt.owner
            || original_message(&tx, self.room, source)?.1 != digest
        {
            return Err(denied());
        }
        supervision::running(&tx, goal, view.receipt.revision)?;
        let summary = match run.phase {
            Phase::Claimed | Phase::Running => return Ok(None),
            Phase::ResultRecorded if run.result_success == Some(false) => {
                "Worker reported a failure."
            }
            Phase::ResultRecorded => "Worker result recorded. Owner delivery pending.",
            Phase::Delivered => "The owner received the result. Review pending.",
            Phase::Rejected => "The owner rejected the result.",
            Phase::OutputAccepted => "The owner accepted the output. Independent checks pending.",
            Phase::Verified => "Independent checks passed. Final acceptance pending.",
            Phase::Accepted => "Independent checks passed and the result was accepted.",
        };
        // Only a consecutive repeat is quiet. A new question can move
        // Accepted back to Verified. Keep every earlier notice and link
        // the next key to its predecessor. Legacy two-field keys have
        // no predecessor and compare identically after json_remove.
        let previous: Option<(String, String)> = tx
            .query_row(
                "SELECT json_remove(phase,'$[2]'),message FROM goal_room_notices
             WHERE trace=?1 ORDER BY rowid DESC LIMIT 1",
                [&run.trace],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let key = serde_json::to_string(&(run.phase, run.acceptance))?;
        let key = match previous {
            Some((prior, _)) if prior == key => return Ok(None),
            Some((_, message)) => serde_json::to_string(&(run.phase, run.acceptance, message))?,
            None => key,
        };
        let msg = Uuid::new_v4();
        if tx.execute(
            "INSERT INTO goal_room_notices(trace,phase,message) VALUES(?1,?2,?3)",
            params![run.trace, key, msg.to_string()],
        )? != 1
        {
            return Err(invalid("room notice was not recorded"));
        }
        reply(&tx, self.room, source, &msg.to_string(), summary)?;
        tx.commit()?;
        Ok(Some(msg))
    }
}
