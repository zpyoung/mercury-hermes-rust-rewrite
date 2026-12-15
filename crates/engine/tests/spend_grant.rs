//! Engine turns in hard-budget mode (`quirky-spend-grant-v1`) against a loopback Messages relay.
//!
//! Hard-budget mode is process-wide, so every test in this binary shares one relay fixture and
//! the process enforces it from the first test on. The relay records each request's headers and
//! body and answers on the Anthropic Messages wire, driven by markers in the newest message:
//! `[tool]` asks for one tool call, `[flaky]` fails a call's first attempt with a 503,
//! `[refuse]` answers with the relay's 403 spend refusal, `[overflow]` answers 413 until the
//! request carries a summary, and `delegate:` / `delegate-bg:` start a delegation.

use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use hermes_engine::{
    CancellationToken, Config, Event, Session, Status, TurnControls,
    settings::ProfileSettings,
    spend_grant::{self, Admission, Relay, SpendGrant, TurnGrant},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
    sync::{Arc, Mutex, OnceLock},
};
use tempfile::TempDir;

const RELAY_KEY: &str = "relay-fixture-key-not-a-provider-key";

#[derive(Clone, Debug)]
struct Seen {
    headers: BTreeMap<String, String>,
    body: Value,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

#[derive(Default)]
struct Ledger {
    seen: Mutex<Vec<Seen>>,
    attempted_calls: Mutex<HashSet<String>>,
}

struct Fixture {
    url: String,
    ledger: Arc<Ledger>,
}

/// The relay this process enforces, started once on its own runtime so it outlives each test's.
fn relay() -> &'static Fixture {
    static RELAY: OnceLock<Fixture> = OnceLock::new();
    RELAY.get_or_init(|| {
        let ledger = Arc::new(Ledger::default());
        let state = ledger.clone();
        let (ready, address) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                ready.send(listener.local_addr().unwrap()).unwrap();
                let router = Router::new().route("/v1/messages", post(messages)).with_state(state);
                axum::serve(listener, router).await.unwrap();
            });
        });
        let url = format!("http://{}/v1/messages", address.recv().unwrap());
        spend_grant::enforce(Relay::parse(&url).unwrap()).unwrap();
        Fixture { url, ledger }
    })
}

fn sse(blocks: &[Value], stop: &str) -> Response {
    let mut out = String::new();
    let mut push = |event: Value| {
        out.push_str(&format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()));
    };
    push(json!({"type":"message_start","message":{"id":"msg_fixture","type":"message","role":"assistant","content":[],
        "model":"claude-fixture","usage":{"input_tokens":1,"output_tokens":0}}}));
    for (index, block) in blocks.iter().enumerate() {
        if let Some(text) = block["text"].as_str() {
            push(json!({"type":"content_block_start","index":index,"content_block":{"type":"text","text":""}}));
            push(json!({"type":"content_block_delta","index":index,"delta":{"type":"text_delta","text":text}}));
        } else {
            push(json!({"type":"content_block_start","index":index,"content_block":{"type":"tool_use","id":block["id"],"name":block["name"],"input":{}}}));
            push(json!({"type":"content_block_delta","index":index,"delta":{"type":"input_json_delta","partial_json":block["input"].to_string()}}));
        }
        push(json!({"type":"content_block_stop","index":index}));
    }
    push(json!({"type":"message_delta","delta":{"stop_reason":stop},"usage":{"output_tokens":1}}));
    push(json!({"type":"message_stop"}));
    ([(header::CONTENT_TYPE, "text/event-stream")], out).into_response()
}

fn text(reply: &str) -> Response {
    sse(&[json!({"text":reply})], "end_turn")
}

fn tool(name: &str, input: Value) -> Response {
    sse(&[json!({"id":"toolu_fixture","name":name,"input":input})], "tool_use")
}

fn error(status: StatusCode, error: Value) -> Response {
    (status, Json(json!({"type":"error","error":error}))).into_response()
}

