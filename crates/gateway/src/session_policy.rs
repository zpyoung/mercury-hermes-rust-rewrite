//! Host-issued execution policy for native sessions (`execution-policy-v1`).
//!
//! The private profile client binds a policy to one session. Bindings live only in
//! this process: a restart, the binding client's disconnect, a tool configuration
//! change or a changed tool schema leaves the session unbound or invalidated until
//! the host binds again. In required mode a turn never starts without an active
//! binding, whatever admitted it.
use super::*;
use hermes_engine::execution_policy::{self as policy, BindingState, ExecutionPolicy, InventoryContext, PolicyBinding};
use hermes_engine::mcp_session::{self, McpSessionGrant};

/// Whether this gateway runs turns without a host-issued policy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum ExecutionPolicyMode {
    /// Upstream behavior: a session without a binding keeps the profile's tools.
    #[default]
    Optional,
    /// Managed behavior: every turn needs an active binding for its session.
    Required,
}

impl ExecutionPolicyMode {
    /// The environment variable that can raise a gateway to required mode.
    pub const ENV: &'static str = "HERMES_GATEWAY_EXECUTION_POLICY";

    /// Combine the configured mode with the environment. The environment can
    /// only require a policy, never relax one, and an unknown value is refused.
    pub fn effective(self) -> Result<Self> {
        match std::env::var(Self::ENV) {
            Err(std::env::VarError::NotPresent) => Ok(self),
            Err(std::env::VarError::NotUnicode(_)) => anyhow::bail!("{} must be \"required\" or \"optional\"", Self::ENV),
            Ok(value) => match value.trim() {
                "required" => Ok(Self::Required),
                "optional" | "" => Ok(self),
                _ => anyhow::bail!("{} must be \"required\" or \"optional\"", Self::ENV),
            },
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Optional => "optional",
            Self::Required => "required",
        }
    }
}

/// The mode a gateway starts in. A managed build always requires a policy, whatever it was
/// configured with; the environment can only raise the mode.
pub(crate) fn launch_mode(managed: bool, configured: ExecutionPolicyMode) -> Result<ExecutionPolicyMode> {
    if managed { ExecutionPolicyMode::Required } else { configured }.effective()
}

/// The `authorization` description of this contract, as `runtime.describe` and
/// `hermes-gateway --build-info` report it.
pub(crate) fn authorization(required: bool) -> Value {
    json!({"contract":policy::EXTENSION,"supported_versions":[policy::VERSION],"required":required,"methods":METHODS})
}

/// The secret a managed host presents to the control socket. A process the
/// model starts runs as the same OS user and can reach that socket, so in
/// required mode the socket grants no authority without this key.
#[derive(Clone)]
pub struct HostKey(String);

impl HostKey {
    /// Accept 32 to 512 visible ASCII characters.
    pub fn new(secret: impl Into<String>) -> Result<Self> {
        let secret = secret.into();
        anyhow::ensure!(
            (32..=512).contains(&secret.len()) && secret.bytes().all(|byte| byte.is_ascii_graphic()),
            "A host key must be 32 to 512 visible ASCII characters"
        );
        Ok(Self(secret))
    }

    /// Read the key from the first line of standard input, then stop reading it.
    pub fn from_stdin() -> Result<Self> {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).context("Could not read the host key from standard input")?;
        Self::new(line.trim_end_matches(['\r', '\n']))
    }

    pub(crate) fn matches(&self, presented: &str) -> bool {
        same_secret(&self.0, presented)
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for HostKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HostKey(..)")
    }
}

/// Control-socket verbs that hand out authority or change the owner's lifecycle: tickets,
/// the gateway token, provider changes, stop and drain. Identity, profile resolution and the
/// read-only readiness snapshot stay open, because bind diagnostics use them to name a holder.
pub(crate) fn control_needs_host_key(verb: &str) -> bool {
    matches!(verb, "session-ticket" | "rust.scoped-session-ticket" | "rust.peer-session-ticket"
        | "rust.hosted-room-ticket" | "rust.local-token" | "rust.configure-provider"
        | "rust.stop" | "rust.drain")
}

