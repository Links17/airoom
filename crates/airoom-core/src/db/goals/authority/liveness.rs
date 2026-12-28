//! A separate lock for each generation. Never lock the SQLite data file.
//! A shared probe cannot make another reader appear to be the owner.
use super::*;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Write};
use std::path::PathBuf;

pub(super) struct Liveness {
    _file: File,
    path: PathBuf,
}

fn sidecar(conn: &Connection, id: Uuid) -> Result<PathBuf> {
    let db = conn
        .path()
        .filter(|p| std::path::Path::new(p).is_absolute())
        .ok_or_else(|| invalid("execution host requires a file-backed workspace"))?;
    Ok(PathBuf::from(format!("{db}.goals-{id}.lock")))
}

pub(super) fn start(conn: &Connection, id: Uuid) -> Result<Liveness> {
    let path = sidecar(conn, id)?;
    let mut file = OpenOptions::new()
        .write(true)
        .read(true)
        .create_new(true)
        .open(&path)?;
    if let Err(err) = file.try_lock() {
        drop(file);
        let _ = std::fs::remove_file(&path);
        return Err(invalid(&format!(
            "cannot acquire execution host lock: {err}"
        )));
    }
    if let Err(err) = file.write_all(id.as_bytes()).and_then(|_| file.sync_data()) {
        drop(file);
        let _ = std::fs::remove_file(&path);
        return Err(err.into());
    }
    Ok(Liveness { _file: file, path })
}

/// Only an existing, unlocked marker can prove that the host lost its lock.
/// A missing marker or inaccessible path is not permission to take over.
pub(super) fn held(conn: &Connection, id: Uuid) -> Result<bool> {
    let path = sidecar(conn, id)?;
    if !path.symlink_metadata()?.is_file() {
        return Err(invalid("invalid execution host marker"));
    }
    let mut file = File::open(&path)?;
    match file.try_lock_shared() {
        Ok(()) => {
            // A newly created empty file cannot prove an old owner exited.
            let mut bytes = [0u8; 16];
            file.read_exact(&mut bytes)?;
            if bytes != *id.as_bytes() || file.metadata()?.len() != 16 {
                return Err(invalid("execution host marker changed"));
            }
            Ok(false)
        }
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(e)) => Err(e.into()),
    }
}

pub(super) fn cleanup(conn: &Connection, id: Uuid) {
    if let Ok(path) = sidecar(conn, id) {
        let _ = std::fs::remove_file(path);
    }
}

impl Liveness {
    pub(super) fn remove(self) {
        drop(self._file);
        let _ = std::fs::remove_file(self.path);
    }
}