fn newest(body: &Value) -> Value {
    body["messages"].as_array().and_then(|messages| messages.last()).cloned().unwrap_or(Value::Null)
}

fn answers_a_tool(message: &Value) -> bool {
    message["content"].as_array().into_iter().flatten().any(|part| part["type"] == "tool_result")
}

fn directive<'a>(text: &'a str, marker: &str) -> Option<&'a str> {
    let start = text.find(marker)? + marker.len();
    Some(text[start..].split(['\\', '"', '\n']).next().unwrap_or_default().trim())
}

async fn messages(State(ledger): State<Arc<Ledger>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let headers: BTreeMap<_, _> = headers.iter()
        .map(|(name, value)| (name.as_str().to_owned(), value.to_str().unwrap_or_default().to_owned()))
        .collect();
    let call = headers.get("x-quirky-call-id").cloned().unwrap_or_default();
    ledger.seen.lock().unwrap().push(Seen { headers, body: body.clone() });
    let whole = body.to_string();
    if whole.contains("You compress the earlier part") {
        return text("SUMMARY-OF-EARLIER-TURNS");
    }
    let last = newest(&body);
    if answers_a_tool(&last) {
        return text("done");
    }
    let said = last["content"].to_string();
    if said.contains("[refuse]") {
        return error(StatusCode::FORBIDDEN, json!({"type":"permission_error","message":"This call has no spending grant.",
            "quirky_spend_refusal":"limit-reached"}));
    }
    if said.contains("[flaky]") && ledger.attempted_calls.lock().unwrap().insert(call) {
        return error(StatusCode::SERVICE_UNAVAILABLE, json!({"type":"overloaded_error","message":"busy"}));
    }
    if said.contains("[overflow]") && !whole.contains("SUMMARY-OF-EARLIER-TURNS") {
        return error(StatusCode::PAYLOAD_TOO_LARGE, json!({"type":"request_too_large","message":"too large"}));
    }
    if said.contains("You are a subagent") {
        return text("child answer");
    }
    for (marker, background) in [("delegate-bg:", true), ("delegate:", false)] {
        if let Some(goal) = directive(&said, marker) {
            return tool("delegate_task", json!({"action":"start","background":background,"tasks":[{"goal":goal}]}));
        }
    }
    if said.contains("[tool]") {
        return tool("get_current_time", json!({}));
    }
    text("OK")
}

struct Chat {
    profile: TempDir,
    workspace: TempDir,
    config: Config,
}

impl Chat {
    fn new() -> Self {
        Self::at(&relay().url)
    }

    fn at(url: &str) -> Self {
        Self::on(url, "claude-fixture")
    }

    /// A chat on its own model, so a context window learned from its overflow stays its own.
    fn on(url: &str, model: &str) -> Self {
        let profile = TempDir::new().unwrap();
        let mut changes = serde_json::Map::new();
        changes.insert("approval_mode".into(), json!("off"));
        ProfileSettings::update(profile.path(), &changes).unwrap();
        let config = Config {
            kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None,
            base_url: url.to_owned(), model: model.into(), api_key: RELAY_KEY.into(),
        };
        Self { profile, workspace: TempDir::new().unwrap(), config }
    }

    fn session(&self) -> Session {
        Session::open_for_profile(&self.profile.path().join("chat"), Some(self.workspace.path()), self.profile.path()).unwrap()
    }

    /// Run one turn and return its final status and every event it sent.
    async fn turn(&self, session: &mut Session, prompt: &str, grant: Option<TurnGrant>) -> (Status, Vec<Event>) {
        let (events, received) = async_channel::unbounded();
        let controls = TurnControls { spend_grant: grant, ..Default::default() };
        session.run_controlled_turn(self.config.clone(), Default::default(), prompt.into(), vec![], events,
            CancellationToken::new(), controls).await.unwrap();
        let mut sent = Vec::new();
        while let Ok(event) = received.try_recv() {
            sent.push(event);
        }
        (session.history().turns.last().unwrap().status.clone(), sent)
    }
}

