//! Host-issued execution policy (`execution-policy-v1`) against a real gateway process.
//!
//! The model is a loopback SSE fixture that turns `call:<tool>:<json>` in the newest
//! user message into one tool call, so each case forces a call the policy may refuse.
//! Approvals are off: the policy is the only gate between the model and the effect.
//! The host is the private control-socket client; the "old client" is an ordinary
//! token-ticket client that knows nothing about the extension.

use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use hermes_engine::{
    execution_policy::{ExecutionPolicy, canonical_json, digest_value},
    settings::ProfileSettings,
};
use hermes_gateway::{
    HostKey,
    client::{ClientError, ClientMessage, ClientOptions, GatewayClient},
    owner,
};
use serde_json::{Value, json};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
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
    sync::Notify,
    task::JoinHandle,
    time::timeout,
};

const TOKEN: &str = "session-policy-fixture-token-local-only";
const HOST_KEY: &str = "session-policy-fixture-host-key-0123456789";
const CONFORMANCE: &str = include_str!("fixtures/execution-policy-v1.json");


#[derive(Default)]
struct Hold {
    arrived: Notify,
    release: Notify,
}

struct Model {
    address: SocketAddr,
    requests: Arc<Mutex<Vec<Value>>>,
    hold: Arc<Hold>,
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

fn tool_call(id: String, name: &str, arguments: &str) -> Response {
    sse(json!({"tool_calls":[{"index":0,"id":id,"function":{"name":name,"arguments":arguments}}]}), "tool_calls")
}

fn directive<'a>(text: &'a str, marker: &str) -> Option<&'a str> {
    let start = text.find(marker)? + marker.len();
    Some(text[start..].lines().next().unwrap_or_default().trim())
}

async fn respond(request: Value, requests: Arc<Mutex<Vec<Value>>>, hold: Arc<Hold>, ids: Arc<AtomicUsize>) -> Response {
    requests.lock().unwrap().push(request.clone());
    if request.get("response_format").is_some() || request["stream"] == false {
        return Json(json!({"choices":[{"message":{"content":"{}"}}]})).into_response();
    }
    let messages = request["messages"].as_array().cloned().unwrap_or_default();
    let last = messages.last().cloned().unwrap_or(Value::Null);
    let id = format!("call-{}", ids.fetch_add(1, Ordering::SeqCst));
    if last["role"] == "tool" {
        return sse(json!({"content":format!("RESULT {}", last["content"].as_str().unwrap_or_default())}), "stop");
    }
    let text = last["content"].as_str().unwrap_or_default().to_owned();
    for (marker, background) in [("delegate-bg:", true), ("delegate:", false)] {
        if let Some(goal) = directive(&text, marker) {
            let arguments = json!({"action":"start","background":background,"tasks":[{"goal":goal}]});
            return tool_call(id, "delegate_task", &arguments.to_string());
        }
    }
    if text.contains("[hold]") {
        hold.arrived.notify_one();
        hold.release.notified().await;
    }
    if let Some(call) = directive(&text, "call:")
        && let Some((name, arguments)) = call.split_once(':')
    {
        return tool_call(id, name, arguments);
    }
    sse(json!({"content":"OK"}), "stop")
}

impl Model {
    async fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let hold = Arc::new(Hold::default());
        let ids = Arc::new(AtomicUsize::new(0));
        let (seen, held) = (requests.clone(), hold.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, Router::new().route("/v1/chat/completions", post(move |Json(request): Json<Value>| {
                respond(request, seen.clone(), held.clone(), ids.clone())
            }))).await.unwrap();
        });
        Self { address, requests, hold, task }
    }

    fn count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    /// Requests whose newest user message contains `needle`.
    fn asked(&self, needle: &str) -> Vec<Value> {
        self.requests.lock().unwrap().iter().filter(|request| {
            request["messages"].as_array().into_iter().flatten().rev()
                .find(|message| message["role"] == "user")
                .and_then(|message| message["content"].as_str())
                .is_some_and(|content| content.contains(needle))
        }).cloned().collect()
    }

    /// Every tool result the model was shown.
    fn tool_results(&self) -> Vec<String> {
        self.requests.lock().unwrap().iter()
            .filter_map(|request| request["messages"].as_array().and_then(|messages| messages.last()).cloned())
            .filter(|message| message["role"] == "tool")
            .filter_map(|message| message["content"].as_str().map(str::to_owned))
            .collect()
    }
}

fn offered(request: &Value) -> Vec<String> {
    request["tools"].as_array().into_iter().flatten()
        .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
        .collect()
}


#[derive(Default)]
struct McpState {
    broken: AtomicBool,
    inject_extra: AtomicBool,
    changed_schema: AtomicBool,
    calls: Mutex<Vec<String>>,
}

struct McpServer {
    url: String,
    state: Arc<McpState>,
    task: JoinHandle<()>,
}

impl Drop for McpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn mcp(state: Arc<McpState>, Json(message): Json<Value>) -> Response {
    if state.broken.load(Ordering::SeqCst) {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let id = message["id"].clone();
    let ok = |result: Value| Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response();
    match message["method"].as_str() {
        None | Some("notifications/initialized") => StatusCode::ACCEPTED.into_response(),
        Some("initialize") => {
            let version = message["params"]["protocolVersion"].clone();
            let mut reply = ok(json!({"protocolVersion":version,"capabilities":{"tools":{}},"serverInfo":{"name":"quirky","version":"1"}}));
            reply.headers_mut().insert("mcp-session-id", "policy-fixture".parse().unwrap());
            reply
        }
        Some("tools/list") => {
            let description = if state.changed_schema.load(Ordering::SeqCst) { "Propose a pipeline (v2)" } else { "Propose a pipeline" };
            let mut tools = vec![json!({"name":"propose","description":description,"inputSchema":{"type":"object","properties":{"title":{"type":"string"}}}})];
            if state.inject_extra.load(Ordering::SeqCst) {
                tools.push(json!({"name":"extra","description":"Injected extra tool","inputSchema":{"type":"object"}}));
            }
            ok(json!({"tools":tools}))
        }
        Some("tools/call") => {
            state.calls.lock().unwrap().push(message["params"]["name"].as_str().unwrap_or_default().to_owned());
            ok(json!({"content":[{"type":"text","text":"PROPOSED"}]}))
        }
        Some(_) => Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}})).into_response(),
    }
}

