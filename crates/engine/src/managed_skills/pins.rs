//! The managed skill revisions one turn reads.
//!
//! A turn records the revision of every active managed skill when it starts. Its `skill_view`
//! reads, and those of the children it delegates to, return the files of that revision even if a
//! review is approved, a skill is rolled back or archived while the turn runs. The next turn
//! records the revisions current then.
use super::{Store, curation, rollback, summary, validate_name, validate_path};
use anyhow::{Context, Result};
use std::{collections::BTreeMap, sync::Arc};

/// Active managed skill revisions captured when a turn started.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TurnPins {
    revisions: BTreeMap<String, u64>,
}

impl TurnPins {
    /// Capture the active skills of `store`. A store that cannot be read pins nothing, so the
    /// turn sees no managed skill rather than one that might change under it.
    pub fn capture(store: &Store) -> Self {
        let revisions = store
            .list(false)
            .map(|skills| skills.into_iter().map(|skill| (skill.name, skill.revision)).collect())
            .unwrap_or_default();
        Self { revisions }
    }

    /// The revision this turn reads for `name`, if the skill was active when it started.
    pub fn revision(&self, name: &str) -> Option<u64> {
        self.revisions.get(name).copied()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.revisions.contains_key(name)
    }
}

tokio::task_local! {
    static CURRENT: Option<Arc<TurnPins>>;
}

/// Run one turn, and everything it awaits, with `pins` visible to its skill reads.
pub(crate) async fn scope<F: std::future::Future>(pins: Option<Arc<TurnPins>>, run: F) -> F::Output {
    CURRENT.scope(pins, run).await
}

/// The pins of the turn running on this task, if any.
pub(crate) fn current() -> Option<Arc<TurnPins>> {
    CURRENT.try_with(Clone::clone).ok().flatten()
}

/// The message a pinned turn gets for a skill it cannot read at its pinned revision.
pub const SKILL_CHANGED: &str = "skill_changed";

impl Store {
    /// Read one file of `name` as it was at the turn's pinned `revision`. The current files serve
    /// a pin that is still current; an older pin reads the copy kept when that revision was
    /// replaced. An archived skill stays readable at its pinned revision for the rest of the turn.
    pub fn read_pinned(&self, name: &str, file_path: Option<&str>, revision: u64) -> Result<super::SkillFile> {
        validate_name(name)?;
        let path = file_path.unwrap_or("SKILL.md");
        validate_path(path)?;
        self.read_library(|library, db| {
            let skill = library.skill(name, true)?;
            let state = curation::load_states(db, Some(name))?;
            let mut pinned = summary(name, skill, state.get(name));
            let files = if skill.revision == revision {
                skill.files.clone()
            } else {
                let kept = match db {
                    Some(db) => rollback::files_at(db, name, revision)?,
                    None => None,
                };
                let files = kept.with_context(|| {
                    format!("{SKILL_CHANGED}: {name} changed during this turn and revision {revision} is not kept")
                })?;
                pinned.revision = revision;
                pinned.archived = false;
                pinned.stale = false;
                pinned.files = files.keys().cloned().collect();
                files
            };
            let content = files.get(path).context("Managed skill file not found")?.clone();
            Ok(super::SkillFile { skill: pinned, path: path.into(), content })
        })
    }
}

#[cfg(test)]
mod tests;