fn grant(secret: &str, admission: &str) -> TurnGrant {
    TurnGrant::admitted(Admission::new(SpendGrant::parse(secret).unwrap(), "sess-fixture", admission,
        Relay::parse(&relay().url).unwrap()).unwrap())
}

fn seen_for(admission: &str) -> Vec<Seen> {
    relay().ledger.seen.lock().unwrap().iter()
        .filter(|seen| seen.header("x-quirky-admission") == Some(admission)).cloned().collect()
}

fn seen_saying(marker: &str) -> Vec<Seen> {
    relay().ledger.seen.lock().unwrap().iter()
        .filter(|seen| seen.body.to_string().contains(marker)).cloned().collect()
}

fn is_uuid_v4(value: &str) -> bool {
    let parts: Vec<_> = value.split('-').collect();
    parts.iter().map(|part| part.len()).collect::<Vec<_>>() == [8, 4, 4, 4, 12]
        && value.bytes().all(|byte| byte == b'-' || byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        && parts[2].starts_with('4')
        && parts[3].starts_with(['8', '9', 'a', 'b'])
}

/// No file under `root` holds `secret`.
fn absent_from_disk(root: &Path, secret: &str) {
    for entry in walk(root) {
        let bytes = std::fs::read(&entry).unwrap_or_default();
        assert!(!String::from_utf8_lossy(&bytes).contains(secret), "{} holds the grant", entry.display());
    }
}

fn walk(root: &Path) -> Vec<std::path::PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() { files.extend(walk(&path)); } else { files.push(path); }
    }
    files
}

#[tokio::test]
async fn a_granted_turn_names_its_admission_on_every_attempt_of_every_call() {
    let chat = Chat::new();
    let mut session = chat.session();
    let secret = "grant-attempts-Qm9ndXNHcmFudFRva2VuRm9yVGVzdHM";
    let (status, events) = chat.turn(&mut session, "[flaky] [tool] what time is it", Some(grant(secret, "adm-attempts"))).await;
    assert_eq!(status, Status::Complete);
    let seen = seen_for("adm-attempts");
    // the first call's 503 attempt, its retry, then the call that reads the tool result
    assert_eq!(seen.len(), 3, "{seen:#?}");
    for request in &seen {
        assert_eq!(request.header("x-quirky-spend-grant"), Some(secret));
        assert_eq!(request.header("x-quirky-session"), Some("sess-fixture"));
        assert_eq!(request.header("x-quirky-call-kind"), Some("turn"));
        assert_eq!(request.header("x-quirky-parent-call"), None);
        assert_eq!(request.header("x-api-key"), Some(RELAY_KEY));
        assert!(is_uuid_v4(request.header("x-quirky-call-id").unwrap()), "{request:?}");
        assert!(is_uuid_v4(request.header("x-quirky-attempt-id").unwrap()), "{request:?}");
        assert!(!request.body.to_string().contains(secret), "the grant reached the request body");
    }
    let calls: Vec<_> = seen.iter().map(|request| request.header("x-quirky-call-id").unwrap()).collect();
    assert_eq!(calls[0], calls[1], "a transport retry is the same logical call");
    assert_ne!(calls[1], calls[2], "the tool round is a new call");
    let attempts: HashSet<_> = seen.iter().map(|request| request.header("x-quirky-attempt-id").unwrap()).collect();
    assert_eq!(attempts.len(), 3, "every attempt has its own ID");
    assert!(!calls.iter().any(|call| attempts.contains(call)));
    assert!(!format!("{events:?}").contains(secret), "an event carried the grant");
    absent_from_disk(chat.profile.path(), secret);
}

