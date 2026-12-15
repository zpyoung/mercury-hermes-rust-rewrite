//! The managed gateway in hard-budget mode (`quirky-spend-grant-v1`, `quirky-native-providers-v1`),
//! as Quirky launches it.
//!
//! The provider is a loopback relay fixture at the path Quirky serves (`/v1/messages`,
//! `/v1/chat/completions`, or `/v1/responses`), and the launch environment names it in both
//! `HERMES_RUST_BASE_URL` and `QUIRKY_SPEND_RELAY`. The host is the private control-socket client.
//! Run with `cargo test -p hermes-gateway --features quirky-managed --test spend_grant`.
#![cfg(feature = "quirky-managed")]

use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use hermes_gateway::{
    HostKey,
    client::{ClientError, ClientMessage, ClientOptions, GatewayClient},
    owner,
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::TcpListener,
    process::{Child, Command},
    task::JoinHandle,
    time::timeout,
};

const FIXTURE: &str = include_str!("fixtures/quirky-spend-grant-v1.json");
const HOST_KEY: &str = "spend-grant-fixture-host-key-0123456789abcdef";
const ROUTE_TOKEN: &str = "route-token-fixture-0123456789abcdef";
const PREFIX: &str = "/r/0123456789abcdef0123456789abcdef";
const ROUTE: &str = "/r/0123456789abcdef0123456789abcdef/v1/messages";
const GRANT: &str = "Qm9ndXNHcmFudFRva2VuRm9yVGVzdHNPbmx5MDAwMDA";

type Seen = Arc<Mutex<Vec<(BTreeMap<String, String>, Value)>>>;

