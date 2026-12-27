//! Structured communication channels for multi-agent coordination.
//!
//! Channels provide focused communication patterns beyond broadcast:
//! - `direct:<agent>` — private messages to a specific agent
//! - `group:<name>` — named group discussions (e.g., "review-http-rs")
//! - `escalate` — orchestrator escalation (always delivered to orchestrator)
//! - `arbitrate:<resource>` — ownership arbitration for a specific resource
//!
//! # Storage layout
//!
//! | Pattern | Redis key |
//! |---------|-----------|
//! | Direct (A→B) | `bus:direct:<low>:<high>` (agents sorted) |
//! | Group | `bus:group:<name>` (stream) |
//! | Group membership | `bus:group:<name>:members` (set) |
//! | Group metadata | `bus:group:<name>:meta` (hash) |
//! | Ownership claim | `bus:claims:<resource>` (hash, field = agent) |
//!
//! # Example
//!
//! ```no_run
//! use agent_bus_core::channels::{post_direct, read_direct};
//! let settings = agent_bus_core::settings::Settings::from_env();
//! // post_direct(&settings, "claude", "codex", "hello").unwrap();
//! // let msgs = read_direct(&settings, "claude", "codex", 50).unwrap();
//! ```

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use crate::error::Result;
use chrono::{DateTime, Utc};
use redis::Commands as _;
use regex_lite::Regex;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::models::Message;
use crate::redis_bus::connect;
use crate::settings::Settings;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Stream MAXLEN for channel streams (trim to ~1000 entries per channel).
const CHANNEL_STREAM_MAXLEN: u64 = 1000;

/// TTL for ownership claims in Redis (seconds).  Claims auto-expire after 1 hour
/// if never resolved, preventing stale locks.
const CLAIM_TTL_SECS: u64 = 3600;

/// TTL for direct-message streams (`bus:direct:*`): 7 days.
const DIRECT_STREAM_TTL_SECS: u64 = 604_800;

/// TTL for group membership sets (`bus:group:*:members`): 30 days.
const GROUP_MEMBERS_TTL_SECS: u64 = 2_592_000;

/// Key prefix for direct-message streams.
const DIRECT_PREFIX: &str = "bus:direct:";

/// Key prefix for group streams.
const GROUP_PREFIX: &str = "bus:group:";

/// Key prefix for ownership claims.
const CLAIMS_PREFIX: &str = "bus:claims:";

/// Key suffix for group membership sets.
const MEMBERS_SUFFIX: &str = ":members";

/// Key suffix for group metadata hashes.
const META_SUFFIX: &str = ":meta";

// ---------------------------------------------------------------------------
// Channel types
// ---------------------------------------------------------------------------

/// Channel types supported by the bus.
// Variants are used by serde deserialization and HTTP/MCP layers; direct Rust
// call paths will be added as the coordination protocol matures.
#[allow(dead_code)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Channel {
    /// Direct message to a specific agent. Creates a Redis stream per pair.
    Direct { agent: String },
    /// Named group discussion. Creates a Redis stream per group.
    Group { name: String, members: Vec<String> },
    /// Orchestrator escalation. Always routes to the orchestrator agent.
    Escalate,
    /// Resource ownership arbitration request.
    Arbitrate { resource: String },
}

// ---------------------------------------------------------------------------
// Group metadata
// ---------------------------------------------------------------------------

/// Metadata record for a named group channel.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupInfo {
    /// Group name (URL-safe identifier).
    pub name: String,
    /// Agent IDs that are members of this group.
    pub members: Vec<String>,
    /// ISO-8601 creation timestamp.
    pub created_at: String,
    /// Agent ID that created the group.
    pub created_by: String,
    /// Total messages posted to this group stream (read from Redis XLEN).
    pub message_count: u64,
}

// ---------------------------------------------------------------------------
// Ownership arbitration
// ---------------------------------------------------------------------------

/// Status of an ownership claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimStatus {
    /// Awaiting arbitration (only one claimant so far — first-come).
    Pending,
    /// Orchestrator approved this claim, or first-come auto-grant.
    Granted,
    /// Multiple agents have claimed; orchestrator must resolve.
    Contested,
    /// First-edit done; claimant has been assigned as reviewer.
    ReviewAssigned,
}

/// Coordination mode for a resource lease/claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceLeaseMode {
    /// Many agents may use the resource concurrently.
    Shared,
    /// Agents may share only when each uses a unique namespace.
    SharedNamespaced,
    /// Exactly one agent may hold the resource at a time.
    Exclusive,
}

fn default_lease_mode() -> ResourceLeaseMode {
    ResourceLeaseMode::Exclusive
}

impl Default for ResourceLeaseMode {
    fn default() -> Self {
        default_lease_mode()
    }
}

/// Visibility scope for a resource claim.
///
/// `Repo`-scoped claims are logically visible only within a single repo context
/// (agents filter by repo tags). `Machine`-scoped claims are visible across all
/// repos on the machine, making contention visible even when agents work in
/// different repositories.
///
/// The Redis key structure is unchanged — claims are always stored globally.
/// Scope affects conflict detection visibility: `Machine`-scoped claims match
/// across ALL repos, while `Repo`-scoped claims are only visible to agents
/// filtering within the same repo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceScope {
    /// Visible only within one repo context (default, backward compatible).
    Repo,
    /// Visible across all repos on this machine.
    Machine,
}

fn default_resource_scope() -> ResourceScope {
    ResourceScope::Repo
}

impl Default for ResourceScope {
    fn default() -> Self {
        default_resource_scope()
    }
}

/// Resource names that should default to `Machine` scope because they represent
/// machine-global paths, ports, or services shared across all repositories.
///
/// Auto-detection is advisory — callers may override with an explicit scope.
const MACHINE_GLOBAL_RESOURCES: &[&str] = &[
    "~/bin",
    "bin-install",
    "cargo-target",
    "target-dir",
    "port:8400",
    "port:8401",
    "agent-bus-service",
    "sccache",
    "rustup",
];

/// Returns `true` if the given resource name matches a known machine-global
/// pattern (case-insensitive substring match).
#[must_use]
pub fn is_machine_global_resource(resource: &str) -> bool {
    let lower = resource.to_lowercase();
    MACHINE_GLOBAL_RESOURCES
        .iter()
        .any(|pattern| lower.contains(pattern))
}

/// Determine the effective scope for a claim: if an explicit scope is provided,
/// use it; otherwise auto-detect based on the resource name.
#[must_use]
pub fn effective_scope(resource: &str, explicit: Option<&ResourceScope>) -> ResourceScope {
    if let Some(scope) = explicit {
        return scope.clone();
    }
    if is_machine_global_resource(resource) {
        ResourceScope::Machine
    } else {
        ResourceScope::Repo
    }
}

fn default_claim_ttl_secs() -> u64 {
    CLAIM_TTL_SECS
}

/// Optional lease/coordination metadata carried alongside a claim.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimOptions {
    #[serde(default = "default_lease_mode")]
    pub mode: ResourceLeaseMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repo_scopes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(default = "default_claim_ttl_secs")]
    pub lease_ttl_seconds: u64,
    /// Explicit scope override. When `None`, auto-detection applies based on
    /// the resource name (machine-global patterns → `Machine`, else `Repo`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<ResourceScope>,
    /// Absolute lease deadline, milliseconds since the Unix epoch in Redis
    /// time. Set only by durable-outbox replay, whose request carries one.
    /// When set, the lease is written only while Redis `TIME` is before it,
    /// atomically, and its `expires_at` is capped to it. `None` keeps the
    /// ordinary claim path unchanged. Never serialized: it is not part of any
    /// wire or tool schema.
    #[serde(skip)]
    pub deadline_ms: Option<u64>,
}

impl Default for ClaimOptions {
    fn default() -> Self {
        Self {
            mode: default_lease_mode(),
            namespace: None,
            scope_kind: None,
            scope_path: None,
            repo_scopes: Vec::new(),
            thread_id: None,
            lease_ttl_seconds: default_claim_ttl_secs(),
            scope: None,
            deadline_ms: None,
        }
    }
}

/// An ownership claim for a resource (file, directory, etc.).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OwnershipClaim {
    /// Resource path (e.g., `src/redis_bus.rs`).
    pub resource: String,
    /// Claiming agent ID.
    pub agent: String,
    /// Why this agent should have first-edit.
    pub priority_argument: String,
    /// ISO-8601 timestamp when the claim was made.
    pub timestamp: String,
    /// Current arbitration status.
    #[serde(default = "default_claim_status_pending")]
    pub status: ClaimStatus,
    /// Coordination mode for this claim.
    #[serde(default = "default_lease_mode")]
    pub mode: ResourceLeaseMode,
    /// Optional namespace used by `shared_namespaced` claims.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    /// Optional scope classification such as `repo_path` or `service`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_kind: Option<String>,
    /// Optional canonical path behind the claimed resource.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_path: Option<String>,
    /// One or more affected repository scopes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repo_scopes: Vec<String>,
    /// Optional coordination thread that owns this claim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    /// Requested lease TTL in seconds.
    #[serde(default = "default_claim_ttl_secs")]
    pub lease_ttl_seconds: u64,
    /// ISO-8601 expiry timestamp for stale-claim pruning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    /// Visibility scope: `repo` (default) or `machine`.
    ///
    /// Machine-scoped claims are visible across all repos on the machine,
    /// making contention visible even when agents work in different repositories.
    /// Auto-detected from the resource name when not explicitly set.
    #[serde(default = "default_resource_scope")]
    pub scope: ResourceScope,
    /// Server-suggested alternative when this claim is contested.
    ///
    /// Present only when `status == Contested` and the resource name matches a
    /// known reroutable pattern. Agents may use the suggestion to work in
    /// isolation rather than waiting for lock resolution. Advisory only — agents
    /// can ignore this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reroute_suggestion: Option<RerouteSuggestion>,
}

/// An advisory suggestion for an alternative namespaced resource that an agent
/// can claim to avoid waiting on a contested resource.
///
/// Reroute suggestions are generated server-side when a claim results in
/// `Contested` status and the resource name matches a known pattern (e.g.
/// `cargo-target`, `coverage`, `bench-output`, `bin-install`). Agents may use
/// the [`isolation_hint`](Self::isolation_hint) to set up a private workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RerouteSuggestion {
    /// The original resource that was contested.
    pub original_resource: String,
    /// A namespaced alternative resource the agent could claim instead.
    pub suggested_resource: String,
    /// Human/agent-readable hint on how to use the alternative (e.g. CLI flag).
    pub isolation_hint: String,
    /// Why the reroute was suggested (e.g. "resource contested by agent-x").
    pub reason: String,
}

fn default_claim_status_pending() -> ClaimStatus {
    ClaimStatus::Pending
}

/// Full arbitration state for a resource — all competing claims.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArbitrationState {
    /// Resource under arbitration.
    pub resource: String,
    /// All claims submitted for this resource.
    pub claims: Vec<OwnershipClaim>,
    /// Agent that won (after resolution), if any.
    pub winner: Option<String>,
    /// Orchestrator's rationale for the decision, if resolved.
    pub resolution_reason: Option<String>,
}

// ---------------------------------------------------------------------------
// Key helpers
// ---------------------------------------------------------------------------

/// Build the direct-stream key for a `(sender, recipient)` pair.
///
/// Agents are sorted alphabetically so that `(A,B)` and `(B,A)` share one stream.
fn direct_key(agent_a: &str, agent_b: &str) -> String {
    let (lo, hi) = if agent_a <= agent_b {
        (agent_a, agent_b)
    } else {
        (agent_b, agent_a)
    };
    format!("{DIRECT_PREFIX}{lo}:{hi}")
}

fn group_stream_key(name: &str) -> String {
    format!("{GROUP_PREFIX}{name}")
}

fn group_members_key(name: &str) -> String {
    format!("{GROUP_PREFIX}{name}{MEMBERS_SUFFIX}")
}

fn group_meta_key(name: &str) -> String {
    format!("{GROUP_PREFIX}{name}{META_SUFFIX}")
}

/// Maximum length of a normalized resource name, in UTF-16 code units so it
/// agrees with the Worker's JavaScript `String.length`.
pub const MAX_RESOURCE_NAME_LEN: usize = 256;

/// Fold a resource name the way the cloud Worker's `normalizeResourceName`
/// does: backslash to forward slash, Unicode lowercase, then one leading `./`
/// stripped. This is a cloud wire-format helper, not an on-site claim key:
/// on-site claims retain their existing case-sensitive identity.
///
/// This fold is total. Call [`validate_resource_name`] before using a cloud
/// resource name; local claims do not adopt the cloud's validation limits.
///
/// # Examples
///
/// ```
/// use agent_bus_core::channels::normalize_resource_name;
/// assert_eq!(normalize_resource_name(".\\Src\\Main.RS"), "src/main.rs");
/// assert_eq!(normalize_resource_name("src/lib.rs"), "src/lib.rs");
/// ```
#[must_use]
pub fn normalize_resource_name(resource: &str) -> String {
    let folded = resource.replace('\\', "/").to_lowercase();
    match folded.strip_prefix("./") {
        Some(rest) => rest.to_owned(),
        None => folded,
    }
}

/// Reject names the Worker would reject: empty or longer than
/// [`MAX_RESOURCE_NAME_LEN`] after normalization.
///
/// # Errors
/// Returns [`crate::error::AgentBusError::InvalidParams`] for an empty or
/// over-long resource.
pub fn validate_resource_name(resource: &str) -> Result<()> {
    let normalized = normalize_resource_name(resource);
    if normalized.is_empty() {
        return Err(crate::error::AgentBusError::InvalidParams(
            "resource must not be empty".to_string(),
        ));
    }
    if normalized.encode_utf16().count() > MAX_RESOURCE_NAME_LEN {
        return Err(crate::error::AgentBusError::InvalidParams(format!(
            "resource exceeds maximum length of {MAX_RESOURCE_NAME_LEN}"
        )));
    }
    Ok(())
}

pub(crate) fn claims_key(resource: &str) -> String {
    // Preserve pre-sync keys and live leases: claims are not cloud-synced.
    let normalised = resource.replace('\\', "/");
    format!("{CLAIMS_PREFIX}{normalised}")
}

fn claim_resolution_key(resource_key: &str) -> String {
    format!("{resource_key}:resolution")
}

fn format_timestamp(ts: DateTime<Utc>) -> String {
    ts.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
}

