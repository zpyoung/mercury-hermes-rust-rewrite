//! Whether a pending review still applies to the skills it was proposed against.
//!
//! A review is stale once any skill it changes has moved off the revision it was based on, or a
//! skill it creates now exists. Approving a stale review is refused at the write boundary; these
//! reads let an operator see that before acting.
use super::{Library, Review, ReviewStatus, ReviewSummary, Store, provenance, validate_review_id};
use anyhow::{Context, Result};
use serde::Serialize;
use std::collections::BTreeMap;

/// A review's state against the current library, and where it came from.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ReviewState {
    /// A skill the review changes has moved off its base revision, or a skill it creates exists.
    pub stale: bool,
    /// `agent_authored`, `user_taught`, `refined`, `consolidation`, `imported`, `operator` or
    /// `unknown`.
    pub origin: String,
    /// The conversation that proposed it, if any.
    pub session_id: Option<String>,
}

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
    /// Pending reviews, each with its state against the current library and its source.
    pub fn pending_review_states(&self) -> Result<Vec<(ReviewSummary, ReviewState)>> {
        self.read_library(|library, db| {
            library
                .reviews
                .values()
                .filter(|stored| stored.review.status == ReviewStatus::Pending)
                .map(|stored| {
                    let review = &stored.review;
                    let (origin, session_id) = provenance::pending_source(db, &review.id)?;
                    let state = ReviewState { stale: stale(review, &current(library, review)), origin, session_id };
                    Ok((review.summary(), state))
                })
                .collect()
        })
    }

    /// A review, its state, and the current revision of each skill it changes (`None` when the
    /// skill does not exist). A settled review is never stale, and its source is no longer kept.
    pub fn review_against_current(&self, id: &str) -> Result<(Review, ReviewState, BTreeMap<String, Option<u64>>)> {
        validate_review_id(id)?;
        self.read_library(|library, db| {
            let review = library.reviews.get(id).map(|stored| stored.review.clone()).context("Managed skill review not found")?;
            let revisions = current(library, &review);
            let pending = review.status == ReviewStatus::Pending;
            let (origin, session_id) = if pending { provenance::pending_source(db, id)? } else { ("settled".into(), None) };
            let state = ReviewState { stale: pending && stale(&review, &revisions), origin, session_id };
            Ok((review, state, revisions))
        })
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
        let states = store.pending_review_states().unwrap();
        assert_eq!(states.iter().map(|(_, state)| state.stale).collect::<Vec<_>>(), [false, false]);
        assert!(states.iter().all(|(_, state)| state.origin == "operator" && state.session_id.is_none()));
        store.resolve(&create.id, &create.revision, true).unwrap();
        let (_, state, current) = store.review_against_current(&racing.id).unwrap();
        assert!(state.stale);
        assert_eq!(current["deploy"], Some(1));

        let first = store.propose(vec![Operation { name: "deploy".into(), action: SkillAction::Edit, expected_revision: Some(1), files: put("Two.") }]).unwrap();
        let replacement = store.propose(vec![Operation { name: "deploy".into(), action: SkillAction::Edit, expected_revision: Some(1), files: put("Three.") }]).unwrap();
        let states: Vec<_> = store.pending_review_states().unwrap().into_iter().map(|(review, state)| (review.id, state.stale)).collect();
        assert!(states.contains(&(first.id.clone(), false)) && states.contains(&(racing.id.clone(), true)));
        store.resolve(&replacement.id, &replacement.revision, true).unwrap();
        let (review, state, current) = store.review_against_current(&first.id).unwrap();
        assert!(state.stale && review.changes[0].base_revision == Some(1) && current["deploy"] == Some(2));
        assert!(store.resolve(&first.id, &first.revision, true).is_err());
        let (_, settled, _) = store.review_against_current(&replacement.id).unwrap();
        assert_eq!(settled, super::ReviewState { stale: false, origin: "settled".into(), session_id: None });
        let source = crate::managed_skills::ProposalSource {
            origin: crate::managed_skills::ProposalOrigin::Refined, session_id: Some("chat-7".into()),
        };
        let refined = store.propose_from(vec![Operation { name: "deploy".into(), action: SkillAction::Edit, expected_revision: Some(2), files: put("Four.") }], source).unwrap();
        let (_, state, _) = store.review_against_current(&refined.id).unwrap();
        assert_eq!((state.origin.as_str(), state.session_id.as_deref(), state.stale), ("refined", Some("chat-7"), false));
        assert!(store.pending_review_states().unwrap().iter().any(|(review, state)| review.id == refined.id && state.origin == "refined"));
        assert_eq!(super::provenance::pending_source(None, "x").unwrap(), ("unknown".to_owned(), None));
        assert!(store.review_against_current("missing").is_err());
        assert!(store.review_against_current("../bad").is_err());
    }
}
