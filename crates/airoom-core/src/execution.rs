//! Goal-only, text-only execution. Ordinary chat and BMAD approvals stay on
//! their existing adapters. Construct policies in the trusted supervisor.
pub mod bridge;

use crate::models::TokenUsage;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Operation {
    Plan,
    Architecture,
    Implement,
    Critique,
    Review,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Route {
    pub provider: String,
    pub model: String,
    pub profile: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Failure {
    Unauthorized,
    UnknownRoute,
    RouteMismatch,
    UnexpectedTools,
    MockProvider,
    Authentication,
    ModelUnavailable,
    Quota,
    Transient,
    Cancelled,
    InvalidResponse,
}

#[derive(Debug)]
pub struct Attempt {
    goal: Option<(String, i64)>,
    id: String,
    project: String,
    version: u64,
    operation: Operation,
    requested: Route,
}
#[derive(Clone)]
pub struct Observation {
    pub route: Option<Route>,
    pub tools: Vec<String>,
    pub mcp: bool,
    pub simulated: bool,
}
pub struct Reply {
    pub observed: Observation,
    pub text: String,
    pub usage: TokenUsage,
}
/// A synthetic check has no project identifier, operation or approved text.
pub struct Probe<'a> {
    pub trace_id: &'a str,
    pub route: &'a Route,
}

/// A trusted adapter reports the observed provider and backend directly.
/// Probes receive no project input. Cancellation must stop the underlying
/// operation even if its future is dropped. Never infer a route from quota.
#[async_trait]
pub trait TextTransport: Sync {
    async fn probe(
        &self,
        probe: Probe<'_>,
        cancel: &CancellationToken,
    ) -> Result<Observation, Failure>;
    async fn generate(
        &self,
        attempt: &Attempt,
        approved_input: &str,
        cancel: &CancellationToken,
    ) -> Result<Reply, Failure>;
}

/// Only this module may construct a receipt or alter its observations.
pub struct Receipt {
    attempt: Attempt,
    probed: Option<Route>,
    observed: Option<Route>,
    probes: u8,
    usage: Option<TokenUsage>,
    result: Result<String, Failure>,
}

/// Routes are explicit configuration. The library has no default model, alias
/// lookup or quota-based inference. Profile names must be public identifiers.
pub struct Routes {
    pub plan: Route,
    pub architecture: Route,
    pub implement: Route,
    pub critique: Route,
    pub review: Route,
}

pub struct Policy {
    project: String,
    version: u64,
    routes: Routes,
}

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-/".contains(&c))
}

impl Route {
    fn known(&self) -> bool {
        [&self.provider, &self.model, &self.profile]
            .into_iter()
            .all(|s| identifier(s) && !s.eq_ignore_ascii_case("unknown"))
    }
}

impl Policy {
    /// Bind the trusted assignment to an immutable goal revision at issuance.
    pub fn pin_goal(
        &self,
        goal: &crate::db::goals::GoalSnapshot,
        project: &str,
        grant: Operation,
        requested: Operation,
    ) -> Result<Attempt, Failure> {
        let mut attempt = self.pin(project, grant, requested)?;
        attempt.goal = Some((goal.id.clone(), goal.revision));
        Ok(attempt)
    }

    /// Construct only from supervisor configuration, never from room text.
    pub fn new(project: String, version: u64, routes: Routes) -> Result<Self, Failure> {
        if !identifier(&project) || version == 0 {
            return Err(Failure::Unauthorized);
        }
        if [
            &routes.plan,
            &routes.architecture,
            &routes.implement,
            &routes.critique,
            &routes.review,
        ]
        .iter()
        .any(|route| !route.known())
        {
            return Err(Failure::UnknownRoute);
        }
        // Switching the profile alone is not independent review.
        if [&routes.review, &routes.critique]
            .iter()
            .any(|r| r.provider == routes.implement.provider && r.model == routes.implement.model)
        {
            return Err(Failure::Unauthorized);
        }
        Ok(Self {
            project,
            version,
            routes,
        })
    }

    /// The supervisor's grant is separate from the operation being requested.
    /// Seal the exact routing decision before exposing any approved input.
    pub fn pin(
        &self,
        project: &str,
        grant: Operation,
        requested: Operation,
    ) -> Result<Attempt, Failure> {
        if project != self.project || grant != requested {
            return Err(Failure::Unauthorized);
        }
        let route = match grant {
            Operation::Plan => &self.routes.plan,
            Operation::Architecture => &self.routes.architecture,
            Operation::Implement => &self.routes.implement,
            Operation::Critique => &self.routes.critique,
            Operation::Review => &self.routes.review,
        };
        Ok(Attempt {
            goal: None,
            id: uuid::Uuid::new_v4().to_string(),
            project: self.project.clone(),
            version: self.version,
            operation: grant,
            requested: route.clone(),
        })
    }
}

impl Attempt {
    pub fn goal_revision(&self) -> Option<(&str, i64)> {
        self.goal.as_ref().map(|(id, rev)| (id.as_str(), *rev))
    }
    pub fn trace_id(&self) -> &str {
        &self.id
    }
    pub fn project(&self) -> &str {
        &self.project
    }
    pub fn policy_version(&self) -> u64 {
        self.version
    }
    pub fn operation(&self) -> Operation {
        self.operation
    }
    pub fn requested(&self) -> &Route {
        &self.requested
    }
    pub fn allowed_tools(&self) -> &[&str] {
        &[]
    }
}

