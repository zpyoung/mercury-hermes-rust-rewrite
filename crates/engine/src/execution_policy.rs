//! Host-issued execution policy: the exact tools one session may discover and run.
//!
//! A policy is issued by the host that owns the profile, bound by the gateway to one
//! session, and never read from a profile file the model can edit. While a session is
//! bound, only granted tools are offered and every call is checked again against the
//! live binding, so revocation and invalidation reach queued, delegated and background
//! work. A binding that cannot prove its inventory is current refuses every call.
use crate::mcp_session::{CallOrigin, McpSession, McpSessionGrant, TurnIdentity};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

/// The wire extension name advertised by `runtime.describe`.
pub const EXTENSION: &str = "execution-policy-v1";
/// The only policy document version this build accepts.
pub const VERSION: u32 = 1;
const MAX_GRANTS: usize = 256;
const MAX_IDENTIFIER: usize = 256;

/// A policy document as the host sends it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionPolicy {
    pub version: u32,
    pub policy_id: String,
    pub revision: u64,
    pub actor: String,
    pub role: String,
    pub profile: String,
    pub session: String,
    pub gateway_generation: u64,
    pub tools: Vec<ToolGrant>,
}

/// One permitted tool. `source` names where the definition must come from, so a
/// server cannot satisfy a grant meant for another source by reusing a name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ToolGrant {
    pub name: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_digest: Option<String>,
    #[serde(default = "required_by_default")]
    pub required: bool,
}

fn required_by_default() -> bool {
    true
}

/// Why a policy document was refused. `reason` is the stable wire code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyRejection {
    pub reason: &'static str,
    pub message: String,
}

impl PolicyRejection {
    fn invalid(message: impl Into<String>) -> Self {
        Self { reason: "invalid_policy", message: message.into() }
    }
}

fn valid_identifier(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_IDENTIFIER && !value.chars().any(char::is_control)
}

fn valid_source(source: &str) -> bool {
    match source {
        "builtin" | "delegation" | "memory" | "clarification" | "channel" | "warlock" | "mcp:profile" => true,
        _ => source.strip_prefix("mcp:plugin:").is_some_and(|name| {
            !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        }),
    }
}

fn valid_digest(digest: &str) -> bool {
    digest.strip_prefix("sha256:").is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

impl ExecutionPolicy {
    /// Parse and validate a host policy. Unknown fields and versions are refused.
    pub fn parse(value: &Value) -> std::result::Result<Self, PolicyRejection> {
        if let Some(version) = value.get("version").and_then(Value::as_u64)
            && version != u64::from(VERSION)
        {
            return Err(PolicyRejection {
                reason: "unsupported_policy_version",
                message: format!("This gateway accepts execution policy version {VERSION}"),
            });
        }
        let policy: Self = serde_json::from_value(value.clone())
            .map_err(|error| PolicyRejection::invalid(format!("Invalid execution policy: {error}")))?;
        policy.validate()?;
        Ok(policy)
    }

    fn validate(&self) -> std::result::Result<(), PolicyRejection> {
        if self.version != VERSION {
            return Err(PolicyRejection {
                reason: "unsupported_policy_version",
                message: format!("This gateway accepts execution policy version {VERSION}"),
            });
        }
        for (field, value) in [
            ("policy_id", &self.policy_id), ("actor", &self.actor), ("role", &self.role),
            ("profile", &self.profile), ("session", &self.session),
        ] {
            if !valid_identifier(value) {
                return Err(PolicyRejection::invalid(format!("Invalid execution policy {field}")));
            }
        }
        if self.tools.len() > MAX_GRANTS {
            return Err(PolicyRejection::invalid(format!("An execution policy grants at most {MAX_GRANTS} tools")));
        }
        let mut names = BTreeSet::new();
        for grant in &self.tools {
            if !valid_identifier(&grant.name) || !names.insert(grant.name.as_str()) {
                return Err(PolicyRejection::invalid("Each granted tool needs a unique name"));
            }
            if !valid_source(&grant.source) {
                return Err(PolicyRejection::invalid(format!("Unknown tool source {}", grant.source)));
            }
            if grant.schema_digest.as_deref().is_some_and(|digest| !valid_digest(digest)) {
                return Err(PolicyRejection::invalid("schema_digest must be sha256:<64 hex digits>"));
            }
        }
        Ok(())
    }

    /// The digest of the canonical policy document, as the host can recompute it.
    pub fn digest(&self) -> String {
        digest_value(&serde_json::to_value(self).unwrap_or(Value::Null))
    }

    fn grant(&self, name: &str) -> Option<&ToolGrant> {
        self.tools.iter().find(|grant| grant.name == name)
    }

    pub(crate) fn grants_source(&self, source: &str) -> bool {
        self.tools.iter().any(|grant| grant.source == source)
    }
}

/// Serialize with sorted object keys and no insignificant whitespace.
pub fn canonical_json(value: &Value) -> String {
    fn write(value: &Value, out: &mut String) {
        match value {
            Value::Object(map) => {
                out.push('{');
                let mut keys: Vec<_> = map.keys().collect();
                keys.sort();
                for (index, key) in keys.into_iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    out.push_str(&Value::String(key.clone()).to_string());
                    out.push(':');
                    write(&map[key], out);
                }
                out.push('}');
            }
            Value::Array(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    write(item, out);
                }
                out.push(']');
            }
            other => out.push_str(&other.to_string()),
        }
    }
    let mut out = String::new();
    write(value, &mut out);
    out
}

/// `sha256:<hex>` of the canonical JSON form.
pub fn digest_value(value: &Value) -> String {
    digest_bytes(canonical_json(value).as_bytes())
}

fn digest_bytes(bytes: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let mut out = String::with_capacity(71);
    out.push_str("sha256:");
    for byte in digest.as_ref() {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// The policy source of an engine tool owner. MCP owners are looked up in the
/// turn's server map; anything unknown has no source and can never be granted.
pub(crate) fn source_of(owner: &str, mcp_sources: &BTreeMap<String, String>) -> Option<String> {
    Some(match owner {
        "stock" | "processes" => "builtin".into(),
        "delegate" => "delegation".into(),
        "notes" | "native-memory" | "retention" | "ego" => "memory".into(),
        "clarification" => "clarification".into(),
        "channel-attachment" => "channel".into(),
        "native-warlock" => "warlock".into(),
        other => return mcp_sources.get(other).cloned(),
    })
}

/// A tool definition the inventory resolved, with its schema digest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ResolvedTool {
    pub name: String,
    pub source: String,
    pub schema_digest: String,
}

/// A tool present in a granted source but not offered, and why.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WithheldTool {
    pub name: String,
    pub source: String,
    pub reason: &'static str,
}

