//! Local shadow intake. Only authenticated host metadata can link reports.
//! Suggestions cannot be executed or used as permission grants.
use super::{AiRoomError, WorkspaceDb};
use crate::error::Result;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[cfg(test)]
mod tests;

pub(super) fn migrate(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS goal_suggestions(
            id TEXT PRIMARY KEY NOT NULL,
            origin TEXT NOT NULL UNIQUE
        );
        CREATE TABLE IF NOT EXISTS goal_source_references(
            reference TEXT PRIMARY KEY NOT NULL,
            suggestion TEXT NOT NULL REFERENCES goal_suggestions(id)
        );
        CREATE TABLE IF NOT EXISTS goal_source_events(
            delivery TEXT PRIMARY KEY NOT NULL,
            suggestion TEXT NOT NULL REFERENCES goal_suggestions(id),
            adapter TEXT NOT NULL,
            fingerprint TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS goal_source_history ON goal_source_events(suggestion);",
    )?;
    Ok(())
}

/// Constructed after authentication, never parsed from the source body.
/// A forwarded issue requires separate host evidence for this exact message.
pub enum VerifiedSource<'a> {
    GitHub {
        issue: u64,
    },
    Feishu {
        tenant: &'a str,
        chat: &'a str,
        message: &'a str,
        forwarded_issue: Option<u64>,
    },
}
pub struct ShadowAccess<'a> {
    pub enabled: bool,
    pub read: bool,
    pub repository: &'a str,
    pub audience: Uuid,
    pub delivery: &'a str,
    pub source: VerifiedSource<'a>,
}

pub enum Payload<'a> {
    Issue {
        repository: &'a str,
        number: u64,
        body: &'a str,
    },
    Message {
        tenant: &'a str,
        chat: &'a str,
        message: &'a str,
        body: &'a str,
    },
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub enum Outcome {
    Suggested,
    Linked,
    Replayed,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct Receipt {
    pub suggestion: String,
    pub outcome: Outcome,
}

fn invalid(reason: &str) -> AiRoomError {
    AiRoomError::InvalidInput(reason.into())
}

fn key(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value != "."
        && value != ".."
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
}
fn digest(domain: &str, parts: &[&str]) -> String {
    let mut h = Sha256::new();
    h.update(domain.as_bytes());
    h.update([0]);
    for part in parts {
        h.update((part.len() as u64).to_be_bytes());
        h.update(part.as_bytes());
    }
    format!("{:x}", h.finalize())
}

struct Event {
    adapter: &'static str,
    origin: String,
    reference: String,
    delivery: String,
    fingerprint: String,
}

fn normalize(access: &ShadowAccess<'_>, payload: Payload<'_>) -> Result<Event> {
    let repo = access.repository.to_ascii_lowercase();
    if !access.read
        || !access.enabled
        || access.audience.is_nil()
        || !key(access.delivery)
        || !repo.split_once('/').is_some_and(|(o, r)| key(o) && key(r))
    {
        return Err(invalid("inactive or unscoped intake"));
    }
    let issue_origin = |n: u64| digest("github-issue", &[&repo, &n.to_string()]);
    let (adapter, scope, reference, canonical, body) = match (&access.source, payload) {
        (
            VerifiedSource::GitHub { issue },
            Payload::Issue {
                repository,
                number,
                body,
            },
        ) if *issue == number && number > 0 && repo.eq_ignore_ascii_case(repository) => {
            let id = issue_origin(number);
            ("github", repo.clone(), id.clone(), id, body)
        }
        (
            VerifiedSource::Feishu {
                tenant,
                chat,
                message,
                forwarded_issue,
            },
            Payload::Message {
                tenant: t,
                chat: c,
                message: m,
                body,
            },
        ) if (*tenant, *chat, *message) == (t, c, m)
            && [t, c, m].into_iter().all(key)
            && *forwarded_issue != Some(0) =>
        {
            let id = digest("feishu-message", &[t, c, m]);
            (
                "feishu",
                t.to_owned(),
                id.clone(),
                forwarded_issue.map(issue_origin).unwrap_or(id),
                body,
            )
        }
        _ => return Err(invalid("source identity mismatch")),
    };
    if body.len() > 65536 {
        return Err(invalid("oversized synthetic event"));
    }
    let origin = digest("report", &[&repo, &access.audience.to_string(), &canonical]);
    Ok(Event {
        adapter,
        reference: digest(
            "reference",
            &[&repo, &access.audience.to_string(), &reference],
        ),
        // One delivery is bound to exactly one audience. A replay cannot redirect it.
        delivery: digest("delivery", &[adapter, &scope, access.delivery]),
        fingerprint: digest("payload", &[&reference, &origin, body]),
        origin,
    })
}

impl WorkspaceDb {
    /// All changes are confined to the local suggestion and provenance tables.
    /// Preserve every distinct delivery without overwriting a newer report.
    pub fn observe_report(
        &self,
        access: &ShadowAccess<'_>,
        payload: Payload<'_>,
    ) -> Result<Receipt> {
        let event = normalize(access, payload)?;
        let mut db = self.goals_mutex()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing: Option<(String, String)> = tx
            .query_row(
                "SELECT suggestion,fingerprint FROM goal_source_events WHERE delivery=?1",
                [&event.delivery],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((suggestion, fingerprint)) = existing {
            if fingerprint != event.fingerprint {
                return Err(invalid("delivery already bound"));
            }
            return Ok(Receipt {
                suggestion,
                outcome: Outcome::Replayed,
            });
        }
        let new_id = Uuid::new_v4().to_string();
        let created = tx.execute(
            "INSERT INTO goal_suggestions(id,origin) VALUES(?1,?2) ON CONFLICT(origin) DO NOTHING",
            params![new_id, event.origin],
        )?;
        let suggestion: String = tx.query_row(
            "SELECT id FROM goal_suggestions WHERE origin=?1",
            [&event.origin],
            |r| r.get(0),
        )?;
        // New delivery IDs must not silently retarget a previously observed
        // message, even when the host supplies different forwarding evidence.
        tx.execute(
            "INSERT INTO goal_source_references(reference,suggestion)
            VALUES(?1,?2) ON CONFLICT(reference) DO NOTHING",
            params![event.reference, suggestion],
        )?;
        let linked: String = tx.query_row(
            "SELECT suggestion FROM goal_source_references WHERE reference=?1",
            [&event.reference],
            |r| r.get(0),
        )?;
        if linked != suggestion {
            return Err(invalid("source reference already linked"));
        }
        tx.execute(
            "INSERT INTO goal_source_events(delivery,suggestion,adapter,fingerprint)
            VALUES(?1,?2,?3,?4)",
            params![event.delivery, suggestion, event.adapter, event.fingerprint],
        )?;
        tx.commit()?;
        Ok(Receipt {
            suggestion,
            outcome: if created == 1 {
                Outcome::Suggested
            } else {
                Outcome::Linked
            },
        })
    }
}
