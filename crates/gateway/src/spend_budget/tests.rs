//! Hard-budget admission in a standard test build that decides its budget as a managed build does.
//! The relay is a loopback Messages fixture; a granted prompt containing `[hold]` waits until released.
use super::*;
use axum::extract::State;
use tempfile::TempDir;
use tokio::time::timeout;

/// The shared wire contract, copied verbatim from Quirky (`src/main/mercury/__fixtures__/spend-grant-v1.json`).
const FIXTURE: &str = include_str!("../../tests/fixtures/quirky-spend-grant-v1.json");
const ROUTE_TOKEN: &str = "route-token-fixture-0123456789abcdef";
const FIRST: &str = "Qm9ndXNHcmFudFRva2VuRm9yVGVzdHNPbmx5MDAwMDA";
const SECOND: &str = "U2Vjb25kR3JhbnRUb2tlbkZvclRlc3RzT25seTAwMDA";

fn fixture() -> Value {
    serde_json::from_str(FIXTURE).unwrap()
}

#[derive(Clone, Default)]
struct RelayFixture {
    seen: Arc<StdMutex<Vec<(BTreeMap<String, String>, Value)>>>,
    held: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

impl RelayFixture {
    fn for_admission(&self, admission: &str) -> Vec<BTreeMap<String, String>> {
        lock(&self.seen).iter().map(|(headers, _)| headers.clone())
            .filter(|headers| headers.get("x-quirky-admission").map(String::as_str) == Some(admission)).collect()
    }

    fn count(&self) -> usize {
        lock(&self.seen).len()
    }
}

fn messages_reply(text: &str) -> Response {
    let events = [
        json!({"type":"message_start","message":{"id":"msg","type":"message","role":"assistant","content":[],"model":"claude-fixture","usage":{"input_tokens":1,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}),
        json!({"type":"message_stop"}),
    ];
    let body: String = events.iter().map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap())).collect();
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

fn chat_reply(text: &str) -> Response {
    let body = format!(
        "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
        json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2}}),
        json!({"choices":[]}),
    );
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

