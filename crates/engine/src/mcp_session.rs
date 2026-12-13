//! Host-trusted session identity on profile MCP requests (`mcp-session-binding-v1`).
//!
//! The private host passes an `mcp_session` grant to `session.policy.bind`: the exact
//! loopback endpoint of its MCP bridge and a random capability. The gateway keeps the
//! capability in memory on the binding only. While that binding is active, every request a
//! session-bound turn sends to that endpoint carries the session ID, the policy digest and
//! the capability as headers, and each tool request adds the admitted turn, a fresh call ID
//! and the call's origin. No request is sent once the binding stops admitting work. The
//! model never supplies any of these values: they are headers, never tool arguments or
//! `_meta`. Without a grant nothing is added, which is the upstream behavior.
use crate::execution_policy::{PolicyBinding, PolicyRejection};
use anyhow::{Result, bail};
use reqwest::{RequestBuilder, Url};
use serde_json::{Value, json};
use std::sync::Arc;

/// The wire extension name advertised by `runtime.describe`.
pub const EXTENSION: &str = "mcp-session-binding-v1";
/// The only `mcp_session` grant version this build accepts.
pub const VERSION: u64 = 1;
pub const SESSION_HEADER: &str = "Mercury-Session";
pub const POLICY_DIGEST_HEADER: &str = "Mercury-Policy-Digest";
pub const CAPABILITY_HEADER: &str = "Mercury-Session-Capability";
pub const TURN_HEADER: &str = "Mercury-Turn";
pub const CALL_HEADER: &str = "Mercury-Call";
pub const ORIGIN_HEADER: &str = "Mercury-Call-Origin";
/// Every header the extension sends, in the order `runtime.describe` lists them.
pub const HEADERS: &[&str] =
    &[SESSION_HEADER, POLICY_DIGEST_HEADER, CAPABILITY_HEADER, TURN_HEADER, CALL_HEADER, ORIGIN_HEADER];
const MIN_CAPABILITY: usize = 43;
const MAX_CAPABILITY: usize = 512;
const MAX_HEADER_VALUE: usize = 512;

/// The `runtime.describe` `mcp_session_binding` member.
pub fn description() -> Value {
    json!({"contract":EXTENSION,"versions":[VERSION],"headers":HEADERS})
}

/// Whether a value can be sent as one of the extension's header values unchanged.
pub fn header_safe(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_HEADER_VALUE && value.bytes().all(|byte| byte.is_ascii_graphic())
}

/// The host's random capability. It is never displayed, serialized or logged.
#[derive(Clone, PartialEq, Eq)]
pub struct Capability(Arc<str>);

impl Capability {
    fn parse(value: &str) -> Option<Self> {
        ((MIN_CAPABILITY..=MAX_CAPABILITY).contains(&value.len())
            && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')))
        .then(|| Self(value.into()))
    }

    /// A one-way fingerprint, so a gateway can refuse reuse without keeping old capabilities.
    pub fn fingerprint(&self) -> String {
        crate::execution_policy::digest_value(&Value::String(self.0.to_string()))
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Capability {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Capability(..)")
    }
}

/// The `mcp_session` member of `session.policy.bind`, validated.
#[derive(Clone, Debug)]
pub struct McpSessionGrant {
    endpoint: Url,
    capability: Capability,
}

fn rejection(reason: &'static str, message: &str) -> PolicyRejection {
    PolicyRejection { reason, message: message.into() }
}

impl McpSessionGrant {
    /// Parse a grant. Unknown fields, other versions, endpoints that are not a loopback
    /// address literal over HTTP and malformed capabilities are refused.
    pub fn parse(value: &Value) -> std::result::Result<Self, PolicyRejection> {
        let invalid = |message: &str| rejection("invalid_mcp_session", message);
        let object = value.as_object().ok_or_else(|| invalid("mcp_session must be an object"))?;
        if let Some(field) = object.keys().find(|key| !matches!(key.as_str(), "version" | "endpoint" | "capability")) {
            return Err(invalid(&format!("Unknown mcp_session field {field}")));
        }
        match object.get("version").and_then(Value::as_u64) {
            Some(VERSION) => {}
            Some(_) => return Err(rejection("unsupported_mcp_session_version", "This gateway accepts mcp_session version 1")),
            None => return Err(invalid("mcp_session.version must be an integer")),
        }
        let raw = object.get("endpoint").and_then(Value::as_str).ok_or_else(|| invalid("mcp_session.endpoint must be a string"))?;
        let url = Url::parse(raw.trim()).map_err(|_| invalid("mcp_session.endpoint is not a URL"))?;
        if url.scheme() != "http" || !matches!(url.host_str(), Some("127.0.0.1" | "[::1]")) {
            return Err(rejection("mcp_endpoint_not_loopback", "mcp_session.endpoint must be http on 127.0.0.1 or [::1]"));
        }
        let endpoint = crate::connector::validated(raw).map_err(|_| invalid("mcp_session.endpoint is not a valid MCP URL"))?;
        let capability = object.get("capability").and_then(Value::as_str).and_then(Capability::parse)
            .ok_or_else(|| invalid("mcp_session.capability must be 43 to 512 base64url characters"))?;
        Ok(Self { endpoint, capability })
    }

    pub fn endpoint(&self) -> &Url {
        &self.endpoint
    }

    pub fn capability(&self) -> &Capability {
        &self.capability
    }

    /// What `session.policy` reports about the grant. Neither the capability nor the
    /// endpoint, whose path may itself be private to the host, is included.
    pub(crate) fn report(&self) -> Value {
        json!({"contract":EXTENSION,"version":VERSION})
    }
}

/// How the turn that makes a call was started.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallOrigin {
    /// A turn a person is attending.
    Interactive,
    /// A scheduled, channel, peer or other turn no person can answer.
    Unattended,
    /// A delegated child of a turn.
    Delegated,
}

impl CallOrigin {
    pub fn name(self) -> &'static str {
        match self {
            Self::Interactive => "interactive",
            Self::Unattended => "unattended",
            Self::Delegated => "delegated",
        }
    }
}

