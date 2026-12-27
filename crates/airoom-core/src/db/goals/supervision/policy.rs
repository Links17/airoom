use super::*;

pub(super) fn advise(
    d: &Dispatch,
    key: RunKey,
    observation: Observation,
    control: Control,
    replacements: u8,
    issued: u8,
    now_ms: i64,
) -> Action {
    let inspection = d.inspect(now_ms);
    if control != Control::Running || inspection.stage == Stage::Settled || !inspection.overdue {
        return Action::Wait;
    }
    match inspection.stage {
        Stage::Deliver => {
            if issued >= 2 {
                Action::Escalate
            } else {
                Action::Redeliver
            }
        }
        Stage::Verify => {
            if issued >= 2 {
                Action::Escalate
            } else {
                Action::RequestDecision
            }
        }
        Stage::Acknowledge | Stage::Work => match observation {
            Observation::Unknown => Action::Inspect,
            Observation::Running(run) if run != key => Action::Inspect,
            Observation::Stopped(run) if run != key => Action::Inspect,
            Observation::Running(_) => {
                if issued == 0 {
                    Action::RequestStop
                } else {
                    Action::Escalate
                }
            }
            Observation::Stopped(_) => {
                if replacements < MAX_RETRIES && d.generation.is_none() {
                    Action::Retry
                } else {
                    Action::Escalate
                }
            }
        },
        Stage::Settled => Action::Wait,
    }
}
