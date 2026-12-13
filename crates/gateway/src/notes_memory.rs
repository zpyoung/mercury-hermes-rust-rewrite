//! Private management of the profile's notes: list, add, correct, forget and export.
//!
//! Only the private profile client reaches these methods. A project scope must name a project in
//! this profile's own catalog, so it always comes from the host's binding.
use super::*;
use hermes_engine::memory::{Notes, NotesRefusal, NotesTarget};

/// Copies that forgetting a note does not reach, reported with every forget.
const RETAINED: &[&str] = &["session_transcripts", "session_exports", "session_search_index", "native_profile_backups"];

pub(super) const METHODS: &[&str] = &[
    "memory.notes.add", "memory.notes.correct", "memory.notes.export", "memory.notes.forget", "memory.notes.list",
];

fn notes_error(error: anyhow::Error) -> RpcError {
    match error.downcast_ref::<NotesRefusal>() {
        Some(refusal) => RpcError::new(4001, refusal.reason(), refusal.to_string()),
        None => RpcError::internal(error),
    }
}

fn target(library: &Library, params: &Value) -> Result<NotesTarget, RpcError> {
    let target = NotesTarget::parse(required_string(params, "target")?, optional_string(params, "project_id")?)
        .map_err(|error| RpcError::invalid(error.to_string()))?;
    if let Some(id) = target.project_id()
        && !library.projects().map_err(RpcError::internal)?.iter().any(|project| project.id == id)
    {
        return Err(RpcError::new(4004, "project_not_found", "This profile has no such project"));
    }
    Ok(target)
}

fn scope(target: &NotesTarget, notes: &Notes) -> Result<Value, RpcError> {
    let listing = notes.list(target).map_err(notes_error)?;
    Ok(json!({"target":target.name(), "project_id":target.project_id(), "revision":listing.revision, "entries":listing.entries}))
}

fn revision(params: &Value) -> Result<u64, RpcError> {
    params["expected_revision"].as_u64().ok_or_else(|| RpcError::invalid("expected_revision must be the scope's listed revision"))
}

/// The scopes an export names. Every scope of the profile needs an explicit `all: true`.
fn export_targets(library: &Library, params: &Value) -> Result<Vec<NotesTarget>, RpcError> {
    match (params.get("scopes"), params.get("all")) {
        (Some(Value::Array(scopes)), None) if !scopes.is_empty() => scopes.iter().map(|scope| target(library, scope)).collect(),
        (None, Some(Value::Bool(true))) => {
            let mut targets = vec![NotesTarget::Memory, NotesTarget::User];
            for project in library.projects().map_err(RpcError::internal)? {
                targets.extend(NotesTarget::parse("project", Some(&project.id)).ok());
            }
            Ok(targets)
        }
        _ => Err(RpcError::invalid("Name the scopes to export, or pass all: true to export every scope")),
    }
}

fn run(library: &Library, method: &str, params: &Value) -> RpcResult {
    let notes = Notes::new(library.root());
    match method {
        "memory.notes.list" => scope(&target(library, params)?, &notes),
        "memory.notes.add" => {
            let (entry, revision) = notes.add(&target(library, params)?, required_string(params, "text")?).map_err(notes_error)?;
            Ok(json!({"entry":entry, "revision":revision}))
        }
        "memory.notes.correct" => {
            let target = target(library, params)?;
            let replaced = required_string(params, "entry_id")?;
            let (entry, revision) = notes
                .correct(&target, replaced, revision(params)?, required_string(params, "text")?)
                .map_err(notes_error)?;
            Ok(json!({"entry":entry, "replaced":replaced, "revision":revision}))
        }
        "memory.notes.forget" => {
            let target = target(library, params)?;
            let forgotten = notes.forget(&target, required_string(params, "entry_id")?, revision(params)?).map_err(notes_error)?;
            let mut result = serde_json::to_value(forgotten).map_err(RpcError::internal)?;
            result["retained"] = json!(RETAINED);
            Ok(result)
        }
        "memory.notes.export" => {
            let scopes = export_targets(library, params)?
                .iter()
                .map(|target| scope(target, &notes))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(json!({"format":"mercury-notes-v1", "scopes":scopes}))
        }
        _ => Err(RpcError::new(-32601, "method_not_found", "Unknown notes method")),
    }
}