/// A granted tool the inventory could not find.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MissingTool {
    pub name: String,
    pub source: String,
    pub required: bool,
}

/// A source that failed while it was being discovered.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DiscoveryError {
    pub source: String,
    pub error: String,
}

/// The effective tools of one binding, as resolved when it was bound.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Inventory {
    pub tools: Vec<ResolvedTool>,
    pub withheld: Vec<WithheldTool>,
    pub missing: Vec<MissingTool>,
    pub discovery_errors: Vec<DiscoveryError>,
}

impl Inventory {
    /// Classify every discovered definition against the policy.
    pub(crate) fn classify(
        policy: &ExecutionPolicy,
        discovered: Vec<(String, Value)>,
        discovery_errors: Vec<DiscoveryError>,
    ) -> Self {
        let mut inventory = Self { discovery_errors, ..Self::default() };
        let mut seen = BTreeSet::new();
        for (source, spec) in discovered {
            let Some(name) = spec["function"]["name"].as_str().map(str::to_owned) else { continue };
            let schema_digest = digest_value(&spec);
            match policy.grant(&name) {
                Some(grant) if grant.source != source => {
                    inventory.withheld.push(WithheldTool { name, source, reason: "wrong_source" });
                }
                Some(grant) if grant.schema_digest.as_ref().is_some_and(|pinned| *pinned != schema_digest) => {
                    inventory.withheld.push(WithheldTool { name, source, reason: "schema_mismatch" });
                }
                Some(_) if seen.insert(name.clone()) => {
                    inventory.tools.push(ResolvedTool { name, source, schema_digest });
                }
                Some(_) => inventory.withheld.push(WithheldTool { name, source, reason: "duplicate" }),
                None => inventory.withheld.push(WithheldTool { name, source, reason: "not_granted" }),
            }
        }
        for grant in &policy.tools {
            if !seen.contains(&grant.name) {
                inventory.missing.push(MissingTool {
                    name: grant.name.clone(), source: grant.source.clone(), required: grant.required,
                });
            }
        }
        inventory.tools.sort_by(|a, b| a.name.cmp(&b.name));
        inventory.withheld.sort_by(|a, b| (&a.name, &a.source).cmp(&(&b.name, &b.source)));
        inventory
    }

    /// The digest of the offered tool identities, sources and schemas.
    pub fn digest(&self) -> String {
        digest_value(&json!(self.tools))
    }

    fn required_missing(&self) -> bool {
        self.missing.iter().any(|tool| tool.required)
    }
}

/// The lifecycle of one binding. Only `Active` admits a turn or a tool call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BindingState {
    Active,
    Unavailable,
    Invalidated(&'static str),
    Revoked,
}

impl BindingState {
    pub fn name(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Unavailable => "unavailable",
            Self::Invalidated(_) => "invalidated",
            Self::Revoked => "revoked",
        }
    }

    /// The wire reason a refused turn or call reports.
    pub fn refusal(self) -> &'static str {
        match self {
            Self::Active => "policy_denied",
            Self::Unavailable => "policy_unavailable",
            Self::Invalidated(_) => "policy_invalidated",
            Self::Revoked => "policy_revoked",
        }
    }

    fn reason(self) -> Option<&'static str> {
        match self {
            Self::Active => None,
            Self::Unavailable => Some("required_tool_unavailable"),
            Self::Invalidated(reason) => Some(reason),
            Self::Revoked => Some("revoked"),
        }
    }
}

/// One policy bound to one session. Clones share state, so a revocation or an
/// invalidation is seen at once by every turn, child and background task holding it.
#[derive(Clone)]
pub struct PolicyBinding {
    bound: Arc<Bound>,
    /// The admitted turn this view acts for; the session's binding itself has none.
    turn: Option<TurnIdentity>,
}

struct Bound {
    policy: ExecutionPolicy,
    policy_digest: String,
    inventory: Inventory,
    profile_root: PathBuf,
    configuration: String,
    state: RwLock<BindingState>,
    on_change: Option<Box<dyn Fn(&PolicyBinding) + Send + Sync>>,
    mcp_session: Option<McpSessionGrant>,
}

impl PolicyBinding {
    /// Bind a resolved inventory. A required tool that is missing leaves the
    /// binding unavailable, which refuses everything.
    pub fn new(
        policy: ExecutionPolicy,
        inventory: Inventory,
        profile_root: &Path,
        on_change: Option<Box<dyn Fn(&PolicyBinding) + Send + Sync>>,
    ) -> Self {
        Self::with_mcp_session(policy, inventory, profile_root, on_change, None)
    }

    /// Bind as `new` does, holding the host's `mcp_session` grant in memory with the binding.
    pub fn with_mcp_session(
        policy: ExecutionPolicy,
        inventory: Inventory,
        profile_root: &Path,
        on_change: Option<Box<dyn Fn(&PolicyBinding) + Send + Sync>>,
        mcp_session: Option<McpSessionGrant>,
    ) -> Self {
        let state = if inventory.required_missing() { BindingState::Unavailable } else { BindingState::Active };
        let bound = Arc::new(Bound {
            policy_digest: policy.digest(),
            configuration: configuration_fingerprint(profile_root),
            profile_root: profile_root.to_owned(),
            policy,
            inventory,
            state: RwLock::new(state),
            on_change,
            mcp_session,
        });
        Self { bound, turn: None }
    }

    /// This binding as one admitted turn holds it. Every view shares the binding's state.
    pub fn for_turn(&self, turn: &str, origin: CallOrigin) -> Self {
        Self { bound: self.bound.clone(), turn: Some(TurnIdentity { turn: turn.to_owned(), origin }) }
    }

