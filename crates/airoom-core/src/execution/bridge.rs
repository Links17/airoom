//! Opt-in protocol for an explicitly trusted text-only CLI adapter.
//! Ordinary chat CLIs do not implement this contract by default.
mod io;
use super::{
    Attempt, Failure, Observation, Probe, Receipt, Reply, Route, TextTransport, TokenUsage,
};
use async_trait::async_trait;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const MAX_INPUT: usize = 1024 * 1024;

/// Only construct from supervisor configuration. The executable must be
/// installed outside worker-controlled directories and remain immutable.
pub struct CliBridge {
    program: PathBuf,
    fingerprint: [u8; 32],
    limit: Duration,
}

fn fingerprint(path: &Path) -> Result<[u8; 32], Failure> {
    let mut file = std::fs::File::open(path).map_err(|_| Failure::Unauthorized)?;
    let mut hash = Sha256::new();
    std::io::copy(&mut file, &mut hash).map_err(|_| Failure::Unauthorized)?;
    Ok(hash.finalize().into())
}

impl CliBridge {
    pub fn new(path: &Path, limit: Duration) -> Result<Self, Failure> {
        if !path.is_absolute()
            || !path.is_file()
            || limit.is_zero()
            || limit > Duration::from_secs(3600)
        {
            return Err(Failure::Unauthorized);
        }
        let program = path.canonicalize().map_err(|_| Failure::Unauthorized)?;
        #[cfg(windows)]
        if !program
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("exe"))
        {
            return Err(Failure::Unauthorized);
        }
        let fingerprint = fingerprint(&program)?;
        Ok(Self {
            program,
            fingerprint,
            limit,
        })
    }

    /// Supervisor entry point. Never retry generation on a journal error.
    pub async fn execute_recorded(
        &self,
        db: &crate::db::WorkspaceDb,
        goal: &crate::db::goals::GoalSnapshot,
        attempt: Attempt,
        approved_input: &str,
        cancel: &CancellationToken,
    ) -> crate::error::Result<Receipt> {
        super::run_recorded(db, goal, &Transport(self), attempt, approved_input, cancel).await
    }

    /// A caller cannot invoke the private generation transport directly.
    pub async fn execute(
        &self,
        attempt: Attempt,
        approved_input: &str,
        cancel: &CancellationToken,
    ) -> Receipt {
        super::run(&Transport(self), attempt, approved_input, cancel).await
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireRoute {
    provider: String,
    model: String,
    profile: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Response {
    version: u8,
    phase: String,
    trace: String,
    status: String,
    route: Option<WireRoute>,
    tools: Option<Vec<String>>,
    mcp: Option<bool>,
    simulated: Option<bool>,
    text: Option<String>,
    usage: Option<TokenUsage>,
}

struct Transport<'a>(&'a CliBridge);

impl Transport<'_> {
    async fn invoke(
        &self,
        trace: &str,
        route: &Route,
        input: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<(Observation, Option<String>, Option<TokenUsage>), Failure> {
        let bridge = self.0;
        if input.is_some_and(|s| s.len() > MAX_INPUT) {
            return Err(Failure::InvalidResponse);
        }
        let phase = if input.is_none() { "probe" } else { "generate" };
        let mut request = serde_json::json!({
            "version":1,"phase":phase,"trace":trace,
            "requested":{"provider":route.provider,"model":route.model,"profile":route.profile},
            "tools":[],"mcp":false
        });
        if let Some(text) = input {
            request["input"] = text.into();
        }
        let mut bytes = serde_json::to_vec(&request).map_err(|_| Failure::InvalidResponse)?;
        bytes.push(b'\n');
        let path = bridge.program.clone();
        let current = tokio::task::spawn_blocking(move || fingerprint(&path))
            .await
            .map_err(|_| Failure::Unauthorized)??;
        if current != bridge.fingerprint {
            return Err(Failure::Unauthorized);
        }
        let response =
            io::exchange(&bridge.program, phase, trace, &bytes, bridge.limit, cancel).await?;
        let reply: Response =
            serde_json::from_slice(&response.bytes).map_err(|_| Failure::InvalidResponse)?;
        if reply.version != 1 || reply.trace != trace || reply.phase != phase {
            return Err(Failure::InvalidResponse);
        }
        match reply.status.as_str() {
            "ok" if response.completed => {}
            "authentication" => return Err(Failure::Authentication),
            "model_unavailable" => return Err(Failure::ModelUnavailable),
            "quota" => return Err(Failure::Quota),
            "transient" => return Err(Failure::Transient),
            _ => return Err(Failure::InvalidResponse),
        }
        let observed = Observation {
            route: reply.route.map(|r| Route {
                provider: r.provider,
                model: r.model,
                profile: r.profile,
            }),
            tools: reply.tools.ok_or(Failure::InvalidResponse)?,
            mcp: reply.mcp.ok_or(Failure::InvalidResponse)?,
            simulated: reply.simulated.ok_or(Failure::InvalidResponse)?,
        };
        Ok((observed, reply.text, reply.usage))
    }
}

#[async_trait]
impl TextTransport for Transport<'_> {
    async fn probe(
        &self,
        p: Probe<'_>,
        cancel: &CancellationToken,
    ) -> Result<Observation, Failure> {
        let (observation, text, _) = self.invoke(p.trace_id, p.route, None, cancel).await?;
        if text.is_some() {
            return Err(Failure::InvalidResponse);
        }
        Ok(observation)
    }
    async fn generate(
        &self,
        a: &Attempt,
        input: &str,
        cancel: &CancellationToken,
    ) -> Result<Reply, Failure> {
        let (observed, text, usage) = self
            .invoke(a.trace_id(), a.requested(), Some(input), cancel)
            .await?;
        Ok(Reply {
            observed,
            text: text.ok_or(Failure::InvalidResponse)?,
            usage: usage.ok_or(Failure::InvalidResponse)?,
        })
    }
}

#[cfg(all(test, unix))]
mod tests;