/// The admitted turn a binding view acts for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnIdentity {
    pub turn: String,
    pub origin: CallOrigin,
}

/// What one connection presents to the bound endpoint.
#[derive(Clone)]
pub(crate) struct McpSession {
    endpoint: Url,
    session: String,
    policy_digest: String,
    capability: Capability,
    turn: Option<TurnIdentity>,
    /// The live binding a turn's connection is checked against; absent while it is being bound.
    binding: Option<PolicyBinding>,
}

impl McpSession {
    /// The connection a turn opens under its binding.
    pub(crate) fn for_turn(binding: &PolicyBinding, grant: &McpSessionGrant) -> Self {
        Self {
            endpoint: grant.endpoint.clone(),
            session: binding.policy().session.clone(),
            policy_digest: binding.policy().digest(),
            capability: grant.capability.clone(),
            turn: binding.turn().cloned(),
            binding: Some(binding.clone()),
        }
    }

    /// The connection `session.policy.bind` uses to resolve the inventory, before the binding exists.
    pub(crate) fn for_discovery(policy: &crate::execution_policy::ExecutionPolicy, grant: &McpSessionGrant) -> Self {
        Self {
            endpoint: grant.endpoint.clone(),
            session: policy.session.clone(),
            policy_digest: policy.digest(),
            capability: grant.capability.clone(),
            turn: None,
            binding: None,
        }
    }

    pub(crate) fn endpoint(&self) -> &Url {
        &self.endpoint
    }

    pub(crate) fn capability(&self) -> &Capability {
        &self.capability
    }

    /// Refuse to send anything once the binding no longer admits work.
    pub(crate) fn ensure_live(&self) -> Result<()> {
        if let Some(binding) = &self.binding
            && let Err(state) = binding.admits_work()
        {
            bail!("The session execution policy is {} ({})", state.name(), state.refusal());
        }
        Ok(())
    }

    /// The session headers every request carries.
    pub(crate) fn session_headers(&self, request: RequestBuilder) -> RequestBuilder {
        request
            .header(SESSION_HEADER, self.session.as_str())
            .header(POLICY_DIGEST_HEADER, self.policy_digest.as_str())
            .header(CAPABILITY_HEADER, self.capability.expose())
    }

    /// The headers that identify one tool call. A connection without an admitted turn makes no calls.
    pub(crate) fn call_headers(&self, request: RequestBuilder) -> Result<RequestBuilder> {
        let Some(turn) = &self.turn else { bail!("A session-bound MCP call needs its admitted turn") };
        Ok(request
            .header(TURN_HEADER, turn.turn.as_str())
            .header(CALL_HEADER, call_id()?)
            .header(ORIGIN_HEADER, turn.origin.name()))
    }
}

/// Drop the URL from a transport error, so a host-private endpoint path stays out of
/// reports, transcripts and logs.
pub(crate) fn without_url(error: anyhow::Error) -> anyhow::Error {
    match error.downcast::<reqwest::Error>() {
        Ok(error) => error.without_url().into(),
        Err(error) => error,
    }
}

