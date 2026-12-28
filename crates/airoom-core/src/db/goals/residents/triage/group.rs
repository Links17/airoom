use super::*;
use crate::db::goals::intake::{ownership, VerifiedSource};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Review,
    Verify,
    FollowGoal,
    ReuseTicket,
    Assign,
    AwaitOwner,
    Acknowledged,
    LateAcknowledgement(Uuid),
    ReconcileTicket,
    /// Inspect the original channel operation before expecting an owner reply.
    ReconcileMessage,
    Escalate(Uuid),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Incident {
    pub id: String,
    pub anchor: String,
    pub assessments: BTreeMap<String, Assessment>,
    pub priority: Priority,
    pub owner: Option<Uuid>,
    pub due_ms: i64,
    pub goal: Option<String>,
    pub candidate: Option<String>,
    pub action: Action,
    pub(super) ticket: bool,
    pub(super) message: bool,
}

fn key(scope: &str, item: &Input<'_>) -> Result<(String, bool)> {
    let mut h = Sha256::new();
    h.update(scope);
    let complete = if let Some(s) = item.signature {
        if [s.version, s.symptom, s.evidence].contains(&[0; 32]) {
            return Err(invalid("empty correlation digest"));
        }
        h.update(b"incident");
        h.update(s.version);
        h.update(s.symptom);
        h.update(s.evidence);
        true
    } else {
        h.update(b"unmatched");
        h.update(item.report);
        false
    };
    Ok((format!("{:x}", h.finalize()), complete))
}

#[derive(Default)]
struct Group {
    assessments: BTreeMap<String, Assessment>,
    owners: BTreeSet<Uuid>,
    goals: BTreeSet<String>,
    operations: BTreeSet<String>,
    ticket: bool,
    pending: bool,
    message: bool,
    review: bool,
}

pub(super) fn build(db: &Connection, b: &Brief<'_>, now: i64) -> Result<Vec<Incident>> {
    let scope = b.scope();
    let mut seen = BTreeMap::new();
    let mut groups = BTreeMap::<String, Group>::new();
    for input in b.reports {
        let a = input.access;
        let adapter = match a.source {
            VerifiedSource::GitHub { .. } => Source::GitHub,
            VerifiedSource::Feishu { .. } => Source::Feishu,
        };
        if !a.repository.eq_ignore_ascii_case(b.repository)
            || a.audience != b.audience
            || !b.sources.iter().any(|s| s.source == adapter)
        {
            return Err(invalid("triage report outside configured scope"));
        }
        intake::require_report(db, a, input.report)?;
        let (id, complete) = key(&scope, input)?;
        if seen
            .insert(input.report, id.clone())
            .is_some_and(|v| v != id)
        {
            return Err(invalid("one suggestion belongs to multiple incidents"));
        }
        let group = groups.entry(id).or_default();
        let assessment = b.rubric.assess(input.signals, complete);
        if let Some(old) = group.assessments.get(input.report) {
            if old != &assessment {
                return Err(invalid("conflicting assessment for one suggestion"));
            }
        }
        group.assessments.insert(input.report.into(), assessment);
        if let Some(owner) = input.owner {
            group.owners.insert(owner);
        }
        let goal: Option<String> = db
            .query_row(
                "SELECT goal FROM goal_report_routes WHERE report=?1",
                [input.report],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = goal {
            group.goals.insert(id);
        }
        let (ticket, message, pending): (bool, bool,bool) = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM goal_report_effects WHERE report=?1 AND kind='ticket'),
            EXISTS(SELECT 1 FROM goal_report_effects WHERE report=?1 AND kind='message'), EXISTS(SELECT 1 FROM goal_report_effects WHERE report=?1 AND kind='ticket' AND object IS NULL)",
            [input.report],
            |r| Ok((r.get(0)?, r.get(1)?,r.get(2)?)),
        )?;
        if ticket || message {
            group.operations.insert(input.report.into());
        }
        group.ticket |= ticket;
        group.pending |= pending;
        group.message |= message;
        group.review |= !ownership::allow_effect(db, input.report)?;
    }

    let mut out = Vec::new();
    for (id, g) in groups {
        out.push(g.finish(db, b, id, now)?);
    }
    out.sort_by(|a, b| a.priority.cmp(&b.priority).then(a.id.cmp(&b.id)));
    Ok(out)
}