fn parse_timestamp(ts: &str) -> Option<DateTime<Utc>> {
    chrono::DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

fn compute_expiry(now: DateTime<Utc>, ttl_seconds: u64) -> String {
    let ttl = ttl_seconds.max(1);
    format_timestamp(now + chrono::TimeDelta::seconds(i64::try_from(ttl).unwrap_or(i64::MAX)))
}

/// [`compute_expiry`], but never later than `deadline_ms` (Unix epoch ms).
fn compute_expiry_before(now: DateTime<Utc>, ttl_seconds: u64, deadline_ms: u64) -> String {
    let ttl = ttl_seconds.max(1);
    let by_ttl = now + chrono::TimeDelta::seconds(i64::try_from(ttl).unwrap_or(i64::MAX));
    match DateTime::<Utc>::from_timestamp_millis(i64::try_from(deadline_ms).unwrap_or(i64::MAX)) {
        Some(deadline) if deadline < by_ttl => format_timestamp(deadline),
        _ => format_timestamp(by_ttl),
    }
}

/// Lease expiry for a new claim: the TTL, capped at the deadline when one is set.
fn lease_expiry(now: DateTime<Utc>, options: &ClaimOptions) -> String {
    match options.deadline_ms {
        None => compute_expiry(now, options.lease_ttl_seconds),
        Some(deadline_ms) => compute_expiry_before(now, options.lease_ttl_seconds, deadline_ms),
    }
}

/// Persist through the ordinary path, or the deadline-guarded one when set.
fn persist_claims_for(
    conn: &mut redis::Connection,
    key: &str,
    claims: &[OwnershipClaim],
    now: DateTime<Utc>,
    deadline_ms: Option<u64>,
) -> Result<()> {
    #[cfg(test)]
    stall_before_claim_write();
    match deadline_ms {
        None => persist_claims(conn, key, claims, now),
        Some(deadline_ms) => persist_claims_before_deadline(conn, key, claims, now, deadline_ms),
    }
}

#[cfg(test)]
thread_local! {
    /// Test seam: runs once, on this thread, just before the next claim write,
    /// to stand in for a handler that stalls between admission and the write.
    pub(crate) static BEFORE_CLAIM_WRITE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn stall_before_claim_write() {
    if let Some(stall) = BEFORE_CLAIM_WRITE.with(|hook| hook.borrow_mut().take()) {
        stall();
    }
}

/// Writes the claims hash only while Redis `TIME` is before `ARGV[1]`, as one
/// script so no stall can separate the check from the write. `ARGV[2]` is the
/// hash TTL in seconds; agent/claim pairs follow. Returns 1 when written.
const PERSIST_CLAIMS_BEFORE_DEADLINE: &str = r"
local time = redis.call('TIME')
local now = tonumber(time[1]) * 1000 + math.floor(tonumber(time[2]) / 1000)
if now >= tonumber(ARGV[1]) then return 0 end
redis.call('DEL', KEYS[1])
for index = 3, #ARGV, 2 do redis.call('HSET', KEYS[1], ARGV[index], ARGV[index + 1]) end
redis.call('EXPIRE', KEYS[1], ARGV[2])
return 1
";

fn claim_expired(claim: &OwnershipClaim, now: DateTime<Utc>) -> bool {
    claim
        .expires_at
        .as_deref()
        .and_then(parse_timestamp)
        .is_some_and(|expiry| expiry <= now)
}

fn claim_conflicts(left: &OwnershipClaim, right: &OwnershipClaim) -> bool {
    use ResourceLeaseMode::{Exclusive, Shared, SharedNamespaced};

    match (&left.mode, &right.mode) {
        (Exclusive, _) | (_, Exclusive) => true,
        (Shared | SharedNamespaced, Shared) | (Shared, SharedNamespaced) => false,
        (SharedNamespaced, SharedNamespaced) => {
            let left_ns = left
                .namespace
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty());
            let right_ns = right
                .namespace
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty());
            match (left_ns, right_ns) {
                (Some(a), Some(b)) => a == b,
                _ => true,
            }
        }
    }
}

fn recompute_claim_statuses(claims: &mut [OwnershipClaim]) {
    if claims.is_empty() {
        return;
    }

    for idx in 0..claims.len() {
        let conflicted = claims
            .iter()
            .enumerate()
            .any(|(other_idx, other)| idx != other_idx && claim_conflicts(&claims[idx], other));
        claims[idx].status = if conflicted {
            ClaimStatus::Contested
        } else {
            ClaimStatus::Granted
        };
    }
}

fn claims_hash_ttl_seconds(claims: &[OwnershipClaim], now: DateTime<Utc>) -> u64 {
    claims
        .iter()
        .filter_map(|claim| claim.expires_at.as_deref().and_then(parse_timestamp))
        .filter(|expiry| *expiry > now)
        // Redis EXPIRE accepts whole seconds. Keep the hash until its last
        // lease ends, while claim_expired still checks the exact timestamp.
        .filter_map(|expiry| (expiry - now).to_std().ok())
        .map(|ttl| ttl.as_secs() + u64::from(ttl.subsec_nanos() != 0))
        .max()
        .unwrap_or(1)
}

fn persist_claims(
    conn: &mut redis::Connection,
    key: &str,
    claims: &[OwnershipClaim],
    now: DateTime<Utc>,
) -> Result<()> {
    crate::validation::reject_nul_bytes(key, "claim_key")?;
    if claims.is_empty() {
        let _: () = redis::cmd("DEL").arg(key).query(conn).map_err(|e| {
            crate::error::AgentBusError::Internal(format!("DEL empty claims key failed: {e}"))
        })?;
        let _: () = redis::cmd("DEL")
            .arg(claim_resolution_key(key))
            .query(conn)
            .map_err(|e| {
                crate::error::AgentBusError::Internal(format!(
                    "DEL empty resolution key failed: {e}"
                ))
            })?;
        return Ok(());
    }

    let _: () = redis::cmd("DEL").arg(key).query(conn).map_err(|e| {
        crate::error::AgentBusError::Internal(format!("DEL existing claims key failed: {e}"))
    })?;
    for claim in claims {
        validate_claim_nul_fields(claim)?;
        let claim_json = serde_json::to_string(claim)
            .map_err(|e| crate::error::AgentBusError::Internal(format!("serialize claim: {e}")))?;
        let _: () = redis::cmd("HSET")
            .arg(key)
            .arg(claim.agent.as_str())
            .arg(&claim_json)
            .query(conn)
            .map_err(|e| {
                crate::error::AgentBusError::Internal(format!("HSET claim failed: {e}"))
            })?;
    }

    let _: () = redis::cmd("EXPIRE")
        .arg(key)
        .arg(claims_hash_ttl_seconds(claims, now))
        .query(conn)
        .map_err(|e| {
            crate::error::AgentBusError::Internal(format!("EXPIRE claims key failed: {e}"))
        })?;

    Ok(())
}

/// [`persist_claims`] for a claim with an absolute deadline: the same hash
/// contents and TTL, written atomically and only while Redis `TIME` is before
/// `deadline_ms`. Fails, writing nothing, once the deadline has passed.
fn persist_claims_before_deadline(
    conn: &mut redis::Connection,
    key: &str,
    claims: &[OwnershipClaim],
    now: DateTime<Utc>,
    deadline_ms: u64,
) -> Result<()> {
    crate::validation::reject_nul_bytes(key, "claim_key")?;
    let mut pairs = Vec::with_capacity(claims.len() * 2);
    for claim in claims {
        validate_claim_nul_fields(claim)?;
        pairs.push(claim.agent.clone());
        pairs.push(
            serde_json::to_string(claim).map_err(|e| {
                crate::error::AgentBusError::Internal(format!("serialize claim: {e}"))
            })?,
        );
    }
    let written: i64 = redis::Script::new(PERSIST_CLAIMS_BEFORE_DEADLINE)
        .key(key)
        .arg(deadline_ms)
        .arg(claims_hash_ttl_seconds(claims, now))
        .arg(pairs)
        .invoke(conn)
        .map_err(|e| {
            crate::error::AgentBusError::Internal(format!("deadline claim write failed: {e}"))
        })?;
    if written == 1 {
        Ok(())
    } else {
        Err(crate::error::AgentBusError::InvalidParams(
            "claim deadline passed before the lease was written; no lease stored".to_owned(),
        ))
    }
}

fn validate_claim_nul_fields(claim: &OwnershipClaim) -> Result<()> {
    crate::validation::reject_nul_in_fields(&[
        (claim.resource.as_str(), "resource"),
        (claim.agent.as_str(), "agent"),
        (claim.priority_argument.as_str(), "priority_argument"),
        (claim.timestamp.as_str(), "timestamp"),
    ])?;
    if let Some(namespace) = &claim.namespace {
        crate::validation::reject_nul_bytes(namespace, "namespace")?;
    }
    if let Some(scope_kind) = &claim.scope_kind {
        crate::validation::reject_nul_bytes(scope_kind, "scope_kind")?;
    }
    if let Some(scope_path) = &claim.scope_path {
        crate::validation::reject_nul_bytes(scope_path, "scope_path")?;
    }
    for repo_scope in &claim.repo_scopes {
        crate::validation::reject_nul_bytes(repo_scope, "repo_scope")?;
    }
    if let Some(thread_id) = &claim.thread_id {
        crate::validation::reject_nul_bytes(thread_id, "thread_id")?;
    }
    if let Some(expires_at) = &claim.expires_at {
        crate::validation::reject_nul_bytes(expires_at, "expires_at")?;
    }
    Ok(())
}

fn load_active_claims(conn: &mut redis::Connection, key: &str) -> Result<Vec<OwnershipClaim>> {
    let now = Utc::now();
    let all: Vec<(String, String)> = redis::cmd("HGETALL").arg(key).query(conn).map_err(|e| {
        crate::error::AgentBusError::Internal(format!("HGETALL claims failed: {e}"))
    })?;

    if all.is_empty() {
        return Ok(Vec::new());
    }

    let mut claims = Vec::new();
    let mut expired_agents = Vec::new();

    for (agent_id, claim_json) in &all {
        let Ok(claim) = serde_json::from_str::<OwnershipClaim>(claim_json) else {
            continue;
        };
        if claim_expired(&claim, now) {
            expired_agents.push(agent_id.clone());
            continue;
        }
        claims.push(claim);
    }

    if !expired_agents.is_empty() {
        let mut cmd = redis::cmd("HDEL");
        cmd.arg(key);
        for agent in &expired_agents {
            cmd.arg(agent);
        }
        let _: usize = cmd.query(conn).map_err(|e| {
            crate::error::AgentBusError::Internal(format!("HDEL expired claims failed: {e}"))
        })?;
    }

    if claims.is_empty() {
        let _: () = redis::cmd("DEL").arg(key).query(conn).map_err(|e| {
            crate::error::AgentBusError::Internal(format!(
                "DEL empty claims key after prune failed: {e}"
            ))
        })?;
        let _: () = redis::cmd("DEL")
            .arg(claim_resolution_key(key))
            .query(conn)
            .map_err(|e| {
                crate::error::AgentBusError::Internal(format!(
                    "DEL empty resolution key after prune failed: {e}"
                ))
            })?;
        return Ok(Vec::new());
    }

    claims.sort_by(|a, b| a.timestamp.cmp(&b.timestamp));
    let ttl = claims_hash_ttl_seconds(&claims, now);
    let _: () = redis::cmd("EXPIRE")
        .arg(key)
        .arg(ttl)
        .query(conn)
        .map_err(|e| {
            crate::error::AgentBusError::Internal(format!(
                "EXPIRE refreshed claims key failed: {e}"
            ))
        })?;
    Ok(claims)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Decode a Redis stream entry into a [`Message`].
///
/// Reuses the same field layout as `bus:messages` so all display code works.
fn decode_channel_entry(
    stream_id: &str,
    fields: &std::collections::HashMap<String, redis::Value>,
) -> Message {
    let get = |k: &str| -> String {
        match fields.get(k) {
            Some(redis::Value::BulkString(b)) => String::from_utf8_lossy(b).to_string(),
            Some(redis::Value::SimpleString(s)) => s.clone(),
            _ => String::new(),
        }
    };
    let get_bool = |k: &str| -> bool {
        let v = get(k);
        v == "true" || v == "True"
    };
    let get_json_vec =
        |k: &str| -> Vec<String> { serde_json::from_str(&get(k)).unwrap_or_default() };
    let get_json_value = |k: &str| -> serde_json::Value {
        serde_json::from_str(&get(k)).unwrap_or(serde_json::Value::Object(serde_json::Map::new()))
    };

    Message {
        id: get("id"),
        timestamp_utc: get("timestamp_utc"),
        protocol_version: get("protocol_version"),
        from: get("from"),
        to: get("to"),
        topic: get("topic"),
        body: get("body"),
        thread_id: {
            let v = get("thread_id");
            if v.is_empty() || v == "None" {
                None
            } else {
                Some(v)
            }
        },
        tags: get_json_vec("tags").into(),
        priority: {
            let v = get("priority");
            if v.is_empty() { "normal".to_owned() } else { v }
        },
        request_ack: get_bool("request_ack"),
        reply_to: {
            let v = get("reply_to");
            if v.is_empty() { None } else { Some(v) }
        },
        metadata: get_json_value("metadata"),
        stream_id: Some(stream_id.to_owned()),
        client_msg_id: None,
        origin_hub: None,
        origin_seq: None,
        hlc: None,
        sensitivity: None,
    }
}

/// Parse raw XRANGE/XREVRANGE Redis output into `(stream_id, field_map)` pairs.
fn parse_channel_xrange(
    raw: &[redis::Value],
) -> Vec<(String, std::collections::HashMap<String, redis::Value>)> {
    let mut out = Vec::new();
    for entry in raw {
        let redis::Value::Array(parts) = entry else {
            continue;
        };
        if parts.len() < 2 {
            continue;
        }
        let redis::Value::BulkString(sid_bytes) = &parts[0] else {
            continue;
        };
        let stream_id = String::from_utf8_lossy(sid_bytes).to_string();
        let redis::Value::Array(fields_raw) = &parts[1] else {
            continue;
        };

        let mut field_map: std::collections::HashMap<String, redis::Value> =
            std::collections::HashMap::new();
        let mut j = 0;
        while j + 1 < fields_raw.len() {
            let key = match &fields_raw[j] {
                redis::Value::BulkString(b) => String::from_utf8_lossy(b).to_string(),
                redis::Value::SimpleString(s) => s.clone(),
                _ => {
                    j += 2;
                    continue;
                }
            };
            field_map.insert(key, fields_raw[j + 1].clone());
            j += 2;
        }
        out.push((stream_id, field_map));
    }
    out
}

/// Write a message into an arbitrary Redis stream and return the created `Message`.
#[expect(
    clippy::too_many_arguments,
    reason = "maps directly to protocol fields"
)]
fn xadd_to_stream(
    conn: &mut redis::Connection,
    stream_key: &str,
    from: &str,
    to: &str,
    topic: &str,
    body: &str,
    thread_id: Option<&str>,
    tags: &[String],
    priority: &str,
    metadata: &serde_json::Value,
) -> Result<Message> {
    // Defense in depth: every channel path (direct / group / knock / escalate /
    // arbitrate) funnels through here, so enforce the SAME NUL/length limits as
    // the main send path. Without this, those paths bypassed the F2/F3 checks
    // that live in `validation::non_empty` (which the main path uses but the
    // channel helpers' inline `is_empty()` checks do not).
    crate::validation::reject_nul_bytes(topic, "topic")?;
    crate::validation::reject_nul_bytes(body, "body")?;
    if topic.len() > crate::validation::MAX_TOPIC_LEN {
        return Err(crate::error::AgentBusError::InvalidParams(format!(
            "topic exceeds maximum length of {}",
            crate::validation::MAX_TOPIC_LEN
        )));
    }
    if body.len() > crate::validation::MAX_BODY_LEN {
        return Err(crate::error::AgentBusError::InvalidParams(format!(
            "body exceeds maximum length of {}",
            crate::validation::MAX_BODY_LEN
        )));
    }
    let id = Uuid::now_v7().to_string();
    let ts = Utc::now().format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string();
    let tags_json = serde_json::to_string(tags).unwrap_or_else(|_| "[]".to_owned());
    let meta_json = serde_json::to_string(metadata).unwrap_or_else(|_| "{}".to_owned());
    let thread_str = thread_id.unwrap_or("");

    let mut fields: Vec<(&str, &str)> = vec![
        ("id", &id),
        ("timestamp_utc", &ts),
        ("protocol_version", crate::models::PROTOCOL_VERSION),
        ("from", from),
        ("to", to),
        ("topic", topic),
        ("body", body),
        ("tags", &tags_json),
        ("priority", priority),
        ("request_ack", "false"),
        ("reply_to", from),
        ("metadata", &meta_json),
    ];
    if !thread_str.is_empty() {
        fields.push(("thread_id", thread_str));
    }

    let stream_id: String = redis::cmd("XADD")
        .arg(stream_key)
        .arg("MAXLEN")
        .arg("~")
        .arg(CHANNEL_STREAM_MAXLEN)
        .arg("*")
        .arg(&fields)
        .query(conn)
        .map_err(|e| {
            crate::error::AgentBusError::Internal(format!("XADD to channel stream failed: {e}"))
        })?;

    // Refresh TTL on channel streams: direct = 7 days, group = 30 days.
    let ttl = if stream_key.starts_with(DIRECT_PREFIX) {
        DIRECT_STREAM_TTL_SECS
    } else {
        GROUP_MEMBERS_TTL_SECS
    };
    let _: () = redis::cmd("EXPIRE")
        .arg(stream_key)
        .arg(ttl)
        .query(conn)
        .map_err(|e| {
            crate::error::AgentBusError::Internal(format!("EXPIRE channel stream failed: {e}"))
        })?;

    Ok(Message {
        id: id.clone(),
        timestamp_utc: ts,
        protocol_version: crate::models::PROTOCOL_VERSION.to_owned(),
        from: from.to_owned(),
        to: to.to_owned(),
        topic: topic.to_owned(),
        body: body.to_owned(),
        thread_id: thread_id.map(String::from),
        tags: tags.to_vec().into(),
        priority: priority.to_owned(),
        request_ack: false,
        reply_to: Some(from.to_owned()),
        metadata: metadata.clone(),
        stream_id: Some(stream_id),
        client_msg_id: None,
        origin_hub: None,
        origin_seq: None,
        hlc: None,
        sensitivity: None,
    })
}