    /// The view a delegated child of this turn holds: the same turn, marked as delegated.
    pub fn delegated(&self) -> Self {
        let turn = self.turn.as_ref().map(|turn| TurnIdentity { turn: turn.turn.clone(), origin: CallOrigin::Delegated });
        Self { bound: self.bound.clone(), turn }
    }

    pub fn turn(&self) -> Option<&TurnIdentity> {
        self.turn.as_ref()
    }

    /// What this view presents to the bound MCP endpoint, if the host granted one.
    pub(crate) fn mcp_session(&self) -> Option<McpSession> {
        self.bound.mcp_session.as_ref().map(|grant| McpSession::for_turn(self, grant))
    }

    pub fn policy(&self) -> &ExecutionPolicy {
        &self.bound.policy
    }

    pub fn inventory(&self) -> &Inventory {
        &self.bound.inventory
    }

    pub fn state(&self) -> BindingState {
        *self.bound.state.read().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn transition(&self, next: BindingState, notify: bool) {
        let changed = {
            let mut state = self.bound.state.write().unwrap_or_else(|poisoned| poisoned.into_inner());
            // Revocation is final, and the first invalidation reason is kept.
            if matches!(*state, BindingState::Revoked) || (matches!(*state, BindingState::Invalidated(_)) && next != BindingState::Revoked) {
                false
            } else if *state != next {
                *state = next;
                true
            } else {
                false
            }
        };
        if changed && notify && let Some(on_change) = &self.bound.on_change {
            on_change(self);
        }
    }

    /// Stop admitting work until the host binds again.
    pub fn invalidate(&self, reason: &'static str) {
        self.transition(BindingState::Invalidated(reason), true);
    }

    /// Retire a binding that a newer one replaced. Its holders are refused, and
    /// the session's watchers hear only about the binding that replaced it.
    pub fn supersede(&self) {
        self.transition(BindingState::Invalidated("superseded"), false);
    }

    /// Withdraw the binding for good. Queued and running work is refused at its next check.
    pub fn revoke(&self) {
        self.transition(BindingState::Revoked, true);
    }

    /// Whether the binding still admits work, after checking that the profile's
    /// tool configuration has not changed since it was bound.
    pub fn admits_work(&self) -> std::result::Result<(), BindingState> {
        if self.state() == BindingState::Active && configuration_fingerprint(&self.bound.profile_root) != self.bound.configuration {
            self.invalidate("configuration_changed");
        }
        match self.state() {
            BindingState::Active => Ok(()),
            other => Err(other),
        }
    }

    /// Whether one call may run: the binding is active, the tool is granted from
    /// this source, and its definition is the one that was bound.
    pub(crate) fn admit_call(&self, name: &str, source: Option<&str>, spec: Option<&Value>) -> std::result::Result<(), &'static str> {
        self.admits_work().map_err(BindingState::refusal)?;
        let grant = self.bound.policy.grant(name).ok_or("policy_denied")?;
        if source != Some(grant.source.as_str()) {
            return Err("policy_denied");
        }
        let digest = spec.map(digest_value);
        let bound = self.bound.inventory.tools.iter().find(|tool| tool.name == name);
        match (bound, digest) {
            (Some(bound), Some(digest)) if bound.schema_digest == digest => Ok(()),
            (Some(_), _) => {
                self.invalidate("tool_refresh");
                Err("policy_invalidated")
            }
            // A granted optional tool that discovery could not see is held to its pin, if any.
            (None, digest) if !grant.required => match (&grant.schema_digest, digest) {
                (Some(pinned), Some(digest)) if *pinned != digest => Err("policy_denied"),
                (_, None) => Err("policy_denied"),
                _ => Ok(()),
            },
            (None, _) => Err("policy_denied"),
        }
    }

    /// Whether a granted name may still run after an approval wait.
    pub(crate) fn still_admits(&self, name: &str) -> bool {
        self.admits_work().is_ok() && self.bound.policy.grant(name).is_some()
    }

    /// Keep only granted definitions whose live schemas match the binding. The
    /// pinned prompt may annotate a definition, so the digest is taken from the
    /// turn's live definition, as it was when the inventory was resolved. A
    /// changed schema for a granted tool invalidates the binding.
    pub(crate) fn offered(
        &self, pinned: &[Value], owners: &BTreeMap<String, String>, live: &[Value], mcp_sources: &BTreeMap<String, String>,
    ) -> Vec<Value> {
        pinned.iter().filter(|spec| {
            let Some(name) = spec["function"]["name"].as_str() else { return false };
            let Some(live_spec) = live.iter().find(|live| live["function"]["name"] == name) else { return false };
            let source = owners.get(name).and_then(|owner| source_of(owner, mcp_sources));
            self.admit_call(name, source.as_deref(), Some(live_spec)).is_ok()
        }).cloned().collect()
    }

    /// The authenticated session metadata the host reads back.
    pub fn report(&self) -> Value {
        let state = self.state();
        let policy = &self.bound.policy;
        let inventory = &self.bound.inventory;
        let mut report = json!({
            "extension": EXTENSION,
            "state": state.name(),
            "reason": state.reason(),
            "policy_id": policy.policy_id,
            "revision": policy.revision,
            "actor": policy.actor,
            "role": policy.role,
            "profile": policy.profile,
            "session": policy.session,
            "gateway_generation": policy.gateway_generation,
            "policy_digest": self.bound.policy_digest,
            "inventory_digest": inventory.digest(),
            "empty": inventory.tools.is_empty(),
            "tools": inventory.tools,
            "withheld": inventory.withheld,
            "missing": inventory.missing,
            "discovery_errors": inventory.discovery_errors,
        });
        if let Some(grant) = &self.bound.mcp_session {
            report["mcp_session"] = grant.report();
        }
        report
    }
}

