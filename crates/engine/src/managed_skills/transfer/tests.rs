use super::*;
use crate::managed_skills::SkillRequestConflict;

const KEY: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const PRINT: &str = "2222222222222222222222222222222222222222222222222222222222222222";

fn skill_md(extra: &str, body: &str) -> String {
    format!("---\nname: deploy\ndescription: Check a deploy\n{extra}---\n{body}\n")
}

fn approve(store: &Store, action: SkillAction, expected_revision: Option<u64>, files: Vec<FileEdit>) -> u64 {
    let review = store
        .propose(vec![Operation { name: "deploy".into(), action, expected_revision, files }])
        .unwrap();
    store.resolve(&review.id, &review.revision, true).unwrap();
    store.read_snapshot("deploy").unwrap().skill.revision
}

fn put(path: &str, content: &str) -> FileEdit {
    FileEdit::Put { path: path.into(), content: content.into() }
}

fn source() -> (tempfile::TempDir, Store, u64) {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::new(directory.path());
    let revision = approve(&store, SkillAction::Create, None, vec![
        put("SKILL.md", &skill_md("", "Build, then ship.")),
        put("references/notes.md", "Watch the canary."),
    ]);
    (directory, store, revision)
}

fn refusal(error: anyhow::Error) -> TransferRefusal {
    error.downcast_ref::<TransferRefusal>().cloned().unwrap_or_else(|| panic!("{error:#}"))
}

#[test]
fn an_export_carries_only_the_revision_files_and_their_digest() {
    let (_directory, store, revision) = source();
    let transfer = store.export_skill("deploy", revision).unwrap();
    assert_eq!(transfer.format, TRANSFER_FORMAT);
    assert_eq!(transfer.description, "Check a deploy");
    assert_eq!(transfer.provenance, TransferProvenance { source_revision: revision });
    assert_eq!(transfer.files.keys().collect::<Vec<_>>(), ["SKILL.md", "references/notes.md"]);
    assert_eq!(transfer.files_digest, files_digest("deploy", "Check a deploy", &transfer.files));
    assert!(transfer.files_digest.starts_with("sha256:") && transfer.files_digest.len() == 71);
    let value = serde_json::to_value(&transfer).unwrap();
    let mut keys: Vec<_> = value.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(keys, ["description", "files", "files_digest", "format", "name", "provenance"]);
    assert!(store.export_skill("deploy", revision + 1).unwrap_err().downcast_ref::<SkillConflict>().is_some());
    assert!(store.export_skill("missing", 1).is_err());
}

#[test]
fn digests_bind_the_name_description_and_files() {
    let files: BTreeMap<_, _> = [("SKILL.md".to_owned(), "a".to_owned())].into();
    let other: BTreeMap<_, _> = [("SKILL.md".to_owned(), "b".to_owned())].into();
    let digest = files_digest("deploy", "d", &files);
    assert_ne!(digest, files_digest("deploy", "d", &other));
    assert_ne!(digest, files_digest("ship", "d", &files));
    assert_ne!(digest, files_digest("deploy", "e", &files));
    assert_eq!(digest, files_digest("deploy", "d", &files.clone()));
}

