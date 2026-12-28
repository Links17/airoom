use super::*;

/// Result of an opt-in planning turn. Only `Split` changes the queue.
/// None of these outcomes grants a permit or retries a writer.
#[derive(Debug, PartialEq, Eq)]
pub enum Fanout {
    CapacityLimited,
    NoGain,
    Split {
        workers: usize,
        serial_ms: u64,
        estimated_ms: u64,
    },
}

// Largest processing time first, with path order breaking ties. Compare
// every feasible width because the best partition need not use every slot.
fn balanced(
    costs: &BTreeMap<String, u64>,
    width: usize,
    overhead: u64,
    serial: u64,
) -> (Vec<Vec<String>>, u64) {
    let mut items: Vec<_> = costs.iter().collect();
    items.sort_by_key(|(_, ms)| std::cmp::Reverse(**ms));
    let mut best = (Vec::new(), serial);
    for n in 2..=width {
        // Stop once coordination alone costs as much as the best plan.
        let Some(extra) = overhead.checked_mul((n - 1) as u64) else {
            break;
        };
        if extra >= best.1 {
            break;
        }
        let mut loads = vec![0u64; n];
        let mut groups = vec![Vec::new(); n];
        for &(path, ms) in &items {
            let target = (0..n).min_by_key(|&i| loads[i]).unwrap();
            // The sum of all positive estimates was checked before planning.
            loads[target] += *ms;
            groups[target].push(path);
        }
        let peak = loads.into_iter().max().unwrap();
        if peak < best.1 - extra {
            best = (
                groups
                    .into_iter()
                    .map(|g| g.into_iter().cloned().collect())
                    .collect(),
                peak + extra,
            );
        }
    }
    best
}

impl Scheduler<'_> {
    /// The trusted host attests that outputs are independently verifiable.
    /// Supply one positive estimate per path and the serial cost of each
    /// extra worker, including handoff and integration. The ordered ID list
    /// caps the fan-out. The scheduler never infers independence from timing.
    pub fn split_adaptive(
        &mut self,
        host: &WorkspaceDb,
        p: &Permit,
        ids: &[String],
        costs: &BTreeMap<String, u64>,
        overhead_ms: u64,
    ) -> Result<Fanout> {
        let configured = self.budget.clone();
        let (tx, entries) = self.begin_split(host, p)?;
        let j = &p.job;
        let u = &j.unit;
        if u.role != Role::Worker
            || u.outputs.is_empty()
            || u.outputs.len() > 4096
            || ids.is_empty()
            || ids.len() > 50
            || ids.iter().any(|id| !resources::key(id) || id == &u.id)
            || ids.iter().collect::<BTreeSet<_>>().len() != ids.len()
        {
            return Err(invalid(
                "expected an ordinary writer and distinct child IDs",
            ));
        }
        if u.outputs.len() != costs.len()
            || u.outputs.iter().collect::<BTreeSet<_>>().len() != costs.len()
            || u.outputs.iter().any(|path| !costs.contains_key(path))
        {
            return Err(invalid("expected one estimate per output"));
        }
        let serial_ms = costs.values().try_fold(0u64, |sum, &ms| {
            sum.checked_add(ms)
                .filter(|_| ms > 0)
                .ok_or_else(|| invalid("invalid output duration"))
        })?;
        for (i, path) in u.outputs.iter().enumerate() {
            if u.outputs[..i]
                .iter()
                .chain(&u.inputs)
                .any(|other| resources::path_overlap(path, other))
            {
                return Err(invalid("adaptive split requires independent outputs"));
            }
        }
        let (budget, held) = resources::available(&configured, &entries)?;
        let cap = ids.len().min(costs.len());
        if cap < 2 {
            return Ok(Fanout::NoGain);
        }
        // Aborted parents and completed siblings keep their evidence and
        // still count toward the per-revision graph limit.
        let used = entries
            .iter()
            .filter(|e| {
                e.job.workspace == j.workspace
                    && e.job.goal == j.goal
                    && e.job.revision == j.revision
            })
            .count();
        let cap = cap.min(graph::MAX_UNITS.saturating_sub(used));
        let Some(width) = (2..=cap)
            .rev()
            .find(|&n| resources::fits_width(&budget, j, &held, n))
        else {
            return Ok(Fanout::CapacityLimited);
        };
        let (groups, estimated_ms) = balanced(costs, width, overhead_ms, serial_ms);
        if groups.is_empty() {
            return Ok(Fanout::NoGain);
        }
        let children: Vec<_> = ids
            .iter()
            .zip(groups)
            .map(|(id, outputs)| Unit {
                id: id.clone(),
                outputs,
                ..u.clone()
            })
            .collect();
        for child in &children {
            if !host.design_ready(
                &j.goal,
                j.revision,
                &child.id,
                &child.outputs,
                &child.refs,
                None,
            )? {
                return Err(invalid("split requires a design decision for each child"));
            }
        }
        expansion::apply_split(tx, &configured, p, &children)?;
        Ok(Fanout::Split {
            workers: children.len(),
            serial_ms,
            estimated_ms,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cost_selects_width_with_stable_ties_and_no_overflow() {
        let costs = BTreeMap::from([
            ("a".into(), 8),
            ("b".into(), 7),
            ("c".into(), 6),
            ("d".into(), 5),
        ]);
        for (cap, overhead, workers, ms) in [
            (4, 0, 4, 8),
            (4, 2, 4, 14),
            (4, 3, 2, 16),
            (4, 6, 2, 19),
            (4, 13, 0, 26),
            (3, 0, 3, 11),
            (3, 2, 2, 15),
            (4, u64::MAX, 0, 26),
        ] {
            let (bins, span) = balanced(&costs, cap, overhead, 26);
            assert_eq!((bins.len(), span), (workers, ms));
        }
    }
}