/// 128 random bits, so a bridge can refuse a replayed call.
fn call_id() -> Result<String> {
    use ring::rand::SecureRandom;
    let mut bytes = [0u8; 16];
    ring::rand::SystemRandom::new().fill(&mut bytes).map_err(|_| anyhow::anyhow!("No randomness for an MCP call ID"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(test)]
mod transport_tests;

#[cfg(test)]
mod tests {
    use super::*;

    const CAPABILITY: &str = "cap0123456789abcdefghijklmnopqrstuvwxyzABCDEFG";

    fn grant(endpoint: &str) -> Value {
        json!({"version":1,"endpoint":endpoint,"capability":CAPABILITY})
    }

    #[test]
    fn grants_accept_only_versioned_loopback_endpoints_and_well_formed_capabilities() {
        let parsed = McpSessionGrant::parse(&grant("http://127.0.0.1:4100/mcp")).unwrap();
        assert_eq!(parsed.endpoint().as_str(), "http://127.0.0.1:4100/mcp");
        assert_eq!(parsed.capability().expose(), CAPABILITY);
        assert!(McpSessionGrant::parse(&grant("http://[::1]:4100/mcp")).is_ok());
        let reason = |value: Value| McpSessionGrant::parse(&value).unwrap_err().reason;
        for endpoint in ["http://localhost:4100/mcp", "https://127.0.0.1:4100/mcp", "https://quirky.example/mcp", "http://10.0.0.1/mcp"] {
            assert_eq!(reason(grant(endpoint)), "mcp_endpoint_not_loopback", "{endpoint}");
        }
        for endpoint in ["http://127.0.0.1:4100/mcp?x=1", "http://user@127.0.0.1/mcp", "not a url"] {
            assert_eq!(reason(grant(endpoint)), "invalid_mcp_session", "{endpoint}");
        }
        let mut other = grant("http://127.0.0.1:1/mcp");
        other["version"] = json!(2);
        assert_eq!(reason(other.clone()), "unsupported_mcp_session_version");
        other["version"] = json!("1");
        assert_eq!(reason(other), "invalid_mcp_session");
        let mut extra = grant("http://127.0.0.1:1/mcp");
        extra["session"] = json!("someone-else");
        assert_eq!(reason(extra), "invalid_mcp_session");
        for capability in [CAPABILITY[..42].to_owned(), "a".repeat(513), format!("{} ", &CAPABILITY[..43]), format!("{}+", &CAPABILITY[..43])] {
            let mut bad = grant("http://127.0.0.1:1/mcp");
            bad["capability"] = json!(capability);
            assert_eq!(reason(bad), "invalid_mcp_session");
        }
        assert!(Capability::parse(&"a".repeat(43)).is_some() && Capability::parse(&"a".repeat(512)).is_some());
        assert_eq!(reason(json!("grant")), "invalid_mcp_session");
    }

    #[test]
    fn the_capability_never_appears_in_diagnostics_or_reports() {
        let parsed = McpSessionGrant::parse(&grant("http://127.0.0.1:4100/mcp")).unwrap();
        for rendered in [format!("{parsed:?}"), format!("{:?}", parsed.capability()), parsed.report().to_string(),
            parsed.capability().fingerprint(), description().to_string()] {
            assert!(!rendered.contains(CAPABILITY), "{rendered}");
        }
        assert_eq!(format!("{:?}", parsed.capability()), "Capability(..)");
        let rendered = format!("{parsed:?}");
        assert!(rendered.starts_with("McpSessionGrant {") && rendered.contains("capability: Capability(..)"), "{rendered}");
        assert_eq!(parsed.report(), json!({"contract":"mcp-session-binding-v1","version":1}));
        assert!(!parsed.report().to_string().contains("4100"));
        assert_eq!(parsed.capability().fingerprint(), crate::execution_policy::digest_value(&json!(CAPABILITY)));
    }

    #[test]
    fn header_values_are_visible_ascii_and_call_ids_are_fresh() {
        assert!(header_safe("session-1") && header_safe(&"s".repeat(512)));
        assert!(!header_safe("") && !header_safe("two words") && !header_safe("café") && !header_safe(&"s".repeat(513)));
        let first = call_id().unwrap();
        assert_eq!(first.len(), 32);
        assert!(first.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(first, call_id().unwrap());
        assert_eq!(CallOrigin::Interactive.name(), "interactive");
        assert_eq!(CallOrigin::Unattended.name(), "unattended");
        assert_eq!(CallOrigin::Delegated.name(), "delegated");
        assert_eq!(description(), json!({"contract":"mcp-session-binding-v1","versions":[1],
            "headers":["Mercury-Session","Mercury-Policy-Digest","Mercury-Session-Capability","Mercury-Turn","Mercury-Call","Mercury-Call-Origin"]}));
    }
}
