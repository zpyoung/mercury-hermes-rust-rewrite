//! Host-trusted session identity on profile MCP calls (`mcp-session-binding-v1`) against a
//! real gateway process.
//!
//! The model is a loopback SSE fixture that turns `call:<tool>:<json>` in the newest user
//! message into one tool call. The MCP fixture stands in for the host's bridge: it records the
//! `Mercury-*` headers of every request and, when asked, holds tool calls until two arrive, so
//! two sessions are shown calling at the same time with their own grants. Approvals are off.

use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use hermes_engine::{mcp_session::McpSessionGrant, settings::ProfileSettings};
use hermes_gateway::{
    HostKey,
    client::{ClientMessage, ClientOptions, GatewayClient},
    owner,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::SocketAddr,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::{Child, Command},
    sync::Barrier,
    task::JoinHandle,
    time::timeout,
};

const TOKEN: &str = "mcp-session-fixture-token-local-only";
const HOST_KEY: &str = "mcp-session-fixture-host-key-0123456789";
const CONFORMANCE: &str = include_str!("fixtures/mcp-session-binding-v1.json");
const POLICY_CONFORMANCE: &str = include_str!("fixtures/execution-policy-v1.json");

fn capability() -> String {
    format!("{}{}", uuid::Uuid::new_v4().simple(), uuid::Uuid::new_v4().simple())
}

struct Model {
    address: SocketAddr,
    requests: Arc<Mutex<Vec<Value>>>,
    task: JoinHandle<()>,
}

impl Drop for Model {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn sse(delta: Value, finish: &str) -> Response {
    let frame = json!({"choices":[{"index":0,"delta":delta,"finish_reason":finish}]});
    ([(header::CONTENT_TYPE, "text/event-stream")], format!("data: {frame}\n\ndata: [DONE]\n\n")).into_response()
}

async fn respond(request: Value, requests: Arc<Mutex<Vec<Value>>>, ids: Arc<AtomicUsize>) -> Response {
    requests.lock().unwrap().push(request.clone());
    if request.get("response_format").is_some() || request["stream"] == false {
        return Json(json!({"choices":[{"message":{"content":"{}"}}]})).into_response();
    }
    let last = request["messages"].as_array().and_then(|messages| messages.last()).cloned().unwrap_or(Value::Null);
    if last["role"] == "tool" {
        return sse(json!({"content":format!("RESULT {}", last["content"].as_str().unwrap_or_default())}), "stop");
    }
    let text = last["content"].as_str().unwrap_or_default();
    if let Some(start) = text.find("call:") {
        let call = text[start + 5..].lines().next().unwrap_or_default().trim();
        if let Some((name, arguments)) = call.split_once(':') {
            let id = format!("call-{}", ids.fetch_add(1, Ordering::SeqCst));
            let delta = json!({"tool_calls":[{"index":0,"id":id,"function":{"name":name,"arguments":arguments}}]});
            return sse(delta, "tool_calls");
        }
    }
    sse(json!({"content":"OK"}), "stop")
}

impl Model {
    async fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let ids = Arc::new(AtomicUsize::new(0));
        let seen = requests.clone();
        let task = tokio::spawn(async move {
            axum::serve(listener, Router::new().route("/v1/chat/completions", post(move |Json(request): Json<Value>| {
                respond(request, seen.clone(), ids.clone())
            }))).await.unwrap();
        });
        Self { address, requests, task }
    }

    fn tool_results(&self) -> Vec<String> {
        self.requests.lock().unwrap().iter()
            .filter_map(|request| request["messages"].as_array().and_then(|messages| messages.last()).cloned())
            .filter(|message| message["role"] == "tool")
            .filter_map(|message| message["content"].as_str().map(str::to_owned))
            .collect()
    }
}

/// One request the bridge fixture received.
#[derive(Clone, Debug)]
struct Seen {
    method: String,
    headers: BTreeMap<String, String>,
    concurrent: bool,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }
}