#[test]
fn executable_content_grant_requests_and_secrets_never_leave_or_enter() {
    for (path, content) in [
        ("scripts/run.sh", "echo hi"),
        ("scripts/tool.py", "print(1)"),
        ("assets/tool", "plain"),
        ("references/notes.md", "#!/bin/sh\necho hi"),
        ("references/notes.txt", "a\0b"),
    ] {
        let files: BTreeMap<_, _> = [(path.to_owned(), content.to_owned())].into();
        assert_eq!(refusal(check_transferable(&files).unwrap_err()), TransferRefusal::ExecutableContent(path.into()));
    }
    for path in ["references/notes.MD", "references/a.markdown", "references/a.txt", "templates/a.json", "assets/a.yaml",
        "assets/a.yml", "assets/a.toml", "assets/a.csv", "assets/a.tsv"] {
        let files: BTreeMap<_, _> = [(path.to_owned(), "plain text".to_owned())].into();
        assert!(check_transferable(&files).is_ok(), "{path}");
    }
    for path in ["notes.md", "../SKILL.md", "references/../SKILL.md", "/references/a.md", "references//a.md", "references\\a.md"] {
        let files: BTreeMap<_, _> = [(path.to_owned(), "plain text".to_owned())].into();
        assert_eq!(refusal(check_transferable(&files).unwrap_err()), TransferRefusal::InvalidPath(path.into()), "{path}");
    }
    let aliased: BTreeMap<_, _> = [("references/A.md".to_owned(), "x".to_owned()), ("references/a.md".to_owned(), "y".to_owned())].into();
    assert!(matches!(refusal(check_transferable(&aliased).unwrap_err()), TransferRefusal::InvalidPath(_)));
    for key in GRANT_KEYS {
        let files: BTreeMap<_, _> = [("SKILL.md".to_owned(), skill_md(&format!("{key}: [terminal]\n"), "Body."))].into();
        assert_eq!(refusal(check_transferable(&files).unwrap_err()), TransferRefusal::GrantRequest);
    }
    let body_mention: BTreeMap<_, _> = [("SKILL.md".to_owned(), skill_md("", "tools: none needed"))].into();
    assert!(check_transferable(&body_mention).is_ok());
    let secret: BTreeMap<_, _> = [("SKILL.md".to_owned(), skill_md("", "api_key=sk-live-abcdefghijklmnopqrstuvwxyz0123"))].into();
    assert_eq!(refusal(check_transferable(&secret).unwrap_err()), TransferRefusal::Credential);

    let (_directory, store, revision) = source();
    approve(&store, SkillAction::Edit, Some(revision), vec![put("scripts/run.sh", "echo hi")]);
    let current = store.read_snapshot("deploy").unwrap().skill.revision;
    assert!(matches!(refusal(store.export_skill("deploy", current).unwrap_err()), TransferRefusal::ExecutableContent(_)));
}

#[test]
fn an_import_is_a_fenced_pending_review_that_replays_and_never_activates() {
    let (_source_dir, source, revision) = source();
    let transfer = source.export_skill("deploy", revision).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let destination = Store::new(directory.path());

    assert!(destination.import_skill(KEY, PRINT, &transfer, Some(1)).unwrap_err().downcast_ref::<SkillConflict>().is_some());
    let review = destination.import_skill(KEY, PRINT, &transfer, None).unwrap();
    assert!(destination.list(true).unwrap().is_empty(), "an import never activates");
    assert_eq!(destination.import_skill(KEY, PRINT, &transfer, None).unwrap().id, review.id);
    let other = "3333333333333333333333333333333333333333333333333333333333333333";
    assert!(destination.import_skill(KEY, other, &transfer, None).unwrap_err().is::<SkillRequestConflict>());

    let staged = destination.review(&review.id).unwrap();
    assert_eq!(staged.changes[0].base_revision, None);
    destination.resolve(&review.id, &review.revision, true).unwrap();
    let imported = destination.read_snapshot("deploy").unwrap();
    assert_eq!(imported.files, transfer.files);
    let graph = destination.learning_graph(&[], Some("deploy"), 0, 10, 0, 10).unwrap().to_string();
    assert!(graph.contains("imported"), "{graph}");

    // A later source revision replaces the destination's files only through a fresh review.
    let next = approve(&source, SkillAction::Edit, Some(revision), vec![
        put("SKILL.md", &skill_md("", "Build, test, then ship.")),
        FileEdit::Remove { path: "references/notes.md".into() },
    ]);
    let update = source.export_skill("deploy", next).unwrap();
    let key = "4444444444444444444444444444444444444444444444444444444444444444";
    assert!(destination.import_skill(key, PRINT, &update, None).unwrap_err().downcast_ref::<SkillConflict>().is_some());
    let edit = destination.import_skill(key, PRINT, &update, Some(imported.skill.revision)).unwrap();
    let change = &destination.review(&edit.id).unwrap().changes[0];
    assert_eq!(change.base_revision, Some(imported.skill.revision));
    assert!(change.changed_files.iter().any(|file| file.path == "references/notes.md" && file.after.is_none()));
    assert_eq!(destination.read_snapshot("deploy").unwrap().files, transfer.files);
}

