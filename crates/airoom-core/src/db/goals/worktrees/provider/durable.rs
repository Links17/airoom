use super::*;
use rusqlite::{params, OptionalExtension};

impl DurableProvider for GitProvider<'_> {
    fn validate_restore(&self, lease: &Lease, expected: &Checkpoint) -> Result<()> {
        let path = self.validate(lease)?;
        // Capture excludes ignored files and staging. Neither should appear
        // during a restore, even after an unconfirmed successful application.
        let status = git(
            &path,
            [
                "--no-optional-locks",
                "status",
                "--porcelain=v1",
                "-z",
                "--ignored",
                "--untracked-files=all",
                "--no-renames",
                "--ignore-submodules=none",
            ],
        )?;
        if status
            .split_terminator('\0')
            .any(|line| !(line.starts_with(' ') || line.starts_with("?? ")))
            || git(&path, ["ls-files", "-v", "-z"])?
                .split_terminator('\0')
                .any(|line| !line.starts_with("H "))
            || self.inspect(lease)? != expected.diff()
        {
            return Err(denied("inspect uncertain or modified restore"));
        }
        Ok(())
    }

    fn lookup(&self, operation: &str) -> Result<Option<Checkpoint>> {
        let row: Option<(String, String, Vec<u8>)> = self
            .conn
            .query_row(
                "SELECT source_json, digest, patch FROM workspace_artifacts WHERE operation = ?1",
                params![operation],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((source_json, digest, patch)) = row else {
            return Ok(None);
        };
        let source: Lease =
            serde_json::from_str(&source_json).map_err(|_| denied("invalid artifact source"))?;
        self.check_origin(&source)?;
        let checkpoint = Checkpoint::new(&source, patch);
        if checkpoint.digest() != digest {
            return Err(denied("artifact digest mismatch"));
        }
        Ok(Some(checkpoint))
    }

    fn save_once(&self, op: &str, source: &Lease, expected: &str) -> Result<Checkpoint> {
        if self.lookup(op)?.is_none() {
            let captured = self.checkpoint(source)?;
            if captured.digest() != expected {
                return Err(denied("workspace changed before capture"));
            }
            self.conn.execute(
                "INSERT INTO workspace_artifacts(operation,source_json,digest,patch)
                 VALUES (?1,?2,?3,?4) ON CONFLICT(operation) DO NOTHING",
                params![
                    op,
                    serde_json::to_string(source)?,
                    expected,
                    captured.diff()
                ],
            )?;
        }
        let winner = self
            .lookup(op)?
            .ok_or_else(|| denied("missing checkpoint"))?;
        if winner.source() != source || winner.digest() != expected {
            return Err(denied("different artifact already stored for operation"));
        }
        Ok(winner)
    }

    fn restore_once(&self, op: &str, cp: &Checkpoint, output: &str, owner: &str) -> Result<Lease> {
        let saved = self
            .lookup(op)?
            .ok_or_else(|| denied("unknown checkpoint"))?;
        if cp.digest() != saved.digest() || output == cp.source().output {
            return Err(denied("invalid restore request"));
        }
        self.prepare(&cp.source().identity.baseline)?;
        // Reserve before Git runs. If the process dies during allocation,
        // retain the checkout for inspection rather than claim a second one.
        if self.conn.execute(
            "INSERT INTO workspace_restores(operation,output,owner)
             VALUES (?1,?2,?3) ON CONFLICT(operation) DO NOTHING",
            params![op, output, owner],
        )? == 1
        {
            let lease = self.acquire(&cp.source().identity.baseline, output, owner)?;
            self.conn.execute(
                "UPDATE workspace_restores SET target_json=?1 WHERE operation=?2 AND target_json IS NULL",
                params![serde_json::to_string(&lease)?,op])?;
        }
        let target: Option<String> = self.conn.query_row(
            "SELECT target_json FROM workspace_restores WHERE operation=?1 AND output=?2 AND owner=?3",
            params![op, output, owner], |r| r.get(0),
        )?;
        let lease: Lease = serde_json::from_str(
            &target.ok_or_else(|| denied("inspect interrupted checkout allocation"))?,
        )?;
        let path = self.validate(&lease)?;
        let original = &cp.source().identity;
        if lease.output != output
            || lease.owner != owner
            || lease.identity.repository != original.repository
            || lease.identity.baseline != original.baseline
            || lease.identity.workspace == original.workspace
            || lease.identity.path == original.path
        {
            return Err(denied("restore identity mismatch"));
        }
        // Only the CAS winner may apply, and only to a pristine target.
        // After a crash during apply, compare actual bytes and never overwrite.
        let started: bool = self.conn.query_row(
            "SELECT applying FROM workspace_restores WHERE operation=?1",
            [op],
            |r| r.get(0),
        )?;
        if !started {
            if !self.inspect(&lease)?.is_empty()
                || !git(
                    &path,
                    [
                        "status",
                        "--porcelain=v1",
                        "--ignored",
                        "--untracked-files=all",
                    ],
                )?
                .is_empty()
            {
                return Err(denied("restore target changed before application"));
            }
            if self.conn.execute(
                "UPDATE workspace_restores SET applying=1 WHERE operation=?1 AND applying=0",
                [op],
            )? == 1
            {
                patch::apply(&path, cp.diff())?;
            }
        }
        self.validate_restore(&lease, cp)?;
        Ok(lease)
    }
}
