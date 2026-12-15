//! Per-call spend attribution for Quirky's loopback relay (`quirky-spend-grant-v1`).
//!
//! In hard-budget mode the host gives each native admission an opaque spending grant. The grant
//! lives only in memory, bound to that admission, and reaches exactly one place: the headers of
//! the native model requests (`/v1/messages`, `/v1/chat/completions`, or `/v1/responses`) that the
//! admission's own turn, its compaction and its delegated children send to the relay the gateway
//! was launched with. The relay reserves and settles each call against the host's limits. Every
//! other model request in a hard-budget process, and any granted request aimed anywhere else or
//! using another wire protocol, is refused before it is sent, so no internal route can borrow a
//! grant or reach a paid provider unmetered.
use anyhow::{Result, ensure};
use std::{
    future::Future,
    sync::{Arc, Mutex, OnceLock},
};
use reqwest::Url;

/// The wire extension name `runtime.describe` lists in `capabilities`.
pub const EXTENSION: &str = "quirky-spend-grant-v1";
/// The wire capability `runtime.describe` lists when native Messages, Chat Completions and
/// Responses relays are supported under hard grants.
pub const NATIVE_PROVIDERS_EXTENSION: &str = "quirky-native-providers-v1";
/// Call kinds a relay can see in `x-quirky-call-kind`, in a stable order.
pub const CALL_KINDS: [&str; 3] = ["turn", "compaction", "delegate"];
/// Work that never carries a grant. In hard-budget mode its model requests are refused locally.
pub const REFUSED_WITHOUT_GRANT: [&str; 9] = [
    "memory_capture", "title", "skill_review", "loop", "webhook", "channel", "telegram", "peer", "http_runs",
];
pub const GRANT_HEADER: &str = "x-quirky-spend-grant";
pub const SESSION_HEADER: &str = "x-quirky-session";
pub const ADMISSION_HEADER: &str = "x-quirky-admission";
pub const CALL_HEADER: &str = "x-quirky-call-id";
pub const ATTEMPT_HEADER: &str = "x-quirky-attempt-id";
pub const KIND_HEADER: &str = "x-quirky-call-kind";
pub const PARENT_HEADER: &str = "x-quirky-parent-call";
const MAX_GRANT: usize = 128;
const MAX_ATTRIBUTION: usize = 256;
const MAX_REFUSAL_CODE: usize = 64;

/// Why a grant or its attribution was refused. `reason` is the stable wire code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GrantRejection {
    pub reason: &'static str,
    pub message: &'static str,
}

/// An opaque spending grant: 1 to 128 visible ASCII characters. It is never serialized, and its
/// `Debug` form hides it, so it cannot reach a log, receipt, event or export by formatting.
#[derive(Clone, PartialEq, Eq)]
pub struct SpendGrant(Arc<str>);

impl SpendGrant {
    pub fn parse(raw: &str) -> std::result::Result<Self, GrantRejection> {
        if (1..=MAX_GRANT).contains(&raw.len()) && raw.bytes().all(|byte| byte.is_ascii_graphic()) {
            Ok(Self(raw.into()))
        } else {
            Err(GrantRejection {
                reason: "spend_grant_invalid",
                message: "spend_grant must be 1 to 128 visible ASCII characters",
            })
        }
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for SpendGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SpendGrant(..)")
    }
}

/// The exact native endpoint of the host's loopback relay: plain HTTP to a loopback IP literal
/// with an explicit port, ending in `/v1/messages`, `/v1/chat/completions` or `/v1/responses`.
/// The provider's endpoint and protocol must match it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Relay(Url, crate::provider::Protocol);

