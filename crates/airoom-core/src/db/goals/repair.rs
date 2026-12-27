//! A repair is charged only when an independent check finishes. This ledger
//! tracks one criterion; local acceptance still requires the entire goal.
use super::Outcome;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "SavedLedger")]
pub struct RepairLedger {
    budget: u8,
    baseline_evidence: String,
    active: Option<Attempt>,
    history: Vec<Round>,
    #[serde(skip)]
    terminal: Option<Terminal>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Attempt {
    attempt_id: String,
    candidate: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Round {
    pub attempt_id: String,
    pub candidate: String,
    pub evidence_id: String,
    pub passed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Terminal {
    Accepted,
    Exhausted,
    RepeatedFailure,
}

impl Terminal {
    pub fn reason(&self) -> &'static str {
        match self {
            Terminal::Accepted => "repair accepted",
            Terminal::Exhausted => "repair budget exhausted",
            Terminal::RepeatedFailure => "repeated failure evidence",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RepairError {
    EmptyIdentity,
    ConflictingEvidence,
    InvalidBudget(u8),
    Finished,
    ActiveAttempt,
    DuplicateAttemptId,
    NoActiveAttempt,
    AttemptMismatch,
    CandidateMismatch,
}

// Restore by replaying validated events. Serialized counters or terminal
// labels must not override the actual sequence of completed checks.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedLedger {
    budget: u8,
    baseline_evidence: String,
    active: Option<Attempt>,
    history: Vec<Round>,
}

impl TryFrom<SavedLedger> for RepairLedger {
    type Error = &'static str;
    fn try_from(saved: SavedLedger) -> Result<Self, Self::Error> {
        let mut ledger = Self::new(Some(saved.budget), saved.baseline_evidence)
            .map_err(|_| "invalid repair baseline or budget")?;
        for round in saved.history {
            ledger
                .begin(&round.attempt_id, &round.candidate)
                .map_err(|_| "invalid repair attempt")?;
            ledger
                .record(
                    round.attempt_id,
                    round.candidate,
                    round.evidence_id,
                    round.passed,
                )
                .map_err(|_| "invalid verification history")?;
        }
        if let Some(a) = saved.active {
            ledger
                .begin(a.attempt_id, a.candidate)
                .map_err(|_| "invalid pending repair")?;
        }
        Ok(ledger)
    }
}

impl RepairLedger {
    pub fn new(
        budget: Option<u8>,
        baseline_evidence: impl Into<String>,
    ) -> Result<Self, RepairError> {
        let budget = budget.unwrap_or(3);
        if !(2..=4).contains(&budget) {
            return Err(RepairError::InvalidBudget(budget));
        }
        let baseline_evidence = baseline_evidence.into();
        if baseline_evidence.trim().is_empty() {
            return Err(RepairError::EmptyIdentity);
        }
        Ok(Self {
            budget,
            baseline_evidence,
            active: None,
            history: Vec::new(),
            terminal: None,
        })
    }

    pub fn budget(&self) -> u8 {
        self.budget
    }

    pub fn rounds_used(&self) -> u8 {
        self.history.len() as u8
    }

    pub fn baseline_evidence(&self) -> &str {
        &self.baseline_evidence
    }

    pub fn terminal(&self) -> Option<&Terminal> {
        self.terminal.as_ref()
    }

    pub fn history(&self) -> &[Round] {
        &self.history
    }

    /// True only while awaiting verification of a specific repair.
    pub fn is_pending(&self) -> bool {
        self.active.is_some()
    }

    pub fn begin(
        &mut self,
        attempt_id: impl Into<String>,
        candidate: impl Into<String>,
    ) -> Result<(), RepairError> {
        if self.terminal.is_some() {
            return Err(RepairError::Finished);
        }
        if self.active.is_some() {
            return Err(RepairError::ActiveAttempt);
        }
        let attempt_id = attempt_id.into();
        let candidate = candidate.into();
        if attempt_id.trim().is_empty() || candidate.trim().is_empty() {
            return Err(RepairError::EmptyIdentity);
        }
        if self.history.iter().any(|r| r.attempt_id == attempt_id) {
            return Err(RepairError::DuplicateAttemptId);
        }
        self.active = Some(Attempt {
            attempt_id,
            candidate,
        });
        Ok(())
    }

    pub fn active(&self) -> Option<(&str, &str)> {
        self.active
            .as_ref()
            .map(|a| (a.attempt_id.as_str(), a.candidate.as_str()))
    }

    pub fn remaining(&self) -> u8 {
        self.budget - self.rounds_used()
    }

    /// Supply a stable fingerprint of the independent check result, not a
    /// transport request ID or timestamp. NotRun leaves verification pending.
    pub fn verify(
        &mut self,
        attempt_id: &str,
        candidate: &str,
        evidence_id: &str,
        outcome: Outcome,
    ) -> Result<(), RepairError> {
        self.validate_active(attempt_id, candidate)?;
        if outcome == Outcome::NotRun {
            return Ok(());
        }
        self.record(
            attempt_id,
            candidate,
            evidence_id,
            outcome == Outcome::Passed,
        )
    }

    fn validate_active(&self, attempt_id: &str, candidate: &str) -> Result<(), RepairError> {
        if self.terminal.is_some() {
            return Err(RepairError::Finished);
        }
        let active = self.active.as_ref().ok_or(RepairError::NoActiveAttempt)?;
        if active.attempt_id != attempt_id {
            return Err(RepairError::AttemptMismatch);
        }
        if active.candidate != candidate {
            return Err(RepairError::CandidateMismatch);
        }
        Ok(())
    }

    fn record(
        &mut self,
        attempt_id: impl AsRef<str>,
        candidate: impl AsRef<str>,
        evidence_id: impl Into<String>,
        passed: bool,
    ) -> Result<(), RepairError> {
        self.validate_active(attempt_id.as_ref(), candidate.as_ref())?;
        let evidence_id = evidence_id.into();
        if evidence_id.trim().is_empty() {
            return Err(RepairError::EmptyIdentity);
        }
        let repeated_failure = self.baseline_evidence == evidence_id
            || self.history.iter().any(|r| r.evidence_id == evidence_id);
        if passed && repeated_failure {
            return Err(RepairError::ConflictingEvidence);
        }
        let active = self.active.take().ok_or(RepairError::NoActiveAttempt)?;
        self.history.push(Round {
            attempt_id: active.attempt_id,
            candidate: active.candidate,
            evidence_id,
            passed,
        });
        if passed {
            self.terminal = Some(Terminal::Accepted);
        } else if repeated_failure {
            self.terminal = Some(Terminal::RepeatedFailure);
        } else if self.rounds_used() >= self.budget {
            self.terminal = Some(Terminal::Exhausted);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ledger(budget: u8) -> RepairLedger {
        RepairLedger::new(Some(budget), "baseline").unwrap()
    }

    #[test]
    fn exact_budget_two() {
        let mut l = ledger(2);
        l.begin("a1", "c1").unwrap();
        l.record("a1", "c1", "e1", false).unwrap();
        assert_eq!(l.rounds_used(), 1);
        assert!(l.terminal().is_none());
        l.begin("a2", "c2").unwrap();
        l.record("a2", "c2", "e2", false).unwrap();
        assert_eq!(l.rounds_used(), 2);
        assert_eq!(l.terminal(), Some(&Terminal::Exhausted));
        assert_eq!(l.begin("a3", "c3"), Err(RepairError::Finished));
    }

    #[test]
    fn exact_budget_four() {
        let mut l = ledger(4);
        for i in 0..3 {
            let a = format!("a{i}");
            let e = format!("e{i}");
            l.begin(a.clone(), "c").unwrap();
            l.record(&a, "c", e, false).unwrap();
            assert!(l.terminal().is_none());
        }
        l.begin("a3", "c").unwrap();
        l.record("a3", "c", "e3", false).unwrap();
        assert_eq!(l.rounds_used(), 4);
        assert_eq!(l.terminal(), Some(&Terminal::Exhausted));
    }

    #[test]
    fn roundtrip_pending() {
        let mut l = ledger(3);
        l.begin("a1", "c1").unwrap();
        l.record("a1", "c1", "e1", false).unwrap();
        l.begin("a2", "c2").unwrap();
        let json = serde_json::to_string(&l).unwrap();
        let back: RepairLedger = serde_json::from_str(&json).unwrap();
        assert_eq!(back, l);
        assert!(back.is_pending());
    }

    #[test]
    fn replay() {
        let mut direct = ledger(3);
        direct.begin("a1", "c1").unwrap();
        direct.record("a1", "c1", "e1", false).unwrap();
        let snapshot = serde_json::to_string(&direct).unwrap();
        direct.begin("a2", "c2").unwrap();
        direct.record("a2", "c2", "e2", true).unwrap();
        let mut replay: RepairLedger = serde_json::from_str(&snapshot).unwrap();
        replay.begin("a2", "c2").unwrap();
        replay.record("a2", "c2", "e2", true).unwrap();
        assert_eq!(replay, direct);
        assert_eq!(replay.terminal(), Some(&Terminal::Accepted));
    }

    #[test]
    fn baseline_failure_then_failure_then_success() {
        let mut l = ledger(3);
        assert_eq!(l.rounds_used(), 0);
        l.begin("a1", "c1").unwrap();
        l.record("a1", "c1", "e1", false).unwrap();
        assert_eq!(l.rounds_used(), 1);
        assert!(l.terminal().is_none());
        l.begin("a2", "c2").unwrap();
        l.record("a2", "c2", "e2", true).unwrap();
        assert_eq!(l.rounds_used(), 2);
        assert_eq!(l.terminal(), Some(&Terminal::Accepted));
        assert_eq!(l.history().len(), 2);
    }

    #[test]
    fn no_poll_replay_or_old_failure_can_buy_an_acceptance() {
        let mut l = RepairLedger::new(None, "baseline").unwrap();
        assert_eq!(l.remaining(), 3);
        l.begin("r", "sha").unwrap();
        for _ in 0..5 {
            l.verify("r", "sha", "missing", Outcome::NotRun).unwrap();
        }
        assert_eq!(l.remaining(), 3);
        assert_eq!(
            l.verify("stale", "sha", "result", Outcome::Passed),
            Err(RepairError::AttemptMismatch)
        );
        assert_eq!(
            l.verify("r", "other", "result", Outcome::Passed),
            Err(RepairError::CandidateMismatch)
        );
        assert_eq!(
            l.verify("r", "sha", "baseline", Outcome::Passed),
            Err(RepairError::ConflictingEvidence)
        );
        l.verify("r", "sha", "baseline", Outcome::Failed).unwrap();
        assert_eq!(l.terminal(), Some(&Terminal::RepeatedFailure));
        assert!(l.verify("r", "sha", "different", Outcome::Passed).is_err());
        assert_eq!(l.rounds_used(), 1);
    }

    #[test]
    fn restore_rejects_invalid_budgets_and_inconsistent_history() {
        for n in [0, 1, 5, 255] {
            assert!(RepairLedger::new(Some(n), "base").is_err());
        }
        let mut l = ledger(2);
        l.begin("r", "sha").unwrap();
        l.verify("r", "sha", "ok", Outcome::Passed).unwrap();
        let mut saved = serde_json::to_value(&l).unwrap();
        saved["active"] = serde_json::json!({"attempt_id":"again","candidate":"sha"});
        assert!(serde_json::from_value::<RepairLedger>(saved).is_err());
    }

    #[test]
    fn repeated_failure_wins_on_final_budget_round() {
        let mut l = RepairLedger::new(Some(2), "base").unwrap();
        l.begin("a1", "c1").unwrap();
        l.verify("a1", "c1", "e1", Outcome::Failed).unwrap();
        l.begin("a2", "c2").unwrap();
        l.verify("a2", "c2", "e1", Outcome::Failed).unwrap();
        assert_eq!(l.terminal(), Some(&Terminal::RepeatedFailure));
    }

    #[test]
    fn pending_requires_active_attempt() {
        let mut l = RepairLedger::new(Some(2), "base").unwrap();
        assert!(!l.is_pending());
        l.begin("a1", "c1").unwrap();
        assert!(l.is_pending());
        l.verify("a1", "c1", "e1", Outcome::Failed).unwrap();
        assert!(!l.is_pending());
    }
}
