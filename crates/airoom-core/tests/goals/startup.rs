use super::*;
use airoom_core::db::goals::supervision::{Control, Limits};
use airoom_core::runtime::goal_startup::WorkspaceStartup;
use airoom_core::{config::ConfigStore, runtime::AppRuntime};
use std::fs;

#[test]
fn startup_discovers_workspace_without_opening_room() {
    let root = tempdir().unwrap();
    let global = root.path().join("global");
    let store = ConfigStore::with_global_dir(global).unwrap();
    let ws = root.path().join("ws");
    fs::create_dir_all(&ws).unwrap();

    let info = store.register_or_open_workspace(&ws).unwrap();
    let db_path = ConfigStore::workspace_db_path(&info.path);
    let db = open_db(&db_path);
    use airoom_core::db::goals::decisions::{DecisionKey, Kind};
    let goal = db.create_goal(spec(&["x"])).unwrap();
    let key = DecisionKey {
        criterion: 0,
        question: "location".into(),
        scope: "ui".into(),
        risk: "low".into(),
        authority: "owner".into(),
        constraints: "desktop".into(),
        kind: Kind::Ux,
    };
    db.request_decision_until(&goal, key, i64::MAX).unwrap();
    let expected = db.recovery_inventory().unwrap();
    drop(db);

    let runtime = AppRuntime::with_config_store(store).unwrap();
    let startup = runtime.goal_startup();

    assert!(!startup.registry_unavailable);
    assert_eq!(startup.workspaces.len(), 1);
    let inventory = match startup.workspaces.values().next().unwrap() {
        WorkspaceStartup::Ready(inventory) => inventory,
        WorkspaceStartup::Unavailable(_) => panic!("workspace should be ready"),
    };
    assert_eq!(inventory.controls.len(), 1);
    assert_eq!(inventory.controls[0].revision, 1);
    assert_eq!(inventory, &expected);
    assert_eq!(inventory.interactions[0].expires_ms, Some(i64::MAX));
}

#[test]
fn startup_preserves_registry_missing_and_legacy_databases() {
    let root = tempdir().unwrap();
    let global = root.path().join("global");
    let store = ConfigStore::with_global_dir(global.clone()).unwrap();

    let missing_ws = root.path().join("missing");
    fs::create_dir_all(&missing_ws).unwrap();
    let missing_info = store.register_or_open_workspace(&missing_ws).unwrap();
    let missing_db = ConfigStore::workspace_db_path(&missing_info.path);
    assert!(!missing_db.exists());

    let legacy_ws = root.path().join("legacy");
    fs::create_dir_all(&legacy_ws).unwrap();
    let legacy_info = store.register_or_open_workspace(&legacy_ws).unwrap();
    let legacy_db = ConfigStore::workspace_db_path(&legacy_info.path);
    if let Some(parent) = legacy_db.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    {
        let conn = Connection::open(&legacy_db).unwrap();
        conn.execute_batch("create table legacy(x integer); insert into legacy values (1);")
            .unwrap();
    }

    let registry_before = fs::read(global.join("workspaces.json")).unwrap();
    let legacy_before = fs::read(&legacy_db).unwrap();

    let runtime = AppRuntime::with_config_store(store).unwrap();
    assert!(runtime.goal_startup().workspaces.is_empty());
    // The recovery inventory is separate from normal chat discovery.
    assert_eq!(runtime.list_workspaces().unwrap().len(), 2);

    assert_eq!(
        fs::read(global.join("workspaces.json")).unwrap(),
        registry_before
    );
    assert!(!missing_db.exists());
    assert_eq!(fs::read(&legacy_db).unwrap(), legacy_before);
}