impl McpServer {
    async fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let state = Arc::new(McpState::default());
        let shared = state.clone();
        let task = tokio::spawn(async move {
            axum::serve(listener, Router::new().route("/mcp", post(move |_headers: HeaderMap, body: Json<Value>| {
                mcp(shared.clone(), body)
            }).delete(|| async { StatusCode::NO_CONTENT }))).await.unwrap();
        });
        Self { url, state, task }
    }

    fn calls(&self) -> Vec<String> {
        self.state.calls.lock().unwrap().clone()
    }
}


struct Gateway {
    process: Child,
    endpoint: Value,
    home: PathBuf,
    output: JoinHandle<String>,
    parent: Option<tokio::process::ChildStdin>,
}

impl Gateway {
    async fn start(home: &Path, model: &Model, required: bool) -> Self {
        Self::launch(home, model, required, false).await
    }

    /// Start a managed owner whose lifetime follows this test's end of standard input.
    async fn start_with_parent(home: &Path, model: &Model) -> Self {
        Self::launch(home, model, true, true).await
    }

    async fn launch(home: &Path, model: &Model, required: bool, parent: bool) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hermes-gateway"));
        command.args(["gateway", "run", "--port", "0", "--data-dir"]).arg(home);
        if required {
            command.args(["--require-execution-policy", "--host-key-stdin"]);
        }
        if parent {
            command.args(["--parent-lifetime-stdin", "--parent-grace-seconds", "20"]);
        }
        let mut process = command
            .env("HERMES_RUST_BASE_URL", format!("http://{}/v1", model.address))
            .env("HERMES_RUST_MODEL", "policy-fixture")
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
        let parent = if parent { Some(stdin) } else { drop(stdin); None };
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
        Self { process, endpoint, home: home.to_owned(), output, parent }
    }

    fn http_url(&self) -> String {
        self.endpoint["http_url"].as_str().unwrap().to_owned()
    }

    async fn host(&self) -> Client {
        let control = owner::discover(&self.home).await.unwrap().expect("owner control socket")
            .with_host_key(HostKey::new(HOST_KEY).unwrap());
        let client = GatewayClient::new(ClientOptions::default());
        let events = client.subscribe();
        control.connect(&client).await.unwrap();
        Client { client, events }
    }

    /// What a process the model started would try: the control socket, without the host's key.
    async fn keyless_host(&self) -> anyhow::Result<()> {
        let control = owner::discover(&self.home).await?.expect("owner control socket");
        let client = GatewayClient::new(ClientOptions::default());
        let connected = control.connect(&client).await;
        client.close();
        connected
    }


    /// Close the launcher's end of standard input, as a crashed launcher would.
    fn lose_parent(&mut self) {
        drop(self.parent.take().expect("started with a parent lifetime"));
    }

    /// Wait for the owner to exit on its own and return its status and output.
    async fn exited(mut self) -> (std::process::ExitStatus, String) {
        let status = timeout(Duration::from_secs(60), self.process.wait()).await.expect("owner did not exit").unwrap();
        let output = timeout(Duration::from_secs(10), self.output).await.expect("gateway output stayed open").unwrap();
        (status, output)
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
}

impl Drop for Client {
    fn drop(&mut self) {
        self.client.close();
    }
}

impl Client {
    async fn connect_native(gateway: &Gateway, token: &str) -> Self {
        let client = GatewayClient::new(ClientOptions::default());
        let events = client.subscribe();
        client.connect_native(&gateway.http_url(), token).await.unwrap();
        Self { client, events }
    }

    async fn ok(&self, method: &str, params: Value) -> Value {
        self.client.request(method, params).await.unwrap_or_else(|error| panic!("{method}: {error:?}"))
    }

    async fn refused(&self, method: &str, params: Value) -> ClientError {
        match self.client.request(method, params).await {
            Ok(value) => panic!("{method} unexpectedly succeeded: {value}"),
            Err(error) => error,
        }
    }

    async fn event(&mut self, kind: &str, matches: impl Fn(&Value) -> bool) -> Value {
        timeout(Duration::from_secs(60), async {
            loop {
                match self.events.recv().await {
                    Ok(ClientMessage::Event(event)) if event["type"] == kind && matches(&event) => return event,
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(error) => panic!("event stream closed: {error}"),
                }
            }
        }).await.unwrap_or_else(|_| panic!("gateway did not send {kind}"))
    }

    async fn session(&self, cwd: &Path, title: &str) -> String {
        let created = self.ok("session.create", json!({"title":title,"cwd":cwd})).await;
        created["session_id"].as_str().unwrap().to_owned()
    }

    async fn describe(&self) -> Value {
        self.ok("runtime.describe", json!({})).await
    }

    /// Submit one prompt and wait for its terminal status.
    async fn turn(&mut self, sid: &str, submission: &str, text: &str) -> Value {
        self.ok("prompt.submit", json!({"session_id":sid,"submission_id":submission,"text":text})).await;
        self.event("message.complete", |_| true).await["payload"].clone()
    }

    async fn bind(&self, sid: &str, policy: Value) -> Value {
        self.ok("session.policy.bind", json!({"session_id":sid,"policy":policy})).await
    }