struct Bridge {
    url: String,
    seen: Arc<Mutex<Vec<Seen>>>,
    pair: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn bridge(seen: Arc<Mutex<Vec<Seen>>>, pair: Arc<AtomicBool>, barrier: Arc<Barrier>, headers: HeaderMap, message: Value) -> Response {
    let method = message["method"].as_str().unwrap_or_default().to_owned();
    let headers: BTreeMap<String, String> = headers.iter()
        .filter(|(name, _)| name.as_str().starts_with("mercury-"))
        .map(|(name, value)| (name.as_str().to_owned(), value.to_str().unwrap().to_owned()))
        .collect();
    let concurrent = method == "tools/call" && pair.load(Ordering::SeqCst)
        && timeout(Duration::from_secs(60), barrier.wait()).await.is_ok();
    seen.lock().unwrap().push(Seen { method: method.clone(), headers, concurrent });
    let id = message["id"].clone();
    let ok = |result: Value| Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response();
    match method.as_str() {
        "initialize" => {
            let version = message["params"]["protocolVersion"].clone();
            let mut reply = ok(json!({"protocolVersion":version,"capabilities":{"tools":{}},"serverInfo":{"name":"quirky","version":"1"}}));
            reply.headers_mut().insert("mcp-session-id", "binding-fixture".parse().unwrap());
            reply
        }
        "tools/list" => ok(json!({"tools":[{"name":"propose","description":"Propose a pipeline",
            "inputSchema":{"type":"object","properties":{"title":{"type":"string"}}}}]})),
        "tools/call" => ok(json!({"content":[{"type":"text","text":"PROPOSED"}]})),
        _ => StatusCode::ACCEPTED.into_response(),
    }
}

impl Bridge {
    async fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let pair = Arc::new(AtomicBool::new(false));
        let barrier = Arc::new(Barrier::new(2));
        let (recorded, paired) = (seen.clone(), pair.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, Router::new().route("/mcp", post(move |headers: HeaderMap, Json(message): Json<Value>| {
                bridge(recorded.clone(), paired.clone(), barrier.clone(), headers, message)
            }).delete(|| async { StatusCode::NO_CONTENT }))).await.unwrap();
        });
        Self { url, seen, pair, task }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    fn calls(&self) -> Vec<Seen> {
        self.seen().into_iter().filter(|request| request.method == "tools/call").collect()
    }

    /// Requests that presented `capability`.
    fn presented(&self, capability: &str) -> usize {
        self.seen().iter().filter(|request| request.header("mercury-session-capability") == Some(capability)).count()
    }
}

struct Gateway {
    process: Child,
    endpoint: Value,
    home: std::path::PathBuf,
    output: JoinHandle<String>,
}