struct Relay {
    url: String,
    seen: Seen,
    task: JoinHandle<()>,
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.task.abort();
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

fn sse_body(events: Vec<String>) -> Response {
    let body: String = events.into_iter().map(|line| format!("{line}\n\n")).collect();
    ([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

fn chat_text(text: &str) -> Response {
    sse_body(vec![
        format!("data: {}", json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":"stop"}],"usage":{"prompt_tokens":5,"completion_tokens":3}})),
        "data: [DONE]".into(),
    ])
}

fn chat_tool_with_reasoning(id: &str, name: &str, reasoning: &str) -> Response {
    sse_body(vec![
        format!("data: {}", json!({"choices":[{"index":0,"delta":{"reasoning_content":reasoning,"tool_calls":[{"index":0,"id":id,"type":"function","function":{"name":name,"arguments":"{}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":7,"completion_tokens":4}})),
        "data: [DONE]".into(),
    ])
}

fn responses_text(text: &str) -> Response {
    sse_body(vec![
        format!("data: {}", json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":text}]}})),
        format!("data: {}", json!({"type":"response.completed","response":{"usage":{"input_tokens":8,"output_tokens":3,"input_tokens_details":{"cached_tokens":2}},"output":[{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":text}]}]}})),
    ])
}

fn responses_tool_with_reasoning(id: &str, name: &str, encrypted: &str) -> Response {
    sse_body(vec![
        format!("data: {}", json!({"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","encrypted_content":encrypted}})),
        format!("data: {}", json!({"type":"response.output_item.done","output_index":1,"item":{"type":"message","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":"Thinking."}]}})),
        format!("data: {}", json!({"type":"response.output_item.done","output_index":2,"item":{"type":"function_call","call_id":id,"name":name,"arguments":"{}"}})),
        format!("data: {}", json!({"type":"response.completed","response":{"usage":{"input_tokens":9,"output_tokens":4},"output":[]}})),
    ])
}

fn spend_refusal_response() -> Response {
    let mut refusal: Value = serde_json::from_str::<Value>(FIXTURE).unwrap()["refusal"]["body_example"].clone();
    refusal["error"]["quirky_spend_refusal"] = json!("limit-reached");
    (StatusCode::FORBIDDEN, Json(refusal)).into_response()
}

async fn relay(State(seen): State<Seen>, uri: axum::http::Uri, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let headers = headers.iter()
        .map(|(name, value)| (name.as_str().to_owned(), value.to_str().unwrap_or_default().to_owned()))
        .collect();
    seen.lock().unwrap().push((headers, body.clone()));
    let path = uri.path();
    let whole = body.to_string();
    let newest_message = body["messages"].as_array().and_then(|messages| messages.last()).cloned().unwrap_or(Value::Null);
    let newest_input = body["input"].as_array().and_then(|input| input.last()).cloned().unwrap_or(Value::Null);
    let newest_text = if path.ends_with("/v1/responses") {
        newest_input["content"].to_string()
    } else {
        newest_message["content"].to_string()
    };
    let answers_tool = if path.ends_with("/v1/responses") {
        newest_input["type"] == "function_call_output"
    } else if path.ends_with("/v1/chat/completions") {
        newest_message["role"] == "tool"
    } else {
        newest_message["content"].as_array().into_iter().flatten().any(|part| part["type"] == "tool_result")
    };

    if whole.contains("You compress the earlier part") {
        return if path.ends_with("/v1/chat/completions") {
            chat_text("SUMMARY-OF-EARLIER-TURNS")
        } else if path.ends_with("/v1/responses") {
            responses_text("SUMMARY-OF-EARLIER-TURNS")
        } else {
            messages_reply("SUMMARY-OF-EARLIER-TURNS")
        };
    }
    if newest_text.contains("[refuse]") {
        return spend_refusal_response();
    }
    if newest_text.contains("[overflow]") && !whole.contains("SUMMARY-OF-EARLIER-TURNS") {
        return (StatusCode::PAYLOAD_TOO_LARGE, Json(json!({"type":"error","error":{"type":"request_too_large","message":"too large"}}))).into_response();
    }
    if answers_tool {
        return if path.ends_with("/v1/chat/completions") {
            chat_text("Done after tool.")
        } else if path.ends_with("/v1/responses") {
            responses_text("Done after tool.")
        } else {
            messages_reply("Done after tool.")
        };
    }
    if newest_text.contains("[tool]") {
        if path.ends_with("/v1/chat/completions") {
            return chat_tool_with_reasoning("call_chat_1", "get_current_time", "chat-thought-1");
        } else if path.ends_with("/v1/responses") {
            return responses_tool_with_reasoning("call_resp_1", "get_current_time", "encrypted-resp-1");
        }
    }
    if path.ends_with("/v1/chat/completions") {
        chat_text("Relayed chat.")
    } else if path.ends_with("/v1/responses") {
        responses_text("Relayed responses.")
    } else {
        messages_reply("Relayed.")
    }
}

impl Relay {
    async fn start() -> Self {
        Self::start_on(ROUTE).await
    }

    async fn start_on(route: &str) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let url = format!("http://{}{route}", listener.local_addr().unwrap());
        let seen = Seen::default();
        let state = seen.clone();
        let route_owned = route.to_owned();
        let task = tokio::spawn(async move {
            axum::serve(listener, Router::new().route(&route_owned, post(relay)).with_state(state)).await.unwrap();
        });
        Self { url, seen, task }
    }

    fn requests(&self) -> Vec<(BTreeMap<String, String>, Value)> {
        self.seen.lock().unwrap().clone()
    }
}

struct Gateway {
    process: Child,
    home: std::path::PathBuf,
}

fn command(home: &Path, relay: &Relay, spend_relay: Option<&str>) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes-gateway"));
    command.args(["gateway", "run", "--port", "0", "--data-dir"]).arg(home).arg("--host-key-stdin")
        .env("HERMES_RUST_BASE_URL", &relay.url)
        .env("HERMES_RUST_MODEL", "claude-fixture")
        .env("HERMES_RUST_API_KEY", ROUTE_TOKEN)
        .env_remove("HERMES_RUST_GATEWAY_TOKEN")
        .env_remove("HERMES_RUST_MCP_URL")
        .env_remove("HERMES_GATEWAY_EXECUTION_POLICY")
        .env_remove("QUIRKY_SPEND_RELAY")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if let Some(spend_relay) = spend_relay {
        command.env("QUIRKY_SPEND_RELAY", spend_relay);
    }
    command
}

impl Gateway {
    async fn start(home: &Path, relay: &Relay, spend_relay: Option<&str>) -> Self {
        let mut process = command(home, relay, spend_relay).spawn().unwrap();
        let mut stdin = process.stdin.take().unwrap();
        stdin.write_all(format!("{HOST_KEY}\n").as_bytes()).await.unwrap();
        drop(stdin);
        let mut line = String::new();
        let mut stdout = BufReader::new(process.stdout.take().unwrap());
        timeout(Duration::from_secs(60), stdout.read_line(&mut line)).await.expect("gateway did not publish its listener").unwrap();
        assert!(line.contains("http_url"), "{line}");
        tokio::spawn(async move {
            let mut rest = String::new();
            let _ = stdout.read_to_string(&mut rest).await;
        });
        Self { process, home: home.to_owned() }
    }

    /// Launch with `spend_relay` and return what the gateway said when it refused to start.
    async fn refused(home: &Path, relay: &Relay, spend_relay: &str) -> String {
        let mut process = command(home, relay, Some(spend_relay)).spawn().unwrap();
        let mut stdin = process.stdin.take().unwrap();
        stdin.write_all(format!("{HOST_KEY}\n").as_bytes()).await.unwrap();
        drop(stdin);
        let output = timeout(Duration::from_secs(60), process.wait_with_output()).await.expect("gateway did not exit").unwrap();
        assert!(!output.status.success(), "the gateway started with QUIRKY_SPEND_RELAY={spend_relay}");
        String::from_utf8_lossy(&output.stderr).into_owned()
    }

    async fn host(&self) -> Host {
        let control = owner::discover(&self.home).await.unwrap().expect("owner control socket")
            .with_host_key(HostKey::new(HOST_KEY).unwrap());
        let client = GatewayClient::new(ClientOptions::default());
        let events = client.subscribe();
        control.connect(&client).await.unwrap();
        Host { client, events }
    }

    async fn stop(mut self) {
        owner::discover(&self.home).await.unwrap().unwrap().with_host_key(HostKey::new(HOST_KEY).unwrap()).stop().await.unwrap();
        timeout(Duration::from_secs(30), self.process.wait()).await.expect("gateway did not exit").unwrap();
    }
}

struct Host {
    client: GatewayClient,
    events: tokio::sync::broadcast::Receiver<ClientMessage>,
}

impl Drop for Host {
    fn drop(&mut self) {
        self.client.close();
    }
}

impl Host {
    async fn ok(&self, method: &str, params: Value) -> Value {
        self.client.request(method, params).await.unwrap_or_else(|error| panic!("{method}: {error:?}"))
    }

    async fn refused(&self, method: &str, params: Value) -> ClientError {
        match self.client.request(method, params).await {
            Ok(value) => panic!("{method} unexpectedly succeeded: {value}"),
            Err(error) => error,
        }
    }

    async fn completed(&mut self) -> Value {
        timeout(Duration::from_secs(60), async {
            loop {
                match self.events.recv().await {
                    Ok(ClientMessage::Event(event)) if event["type"] == "message.complete" => return event["payload"].clone(),
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(error) => panic!("event stream closed: {error}"),
                }
            }
        }).await.expect("the turn did not complete")
    }

    async fn completed_with_usage(&mut self) -> (Value, Vec<Value>) {
        let mut usages = Vec::new();
        let payload = timeout(Duration::from_secs(60), async {
            loop {
                match self.events.recv().await {
                    Ok(ClientMessage::Event(event)) if event["type"] == "session.usage" => {
                        usages.push(event["payload"]["usage"].clone());
                    }
                    Ok(ClientMessage::Event(event)) if event["type"] == "message.complete" => return event["payload"].clone(),
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(error) => panic!("event stream closed: {error}"),
                }
            }
        }).await.expect("the turn did not complete");
        (payload, usages)
    }

    /// A session bound to the listed tools, which a managed gateway needs before any turn.
    async fn session_with_tools(&self, described: &Value, cwd: &Path, tools: Value) -> String {
        let sid = self.ok("session.create", json!({"title":"spend","cwd":cwd})).await["session_id"].as_str().unwrap().to_owned();
        let policy = json!({"version":1,"policy_id":format!("quirky-{sid}"),"revision":1,"actor":"quirky-supervisor",
            "role":"reviewer","profile":described["profile_id"],"session":sid,
            "gateway_generation":described["authority_epoch"],"tools":tools});
        let bound = self.ok("session.policy.bind", json!({"session_id":sid,"policy":policy})).await;
        assert_eq!(bound["state"], "active", "{bound}");
        sid
    }

    /// A session bound to an empty tool policy, which a managed gateway needs before any turn.
    async fn session(&self, described: &Value, cwd: &Path) -> String {
        self.session_with_tools(described, cwd, json!([])).await
    }
}

#[tokio::test]
async fn a_managed_gateway_in_hard_budget_mode_attributes_and_bounds_every_model_request() {
    let relay = Relay::start().await;
    let home = TempDir::new().unwrap();
    let work = TempDir::new().unwrap();
    let gateway = Gateway::start(home.path(), &relay, Some(&relay.url)).await;
    let mut host = gateway.host().await;
    let fixture: Value = serde_json::from_str(FIXTURE).unwrap();

    let described = host.ok("runtime.describe", json!({})).await;
    let capabilities = described["capabilities"].as_array().unwrap();
    assert!(capabilities.contains(&fixture["describe"]["capabilities_includes"]), "{described}");
    assert!(capabilities.contains(&json!("quirky-native-providers-v1")), "{described}");
    let mut budget = fixture["describe"]["budget"].clone();
    budget.as_object_mut().unwrap().remove("mode_values");
    assert_eq!(described["budget"], budget);

    let sid = host.session(&described, work.path()).await;
    let receipt = host.ok("prompt.submit", json!({"session_id":sid,"submission_id":"metered-1","text":"Hello relay.","spend_grant":GRANT})).await;
    let admission = receipt["admission_id"].as_str().unwrap().to_owned();
    assert_eq!(host.completed().await["status"], "complete");
    let granted: Vec<_> = relay.requests().into_iter().filter(|(headers, _)| headers.contains_key("x-quirky-spend-grant")).collect();
    assert!(!granted.is_empty());
    for (headers, body) in &granted {
        assert_eq!(headers["x-quirky-spend-grant"], GRANT);
        assert_eq!(headers["x-quirky-session"], sid);
        assert_eq!(headers["x-quirky-admission"], admission);
        assert_eq!(headers["x-quirky-call-kind"], "turn");
        assert_eq!(headers["x-api-key"], ROUTE_TOKEN);
        assert!(!body.to_string().contains(GRANT));
    }
    assert!(relay.requests().iter().all(|(headers, _)| headers.contains_key("x-quirky-spend-grant")),
        "a hard-budget gateway sent an ungranted request: {:?}", relay.requests());

    // Ungranted work is refused before any request: a prompt without a grant, and the host's own utility call.
    let before = relay.requests().len();
    let ungranted = host.refused("prompt.submit", json!({"session_id":sid,"submission_id":"metered-2","text":"No grant."})).await;
    assert_eq!(ungranted.reason(), Some("spend_grant_required"));
    let oneshot = host.refused("llm.oneshot", json!({"input":"Title this chat"})).await;
    assert!(format!("{oneshot:?}").contains("spend_grant_required"), "{oneshot:?}");
    assert_eq!(relay.requests().len(), before, "ungranted work reached the relay");

    // The relay's refusal ends the turn once, with its code visible.
    let refused = host.ok("prompt.submit", json!({"session_id":sid,"submission_id":"metered-3","text":"[refuse] Spend it all.","spend_grant":GRANT})).await;
    let failed = host.completed().await;
    assert_ne!(failed["status"], "complete", "{failed}");
    assert!(failed.to_string().contains("spend_refused: limit-reached"), "{failed}");
    let attempts = relay.requests().iter().filter(|(headers, _)| headers.get("x-quirky-admission") == refused["admission_id"].as_str().map(str::to_owned).as_ref()).count();
    assert_eq!(attempts, 1, "a refusal is neither retried nor sent elsewhere");
    gateway.stop().await;
}

#[tokio::test]
async fn a_managed_gateway_without_a_relay_is_in_mode_off() {
    let relay = Relay::start().await;
    let home = TempDir::new().unwrap();
    let work = TempDir::new().unwrap();
    let gateway = Gateway::start(home.path(), &relay, None).await;
    let mut host = gateway.host().await;
    let described = host.ok("runtime.describe", json!({})).await;
    assert_eq!(described["budget"]["mode"], "off", "{described}");
    let sid = host.session(&described, work.path()).await;
    let refused = host.refused("prompt.submit", json!({"session_id":sid,"submission_id":"off-1","text":"Hello.","spend_grant":GRANT})).await;
    assert_eq!(refused.reason(), Some("spend_grant_unsupported"));
    host.ok("prompt.submit", json!({"session_id":sid,"submission_id":"off-2","text":"Hello."})).await;
    assert_eq!(host.completed().await["status"], "complete");
    assert!(relay.requests().iter().all(|(headers, _)| !headers.keys().any(|name| name.starts_with("x-quirky-"))));
    gateway.stop().await;
}

#[tokio::test]
async fn a_relay_that_is_not_the_provider_or_not_loopback_or_wrong_wire_stops_the_launch() {
    let relay = Relay::start().await;
    let other_prefix = relay.url.replacen(PREFIX, "/r/fedcba9876543210fedcba9876543210", 1);
    let chat_wire = relay.url.replacen("/v1/messages", "/v1/chat/completions", 1);
    let responses_wire = relay.url.replacen("/v1/messages", "/v1/responses", 1);
    let bare_messages = relay.url.replacen("/v1/messages", "/messages", 1);
    let trailing_slash = format!("{}/", relay.url);
    for (spend_relay, why) in [
        (other_prefix.as_str(), "must equal the provider base URL"),
        (chat_wire.as_str(), "must equal the provider base URL"),
        (responses_wire.as_str(), "must equal the provider base URL"),
        (bare_messages.as_str(), "is not a valid spend relay"),
        (trailing_slash.as_str(), "is not a valid spend relay"),
        ("http://localhost:9/v1/messages", "is not a valid spend relay"),
        ("http://localhost:9/v1/chat/completions", "is not a valid spend relay"),
        ("http://localhost:9/v1/responses", "is not a valid spend relay"),
        ("https://127.0.0.1:9/v1/responses", "is not a valid spend relay"),
        ("http://127.0.0.1:9/v1/responses/", "is not a valid spend relay"),
        ("http://127.0.0.1:9/responses", "is not a valid spend relay"),
        ("http://127.0.0.1:9/chat/completions", "is not a valid spend relay"),
    ] {
        let home = TempDir::new().unwrap();
        let output = Gateway::refused(home.path(), &relay, spend_relay).await;
        assert!(output.contains(why), "{spend_relay}: {output}");
    }
    // A non-auto provider kind cannot be paired with QUIRKY_SPEND_RELAY.
    let chat_relay = Relay::start_on(&format!("{PREFIX}/v1/chat/completions")).await;
    let home = TempDir::new().unwrap();
    let mut proc_cmd = command(home.path(), &chat_relay, Some(&chat_relay.url));
    proc_cmd.env("HERMES_RUST_PROVIDER_KIND", "opencode_go");
    let mut child = proc_cmd.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(format!("{HOST_KEY}\n").as_bytes()).await.unwrap();
    drop(stdin);
    let output = timeout(Duration::from_secs(60), child.wait_with_output()).await.unwrap().unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("default provider kind"), "{stderr}");
    assert!(relay.requests().is_empty());
    assert!(chat_relay.requests().is_empty());
}

#[tokio::test]
async fn managed_gateway_supports_chat_completions_relay_with_tools_reasoning_usage_compaction_and_refusal() {
    let route = format!("{PREFIX}/v1/chat/completions");
    let relay = Relay::start_on(&route).await;
    let home = TempDir::new().unwrap();
    let work = TempDir::new().unwrap();
    let gateway = Gateway::start(home.path(), &relay, Some(&relay.url)).await;
    let mut host = gateway.host().await;
    let described = host.ok("runtime.describe", json!({})).await;
    assert!(described["capabilities"].as_array().unwrap().contains(&json!("quirky-native-providers-v1")), "{described}");

    let sid = host.session_with_tools(&described, work.path(), json!([{"name":"get_current_time","source":"builtin"}])).await;
    let tool_receipt = host.ok("prompt.submit", json!({"session_id":sid,"submission_id":"chat-tool-1","text":"[tool] check time","spend_grant":GRANT})).await;
    let tool_adm = tool_receipt["admission_id"].as_str().unwrap().to_owned();
    let (done, usages) = host.completed_with_usage().await;
    assert_eq!(done["status"], "complete", "{done}");
    assert_eq!(done["text"], "Done after tool.");
    assert!(!usages.is_empty(), "expected stream usage events");

    let reqs: Vec<_> = relay.requests().into_iter()
        .filter(|(headers, _)| headers.get("x-quirky-admission") == Some(&tool_adm))
        .collect();
    assert_eq!(reqs.len(), 2, "{reqs:#?}");
    for (headers, body) in &reqs {
        assert_eq!(headers["authorization"], format!("Bearer {ROUTE_TOKEN}"));
        assert!(!headers.contains_key("x-api-key"));
        assert_eq!(headers["x-quirky-spend-grant"], GRANT);
        assert_eq!(headers["x-quirky-call-kind"], "turn");
        assert!(!body.to_string().contains(GRANT));
    }
    let assistant_msg = reqs[1].1["messages"].as_array().unwrap().iter().find(|m| m["role"] == "assistant").unwrap();
    assert_eq!(assistant_msg["reasoning_content"], "chat-thought-1");
    assert_eq!(assistant_msg["tool_calls"][0]["id"], "call_chat_1");

    // Compaction attributes as compaction and retries as a new turn call.
    let big = "earlier context ".repeat(500);
    for index in 0..3 {
        host.ok("prompt.submit", json!({"session_id":sid,"submission_id":format!("chat-pad-{index}"),"text":format!("pad {index}: {big}"),"spend_grant":GRANT})).await;
        assert_eq!(host.completed().await["status"], "complete");
    }
    let overflow_receipt = host.ok("prompt.submit", json!({"session_id":sid,"submission_id":"chat-overflow","text":"[overflow] continue","spend_grant":GRANT})).await;
    let overflow_adm = overflow_receipt["admission_id"].as_str().unwrap().to_owned();
    assert_eq!(host.completed().await["status"], "complete");
    let overflow_reqs: Vec<_> = relay.requests().into_iter()
        .filter(|(headers, _)| headers.get("x-quirky-admission") == Some(&overflow_adm))
        .collect();
    assert!(overflow_reqs.iter().any(|(h, _)| h["x-quirky-call-kind"] == "compaction"), "{overflow_reqs:#?}");
    let turn_ids: Vec<_> = overflow_reqs.iter().filter(|(h, _)| h["x-quirky-call-kind"] == "turn")
        .map(|(h, _)| h["x-quirky-call-id"].as_str()).collect();
    assert!(turn_ids.len() >= 2 && turn_ids.first() != turn_ids.last());

    // 403 spend refusal ends the admission without retry.
    let refused = host.ok("prompt.submit", json!({"session_id":sid,"submission_id":"chat-refuse","text":"[refuse] stop","spend_grant":GRANT})).await;
    let failed = host.completed().await;
    assert!(failed.to_string().contains("spend_refused: limit-reached"), "{failed}");
    let refused_count = relay.requests().iter()
        .filter(|(h, _)| h.get("x-quirky-admission") == refused["admission_id"].as_str().map(str::to_owned).as_ref())
        .count();
    assert_eq!(refused_count, 1);
    gateway.stop().await;
}

#[tokio::test]
async fn managed_gateway_supports_responses_relay_with_tools_reasoning_usage_compaction_and_refusal() {
    let route = format!("{PREFIX}/v1/responses");
    let relay = Relay::start_on(&route).await;
    let home = TempDir::new().unwrap();
    let work = TempDir::new().unwrap();
    let gateway = Gateway::start(home.path(), &relay, Some(&relay.url)).await;
    let mut host = gateway.host().await;
    let described = host.ok("runtime.describe", json!({})).await;
    assert!(described["capabilities"].as_array().unwrap().contains(&json!("quirky-native-providers-v1")), "{described}");

    let sid = host.session_with_tools(&described, work.path(), json!([{"name":"get_current_time","source":"builtin"}])).await;
    let tool_receipt = host.ok("prompt.submit", json!({"session_id":sid,"submission_id":"resp-tool-1","text":"[tool] check time","spend_grant":GRANT})).await;
    let tool_adm = tool_receipt["admission_id"].as_str().unwrap().to_owned();
    let (done, usages) = host.completed_with_usage().await;
    assert_eq!(done["status"], "complete", "{done}");
    assert!(done["text"].as_str().unwrap_or_default().contains("Done after tool."), "{done}");
    assert!(!usages.is_empty(), "expected stream usage events");

    let reqs: Vec<_> = relay.requests().into_iter()
        .filter(|(headers, _)| headers.get("x-quirky-admission") == Some(&tool_adm))
        .collect();
    assert_eq!(reqs.len(), 2, "{reqs:#?}");
    for (headers, body) in &reqs {
        assert_eq!(headers["authorization"], format!("Bearer {ROUTE_TOKEN}"));
        assert!(!headers.contains_key("x-api-key"));
        assert_eq!(headers["x-quirky-spend-grant"], GRANT);
        assert_eq!(headers["x-quirky-call-kind"], "turn");
        assert!(!body.to_string().contains(GRANT));
    }
    let input = reqs[1].1["input"].as_array().unwrap();
    assert!(input.iter().any(|item| item["type"] == "reasoning" && item["encrypted_content"] == "encrypted-resp-1"), "{input:#?}");
    assert!(input.iter().any(|item| item["type"] == "message" && item["phase"] == "commentary"), "{input:#?}");
    assert!(input.iter().any(|item| item["type"] == "function_call" && item["call_id"] == "call_resp_1"), "{input:#?}");
    assert!(input.iter().any(|item| item["type"] == "function_call_output" && item["call_id"] == "call_resp_1"), "{input:#?}");

    // Compaction attributes as compaction and retries as a new turn call.
    let big = "earlier context ".repeat(500);
    for index in 0..3 {
        host.ok("prompt.submit", json!({"session_id":sid,"submission_id":format!("resp-pad-{index}"),"text":format!("pad {index}: {big}"),"spend_grant":GRANT})).await;
        assert_eq!(host.completed().await["status"], "complete");
    }
    let overflow_receipt = host.ok("prompt.submit", json!({"session_id":sid,"submission_id":"resp-overflow","text":"[overflow] continue","spend_grant":GRANT})).await;
    let overflow_adm = overflow_receipt["admission_id"].as_str().unwrap().to_owned();
    assert_eq!(host.completed().await["status"], "complete");
    let overflow_reqs: Vec<_> = relay.requests().into_iter()
        .filter(|(headers, _)| headers.get("x-quirky-admission") == Some(&overflow_adm))
        .collect();
    assert!(overflow_reqs.iter().any(|(h, _)| h["x-quirky-call-kind"] == "compaction"), "{overflow_reqs:#?}");
    let turn_ids: Vec<_> = overflow_reqs.iter().filter(|(h, _)| h["x-quirky-call-kind"] == "turn")
        .map(|(h, _)| h["x-quirky-call-id"].as_str()).collect();
    assert!(turn_ids.len() >= 2 && turn_ids.first() != turn_ids.last());

    // 403 spend refusal ends the admission without retry.
    let refused = host.ok("prompt.submit", json!({"session_id":sid,"submission_id":"resp-refuse","text":"[refuse] stop","spend_grant":GRANT})).await;
    let failed = host.completed().await;
    assert!(failed.to_string().contains("spend_refused: limit-reached"), "{failed}");
    let refused_count = relay.requests().iter()
        .filter(|(h, _)| h.get("x-quirky-admission") == refused["admission_id"].as_str().map(str::to_owned).as_ref())
        .count();
    assert_eq!(refused_count, 1);
    gateway.stop().await;
}