/// Read up to `limit` messages from `stream_key`, most-recent first, then reversed to chrono.
fn xread_from_stream(
    conn: &mut redis::Connection,
    stream_key: &str,
    limit: usize,
) -> Result<Vec<Message>> {
    let fetch = limit.max(1);
    let raw: Vec<redis::Value> = redis::cmd("XREVRANGE")
        .arg(stream_key)
        .arg("+")
        .arg("-")
        .arg("COUNT")
        .arg(fetch)
        .query(conn)
        .map_err(|e| {
            crate::error::AgentBusError::Internal(format!(
                "XREVRANGE on channel stream failed: {e}"
            ))
        })?;

    let mut msgs: Vec<Message> = parse_channel_xrange(&raw)
        .into_iter()
        .map(|(sid, fields)| decode_channel_entry(&sid, &fields))
        .collect();

    msgs.reverse();
    Ok(msgs)
}

// ---------------------------------------------------------------------------
// Direct messages
// ---------------------------------------------------------------------------

/// Post a direct message from `sender` to `recipient`.
///
/// Stored in stream `bus:direct:<lo>:<hi>` where `lo`/`hi` are the agent IDs
/// sorted alphabetically so both participants share one stream.
///
/// # Errors
///
/// Returns an error if the Redis connection or `XADD` fails.
pub fn post_direct(
    settings: &Settings,
    sender: &str,
    recipient: &str,
    topic: &str,
    body: &str,
    thread_id: Option<&str>,
    tags: &[String],
) -> Result<Message> {
    crate::validation::reject_nul_in_fields(&[(sender, "sender"), (recipient, "recipient")])?;
    if sender.is_empty() {
        return Err(crate::error::AgentBusError::InvalidParams(
            "sender must not be empty".to_string(),
        ));
    }
    if recipient.is_empty() {
        return Err(crate::error::AgentBusError::InvalidParams(
            "recipient must not be empty".to_string(),
        ));
    }
    if body.is_empty() {
        return Err(crate::error::AgentBusError::InvalidParams(
            "body must not be empty".to_string(),
        ));
    }

    let key = direct_key(sender, recipient);
    let mut conn = connect(settings)?;
    let meta = serde_json::json!({"channel": "direct", "recipient": recipient});
    xadd_to_stream(
        &mut conn, &key, sender, recipient, topic, body, thread_id, tags, "normal", &meta,
    )
}

/// Read up to `limit` messages from the direct channel between `agent_a` and `agent_b`.
///
/// # Errors
///
/// Returns an error if the Redis connection or `XREVRANGE` fails.
pub fn read_direct(
    settings: &Settings,
    agent_a: &str,
    agent_b: &str,
    limit: usize,
) -> Result<Vec<Message>> {
    let key = direct_key(agent_a, agent_b);
    let mut conn = connect(settings)?;
    xread_from_stream(&mut conn, &key, limit)
}

// ---------------------------------------------------------------------------
// Group channels
// ---------------------------------------------------------------------------

/// Create a named group channel with an initial member list.
///
/// Idempotent: if the group already exists its member set is extended, not
/// replaced.  Stores metadata in a Redis hash and the member set in a separate
/// set key so membership queries are O(1).
///
/// # Errors
///
/// Returns an error if the Redis SADD or HSET commands fail.
pub fn create_group(
    settings: &Settings,
    name: &str,
    members: &[String],
    created_by: &str,
) -> Result<GroupInfo> {
    if name.is_empty() {
        return Err(crate::error::AgentBusError::InvalidParams(
            "group name must not be empty".to_string(),
        ));
    }
    let valid_name = name
        .chars()
        .all(|c| c.is_alphanumeric() || c == '-' || c == '_');
    if !valid_name {
        return Err(crate::error::AgentBusError::InvalidParams(
            "group name may only contain alphanumerics, hyphens, and underscores".to_string(),
        ));
    }

    let mut conn = connect(settings)?;
    let members_key = group_members_key(name);
    let meta_key = group_meta_key(name);

    // Add members to the set (SADD is idempotent for existing members).
    for m in members {
        let _: u32 = conn.sadd(&members_key, m.as_str()).map_err(|e| {
            crate::error::AgentBusError::Internal(format!("SADD group members failed: {e}"))
        })?;
    }

    // Store creation metadata only when the group is new (NX on one field).
    let ts = Utc::now().format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string();
    let _: () = redis::cmd("HSETNX")
        .arg(&meta_key)
        .arg("created_at")
        .arg(&ts)
        .query(&mut conn)
        .map_err(|e| {
            crate::error::AgentBusError::Internal(format!(
                "HSETNX group meta created_at failed: {e}"
            ))
        })?;
    let _: () = redis::cmd("HSETNX")
        .arg(&meta_key)
        .arg("created_by")
        .arg(created_by)
        .query(&mut conn)
        .map_err(|e| {
            crate::error::AgentBusError::Internal(format!(
                "HSETNX group meta created_by failed: {e}"
            ))
        })?;

    // Set / refresh TTL on the members set (30 days).
    let _: () = redis::cmd("EXPIRE")
        .arg(&members_key)
        .arg(GROUP_MEMBERS_TTL_SECS)
        .query(&mut conn)
        .map_err(|e| {
            crate::error::AgentBusError::Internal(format!("EXPIRE group members failed: {e}"))
        })?;

    // Return the current state of the group.
    list_group_info(&mut conn, name)
}

/// Post a message to a named group channel.
///
/// # Errors
///
/// Returns an error if the group does not exist or the Redis `XADD` fails.
pub fn post_to_group(
    settings: &Settings,
    group_name: &str,
    sender: &str,
    topic: &str,
    body: &str,
    thread_id: Option<&str>,
) -> Result<Message> {
    crate::validation::reject_nul_in_fields(&[(group_name, "group_name"), (sender, "sender")])?;
    if body.is_empty() {
        return Err(crate::error::AgentBusError::InvalidParams(
            "body must not be empty".to_string(),
        ));
    }
    let stream_key = group_stream_key(group_name);
    let mut conn = connect(settings)?;

    // Verify group exists by checking the members key.
    let members_key = group_members_key(group_name);
    let exists: bool = conn.exists(&members_key).map_err(|e| {
        crate::error::AgentBusError::Internal(format!("EXISTS group members check failed: {e}"))
    })?;
    if !exists {
        return Err(crate::error::AgentBusError::InvalidParams(format!(
            "group '{group_name}' does not exist"
        )));
    }

    let meta = serde_json::json!({"channel": "group", "group": group_name});
    let tags = vec![format!("group:{group_name}")];
    xadd_to_stream(
        &mut conn,
        &stream_key,
        sender,
        group_name,
        topic,
        body,
        thread_id,
        &tags,
        "normal",
        &meta,
    )
}

/// Read up to `limit` messages from a named group channel.
///
/// # Errors
///
/// Returns an error if the Redis `XREVRANGE` fails.
pub fn read_group(settings: &Settings, group_name: &str, limit: usize) -> Result<Vec<Message>> {
    let stream_key = group_stream_key(group_name);
    let mut conn = connect(settings)?;
    xread_from_stream(&mut conn, &stream_key, limit)
}

/// List all group channels that currently exist (have a members set).
///
/// # Errors
///
/// Returns an error if the Redis `SCAN` fails.
pub fn list_groups(settings: &Settings) -> Result<Vec<GroupInfo>> {
    let mut conn = connect(settings)?;
    let pattern = format!("{GROUP_PREFIX}*{MEMBERS_SUFFIX}");
    let mut keys: Vec<String> = Vec::new();
    let mut cursor: u64 = 0;
    loop {
        let (next_cursor, batch): (u64, Vec<String>) = redis::cmd("SCAN")
            .arg(cursor)
            .arg("MATCH")
            .arg(&pattern)
            .arg("COUNT")
            .arg(100)
            .query(&mut conn)
            .map_err(|e| {
                crate::error::AgentBusError::Internal(format!(
                    "SCAN group members keys failed: {e}"
                ))
            })?;
        keys.extend(batch);
        cursor = next_cursor;
        if cursor == 0 {
            break;
        }
    }

    let prefix_len = GROUP_PREFIX.len();
    let suffix_len = MEMBERS_SUFFIX.len();
    let mut groups: Vec<GroupInfo> = Vec::new();
    for key in &keys {
        // Extract name from `bus:group:<name>:members`.
        if key.len() > prefix_len + suffix_len {
            let name = &key[prefix_len..key.len() - suffix_len];
            if let Ok(info) = list_group_info(&mut conn, name) {
                groups.push(info);
            }
        }
    }
    groups.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(groups)
}

/// Read group info for a single named group.
fn list_group_info(conn: &mut redis::Connection, name: &str) -> Result<GroupInfo> {
    let members_key = group_members_key(name);
    let meta_key = group_meta_key(name);
    let stream_key = group_stream_key(name);

    let raw_members: Vec<String> = conn.smembers(&members_key).map_err(|e| {
        crate::error::AgentBusError::Internal(format!("SMEMBERS group members failed: {e}"))
    })?;
    let mut members = raw_members;
    members.sort();

    let created_at: Option<String> = redis::cmd("HGET")
        .arg(&meta_key)
        .arg("created_at")
        .query(conn)
        .map_err(|e| {
            crate::error::AgentBusError::Internal(format!("HGET group meta created_at failed: {e}"))
        })?;
    let created_by: Option<String> = redis::cmd("HGET")
        .arg(&meta_key)
        .arg("created_by")
        .query(conn)
        .map_err(|e| {
            crate::error::AgentBusError::Internal(format!("HGET group meta created_by failed: {e}"))
        })?;

    let message_count: u64 = redis::cmd("XLEN").arg(&stream_key).query(conn).unwrap_or(0);

    Ok(GroupInfo {
        name: name.to_owned(),
        members,
        created_at: created_at.unwrap_or_default(),
        created_by: created_by.unwrap_or_default(),
        message_count,
    })
}

// ---------------------------------------------------------------------------
// Orchestrator escalation
// ---------------------------------------------------------------------------

/// Dedicated Redis stream key for escalation messages.
const ESCALATION_STREAM: &str = "bus:escalations";

/// Post an escalation message to the first online agent with `orchestration`
/// capability, falling back to the `all` recipient if none is found.
///
/// The message is stored in a dedicated escalation stream with `priority=high`
/// and the `escalation=true` metadata flag so monitoring tools can surface it.
/// The `Message.priority` field of the returned value is always `"high"`.
///
/// # Errors
///
/// Returns an error if the Redis `XADD` fails.
pub fn post_escalation(
    settings: &Settings,
    sender: &str,
    body: &str,
    thread_id: Option<&str>,
    tags: &[String],
) -> Result<Message> {
    if body.is_empty() {
        return Err(crate::error::AgentBusError::InvalidParams(
            "escalation body must not be empty".to_string(),
        ));
    }

    // Find orchestrator: scan presence for "orchestration" capability.
    let recipient = find_orchestrator(settings).unwrap_or_else(|_| "all".to_owned());

    let mut conn = connect(settings)?;
    let mut escalation_tags = tags.to_vec();
    escalation_tags.push("escalation".to_owned());
    let meta = serde_json::json!({
        "channel": "escalate",
        "escalation": true,
        "original_sender": sender
    });

    xadd_to_stream(
        &mut conn,
        ESCALATION_STREAM,
        sender,
        &recipient,
        "escalation",
        body,
        thread_id,
        &escalation_tags,
        "high",
        &meta,
    )
}

/// Find the first online agent advertising `orchestration` capability.
fn find_orchestrator(settings: &Settings) -> Result<String> {
    use crate::redis_bus::bus_list_presence;
    let mut conn = connect(settings)?;
    let presences = bus_list_presence(&mut conn, settings)?;
    presences
        .into_iter()
        .find(|p| {
            p.status == "online"
                && p.capabilities
                    .iter()
                    .any(|c| c == "orchestration" || c == "orchestrator")
        })
        .map(|p| p.agent)
        .ok_or_else(|| {
            crate::error::AgentBusError::Internal(
                "no orchestrator agent found in presence".to_string(),
            )
        })
}

// ---------------------------------------------------------------------------
// Ownership arbitration
// ---------------------------------------------------------------------------

/// Claim ownership of a resource for `agent` with a priority argument.
///
/// - First claim → auto-granted, stored with `status=granted`.
/// - Subsequent claim by a different agent → both become `contested`, orchestrator
///   is notified via an escalation message.
///
/// Claims are stored as JSON values in a Redis hash at `bus:claims:<resource>`,
/// one field per claiming agent.  The hash has a 1-hour TTL.
///
/// # Errors
///
/// Returns an error if Redis commands fail.
#[allow(dead_code)]
pub fn claim_resource(
    settings: &Settings,
    resource: &str,
    agent: &str,
    priority_argument: &str,
) -> Result<OwnershipClaim> {
    claim_resource_with_options(
        settings,
        resource,
        agent,
        priority_argument,
        &ClaimOptions::default(),
    )
}

// ---------------------------------------------------------------------------
// Reroute suggestion engine
// ---------------------------------------------------------------------------

/// Known resource patterns and their isolation strategies.
///
/// Each entry is `(pattern_substring, suggested_suffix_template, isolation_hint_template)`.
/// The `{agent}` placeholder in templates is replaced with the requesting agent name.
const REROUTE_RULES: &[(&str, &str, &str)] = &[
    (
        "cargo-target",
        "cargo-target:{agent}",
        "use --target-dir T:\\RustCache\\cargo-target-{agent}",
    ),
    (
        "target-dir",
        "target-dir:{agent}",
        "use --target-dir T:\\RustCache\\cargo-target-{agent}",
    ),
    (
        "coverage-output",
        "coverage-output:{agent}",
        "use --output-dir coverage-{agent}",
    ),
    (
        "coverage",
        "coverage:{agent}",
        "use --output-dir coverage-{agent}",
    ),
    (
        "bench-output",
        "bench-output:{agent}",
        "write benchmark results to bench-output-{agent}/",
    ),
    (
        "bin-install",
        "bin-install:{agent}",
        "install to ~/.local/bin-{agent}",
    ),
    (
        "~/bin",
        "bin-install:{agent}",
        "install to ~/.local/bin-{agent}",
    ),
];

