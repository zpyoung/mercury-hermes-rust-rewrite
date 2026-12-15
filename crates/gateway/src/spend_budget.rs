//! Hard spending budgets for native admissions (`quirky-spend-grant-v1`), managed builds only.
//!
//! A managed gateway launched with `QUIRKY_SPEND_RELAY` equal to its provider's native relay URL
//! (`/v1/messages`, `/v1/chat/completions`, or `/v1/responses`) runs in hard-budget mode: the
//! host's private client gives each `prompt.submit` an opaque spending grant, the gateway binds it
//! in memory to the admission it creates, and the engine sends it only to that relay on the
//! matching native wire for the admission's own model calls. No other caller may supply a grant,
//! no admission is rebound to another one, and work without a grant runs no model request. Grants
//! never reach a receipt, transcript, event, log or export, and a restart forgets them, so a
//! recovered or still-queued admission fails closed until the host submits new work.
use super::*;
use hermes_engine::spend_grant::{self as grant, Admission, Relay, SpendGrant, TurnGrant};

/// The environment variable a managed launcher sets to the relay's native endpoint URL.
pub(crate) const RELAY_ENV: &str = "QUIRKY_SPEND_RELAY";
/// The only version of the contract this build implements.
const VERSION: u32 = 1;

/// The budget mode of a managed gateway, and the grants of the admissions it created.
pub(crate) struct Budget {
    relay: Option<Relay>,
    grants: StdMutex<HashMap<String, SpendGrant>>,
}

/// The mode a gateway starts in. A standard build has no budget, whatever its environment says.
/// A managed build is in hard-budget mode when `relay` is set; then it must be a valid relay equal
/// to the provider's base URL, or the gateway refuses to start.
pub(crate) fn launch(managed: bool, relay: Option<&str>, provider_base: &str) -> Result<Option<Budget>> {
    if !managed {
        return Ok(None);
    }
    let relay = relay.map(|raw| -> Result<Relay> {
        let relay = Relay::parse(raw).with_context(|| format!("{RELAY_ENV} is not a valid spend relay"))?;
        ensure!(
            Relay::parse(provider_base).is_ok_and(|provider| provider == relay),
            "{RELAY_ENV} must equal the provider base URL, so every model request goes to the spend relay"
        );
        Ok(relay)
    }).transpose()?;
    Ok(Some(Budget { relay, grants: StdMutex::default() }))
}

fn refusal(code: i64, reason: &str, message: &str) -> RpcError {
    RpcError::new(code, reason, message)
}

fn unsupported(message: &str) -> RpcError {
    refusal(4001, "spend_grant_unsupported", message)
}

pub(crate) fn required() -> RpcError {
    refusal(4403, "spend_grant_required", "This gateway runs no model work without a spending grant from the host")
}

impl Budget {
    pub(crate) fn hard(&self) -> Option<&Relay> {
        self.relay.as_ref()
    }

    /// The `runtime.describe` `budget` member.
    pub(crate) fn description(&self) -> Value {
        let mode = if self.relay.is_some() { "hard" } else { "off" };
        json!({"contract":grant::EXTENSION,"mode":mode,
            "call_kinds":grant::CALL_KINDS,"refused_without_grant":grant::REFUSED_WITHOUT_GRANT,
            "supported_versions":[VERSION]})
    }

    /// Bind `grant` to the admission `receipt` creates. Called once, before the admission can run.
    pub(crate) fn bind(&self, receipt: &str, grant: SpendGrant) {
        lock(&self.grants).insert(receipt.to_owned(), grant);
    }

    /// A retried submission reconciles to its receipt only under the grant it was admitted with.
    pub(crate) fn check_retry(&self, receipt: &str, presented: Option<&SpendGrant>) -> std::result::Result<(), RpcError> {
        match presented {
            None => Ok(()),
            Some(presented) if lock(&self.grants).get(receipt) == Some(presented) => Ok(()),
            Some(_) => Err(refusal(4409, "spend_grant_conflict", "This submission was admitted under another spending grant, or none")),
        }
    }

    /// The grant a turn of this admission runs under, or why it may not run.
    pub(crate) fn turn_grant(&self, session: &str, receipt: &str) -> std::result::Result<Option<TurnGrant>, &'static str> {
        let Some(relay) = &self.relay else { return Ok(None) };
        let grant = lock(&self.grants).get(receipt).cloned().ok_or("spend_grant_required")?;
        let admission = Admission::new(grant, session, receipt, relay.clone()).map_err(|rejection| rejection.reason)?;
        Ok(Some(TurnGrant::admitted(admission)))
    }
}

impl Shared {
    /// The capabilities `runtime.describe` lists: budget and native provider contracts only where
    /// a budget exists.
    pub(crate) fn runtime_capabilities(&self) -> Vec<&'static str> {
        let mut capabilities = RUNTIME_CAPABILITIES.to_vec();
        if self.budget.is_some() {
            capabilities.push(grant::EXTENSION);
            capabilities.push(grant::NATIVE_PROVIDERS_EXTENSION);
        }
        capabilities
    }

    /// The `spend_grant` a `prompt.submit` carries, refused unless the host's private client sent
    /// it to a gateway in hard-budget mode. `peer` is `None` for the HTTP runs API.
    pub(crate) fn submitted_grant(&self, params: &Value, peer: Option<&Peer>) -> std::result::Result<Option<SpendGrant>, RpcError> {
        let Some(raw) = params.get("spend_grant").filter(|value| !value.is_null()) else { return Ok(None) };
        if !peer.is_some_and(session_policy::is_host) {
            return Err(refusal(4400, "spend_grant_not_allowed", "Only the host's private native connection may supply a spending grant"));
        }
        if self.budget.as_ref().and_then(Budget::hard).is_none() {
            return Err(unsupported("This gateway is not in hard-budget mode"));
        }
        let text = raw.as_str().unwrap_or_default();
        SpendGrant::parse(text).map(Some).map_err(|rejection| refusal(4400, rejection.reason, rejection.message))
    }

    /// Refuse new work that hard-budget mode cannot attribute: a submission without a grant, or a
    /// group conversation, whose member turns would run without one.
    pub(crate) fn admit_under_budget(&self, grant: Option<&SpendGrant>, group: bool) -> std::result::Result<(), RpcError> {
        if self.budget.as_ref().and_then(Budget::hard).is_none() {
            return Ok(());
        }
        if group {
            return Err(unsupported("A group conversation cannot run under a spending grant"));
        }
        grant.map(|_| ()).ok_or_else(required)
    }
}

// a managed test process would enforce each test's relay process-wide; the managed build is proved by tests/spend_grant.rs
#[cfg(all(test, not(feature = "quirky-managed")))]
mod tests;