#[tokio::test]
async fn a_relay_refusal_ends_the_turn_without_a_retry() {
    let chat = Chat::new();
    let mut session = chat.session();
    let (status, _) = chat.turn(&mut session, "[refuse] spend it all", Some(grant("grant-refused-0123456789", "adm-refused"))).await;
    let Status::Failed(reason) = status else { panic!("a refused call completed: {status:?}") };
    assert!(reason.contains("spend_refused: limit-reached"), "{reason}");
    assert_eq!(seen_for("adm-refused").len(), 1, "a refusal is neither retried nor sent elsewhere");
}

#[tokio::test]
async fn ungranted_model_requests_are_refused_before_they_are_sent() {
    let chat = Chat::new();
    let mut session = chat.session();
    let (status, _) = chat.turn(&mut session, "ungranted-turn-marker", None).await;
    let Status::Failed(reason) = status else { panic!("an ungranted turn ran: {status:?}") };
    assert!(reason.contains("spend_grant_required"), "{reason}");
    let oneshot = hermes_engine::oneshot(chat.config.clone(), "Title this chat", "ungranted-oneshot-marker").await;
    assert!(format!("{:#}", oneshot.unwrap_err()).contains("spend_grant_required"));
    assert!(seen_saying("ungranted-turn-marker").is_empty() && seen_saying("ungranted-oneshot-marker").is_empty(),
        "an ungranted request reached the relay");
}

#[tokio::test]
async fn a_granted_turn_cannot_reach_another_provider_or_wrong_wire() {
    let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = other.local_addr().unwrap();
    let posted = Arc::new(Mutex::new(0usize));
    let counter = posted.clone();
    let server = tokio::spawn(async move {
        let router = Router::new()
            .route("/v1/messages", post({
                let counter = counter.clone();
                move || {
                    *counter.lock().unwrap() += 1;
                    async { text("unmetered") }
                }
            }))
            .route("/v1/chat/completions", post({
                let counter = counter.clone();
                move || {
                    *counter.lock().unwrap() += 1;
                    async { text("unmetered") }
                }
            }))
            .route("/v1/responses", post(move || {
                *counter.lock().unwrap() += 1;
                async { text("unmetered") }
            }));
        axum::serve(other, router).await.unwrap();
    });
    for url in [
        format!("http://{address}/v1/messages"),
        relay().url.replace("/v1/messages", "/v1/chat/completions"),
        relay().url.replace("/v1/messages", "/v1/responses"),
    ] {
        let direct = Chat::at(&url);
        let mut session = direct.session();
        let (status, _) = direct.turn(&mut session, "direct-provider", Some(grant("grant-direct-0123456789", "adm-direct"))).await;
        let Status::Failed(reason) = status else { panic!("{url}: a granted turn reached another provider: {status:?}") };
        assert!(reason.contains("spend_route_refused"), "{url}: {reason}");
    }
    assert_eq!(*posted.lock().unwrap(), 0, "the other provider received a model request");
    server.abort();
}

#[tokio::test]
async fn delegated_children_bill_the_admission_under_the_call_that_started_them() {
    let chat = Chat::new();
    let mut session = chat.session();
    let (status, _) = chat.turn(&mut session, "delegate: child-goal-alpha", Some(grant("grant-delegation-0123456789", "adm-delegation"))).await;
    assert_eq!(status, Status::Complete);
    let seen = seen_for("adm-delegation");
    let kinds: Vec<_> = seen.iter().map(|request| request.header("x-quirky-call-kind").unwrap()).collect();
    assert_eq!(kinds, ["turn", "delegate", "turn"], "{seen:#?}");
    let parent = seen[0].header("x-quirky-call-id").unwrap();
    assert_eq!(seen[1].header("x-quirky-parent-call"), Some(parent), "the child names the call that delegated");
    assert_eq!(seen[1].header("x-quirky-spend-grant"), Some("grant-delegation-0123456789"));
    assert_ne!(seen[1].header("x-quirky-call-id"), Some(parent));
    assert_eq!(seen[2].header("x-quirky-parent-call"), None);
}

