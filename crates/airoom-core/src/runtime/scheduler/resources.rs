use super::*;

pub(super) fn conflicts(a: &Job, b: &Job) -> bool {
    let (left, right) = (&a.unit, &b.unit);
    if left.exclusive.iter().any(|r| right.exclusive.contains(r)) {
        return true;
    }
    if a.workspace != b.workspace || left.tree != right.tree {
        return false;
    }
    left.outputs.iter().any(|a| {
        right
            .outputs
            .iter()
            .chain(&right.inputs)
            .any(|b| path_overlap(a, b))
    }) || right
        .outputs
        .iter()
        .any(|b| left.inputs.iter().any(|a| path_overlap(a, b)))
}

fn path_overlap(a: &str, b: &str) -> bool {
    use std::path::Path;
    Path::new(a).starts_with(b) || Path::new(b).starts_with(a)
}

#[cfg(test)]
mod tests {
    use super::path_overlap;

    #[test]
    fn path_overlap_examples() {
        assert!(path_overlap("src", "src"));
        assert!(path_overlap("src", "src/a"));
        assert!(path_overlap("src/a", "src"));
        assert!(path_overlap("src/a", "src/a/b"));
        assert!(!path_overlap("src", "src2"));
        assert!(!path_overlap("src/a", "src/ab"));
        assert!(!path_overlap("src/a", "bin/a"));
    }
}
pub(super) fn fits(b: &Budget, candidate: &Job, held: &[Job]) -> bool {
    if held.len() >= usize::from(b.team.min(50).min(b.host))
        || held.iter().any(|other| conflicts(candidate, other))
    {
        return false;
    }
    // At most 50 u16 mount counts fit in u32. Byte counts still need
    // checked arithmetic even when there is only one other reservation.
    let (mut writers, mut verification, mut mounts, mut bytes) = (0u16, 0u16, 0u32, 0u64);
    let mut pools = BTreeMap::<&str, u16>::new();
    for job in std::iter::once(candidate).chain(held) {
        let unit = &job.unit;
        let count = pools.entry(&unit.pool).or_default();
        *count += 1;
        if *count > b.pools.get(&unit.pool).copied().unwrap_or(0) {
            return false;
        }
        writers += u16::from(!unit.outputs.is_empty());
        verification += u16::from(unit.role == Role::Verify);
        mounts += u32::from(unit.mounts);
        let Some(sum) = bytes.checked_add(unit.bytes) else {
            return false;
        };
        bytes = sum;
    }
    writers <= b.writers
        && verification <= b.verification
        && mounts <= u32::from(b.mounts)
        && bytes <= b.storage
}

pub(super) fn key(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.ends_with('.')
        && s.bytes().all(|ch| {
            ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, b'.' | b'-' | b'_')
        })
}

pub(super) fn validate(u: &Unit) -> Result<()> {
    let normalized = |s: &String| s.len() <= 1024 && s.split('/').all(key);
    if !key(&u.id)
        || !u.dependencies.iter().all(|id| key(id))
        || !key(&u.tree)
        || !key(&u.pool)
        || !u
            .inputs
            .iter()
            .chain(&u.outputs)
            .chain(&u.refs)
            .all(normalized)
        || !u.exclusive.iter().all(|r| match r {
            Resource::Port(n) => *n != 0,
            Resource::Device(s) | Resource::Lock(s) | Resource::Publish(s) => normalized(s),
        })
    {
        return Err(invalid("invalid or noncanonical scheduler resource"));
    }
    Ok(())
}
