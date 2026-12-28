use super::*;
use crate::runtime::goal_client::{Access, Request};

// Browser requests already passed the normal bearer check. Only a host
// operator can opt a specific workspace into remote Goal mutations. The
// account-private SSH socket uses the same rights as the desktop.
fn access(id: &str, ssh: bool, enabled: &str) -> Access {
    if (cfg!(unix) && ssh)
        || enabled
            .split(',')
            .any(|w| !w.trim().is_empty() && w.trim() == id)
    {
        Access::Control
    } else {
        Access::Observe
    }
}

pub(super) async fn dispatch(
    rt: Arc<AppRuntime>,
    id: String,
    ssh: bool,
    body: &[u8],
) -> (u16, Value) {
    if id.is_empty() || id.contains(['/', '\\', '\0']) || body.len() > 128 * 1024 {
        return (400, json!({"error":"Invalid Goals request"}));
    }
    let Ok(request) = serde_json::from_slice::<Request>(body) else {
        return (400, json!({"error":"Invalid Goals request"}));
    };
    let enabled = std::env::var("AIROOM_GOAL_CONTROL_WORKSPACES").unwrap_or_default();
    let rights = access(&id, ssh, &enabled);
    match tokio::task::spawn_blocking(move || rt.client_goal_sync(&id, request, rights)).await {
        Ok(Ok(value)) => (200, value),
        Ok(Err(AiRoomError::Permission(_))) => (403, json!({"error":"Goals access is read-only"})),
        Ok(Err(AiRoomError::NotFound(_))) => (404, json!({"error":"Workspace unavailable"})),
        Ok(Err(AiRoomError::InvalidInput(_))) => {
            (400, json!({"error":"Invalid or stale Goals request"}))
        }
        _ => (500, json!({"error":"Goals unavailable"})),
    }
}

#[cfg(test)]
pub(super) mod tests;