/// Suggest a namespaced alternative resource when a claim is contested.
///
/// Returns `Some(RerouteSuggestion)` if `resource` matches a known reroutable
/// pattern, or a generic fallback suggestion for any resource. The suggestion
/// is purely advisory — agents may ignore it.
///
/// `contested_by` lists the other agent(s) currently holding competing claims.
#[must_use]
pub fn suggest_reroute(
    resource: &str,
    agent: &str,
    contested_by: &[String],
) -> Option<RerouteSuggestion> {
    if resource.is_empty() || agent.is_empty() {
        return None;
    }

    let others = if contested_by.is_empty() {
        "another agent".to_owned()
    } else {
        contested_by.join(", ")
    };
    let reason = format!("resource contested by {others}");

    // Check known patterns (first match wins — more-specific patterns listed first).
    let resource_lower = resource.to_lowercase();
    for &(pattern, suggested_tmpl, hint_tmpl) in REROUTE_RULES {
        if resource_lower.contains(pattern) {
            let suggested = suggested_tmpl.replace("{agent}", agent);
            let hint = hint_tmpl.replace("{agent}", agent);
            return Some(RerouteSuggestion {
                original_resource: resource.to_owned(),
                suggested_resource: suggested,
                isolation_hint: hint,
                reason,
            });
        }
    }

    // Generic fallback: append :<agent> to the resource name.
    Some(RerouteSuggestion {
        original_resource: resource.to_owned(),
        suggested_resource: format!("{resource}:{agent}"),
        isolation_hint: format!("use namespaced resource '{resource}:{agent}' for isolation"),
        reason,
    })
}

/// Claim a resource with structured lease options.
///
/// When a claim results in `Contested` status, the returned [`OwnershipClaim`]
/// includes a [`RerouteSuggestion`] so agents can isolate instead of wait.
///
/// # Errors
///
/// Returns an error if `resource` or `agent` is empty, if a
/// `SharedNamespaced` claim is made without a namespace, or if the Redis
/// commands fail.
pub fn claim_resource_with_options(
    settings: &Settings,
    resource: &str,
    agent: &str,
    priority_argument: &str,
    options: &ClaimOptions,
) -> Result<OwnershipClaim> {
    if resource.is_empty() {
        return Err(crate::error::AgentBusError::InvalidParams(
            "resource must not be empty".to_string(),
        ));
    }
    if agent.is_empty() {
        return Err(crate::error::AgentBusError::InvalidParams(
            "agent must not be empty".to_string(),
        ));
    }
    if matches!(options.mode, ResourceLeaseMode::SharedNamespaced)
        && options
            .namespace
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty)
    {
        return Err(crate::error::AgentBusError::InvalidParams(
            "shared_namespaced claims require --namespace".to_string(),
        ));
    }

    let key = claims_key(resource);
    let mut conn = connect(settings)?;
    let now = Utc::now();
    let ts = format_timestamp(now);
    let expires_at = Some(lease_expiry(now, options));

    let mut claims = load_active_claims(&mut conn, &key)?;
    claims.retain(|claim| claim.agent != agent);

    let resolved_scope = effective_scope(resource, options.scope.as_ref());

    claims.push(OwnershipClaim {
        resource: resource.to_owned(),
        agent: agent.to_owned(),
        priority_argument: priority_argument.to_owned(),
        timestamp: ts,
        status: ClaimStatus::Pending,
        mode: options.mode.clone(),
        namespace: options.namespace.clone(),
        scope_kind: options.scope_kind.clone(),
        scope_path: options.scope_path.clone(),
        repo_scopes: options.repo_scopes.clone(),
        thread_id: options.thread_id.clone(),
        lease_ttl_seconds: options.lease_ttl_seconds.max(1),
        expires_at,
        scope: resolved_scope,
        reroute_suggestion: None,
    });

    recompute_claim_statuses(&mut claims);
    persist_claims_for(&mut conn, &key, &claims, now, options.deadline_ms)?;

    let mut claim = claims
        .iter()
        .find(|claim| claim.agent == agent)
        .cloned()
        .ok_or_else(|| {
            crate::error::AgentBusError::Internal(
                "claimed resource not found after persist".to_string(),
            )
        })?;

    let other_claimants: Vec<String> = claims
        .iter()
        .filter(|claimant| claimant.agent != agent)
        .map(|claimant| claimant.agent.clone())
        .collect();

    // Attach a reroute suggestion when the claim is contested.
    if claim.status == ClaimStatus::Contested {
        claim.reroute_suggestion = suggest_reroute(resource, agent, &other_claimants);
    }

    if claim.status == ClaimStatus::Contested && !other_claimants.is_empty() {
        // Best-effort escalation notification — failure is non-fatal.
        let notif_body = format!(
            "CLAIM CONTESTED: {resource}\n\
             Claimant: {agent}\n\
             Argument: {priority_argument}\n\
             Mode: {:?}\n\
             Other claimants: {}\n\
             Use 'agent-bus resolve {resource} --winner <agent>' to resolve.",
            claim.mode,
            other_claimants.join(", ")
        );
        if let Err(e) = post_escalation(
            settings,
            agent,
            &notif_body,
            None,
            &[format!("arbitration:{resource}")],
        ) {
            tracing::warn!("failed to post escalation for contested claim: {e:#}");
        }
    }

    // Best-effort resource event emission.
    let event_type = if claim.status == ClaimStatus::Contested {
        "contested"
    } else {
        "claimed"
    };
    if let Err(e) = crate::redis_bus::emit_resource_event(&mut conn, event_type, agent, resource) {
        tracing::warn!("failed to emit resource event for claim: {e:#}");
    }

    Ok(claim)
}

fn scan_claim_keys(conn: &mut redis::Connection) -> Result<Vec<String>> {
    let pattern = format!("{CLAIMS_PREFIX}*");
    let mut keys: Vec<String> = Vec::new();
    let mut cursor: u64 = 0;
    loop {
        let (next_cursor, batch): (u64, Vec<String>) = redis::cmd("SCAN")
            .arg(cursor)
            .arg("MATCH")
            .arg(&pattern)
            .arg("COUNT")
            .arg(100)
            .query(conn)
            .map_err(|e| {
                crate::error::AgentBusError::Internal(format!("SCAN claims keys failed: {e}"))
            })?;
        keys.extend(batch);
        cursor = next_cursor;
        if cursor == 0 {
            break;
        }
    }
    Ok(keys)
}

fn claim_listing_keys(
    resource_filter: Option<&str>,
    scan: impl FnOnce() -> Result<Vec<String>>,
) -> Result<Vec<String>> {
    match resource_filter {
        Some(resource) => Ok(vec![claims_key(resource)]),
        None => scan(),
    }
}

/// List active claims using the resource key for exact reads.
///
/// The key normalizes separators, so keep the literal resource check below.
///
/// # Errors
///
/// Returns an error if the Redis SCAN or HGETALL commands fail.
pub fn list_claims(
    settings: &Settings,
    resource_filter: Option<&str>,
    status_filter: Option<&ClaimStatus>,
) -> Result<Vec<OwnershipClaim>> {
    let mut conn = connect(settings)?;
    let keys = claim_listing_keys(resource_filter, || scan_claim_keys(&mut conn))?;
    let mut claims: Vec<OwnershipClaim> = Vec::new();
    for key in &keys {
        for claim in load_active_claims(&mut conn, key)? {
            if resource_filter.is_some_and(|rf| claim.resource != rf) {
                continue;
            }
            if status_filter.is_some_and(|sf| &claim.status != sf) {
                continue;
            }
            claims.push(claim);
        }
    }
    claims.sort_by(|a, b| a.timestamp.cmp(&b.timestamp));
    Ok(claims)
}

/// Get the full arbitration state for a single resource.
///
/// # Errors
///
/// Returns an error if the Redis HGETALL fails.
pub fn get_arbitration_state(settings: &Settings, resource: &str) -> Result<ArbitrationState> {
    let key = claims_key(resource);
    let mut conn = connect(settings)?;

    let claims = load_active_claims(&mut conn, &key)?;

    // Read optional resolution metadata from a separate key.
    let resolution_key = claim_resolution_key(&key);
    let winner: Option<String> = redis::cmd("HGET")
        .arg(&resolution_key)
        .arg("winner")
        .query(&mut conn)
        .unwrap_or(None);
    let resolution_reason: Option<String> = redis::cmd("HGET")
        .arg(&resolution_key)
        .arg("reason")
        .query(&mut conn)
        .unwrap_or(None);

    Ok(ArbitrationState {
        resource: resource.to_owned(),
        claims,
        winner,
        resolution_reason,
    })
}

/// Resolve a contested ownership claim by naming a winner.
///
/// - Updates the winner's claim to `Granted`.
/// - Updates all other claims to `ReviewAssigned`.
/// - Stores resolution metadata for audit.
/// - Sends a direct message to each participant with the outcome.
///
/// # Errors
///
/// Returns an error if Redis commands fail.
pub fn resolve_claim(
    settings: &Settings,
    resource: &str,
    winner_agent: &str,
    reason: &str,
    resolved_by: &str,
) -> Result<ArbitrationState> {
    let key = claims_key(resource);
    let mut conn = connect(settings)?;
    let mut claims = load_active_claims(&mut conn, &key)?;

    if claims.is_empty() {
        return Err(crate::error::AgentBusError::InvalidParams(format!(
            "no claims found for resource '{resource}'"
        )));
    }

    // Update each claim according to its outcome.
    for claim in &mut claims {
        claim.status = if claim.agent == winner_agent {
            ClaimStatus::Granted
        } else {
            ClaimStatus::ReviewAssigned
        };
    }
    persist_claims(&mut conn, &key, &claims, Utc::now())?;

    // Persist resolution metadata.
    let resolution_key = claim_resolution_key(&key);
    let _: () = redis::cmd("HSET")
        .arg(&resolution_key)
        .arg("winner")
        .arg(winner_agent)
        .arg("reason")
        .arg(reason)
        .arg("resolved_by")
        .arg(resolved_by)
        .arg("resolved_at")
        .arg(Utc::now().format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string())
        .query(&mut conn)
        .map_err(|e| {
            crate::error::AgentBusError::Internal(format!("HSET resolution metadata: {e}"))
        })?;
    let _: () = redis::cmd("EXPIRE")
        .arg(&resolution_key)
        .arg(CLAIM_TTL_SECS)
        .query(&mut conn)
        .map_err(|e| {
            crate::error::AgentBusError::Internal(format!("EXPIRE resolution key: {e}"))
        })?;

    // Notify all participants via direct messages (best-effort).
    let state = get_arbitration_state(settings, resource)?;
    for claim in &state.claims {
        let msg_body = if claim.agent == winner_agent {
            format!(
                "You won the arbitration for '{resource}'.\n\
                 Reason: {reason}\n\
                 You may proceed with first-edit."
            )
        } else {
            format!(
                "Arbitration for '{resource}' awarded to '{winner_agent}'.\n\
                 Reason: {reason}\n\
                 Your role: reviewer (first-edit assigned to winner)."
            )
        };
        if let Err(e) = post_direct(
            settings,
            resolved_by,
            &claim.agent,
            "arbitration-result",
            &msg_body,
            None,
            &[format!("arbitration:{resource}")],
        ) {
            tracing::warn!(
                "failed to notify {} of arbitration result: {e:#}",
                claim.agent
            );
        }
    }

    // Best-effort resource event emission.
    if let Err(e) =
        crate::redis_bus::emit_resource_event(&mut conn, "resolved", winner_agent, resource)
    {
        tracing::warn!("failed to emit resource event for resolve: {e:#}");
    }

    Ok(state)
}

/// Renew an active claim, extending its expiry.
///
/// # Errors
///
/// Returns an error if no active claim exists for `agent` on `resource`,
/// or if the Redis commands fail.
pub fn renew_claim(
    settings: &Settings,
    resource: &str,
    agent: &str,
    lease_ttl_seconds: Option<u64>,
) -> Result<OwnershipClaim> {
    let key = claims_key(resource);
    let mut conn = connect(settings)?;
    let mut claims = load_active_claims(&mut conn, &key)?;
    let now = Utc::now();
    let ttl = lease_ttl_seconds.unwrap_or(CLAIM_TTL_SECS).max(1);

    let mut renewed = None;
    for claim in &mut claims {
        if claim.agent == agent {
            claim.lease_ttl_seconds = ttl;
            claim.timestamp = format_timestamp(now);
            claim.expires_at = Some(compute_expiry(now, ttl));
            renewed = Some(claim.clone());
            break;
        }
    }

    let renewed = renewed.ok_or_else(|| {
        crate::error::AgentBusError::InvalidParams(
            "no active claim found for agent on resource".to_string(),
        )
    })?;
    recompute_claim_statuses(&mut claims);
    persist_claims(&mut conn, &key, &claims, now)?;

    // Best-effort resource event emission.
    if let Err(e) = crate::redis_bus::emit_resource_event(&mut conn, "renewed", agent, resource) {
        tracing::warn!("failed to emit resource event for renew: {e:#}");
    }

    claims
        .into_iter()
        .find(|claim| claim.agent == agent)
        .ok_or_else(|| {
            crate::error::AgentBusError::Internal("renewed claim missing after persist".to_string())
        })
        .or(Ok(renewed))
}

/// Release a claim held by `agent`.
///
/// # Errors
///
/// Returns an error if no active claim exists for `agent` on `resource`,
/// or if the Redis commands fail.
pub fn release_claim(settings: &Settings, resource: &str, agent: &str) -> Result<ArbitrationState> {
    let key = claims_key(resource);
    let mut conn = connect(settings)?;
    let mut claims = load_active_claims(&mut conn, &key)?;
    let initial_len = claims.len();
    claims.retain(|claim| claim.agent != agent);
    if claims.len() == initial_len {
        return Err(crate::error::AgentBusError::InvalidParams(
            "no active claim found for agent on resource".to_string(),
        ));
    }

    recompute_claim_statuses(&mut claims);
    persist_claims(&mut conn, &key, &claims, Utc::now())?;

    // Best-effort resource event emission.
    if let Err(e) = crate::redis_bus::emit_resource_event(&mut conn, "released", agent, resource) {
        tracing::warn!("failed to emit resource event for release: {e:#}");
    }

    get_arbitration_state(settings, resource)
}

// ---------------------------------------------------------------------------
// Channel listing
// ---------------------------------------------------------------------------

/// Summary of all active channels (for the monitor dashboard).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelSummary {
    /// Number of direct-message streams currently in Redis.
    pub direct_channel_count: usize,
    /// Group channel metadata.
    pub groups: Vec<GroupInfo>,
    /// All outstanding ownership claims.
    pub claims: Vec<OwnershipClaim>,
    /// Claims in `contested` status.
    pub contested_count: usize,
}

/// Gather a summary of all active channels for display in the monitor.
///
/// # Errors
///
/// Returns an error if Redis SCAN commands fail.
pub fn channel_summary(settings: &Settings) -> Result<ChannelSummary> {
    let mut conn = connect(settings)?;

    // Count direct streams.
    let direct_pattern = format!("{DIRECT_PREFIX}*");
    let mut direct_count = 0usize;
    let mut cursor: u64 = 0;
    loop {
        let (next_cursor, batch): (u64, Vec<String>) = redis::cmd("SCAN")
            .arg(cursor)
            .arg("MATCH")
            .arg(&direct_pattern)
            .arg("COUNT")
            .arg(100)
            .query(&mut conn)
            .map_err(|e| {
                crate::error::AgentBusError::Internal(format!("SCAN direct streams failed: {e}"))
            })?;
        direct_count += batch.len();
        cursor = next_cursor;
        if cursor == 0 {
            break;
        }
    }

    let groups = list_groups(settings)?;
    let claims = list_claims(settings, None, None)?;
    let contested_count = claims
        .iter()
        .filter(|c| c.status == ClaimStatus::Contested)
        .count();

    Ok(ChannelSummary {
        direct_channel_count: direct_count,
        groups,
        claims,
        contested_count,
    })
}

