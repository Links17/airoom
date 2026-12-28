//! Room-independent, read-only recovery discovery. Opening an app never
//! starts a goal worker or runs normal workspace migrations as a side effect.
use crate::{
    config::ConfigStore,
    db::goals::startup::Inventory,
    models::{WorkspaceConfig, WorkspaceInfo},
};
use std::{collections::BTreeMap, fs, path::Path};

pub struct Startup {
    pub registry_unavailable: bool,
    /// Only Goals workspaces and inspection errors. This is not the chat registry.
    pub workspaces: BTreeMap<String, WorkspaceStartup>,
}

pub enum WorkspaceStartup {
    Ready(Inventory),
    Unavailable(StartupIssue),
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum StartupIssue {
    Duplicate,
    Identity,
    Database,
}

impl Startup {
    pub(crate) fn scan(store: &ConfigStore) -> Self {
        let Ok(entries) = store.registered_workspaces() else {
            return Self {
                registry_unavailable: true,
                workspaces: BTreeMap::new(),
            };
        };
        let mut ids = BTreeMap::new();
        let mut roots = BTreeMap::new();
        for info in &entries {
            *ids.entry(&info.id).or_insert(0) += 1;
            *roots.entry(&info.path).or_insert(0) += 1;
        }
        let mut workspaces = BTreeMap::new();
        for info in &entries {
            let state = if ids[&info.id] > 1 || roots[&info.path] > 1 {
                WorkspaceStartup::Unavailable(StartupIssue::Duplicate)
            } else {
                match inspect(info) {
                    Ok(Some(inventory)) => WorkspaceStartup::Ready(inventory),
                    Ok(None) => continue,
                    Err(issue) => WorkspaceStartup::Unavailable(issue),
                }
            };
            workspaces.insert(info.id.clone(), state);
        }
        Self {
            registry_unavailable: false,
            workspaces,
        }
    }
}

fn inspect(info: &WorkspaceInfo) -> Result<Option<Inventory>, StartupIssue> {
    match database_path(info)? {
        Some(path) => Inventory::read(&path).map_err(|_| StartupIssue::Database),
        None => Ok(None),
    }
}

pub(super) fn database_path(
    info: &WorkspaceInfo,
) -> Result<Option<std::path::PathBuf>, StartupIssue> {
    use StartupIssue::{Database, Identity};
    let root = Path::new(&info.path);
    if info.id.trim().is_empty()
        || !root.is_absolute()
        || root.canonicalize().map_err(|_| Identity)? != root
    {
        return Err(Identity);
    }
    let dir = root.join(".airoom");
    let metadata = dir.join("workspace.json");
    if !dir.symlink_metadata().map_err(|_| Identity)?.is_dir()
        || !metadata.symlink_metadata().map_err(|_| Identity)?.is_file()
    {
        return Err(Identity);
    }
    let bytes = fs::read(metadata).map_err(|_| Identity)?;
    let config: WorkspaceConfig = serde_json::from_slice(&bytes).map_err(|_| Identity)?;
    if config.id != info.id {
        return Err(Identity);
    }
    let path = ConfigStore::workspace_db_path(&info.path);
    match path.symlink_metadata() {
        Ok(meta) if meta.is_file() => Ok(Some(path)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        _ => Err(Database),
    }
}