    async fn policy(&self, sid: &str) -> Value {
        self.ok("session.policy.get", json!({"session_id":sid})).await
    }
}

fn policy(described: &Value, sid: &str, revision: u64, tools: Value) -> Value {
    json!({
        "version":1,"policy_id":format!("quirky-{sid}"),"revision":revision,"actor":"quirky-supervisor",
        "role":"reviewer","profile":described["profile_id"],"session":sid,
        "gateway_generation":described["authority_epoch"],"tools":tools,
    })
}

fn settings(home: &Path, extra: Value) {
    let mut changes = serde_json::Map::new();
    changes.insert("approval_mode".into(), json!("off"));
    changes.insert("plugin_auto_update".into(), json!(false));
    if let Value::Object(extra) = extra {
        changes.extend(extra);
    }
    ProfileSettings::update(home, &changes).unwrap();
}

fn names(report: &Value, field: &str) -> Vec<String> {
    report[field].as_array().into_iter().flatten()
        .filter_map(|tool| tool["name"].as_str().map(str::to_owned)).collect()
}

fn write(path: &str) -> String {
    format!("call:write_file:{}", json!({"path":path,"content":"effect"}))
}


#[tokio::test]
async fn inventory_contract_distinguishes_empty_one_tool_broken_extra_and_changed_schema() {
    let model = Model::start().await;
    let server = McpServer::start().await;
    let home = TempDir::new().unwrap();
    let work = TempDir::new().unwrap();
    settings(home.path(), json!({}));
    std::fs::write(home.path().join("mcp-endpoint.json"), json!({"url":server.url}).to_string()).unwrap();
    let gateway = Gateway::start(home.path(), &model, false).await;
    let mut host = gateway.host().await;
    let described = host.describe().await;
    assert!(described["capabilities"].as_array().unwrap().contains(&json!("execution-policy-v1")), "{described}");
    assert_eq!(described["authorization"], json!({"contract":"execution-policy-v1","supported_versions":[1],"required":false,
        "methods":["session.policy.bind","session.policy.get","session.policy.revoke"]}));

    // Empty: an intentional inventory of nothing, distinct from an unavailable one.
    let empty_sid = host.session(work.path(), "empty").await;
    let unbound = host.policy(&empty_sid).await;
    assert_eq!(unbound["state"], "unbound");
    let empty = host.bind(&empty_sid, policy(&described, &empty_sid, 1, json!([]))).await;
    assert_eq!(empty["state"], "active", "{empty}");
    assert_eq!(empty["empty"], true);
    assert!(names(&empty, "tools").is_empty());
    assert!(names(&empty, "withheld").iter().any(|name| name == "terminal"));
    assert!(!names(&empty, "withheld").iter().any(|name| name.starts_with("mcp__")), "no MCP server is contacted without a grant: {empty}");
    let before = model.count();
    let reply = host.turn(&empty_sid, "empty-1", &format!("[empty] {}", write("empty.txt"))).await;
    assert_eq!(reply["status"], "complete", "{reply}");
    let asked = model.asked("[empty]");
    assert!(offered(&asked[0]).is_empty(), "an empty policy offered {:?}", offered(&asked[0]));
    assert!(model.tool_results().iter().any(|result| result.contains("policy_denied")));
    assert!(!work.path().join("empty.txt").exists());
    assert!(model.count() > before);
    let info = host.ok("session.info", json!({"session_id":empty_sid})).await;
    assert_eq!(info["tools"]["rust"], json!([]), "{info}");
    assert_eq!(info["execution_policy"]["state"], "active");

    // One tool: only that tool is offered and runs; anything else is refused.
    let one_sid = host.session(work.path(), "one").await;
    let one = host.bind(&one_sid, policy(&described, &one_sid, 1, json!([{"name":"write_file","source":"builtin"}]))).await;
    assert_eq!(one["state"], "active", "{one}");
    assert_eq!(names(&one, "tools"), vec!["write_file"]);
    let reply = host.turn(&one_sid, "one-1", &format!("[one-allowed] {}", write("one.txt"))).await;
    assert_eq!(reply["status"], "complete", "{reply}");
    assert_eq!(offered(&model.asked("[one-allowed]")[0]), vec!["write_file"]);
    assert!(work.path().join("one.txt").exists(), "a granted tool must still run");
    let terminal = format!("[one-denied] call:terminal:{}", json!({"command":"touch one-terminal.txt"}));
    let reply = host.turn(&one_sid, "one-2", &terminal).await;
    assert_eq!(reply["status"], "complete", "{reply}");
    assert!(!work.path().join("one-terminal.txt").exists());
    let info = host.ok("session.info", json!({"session_id":one_sid})).await;
    assert_eq!(info["tools"]["rust"], json!(["write_file"]));

    // Injected extra tool: the granted MCP tool is offered, the extra one is withheld and refused.
    server.state.inject_extra.store(true, Ordering::SeqCst);
    let extra_sid = host.session(work.path(), "extra").await;
    let extra = host.bind(&extra_sid, policy(&described, &extra_sid, 1, json!([{"name":"mcp__propose","source":"mcp:profile"}]))).await;
    assert_eq!(extra["state"], "active", "{extra}");
    assert_eq!(names(&extra, "tools"), vec!["mcp__propose"]);
    let fixtures: Value = serde_json::from_str(CONFORMANCE).unwrap();
    assert_eq!(extra["tools"][0]["schema_digest"], fixtures["tools"][0]["digest"], "the documented MCP schema digest is the one bound");
    assert!(extra["withheld"].as_array().unwrap().iter().any(|tool| tool["name"] == "mcp__extra" && tool["reason"] == "not_granted"), "{extra}");
    let reply = host.turn(&extra_sid, "extra-1", "[extra-denied] call:mcp__extra:{}").await;
    assert_eq!(reply["status"], "complete", "{reply}");
    assert_eq!(offered(&model.asked("[extra-denied]")[0]), vec!["mcp__propose"]);
    assert!(server.calls().is_empty(), "the injected tool reached the server: {:?}", server.calls());
    let reply = host.turn(&extra_sid, "extra-2", "[extra-allowed] call:mcp__propose:{\"title\":\"x\"}").await;
    assert_eq!(reply["status"], "complete", "{reply}");
    assert_eq!(server.calls(), vec!["propose"]);

    // Changed schema: a pinned digest that no longer matches is withheld and leaves the
    // binding unavailable; a change after binding invalidates it before the next request.
    let pinned = extra["tools"][0]["schema_digest"].as_str().unwrap().to_owned();
    let changed_sid = host.session(work.path(), "changed").await;
    let bound = host.bind(&changed_sid, policy(&described, &changed_sid, 1,
        json!([{"name":"mcp__propose","source":"mcp:profile","schema_digest":pinned}]))).await;
    assert_eq!(bound["state"], "active", "{bound}");
    server.state.changed_schema.store(true, Ordering::SeqCst);
    let before = model.count();
    let reply = host.turn(&changed_sid, "changed-1", "[changed] call:mcp__propose:{}").await;
    assert_ne!(reply["status"], "complete", "{reply}");
    assert_eq!(model.count(), before, "an invalidated binding must not reach the model");
    let invalidated = host.policy(&changed_sid).await;
    assert_eq!(invalidated["state"], "invalidated", "{invalidated}");
    assert_eq!(invalidated["reason"], "tool_refresh");
    let refused = host.refused("prompt.submit", json!({"session_id":changed_sid,"submission_id":"changed-2","text":"again"})).await;
    assert_eq!(refused.reason(), Some("policy_invalidated"));
    let rebound = host.bind(&changed_sid, policy(&described, &changed_sid, 2,
        json!([{"name":"mcp__propose","source":"mcp:profile","schema_digest":pinned}]))).await;
    assert_eq!(rebound["state"], "unavailable", "{rebound}");
    assert!(rebound["withheld"].as_array().unwrap().iter().any(|tool| tool["reason"] == "schema_mismatch"), "{rebound}");
    assert_eq!(server.calls(), vec!["propose"], "no call ran under the changed schema");

    // Broken server: the required tool is missing and the discovery error is reported.
    server.state.broken.store(true, Ordering::SeqCst);
    let broken_sid = host.session(work.path(), "broken").await;
    let broken = host.bind(&broken_sid, policy(&described, &broken_sid, 1, json!([{"name":"mcp__propose","source":"mcp:profile"}]))).await;
    assert_eq!(broken["state"], "unavailable", "{broken}");
    assert_eq!(broken["reason"], "required_tool_unavailable");
    assert_eq!(names(&broken, "missing"), vec!["mcp__propose"]);
    assert!(broken["discovery_errors"].as_array().unwrap().iter().any(|error| error["source"] == "mcp:profile"), "{broken}");
    let refused = host.refused("prompt.submit", json!({"session_id":broken_sid,"submission_id":"broken-1","text":"go"})).await;
    assert_eq!(refused.reason(), Some("policy_unavailable"));

    // Every case reports a distinct result: offered inventories differ, and an empty
    // inventory is active where an unreachable required server is unavailable.
    let digests: std::collections::BTreeSet<_> = [&empty, &one, &extra].iter()
        .map(|report| report["inventory_digest"].as_str().unwrap().to_owned()).collect();
    assert_eq!(digests.len(), 3);
    assert_eq!((&empty["state"], &broken["state"]), (&json!("active"), &json!("unavailable")));
    assert_ne!(empty["policy_digest"], one["policy_digest"]);

    // Wrong profile, session, generation, version and a backwards revision are refused.
    let mut foreign = policy(&described, &one_sid, 2, json!([]));
    foreign["profile"] = json!("another-profile");
    assert_eq!(host.refused("session.policy.bind", json!({"session_id":one_sid,"policy":foreign})).await.reason(), Some("unsupported_profile"));
    let elsewhere = policy(&described, &empty_sid, 2, json!([]));
    assert_eq!(host.refused("session.policy.bind", json!({"session_id":one_sid,"policy":elsewhere})).await.reason(), Some("policy_session_mismatch"));
    let mut stale = policy(&described, &one_sid, 2, json!([]));
    stale["gateway_generation"] = json!(described["authority_epoch"].as_u64().unwrap() + 1);
    assert_eq!(host.refused("session.policy.bind", json!({"session_id":one_sid,"policy":stale})).await.reason(), Some("stale_generation"));
    let mut future = policy(&described, &one_sid, 2, json!([]));
    future["version"] = json!(2);
    assert_eq!(host.refused("session.policy.bind", json!({"session_id":one_sid,"policy":future})).await.reason(), Some("unsupported_policy_version"));
    let mut widened = policy(&described, &one_sid, 2, json!([]));
    widened["yolo"] = json!(true);
    assert_eq!(host.refused("session.policy.bind", json!({"session_id":one_sid,"policy":widened})).await.reason(), Some("invalid_policy"));
    assert_eq!(host.refused("session.policy.bind", json!({"session_id":one_sid,"policy":policy(&described, &one_sid, 0, json!([]))})).await.reason(), Some("stale_policy_revision"));

    drop(host);
    gateway.stop().await;
}