/// Methods of the extension, advertised only where the caller may use them.
pub(crate) const METHODS: &[&str] = &["session.policy.bind", "session.policy.get", "session.policy.revoke"];

/// Binding and revocation need the private profile client: the host itself.
pub(crate) fn host_only(method: &str) -> bool {
    matches!(method, "session.policy.bind" | "session.policy.revoke")
}

pub(crate) fn is_host(peer: &Peer) -> bool {
    peer.canonical && peer.local_native && !peer.scoped() && peer.member.is_none() && peer.peer_route().is_none()
}

/// A connection that is neither the host nor holding a grant the host issued. In
/// required mode such a connection gets only the handshake and discovery.
pub(crate) fn ambient(peer: &Peer) -> bool {
    !is_host(peer) && peer.grant().is_none() && peer.peer_route().is_none()
}

const MAX_SPENT_CAPABILITIES: usize = 65_536;

struct Entry {
    binding: PolicyBinding,
    bound_by: String,
}

/// The bindings of one profile gateway, by session ID.
#[derive(Default)]
pub(crate) struct Policies {
    entries: StdMutex<HashMap<String, Entry>>,
    /// Fingerprints of every `mcp_session` capability this process accepted, so none is reused.
    spent_capabilities: StdMutex<std::collections::HashSet<String>>,
}

impl Policies {
    /// Accept a capability once per process, for any session. Past the limit no capability
    /// is accepted, because one that can no longer be tracked could be replayed.
    fn spend(&self, grant: &McpSessionGrant) -> std::result::Result<(), RpcError> {
        let mut spent = lock(&self.spent_capabilities);
        if spent.len() >= MAX_SPENT_CAPABILITIES {
            return Err(RpcError::new(4009, "mcp_session_capacity", "This gateway accepts no more mcp_session capabilities until it restarts"));
        }
        if !spent.insert(grant.capability().fingerprint()) {
            return Err(RpcError::new(4009, "mcp_capability_reused", "Issue a new mcp_session capability for every binding"));
        }
        Ok(())
    }

    pub(crate) fn current(&self, session: &str) -> Option<PolicyBinding> {
        lock(&self.entries).get(session).map(|entry| entry.binding.clone())
    }

    /// Install a binding and supersede the one it replaces, so work still
    /// holding the old binding is refused at its next check.
    fn install(&self, session: &str, binding: PolicyBinding, bound_by: &str) {
        let previous = lock(&self.entries).insert(session.to_owned(), Entry { binding, bound_by: bound_by.to_owned() });
        if let Some(previous) = previous {
            previous.binding.supersede();
        }
    }

    /// The binding client closed: everything it bound waits for a new binding.
    pub(crate) fn invalidate_bound_by(&self, peer: &str) {
        let bindings: Vec<_> = lock(&self.entries).values()
            .filter(|entry| entry.bound_by == peer)
            .map(|entry| entry.binding.clone())
            .collect();
        for binding in bindings {
            binding.invalidate("host_disconnected");
        }
    }

    pub(crate) fn invalidate_all(&self, reason: &'static str) {
        let bindings: Vec<_> = lock(&self.entries).values().map(|entry| entry.binding.clone()).collect();
        for binding in bindings {
            binding.invalidate(reason);
        }
    }
}

/// The binding view one admitted turn runs under, named by its admission ID.
pub(crate) fn for_turn(binding: &PolicyBinding, admission: &str, unattended: bool) -> PolicyBinding {
    let origin = if unattended { mcp_session::CallOrigin::Unattended } else { mcp_session::CallOrigin::Interactive };
    binding.for_turn(admission, origin)
}

fn refusal(reason: &str) -> RpcError {
    let message = match reason {
        "policy_required" => "This gateway requires a host-issued execution policy for the session",
        "policy_unavailable" => "A tool the session policy requires is unavailable",
        "policy_invalidated" => "The session execution policy must be bound again",
        "policy_revoked" => "The session execution policy was revoked",
        _ => "The session execution policy does not allow this",
    };
    RpcError::new(4403, reason, message)
}

