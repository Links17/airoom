use crate::error::{AiRoomError, Result};
use rusqlite::{params, Connection, OptionalExtension};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkspaceIdentity {
    pub provider: String,
    /// Globally unique workspace instance ID within this database.
    pub workspace: String,
    pub repository: String,
    pub baseline: String,
    pub path: String,
    pub branch: String,
    pub expected_head: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Lease {
    pub output: String,
    pub identity: WorkspaceIdentity,
    pub generation: i64,
    pub owner: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedLease {
    pub output: String,
    pub identity: WorkspaceIdentity,
    pub generation: i64,
    pub owner: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReleaseEvidence {
    pub writer_stopped: bool,
    pub handoff_preserved: bool,
    pub workspace_clean: bool,
}

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS workspace_artifacts (
            operation TEXT PRIMARY KEY NOT NULL, source_json TEXT NOT NULL,
            digest TEXT NOT NULL, patch BLOB NOT NULL
        );
        CREATE TABLE IF NOT EXISTS workspace_restores (
            operation TEXT PRIMARY KEY NOT NULL REFERENCES workspace_artifacts(operation),
            output TEXT NOT NULL, owner TEXT NOT NULL, target_json TEXT,
            applying INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS goal_leases (
            output TEXT PRIMARY KEY,
            provider TEXT NOT NULL,
            workspace_id TEXT NOT NULL,
            repository_id TEXT NOT NULL,
            baseline_sha TEXT NOT NULL,
            canonical_path TEXT NOT NULL,
            branch TEXT NOT NULL,
            expected_head TEXT NOT NULL,
            generation INTEGER NOT NULL CHECK(generation > 0),
            owner TEXT NOT NULL,
            state TEXT NOT NULL CHECK(state IN ('active','released')),
            writer_stopped INTEGER NOT NULL DEFAULT 0,
            handoff_preserved INTEGER NOT NULL DEFAULT 0,
            workspace_clean INTEGER NOT NULL DEFAULT 0
        );
        CREATE UNIQUE INDEX IF NOT EXISTS goal_active_path
            ON goal_leases(canonical_path) WHERE state='active';
        CREATE UNIQUE INDEX IF NOT EXISTS goal_active_workspace
            ON goal_leases(workspace_id) WHERE state='active';",
    )?;
    Ok(())
}

struct Stored {
    lease: Lease,
    state: String,
}

fn get(conn: &Connection, output: &str) -> Result<Option<Stored>> {
    let mut stmt = conn.prepare(
        "SELECT provider, workspace_id, repository_id, baseline_sha, canonical_path, branch, expected_head, generation, owner, state FROM goal_leases WHERE output = ?1",
    )?;
    let row = stmt
        .query_row(params![output], |r| {
            let identity = WorkspaceIdentity {
                provider: r.get(0)?,
                workspace: r.get(1)?,
                repository: r.get(2)?,
                baseline: r.get(3)?,
                path: r.get(4)?,
                branch: r.get(5)?,
                expected_head: r.get(6)?,
            };
            Ok(Stored {
                lease: Lease {
                    output: output.to_string(),
                    identity,
                    generation: r.get(7)?,
                    owner: r.get(8)?,
                },
                state: r.get(9)?,
            })
        })
        .optional()?;
    Ok(row)
}

/// Read-only reconciliation of an exact scheduler output. A released row
/// retains its generation and identity but no longer carries an owner.
pub(crate) fn checkout_record(conn: &Connection, output: &str) -> Result<Option<(Lease, bool)>> {
    Ok(get(conn, output)?.map(|stored| (stored.lease, stored.state == "active")))
}

fn require_canonical_directory(raw: &str) -> Result<()> {
    let path = std::path::Path::new(raw);
    if !path.is_absolute()
        || path.parent().is_none()
        || !path.is_dir()
        || path.canonicalize()?.as_os_str() != path.as_os_str()
    {
        return Err(AiRoomError::Permission(
            "checkout must be an existing canonical directory".into(),
        ));
    }
    Ok(())
}

/// Reserve the output and checkout in one SQLite statement. A released row
/// retains its generation even when a different workspace takes over.
pub fn acquire(
    conn: &Connection,
    output: &str,
    identity: &WorkspaceIdentity,
    owner: &str,
) -> Result<Lease> {
    let id = identity;
    let full_sha = |v: &str| super::is_hex(v, 40) || super::is_hex(v, 64);
    require_canonical_directory(&id.path)?;
    if [
        output,
        owner,
        &id.provider,
        &id.workspace,
        &id.repository,
        &id.branch,
        &id.path,
    ]
    .iter()
    .any(|s| s.trim().is_empty() || s.trim() != *s)
        || !full_sha(&id.baseline)
        || !full_sha(&id.expected_head)
    {
        return Err(AiRoomError::InvalidInput(
            "incomplete workspace identity, output or owner".into(),
        ));
    }
    let generation = conn
        .query_row(
            "INSERT INTO goal_leases (output, provider, workspace_id, repository_id, baseline_sha,
                 canonical_path, branch, expected_head, generation, owner, state)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,1,?9,'active')
         ON CONFLICT(output) DO UPDATE SET
             provider=excluded.provider, workspace_id=excluded.workspace_id,
             repository_id=excluded.repository_id, baseline_sha=excluded.baseline_sha,
             canonical_path=excluded.canonical_path, branch=excluded.branch,
             expected_head=excluded.expected_head, generation=generation+1,
             owner=excluded.owner, state='active', writer_stopped=0,
             handoff_preserved=0, workspace_clean=0
         WHERE state='released' AND generation < 9223372036854775807
         RETURNING generation",
            params![
                output,
                id.provider,
                id.workspace,
                id.repository,
                id.baseline,
                id.path,
                id.branch,
                id.expected_head,
                owner
            ],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| {
            AiRoomError::Permission("output already leased or generation exhausted".into())
        })?;
    Ok(Lease {
        output: output.to_owned(),
        identity: id.clone(),
        generation,
        owner: owner.to_owned(),
    })
}

