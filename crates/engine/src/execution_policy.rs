//! Host-issued execution policy: the exact tools one session may discover and run.
//!
//! A policy is issued by the host that owns the profile, bound by the gateway to one
//! session, and never read from a profile file the model can edit. While a session is
//! bound, only granted tools are offered and every call is checked again against the
//! live binding, so revocation and invalidation reach queued, delegated and background
//! work. A binding that cannot prove its inventory is current refuses every call.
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
pub struct PolicyBinding(Arc<Bound>);

struct Bound {
    policy: ExecutionPolicy,
    policy_digest: String,
    inventory: Inventory,
    profile_root: PathBuf,
    configuration: String,
    state: RwLock<BindingState>,
    on_change: Option<Box<dyn Fn(&PolicyBinding) + Send + Sync>>,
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
        let state = if inventory.required_missing() { BindingState::Unavailable } else { BindingState::Active };
        Self(Arc::new(Bound {
            policy_digest: policy.digest(),
            configuration: configuration_fingerprint(profile_root),
            profile_root: profile_root.to_owned(),
            policy,
            inventory,
            state: RwLock::new(state),
            on_change,
        }))
    }

    pub fn policy(&self) -> &ExecutionPolicy {
        &self.0.policy
    }

    pub fn inventory(&self) -> &Inventory {
        &self.0.inventory
    }

    pub fn state(&self) -> BindingState {
        *self.0.state.read().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    fn transition(&self, next: BindingState, notify: bool) {
        let changed = {
            let mut state = self.0.state.write().unwrap_or_else(|poisoned| poisoned.into_inner());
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
        if changed && notify && let Some(on_change) = &self.0.on_change {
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
        if self.state() == BindingState::Active && configuration_fingerprint(&self.0.profile_root) != self.0.configuration {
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
        let grant = self.0.policy.grant(name).ok_or("policy_denied")?;
        if source != Some(grant.source.as_str()) {
            return Err("policy_denied");
        }
        let digest = spec.map(digest_value);
        let bound = self.0.inventory.tools.iter().find(|tool| tool.name == name);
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
        self.admits_work().is_ok() && self.0.policy.grant(name).is_some()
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
        let policy = &self.0.policy;
        let inventory = &self.0.inventory;
        json!({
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
            "policy_digest": self.0.policy_digest,
            "inventory_digest": inventory.digest(),
            "empty": inventory.tools.is_empty(),
            "tools": inventory.tools,
            "withheld": inventory.withheld,
            "missing": inventory.missing,
            "discovery_errors": inventory.discovery_errors,
        })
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
/// is contacted only if the policy grants a tool from its source.
pub(crate) async fn connect_mcp(
    profile_root: &Path,
    settings: &crate::settings::ProfileSettings,
    runtime: Option<&Arc<crate::plugins::PluginRuntime>>,
    policy: Option<&ExecutionPolicy>,
    events: Option<&async_channel::Sender<crate::Event>>,
) -> (Vec<crate::mcp::Mcp>, BTreeMap<String, String>, Vec<DiscoveryError>) {
    let mut servers = Vec::new();
    let mut sources = BTreeMap::new();
    let mut errors = Vec::new();
    let wants_profile = policy.is_none_or(|policy| policy.grants_source("mcp:profile"));
    if wants_profile && settings.connect_profile_mcp() {
        match crate::connector::connect(profile_root).await {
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
            let source = format!("mcp:plugin:{}", server.prefix());
            if policy.is_some_and(|policy| !policy.grants_source(&source)) {
                server.close().await;
                continue;
            }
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
    let (mut servers, sources, errors) = connect_mcp(profile_root, &settings, runtime, Some(policy), None).await;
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
}
