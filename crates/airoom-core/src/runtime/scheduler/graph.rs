use super::*;

pub(super) const MAX_UNITS: usize = 4096;

pub(super) fn validate_graph(units: &[Unit]) -> Result<()> {
    let n = units.len();
    if n == 0 || n > MAX_UNITS {
        return Err(invalid(&format!("unit count {} outside 1..=4096", n)));
    }
    let mut by_id: BTreeMap<String, usize> = BTreeMap::new();
    for (i, u) in units.iter().enumerate() {
        if by_id.insert(u.id.clone(), i).is_some() {
            return Err(invalid(&format!("duplicate unit id {}", u.id)));
        }
    }
    let mut indegree = vec![0usize; n];
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for (i, u) in units.iter().enumerate() {
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        for d in &u.dependencies {
            if !seen.insert(d.as_str()) {
                return Err(invalid(&format!("duplicate edge {} -> {}", u.id, d)));
            }
            let j = match by_id.get(d.as_str()) {
                Some(&j) => j,
                None => return Err(invalid(&format!("unknown dependency {} -> {}", u.id, d))),
            };
            adj[j].push(i);
            indegree[i] += 1;
        }
    }
    let mut ready: BTreeSet<usize> = (0..n).filter(|&i| indegree[i] == 0).collect();
    let mut processed = 0usize;
    while let Some(&i) = ready.iter().next() {
        ready.remove(&i);
        processed += 1;
        for &k in &adj[i] {
            indegree[k] -= 1;
            if indegree[k] == 0 {
                ready.insert(k);
            }
        }
    }
    if processed == n {
        return Ok(());
    }
    // Every remaining node has an unmet dependency. Follow the blocked
    // edges to report a real cycle, excluding downstream nodes.
    let mut cur = indegree
        .iter()
        .position(|n| *n > 0)
        .ok_or_else(|| invalid("invalid graph"))?;
    let mut path = Vec::<usize>::new();
    let mut pos = BTreeMap::new();
    loop {
        if let Some(p) = pos.insert(cur, path.len()) {
            let mut names: Vec<_> = path[p..].iter().map(|&i| units[i].id.as_str()).collect();
            names.push(units[cur].id.as_str());
            return Err(invalid(&format!(
                "dependency cycle: {}",
                names.join(" -> ")
            )));
        }
        path.push(cur);
        cur = units[cur]
            .dependencies
            .iter()
            .map(|d| by_id[d])
            .find(|&j| indegree[j] > 0)
            .ok_or_else(|| invalid("invalid dependency graph"))?;
    }
}