pub fn validate_lease(conn: &Connection, observed: &ObservedLease) -> Result<Lease> {
    if observed.output.is_empty() || observed.owner.is_empty() {
        return Err(AiRoomError::InvalidInput(
            "observed output and owner must be non-empty".into(),
        ));
    }
    let stored = get(conn, &observed.output)?
        .ok_or_else(|| AiRoomError::NotFound(format!("lease for output '{}'", observed.output)))?;
    if stored.state != "active" {
        return Err(AiRoomError::Permission("lease is not active".into()));
    }
    if stored.lease.generation != observed.generation
        || stored.lease.owner != observed.owner
        || stored.lease.identity != observed.identity
    {
        return Err(AiRoomError::Permission(
            "lease identity, generation, or owner mismatch".into(),
        ));
    }
    require_canonical_directory(&observed.identity.path)?;
    Ok(stored.lease)
}

/// Only the trusted supervisor can attest these conditions. The lease database
/// fences ownership changes and never executes or deletes a workspace.
pub fn release(
    conn: &Connection,
    observed: &ObservedLease,
    evidence: ReleaseEvidence,
) -> Result<()> {
    if !evidence.writer_stopped || !evidence.handoff_preserved || !evidence.workspace_clean {
        return Err(AiRoomError::Permission(
            "release requires stopped writer, preserved handoff, and clean workspace".into(),
        ));
    }
    validate_lease(conn, observed)?;
    let changed = conn.execute(
        "UPDATE goal_leases SET state='released', owner='', writer_stopped=1, handoff_preserved=1, workspace_clean=1 WHERE output=?1 AND generation=?2 AND owner=?3 AND state='active'",
        params![observed.output, observed.generation, observed.owner],
    )?;
    if changed != 1 {
        return Err(AiRoomError::Permission(
            "lease changed before release".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};
    use tempfile::tempdir;

    fn identity(dir: &tempfile::TempDir, provider: &str) -> WorkspaceIdentity {
        WorkspaceIdentity {
            provider: String::from(provider),
            workspace: String::from("ws-1"),
            repository: String::from("repo-1"),
            baseline: "a".repeat(40),
            path: dir.path().canonicalize().unwrap().to_str().unwrap().into(),
            branch: String::from("goal/out"),
            expected_head: "a".repeat(40),
        }
    }
    fn observed(l: &Lease) -> ObservedLease {
        ObservedLease {
            output: l.output.clone(),
            identity: l.identity.clone(),
            generation: l.generation,
            owner: l.owner.clone(),
        }
    }
    fn evidence() -> ReleaseEvidence {
        ReleaseEvidence {
            writer_stopped: true,
            handoff_preserved: true,
            workspace_clean: true,
        }
    }
    fn open(path: &std::path::Path) -> Connection {
        let c = Connection::open(path).unwrap();
        c.busy_timeout(std::time::Duration::from_secs(5)).unwrap();
        migrate(&c).unwrap();
        c
    }

    #[test]
    fn reject_invalid_checkout_and_aliasing_other_outputs() {
        let c = Connection::open_in_memory().unwrap();
        migrate(&c).unwrap();
        let dir = tempdir().unwrap();
        let mut id = identity(&dir, "git");
        assert!(acquire(&c, "a", &identity(&dir, " "), "owner").is_err());
        assert!(acquire(
            &c,
            "a",
            &WorkspaceIdentity {
                path: "relative".into(),
                ..id.clone()
            },
            "owner"
        )
        .is_err());
        let lease = acquire(&c, "a", &id, "owner").unwrap();
        id.workspace = "ws-2".into();
        assert!(acquire(&c, "b", &id, "owner").is_err());
        for bad in [
            ReleaseEvidence {
                workspace_clean: false,
                ..evidence()
            },
            ReleaseEvidence {
                handoff_preserved: false,
                ..evidence()
            },
        ] {
            assert!(release(&c, &observed(&lease), bad).is_err());
        }
        release(&c, &observed(&lease), evidence()).unwrap();
        acquire(&c, "b", &id, "owner").unwrap();
    }

    #[test]
    fn checkout_alias_and_disappearing_directory_stop_writes() {
        let c = Connection::open_in_memory().unwrap();
        migrate(&c).unwrap();
        let dir = tempdir().unwrap();
        let mut id = identity(&dir, "git");
        let held = acquire(&c, "one", &id, "worker").unwrap();
        id.workspace = "other".into();
        id.path.push_str("/.");
        assert!(acquire(&c, "two", &id, "other").is_err());
        #[cfg(unix)]
        {
            let sibling = tempdir().unwrap();
            let link = sibling.path().join("alias");
            std::os::unix::fs::symlink(dir.path(), &link).unwrap();
            id.path = link.to_str().unwrap().into();
            assert!(acquire(&c, "two", &id, "other").is_err());
        }
        dir.close().unwrap();
        assert!(validate_lease(&c, &observed(&held)).is_err());
        assert!(release(&c, &observed(&held), evidence()).is_err());
    }

    #[test]
    fn two_connections_contend_for_one_output() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("leases.db");
        let barrier = Arc::new(Barrier::new(2));
        let id = identity(&dir, "git");
        let mut handles = Vec::new();
        let connections = [open(&path), open(&path)];
        for (owner, c) in ["owner-a", "owner-b"].into_iter().zip(connections) {
            let b = barrier.clone();
            let id = id.clone();
            handles.push(std::thread::spawn(move || {
                b.wait();
                acquire(&c, "out", &id, owner).is_ok()
            }));
        }
        let wins = handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .filter(|ok| *ok)
            .count();
        assert_eq!(wins, 1);
        let c = open(&path);
        assert_eq!(get(&c, "out").unwrap().unwrap().lease.generation, 1);
    }

    #[test]
    fn generation_replay_and_old_owner_release_are_rejected() {
        let dir = tempdir().unwrap();
        let c = open(&dir.path().join("leases.db"));
        let id = identity(&dir, "git");
        let l1 = acquire(&c, "out", &id, "owner-a").unwrap();
        let o1 = observed(&l1);
        assert!(acquire(&c, "out", &id, "owner-b").is_err());
        let mut bad = evidence();
        bad.writer_stopped = false;
        assert!(release(&c, &o1, bad).is_err());
        release(&c, &o1, evidence()).unwrap();
        let l2 = acquire(&c, "out", &id, "owner-b").unwrap();
        assert_eq!(l2.generation, 2);
        assert!(matches!(
            validate_lease(&c, &o1),
            Err(AiRoomError::Permission(_))
        ));
        assert!(matches!(
            release(&c, &o1, evidence()),
            Err(AiRoomError::Permission(_))
        ));
        release(&c, &observed(&l2), evidence()).unwrap();
        assert!(matches!(
            validate_lease(&c, &o1),
            Err(AiRoomError::Permission(_))
        ));
    }

    #[test]
    fn missing_and_mismatched_identity_is_rejected() {
        let dir = tempdir().unwrap();
        let c = open(&dir.path().join("leases.db"));
        let id = identity(&dir, "git");
        let lease = acquire(&c, "out", &id, "owner").unwrap();
        let base = observed(&lease);
        assert!(validate_lease(&c, &base).is_ok());
        let missing = ObservedLease {
            output: "missing".into(),
            ..base.clone()
        };
        assert!(matches!(
            validate_lease(&c, &missing),
            Err(AiRoomError::NotFound(_))
        ));
        let mut cases: Vec<WorkspaceIdentity> = Vec::new();
        macro_rules! case {
            ($f:ident, $v:expr) => {{
                let mut w = id.clone();
                w.$f = $v;
                cases.push(w);
            }};
        }
        case!(provider, String::from("layerfs"));
        case!(workspace, String::from("ws-2"));
        case!(repository, String::from("repo-2"));
        case!(baseline, String::from("def456"));
        case!(path, String::from("/tmp/other"));
        case!(branch, String::from("goal/other"));
        case!(expected_head, String::from("def456"));
        for wrong in cases {
            let mut o = base.clone();
            o.identity = wrong;
            assert!(matches!(
                validate_lease(&c, &o),
                Err(AiRoomError::Permission(_))
            ));
        }
    }
}
