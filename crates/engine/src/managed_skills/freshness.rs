//! Whether a pending review still applies to the skills it was proposed against.
//!
//! A review is stale once any skill it changes has moved off the revision it was based on, or a
//! skill it creates now exists. Approving a stale review is refused at the write boundary; these
//! reads let an operator see that before acting.
use super::{Library, Review, ReviewStatus, ReviewSummary, Store, load, validate_review_id};
use anyhow::{Context, Result};
use std::collections::BTreeMap;

fn current(library: &Library, review: &Review) -> BTreeMap<String, Option<u64>> {
    review
        .changes
        .iter()
        .map(|change| (change.name.clone(), library.skills.get(&change.name).map(|skill| skill.revision)))
        .collect()
}

fn stale(review: &Review, current: &BTreeMap<String, Option<u64>>) -> bool {
    review.changes.iter().any(|change| current.get(&change.name).copied().flatten() != change.base_revision)
}

impl Store {
    /// Pending reviews, each with whether a skill it changes has moved since it was proposed.
    pub fn pending_review_states(&self) -> Result<Vec<(ReviewSummary, bool)>> {
        let library = load(&self.root)?;
        Ok(library
            .reviews
            .values()
            .filter(|stored| stored.review.status == ReviewStatus::Pending)
            .map(|stored| {
                let review = &stored.review;
                (review.summary(), stale(review, &current(&library, review)))
            })
            .collect())
    }

    /// A review, whether it is stale, and the current revision of each skill it changes (`None`
    /// when the skill does not exist). A settled review is never stale.
    pub fn review_against_current(&self, id: &str) -> Result<(Review, bool, BTreeMap<String, Option<u64>>)> {
        validate_review_id(id)?;
        let library = load(&self.root)?;
        let review = library.reviews.get(id).map(|stored| stored.review.clone()).context("Managed skill review not found")?;
        let revisions = current(&library, &review);
        let is_stale = review.status == ReviewStatus::Pending && stale(&review, &revisions);
        Ok((review, is_stale, revisions))
    }
}

#[cfg(test)]
mod tests {
    use crate::managed_skills::{FileEdit, Operation, SkillAction, Store};

    fn put(body: &str) -> Vec<FileEdit> {
        vec![FileEdit::Put { path: "SKILL.md".into(), content: format!("---\nname: deploy\ndescription: Deploy\n---\n{body}\n") }]
    }

    #[test]
    fn a_review_turns_stale_when_its_target_moves_and_a_replacement_is_current() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::new(directory.path());
        let create = store.propose(vec![Operation { name: "deploy".into(), action: SkillAction::Create, expected_revision: None, files: put("One.") }]).unwrap();
        let racing = store.propose(vec![Operation { name: "deploy".into(), action: SkillAction::Create, expected_revision: None, files: put("Other.") }]).unwrap();
        assert_eq!(store.pending_review_states().unwrap().iter().map(|(_, stale)| *stale).collect::<Vec<_>>(), [false, false]);
        store.resolve(&create.id, &create.revision, true).unwrap();
        let (_, stale, current) = store.review_against_current(&racing.id).unwrap();
        assert!(stale);
        assert_eq!(current["deploy"], Some(1));

        let first = store.propose(vec![Operation { name: "deploy".into(), action: SkillAction::Edit, expected_revision: Some(1), files: put("Two.") }]).unwrap();
        let replacement = store.propose(vec![Operation { name: "deploy".into(), action: SkillAction::Edit, expected_revision: Some(1), files: put("Three.") }]).unwrap();
        let states: Vec<_> = store.pending_review_states().unwrap().into_iter().map(|(review, stale)| (review.id, stale)).collect();
        assert!(states.contains(&(first.id.clone(), false)) && states.contains(&(racing.id.clone(), true)));
        store.resolve(&replacement.id, &replacement.revision, true).unwrap();
        let (review, stale, current) = store.review_against_current(&first.id).unwrap();
        assert!(stale && review.changes[0].base_revision == Some(1) && current["deploy"] == Some(2));
        assert!(store.resolve(&first.id, &first.revision, true).is_err());
        let (_, settled_stale, _) = store.review_against_current(&replacement.id).unwrap();
        assert!(!settled_stale);
        assert!(store.review_against_current("missing").is_err());
        assert!(store.review_against_current("../bad").is_err());
    }
}
