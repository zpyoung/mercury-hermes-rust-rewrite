//! Engine turns under a host-issued execution policy binding.
//!
//! The model is a loopback SSE fixture: the first request asks for the tool calls the
//! test names, later requests (carrying tool results) end the turn with text.

use axum::{Json, Router, extract::State, http::header, response::IntoResponse, routing::post};
use hermes_engine::{
    CancellationToken, Config, Event, Session, TurnControls,
    execution_policy::{BindingState, ExecutionPolicy, InventoryContext, PolicyBinding, resolve_inventory},
    settings::ProfileSettings,
};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tempfile::TempDir;

#[derive(Clone, Default)]
struct Model {
    calls: Arc<Vec<(String, Value)>>,
    requests: Arc<Mutex<Vec<Value>>>,
}

async fn respond(State(model): State<Model>, Json(request): Json<Value>) -> axum::response::Response {
    model.requests.lock().unwrap().push(request.clone());
    let last = request["messages"].as_array().and_then(|messages| messages.last()).cloned().unwrap_or_default();
    let delta = if last["role"] == "tool" {
        json!({"content":"done"})
    } else {
        let calls: Vec<_> = model.calls.iter().enumerate().map(|(index, (name, arguments))| json!({
            "index":index,"id":format!("call-{index}"),"function":{"name":name,"arguments":arguments.to_string()}
        })).collect();
        json!({"tool_calls":calls})
    };
    let finish = if last["role"] == "tool" { "stop" } else { "tool_calls" };
    let frame = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
    ([(header::CONTENT_TYPE, "text/event-stream")], format!("data: {frame}\n\ndata: [DONE]\n\n")).into_response()
}

struct Fixture {
    profile: TempDir,
    workspace: TempDir,
    model: Model,
    config: Config,
    _server: tokio::task::JoinHandle<()>,
}

impl Fixture {
    async fn start(approval_mode: &str, calls: Vec<(&str, Value)>) -> Self {
        let model = Model { calls: Arc::new(calls.into_iter().map(|(name, args)| (name.to_owned(), args)).collect()), ..Default::default() };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = Router::new().route("/v1/chat/completions", post(respond)).with_state(model.clone());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let profile = TempDir::new().unwrap();
        let mut changes = serde_json::Map::new();
        changes.insert("approval_mode".into(), json!(approval_mode));
        ProfileSettings::update(profile.path(), &changes).unwrap();
        let config = Config {
            kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None,
            base_url: format!("http://{address}/v1"), model: "policy-fixture".into(), api_key: String::new(),
        };
        Self { profile, workspace: TempDir::new().unwrap(), model, config, _server: server }
    }

    async fn bind(&self, tools: Value) -> PolicyBinding {
        let policy = ExecutionPolicy::parse(&json!({"version":1,"policy_id":"engine","revision":1,"actor":"host","role":"reviewer",
            "profile":"profile","session":"session","gateway_generation":1,"tools":tools})).unwrap();
        let inventory = resolve_inventory(self.profile.path(), None, &policy,
            InventoryContext { processes: false, native_enrolled: false }).await.unwrap();
        PolicyBinding::new(policy, inventory, self.profile.path(), None)
    }

    fn session(&self) -> Session {
        self.session_at("chat")
    }

    fn session_at(&self, conversation: &str) -> Session {
        Session::open_for_profile(&self.profile.path().join(conversation), Some(self.workspace.path()), self.profile.path()).unwrap()
    }

    fn requests(&self) -> Vec<Value> {
        self.model.requests.lock().unwrap().clone()
    }

    fn tool_results(&self) -> Vec<Value> {
        self.requests().iter().flat_map(|request| request["messages"].as_array().cloned().unwrap_or_default())
            .filter(|message| message["role"] == "tool")
            .map(|message| serde_json::from_str(message["content"].as_str().unwrap_or("null")).unwrap_or(Value::Null))
            .collect()
    }
}

fn controls(binding: &PolicyBinding) -> TurnControls {
    TurnControls { execution_policy: Some(binding.clone()), ..Default::default() }
}

fn write(path: &str) -> Value {
    json!({"path":path,"content":"effect"})
}

fn offered(request: &Value) -> Vec<String> {
    request["tools"].as_array().into_iter().flatten()
        .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned)).collect()
}

fn exists(root: &Path, name: &str) -> bool {
    root.join(name).exists()
}