fn responses_reply(text: &str) -> Response {
    let body = format!(
        "data: {}\n\ndata: {}\n\n",
        json!({"type":"response.output_text.delta","delta":text}),
        json!({"type":"response.completed","response":{"usage":{"input_tokens":4,"output_tokens":2},"output":[]}}),
    );
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

async fn relay(State(fixture): State<RelayFixture>, uri: axum::http::Uri, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let granted = headers.contains_key("x-quirky-spend-grant");
    let headers = headers.iter()
        .map(|(name, value)| (name.as_str().to_owned(), value.to_str().unwrap_or_default().to_owned()))
        .collect();
    let newest = body["messages"].as_array().and_then(|messages| messages.last()).map(|message| message["content"].to_string())
        .or_else(|| body["input"].as_array().and_then(|input| input.last()).map(|item| item["content"].to_string()));
    let hold = granted && newest.is_some_and(|content| content.contains("[hold]"));
    lock(&fixture.seen).push((headers, body));
    if hold {
        fixture.held.notify_one();
        fixture.release.notified().await;
    }
    if uri.path().ends_with("/v1/chat/completions") {
        chat_reply("Relayed chat.")
    } else if uri.path().ends_with("/v1/responses") {
        responses_reply("Relayed responses.")
    } else {
        messages_reply("Relayed.")
    }
}

async fn start_relay_on(suffix: &str) -> (String, RelayFixture, JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let route = format!("/r/0123456789abcdef0123456789abcdef{suffix}");
    let url = format!("http://{}{route}", listener.local_addr().unwrap());
    let fixture = RelayFixture::default();
    let router = Router::new().route(&route, post(relay)).with_state(fixture.clone());
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (url, fixture, server)
}

async fn start_relay() -> (String, RelayFixture, JoinHandle<()>) {
    start_relay_on("/v1/messages").await
}

async fn start_gateway(home: &Path, relay: &str, managed: bool, hard: bool) -> RunningGateway {
    let provider = Config {
        kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None,
        base_url: relay.to_owned(), model: "claude-fixture".into(), api_key: ROUTE_TOKEN.into(),
    };
    let mut config = GatewayConfig::new(home, provider);
    config.spend_budget_for_tests = managed;
    config.spend_relay = hard.then(|| relay.to_owned());
    Gateway::start(config).await.unwrap()
}

fn peer(local_native: bool) -> (Peer, Arc<socket_events::SocketEvents>) {
    let events = Arc::<socket_events::SocketEvents>::default();
    let peer = Peer {
        id: new_id(), events: events.clone(), stop: CancellationToken::new(), canonical: true, local_native,
        verified_identity: None, member: None, provider_admin: true, principal: None, allow_unattached: false,
    };
    (peer, events)
}

async fn call(shared: &Arc<Shared>, peer: &Peer, method: &str, params: Value) -> Value {
    shared.dispatch(method, &params, peer).await.unwrap_or_else(|error| panic!("{method}: {}", error.message))
}

async fn refused(shared: &Arc<Shared>, peer: &Peer, method: &str, params: Value) -> (i64, String) {
    let error = shared.dispatch(method, &params, peer).await.err().unwrap_or_else(|| panic!("{method} {params} was accepted"));
    (error.code, error.data["reason"].as_str().unwrap_or_default().to_owned())
}

async fn session(shared: &Arc<Shared>, peer: &Peer) -> String {
    call(shared, peer, "session.create", json!({"source":"gui"})).await["session_id"].as_str().unwrap().to_owned()
}

async fn completed(events: &socket_events::SocketEvents) -> Value {
    timeout(Duration::from_secs(25), async {
        loop {
            let frame: Value = serde_json::from_str(&events.next().await).unwrap();
            if frame["params"]["type"] == "message.complete" {
                return frame["params"]["payload"].clone();
            }
        }
    }).await.expect("the turn did not complete")
}

fn submit(sid: &str, id: &str, text: &str, grant: Option<&str>) -> Value {
    json!({"session_id":sid,"submission_id":id,"text":text,"spend_grant":grant})
}

#[test]
fn only_a_managed_build_has_a_budget_and_hard_mode_needs_the_provider_to_be_the_relay() {
    for relay_url in [
        "http://127.0.0.1:4100/r/0123/v1/messages",
        "http://127.0.0.1:4100/r/0123/v1/chat/completions",
        "http://127.0.0.1:4100/r/0123/v1/responses",
    ] {
        assert!(launch(false, Some(relay_url), relay_url).unwrap().is_none(), "a standard build ignores the relay");
        assert!(launch(false, Some("not a relay"), relay_url).unwrap().is_none());
        let hard = launch(true, Some(relay_url), &format!(" {relay_url} ")).unwrap().unwrap();
        assert_eq!(hard.hard().map(Relay::as_str), Some(relay_url));
    }
    const RELAY: &str = "http://127.0.0.1:4100/r/0123/v1/messages";
    let off = launch(true, None, "https://api.anthropic.com/v1/messages").unwrap().unwrap();
    assert!(off.hard().is_none());
    for bad_relay in [
        "https://127.0.0.1:4100/v1/messages",
        "http://127.0.0.1:4100/r/0123/messages",
        "http://127.0.0.1:4100/r/0123/chat/completions",
        "http://127.0.0.1:4100/r/0123/responses",
        "http://127.0.0.1:4100/r/0123/v1/responses/",
    ] {
        let invalid = launch(true, Some(bad_relay), bad_relay).err().unwrap();
        assert!(format!("{invalid:#}").contains("QUIRKY_SPEND_RELAY is not a valid spend relay"), "{bad_relay}: {invalid:#}");
    }
    for provider in [
        "http://127.0.0.1:4101/r/0123/v1/messages",
        "http://127.0.0.1:4100/r/0123/v1/chat/completions",
        "http://127.0.0.1:4100/r/0123/v1/responses",
        "http://127.0.0.1:4100/r/0123/v1/messages/",
        "https://api.anthropic.com/v1/messages",
    ] {
        let elsewhere = launch(true, Some(RELAY), provider).err().unwrap();
        assert!(format!("{elsewhere:#}").contains("must equal the provider base URL"), "{provider}: {elsewhere:#}");
    }
}

#[test]
fn the_budget_member_is_the_one_the_fixture_describes() {
    let mut expected = fixture()["describe"]["budget"].clone();
    expected.as_object_mut().unwrap().remove("mode_values");
    let hard = launch(true, Some("http://127.0.0.1:4100/v1/messages"), "http://127.0.0.1:4100/v1/messages").unwrap().unwrap();
    assert_eq!(hard.description(), expected);
    expected["mode"] = json!("off");
    assert_eq!(launch(true, None, "").unwrap().unwrap().description(), expected);
    assert_eq!(fixture()["contract"], grant::EXTENSION);
    let headers: Vec<_> = fixture()["request_headers"].as_object().unwrap().keys().cloned().collect();
    let mut sent = vec![grant::GRANT_HEADER, grant::SESSION_HEADER, grant::ADMISSION_HEADER, grant::CALL_HEADER,
        grant::ATTEMPT_HEADER, grant::KIND_HEADER, grant::PARENT_HEADER];
    sent.sort_unstable();
    let mut listed = headers.clone();
    listed.sort_unstable();
    assert_eq!(listed, sent);
}

#[test]
fn a_bound_grant_is_kept_for_its_admission_and_never_rebound() {
    let budget = launch(true, Some("http://127.0.0.1:4100/v1/messages"), "http://127.0.0.1:4100/v1/messages").unwrap().unwrap();
    let first = SpendGrant::parse(FIRST).unwrap();
    let second = SpendGrant::parse(SECOND).unwrap();
    assert_eq!(budget.turn_grant("sess", "adm-1").unwrap_err(), "spend_grant_required", "nothing is bound after a restart");
    budget.bind("adm-1", first.clone());
    assert!(budget.turn_grant("sess", "adm-1").unwrap().is_some());
    assert_eq!(budget.turn_grant("se ss", "adm-1").unwrap_err(), "spend_attribution_invalid");
    assert!(budget.check_retry("adm-1", Some(&first)).is_ok());
    assert!(budget.check_retry("adm-1", None).is_ok(), "a retry without a grant only reconciles");
    for (receipt, presented) in [("adm-1", &second), ("adm-unbound", &first)] {
        let error = budget.check_retry(receipt, Some(presented)).unwrap_err();
        assert_eq!((error.code, error.data["reason"].as_str()), (4409, Some("spend_grant_conflict")));
    }
    let off = launch(true, None, "").unwrap().unwrap();
    off.bind("adm-1", first);
    assert!(off.turn_grant("sess", "adm-1").unwrap().is_none(), "mode off runs no turn under a grant");
}

#[tokio::test]
async fn a_standard_gateway_neither_advertises_nor_accepts_a_grant() {
    let (url, relay, server) = start_relay().await;
    let home = TempDir::new().unwrap();
    let gateway = start_gateway(home.path(), &url, false, true).await;
    let (host, events) = peer(true);
    let described = call(&gateway.shared, &host, "runtime.describe", json!({})).await;
    assert!(!described["capabilities"].as_array().unwrap().contains(&json!(grant::EXTENSION)), "{described}");
    assert!(!described["capabilities"].as_array().unwrap().contains(&json!(grant::NATIVE_PROVIDERS_EXTENSION)), "{described}");
    assert!(described.get("budget").is_none());
    let sid = session(&gateway.shared, &host).await;
    assert_eq!(refused(&gateway.shared, &host, "prompt.submit", submit(&sid, "granted", "Hello.", Some(FIRST))).await,
        (4001, "spend_grant_unsupported".into()));
    call(&gateway.shared, &host, "prompt.submit", submit(&sid, "plain", "Hello.", None)).await;
    assert_eq!(completed(&events).await["status"], "complete");
    assert!(lock(&relay.seen).iter().all(|(headers, _)| !headers.keys().any(|name| name.starts_with("x-quirky-"))),
        "a standard gateway sends no attribution");
    gateway.shutdown().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn a_managed_gateway_without_a_relay_reports_mode_off_and_refuses_grants() {
    let (url, _relay, server) = start_relay().await;
    let home = TempDir::new().unwrap();
    let gateway = start_gateway(home.path(), &url, true, false).await;
    let (host, events) = peer(true);
    let described = call(&gateway.shared, &host, "runtime.describe", json!({})).await;
    assert!(described["capabilities"].as_array().unwrap().contains(&json!(grant::EXTENSION)), "{described}");
    assert!(described["capabilities"].as_array().unwrap().contains(&json!(grant::NATIVE_PROVIDERS_EXTENSION)), "{described}");
    assert_eq!(described["budget"]["mode"], "off");
    let sid = session(&gateway.shared, &host).await;
    assert_eq!(refused(&gateway.shared, &host, "prompt.submit", submit(&sid, "granted", "Hello.", Some(FIRST))).await,
        (4001, "spend_grant_unsupported".into()));
    call(&gateway.shared, &host, "prompt.submit", submit(&sid, "plain", "Hello.", None)).await;
    assert_eq!(completed(&events).await["status"], "complete");
    gateway.shutdown().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn the_host_binds_one_grant_to_each_admission_and_never_rebinds_it() {
    let (url, relay, server) = start_relay().await;
    let home = TempDir::new().unwrap();
    let gateway = start_gateway(home.path(), &url, true, true).await;
    let shared = &gateway.shared;
    let (host, events) = peer(true);
    let described = call(shared, &host, "runtime.describe", json!({})).await;
    assert!(described["capabilities"].as_array().unwrap().contains(&json!(grant::EXTENSION)), "{described}");
    assert!(described["capabilities"].as_array().unwrap().contains(&json!(grant::NATIVE_PROVIDERS_EXTENSION)), "{described}");
    assert_eq!(described["budget"]["mode"], "hard");
    let sid = session(shared, &host).await;

    let receipt = call(shared, &host, "prompt.submit", submit(&sid, "sub-1", "Hello relay.", Some(FIRST))).await;
    let admission = receipt["admission_id"].as_str().unwrap().to_owned();
    assert_eq!(completed(&events).await["status"], "complete");
    let seen = relay.for_admission(&admission);
    assert!(!seen.is_empty());
    for headers in &seen {
        assert_eq!(headers["x-quirky-spend-grant"], FIRST);
        assert_eq!(headers["x-quirky-session"], sid);
        assert_eq!(headers["x-quirky-call-kind"], "turn");
        assert_eq!(headers["x-api-key"], ROUTE_TOKEN);
    }
    assert!(lock(&relay.seen).iter().all(|(headers, body)| !body.to_string().contains(FIRST)
        && headers.get("x-quirky-spend-grant").is_none_or(|grant| grant == FIRST)), "the grant reached a body or another admission");

    for grant in [Some(FIRST), None] {
        let again = call(shared, &host, "prompt.submit", submit(&sid, "sub-1", "Hello relay.", grant)).await;
        assert_eq!(again["admission_id"], admission.as_str(), "a retry reconciles to its receipt");
    }
    let before = relay.count();
    assert_eq!(refused(shared, &host, "prompt.submit", submit(&sid, "sub-1", "Hello relay.", Some(SECOND))).await,
        (4409, "spend_grant_conflict".into()));
    assert_eq!(refused(shared, &host, "prompt.submit", submit(&sid, "sub-2", "Ungranted.", None)).await,
        (4403, "spend_grant_required".into()));
    for invalid in [json!("has space"), json!(""), json!(7), json!("g".repeat(129))] {
        let params = json!({"session_id":sid,"submission_id":"sub-3","text":"Bad grant.","spend_grant":invalid});
        assert_eq!(refused(shared, &host, "prompt.submit", params).await, (4400, "spend_grant_invalid".into()));
    }
    let (other, _) = peer(false);
    assert_eq!(refused(shared, &other, "prompt.submit", submit(&sid, "sub-4", "Not the host.", Some(FIRST))).await,
        (4400, "spend_grant_not_allowed".into()));
    let http = shared.submit_http(&submit(&sid, "sub-5", "Over HTTP.", Some(FIRST)), None).await.unwrap_err();
    assert_eq!((http.code, http.data["reason"].as_str()), (4400, Some("spend_grant_not_allowed")));
    assert_eq!(relay.count(), before, "a refused submission reached the relay");
    let stored = walk(home.path()).into_iter()
        .filter(|path| fs::read(path).is_ok_and(|bytes| String::from_utf8_lossy(&bytes).contains(FIRST)))
        .collect::<Vec<_>>();
    assert!(stored.is_empty(), "the grant was written to disk: {stored:?}");
    gateway.shutdown().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn a_queued_admission_runs_under_its_own_grant() {
    let (url, relay, server) = start_relay().await;
    let home = TempDir::new().unwrap();
    let gateway = start_gateway(home.path(), &url, true, true).await;
    let shared = &gateway.shared;
    let (host, events) = peer(true);
    let sid = session(shared, &host).await;
    let first = call(shared, &host, "prompt.submit", submit(&sid, "running", "[hold] First.", Some(FIRST))).await;
    timeout(Duration::from_secs(25), relay.held.notified()).await.expect("the first turn reached the relay");
    let mut queued = submit(&sid, "queued", "Second.", Some(SECOND));
    queued["queued"] = json!(true);
    let second = call(shared, &host, "prompt.submit", queued).await;
    relay.release.notify_one();
    for _ in 0..2 {
        assert_eq!(completed(&events).await["status"], "complete");
    }
    for (receipt, grant) in [(&first, FIRST), (&second, SECOND)] {
        let seen = relay.for_admission(receipt["admission_id"].as_str().unwrap());
        assert!(!seen.is_empty(), "{receipt}");
        assert!(seen.iter().all(|headers| headers["x-quirky-spend-grant"] == grant), "{seen:?}");
    }
    gateway.shutdown().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn new_work_hard_budget_mode_cannot_attribute_is_refused() {
    let (url, _relay, server) = start_relay().await;
    let home = TempDir::new().unwrap();
    let gateway = start_gateway(home.path(), &url, true, true).await;
    let grant = SpendGrant::parse(FIRST).unwrap();
    assert!(gateway.shared.admit_under_budget(Some(&grant), false).is_ok());
    let group = gateway.shared.admit_under_budget(Some(&grant), true).unwrap_err();
    assert_eq!((group.code, group.data["reason"].as_str()), (4001, Some("spend_grant_unsupported")));
    let ungranted = gateway.shared.admit_under_budget(None, false).unwrap_err();
    assert_eq!((ungranted.code, ungranted.data["reason"].as_str()), (4403, Some("spend_grant_required")));
    gateway.shutdown().await.unwrap();
    let off_home = TempDir::new().unwrap();
    let off = start_gateway(off_home.path(), &url, true, false).await;
    assert!(off.shared.admit_under_budget(None, true).is_ok(), "mode off refuses nothing");
    off.shutdown().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn hard_budget_relays_use_native_chat_and_responses_wires_with_bearer_tokens() {
    for (suffix, expect_header) in [
        ("/v1/chat/completions", "authorization"),
        ("/v1/responses", "authorization"),
    ] {
        let (url, relay, server) = start_relay_on(suffix).await;
        let home = TempDir::new().unwrap();
        let gateway = start_gateway(home.path(), &url, true, true).await;
        let shared = &gateway.shared;
        let (host, events) = peer(true);
        let sid = session(shared, &host).await;
        let receipt = call(shared, &host, "prompt.submit", submit(&sid, "sub-native", "Hello native relay.", Some(FIRST))).await;
        let admission = receipt["admission_id"].as_str().unwrap().to_owned();
        let done = completed(&events).await;
        assert_eq!(done["status"], "complete", "{suffix}: {done}");
        let seen = relay.for_admission(&admission);
        assert_eq!(seen.len(), 1, "{suffix}: {seen:?}");
        assert_eq!(seen[0]["x-quirky-spend-grant"], FIRST);
        assert_eq!(seen[0]["x-quirky-call-kind"], "turn");
        assert_eq!(seen[0][expect_header], format!("Bearer {ROUTE_TOKEN}"));
        assert!(!seen[0].contains_key("x-api-key"));
        gateway.shutdown().await.unwrap();
        server.abort();
    }
}

fn walk(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() { files.extend(walk(&path)); } else { files.push(path); }
    }
    files
}
