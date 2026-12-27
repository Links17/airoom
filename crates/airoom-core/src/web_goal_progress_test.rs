use super::*;
use crate::config::ConfigStore;
use crate::db::{goals::GoalSpec, WorkspaceDb};
use crate::models::GlobalConfig;

#[tokio::test]
async fn workspace_progress_matches_runtime_without_initializing_a_cold_workspace() {
    let tmp = tempfile::tempdir().unwrap();
    let store = ConfigStore::with_global_dir(tmp.path().join("config")).unwrap();
    let root = tmp.path().join("workspace");
    std::fs::create_dir(&root).unwrap();
    let info = store.register_or_open_workspace(&root).unwrap();
    let path = ConfigStore::workspace_db_path(&info.path);
    let rt = Arc::new(AppRuntime::with_config_store(store).unwrap());
    let endpoint = format!("/api/workspaces/{}/goal_progress", info.id);
    let (_, empty) = dispatch_api("GET", &endpoint, &HashMap::new(), &[], &rt, None)
        .await
        .unwrap();
    assert_eq!(empty, serde_json::json!([]));
    assert!(!path.exists());
    let db = WorkspaceDb::open(&path, &GlobalConfig::default().agent_templates, 4, "en").unwrap();
    let goal = db
        .create_goal(GoalSpec {
            title: "new".into(),
            baseline_commit: "a".repeat(40),
            allowed_scope: vec!["src".into()],
            delivery_boundary: "local".into(),
            criteria: vec!["build".into()],
        })
        .unwrap();
    let runtime_view = rt.goal_progress(&info.id).unwrap();
    let (status, value) = dispatch_api("GET", &endpoint, &HashMap::new(), &[], &rt, None)
        .await
        .unwrap();
    assert_eq!(status, 200);
    assert_eq!(value, serde_json::to_value(&runtime_view).unwrap());
    assert_eq!(value[0]["goal_id"], goal.id);
    assert_eq!(value[0]["checks"][0]["status"], "missing");
    assert_eq!(db.goal_snapshot(&goal.id, None).unwrap(), goal);
}