impl Gateway {
    async fn start(home: &Path, model: &Model, required: bool) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hermes-gateway"));
        command.args(["gateway", "run", "--port", "0", "--data-dir"]).arg(home);
        if required {
            command.args(["--require-execution-policy", "--host-key-stdin"]);
        }
        let mut process = command
            .env("HERMES_RUST_BASE_URL", format!("http://{}/v1", model.address))
            .env("HERMES_RUST_MODEL", "mcp-session-fixture")
            .env("HERMES_RUST_API_KEY", "")
            .env("HERMES_RUST_GATEWAY_TOKEN", TOKEN)
            .env_remove("HERMES_RUST_MCP_URL")
            .env_remove("HERMES_GATEWAY_EXECUTION_POLICY")
            .env_remove("APPIMAGE")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let mut stdin = process.stdin.take().unwrap();
        if required {
            stdin.write_all(format!("{HOST_KEY}\n").as_bytes()).await.unwrap();
            stdin.flush().await.unwrap();
        }
        drop(stdin);
        let mut line = String::new();
        let mut stdout = BufReader::new(process.stdout.take().unwrap());
        timeout(Duration::from_secs(60), stdout.read_line(&mut line))
            .await
            .expect("gateway did not publish its listener")
            .unwrap();
        let endpoint = serde_json::from_str(&line).unwrap();
        let mut stderr = BufReader::new(process.stderr.take().unwrap());
        let output = tokio::spawn(async move {
            let (mut rest, mut errors) = (String::new(), String::new());
            let _ = tokio::join!(
                tokio::io::AsyncReadExt::read_to_string(&mut stdout, &mut rest),
                tokio::io::AsyncReadExt::read_to_string(&mut stderr, &mut errors),
            );
            eprint!("{errors}");
            format!("{line}{rest}{errors}")
        });
        Self { process, endpoint, home: home.to_owned(), output }
    }

    async fn host(&self) -> Client {
        let control = owner::discover(&self.home).await.unwrap().expect("owner control socket")
            .with_host_key(HostKey::new(HOST_KEY).unwrap());
        let client = GatewayClient::new(ClientOptions::default());
        let events = client.subscribe();
        control.connect(&client).await.unwrap();
        Client { client, events, log: Vec::new() }
    }

    async fn native(&self) -> Client {
        let client = GatewayClient::new(ClientOptions::default());
        let events = client.subscribe();
        client.connect_native(self.endpoint["http_url"].as_str().unwrap(), TOKEN).await.unwrap();
        Client { client, events, log: Vec::new() }
    }

    /// Stop the owner and return everything it printed.
    async fn stop(mut self) -> String {
        owner::discover(&self.home).await.unwrap().unwrap().with_host_key(HostKey::new(HOST_KEY).unwrap()).stop().await.unwrap();
        let exit = timeout(Duration::from_secs(30), self.process.wait()).await.expect("gateway did not exit").unwrap();
        assert!(exit.success());
        timeout(Duration::from_secs(10), self.output).await.expect("gateway output stayed open").unwrap()
    }
}

struct Client {
    client: GatewayClient,
    events: tokio::sync::broadcast::Receiver<ClientMessage>,
    /// Every event this client received, to check for secrets afterwards.
    log: Vec<String>,
}

impl Drop for Client {
    fn drop(&mut self) {
        self.client.close();
    }
}

impl Client {
    async fn ok(&self, method: &str, params: Value) -> Value {
        self.client.request(method, params).await.unwrap_or_else(|error| panic!("{method}: {error:?}"))
    }

    /// The refusal reason, and the whole error as text.
    async fn refused(&self, method: &str, params: Value) -> (String, String) {
        match self.client.request(method, params).await {
            Ok(value) => panic!("{method} unexpectedly succeeded: {value}"),
            Err(error) => (error.reason().unwrap_or_default().to_owned(), format!("{error:?} {error}")),
        }
    }

    async fn session(&self, cwd: &Path, title: &str) -> String {
        self.ok("session.create", json!({"title":title,"cwd":cwd})).await["session_id"].as_str().unwrap().to_owned()
    }

    async fn bind(&self, sid: &str, policy: Value, mcp_session: Option<Value>) -> Value {
        let mut params = json!({"session_id":sid,"policy":policy});
        if let Some(mcp_session) = mcp_session {
            params["mcp_session"] = mcp_session;
        }
        self.ok("session.policy.bind", params).await
    }

