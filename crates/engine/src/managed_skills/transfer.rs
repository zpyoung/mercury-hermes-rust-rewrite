//! Moving one approved skill revision between independent profiles.
//!
//! The source owner exports the exact files of an active revision with a digest. The destination
//! owner imports that payload only as a pending review, fenced to its own current revision, so a
//! skill never activates in a profile its owner has not reviewed. The payload is text files and
//! nothing else: no conversation, session, credential, tool grant, pin or curation state crosses.
use super::{FileEdit, Operation, ProposalOrigin, ProposalSource, ReviewSummary, SkillAction, SkillConflict, Store, frontmatter, validate_name, validate_path};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fmt, path::Path};

/// The payload format a profile exports and imports.
pub const TRANSFER_FORMAT: &str = "mercury-skill-v1";

/// File extensions a transferred skill may carry. Anything else, a `#!` line or a NUL byte is
/// treated as executable content and refused.
const TEXT_EXTENSIONS: &[&str] = &["md", "markdown", "txt", "json", "yaml", "yml", "toml", "csv", "tsv"];

/// `SKILL.md` frontmatter keys other skill formats use to request tool access.
const GRANT_KEYS: &[&str] = &["allowed-tools", "allowed_tools", "tools", "permissions"];

/// One approved skill revision as it leaves its profile.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillTransfer {
    pub format: String,
    pub name: String,
    pub description: String,
    pub files: BTreeMap<String, String>,
    pub files_digest: String,
    pub provenance: TransferProvenance,
}

/// The only history a transfer carries.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransferProvenance {
    pub source_revision: u64,
}

/// Why a skill cannot leave or enter a profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TransferRefusal {
    UnsupportedFormat,
    DigestMismatch,
    /// A path outside the skill's own layout, or one that differs from another only by case.
    InvalidPath(String),
    /// The description is not the one `SKILL.md` declares.
    DescriptionMismatch,
    ExecutableContent(String),
    GrantRequest,
    Credential,
}

impl TransferRefusal {
    /// Stable `data.reason` for RPC errors.
    pub const fn reason(&self) -> &'static str {
        match self {
            Self::UnsupportedFormat => "unsupported_skill_format",
            Self::DigestMismatch => "skill_digest_mismatch",
            Self::InvalidPath(_) => "invalid_skill_path",
            Self::DescriptionMismatch => "skill_description_mismatch",
            Self::ExecutableContent(_) => "executable_skill_content",
            Self::GrantRequest => "skill_grant_refused",
            Self::Credential => "skill_credential_refused",
        }
    }
}

impl fmt::Display for TransferRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedFormat => write!(formatter, "The skill payload is not {TRANSFER_FORMAT}"),
            Self::DigestMismatch => formatter.write_str("The skill payload does not match its digest"),
            Self::InvalidPath(path) => write!(formatter, "{path} is not a path a managed skill can hold"),
            Self::DescriptionMismatch => formatter.write_str("The skill description is not the one SKILL.md declares"),
            Self::ExecutableContent(path) => write!(formatter, "{path} is executable content, which a transferred skill cannot carry"),
            Self::GrantRequest => formatter.write_str("SKILL.md requests tool access, which a transferred skill cannot carry"),
            Self::Credential => formatter.write_str("The skill contains a credential or secret"),
        }
    }
}

impl std::error::Error for TransferRefusal {}

/// `sha256:<hex>` over the canonical `{"description":...,"files":{...},"name":...}` JSON, keys
/// sorted, so every field the destination acts on is bound.
pub fn files_digest(name: &str, description: &str, files: &BTreeMap<String, String>) -> String {
    let canonical = serde_json::json!({"description": description, "files": files, "name": name}).to_string();
    let digest = ring::digest::digest(&ring::digest::SHA256, canonical.as_bytes());
    let hex: String = digest.as_ref().iter().map(|byte| format!("{byte:02x}")).collect();
    format!("sha256:{hex}")
}

fn executable(path: &str, content: &str) -> bool {
    let text = Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| TEXT_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str()));
    !text || content.starts_with("#!") || content.contains('\0')
}

