use super::*;
fn validate_outputs(parent: &Unit, children: &[Unit]) -> Result<()> {
    if children.len() < 2 {
        return Err(invalid("expected at least two children"));
    }

    let parent_inputs: BTreeSet<&str> = parent.inputs.iter().map(String::as_str).collect();
    let parent_outputs: BTreeSet<&str> = parent.outputs.iter().map(String::as_str).collect();
    let mut assigned: BTreeSet<&str> = BTreeSet::new();

    for child in children {
        for input in &child.inputs {
            if !parent_inputs.contains(input.as_str()) {
                return Err(invalid("child input outside parent"));
            }
        }

        if child.outputs.is_empty() {
            return Err(invalid("empty child outputs"));
        }

        for output in &child.outputs {
            if !parent_outputs.contains(output.as_str()) {
                return Err(invalid("child output outside parent"));
            }
            if !assigned.insert(output.as_str()) {
                return Err(invalid("output assigned more than once"));
            }
        }
    }

    if assigned.len() != parent.outputs.len() {
        return Err(invalid("parent outputs not assigned exactly once"));
    }

    Ok(())
}

impl Scheduler<'_> {
    /// Split only after the previous attempt was explicitly settled. Existing
    /// dependents keep their edge to the parent, now a join of all children.
    /// This creates no new reservation and transfers no execution authority.
    pub fn split(&mut self, host: &WorkspaceDb, p: &Permit, children: &[Unit]) -> Result<()> {
        let budget = self.budget.clone();
        let (tx, _) = self.begin_split(host, p)?;
        apply_split(tx, &budget, p, children)
    }

    pub(super) fn begin_split(
        &mut self,
        host: &WorkspaceDb,
        p: &Permit,
    ) -> Result<(rusqlite::Transaction<'_>, Vec<Entry>)> {
        let j = &p.job;
        check_host(self.runtime, &j.workspace, host)?;
        if !j.unit.exclusive.is_empty() || !host.scheduler_ready(&j.goal, j.revision)? {
            return Err(invalid("cannot split an exclusive or inactive assignment"));
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let entries = ledger::entries(&tx)?;
        if !entries
            .iter()
            .any(|e| &e.job == j && e.state == State::Aborted { ticket: p.id })
        {
            return Err(invalid(
                "split requires an aborted and fully released ticket",
            ));
        }
        // Fresh resident writers also have Role::Worker. Replacing their full
        // declaration with a join would break the trace-bound retry contract.
        if let Some(trace) = ledger::trace(&tx, p.id)? {
            if host.resident_dispatch(&trace)?.is_some() {
                return Err(invalid("supervised writer requires a bound replacement"));
            }
        }
        Ok((tx, entries))
    }
}

pub(super) fn apply_split(
    tx: rusqlite::Transaction<'_>,
    budget: &Budget,
    p: &Permit,
    children: &[Unit],
) -> Result<()> {
    let j = &p.job;
    if children.len() > graph::MAX_UNITS {
        return Err(invalid("expanded plan too large"));
    }
    validate_outputs(&j.unit, children)?;
    let mut plan = ledger::plan(&tx, &j.workspace, &j.goal, j.revision)?;
    if plan.len() + children.len() > graph::MAX_UNITS {
        return Err(invalid("expanded plan too large"));
    }
    let mut additions = Vec::new();
    for unit in children {
        resources::validate(unit)?;
        if unit.pool != j.unit.pool
            || unit.role != j.unit.role
            || unit.tree != j.unit.tree
            || unit.dependencies != j.unit.dependencies
            || unit.refs != j.unit.refs
            || unit.exclusive != j.unit.exclusive
            || unit.mounts < j.unit.mounts
            || unit.bytes < j.unit.bytes
        {
            return Err(invalid(
                "child changed execution constraints or reduced reserved headroom",
            ));
        }
        let child = Job {
            unit: unit.clone(),
            ..j.clone()
        };
        // Test each child alone. Temporary pressure only delays admission.
        if !fits(budget, &child, &[]) {
            return Err(invalid("split child exceeds the configured budget"));
        }
        if additions.iter().any(|a| conflicts(&child, a)) {
            return Err(invalid("split would share a writer"));
        }
        additions.push(child);
        plan.push(unit.clone());
    }
    validate_graph(&plan)?;
    for child in &additions {
        ledger::enqueue(&tx, child)?
    }
    ledger::save(
        &tx,
        j,
        &State::Split {
            ticket: p.id,
            children: children.iter().map(|u| u.id.clone()).collect(),
        },
    )?;
    tx.commit()?;
    Ok(())
}