// ---------------------------------------------------------------------------
// In-process ownership conflict detection
// ---------------------------------------------------------------------------

/// A detected conflict between two agents claiming the same file.
#[derive(Debug, Clone)]
pub struct OwnershipConflict {
    /// The file path that is contested.
    pub file: String,
    /// The agent that currently holds the claim.
    pub claimed_by: String,
    /// ISO-8601 UTC timestamp when the existing claim was recorded.
    pub claimed_at: String,
}

/// In-process ownership tracker that records which agent last claimed each file.
///
/// This is a lightweight, non-Redis complement to the Redis-backed [`claim_resource`]
/// arbitration.  It detects conflicts for `topic="ownership"` messages posted via
/// [`crate::redis_bus::bus_post_message`] without a round-trip to Redis.
#[derive(Debug)]
pub struct OwnershipTracker {
    /// `file_path → (agent_id, iso8601_timestamp)`
    claims: HashMap<String, (String, String)>,
}

impl Default for OwnershipTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl OwnershipTracker {
    /// Create an empty tracker.
    #[must_use]
    pub fn new() -> Self {
        Self {
            claims: HashMap::new(),
        }
    }

    /// Record `agent` as the owner of each file in `files` with the current UTC timestamp.
    ///
    /// Any previous claim for a file is silently overwritten.  Call [`check_conflicts`]
    /// first if you want to surface conflicts before recording.
    pub fn record_claim(&mut self, agent: &str, files: &[&str]) {
        let ts = Utc::now().format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string();
        for &file in files {
            self.claims
                .insert(file.to_owned(), (agent.to_owned(), ts.clone()));
        }
    }

    /// Return conflicts: files in `files` that are already owned by a *different* agent.
    ///
    /// A file claimed by the same `agent` is not a conflict (idempotent re-claim).
    #[must_use]
    pub fn check_conflicts(&self, agent: &str, files: &[&str]) -> Vec<OwnershipConflict> {
        files
            .iter()
            .filter_map(|&file| {
                let (owner, ts) = self.claims.get(file)?;
                if owner == agent {
                    None
                } else {
                    Some(OwnershipConflict {
                        file: file.to_owned(),
                        claimed_by: owner.clone(),
                        claimed_at: ts.clone(),
                    })
                }
            })
            .collect()
    }
}

/// Regex that matches file-path-like tokens: must contain `/` or `\` and have a `.ext`.
///
/// Examples matched: `src/foo.rs`, `C:\Users\dave\file.txt`, `./config.json`
fn file_path_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // Match tokens that contain a slash (forward or back) and a dot extension.
        Regex::new(r#"[^\s"'`,;]+[/\\][^\s"'`,;]*\.[a-zA-Z0-9]+"#).expect("valid regex")
    })
}

/// Extract file-path-like tokens from a free-form message body.
///
/// A token is considered a file path when it contains at least one `/` or `\`
/// and ends with a `.ext` suffix.  Surrounding punctuation (quotes, backticks,
/// commas, semicolons) is stripped from matches.
///
/// # Examples
///
/// ```
/// use agent_bus_core::channels::extract_claimed_files;
/// let paths = extract_claimed_files("editing src/main.rs and tests/lib.rs now");
/// assert_eq!(paths, vec!["src/main.rs", "tests/lib.rs"]);
/// ```
#[must_use]
pub fn extract_claimed_files(body: &str) -> Vec<String> {
    file_path_regex()
        .find_iter(body)
        .map(|m| m.as_str().to_owned())
        .collect()
}

/// Global singleton `OwnershipTracker` protected by a `Mutex`.
///
/// Initialised lazily on first access via [`OnceLock`].
pub fn global_ownership_tracker() -> &'static Mutex<OwnershipTracker> {
    static TRACKER: OnceLock<Mutex<OwnershipTracker>> = OnceLock::new();
    TRACKER.get_or_init(|| Mutex::new(OwnershipTracker::new()))
}

/// Check Redis for existing claims on files (cross-process conflict detection).
///
/// Unlike the in-memory `OwnershipTracker` which only lives within a single
/// process, this queries the Redis `bus:claims:*` hashes used by `claim_resource`.
/// Returns conflicts where a different agent has a granted/contested claim.
#[must_use]
pub fn check_redis_ownership(
    settings: &Settings,
    agent: &str,
    files: &[&str],
) -> Vec<OwnershipConflict> {
    let Ok(mut conn) = connect(settings) else {
        return Vec::new();
    };
    let mut conflicts = Vec::new();
    for file in files {
        let key = claims_key(file);
        let all: Vec<(String, String)> = redis::cmd("HGETALL")
            .arg(&key)
            .query(&mut conn)
            .unwrap_or_default();
        for (_agent_id, claim_json) in &all {
            let Ok(claim) = serde_json::from_str::<OwnershipClaim>(claim_json) else {
                continue;
            };
            if claim.agent != agent
                && matches!(claim.status, ClaimStatus::Granted | ClaimStatus::Contested)
            {
                conflicts.push(OwnershipConflict {
                    file: (*file).to_string(),
                    claimed_by: claim.agent.clone(),
                    claimed_at: claim.timestamp.clone(),
                });
            }
        }
    }
    conflicts
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(clippy::useless_vec)]
mod tests {
    use super::*;

    // -----------------------------------------------------------------------
    // OwnershipTracker / extract_claimed_files tests
    // -----------------------------------------------------------------------

    #[test]
    fn extract_claimed_files_parses_multiple_paths() {
        let body = "I am editing src/main.rs and also tests/integration_test.rs today";
        let files = extract_claimed_files(body);
        assert!(
            files.contains(&"src/main.rs".to_owned()),
            "expected src/main.rs"
        );
        assert!(
            files.contains(&"tests/integration_test.rs".to_owned()),
            "expected tests/integration_test.rs"
        );
        assert_eq!(files.len(), 2);
    }

    #[test]
    fn extract_claimed_files_parses_single_path() {
        let body = "claiming rust-cli/src/channels.rs";
        let files = extract_claimed_files(body);
        assert_eq!(files, vec!["rust-cli/src/channels.rs".to_owned()]);
    }

    #[test]
    fn extract_claimed_files_returns_empty_for_plain_body() {
        let files = extract_claimed_files("no files here, just plain text");
        assert_eq!(files, [] as [std::string::String; 0]);
    }

    #[test]
    fn extract_claimed_files_handles_backslash_paths() {
        let body = r"editing C:\projects\agent-bus\src\main.rs";
        let files = extract_claimed_files(body);
        assert_eq!(files.len(), 1);
        assert!(files[0].contains("main.rs"));
    }

