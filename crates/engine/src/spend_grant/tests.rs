use super::*;

const RELAY: &str = "http://127.0.0.1:4100/v1/messages";

fn relay() -> Relay {
    Relay::parse(RELAY).unwrap()
}

fn admission(secret: &str, id: &str) -> Admission {
    Admission::new(SpendGrant::parse(secret).unwrap(), "sess-1", id, relay()).unwrap()
}

fn scope_of(grant: TurnGrant) -> Scope {
    Scope { grant, last_call: Mutex::new(None) }
}

fn endpoint() -> Url {
    Url::parse(RELAY).unwrap()
}

fn headers(call: &Call) -> BTreeMap<&'static str, String> {
    call.attempt().unwrap().into_iter().collect()
}

use std::collections::BTreeMap;

fn is_uuid_v4(value: &str) -> bool {
    let parts: Vec<_> = value.split('-').collect();
    parts.iter().map(|part| part.len()).collect::<Vec<_>>() == [8, 4, 4, 4, 12]
        && value.bytes().all(|byte| byte == b'-' || byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        && parts[2].starts_with('4')
        && parts[3].starts_with(['8', '9', 'a', 'b'])
}

#[test]
fn a_grant_is_one_to_one_hundred_twenty_eight_visible_ascii_characters() {
    for valid in ["!", "~", "Qm9ndXNHcmFudFRva2VuRm9yVGVzdHNPbmx5MDAwMDA", "g".repeat(128).as_str()] {
        assert_eq!(SpendGrant::parse(valid).unwrap().expose(), valid);
    }
    for invalid in ["", " ", "has space", "tab\tgrant", "line\nbreak", "caf\u{e9}", "\u{7f}", "g".repeat(129).as_str()] {
        let rejection = SpendGrant::parse(invalid).unwrap_err();
        assert_eq!(rejection.reason, "spend_grant_invalid", "{invalid:?}");
    }
    assert_eq!(format!("{:?}", SpendGrant::parse("hidden-grant").unwrap()), "SpendGrant(..)");
    assert!(!format!("{:?}", admission("hidden-grant", "adm")).contains("hidden-grant"));
}

#[test]
fn the_relay_is_an_exact_loopback_native_endpoint() {
    use crate::provider::Protocol;
    for (valid, expected_protocol) in [
        (RELAY, Protocol::Anthropic),
        ("http://[::1]:4100/v1/messages", Protocol::Anthropic),
        (" http://127.0.0.1:1/relay/v1/messages ", Protocol::Anthropic),
        ("http://127.0.0.1:4100/v1/chat/completions", Protocol::OpenAi),
        ("http://[::1]:4100/r/0123abcd/v1/chat/completions", Protocol::OpenAi),
        ("http://127.0.0.2:4100/r/0123abcd/v1/responses", Protocol::Responses),
        ("http://[::1]:4100/v1/responses", Protocol::Responses),
    ] {
        let relay = Relay::parse(valid).unwrap_or_else(|error| panic!("{valid}: {error:#}"));
        assert_eq!(relay.as_str(), valid.trim());
        assert_eq!(relay.protocol(), expected_protocol, "{valid}");
        let parsed = Url::parse(valid.trim()).unwrap();
        assert!(relay.admits(&parsed, expected_protocol));
        for other in [Protocol::Anthropic, Protocol::OpenAi, Protocol::Responses] {
            if other != expected_protocol {
                assert!(!relay.admits(&parsed, other), "{valid} must refuse {other:?}");
            }
        }
    }
    for (invalid, why) in [
        ("https://127.0.0.1:4100/v1/messages", "http://"),
        ("https://127.0.0.1:4100/v1/chat/completions", "http://"),
        ("https://127.0.0.1:4100/v1/responses", "http://"),
        ("http://localhost:4100/v1/messages", "loopback IP"),
        ("http://localhost:4100/v1/chat/completions", "loopback IP"),
        ("http://localhost:4100/v1/responses", "loopback IP"),
        ("http://10.0.0.1:4100/v1/messages", "loopback IP"),
        ("http://api.anthropic.com:4100/v1/messages", "loopback IP"),
        ("http://127.0.0.1/v1/messages", "explicit port"),
        ("http://127.0.0.1:80/v1/messages", "explicit port"),
        ("http://user@127.0.0.1:4100/v1/messages", "credentials"),
        ("http://user:pass@127.0.0.1:4100/v1/messages", "credentials"),
        ("http://127.0.0.1:4100/v1/messages?x=1", "query"),
        ("http://127.0.0.1:4100/v1/responses#x", "fragment"),
        ("http://127.0.0.1:4100/v1", "end in /v1/messages"),
        ("http://127.0.0.1:4100/messages", "end in /v1/messages"),
        ("http://127.0.0.1:4100/chat/completions", "end in /v1/messages"),
        ("http://127.0.0.1:4100/responses", "end in /v1/messages"),
        ("http://127.0.0.1:4100/foov1/messages", "end in /v1/messages"),
        ("http://127.0.0.1:4100/v2/messages", "end in /v1/messages"),
        ("http://127.0.0.1:4100/v1/messages/", "end in /v1/messages"),
        ("http://127.0.0.1:4100/v1/chat/completions/", "end in /v1/messages"),
        ("http://127.0.0.1:4100/v1/responses/", "end in /v1/messages"),
        ("http://127.0.0.1:4100/v1/chat/completions/extra", "end in /v1/messages"),
        ("http://127.0.0.1:4100/v1/responses/extra", "end in /v1/messages"),
        ("http://127.0.0.1:4100/v1/embeddings", "end in /v1/messages"),
        ("http://127.0.0.1:4100/v1/models", "end in /v1/messages"),
        ("not a url", "must be a URL"),
    ] {
        let error = Relay::parse(invalid).unwrap_err();
        assert!(format!("{error:#}").contains(why), "{invalid}: {error:#}");
    }
    assert!(relay().admits(&endpoint(), crate::provider::Protocol::Anthropic));
    assert!(!relay().admits(&Url::parse("http://127.0.0.1:4101/v1/messages").unwrap(), crate::provider::Protocol::Anthropic));
    assert!(!relay().admits(&Url::parse("http://127.0.0.1:4100/v1/messages/batches").unwrap(), crate::provider::Protocol::Anthropic));
}

#[test]
fn attribution_must_be_sendable_as_headers() {
    let grant = || SpendGrant::parse("grant-1").unwrap();
    assert!(Admission::new(grant(), "sess", "adm", relay()).is_ok());
    assert!(Admission::new(grant(), &"s".repeat(256), &"a".repeat(256), relay()).is_ok());
    for (session, id) in [("", "adm"), ("sess", ""), ("se ss", "adm"), ("sess", "ad\nm"), (&*"s".repeat(257), "adm"), ("sess", &*"a".repeat(257))] {
        let rejection = Admission::new(grant(), session, id, relay()).unwrap_err();
        assert_eq!(rejection.reason, "spend_attribution_invalid", "{session:?} {id:?}");
    }
}

#[test]
fn outside_a_granted_turn_only_hard_budget_mode_refuses() {
    use crate::provider::Protocol;
    assert!(decide(false, None, None, None, &endpoint(), Protocol::Anthropic).unwrap().is_none(), "upstream requests are untouched");
    assert!(decide(false, None, None, Some(CallKind::Turn), &endpoint(), Protocol::Anthropic).unwrap().is_none());
    assert_eq!(decide(true, None, None, None, &endpoint(), Protocol::Anthropic).unwrap_err(), Refusal::GrantRequired);
    assert_eq!(decide(true, None, None, Some(CallKind::Turn), &endpoint(), Protocol::Anthropic).unwrap_err(), Refusal::GrantRequired);
}

#[test]
fn a_request_that_is_not_the_turns_own_call_never_borrows_its_grant() {
    let scope = scope_of(TurnGrant::admitted(admission("grant-1", "adm-1")));
    for hard in [false, true] {
        assert_eq!(decide(hard, None, Some(&scope), None, &endpoint(), crate::provider::Protocol::Anthropic).unwrap_err(), Refusal::GrantRequired);
    }
    assert!(scope.last_call.lock().unwrap().is_none());
}

#[test]
fn a_granted_call_goes_only_to_the_relay_on_its_matching_native_wire() {
    use crate::provider::Protocol;
    let scope = scope_of(TurnGrant::admitted(admission("grant-1", "adm-1")));
    let elsewhere = Url::parse("http://127.0.0.1:4101/v1/messages").unwrap();
    assert_eq!(decide(false, None, Some(&scope), Some(CallKind::Turn), &elsewhere, Protocol::Anthropic).unwrap_err(), Refusal::Route);
    assert_eq!(decide(false, None, Some(&scope), Some(CallKind::Turn), &endpoint(), Protocol::OpenAi).unwrap_err(), Refusal::Route);
    assert_eq!(decide(false, None, Some(&scope), Some(CallKind::Turn), &endpoint(), Protocol::Responses).unwrap_err(), Refusal::Route);
    assert!(scope.last_call.lock().unwrap().is_none());

    for (relay_url, expected) in [
        ("http://127.0.0.1:4100/r/abc/v1/messages", Protocol::Anthropic),
        ("http://127.0.0.1:4100/r/abc/v1/chat/completions", Protocol::OpenAi),
        ("http://127.0.0.1:4100/r/abc/v1/responses", Protocol::Responses),
    ] {
        let parsed_relay = Relay::parse(relay_url).unwrap();
        let url = Url::parse(relay_url).unwrap();
        let adm = Admission::new(SpendGrant::parse("grant-1").unwrap(), "sess-1", "adm-wire", parsed_relay.clone()).unwrap();
        let scope = scope_of(TurnGrant::admitted(adm));
        for other in [Protocol::Anthropic, Protocol::OpenAi, Protocol::Responses] {
            if other != expected {
                assert_eq!(
                    decide(true, Some(&parsed_relay), Some(&scope), Some(CallKind::Turn), &url, other).unwrap_err(),
                    Refusal::Route,
                    "{relay_url} must refuse {other:?}"
                );
            }
        }
        assert!(scope.last_call.lock().unwrap().is_none());
        let call = decide(true, Some(&parsed_relay), Some(&scope), Some(CallKind::Turn), &url, expected).unwrap().unwrap();
        assert_eq!(headers(&call)[KIND_HEADER], "turn");
    }

    // An admission bound to another relay fails against the enforced process relay too.
    let enforced = Relay::parse("http://127.0.0.1:4100/r/enforced/v1/chat/completions").unwrap();
    let other_url = Url::parse("http://127.0.0.1:4100/r/other/v1/chat/completions").unwrap();
    let other_adm = Admission::new(SpendGrant::parse("grant-1").unwrap(), "sess-1", "adm-other", Relay::parse(other_url.as_str()).unwrap()).unwrap();
    let other_scope = scope_of(TurnGrant::admitted(other_adm));
    assert_eq!(
        decide(true, Some(&enforced), Some(&other_scope), Some(CallKind::Turn), &other_url, Protocol::OpenAi).unwrap_err(),
        Refusal::Route
    );
}

#[test]
fn every_attempt_of_a_call_names_the_admission_and_a_fresh_attempt() {
    use crate::provider::Protocol;
    let scope = scope_of(TurnGrant::admitted(admission("grant-1", "adm-1")));
    let call = decide(true, None, Some(&scope), Some(CallKind::Turn), &endpoint(), Protocol::Anthropic).unwrap().unwrap();
    let (first, second) = (headers(&call), headers(&call));
    assert_eq!(first.keys().copied().collect::<Vec<_>>(), [ADMISSION_HEADER, ATTEMPT_HEADER, CALL_HEADER, KIND_HEADER, SESSION_HEADER, GRANT_HEADER]);
    assert_eq!(first[GRANT_HEADER], "grant-1");
    assert_eq!(first[SESSION_HEADER], "sess-1");
    assert_eq!(first[ADMISSION_HEADER], "adm-1");
    assert_eq!(first[KIND_HEADER], "turn");
    assert_eq!(first[CALL_HEADER], second[CALL_HEADER], "retries keep the call ID");
    assert_ne!(first[ATTEMPT_HEADER], second[ATTEMPT_HEADER], "each attempt has its own ID");
    assert!(is_uuid_v4(&first[CALL_HEADER]) && is_uuid_v4(&first[ATTEMPT_HEADER]) && is_uuid_v4(&second[ATTEMPT_HEADER]));
    assert_eq!(call.grant(), "grant-1");
    assert_eq!(scope.last_call.lock().unwrap().as_deref(), Some(first[CALL_HEADER].as_str()));
    let next = decide(true, None, Some(&scope), Some(CallKind::Turn), &endpoint(), Protocol::Anthropic).unwrap().unwrap();
    assert_ne!(headers(&next)[CALL_HEADER], first[CALL_HEADER], "a new call has a new ID");
}

#[test]
fn compaction_is_its_own_kind_and_is_never_a_parent() {
    use crate::provider::Protocol;
    let scope = scope_of(TurnGrant::admitted(admission("grant-1", "adm-1")));
    let turn = decide(false, None, Some(&scope), Some(CallKind::Turn), &endpoint(), Protocol::Anthropic).unwrap().unwrap();
    let compaction = decide(false, None, Some(&scope), Some(CallKind::Compaction), &endpoint(), Protocol::Anthropic).unwrap().unwrap();
    let sent = headers(&compaction);
    assert_eq!(sent[KIND_HEADER], "compaction");
    assert!(!sent.contains_key(PARENT_HEADER));
    assert_eq!(scope.last_call.lock().unwrap().as_deref(), Some(turn.call_id.as_str()), "compaction does not start children");
}

#[test]
fn a_delegated_call_names_its_parent_call() {
    use crate::provider::Protocol;
    let child = TurnGrant { admission: admission("grant-1", "adm-1"), delegated: true, parent_call: Some("parent-call".into()) };
    assert_eq!(child.call_kind(), CallKind::Delegate);
    assert_eq!(TurnGrant::admitted(admission("grant-1", "adm-1")).call_kind(), CallKind::Turn);
    let scope = scope_of(child);
    let call = decide(false, None, Some(&scope), Some(CallKind::Delegate), &endpoint(), Protocol::Anthropic).unwrap().unwrap();
    let sent = headers(&call);
    assert_eq!(sent[KIND_HEADER], "delegate");
    assert_eq!(sent[PARENT_HEADER], "parent-call");
    assert_eq!(sent[GRANT_HEADER], "grant-1");
    let compaction = decide(false, None, Some(&scope), Some(CallKind::Compaction), &endpoint(), Protocol::Anthropic).unwrap().unwrap();
    assert!(!headers(&compaction).contains_key(PARENT_HEADER));
    let orphan = scope_of(TurnGrant { admission: admission("grant-1", "adm-1"), delegated: true, parent_call: None });
    assert_eq!(decide(false, None, Some(&orphan), Some(CallKind::Delegate), &endpoint(), Protocol::Anthropic).unwrap_err(), Refusal::ParentMissing);
}

#[test]
fn a_relay_refusal_stops_every_later_call_of_the_admission() {
    use crate::provider::Protocol;
    let shared = admission("grant-1", "adm-1");
    let scope = scope_of(TurnGrant::admitted(shared.clone()));
    let call = decide(false, None, Some(&scope), Some(CallKind::Turn), &endpoint(), Protocol::Anthropic).unwrap().unwrap();
    assert_eq!(call.refused("limit-reached"), Refusal::Refused("limit-reached".into()));
    assert_eq!(call.refused("paused"), Refusal::Refused("paused".into()), "the call reports its own refusal");
    for kind in [CallKind::Turn, CallKind::Compaction] {
        assert_eq!(decide(false, None, Some(&scope), Some(kind), &endpoint(), Protocol::Anthropic).unwrap_err(), Refusal::Refused("limit-reached".into()));
    }
    let child = scope_of(TurnGrant { admission: shared, delegated: true, parent_call: Some("p".into()) });
    assert_eq!(decide(false, None, Some(&child), Some(CallKind::Delegate), &endpoint(), Protocol::Anthropic).unwrap_err(), Refusal::Refused("limit-reached".into()));
    let other = scope_of(TurnGrant::admitted(admission("grant-1", "adm-2")));
    assert!(decide(false, None, Some(&other), Some(CallKind::Turn), &endpoint(), Protocol::Anthropic).is_ok(), "another admission is unaffected");
}

#[test]
fn a_refusal_code_is_shown_only_in_its_wire_shape() {
    assert_eq!(refusal_code("limit-reached"), "limit-reached");
    assert_eq!(refusal_code("grant-missing2"), "grant-missing2");
    assert_eq!(refusal_code(&"a".repeat(64)), "a".repeat(64));
    for unsafe_code in ["", "Limit", "limit reached", "limit_reached", "x\u{1b}[31m", "a".repeat(65).as_str()] {
        assert_eq!(refusal_code(unsafe_code), "unknown", "{unsafe_code:?}");
    }
}

#[test]
fn refusals_read_as_their_wire_reasons() {
    assert!(Refusal::GrantRequired.to_string().starts_with("spend_grant_required: "));
    assert!(Refusal::ParentMissing.to_string().starts_with("spend_grant_required: "));
    assert!(Refusal::Randomness.to_string().starts_with("spend_grant_required: "));
    assert!(Refusal::Route.to_string().starts_with("spend_route_refused: "));
    assert_eq!(Refusal::Refused("paused".into()).to_string(), "spend_refused: paused");
}

#[test]
fn identifiers_are_random_version_four_uuids() {
    let ids: std::collections::HashSet<_> = (0..64).map(|_| uuid_v4().unwrap()).collect();
    assert_eq!(ids.len(), 64);
    assert!(ids.iter().all(|id| is_uuid_v4(id)), "{ids:?}");
}

#[test]
fn only_ungranted_work_outside_a_hard_budget_may_leave_its_admission() {
    assert!(unmetered(false));
    assert!(!unmetered(true));
}

#[test]
fn the_contract_lists_its_call_kinds_and_ungranted_work() {
    assert_eq!(EXTENSION, "quirky-spend-grant-v1");
    assert_eq!(NATIVE_PROVIDERS_EXTENSION, "quirky-native-providers-v1");
    assert_eq!(CALL_KINDS, [CallKind::Turn, CallKind::Compaction, CallKind::Delegate].map(CallKind::as_str));
    assert_eq!(REFUSED_WITHOUT_GRANT.len(), 9);
}

#[tokio::test]
async fn the_turn_scope_reaches_only_the_calls_marked_as_the_turns_own() {
    use crate::provider::Protocol;
    assert!(!hard_budget(), "unit tests run outside hard-budget mode");
    let grant = TurnGrant::admitted(admission("grant-1", "adm-1"));
    scope(Some(grant), async {
        assert!(delegation().unwrap().parent_call.is_none(), "no call has been made yet");
        let call = turn_call(async { authorize(&endpoint(), Protocol::Anthropic) }).await.unwrap().unwrap();
        assert_eq!(call.kind, CallKind::Turn);
        let compaction = compaction_call(async { authorize(&endpoint(), Protocol::Anthropic) }).await.unwrap().unwrap();
        assert_eq!(compaction.kind, CallKind::Compaction);
        assert_eq!(authorize(&endpoint(), Protocol::Anthropic).unwrap_err(), Refusal::GrantRequired, "an unmarked request");
        let child = delegation().unwrap();
        assert!(child.delegated);
        assert_eq!(child.parent_call.as_deref(), Some(call.call_id.as_str()));
        scope(Some(child), async {
            let delegated = turn_call(async { authorize(&endpoint(), Protocol::Anthropic) }).await.unwrap().unwrap();
            assert_eq!(delegated.kind, CallKind::Delegate);
            assert_eq!(delegated.parent_call.as_deref(), Some(call.call_id.as_str()));
            let grandchild = delegation().unwrap();
            assert_eq!(grandchild.parent_call.as_deref(), Some(delegated.call_id.as_str()), "a nested child names its own parent");
        }).await;
    }).await;
    assert!(delegation().is_none());
    assert!(turn_call(async { authorize(&endpoint(), Protocol::Anthropic) }).await.unwrap().is_none(), "no grant, no headers");
    scope(None, async {
        assert!(delegation().is_none());
        assert!(turn_call(async { authorize(&endpoint(), Protocol::Anthropic) }).await.unwrap().is_none());
    }).await;
}

#[tokio::test]
async fn concurrent_turns_see_only_their_own_grant() {
    use crate::provider::Protocol;
    let run = |secret: &'static str, id: &'static str| async move {
        let grant = TurnGrant::admitted(admission(secret, id));
        scope(Some(grant), async move {
            let mut seen = Vec::new();
            for _ in 0..8 {
                tokio::task::yield_now().await;
                let call = turn_call(async { authorize(&endpoint(), Protocol::Anthropic) }).await.unwrap().unwrap();
                let sent = headers(&call);
                seen.push((sent[GRANT_HEADER].clone(), sent[ADMISSION_HEADER].clone()));
            }
            seen
        }).await
    };
    let (first, second) = tokio::join!(run("grant-first", "adm-first"), run("grant-second", "adm-second"));
    assert!(first.iter().all(|seen| seen == &("grant-first".to_owned(), "adm-first".to_owned())));
    assert!(second.iter().all(|seen| seen == &("grant-second".to_owned(), "adm-second".to_owned())));
}
