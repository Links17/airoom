use super::{Observation, Status};
#[derive(Default)]
pub struct Device {
    pub connected_identity: Option<String>,
    pub firmware: String,
    pub passed: bool,
    pub launches: usize,
}
impl Device {
    pub(super) fn observe(
        &mut self,
        first: bool,
        expected: &str,
        firmware: &str,
    ) -> (Observation, Status) {
        self.launches += usize::from(first);
        let Some(identity) = &self.connected_identity else {
            return (Observation::Disconnected, Status::Incomplete);
        };
        let observed = Observation::Device {
            identity: identity.clone(),
            firmware: self.firmware.clone(),
            passed: self.passed,
        };
        // Reconnecting only releases quarantine. It cannot complete the check
        // that was interrupted or authorize any serial write.
        let status = if identity != expected {
            Status::Incomplete
        } else if !first {
            Status::IdentityReconciled
        } else if self.firmware != firmware {
            Status::RevisionMismatch
        } else if !self.passed {
            Status::CheckFailed
        } else {
            Status::SimulatedPass
        };
        (observed, status)
    }
}