impl Relay {
    pub fn parse(raw: &str) -> Result<Self> {
        let url = Url::parse(raw.trim()).map_err(|_| anyhow::anyhow!("The spend relay must be a URL"))?;
        let loopback = url.host_str()
            .and_then(|host| host.trim_matches(['[', ']']).parse::<std::net::IpAddr>().ok())
            .is_some_and(|ip| ip.is_loopback());
        ensure!(
            url.scheme() == "http" && loopback && url.port().is_some(),
            "The spend relay must be http:// on a loopback IP address with an explicit port"
        );
        ensure!(
            url.username().is_empty() && url.password().is_none() && url.query().is_none() && url.fragment().is_none(),
            "The spend relay URL must not carry credentials, a query or a fragment"
        );
        let protocol = if url.path().ends_with("/v1/messages") {
            crate::provider::Protocol::Anthropic
        } else if url.path().ends_with("/v1/chat/completions") {
            crate::provider::Protocol::OpenAi
        } else if url.path().ends_with("/v1/responses") {
            crate::provider::Protocol::Responses
        } else {
            anyhow::bail!(
                "The spend relay URL must end in /v1/messages, /v1/chat/completions or /v1/responses"
            );
        };
        Ok(Self(url, protocol))
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    #[cfg(test)]
    pub(crate) fn protocol(&self) -> crate::provider::Protocol {
        self.1
    }

    fn admits(&self, endpoint: &Url, protocol: crate::provider::Protocol) -> bool {
        endpoint == &self.0 && self.1 == protocol
    }
}

static HARD_BUDGET: OnceLock<Relay> = OnceLock::new();

/// Put this process in hard-budget mode for `relay`. From then on a model request without a
/// grant is refused before it is sent. It cannot be turned off, or moved to another relay.
pub fn enforce(relay: Relay) -> Result<()> {
    let installed = HARD_BUDGET.get_or_init(|| relay.clone());
    ensure!(installed == &relay, "This process already enforces another spend relay");
    Ok(())
}

/// Whether this process runs in hard-budget mode.
pub fn hard_budget() -> bool {
    HARD_BUDGET.get().is_some()
}

/// Whether work may leave its admission: try a fallback provider, or start children that outlive
/// it. Only work with no grant, in a process without a hard budget, may.
pub(crate) fn unmetered(granted: bool) -> bool {
    !granted && !hard_budget()
}

/// One admission's grant and the attribution the relay records against it.
#[derive(Clone, Debug)]
pub struct Admission {
    grant: SpendGrant,
    session: Arc<str>,
    admission: Arc<str>,
    relay: Relay,
    /// The first relay refusal: every later call of the admission is refused without a request.
    refused: Arc<Mutex<Option<String>>>,
}

impl Admission {
    pub fn new(grant: SpendGrant, session: &str, admission: &str, relay: Relay) -> std::result::Result<Self, GrantRejection> {
        let valid = |value: &str| (1..=MAX_ATTRIBUTION).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_graphic());
        if !valid(session) || !valid(admission) {
            return Err(GrantRejection {
                reason: "spend_attribution_invalid",
                message: "The session and admission IDs cannot be sent to the spend relay",
            });
        }
        Ok(Self { grant, session: session.into(), admission: admission.into(), relay, refused: Arc::default() })
    }

    fn refusal(&self) -> Option<String> {
        self.refused.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }

    fn refuse(&self, code: &str) {
        self.refused.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get_or_insert_with(|| code.to_owned());
    }
}

/// What one turn runs under: an admission's grant and, for a delegated child, the parent call.
#[derive(Clone, Debug)]
pub struct TurnGrant {
    admission: Admission,
    delegated: bool,
    parent_call: Option<String>,
}

impl TurnGrant {
    /// The grant of the admission's own turn.
    pub fn admitted(admission: Admission) -> Self {
        Self { admission, delegated: false, parent_call: None }
    }

    fn call_kind(&self) -> CallKind {
        if self.delegated { CallKind::Delegate } else { CallKind::Turn }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CallKind {
    Turn,
    Compaction,
    Delegate,
}

impl CallKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Turn => "turn",
            Self::Compaction => "compaction",
            Self::Delegate => "delegate",
        }
    }
}

struct Scope {
    grant: TurnGrant,
    last_call: Mutex<Option<String>>,
}

tokio::task_local! {
    static TURN: Option<Arc<Scope>>;
    static CALL: CallKind;
}

/// Run one turn with its grant, if it has one, visible to the calls it makes.
pub(crate) async fn scope<F: Future>(grant: Option<TurnGrant>, run: F) -> F::Output {
    TURN.scope(grant.map(|grant| Arc::new(Scope { grant, last_call: Mutex::new(None) })), run).await
}

fn current() -> Option<Arc<Scope>> {
    TURN.try_with(Clone::clone).ok().flatten()
}

/// Mark `run` as the turn's own model call: a `turn` call, or a `delegate` call in a child.
pub(crate) async fn turn_call<F: Future>(run: F) -> F::Output {
    let kind = current().map_or(CallKind::Turn, |scope| scope.grant.call_kind());
    CALL.scope(kind, run).await
}

/// Mark `run` as a compaction call of the current turn.
pub(crate) async fn compaction_call<F: Future>(run: F) -> F::Output {
    CALL.scope(CallKind::Compaction, run).await
}

/// The grant for children a delegation starts now: the same admission, under the call whose tool
/// request started them. `None` when this turn has no grant.
pub(crate) fn delegation() -> Option<TurnGrant> {
    current().map(|scope| TurnGrant {
        admission: scope.grant.admission.clone(),
        delegated: true,
        parent_call: scope.last_call.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone(),
    })
}

