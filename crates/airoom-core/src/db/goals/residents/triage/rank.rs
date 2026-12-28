//! A loud report is not evidence of an outage. Only an independently
//! confirmed, widespread break with no workaround is eligible for P0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rubric {
    pub impact: u8,
    pub reproducibility: u8,
    pub urgency: u8,
    pub blocked: u8,
    pub p0: u16,
    pub p1: u16,
}

impl Default for Rubric {
    fn default() -> Self {
        Self {
            impact: 4,
            reproducibility: 3,
            urgency: 2,
            blocked: 1,
            p0: 10,
            p1: 6,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Signals {
    pub widespread: Option<bool>,
    pub reproduced: Option<bool>,
    pub urgent: Option<bool>,
    pub workaround: Option<bool>,
    pub confirmed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Priority {
    P0,
    P1,
    P2,
    Unconfirmed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Missing {
    Impact,
    Reproduction,
    Urgency,
    Workaround,
    Confirmation,
    Signature,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Assessment {
    pub inputs: Signals,
    pub missing: Vec<Missing>,
    pub priority: Priority,
    pub points: u16,
}

impl Rubric {
    pub(super) fn valid(self) -> bool {
        self.p0 > self.p1
            && self.p1 > 0
            && self.p0
                <= [
                    self.impact,
                    self.reproducibility,
                    self.urgency,
                    self.blocked,
                ]
                .into_iter()
                .map(u16::from)
                .sum::<u16>()
    }
    pub(super) fn assess(self, s: Signals, complete: bool) -> Assessment {
        let mut missing = Vec::new();
        let mut points = 0u16;
        for (field, weight, value) in [
            (Missing::Impact, self.impact, s.widespread),
            (Missing::Reproduction, self.reproducibility, s.reproduced),
            (Missing::Urgency, self.urgency, s.urgent),
            (Missing::Workaround, self.blocked, s.workaround.map(|v| !v)),
        ] {
            match value {
                Some(true) => points += u16::from(weight),
                Some(false) => {}
                None => missing.push(field),
            }
        }
        if !s.confirmed {
            missing.push(Missing::Confirmation);
        }
        if !complete {
            missing.push(Missing::Signature);
        }
        let priority = if !missing.is_empty() {
            Priority::Unconfirmed
        } else if points >= self.p0
            && s.widespread == Some(true)
            && s.reproduced == Some(true)
            && s.urgent == Some(true)
            && s.workaround == Some(false)
        {
            Priority::P0
        } else if points >= self.p1 {
            Priority::P1
        } else {
            Priority::P2
        };
        Assessment {
            inputs: s,
            missing,
            priority,
            points,
        }
    }
}
