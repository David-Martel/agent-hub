//! Axum HTTP REST server mirroring MCP tool operations.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result};
use axum::{
    Json, Router,
    extract::DefaultBodyLimit,
    extract::rejection::JsonRejection,
    extract::{Path, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::Next,
    response::IntoResponse,
    response::Response,
    response::sse::{Event, Sse},
    routing::{get, post, put},
};
use axum_extra::extract::Query as ReadQuery;
use serde::Deserialize;
use tokio::sync::{Notify, RwLock};
use tokio_stream::wrappers::ReceiverStream;

pub const DEFAULT_PORT: u16 = 8400;

use agent_bus_core::mcp_dispatch::{McpToolDispatch, tool_definitions};
use agent_bus_core::models::MAX_HISTORY_MINUTES;
#[cfg(test)]
use agent_bus_core::ops::admin::ServerMode;
use agent_bus_core::ops::admin::{
    ServerControlStatus, ServiceAction, ServiceActionRequest, apply_service_action,
    health as ops_health, list_pending_acks as ops_list_pending_acks,
    list_presence as ops_list_presence, parse_service_action,
};
use agent_bus_core::ops::channel::{
    CreateGroupRequest, EscalateRequest, PostDirectRequest, PostGroupRequest, ReadDirectRequest,
    ReadGroupRequest, channel_summary as ops_channel_summary, create_group as ops_create_group,
    list_groups as ops_list_groups, post_direct as ops_post_direct,
    post_escalation as ops_post_escalation, post_group as ops_post_group,
    read_direct as ops_read_direct, read_group as ops_read_group,
};
use agent_bus_core::ops::claim::{
    ClaimResourceRequest, ListClaimsRequest, ReleaseClaimRequest, RenewClaimRequest,
    ResolveClaimRequest, claim_resource as ops_claim_resource,
    get_arbitration_state as ops_get_arbitration_state, list_claims as ops_list_claims,
    parse_resource_scope, release_claim as ops_release_claim, renew_claim as ops_renew_claim,
    resolve_claim as ops_resolve_claim,
};
use agent_bus_core::ops::inbox::{
    CompactContextRequest, CompactThreadRequest, SummarizeSessionRequest, SummarizeThreadRequest,
    compact_context as ops_compact_context, compact_thread as ops_compact_thread,
    orchestrator_summary as ops_orchestrator_summary, summarize_session as ops_summarize_session,
    summarize_thread as ops_summarize_thread,
};
use agent_bus_core::ops::task::{
    PushTaskCardRequest, peek_task_cards as ops_peek_task_cards,
    pull_task_card as ops_pull_task_card, push_task_card as ops_push_task_card,
    task_queue_length as ops_task_queue_length,
};
use agent_bus_core::ops::{
    AckMessageRequest, MessageFilters, PostMessageRequest, PresenceRequest, ReadMessagesRequest,
    ValidatedBatchItem, ValidatedSendRequest, knock_metadata, list_messages_live, post_ack,
    post_message, set_presence, validated_batch_send, validated_post_message,
};
use agent_bus_core::output::{
    excerpt_body, format_health_toon, format_message_toon, format_presence_toon,
};
use agent_bus_core::redis_bus::{
    RedisPool, SseSubscriberCount, bus_list_messages_from_redis, list_notifications,
    list_notifications_since_id, list_resource_events as redis_list_resource_events,
};
use agent_bus_core::settings::{Settings, loopback_url_candidates};
use agent_bus_core::validation::validate_priority;

/// Per-agent live SSE subscriber channels.
///
/// The outer `Arc<RwLock<...>>` makes the map cheap to clone into every
/// handler.  The inner `Vec` holds one sender per active SSE connection for
/// that agent.  Disconnected senders are removed lazily when a send fails.
type AgentConnections = Arc<
    RwLock<
        HashMap<String, Vec<tokio::sync::mpsc::Sender<Result<Event, std::convert::Infallible>>>>,
    >,
>;
type ControlStatusState = Arc<RwLock<ServerControlStatus>>;

struct SseCountGuard(Arc<SseSubscriberCount>);

impl Drop for SseCountGuard {
    fn drop(&mut self) {
        self.0.dec();
    }
}

// Bound idle I/O by the existing one-second reconnect cadence. This is a
// cancellation poll, not an event delay: ready Redis messages are read at once.
const PUBSUB_IO_TIMEOUT: Duration = Duration::from_secs(1);
const PUBSUB_RETRY_DELAY: Duration = Duration::from_secs(1);

struct PubSubControl {
    stopped: Mutex<bool>,
    retry_wakeup: Condvar,
    signal: tokio::sync::watch::Sender<bool>,
}

impl Default for PubSubControl {
    fn default() -> Self {
        Self {
            stopped: Mutex::new(false),
            retry_wakeup: Condvar::new(),
            signal: tokio::sync::watch::channel(false).0,
        }
    }
}

impl PubSubControl {
    fn is_stopped(&self) -> bool {
        *self.signal.borrow()
    }

    fn stop(&self) {
        let mut stopped = self
            .stopped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *stopped = true;
        self.signal.send_replace(true);
        self.retry_wakeup.notify_all();
    }

    fn wait_for_retry(&self) {
        self.wait_for_retry_ready(|| {});
    }

    fn wait_for_retry_ready(&self, ready: impl FnOnce()) {
        let stopped = self
            .stopped
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // The private callback runs under the same mutex, letting tests prove
        // stop occurs after wait entry, without scheduler-dependent sleeps.
        ready();
        let _guard = self
            .retry_wakeup
            .wait_timeout_while(stopped, PUBSUB_RETRY_DELAY, |stopped| !*stopped);
    }
}

#[derive(Default)]
struct PubSubWorkers {
    control: Arc<PubSubControl>,
    tasks: Mutex<tokio::task::JoinSet<()>>,
}

impl Drop for PubSubWorkers {
    fn drop(&mut self) {
        // Unwinding or cancelling the server future cannot await; still release
        // any started blocking work instead of relying on JoinSet::abort.
        self.control.stop();
    }
}

impl PubSubWorkers {
    fn spawn(&self, worker: impl FnOnce(Arc<PubSubControl>) + Send + 'static) {
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Reap disconnected clients instead of retaining one entry per request.
        while let Some(result) = tasks.try_join_next() {
            if let Err(error) = result {
                tracing::error!(%error, "Pub/Sub worker failed");
            }
        }
        if !self.control.is_stopped() {
            let control = Arc::clone(&self.control);
            tasks.spawn_blocking(move || worker(control));
        }
    }

    async fn shutdown(&self) -> Result<()> {
        self.control.stop();
        // Stop is persistent; a racing handler cannot register another worker.
        let mut tasks = std::mem::take(
            &mut *self
                .tasks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        let mut failure = None;
        while let Some(result) = tasks.join_next().await {
            if let Err(error) = result {
                failure = Some(error);
            }
        }
        if let Some(error) = failure {
            return Err(error).context("Pub/Sub worker failed during shutdown");
        }
        Ok(())
    }
}

async fn send_pubsub_event(
    tx: &tokio::sync::mpsc::Sender<Result<Event, std::convert::Infallible>>,
    cancelled: &mut tokio::sync::watch::Receiver<bool>,
    event: Event,
) -> bool {
    if *cancelled.borrow() {
        return false;
    }
    tokio::select! {
        biased;
        _ = cancelled.changed() => false,
        result = tx.send(Ok(event)) => result.is_ok(),
    }
}

fn open_pubsub_connection(redis_url: &str, control: &PubSubControl) -> Option<redis::Connection> {
    for candidate in loopback_url_candidates(redis_url) {
        if control.is_stopped() {
            return None;
        }
        if let Ok(client) = redis::Client::open(candidate.as_str())
            && let Ok(conn) = client.get_connection_with_timeout(PUBSUB_IO_TIMEOUT)
            && conn.set_read_timeout(Some(PUBSUB_IO_TIMEOUT)).is_ok()
            && conn.set_write_timeout(Some(PUBSUB_IO_TIMEOUT)).is_ok()
        {
            return Some(conn);
        }
    }
    None
}

/// The host the listener actually binds for a configured `server_host`.
///
/// `localhost` binds `127.0.0.1` explicitly. Binding the name itself takes the
/// resolver's FIRST address, and where `localhost` resolves to `::1` first
/// (Windows, many containers) the server listened on IPv6 only, so every
/// client dialing `127.0.0.1` was refused. Clients dialing `localhost` still
/// connect: HTTP clients try each resolved address in turn. Any other value
/// (an IP literal, `::1`, `0.0.0.0`, a hostname) is bound as given.
fn effective_bind_host(host: &str) -> &str {
    let host = host.trim();
    if host.eq_ignore_ascii_case("localhost") {
        "127.0.0.1"
    } else {
        host
    }
}

fn format_socket_addr(host: &str, port: u16) -> String {
    let host = host.trim();
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// Shared state injected into every axum handler.
///
/// `AppState` is cheap to clone — `settings` is behind an `Arc` and `redis`
/// wraps an r2d2 pool whose `inner` field is `Arc`-backed.
///
/// `agent_connections` carries the live agent-specific SSE subscriber map so
/// that `POST /messages` can push directly to connected agents without them
/// having to poll.
///
/// `sse_subscriber_count` tracks active `GET /events` (Redis pub/sub) clients.
/// When it is zero, `bus_post_message` skips the Redis `PUBLISH` entirely,
/// saving ~3 µs per message.
#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) settings: Arc<Settings>,
    pub(crate) redis: RedisPool,
    /// Live SSE connections keyed by agent ID.
    pub(crate) agent_connections: AgentConnections,
    /// Count of active `GET /events` (Redis pub/sub SSE) clients.
    pub(crate) sse_subscriber_count: Arc<SseSubscriberCount>,
    /// Live server maintenance / shutdown state.
    pub(crate) control_status: ControlStatusState,
    /// Cooperative graceful-shutdown trigger for HTTP service maintenance.
    pub(crate) shutdown_signal: Arc<Notify>,
    /// Owned blocking subscriptions, cooperatively stopped and joined before runtime drop.
    pubsub_workers: Arc<PubSubWorkers>,
    /// Cloud sync status (agent-hub#79); `None` unless sync is configured, in
    /// which case `/health` is exactly what it was before sync existed.
    pub(crate) cloud_sync: crate::cloud_sync::SharedStatus,
}

/// Shared bearer authentication is mandatory on replay, even for an otherwise
/// historical local-only unauthenticated server. It proves hub access only.
async fn http_replay_handler(
    State(state): State<AppState>,
    body: Result<Json<agent_bus_core::outbox_hub::ReplayEnvelope>, JsonRejection>,
) -> Result<Json<agent_bus_core::outbox::ReplayResponse>, (StatusCode, Json<serde_json::Value>)> {
    ensure_writes_allowed(&state, "durable replay").await?;
    if state
        .settings
        .auth_token
        .as_ref()
        .is_none_or(String::is_empty)
    {
        return Err((
            StatusCode::FORBIDDEN,
            Json(serde_json::json!({"error":"authenticated replay unavailable"})),
        ));
    }
    let Json(envelope) = body.map_err(|_sanitized| {
        (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"error":"invalid replay envelope"})),
        )
    })?;
    let result = tokio::task::spawn_blocking(move || {
        let mut connection = state
            .redis
            .get_connection()
            .map_err(|_sanitized| agent_bus_core::outbox_hub::ReplayHubError::Unavailable)?;
        agent_bus_core::outbox_hub::accept(
            &mut connection,
            &state.settings,
            &envelope,
            state.sse_subscriber_count.any(),
        )
    })
    .await
    .map_err(|_sanitized| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error":"replay temporarily unavailable"})),
        )
    })?;
    result.map(Json).map_err(|error| {
        use agent_bus_core::outbox_hub::ReplayHubError;
        let status = match error {
            ReplayHubError::Invalid | ReplayHubError::Representation => StatusCode::BAD_REQUEST,
            ReplayHubError::Identity => StatusCode::FORBIDDEN,
            ReplayHubError::Collision => StatusCode::CONFLICT,
            ReplayHubError::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        };
        (status, Json(serde_json::json!({"error":error.to_string()})))
    })
}
async fn ensure_writes_allowed(
    state: &AppState,
    operation: &str,
) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    let control = state.control_status.read().await.clone();
    if let Some(response) = write_guard_response(&control, operation) {
        return Err(response);
    }
    Ok(())
}

fn write_guard_response(
    control: &ServerControlStatus,
    operation: &str,
) -> Option<(StatusCode, Json<serde_json::Value>)> {
    if !control.write_blocked {
        return None;
    }

    Some((
        StatusCode::SERVICE_UNAVAILABLE,
        Json(serde_json::json!({
            "error": format!("server is in {} mode; {operation} is temporarily unavailable", control.mode.as_str()),
            "maintenance": control,
        })),
    ))
}

/// Map an `anyhow::Error` to an HTTP 500 response with a JSON body.
fn internal_error<E: Into<anyhow::Error>>(e: E) -> (StatusCode, Json<serde_json::Value>) {
    let err = e.into();
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(serde_json::json!({"error": format!("{err:#}")})),
    )
}

/// Map a bad-input string to an HTTP 400 response with a JSON body.
fn bad_request(msg: impl Into<String>) -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({"error": msg.into()})),
    )
}

/// Classify a core error from a blocking storage operation: input-validation
/// failures (`InvalidParams` — NUL bytes, body/topic length, schema, empty
/// fields) are CLIENT errors → 400; everything else (Redis/serialization/etc.)
/// is a server fault → 500. Without this, validation that runs inside the
/// `spawn_blocking` task (rather than the cheap up-front checks) wrongly
/// returned 500 for bad client input.
fn classify_core_error<E: Into<anyhow::Error>>(e: E) -> (StatusCode, Json<serde_json::Value>) {
    let err = e.into();
    if let Some(agent_bus_core::error::AgentBusError::InvalidParams(msg)) =
        err.downcast_ref::<agent_bus_core::error::AgentBusError>()
    {
        return bad_request(msg.clone());
    }
    internal_error(err)
}

/// Map an Axum [`JsonRejection`] (deserialization failure) to an HTTP 400
/// response so clients receive a consistent error code whether a field is
/// missing from the payload or present but invalid.
///
/// Axum's built-in `Json<T>` extractor returns 422 on deserialisation errors.
/// By accepting `Result<Json<T>, JsonRejection>` in handlers and mapping
/// rejections through this function we normalise all JSON parse failures to 400.
#[expect(
    clippy::needless_pass_by_value,
    reason = "used as .map_err(json_rejection_to_400) — fn pointer requires by-value"
)]
fn json_rejection_to_400(e: JsonRejection) -> (StatusCode, Json<serde_json::Value>) {
    bad_request(e.to_string())
}

// Local wrapper so serde's `default = "default_priority"` resolves in this module scope.
fn default_priority() -> String {
    agent_bus_core::models::default_priority()
}

/// Optional `?encoding=` query parameter accepted by read/health/presence endpoints.
///
/// When `encoding=toon`, the response is `text/plain` TOON lines instead of JSON.
#[derive(Debug, Deserialize, Default)]
pub(crate) struct EncodingQuery {
    #[serde(default)]
    pub(crate) encoding: Option<String>,
}

impl EncodingQuery {
    fn is_toon(&self) -> bool {
        self.encoding.as_deref() == Some("toon")
    }
}

// --- GET /health -----------------------------------------------------------

pub(crate) async fn http_health_handler(
    State(state): State<AppState>,
    Query(enc): Query<EncodingQuery>,
    headers: HeaderMap,
) -> impl IntoResponse {
    use agent_bus_core::redis_bus::{ROUTE_PROBE_HEADER, ROUTE_PROBE_VERSION, route_health};
    if headers
        .get(ROUTE_PROBE_HEADER)
        .is_some_and(|value| value == ROUTE_PROBE_VERSION)
    {
        let body = route_health(&state.settings).await;
        let status = if body["ok"] == true {
            StatusCode::OK
        } else {
            StatusCode::SERVICE_UNAVAILABLE
        };
        return (status, [(header::VARY, ROUTE_PROBE_HEADER)], Json(body)).into_response();
    }
    let pool = state.redis.clone();
    let pool_for_health = pool.clone();
    // F5: /health is always unauthenticated (the auth middleware exempts it).
    // The topology leak therefore matters exactly when the server is bound to a
    // routable (non-loopback) interface, where any network party can read it —
    // NOT based on whether a token is set (a token gates the OTHER routes, and a
    // remote bind always has one anyway). Redact for exposed binds; keep the
    // detail for loopback-only deployments. Captured before `state` moves into
    // the blocking task below.
    let bind_host = state.settings.server_host.trim().to_ascii_lowercase();
    let exposed_bind =
        !(bind_host == "localhost" || bind_host == "127.0.0.1" || bind_host == "::1");
    let control = state.control_status.read().await.clone();
    let cloud_sync = state.cloud_sync.clone();
    let mut result =
        tokio::task::spawn_blocking(move || ops_health(&state.settings, Some(&pool_for_health)))
            .await
            .expect("spawn_blocking panicked");
    // Present only when cloud sync is configured; otherwise untouched.
    result.cloud = cloud_sync
        .as_ref()
        .map(|status| status.snapshot(crate::cloud_sync::snapshot_now()));

    // Attach r2d2 pool metrics so operators can see connection reuse stats.
    let (acquired, errors) = pool.metrics();
    let pool_state = pool.pool_state();
    let mut val = serde_json::to_value(&result).unwrap_or_default();
    if let serde_json::Value::Object(ref mut map) = val {
        map.insert(
            "pool".to_owned(),
            serde_json::json!({
                "connections_acquired": acquired,
                "connection_errors": errors,
                "idle": pool_state.idle_connections,
                "max_size": pool_state.connections,
            }),
        );
        map.insert(
            "maintenance".to_owned(),
            serde_json::to_value(&control).unwrap_or_default(),
        );

        // F5: strip backend topology when the server is network-exposed (see above).
        if exposed_bind {
            map.remove("redis_url");
            map.remove("database_url");
        }
    }

    if enc.is_toon() {
        axum::response::Response::builder()
            .header(header::VARY, ROUTE_PROBE_HEADER)
            .header("Content-Type", "text/plain; charset=utf-8")
            .body(axum::body::Body::from(format_health_toon(&result)))
            .unwrap_or_default()
    } else {
        axum::response::Response::builder()
            .header(header::VARY, ROUTE_PROBE_HEADER)
            .header("Content-Type", "application/json")
            .body(axum::body::Body::from(
                serde_json::to_string(&val).unwrap_or_default(),
            ))
            .unwrap_or_default()
    }
}

#[derive(Debug, Deserialize)]
struct HttpControlRequest {
    action: String,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    requested_by: Option<String>,
    #[serde(default = "default_true")]
    flush: bool,
}

async fn flush_pg_writer() -> Result<()> {
    if let Some(writer) = agent_bus_core::pg_writer()
        && !writer.flush_and_wait_async(Duration::from_secs(2)).await
    {
        anyhow::bail!("pg flush did not complete before timeout");
    }
    Ok(())
}

async fn http_control_status_handler(
    State(state): State<AppState>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let control = state.control_status.read().await.clone();
    Ok(Json(serde_json::to_value(&control).unwrap_or_default()))
}

async fn http_control_action_handler(
    State(state): State<AppState>,
    payload: Result<Json<HttpControlRequest>, JsonRejection>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let Json(req) = payload.map_err(json_rejection_to_400)?;

    let action = parse_service_action(&req.action).map_err(|e| bad_request(e.to_string()))?;

    // Pre-action async flush (transport-specific, cannot live in core).
    // The "flush" action always flushes; for other actions the `flush` boolean
    // field opts in (defaults true via serde).  Resume never flushes.
    let needs_flush =
        action == ServiceAction::Flush || (req.flush && action != ServiceAction::Resume);
    if needs_flush {
        flush_pg_writer().await.map_err(internal_error)?;
    }

    // Core state transition (transport-agnostic).
    let action_req = ServiceActionRequest {
        action,
        reason: req.reason.as_deref(),
        requested_by: req.requested_by.as_deref(),
        flush: needs_flush,
    };
    let mut control = state.control_status.write().await;
    let response = apply_service_action(&mut control, &action_req).map_err(internal_error)?;
    drop(control);

    // Post-action transport hook: initiate graceful shutdown for "stop".
    if action == ServiceAction::Stop {
        let shutdown_signal = Arc::clone(&state.shutdown_signal);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            shutdown_signal.notify_waiters();
        });
    }

    Ok(Json(response))
}

// --- POST /messages --------------------------------------------------------

