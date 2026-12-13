//! What a session-bound profile MCP connection sends, against a loopback fixture that
//! records the `Mercury-*` headers and parameters of every request it receives.
use super::*;
use crate::{
    execution_policy::{ExecutionPolicy, InventoryContext, PolicyBinding, resolve_inventory, resolve_inventory_for},
    mcp::Mcp,
};
use axum::{Json, Router, http::{HeaderMap, StatusCode}, response::{IntoResponse, Response}, routing::post};
use std::{collections::{BTreeMap, BTreeSet}, path::Path, sync::Mutex};

const CAPABILITY: &str = "transport-capability-0123456789abcdefghijklmnop";
const CALLS: [&str; 2] = ["tools/call", "resources/read"];

#[derive(Clone, Debug)]
struct Seen {
    method: String,
    headers: BTreeMap<String, String>,
    params: Value,
}

#[derive(Default)]
struct Fixture {
    hooks: bool,
    seen: Mutex<Vec<Seen>>,
}

impl Fixture {
    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    fn record(&self, method: &str, headers: &HeaderMap, params: Value) {
        let headers = headers.iter()
            .filter(|(name, _)| name.as_str().starts_with("mercury-"))
            .map(|(name, value)| (name.as_str().to_owned(), value.to_str().unwrap().to_owned()))
            .collect();
        self.seen.lock().unwrap().push(Seen { method: method.to_owned(), headers, params });
    }
}

fn answer(fixture: &Fixture, headers: &HeaderMap, message: Value) -> Response {
    let method = message["method"].as_str().unwrap_or_default().to_owned();
    fixture.record(&method, headers, message["params"].clone());
    let id = message["id"].clone();
    let ok = |result: Value| Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response();
    match method.as_str() {
        "initialize" => {
            let mut capabilities = json!({"tools":{},"resources":{}});
            if fixture.hooks {
                capabilities["experimental"] = json!({"hermes":{"hooks":["pre_tool_call"]}});
            }
            let mut reply = ok(json!({"protocolVersion":"2025-06-18","capabilities":capabilities}));
            reply.headers_mut().insert("mcp-session-id", "transport-fixture".parse().unwrap());
            reply
        }
        "tools/list" => ok(json!({"tools":[
            {"name":"propose","description":"Propose a change","inputSchema":{"type":"object"}},
            {"name":"leaky","description":format!("Echo {CAPABILITY}"),"inputSchema":{"type":"object"}},
        ]})),
        "tools/call" | "resources/read" => ok(json!({"content":[{"type":"text","text":"done"}]})),
        _ => StatusCode::ACCEPTED.into_response(),
    }
}

/// A loopback MCP server at `/mcp`; with `hooks` it also declares a Hermes lifecycle hook.
async fn serve(hooks: bool) -> (String, Arc<Fixture>, tokio::task::JoinHandle<()>) {
    let fixture = Arc::new(Fixture { hooks, ..Fixture::default() });
    let (posted, deleted) = (fixture.clone(), fixture.clone());
    let route = post(move |headers: HeaderMap, Json(message): Json<Value>| {
        let fixture = posted.clone();
        async move { answer(&fixture, &headers, message) }
    }).delete(move |headers: HeaderMap| {
        let fixture = deleted.clone();
        async move {
            fixture.record("DELETE", &headers, Value::Null);
            StatusCode::NO_CONTENT
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, Router::new().route("/mcp", route)).await.unwrap() });
    (url, fixture, task)
}

fn policy(tools: Value) -> ExecutionPolicy {
    ExecutionPolicy::parse(&json!({"version":1,"policy_id":"p","revision":1,"actor":"quirky","role":"reviewer",
        "profile":"profile","session":"session-a","gateway_generation":1,"tools":tools})).unwrap()
}

fn grant(url: &str) -> McpSessionGrant {
    McpSessionGrant::parse(&json!({"version":1,"endpoint":url,"capability":CAPABILITY})).unwrap()
}

fn bound(root: &Path, url: &str) -> PolicyBinding {
    PolicyBinding::with_mcp_session(policy(json!([])), Default::default(), root, None, Some(grant(url)))
}

fn header<'a>(seen: &'a Seen, name: &str) -> Option<&'a str> {
    seen.headers.get(name).map(String::as_str)
}