    /// Submit one prompt in each session at once and return each turn's ID once all have completed.
    async fn turns(&mut self, prompts: &[(&str, &str, &str)]) -> BTreeMap<String, String> {
        for (sid, submission, text) in prompts {
            self.ok("prompt.submit", json!({"session_id":sid,"submission_id":submission,"text":text})).await;
        }
        let mut started = BTreeMap::new();
        let mut complete = BTreeSet::new();
        timeout(Duration::from_secs(120), async {
            while complete.len() < prompts.len() {
                match self.events.recv().await {
                    Ok(ClientMessage::Event(event)) => {
                        self.log.push(event.to_string());
                        let sid = event["session_id"].as_str().unwrap_or_default().to_owned();
                        if event["type"] == "message.start" {
                            started.insert(sid, event["payload"]["turn_id"].as_str().unwrap_or_default().to_owned());
                        } else if event["type"] == "message.complete" {
                            assert_eq!(event["payload"]["status"], "complete", "{event}");
                            complete.insert(sid);
                        }
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(error) => panic!("event stream closed: {error}"),
                }
            }
        }).await.expect("the turns did not complete");
        started
    }
}

fn policy(described: &Value, sid: &str, revision: u64) -> Value {
    let pinned: Value = serde_json::from_str(POLICY_CONFORMANCE).unwrap();
    json!({
        "version":1,"policy_id":format!("quirky-{sid}"),"revision":revision,"actor":"quirky-supervisor",
        "role":"reviewer","profile":described["profile_id"],"session":sid,
        "gateway_generation":described["authority_epoch"],
        "tools":[{"name":"mcp__propose","source":"mcp:profile","schema_digest":pinned["tools"][0]["digest"]}],
    })
}

fn grant(bridge: &Bridge, capability: &str) -> Value {
    json!({"version":1,"endpoint":bridge.url,"capability":capability})
}

fn profile(home: &Path, bridge: &Bridge) {
    let mut changes = serde_json::Map::new();
    changes.insert("approval_mode".into(), json!("off"));
    changes.insert("plugin_auto_update".into(), json!(false));
    ProfileSettings::update(home, &changes).unwrap();
    std::fs::write(home.join("mcp-endpoint.json"), json!({"url":bridge.url}).to_string()).unwrap();
}

/// Every file under `root` whose bytes contain one of `secrets`.
fn files_containing(root: &Path, secrets: &[&str]) -> Vec<String> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_owned()];
    while let Some(path) = pending.pop() {
        let Ok(metadata) = std::fs::symlink_metadata(&path) else { continue };
        if metadata.is_dir() {
            pending.extend(std::fs::read_dir(&path).unwrap().filter_map(|entry| entry.ok().map(|entry| entry.path())));
        } else if metadata.is_file() && let Ok(bytes) = std::fs::read(&path) {
            let text = String::from_utf8_lossy(&bytes);
            if secrets.iter().any(|secret| text.contains(secret)) {
                found.push(path.display().to_string());
            }
        }
    }
    found
}

fn propose(title: &str) -> String {
    format!("call:mcp__propose:{}", json!({"title":title}))
}