impl Failure {
    /// Stable messages only. Provider text, environment and project input
    /// never enter the user-facing error channel.
    pub fn diagnostic(self) -> &'static str {
        match self {
            Self::Unauthorized => "Project or operation is outside the assignment",
            Self::UnknownRoute => "The provider did not identify its route",
            Self::RouteMismatch => "The observed route differs from the pinned route",
            Self::UnexpectedTools => "The provider advertised tools or MCP access",
            Self::MockProvider => "A simulated provider cannot satisfy a live attempt",
            Self::Authentication => "Provider authentication failed",
            Self::ModelUnavailable => "The requested model is unavailable",
            Self::Quota => "Provider quota is exhausted",
            Self::Transient => "The provider is temporarily unavailable",
            Self::Cancelled => "The attempt was cancelled",
            Self::InvalidResponse => "The provider response is invalid",
        }
    }
}

fn check_observation(obs: &Observation, requested: &Route) -> Result<(), Failure> {
    let route = obs
        .route
        .as_ref()
        .filter(|r| r.known())
        .ok_or(Failure::UnknownRoute)?;
    if route != requested {
        return Err(Failure::RouteMismatch);
    }
    if obs.simulated {
        return Err(Failure::MockProvider);
    }
    if !obs.tools.is_empty() || obs.mcp {
        return Err(Failure::UnexpectedTools);
    }
    Ok(())
}

async fn probe_with_cancel(
    transport: &dyn TextTransport,
    attempt: &Attempt,
    cancel: &CancellationToken,
) -> Result<Observation, Failure> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(Failure::Cancelled),
        result = transport.probe(Probe{trace_id:attempt.trace_id(),route:attempt.requested()}, cancel) => result,
    }
}

async fn generate_with_cancel(
    transport: &dyn TextTransport,
    attempt: &Attempt,
    approved_input: &str,
    cancel: &CancellationToken,
) -> Result<Reply, Failure> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(Failure::Cancelled),
        result = transport.generate(attempt, approved_input, cancel) => result,
    }
}

/// Save the pin before allowing any provider call. A dropped future can
/// leave a pending pin for reconciliation. A completion never marks a goal
/// as passed and is kept with its original revision, even after a revision.
pub async fn run_recorded(
    db: &crate::db::WorkspaceDb,
    goal: &crate::db::goals::GoalSnapshot,
    transport: &dyn TextTransport,
    attempt: Attempt,
    approved_input: &str,
    cancel: &CancellationToken,
) -> crate::error::Result<Receipt> {
    let owner = db.start_goal_attempt(goal, &attempt)?;
    let receipt = run_started(&owner, transport, attempt, approved_input, cancel).await;
    if !db.finish_goal_attempt(&receipt)? {
        return Err(crate::error::AiRoomError::InvalidInput(
            "goal revision changed during execution; receipt archived".into(),
        ));
    }
    Ok(receipt)
}

pub async fn run(
    transport: &dyn TextTransport,
    attempt: Attempt,
    approved_input: &str,
    cancel: &CancellationToken,
) -> Receipt {
    if attempt.goal_revision().is_some() {
        return Receipt {
            attempt,
            probed: None,
            observed: None,
            probes: 0,
            usage: None,
            result: Err(Failure::Unauthorized),
        };
    }
    run_inner(transport, attempt, approved_input, cancel).await
}

// Goal pins can only run after their workspace transaction has committed.
// Keep the owning capability alive across probe, generation and cancellation.
pub(crate) async fn run_started(
    _owner: &crate::db::goals::authority::Owner,
    transport: &dyn TextTransport,
    attempt: Attempt,
    approved_input: &str,
    cancel: &CancellationToken,
) -> Receipt {
    run_inner(transport, attempt, approved_input, cancel).await
}

async fn run_inner(
    transport: &dyn TextTransport,
    attempt: Attempt,
    approved_input: &str,
    cancel: &CancellationToken,
) -> Receipt {
    let mut receipt = Receipt {
        attempt,
        probed: None,
        observed: None,
        probes: 0,
        usage: None,
        result: Err(Failure::Cancelled),
    };
    if cancel.is_cancelled() {
        return receipt;
    }
    let attempt = &receipt.attempt;
    receipt.probes = 1;
    let mut probe = probe_with_cancel(transport, attempt, cancel).await;
    if matches!(probe, Err(Failure::Transient)) && !cancel.is_cancelled() {
        receipt.probes = 2;
        probe = probe_with_cancel(transport, attempt, cancel).await;
    }
    let admitted = probe.and_then(|obs| {
        receipt.probed = obs.route.clone().filter(Route::known);
        check_observation(&obs, &attempt.requested)
    });
    if cancel.is_cancelled() {
        return receipt;
    }
    if let Err(failure) = admitted {
        receipt.result = Err(failure);
        return receipt;
    }
    receipt.result = generate_with_cancel(transport, attempt, approved_input, cancel)
        .await
        .and_then(|reply| {
            receipt.observed = reply.observed.route.clone().filter(Route::known);
            receipt.usage = Some(reply.usage);
            check_observation(&reply.observed, &attempt.requested)?;
            if reply.text.trim().is_empty() {
                return Err(Failure::InvalidResponse);
            }
            Ok(reply.text)
        });
    if cancel.is_cancelled() {
        receipt.result = Err(Failure::Cancelled);
    }
    receipt
}

impl Receipt {
    pub fn probed_route(&self) -> Option<&Route> {
        self.probed.as_ref()
    }
    pub fn observed_route(&self) -> Option<&Route> {
        self.observed.as_ref()
    }
    pub fn probe_count(&self) -> u8 {
        self.probes
    }
    pub fn usage(&self) -> Option<&TokenUsage> {
        self.usage.as_ref()
    }
    pub fn attempt(&self) -> &Attempt {
        &self.attempt
    }
    /// This is untrusted proposal text. It is never executable as a command.
    pub fn text(&self) -> Result<&str, Failure> {
        self.result.as_deref().map_err(|e| *e)
    }
}
#[cfg(test)]
mod tests;
