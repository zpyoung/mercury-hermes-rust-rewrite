//! Who wrote each saved note, and the generation that makes open sessions reload notes.
//!
//! Attribution lives beside each notes file in `<file>.sources.json`, keyed by the entry's
//! digest, and is written under the notes file's lock together with the file's revision, which
//! every saved change advances. An entry with no record, such as one edited into the file by
//! hand, has an unknown origin. The upstream Markdown format is unchanged.
use super::persistence;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path};

const GENERATION: &str = ".generation";

/// Who saved a note.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// The model's `memory` tool, after its write was approved.
    Agent,
    /// The private profile client.
    Host,
}

/// The recorded source of one entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub origin: Origin,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    pub recorded_ms: i64,
}

impl Source {
    pub fn now(origin: Origin, session_id: Option<String>) -> Self {
        Self { origin, session_id, recorded_ms: chrono::Utc::now().timestamp_millis() }
    }
}

/// The sources of one notes file and the revision of its last saved change.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Ledger {
    format: u32,
    #[serde(default)]
    pub(super) revision: u64,
    pub(super) entries: BTreeMap<String, Source>,
}

/// `sha256:<hex>` of an entry's text: its stable ID while the text is unchanged.
pub fn entry_id(text: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
    let hex: String = digest.as_ref().iter().map(|byte| format!("{byte:02x}")).collect();
    format!("sha256:{hex}")
}

fn ledger_name(file: &str) -> String {
    format!("{file}.sources.json")
}

/// Read the sources and revision of `file`. Call with the notes file's lock held.
pub(super) fn load(dir: &Path, file: &str) -> Result<Ledger> {
    let raw = persistence::read(dir, &ledger_name(file))?;
    if raw.is_empty() {
        return Ok(Ledger::default());
    }
    serde_json::from_str(&raw).context("A notes attribution record is damaged")
}

/// Keep the sources of `entries` only, add `added` and advance the revision, which is returned.
/// Call with the notes file's lock held, before writing the file. A damaged record restarts its
/// attribution at a revision taken from the clock, so no revision read before it can match.
pub(super) fn save(dir: &Path, file: &str, entries: &[String], added: Vec<(String, Source)>) -> Result<u64> {
    let mut ledger = load(dir, file).unwrap_or_else(|_| Ledger {
        revision: u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(u64::MAX / 2),
        ..Ledger::default()
    });
    for (text, source) in added {
        ledger.entries.insert(entry_id(&text), source);
    }
    let live: std::collections::BTreeSet<_> = entries.iter().map(|entry| entry_id(entry)).collect();
    ledger.entries.retain(|id, _| live.contains(id));
    ledger.format = 1;
    ledger.revision = ledger.revision.saturating_add(1);
    persistence::write(dir, &ledger_name(file), &serde_json::to_string(&ledger)?)?;
    Ok(ledger.revision)
}

/// The notes generation of the profile memory directory `root`. Zero before any host change.
pub(super) fn generation(root: &Path) -> u64 {
    persistence::read(root, GENERATION).ok().and_then(|raw| raw.trim().parse().ok()).unwrap_or(0)
}

/// Advance the generation so every open session reloads its notes before its next turn.
pub(super) fn bump(root: &Path) -> Result<u64> {
    let _lock = persistence::lock(root, GENERATION)?;
    let next = generation(root).saturating_add(1);
    persistence::write(root, GENERATION, &next.to_string())?;
    Ok(next)
}
