use crate::error::{AiRoomError, Result};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Role {
    Engineering,
    Triage,
    Ux,
    ReleaseQuality,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Handoff {
    Engineering,
    Prototype,
    Verification,
    None,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Completion {
    IndependentChecks,
    RankedFeedback,
    DesignChoice,
    ReleaseReport,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Escalation {
    Blocked,
    RiskOrBlocked,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mission {
    pub role: Role,
    pub handoff: Handoff,
    pub completion: Completion,
    pub escalation: Escalation,
}

fn invalid() -> AiRoomError {
    AiRoomError::InvalidInput("invalid mission".into())
}

impl Mission {
    pub fn validate(&self) -> Result<()> {
        let valid = match self.role {
            Role::Engineering => {
                matches!(self.handoff, Handoff::Engineering | Handoff::None)
                    && self.completion == Completion::IndependentChecks
            }
            Role::Triage => {
                matches!(self.handoff, Handoff::Engineering | Handoff::None)
                    && self.completion == Completion::RankedFeedback
            }
            Role::Ux => {
                matches!(self.handoff, Handoff::Prototype | Handoff::None)
                    && self.completion == Completion::DesignChoice
            }
            Role::ReleaseQuality => {
                matches!(self.handoff, Handoff::Verification | Handoff::None)
                    && self.completion == Completion::ReleaseReport
            }
        };
        if valid {
            Ok(())
        } else {
            Err(invalid())
        }
    }

    pub fn parse(markdown: &str) -> Result<Self> {
        if markdown.len() > 1024 {
            return Err(invalid());
        }
        let lines: Vec<_> = markdown.lines().collect();
        if lines.len() != 6 || lines[0] != "# SOUL v1" {
            return Err(invalid());
        }
        let role = match lines[1].strip_prefix("- Role = ").ok_or_else(invalid)? {
            "Engineering" => Role::Engineering,
            "Triage" => Role::Triage,
            "Ux" => Role::Ux,
            "ReleaseQuality" => Role::ReleaseQuality,
            _ => return Err(invalid()),
        };
        let handoff = match lines[2].strip_prefix("- Handoff = ").ok_or_else(invalid)? {
            "Engineering" => Handoff::Engineering,
            "Prototype" => Handoff::Prototype,
            "Verification" => Handoff::Verification,
            "None" => Handoff::None,
            _ => return Err(invalid()),
        };
        let completion = match lines[3]
            .strip_prefix("- Completion = ")
            .ok_or_else(invalid)?
        {
            "IndependentChecks" => Completion::IndependentChecks,
            "RankedFeedback" => Completion::RankedFeedback,
            "DesignChoice" => Completion::DesignChoice,
            "ReleaseReport" => Completion::ReleaseReport,
            _ => return Err(invalid()),
        };
        let escalation = match lines[4]
            .strip_prefix("- Escalation = ")
            .ok_or_else(invalid)?
        {
            "Blocked" => Escalation::Blocked,
            "RiskOrBlocked" => Escalation::RiskOrBlocked,
            _ => return Err(invalid()),
        };
        if lines[5] != "- Exclusions = direct edits, tool grants, self-approval, delivery" {
            return Err(invalid());
        }
        let mission = Mission {
            role,
            handoff,
            completion,
            escalation,
        };
        mission.validate()?;
        Ok(mission)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = "# SOUL v1\n- Role = Ux\n- Handoff = Prototype\n- Completion = DesignChoice\n- Escalation = RiskOrBlocked\n- Exclusions = direct edits, tool grants, self-approval, delivery\n";

    #[test]
    fn parses_valid_soul() {
        let m = Mission::parse(VALID).unwrap();
        assert_eq!(m.role, Role::Ux);
        assert_eq!(m.handoff, Handoff::Prototype);
        assert_eq!(m.completion, Completion::DesignChoice);
        assert_eq!(m.escalation, Escalation::RiskOrBlocked);
    }

    #[test]
    fn rejects_extra_or_hidden_text() {
        assert!(Mission::parse(&format!("{VALID}hidden")).is_err());
        assert!(Mission::parse(&format!("{VALID}- Tool = write")).is_err());
        assert!(Mission::parse(&VALID.replace("Prototype", "Engineering")).is_err());
        assert!(Mission::parse(&VALID.replace("Prototype", "Prototype\rhidden")).is_err());
        assert!(Mission::parse(&format!("{VALID}\n")).is_err());
    }

    #[test]
    fn validates_rules() {
        let ok = Mission {
            role: Role::Engineering,
            handoff: Handoff::None,
            completion: Completion::IndependentChecks,
            escalation: Escalation::Blocked,
        };
        assert!(ok.validate().is_ok());
        let bad = Mission {
            completion: Completion::ReleaseReport,
            ..ok
        };
        assert!(bad.validate().is_err());
    }
}