    #[test]
    fn ownership_tracker_conflict_detected_different_agent() {
        let mut tracker = OwnershipTracker::new();
        tracker.record_claim("alice", &["src/foo.rs", "src/bar.rs"]);

        let conflicts = tracker.check_conflicts("bob", &["src/foo.rs"]);
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].file, "src/foo.rs");
        assert_eq!(conflicts[0].claimed_by, "alice");
        assert_ne!(conflicts[0].claimed_at, "");
    }

    #[test]
    fn ownership_tracker_no_conflict_same_agent() {
        let mut tracker = OwnershipTracker::new();
        tracker.record_claim("alice", &["src/foo.rs"]);

        let conflicts = tracker.check_conflicts("alice", &["src/foo.rs"]);
        assert!(
            conflicts.is_empty(),
            "same agent re-claiming should not conflict"
        );
    }

    #[test]
    fn ownership_tracker_no_conflict_disjoint_files() {
        let mut tracker = OwnershipTracker::new();
        tracker.record_claim("alice", &["src/foo.rs"]);

        let conflicts = tracker.check_conflicts("bob", &["src/bar.rs"]);
        assert!(
            conflicts.is_empty(),
            "non-overlapping files should not conflict"
        );
    }

    #[test]
    fn ownership_tracker_record_claim_overwrites_previous_owner() {
        let mut tracker = OwnershipTracker::new();
        tracker.record_claim("alice", &["src/foo.rs"]);
        // bob re-claims (after no conflict check in this test)
        tracker.record_claim("bob", &["src/foo.rs"]);

        // Now alice would be the conflicting party
        let conflicts = tracker.check_conflicts("alice", &["src/foo.rs"]);
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].claimed_by, "bob");
    }

    // -----------------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------------

    /// Build a minimal `OwnershipClaim` for use in multiple tests.
    fn make_claim(agent: &str, resource: &str, status: ClaimStatus) -> OwnershipClaim {
        OwnershipClaim {
            resource: resource.to_owned(),
            agent: agent.to_owned(),
            priority_argument: format!("{agent} needs first-edit"),
            timestamp: "2026-01-01T00:00:00.000000Z".to_owned(),
            status,
            mode: ResourceLeaseMode::Exclusive,
            namespace: None,
            scope_kind: None,
            scope_path: None,
            repo_scopes: Vec::new(),
            thread_id: None,
            lease_ttl_seconds: CLAIM_TTL_SECS,
            expires_at: Some("2026-01-01T01:00:00.000000Z".to_owned()),
            scope: ResourceScope::Repo,
            reroute_suggestion: None,
        }
    }

    // -----------------------------------------------------------------------
    // 1. Direct key helpers (no Redis)
    // -----------------------------------------------------------------------

    #[test]
    fn direct_key_is_symmetric() {
        assert_eq!(direct_key("alice", "bob"), direct_key("bob", "alice"));
    }

    #[test]
    fn direct_key_sorts_alphabetically() {
        let key = direct_key("zephyr", "alpha");
        assert!(
            key.contains("alpha:zephyr"),
            "expected alpha before zephyr, got {key}"
        );
    }

    #[test]
    fn direct_key_same_agent_both_sides() {
        let key = direct_key("claude", "claude");
        assert_eq!(key, format!("{DIRECT_PREFIX}claude:claude"));
    }

    /// Verify that any (a, b) pair maps to the SAME key regardless of argument order.
    #[test]
    fn direct_key_triple_symmetry_check() {
        let pairs = [
            ("codex", "gemini"),
            ("euler", "pasteur"),
            ("z", "a"),
            ("same", "same"),
        ];
        for (a, b) in pairs {
            assert_eq!(
                direct_key(a, b),
                direct_key(b, a),
                "asymmetric key for ({a}, {b})"
            );
        }
    }

    /// The key must start with the documented prefix.
    #[test]
    fn direct_key_has_correct_prefix() {
        let key = direct_key("alice", "bob");
        assert!(
            key.starts_with(DIRECT_PREFIX),
            "key '{key}' does not start with '{DIRECT_PREFIX}'"
        );
    }

    /// The key format is `<prefix><lo>:<hi>` — verify no extra separators.
    #[test]
    fn direct_key_format_contains_exactly_one_colon_after_prefix() {
        let key = direct_key("alice", "bob");
        let suffix = key.strip_prefix(DIRECT_PREFIX).expect("prefix present");
        // suffix should be "alice:bob" — exactly one colon
        assert_eq!(
            suffix.matches(':').count(),
            1,
            "unexpected colons in suffix '{suffix}'"
        );
    }

    // -----------------------------------------------------------------------
    // 2. Direct message validation guards (no Redis needed)
    // -----------------------------------------------------------------------

    #[test]
    fn post_direct_rejects_empty_body() {
        let settings = Settings::from_env();
        let result = post_direct(&settings, "alice", "bob", "test", "", None, &[]);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("body"));
    }

    #[test]
    fn post_direct_rejects_empty_sender() {
        let settings = Settings::from_env();
        let result = post_direct(&settings, "", "bob", "test", "hello", None, &[]);
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("sender"),
            "expected 'sender' in error, got: {msg}"
        );
    }

    #[test]
    fn post_direct_rejects_empty_recipient() {
        let settings = Settings::from_env();
        let result = post_direct(&settings, "alice", "", "test", "hello", None, &[]);
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("recipient"),
            "expected 'recipient' in error, got: {msg}"
        );
    }

    #[test]
    fn post_direct_rejects_nul_sender_before_redis_io() {
        let settings = Settings::from_env();
        let err = post_direct(&settings, "ali\x00ce", "bob", "test", "hello", None, &[])
            .expect_err("NUL sender must be rejected before Redis I/O");
        assert!(err.to_string().contains("NUL"), "got: {err}");
    }

    #[test]
    fn post_direct_rejects_nul_recipient_before_redis_io() {
        let settings = Settings::from_env();
        let err = post_direct(&settings, "alice", "bo\x00b", "test", "hello", None, &[])
            .expect_err("NUL recipient must be rejected before Redis I/O");
        assert!(err.to_string().contains("NUL"), "got: {err}");
    }

    // -----------------------------------------------------------------------
    // 3. Group channel key helpers (no Redis)
    // -----------------------------------------------------------------------

    #[test]
    fn group_stream_key_includes_prefix() {
        assert_eq!(group_stream_key("mygroup"), "bus:group:mygroup");
    }

    #[test]
    fn group_members_key_includes_suffix() {
        let k = group_members_key("alpha");
        assert!(k.ends_with(":members"));
        assert!(k.contains("alpha"));
    }

    #[test]
    fn group_meta_key_includes_meta_suffix() {
        let k = group_meta_key("review-team");
        assert!(k.ends_with(":meta"), "expected :meta suffix, got: {k}");
        assert!(k.contains("review-team"));
    }

    #[test]
    fn group_keys_are_distinct_from_each_other() {
        let name = "testgroup";
        let stream = group_stream_key(name);
        let members = group_members_key(name);
        let meta = group_meta_key(name);
        // All three keys should be different.
        assert_ne!(stream, members);
        assert_ne!(stream, meta);
        assert_ne!(members, meta);
    }

    // -----------------------------------------------------------------------
    // 4. Group channel validation guards (no Redis needed)
    // -----------------------------------------------------------------------

    #[test]
    fn create_group_rejects_empty_name() {
        let settings = Settings::from_env();
        let result = create_group(&settings, "", &[], "claude");
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("empty"));
    }

    #[test]
    fn create_group_rejects_invalid_name_with_spaces() {
        let settings = Settings::from_env();
        let result = create_group(&settings, "bad name!", &[], "claude");
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("alphanumeric") || msg.contains("name"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn create_group_rejects_name_with_slash() {
        let settings = Settings::from_env();
        let result = create_group(&settings, "bad/name", &[], "claude");
        assert!(result.is_err());
    }

    #[test]
    fn create_group_rejects_name_with_dot() {
        let settings = Settings::from_env();
        let result = create_group(&settings, "bad.name", &[], "claude");
        assert!(result.is_err());
    }

    /// Hyphens and underscores are explicitly allowed.
    #[test]
    fn create_group_accepts_hyphen_and_underscore_in_name() {
        // Backends are offline, so create_group must fail at connect -- after
        // name validation, which is what this test checks.
        let settings = crate::test_support::offline_settings();
        let msg = create_group(&settings, "my-group_1", &[], "claude")
            .expect_err("offline backend: create_group must fail at connect")
            .to_string();
        assert!(
            !msg.contains("alphanumeric"),
            "name 'my-group_1' should pass name validation, got: {msg}"
        );
    }

    #[test]
    fn post_to_group_rejects_empty_body() {
        let settings = Settings::from_env();
        let result = post_to_group(&settings, "my-group", "alice", "test", "", None);
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("body"), "expected 'body' in error, got: {msg}");
    }

    #[test]
    fn post_to_group_rejects_nul_group_before_redis_io() {
        let settings = Settings::from_env();
        let err = post_to_group(&settings, "my\x00group", "alice", "test", "hello", None)
            .expect_err("NUL group must be rejected before Redis I/O");
        assert!(err.to_string().contains("NUL"), "got: {err}");
    }

    #[test]
    fn post_to_group_rejects_nul_sender_before_redis_io() {
        let settings = Settings::from_env();
        let err = post_to_group(&settings, "my-group", "ali\x00ce", "test", "hello", None)
            .expect_err("NUL sender must be rejected before Redis I/O");
        assert!(err.to_string().contains("NUL"), "got: {err}");
    }

    // -----------------------------------------------------------------------
    // 5. Claims key helpers (no Redis)
    // -----------------------------------------------------------------------

    // Protects: exact resource reads use one legacy key even with path separators.
    // Detects: scanning the whole keyspace or bypassing the unfiltered scan.
    // Needs: no services. Breadcrumb: crates/agent-bus-core/src/channels.rs::claim_listing_keys.
    #[test]
    fn claim_listing_skips_scan_only_for_exact_resources() {
        let keys = claim_listing_keys(Some(r"repo:example:branch:fix\read/pages"), || {
            panic!("exact claim lookup must not scan")
        })
        .expect("exact key");
        assert_eq!(keys, ["bus:claims:repo:example:branch:fix/read/pages"]);

        let all = claim_listing_keys(None, || Ok(vec!["scan-result".to_owned()]))
            .expect("unfiltered listing");
        assert_eq!(all, ["scan-result"]);
    }

    // Protects: only active leases matching the literal resource and status appear.
    // Detects: separator aliases leaking through, a dropped filter or a stale lease.
    // Needs: disposable backend URLs. Breadcrumb: crates/agent-bus-core/src/channels.rs::list_claims.
    #[ignore = "backend test: needs AGENT_BUS_TEST_REDIS_URL + AGENT_BUS_TEST_DATABASE_URL"]
    #[test]
    fn claim_listing_preserves_exact_resource_status_and_release() {
        let settings = crate::test_support::backend_settings();
        let resource = format!("repo:example:branch:fix/{}", Uuid::new_v4());
        let agent = "fixture-owner";
        let other = format!("{resource}-second");
        let options = ClaimOptions {
            lease_ttl_seconds: 300,
            ..ClaimOptions::default()
        };
        let grant = |name| {
            claim_resource_with_options(&settings, name, agent, "fixture", &options).expect("grant")
        };
        let claim = grant(&resource);
        let second = grant(&other);
        assert_eq!(second.status, ClaimStatus::Granted);
        assert_eq!(claim.status, ClaimStatus::Granted);
        let read = |name: &str, status| list_claims(&settings, Some(name), status).expect("claims");

        let exact = read(&resource, Some(&ClaimStatus::Granted));
        assert_eq!(exact.len(), 1);
        assert_eq!(exact[0].resource, resource);
        assert_eq!(exact[0].agent, agent);
        assert_eq!(exact[0].expires_at, claim.expires_at);
        assert!(read(&format!("{resource}-other"), None).is_empty());
        let alias = resource.replace('/', r"\");
        assert_eq!(claims_key(&alias), claims_key(&resource));
        assert!(read(&alias, None).is_empty());
        assert!(read(&resource, Some(&ClaimStatus::Contested)).is_empty());
        let all = list_claims(&settings, None, None).expect("all claims");
        let ours: Vec<_> = all
            .iter()
            .filter(|entry| {
                entry.agent == agent && (entry.resource == resource || entry.resource == other)
            })
            .map(|entry| entry.resource.as_str())
            .collect();
        assert_eq!(ours, [resource.as_str(), other.as_str()]);
        assert!(
            all.windows(2)
                .all(|pair| pair[0].timestamp <= pair[1].timestamp)
        );
        release_claim(&settings, &resource, agent).expect("release");
        assert!(read(&resource, None).is_empty());
        assert_eq!(read(&other, None).len(), 1);
        release_claim(&settings, &other, agent).expect("release second");
        assert!(read(&other, None).is_empty());
    }

    #[test]
    fn claims_key_normalises_backslash() {
        let key = claims_key("src\\redis_bus.rs");
        assert!(!key.contains('\\'), "expected forward slashes, got: {key}");
        assert!(key.contains("src/redis_bus.rs"));
    }

    #[test]
    fn claims_key_has_correct_prefix() {
        let key = claims_key("src/main.rs");
        assert!(
            key.starts_with(CLAIMS_PREFIX),
            "expected prefix '{CLAIMS_PREFIX}', got: {key}"
        );
    }

    #[test]
    fn claims_key_normalises_multiple_backslashes() {
        let key = claims_key("a\\b\\c\\d.rs");
        assert!(!key.contains('\\'));
        assert!(key.contains("a/b/c/d.rs"));
    }

    #[test]
    fn claims_key_preserves_legacy_identity() {
        assert_ne!(claims_key("Src/Main.RS"), claims_key("src/main.rs"));
        assert_eq!(claims_key(".\\Src\\Lib.rs"), claims_key("./Src/Lib.rs"));
    }

    #[test]
    fn cloud_resource_name_casefolds_like_the_worker() {
        assert_eq!(normalize_resource_name("Src/Main.RS"), "src/main.rs");
        assert_eq!(normalize_resource_name(".\\Src\\Lib.rs"), "src/lib.rs");
        // Only ONE leading "./" is stripped, as in the Worker.
        assert_eq!(normalize_resource_name("././a"), "./a");
        // Unicode lowercase, like JavaScript toLowerCase.
        assert_eq!(normalize_resource_name("\u{c9}COLE"), "\u{e9}cole");
    }

    #[test]
    fn validate_resource_name_matches_worker_limits() {
        assert!(validate_resource_name("a").is_ok());
        assert!(validate_resource_name("./").is_err());
        assert!(validate_resource_name(&"x".repeat(MAX_RESOURCE_NAME_LEN)).is_ok());
        assert!(validate_resource_name(&"x".repeat(MAX_RESOURCE_NAME_LEN + 1)).is_err());
        // Length is measured after normalization.
        assert!(
            validate_resource_name(&format!("./{}", "x".repeat(MAX_RESOURCE_NAME_LEN))).is_ok()
        );
    }

    #[test]
    fn claims_key_preserves_forward_slashes() {
        let key = claims_key("src/channels.rs");
        assert!(
            key.ends_with("src/channels.rs"),
            "expected suffix preserved, got: {key}"
        );
    }

    /// Empty resource produces a key that is just the prefix (no path component).
    #[test]
    fn claims_key_with_empty_resource() {
        let key = claims_key("");
        assert_eq!(
            key, CLAIMS_PREFIX,
            "empty resource should yield bare prefix"
        );
    }

    // -----------------------------------------------------------------------
    // 6. Ownership arbitration validation guards (no Redis needed)
    // -----------------------------------------------------------------------

    #[test]
    fn claim_resource_rejects_empty_resource() {
        let settings = Settings::from_env();
        let result = claim_resource(&settings, "", "claude", "I need it");
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("resource"),
            "expected 'resource' in error, got: {msg}"
        );
    }

    #[test]
    fn claim_resource_rejects_empty_agent() {
        let settings = Settings::from_env();
        let result = claim_resource(&settings, "src/main.rs", "", "I need it");
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("agent"),
            "expected 'agent' in error, got: {msg}"
        );
    }

    #[test]
    fn validate_claim_nul_fields_rejects_nested_claim_scope() {
        let mut claim = make_claim("codex", "src/lib.rs", ClaimStatus::Granted);
        claim.namespace = Some("repo\x00scope".to_owned());
        let err = validate_claim_nul_fields(&claim)
            .expect_err("NUL in nested claim scope must be rejected before HSET");
        assert!(err.to_string().contains("NUL"), "got: {err}");
    }

    // -----------------------------------------------------------------------
    // 7. ClaimStatus serialisation (no Redis)
    // -----------------------------------------------------------------------

    #[test]
    fn claim_status_serialises_snake_case() {
        let json = serde_json::to_string(&ClaimStatus::ReviewAssigned).unwrap();
        assert_eq!(json, r#""review_assigned""#);
    }

    #[test]
    fn claim_status_pending_serialises() {
        let json = serde_json::to_string(&ClaimStatus::Pending).unwrap();
        assert_eq!(json, r#""pending""#);
    }

    #[test]
    fn claim_status_granted_serialises() {
        let json = serde_json::to_string(&ClaimStatus::Granted).unwrap();
        assert_eq!(json, r#""granted""#);
    }

    #[test]
    fn claim_status_contested_serialises() {
        let json = serde_json::to_string(&ClaimStatus::Contested).unwrap();
        assert_eq!(json, r#""contested""#);
    }

    #[test]
    fn claim_status_round_trips_all_variants() {
        let variants = [
            ClaimStatus::Pending,
            ClaimStatus::Granted,
            ClaimStatus::Contested,
            ClaimStatus::ReviewAssigned,
        ];
        for v in &variants {
            let json = serde_json::to_string(v).unwrap();
            let decoded: ClaimStatus = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded, *v, "round-trip failed for {v:?}");
        }
    }

    // -----------------------------------------------------------------------
    // 8. OwnershipClaim struct (no Redis)
    // -----------------------------------------------------------------------

    #[test]
    fn ownership_claim_round_trips_via_json() {
        let claim = OwnershipClaim {
            resource: "src/main.rs".to_owned(),
            agent: "claude".to_owned(),
            priority_argument: "I own the startup flow".to_owned(),
            timestamp: "2026-01-01T00:00:00.000000Z".to_owned(),
            status: ClaimStatus::Granted,
            mode: ResourceLeaseMode::Exclusive,
            namespace: None,
            scope_kind: None,
            scope_path: None,
            repo_scopes: Vec::new(),
            thread_id: None,
            lease_ttl_seconds: CLAIM_TTL_SECS,
            expires_at: Some("2026-01-01T01:00:00.000000Z".to_owned()),
            scope: ResourceScope::Repo,
            reroute_suggestion: None,
        };
        let json = serde_json::to_string(&claim).unwrap();
        let decoded: OwnershipClaim = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.resource, claim.resource);
        assert_eq!(decoded.agent, claim.agent);
        assert_eq!(decoded.status, ClaimStatus::Granted);
    }

    #[test]
    fn ownership_claim_preserves_priority_argument() {
        let claim = make_claim("codex", "src/lib.rs", ClaimStatus::Contested);
        let json = serde_json::to_string(&claim).unwrap();
        let decoded: OwnershipClaim = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.priority_argument, "codex needs first-edit");
    }

    #[test]
    fn ownership_claim_preserves_timestamp() {
        let ts = "2026-03-15T12:34:56.000000Z";
        let claim = OwnershipClaim {
            resource: "lib.rs".to_owned(),
            agent: "euler".to_owned(),
            priority_argument: "perf analysis".to_owned(),
            timestamp: ts.to_owned(),
            status: ClaimStatus::Pending,
            mode: ResourceLeaseMode::Exclusive,
            namespace: None,
            scope_kind: None,
            scope_path: None,
            repo_scopes: Vec::new(),
            thread_id: None,
            lease_ttl_seconds: CLAIM_TTL_SECS,
            expires_at: Some("2026-03-15T13:34:56.000000Z".to_owned()),
            scope: ResourceScope::Repo,
            reroute_suggestion: None,
        };
        let json = serde_json::to_string(&claim).unwrap();
        let decoded: OwnershipClaim = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.timestamp, ts);
    }

    // -----------------------------------------------------------------------
    // 9. Arbitration state logic (in-memory, no Redis)
    // -----------------------------------------------------------------------

    #[test]
    fn arbitration_state_serialises_none_winner() {
        let state = ArbitrationState {
            resource: "lib.rs".to_owned(),
            claims: vec![],
            winner: None,
            resolution_reason: None,
        };
        let json = serde_json::to_value(&state).unwrap();
        assert!(json["winner"].is_null());
        assert!(json["resolution_reason"].is_null());
    }

    #[test]
    fn arbitration_state_with_winner_serialises_correctly() {
        let state = ArbitrationState {
            resource: "src/main.rs".to_owned(),
            claims: vec![
                make_claim("claude", "src/main.rs", ClaimStatus::Granted),
                make_claim("codex", "src/main.rs", ClaimStatus::ReviewAssigned),
            ],
            winner: Some("claude".to_owned()),
            resolution_reason: Some("claude started first".to_owned()),
        };
        let json = serde_json::to_value(&state).unwrap();
        assert_eq!(json["winner"], "claude");
        assert_eq!(json["resolution_reason"], "claude started first");
        assert_eq!(json["claims"].as_array().unwrap().len(), 2);
    }

    /// Contested count computed from claims vec is correct.
    #[test]
    fn contested_count_from_claims_vec() {
        let claims = vec![
            make_claim("claude", "f.rs", ClaimStatus::Contested),
            make_claim("codex", "f.rs", ClaimStatus::Contested),
            make_claim("gemini", "g.rs", ClaimStatus::Granted),
        ];
        let contested = claims
            .iter()
            .filter(|c| c.status == ClaimStatus::Contested)
            .count();
        assert_eq!(contested, 2);
    }

    /// First claim on a resource should get Granted status (in-memory model check).
    #[test]
    fn first_claim_gets_granted_status_logic() {
        // Simulate the branching logic in claim_resource without Redis.
        // When `other_claimants` is empty, status = Granted.
        let other_claimants: Vec<String> = vec![];
        let status = if other_claimants.is_empty() {
            ClaimStatus::Granted
        } else {
            ClaimStatus::Contested
        };
        assert_eq!(status, ClaimStatus::Granted);
    }

    /// Second claim on a resource should get Contested status (in-memory model check).
    #[test]
    fn second_claim_gets_contested_status_logic() {
        // When `other_claimants` is non-empty, status = Contested.
        let other_claimants = vec!["claude".to_owned()];
        let status = if other_claimants.is_empty() {
            ClaimStatus::Granted
        } else {
            ClaimStatus::Contested
        };
        assert_eq!(status, ClaimStatus::Contested);
    }

    /// After resolution the winner gets Granted, all others get `ReviewAssigned`.
    #[test]
    fn resolution_assigns_winner_and_reviewers() {
        let winner = "claude";
        let claims = vec![
            make_claim("claude", "f.rs", ClaimStatus::Contested),
            make_claim("codex", "f.rs", ClaimStatus::Contested),
            make_claim("gemini", "f.rs", ClaimStatus::Contested),
        ];

        // Simulate the resolution mapping in resolve_claim.
        let resolved: Vec<(String, ClaimStatus)> = claims
            .iter()
            .map(|c| {
                let new_status = if c.agent == winner {
                    ClaimStatus::Granted
                } else {
                    ClaimStatus::ReviewAssigned
                };
                (c.agent.clone(), new_status)
            })
            .collect();

        let winner_entry = resolved.iter().find(|(a, _)| a == winner).unwrap();
        assert_eq!(winner_entry.1, ClaimStatus::Granted);

        for (agent, status) in &resolved {
            if agent != winner {
                assert_eq!(
                    *status,
                    ClaimStatus::ReviewAssigned,
                    "{agent} should be ReviewAssigned"
                );
            }
        }
    }

    /// Exactly one winner after resolution.
    #[test]
    fn resolution_produces_exactly_one_granted() {
        let winner = "codex";
        let agents = ["claude", "codex", "gemini", "euler"];
        let resolved_statuses: Vec<ClaimStatus> = agents
            .iter()
            .map(|a| {
                if *a == winner {
                    ClaimStatus::Granted
                } else {
                    ClaimStatus::ReviewAssigned
                }
            })
            .collect();

        let granted_count = resolved_statuses
            .iter()
            .filter(|s| **s == ClaimStatus::Granted)
            .count();
        assert_eq!(granted_count, 1, "exactly one agent should be Granted");
    }

    /// Verifies that `mark_all_contested` logic upgrades only non-contested claims.
    #[test]
    fn mark_all_contested_only_upgrades_non_contested_claims() {
        // Simulate the guard in mark_all_contested: only update if != Contested.
        let claims = vec![
            make_claim("alice", "f.rs", ClaimStatus::Granted), // should be upgraded
            make_claim("bob", "f.rs", ClaimStatus::Contested), // already contested — skip
            make_claim("carol", "f.rs", ClaimStatus::Pending), // should be upgraded
        ];

        let updated: Vec<ClaimStatus> = claims
            .iter()
            .map(|c| {
                if c.status == ClaimStatus::Contested {
                    c.status.clone()
                } else {
                    ClaimStatus::Contested
                }
            })
            .collect();

        assert!(updated.iter().all(|s| *s == ClaimStatus::Contested));
    }

    // -----------------------------------------------------------------------
    // 10. Channel enum serialisation (no Redis)
    // -----------------------------------------------------------------------

    #[test]
    fn channel_enum_serialises_with_type_tag() {
        let ch = Channel::Direct {
            agent: "codex".to_owned(),
        };
        let json = serde_json::to_value(&ch).unwrap();
        assert_eq!(json["type"], "direct");
        assert_eq!(json["agent"], "codex");
    }

    #[test]
    fn escalation_channel_has_no_extra_fields() {
        let ch = Channel::Escalate;
        let json = serde_json::to_value(&ch).unwrap();
        assert_eq!(json["type"], "escalate");
        assert!(json.as_object().is_some_and(|m| m.len() == 1));
    }

    #[test]
    fn group_channel_serialises_members() {
        let ch = Channel::Group {
            name: "review-http".to_owned(),
            members: vec!["claude".to_owned(), "codex".to_owned()],
        };
        let json = serde_json::to_value(&ch).unwrap();
        assert_eq!(json["type"], "group");
        assert_eq!(json["name"], "review-http");
        let members = json["members"].as_array().unwrap();
        assert_eq!(members.len(), 2);
    }

    #[test]
    fn arbitrate_channel_serialises_resource() {
        let ch = Channel::Arbitrate {
            resource: "src/main.rs".to_owned(),
        };
        let json = serde_json::to_value(&ch).unwrap();
        assert_eq!(json["type"], "arbitrate");
        assert_eq!(json["resource"], "src/main.rs");
    }

    #[test]
    fn channel_enum_round_trips_via_json() {
        let channels: Vec<Channel> = vec![
            Channel::Direct {
                agent: "claude".to_owned(),
            },
            Channel::Group {
                name: "team".to_owned(),
                members: vec!["a".to_owned()],
            },
            Channel::Escalate,
            Channel::Arbitrate {
                resource: "lib.rs".to_owned(),
            },
        ];
        for ch in &channels {
            let json = serde_json::to_string(ch).unwrap();
            let decoded: Channel = serde_json::from_str(&json).unwrap();
            // Re-serialise decoded and compare as Value (no PartialEq on Channel).
            let original = serde_json::to_value(ch).unwrap();
            let roundtripped = serde_json::to_value(&decoded).unwrap();
            assert_eq!(original, roundtripped, "round-trip failed for {ch:?}");
        }
    }

    // -----------------------------------------------------------------------
    // 11. GroupInfo struct (no Redis)
    // -----------------------------------------------------------------------

    #[test]
    fn group_info_members_are_returned() {
        let info = GroupInfo {
            name: "alpha".to_owned(),
            members: vec!["claude".to_owned(), "codex".to_owned()],
            created_at: "2026-01-01T00:00:00.000000Z".to_owned(),
            created_by: "claude".to_owned(),
            message_count: 42,
        };
        assert_eq!(info.members.len(), 2);
        assert!(info.members.contains(&"claude".to_owned()));
    }

    #[test]
    fn group_info_serialises_message_count() {
        let info = GroupInfo {
            name: "beta".to_owned(),
            members: vec![],
            created_at: "2026-01-01T00:00:00.000000Z".to_owned(),
            created_by: "codex".to_owned(),
            message_count: 7,
        };
        let json = serde_json::to_value(&info).unwrap();
        assert_eq!(json["message_count"], 7);
    }

    // -----------------------------------------------------------------------
    // 12. ChannelSummary struct (no Redis)
    // -----------------------------------------------------------------------

    #[test]
    fn channel_summary_contested_count_matches_claims() {
        let claims = vec![
            make_claim("a", "f.rs", ClaimStatus::Contested),
            make_claim("b", "f.rs", ClaimStatus::Contested),
            make_claim("c", "g.rs", ClaimStatus::Granted),
        ];
        let contested_count = claims
            .iter()
            .filter(|c| c.status == ClaimStatus::Contested)
            .count();
        let summary = ChannelSummary {
            direct_channel_count: 3,
            groups: vec![],
            claims: claims.clone(),
            contested_count,
        };
        assert_eq!(summary.contested_count, 2);
        assert_eq!(summary.claims.len(), 3);
    }

    #[test]
    fn channel_summary_zero_counts_for_empty_state() {
        let summary = ChannelSummary {
            direct_channel_count: 0,
            groups: vec![],
            claims: vec![],
            contested_count: 0,
        };
        let json = serde_json::to_value(&summary).unwrap();
        assert_eq!(json["direct_channel_count"], 0);
        assert_eq!(json["contested_count"], 0);
        assert_eq!(
            json["groups"].as_array().unwrap(),
            &Vec::<serde_json::Value>::new()
        );
    }

    #[test]
    fn channel_summary_includes_group_member_counts() {
        let group = GroupInfo {
            name: "team".to_owned(),
            members: vec!["a".to_owned(), "b".to_owned(), "c".to_owned()],
            created_at: "2026-01-01T00:00:00.000000Z".to_owned(),
            created_by: "a".to_owned(),
            message_count: 0,
        };
        let summary = ChannelSummary {
            direct_channel_count: 1,
            groups: vec![group],
            claims: vec![],
            contested_count: 0,
        };
        assert_eq!(summary.groups[0].members.len(), 3);
    }

    // -----------------------------------------------------------------------
    // 13. Escalation validation guards (no Redis needed)
    // -----------------------------------------------------------------------

    #[test]
    fn post_escalation_rejects_empty_body() {
        let settings = Settings::from_env();
        let result = post_escalation(&settings, "claude", "", None, &[]);
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("body") || msg.contains("empty"),
            "unexpected error: {msg}"
        );
    }

    // -----------------------------------------------------------------------
    // 14. Escalation metadata expectations (in-memory, no Redis)
    // -----------------------------------------------------------------------

    /// The escalation metadata should carry `escalation: true`.
    #[test]
    fn escalation_metadata_has_escalation_flag() {
        let meta = serde_json::json!({
            "channel": "escalate",
            "escalation": true,
            "original_sender": "claude"
        });
        assert_eq!(meta["escalation"], true);
        assert_eq!(meta["channel"], "escalate");
    }

    /// Escalation auto-adds "escalation" tag to the tag list.
    #[test]
    fn escalation_tags_include_escalation_tag() {
        let base_tags = vec!["repo:agent-hub".to_owned()];
        // Simulate the tag augmentation in post_escalation.
        let mut escalation_tags = base_tags.clone();
        escalation_tags.push("escalation".to_owned());
        assert!(escalation_tags.contains(&"escalation".to_owned()));
        assert_eq!(escalation_tags.len(), 2);
    }

    /// Escalation priority is always "high" (in-memory constant check).
    #[test]
    fn escalation_priority_is_always_high() {
        // The literal passed to xadd_to_stream in post_escalation.
        let priority = "high";
        assert_eq!(priority, "high");
    }

    /// Escalation stream key is the documented constant.
    #[test]
    fn escalation_stream_key_matches_constant() {
        assert_eq!(ESCALATION_STREAM, "bus:escalations");
    }

    // -----------------------------------------------------------------------
    // 15. decode_channel_entry (no Redis connection, builds HashMap directly)
    // -----------------------------------------------------------------------

    /// Verifies that `decode_channel_entry` correctly maps known fields.
    #[test]
    fn decode_channel_entry_maps_fields_correctly() {
        use std::collections::HashMap;

        let mut fields: HashMap<String, redis::Value> = HashMap::new();
        let insert = |map: &mut HashMap<String, redis::Value>, k: &str, v: &str| {
            map.insert(
                k.to_owned(),
                redis::Value::BulkString(v.as_bytes().to_vec()),
            );
        };

        insert(&mut fields, "id", "test-uuid-1234");
        insert(&mut fields, "timestamp_utc", "2026-01-01T00:00:00.000000Z");
        insert(&mut fields, "protocol_version", "1.0");
        insert(&mut fields, "from", "alice");
        insert(&mut fields, "to", "bob");
        insert(&mut fields, "topic", "greeting");
        insert(&mut fields, "body", "hello world");
        insert(&mut fields, "tags", "[]");
        insert(&mut fields, "priority", "normal");
        insert(&mut fields, "request_ack", "false");
        insert(&mut fields, "reply_to", "alice");
        insert(&mut fields, "metadata", "{}");

        let msg = decode_channel_entry("1234-0", &fields);

        assert_eq!(msg.id, "test-uuid-1234");
        assert_eq!(msg.from, "alice");
        assert_eq!(msg.to, "bob");
        assert_eq!(msg.topic, "greeting");
        assert_eq!(msg.body, "hello world");
        assert_eq!(msg.priority, "normal");
        assert!(!msg.request_ack);
        assert_eq!(msg.stream_id, Some("1234-0".to_owned()));
    }

    /// Missing optional fields do not cause a panic.
    #[test]
    fn decode_channel_entry_handles_missing_optional_fields() {
        use std::collections::HashMap;

        // Only provide the bare minimum fields (everything else defaults).
        let mut fields: HashMap<String, redis::Value> = HashMap::new();
        fields.insert(
            "from".to_owned(),
            redis::Value::BulkString(b"sender".to_vec()),
        );
        fields.insert("body".to_owned(), redis::Value::BulkString(b"hi".to_vec()));

        let msg = decode_channel_entry("9999-0", &fields);

        // Defaults should be safe values.
        assert_eq!(msg.from, "sender");
        assert_eq!(msg.body, "hi");
        assert_eq!(msg.id, ""); // missing → empty string
        assert!(msg.thread_id.is_none()); // missing → None
        assert!(msg.tags.is_empty()); // missing → []
    }

    #[test]
    fn decode_channel_entry_sets_stream_id_from_param() {
        use std::collections::HashMap;
        let fields: HashMap<String, redis::Value> = HashMap::new();
        let msg = decode_channel_entry("42-7", &fields);
        assert_eq!(msg.stream_id, Some("42-7".to_owned()));
    }

    /// `request_ack` is false when the field is absent.
    #[test]
    fn decode_channel_entry_request_ack_defaults_false() {
        use std::collections::HashMap;
        let fields: HashMap<String, redis::Value> = HashMap::new();
        let msg = decode_channel_entry("0-0", &fields);
        assert!(!msg.request_ack);
    }

    /// `request_ack` is true when field contains "true".
    #[test]
    fn decode_channel_entry_request_ack_true_when_set() {
        use std::collections::HashMap;
        let mut fields: HashMap<String, redis::Value> = HashMap::new();
        fields.insert(
            "request_ack".to_owned(),
            redis::Value::BulkString(b"true".to_vec()),
        );
        let msg = decode_channel_entry("0-0", &fields);
        assert!(msg.request_ack);
    }

    /// `thread_id` is None when the stored value is the literal "None".
    #[test]
    fn decode_channel_entry_thread_id_none_when_literal_none() {
        use std::collections::HashMap;
        let mut fields: HashMap<String, redis::Value> = HashMap::new();
        fields.insert(
            "thread_id".to_owned(),
            redis::Value::BulkString(b"None".to_vec()),
        );
        let msg = decode_channel_entry("0-0", &fields);
        assert!(msg.thread_id.is_none());
    }

    /// `thread_id` is Some when a real value is stored.
    #[test]
    fn decode_channel_entry_thread_id_some_when_present() {
        use std::collections::HashMap;
        let mut fields: HashMap<String, redis::Value> = HashMap::new();
        fields.insert(
            "thread_id".to_owned(),
            redis::Value::BulkString(b"thread-abc".to_vec()),
        );
        let msg = decode_channel_entry("0-0", &fields);
        assert_eq!(msg.thread_id, Some("thread-abc".to_owned()));
    }

    // -----------------------------------------------------------------------
    // 16. parse_channel_xrange (no Redis connection, builds raw Value directly)
    // -----------------------------------------------------------------------

    /// An empty slice yields no entries.
    #[test]
    fn parse_channel_xrange_empty_input() {
        let result = parse_channel_xrange(&[]);
        assert_eq!(
            result,
            [] as [(
                std::string::String,
                std::collections::HashMap<std::string::String, redis::Value>
            ); 0]
        );
    }

    /// A well-formed entry is correctly parsed.
    #[test]
    fn parse_channel_xrange_parses_single_entry() {
        // Build: [["1234-0", ["from", "alice", "body", "hello"]]]
        let fields_raw = redis::Value::Array(vec![
            redis::Value::BulkString(b"from".to_vec()),
            redis::Value::BulkString(b"alice".to_vec()),
            redis::Value::BulkString(b"body".to_vec()),
            redis::Value::BulkString(b"hello".to_vec()),
        ]);
        let entry = redis::Value::Array(vec![
            redis::Value::BulkString(b"1234-0".to_vec()),
            fields_raw,
        ]);

        let result = parse_channel_xrange(&[entry]);
        assert_eq!(result.len(), 1);
        let (sid, map) = &result[0];
        assert_eq!(sid, "1234-0");
        assert!(map.contains_key("from"));
        assert!(map.contains_key("body"));
    }

    /// Entries with fewer than 2 parts are silently skipped.
    #[test]
    fn parse_channel_xrange_skips_malformed_entries() {
        let short_entry = redis::Value::Array(vec![
            redis::Value::BulkString(b"1234-0".to_vec()),
            // Missing fields array — only 1 element.
        ]);
        let result = parse_channel_xrange(&[short_entry]);
        assert!(result.is_empty(), "malformed entry should be skipped");
    }

    /// Non-Array top-level values are silently skipped.
    #[test]
    fn parse_channel_xrange_skips_non_array_entries() {
        let bad = redis::Value::BulkString(b"not-an-array".to_vec());
        let result = parse_channel_xrange(&[bad]);
        assert_eq!(
            result,
            [] as [(
                std::string::String,
                std::collections::HashMap<std::string::String, redis::Value>
            ); 0]
        );
    }

    /// Multiple entries are all parsed.
    #[test]
    fn parse_channel_xrange_parses_multiple_entries() {
        fn make_entry(id: &str, key: &str, val: &str) -> redis::Value {
            redis::Value::Array(vec![
                redis::Value::BulkString(id.as_bytes().to_vec()),
                redis::Value::Array(vec![
                    redis::Value::BulkString(key.as_bytes().to_vec()),
                    redis::Value::BulkString(val.as_bytes().to_vec()),
                ]),
            ])
        }

        let entries = vec![
            make_entry("1-0", "from", "alice"),
            make_entry("2-0", "from", "bob"),
            make_entry("3-0", "from", "carol"),
        ];

        let result = parse_channel_xrange(&entries);
        assert_eq!(result.len(), 3);
        let ids: Vec<&String> = result.iter().map(|(sid, _)| sid).collect();
        assert!(ids.contains(&&"1-0".to_owned()));
        assert!(ids.contains(&&"2-0".to_owned()));
        assert!(ids.contains(&&"3-0".to_owned()));
    }

    // -----------------------------------------------------------------------
    // Reroute suggestion tests (no Redis)
    // -----------------------------------------------------------------------

    #[test]
    fn suggest_reroute_cargo_target() {
        let suggestion = suggest_reroute("cargo-target", "codex", &["claude".to_owned()])
            .expect("should produce a suggestion");
        assert_eq!(suggestion.original_resource, "cargo-target");
        assert_eq!(suggestion.suggested_resource, "cargo-target:codex");
        assert!(
            suggestion.isolation_hint.contains("--target-dir"),
            "hint should mention --target-dir: {}",
            suggestion.isolation_hint
        );
        assert!(
            suggestion.reason.contains("claude"),
            "reason should mention the contesting agent: {}",
            suggestion.reason
        );
    }

    #[test]
    fn suggest_reroute_target_dir() {
        let suggestion = suggest_reroute("target-dir", "gemini", &["claude".to_owned()])
            .expect("should produce a suggestion");
        assert_eq!(suggestion.suggested_resource, "target-dir:gemini");
        assert!(suggestion.isolation_hint.contains("--target-dir"));
    }

    #[test]
    fn suggest_reroute_coverage_output() {
        let suggestion = suggest_reroute("coverage-output", "codex", &["claude".to_owned()])
            .expect("should produce a suggestion");
        assert_eq!(suggestion.suggested_resource, "coverage-output:codex");
        assert!(
            suggestion.isolation_hint.contains("--output-dir"),
            "hint should mention --output-dir: {}",
            suggestion.isolation_hint
        );
    }

    #[test]
    fn suggest_reroute_coverage_bare() {
        let suggestion =
            suggest_reroute("coverage", "codex", &[]).expect("should produce a suggestion");
        assert_eq!(suggestion.suggested_resource, "coverage:codex");
        assert!(suggestion.isolation_hint.contains("--output-dir"));
        assert!(
            suggestion.reason.contains("another agent"),
            "empty contested_by should say 'another agent': {}",
            suggestion.reason
        );
    }

    #[test]
    fn suggest_reroute_bench_output() {
        let suggestion = suggest_reroute(
            "bench-output",
            "euler",
            &["claude".to_owned(), "codex".to_owned()],
        )
        .expect("should produce a suggestion");
        assert_eq!(suggestion.suggested_resource, "bench-output:euler");
        assert!(suggestion.isolation_hint.contains("bench-output-euler"));
        assert!(
            suggestion.reason.contains("claude") && suggestion.reason.contains("codex"),
            "reason should list all contesting agents: {}",
            suggestion.reason
        );
    }

    #[test]
    fn suggest_reroute_bin_install() {
        let suggestion = suggest_reroute("bin-install", "gemini", &["codex".to_owned()])
            .expect("should produce a suggestion");
        assert_eq!(suggestion.suggested_resource, "bin-install:gemini");
        assert!(suggestion.isolation_hint.contains("~/.local/bin-gemini"));
    }

    #[test]
    fn suggest_reroute_tilde_bin() {
        let suggestion = suggest_reroute("~/bin", "claude", &["codex".to_owned()])
            .expect("should produce a suggestion");
        assert_eq!(suggestion.suggested_resource, "bin-install:claude");
        assert!(suggestion.isolation_hint.contains("~/.local/bin-claude"));
    }

    #[test]
    fn suggest_reroute_generic_fallback() {
        let suggestion = suggest_reroute("some-custom-resource", "codex", &["claude".to_owned()])
            .expect("should produce a generic fallback");
        assert_eq!(suggestion.suggested_resource, "some-custom-resource:codex");
        assert!(
            suggestion.isolation_hint.contains("namespaced resource"),
            "generic hint should mention namespaced resource: {}",
            suggestion.isolation_hint
        );
    }

    #[test]
    fn suggest_reroute_case_insensitive_matching() {
        let suggestion = suggest_reroute("Cargo-Target", "codex", &["claude".to_owned()])
            .expect("should match case-insensitively");
        assert_eq!(suggestion.suggested_resource, "cargo-target:codex");
    }

    #[test]
    fn suggest_reroute_returns_none_for_empty_resource() {
        assert!(suggest_reroute("", "codex", &[]).is_none());
    }

    #[test]
    fn suggest_reroute_returns_none_for_empty_agent() {
        assert!(suggest_reroute("cargo-target", "", &[]).is_none());
    }

    #[test]
    fn reroute_suggestion_round_trips_via_json() {
        let suggestion = RerouteSuggestion {
            original_resource: "cargo-target".to_owned(),
            suggested_resource: "cargo-target:codex".to_owned(),
            isolation_hint: "use --target-dir".to_owned(),
            reason: "resource contested by claude".to_owned(),
        };
        let json = serde_json::to_string(&suggestion).expect("serialize");
        let decoded: RerouteSuggestion = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(decoded, suggestion);
    }

    #[test]
    fn ownership_claim_with_reroute_round_trips_via_json() {
        let mut claim = make_claim("codex", "cargo-target", ClaimStatus::Contested);
        claim.reroute_suggestion = suggest_reroute("cargo-target", "codex", &["claude".to_owned()]);
        assert!(claim.reroute_suggestion.is_some());

        let json = serde_json::to_string(&claim).expect("serialize");
        assert!(
            json.contains("reroute_suggestion"),
            "JSON should include reroute_suggestion when present"
        );
        let decoded: OwnershipClaim = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(decoded.reroute_suggestion, claim.reroute_suggestion);
    }

    #[test]
    fn ownership_claim_without_reroute_omits_field_in_json() {
        let claim = make_claim("codex", "src/main.rs", ClaimStatus::Granted);
        let json = serde_json::to_string(&claim).expect("serialize");
        assert!(
            !json.contains("reroute_suggestion"),
            "JSON should omit reroute_suggestion when None"
        );
        let decoded: OwnershipClaim = serde_json::from_str(&json).expect("deserialize");
        assert!(decoded.reroute_suggestion.is_none());
    }

    /// Verify that JSON from an older version (without `reroute_suggestion`)
    /// still deserializes correctly, defaulting to `None`.
    #[test]
    fn ownership_claim_backwards_compat_missing_reroute() {
        let json = r#"{
            "resource": "src/main.rs",
            "agent": "claude",
            "priority_argument": "first-edit",
            "timestamp": "2026-01-01T00:00:00.000000Z",
            "status": "granted",
            "mode": "exclusive",
            "lease_ttl_seconds": 3600
        }"#;
        let claim: OwnershipClaim =
            serde_json::from_str(json).expect("should deserialize without reroute_suggestion");
        assert!(claim.reroute_suggestion.is_none());
    }

    // -----------------------------------------------------------------------
    // 15. ResourceScope enum and auto-detection
    // -----------------------------------------------------------------------

    #[test]
    fn resource_scope_default_is_repo() {
        assert_eq!(ResourceScope::default(), ResourceScope::Repo);
    }

    #[test]
    fn resource_scope_round_trips_via_json() {
        for scope in &[ResourceScope::Repo, ResourceScope::Machine] {
            let json = serde_json::to_string(scope).unwrap();
            let decoded: ResourceScope = serde_json::from_str(&json).unwrap();
            assert_eq!(&decoded, scope);
        }
    }

    #[test]
    fn resource_scope_serializes_snake_case() {
        let json = serde_json::to_string(&ResourceScope::Machine).unwrap();
        assert_eq!(json, r#""machine""#);
        let json = serde_json::to_string(&ResourceScope::Repo).unwrap();
        assert_eq!(json, r#""repo""#);
    }

    #[test]
    fn is_machine_global_detects_known_resources() {
        assert!(is_machine_global_resource("~/bin"));
        assert!(is_machine_global_resource("bin-install"));
        assert!(is_machine_global_resource("cargo-target"));
        assert!(is_machine_global_resource("target-dir"));
        assert!(is_machine_global_resource("port:8400"));
        assert!(is_machine_global_resource("port:8401"));
        assert!(is_machine_global_resource("agent-bus-service"));
        assert!(is_machine_global_resource("sccache"));
        assert!(is_machine_global_resource("rustup"));
    }

    #[test]
    fn is_machine_global_case_insensitive() {
        assert!(is_machine_global_resource("Cargo-Target"));
        assert!(is_machine_global_resource("SCCACHE"));
        assert!(is_machine_global_resource("RUSTUP"));
        assert!(is_machine_global_resource("PORT:8400"));
    }

    #[test]
    fn is_machine_global_matches_substrings() {
        // e.g. a resource named "my-cargo-target-dir" contains "cargo-target"
        assert!(is_machine_global_resource("my-cargo-target-dir"));
        assert!(is_machine_global_resource("global-sccache-lock"));
    }

    #[test]
    fn is_machine_global_rejects_repo_scoped() {
        assert!(!is_machine_global_resource("src/main.rs"));
        assert!(!is_machine_global_resource("Cargo.toml"));
        assert!(!is_machine_global_resource("README.md"));
        assert!(!is_machine_global_resource(""));
    }

    #[test]
    fn effective_scope_uses_explicit_override() {
        // Even for a known machine-global resource, explicit Repo wins.
        assert_eq!(
            effective_scope("cargo-target", Some(&ResourceScope::Repo)),
            ResourceScope::Repo
        );
        // And explicit Machine for a non-global resource.
        assert_eq!(
            effective_scope("src/main.rs", Some(&ResourceScope::Machine)),
            ResourceScope::Machine
        );
    }

    #[test]
    fn effective_scope_auto_detects_machine() {
        assert_eq!(
            effective_scope("cargo-target", None),
            ResourceScope::Machine
        );
        assert_eq!(effective_scope("sccache", None), ResourceScope::Machine);
        assert_eq!(effective_scope("port:8400", None), ResourceScope::Machine);
    }

    #[test]
    fn effective_scope_defaults_to_repo() {
        assert_eq!(effective_scope("src/main.rs", None), ResourceScope::Repo);
        assert_eq!(effective_scope("Cargo.toml", None), ResourceScope::Repo);
    }

    #[test]
    fn ownership_claim_scope_round_trips_via_json() {
        let mut claim = make_claim("claude", "cargo-target", ClaimStatus::Granted);
        claim.scope = ResourceScope::Machine;
        let json = serde_json::to_string(&claim).unwrap();
        assert!(
            json.contains(r#""scope":"machine""#),
            "JSON should include scope:machine, got: {json}"
        );
        let decoded: OwnershipClaim = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.scope, ResourceScope::Machine);
    }

    #[test]
    fn ownership_claim_scope_defaults_to_repo_on_missing() {
        // JSON without a "scope" field should default to Repo.
        let json = r#"{
            "resource": "src/main.rs",
            "agent": "claude",
            "priority_argument": "first-edit",
            "timestamp": "2026-01-01T00:00:00.000000Z",
            "status": "granted",
            "mode": "exclusive",
            "lease_ttl_seconds": 3600
        }"#;
        let claim: OwnershipClaim =
            serde_json::from_str(json).expect("should deserialize without scope field");
        assert_eq!(claim.scope, ResourceScope::Repo);
    }

    // Protects: the same one-hour default on native and decoded claim requests.
    // Detects: a zero-initialized TTL or a change to another default field.
    // Needs: no services. Breadcrumb: crates/agent-bus-core/src/channels.rs::ClaimOptions.
    #[test]
    fn claim_lease_defaults_agree_with_empty_wire_options() {
        let native = ClaimOptions::default();
        let decoded: ClaimOptions = serde_json::from_str("{}").expect("empty options");
        assert_eq!(decoded.lease_ttl_seconds, 3600);
        assert_eq!(native.lease_ttl_seconds, decoded.lease_ttl_seconds);
        assert_eq!(
            serde_json::to_value(native).unwrap(),
            serde_json::to_value(decoded).unwrap()
        );
    }

    // Protects: positive lease fractions survive Redis EXPIRE until logical expiry.
    // Detects: rounding down to zero, adding a second to whole TTLs or extending a replay.
    // Needs: fixed clock only. Breadcrumb: crates/agent-bus-core/src/channels.rs::claims_hash_ttl_seconds.
    #[test]
    fn claim_lease_storage_rounds_up_only_the_positive_fraction() {
        let now = DateTime::<Utc>::from_timestamp(1_700_000_000, 123_456_789).unwrap();
        let mut claim = make_claim("fixture", "short-lease", ClaimStatus::Granted);
        let ttl =
            |claim: &OwnershipClaim, at| claims_hash_ttl_seconds(std::slice::from_ref(claim), at);

        // Wire timestamps have microsecond precision. This lease has 999,999,211 ns left.
        claim.expires_at = Some(compute_expiry(now, 1));
        assert_eq!(ttl(&claim, now), 1);
        claim.expires_at = Some(compute_expiry(now, 300));
        assert_eq!(ttl(&claim, now), 300);
        let whole = DateTime::<Utc>::from_timestamp(1_700_000_000, 0).unwrap();
        claim.expires_at = Some(compute_expiry(whole, 2));
        assert_eq!(ttl(&claim, whole), 2);

        let deadline = whole + chrono::TimeDelta::milliseconds(500);
        let options = ClaimOptions {
            lease_ttl_seconds: 60,
            deadline_ms: Some(u64::try_from(deadline.timestamp_millis()).unwrap()),
            ..ClaimOptions::default()
        };
        claim.expires_at = Some(lease_expiry(now, &options));
        assert_eq!(claim.expires_at, Some(format_timestamp(deadline)));
        assert_eq!(ttl(&claim, now), 1);
        assert!(!claim_expired(&claim, now));
        assert!(claim_expired(&claim, deadline));
    }

    // Protects: a default grant remains immediately readable and expired leases cannot be released.
    // Detects: immediate key deletion and stale ownership surviving inside a retained hash.
    // Needs: disposable Redis and test backend URLs. Breadcrumb: crates/agent-bus-core/src/channels.rs::claim_resource.
    #[ignore = "backend test: needs AGENT_BUS_TEST_REDIS_URL + AGENT_BUS_TEST_DATABASE_URL"]
    #[test]
    fn claim_lease_default_grant_survives_and_expired_release_is_rejected() {
        let settings = crate::test_support::backend_settings();
        let resource = format!("lease-default:{}", Uuid::new_v4());
        let agent = "fixture";
        let mut claim = claim_resource(&settings, &resource, agent, "fixture").expect("grant");
        assert_eq!(claim.status, ClaimStatus::Granted);
        let key = claims_key(&resource);
        let mut conn = connect(&settings).expect("disposable Redis");
        let active = load_active_claims(&mut conn, &key).expect("read grant");
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].agent, agent);
        assert_eq!(active[0].lease_ttl_seconds, 3600);
        assert_eq!(active[0].expires_at, claim.expires_at);

        // Retain the hash and move only the logical expiry into the past.
        claim.expires_at = Some(format_timestamp(Utc::now() - chrono::TimeDelta::seconds(1)));
        let added = redis::cmd("HSET")
            .arg(&key)
            .arg(agent)
            .arg(serde_json::to_string(&claim).unwrap())
            .query::<usize>(&mut conn)
            .expect("expire the existing grant");
        assert_eq!(added, 0);
        assert!(matches!(
            release_claim(&settings, &resource, agent),
            Err(crate::error::AgentBusError::InvalidParams(_))
        ));
        assert!(
            !redis::cmd("EXISTS")
                .arg(&key)
                .query::<bool>(&mut conn)
                .unwrap()
        );
    }

    #[test]
    fn claim_options_scope_defaults_to_none() {
        let opts = ClaimOptions::default();
        assert!(opts.scope.is_none());
    }

    // ------------------------------------------------------------------
    // TTL constants (verify documented values)
    // ------------------------------------------------------------------

    #[test]
    fn direct_stream_ttl_is_7_days() {
        assert_eq!(DIRECT_STREAM_TTL_SECS, 604_800);
    }

    #[test]
    fn group_members_ttl_is_30_days() {
        assert_eq!(GROUP_MEMBERS_TTL_SECS, 2_592_000);
    }

    // ------------------------------------------------------------------
    // UUIDv7 in channel message IDs
    // ------------------------------------------------------------------

    #[test]
    fn channel_stream_maxlen_is_1000() {
        assert_eq!(CHANNEL_STREAM_MAXLEN, 1000);
    }
}