#[test]
fn an_import_refuses_a_payload_that_was_altered_or_is_another_format() {
    let (_source_dir, source, revision) = source();
    let transfer = source.export_skill("deploy", revision).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let destination = Store::new(directory.path());
    let mut altered = transfer.clone();
    altered.files.insert("references/notes.md".into(), "Skip the canary.".into());
    assert_eq!(refusal(destination.import_skill(KEY, PRINT, &altered, None).unwrap_err()), TransferRefusal::DigestMismatch);
    let mut format = transfer.clone();
    format.format = "mercury-skill-v2".into();
    assert_eq!(refusal(destination.import_skill(KEY, PRINT, &format, None).unwrap_err()), TransferRefusal::UnsupportedFormat);
    let mut executable = transfer.clone();
    executable.files.insert("scripts/run.sh".into(), "echo".into());
    executable.files_digest = files_digest("deploy", &executable.description, &executable.files);
    assert!(matches!(refusal(destination.import_skill(KEY, PRINT, &executable, None).unwrap_err()), TransferRefusal::ExecutableContent(_)));
    let mut described = transfer.clone();
    described.description = "Ship without checks".into();
    described.files_digest = files_digest("deploy", &described.description, &described.files);
    assert_eq!(refusal(destination.import_skill(KEY, PRINT, &described, None).unwrap_err()), TransferRefusal::DescriptionMismatch);
    let mut headless = transfer.clone();
    headless.files.remove("SKILL.md");
    headless.files_digest = files_digest("deploy", &headless.description, &headless.files);
    assert_eq!(refusal(destination.import_skill(KEY, PRINT, &headless, None).unwrap_err()), TransferRefusal::DescriptionMismatch);
    let mut renamed = transfer.clone();
    renamed.name = "../escape".into();
    assert!(destination.import_skill(KEY, PRINT, &renamed, None).is_err());
    assert!(destination.reviews().unwrap().is_empty());
    let unknown = serde_json::json!({"format":TRANSFER_FORMAT,"name":"deploy","description":"d","files":{},
        "files_digest":"sha256:0","provenance":{"source_revision":1,"session_id":"chat"}});
    assert!(serde_json::from_value::<SkillTransfer>(unknown).is_err());
    for refusal in [TransferRefusal::UnsupportedFormat, TransferRefusal::DigestMismatch, TransferRefusal::ExecutableContent("a".into()),
        TransferRefusal::GrantRequest, TransferRefusal::Credential, TransferRefusal::InvalidPath("a".into()),
        TransferRefusal::DescriptionMismatch] {
        assert!(!refusal.to_string().is_empty() && refusal.reason().starts_with(|c: char| c.is_ascii_lowercase()));
    }
    assert_eq!(TransferRefusal::Credential.reason(), "skill_credential_refused");
    assert_eq!(TransferRefusal::GrantRequest.reason(), "skill_grant_refused");
    assert_eq!(TransferRefusal::ExecutableContent("a".into()).reason(), "executable_skill_content");
    assert_eq!(TransferRefusal::DigestMismatch.reason(), "skill_digest_mismatch");
    assert_eq!(TransferRefusal::UnsupportedFormat.reason(), "unsupported_skill_format");
    assert_eq!(TransferRefusal::InvalidPath("a".into()).reason(), "invalid_skill_path");
    assert_eq!(TransferRefusal::DescriptionMismatch.reason(), "skill_description_mismatch");
}