#[tokio::test]
async fn background_children_may_not_outlive_their_admission() {
    let chat = Chat::new();
    let mut session = chat.session();
    let (status, _) = chat.turn(&mut session, "delegate-bg: child-goal-background", Some(grant("grant-background-0123456789", "adm-background"))).await;
    assert_eq!(status, Status::Complete);
    let seen = seen_for("adm-background");
    assert_eq!(seen.iter().map(|request| request.header("x-quirky-call-kind").unwrap()).collect::<Vec<_>>(), ["turn", "turn"]);
    assert!(seen[1].body.to_string().contains("Background delegation is unavailable under a spending grant"), "{:?}", seen[1].body);
}

#[tokio::test]
async fn concurrent_admissions_keep_their_own_grants() {
    let (first, second) = (Chat::new(), Chat::new());
    let (mut one, mut two) = (first.session(), second.session());
    let (a, b) = tokio::join!(
        first.turn(&mut one, "[tool] first admission", Some(grant("grant-concurrent-first-0123", "adm-concurrent-first"))),
        second.turn(&mut two, "[tool] second admission", Some(grant("grant-concurrent-second-0123", "adm-concurrent-second"))),
    );
    assert_eq!((a.0, b.0), (Status::Complete, Status::Complete));
    for (admission, secret) in [("adm-concurrent-first", "grant-concurrent-first-0123"), ("adm-concurrent-second", "grant-concurrent-second-0123")] {
        let seen = seen_for(admission);
        assert_eq!(seen.len(), 2, "{admission}: {seen:#?}");
        assert!(seen.iter().all(|request| request.header("x-quirky-spend-grant") == Some(secret)));
    }
    let first_calls: HashSet<_> = seen_for("adm-concurrent-first").iter().map(|r| r.header("x-quirky-call-id").unwrap().to_owned()).collect();
    assert!(seen_for("adm-concurrent-second").iter().all(|r| !first_calls.contains(r.header("x-quirky-call-id").unwrap())));
}

#[tokio::test]
async fn compaction_inside_a_turn_is_billed_as_compaction() {
    let chat = Chat::on(&relay().url, "claude-compaction-fixture");
    let mut session = chat.session();
    let earlier = "earlier context ".repeat(500);
    for (index, admission) in ["adm-compaction-1", "adm-compaction-2", "adm-compaction-3"].iter().enumerate() {
        let (status, _) = chat.turn(&mut session, &format!("turn {index}: {earlier}"), Some(grant("grant-compaction-0123456789", admission))).await;
        assert_eq!(status, Status::Complete);
    }
    let (status, _) = chat.turn(&mut session, "[overflow] continue", Some(grant("grant-compaction-0123456789", "adm-compaction-4"))).await;
    assert_eq!(status, Status::Complete);
    let seen = seen_for("adm-compaction-4");
    let compactions: Vec<_> = seen.iter().filter(|request| request.header("x-quirky-call-kind") == Some("compaction")).collect();
    assert!(!compactions.is_empty(), "{seen:#?}");
    assert!(compactions.iter().all(|request| request.header("x-quirky-parent-call").is_none()
        && request.header("x-quirky-spend-grant") == Some("grant-compaction-0123456789")));
    let turns: Vec<_> = seen.iter().filter(|request| request.header("x-quirky-call-kind") == Some("turn"))
        .map(|request| request.header("x-quirky-call-id").unwrap()).collect();
    assert!(turns.len() >= 2 && turns.first() != turns.last(), "the request sent again after compaction is a new call: {turns:?}");
}

#[test]
fn the_process_cannot_move_to_another_relay() {
    let fixture = relay();
    assert!(spend_grant::hard_budget());
    spend_grant::enforce(Relay::parse(&fixture.url).unwrap()).unwrap();
    let error = spend_grant::enforce(Relay::parse("http://127.0.0.1:9/v1/messages").unwrap()).unwrap_err();
    assert!(format!("{error:#}").contains("already enforces another spend relay"));
}