/// Request body for POST /messages.
#[derive(Debug, Deserialize)]
pub(crate) struct HttpSendRequest {
    pub(crate) sender: String,
    pub(crate) recipient: String,
    pub(crate) topic: String,
    pub(crate) body: String,
    #[serde(default)]
    pub(crate) thread_id: Option<String>,
    #[serde(default)]
    pub(crate) tags: Vec<String>,
    #[serde(default = "default_priority")]
    pub(crate) priority: String,
    #[serde(default)]
    pub(crate) request_ack: bool,
    #[serde(default)]
    pub(crate) reply_to: Option<String>,
    #[serde(default)]
    pub(crate) metadata: Option<serde_json::Value>,
    #[serde(default)]
    pub(crate) schema: Option<String>,
}

pub(crate) async fn http_send_handler(
    State(state): State<AppState>,
    payload: Result<Json<HttpSendRequest>, JsonRejection>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let Json(req) = payload.map_err(json_rejection_to_400)?;
    ensure_writes_allowed(&state, "send").await?;
    // Validate required fields cheaply on the async task so validation
    // failures return 400 rather than 500.
    validate_priority(&req.priority).map_err(|e| bad_request(format!("{e:#}")))?;
    if req.sender.trim().is_empty() {
        return Err(bad_request("sender must not be empty"));
    }
    if req.recipient.trim().is_empty() {
        return Err(bad_request("recipient must not be empty"));
    }
    if req.topic.trim().is_empty() {
        return Err(bad_request("topic must not be empty"));
    }
    if req.body.trim().is_empty() {
        return Err(bad_request("body must not be empty"));
    }

    let metadata = req
        .metadata
        .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new()));

    // Capture SSE subscriber state before `state` is moved.
    let has_sse_subscribers = state.sse_subscriber_count.any();

    let posted = tokio::task::spawn_blocking(move || {
        let mut conn = state.redis.get_connection()?;
        validated_post_message(
            &mut conn,
            &state.settings,
            &ValidatedSendRequest {
                sender: &req.sender,
                recipient: &req.recipient,
                topic: &req.topic,
                body: &req.body,
                priority: &req.priority,
                schema: req.schema.as_deref(),
                tags: &req.tags,
                thread_id: req.thread_id.as_deref(),
                reply_to: req.reply_to.as_deref(),
                request_ack: req.request_ack,
                metadata: &metadata,
                transport: "http",
                has_sse_subscribers,
            },
        )
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok((
        StatusCode::OK,
        Json(serde_json::to_value(&posted).unwrap_or_default()),
    ))
}

// --- GET /messages ---------------------------------------------------------

/// Query parameters for GET /messages.
#[derive(Debug, Deserialize)]
pub(crate) struct HttpReadQuery {
    #[serde(default, deserialize_with = "deserialize_present_read_option")]
    pub(crate) agent: Option<String>,
    #[serde(default, deserialize_with = "deserialize_present_read_option")]
    pub(crate) from: Option<String>,
    #[serde(default, deserialize_with = "deserialize_present_read_option")]
    pub(crate) topic: Option<String>,
    #[serde(default, deserialize_with = "deserialize_present_read_option")]
    pub(crate) repo: Option<String>,
    #[serde(default, deserialize_with = "deserialize_present_read_option")]
    pub(crate) session: Option<String>,
    #[serde(default)]
    pub(crate) tag: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_present_read_option")]
    pub(crate) thread_id: Option<String>,
    #[serde(default = "default_since_minutes")]
    pub(crate) since: u64,
    #[serde(default = "default_limit")]
    pub(crate) limit: usize,
    #[serde(default = "default_true")]
    pub(crate) broadcast: bool,
    /// Optional encoding override. `toon` returns `text/plain` TOON lines.
    #[serde(default, deserialize_with = "deserialize_present_read_option")]
    pub(crate) encoding: Option<String>,
    /// Optional excerpt mode: truncate message bodies to at most N characters.
    #[serde(default, deserialize_with = "deserialize_present_read_option")]
    pub(crate) excerpt: Option<usize>,
}

// The sequence-capable extractor treats an empty Option<T> as absent. Preserve
// the previous scalar contract: a present string may be empty, while a present
// numeric value must parse. Missing fields still use #[serde(default)] => None.
fn deserialize_present_read_option<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

fn default_since_minutes() -> u64 {
    60
}

fn default_limit() -> usize {
    50
}

fn default_true() -> bool {
    true
}

pub(crate) async fn http_read_handler(
    State(state): State<AppState>,
    ReadQuery(params): ReadQuery<HttpReadQuery>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let since = params.since.min(MAX_HISTORY_MINUTES);
    let limit = params.limit.clamp(1, 500);
    let agent = params.agent;
    let from = params.from;
    let topic = params.topic;
    let repo = params.repo;
    let session = params.session;
    let tag = params.tag;
    let thread_id = params.thread_id;
    let broadcast = params.broadcast;
    let toon = params.encoding.as_deref() == Some("toon");
    let excerpt = params.excerpt;
    let mut msgs = tokio::task::spawn_blocking(move || {
        // Always read from Redis for the HTTP path: Redis is the authoritative
        // source-of-truth (the PgWriter flushes async so PG may lag ~100 ms).
        // This ensures read-after-write consistency without the synchronous PG
        // write that caused POST /messages to take ~230 ms.
        let mut conn = state.redis.get_connection()?;
        let filters = MessageFilters {
            repo: repo.as_deref(),
            session: session.as_deref(),
            tags: &tag,
            thread_id: thread_id.as_deref(),
            topic: topic.as_deref(),
        };
        list_messages_live(
            &mut conn,
            &state.settings,
            &ReadMessagesRequest {
                agent: agent.as_deref(),
                from_agent: from.as_deref(),
                since_minutes: since,
                limit,
                include_broadcast: broadcast,
                filters,
            },
        )
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    // Apply excerpt truncation when requested.
    if let Some(max_chars) = excerpt {
        for msg in &mut msgs {
            msg.body = excerpt_body(&msg.body, max_chars);
        }
    }

    if toon {
        let lines: Vec<String> = msgs.iter().map(format_message_toon).collect();
        Ok(axum::response::Response::builder()
            .header("Content-Type", "text/plain; charset=utf-8")
            .body(axum::body::Body::from(lines.join("\n")))
            .unwrap_or_default()
            .into_response())
    } else {
        Ok(Json(serde_json::to_value(&msgs).unwrap_or_default()).into_response())
    }
}

// --- POST /messages/:id/ack ------------------------------------------------

/// Request body for POST /messages/:id/ack.
#[derive(Debug, Deserialize)]
pub(crate) struct HttpAckRequest {
    pub(crate) agent: String,
    #[serde(default = "default_ack_body")]
    pub(crate) body: String,
}

fn default_ack_body() -> String {
    "ack".to_owned()
}

pub(crate) async fn http_ack_handler(
    State(state): State<AppState>,
    Path(message_id): Path<String>,
    payload: Result<Json<HttpAckRequest>, JsonRejection>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let Json(req) = payload.map_err(json_rejection_to_400)?;
    ensure_writes_allowed(&state, "ack").await?;
    // Validation stays on the async task (cheap).
    let agent = req.agent.trim().to_owned();
    if agent.is_empty() {
        return Err(bad_request("agent must not be empty"));
    }
    let message_id = message_id.trim().to_owned();
    if message_id.is_empty() {
        return Err(bad_request("message id must not be empty"));
    }
    let ack_body = req.body;

    let has_sse_subscribers = state.sse_subscriber_count.any();
    let acked_id = message_id.clone();
    let posted = tokio::task::spawn_blocking(move || {
        let mut conn = state.redis.get_connection()?;
        post_ack(
            &mut conn,
            &state.settings,
            &AckMessageRequest {
                agent: &agent,
                message_id: &message_id,
                body: &ack_body,
                has_sse_subscribers,
            },
        )
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;
    let response = serde_json::json!({
        "ack_sent": true,
        "ack_message_id": posted.message.id,
        "acked_message_id": acked_id,
        "timestamp": posted.message.timestamp_utc,
    });
    Ok(Json(response))
}

// --- PUT /presence/:agent --------------------------------------------------

/// Request body for PUT /presence/:agent.
#[derive(Debug, Deserialize)]
pub(crate) struct HttpPresenceRequest {
    #[serde(default = "default_status")]
    pub(crate) status: String,
    #[serde(default)]
    pub(crate) session_id: Option<String>,
    #[serde(default)]
    pub(crate) capabilities: Vec<String>,
    #[serde(default = "default_ttl")]
    pub(crate) ttl_seconds: u64,
    #[serde(default)]
    pub(crate) metadata: Option<serde_json::Value>,
}

fn default_status() -> String {
    "online".to_owned()
}

fn default_ttl() -> u64 {
    180
}

pub(crate) async fn http_presence_set_handler(
    State(state): State<AppState>,
    Path(agent): Path<String>,
    payload: Result<Json<HttpPresenceRequest>, JsonRejection>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let Json(req) = payload.map_err(json_rejection_to_400)?;
    ensure_writes_allowed(&state, "presence update").await?;
    // Validation stays on the async task (cheap).
    let agent = agent.trim().to_owned();
    if agent.is_empty() {
        return Err(bad_request("agent must not be empty"));
    }

    let ttl = req.ttl_seconds.clamp(1, 86400);
    let metadata = req
        .metadata
        .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new()));
    let status = req.status;
    let session_id = req.session_id;
    let capabilities = req.capabilities;

    let presence = tokio::task::spawn_blocking(move || {
        let mut conn = state.redis.get_connection()?;
        set_presence(
            &mut conn,
            &state.settings,
            &PresenceRequest {
                agent: &agent,
                status: &status,
                session_id: session_id.as_deref(),
                capabilities: &capabilities,
                ttl_seconds: ttl,
                metadata: &metadata,
            },
        )
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok(Json(serde_json::to_value(&presence).unwrap_or_default()))
}

// --- GET /presence ---------------------------------------------------------

pub(crate) async fn http_presence_list_handler(
    State(state): State<AppState>,
    Query(enc): Query<EncodingQuery>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let results = tokio::task::spawn_blocking(move || {
        let mut conn = state.redis.get_connection()?;
        ops_list_presence(&mut conn, &state.settings)
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    if enc.is_toon() {
        let lines: Vec<String> = results.iter().map(format_presence_toon).collect();
        Ok(axum::response::Response::builder()
            .header("Content-Type", "text/plain; charset=utf-8")
            .body(axum::body::Body::from(lines.join("\n")))
            .unwrap_or_default()
            .into_response())
    } else {
        Ok(Json(serde_json::to_value(&results).unwrap_or_default()).into_response())
    }
}

// --- GET /events -----------------------------------------------------------

/// Query parameters for `GET /events`.
#[derive(Debug, Deserialize)]
struct SseQuery {
    agent: Option<String>,
    #[serde(default = "default_true")]
    broadcast: bool,
}

#[derive(Debug, Deserialize)]
struct NotificationQuery {
    #[serde(default)]
    since_id: Option<String>,
    #[serde(default = "default_notification_history")]
    history: usize,
}

fn default_notification_history() -> usize {
    20
}

/// Stream Redis Pub/Sub events to the client as Server-Sent Events.
///
/// Filters by `agent` when specified; includes broadcast messages when `broadcast=true`.
/// The stream runs until the client disconnects or the Redis connection drops.
///
/// Increments the [`SseSubscriberCount`] on connect and decrements it on disconnect
/// so that `bus_post_message` can skip the Redis `PUBLISH` when no clients are present.
async fn http_sse_handler(
    State(state): State<AppState>,
    Query(params): Query<SseQuery>,
) -> Sse<ReceiverStream<Result<Event, std::convert::Infallible>>> {
    let agent_filter = params.agent;
    let include_broadcast = params.broadcast;
    let settings = (*state.settings).clone();

    // Register this SSE client so bus_post_message knows to PUBLISH.
    state.sse_subscriber_count.inc();
    let counter = Arc::clone(&state.sse_subscriber_count);

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, std::convert::Infallible>>(64);
    let runtime = tokio::runtime::Handle::current();

    // Construct before registration: rejected registrations must decrement too.
    let count_guard = SseCountGuard(counter);
    state.pubsub_workers.spawn(move |control| {
        let _count_guard = count_guard;
        let mut cancelled = control.signal.subscribe();

        let Some(mut conn) = open_pubsub_connection(&settings.redis_url, &control) else {
            return;
        };
        let mut pubsub = conn.as_pubsub();
        if pubsub.subscribe(&settings.channel_key).is_err() {
            return;
        }

        while !control.is_stopped() && !tx.is_closed() {
            let msg = match pubsub.get_message() {
                Ok(msg) => msg,
                Err(error) if error.is_timeout() => continue,
                Err(_) => break,
            };
            let Ok(payload): Result<String, _> = msg.get_payload() else {
                continue;
            };

            // Apply agent filter when one was provided.
            if let Some(ref filter) = agent_filter
                && let Ok(event_val) = serde_json::from_str::<serde_json::Value>(&payload)
            {
                let recipient = event_val
                    .pointer("/message/to")
                    .or_else(|| event_val.pointer("/presence/agent"))
                    .and_then(|v| v.as_str());
                let matches = recipient == Some(filter.as_str())
                    || (include_broadcast && recipient == Some("all"));
                if !matches {
                    continue;
                }
            }

            let sse_event = Event::default().data(payload);
            // A full SSE queue must not hide shutdown or pin a blocking thread.
            let sent = runtime.block_on(send_pubsub_event(&tx, &mut cancelled, sse_event));
            if !sent {
                break;
            }
        }
    });

    Sse::new(ReceiverStream::new(rx))
}

// --- GET /presence/history -------------------------------------------------

/// Query parameters for `GET /presence/history`.
#[derive(Debug, Deserialize)]
struct HttpPresenceHistoryQuery {
    agent: Option<String>,
    #[serde(default = "default_since_minutes")]
    since: u64,
    #[serde(default = "default_limit")]
    limit: usize,
}

async fn http_presence_history_handler(
    State(state): State<AppState>,
    Query(params): Query<HttpPresenceHistoryQuery>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let since = params.since.min(MAX_HISTORY_MINUTES);
    let limit = params.limit.clamp(1, 500);
    let agent = params.agent;
    let settings = Arc::clone(&state.settings);

    let result = tokio::task::spawn_blocking(move || {
        agent_bus_core::postgres_store::list_presence_history_postgres(
            &settings,
            agent.as_deref(),
            since,
            limit,
        )
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok(Json(serde_json::to_value(&result).unwrap_or_default()))
}

// --- MCP Streamable HTTP transport (POST /mcp + GET /mcp) ------------------
//
// The MCP Streamable HTTP transport (spec 2025-06-18) works as follows:
//
// 1. Client sends POST /mcp with a JSON-RPC 2.0 request body.
// 2. For single-response tools the server replies 200 with a JSON-RPC response.
// 3. For streaming or multi-event responses the server replies 200 with
//    `Content-Type: text/event-stream` (SSE) containing one or more JSON-RPC
//    response events.
// 4. Session continuity is maintained via the `Mcp-Session-Id` response header;
//    clients echo it back on subsequent requests.
//
// This implementation routes to the same `McpToolDispatch` dispatch logic used
// by the stdio transport, ensuring behavioural parity across transports.

/// Dispatch a JSON-RPC 2.0 request to the appropriate MCP tool and return a
/// JSON-RPC 2.0 response.
///
/// Stateless per request — session ID is echoed for client convenience but not
/// used for routing in this implementation (all tools are side-effect free at
/// the dispatch level).
pub(crate) async fn handle_mcp_http(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(request): Json<serde_json::Value>,
) -> impl IntoResponse {
    let request_id = request
        .get("id")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let method = request
        .get("method")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    let params = request
        .get("params")
        .cloned()
        .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));

    let settings = (*state.settings).clone();
    let response =
        tokio::task::spawn_blocking(move || dispatch_mcp_method(&settings, &method, &params))
            .await
            .unwrap_or_else(|e| {
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "error": {"code": -32603, "message": format!("task join error: {e}")},
                })
            });

    build_mcp_http_response(&headers, request_id, response)
}

fn build_mcp_http_response(
    headers: &HeaderMap,
    request_id: serde_json::Value,
    mut resp: serde_json::Value,
) -> Response {
    // Assign or echo the session ID.
    let session_id = headers
        .get("Mcp-Session-Id")
        .and_then(|v| v.to_str().ok())
        .map_or_else(|| uuid::Uuid::new_v4().to_string(), String::from);

    if let serde_json::Value::Object(ref mut map) = resp {
        map.insert("jsonrpc".to_owned(), serde_json::json!("2.0"));
        map.insert("id".to_owned(), request_id);
    }

    // If the client sent `Accept: text/event-stream`, wrap in SSE framing.
    let wants_sse = headers
        .get(axum::http::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("text/event-stream"));
    let content_type = if wants_sse {
        "text/event-stream"
    } else {
        "application/json"
    };

    let builder = axum::response::Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", content_type)
        .header("Mcp-Session-Id", &session_id);

    if wants_sse {
        let body = format!(
            "data: {}\n\n",
            serde_json::to_string(&resp).unwrap_or_default()
        );
        builder
            .body(axum::body::Body::from(body))
            .unwrap_or_default()
    } else {
        builder
            .body(axum::body::Body::from(
                serde_json::to_string(&resp).unwrap_or_default(),
            ))
            .unwrap_or_default()
    }
}

/// Route a JSON-RPC method to the matching MCP tool or lifecycle handler.
///
/// Returns a partial JSON-RPC response (no `jsonrpc` or `id` fields -- the
/// caller merges those in).
fn dispatch_mcp_method(
    settings: &agent_bus_core::settings::Settings,
    method: &str,
    params: &serde_json::Value,
) -> serde_json::Value {
    match method {
        "initialize" => {
            // Return server capabilities in the MCP initialize response format.
            serde_json::json!({
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {"tools": {}},
                    "serverInfo": {
                        "name": "agent-bus",
                        "version": env!("CARGO_PKG_VERSION")
                    },
                    "instructions": "Agent Hub coordination bus (Redis + PostgreSQL). \
                        Use post_message, list_messages, set_presence, list_presence, \
                        ack_message, bus_health, list_presence_history, negotiate."
                }
            })
        }

        "tools/list" => {
            let tools: Vec<serde_json::Value> = tool_definitions()
                .into_iter()
                .map(|t| {
                    serde_json::json!({
                        "name": t.name,
                        "description": t.description,
                        "inputSchema": t.schema,
                    })
                })
                .collect();
            serde_json::json!({"result": {
                "tools": tools,
                "ttlMs": 0,
                "cacheScope": "private",
            }})
        }

        "tools/call" => {
            let tool_name = params
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
            let args = params
                .get("arguments")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();

            let dispatch = McpToolDispatch::new(settings);
            match dispatch.dispatch_tool(&tool_name, &args) {
                Ok(value) => {
                    serde_json::json!({"result": {"content": [{"type": "text", "text": serde_json::to_string_pretty(&value).unwrap_or_default()}]}})
                }
                Err(agent_bus_core::error::AgentBusError::InvalidParams(message)) => {
                    serde_json::json!({
                        "error": {"code": -32602, "message": message}
                    })
                }
                Err(e) => serde_json::json!({
                    "error": {"code": -32603, "message": format!("{e:#}")}
                }),
            }
        }

        other => serde_json::json!({
            "error": {
                "code": -32601,
                "message": format!("method not found: {other}")
            }
        }),
    }
}

/// GET /mcp — capability discovery endpoint (returns server info + tool list).
///
/// Clients that only need to enumerate capabilities without sending a
/// JSON-RPC body can GET this endpoint.
pub(crate) async fn handle_mcp_sse(State(state): State<AppState>) -> impl IntoResponse {
    let tools: Vec<serde_json::Value> = tool_definitions()
        .into_iter()
        .map(|t| {
            serde_json::json!({
                "name": t.name,
                "description": t.description,
                "inputSchema": t.schema,
            })
        })
        .collect();

    let session_id = uuid::Uuid::new_v4().to_string();
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": null,
        "result": {
            "protocolVersion": "2024-11-05",
            "capabilities": {"tools": {}},
            "serverInfo": {
                "name": "agent-bus",
                "version": env!("CARGO_PKG_VERSION"),
                "redis_url": state.settings.redis_url.as_str()
            },
            "tools": tools
        }
    });

    axum::response::Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .header("Mcp-Session-Id", &session_id)
        .body(axum::body::Body::from(
            serde_json::to_string(&body).unwrap_or_default(),
        ))
        .unwrap_or_default()
}

// --- GET /events/:agent_id -------------------------------------------------

fn notification_event(notification: &agent_bus_core::redis_bus::Notification) -> Event {
    let payload = serde_json::json!({
        "event": "notification",
        "notification": notification,
        "message": notification.message,
    });
    let event_json = serde_json::to_string(&payload).unwrap_or_default();
    let mut event = Event::default().event("notification").data(event_json);
    if let Some(stream_id) = notification.notification_stream_id.as_deref() {
        event = event.id(stream_id);
    }
    event
}

fn notification_from_message(
    message: agent_bus_core::models::Message,
) -> Option<agent_bus_core::redis_bus::Notification> {
    if message.to.is_empty() || message.to == "all" {
        return None;
    }

    let reason = if message.topic == "knock" {
        "knock"
    } else if message.request_ack {
        "direct_request_ack"
    } else {
        "direct_message"
    };

    Some(agent_bus_core::redis_bus::Notification {
        id: message.id.clone(),
        agent: message.to.clone(),
        created_at: message.timestamp_utc.clone(),
        reason: reason.to_owned(),
        requires_ack: message.request_ack,
        message,
        notification_stream_id: None,
    })
}

/// Push notification events to all live SSE connections for a specific agent
/// (and for `"all"` broadcast connections).
async fn push_notifications_to_agent_connections(
    agent_connections: &AgentConnections,
    notifications: &[agent_bus_core::redis_bus::Notification],
) {
    for notification in notifications {
        let targets: Vec<String> = {
            let guard = agent_connections.read().await;
            let mut t = Vec::new();
            if guard.contains_key(&notification.agent) {
                t.push(notification.agent.clone());
            }
            if notification.agent != "all" && guard.contains_key("all") {
                t.push("all".to_owned());
            }
            t
        };

        if targets.is_empty() {
            continue;
        }

        let mut guard = agent_connections.write().await;
        for target in &targets {
            let Some(senders) = guard.get_mut(target) else {
                continue;
            };
            let event = notification_event(notification);
            senders.retain(|tx| tx.try_send(Ok(event.clone())).is_ok());
            if senders.is_empty() {
                guard.remove(target);
            }
        }
    }
}

fn spawn_agent_notification_bridge(state: &AppState) {
    let settings = Arc::clone(&state.settings);
    let agent_connections = Arc::clone(&state.agent_connections);
    let runtime = tokio::runtime::Handle::current();

    state.pubsub_workers.spawn(move |control| {
        let mut cancelled = control.signal.subscribe();
        while !control.is_stopped() {
            let Some(mut conn) = open_pubsub_connection(&settings.redis_url, &control) else {
                control.wait_for_retry();
                continue;
            };
            let mut pubsub = conn.as_pubsub();
            if pubsub.subscribe(&settings.channel_key).is_err() {
                control.wait_for_retry();
                continue;
            }

            while !control.is_stopped() {
                let msg = match pubsub.get_message() {
                    Ok(msg) => msg,
                    Err(error) if error.is_timeout() => continue,
                    Err(_) => break,
                };
                let Ok(payload): Result<String, _> = msg.get_payload() else {
                    continue;
                };
                let Ok(event_val) = serde_json::from_str::<serde_json::Value>(&payload) else {
                    continue;
                };
                if event_val.get("event").and_then(|value| value.as_str()) != Some("message") {
                    continue;
                }
                let Some(message_val) = event_val.get("message").cloned() else {
                    continue;
                };
                let Ok(message) =
                    serde_json::from_value::<agent_bus_core::models::Message>(message_val)
                else {
                    continue;
                };
                let Some(notification) = notification_from_message(message) else {
                    continue;
                };
                runtime.block_on(async {
                    let notifications = [notification];
                    tokio::select! {
                        biased;
                        _ = cancelled.changed() => {},
                        () = push_notifications_to_agent_connections(&agent_connections, &notifications) => {},
                    }
                });
            }
            control.wait_for_retry();
        }
    });
}

/// How often the PG backfill monitor wakes to check for outstanding dropped writes.
const PG_BACKFILL_CHECK_SECS: u64 = 30;

/// Upper bound on how many Redis stream entries a single backfill page replays.
///
/// Matches the conservative default used by the `agent-bus sync` CLI command.
/// A dropped-write burst larger than this is recovered by paging through the
/// stream from oldest to newest.
const PG_BACKFILL_REPLAY_LIMIT: usize = 100_000;

/// Spawn a background task that auto-backfills `PostgreSQL` after a PG reconnect
/// (deferred F1).
///
/// This is wired at the HTTP bootstrap layer precisely because it is the only
/// place where BOTH storage handles are available: the Redis pool
/// (`state.redis`) and the PG settings (`state.settings`). The storage layers
/// themselves stay decoupled — `postgres_store::backfill_dropped_writes` never
/// touches Redis; this task reads the Redis stream and hands the decoded
/// messages to it.
///
/// ## Behaviour
///
/// Every [`PG_BACKFILL_CHECK_SECS`] the task observes the metrics gauge. It only
/// acts when `PostgreSQL` is configured, the circuit breaker is **closed** (PG is
/// healthy again), and `pg_dropped_writes > 0` (there is recovery debt from a
/// prior outage). When all three hold it reads the Redis stream and replays it
/// into `PostgreSQL` via the idempotent, paged
/// [`backfill_dropped_writes`](agent_bus_core::postgres_store::backfill_dropped_writes),
/// which clears the gauge by the number of rows actually recovered.
///
/// ## Decoupling / non-blocking guarantees
///
/// The Redis read + PG replay run inside `spawn_blocking`, so the blocking
/// storage I/O never stalls the async runtime, and the separate
/// `pg-health-monitor` OS thread (which flips the circuit breaker) is never
/// blocked on Redis I/O. The async cadence loop itself does no blocking work.
fn spawn_pg_backfill_monitor(state: &AppState) {
    // PG backfill only makes sense when a database is configured.
    if state.settings.database_url.is_none() {
        return;
    }
    let settings = Arc::clone(&state.settings);

    tokio::spawn(async move {
        use std::sync::atomic::Ordering;

        let mut ticker = tokio::time::interval(Duration::from_secs(PG_BACKFILL_CHECK_SECS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Skip the immediate first tick so we wait a full interval before the
        // first check (gives a freshly-booted server time to settle).
        ticker.tick().await;
        loop {
            ticker.tick().await;

            // Cheap, non-blocking gate: only proceed when PG is healthy again and
            // there is recovery debt to settle.
            let dropped = agent_bus_core::postgres_store::pg_metrics()
                .dropped_writes
                .load(Ordering::Relaxed);
            if dropped == 0 || agent_bus_core::postgres_store::is_pg_circuit_open() {
                continue;
            }

            tracing::info!(
                "pg-backfill-monitor: {dropped} dropped write(s) detected after PG recovery — \
                 replaying Redis stream into PostgreSQL"
            );

            // All blocking storage I/O happens here, off the async runtime.
            let settings = Arc::clone(&settings);
            let result = tokio::task::spawn_blocking(move || -> Result<(usize, usize)> {
                // Read the Redis stream (authoritative source of truth) in
                // pages and replay it into PostgreSQL idempotently. Paging is
                // required because a fixed prefix reread can get stuck when the
                // missing rows sit after already-inserted entries.
                let mut after_id: Option<String> = None;
                let mut checked_total = 0;
                let mut inserted_total = 0;
                loop {
                    let messages = agent_bus_core::redis_bus::bus_read_page_from_redis(
                        &settings,
                        after_id.as_deref(),
                        PG_BACKFILL_REPLAY_LIMIT,
                    )?;
                    if messages.is_empty() {
                        break;
                    }
                    let last_id = messages
                        .last()
                        .and_then(|message| message.stream_id.clone());
                    let page_len = messages.len();
                    let (checked, inserted) =
                        agent_bus_core::postgres_store::backfill_dropped_writes(
                            &settings, &messages,
                        )?;
                    checked_total += checked;
                    inserted_total += inserted;

                    if agent_bus_core::postgres_store::pg_metrics()
                        .dropped_writes
                        .load(Ordering::Relaxed)
                        == 0
                    {
                        break;
                    }
                    if page_len < PG_BACKFILL_REPLAY_LIMIT {
                        break;
                    }
                    if last_id == after_id {
                        break;
                    }
                    after_id = last_id;
                }
                Ok((checked_total, inserted_total))
            })
            .await;

            match result {
                Ok(Ok((checked, inserted))) => {
                    tracing::warn!(
                        "pg-backfill-monitor: backfill complete — checked {checked} Redis \
                         message(s), recovered {inserted} into PostgreSQL"
                    );
                }
                Ok(Err(e)) => {
                    tracing::warn!(
                        "pg-backfill-monitor: backfill failed (will retry next cycle): {e:#}"
                    );
                }
                Err(e) => {
                    tracing::warn!("pg-backfill-monitor: backfill task join error: {e}");
                }
            }
        }
    });
}

/// Agent-specific SSE stream: `GET /events/:agent_id`.
///
/// When an agent connects here it is registered in the shared `AgentConnections`
/// map so that any subsequent `POST /messages` addressed to that agent (or
/// broadcast `"all"`) is delivered immediately without polling.
///
/// The stream runs until the client disconnects or the underlying channel
/// buffer fills.
async fn http_sse_agent_handler(
    State(state): State<AppState>,
    Path(agent_id): Path<String>,
    Query(params): Query<NotificationQuery>,
    headers: HeaderMap,
) -> Sse<ReceiverStream<Result<Event, std::convert::Infallible>>> {
    // Channel capacity 128: enough for burst delivery without unbounded memory.
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Event, std::convert::Infallible>>(128);

    let since_id = params.since_id.or_else(|| {
        headers
            .get("Last-Event-ID")
            .and_then(|v| v.to_str().ok())
            .map(String::from)
    });
    let history = params.history.min(500);

    if let Ok(mut conn) = state.redis.get_connection() {
        let replay = if let Some(ref since_id) = since_id {
            list_notifications_since_id(&mut conn, &agent_id, since_id, history)
        } else {
            list_notifications(&mut conn, &agent_id, history)
        };
        if let Ok(notifications) = replay {
            for notification in notifications {
                if tx
                    .send(Ok(notification_event(&notification)))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    }

    {
        let mut connections = state.agent_connections.write().await;
        // Serialize against shutdown's clear: an in-flight replay must not
        // register another permanently open SSE stream after cancellation.
        if !state.pubsub_workers.control.is_stopped() {
            connections
                .entry(agent_id.clone())
                .or_default()
                .push(tx.clone());
        }
    }

    // Spawn a cleanup task that runs when the receiver drops (i.e. client
    // disconnects).  It removes this specific sender from the map.
    let connections = Arc::clone(&state.agent_connections);
    tokio::spawn(async move {
        // The tx is held both by the map entry above and this closure.
        // We drop our local copy here so only the map holds it; when the
        // client disconnects the ReceiverStream drops rx, the map entry's
        // sender becomes the only live copy, and `try_send` in the push
        // helper will fail + remove it.
        drop(tx);
        // Yield once to let the connection establish before cleanup runs.
        tokio::task::yield_now().await;
        // Note: actual cleanup happens lazily in push_notifications_to_agent_connections.
        let _ = &connections; // keep alive
    });

    Sse::new(ReceiverStream::new(rx))
}

async fn http_notifications_handler(
    State(state): State<AppState>,
    Path(agent_id): Path<String>,
    Query(params): Query<NotificationQuery>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let history = params.history.min(500);
    let since_id = params.since_id;
    let notifications = tokio::task::spawn_blocking(move || {
        let mut conn = state.redis.get_connection()?;
        if let Some(since_id) = since_id.as_deref() {
            list_notifications_since_id(&mut conn, &agent_id, since_id, history)
        } else {
            list_notifications(&mut conn, &agent_id, history)
        }
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok(Json(
        serde_json::to_value(&notifications).unwrap_or_default(),
    ))
}

// --- GET /pending-acks -----------------------------------------------------

/// Query parameters for `GET /pending-acks`.
#[derive(Debug, Deserialize)]
struct HttpPendingAcksQuery {
    agent: Option<String>,
}

/// List all messages currently awaiting acknowledgement.
///
/// Returns a JSON array of `PendingAck` records.  Entries older than 60 seconds
/// are flagged with `stale: true`.
async fn http_pending_acks_handler(
    State(state): State<AppState>,
    Query(params): Query<HttpPendingAcksQuery>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let agent = params.agent;
    let pending = tokio::task::spawn_blocking(move || {
        let mut conn = state.redis.get_connection()?;
        ops_list_pending_acks(&mut conn, agent.as_deref())
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok(Json(serde_json::to_value(&pending).unwrap_or_default()))
}

// --- POST /messages/batch --------------------------------------------------

/// Request body for `POST /messages/batch`.
///
/// Post up to 100 messages in a single HTTP request, saving N-1 round-trips
/// when agents send multiple findings at once.  Each entry is validated the
/// same way as a single `POST /messages` request.
#[derive(Debug, Deserialize)]
pub(crate) struct HttpBatchSendRequest {
    pub(crate) messages: Vec<HttpSendRequest>,
}

/// Response body for `POST /messages/batch`.
#[derive(Debug, serde::Serialize)]
pub(crate) struct HttpBatchSendResponse {
    /// Created message IDs in the same order as the input array.
    pub(crate) ids: Vec<String>,
    /// Number of messages created (convenience field).
    pub(crate) count: usize,
}

pub(crate) async fn http_batch_send_handler(
    State(state): State<AppState>,
    payload: Result<Json<HttpBatchSendRequest>, JsonRejection>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let Json(req) = payload.map_err(json_rejection_to_400)?;
    ensure_writes_allowed(&state, "batch send").await?;
    if req.messages.is_empty() {
        return Err(bad_request("messages array must not be empty"));
    }
    if req.messages.len() > 100 {
        return Err(bad_request("batch size limit is 100 messages"));
    }

    // Convert the HTTP request items into transport-agnostic batch items.
    // Validation + schema enforcement + Redis pipeline write all happen inside
    // `validated_batch_send` in the core ops layer.
    let items: Vec<ValidatedBatchItem> = req
        .messages
        .into_iter()
        .map(|m| ValidatedBatchItem {
            sender: m.sender,
            recipient: m.recipient,
            topic: m.topic,
            body: m.body,
            priority: m.priority,
            schema: m.schema,
            tags: m.tags,
            thread_id: m.thread_id,
            reply_to: m.reply_to,
            request_ack: m.request_ack,
            metadata: m
                .metadata
                .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new())),
        })
        .collect();

    // Snapshot the SSE subscriber flag before moving `state` into the blocking
    // task to avoid a cross-thread Arc dance inside spawn_blocking.
    let has_sse = state.sse_subscriber_count.any();

    let posted = tokio::task::spawn_blocking(move || {
        let mut conn = state.redis.get_connection()?;
        validated_batch_send(&mut conn, &state.settings, &items, "http", has_sse)
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(|e| bad_request(format!("{e:#}")))?;

    let ids: Vec<String> = posted.iter().map(|m| m.message.id.clone()).collect();
    let count = ids.len();
    Ok(Json(
        serde_json::to_value(HttpBatchSendResponse { ids, count }).unwrap_or_default(),
    ))
}

// --- POST /read/batch -------------------------------------------------------

/// Request body for `POST /read/batch`.
///
/// Returns messages for multiple agent IDs in one request, deduplicated by
/// message ID and sorted chronologically.
#[derive(Debug, Deserialize)]
pub(crate) struct HttpBatchReadRequest {
    pub(crate) agents: Vec<String>,
    #[serde(default = "default_since_minutes")]
    pub(crate) since: u64,
    #[serde(default = "default_limit")]
    pub(crate) limit: usize,
    #[serde(default = "default_true")]
    pub(crate) broadcast: bool,
}

pub(crate) async fn http_batch_read_handler(
    State(state): State<AppState>,
    payload: Result<Json<HttpBatchReadRequest>, JsonRejection>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let Json(req) = payload.map_err(json_rejection_to_400)?;
    if req.agents.is_empty() {
        return Err(bad_request("agents array must not be empty"));
    }
    if req.agents.len() > 20 {
        return Err(bad_request("batch read limit is 20 agents"));
    }
    let since = req.since.min(MAX_HISTORY_MINUTES);
    let limit = req.limit.clamp(1, 500);
    let broadcast = req.broadcast;
    let agents = req.agents;

    let result = tokio::task::spawn_blocking(move || {
        // Read from Redis (not PG) for the same read-after-write consistency
        // reason as in `http_read_handler`.
        let mut conn = state.redis.get_connection()?;
        let mut seen = std::collections::HashSet::new();
        let mut all_msgs: Vec<agent_bus_core::models::Message> = Vec::new();
        for agent in &agents {
            let msgs = bus_list_messages_from_redis(
                &mut conn,
                &state.settings,
                Some(agent.as_str()),
                None,
                since,
                limit,
                broadcast,
            )?;
            for msg in msgs {
                if seen.insert(msg.id.clone()) {
                    all_msgs.push(msg);
                }
            }
        }
        all_msgs.sort_by(|a, b| a.timestamp_utc.cmp(&b.timestamp_utc));
        Ok::<Vec<agent_bus_core::models::Message>, anyhow::Error>(all_msgs)
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok(Json(serde_json::to_value(&result).unwrap_or_default()))
}

// --- POST /ack/batch --------------------------------------------------------

/// Request body for `POST /ack/batch`.
///
/// Acknowledge multiple messages in one HTTP request.
#[derive(Debug, Deserialize)]
pub(crate) struct HttpBatchAckRequest {
    pub(crate) agent: String,
    pub(crate) message_ids: Vec<String>,
    #[serde(default = "default_ack_body")]
    pub(crate) body: String,
}

pub(crate) async fn http_batch_ack_handler(
    State(state): State<AppState>,
    payload: Result<Json<HttpBatchAckRequest>, JsonRejection>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let Json(req) = payload.map_err(json_rejection_to_400)?;
    ensure_writes_allowed(&state, "batch ack").await?;
    let agent = req.agent.trim().to_owned();
    if agent.is_empty() {
        return Err(bad_request("agent must not be empty"));
    }
    if req.message_ids.is_empty() {
        return Err(bad_request("message_ids must not be empty"));
    }
    if req.message_ids.len() > 100 {
        return Err(bad_request("batch ack limit is 100 message IDs"));
    }
    let ids = req.message_ids;
    let ack_body = req.body;
    let has_sse_subscribers = state.sse_subscriber_count.any();

    let posted = tokio::task::spawn_blocking(move || {
        let mut conn = state.redis.get_connection()?;
        let mut posted = Vec::with_capacity(ids.len());
        for message_id in &ids {
            posted.push(post_ack(
                &mut conn,
                &state.settings,
                &AckMessageRequest {
                    agent: &agent,
                    message_id,
                    body: &ack_body,
                    has_sse_subscribers,
                },
            )?);
        }
        Ok::<_, anyhow::Error>(posted)
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    let acked_ids: Vec<String> = posted
        .into_iter()
        .map(|posted| posted.acked_message_id)
        .collect();

    Ok(Json(serde_json::json!({
        "acked": acked_ids.len(),
        "message_ids": acked_ids,
    })))
}

// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Channel HTTP handlers
// ---------------------------------------------------------------------------

// --- POST /channels/direct/:agent_id  /  GET /channels/direct/:agent_id ---

/// Request body for `POST /channels/direct/:agent_id`.
#[derive(Debug, Deserialize)]
pub(crate) struct HttpDirectSendRequest {
    pub(crate) sender: String,
    pub(crate) body: String,
    #[serde(default = "default_direct_topic")]
    pub(crate) topic: String,
    #[serde(default)]
    pub(crate) thread_id: Option<String>,
    #[serde(default)]
    pub(crate) tags: Vec<String>,
}

fn default_direct_topic() -> String {
    "direct".to_owned()
}

async fn http_direct_send_handler(
    State(state): State<AppState>,
    Path(recipient): Path<String>,
    payload: Result<Json<HttpDirectSendRequest>, JsonRejection>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let Json(req) = payload.map_err(json_rejection_to_400)?;
    ensure_writes_allowed(&state, "direct send").await?;
    let sender = req.sender.trim().to_owned();
    let recipient = recipient.trim().to_owned();
    let body = req.body.trim().to_owned();
    if sender.is_empty() {
        return Err(bad_request("sender must not be empty"));
    }
    if recipient.is_empty() {
        return Err(bad_request("recipient must not be empty"));
    }
    if body.is_empty() {
        return Err(bad_request("body must not be empty"));
    }
    let topic = req.topic;
    let thread_id = req.thread_id;
    let tags = req.tags;

    let msg = tokio::task::spawn_blocking(move || {
        ops_post_direct(
            &state.settings,
            &PostDirectRequest {
                from_agent: &sender,
                to_agent: &recipient,
                topic: &topic,
                body: &body,
                thread_id: thread_id.as_deref(),
                tags: &tags,
            },
        )
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok((
        StatusCode::OK,
        Json(serde_json::to_value(&msg).unwrap_or_default()),
    ))
}

#[derive(Debug, Deserialize)]
struct HttpDirectReadQuery {
    agent: String,
    #[serde(default = "default_limit")]
    limit: usize,
}

async fn http_direct_read_handler(
    State(state): State<AppState>,
    Path(other): Path<String>,
    Query(params): Query<HttpDirectReadQuery>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let agent_a = params.agent;
    let limit = params.limit.clamp(1, 500);

    let msgs = tokio::task::spawn_blocking(move || {
        ops_read_direct(
            &state.settings,
            &ReadDirectRequest {
                agent_a: &agent_a,
                agent_b: &other,
                limit,
            },
        )
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok(Json(serde_json::to_value(&msgs).unwrap_or_default()))
}

// --- POST /channels/groups  /  GET /channels/groups ------------------------

/// Request body for `POST /channels/groups`.
#[derive(Debug, Deserialize)]
pub(crate) struct HttpCreateGroupRequest {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) members: Vec<String>,
    pub(crate) created_by: String,
}

async fn http_create_group_handler(
    State(state): State<AppState>,
    payload: Result<Json<HttpCreateGroupRequest>, JsonRejection>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let Json(req) = payload.map_err(json_rejection_to_400)?;
    ensure_writes_allowed(&state, "group creation").await?;
    let name = req.name.trim().to_owned();
    if name.is_empty() {
        return Err(bad_request("name must not be empty"));
    }
    let members = req.members;
    let created_by = req.created_by;

    let info = tokio::task::spawn_blocking(move || {
        ops_create_group(
            &state.settings,
            &CreateGroupRequest {
                name: &name,
                members: &members,
                created_by: &created_by,
            },
        )
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok((
        StatusCode::OK,
        Json(serde_json::to_value(&info).unwrap_or_default()),
    ))
}

async fn http_list_groups_handler(
    State(state): State<AppState>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let groups = tokio::task::spawn_blocking(move || ops_list_groups(&state.settings))
        .await
        .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
        .map_err(internal_error)?;

    Ok(Json(serde_json::to_value(&groups).unwrap_or_default()))
}

// --- POST /channels/groups/:name/messages  /  GET /channels/groups/:name/messages

/// Request body for `POST /channels/groups/:name/messages`.
#[derive(Debug, Deserialize)]
pub(crate) struct HttpGroupSendRequest {
    pub(crate) sender: String,
    pub(crate) body: String,
    #[serde(default = "default_group_topic")]
    pub(crate) topic: String,
    #[serde(default)]
    pub(crate) thread_id: Option<String>,
}

fn default_group_topic() -> String {
    "group".to_owned()
}

async fn http_group_send_handler(
    State(state): State<AppState>,
    Path(group_name): Path<String>,
    payload: Result<Json<HttpGroupSendRequest>, JsonRejection>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let Json(req) = payload.map_err(json_rejection_to_400)?;
    ensure_writes_allowed(&state, "group send").await?;
    let sender = req.sender.trim().to_owned();
    let body = req.body.trim().to_owned();
    if sender.is_empty() {
        return Err(bad_request("sender must not be empty"));
    }
    if body.is_empty() {
        return Err(bad_request("body must not be empty"));
    }
    let topic = req.topic;
    let thread_id = req.thread_id;

    let msg = tokio::task::spawn_blocking(move || {
        ops_post_group(
            &state.settings,
            &PostGroupRequest {
                group: &group_name,
                from_agent: &sender,
                topic: &topic,
                body: &body,
                thread_id: thread_id.as_deref(),
            },
        )
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok((
        StatusCode::OK,
        Json(serde_json::to_value(&msg).unwrap_or_default()),
    ))
}

#[derive(Debug, Deserialize)]
struct HttpGroupReadQuery {
    #[serde(default = "default_limit")]
    limit: usize,
}

async fn http_group_read_handler(
    State(state): State<AppState>,
    Path(group_name): Path<String>,
    Query(params): Query<HttpGroupReadQuery>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let limit = params.limit.clamp(1, 500);

    let msgs = tokio::task::spawn_blocking(move || {
        ops_read_group(
            &state.settings,
            &ReadGroupRequest {
                group: &group_name,
                limit,
            },
        )
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok(Json(serde_json::to_value(&msgs).unwrap_or_default()))
}

// --- POST /channels/escalate -----------------------------------------------

/// Request body for `POST /channels/escalate`.
#[derive(Debug, Deserialize)]
pub(crate) struct HttpEscalateRequest {
    pub(crate) sender: String,
    pub(crate) body: String,
    #[serde(default)]
    pub(crate) thread_id: Option<String>,
    #[serde(default)]
    pub(crate) tags: Vec<String>,
}

async fn http_escalate_handler(
    State(state): State<AppState>,
    payload: Result<Json<HttpEscalateRequest>, JsonRejection>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let Json(req) = payload.map_err(json_rejection_to_400)?;
    ensure_writes_allowed(&state, "escalation").await?;
    let sender = req.sender.trim().to_owned();
    let body = req.body.trim().to_owned();
    if sender.is_empty() {
        return Err(bad_request("sender must not be empty"));
    }
    if body.is_empty() {
        return Err(bad_request("body must not be empty"));
    }
    let thread_id = req.thread_id;
    let tags = req.tags;

    let msg = tokio::task::spawn_blocking(move || {
        ops_post_escalation(
            &state.settings,
            &EscalateRequest {
                from_agent: &sender,
                body: &body,
                thread_id: thread_id.as_deref(),
                tags: &tags,
            },
        )
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok((
        StatusCode::OK,
        Json(serde_json::to_value(&msg).unwrap_or_default()),
    ))
}

// --- POST /channels/arbitrate/:resource  /  GET /channels/arbitrate/:resource

/// Request body for `POST /channels/arbitrate/:resource`.
#[derive(Debug, Deserialize)]
pub(crate) struct HttpClaimRequest {
    pub(crate) agent: String,
    #[serde(default = "default_priority_argument")]
    pub(crate) priority_argument: String,
    #[serde(default = "default_claim_mode")]
    pub(crate) mode: String,
    #[serde(default)]
    pub(crate) namespace: Option<String>,
    #[serde(default)]
    pub(crate) scope_kind: Option<String>,
    #[serde(default)]
    pub(crate) scope_path: Option<String>,
    #[serde(default)]
    pub(crate) repo_scopes: Vec<String>,
    #[serde(default)]
    pub(crate) thread_id: Option<String>,
    #[serde(default = "default_claim_ttl_seconds")]
    pub(crate) lease_ttl_seconds: u64,
    /// Resource visibility scope: `"repo"` or `"machine"`.
    /// When absent, auto-detection applies based on the resource name.
    #[serde(default)]
    pub(crate) scope: Option<String>,
}

fn default_priority_argument() -> String {
    "first-edit required".to_owned()
}

fn default_claim_mode() -> String {
    "exclusive".to_owned()
}

fn default_claim_ttl_seconds() -> u64 {
    3600
}

async fn http_claim_handler(
    State(state): State<AppState>,
    Path(resource): Path<String>,
    payload: Result<Json<HttpClaimRequest>, JsonRejection>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let Json(req) = payload.map_err(json_rejection_to_400)?;
    ensure_writes_allowed(&state, "claim").await?;
    let agent = req.agent.trim().to_owned();
    if agent.is_empty() {
        return Err(bad_request("agent must not be empty"));
    }
    let priority_argument = req.priority_argument;
    let mode = req.mode;
    let namespace = req.namespace;
    let scope_kind = req.scope_kind;
    let scope_path = req.scope_path;
    let repo_scopes = req.repo_scopes;
    let thread_id = req.thread_id;
    let lease_ttl_seconds = req.lease_ttl_seconds;
    let parsed_scope = req
        .scope
        .as_deref()
        .map(parse_resource_scope)
        .transpose()
        .map_err(|e| bad_request(e.to_string()))?;

    let claim = tokio::task::spawn_blocking(move || {
        ops_claim_resource(
            &state.settings,
            &ClaimResourceRequest {
                resource: &resource,
                agent: &agent,
                reason: &priority_argument,
                mode: &mode,
                namespace: namespace.as_deref(),
                scope_kind: scope_kind.as_deref(),
                scope_path: scope_path.as_deref(),
                repo_scopes: &repo_scopes,
                thread_id: thread_id.as_deref(),
                lease_ttl_seconds,
                scope: parsed_scope,
            },
        )
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok((
        StatusCode::OK,
        Json(serde_json::to_value(&claim).unwrap_or_default()),
    ))
}

#[derive(Debug, Deserialize)]
pub(crate) struct HttpRenewClaimRequest {
    pub(crate) agent: String,
    #[serde(default = "default_claim_ttl_seconds")]
    pub(crate) lease_ttl_seconds: u64,
}

async fn http_renew_claim_handler(
    State(state): State<AppState>,
    Path(resource): Path<String>,
    payload: Result<Json<HttpRenewClaimRequest>, JsonRejection>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let Json(req) = payload.map_err(json_rejection_to_400)?;
    ensure_writes_allowed(&state, "claim renewal").await?;
    let agent = req.agent.trim().to_owned();
    if agent.is_empty() {
        return Err(bad_request("agent must not be empty"));
    }

    let lease_ttl_seconds = req.lease_ttl_seconds;
    let claim = tokio::task::spawn_blocking(move || {
        ops_renew_claim(
            &state.settings,
            &RenewClaimRequest {
                resource: &resource,
                agent: &agent,
                lease_ttl_seconds,
            },
        )
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok(Json(serde_json::to_value(&claim).unwrap_or_default()))
}

#[derive(Debug, Deserialize)]
pub(crate) struct HttpReleaseClaimRequest {
    pub(crate) agent: String,
}

async fn http_release_claim_handler(
    State(state): State<AppState>,
    Path(resource): Path<String>,
    payload: Result<Json<HttpReleaseClaimRequest>, JsonRejection>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let Json(req) = payload.map_err(json_rejection_to_400)?;
    ensure_writes_allowed(&state, "claim release").await?;
    let agent = req.agent.trim().to_owned();
    if agent.is_empty() {
        return Err(bad_request("agent must not be empty"));
    }

    let arbitration = tokio::task::spawn_blocking(move || {
        ops_release_claim(
            &state.settings,
            &ReleaseClaimRequest {
                resource: &resource,
                agent: &agent,
            },
        )
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok(Json(serde_json::to_value(&arbitration).unwrap_or_default()))
}

async fn http_arbitration_state_handler(
    State(state): State<AppState>,
    Path(resource): Path<String>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let state_data =
        tokio::task::spawn_blocking(move || ops_get_arbitration_state(&state.settings, &resource))
            .await
            .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
            .map_err(internal_error)?;

    Ok(Json(serde_json::to_value(&state_data).unwrap_or_default()))
}

// --- GET /claims (#78) ------------------------------------------------------

/// Query parameters for `GET /claims`.
#[derive(Debug, Deserialize)]
pub(crate) struct HttpListClaimsQuery {
    resource: Option<String>,
    status: Option<String>,
}

/// List ownership claims with optional `resource`/`status` filters.
///
/// Added for #78: the CLI's `agent-bus claims` and the `claims` MCP-adjacent
/// tooling previously had no HTTP route at all, so a remote-configured
/// client silently fell back to reading its own local Redis instead of the
/// authoritative hub. This mirrors `agent-bus claims`'s local output shape
/// (`{"claims": [...], "count": N}`) so CLI output is identical whether
/// routed locally or through this endpoint.
async fn http_list_claims_handler(
    State(state): State<AppState>,
    Query(params): Query<HttpListClaimsQuery>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let claims = tokio::task::spawn_blocking(move || {
        ops_list_claims(
            &state.settings,
            &ListClaimsRequest {
                resource: params.resource.as_deref(),
                status: params.status.as_deref(),
            },
        )
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok(Json(
        serde_json::json!({"claims": claims, "count": claims.len()}),
    ))
}

// --- PUT /channels/arbitrate/:resource/resolve -----------------------------

/// Request body for `PUT /channels/arbitrate/:resource/resolve`.
#[derive(Debug, Deserialize)]
pub(crate) struct HttpResolveRequest {
    pub(crate) winner: String,
    #[serde(default = "default_resolve_reason")]
    pub(crate) reason: String,
    #[serde(default = "default_resolved_by")]
    pub(crate) resolved_by: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct HttpKnockRequest {
    pub(crate) sender: String,
    pub(crate) recipient: String,
    #[serde(default = "default_knock_body")]
    pub(crate) body: String,
    #[serde(default)]
    pub(crate) thread_id: Option<String>,
    #[serde(default)]
    pub(crate) tags: Vec<String>,
    #[serde(default = "default_knock_request_ack")]
    pub(crate) request_ack: bool,
}

fn default_knock_body() -> String {
    "check the bus".to_owned()
}

fn default_knock_request_ack() -> bool {
    true
}

async fn http_knock_handler(
    State(state): State<AppState>,
    payload: Result<Json<HttpKnockRequest>, JsonRejection>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let Json(req) = payload.map_err(json_rejection_to_400)?;
    ensure_writes_allowed(&state, "knock").await?;
    let sender = req.sender.trim().to_owned();
    let recipient = req.recipient.trim().to_owned();
    if sender.is_empty() {
        return Err(bad_request("sender must not be empty"));
    }
    if recipient.is_empty() {
        return Err(bad_request("recipient must not be empty"));
    }
    if req.body.trim().is_empty() {
        return Err(bad_request("body must not be empty"));
    }

    let metadata = knock_metadata(req.request_ack);
    let posted = tokio::task::spawn_blocking(move || {
        let mut conn = state.redis.get_connection()?;
        post_message(
            &mut conn,
            &state.settings,
            &PostMessageRequest {
                sender: &sender,
                recipient: &recipient,
                topic: "knock",
                body: &req.body,
                thread_id: req.thread_id.as_deref(),
                tags: &req.tags,
                priority: "urgent",
                request_ack: req.request_ack,
                reply_to: None,
                metadata: &metadata,
                has_sse_subscribers: state.sse_subscriber_count.any(),
            },
        )
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok((
        StatusCode::OK,
        Json(serde_json::to_value(&posted).unwrap_or_default()),
    ))
}

fn default_resolve_reason() -> String {
    "resolved by orchestrator".to_owned()
}

fn default_resolved_by() -> String {
    "orchestrator".to_owned()
}

async fn http_resolve_handler(
    State(state): State<AppState>,
    Path(resource): Path<String>,
    payload: Result<Json<HttpResolveRequest>, JsonRejection>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let Json(req) = payload.map_err(json_rejection_to_400)?;
    ensure_writes_allowed(&state, "claim resolution").await?;
    let winner = req.winner.trim().to_owned();
    if winner.is_empty() {
        return Err(bad_request("winner must not be empty"));
    }
    let reason = req.reason;
    let resolved_by = req.resolved_by;

    let arbitration = tokio::task::spawn_blocking(move || {
        ops_resolve_claim(
            &state.settings,
            &ResolveClaimRequest {
                resource: &resource,
                winner: &winner,
                reason: &reason,
                resolved_by: &resolved_by,
            },
        )
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok(Json(serde_json::to_value(&arbitration).unwrap_or_default()))
}

// --- GET /channels/summary -------------------------------------------------

async fn http_channel_summary_handler(
    State(state): State<AppState>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let summary = tokio::task::spawn_blocking(move || ops_channel_summary(&state.settings))
        .await
        .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
        .map_err(internal_error)?;

    Ok(Json(serde_json::to_value(&summary).unwrap_or_default()))
}

// ---------------------------------------------------------------------------
// Inventory HTTP handler
// ---------------------------------------------------------------------------

/// Query parameters for `GET /inventory`.
#[derive(Debug, Deserialize, Default)]
struct InventoryQuery {
    /// When set, returns the repo-scoped view (agents + claims).
    repo: Option<String>,
}

/// `GET /inventory` — list active repos/sessions, or drill into a specific repo.
async fn http_inventory_handler(
    State(state): State<AppState>,
    Query(params): Query<InventoryQuery>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    use agent_bus_core::ops::inventory::{list_active_repos_and_sessions, repo_inventory};

    let result = tokio::task::spawn_blocking(move || {
        let mut conn = state.redis.get_connection()?;
        if let Some(ref repo_name) = params.repo {
            let inv = repo_inventory(&mut conn, &state.settings, repo_name)?;
            serde_json::to_value(&inv).map_err(|e| anyhow::anyhow!("serialize: {e}"))
        } else {
            let inv = list_active_repos_and_sessions(&mut conn, &state.settings)?;
            serde_json::to_value(&inv).map_err(|e| anyhow::anyhow!("serialize: {e}"))
        }
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok(Json(result))
}

// ---------------------------------------------------------------------------
// Token estimation and context compaction HTTP handlers
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct HttpTokenCountRequest {
    text: String,
}

async fn http_token_count_handler(
    payload: Result<Json<HttpTokenCountRequest>, JsonRejection>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let Json(req) = payload.map_err(json_rejection_to_400)?;
    let (characters, estimated_tokens) = tokio::task::spawn_blocking(move || {
        let chars = req.text.chars().count();
        let tokens = agent_bus_core::token::estimate_tokens(&req.text);
        (chars, tokens)
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?;

    Ok(Json(serde_json::json!({
        "characters": characters,
        "estimated_tokens": estimated_tokens,
    })))
}

#[derive(Debug, Deserialize)]
struct HttpCompactContextRequest {
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    session: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    thread_id: Option<String>,
    #[serde(default = "default_since_minutes")]
    since_minutes: u64,
    #[serde(default = "default_max_tokens")]
    max_tokens: usize,
}

fn default_max_tokens() -> usize {
    4000
}

async fn http_compact_context_handler(
    State(state): State<AppState>,
    payload: Result<Json<HttpCompactContextRequest>, JsonRejection>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let Json(req) = payload.map_err(json_rejection_to_400)?;
    let since = req.since_minutes.min(MAX_HISTORY_MINUTES);
    let max_tokens = req.max_tokens;
    let agent = req.agent;
    let repo = req.repo;
    let session = req.session;
    let tags = req.tags;
    let thread_id = req.thread_id;
    let settings = Arc::clone(&state.settings);

    let result = tokio::task::spawn_blocking(move || {
        let mut conn = state.redis.get_connection()?;
        ops_compact_context(
            &mut conn,
            &settings,
            &CompactContextRequest {
                agent: agent.as_deref(),
                filters: MessageFilters {
                    repo: repo.as_deref(),
                    session: session.as_deref(),
                    tags: &tags,
                    thread_id: thread_id.as_deref(),
                    topic: None,
                },
                since_minutes: since,
                max_tokens,
            },
        )
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok(Json(serde_json::Value::Array(result.messages)))
}

// ---------------------------------------------------------------------------
// Session summary HTTP handler
// ---------------------------------------------------------------------------

fn default_summary_limit() -> usize {
    10_000
}

fn default_summary_since_minutes() -> u64 {
    10_080
}

/// Query parameters for `GET /session-summary`.
#[derive(Debug, Deserialize)]
struct HttpSessionSummaryQuery {
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    session: Option<String>,
    #[serde(default = "default_summary_since_minutes")]
    since_minutes: u64,
    #[serde(default = "default_summary_limit")]
    limit: usize,
}

async fn http_session_summary_handler(
    State(state): State<AppState>,
    Query(query): Query<HttpSessionSummaryQuery>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let since = query.since_minutes.min(MAX_HISTORY_MINUTES);
    let limit = query.limit.min(50_000);
    let agent = query.agent;
    let repo = query.repo;
    let session = query.session;
    let settings = Arc::clone(&state.settings);

    let summary = tokio::task::spawn_blocking(move || {
        ops_summarize_session(
            &settings,
            &SummarizeSessionRequest {
                agent: agent.as_deref(),
                repo: repo.as_deref(),
                session: session.as_deref(),
                since_minutes: since,
                limit,
            },
        )
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok(Json(serde_json::to_value(&summary).unwrap_or_default()))
}

// ---------------------------------------------------------------------------
// Thread summary HTTP handler
// ---------------------------------------------------------------------------

/// Query parameters for `GET /thread-summary`.
#[derive(Debug, Deserialize)]
struct HttpThreadSummaryQuery {
    thread_id: String,
    #[serde(default = "default_summary_since_minutes")]
    since_minutes: u64,
    #[serde(default = "default_summary_limit")]
    limit: usize,
}

async fn http_thread_summary_handler(
    State(state): State<AppState>,
    Query(query): Query<HttpThreadSummaryQuery>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let since = query.since_minutes.min(MAX_HISTORY_MINUTES);
    let limit = query.limit.min(50_000);
    let thread_id = query.thread_id;
    let settings = Arc::clone(&state.settings);

    let summary = tokio::task::spawn_blocking(move || {
        ops_summarize_thread(
            &settings,
            &SummarizeThreadRequest {
                thread_id: &thread_id,
                since_minutes: since,
                limit,
            },
        )
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok(Json(serde_json::to_value(&summary).unwrap_or_default()))
}

// ---------------------------------------------------------------------------
// Thread compact HTTP handler
// ---------------------------------------------------------------------------

/// Request body for `POST /compact-thread`.
#[derive(Debug, Deserialize)]
struct HttpCompactThreadRequest {
    thread_id: String,
    #[serde(default = "default_max_tokens")]
    token_budget: usize,
    #[serde(default = "default_since_minutes")]
    since_minutes: u64,
    #[serde(default = "default_compact_thread_limit")]
    limit: usize,
}

fn default_compact_thread_limit() -> usize {
    500
}

async fn http_compact_thread_handler(
    State(state): State<AppState>,
    payload: Result<Json<HttpCompactThreadRequest>, JsonRejection>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let Json(req) = payload.map_err(json_rejection_to_400)?;
    let since = req.since_minutes.min(MAX_HISTORY_MINUTES);
    let token_budget = req.token_budget;
    let limit = req.limit.min(50_000);
    let thread_id = req.thread_id;
    let settings = Arc::clone(&state.settings);

    let result = tokio::task::spawn_blocking(move || {
        let mut conn = state.redis.get_connection()?;
        ops_compact_thread(
            &mut conn,
            &settings,
            &CompactThreadRequest {
                thread_id: &thread_id,
                token_budget,
                since_minutes: since,
                limit,
            },
        )
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok(Json(serde_json::json!({
        "messages": result.messages,
        "token_count": result.token_count,
        "truncated": result.truncated,
    })))
}

// ---------------------------------------------------------------------------
// Orchestrator summary HTTP handler
// ---------------------------------------------------------------------------

/// Query parameters for `GET /orchestrator-summary`.
#[derive(Debug, Deserialize)]
struct HttpOrchestratorSummaryQuery {
    /// Agent whose inbox to summarise (required).
    agent: String,
    /// Optional cursor to resume from (if omitted, uses the stored cursor).
    #[serde(default)]
    cursor: Option<String>,
}

/// Return a token-efficient orchestrator summary of what changed since last
/// poll for the given agent.
///
/// Categorises new notifications by topic and returns counts + changed entity
/// names rather than full message bodies.
async fn http_orchestrator_summary_handler(
    State(state): State<AppState>,
    Query(query): Query<HttpOrchestratorSummaryQuery>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    if query.agent.trim().is_empty() {
        return Err(bad_request("agent query parameter is required"));
    }
    let agent = query.agent;
    let cursor = query.cursor;

    let summary = tokio::task::spawn_blocking(move || {
        let mut conn = state.redis.get_connection()?;
        ops_orchestrator_summary(&mut conn, &agent, cursor.as_deref())
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok(Json(serde_json::to_value(&summary).unwrap_or_default()))
}

// ---------------------------------------------------------------------------
// Resource events HTTP handler
// ---------------------------------------------------------------------------

/// Query parameters for `GET /resource-events/:resource_id`.
#[derive(Debug, Deserialize)]
struct HttpResourceEventsQuery {
    /// Only return events after this stream ID.
    #[serde(default)]
    since: Option<String>,
    /// Maximum number of events to return (default 100, max 1000).
    #[serde(default = "default_resource_events_limit")]
    limit: usize,
}

fn default_resource_events_limit() -> usize {
    100
}

/// List resource lifecycle events (claimed, renewed, released, resolved,
/// contested) for a specific resource.
async fn http_resource_events_handler(
    State(state): State<AppState>,
    Path(resource_id): Path<String>,
    Query(query): Query<HttpResourceEventsQuery>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let limit = query.limit.min(1000);
    let since = query.since;

    let events = tokio::task::spawn_blocking(move || {
        let mut conn = state.redis.get_connection()?;
        redis_list_resource_events(&mut conn, &resource_id, since.as_deref(), limit)
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok(Json(serde_json::to_value(&events).unwrap_or_default()))
}

// ---------------------------------------------------------------------------
// Task queue HTTP handlers
// ---------------------------------------------------------------------------

/// Request body for `POST /tasks/:agent`.
///
/// The `task` field is required and becomes the card body.  All other fields
/// are optional; when omitted the card is created with sensible defaults
/// (priority `"normal"`, `created_by` `"http"`, etc.).
#[derive(Debug, Deserialize)]
struct HttpPushTaskRequest {
    task: String,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default = "default_push_priority")]
    priority: String,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    depends_on: Vec<String>,
    #[serde(default)]
    reply_to: Option<String>,
    #[serde(default = "default_push_created_by")]
    created_by: String,
}

fn default_push_priority() -> String {
    "normal".to_owned()
}

fn default_push_created_by() -> String {
    "http".to_owned()
}

/// Query parameters for `GET /tasks/:agent`.
#[derive(Debug, Deserialize)]
struct HttpPeekTasksQuery {
    #[serde(default = "default_peek_limit")]
    limit: usize,
}

fn default_peek_limit() -> usize {
    10
}

/// `POST /tasks/:agent` — push a structured task card to an agent's queue.
///
/// Request body: `{"task": "<payload>", ...optional card fields...}`.
/// Backward compatible: `{"task": "do something"}` still works, creating a
/// card with default metadata.
///
/// Response: the created `TaskCard` JSON.
async fn http_push_task_handler(
    State(state): State<AppState>,
    Path(agent): Path<String>,
    payload: Result<Json<HttpPushTaskRequest>, JsonRejection>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let Json(req) = payload.map_err(json_rejection_to_400)?;
    ensure_writes_allowed(&state, "task push").await?;
    let task = req.task.trim().to_owned();
    if task.is_empty() {
        return Err(bad_request("task must not be empty"));
    }
    if agent.trim().is_empty() {
        return Err(bad_request("agent must not be empty"));
    }

    let card = tokio::task::spawn_blocking(move || {
        ops_push_task_card(
            &state.settings,
            &PushTaskCardRequest {
                agent: &agent,
                body: &task,
                created_by: &req.created_by,
                priority: &req.priority,
                repo: req.repo.as_deref(),
                paths: &[],
                depends_on: &req.depends_on,
                reply_to: req.reply_to.as_deref(),
                tags: &req.tags,
            },
        )
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok(Json(serde_json::to_value(&card).unwrap_or_default()))
}

/// `GET /tasks/:agent` — peek at pending tasks as `TaskCard` objects.
///
/// Query params: `?limit=10` (default 10; `0` returns all).
/// Response: `{"agent": "<id>", "tasks": [...TaskCard...], "count": N, "queue_length": N}`.
///
/// `count` is the number of tasks returned (bounded by `limit`).
/// `queue_length` is the total number of pending tasks in the queue.
/// Legacy plain-string entries are wrapped in minimal `TaskCard` objects.
async fn http_peek_tasks_handler(
    State(state): State<AppState>,
    Path(agent): Path<String>,
    Query(params): Query<HttpPeekTasksQuery>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    if agent.trim().is_empty() {
        return Err(bad_request("agent must not be empty"));
    }
    let limit = params.limit;
    let agent_clone = agent.clone();

    let (cards, queue_length) = tokio::task::spawn_blocking(move || {
        let cards = ops_peek_task_cards(&state.settings, &agent_clone, limit)?;
        let queue_length = ops_task_queue_length(&state.settings, &agent_clone)?;
        Ok::<_, anyhow::Error>((cards, queue_length))
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    let count = cards.len();
    Ok(Json(
        serde_json::to_value(serde_json::json!({
            "agent": agent,
            "tasks": cards,
            "count": count,
            "queue_length": queue_length,
        }))
        .unwrap_or_default(),
    ))
}

/// `DELETE /tasks/:agent` — pop and consume the next task as a `TaskCard`.
///
/// Response: the `TaskCard` JSON, or `{"agent": "<id>", "task": null}` when
/// the queue is empty. Legacy plain-string entries are wrapped in minimal
/// `TaskCard` objects.
async fn http_pull_task_handler(
    State(state): State<AppState>,
    Path(agent): Path<String>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    ensure_writes_allowed(&state, "task pull").await?;
    if agent.trim().is_empty() {
        return Err(bad_request("agent must not be empty"));
    }
    let agent_clone = agent.clone();

    let card =
        tokio::task::spawn_blocking(move || ops_pull_task_card(&state.settings, &agent_clone))
            .await
            .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
            .map_err(internal_error)?;

    match card {
        Some(c) => Ok(Json(serde_json::to_value(&c).unwrap_or_default())),
        None => Ok(Json(serde_json::json!({"agent": agent, "task": null}))),
    }
}

// ---------------------------------------------------------------------------
// GET /dashboard — monitoring web dashboard
// ---------------------------------------------------------------------------

/// Render a self-contained HTML monitoring dashboard with auto-refresh.
///
/// The page is fully self-contained (no external CSS/JS) and refreshes every
/// 10 seconds via a `setInterval` call that re-fetches `/presence` and
/// `/messages` from the live server.
///
/// # Errors
///
/// Returns an internal-server error when the health spawn-blocking call fails.
pub(crate) async fn http_dashboard_handler(State(state): State<AppState>) -> impl IntoResponse {
    let pool = state.redis.clone();
    let settings = Arc::clone(&state.settings);
    let health = tokio::task::spawn_blocking(move || ops_health(&settings, Some(&pool)))
        .await
        .unwrap_or_else(|_| agent_bus_core::redis_bus::health_error_fallback());

    axum::response::Html(generate_dashboard_html(&health))
}

pub(crate) async fn http_support_handler() -> impl IntoResponse {
    axum::response::Html(generate_support_html())
}

fn generate_support_html() -> String {
    r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>agent-bus support</title>
  <style>
    body { font-family: system-ui, sans-serif; margin: 2rem; max-width: 960px; line-height: 1.5; }
    code, pre { background: #f4f4f4; border-radius: 4px; }
    code { padding: 0.1rem 0.25rem; }
    pre { padding: 0.75rem; overflow-x: auto; }
  </style>
</head>
<body>
  <h1>agent-bus support</h1>
  <p>This page is served locally by agent-bus and does not require internet access.</p>
  <h2>Health checks</h2>
  <pre>agent-bus health --encoding compact
curl http://localhost:8400/health</pre>
  <h2>Loopback defaults</h2>
  <pre>AGENT_BUS_REDIS_URL=redis://127.0.0.1:6380/0
AGENT_BUS_DATABASE_URL=postgresql://postgres@127.0.0.1:5300/redis_backend
AGENT_BUS_SERVER_URL=http://localhost:8400</pre>
  <p>Use <code>127.0.0.1</code> for Redis/PostgreSQL when those backends are IPv4-only.
  Use bracketed IPv6 literals such as <code>http://[::1]:8400</code> when testing IPv6.</p>
  <h2>Recovery</h2>
  <pre>agent-bus service --action pause --reason "maintenance"
agent-bus service --action flush --reason "maintenance"
agent-bus service --action restart --timeout-seconds 30</pre>
  <h2>Remote access</h2>
  <p>Remote HTTP access requires <code>AGENT_BUS_ALLOW_REMOTE=true</code> and
  <code>AGENT_BUS_AUTH_TOKEN</code>. Prefer stable hostnames over numeric LAN IPs.</p>
</body>
</html>"#
        .to_owned()
}

/// Generate the self-contained dashboard HTML string from a [`Health`] snapshot.
///
/// Static health values (Redis status, PG status, stream length, counts) are
/// inlined server-side.  Agent presence and recent messages are fetched by
/// client-side JavaScript every 10 seconds so the page stays live without a
/// full reload.
#[expect(
    clippy::too_many_lines,
    reason = "HTML template — splitting it would hurt readability without improving correctness"
)]
fn generate_dashboard_html(health: &agent_bus_core::models::Health) -> String {
    let redis_class = if health.ok { "ok" } else { "err" };
    let redis_status = if health.ok { "Connected" } else { "Error" };
    let pg_ok = health.database_ok.unwrap_or(false);
    let pg_class = if pg_ok { "ok" } else { "err" };
    let pg_status = if pg_ok { "Connected" } else { "Unavailable" };
    let stream_length = health.stream_length.unwrap_or(0);
    let pg_count = health.pg_message_count.unwrap_or(0);
    let pg_presence = health.pg_presence_count.unwrap_or(0);
    let writes_queued = health.pg_writes_queued.unwrap_or(0);
    let writes_done = health.pg_writes_completed.unwrap_or(0);
    let write_errors = health.pg_write_errors.unwrap_or(0);

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Agent Hub Dashboard</title>
<style>
*{{box-sizing:border-box;margin:0;padding:0}}
body{{font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,sans-serif;background:#0d1117;color:#c9d1d9;padding:20px;font-size:14px}}
h1{{color:#58a6ff;margin-bottom:16px;font-size:22px;font-weight:600}}
.subtitle{{color:#8b949e;font-size:12px;margin-bottom:20px}}
.grid{{display:grid;grid-template-columns:repeat(auto-fit,minmax(280px,1fr));gap:16px;margin-bottom:20px}}
.card{{background:#161b22;border:1px solid #30363d;border-radius:8px;padding:16px}}
.card h2{{color:#f0883e;font-size:11px;text-transform:uppercase;letter-spacing:.08em;margin-bottom:12px;font-weight:600}}
.stat{{display:flex;justify-content:space-between;align-items:center;padding:4px 0;border-bottom:1px solid #21262d}}
.stat:last-child{{border-bottom:none}}
.stat-label{{color:#8b949e}}
.stat-value{{font-weight:500;font-variant-numeric:tabular-nums}}
.ok{{color:#3fb950}}
.err{{color:#f85149}}
.warn{{color:#d29922}}
.section{{background:#161b22;border:1px solid #30363d;border-radius:8px;padding:16px;margin-bottom:16px}}
.section h2{{color:#f0883e;font-size:11px;text-transform:uppercase;letter-spacing:.08em;margin-bottom:12px;font-weight:600;display:flex;justify-content:space-between;align-items:center}}
.refresh-ts{{color:#8b949e;font-weight:400;font-size:10px;text-transform:none;letter-spacing:0}}
table{{width:100%;border-collapse:collapse;font-size:13px}}
th{{color:#58a6ff;text-align:left;padding:6px 8px;border-bottom:2px solid #30363d;font-weight:600;font-size:11px;text-transform:uppercase}}
td{{padding:5px 8px;border-bottom:1px solid #21262d;vertical-align:top;max-width:300px;overflow:hidden;text-overflow:ellipsis;white-space:nowrap}}
tr:last-child td{{border-bottom:none}}
tr:hover td{{background:#1c2128}}
.badge{{display:inline-block;padding:1px 7px;border-radius:12px;font-size:10px;font-weight:600;text-transform:uppercase}}
.badge-online{{background:#0d4a1f;color:#3fb950;border:1px solid #238636}}
.badge-busy{{background:#4a2c0a;color:#d29922;border:1px solid #9e6a03}}
.badge-offline{{background:#1c1c1c;color:#8b949e;border:1px solid #30363d}}
.badge-critical{{background:#490202;color:#f85149;border:1px solid #da3633}}
.badge-high{{background:#4a2c0a;color:#d29922;border:1px solid #9e6a03}}
.badge-medium{{background:#1a2f1a;color:#3fb950;border:1px solid #238636}}
.badge-low{{background:#1c2128;color:#8b949e;border:1px solid #30363d}}
.spinner{{display:inline-block;width:10px;height:10px;border:2px solid #30363d;border-top-color:#58a6ff;border-radius:50%;animation:spin .8s linear infinite;margin-right:6px}}
@keyframes spin{{to{{transform:rotate(360deg)}}}}
.empty{{color:#8b949e;text-align:center;padding:20px;font-style:italic}}
</style>
</head>
<body>
<h1>Agent Hub Dashboard</h1>
<p class="subtitle">Live view — auto-refreshes every 10 s &nbsp;|&nbsp; Data from Redis (realtime) + PostgreSQL (durable)</p>

<div class="grid">
  <div class="card">
    <h2>System Health</h2>
    <div class="stat"><span class="stat-label">Redis</span><span class="stat-value {redis_class}">{redis_status}</span></div>
    <div class="stat"><span class="stat-label">PostgreSQL</span><span class="stat-value {pg_class}">{pg_status}</span></div>
    <div class="stat"><span class="stat-label">Redis stream length</span><span class="stat-value">{stream_length}</span></div>
    <div class="stat"><span class="stat-label">PG messages</span><span class="stat-value">{pg_count}</span></div>
    <div class="stat"><span class="stat-label">PG presence events</span><span class="stat-value">{pg_presence}</span></div>
  </div>
  <div class="card">
    <h2>PG Write-Through</h2>
    <div class="stat"><span class="stat-label">Writes queued</span><span class="stat-value">{writes_queued}</span></div>
    <div class="stat"><span class="stat-label">Writes completed</span><span class="stat-value">{writes_done}</span></div>
    <div class="stat"><span class="stat-label">Write errors</span><span class="stat-value {err_class}">{write_errors}</span></div>
    <div class="stat"><span class="stat-label">Codec</span><span class="stat-value">{codec}</span></div>
  </div>
</div>

<div class="section" id="agents-section">
  <h2>Active Agents <span class="refresh-ts" id="agents-ts"></span></h2>
  <div id="agents-body"><span class="spinner"></span>Loading&hellip;</div>
</div>

<div class="section" id="messages-section">
  <h2>Recent Messages (last 60 min) <span class="refresh-ts" id="messages-ts"></span></h2>
  <div id="messages-body"><span class="spinner"></span>Loading&hellip;</div>
</div>

<div class="grid">
  <div class="card" id="claims-card">
    <h2>Claims <span class="refresh-ts" id="claims-ts"></span></h2>
    <div class="stat"><span class="stat-label">Total active</span><span class="stat-value" id="claims-total">&mdash;</span></div>
    <div class="stat"><span class="stat-label">Contested</span><span class="stat-value" id="claims-contested">&mdash;</span></div>
    <div id="claims-contested-list"></div>
  </div>
  <div class="card" id="acks-card">
    <h2>Pending ACKs <span class="refresh-ts" id="acks-ts"></span></h2>
    <div class="stat"><span class="stat-label">Awaiting ACK</span><span class="stat-value" id="acks-total">&mdash;</span></div>
  </div>
</div>

<div class="section" id="task-queues-section">
  <h2>Task Queues <span class="refresh-ts" id="tasks-ts"></span></h2>
  <div id="task-queues-body"><span class="spinner"></span>Loading&hellip;</div>
</div>

<div class="section" id="claims-detail-section">
  <h2>Claim Details (max 100) <span class="refresh-ts" id="claims-detail-ts"></span></h2>
  <div id="claims-detail-body"><span class="spinner"></span>Loading&hellip;</div>
</div>

<script>
function ts() {{
  return new Date().toLocaleTimeString();
}}

function statusBadge(s) {{
  const cls = s === 'online' ? 'online' : s === 'busy' ? 'busy' : 'offline';
  return '<span class="badge badge-' + cls + '">' + esc(s) + '</span>';
}}

function claimStatusBadge(s) {{
  const cls = s === 'contested' ? 'critical' : s === 'granted' ? 'online'
            : s === 'pending' ? 'busy' : 'offline';
  return '<span class="badge badge-' + cls + '">' + esc(s) + '</span>';
}}

function esc(s) {{
  return String(s)
    .replace(/&/g,'&amp;')
    .replace(/</g,'&lt;')
    .replace(/>/g,'&gt;')
    .replace(/"/g,'&quot;');
}}

function fmtTime(iso) {{
  if (!iso) return '';
  return iso.substring(11, 19);
}}

async function refreshAgents() {{
  try {{
    const data = await fetch('/presence').then(r => r.json());
    const list = Array.isArray(data) ? data : [];
    let html;
    if (list.length === 0) {{
      html = '<p class="empty">No active agents</p>';
    }} else {{
      html = '<table><thead><tr><th>Agent</th><th>Status</th><th>Capabilities</th><th>Session</th></tr></thead><tbody>';
      list.forEach(p => {{
        const caps = (p.capabilities || []).map(esc).join(', ') || '—';
        const sess = esc((p.session_id || '').substring(0, 16));
        html += '<tr><td>' + esc(p.agent) + '</td><td>' + statusBadge(p.status)
              + '</td><td>' + caps + '</td><td>' + sess + '</td></tr>';
      }});
      html += '</tbody></table>';
    }}
    document.getElementById('agents-body').innerHTML = html;
    document.getElementById('agents-ts').textContent = 'updated ' + ts();
  }} catch(e) {{
    document.getElementById('agents-body').innerHTML = '<p class="empty err">Failed to load: ' + esc(String(e)) + '</p>';
  }}
}}

async function refreshMessages() {{
  try {{
    const data = await fetch('/messages?since=60&limit=20').then(r => r.json());
    const list = Array.isArray(data) ? data : [];
    let html;
    if (list.length === 0) {{
      html = '<p class="empty">No messages in last 60 minutes</p>';
    }} else {{
      html = '<table><thead><tr><th>Time</th><th>From</th><th>To</th><th>Topic</th><th>Priority</th><th>Body</th></tr></thead><tbody>';
      list.slice().reverse().forEach(m => {{
        const body = esc((m.body || '').substring(0, 100));
        const prio = m.priority || 'normal';
        const prioCls = prio === 'critical' ? 'critical' : prio === 'high' ? 'high'
                      : prio === 'low' ? 'low' : 'medium';
        html += '<tr><td>' + fmtTime(m.timestamp_utc) + '</td><td>' + esc(m.from)
              + '</td><td>' + esc(m.to) + '</td><td>' + esc(m.topic)
              + '</td><td><span class="badge badge-' + prioCls + '">' + esc(prio) + '</span></td>'
              + '<td title="' + esc(m.body || '') + '">' + body + '</td></tr>';
      }});
      html += '</tbody></table>';
    }}
    document.getElementById('messages-body').innerHTML = html;
    document.getElementById('messages-ts').textContent = 'updated ' + ts();
  }} catch(e) {{
    document.getElementById('messages-body').innerHTML = '<p class="empty err">Failed to load: ' + esc(String(e)) + '</p>';
  }}
}}

async function refreshDashboardData() {{
  try {{
    const data = await fetch('/dashboard/data').then(r => r.json());
    const now = ts();

    // Claims summary card
    const claims = data.claims || {{}};
    document.getElementById('claims-total').textContent = claims.total != null ? claims.total : 0;
    const contested = claims.contested || [];
    const contestedEl = document.getElementById('claims-contested');
    contestedEl.textContent = contested.length;
    contestedEl.className = 'stat-value' + (contested.length > 0 ? ' err' : '');
    let contestedListHtml = '';
    if (contested.length > 0) {{
      contestedListHtml = '<div style="margin-top:8px;font-size:12px;color:#f85149">';
      contested.forEach(r => {{ contestedListHtml += '<div>' + esc(r) + '</div>'; }});
      contestedListHtml += '</div>';
    }}
    document.getElementById('claims-contested-list').innerHTML = contestedListHtml;
    document.getElementById('claims-ts').textContent = 'updated ' + now;

    // Pending ACKs card
    const acks = data.pending_acks || {{}};
    const acksTotal = acks.total != null ? acks.total : 0;
    const acksEl = document.getElementById('acks-total');
    acksEl.textContent = acksTotal;
    acksEl.className = 'stat-value' + (acksTotal > 0 ? ' warn' : '');
    document.getElementById('acks-ts').textContent = 'updated ' + now;

    // Task queues table
    const queues = data.task_queues || {{}};
    const agents = Object.keys(queues);
    let tqHtml;
    if (agents.length === 0) {{
      tqHtml = '<p class="empty">No agents with task queues</p>';
    }} else {{
      tqHtml = '<table><thead><tr><th>Agent</th><th>Queue Depth</th></tr></thead><tbody>';
      agents.sort().forEach(a => {{
        const depth = queues[a];
        const cls = depth > 0 ? ' warn' : '';
        tqHtml += '<tr><td>' + esc(a) + '</td><td class="stat-value' + cls + '">' + depth + '</td></tr>';
      }});
      tqHtml += '</tbody></table>';
    }}
    document.getElementById('task-queues-body').innerHTML = tqHtml;
    document.getElementById('tasks-ts').textContent = 'updated ' + now;

    // Claims detail table
    const summary = claims.summary || [];
    let cdHtml;
    if (summary.length === 0) {{
      cdHtml = '<p class="empty">No active claims</p>';
    }} else {{
      cdHtml = '<table><thead><tr><th>Resource</th><th>Agent</th><th>Status</th><th>Mode</th><th>Claimed At</th><th>Expires</th></tr></thead><tbody>';
      summary.forEach(c => {{
        cdHtml += '<tr><td>' + esc(c.resource) + '</td><td>' + esc(c.agent)
                + '</td><td>' + claimStatusBadge(c.status || 'pending')
                + '</td><td>' + esc(c.mode || 'exclusive')
                + '</td><td>' + fmtTime(c.timestamp)
                + '</td><td>' + fmtTime(c.expires_at || '')
                + '</td></tr>';
      }});
      cdHtml += '</tbody></table>';
    }}
    document.getElementById('claims-detail-body').innerHTML = cdHtml;
    document.getElementById('claims-detail-ts').textContent = 'updated ' + now;
  }} catch(e) {{
    const errMsg = '<p class="empty err">Failed to load: ' + esc(String(e)) + '</p>';
    document.getElementById('claims-total').textContent = '?';
    document.getElementById('acks-total').textContent = '?';
    document.getElementById('task-queues-body').innerHTML = errMsg;
    document.getElementById('claims-detail-body').innerHTML = errMsg;
  }}
}}

async function refresh() {{
  await Promise.all([refreshAgents(), refreshMessages(), refreshDashboardData()]);
}}

refresh();
setInterval(refresh, 10000);
</script>
</body>
</html>"#,
        redis_class = redis_class,
        redis_status = redis_status,
        pg_class = pg_class,
        pg_status = pg_status,
        stream_length = stream_length,
        pg_count = pg_count,
        pg_presence = pg_presence,
        writes_queued = writes_queued,
        writes_done = writes_done,
        write_errors = write_errors,
        err_class = if write_errors > 0 { "err" } else { "ok" },
        codec = health.codec.as_str(),
    )
}

// ---------------------------------------------------------------------------
// GET /dashboard/data — enriched JSON snapshot for the dashboard
// ---------------------------------------------------------------------------

/// Return a JSON snapshot with health, presence, claims, pending ACKs, and
/// per-agent task queue depths.
///
/// This endpoint is consumed by the HTML dashboard's client-side JavaScript.
/// All Redis interactions run inside `spawn_blocking` to keep the async
/// runtime non-blocking.
pub(crate) async fn http_dashboard_data_handler(
    State(state): State<AppState>,
) -> impl IntoResponse {
    let pool = state.redis.clone();
    let settings = Arc::clone(&state.settings);

    // Gather all data in a single spawn_blocking call to minimize overhead.
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<serde_json::Value> {
        // 1. Health
        let health = ops_health(&settings, Some(&pool));

        // 2. Presence (also needed to enumerate agents for task queues)
        let mut conn = pool.get_connection()?;
        let presence = ops_list_presence(&mut conn, &settings).unwrap_or_default();

        // 3. Pending ACKs
        let pending_acks = ops_list_pending_acks(&mut conn, None).unwrap_or_default();

        // 4. Claims (cap at 100 to keep the endpoint fast)
        let all_claims = ops_list_claims(
            &settings,
            &ListClaimsRequest {
                resource: None,
                status: None,
            },
        )
        .unwrap_or_default();
        let claims_total = all_claims.len();
        let contested: Vec<String> = all_claims
            .iter()
            .filter(|c| c.status == agent_bus_core::channels::ClaimStatus::Contested)
            .map(|c| c.resource.clone())
            .collect();
        // Deduplicate contested resource names
        let mut contested_deduped = contested;
        contested_deduped.sort();
        contested_deduped.dedup();
        // Limit claim summary to first 100 entries
        let claims_summary: Vec<_> = all_claims.into_iter().take(100).collect();

        // 5. Task queue depths for each known agent from presence
        let mut task_queues = serde_json::Map::new();
        for p in &presence {
            let depth = ops_task_queue_length(&settings, &p.agent).unwrap_or(0);
            task_queues.insert(p.agent.clone(), serde_json::Value::from(depth));
        }

        Ok(serde_json::json!({
            "health": serde_json::to_value(&health).unwrap_or_default(),
            "presence": serde_json::to_value(&presence).unwrap_or_default(),
            "claims": {
                "total": claims_total,
                "contested": contested_deduped,
                "summary": serde_json::to_value(&claims_summary).unwrap_or_default(),
            },
            "pending_acks": {
                "total": pending_acks.len(),
            },
            "task_queues": task_queues,
        }))
    })
    .await;

    match result {
        Ok(Ok(data)) => (StatusCode::OK, Json(data)).into_response(),
        Ok(Err(e)) => internal_error(e).into_response(),
        Err(e) => internal_error(anyhow::anyhow!("task join: {e}")).into_response(),
    }
}

// ---------------------------------------------------------------------------
// Subscription HTTP handlers
// ---------------------------------------------------------------------------

/// Request body for `POST /subscriptions`.
#[derive(Debug, Deserialize)]
struct HttpSubscribeRequest {
    agent: String,
    #[serde(default)]
    scopes: agent_bus_core::models::SubscriptionScopes,
    #[serde(default)]
    ttl_seconds: Option<u64>,
}

/// Query parameters for `GET /subscriptions`.
#[derive(Debug, Deserialize)]
struct HttpSubscriptionsQuery {
    agent: String,
}

/// Query parameters for `DELETE /subscriptions/{id}`.
#[derive(Debug, Deserialize)]
struct HttpUnsubscribeQuery {
    agent: String,
}

/// `POST /subscriptions` -- create a new subscription.
async fn http_subscribe_handler(
    State(state): State<AppState>,
    payload: Result<Json<HttpSubscribeRequest>, JsonRejection>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let Json(req) = payload.map_err(json_rejection_to_400)?;
    if req.agent.trim().is_empty() {
        return Err(bad_request("agent must not be empty"));
    }

    let sub = tokio::task::spawn_blocking(move || {
        use agent_bus_core::ops::subscription::{SubscribeRequest, subscribe as ops_subscribe};
        ops_subscribe(
            &state.settings,
            &SubscribeRequest {
                agent: &req.agent,
                scopes: &req.scopes,
                ttl_seconds: req.ttl_seconds,
            },
        )
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok((
        StatusCode::CREATED,
        Json(serde_json::to_value(&sub).unwrap_or_default()),
    ))
}

/// `GET /subscriptions?agent=<name>` -- list subscriptions for an agent.
async fn http_list_subscriptions_handler(
    State(state): State<AppState>,
    Query(params): Query<HttpSubscriptionsQuery>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    if params.agent.trim().is_empty() {
        return Err(bad_request("agent query parameter must not be empty"));
    }
    let agent = params.agent.clone();

    let subs = tokio::task::spawn_blocking(move || {
        use agent_bus_core::ops::subscription::list_subscriptions as ops_list_subscriptions;
        ops_list_subscriptions(&state.settings, &agent)
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    let count = subs.len();
    Ok(Json(serde_json::json!({
        "agent": params.agent,
        "subscriptions": subs,
        "count": count,
    })))
}

/// `DELETE /subscriptions/{id}?agent=<name>` -- delete a subscription.
async fn http_delete_subscription_handler(
    State(state): State<AppState>,
    Path(sub_id): Path<String>,
    Query(params): Query<HttpUnsubscribeQuery>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    if params.agent.trim().is_empty() {
        return Err(bad_request("agent query parameter must not be empty"));
    }
    let agent = params.agent.clone();
    let id = sub_id.clone();

    let deleted = tokio::task::spawn_blocking(move || {
        use agent_bus_core::ops::subscription::unsubscribe as ops_unsubscribe;
        ops_unsubscribe(&state.settings, &agent, &id)
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok(Json(serde_json::json!({
        "agent": params.agent,
        "id": sub_id,
        "deleted": deleted,
    })))
}

// ---------------------------------------------------------------------------
// Thread handlers (Part A)
// ---------------------------------------------------------------------------

/// Request body for `POST /threads`.
#[derive(Debug, Deserialize)]
struct HttpCreateThreadRequest {
    created_by: String,
    #[serde(default)]
    thread_id: Option<String>,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    topic: Option<String>,
}

/// Query parameters for `PUT /threads/:id/join` and `PUT /threads/:id/leave`.
#[derive(Debug, Deserialize)]
struct HttpThreadMemberQuery {
    agent: String,
}

/// `POST /threads` -- create a new conversation thread.
async fn http_create_thread_handler(
    State(state): State<AppState>,
    payload: Result<Json<HttpCreateThreadRequest>, JsonRejection>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let Json(req) = payload.map_err(json_rejection_to_400)?;
    if req.created_by.trim().is_empty() {
        return Err(bad_request("created_by must not be empty"));
    }

    let thread = tokio::task::spawn_blocking(move || {
        use agent_bus_core::ops::thread::{
            CreateThreadRequest, create_thread as ops_create_thread,
        };
        ops_create_thread(
            &state.settings,
            &CreateThreadRequest {
                thread_id: req.thread_id.as_deref(),
                created_by: &req.created_by,
                repo: req.repo.as_deref(),
                topic: req.topic.as_deref(),
            },
        )
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok((
        StatusCode::CREATED,
        Json(serde_json::to_value(&thread).unwrap_or_default()),
    ))
}

/// `GET /threads` -- list all threads.
async fn http_list_threads_handler(
    State(state): State<AppState>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let threads = tokio::task::spawn_blocking(move || {
        use agent_bus_core::ops::thread::list_threads as ops_list_threads;
        ops_list_threads(&state.settings)
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    let count = threads.len();
    Ok(Json(serde_json::json!({
        "threads": threads,
        "count": count,
    })))
}

/// `GET /threads/:id` -- get a single thread.
async fn http_get_thread_handler(
    State(state): State<AppState>,
    Path(thread_id): Path<String>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    if thread_id.trim().is_empty() {
        return Err(bad_request("thread_id must not be empty"));
    }

    let thread = tokio::task::spawn_blocking(move || {
        use agent_bus_core::ops::thread::get_thread as ops_get_thread;
        ops_get_thread(&state.settings, &thread_id)
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    match thread {
        Some(t) => Ok(Json(serde_json::to_value(&t).unwrap_or_default())),
        None => Err((
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({"error": "thread not found"})),
        )),
    }
}

/// `PUT /threads/:id/join?agent=<name>` -- join a thread.
async fn http_join_thread_handler(
    State(state): State<AppState>,
    Path(thread_id): Path<String>,
    Query(params): Query<HttpThreadMemberQuery>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    if params.agent.trim().is_empty() {
        return Err(bad_request("agent query parameter must not be empty"));
    }
    let agent = params.agent.clone();

    let thread = tokio::task::spawn_blocking(move || {
        use agent_bus_core::ops::thread::{ThreadMemberRequest, join_thread as ops_join_thread};
        ops_join_thread(
            &state.settings,
            &ThreadMemberRequest {
                thread_id: &thread_id,
                agent: &agent,
            },
        )
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok(Json(serde_json::to_value(&thread).unwrap_or_default()))
}

/// `PUT /threads/:id/leave?agent=<name>` -- leave a thread.
async fn http_leave_thread_handler(
    State(state): State<AppState>,
    Path(thread_id): Path<String>,
    Query(params): Query<HttpThreadMemberQuery>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    if params.agent.trim().is_empty() {
        return Err(bad_request("agent query parameter must not be empty"));
    }
    let agent = params.agent.clone();

    let thread = tokio::task::spawn_blocking(move || {
        use agent_bus_core::ops::thread::{ThreadMemberRequest, leave_thread as ops_leave_thread};
        ops_leave_thread(
            &state.settings,
            &ThreadMemberRequest {
                thread_id: &thread_id,
                agent: &agent,
            },
        )
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok(Json(serde_json::to_value(&thread).unwrap_or_default()))
}

/// `PUT /threads/:id/close` -- close a thread.
async fn http_close_thread_handler(
    State(state): State<AppState>,
    Path(thread_id): Path<String>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    if thread_id.trim().is_empty() {
        return Err(bad_request("thread_id must not be empty"));
    }

    let thread = tokio::task::spawn_blocking(move || {
        use agent_bus_core::ops::thread::close_thread as ops_close_thread;
        ops_close_thread(&state.settings, &thread_id)
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    Ok(Json(serde_json::to_value(&thread).unwrap_or_default()))
}

// ---------------------------------------------------------------------------
// Ack deadline handlers (Part B)
// ---------------------------------------------------------------------------

/// `GET /overdue-acks` -- list overdue ack deadlines.
async fn http_overdue_acks_handler(
    State(state): State<AppState>,
) -> Result<impl IntoResponse, (StatusCode, Json<serde_json::Value>)> {
    let overdue = tokio::task::spawn_blocking(move || {
        use agent_bus_core::ops::ack_deadline::check_overdue_acks as ops_check_overdue_acks;
        ops_check_overdue_acks(&state.settings)
    })
    .await
    .map_err(|e| internal_error(anyhow::anyhow!("task join: {e}")))?
    .map_err(classify_core_error)?;

    let count = overdue.len();
    Ok(Json(serde_json::json!({
        "overdue_acks": overdue,
        "count": count,
    })))
}

// ---------------------------------------------------------------------------

/// Constant-time byte comparison so bearer-token validation does not leak the
/// token length-prefix via early-return timing.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// The bearer tokens the HTTP gate accepts.
///
/// `previous` is set only while a rotation rolls out: the hub then accepts the
/// retired token next to the new one so clients can switch one at a time and
/// the hub never has to flip every client at once. Deliberately not `Debug`, so
/// a stray `{:?}` cannot print a credential.
struct BearerTokens {
    current: String,
    previous: Option<String>,
    previous_uses: std::sync::atomic::AtomicU64,
}

/// Which configured token a request presented.
#[derive(Debug, PartialEq, Eq)]
enum TokenMatch {
    Current,
    Previous,
    Rejected,
}

impl BearerTokens {
    fn new(current: String, previous: Option<String>) -> Self {
        Self {
            current,
            previous,
            previous_uses: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Compare `provided` with every configured token. Both comparisons always
    /// run, so the time taken does not reveal which token (if any) was close.
    fn check(&self, provided: &str) -> TokenMatch {
        let current = constant_time_eq(provided.as_bytes(), self.current.as_bytes());
        let previous = self
            .previous
            .as_ref()
            .is_some_and(|token| constant_time_eq(provided.as_bytes(), token.as_bytes()));
        if current {
            TokenMatch::Current
        } else if previous {
            TokenMatch::Previous
        } else {
            TokenMatch::Rejected
        }
    }

    /// Count a request that used the previous token and say so in the log on
    /// the first use and every thousandth after, so an operator can see that
    /// clients are still on the old token without a line per request.
    fn note_previous_use(&self) {
        let seen = self
            .previous_uses
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if seen.is_multiple_of(1000) {
            tracing::warn!(
                uses = seen + 1,
                "HTTP server: a client authenticated with the PREVIOUS bearer token; finish the rotation and remove previous_auth_token"
            );
        }
    }
}

/// Bearer-token gate for the HTTP API. `/health` is exempt so liveness probes
/// and monitoring can run unauthenticated; every other route requires a
/// matching `Authorization: Bearer <token>` header (the current token, or the
/// previous one during a rotation overlap) or gets `401 Unauthorized`.
async fn require_bearer_auth(
    State(tokens): State<Arc<BearerTokens>>,
    request: Request,
    next: Next,
) -> Response {
    if request.uri().path() == "/health" {
        return next.run(request).await;
    }
    let provided = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    match provided.map_or(TokenMatch::Rejected, |token| tokens.check(token)) {
        TokenMatch::Current => next.run(request).await,
        TokenMatch::Previous => {
            tokens.note_previous_use();
            next.run(request).await
        }
        TokenMatch::Rejected => (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, "Bearer")],
            Json(serde_json::json!({
                "error": "unauthorized",
                "message": "missing or invalid bearer token",
            })),
        )
            .into_response(),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "route registration table is large but flat — splitting it would hurt readability"
)]
pub(crate) async fn start_http_server(settings: Settings, port: u16) -> Result<()> {
    let bind_host = settings.server_host.clone();
    let redis = RedisPool::new(&settings).context("Redis client creation failed")?;
    // Bind before spawning persistent workers; failed startup owns none to leak.
    let addr = format_socket_addr(effective_bind_host(&bind_host), port);
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .context("failed to bind HTTP server")?;
    let control_status = Arc::new(RwLock::new(ServerControlStatus::new(
        &settings.service_agent_id,
        &settings.service_name,
    )));
    let shutdown_signal = Arc::new(Notify::new());
    let pubsub_workers = Arc::new(PubSubWorkers::default());
    let settings = Arc::new(settings);
    let cloud_sync = crate::cloud_sync::start(
        &settings,
        &redis,
        &shutdown_signal,
        &agent_bus_core::hub_candidates::SystemEnv,
    )
    .await;
    let state = AppState {
        settings,
        redis,
        agent_connections: Arc::new(RwLock::new(HashMap::new())),
        sse_subscriber_count: Arc::new(SseSubscriberCount::default()),
        control_status,
        shutdown_signal: Arc::clone(&shutdown_signal),
        pubsub_workers: Arc::clone(&pubsub_workers),
        cloud_sync,
    };
    spawn_agent_notification_bridge(&state);
    // F1: auto-backfill PostgreSQL after a PG reconnect. Wired here because the
    // HTTP bootstrap layer is the only place that holds both the Redis pool and
    // the PG settings; the storage layers stay decoupled.
    spawn_pg_backfill_monitor(&state);
    // Capture before `state` is moved into the router.
    let auth_token = state.settings.auth_token.clone();
    let previous_auth_token = state.settings.previous_auth_token.clone();
    let agent_connections = Arc::clone(&state.agent_connections);
    let app = Router::new()
        .route("/mcp", post(handle_mcp_http).get(handle_mcp_sse))
        .route("/health", get(http_health_handler))
        .route(
            "/replay",
            post(http_replay_handler).layer(DefaultBodyLimit::max(
                agent_bus_core::validation::MAX_BODY_LEN + 16_384,
            )),
        )
        .route(
            "/admin/control",
            get(http_control_status_handler).post(http_control_action_handler),
        )
        .route("/admin/service", get(http_control_status_handler))
        .route("/admin/service/control", post(http_control_action_handler))
        .route("/messages", post(http_send_handler).get(http_read_handler))
        .route("/messages/batch", post(http_batch_send_handler))
        .route("/messages/{id}/ack", post(http_ack_handler))
        .route("/knock", post(http_knock_handler))
        .route("/read/batch", post(http_batch_read_handler))
        .route("/ack/batch", post(http_batch_ack_handler))
        .route("/presence/{agent}", put(http_presence_set_handler))
        .route("/presence", get(http_presence_list_handler))
        .route("/presence/history", get(http_presence_history_handler))
        .route("/events", get(http_sse_handler))
        .route("/events/{agent_id}", get(http_sse_agent_handler))
        .route("/notifications/{agent_id}", get(http_notifications_handler))
        .route("/pending-acks", get(http_pending_acks_handler))
        // Channel routes
        .route(
            "/channels/direct/{agent_id}",
            post(http_direct_send_handler).get(http_direct_read_handler),
        )
        .route(
            "/channels/groups",
            post(http_create_group_handler).get(http_list_groups_handler),
        )
        .route(
            "/channels/groups/{name}/messages",
            post(http_group_send_handler).get(http_group_read_handler),
        )
        .route("/channels/escalate", post(http_escalate_handler))
        .route(
            "/channels/arbitrate/{resource}",
            post(http_claim_handler).get(http_arbitration_state_handler),
        )
        .route(
            "/channels/arbitrate/{resource}/resolve",
            put(http_resolve_handler),
        )
        .route(
            "/channels/arbitrate/{resource}/renew",
            post(http_renew_claim_handler),
        )
        .route(
            "/channels/arbitrate/{resource}/release",
            post(http_release_claim_handler),
        )
        // #78: list all claims across resources (the per-resource state
        // above only ever answers for one named resource).
        .route("/claims", get(http_list_claims_handler))
        .route("/channels/summary", get(http_channel_summary_handler))
        .route("/token-count", post(http_token_count_handler))
        .route("/compact-context", post(http_compact_context_handler))
        .route("/session-summary", get(http_session_summary_handler))
        .route("/thread-summary", get(http_thread_summary_handler))
        .route("/compact-thread", post(http_compact_thread_handler))
        // Orchestrator summary + resource events
        .route(
            "/orchestrator-summary",
            get(http_orchestrator_summary_handler),
        )
        .route(
            "/resource-events/{resource_id}",
            get(http_resource_events_handler),
        )
        // Task queue routes
        .route(
            "/tasks/{agent}",
            post(http_push_task_handler)
                .get(http_peek_tasks_handler)
                .delete(http_pull_task_handler),
        )
        // Subscription routes
        .route(
            "/subscriptions",
            post(http_subscribe_handler).get(http_list_subscriptions_handler),
        )
        .route(
            "/subscriptions/{id}",
            axum::routing::delete(http_delete_subscription_handler),
        )
        // Inventory
        .route("/inventory", get(http_inventory_handler))
        // Thread routes (Part A)
        .route(
            "/threads",
            post(http_create_thread_handler).get(http_list_threads_handler),
        )
        .route("/threads/{id}", get(http_get_thread_handler))
        .route("/threads/{id}/join", put(http_join_thread_handler))
        .route("/threads/{id}/leave", put(http_leave_thread_handler))
        .route("/threads/{id}/close", put(http_close_thread_handler))
        // Ack deadline routes (Part B)
        .route("/overdue-acks", get(http_overdue_acks_handler))
        // Monitoring dashboard
        .route("/dashboard", get(http_dashboard_handler))
        .route("/dashboard/data", get(http_dashboard_data_handler))
        .route("/support", get(http_support_handler))
        .with_state(state)
        // F2: enforce an explicit body limit that aligns with validation::MAX_BODY_LEN.
        // 4 KiB of headroom covers JSON framing overhead for the largest payloads.
        // Axum's default (2 MB) is undocumented; we set it explicitly here.
        .layer(DefaultBodyLimit::max(
            agent_bus_core::validation::MAX_BODY_LEN + 4096,
        ));

    // Cross-machine access control: when a bearer token is configured, gate the
    // whole API behind it (except `/health`, kept open for liveness probes).
    // Without a token the server stays open — the historical localhost default.
    let app = if let Some(token) = auth_token {
        if previous_auth_token.is_some() {
            tracing::warn!(
                "HTTP server: bearer-token auth ENABLED with a PREVIOUS token accepted (rotation overlap); remove previous_auth_token once clients have switched"
            );
        } else {
            tracing::info!("HTTP server: bearer-token auth ENABLED");
        }
        app.layer(axum::middleware::from_fn_with_state(
            Arc::new(BearerTokens::new(token, previous_auth_token)),
            require_bearer_auth,
        ))
    } else {
        if bind_host != "localhost" && bind_host != "127.0.0.1" && bind_host != "::1" {
            tracing::warn!(
                "HTTP server bound to {bind_host} with NO auth token \
                 (AGENT_BUS_AUTH_TOKEN unset) — exposed to the network unauthenticated"
            );
        }
        app
    };

    tracing::info!("HTTP server listening on {addr}");
    eprintln!("agent-bus HTTP server listening on http://{addr}");
    let stopping_workers = Arc::clone(&pubsub_workers);
    let stopping_connections = Arc::clone(&agent_connections);
    let result = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            tokio::select! {
                () = shutdown_signal.notified() => {},
                () = process_stop_signal() => {},
            }
            // Close both Redis-backed /events and agent-specific SSE streams
            // before Axum waits for their response bodies to finish.
            stopping_workers.control.stop();
            stopping_connections.write().await.clear();
        })
        .await;
    // Also cancel on transport errors; never leave a blocking task for Runtime
    // drop (which waits indefinitely for started spawn_blocking work).
    pubsub_workers.control.stop();
    agent_connections.write().await.clear();
    finish_http_server(result, pubsub_workers.shutdown().await)
}

/// Resolves on SIGINT or, on Unix, SIGTERM.
///
/// `systemctl stop|restart` sends SIGTERM. Listening only for SIGINT let the
/// default SIGTERM action end the process before the `PgWriter` queue drained,
/// leaving the last writes in Redis only (agent-hub#194).
async fn process_stop_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {},
                    _ = term.recv() => {},
                }
                return;
            }
            Err(error) => {
                tracing::warn!("cannot install SIGTERM handler, SIGINT only: {error}");
            }
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

fn finish_http_server(transport: std::io::Result<()>, workers: Result<()>) -> Result<()> {
    match (transport, workers) {
        (Err(error), Err(cleanup)) => Err(error).context(format!(
            "HTTP server error; Pub/Sub cleanup also failed: {cleanup:#}"
        )),
        (Err(error), Ok(())) => Err(error).context("HTTP server error"),
        (Ok(()), cleanup) => cleanup,
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[path = "http_pubsub_tests.rs"]
mod pubsub_lifecycle_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use agent_bus_core::models::{Health, PROTOCOL_VERSION};
    use axum::body::to_bytes;
    use axum::http::{HeaderName, HeaderValue};

    // Protects: expected missing-lease errors are HTTP 400 while storage faults remain 500.
    // Detects: treating all claim errors as retryable server faults or hiding backend failures.
    // Needs: only the real classifier and typed core errors; no HTTP server or live backend.
    // Breadcrumb: crates/agent-bus-core/src/channels.rs renew_claim and release_claim; classify_core_error.
    #[test]
    fn claim_domain_error_is_400_while_backend_error_remains_500() {
        use agent_bus_core::error::AgentBusError;

        let domain = classify_core_error(AgentBusError::InvalidParams(
            "no active claim found for agent on resource".to_owned(),
        ));
        assert_eq!(domain.0, StatusCode::BAD_REQUEST);
        assert_eq!(
            domain.1.0["error"],
            "no active claim found for agent on resource"
        );

        let backend = classify_core_error(AgentBusError::from(redis::RedisError::from(
            std::io::Error::new(
                std::io::ErrorKind::ConnectionRefused,
                "fixture backend unavailable",
            ),
        )));
        assert_eq!(backend.0, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(
            backend.1.0["error"]
                .as_str()
                .unwrap()
                .contains("Bus/Redis error")
        );
    }

    // Protects: the CLI's existing --tag filter reaches GET /messages.
    // Detects: scalar URL-encoded tags being rejected before the storage read.
    // Needs: only the real handler extractor; no state, credentials or backend.
    // Breadcrumb: http_read_handler and commands.rs::cmd_read append_pair("tag", ...).
    #[test]
    fn read_query_extracts_single_encoded_tag() {
        let uri = "/messages?since=1000&limit=500&tag=host%3Aminisforum"
            .parse()
            .unwrap();
        let params = ReadQuery::<HttpReadQuery>::try_from_uri(&uri).unwrap().0;
        assert_eq!(params.tag, ["host:minisforum"]);
        assert_eq!(params.since, 1000);
        assert_eq!(params.limit, 500);
    }

    // Protects: every repeatable CLI tag remains an independent filter value.
    // Detects: duplicate-field rejection, last-value wins or tag deduplication.
    // Needs: only the real handler extractor and an encoded request URI.
    // Breadcrumb: http_read_handler passes params.tag to MessageFilters::tags.
    #[test]
    fn read_query_preserves_repeated_tags_in_order() {
        let uri = "/messages?tag=host%3Aminisforum&tag=role%3Abuilder&tag=host%3Aminisforum"
            .parse()
            .unwrap();
        let params = ReadQuery::<HttpReadQuery>::try_from_uri(&uri).unwrap().0;
        assert_eq!(
            params.tag,
            ["host:minisforum", "role:builder", "host:minisforum"]
        );
    }

    // Protects: untagged reads retain their original defaults and optional filters.
    // Detects: requiring tag or changing absent scalar and unknown-key behavior.
    // Needs: the actual handler extractor, without a router or storage fixture.
    // Breadcrumb: HttpReadQuery serde defaults and default_* functions.
    #[test]
    fn read_query_keeps_untagged_defaults() {
        for text in ["/messages", "/messages?unknown=ignored"] {
            let uri = text.parse().unwrap();
            let params = ReadQuery::<HttpReadQuery>::try_from_uri(&uri).unwrap().0;
            assert_eq!(params.tag, Vec::<String>::new());
            assert_eq!(params.since, 60);
            assert_eq!(params.limit, 50);
            assert!(params.broadcast);
            assert_eq!(params.agent, None);
            assert_eq!(params.from, None);
            assert_eq!(params.topic, None);
            assert_eq!(params.repo, None);
            assert_eq!(params.session, None);
            assert_eq!(params.thread_id, None);
            assert_eq!(params.encoding, None);
            assert_eq!(params.excerpt, None);
        }
    }

    // Protects: existing scalar scoping, bounds input and output controls.
    // Detects: changing non-tag field parsing while repairing repeatable tags.
    // Needs: only the real handler extractor; numeric clamping remains in handler.
    // Breadcrumb: HttpReadQuery and http_read_handler scalar field projection.
    #[test]
    fn read_query_preserves_scalar_filters_and_controls() {
        let uri = "/messages?agent=codex&from=claude&topic=status&repo=agent-bus&session=scope%3A1&thread_id=read%2Btags&since=1000&limit=500&broadcast=false&encoding=toon&excerpt=80"
            .parse()
            .unwrap();
        let params = ReadQuery::<HttpReadQuery>::try_from_uri(&uri).unwrap().0;
        assert_eq!(params.agent.as_deref(), Some("codex"));
        assert_eq!(params.from.as_deref(), Some("claude"));
        assert_eq!(params.topic.as_deref(), Some("status"));
        assert_eq!(params.repo.as_deref(), Some("agent-bus"));
        assert_eq!(params.session.as_deref(), Some("scope:1"));
        assert_eq!(params.thread_id.as_deref(), Some("read+tags"));
        assert_eq!(params.since, 1000);
        assert_eq!(params.limit, 500);
        assert!(!params.broadcast);
        assert_eq!(params.encoding.as_deref(), Some("toon"));
        assert_eq!(params.excerpt, Some(80));
        assert_eq!(params.tag, Vec::<String>::new());
    }

    // Protects: explicitly supplied empty string filters remain present strings.
    // Detects: a replacement extractor treating empty Option<String> as absent.
    // Needs: the actual handler extractor; this is existing axum Query behavior.
    // Breadcrumb: HttpReadQuery optional string fields; tag is the only sequence.
    #[test]
    fn read_query_preserves_present_empty_string_filters() {
        let uri = "/messages?agent=&from=&topic=&repo=&session=&thread_id=&encoding="
            .parse()
            .unwrap();
        let params = ReadQuery::<HttpReadQuery>::try_from_uri(&uri).unwrap().0;
        for value in [
            params.agent,
            params.from,
            params.topic,
            params.repo,
            params.session,
            params.thread_id,
            params.encoding,
        ] {
            assert_eq!(value.as_deref(), Some(""));
        }
    }

    // Protects: scalar filters cannot be ambiguously overridden by repeated keys.
    // Detects: a tag parser silently broadening duplicate scalar acceptance.
    // Needs: only the handler extractor; checks each scalar field's HTTP status.
    // Breadcrumb: HttpReadQuery scalar fields retain their original rejection.
    #[test]
    fn read_query_rejects_duplicate_scalar_fields() {
        for pair in [
            "agent=a&agent=b",
            "from=a&from=b",
            "topic=a&topic=b",
            "repo=a&repo=b",
            "session=a&session=b",
            "thread_id=a&thread_id=b",
            "since=1&since=2",
            "limit=1&limit=2",
            "broadcast=true&broadcast=false",
            "encoding=json&encoding=toon",
            "excerpt=1&excerpt=2",
        ] {
            let uri = format!("/messages?{pair}").parse().unwrap();
            let rejection = ReadQuery::<HttpReadQuery>::try_from_uri(&uri).unwrap_err();
            assert_eq!(
                rejection.into_response().status(),
                StatusCode::BAD_REQUEST,
                "{pair}"
            );
        }
    }

    // Protects: malformed numeric and boolean controls still fail before storage.
    // Detects: defaulting invalid/empty values or accepting overflowing integers.
    // Needs: only the handler extractor; no connection or runtime settings.
    // Breadcrumb: HttpReadQuery since/limit/broadcast/excerpt serde validation.
    #[test]
    fn read_query_rejects_malformed_scalar_controls() {
        for pair in [
            "since=",
            "since=-1",
            "since=not-a-number",
            "since=18446744073709551616",
            "limit=",
            "limit=-1",
            "limit=1.5",
            "limit=18446744073709551616",
            "broadcast=",
            "broadcast=1",
            "broadcast=perhaps",
            "excerpt=",
            "excerpt=-1",
            "excerpt=%ZZ",
            "excerpt=18446744073709551616",
        ] {
            let uri = format!("/messages?{pair}").parse().unwrap();
            let rejection = ReadQuery::<HttpReadQuery>::try_from_uri(&uri).unwrap_err();
            assert_eq!(
                rejection.into_response().status(),
                StatusCode::BAD_REQUEST,
                "{pair}"
            );
        }
    }

    // Protects: tags use ordinary form decoding once without comma splitting.
    // Detects: losing plus signs, percent escapes, Unicode or explicit empty tags.
    // Needs: the actual handler extractor and percent-encoded URI only.
    // Breadcrumb: cmd_read URL encoding and http_read_handler MessageFilters tags.
    #[test]
    fn read_query_decodes_tag_values_once() {
        let uri = "/messages?tag=label%3Aa+b&tag=label%3Aa%2Bb&tag=label%3Aa%26b&tag=label%3A%253A&tag=label%3A%E6%B5%8B%E8%AF%95&tag=&tag=literal%2Ccomma"
            .parse()
            .unwrap();
        let params = ReadQuery::<HttpReadQuery>::try_from_uri(&uri).unwrap().0;
        assert_eq!(
            params.tag,
            [
                "label:a b",
                "label:a+b",
                "label:a&b",
                "label:%3A",
                "label:测试",
                "",
                "literal,comma"
            ]
        );
    }

    #[test]
    fn format_socket_addr_brackets_ipv6_literals() {
        assert_eq!(format_socket_addr("::1", 8400), "[::1]:8400");
        assert_eq!(format_socket_addr("::", 8400), "[::]:8400");
        assert_eq!(format_socket_addr("[::1]", 8400), "[::1]:8400");
    }

    #[test]
    fn localhost_binds_ipv4_loopback_explicitly() {
        assert_eq!(effective_bind_host("localhost"), "127.0.0.1");
        assert_eq!(effective_bind_host(" LocalHost "), "127.0.0.1");
        assert_eq!(
            format_socket_addr(effective_bind_host("localhost"), 8400),
            "127.0.0.1:8400"
        );
        // Explicit choices are bound exactly as configured.
        assert_eq!(effective_bind_host("::1"), "::1");
        assert_eq!(effective_bind_host("0.0.0.0"), "0.0.0.0");
        assert_eq!(effective_bind_host("127.0.0.1"), "127.0.0.1");
    }

    #[test]
    fn format_socket_addr_leaves_ipv4_and_hostnames_unbracketed() {
        assert_eq!(format_socket_addr("127.0.0.1", 8400), "127.0.0.1:8400");
        assert_eq!(format_socket_addr("localhost", 8400), "localhost:8400");
    }

    #[test]
    fn support_html_is_self_contained_and_mentions_recovery() {
        let html = generate_support_html();
        assert!(html.contains("does not require internet access"));
        assert!(html.contains("AGENT_BUS_AUTH_TOKEN"));
        assert!(html.contains("http://[::1]:8400"));
        assert!(html.contains("service --action restart"));
        assert!(!html.contains("https://"));
        assert!(!html.contains("http://cdn"));
    }

    fn make_health(redis_ok: bool, pg_ok: bool) -> Health {
        Health {
            ok: redis_ok,
            protocol_version: PROTOCOL_VERSION.to_owned(),
            build_version: agent_bus_core::build_info::BUILD_VERSION.to_owned(),
            redis_url: "redis://localhost:6380/0".to_owned(),
            database_url: Some("postgresql://localhost:5300/redis_backend".to_owned()),
            database_ok: Some(pg_ok),
            database_error: None,
            storage_ready: pg_ok,
            runtime: "rust-native".to_owned(),
            codec: "serde_json+lz4".to_owned(),
            stream_length: Some(42),
            pg_message_count: Some(3805),
            pg_presence_count: Some(881),
            pg_writes_queued: Some(100),
            pg_writes_completed: Some(99),
            pg_batches: Some(20),
            pg_write_errors: Some(1),
            pg_dropped_writes: Some(0),
            hub_identity: None,
            redis_persistence: None,
            backup_age_seconds: None,
            postgres_replication_lag_seconds: None,
            cloud: None,
        }
    }

    #[tokio::test]
    async fn replay_requires_configured_auth_and_rejects_unknown_envelope_without_backend() {
        use axum::extract::FromRequest;
        let mut state = test_state();
        let mut settings = (*state.settings).clone();
        settings.auth_token = None;
        state.settings = Arc::new(settings);
        let envelope = serde_json::from_value(serde_json::json!({"hub_identity":"fixture",
            "request":{"request_id":"01900000-0000-7000-8000-000000000001",
            "origin_id":"00000000-0000-4000-8000-000000000002","sequence":1,
            "created_ms":100,"expires_ms":0,"operation":"send","surface":"mcp",
            "arguments":{"sender":"fixture","recipient":"all","topic":"status","body":"one"}}}))
        .unwrap();
        let error = http_replay_handler(State(state.clone()), Ok(Json(envelope)))
            .await
            .unwrap_err();
        assert_eq!(error.0, StatusCode::FORBIDDEN);
        let mut settings = (*state.settings).clone();
        settings.auth_token = Some("synthetic-fixture-auth".to_owned());
        state.settings = Arc::new(settings);
        let request = axum::http::Request::builder()
            .header("content-type", "application/json")
            .body(axum::body::Body::from(
                r#"{"hub_identity":"fixture","unknown":"reflected-synthetic-secret"}"#,
            ))
            .unwrap();
        let payload =
            Json::<agent_bus_core::outbox_hub::ReplayEnvelope>::from_request(request, &state).await;
        assert!(
            payload.is_err(),
            "actual strict extractor must reject unknown envelope"
        );
        let error = http_replay_handler(State(state), payload)
            .await
            .unwrap_err();
        assert_eq!(error.0, StatusCode::BAD_REQUEST);
        assert!(!error.1.0.to_string().contains("reflected-synthetic-secret"));
    }

    #[test]
    fn bearer_tokens_tell_current_previous_and_unknown_apart() {
        let tokens = BearerTokens::new(
            "current-synthetic-token".to_owned(),
            Some("previous-synthetic-token".to_owned()),
        );
        assert_eq!(tokens.check("current-synthetic-token"), TokenMatch::Current);
        assert_eq!(
            tokens.check("previous-synthetic-token"),
            TokenMatch::Previous
        );
        assert_eq!(
            tokens.check("unknown-synthetic-token"),
            TokenMatch::Rejected
        );
        assert_eq!(tokens.check(""), TokenMatch::Rejected);
        // A prefix of a real token is not the token.
        assert_eq!(tokens.check("current-synthetic"), TokenMatch::Rejected);
    }

    #[test]
    fn bearer_tokens_without_a_previous_token_accept_only_the_current_one() {
        let tokens = BearerTokens::new("current-synthetic-token".to_owned(), None);
        assert_eq!(tokens.check("current-synthetic-token"), TokenMatch::Current);
        assert_eq!(
            tokens.check("previous-synthetic-token"),
            TokenMatch::Rejected
        );
        assert_eq!(tokens.check(""), TokenMatch::Rejected);
    }

    /// Serve a one-route app behind the real gate and return the status each
    /// presented credential gets from an actual HTTP client.
    async fn gate_statuses(
        tokens: BearerTokens,
        presented: &[Option<&str>],
        path: &str,
    ) -> Vec<u16> {
        let app = Router::new()
            .route("/probe", get(|| async { "ok" }))
            .route("/health", get(|| async { "up" }))
            .layer(axum::middleware::from_fn_with_state(
                Arc::new(tokens),
                require_bearer_auth,
            ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await });
        let client = reqwest::Client::new();
        let mut statuses = Vec::new();
        for credential in presented {
            let mut request = client.get(format!("http://{addr}{path}"));
            if let Some(token) = credential {
                request = request.bearer_auth(token);
            }
            statuses.push(request.send().await.unwrap().status().as_u16());
        }
        server.abort();
        statuses
    }

    #[tokio::test]
    async fn gate_accepts_current_and_previous_tokens_and_rejects_others_with_401() {
        let tokens = BearerTokens::new(
            "current-synthetic-token".to_owned(),
            Some("previous-synthetic-token".to_owned()),
        );
        let statuses = gate_statuses(
            tokens,
            &[
                Some("current-synthetic-token"),
                Some("previous-synthetic-token"),
                Some("unknown-synthetic-token"),
                None,
            ],
            "/probe",
        )
        .await;
        assert_eq!(statuses, vec![200, 200, 401, 401]);
    }

    #[tokio::test]
    async fn gate_rejects_the_retired_token_once_the_overlap_is_removed() {
        let tokens = BearerTokens::new("current-synthetic-token".to_owned(), None);
        let statuses = gate_statuses(
            tokens,
            &[
                Some("current-synthetic-token"),
                Some("previous-synthetic-token"),
            ],
            "/probe",
        )
        .await;
        assert_eq!(statuses, vec![200, 401]);
    }

    #[tokio::test]
    async fn gate_keeps_health_open_during_an_overlap() {
        let tokens = BearerTokens::new(
            "current-synthetic-token".to_owned(),
            Some("previous-synthetic-token".to_owned()),
        );
        let statuses = gate_statuses(tokens, &[None], "/health").await;
        assert_eq!(statuses, vec![200]);
    }

    fn test_state() -> AppState {
        // Use `new_lazy` (not `new`) so these unit tests don't require a live
        // Redis instance: the handlers exercised via `test_state()` are all
        // input-validation tests that return before any Redis I/O happens.
        // `new` eagerly connects and would panic with "connection refused"
        // on a runner with no local Redis at 127.0.0.1:6380.
        let settings = Settings::from_env();
        let redis =
            RedisPool::new_lazy(&settings).expect("test state must build a lazy Redis pool");
        AppState {
            settings: Arc::new(settings),
            redis,
            agent_connections: Arc::new(RwLock::new(HashMap::new())),
            sse_subscriber_count: Arc::new(SseSubscriberCount::default()),
            control_status: Arc::new(RwLock::new(ServerControlStatus::new(
                "agent-bus",
                "AgentHub",
            ))),
            shutdown_signal: Arc::new(Notify::new()),
            pubsub_workers: Arc::new(PubSubWorkers::default()),
            cloud_sync: None,
        }
    }

    // Protects http_health_handler's routing contract. A closed loopback port
    // must reject a route without exposing pool or storage details. A normal
    // request still returns its full diagnostic, even when Redis is down.
    #[tokio::test]
    async fn route_probe_rejects_unavailable_redis_and_keeps_diagnostics_separate() {
        let mut state = test_state();
        let settings = Arc::make_mut(&mut state.settings);
        settings.hub_identity = Some("test-hub".into());
        settings.redis_url = "redis://127.0.0.1:1/0".into();
        settings.database_url = None;
        for hint in [None, Some("route-v1"), Some("unknown")] {
            let mut headers = HeaderMap::new();
            if let Some(value) = hint {
                headers.insert("x-agent-bus-probe", HeaderValue::from_static(value));
            }
            let response = http_health_handler(
                State(state.clone()),
                Query(EncodingQuery { encoding: None }),
                headers,
            )
            .await
            .into_response();
            let minimal = hint == Some("route-v1");
            assert_eq!(response.headers()[header::VARY], "x-agent-bus-probe");
            assert_eq!(
                response.status(),
                if minimal {
                    StatusCode::SERVICE_UNAVAILABLE
                } else {
                    StatusCode::OK
                }
            );
            let bytes = to_bytes(response.into_body(), 65536).await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(body["hub_identity"], "test-hub");
            assert_eq!(body["ok"], false);
            assert_eq!(body.get("pool").is_none(), minimal);
            if minimal {
                assert_eq!(body.as_object().unwrap().len(), 3);
                assert!(body["build_version"].is_string());
            }
        }
    }

    #[test]
    fn dashboard_html_contains_health_values() {
        let health = make_health(true, true);
        let html = generate_dashboard_html(&health);

        assert!(html.contains("Agent Hub Dashboard"), "title missing");
        assert!(html.contains("Connected"), "redis status missing");
        assert!(html.contains("42"), "stream_length missing");
        assert!(html.contains("3805"), "pg_message_count missing");
        assert!(html.contains("881"), "pg_presence_count missing");
        assert!(html.contains("serde_json+lz4"), "codec missing");
    }

    #[test]
    fn dashboard_html_shows_redis_error_class_when_down() {
        let health = make_health(false, false);
        let html = generate_dashboard_html(&health);

        // Both Redis and PG are down — the err CSS class must appear.
        assert!(
            html.contains("class=\"stat-value err\""),
            "err class missing"
        );
        assert!(html.contains("Error"), "Redis error status missing");
        assert!(
            html.contains("Unavailable"),
            "PG unavailable status missing"
        );
    }

    #[test]
    fn dashboard_html_is_valid_html_structure() {
        let health = make_health(true, true);
        let html = generate_dashboard_html(&health);

        assert!(html.starts_with("<!DOCTYPE html>"), "DOCTYPE missing");
        assert!(html.contains("<html"), "html tag missing");
        assert!(html.contains("</html>"), "html close tag missing");
        assert!(html.contains("<head>"), "head tag missing");
        assert!(html.contains("</head>"), "head close tag missing");
        assert!(html.contains("<body>"), "body tag missing");
        assert!(html.contains("</body>"), "body close tag missing");
        assert!(html.contains("<script>"), "script tag missing");
        assert!(html.contains("setInterval"), "auto-refresh JS missing");
    }

    #[test]
    fn dashboard_html_contains_api_fetch_calls() {
        let health = make_health(true, true);
        let html = generate_dashboard_html(&health);

        assert!(
            html.contains("fetch('/presence')"),
            "presence fetch missing"
        );
        assert!(
            html.contains("fetch('/messages?since=60&limit=20')"),
            "messages fetch missing"
        );
        assert!(
            html.contains("fetch('/dashboard/data')"),
            "dashboard data fetch missing"
        );
        assert!(
            html.contains("setInterval(refresh, 10000)"),
            "10 s interval missing"
        );
    }

    #[test]
    fn dashboard_html_has_no_external_resources() {
        let health = make_health(true, true);
        let html = generate_dashboard_html(&health);

        // Must not reference any external CDN/font/script URLs.
        assert!(!html.contains("cdn."), "unexpected CDN reference");
        assert!(
            !html.contains("googleapis.com"),
            "unexpected Google reference"
        );
        assert!(!html.contains("unpkg.com"), "unexpected unpkg reference");
        assert!(!html.contains("<link"), "unexpected external link tag");
        assert!(!html.contains("src="), "unexpected external script src");
    }

    #[test]
    fn dashboard_write_errors_show_err_class_when_nonzero() {
        // make_health has pg_write_errors = 1, so err_class resolves to "err".
        let html = generate_dashboard_html(&make_health(true, true));
        // The format! macro must substitute the placeholder — raw placeholder must not appear.
        assert!(
            !html.contains("{err_class}"),
            "unformatted placeholder leaked into output"
        );
        // With write_errors = 1 the "err" class must be present somewhere.
        assert!(
            html.contains("class=\"stat-value err\""),
            "err class absent when write_errors > 0"
        );
        // Zero write errors should produce the "ok" class instead.
        let mut healthy = make_health(true, true);
        healthy.pg_write_errors = Some(0);
        let html_zero = generate_dashboard_html(&healthy);
        assert!(
            !html_zero.contains("class=\"stat-value err\""),
            "err class should be absent when write_errors = 0"
        );
        assert!(
            html_zero.contains("class=\"stat-value ok\""),
            "ok class should be present when write_errors = 0"
        );
    }

    #[test]
    fn server_control_status_defaults_to_running() {
        let status = ServerControlStatus::new("agent-bus", "AgentHub");
        assert_eq!(status.mode, ServerMode::Running);
        assert!(!status.write_blocked);
        assert_eq!(status.service_agent_id, "agent-bus");
        assert_eq!(status.service_name, "AgentHub");
        assert!(status.reason.is_none());
    }

    #[test]
    fn write_guard_response_blocks_mutations_during_maintenance() {
        let mut status = ServerControlStatus::new("agent-bus", "AgentHub");
        status.mode = ServerMode::Maintenance;
        status.write_blocked = true;
        status.reason = Some("deploy".to_owned());

        let (code, body) = write_guard_response(&status, "send").expect("guard should trigger");
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
        let body = serde_json::to_value(body.0).expect("body should serialize");
        assert_eq!(body["maintenance"]["mode"], "maintenance");
        assert_eq!(body["maintenance"]["reason"], "deploy");
        assert!(
            body["error"].as_str().unwrap_or_default().contains("send"),
            "error should mention blocked operation"
        );
    }

    #[test]
    fn write_guard_response_allows_mutations_while_running() {
        let status = ServerControlStatus::new("agent-bus", "AgentHub");
        assert!(write_guard_response(&status, "send").is_none());
    }

    #[tokio::test]
    async fn http_create_thread_handler_rejects_blank_created_by() {
        let result = http_create_thread_handler(
            State(test_state()),
            Ok(Json(HttpCreateThreadRequest {
                created_by: "   ".to_owned(),
                thread_id: Some("review-42".to_owned()),
                repo: Some("agent-bus".to_owned()),
                topic: Some("refactor".to_owned()),
            })),
        )
        .await;
        let Err(err) = result else {
            panic!("blank creator must fail");
        };

        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        let body = serde_json::to_value(err.1.0).expect("error body must serialize");
        assert_eq!(body["error"], "created_by must not be empty");
    }

    #[tokio::test]
    async fn http_join_thread_handler_rejects_blank_agent() {
        let result = http_join_thread_handler(
            State(test_state()),
            Path("review-42".to_owned()),
            Query(HttpThreadMemberQuery {
                agent: "   ".to_owned(),
            }),
        )
        .await;
        let Err(err) = result else {
            panic!("blank agent must fail");
        };

        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        let body = serde_json::to_value(err.1.0).expect("error body must serialize");
        assert_eq!(body["error"], "agent query parameter must not be empty");
    }

    #[tokio::test]
    async fn http_leave_thread_handler_rejects_blank_agent() {
        let result = http_leave_thread_handler(
            State(test_state()),
            Path("review-42".to_owned()),
            Query(HttpThreadMemberQuery {
                agent: "   ".to_owned(),
            }),
        )
        .await;
        let Err(err) = result else {
            panic!("blank agent must fail");
        };

        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        let body = serde_json::to_value(err.1.0).expect("error body must serialize");
        assert_eq!(body["error"], "agent query parameter must not be empty");
    }

    #[tokio::test]
    async fn http_get_thread_handler_rejects_blank_thread_id() {
        let result = http_get_thread_handler(State(test_state()), Path("   ".to_owned())).await;
        let Err(err) = result else {
            panic!("blank thread_id must fail");
        };

        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        let body = serde_json::to_value(err.1.0).expect("error body must serialize");
        assert_eq!(body["error"], "thread_id must not be empty");
    }

    #[tokio::test]
    async fn http_close_thread_handler_rejects_blank_thread_id() {
        let result = http_close_thread_handler(State(test_state()), Path("   ".to_owned())).await;
        let Err(err) = result else {
            panic!("blank thread_id must fail");
        };

        assert_eq!(err.0, StatusCode::BAD_REQUEST);
        let body = serde_json::to_value(err.1.0).expect("error body must serialize");
        assert_eq!(body["error"], "thread_id must not be empty");
    }

    #[test]
    fn dashboard_html_contains_claims_section() {
        let health = make_health(true, true);
        let html = generate_dashboard_html(&health);

        assert!(
            html.contains("id=\"claims-card\""),
            "claims card section missing"
        );
        assert!(
            html.contains("id=\"claims-total\""),
            "claims total element missing"
        );
        assert!(
            html.contains("id=\"claims-contested\""),
            "claims contested element missing"
        );
    }

    #[test]
    fn dashboard_html_contains_pending_acks_section() {
        let health = make_health(true, true);
        let html = generate_dashboard_html(&health);

        assert!(
            html.contains("id=\"acks-card\""),
            "pending acks card missing"
        );
        assert!(
            html.contains("id=\"acks-total\""),
            "pending acks total element missing"
        );
        assert!(html.contains("Awaiting ACK"), "pending acks label missing");
    }

    #[test]
    fn dashboard_html_contains_task_queues_section() {
        let health = make_health(true, true);
        let html = generate_dashboard_html(&health);

        assert!(
            html.contains("id=\"task-queues-section\""),
            "task queues section missing"
        );
        assert!(
            html.contains("id=\"task-queues-body\""),
            "task queues body element missing"
        );
        assert!(html.contains("Task Queues"), "task queues heading missing");
    }

    #[test]
    fn dashboard_html_contains_claims_detail_section() {
        let health = make_health(true, true);
        let html = generate_dashboard_html(&health);

        assert!(
            html.contains("id=\"claims-detail-section\""),
            "claims detail section missing"
        );
        assert!(
            html.contains("id=\"claims-detail-body\""),
            "claims detail body element missing"
        );
        assert!(
            html.contains("Claim Details"),
            "claims detail heading missing"
        );
    }

    #[test]
    fn dashboard_html_contains_claim_status_badge_function() {
        let health = make_health(true, true);
        let html = generate_dashboard_html(&health);

        assert!(
            html.contains("claimStatusBadge"),
            "claimStatusBadge JS function missing"
        );
    }

    #[test]
    fn dashboard_html_refresh_includes_dashboard_data() {
        let health = make_health(true, true);
        let html = generate_dashboard_html(&health);

        assert!(
            html.contains("refreshDashboardData"),
            "refreshDashboardData JS function missing"
        );
        // The refresh() function should call all three refresh functions
        assert!(
            html.contains("refreshDashboardData()"),
            "refreshDashboardData not called in refresh()"
        );
    }

    #[test]
    fn dispatch_mcp_method_initialize_reports_server_info() {
        let settings = agent_bus_core::settings::Settings::from_env();
        let response = dispatch_mcp_method(&settings, "initialize", &serde_json::json!({}));

        assert_eq!(response["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(response["result"]["serverInfo"]["name"], "agent-bus");
        assert_eq!(
            response["result"]["serverInfo"]["version"],
            env!("CARGO_PKG_VERSION")
        );
    }

    #[test]
    fn dispatch_mcp_method_tools_list_matches_transport_agnostic_definitions() {
        let settings = agent_bus_core::settings::Settings::from_env();
        let response = dispatch_mcp_method(&settings, "tools/list", &serde_json::json!({}));
        assert_eq!(response["result"]["ttlMs"], 0);
        assert_eq!(response["result"]["cacheScope"], "private");
        assert!(
            response["result"].get("resultType").is_none(),
            "the legacy HTTP endpoint must retain its negotiated result shape"
        );
        let decoded: rmcp::model::ListToolsResult =
            serde_json::from_value(response["result"].clone())
                .expect("HTTP cache hints satisfy the SDK wire types");
        assert_eq!(decoded.ttl_ms, Some(0));
        assert_eq!(decoded.cache_scope, Some(rmcp::model::CacheScope::Private));
        let tools = response["result"]["tools"]
            .as_array()
            .expect("tools/list must return an array");

        assert_eq!(tools.len(), tool_definitions().len());
        assert!(
            tools.iter().any(|tool| tool["name"] == "check_inbox"),
            "tools/list must expose the check_inbox bridge"
        );
        assert!(
            tools
                .iter()
                .all(|tool| tool.get("inputSchema").is_some() && tool.get("description").is_some()),
            "every tool entry must include schema and description"
        );
    }

    #[tokio::test]
    async fn mcp_http_response_echoes_session_and_request_id() {
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("mcp-session-id"),
            HeaderValue::from_static("session-test-1"),
        );

        let response = build_mcp_http_response(
            &headers,
            serde_json::json!("rpc-42"),
            serde_json::json!({"result": {"ok": true}}),
        );

        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get("mcp-session-id"),
            Some(&HeaderValue::from_static("session-test-1"))
        );
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body should be readable");
        let value: serde_json::Value =
            serde_json::from_slice(&body).expect("MCP JSON response should parse");
        assert_eq!(value["jsonrpc"], "2.0");
        assert_eq!(value["id"], "rpc-42");
        assert_eq!(value["result"]["ok"].as_bool(), Some(true));
    }

    #[tokio::test]
    async fn mcp_http_response_supports_sse_framing() {
        let mut headers = HeaderMap::new();
        headers.insert(
            header::ACCEPT,
            HeaderValue::from_static("text/event-stream"),
        );

        let response = build_mcp_http_response(
            &headers,
            serde_json::json!(7),
            serde_json::json!({"result": {"transport": "mcp-http"}}),
        );

        assert_eq!(response.status(), StatusCode::OK);
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        assert_eq!(content_type, "text/event-stream");
        let body = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body should be readable");
        let text = String::from_utf8(body.to_vec()).expect("SSE body should be UTF-8");
        assert!(
            text.starts_with("data: "),
            "SSE body must start with data: {text}"
        );
        assert!(
            text.ends_with("\n\n"),
            "SSE event must be terminated: {text}"
        );
        let json_text = text
            .strip_prefix("data: ")
            .and_then(|value| value.strip_suffix("\n\n"))
            .expect("SSE data frame should contain one JSON payload");
        let value: serde_json::Value =
            serde_json::from_str(json_text).expect("SSE data should be JSON-RPC");
        assert_eq!(value["jsonrpc"], "2.0");
        assert_eq!(value["id"], 7);
        assert_eq!(value["result"]["transport"], "mcp-http");
    }

    #[test]
    fn dispatch_mcp_method_surfaces_tool_validation_errors() {
        let settings = agent_bus_core::settings::Settings::from_env();
        let response = dispatch_mcp_method(
            &settings,
            "tools/call",
            &serde_json::json!({
                "name": "check_inbox",
                "arguments": {}
            }),
        );

        assert_eq!(response["error"]["code"], -32602);
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("agent"),
            "validation errors should mention the missing required field"
        );
    }

    #[test]
    fn dispatch_mcp_method_rejects_unknown_tool_arguments_as_invalid_params() {
        let settings = agent_bus_core::settings::Settings::from_env();
        let response = dispatch_mcp_method(
            &settings,
            "tools/call",
            &serde_json::json!({
                "name": "negotiate",
                "arguments": {"z_unknown": true, "a_unknown": false}
            }),
        );

        assert_eq!(response["error"]["code"], -32602);
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("a_unknown, z_unknown"),
            "unknown argument names should be sorted for deterministic diagnostics"
        );
    }

    #[test]
    fn dispatch_mcp_method_rejects_unknown_methods() {
        let settings = agent_bus_core::settings::Settings::from_env();
        let response = dispatch_mcp_method(&settings, "nope/method", &serde_json::json!({}));

        assert_eq!(response["error"]["code"], -32601);
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("method not found"),
            "unknown methods should produce JSON-RPC method-not-found errors"
        );
    }
}
