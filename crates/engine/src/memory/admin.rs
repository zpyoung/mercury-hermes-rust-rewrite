//! Notes management for the private profile client: list, add, correct, forget and export.
//!
//! Identity notes are the profile's `MEMORY.md` and `USER.md`. Project notes live in
//! `memories/projects/<project_id>/MEMORY.md`; the caller passes a project ID from the profile's
//! own project catalog, so the scope comes from the host's binding and never from model text.
//! Every change takes the same file lock as the model's `memory` tool and then advances the
//! notes generation, so already-open sessions reload before their next turn.
use super::{ENTRY_DELIMITER, Target, char_count, parse_entries, persistence, scan, sources};
use crate::settings::ProfileSettings;
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use std::{
    fmt,
    path::{Path, PathBuf},
};

/// Where a note lives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotesTarget {
    Memory,
    User,
    Project(String),
}

impl NotesTarget {
    /// Parse the wire `target` and `project_id`. A project ID is required for, and only for,
    /// `project`.
    pub fn parse(target: &str, project_id: Option<&str>) -> Result<Self> {
        match (target, project_id) {
            ("memory", None) => Ok(Self::Memory),
            ("user", None) => Ok(Self::User),
            ("project", Some(id)) if valid_project_id(id) => Ok(Self::Project(id.to_owned())),
            ("project", _) => bail!("project notes need a valid project_id"),
            ("memory" | "user", Some(_)) => bail!("project_id applies only to project notes"),
            _ => bail!("target must be memory, user or project"),
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::User => "user",
            Self::Project(_) => "project",
        }
    }

    pub fn project_id(&self) -> Option<&str> {
        match self {
            Self::Project(id) => Some(id),
            _ => None,
        }
    }
}

/// A project ID that is safe as one directory name.
pub(crate) fn valid_project_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
        && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
}

/// The project notes directory under a profile's memory directory.
pub(crate) fn project_dir(memories: &Path, project_id: &str) -> PathBuf {
    memories.join("projects").join(project_id)
}

/// One saved note with its attribution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NoteEntry {
    pub id: String,
    pub text: String,
    /// `agent`, `host` or `unknown`.
    pub origin: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recorded_ms: Option<i64>,
}

/// A change refused because the notes moved or the text cannot be saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotesRefusal {
    /// The entry ID no longer names a saved note.
    StaleNote,
    /// The change would put the notes over their character limit.
    Full,
    /// The text is empty, holds the entry delimiter, a threat pattern or a secret.
    InvalidText(String),
}

impl NotesRefusal {
    /// Stable `data.reason` for RPC errors.
    pub const fn reason(&self) -> &'static str {
        match self {
            Self::StaleNote => "stale_note",
            Self::Full => "notes_full",
            Self::InvalidText(_) => "invalid_note",
        }
    }
}

impl fmt::Display for NotesRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StaleNote => formatter.write_str("That note changed or was removed; list the notes again"),
            Self::Full => formatter.write_str("The notes would exceed their character limit"),
            Self::InvalidText(reason) => write!(formatter, "The note cannot be saved: {reason}"),
        }
    }
}

impl std::error::Error for NotesRefusal {}

/// The notes of one scope at one revision. A correction or forget names that revision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NotesListing {
    pub revision: u64,
    pub entries: Vec<NoteEntry>,
}

/// What forgetting a note removed besides the entry itself, and the scope's new revision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Forgotten {
    pub forgotten: bool,
    pub backups_removed: usize,
    pub revision: u64,
}

/// The profile's notes, managed by its private client.
pub struct Notes {
    profile: PathBuf,
}

impl Notes {
    pub fn new(profile: &Path) -> Self {
        Self { profile: profile.into() }
    }

    fn memories(&self) -> PathBuf {
        self.profile.join("memories")
    }

    fn location(&self, target: &NotesTarget) -> (PathBuf, &'static str) {
        match target {
            NotesTarget::Memory => (self.memories(), Target::Memory.filename()),
            NotesTarget::User => (self.memories(), Target::User.filename()),
            NotesTarget::Project(id) => (project_dir(&self.memories(), id), Target::Memory.filename()),
        }
    }

    fn limit(&self, target: &NotesTarget) -> Result<usize> {
        let settings = ProfileSettings::load(&self.profile)?;
        Ok(match target {
            NotesTarget::User => settings.user_char_limit,
            _ => settings.memory_char_limit,
        })
    }

    /// Saved notes of `target` in file order, with their recorded sources and the revision.
    pub fn list(&self, target: &NotesTarget) -> Result<NotesListing> {
        let (dir, file) = self.location(target);
        if !dir.is_dir() {
            return Ok(NotesListing { revision: 0, entries: Vec::new() });
        }
        let dir = persistence::private_dir(&dir)?;
        let _lock = persistence::lock(&dir, file)?;
        let entries = parse_entries(&persistence::read(&dir, file)?);
        let ledger = sources::load(&dir, file)?;
        let known = &ledger.entries;
        let entries = entries
            .into_iter()
            .map(|text| {
                let id = sources::entry_id(&text);
                let source = known.get(&id);
                NoteEntry {
                    origin: match source.map(|source| source.origin) {
                        Some(sources::Origin::Agent) => "agent",
                        Some(sources::Origin::Host) => "host",
                        None => "unknown",
                    },
                    session_id: source.and_then(|source| source.session_id.clone()),
                    recorded_ms: source.map(|source| source.recorded_ms),
                    id,
                    text,
                }
            })
            .collect();
        Ok(NotesListing { revision: ledger.revision, entries })
    }

