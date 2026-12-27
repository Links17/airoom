use super::*;

impl Dispatch {
    pub fn inspect(&self, now: i64) -> Inspection {
        let (stage, deadline_ms) = if self.decision.is_some() {
            (Stage::Settled, None)
        } else if self.delivered_ms.is_some() {
            (
                Stage::Verify,
                self.delivered_ms
                    .map(|t| t.saturating_add(self.limits.verification_ms)),
            )
        } else if self.terminal_ms.is_some() {
            (
                Stage::Deliver,
                self.terminal_ms
                    .map(|t| t.saturating_add(self.limits.delivery_ms)),
            )
        } else if self.ack_ms.is_some() {
            let base = self.progress_ms.or(self.ack_ms).unwrap();
            (
                Stage::Work,
                Some(base.saturating_add(self.limits.progress_ms)),
            )
        } else {
            (
                Stage::Acknowledge,
                Some(self.created_ms.saturating_add(self.limits.ack_ms)),
            )
        };
        Inspection {
            stage,
            deadline_ms,
            overdue: deadline_ms.is_some_and(|d| now > d),
        }
    }

    pub(super) fn apply(&mut self, event: Event, now: i64) -> Result<()> {
        let mut floor = self.created_ms;
        for t in [
            self.ack_ms,
            self.progress_ms,
            self.terminal_ms,
            self.delivered_ms,
            self.decided_ms,
        ]
        .into_iter()
        .flatten()
        {
            if t > floor {
                floor = t;
            }
        }
        if now < floor {
            return Err(invalid("out-of-order timestamp"));
        }
        let is_digest = |s: &str| {
            s.len() == 64
                && s.as_bytes()
                    .iter()
                    .all(|b| matches!(*b, b'0'..=b'9' | b'a'..=b'f'))
        };

        match event {
            Event::Acknowledge => {
                if self.ack_ms.is_some() {
                    return Ok(());
                }
                if self.progress_ms.is_some()
                    || self.evidence.is_some()
                    || self.terminal_ms.is_some()
                    || self.delivered_ms.is_some()
                    || self.decision.is_some()
                {
                    return Err(invalid("acknowledge after work"));
                }
                self.ack_ms = Some(now);
            }
            Event::Progress(evidence) => {
                if self.terminal_ms.is_some()
                    || self.delivered_ms.is_some()
                    || self.decision.is_some()
                {
                    return Err(invalid("progress after terminal"));
                }
                if self.ack_ms.is_none() {
                    return Err(invalid("progress before acknowledge"));
                }
                if !is_digest(&evidence) {
                    return Err(invalid("invalid evidence digest"));
                }
                if self.evidence.as_deref() == Some(evidence.as_str()) {
                    return Ok(());
                }
                self.evidence = Some(evidence);
                self.progress_ms = Some(now);
            }
            Event::Terminal(success) => {
                if let Some(existing) = self.success {
                    if self.terminal_ms.is_some() && existing == success {
                        return Ok(());
                    }
                    return Err(invalid("conflicting terminal"));
                }
                if self.terminal_ms.is_some() {
                    return Err(invalid("conflicting terminal"));
                }
                if self.ack_ms.is_none() {
                    return Err(invalid("terminal before acknowledge"));
                }
                if self.delivered_ms.is_some() || self.decision.is_some() {
                    return Err(invalid("terminal after delivery"));
                }
                self.terminal_ms = Some(now);
                self.success = Some(success);
            }
            Event::Deliver(actor) => {
                if actor != self.owner {
                    return Err(invalid("owner mismatch at delivery"));
                }
                if self.delivered_ms.is_some() {
                    return Ok(());
                }
                if self.terminal_ms.is_none() {
                    return Err(invalid("delivery before terminal"));
                }
                if self.decision.is_some() {
                    return Err(invalid("delivery after decision"));
                }
                self.delivered_ms = Some(now);
            }
            Event::Decide(actor, decision) => {
                if actor != self.owner {
                    return Err(invalid("owner mismatch at decision"));
                }
                if let Some(existing) = self.decision {
                    if existing == decision {
                        return Ok(());
                    }
                    return Err(invalid("conflicting decision"));
                }
                if self.delivered_ms.is_none() {
                    return Err(invalid("decision before delivery"));
                }
                if self.terminal_ms.is_none() {
                    return Err(invalid("decision before terminal"));
                }
                if decision == Decision::Accepted && self.success != Some(true) {
                    return Err(invalid("acceptance of failed terminal"));
                }
                self.decision = Some(decision);
                self.decided_ms = Some(now);
            }
        }
        Ok(())
    }
}