#[tokio::test]
async fn a_bound_turn_offers_and_runs_only_granted_tools() {
    let fixture = Fixture::start("off", vec![("write_file", write("denied.txt")), ("get_current_time", json!({}))]).await;
    let binding = fixture.bind(json!([{"name":"get_current_time","source":"builtin"}])).await;
    let mut session = fixture.session();
    let (events, _receiver) = async_channel::unbounded();
    session.run_controlled_turn(fixture.config.clone(), Default::default(), "go".into(), vec![], events,
        CancellationToken::new(), controls(&binding)).await.unwrap();
    let requests = fixture.requests();
    assert_eq!(offered(&requests[0]), vec!["get_current_time"]);
    let results = fixture.tool_results();
    assert_eq!(results[0]["code"], "policy_denied", "{results:?}");
    assert!(!results[1].is_null() && results[1].get("code").is_none() && results[1].get("error").is_none(), "the granted clock ran: {results:?}");
    assert!(!exists(fixture.workspace.path(), "denied.txt"));
    assert_eq!(binding.state(), BindingState::Active);

    // The same session without a binding keeps the profile's full inventory.
    let mut unbound = fixture.session_at("unbound");
    let (events, _receiver) = async_channel::unbounded();
    unbound.run_controlled_turn(fixture.config.clone(), Default::default(), "again".into(), vec![], events,
        CancellationToken::new(), TurnControls::default()).await.unwrap();
    let last = fixture.requests().into_iter().rev().find(|request| request["messages"].as_array()
        .is_some_and(|messages| messages.last().is_some_and(|message| message["role"] == "user"))).unwrap();
    assert!(offered(&last).len() > 1 && offered(&last).contains(&"write_file".to_owned()));
}

#[tokio::test]
async fn a_changed_configuration_or_revoked_binding_stops_the_turn_before_the_model() {
    let fixture = Fixture::start("off", vec![("write_file", write("drift.txt"))]).await;
    let binding = fixture.bind(json!([{"name":"write_file","source":"builtin"}])).await;
    let mut changes = serde_json::Map::new();
    changes.insert("terminal_tools".into(), json!(false));
    ProfileSettings::update(fixture.profile.path(), &changes).unwrap();
    let mut session = fixture.session();
    let (events, _receiver) = async_channel::unbounded();
    let error = session.run_controlled_turn(fixture.config.clone(), Default::default(), "go".into(), vec![], events,
        CancellationToken::new(), controls(&binding)).await.unwrap_err();
    assert!(format!("{error:#}").contains("policy_invalidated"), "{error:#}");
    assert_eq!(binding.state(), BindingState::Invalidated("configuration_changed"));
    assert!(fixture.requests().is_empty() && !exists(fixture.workspace.path(), "drift.txt"));

    let revoked = fixture.bind(json!([{"name":"write_file","source":"builtin"}])).await;
    revoked.revoke();
    let (events, _receiver) = async_channel::unbounded();
    let error = session.run_controlled_turn(fixture.config.clone(), Default::default(), "go".into(), vec![], events,
        CancellationToken::new(), controls(&revoked)).await.unwrap_err();
    assert!(format!("{error:#}").contains("policy_revoked"), "{error:#}");
    assert!(fixture.requests().is_empty());
}

#[tokio::test]
async fn revocation_reaches_an_approved_call_and_the_calls_queued_behind_it() {
    let fixture = Fixture::start("manual", vec![("write_file", write("first.txt")), ("write_file", write("second.txt"))]).await;
    let binding = fixture.bind(json!([{"name":"write_file","source":"builtin"}])).await;
    let mut session = fixture.session();
    let (events, receiver) = async_channel::unbounded();
    let revoker = binding.clone();
    let approvals = tokio::spawn(async move {
        let mut asked = 0;
        while let Ok(event) = receiver.recv().await {
            if let Event::Approval { answer, .. } = event {
                asked += 1;
                revoker.revoke();
                let _ = answer.send(true).await;
            }
        }
        asked
    });
    let turn = session.run_controlled_turn(fixture.config.clone(), Default::default(), "go".into(), vec![], events,
        CancellationToken::new(), controls(&binding));
    tokio::time::timeout(Duration::from_secs(30), turn).await.expect("the turn hung").unwrap();
    drop(session);
    assert_eq!(approvals.await.unwrap(), 1, "the queued call must be refused without asking");
    assert!(!exists(fixture.workspace.path(), "first.txt"), "the approved call ran after revocation");
    assert!(!exists(fixture.workspace.path(), "second.txt"), "the queued call ran after revocation");
    let results = fixture.tool_results();
    assert_eq!(results.len(), 2, "{results:?}");
    assert_eq!(results[1]["code"], "policy_revoked", "{results:?}");
    assert!(results[0].get("error").is_some(), "the approved call reports no effect: {results:?}");
}