fn requests_grants(skill_md: &str) -> bool {
    skill_md
        .lines()
        .skip(1)
        .take_while(|line| line.trim_end() != "---")
        .filter_map(|line| line.split_once(':'))
        .any(|(key, _)| GRANT_KEYS.contains(&key.trim()))
}

/// Refuse files a skill may hold in its own profile but must not carry to another one.
fn check_transferable(files: &BTreeMap<String, String>) -> Result<()> {
    let mut folded = std::collections::BTreeSet::new();
    for (path, content) in files {
        if validate_path(path).is_err() || !folded.insert(path.to_lowercase()) {
            return Err(TransferRefusal::InvalidPath(path.clone()).into());
        }
        if executable(path, content) {
            return Err(TransferRefusal::ExecutableContent(path.clone()).into());
        }
        ensure!(!crate::privacy::contains_secret(content), TransferRefusal::Credential);
    }
    ensure!(!files.get("SKILL.md").is_some_and(|skill| requests_grants(skill)), TransferRefusal::GrantRequest);
    Ok(())
}

impl Store {
    /// Export the active revision `expected_revision` of `name`. A different current revision is
    /// [`SkillConflict::StaleRevision`].
    pub fn export_skill(&self, name: &str, expected_revision: u64) -> Result<SkillTransfer> {
        let snapshot = self.read_snapshot(name)?;
        if snapshot.skill.revision != expected_revision {
            return Err(SkillConflict::StaleRevision.into());
        }
        check_transferable(&snapshot.files)?;
        Ok(SkillTransfer {
            format: TRANSFER_FORMAT.into(),
            files_digest: files_digest(name, &snapshot.skill.description, &snapshot.files),
            name: name.into(),
            description: snapshot.skill.description,
            files: snapshot.files,
            provenance: TransferProvenance { source_revision: expected_revision },
        })
    }

    /// Stage `transfer` as a pending review in this profile. `expected_revision` is `None` to
    /// create the skill, or the destination's current revision to replace its files. A retry with
    /// the same command key and fingerprint returns the original review.
    pub fn import_skill(
        &self,
        key: &str,
        fingerprint: &str,
        transfer: &SkillTransfer,
        expected_revision: Option<u64>,
    ) -> Result<ReviewSummary> {
        if let Some(review) = self.command_review(key, fingerprint)? {
            return Ok(review);
        }
        ensure!(transfer.format == TRANSFER_FORMAT, TransferRefusal::UnsupportedFormat);
        validate_name(&transfer.name)?;
        ensure!(
            files_digest(&transfer.name, &transfer.description, &transfer.files) == transfer.files_digest,
            TransferRefusal::DigestMismatch
        );
        check_transferable(&transfer.files)?;
        let declared = transfer.files.get("SKILL.md").map(|skill| frontmatter(&transfer.name, skill));
        ensure!(
            matches!(declared, Some(Ok(description)) if description == transfer.description),
            TransferRefusal::DescriptionMismatch
        );
        let current = self.list(true)?.into_iter().find(|skill| skill.name == transfer.name);
        if current.as_ref().map(|skill| skill.revision) != expected_revision {
            return Err(SkillConflict::StaleRevision.into());
        }
        let mut files: Vec<FileEdit> = transfer
            .files
            .iter()
            .map(|(path, content)| FileEdit::Put { path: path.clone(), content: content.clone() })
            .collect();
        files.extend(
            current
                .iter()
                .flat_map(|skill| skill.files.iter())
                .filter(|path| !transfer.files.contains_key(*path))
                .map(|path| FileEdit::Remove { path: path.clone() }),
        );
        let operation = Operation {
            name: transfer.name.clone(),
            action: if expected_revision.is_some() { SkillAction::Edit } else { SkillAction::Create },
            expected_revision,
            files,
        };
        let source = ProposalSource { origin: ProposalOrigin::Imported, session_id: None };
        self.propose_command_from(key, fingerprint, vec![operation], source)
    }
}

#[cfg(test)]
mod tests;
