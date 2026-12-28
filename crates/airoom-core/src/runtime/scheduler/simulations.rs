//! Opt-in, synthetic host checks. Results never count as production evidence.
//! Scheduler leases outlive disconnects, lost replies and process restarts.
use super::*;
use crate::db::goals::verification::digest;
use rusqlite::OptionalExtension;
mod deployment;
mod device;
pub use deployment::Deployment;
pub use device::Device;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Plan {
    TestDeployment {
        environment: String,
        revision: String,
    },
    DeviceCheck {
        identity: String,
        firmware: String,
    },
}
impl Plan {
    pub fn reference(&self) -> Result<String> {
        Ok(format!("simulation/{}", digest(&serde_json::to_vec(self)?)))
    }
    pub fn resource(&self) -> Resource {
        match self {
            Self::TestDeployment { environment, .. } => Resource::Publish(environment.clone()),
            Self::DeviceCheck { identity, .. } => Resource::Device(identity.clone()),
        }
    }
    fn validate(&self, p: &Permit) -> Result<()> {
        let unit = &p.job.unit;
        let (key, value) = match self {
            Self::TestDeployment {
                environment,
                revision,
            } => (environment, revision),
            Self::DeviceCheck { identity, firmware } => (identity, firmware),
        };
        if !resources::key(key)
            || !resources::key(value)
            || unit.exclusive != [self.resource()]
            || unit.refs != [self.reference()?]
            || unit.role != Role::Verify
            || !unit.outputs.is_empty()
            || unit.mounts != 0
        {
            return Err(invalid("dedicated simulation permit and resource required"));
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct Capabilities {
    pub opted_in: bool,
    pub supported: bool,
    pub deployment_plugin: bool,
    pub device_plugin: bool,
}
/// Closed set of fixtures. There is no serial, network or command binding.
pub enum Adapter<'a> {
    Deployment(&'a mut Deployment),
    Device(&'a mut Device),
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Observation {
    Lost,
    Deployment {
        ticket: Uuid,
        revision: String,
        healthy: bool,
        rollback_eligible: bool,
    },
    Disconnected,
    Device {
        identity: String,
        firmware: String,
        passed: bool,
    },
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Status {
    Pending,
    Incomplete,
    SimulatedPass,
    RevisionMismatch,
    Unhealthy,
    RollbackUnavailable,
    CheckFailed,
    IdentityReconciled,
}
impl Status {
    fn pending(self) -> bool {
        matches!(self, Self::Pending | Self::Incomplete)
    }
}
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Receipt {
    pub schema: u8,
    pub ticket: Uuid,
    pub job: Job,
    pub plan: Plan,
    pub status: Status,
    pub observations: Vec<Observation>,
}
impl Receipt {
    pub fn digest(&self) -> Result<String> {
        Ok(digest(&serde_json::to_vec(&("synthetic-only/v1", self))?))
    }
}
fn read(db: &Connection, id: Uuid) -> Result<Option<Receipt>> {
    let s: Option<String> = db
        .query_row(
            "SELECT record FROM admission_simulations WHERE ticket=?1",
            [id.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    s.map(|text| Ok(serde_json::from_str(&text)?)).transpose()
}
pub(super) fn validate_settlement(db: &Connection, p: &Permit, outcome: &Outcome) -> Result<()> {
    if p.job.unit.refs.iter().any(|v| v.starts_with("simulation/")) {
        // Only an abort frees the resource. An experiment can never unlock a
        // dependent delivery or produce credit for a physical check.
        if outcome != &Outcome::Aborted || read(db, p.id)?.is_some_and(|r| r.status.pending()) {
            return Err(invalid(
                "synthetic results cannot sign off or release unresolved operations",
            ));
        }
    }
    Ok(())
}
impl Scheduler<'_> {
    pub fn simulation_receipt(&self, ticket: Uuid) -> Result<Option<Receipt>> {
        read(&self.db, ticket)
    }

    /// Caller consumes the normal one-shot launch permit with observe(Running).
    /// An interrupted ticket must be reconciled before a new host may look up
    /// the observed state. A lookup is never authority to start an operation.
    pub fn simulate(
        &mut self,
        host: &WorkspaceDb,
        p: &Permit,
        plan: &Plan,
        c: &Capabilities,
        mut adapter: Adapter<'_>,
    ) -> Result<Receipt> {
        plan.validate(p)?;
        let supported = match (&adapter, plan) {
            (Adapter::Deployment(_), Plan::TestDeployment { .. }) => c.deployment_plugin,
            (Adapter::Device(_), Plan::DeviceCheck { .. }) => c.device_plugin,
            _ => false,
        };
        if !c.opted_in || !c.supported || !supported {
            return Err(invalid("simulation capability unavailable"));
        }
        let _active = launch::Active::begin(p.id)?;
        let owner = check_host(self.runtime, &p.job.workspace, host)?;
        let (mut r, first) = {
            let tx = self
                .db
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            let (phase, launched) = ledger::held(&tx, p)?;
            ledger::authorize(&tx, p, owner, phase)?;
            if !launched {
                return Err(invalid("simulation has not started"));
            }
            if let Some(record) = read(&tx, p.id)? {
                if record.plan != *plan
                    || record.job != p.job
                    || record.ticket != p.id
                    || record.schema != 1
                {
                    return Err(invalid("stale simulation receipt"));
                }
                if !record.status.pending() {
                    return Ok(record);
                }
                (record, false)
            } else {
                if phase != Phase::Running || !host.scheduler_ready(&p.job.goal, p.job.revision)? {
                    return Err(invalid("simulation launch not authorized"));
                }
                let record = Receipt {
                    schema: 1,
                    ticket: p.id,
                    job: p.job.clone(),
                    plan: plan.clone(),
                    status: Status::Pending,
                    observations: vec![],
                };
                tx.execute(
                    "INSERT INTO admission_simulations VALUES(?1,?2)",
                    params![p.id.to_string(), serde_json::to_string(&record)?],
                )?;
                tx.commit()?;
                (record, true)
            }
        };
        let old = serde_json::to_string(&r)?;
        let (observation, next) = match (&mut adapter, plan) {
            (Adapter::Deployment(d), Plan::TestDeployment { revision, .. }) => {
                d.observe(first, p.id, revision)
            }
            (Adapter::Device(d), Plan::DeviceCheck { identity, firmware }) => {
                d.observe(first, identity, firmware)
            }
            _ => return Err(invalid("invalid adapter")),
        };
        r.status = next;
        if r.observations.last() != Some(&observation) {
            r.observations.push(observation);
        }
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (phase, _) = ledger::held(&tx, p)?;
        ledger::authorize(&tx, p, owner, phase)?;
        if tx.execute(
            "UPDATE admission_simulations SET record=?1 WHERE ticket=?2 AND record=?3",
            params![serde_json::to_string(&r)?, p.id.to_string(), old],
        )? != 1
        {
            return Err(invalid("simulation receipt changed"));
        }
        tx.commit()?;
        Ok(r)
    }
}