/// Why a model request was refused before it was sent, or by the relay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// The request has no grant: it is not one of a granted admission's own calls.
    GrantRequired,
    /// A granted request was aimed somewhere other than the relay's Messages endpoint.
    Route,
    /// A delegated call whose parent call is unknown.
    ParentMissing,
    /// The relay refused an earlier call of this admission, or this one.
    Refused(String),
    /// No identifier could be drawn from the system's randomness.
    Randomness,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::GrantRequired => f.write_str("spend_grant_required: this model request has no spending grant"),
            Self::Route => f.write_str("spend_route_refused: a granted model request may go only to the spend relay on its matching native protocol"),
            Self::ParentMissing => f.write_str("spend_grant_required: a delegated call has no parent call"),
            Self::Refused(code) => write!(f, "spend_refused: {code}"),
            Self::Randomness => f.write_str("spend_grant_required: could not allocate a call identifier"),
        }
    }
}

/// One logical model call of a granted admission. Every HTTP attempt of the call carries the same
/// call ID and a fresh attempt ID.
#[derive(Debug)]
pub(crate) struct Call {
    admission: Admission,
    kind: CallKind,
    call_id: String,
    parent_call: Option<String>,
}

impl Call {
    /// The headers of one HTTP attempt.
    pub(crate) fn attempt(&self) -> std::result::Result<Vec<(&'static str, String)>, Refusal> {
        let mut headers = vec![
            (GRANT_HEADER, self.admission.grant.expose().to_owned()),
            (SESSION_HEADER, self.admission.session.to_string()),
            (ADMISSION_HEADER, self.admission.admission.to_string()),
            (CALL_HEADER, self.call_id.clone()),
            (ATTEMPT_HEADER, uuid_v4()?),
            (KIND_HEADER, self.kind.as_str().to_owned()),
        ];
        if let Some(parent) = &self.parent_call {
            headers.push((PARENT_HEADER, parent.clone()));
        }
        Ok(headers)
    }

    /// The grant itself, for redaction from anything the relay echoes back.
    pub(crate) fn grant(&self) -> &str {
        self.admission.grant.expose()
    }

    /// Record the relay's refusal of this call; the admission makes no further requests.
    pub(crate) fn refused(&self, code: &str) -> Refusal {
        let code = refusal_code(code);
        self.admission.refuse(&code);
        Refusal::Refused(code)
    }
}

/// Decide whether the model request about to go to `endpoint` may be sent, and with what grant.
/// `Ok(None)` is an ordinary request outside hard-budget mode, sent exactly as upstream sends it.
pub(crate) fn authorize(
    endpoint: &Url,
    protocol: crate::provider::Protocol,
) -> std::result::Result<Option<Call>, Refusal> {
    decide(
        hard_budget(),
        HARD_BUDGET.get(),
        current().as_deref(),
        CALL.try_with(|kind| *kind).ok(),
        endpoint,
        protocol,
    )
}

fn decide(
    hard: bool,
    enforced: Option<&Relay>,
    scope: Option<&Scope>,
    kind: Option<CallKind>,
    endpoint: &Url,
    protocol: crate::provider::Protocol,
) -> std::result::Result<Option<Call>, Refusal> {
    let Some(scope) = scope else {
        return if hard { Err(Refusal::GrantRequired) } else { Ok(None) };
    };
    // a model request that is not the turn's own call, such as a tool's or a plugin's, never borrows the grant
    let Some(kind) = kind else { return Err(Refusal::GrantRequired) };
    let admission = &scope.grant.admission;
    if let Some(code) = admission.refusal() {
        return Err(Refusal::Refused(code));
    }
    if !admission.relay.admits(endpoint, protocol)
        || enforced.is_some_and(|relay| !relay.admits(endpoint, protocol))
    {
        return Err(Refusal::Route);
    }
    let parent_call = match kind {
        CallKind::Delegate => Some(scope.grant.parent_call.clone().ok_or(Refusal::ParentMissing)?),
        CallKind::Turn | CallKind::Compaction => None,
    };
    let call_id = uuid_v4()?;
    if kind != CallKind::Compaction {
        *scope.last_call.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(call_id.clone());
    }
    Ok(Some(Call { admission: admission.clone(), kind, call_id, parent_call }))
}

/// The relay's refusal code as it is shown: lowercase letters, digits and `-`, else `unknown`.
fn refusal_code(code: &str) -> String {
    if (1..=MAX_REFUSAL_CODE).contains(&code.len())
        && code.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        code.to_owned()
    } else {
        "unknown".to_owned()
    }
}

fn uuid_v4() -> std::result::Result<String, Refusal> {
    use ring::rand::{SecureRandom, SystemRandom};
    let mut bytes = [0u8; 16];
    SystemRandom::new().fill(&mut bytes).map_err(|_| Refusal::Randomness)?;
    let mut hex: Vec<u8> = bytes.iter().flat_map(|byte| format!("{byte:02x}").into_bytes()).collect();
    hex[12] = b'4';
    hex[16] = b"89ab"[usize::from(bytes[15] % 4)];
    let hex = String::from_utf8(hex).map_err(|_| Refusal::Randomness)?;
    Ok(format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..]))
}

#[cfg(test)]
mod tests;
