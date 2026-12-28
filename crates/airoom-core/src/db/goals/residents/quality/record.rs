use super::*;
use crate::db::goals::verification::{quality_records, Batch};

impl Track {
    fn record(
        &mut self,
        batch: Uuid,
        checks: &[Check],
        records: Vec<ResultRecord>,
        finished: &BTreeMap<Uuid, String>,
        aborted: &BTreeSet<Uuid>,
    ) -> Result<bool> {
        let Some(front) = self.queue.front() else {
            return Err(invalid("no pending integration"));
        };
        let sha = front.sha.clone();
        if checks != self.checks() {
            return Err(invalid("checklist differs from the pinned plan"));
        }
        let selected: Vec<_> = self.selected().into_iter().collect();
        let before = self.reports.len();
        for result in records {
            let e = &result.evidence;
            let surface = *selected
                .get(e.criterion)
                .ok_or_else(|| invalid("unknown release check"))?;
            if e.candidate_sha != sha {
                return Err(invalid("different integration candidate"));
            }
            if !self.pending().contains(&surface)
                || self
                    .reports
                    .iter()
                    .any(|r| r.result.ticket == result.ticket)
            {
                continue;
            }
            let settled = match e.outcome {
                Outcome::Passed => finished.get(&result.ticket) == Some(&e.digest),
                Outcome::Failed | Outcome::NotRun => aborted.contains(&result.ticket),
            };
            if !settled {
                continue;
            }
            let open = self
                .incidents
                .iter_mut()
                .find(|i| i.surface == surface && i.resolved.is_none());
            match (e.outcome.clone(), open) {
                (Outcome::Failed, Some(i)) => i.failed.push(sha.clone()),
                (Outcome::Failed, None) => self.incidents.push(Incident {
                    id: Uuid::new_v4(),
                    surface,
                    failed: vec![sha.clone()],
                    resolved: None,
                }),
                (Outcome::Passed, Some(i)) => i.resolved = Some(sha.clone()),
                _ => {}
            }
            self.reports.push(Report {
                surface,
                batch,
                result,
            });
        }
        if self.reports.len() == before {
            return Ok(false);
        }
        if self.pending().is_empty() {
            let completed = self
                .queue
                .pop_front()
                .ok_or_else(|| invalid("no inspection"))?;
            self.inspected = completed.sha.clone();
            if self.incidents.iter().all(|i| i.resolved.is_some()) {
                self.passing = Some(completed.sha.clone());
            }
            self.history.push(completed);
            self.include_open();
        }
        Ok(true)
    }
}
impl WorkspaceDb {
    pub(crate) fn credit_quality(
        &self,
        expected: &Track,
        b: &Batch,
        finished: &BTreeMap<Uuid, String>,
        aborted: &BTreeSet<Uuid>,
        now: i64,
    ) -> Result<Track> {
        let mut db = self.goals_mutex()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut s = load(&tx, expected.id)?;
        if &s != expected
            || !s.enabled
            || s.queue.front().map(|g| &g.sha) != Some(&b.plan().candidate().sha)
        {
            return Err(invalid("quality schedule or candidate changed"));
        }
        s.active(&tx, now)?;
        let tip = range::head(&s.repo, &s.branch)?;
        let tail = &s
            .queue
            .back()
            .ok_or_else(|| invalid("missing quality cursor"))?
            .sha;
        if &tip != tail
            && !crate::db::goals::worktrees::git(&s.repo, ["rev-list", "--first-parent", &tip])?
                .lines()
                .any(|sha| sha == tail)
        {
            return Err(invalid(
                "reconcile rewritten integration baseline before credit",
            ));
        }
        let records = quality_records(&tx, b)?;
        if s.record(b.id(), b.plan().checks(), records, finished, aborted)? {
            save(&tx, &mut s)?;
        }
        tx.commit()?;
        Ok(s)
    }
}
