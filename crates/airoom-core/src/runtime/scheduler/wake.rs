//! Online host entry points. A scan has no adapter or message transport.
//! Admission, dispatch and result supervision stay separate.
use super::*;
use crate::db::goals::{
    residents::wake::{LastRun, Pending, Scan, Schedule, Trigger},
    supervision::{Action, Control, Observation, Stage, Watch},
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Admission {
    Queued,
    Held(Uuid),
    Recorded(Uuid),
    Reconcile(Uuid),
}
fn status(entry: &Entry) -> Admission {
    match entry.state {
        State::Queued => Admission::Queued,
        State::Held { ticket, .. } => Admission::Held(ticket),
        State::Finished { ticket, .. } => Admission::Recorded(ticket),
        State::Aborted { ticket }
        | State::Replaced { ticket, .. }
        | State::Split { ticket, .. } => Admission::Reconcile(ticket),
    }
}

pub(super) fn eligible(host: &WorkspaceDb, job: &Job) -> Result<bool> {
    let Some(id) = job.unit.refs.iter().find_map(|r| r.strip_prefix("wake/")) else {
        return Ok(true);
    };
    let owner = Uuid::parse_str(id).map_err(|_| invalid("invalid wake owner"))?;
    if job.unit.role == Role::Retry {
        return host.wake_binding_enabled(owner, &job.goal, chrono::Utc::now().timestamp_millis());
    }
    host.wake_ready(owner, &job.goal, chrono::Utc::now().timestamp_millis())
}
impl Scheduler<'_> {
    /// Explicit local recovery for one authorized room and resident. Success
    /// means a notice was persisted, never that the owner consumed a result.
    /// Each dispatch is rechecked and committed separately. Return only new
    /// messages and failed events so an idle scan has no output.
    pub fn recover_room_notices(
        &self,
        workspace: &str,
        access: &crate::db::goals::residents::rooms::Access<'_>,
        resident: Uuid,
        can_publish: bool,
        now_ms: i64,
    ) -> Result<Vec<(Uuid, Result<Uuid>)>> {
        if !can_publish {
            return Err(AiRoomError::Permission(
                "room notice permission required".into(),
            ));
        }
        let stamp = check_host(self.runtime, workspace, access.workspace)?;
        let mut notices = Vec::new();
        for observed in access.notice_dispatches(stamp, resident, now_ms)? {
            if let Some(result) = access
                .catch_up_transition(stamp, &observed, can_publish, now_ms)
                .transpose()
            {
                notices.push((observed.id, result));
            }
        }
        Ok(notices)
    }

    pub fn wake(
        &self,
        workspace: &str,
        host: &WorkspaceDb,
        expected: &Schedule,
        now_ms: i64,
        trigger: Trigger,
        scan: Scan,
    ) -> Result<Option<LastRun>> {
        let stamp = check_host(self.runtime, workspace, host)?;
        host.commit_wake(stamp, expected, now_ms, trigger, scan)
    }

    /// One opt-in turn for a local, side-effect-free source. No locks,
    /// reservations or model calls while asleep. Cancel on host shutdown
    /// or schedule edits. Event producers keep their id until committed.
    pub async fn wait_and_scan(
        &mut self,
        workspace: &str,
        host: &WorkspaceDb,
        binding: Uuid,
        events: &mut tokio::sync::mpsc::Receiver<Trigger>,
        cancel: &tokio_util::sync::CancellationToken,
        read: impl FnOnce(&Schedule, Trigger) -> Scan,
    ) -> Result<Option<LastRun>> {
        let stamp = check_host(self.runtime, workspace, host)?;
        let state = host
            .resident_schedule(binding)?
            .ok_or_else(|| invalid("missing schedule"))?;
        let Some(due) = state.next_wake_ms() else {
            return Ok(None);
        };
        let delay = due
            .saturating_sub(chrono::Utc::now().timestamp_millis())
            .max(0);
        let mut trigger = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(None),
            Some(t) = events.recv() => t,
            _ = tokio::time::sleep(std::time::Duration::from_millis(delay as u64)) => Trigger::Scheduled,
        };
        let now = chrono::Utc::now().timestamp_millis();
        if !host.can_scan(stamp, &state, now, trigger)? {
            // A replayed event racing the timer may consume the channel
            // notification, but must not suppress a due scheduled scan.
            if trigger == Trigger::Scheduled
                || now < due
                || !host.can_scan(stamp, &state, now, Trigger::Scheduled)?
            {
                return Ok(None);
            }
            trigger = Trigger::Scheduled;
        }
        let scan = read(&state, trigger);
        if cancel.is_cancelled() {
            return Ok(None);
        }
        host.commit_wake(
            stamp,
            &state,
            chrono::Utc::now().timestamp_millis(),
            trigger,
            scan,
        )
    }

    /// Restart recovery uses the durable inbox even when no new page arrived.
    /// Keep a blocked goal from starving unrelated eligible admissions.
    pub fn queue_pending_wakes(
        &mut self,
        workspace: &str,
        host: &WorkspaceDb,
        binding: Uuid,
        pool: &str,
        now: i64,
    ) -> Result<Vec<(Pending, Result<Admission>)>> {
        check_host(self.runtime, workspace, host)?;
        Ok(host
            .pending_wakes(binding)?
            .into_iter()
            .filter(|p| p.initial && p.eligible)
            .map(|p| {
                let admission = self.queue_wake(workspace, host, &p, pool, now);
                (p, admission)
            })
            .collect())
    }

    /// Replay the original admission key after an interrupted enqueue.
    /// An aborted reservation requires supervision. Never allocate a second
    /// worker solely because an acknowledgement is missing.
    pub fn queue_wake(
        &mut self,
        workspace: &str,
        host: &WorkspaceDb,
        item: &Pending,
        pool: &str,
        now: i64,
    ) -> Result<Admission> {
        check_host(self.runtime, workspace, host)?;
        let id = item.unit();
        let unit = Unit {
            id: id.clone(),
            pool: pool.into(),
            role: Role::Worker,
            tree: id.clone(),
            dependencies: vec![],
            inputs: vec![],
            outputs: vec![],
            exclusive: vec![],
            mounts: 0,
            bytes: 0,
            refs: vec![format!("wake/{}", item.owner)],
        };
        if !item.initial {
            return Err(invalid("updates belong to the current owner"));
        }
        if let Some(prior) = self.entries()?.into_iter().find(|e| {
            e.job.workspace == workspace
                && e.job.goal == item.goal
                && e.job.revision == 1
                && e.job.unit.id == id
        }) {
            if prior.job.unit != unit {
                return Err(invalid("wake reservation differs from original"));
            }
            return Ok(status(&prior));
        }
        if !host.wake_ready(item.owner, &item.goal, now)?
            || !host.pending_wakes(item.owner)?.contains(item)
        {
            return Err(invalid("wake item stale, paused or already dispatched"));
        }
        let goal = host.goal_snapshot(&item.goal, None)?;
        if goal.revision != 1 {
            return Err(invalid("review changed assignment scope before admission"));
        }
        self.submit(workspace, host, &goal, &[unit])?;
        self.entries()?
            .iter()
            .find(|e| {
                e.job.workspace == workspace
                    && e.job.goal == goal.id
                    && e.job.revision == goal.revision
                    && e.job.unit.id == id
            })
            .map(status)
            .ok_or_else(|| invalid("missing wake reservation"))
    }

    pub fn acknowledge_wake_update(
        &self,
        workspace: &str,
        host: &WorkspaceDb,
        item: &Pending,
        trace: &str,
        now_ms: i64,
    ) -> Result<bool> {
        let stamp = check_host(self.runtime, workspace, host)?;
        host.acknowledge_update(stamp, item, trace, now_ms)
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum Activity {
    Paused,
    AwaitAck,
    Working,
    ExternalWait(i64),
    RecoverResult,
    OwnerDecision,
    Settled,
}
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Supervision {
    pub activity: Activity,
    pub next_ms: Option<i64>,
    pub recommendation: Action,
    pub retries_left: u8,
    pub overdue: bool,
}

impl Watch {
    /// Pure advisory view. A timed external wait applies to acknowledged
    /// work only. It cannot mask a lost acknowledgement or a terminal reply.
    pub fn wake_status(
        &self,
        now: i64,
        observation: Observation,
        external_until: Option<i64>,
    ) -> Supervision {
        let d = &self.dispatch;
        let inspection = d.inspect(now);
        // Both the stage deadline and the intervention backoff use strict
        // greater-than comparisons. Do not re-arm for an elapsed timestamp.
        let mut next = [self.next_ms, inspection.deadline_ms]
            .into_iter()
            .flatten()
            .filter_map(|d| d.checked_add(1))
            .filter(|t| *t > now)
            .min();
        let mut recommendation = self.advise(observation, now);
        let activity = if self.settings.control != Control::Running {
            next = None;
            recommendation = Action::Wait;
            Activity::Paused
        } else {
            match inspection.stage {
                Stage::Acknowledge => Activity::AwaitAck,
                Stage::Work => match external_until {
                    Some(until)
                        if until > now
                            && !self.stop_requested
                            && observation != Observation::Stopped(self.key) =>
                    {
                        recommendation = Action::Wait;
                        next = Some(until);
                        Activity::ExternalWait(until)
                    }
                    _ => Activity::Working,
                },
                Stage::Deliver => Activity::RecoverResult,
                Stage::Verify => Activity::OwnerDecision,
                Stage::Settled => {
                    next = None;
                    Activity::Settled
                }
            }
        };
        Supervision {
            overdue: inspection.overdue
                && !matches!(activity, Activity::ExternalWait(_) | Activity::Paused),
            activity,
            next_ms: next,
            recommendation,
            retries_left: self.remaining_replacements(),
        }
    }
}

/// A host must revalidate the snapshot with `intervene` before acting.
/// This value does not authorize a replacement, delivery or cancellation.
#[derive(Debug)]
pub struct DueIntervention {
    pub watch: Watch,
    pub observation: Observation,
    pub status: Supervision,
}

#[derive(Debug, Default)]
pub struct SupervisionPlan {
    /// Earliest future UTC deadline across this resident's active attempts.
    pub next_ms: Option<i64>,
    pub due: Vec<DueIntervention>,
    /// A failed local inspection must not hide another worker's result.
    pub failures: Vec<(Uuid, AiRoomError)>,
}

impl SupervisionPlan {
    fn arm(&mut self, at: Option<i64>) {
        self.next_ms = self.next_ms.into_iter().chain(at).min();
    }

    /// Subscribe before planning. Return true to rescan after a timer or a
    /// coalesced state change. Cancellation or closing the host channel stops
    /// this loop. An unresolved inspection needs new evidence, not a busy poll.
    pub async fn wait_for_change(
        &self,
        changes: &mut tokio::sync::watch::Receiver<()>,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> bool {
        let timer = async {
            match self.next_ms {
                Some(at) => {
                    let ms = at
                        .saturating_sub(chrono::Utc::now().timestamp_millis())
                        .max(0);
                    tokio::time::sleep(std::time::Duration::from_millis(ms as u64)).await;
                }
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => false,
            changed = changes.changed() => changed.is_ok(),
            _ = timer => true,
        }
    }
}

impl Scheduler<'_> {
    /// Perform a read-only pass for a single resident on the live host.
    /// Supply a local observation and an optional trusted external wait.
    /// Never call the observer during a database transaction or for a result
    /// already recorded in the ledger.
    pub fn supervision_plan(
        &self,
        workspace: &str,
        host: &WorkspaceDb,
        resident: Uuid,
        now: i64,
        mut inspect: impl FnMut(&Watch) -> Result<(Observation, Option<i64>)>,
    ) -> Result<SupervisionPlan> {
        let stamp = check_host(self.runtime, workspace, host)?;
        let mut watches = host.current_worker_watches()?;
        let mut observations = BTreeMap::new();
        for watch in &watches {
            if watch.dispatch.owner == resident
                && watch
                    .wake_status(now, Observation::Unknown, None)
                    .recommendation
                    == Action::Inspect
            {
                observations.insert(watch.dispatch.id, (watch.clone(), inspect(watch)));
            }
        }
        // Inspection can overlap progress, a new result, pause or handoff.
        // Never apply an observation to a changed attempt. A new overdue
        // attempt can still ask for inspection on this pass.
        if !observations.is_empty() {
            watches = host.current_worker_watches()?;
        }
        if check_host(self.runtime, workspace, host)? != stamp {
            return Err(invalid("supervisor execution host changed"));
        }
        let mut plan = SupervisionPlan::default();
        for watch in watches.into_iter().filter(|w| w.dispatch.owner == resident) {
            let id = watch.dispatch.id;
            // A failed or inconclusive probe is not progress. Recheck after
            // one acknowledgement interval, even if no new event arrives.
            let retry = now.checked_add(watch.dispatch.limits.ack_ms.max(1));
            let (observation, until) = match observations.remove(&id) {
                Some((prior, result)) if prior == watch => match result {
                    Ok(value) => value,
                    Err(error) => {
                        plan.arm(retry);
                        plan.failures.push((id, error));
                        continue;
                    }
                },
                _ => (Observation::Unknown, None),
            };
            // A wait tied to a different process incarnation cannot defer
            // inspection of this worker.
            let (observation, until) = match observation {
                Observation::Running(k) | Observation::Stopped(k) if k != watch.key => {
                    (Observation::Unknown, None)
                }
                _ => (observation, until),
            };
            let mut status = watch.wake_status(now, observation, until);
            if status.recommendation == Action::Inspect {
                status.next_ms = retry;
            }
            plan.arm(status.next_ms);
            if status.recommendation != Action::Wait {
                plan.due.push(DueIntervention {
                    watch,
                    observation,
                    status,
                });
            }
        }
        Ok(plan)
    }
}