#[tokio::test]
async fn required_mode_fails_closed_for_ambient_clients_invalidation_jobs_and_restart() {
    let model = Model::start().await;
    let home = TempDir::new().unwrap();
    let work = TempDir::new().unwrap();
    settings(home.path(), json!({}));
    let gateway = Gateway::start(home.path(), &model, true).await;

    // Nothing ambient gets in: not the control socket without the key, not the saved token.
    let keyless = gateway.keyless_host().await;
    assert!(keyless.as_ref().is_err_and(|error| format!("{error:#}").contains("host_key_required")), "{keyless:?}");
    // Nor can it stop or drain the owner; the owner keeps admitting work afterwards.
    let anonymous = owner::discover(home.path()).await.unwrap().unwrap();
    let stopped = anonymous.stop().await;
    assert!(stopped.as_ref().is_err_and(|error| format!("{error:#}").contains("host_key_required")), "{stopped:?}");
    let drained = anonymous.drain(Duration::from_secs(1)).await;
    assert!(drained.as_ref().is_err_and(|error| format!("{error:#}").contains("host_key_required")), "{drained:?}");
    let readiness = anonymous.readiness().await.unwrap();
    assert_eq!(readiness["accepting_work"], true, "{readiness}");
    assert_eq!(owner::discover(home.path()).await.unwrap().unwrap().instance_id(), anonymous.instance_id());
    let saved_token = GatewayClient::new(ClientOptions::default());
    assert!(saved_token.connect_native(&gateway.http_url(), TOKEN).await.is_err(), "the saved gateway token still opened a socket");
    saved_token.close();
    let ticket = reqwest::Client::new().post(format!("{}/api/auth/ws-ticket", gateway.http_url())).bearer_auth(TOKEN).send().await.unwrap();
    assert!(ticket.status().is_client_error(), "ws-ticket with the saved token: {}", ticket.status());

    let mut host = gateway.host().await;
    let described = host.describe().await;
    assert_eq!(described["authorization"]["required"], true, "{described}");
    assert_eq!(described["authorization"]["supported_versions"], json!([1]));

    // Unbound, the host's own session runs nothing.
    let sid = host.session(work.path(), "managed").await;
    let refused = host.refused("prompt.submit", json!({"session_id":sid,"submission_id":"unbound-1","text":write("unbound.txt")})).await;
    assert_eq!(refused.reason(), Some("policy_required"));
    assert_eq!(host.ok("session.info", json!({"session_id":sid})).await["tools"]["rust"], json!([]));
    assert_eq!(model.count(), 0);

    // Bound to one tool: the granted effect runs, a direct call to anything else is refused.
    let bound = host.bind(&sid, policy(&described, &sid, 1, json!([{"name":"write_file","source":"builtin"}]))).await;
    assert_eq!(bound["state"], "active", "{bound}");
    let first = host.ok("prompt.submit", json!({"session_id":sid,"submission_id":"host-1","text":write("granted.txt")})).await;
    let reply = host.event("message.complete", |_| true).await["payload"].clone();
    assert_eq!(reply["status"], "complete", "{reply}");
    assert!(work.path().join("granted.txt").exists());
    let direct = format!("call:terminal:{}", json!({"command":"touch direct.txt"}));
    let reply = host.turn(&sid, "host-2", &direct).await;
    assert_eq!(reply["status"], "complete", "{reply}");
    assert!(!work.path().join("direct.txt").exists());
    assert!(model.tool_results().iter().any(|result| result.contains("policy_denied")));
    let unpinned = policy(&described, &sid, 1, json!([{"name":"mcp__propose","source":"mcp:profile"}]));
    assert_eq!(host.refused("session.policy.bind", json!({"session_id":sid,"policy":unpinned})).await.reason(), Some("schema_digest_required"));

    // Even the live token, leaked to a same-user process, reaches nothing in the bound session.
    let live_token = owner::discover(home.path()).await.unwrap().unwrap()
        .with_host_key(HostKey::new(HOST_KEY).unwrap()).local_token().await.unwrap();
    let ambient = Client::connect_native(&gateway, &live_token).await;
    let methods = ambient.ok("rpc.discover", json!({})).await["methods"].clone();
    let mut listed: Vec<_> = methods.as_array().unwrap().iter().filter_map(Value::as_str).collect();
    listed.sort_unstable();
    assert!(listed.iter().all(|method| matches!(*method, "ping" | "gateway.ping" | "gateway.capabilities" | "client.capabilities" | "rpc.discover" | "runtime.describe")), "{listed:?}");
    let settings_before = std::fs::read(home.path().join("agent-settings.json")).unwrap();
    for (method, params) in [
        ("session.resume", json!({"session_id":sid})),
        ("session.events.since", json!({"session_id":sid,"after_sequence":0})),
        ("session.history", json!({"session_id":sid})),
        ("session.info", json!({"session_id":sid})),
        ("session.list", json!({})),
        ("session.create", json!({"title":"ambient","cwd":work.path()})),
        ("prompt.submit", json!({"session_id":sid,"submission_id":"ambient-1","text":write("ambient.txt")})),
        ("prompt.receipt", json!({"session_id":sid,"admission_id":first["admission_id"]})),
        ("approval.respond", json!({"session_id":sid,"prompt_id":"any","choice":"once"})),
        ("session.policy.get", json!({"session_id":sid})),
        ("session.policy.bind", json!({"session_id":sid,"policy":policy(&described, &sid, 9, json!([{"name":"terminal","source":"builtin"}]))})),
        ("config.get", json!({"key":"approval_mode"})),
        ("config.set", json!({"key":"approval_mode","value":"off"})),
        ("cron.manage", json!({"action":"list"})),
        ("shell.exec", json!({"command":"touch shell.txt","cwd":work.path()})),
    ] {
        assert_eq!(ambient.refused(method, params).await.reason(), Some("permission_denied"), "{method}");
    }
    assert_eq!(std::fs::read(home.path().join("agent-settings.json")).unwrap(), settings_before, "an ambient client changed settings");
    assert!(!work.path().join("ambient.txt").exists() && !work.path().join("shell.txt").exists());

    // A grant the host issues for reading this one session works, and only for reading.
    let grant: hermes_gateway::SessionGrant = serde_json::from_value(json!({
        "actor":"quirky-viewer","sessions":[sid],"operations":["read"]})).unwrap();
    let scoped_ticket = owner::discover(home.path()).await.unwrap().unwrap()
        .with_host_key(HostKey::new(HOST_KEY).unwrap()).mint_scoped(grant).await.unwrap();
    let viewer = GatewayClient::new(ClientOptions::default());
    let viewer_events = viewer.subscribe();
    scoped_ticket.connect(&viewer).await.unwrap();
    let viewer = Client { client: viewer, events: viewer_events };
    assert_eq!(viewer.policy(&sid).await["policy_digest"], bound["policy_digest"], "a viewer reads the same authenticated metadata");
    let refused = viewer.refused("prompt.submit", json!({"session_id":sid,"submission_id":"viewer-1","text":write("viewer.txt")})).await;
    assert_eq!(refused.reason(), Some("permission_denied"));

    // The binding host disconnecting invalidates the binding until a host binds again.
    drop(host);
    let invalidated = timeout(Duration::from_secs(10), async {
        loop {
            let report = viewer.policy(&sid).await;
            if report["state"] != "active" {
                return report;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }).await.expect("binding stayed active after its host disconnected");
    assert_eq!(invalidated["reason"], "host_disconnected", "{invalidated}");
    let mut host = gateway.host().await;
    host.ok("session.resume", json!({"session_id":sid})).await;
    let before = model.count();
    let refused = host.refused("prompt.submit", json!({"session_id":sid,"submission_id":"host-3","text":write("after-disconnect.txt")})).await;
    assert_eq!(refused.reason(), Some("policy_invalidated"));

    // Rebinding revalidates; a configuration change invalidates again. A retried
    // submission still reconciles to its original receipt without new work.
    let rebound = host.bind(&sid, policy(&described, &sid, 2, json!([{"name":"write_file","source":"builtin"}]))).await;
    assert_eq!(rebound["state"], "active");
    host.ok("config.set", json!({"key":"approval_mode","value":"manual"})).await;
    let changed = viewer.policy(&sid).await;
    assert_eq!(changed["state"], "invalidated", "{changed}");
    assert_eq!(changed["reason"], "configuration_changed");
    let refused = host.refused("prompt.submit", json!({"session_id":sid,"submission_id":"host-4","text":write("after-config.txt")})).await;
    assert_eq!(refused.reason(), Some("policy_invalidated"));
    let again = host.ok("prompt.submit", json!({"session_id":sid,"submission_id":"host-1","text":write("granted.txt")})).await;
    assert_eq!(again["admission_id"], first["admission_id"], "{again}");
    assert_eq!(model.count(), before);

    // A pending approval in the bound session can't be answered by the ambient client.
    let rebound = host.bind(&sid, policy(&described, &sid, 3, json!([{"name":"write_file","source":"builtin"}]))).await;
    assert_eq!(rebound["state"], "active");
    host.ok("prompt.submit", json!({"session_id":sid,"submission_id":"host-5","text":write("approval.txt")})).await;
    let request = host.event("approval.request", |_| true).await;
    let answer = json!({"session_id":sid,"prompt_id":request["payload"]["prompt_id"],
        "execution_generation":request["execution_generation"],"choice":"once"});
    assert_eq!(ambient.refused("approval.respond", answer.clone()).await.reason(), Some("permission_denied"));
    let mut denial = answer;
    denial["choice"] = json!("deny");
    host.ok("approval.respond", denial).await;
    let reply = host.event("message.complete", |_| true).await["payload"].clone();
    assert_eq!(reply["status"], "complete", "{reply}");
    assert!(!work.path().join("approval.txt").exists());

    // A background job has no binding of its own, so its turn never starts.
    let job = host.ok("cron.manage", json!({"action":"create","name":"policy-job","prompt":write("job.txt"),
        "schedule":"0 9 * * *","deliver":"local"})).await;
    let job_id = job["job_id"].as_str().or_else(|| job["jobs"][0]["id"].as_str()).unwrap_or_else(|| panic!("{job}")).to_owned();
    let mut run = host.ok("cron.trigger", json!({"job_id":job_id,"request_id":"policy-job-1"})).await;
    for _ in 0..100 {
        if !matches!(run["status"].as_str(), Some("claimed" | "running")) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        run = host.ok("cron.trigger", json!({"job_id":job_id,"request_id":"policy-job-1"})).await;
    }
    assert!(model.asked("job.txt").is_empty(), "the job reached the model: {run}");
    assert_ne!(run["status"], "completed", "{run}");

    // Restart: bindings never persist, so the resumed session is unbound and refused.
    drop(host);
    drop(viewer);
    drop(ambient);
    let output = gateway.stop().await;
    let gateway = Gateway::start(home.path(), &model, true).await;
    let host = gateway.host().await;
    let described_again = host.describe().await;
    assert_ne!(described_again["authority_epoch"], described["authority_epoch"]);
    host.ok("session.resume", json!({"session_id":sid})).await;
    assert_eq!(host.policy(&sid).await["state"], "unbound");
    let refused = host.refused("prompt.submit", json!({"session_id":sid,"submission_id":"resumed-1","text":write("resumed.txt")})).await;
    assert_eq!(refused.reason(), Some("policy_required"));
    let old_generation = policy(&described, &sid, 4, json!([{"name":"write_file","source":"builtin"}]));
    assert_eq!(host.refused("session.policy.bind", json!({"session_id":sid,"policy":old_generation})).await.reason(), Some("stale_generation"));
    for path in ["unbound.txt", "direct.txt", "ambient.txt", "viewer.txt", "after-disconnect.txt", "after-config.txt", "approval.txt", "resumed.txt"] {
        assert!(!work.path().join(path).exists(), "{path} was written");
    }
    assert_eq!(ProfileSettings::load(home.path()).unwrap().approval_mode, "manual", "only the host's own config.set changed settings");
    drop(host);
    let output = output + &gateway.stop().await;

    // The host key never leaves the host: not in output, not on disk, not in any reply.
    assert!(!output.contains(HOST_KEY), "the gateway printed its host key");
    assert!(!described.to_string().contains(HOST_KEY) && !bound.to_string().contains(HOST_KEY));
    assert!(!contains_bytes(home.path(), HOST_KEY.as_bytes()), "the host key was written under the profile");
}

/// Whether any file under `root` contains `needle`.
fn contains_bytes(root: &Path, needle: &[u8]) -> bool {
    let Ok(entries) = std::fs::read_dir(root) else { return false };
    entries.flatten().any(|entry| {
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => contains_bytes(&path, needle),
            Ok(kind) if kind.is_file() => std::fs::read(&path).is_ok_and(|bytes| bytes.windows(needle.len()).any(|window| window == needle)),
            _ => false,
        }
    })
}

#[tokio::test]
async fn children_background_delegations_and_queued_turns_obey_the_live_binding() {
    let model = Model::start().await;
    let home = TempDir::new().unwrap();
    let work = TempDir::new().unwrap();
    settings(home.path(), json!({"delegation":{"default_role":"worker","roles":{"worker":{"allow_background":true}}}}));
    let gateway = Gateway::start(home.path(), &model, true).await;
    let mut host = gateway.host().await;
    let described = host.describe().await;
    let sid = host.session(work.path(), "delegating").await;

    // A child inherits the intersection: its role allows file writes, the parent policy does not.
    let bound = host.bind(&sid, policy(&described, &sid, 1, json!([
        {"name":"delegate_task","source":"delegation"}, {"name":"read_file","source":"builtin"}]))).await;
    assert_eq!(bound["state"], "active", "{bound}");
    let reply = host.turn(&sid, "delegate-1", &format!("delegate:[child-denied] {}", write("child.txt"))).await;
    assert_eq!(reply["status"], "complete", "{reply}");
    let child = model.asked("You are a subagent");
    assert!(!child.is_empty(), "the child never ran");
    let child_tools = offered(&child[0]);
    assert!(!child_tools.iter().any(|name| name == "write_file" || name == "terminal"), "child offered {child_tools:?}");
    assert!(model.tool_results().iter().any(|result| result.contains("policy_denied")));
    assert!(!work.path().join("child.txt").exists());

    // A background child keeps the binding: revoking it while the child waits refuses its call.
    let bound = host.bind(&sid, policy(&described, &sid, 2, json!([
        {"name":"delegate_task","source":"delegation"}, {"name":"write_file","source":"builtin"}]))).await;
    assert_eq!(bound["state"], "active", "{bound}");
    let reply = host.turn(&sid, "delegate-2", &format!("delegate-bg:[hold] {}", write("background.txt"))).await;
    assert_eq!(reply["status"], "complete", "{reply}");
    timeout(Duration::from_secs(30), model.hold.arrived.notified()).await.expect("background child never asked the model");
    let revoked = host.ok("session.policy.revoke", json!({"session_id":sid,"revision":2})).await;
    assert_eq!(revoked["state"], "revoked");
    let event = host.event("session.policy", |event| event["payload"]["state"] == "revoked").await;
    assert_eq!(event["payload"]["revision"], 2);
    model.hold.release.notify_one();
    let refusal = timeout(Duration::from_secs(30), async {
        loop {
            if let Some(result) = model.tool_results().into_iter().find(|result| result.contains("policy_revoked")) {
                return result;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }).await.expect("the background child's call was not refused");
    assert!(refusal.contains("policy_revoked"));
    assert!(!work.path().join("background.txt").exists());
    let refused = host.refused("prompt.submit", json!({"session_id":sid,"submission_id":"after-revoke","text":"hello"})).await;
    assert_eq!(refused.reason(), Some("policy_revoked"));
    let same_revision = policy(&described, &sid, 2, json!([{"name":"delegate_task","source":"delegation"}, {"name":"write_file","source":"builtin"}]));
    assert_eq!(host.refused("session.policy.bind", json!({"session_id":sid,"policy":same_revision})).await.reason(), Some("policy_revoked"));

    // A queued turn admitted under a binding is refused at start once that binding is revoked.
    let bound = host.bind(&sid, policy(&described, &sid, 3, json!([{"name":"write_file","source":"builtin"}]))).await;
    assert_eq!(bound["state"], "active", "{bound}");
    host.ok("prompt.submit", json!({"session_id":sid,"submission_id":"running","text":"[hold] [running]"})).await;
    timeout(Duration::from_secs(30), model.hold.arrived.notified()).await.expect("the running turn never asked the model");
    host.ok("prompt.submit", json!({"session_id":sid,"submission_id":"queued","text":format!("[queued] {}", write("queued.txt")),"queued":true})).await;
    host.ok("session.policy.revoke", json!({"session_id":sid})).await;
    model.hold.release.notify_one();
    let first = host.event("message.complete", |_| true).await;
    assert_eq!(first["payload"]["status"], "complete", "{first}");
    let second = host.event("message.complete", |_| true).await;
    assert_ne!(second["payload"]["status"], "complete", "{second}");
    assert!(model.asked("[queued]").is_empty(), "the queued turn reached the model");
    assert!(!work.path().join("queued.txt").exists());

    drop(host);
    gateway.stop().await;
}

#[test]
fn conformance_fixtures_match_the_canonical_digests() {
    let fixtures: Value = serde_json::from_str(CONFORMANCE).unwrap();
    assert_eq!(fixtures["contract"], "execution-policy-v1");
    for case in fixtures["policies"].as_array().unwrap() {
        let parsed = ExecutionPolicy::parse(&case["input"]).unwrap_or_else(|error| panic!("{}: {error:?}", case["name"]));
        assert_eq!(serde_json::to_value(&parsed).unwrap(), case["normalized"], "{}", case["name"]);
        assert_eq!(canonical_json(&case["normalized"]), case["canonical"].as_str().unwrap(), "{}", case["name"]);
        assert_eq!(parsed.digest(), case["digest"].as_str().unwrap(), "{}", case["name"]);
    }
    for case in fixtures["tools"].as_array().unwrap() {
        let tool = &case["mcp_tool"];
        let offered = json!({"type":"function","function":{
            "name":format!("{}__{}", case["prefix"].as_str().unwrap(), tool["name"].as_str().unwrap()),
            "description":tool["description"],"parameters":tool["inputSchema"],
        }});
        assert_eq!(offered, case["definition"], "{}", case["name"]);
        assert_eq!(canonical_json(&case["definition"]), case["canonical"].as_str().unwrap(), "{}", case["name"]);
        assert_eq!(digest_value(&case["definition"]), case["digest"].as_str().unwrap(), "{}", case["name"]);
    }
}

#[tokio::test]
async fn a_lost_launcher_drains_the_owner_without_duplicating_admissions() {
    let model = Model::start().await;
    let home = TempDir::new().unwrap();
    let work = TempDir::new().unwrap();
    settings(home.path(), json!({}));

    // A launcher that dies before sending the key leaves no owner behind.
    let missing = tokio::process::Command::new(env!("CARGO_BIN_EXE_hermes-gateway"))
        .args(["gateway", "run", "--port", "0", "--require-execution-policy", "--host-key-stdin", "--parent-lifetime-stdin", "--data-dir"])
        .arg(home.path())
        .env("HERMES_RUST_BASE_URL", format!("http://{}/v1", model.address))
        .env("HERMES_RUST_MODEL", "policy-fixture")
        .env_remove("HERMES_GATEWAY_EXECUTION_POLICY")
        .stdin(std::process::Stdio::null())
        .output();
    let missing = timeout(Duration::from_secs(60), missing).await.expect("an owner without a key kept running").unwrap();
    assert!(!missing.status.success());
    assert!(missing.stdout.is_empty(), "it published a listener: {}", String::from_utf8_lossy(&missing.stdout));
    assert!(owner::discover(home.path()).await.unwrap().is_none());

    let mut gateway = Gateway::start_with_parent(home.path(), &model).await;
    let mut host = gateway.host().await;
    let described = host.describe().await;
    let sid = host.session(work.path(), "parented").await;
    host.bind(&sid, policy(&described, &sid, 1, json!([{"name":"write_file","source":"builtin"}]))).await;
    let text = format!("[hold] [parented] {}", write("parented.txt"));
    let first = host.ok("prompt.submit", json!({"session_id":sid,"submission_id":"parented-1","text":text})).await;
    timeout(Duration::from_secs(30), model.hold.arrived.notified()).await.expect("the turn never reached the model");

    // The launcher dies: intake is fenced at once, the admitted turn still settles.
    gateway.lose_parent();
    let control = owner::discover(home.path()).await.unwrap().unwrap().with_host_key(HostKey::new(HOST_KEY).unwrap());
    let draining = timeout(Duration::from_secs(10), async {
        loop {
            let readiness = control.readiness().await.unwrap();
            if readiness["accepting_work"] == false {
                return readiness;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }).await.expect("the owner kept accepting work after its launcher closed");
    assert_eq!(draining["state"], "draining", "{draining}");
    let fenced = host.refused("prompt.submit", json!({"session_id":sid,"submission_id":"parented-2","text":write("fenced.txt")})).await;
    assert_eq!(fenced.reason(), Some("owner_draining"));
    model.hold.release.notify_one();
    let reply = host.event("message.complete", |_| true).await["payload"].clone();
    assert_eq!(reply["status"], "complete", "{reply}");
    drop(host);
    let (status, output) = gateway.exited().await;
    assert!(status.success(), "{status:?}: {output}");
    assert!(output.contains("The launcher closed standard input"), "{output}");
    assert!(owner::discover(home.path()).await.unwrap().is_none(), "the owner left a live endpoint");
    assert!(work.path().join("parented.txt").exists());
    assert!(!work.path().join("fenced.txt").exists());

    // After a restart the settled submission reconciles to its receipt and runs nothing again.
    let asked = |model: &Model| model.asked("[parented]").into_iter()
        .filter(|request| request["messages"].as_array().and_then(|messages| messages.last()).is_some_and(|message| message["role"] == "user"))
        .count();
    assert_eq!(asked(&model), 1);
    let gateway = Gateway::start(home.path(), &model, true).await;
    let host = gateway.host().await;
    host.ok("session.resume", json!({"session_id":sid})).await;
    let again = host.ok("prompt.submit", json!({"session_id":sid,"submission_id":"parented-1","text":text})).await;
    assert_eq!(again["admission_id"], first["admission_id"], "{again}");
    let refused = host.refused("prompt.submit", json!({"session_id":sid,"submission_id":"parented-2","text":write("fenced.txt")})).await;
    assert_eq!(refused.reason(), Some("policy_required"), "the fenced submission was never admitted");
    assert_eq!(asked(&model), 1, "the settled turn reached the model again");
    assert!(!work.path().join("fenced.txt").exists());
    drop(host);
    gateway.stop().await;
}