#[test]
fn bad_database_is_isolated_from_ready_workspace() {
    let root = tempdir().unwrap();
    let global = root.path().join("global");
    let store = ConfigStore::with_global_dir(global).unwrap();

    let good_ws = root.path().join("good");
    fs::create_dir_all(&good_ws).unwrap();
    let good_info = store.register_or_open_workspace(&good_ws).unwrap();
    let good_db = ConfigStore::workspace_db_path(&good_info.path);
    let db = open_db(&good_db);
    let _goal = db.create_goal(spec(&["x"])).unwrap();
    drop(db);

    let bad_ws = root.path().join("bad");
    fs::create_dir_all(&bad_ws).unwrap();
    let bad_info = store.register_or_open_workspace(&bad_ws).unwrap();
    let bad_db = ConfigStore::workspace_db_path(&bad_info.path);
    if let Some(parent) = bad_db.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(&bad_db, b"not a sqlite database").unwrap();

    let runtime = AppRuntime::with_config_store(store).unwrap();
    let startup = runtime.goal_startup();

    assert!(!startup.registry_unavailable);
    assert_eq!(startup.workspaces.len(), 2);
    let (mut ready, mut unavailable) = (0, 0);
    for state in startup.workspaces.values() {
        match state {
            WorkspaceStartup::Ready(inventory) => {
                ready += 1;
                assert_eq!(inventory.controls.len(), 1);
            }
            WorkspaceStartup::Unavailable(_) => unavailable += 1,
        }
    }
    assert_eq!((ready, unavailable), (1, 1));
}

#[test]
fn paused_supervision_survives_reopen() {
    let root = tempdir().unwrap();
    let global = root.path().join("global");
    let store = ConfigStore::with_global_dir(global).unwrap();
    let ws = root.path().join("ws");
    fs::create_dir_all(&ws).unwrap();

    let info = store.register_or_open_workspace(&ws).unwrap();
    let db_path = ConfigStore::workspace_db_path(&info.path);
    let db = open_db(&db_path);
    let goal = db.create_goal(spec(&["x"])).unwrap();
    db.configure_supervision(&goal, 0, Control::Paused, Limits::default())
        .unwrap();
    drop(db);

    let runtime = AppRuntime::with_config_store(store).unwrap();
    let startup = runtime.goal_startup();
    let inventory = match startup.workspaces.values().next().unwrap() {
        WorkspaceStartup::Ready(inventory) => inventory,
        WorkspaceStartup::Unavailable(_) => panic!("workspace should be ready"),
    };
    assert_eq!(inventory.controls.len(), 1);
    assert_eq!(inventory.controls[0].settings.control, Control::Paused);
}

#[test]
fn registry_errors_never_authorize_an_ambiguous_workspace() {
    use airoom_core::runtime::goal_startup::StartupIssue;
    let root = tempdir().unwrap();
    let global = root.path().join("app");
    let store = ConfigStore::with_global_dir(global.clone()).unwrap();
    let ws = root.path().join("ws");
    fs::create_dir(&ws).unwrap();
    let info = store.register_or_open_workspace(&ws).unwrap();
    let path = ConfigStore::workspace_db_path(&info.path);
    let registry = global.join("workspaces.json");
    let launch = || AppRuntime::with_config_store(store.clone()).unwrap();
    let mut other = info.clone();
    other.id = "another-id".into();
    fs::write(&registry, serde_json::to_vec(&[&info, &other]).unwrap()).unwrap();
    let runtime = launch();
    let startup = runtime.goal_startup();
    assert_eq!(startup.workspaces.len(), 2);
    assert!(startup.workspaces.values().all(|state| matches!(
        state,
        WorkspaceStartup::Unavailable(StartupIssue::Duplicate)
    )));
    fs::write(&registry, serde_json::to_vec(&[&other]).unwrap()).unwrap();
    assert!(matches!(
        launch().goal_startup().workspaces[&other.id],
        WorkspaceStartup::Unavailable(StartupIssue::Identity)
    ));
    fs::write(&registry, b"invalid registry").unwrap();
    assert!(launch().goal_startup().registry_unavailable);
    assert_eq!(fs::read(&registry).unwrap(), b"invalid registry");
    assert!(!path.exists());
}