struct Issued {
    owner: String,
    due: i64,
    acknowledged: Option<i64>,
    escalation: String,
    delivered: bool,
}

impl Issued {
    fn action(self, owner: Option<Uuid>, now: i64) -> Result<Action> {
        let escalation = Uuid::parse_str(&self.escalation)
            .map_err(|_| invalid("invalid escalation reference"))?;
        // A changed recipient cannot inherit another owner's receipt. Missing
        // routing data cannot erase a reply or redirect a pending escalation.
        Ok(if owner.is_some_and(|v| v.to_string() != self.owner) {
            Action::Review
        } else if self.acknowledged.is_some_and(|t| t >= self.due) {
            Action::LateAcknowledgement(escalation)
        } else if self.acknowledged.is_some() {
            Action::Acknowledged
        } else if owner.is_none() || now >= self.due {
            Action::Escalate(escalation)
        } else if !self.delivered {
            Action::ReconcileMessage
        } else {
            Action::AwaitOwner
        })
    }
}

impl Group {
    fn finish(mut self, db: &Connection, b: &Brief<'_>, id: String, now: i64) -> Result<Incident> {
        let saved: Option<String> = db
            .query_row(
                "SELECT report FROM triage_anchors WHERE incident=?1",
                [&id],
                |r| r.get(0),
            )
            .optional()?;
        let anchor = saved
            .or_else(|| self.operations.first().cloned())
            .unwrap_or_else(|| self.assessments.first_key_value().unwrap().0.clone());
        self.review |= !self.assessments.contains_key(&anchor)
            || self.operations.iter().any(|v| v != &anchor)
            || self.goals.len() > 1
            || self.owners.len() > 1;
        let owner = self.owners.first().copied();
        if let Some(person) = owner {
            let current = store::latest(db, person)?;
            self.review |= current.mission.role != Role::Engineering
                || !current.enabled
                || current.expires_ms.is_some_and(|t| t <= now);
        }
        let goal = self.goals.first().cloned();
        let candidate = goal
            .as_deref()
            .map(|g| ownership::route(db, g))
            .transpose()?
            .and_then(|r| r.candidate);
        let priority = self.assessments.values().map(|a| a.priority).min().unwrap();
        let handoff = db
            .query_row(
                "SELECT h.owner,h.due,h.acknowledged,h.escalation,
                 EXISTS(SELECT 1 FROM goal_report_effects e WHERE e.operation=h.operation
                        AND e.report=?2 AND e.kind='message' AND e.object IS NOT NULL)
                 FROM triage_handoffs h WHERE h.incident=?1",
                params![id, anchor],
                |r| {
                    Ok(Issued {
                        owner: r.get(0)?,
                        due: r.get(1)?,
                        acknowledged: r.get(2)?,
                        escalation: r.get(3)?,
                        delivered: r.get(4)?,
                    })
                },
            )
            .optional()?;
        let mut due_ms = b.due_ms;
        let action = if self.review {
            Action::Review
        } else if let Some(issued) = handoff {
            due_ms = issued.due;
            issued.action(owner, now)?
        } else if self
            .assessments
            .values()
            .any(|a| a.priority == Priority::Unconfirmed)
            || self.message
        {
            Action::Review
        } else if candidate.is_some() {
            Action::Verify
        } else if goal.is_some() {
            Action::FollowGoal
        } else if owner.is_none() || now >= due_ms {
            Action::Escalate(b.escalation)
        } else if self.pending {
            Action::ReconcileTicket
        } else if self.ticket {
            Action::ReuseTicket
        } else {
            Action::Assign
        };
        Ok(Incident {
            id,
            anchor,
            assessments: self.assessments,
            priority,
            owner,
            due_ms,
            goal,
            candidate,
            action,
            ticket: self.ticket,
            message: self.message,
        })
    }
}
