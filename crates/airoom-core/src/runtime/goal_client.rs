//! Client projections never contain host identities, recovery handles, raw
//! dispatches or tool approvals. Only the server selects the access level.
use super::AppRuntime;
use crate::{
    db::goals::{
        authority::{HostKind, Status},
        commands::{Command, Cursor, Frame},
        supervision::{Control, Stage},
    },
    error::{AiRoomError, Result},
};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Debug, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Read { after: Option<Cursor> },
    Submit { command: Command },
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum Access {
    Observe,
    Control,
}

impl AppRuntime {
    pub fn desktop_goal_sync(&self, id: &str, request: Request) -> Result<Value> {
        self.client_goal_sync(id, request, Access::Control)
    }

    pub(crate) fn client_goal_sync(
        &self,
        id: &str,
        request: Request,
        access: Access,
    ) -> Result<Value> {
        match request {
            Request::Read { after } => Ok(project(self.goal_frame(id, after.as_ref())?, access)),
            Request::Submit { command } if access == Access::Control => {
                let receipt = self.apply_goal_command(id, &command)?;
                Ok(json!({
                    "id":receipt.id, "goal":receipt.goal, "revision":receipt.revision,
                    "version":receipt.version,"control_version":receipt.control_version,
                    "cursor":receipt.cursor
                }))
            }
            Request::Submit { .. } => {
                Err(AiRoomError::Permission("Goals access is read-only".into()))
            }
        }
    }
}

fn project(frame: Frame, access: Access) -> Value {
    let can_control = access == Access::Control;
    let now_ms = chrono::Utc::now().timestamp_millis();
    let authority = match frame.authority {
        Status::Available => "available",
        Status::Unconfirmed(_) => "unconfirmed",
        Status::Active(stamp) => match stamp.kind {
            HostKind::Headless => "headless",
            HostKind::Embedded => "embedded",
        },
    };
    let goals = frame
        .goals
        .into_iter()
        .map(|state| {
            let s = state.snapshot;
            let stage = state
                .dispatch
                .map(|dispatch| match dispatch.inspect(now_ms).stage {
                    Stage::Acknowledge => "acknowledge",
                    Stage::Work => "work",
                    Stage::Deliver => "deliver",
                    Stage::Verify => "verify",
                    Stage::Settled => "settled",
                });
            let prompts = if can_control && state.settings.control == Control::Running {
                state.prompts
            } else {
                Vec::new()
            };
            json!({
                "id":s.id,"title":s.spec.title,"version":s.version,"revision":s.revision,
                "control":state.settings.control,"control_version":state.settings.version,
                "stage":stage,"prompts":prompts,
                "spec":can_control.then_some(s.spec),"context":can_control.then_some(state.context)
            })
        })
        .collect::<Vec<_>>();
    let events = frame
        .events
        .into_iter()
        .map(|e| json!({"seq":e.seq,"goal":e.goal,"version":e.version}))
        .collect::<Vec<_>>();
    json!({"cursor":frame.cursor,"reset":frame.reset,"events":events,
           "goals":goals,"authority":authority,"can_control":can_control,"now_ms":now_ms})
}