impl Shared {
    pub(super) async fn notes_memory(&self, method: &str, params: &Value) -> RpcResult {
        let library = self.library.clone();
        let method = method.to_owned();
        let params = params.clone();
        tokio::task::spawn_blocking(move || run(&library, &method, &params)).await.map_err(RpcError::internal)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn library() -> (tempfile::TempDir, Library) {
        let directory = tempfile::tempdir().unwrap();
        let library = Library::open(directory.path().to_owned()).unwrap();
        (directory, library)
    }

    fn reason(error: RpcError) -> String {
        error.data["reason"].as_str().unwrap_or_default().to_owned()
    }

    #[test]
    fn host_notes_round_trip_with_attribution_and_project_scope_from_the_catalog() {
        let (directory, library) = library();
        let workspace = tempfile::tempdir().unwrap();
        let project = library.create_project(workspace.path(), Some("Site"), false).unwrap();
        let added = run(&library, "memory.notes.add", &json!({"target":"user","text":"Prefers teal"})).unwrap();
        assert_eq!(added["entry"]["origin"], "host");
        let id = added["entry"]["id"].as_str().unwrap().to_owned();
        run(&library, "memory.notes.add", &json!({"target":"project","project_id":project.id,"text":"Deploys on Fridays"})).unwrap();

        let reopened = Library::open(directory.path().to_owned()).unwrap();
        let listed = run(&reopened, "memory.notes.list", &json!({"target":"user"})).unwrap();
        assert_eq!(listed["entries"][0]["text"], "Prefers teal");
        assert_eq!(listed["project_id"], Value::Null);
        assert_eq!(listed["revision"], 1);
        assert!(run(&reopened, "memory.notes.correct", &json!({"target":"user","entry_id":id,"text":"Prefers navy"})).is_err());
        let corrected = run(&reopened, "memory.notes.correct",
            &json!({"target":"user","entry_id":id,"expected_revision":1,"text":"Prefers navy"})).unwrap();
        assert_eq!((corrected["entry"]["text"].clone(), corrected["replaced"].clone()), (json!("Prefers navy"), json!(id)));
        assert_eq!(corrected["revision"], 2);
        let stale = run(&reopened, "memory.notes.correct",
            &json!({"target":"user","entry_id":id,"expected_revision":2,"text":"Prefers red"})).unwrap_err();
        assert_eq!(reason(stale), "stale_note");

        assert!(run(&reopened, "memory.notes.export", &json!({})).is_err(), "a full export is explicit");
        assert!(run(&reopened, "memory.notes.export", &json!({"all":false})).is_err());
        assert!(run(&reopened, "memory.notes.export", &json!({"all":true,"scopes":[{"target":"user"}]})).is_err());
        let user = run(&reopened, "memory.notes.export", &json!({"scopes":[{"target":"user"}]})).unwrap();
        assert_eq!(user["scopes"].as_array().unwrap().len(), 1);
        assert_eq!(user["scopes"][0]["entries"][0]["text"], "Prefers navy");
        let export = run(&reopened, "memory.notes.export", &json!({"all":true})).unwrap();
        assert_eq!(export["format"], "mercury-notes-v1");
        let scopes = export["scopes"].as_array().unwrap();
        assert_eq!(scopes.len(), 3);
        assert_eq!(scopes[2]["project_id"], json!(project.id));
        assert_eq!(scopes[2]["entries"][0]["text"], "Deploys on Fridays");

        let navy = corrected["entry"]["id"].clone();
        let forgotten = run(&reopened, "memory.notes.forget", &json!({"target":"user","entry_id":navy,"expected_revision":2})).unwrap();
        assert_eq!(forgotten, json!({"forgotten":true,"backups_removed":0,"revision":3,
            "retained":["session_transcripts","session_exports","session_search_index","native_profile_backups"]}));
        assert_eq!(run(&reopened, "memory.notes.list", &json!({"target":"user"})).unwrap()["entries"], json!([]));
        let again = json!({"target":"user","entry_id":navy,"expected_revision":3});
        assert_eq!(reason(run(&reopened, "memory.notes.forget", &again).unwrap_err()), "stale_note");
        assert!(run(&reopened, "memory.notes.forget", &json!({"target":"user","entry_id":navy})).is_err());
        assert_eq!(run(&reopened, "memory.notes.export", &json!({"all":true})).unwrap()["scopes"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn a_project_outside_the_catalog_or_a_bad_target_is_refused() {
        let (_directory, library) = library();
        let missing = run(&library, "memory.notes.list", &json!({"target":"project","project_id":"project-1"})).unwrap_err();
        assert_eq!(reason(missing), "project_not_found");
        for params in [json!({"target":"project"}), json!({"target":"memory","project_id":"p"}), json!({"target":"other"}),
            json!({"target":"project","project_id":"../escape"}), json!({})] {
            assert!(run(&library, "memory.notes.list", &params).is_err(), "{params}");
        }
        let secret = run(&library, "memory.notes.add", &json!({"target":"memory","text":"api_key=sk-live-abcdefghijklmnopqrstuvwxyz0123"})).unwrap_err();
        assert_eq!(reason(secret), "invalid_note");
        assert!(run(&library, "memory.notes.unknown", &json!({})).is_err());
        let export = run(&library, "memory.notes.export", &json!({"all":true})).unwrap();
        assert_eq!(export["scopes"].as_array().unwrap().len(), 2);
        assert!(run(&library, "memory.notes.export", &json!({"scopes":[]})).is_err());
        let outside = json!({"scopes":[{"target":"project","project_id":"project-1"}]});
        assert_eq!(reason(run(&library, "memory.notes.export", &outside).unwrap_err()), "project_not_found");
    }
}