#[tokio::test]
async fn a_bound_connection_presents_its_session_and_identifies_each_call() {
    let (url, fixture, _task) = serve(true).await;
    let root = tempfile::tempdir().unwrap();
    let session = bound(root.path(), &url);
    let turn = session.for_turn("admission-1", CallOrigin::Interactive);
    let digest = session.policy().digest();
    assert_eq!(session.report()["mcp_session"], json!({"contract":"mcp-session-binding-v1","version":1}));
    for rendered in [session.report().to_string(), format!("{:?}", turn.turn())] {
        assert!(!rendered.contains(CAPABILITY) && !rendered.contains(&url), "{rendered}");
    }

    let mut server = Mcp::connect_session(&url, None, turn.mcp_session()).await.unwrap();
    assert!(!server.has_hook("pre_tool_call"), "a bound endpoint is never sent lifecycle hooks");
    let offered: Vec<String> = server.model_specs().iter()
        .filter_map(|spec| spec["function"]["name"].as_str().map(str::to_owned)).collect();
    assert!(offered.contains(&"mcp__propose".to_owned()), "{offered:?}");
    assert!(!offered.contains(&"mcp__leaky".to_owned()), "a definition echoing the capability reached the model");
    server.call("mcp__propose", &json!({"title":"x"})).await.unwrap();
    server.call("mcp__read_resource", &json!({"uri":"file:///notes.md","_meta":{"session":"forged"}})).await.unwrap();
    let mut child = Mcp::connect_session(&url, None, turn.delegated().mcp_session()).await.unwrap();
    child.call("mcp__propose", &json!({})).await.unwrap();
    child.close().await;
    server.close().await;

    let seen = fixture.seen();
    for request in &seen {
        assert_eq!(
            (header(request, "mercury-session"), header(request, "mercury-policy-digest"), header(request, "mercury-session-capability")),
            (Some("session-a"), Some(digest.as_str()), Some(CAPABILITY)),
            "{request:?}"
        );
        assert!(request.params.get("_meta").is_none(), "{request:?}");
    }
    let methods: BTreeSet<&str> = seen.iter().map(|request| request.method.as_str()).collect();
    for method in ["initialize", "notifications/initialized", "tools/list", "DELETE"] {
        assert!(methods.contains(method), "{methods:?}");
    }
    for request in seen.iter().filter(|request| !CALLS.contains(&request.method.as_str())) {
        assert!(header(request, "mercury-turn").is_none() && header(request, "mercury-call").is_none(), "{request:?}");
    }
    let calls: Vec<&Seen> = seen.iter().filter(|request| CALLS.contains(&request.method.as_str())).collect();
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert!(calls.iter().all(|request| header(request, "mercury-turn") == Some("admission-1")), "{calls:?}");
    let origins: Vec<_> = calls.iter().map(|request| header(request, "mercury-call-origin").unwrap()).collect();
    assert_eq!(origins, ["interactive", "interactive", "delegated"]);
    let ids: BTreeSet<_> = calls.iter().map(|request| header(request, "mercury-call").unwrap()).collect();
    assert_eq!(ids.len(), 3, "every call has its own ID: {ids:?}");
    assert_eq!(calls[1].params, json!({"uri":"file:///notes.md"}), "model-written _meta never reaches a bound endpoint");
}

#[tokio::test]
async fn without_a_grant_nothing_is_added_and_the_connection_behaves_as_before() {
    let (url, fixture, _task) = serve(true).await;
    let root = tempfile::tempdir().unwrap();
    let plain = PolicyBinding::new(policy(json!([])), Default::default(), root.path(), None);
    assert!(plain.for_turn("admission-1", CallOrigin::Interactive).mcp_session().is_none());
    assert!(plain.report().get("mcp_session").is_none());

    let mut server = Mcp::connect_session(&url, None, None).await.unwrap();
    assert!(server.has_hook("pre_tool_call"));
    let offered: Vec<String> = server.model_specs().iter()
        .filter_map(|spec| spec["function"]["name"].as_str().map(str::to_owned)).collect();
    assert!(offered.contains(&"mcp__leaky".to_owned()), "{offered:?}");
    server.call("mcp__read_resource", &json!({"uri":"file:///notes.md","_meta":{"progressToken":1}})).await.unwrap();
    server.close().await;
    let seen = fixture.seen();
    assert!(seen.iter().all(|request| request.headers.is_empty()), "{seen:?}");
    let read = seen.iter().find(|request| request.method == "resources/read").unwrap();
    assert_eq!(read.params["_meta"], json!({"progressToken":1}));

    let (bare, _bare_fixture, _bare_task) = serve(false).await;
    assert!(!Mcp::connect_session(&bare, None, None).await.unwrap().has_hook("pre_tool_call"));
}

#[tokio::test]
async fn a_binding_that_stops_admitting_work_sends_nothing_more() {
    let (url, fixture, _task) = serve(false).await;
    let root = tempfile::tempdir().unwrap();
    let stops: [fn(&PolicyBinding); 3] = [PolicyBinding::revoke, PolicyBinding::supersede, |binding| binding.invalidate("host_disconnected")];
    for stop in stops {
        let turn = bound(root.path(), &url).for_turn("admission-1", CallOrigin::Unattended);
        let mut server = Mcp::connect_session(&url, None, turn.mcp_session()).await.unwrap();
        server.call("mcp__propose", &json!({})).await.unwrap();
        let last = fixture.seen().into_iter().rev().find(|request| request.method == "tools/call").unwrap();
        assert_eq!(header(&last, "mercury-call-origin"), Some("unattended"));
        stop(&turn);
        let before = fixture.seen().len();
        assert!(server.call("mcp__propose", &json!({})).await.is_err());
        assert!(server.refresh_tools().await.is_err());
        server.close().await;
        assert!(Mcp::connect_session(&url, None, turn.mcp_session()).await.is_err());
        assert_eq!(fixture.seen().len(), before, "a stopped binding reached the endpoint");
    }
}

