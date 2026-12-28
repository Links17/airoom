//! Build an offline comparison from sanitized fixture data. No raw markup,
//! external URLs, application checkout or decision authority enters the file.
use crate::error::{AiRoomError, Result};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
mod gate;
mod scope;
mod visual;
pub(super) use gate::migrate;
pub use gate::{Policy, Review};
pub(in crate::db::goals) use scope::{check_patch, writer};
pub(in crate::db::goals) use visual::require_visual;
pub use visual::{Capture, VisualReport};
mod render;
#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Layout {
    WithoutFeature,
    List,
    Focus,
    Stages,
    Timeline,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Current,
    Alternative,
}

pub struct Panel<'a> {
    pub id: &'a str,
    pub kind: Kind,
    pub name: &'a str,
    pub layout: Layout,
    pub impact: &'a str,
    pub keyboard: &'a str,
    pub narrow: &'a str,
    pub tradeoff: &'a str,
}

pub struct Comparison<'a> {
    pub scope: &'a str,
    pub baseline: &'a str,
    pub panels: &'a [Panel<'a>],
}

pub struct Artifact {
    pub html: String,
    pub digest: String,
    pub options: Vec<String>,
}

fn invalid(reason: &str) -> AiRoomError {
    AiRoomError::InvalidInput(reason.into())
}
fn plain(s: &str) -> bool {
    !s.trim().is_empty()
        && s.len() <= 512
        && !s
            .chars()
            .any(|c| c.is_control() || matches!(c,'\u{200b}'|'\u{feff}'|'\u{2060}'|'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
}

impl Comparison<'_> {
    pub fn render(&self) -> Result<Artifact> {
        if !(3..=4).contains(&self.panels.len())
            || !plain(self.scope)
            || !(self.baseline.len() == 40 || self.baseline.len() == 64)
            || !self.baseline.bytes().all(|c| c.is_ascii_hexdigit())
        {
            return Err(invalid(
                "expected a scope, pinned baseline and three or four panels",
            ));
        }
        let mut ids = BTreeSet::new();
        let mut layouts = BTreeSet::new();
        let mut names = BTreeSet::new();
        for (i, p) in self.panels.iter().enumerate() {
            if (i == 0) != (p.kind == Kind::Current)
                || (i > 0 && p.layout == Layout::WithoutFeature)
            {
                return Err(invalid("include one explicit current path first"));
            }
            if p.id.is_empty()
                || p.id.len() > 32
                || !p
                    .id
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
                || !ids.insert(p.id)
                || !layouts.insert(p.layout)
                || !names.insert(p.name.trim().to_lowercase())
            {
                return Err(invalid("options need distinct IDs, names and layouts"));
            }
            if ![p.name, p.impact, p.keyboard, p.narrow, p.tradeoff]
                .into_iter()
                .all(plain)
            {
                return Err(invalid("incomplete comparison notes"));
            }
        }
        let html = render::document(self);
        Ok(Artifact {
            digest: format!("{:x}", Sha256::digest(html.as_bytes())),
            html,
            options: self.panels.iter().map(|p| p.id.to_owned()).collect(),
        })
    }
}