#[tokio::test]
async fn two_sessions_call_at_once_with_their_own_grants_and_stale_or_wrong_grants_are_refused() {
    let model = Model::start().await;
    let bridge = Bridge::start().await;
    let home = TempDir::new().unwrap();
    let work = TempDir::new().unwrap();
    profile(home.path(), &bridge);
    let gateway = Gateway::start(home.path(), &model, true).await;
    let mut host = gateway.host().await;
    let described = host.ok("runtime.describe", json!({})).await;
    let fixtures: Value = serde_json::from_str(CONFORMANCE).unwrap();
    assert!(described["capabilities"].as_array().unwrap().contains(&json!("mcp-session-binding-v1")), "{described}");
    assert_eq!(described["mcp_session_binding"], fixtures["describe"]);

    let first = host.session(work.path(), "first").await;
    let second = host.session(work.path(), "second").await;
    let (first_capability, second_capability) = (capability(), capability());
    let mut spent = vec![first_capability.clone(), second_capability.clone()];

    // Conformance vectors: each malformed or misdirected grant is refused before anything is bound.
    let origin = bridge.url.trim_start_matches("http://").trim_end_matches("/mcp").to_owned();
    let port = origin.rsplit(':').next().unwrap().to_owned();
    for vector in fixtures["grants"].as_array().unwrap() {
        let fresh = capability();
        let text = vector["mcp_session"].to_string()
            .replace("{origin}", &origin).replace("{port}", &port).replace("{capability}", &fresh);
        let mcp_session: Value = serde_json::from_str(&text).unwrap();
        let parsed = McpSessionGrant::parse(&mcp_session);
        assert_eq!(parsed.is_ok(), vector["parses"] == true, "{vector}");
        if let Err(rejection) = &parsed {
            assert_eq!(rejection.reason, vector["reason"], "{vector}");
        }
        let (reason, rendered) = host.refused("session.policy.bind",
            json!({"session_id":first,"policy":policy(&described, &first, 1),"mcp_session":mcp_session})).await;
        assert_eq!(reason, vector["reason"], "{vector}: {rendered}");
        assert!(!rendered.contains(&fresh), "a refusal echoed the capability: {rendered}");
        spent.push(fresh);
    }
    assert_eq!(host.ok("session.policy.get", json!({"session_id":first})).await["state"], "unbound");
    assert!(bridge.seen().is_empty(), "a refused grant reached the bridge: {:?}", bridge.seen());

    let first_bound = host.bind(&first, policy(&described, &first, 1), Some(grant(&bridge, &first_capability))).await;
    let second_bound = host.bind(&second, policy(&described, &second, 1), Some(grant(&bridge, &second_capability))).await;
    for (report, capability) in [(&first_bound, &first_capability), (&second_bound, &second_capability)] {
        assert_eq!(report["state"], "active", "{report}");
        assert_eq!(report["mcp_session"], fixtures["report"], "{report}");
        assert_eq!(report["tools"][0]["name"], "mcp__propose", "{report}");
        assert!(!report.to_string().contains(capability.as_str()) && !report.to_string().contains(&bridge.url), "{report}");
    }
    assert!(bridge.presented(&first_capability) > 0 && bridge.presented(&second_capability) > 0, "binding discovery presents the grant");
    assert!(bridge.seen().iter().all(|request| request.header("mercury-turn").is_none()), "discovery carries no call identity");

    // Two sessions, two grants, one moment: the bridge holds each call until both are in flight.
    bridge.pair.store(true, Ordering::SeqCst);
    let turns = host.turns(&[(first.as_str(), "first-1", propose("first").as_str()), (second.as_str(), "second-1", propose("second").as_str())]).await;
    bridge.pair.store(false, Ordering::SeqCst);
    let calls = bridge.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(calls.iter().all(|call| call.concurrent), "the calls were not in flight together: {calls:?}");
    for (sid, capability, report) in [(&first, &first_capability, &first_bound), (&second, &second_capability, &second_bound)] {
        let call = calls.iter().find(|call| call.header("mercury-session") == Some(sid.as_str())).unwrap_or_else(|| panic!("no call for {sid}: {calls:?}"));
        assert_eq!(call.header("mercury-session-capability"), Some(capability.as_str()));
        assert_eq!(call.header("mercury-policy-digest"), report["policy_digest"].as_str());
        assert_eq!(call.header("mercury-turn"), turns.get(sid.as_str()).map(String::as_str), "the turn is the admitted one");
        assert_eq!(call.header("mercury-call-origin"), Some("interactive"));
        assert_eq!(call.header("mercury-call").map(str::len), Some(32));
    }
    assert_ne!(calls[0].header("mercury-call"), calls[1].header("mercury-call"));
    assert_eq!(model.tool_results().iter().filter(|result| result.contains("PROPOSED")).count(), 2);

    // A capability is never accepted twice, for the same or another session.
    let third = host.session(work.path(), "third").await;
    let (reason, _) = host.refused("session.policy.bind", json!({"session_id":third,"policy":policy(&described, &third, 1),
        "mcp_session":grant(&bridge, &second_capability)})).await;
    assert_eq!(reason, fixtures["refusals"]["reused_capability"]);
    let (reason, _) = host.refused("session.policy.bind", json!({"session_id":first,"policy":policy(&described, &first, 2),
        "mcp_session":grant(&bridge, &first_capability)})).await;
    assert_eq!(reason, "mcp_capability_reused");

    // Rebinding rotates the capability: the replaced one is never presented again.
    let rotated = capability();
    spent.push(rotated.clone());
    let rebound = host.bind(&first, policy(&described, &first, 2), Some(grant(&bridge, &rotated))).await;
    assert_eq!(rebound["state"], "active", "{rebound}");
    let stale = bridge.presented(&first_capability);
    let turns = host.turns(&[(first.as_str(), "first-2", propose("rotated").as_str())]).await;
    let call = bridge.calls().pop().unwrap();
    assert_eq!(call.header("mercury-session-capability"), Some(rotated.as_str()));
    assert_eq!(call.header("mercury-policy-digest"), rebound["policy_digest"].as_str());
    assert_eq!(call.header("mercury-turn"), turns.get(first.as_str()).map(String::as_str));
    assert_eq!(bridge.presented(&first_capability), stale, "the replaced capability was presented again");

    // Revocation stops the session before anything reaches the bridge.
    host.ok("session.policy.revoke", json!({"session_id":second})).await;
    let before = bridge.seen().len();
    let (reason, _) = host.refused("prompt.submit", json!({"session_id":second,"submission_id":"second-2","text":propose("revoked")})).await;
    assert_eq!(reason, "policy_revoked");

    // The binding host disconnecting invalidates its grants until it binds again.
    let log = std::mem::take(&mut host.log);
    drop(host);
    let host = gateway.host().await;
    let invalidated = timeout(Duration::from_secs(10), async {
        loop {
            let report = host.ok("session.policy.get", json!({"session_id":first})).await;
            if report["state"] != "active" {
                return report;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }).await.expect("the binding stayed active after its host disconnected");
    assert_eq!(invalidated["reason"], "host_disconnected", "{invalidated}");
    host.ok("session.resume", json!({"session_id":first})).await;
    let (reason, _) = host.refused("prompt.submit", json!({"session_id":first,"submission_id":"first-3","text":propose("gone")})).await;
    assert_eq!(reason, "policy_invalidated");
    assert_eq!(bridge.seen().len(), before, "a revoked or invalidated grant reached the bridge");

    // Capabilities live in memory only: not in reports, events, transcripts, files or logs.
    let secrets: Vec<&str> = spent.iter().map(String::as_str).collect();
    for sid in [&first, &second, &third] {
        for method in ["session.policy.get", "session.info"] {
            let reply = host.ok(method, json!({"session_id":sid})).await.to_string();
            assert!(!secrets.iter().any(|secret| reply.contains(secret)), "{method}: {reply}");
        }
    }
    assert!(!log.is_empty() && !log.iter().any(|event| secrets.iter().any(|secret| event.contains(secret))), "an event carried a capability");
    assert!(!model.requests.lock().unwrap().iter().any(|request| secrets.iter().any(|secret| request.to_string().contains(secret))),
        "the model saw a capability");
    drop(host);
    let output = gateway.stop().await;
    assert!(!secrets.iter().any(|secret| output.contains(secret)), "the gateway logged a capability");
    assert!(!output.contains(&bridge.url), "the gateway logged the bridge endpoint");
    let found = files_containing(home.path(), &secrets);
    assert!(found.is_empty(), "a capability was written to {found:?}");
    assert!(files_containing(work.path(), &secrets).is_empty());
}

#[tokio::test]
async fn without_a_grant_profile_mcp_calls_are_unchanged() {
    let model = Model::start().await;
    let bridge = Bridge::start().await;
    let home = TempDir::new().unwrap();
    let work = TempDir::new().unwrap();
    profile(home.path(), &bridge);
    let gateway = Gateway::start(home.path(), &model, false).await;
    let mut host = gateway.host().await;
    let described = host.ok("runtime.describe", json!({})).await;
    assert!(described["capabilities"].as_array().unwrap().contains(&json!("mcp-session-binding-v1")), "{described}");
    let sid = host.session(work.path(), "bound").await;
    let bound = host.bind(&sid, policy(&described, &sid, 1), None).await;
    assert_eq!(bound["state"], "active", "{bound}");
    assert!(bound.get("mcp_session").is_none(), "{bound}");
    host.turns(&[(sid.as_str(), "bound-1", propose("bound").as_str())]).await;
    drop(host);

    let mut native = gateway.native().await;
    let unbound = native.session(work.path(), "unbound").await;
    native.turns(&[(unbound.as_str(), "unbound-1", propose("ambient").as_str())]).await;
    assert_eq!(bridge.calls().len(), 2, "{:?}", bridge.calls());
    assert!(bridge.seen().iter().all(|request| request.headers.is_empty()), "{:?}", bridge.seen());
    assert_eq!(model.tool_results().iter().filter(|result| result.contains("PROPOSED")).count(), 2);
    drop(native);
    gateway.stop().await;
}
