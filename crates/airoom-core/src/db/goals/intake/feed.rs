//! One bounded, synthetic page per authenticated source and audience.
//! Provider reads happen outside the transaction. No adapter is invoked here.
use super::*;
use serde::{Deserialize, Serialize};

pub(super) fn migrate(db: &Connection) -> Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS goal_source_cursors(
           scope TEXT PRIMARY KEY NOT NULL, record TEXT NOT NULL
    );",
    )?;
    Ok(())
}

pub enum Adapter<'a> {
    GitHub,
    Feishu { tenant: &'a str, chat: &'a str },
}

pub struct Feed<'a> {
    pub adapter: Adapter<'a>,
    pub repository: &'a str,
    pub audience: Uuid,
    pub enabled: bool,
    pub read: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Failure {
    Unavailable,
    Unauthorized,
    RateLimited,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cursor {
    scope: String,
    pub version: i64,
    pub position: i64,
    pub failure: Option<Failure>,
}

pub enum Scan<'a> {
    Page {
        through: i64,
        deliveries: Vec<(ShadowAccess<'a>, Payload<'a>)>,
    },
    Failed(Failure),
}

impl Feed<'_> {
    fn scope(&self) -> Result<String> {
        let repo = self.repository.to_ascii_lowercase();
        if !self.read
            || self.audience.is_nil()
            || !repo
                .split_once('/')
                .is_some_and(|(owner, name)| key(owner) && key(name))
        {
            return Err(invalid("invalid feed access"));
        }
        let adapter = match self.adapter {
            Adapter::GitHub => digest("github", &[]),
            Adapter::Feishu { tenant, chat } if key(tenant) && key(chat) => {
                digest("feishu", &[tenant, chat])
            }
            _ => return Err(invalid("invalid adapter scope")),
        };
        Ok(digest(
            "feed",
            &[&repo, &self.audience.to_string(), &adapter],
        ))
    }

    fn permits(&self, a: &ShadowAccess<'_>) -> bool {
        a.repository.eq_ignore_ascii_case(self.repository)
            && a.audience == self.audience
            && match (&self.adapter, &a.source) {
                (Adapter::GitHub, VerifiedSource::GitHub { .. }) => true,
                (
                    Adapter::Feishu { tenant, chat },
                    VerifiedSource::Feishu {
                        tenant: t, chat: c, ..
                    },
                ) => tenant == t && chat == c,
                _ => false,
            }
    }
}

fn load(db: &Connection, scope: &str) -> Result<Cursor> {
    let row: Option<String> = db
        .query_row(
            "SELECT record FROM goal_source_cursors WHERE scope=?1",
            [scope],
            |r| r.get(0),
        )
        .optional()?;
    Ok(match row {
        Some(s) => serde_json::from_str(&s)?,
        None => Cursor {
            scope: scope.into(),
            version: 0,
            position: 0,
            failure: None,
        },
    })
}

impl WorkspaceDb {
    pub fn report_cursor(&self, feed: &Feed<'_>) -> Result<Cursor> {
        let db = self.goals_mutex()?;
        load(&db, &feed.scope()?)
    }
    pub fn observe_page(
        &self,
        feed: &Feed<'_>,
        expected: &Cursor,
        scan: Scan<'_>,
    ) -> Result<(Cursor, Vec<Receipt>)> {
        let scope = feed.scope()?;
        let mut db = self.goals_mutex()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        self.require_intake_host(&tx)?;
        let mut cursor = load(&tx, &scope)?;
        if !feed.enabled || &cursor != expected {
            return Err(invalid("feed disabled or changed"));
        }
        let mut receipts = Vec::new();
        match scan {
            Scan::Failed(reason) => cursor.failure = Some(reason),
            Scan::Page {
                through,
                deliveries,
            } => {
                if through < cursor.position
                    || (!deliveries.is_empty() && through == cursor.position)
                    || deliveries.len() > 256
                {
                    return Err(invalid("invalid feed page"));
                }
                for (a, p) in deliveries {
                    if !feed.permits(&a) {
                        return Err(invalid("delivery outside feed"));
                    }
                    receipts.push(observe_in(&tx, normalize(&a, p)?)?);
                }
                cursor.failure = None;
                cursor.position = through;
            }
        }
        cursor.version = cursor
            .version
            .checked_add(1)
            .ok_or_else(|| invalid("feed version exhausted"))?;
        tx.execute(
            "INSERT INTO goal_source_cursors(scope,record) VALUES(?1,?2)
            ON CONFLICT(scope) DO UPDATE SET record=excluded.record",
            params![scope, serde_json::to_string(&cursor)?],
        )?;
        tx.commit()?;
        Ok((cursor, receipts))
    }
}
