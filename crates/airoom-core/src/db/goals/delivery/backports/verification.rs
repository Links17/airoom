use super::*;

impl Record {
    pub fn request_url(&self) -> Option<String> {
        Some(format!(
            "https://github.com/{}/issues/{}",
            self.request.repository,
            self.acknowledgement.as_ref()?.number
        ))
    }
    pub fn merged_url(&self) -> Option<String> {
        let Stage::Merged { pull, .. } = self.stage else {
            return None;
        };
        Some(format!(
            "https://github.com/{}/pull/{pull}",
            self.request.repository
        ))
    }
}

impl WorkspaceDb {
    /// Reuse all delivery gates on the child goal. Neither a request nor
    /// evidence from the mainline batch grants permission to publish.
    pub fn advance_backport(
        &self,
        allow: &Allowlist,
        id: Uuid,
        b: &Batch,
        checkout: &Path,
        p: &Policy,
        adapter: &mut impl GitHub,
    ) -> Result<Record> {
        let _owner = self.execution_owner()?;
        let mut r = self.backport(id)?;
        let req = &r.request;
        let target = authorized(allow, req)?;
        let assignment = r
            .assignment
            .as_ref()
            .ok_or_else(|| invalid("no release assignment"))?;
        let route = &p.route;
        if route.repository != req.repository
            || route.source != req.branch()
            || route.target != req.target
            || route.base != assignment.base
            || b.plan().goal() != (assignment.child.as_str(), assignment.revision)
            || !target.checks.is_subset(&p.required)
            || !target
                .checks
                .iter()
                .all(|name| b.plan().checks().iter().any(|c| &c.name == name))
        {
            return Err(invalid(
                "wrong release route, child or missing target-specific checks",
            ));
        }
        let sha = match &r.stage {
            Stage::Candidate { sha } => sha.clone(),
            Stage::Verified { sha, batch } if *batch == b.id() => sha.clone(),
            Stage::Merged { .. } => return Ok(r),
            _ => return Err(invalid("no matching release candidate")),
        };
        if route.head != sha || !valid_policy(p) {
            return Err(invalid("candidate or policy mismatch"));
        }
        // A decision or a competing update must not slip between the local
        // eligibility check and recording the verified release candidate.
        self.with_candidate(b, checkout, p, |tx, _, _| {
            if load(tx, id)? != r {
                return Err(invalid("target changed"));
            }
            if matches!(r.stage, Stage::Candidate { .. }) {
                r.stage = Stage::Verified { sha, batch: b.id() };
                save(tx, &r)?;
            }
            Ok(())
        })?
        .map_err(|stop| match stop {
            Preview::Blocked(reason) => invalid(reason),
            _ => invalid("release candidate has not passed local checks"),
        })?;
        if let Progress::Integrated(record) =
            self.advance_scoped(b, checkout, p, adapter, Some(id))?
        {
            let Some(ResultKind::Integrated { merge_sha }) = record.result() else {
                return Err(invalid("missing integration result"));
            };
            let mut next = r.clone();
            next.stage = Stage::Merged {
                sha: merge_sha.clone(),
                pull: record
                    .pull_number()
                    .ok_or_else(|| invalid("missing release PR"))?,
                operation: record.operation.id,
            };
            r = self.update_backport(&r, next)?;
        }
        Ok(r)
    }
}
