use super::*;
use crate::managed_skills::{FileEdit, Operation, SkillAction};

fn skill_md(body: &str) -> String {
    format!("---\nname: deploy\ndescription: Check a deploy\n---\n{body}\n")
}

fn approve(store: &Store, action: SkillAction, expected_revision: Option<u64>, body: &str) -> u64 {
    let files = match action {
        SkillAction::Create | SkillAction::Edit => vec![FileEdit::Put { path: "SKILL.md".into(), content: skill_md(body) }],
        _ => Vec::new(),
    };
    let review = store
        .propose(vec![Operation { name: "deploy".into(), action, expected_revision, files }])
        .unwrap();
    store.resolve(&review.id, &review.revision, true).unwrap();
    store.list(true).unwrap().into_iter().find(|skill| skill.name == "deploy").unwrap().revision
}

#[test]
fn capture_pins_only_active_skills_and_an_unreadable_store_pins_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::new(directory.path());
    assert_eq!(TurnPins::capture(&store), TurnPins::default());
    let first = approve(&store, SkillAction::Create, None, "Build.");
    let pins = TurnPins::capture(&store);
    assert_eq!(pins.revision("deploy"), Some(first));
    assert!(pins.contains("deploy") && !pins.contains("other"));
    approve(&store, SkillAction::Archive, Some(first), "");
    assert_eq!(TurnPins::capture(&store), TurnPins::default());

    let file = tempfile::NamedTempFile::new().unwrap();
    assert_eq!(TurnPins::capture(&Store::new(file.path())), TurnPins::default());
}

#[test]
fn a_pinned_read_keeps_its_revision_through_an_edit_and_an_archive() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::new(directory.path());
    let first = approve(&store, SkillAction::Create, None, "Build, then ship.");
    let second = approve(&store, SkillAction::Edit, Some(first), "Build, test, then ship.");

    let current = store.read_pinned("deploy", None, second).unwrap();
    assert_eq!(current.skill.revision, second);
    assert!(current.content.contains("test, then ship"));

    let earlier = store.read_pinned("deploy", Some("SKILL.md"), first).unwrap();
    assert_eq!(earlier.skill.revision, first);
    assert_eq!(earlier.skill.files, vec!["SKILL.md".to_owned()]);
    assert!(earlier.content.contains("Build, then ship."));

    let archived = approve(&store, SkillAction::Archive, Some(second), "");
    assert!(store.read("deploy", None, false).is_err());
    let kept = store.read_pinned("deploy", None, second).unwrap();
    assert!(kept.content.contains("test, then ship") && !kept.skill.archived);
    assert!(store.read_pinned("deploy", None, archived).unwrap().skill.archived);
    assert!(store.read_pinned("deploy", Some("missing.md"), second).is_err());
    assert!(store.read_pinned("deploy", Some("../escape"), second).is_err());
}

#[test]
fn a_pin_without_a_kept_copy_reports_the_change() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::new(directory.path());
    approve(&store, SkillAction::Create, None, "Build.");
    let error = store.read_pinned("deploy", None, 0).unwrap_err();
    assert!(format!("{error:#}").starts_with(SKILL_CHANGED), "{error:#}");
    assert!(Store::new(tempfile::tempdir().unwrap().path()).read_pinned("deploy", None, 1).is_err());
}

#[tokio::test]
async fn pins_are_visible_only_inside_their_turn_scope() {
    assert!(current().is_none());
    let pins = Arc::new(TurnPins { revisions: [("deploy".to_owned(), 3)].into() });
    let seen = scope(Some(pins.clone()), async { current() }).await;
    assert_eq!(seen.as_deref(), Some(pins.as_ref()));
    assert!(scope(None, async { current() }).await.is_none());
    assert!(current().is_none());
}