    /// Save `text` as a host note. Saving text that is already a note returns that note.
    pub fn add(&self, target: &NotesTarget, text: &str) -> Result<(NoteEntry, u64)> {
        self.change(target, None, text)
    }

    /// Replace the note `id` with `text` if the scope is still at `expected_revision`.
    pub fn correct(&self, target: &NotesTarget, id: &str, expected_revision: u64, text: &str) -> Result<(NoteEntry, u64)> {
        self.change(target, Some((id, expected_revision)), text)
    }

    fn change(&self, target: &NotesTarget, replace: Option<(&str, u64)>, text: &str) -> Result<(NoteEntry, u64)> {
        let text = checked_text(text)?;
        let limit = self.limit(target)?;
        let (dir, file) = self.location(target);
        let dir = persistence::private_dir(&dir)?;
        {
            let _lock = persistence::lock(&dir, file)?;
            let mut entries = parse_entries(&persistence::read(&dir, file)?);
            if let Some((id, expected)) = replace {
                ensure!(sources::load(&dir, file)?.revision == expected, NotesRefusal::StaleNote);
                let index = entries.iter().position(|entry| sources::entry_id(entry) == id).ok_or(NotesRefusal::StaleNote)?;
                entries.remove(index);
            }
            if !entries.contains(&text) {
                entries.push(text.clone());
            }
            ensure!(char_count(&entries) <= limit, NotesRefusal::Full);
            sources::save(&dir, file, &entries, vec![(text.clone(), sources::Source::now(sources::Origin::Host, None))])?;
            persistence::write(&dir, file, &entries.join(ENTRY_DELIMITER))?;
            if let Some((old, _)) = replace {
                remove_backups(&dir, file, |entries| entries.iter().any(|entry| sources::entry_id(entry) == old))?;
            }
        }
        sources::bump(&persistence::private_dir(&self.memories())?)?;
        let listing = self.list(target)?;
        let entry = listing.entries.into_iter().find(|entry| entry.text == text).context("The saved note is missing")?;
        Ok((entry, listing.revision))
    }

    /// Remove the note `id`, its attribution and every drift backup that holds it, if the scope
    /// is still at `expected_revision`.
    pub fn forget(&self, target: &NotesTarget, id: &str, expected_revision: u64) -> Result<Forgotten> {
        let (dir, file) = self.location(target);
        ensure!(dir.is_dir(), NotesRefusal::StaleNote);
        let dir = persistence::private_dir(&dir)?;
        let (revision, backups_removed) = {
            let _lock = persistence::lock(&dir, file)?;
            ensure!(sources::load(&dir, file)?.revision == expected_revision, NotesRefusal::StaleNote);
            let mut entries = parse_entries(&persistence::read(&dir, file)?);
            let index = entries.iter().position(|entry| sources::entry_id(entry) == id).ok_or(NotesRefusal::StaleNote)?;
            entries.remove(index);
            let revision = sources::save(&dir, file, &entries, Vec::new())?;
            persistence::write(&dir, file, &entries.join(ENTRY_DELIMITER))?;
            (revision, remove_backups(&dir, file, |entries| entries.iter().any(|entry| sources::entry_id(entry) == id))?)
        };
        sources::bump(&persistence::private_dir(&self.memories())?)?;
        Ok(Forgotten { forgotten: true, backups_removed, revision })
    }
}

fn checked_text(text: &str) -> Result<String> {
    let text = text.trim();
    let refuse = |reason: &str| -> Result<String> { Err(NotesRefusal::InvalidText(reason.into()).into()) };
    if text.is_empty() {
        return refuse("it is empty");
    }
    if text.contains(ENTRY_DELIMITER.trim()) {
        return refuse("it contains the entry delimiter");
    }
    if let Some(error) = scan::first_error(text) {
        return refuse(&error);
    }
    if crate::privacy::contains_secret(text) {
        return refuse("it contains a credential or secret");
    }
    Ok(text.to_owned())
}

/// Delete drift backups of `file` whose entries match. Returns how many were removed.
fn remove_backups(dir: &Path, file: &str, holds: impl Fn(&[String]) -> bool) -> Result<usize> {
    let prefix = format!("{file}.bak.");
    let mut removed = 0;
    for item in std::fs::read_dir(dir)? {
        let item = item?;
        let name = item.file_name();
        let Some(name) = name.to_str().filter(|name| name.starts_with(&prefix)) else { continue };
        if item.file_type()?.is_file() && holds(&parse_entries(&persistence::read(dir, name)?)) {
            std::fs::remove_file(item.path())?;
            removed += 1;
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests;