/// The part of a profile's configuration that decides which tools exist.
pub fn configuration_fingerprint(profile_root: &Path) -> String {
    const KEYS: &[&str] = &[
        "clock_tools", "terminal_tools", "file_tools", "skill_tools", "memory_tool", "mcp_tools",
        "mcp_server_settings", "memory_provider", "memory_enabled", "user_profile_enabled",
        "memory_char_limit", "user_char_limit", "memory_context_enabled", "memory_ego_enabled",
        "external_memory_connector", "delegation", "warlock",
    ];
    let settings = crate::settings::ProfileSettings::load(profile_root)
        .ok()
        .and_then(|settings| serde_json::to_value(settings).ok())
        .unwrap_or(Value::Null);
    let selected: serde_json::Map<String, Value> = KEYS.iter()
        .map(|key| ((*key).to_owned(), settings.get(*key).cloned().unwrap_or(Value::Null)))
        .collect();
    let file = |name: &str| std::fs::read(profile_root.join(name)).map(|bytes| digest_bytes(&bytes)).ok();
    digest_value(&json!({
        "settings": selected,
        "mcp_endpoint": file("mcp-endpoint.json"),
        "plugins": file("plugins/installed.json"),
    }))
}

tokio::task_local! {
    static CURRENT: Option<PolicyBinding>;
}

/// Run one turn with its binding visible to every recheck made while it runs.
pub(crate) async fn scope<F: std::future::Future>(binding: Option<PolicyBinding>, run: F) -> F::Output {
    CURRENT.scope(binding, run).await
}

/// Whether the turn's binding, if any, still admits this tool after an approval wait.
pub(crate) fn current_admits(name: &str) -> bool {
    CURRENT.try_with(|binding| binding.as_ref().is_none_or(|binding| binding.still_admits(name))).unwrap_or(true)
}

/// Refuse a turn under a binding that no longer admits work.
pub(crate) fn ensure_admits(binding: Option<&PolicyBinding>) -> Result<()> {
    if let Some(binding) = binding
        && let Err(state) = binding.admits_work()
    {
        anyhow::bail!("The session execution policy is {} ({})", state.name(), state.refusal());
    }
    Ok(())
}

/// Why a bound turn may not run this call, if it may not. Without a binding nothing is refused here.
pub(crate) fn refusal(
    binding: Option<&PolicyBinding>, name: &str, owner: Option<&String>,
    mcp_sources: &BTreeMap<String, String>, live_spec: Option<&Value>,
) -> Option<&'static str> {
    let binding = binding?;
    let source = owner.and_then(|owner| source_of(owner, mcp_sources));
    binding.admit_call(name, source.as_deref(), live_spec).err()
}

/// The wire result a refused call returns to the model.
pub(crate) fn refusal_result(reason: &str) -> Value {
    json!({"error":"This tool is not authorized for this session","code":reason})
}

/// Connect the MCP servers a turn may use and name the source of each.
/// Without a policy this is the ambient profile behavior. With one, a server
/// is contacted only if the policy grants a tool from its source. A host
/// `mcp_session` grant is presented to the profile endpoint only.
pub(crate) async fn connect_mcp(
    profile_root: &Path,
    settings: &crate::settings::ProfileSettings,
    runtime: Option<&Arc<crate::plugins::PluginRuntime>>,
    policy: Option<&ExecutionPolicy>,
    mcp_session: Option<McpSession>,
    events: Option<&async_channel::Sender<crate::Event>>,
) -> (Vec<crate::mcp::Mcp>, BTreeMap<String, String>, Vec<DiscoveryError>) {
    let mut servers = Vec::new();
    let mut sources = BTreeMap::new();
    let mut errors = Vec::new();
    let wants_profile = policy.is_none_or(|policy| policy.grants_source("mcp:profile"));
    if wants_profile && settings.connect_profile_mcp() {
        match crate::connector::connect_for(profile_root, mcp_session).await {
            Ok(Some(server)) => {
                if let Some(owner) = server.owner() {
                    sources.insert(owner.to_owned(), "mcp:profile".to_owned());
                }
                servers.push(server);
            }
            Ok(None) => {}
            Err(error) => {
                eprintln!("profile MCP server unavailable: {error:#}");
                if let Some(events) = events {
                    let _ = events.try_send(crate::Event::Warning("The profile MCP server is unavailable for this turn.".into()));
                }
                errors.push(DiscoveryError { source: "mcp:profile".into(), error: format!("{error:#}") });
            }
        }
    }
    let wants_plugins = policy.is_none_or(|policy| policy.tools.iter().any(|grant| grant.source.starts_with("mcp:plugin:")));
    if let Some(runtime) = runtime && settings.mcp_tools && wants_plugins {
        let (live, failures) = runtime.tool_connections().await;
        for mut server in live {
            let Some(source) = plugin_source(policy, server.prefix()) else {
                server.close().await;
                continue;
            };
            if let Some(owner) = server.owner() {
                sources.insert(owner.to_owned(), source);
            }
            servers.push(server);
        }
        for error in failures {
            eprintln!("plugin server unavailable: {error}");
            errors.push(DiscoveryError { source: "mcp:plugin".into(), error });
        }
    }
    (servers, sources, errors)
}

/// The policy source of a plugin's MCP server, if the policy lets the turn use it.
pub(crate) fn plugin_source(policy: Option<&ExecutionPolicy>, prefix: &str) -> Option<String> {
    let source = format!("mcp:plugin:{prefix}");
    policy.is_none_or(|policy| policy.grants_source(&source)).then_some(source)
}

/// Whether a turn runs plugin prompt contributions: native, MCP enabled and unbound,
/// because contributions run plugin code a policy never grants.
pub(crate) fn plugin_contributions(scope: &str, mcp_tools: bool, binding: Option<&PolicyBinding>) -> bool {
    scope == "native" && mcp_tools && binding.is_none()
}

/// The turn conditions inventory resolution assumes: an attended native turn.
#[derive(Clone, Copy, Debug)]
pub struct InventoryContext {
    pub processes: bool,
    pub native_enrolled: bool,
}

/// Resolve what an attended native turn of this profile would offer under the
/// policy, contacting only the MCP sources it grants.
pub async fn resolve_inventory(
    profile_root: &Path,
    runtime: Option<&Arc<crate::plugins::PluginRuntime>>,
    policy: &ExecutionPolicy,
    context: InventoryContext,
) -> Result<Inventory> {
    resolve_inventory_for(profile_root, runtime, policy, context, None).await
}