impl Shared {
    /// The binding a turn of this session runs under, or why it may not run.
    pub(crate) fn turn_policy(&self, session: &str) -> std::result::Result<Option<PolicyBinding>, &'static str> {
        match self.policies.current(session) {
            Some(binding) => binding.admits_work().map(|()| Some(binding)).map_err(BindingState::refusal),
            None if self.execution_policy == ExecutionPolicyMode::Required => Err("policy_required"),
            None => Ok(None),
        }
    }

    /// Refuse an admission before it is recorded.
    pub(crate) fn admit_under_policy(&self, session: &str) -> std::result::Result<(), RpcError> {
        self.turn_policy(session).map(|_| ()).map_err(refusal)
    }

    /// The `runtime.describe` `authorization` member.
    pub(crate) fn policy_description(&self) -> Value {
        authorization(self.execution_policy == ExecutionPolicyMode::Required)
    }

    /// The session metadata summary, present only while a binding exists.
    pub(crate) fn policy_summary(&self, session: &str) -> Option<Value> {
        self.policies.current(session).map(|binding| {
            let report = binding.report();
            json!({"state":report["state"],"reason":report["reason"],"policy_id":report["policy_id"],
                "revision":report["revision"],"policy_digest":report["policy_digest"],
                "inventory_digest":report["inventory_digest"]})
        })
    }

    fn unbound_report(&self, session: &str) -> Value {
        json!({"extension":policy::EXTENSION,"state":"unbound","mode":self.execution_policy.name(),
            "session":session,"gateway_generation":self.authority_epoch})
    }

    pub(crate) async fn policy_method(self: &Arc<Self>, method: &str, params: &Value, peer: &Peer) -> RpcResult {
        if host_only(method) && !is_host(peer) {
            return Err(RpcError::new(4403, "permission_denied", "Only the private profile client manages execution policy"));
        }
        let sid = required_string(params, "session_id")?.to_owned();
        match method {
            "session.policy.get" => {
                self.resolve(params).await?;
                Ok(match self.policies.current(&sid) {
                    Some(binding) => {
                        let _ = binding.admits_work();
                        binding.report()
                    }
                    None => self.unbound_report(&sid),
                })
            }
            "session.policy.revoke" => {
                let binding = self.policies.current(&sid)
                    .ok_or_else(|| RpcError::new(4004, "not_found", "The session has no execution policy"))?;
                if let Some(revision) = params.get("revision").filter(|value| !value.is_null()) {
                    let revision = revision.as_u64().ok_or_else(|| RpcError::invalid("revision must be an integer"))?;
                    if revision != binding.policy().revision {
                        return Err(RpcError::new(4009, "stale_policy_revision", "The bound policy has another revision"));
                    }
                }
                binding.revoke();
                Ok(binding.report())
            }
            "session.policy.bind" => self.bind_policy(&sid, params, peer).await,
            _ => Err(RpcError::new(-32601, "method_not_found", "Method not found")),
        }
    }

    async fn bind_policy(self: &Arc<Self>, sid: &str, params: &Value, peer: &Peer) -> RpcResult {
        let raw = params.get("policy").filter(|value| value.is_object())
            .ok_or_else(|| RpcError::invalid("policy must be an object"))?;
        let parsed = ExecutionPolicy::parse(raw).map_err(|rejection| RpcError::new(4000, rejection.reason, rejection.message))?;
        let mcp_session = params.get("mcp_session").filter(|value| !value.is_null())
            .map(McpSessionGrant::parse).transpose()
            .map_err(|rejection| RpcError::new(4000, rejection.reason, rejection.message))?;
        if mcp_session.is_some() && !mcp_session::header_safe(sid) {
            return Err(RpcError::new(4000, "invalid_mcp_session", "An mcp_session needs a session ID of visible ASCII characters"));
        }
        if parsed.profile != self.profile_id {
            return Err(RpcError::new(4001, "unsupported_profile", "The policy names another profile"));
        }
        if parsed.session != sid {
            return Err(RpcError::new(4001, "policy_session_mismatch", "The policy names another session"));
        }
        if parsed.gateway_generation != self.authority_epoch {
            return Err(RpcError::new(4009, "stale_generation", "The policy was issued for another gateway generation"));
        }
        // A managed host pins every MCP definition before it can run, not only after it changes.
        if self.execution_policy == ExecutionPolicyMode::Required
            && parsed.tools.iter().any(|grant| grant.source.starts_with("mcp:") && grant.schema_digest.is_none())
        {
            return Err(RpcError::new(4000, "schema_digest_required", "Required mode needs a schema_digest for every MCP grant"));
        }
        if let Some(current) = self.policies.current(sid) {
            let bound = current.policy();
            if parsed.revision < bound.revision {
                return Err(RpcError::new(4009, "stale_policy_revision", "A newer policy revision is already bound"));
            }
            if parsed.revision == bound.revision && parsed.digest() != bound.digest() {
                return Err(RpcError::new(4009, "policy_revision_conflict", "This revision was bound with another policy"));
            }
            if parsed.revision == bound.revision && current.state() == BindingState::Revoked {
                return Err(refusal("policy_revoked"));
            }
        }
        let session = self.resolve(params).await?;
        if let Some(grant) = &mcp_session {
            let configured = hermes_engine::connector::summary(&session.profile_root).map(|summary| summary.url).unwrap_or_default();
            if configured != grant.endpoint().as_str() {
                return Err(RpcError::new(4001, "mcp_endpoint_mismatch", "mcp_session.endpoint is not the profile's MCP endpoint"));
            }
            // spent before discovery presents it, so a failed bind cannot be retried with the same capability
            self.policies.spend(grant)?;
        }
        let runtime = self.plugin_runtime(&session.profile_root).await;
        let inventory = policy::resolve_inventory_for(
            &session.profile_root, Some(&runtime), &parsed,
            InventoryContext { processes: true, native_enrolled: false }, mcp_session.as_ref(),
        ).await.map_err(RpcError::internal)?;
        let shared = Arc::downgrade(self);
        let notify_session = sid.to_owned();
        let binding = PolicyBinding::with_mcp_session(parsed, inventory, &session.profile_root, Some(Box::new(move |binding: &PolicyBinding| {
            let Some(shared) = shared.upgrade() else { return };
            let Ok(handle) = tokio::runtime::Handle::try_current() else { return };
            let report = binding.report();
            let sid = notify_session.clone();
            handle.spawn(async move {
                let session = shared.sessions.lock().await.get(&sid).cloned();
                if let Some(session) = session {
                    shared.emit(&session, "session.policy", report);
                }
            });
        })), mcp_session);
        self.policies.install(sid, binding.clone(), &peer.id);
        let report = binding.report();
        self.emit(&session, "session.policy", report.clone());
        self.emit(&session, "session.info", self.info(&session));
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_extension_is_advertised_with_the_engine_name() {
        assert!(crate::RUNTIME_CAPABILITIES.contains(&policy::EXTENSION));
        assert!(METHODS.iter().all(|method| crate::permissions::operation(method).is_some() || host_only(method)));
        assert_eq!(crate::permissions::operation("session.policy.get"), Some(crate::permissions::SessionOperation::Read));
        assert_eq!(ExecutionPolicyMode::default(), ExecutionPolicyMode::Optional);
        assert!(ExecutionPolicyMode::Required > ExecutionPolicyMode::Optional);
    }

    #[test]
    fn a_managed_build_always_launches_in_required_mode() {
        assert!(std::env::var_os(ExecutionPolicyMode::ENV).is_none(), "the test needs the mode variable unset");
        assert_eq!(launch_mode(true, ExecutionPolicyMode::Optional).unwrap(), ExecutionPolicyMode::Required);
        assert_eq!(launch_mode(true, ExecutionPolicyMode::Required).unwrap(), ExecutionPolicyMode::Required);
        assert_eq!(launch_mode(false, ExecutionPolicyMode::Optional).unwrap(), ExecutionPolicyMode::Optional);
        assert_eq!(launch_mode(false, ExecutionPolicyMode::Required).unwrap(), ExecutionPolicyMode::Required);
        assert_eq!(authorization(true), json!({"contract":"execution-policy-v1","supported_versions":[1],"required":true,
            "methods":["session.policy.bind","session.policy.get","session.policy.revoke"]}));
        assert_eq!(authorization(false)["required"], false);
    }

    #[test]
    fn each_mcp_session_capability_is_accepted_once_until_the_tracking_limit() {
        let grant = |capability: &str| McpSessionGrant::parse(&json!({"version":1,"endpoint":"http://127.0.0.1:1/mcp","capability":capability})).unwrap();
        let reason = |result: std::result::Result<(), RpcError>| result.unwrap_err().data["reason"].clone();
        let policies = Policies::default();
        let first = grant(&"a".repeat(43));
        policies.spend(&first).unwrap();
        assert_eq!(reason(policies.spend(&first)), "mcp_capability_reused");
        assert_eq!(reason(policies.spend(&grant(&"a".repeat(43)))), "mcp_capability_reused", "reuse is found by value, for any session");
        lock(&policies.spent_capabilities).extend((1..MAX_SPENT_CAPABILITIES - 1).map(|index| format!("filler-{index}")));
        policies.spend(&grant(&"b".repeat(43))).unwrap();
        assert_eq!(lock(&policies.spent_capabilities).len(), MAX_SPENT_CAPABILITIES);
        assert_eq!(reason(policies.spend(&grant(&"c".repeat(43)))), "mcp_session_capacity", "past the limit the gateway fails closed");
    }

    #[test]
    fn a_turn_view_names_its_admission_and_whether_anyone_attends_it() {
        let root = tempfile::tempdir().unwrap();
        let parsed = ExecutionPolicy::parse(&json!({"version":1,"policy_id":"p","revision":1,"actor":"quirky","role":"reviewer",
            "profile":"profile","session":"s","gateway_generation":1,"tools":[]})).unwrap();
        let binding = PolicyBinding::new(parsed, Default::default(), root.path(), None);
        assert!(binding.turn().is_none());
        let attended = for_turn(&binding, "admission-1", false);
        assert_eq!(attended.turn().map(|turn| (turn.turn.as_str(), turn.origin)), Some(("admission-1", mcp_session::CallOrigin::Interactive)));
        let unattended = for_turn(&binding, "admission-2", true);
        assert_eq!(unattended.turn().map(|turn| (turn.turn.as_str(), turn.origin)), Some(("admission-2", mcp_session::CallOrigin::Unattended)));
        unattended.revoke();
        assert_eq!(binding.state(), BindingState::Revoked, "every view shares the session's binding");
    }

    #[test]
    fn the_host_key_guards_authority_and_lifecycle_verbs_only() {
        for verb in ["session-ticket", "rust.scoped-session-ticket", "rust.peer-session-ticket", "rust.hosted-room-ticket",
            "rust.local-token", "rust.configure-provider", "rust.stop", "rust.drain"] {
            assert!(control_needs_host_key(verb), "{verb}");
        }
        for verb in ["identify", "resolve-profile", "rust.readiness", "unknown"] {
            assert!(!control_needs_host_key(verb), "{verb}");
        }
        let key = HostKey::new("k".repeat(32)).unwrap();
        assert!(key.matches(&"k".repeat(32)) && !key.matches(&"k".repeat(31)) && !key.matches(""));
        assert_eq!(format!("{key:?}"), "HostKey(..)");
        assert!(HostKey::new("short").is_err() && HostKey::new(format!("{} x", "k".repeat(32))).is_err());
    }
}