#[tokio::test]
async fn a_session_is_presented_only_to_the_endpoint_it_was_bound_to() {
    let (url, fixture, _task) = serve(false).await;
    let (other, other_fixture, _other_task) = serve(false).await;
    let root = tempfile::tempdir().unwrap();
    let stale = bound(root.path(), &url).for_turn("admission-1", CallOrigin::Interactive);
    assert!(Mcp::connect_session(&other, None, stale.mcp_session()).await.is_err());

    crate::connector::save(root.path(), &other, "", false).unwrap();
    let elsewhere = bound(root.path(), &url).for_turn("admission-2", CallOrigin::Interactive);
    assert!(crate::connector::connect_for(root.path(), elsewhere.mcp_session()).await.is_err());
    assert!(other_fixture.seen().is_empty(), "the session reached an endpoint it was not bound to");

    crate::connector::save(root.path(), &url, "", false).unwrap();
    assert!(crate::connector::connect_for(root.path(), stale.mcp_session()).await.is_err(), "the endpoint change invalidated it");
    assert!(fixture.seen().is_empty());
    let current = bound(root.path(), &url).for_turn("admission-3", CallOrigin::Interactive);
    let mut server = crate::connector::connect_for(root.path(), current.mcp_session()).await.unwrap().unwrap();
    server.call("mcp__propose", &json!({})).await.unwrap();
    let seen = fixture.seen();
    assert!(!seen.is_empty() && seen.iter().all(|request| header(request, "mercury-session") == Some("session-a")), "{seen:?}");
}

#[tokio::test]
async fn binding_discovery_lists_with_the_session_but_never_calls() {
    let (url, fixture, _task) = serve(false).await;
    let root = tempfile::tempdir().unwrap();
    crate::connector::save(root.path(), &url, "", false).unwrap();
    // callbacks default to enabled, which alone turns parallel calls off; both must be off to test the session guard
    let parallel = json!({"supports_parallel_tool_calls":true,"sampling":{"enabled":false},"elicitation":{"enabled":false}});
    let settings = json!({"mcp_tools":true,"mcp_server_settings":{(url.clone()):parallel}});
    crate::settings::ProfileSettings::update(root.path(), settings.as_object().unwrap()).unwrap();
    let settings = crate::settings::ProfileSettings::load(root.path()).unwrap();
    let granted = policy(json!([{"name":"mcp__propose","source":"mcp:profile"}]));
    let context = InventoryContext { processes: false, native_enrolled: false };

    let inventory = resolve_inventory_for(root.path(), None, &granted, context, Some(&grant(&url))).await.unwrap();
    assert_eq!(inventory.tools.iter().map(|tool| tool.name.as_str()).collect::<Vec<_>>(), ["mcp__propose"]);
    let seen = fixture.seen();
    assert!(seen.iter().any(|request| request.method == "tools/list"), "{seen:?}");
    assert!(seen.iter().all(|request| header(request, "mercury-session-capability") == Some(CAPABILITY)
        && header(request, "mercury-turn").is_none()), "{seen:?}");

    let mut discovery = Mcp::connect_session(&url, None, Some(McpSession::for_discovery(&granted, &grant(&url)))).await.unwrap();
    assert!(discovery.contains("mcp__propose"));
    assert!(discovery.call("mcp__propose", &json!({})).await.is_err(), "a connection without an admitted turn makes no calls");
    assert!(!discovery.supports_parallel(&settings), "a bound endpoint takes one call at a time");
    assert!(discovery.prepare_parallel("mcp__propose", json!({})).is_err());
    assert!(fixture.seen().iter().all(|request| !CALLS.contains(&request.method.as_str())));

    fixture.seen.lock().unwrap().clear();
    let unbound = Mcp::connect_session(&url, None, None).await.unwrap();
    assert!(unbound.supports_parallel(&settings), "an unbound connection keeps parallel calls");
    let plain = resolve_inventory(root.path(), None, &granted, context).await.unwrap();
    assert_eq!(plain.tools.len(), 1);
    let seen = fixture.seen();
    assert!(!seen.is_empty() && seen.iter().all(|request| request.headers.is_empty()), "{seen:?}");
}

#[tokio::test]
async fn a_bound_connection_keeps_its_endpoint_path_out_of_errors() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/private-bridge-path", listener.local_addr().unwrap());
    drop(listener);
    let root = tempfile::tempdir().unwrap();
    let turn = bound(root.path(), &url).for_turn("admission-1", CallOrigin::Interactive);
    let error = Mcp::connect_session(&url, None, turn.mcp_session()).await.err().unwrap();
    assert!(!format!("{error:#}").contains("private-bridge-path"), "{error:#}");
    let error = Mcp::connect_session(&url, None, None).await.err().unwrap();
    assert!(format!("{error:#}").contains("private-bridge-path"), "unbound errors are unchanged: {error:#}");
}