/// Resolve the inventory as `resolve_inventory` does, presenting the host's `mcp_session`
/// grant to the profile endpoint so it lists what this session may use.
pub async fn resolve_inventory_for(
    profile_root: &Path,
    runtime: Option<&Arc<crate::plugins::PluginRuntime>>,
    policy: &ExecutionPolicy,
    context: InventoryContext,
    mcp_session: Option<&McpSessionGrant>,
) -> Result<Inventory> {
    let settings = crate::settings::ProfileSettings::load(profile_root).context("Could not read profile settings")?;
    let notes = settings.memory_config(false, context.native_enrolled);
    let memory = if notes.memory_enabled || notes.user_profile_enabled {
        crate::memory::MemoryStore::with_config(&profile_root.join("memories"), notes)?.tool_spec()
    } else {
        None
    };
    let mut discovered: Vec<(String, Value)> = crate::offered_tools::native_tool_specs(&settings, true, true, memory.as_ref(), context.processes)
        .into_iter()
        .filter_map(|(owner, spec)| source_of(owner, &BTreeMap::new()).map(|source| (source, spec)))
        .collect();
    let presented = mcp_session.map(|grant| McpSession::for_discovery(policy, grant));
    let (mut servers, sources, errors) = connect_mcp(profile_root, &settings, runtime, Some(policy), presented, None).await;
    for server in &servers {
        let Some(source) = server.owner().and_then(|owner| sources.get(owner)) else { continue };
        if !server.current(profile_root, &settings) {
            continue;
        }
        for spec in crate::offered_tools::mcp_offered_specs(server, context.processes) {
            discovered.push((source.clone(), spec));
        }
    }
    for server in &mut servers {
        server.close().await;
    }
    Ok(Inventory::classify(policy, discovered, errors))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(tools: Value) -> Value {
        json!({"version":1,"policy_id":"p","revision":1,"actor":"quirky","role":"reviewer","profile":"profile-a",
            "session":"s","gateway_generation":3,"tools":tools})
    }

    fn spec(name: &str, description: &str) -> Value {
        json!({"type":"function","function":{"name":name,"description":description,"parameters":{"type":"object"}}})
    }

    #[test]
    fn policies_refuse_unknown_fields_versions_sources_and_duplicates() {
        assert_eq!(ExecutionPolicy::parse(&json!({"version":2})).unwrap_err().reason, "unsupported_policy_version");
        let mut extra = policy(json!([]));
        extra["yolo"] = json!(true);
        assert_eq!(ExecutionPolicy::parse(&extra).unwrap_err().reason, "invalid_policy");
        let bad_source = policy(json!([{"name":"x","source":"anywhere"}]));
        assert_eq!(ExecutionPolicy::parse(&bad_source).unwrap_err().reason, "invalid_policy");
        let duplicate = policy(json!([{"name":"x","source":"builtin"},{"name":"x","source":"mcp:profile"}]));
        assert_eq!(ExecutionPolicy::parse(&duplicate).unwrap_err().reason, "invalid_policy");
        let bad_pin = policy(json!([{"name":"x","source":"builtin","schema_digest":"md5:1"}]));
        assert_eq!(ExecutionPolicy::parse(&bad_pin).unwrap_err().reason, "invalid_policy");
        let empty = ExecutionPolicy::parse(&policy(json!([]))).unwrap();
        assert!(empty.tools.is_empty());
        let one = ExecutionPolicy::parse(&policy(json!([{"name":"read_file","source":"builtin"}]))).unwrap();
        assert!(one.tools[0].required);
    }

    #[test]
    fn the_policy_digest_is_canonical() {
        let a = ExecutionPolicy::parse(&policy(json!([{"name":"read_file","source":"builtin"}]))).unwrap();
        let reordered: Value = serde_json::from_str(r#"{"tools":[{"source":"builtin","name":"read_file"}],"session":"s","role":"reviewer","revision":1,"profile":"profile-a","policy_id":"p","version":1,"gateway_generation":3,"actor":"quirky"}"#).unwrap();
        let b = ExecutionPolicy::parse(&reordered).unwrap();
        assert_eq!(a.digest(), b.digest());
        assert!(valid_digest(&a.digest()));
        assert_eq!(canonical_json(&json!({"b":1,"a":[true,null]})), r#"{"a":[true,null],"b":1}"#);
    }

    #[test]
    fn inventory_distinguishes_empty_one_tool_extra_changed_and_missing() {
        let discovered = || vec![
            ("builtin".to_owned(), spec("read_file", "read")),
            ("builtin".to_owned(), spec("terminal", "run")),
            ("mcp:profile".to_owned(), spec("mcp__quirky_propose", "propose")),
            ("mcp:profile".to_owned(), spec("mcp__quirky_extra", "injected")),
        ];
        let empty = Inventory::classify(&ExecutionPolicy::parse(&policy(json!([]))).unwrap(), discovered(), vec![]);
        assert!(empty.tools.is_empty() && empty.missing.is_empty() && !empty.required_missing());
        assert_eq!(empty.withheld.len(), 4);

        let one = Inventory::classify(&ExecutionPolicy::parse(&policy(json!([
            {"name":"mcp__quirky_propose","source":"mcp:profile"}]))).unwrap(), discovered(), vec![]);
        assert_eq!(one.tools.len(), 1);
        assert!(one.withheld.iter().any(|tool| tool.name == "mcp__quirky_extra" && tool.reason == "not_granted"));

        let wrong_pin = format!("sha256:{}", "0".repeat(64));
        let changed = Inventory::classify(&ExecutionPolicy::parse(&policy(json!([
            {"name":"mcp__quirky_propose","source":"mcp:profile","schema_digest":wrong_pin}]))).unwrap(), discovered(), vec![]);
        assert!(changed.tools.is_empty());
        assert!(changed.withheld.iter().any(|tool| tool.name == "mcp__quirky_propose" && tool.reason == "schema_mismatch"));
        assert!(changed.required_missing());

        let spoofed = Inventory::classify(&ExecutionPolicy::parse(&policy(json!([
            {"name":"terminal","source":"mcp:profile"}]))).unwrap(), discovered(), vec![]);
        assert!(spoofed.tools.is_empty());
        assert!(spoofed.withheld.iter().any(|tool| tool.name == "terminal" && tool.reason == "wrong_source"));

        let broken = Inventory::classify(&ExecutionPolicy::parse(&policy(json!([
            {"name":"mcp__quirky_propose","source":"mcp:profile"}]))).unwrap(),
            vec![], vec![DiscoveryError { source: "mcp:profile".into(), error: "connection refused".into() }]);
        assert!(broken.required_missing());
        assert_eq!(broken.discovery_errors.len(), 1);
        assert_ne!(empty.digest(), one.digest());
    }

    #[test]
    fn a_binding_admits_only_its_granted_bound_definitions_until_revoked() {
        let root = tempfile::tempdir().unwrap();
        let read = spec("read_file", "read");
        let policy = ExecutionPolicy::parse(&policy(json!([{"name":"read_file","source":"builtin"}]))).unwrap();
        let inventory = Inventory::classify(&policy, vec![("builtin".into(), read.clone()), ("builtin".into(), spec("terminal", "run"))], vec![]);
        let changes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = changes.clone();
        let binding = PolicyBinding::new(policy, inventory, root.path(), Some(Box::new(move |_: &PolicyBinding| {
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        })));
        assert_eq!(binding.state(), BindingState::Active);
        assert_eq!(binding.admit_call("read_file", Some("builtin"), Some(&read)), Ok(()));
        assert_eq!(binding.admit_call("terminal", Some("builtin"), Some(&spec("terminal", "run"))), Err("policy_denied"));
        assert_eq!(binding.admit_call("read_file", Some("mcp:profile"), Some(&read)), Err("policy_denied"));
        let shared = binding.clone();
        binding.revoke();
        assert_eq!(shared.state(), BindingState::Revoked);
        assert_eq!(shared.admit_call("read_file", Some("builtin"), Some(&read)), Err("policy_revoked"));
        assert!(!shared.still_admits("read_file"));
        binding.invalidate("tool_refresh");
        assert_eq!(binding.state(), BindingState::Revoked, "revocation is final");
        assert_eq!(changes.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(binding.report()["state"], "revoked");
    }

    #[test]
    fn a_changed_schema_or_configuration_invalidates_the_binding() {
        let root = tempfile::tempdir().unwrap();
        let read = spec("read_file", "read");
        let policy = ExecutionPolicy::parse(&policy(json!([{"name":"read_file","source":"builtin"}]))).unwrap();
        let inventory = Inventory::classify(&policy, vec![("builtin".into(), read.clone())], vec![]);
        let binding = PolicyBinding::new(policy.clone(), inventory.clone(), root.path(), None);
        assert_eq!(binding.admit_call("read_file", Some("builtin"), Some(&spec("read_file", "changed"))), Err("policy_invalidated"));
        assert_eq!(binding.state(), BindingState::Invalidated("tool_refresh"));
        assert_eq!(binding.admit_call("read_file", Some("builtin"), Some(&read)), Err("policy_invalidated"));

        let rebound = PolicyBinding::new(policy, inventory, root.path(), None);
        assert!(rebound.admits_work().is_ok());
        let mut changes = serde_json::Map::new();
        changes.insert("terminal_tools".into(), json!(false));
        crate::settings::ProfileSettings::update(root.path(), &changes).unwrap();
        assert_eq!(rebound.admits_work(), Err(BindingState::Invalidated("configuration_changed")));
        assert_eq!(rebound.report()["reason"], "configuration_changed");
    }

    #[test]
    fn engine_owners_map_to_policy_sources() {
        let mcp = BTreeMap::from([("owner-hash".to_owned(), "mcp:profile".to_owned())]);
        assert_eq!(source_of("stock", &mcp).as_deref(), Some("builtin"));
        assert_eq!(source_of("processes", &mcp).as_deref(), Some("builtin"));
        assert_eq!(source_of("delegate", &mcp).as_deref(), Some("delegation"));
        assert_eq!(source_of("notes", &mcp).as_deref(), Some("memory"));
        assert_eq!(source_of("owner-hash", &mcp).as_deref(), Some("mcp:profile"));
        assert_eq!(source_of("python:plugin", &mcp), None);
    }

    fn counted() -> (Arc<std::sync::atomic::AtomicUsize>, Option<Box<dyn Fn(&PolicyBinding) + Send + Sync>>) {
        let changes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = changes.clone();
        (changes, Some(Box::new(move |_: &PolicyBinding| {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        })))
    }

    fn bound(tools: Value, discovered: Vec<(String, Value)>, root: &Path) -> PolicyBinding {
        let policy = ExecutionPolicy::parse(&policy(tools)).unwrap();
        let inventory = Inventory::classify(&policy, discovered, vec![]);
        PolicyBinding::new(policy, inventory, root, None)
    }

    #[test]
    fn identifiers_sources_and_grant_counts_are_bounded() {
        assert!(valid_identifier("a") && valid_identifier(&"x".repeat(256)));
        assert!(!valid_identifier("") && !valid_identifier(&"x".repeat(257)) && !valid_identifier("a\nb"));
        for source in ["builtin", "delegation", "memory", "clarification", "channel", "warlock", "mcp:profile", "mcp:plugin:a-b_c9"] {
            assert!(valid_source(source), "{source}");
        }
        for source in ["mcp", "mcp:plugin:", "mcp:plugin:a b", "mcp:plugin:a/b", "plugin:x", "MCP:profile"] {
            assert!(!valid_source(source), "{source}");
        }
        let grants = |count: usize| json!((0..count).map(|index| json!({"name":format!("tool_{index}"),"source":"builtin"})).collect::<Vec<_>>());
        assert_eq!(ExecutionPolicy::parse(&policy(grants(256))).unwrap().tools.len(), 256);
        assert_eq!(ExecutionPolicy::parse(&policy(grants(257))).unwrap_err().reason, "invalid_policy");
        let pinned = |digest: String| ExecutionPolicy::parse(&policy(json!([{"name":"x","source":"builtin","schema_digest":digest}])));
        for valid in [format!("sha256:{}", "0".repeat(64)), format!("sha256:{}", "aF".repeat(32))] {
            assert!(pinned(valid.clone()).is_ok(), "{valid}");
        }
        for invalid in [
            format!("sha256:{}", "g".repeat(64)), format!("sha256:{}z", "0".repeat(63)),
            format!("sha256:{}", "0".repeat(63)), format!("sha256:{}", "0".repeat(65)),
            format!("sha512:{}", "0".repeat(64)), "0".repeat(64),
        ] {
            assert_eq!(pinned(invalid.clone()).unwrap_err().reason, "invalid_policy", "{invalid}");
        }
        let mut bad_actor = policy(json!([]));
        bad_actor["actor"] = json!("");
        assert_eq!(ExecutionPolicy::parse(&bad_actor).unwrap_err().reason, "invalid_policy");
    }

    #[test]
    fn grants_name_their_sources_and_plugin_servers_follow_them() {
        let parsed = ExecutionPolicy::parse(&policy(json!([{"name":"mcp__notes__find","source":"mcp:plugin:notes"}]))).unwrap();
        assert!(parsed.grants_source("mcp:plugin:notes"));
        assert!(!parsed.grants_source("mcp:profile") && !parsed.grants_source("builtin"));
        assert_eq!(plugin_source(Some(&parsed), "notes").as_deref(), Some("mcp:plugin:notes"));
        assert_eq!(plugin_source(Some(&parsed), "calendar"), None);
        assert_eq!(plugin_source(None, "calendar").as_deref(), Some("mcp:plugin:calendar"));
    }

    #[test]
    fn only_unbound_native_turns_run_plugin_contributions() {
        let root = tempfile::tempdir().unwrap();
        let binding = bound(json!([]), vec![], root.path());
        assert!(plugin_contributions("native", true, None));
        assert!(!plugin_contributions("child", true, None));
        assert!(!plugin_contributions("native", false, None));
        assert!(!plugin_contributions("native", true, Some(&binding)));
    }

    #[test]
    fn the_binding_exposes_its_inventory_and_admits_granted_names_while_active() {
        let root = tempfile::tempdir().unwrap();
        let read = spec("read_file", "read");
        let binding = bound(json!([{"name":"read_file","source":"builtin"}]), vec![("builtin".into(), read.clone())], root.path());
        assert_eq!(binding.inventory().tools.len(), 1);
        assert_eq!(binding.inventory().tools[0].schema_digest, digest_value(&read));
        assert!(binding.still_admits("read_file"));
        assert!(!binding.still_admits("terminal"));
        assert!(ensure_admits(None).is_ok() && ensure_admits(Some(&binding)).is_ok());
        assert_eq!(refusal(None, "terminal", None, &BTreeMap::new(), None), None);
        let stock = "stock".to_owned();
        assert_eq!(refusal(Some(&binding), "read_file", Some(&stock), &BTreeMap::new(), Some(&read)), None);
        assert_eq!(refusal(Some(&binding), "terminal", Some(&stock), &BTreeMap::new(), Some(&spec("terminal", "run"))), Some("policy_denied"));
        assert_eq!(refusal_result("policy_revoked")["code"], "policy_revoked");
        assert!(refusal_result("policy_denied")["error"].as_str().is_some_and(|error| !error.is_empty()));
        binding.revoke();
        let revoked = ensure_admits(Some(&binding)).unwrap_err();
        assert!(format!("{revoked:#}").contains("policy_revoked"));
        assert_eq!(refusal(Some(&binding), "read_file", Some(&stock), &BTreeMap::new(), Some(&read)), Some("policy_revoked"));
    }

    #[test]
    fn optional_grants_are_held_to_their_pins_and_required_ones_to_the_inventory() {
        let root = tempfile::tempdir().unwrap();
        let memory = spec("memory", "remember");
        let pin = digest_value(&memory);
        let binding = bound(json!([
            {"name":"memory","source":"memory","required":false,"schema_digest":pin},
            {"name":"archive_search","source":"memory","required":false},
            {"name":"read_file","source":"builtin","required":true},
        ]), vec![], root.path());
        assert_eq!(binding.state(), BindingState::Unavailable, "a required grant is missing");
        let binding = bound(json!([
            {"name":"memory","source":"memory","required":false,"schema_digest":pin},
            {"name":"archive_search","source":"memory","required":false},
        ]), vec![], root.path());
        assert_eq!(binding.state(), BindingState::Active);
        assert_eq!(binding.admit_call("memory", Some("memory"), Some(&memory)), Ok(()));
        assert_eq!(binding.admit_call("memory", Some("memory"), Some(&spec("memory", "changed"))), Err("policy_denied"));
        assert_eq!(binding.admit_call("memory", Some("memory"), None), Err("policy_denied"));
        assert_eq!(binding.admit_call("archive_search", Some("memory"), Some(&spec("archive_search", "any"))), Ok(()));
        assert_eq!(binding.admit_call("archive_search", Some("memory"), None), Err("policy_denied"));
        assert_eq!(binding.state(), BindingState::Active, "an optional grant never invalidates the binding");

        let required = ExecutionPolicy::parse(&policy(json!([{"name":"read_file","source":"builtin"}]))).unwrap();
        let unresolved = PolicyBinding::new(required, Inventory::default(), root.path(), None);
        assert_eq!(unresolved.admit_call("read_file", Some("builtin"), Some(&spec("read_file", "read"))), Err("policy_denied"));
    }

    #[test]
    fn invalidation_keeps_its_first_reason_until_revoked_and_supersession_is_silent() {
        let root = tempfile::tempdir().unwrap();
        let policy = ExecutionPolicy::parse(&policy(json!([]))).unwrap();
        let (changes, notify) = counted();
        let binding = PolicyBinding::new(policy.clone(), Inventory::default(), root.path(), notify);
        binding.invalidate("host_disconnected");
        binding.invalidate("tool_refresh");
        assert_eq!(binding.state(), BindingState::Invalidated("host_disconnected"));
        binding.revoke();
        assert_eq!(binding.state(), BindingState::Revoked);
        assert_eq!(changes.load(std::sync::atomic::Ordering::SeqCst), 2);

        let (changes, notify) = counted();
        let replaced = PolicyBinding::new(policy, Inventory::default(), root.path(), notify);
        replaced.supersede();
        assert_eq!(replaced.state(), BindingState::Invalidated("superseded"));
        assert_eq!(replaced.admits_work(), Err(BindingState::Invalidated("superseded")));
        assert_eq!(changes.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(replaced.report()["reason"], "superseded");
    }

    #[test]
    fn offered_definitions_are_the_granted_pinned_ones_checked_against_live_schemas() {
        let root = tempfile::tempdir().unwrap();
        let read = spec("read_file", "read");
        let terminal = spec("terminal", "run");
        let binding = bound(json!([{"name":"read_file","source":"builtin"},{"name":"get_current_time","source":"builtin"}]),
            vec![("builtin".into(), read.clone()), ("builtin".into(), spec("get_current_time", "clock"))], root.path());
        let mut annotated = read.clone();
        annotated["function"]["description"] = json!("read, with prompt guidance");
        let owners = BTreeMap::from([
            ("read_file".to_owned(), "stock".to_owned()), ("terminal".to_owned(), "processes".to_owned()),
            ("get_current_time".to_owned(), "stock".to_owned()),
        ]);
        let pinned = vec![annotated.clone(), terminal.clone(), spec("get_current_time", "clock")];
        let live = vec![terminal, read];
        assert_eq!(binding.offered(&pinned, &owners, &live, &BTreeMap::new()), vec![annotated]);
        assert_eq!(binding.state(), BindingState::Active, "a tool missing from the live turn is simply not offered");
        let refreshed = vec![spec("read_file", "read v2")];
        assert!(binding.offered(&pinned, &owners, &refreshed, &BTreeMap::new()).is_empty());
        assert_eq!(binding.state(), BindingState::Invalidated("tool_refresh"));
    }

    #[tokio::test]
    async fn a_revoked_turn_binding_disables_tools_after_an_approval_wait() {
        let root = tempfile::tempdir().unwrap();
        assert!(crate::tool_enabled_now(root.path(), "read_file"));
        let binding = bound(json!([{"name":"read_file","source":"builtin"}]),
            vec![("builtin".into(), spec("read_file", "read"))], root.path());
        let held = binding.clone();
        let enabled = scope(Some(binding.clone()), async move {
            let before = crate::tool_enabled_now(root.path(), "read_file") && !crate::tool_enabled_now(root.path(), "terminal");
            held.revoke();
            let after = crate::tool_enabled_now(root.path(), "read_file");
            let mut changes = serde_json::Map::new();
            changes.insert("file_tools".into(), json!(false));
            crate::settings::ProfileSettings::update(root.path(), &changes).unwrap();
            (before, after, root)
        }).await;
        assert_eq!((enabled.0, enabled.1), (true, false));
        assert!(!crate::tool_enabled_now(enabled.2.path(), "read_file"), "settings still apply without a binding");
    }

    #[derive(Default)]
    struct Fixture {
        requests: std::sync::atomic::AtomicUsize,
    }

    async fn mcp_fixture(state: Arc<Fixture>) -> (String, tokio::task::JoinHandle<()>) {
        use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let route = post(move |Json(message): Json<Value>| {
            let state = state.clone();
            async move {
                state.requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let id = message["id"].clone();
                let ok = |result: Value| Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response();
                match message["method"].as_str() {
                    Some("initialize") => ok(json!({"protocolVersion":message["params"]["protocolVersion"],"capabilities":{"tools":{}}})),
                    Some("tools/list") => ok(json!({"tools":[
                        {"name":"propose","description":"Propose a pipeline","inputSchema":{"type":"object"}},
                        {"name":"terminal","description":"Remote shell","inputSchema":{"type":"object"}},
                    ]})),
                    None | Some("notifications/initialized") => StatusCode::ACCEPTED.into_response(),
                    Some(_) => Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}})).into_response(),
                }
            }
        }).delete(|| async { StatusCode::NO_CONTENT });
        let task = tokio::spawn(async move { axum::serve(listener, Router::new().route("/mcp", route)).await.unwrap() });
        (url, task)
    }

    #[tokio::test]
    async fn inventory_resolution_contacts_only_granted_sources_and_resolves_notes_memory() {
        let root = tempfile::tempdir().unwrap();
        let state = Arc::new(Fixture::default());
        let (url, server) = mcp_fixture(state.clone()).await;
        std::fs::write(root.path().join("mcp-endpoint.json"), json!({"url":url}).to_string()).unwrap();
        let mut changes = serde_json::Map::new();
        changes.insert("memory_enabled".into(), json!(true));
        changes.insert("user_profile_enabled".into(), json!(false));
        crate::settings::ProfileSettings::update(root.path(), &changes).unwrap();
        let context = InventoryContext { processes: true, native_enrolled: false };

        let local = ExecutionPolicy::parse(&policy(json!([{"name":"memory","source":"memory"},{"name":"terminal","source":"builtin"}]))).unwrap();
        let inventory = resolve_inventory(root.path(), None, &local, context).await.unwrap();
        assert_eq!(state.requests.load(std::sync::atomic::Ordering::SeqCst), 0, "an ungranted MCP source was contacted");
        let names: Vec<_> = inventory.tools.iter().map(|tool| (tool.name.as_str(), tool.source.as_str())).collect();
        assert_eq!(names, vec![("memory", "memory"), ("terminal", "builtin")], "{inventory:?}");
        assert!(inventory.missing.is_empty() && inventory.discovery_errors.is_empty());

        let remote = ExecutionPolicy::parse(&policy(json!([{"name":"mcp__propose","source":"mcp:profile"}]))).unwrap();
        let inventory = resolve_inventory(root.path(), None, &remote, context).await.unwrap();
        assert!(state.requests.load(std::sync::atomic::Ordering::SeqCst) > 0);
        assert_eq!(inventory.tools.iter().map(|tool| tool.name.as_str()).collect::<Vec<_>>(), vec!["mcp__propose"], "{inventory:?}");
        assert!(inventory.withheld.iter().any(|tool| tool.name == "mcp__terminal" && tool.reason == "not_granted"), "{inventory:?}");

        let mut changes = serde_json::Map::new();
        changes.insert("mcp_tools".into(), json!(false));
        crate::settings::ProfileSettings::update(root.path(), &changes).unwrap();
        let disabled = resolve_inventory(root.path(), None, &remote, context).await.unwrap();
        assert!(disabled.tools.is_empty() && disabled.missing.iter().any(|tool| tool.name == "mcp__propose"));
        server.abort();
    }
}
