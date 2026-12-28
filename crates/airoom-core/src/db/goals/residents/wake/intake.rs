use super::*;
use rusqlite::Transaction;
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug)]
pub enum Access {
    Assigned(Uuid),
    Claimable,
    Ineligible,
}

pub struct Assignment {
    pub item: String,
    pub revision: i64,
    pub access: Access,
    pub spec: GoalSpec,
}
pub struct Page {
    pub source: String,
    pub from: i64,
    pub through: i64,
    pub items: Vec<Assignment>,
}
pub enum Scan {
    Report(super::AssignedReport),
    Page(Page),
    Failed(SourceFailure),
}

pub(super) fn ingest(
    tx: &Transaction<'_>,
    s: &mut Schedule,
    page: Page,
    run: &mut LastRun,
) -> Result<()> {
    if page.source != s.source
        || page.from != s.cursor
        || page.through < page.from
        || page.items.len() > 256
        || (!page.items.is_empty() && page.through == page.from)
    {
        return Err(invalid("invalid source page or cursor"));
    }
    let mut seen = BTreeSet::new();
    for item in page.items {
        if !key(&item.item) || item.revision <= 0 || !seen.insert(item.item.clone()) {
            return Err(invalid("invalid or duplicate assignment"));
        }
        let old:Option<(i64,String,String,bool)>=tx.query_row(
            "SELECT latest,fingerprint,owner,eligible FROM resident_assignments WHERE source=?1 AND item=?2",
            params![s.source,item.item],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?;
        let eligible = match item.access {
            Access::Ineligible => false,
            Access::Assigned(id) => old
                .as_ref()
                .map_or(id == s.binding, |(_, _, owner, _)| *owner == id.to_string()),
            Access::Claimable => true,
        };
        if old.is_none() && !eligible {
            continue;
        }
        if item.spec.delivery_boundary != "local" {
            return Err(invalid("synthetic intake requires local delivery"));
        }
        let fingerprint = format!("{:x}", Sha256::digest(serde_json::to_vec(&item.spec)?));
        if let Some((latest, prior, _, was_eligible)) = old {
            if item.revision == latest && (prior != fingerprint || was_eligible != eligible) {
                return Err(invalid("source revision conflict"));
            }
            if item.revision <= latest {
                continue;
            }
            // Preserve owner, scope and baseline. An update is an inbox
            // signal for the existing goal, never a new implementation.
            let changed = prior != fingerprint || eligible != was_eligible;
            tx.execute(
                "UPDATE resident_assignments SET latest=?1,fingerprint=?2,eligible=?3,
                acknowledged=CASE WHEN acknowledged=latest AND NOT ?4 THEN ?1 ELSE acknowledged END
                WHERE source=?5 AND item=?6",
                params![
                    item.revision,
                    fingerprint,
                    eligible,
                    changed,
                    s.source,
                    item.item
                ],
            )?;
            run.updated += usize::from(changed);
        } else {
            let goal = WorkspaceDb::create_goal_in(tx, item.spec)?;
            tx.execute("INSERT INTO resident_assignments(source,item,owner,goal,first_seen,latest,fingerprint,acknowledged)
                VALUES(?1,?2,?3,?4,?5,?5,?6,0)",params![s.source,item.item,s.binding.to_string(),goal.id,item.revision,fingerprint])?;
            run.created += 1;
        }
    }
    s.cursor = page.through;
    Ok(())
}
