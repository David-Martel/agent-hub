//! Shared HTTP client helpers for CLI server-mode routing.

#[cfg(feature = "server-mode")]
use std::collections::HashMap;
#[cfg(feature = "server-mode")]
use std::sync::{Arc, Mutex, OnceLock};
#[cfg(any(feature = "server-mode", windows))]
use std::time::Duration;

#[cfg(any(feature = "server-mode", windows))]
use anyhow::Context as _;
use anyhow::Result;
#[cfg(feature = "server-mode")]
use reqwest::StatusCode;

#[cfg(feature = "server-mode")]
use agent_bus_core::hub::HubBackend;
#[cfg(feature = "server-mode")]
use agent_bus_core::hub::{
    ProbeInfo, invalidate_configured_cache, resolve_authoritative_hub,
    resolve_authoritative_hub_concurrent, resolve_configured_hub,
    resolve_configured_hub_concurrent,
};
#[cfg(feature = "server-mode")]
use agent_bus_core::hub_candidates::{HubAuth, SystemEnv};
#[cfg(feature = "server-mode")]
use agent_bus_core::link_route::{AsyncProbe, ProbeFuture};
#[cfg(feature = "server-mode")]
use agent_bus_core::settings::redact_url;

use crate::settings::Settings;

#[cfg(feature = "server-mode")]
type ClientResult = std::result::Result<Arc<reqwest::Client>, String>;
#[cfg(feature = "server-mode")]
static SERVER_CLIENTS: OnceLock<Mutex<HashMap<(u64, bool), ClientResult>>> = OnceLock::new();

#[cfg(feature = "server-mode")]
const SERVER_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// Startup configuration; credentials themselves are resolved for each request.
#[cfg(feature = "server-mode")]
static SERVER_SETTINGS: OnceLock<Settings> = OnceLock::new();

/// Record candidate configuration before the first server-mode request.
#[cfg(feature = "server-mode")]
pub(crate) fn init_server_auth(settings: &Settings) {
    let _ = SERVER_SETTINGS.set(settings.clone());
}

#[cfg(not(feature = "server-mode"))]
pub(crate) fn init_server_auth(_settings: &Settings) {}

#[cfg(feature = "server-mode")]
fn server_settings() -> Settings {
    SERVER_SETTINGS
        .get()
        .cloned()
        .unwrap_or_else(Settings::from_env)
}

#[cfg(feature = "server-mode")]
fn client_for_settings(settings: &Settings) -> Result<Arc<reqwest::Client>> {
    client_with_retry_policy(settings, true)
}

#[cfg(feature = "server-mode")]
fn client_with_retry_policy(
    settings: &Settings,
    allow_protocol_retries: bool,
) -> Result<Arc<reqwest::Client>> {
    let mut clients = SERVER_CLIENTS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .map_err(|_error| anyhow::anyhow!("guarded HTTP client cache lock poisoned"))?;
    clients
        .entry((settings.probe_connect_timeout_ms, allow_protocol_retries))
        .or_insert_with(|| {
            let builder = reqwest::Client::builder()
                .connect_timeout(Duration::from_millis(settings.probe_connect_timeout_ms))
                .timeout(SERVER_REQUEST_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none());
            // A consuming Task DELETE must disable even reqwest's default
            // protocol-NACK retries. Other existing calls keep their policy.
            let builder = if allow_protocol_retries {
                builder
            } else {
                builder.retry(reqwest::retry::never())
            };
            builder.build().map(Arc::new).map_err(|error| {
                format!("failed to build guarded server-mode HTTP client: {error}")
            })
        })
        .clone()
        .map_err(|error| anyhow::anyhow!("{error}"))
}

#[cfg(feature = "server-mode")]
fn server_client() -> Result<Arc<reqwest::Client>> {
    client_for_settings(&server_settings())
}

#[cfg(feature = "server-mode")]
fn authed_request(
    settings: &Settings,
    url: &str,
    request: reqwest::RequestBuilder,
) -> Result<reqwest::RequestBuilder> {
    reject_hub_config_error(settings)?;
    let auth = HubAuth::new(
        settings.auth_token.clone(),
        settings.effective_hub_candidates(),
    );
    let token = auth
        .credential_for_url(url, &SystemEnv)
        .map_err(|reason| anyhow::anyhow!("refusing request to {}: {reason}", redact_url(url)))?;
    Ok(match token {
        Some(token) => request.bearer_auth(token.expose()),
        None => request,
    })
}

#[cfg(feature = "server-mode")]
fn reject_hub_config_error(settings: &Settings) -> Result<()> {
    if let Some(error) = &settings.hub_config_error {
        anyhow::bail!("invalid hub candidate configuration: {error}");
    }
    if !(1..=30_000).contains(&settings.probe_connect_timeout_ms) {
        anyhow::bail!("probe_connect_timeout_ms must be between 1 and 30000");
    }
    Ok(())
}

#[cfg(feature = "server-mode")]
async fn send_json(
    settings: &Settings,
    client: &reqwest::Client,
    method: reqwest::Method,
    url: &str,
    payload: Option<&serde_json::Value>,
    timeout: Option<Duration>,
) -> Result<serde_json::Value> {
    let request = client.request(method.clone(), url);
    send_guarded_json(settings, client, method, url, payload, timeout, request).await
}

#[cfg(feature = "server-mode")]
async fn send_guarded_json(
    settings: &Settings,
    client: &reqwest::Client,
    method: reqwest::Method,
    url: &str,
    payload: Option<&serde_json::Value>,
    timeout: Option<Duration>,
    request: reqwest::RequestBuilder,
) -> Result<serde_json::Value> {
    let mut request = authed_request(settings, url, request)?;
    if let Some(payload) = payload {
        request = request.json(payload);
    }
    if let Some(timeout) = timeout {
        request = request.timeout(timeout);
    }
    let request = request
        .build()
        .context("failed to build guarded hub request")?;
    let sent_token = request
        .headers()
        .get(reqwest::header::AUTHORIZATION)
        .and_then(|header| header.to_str().ok())
        .and_then(|header| header.strip_prefix("Bearer "))
        .map(str::to_owned);
    let response = client
        .execute(request)
        .await
        .inspect_err(|_| invalidate_configured_cache(settings))
        .with_context(|| format!("{method} {url} failed"))?;
    decode_json_response(method.as_str(), url, response, sent_token.as_deref())
        .await
        .inspect_err(|_| invalidate_configured_cache(settings))
}

#[cfg(feature = "server-mode")]
fn http_status_error(method: &str, url: &str, status: StatusCode, body: &str) -> anyhow::Error {
    let url = redact_url(url);
    let body = body.trim();
    let body = if body.is_empty() {
        "<empty response body>"
    } else {
        body
    };

    if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        anyhow::anyhow!(
            "{method} {url} returned HTTP {status}. \
             The AgentHub service requires bearer-token auth. Check this candidate's \
             token_file/token_env or the permitted AGENT_BUS_AUTH_TOKEN/auth_token configuration; \
             never reuse the on-site token for a public cloud candidate."
        )
    } else {
        anyhow::anyhow!("{method} {url} returned HTTP {status}: {body}")
    }
}

#[cfg(feature = "server-mode")]
async fn decode_json_response(
    method: &str,
    url: &str,
    response: reqwest::Response,
    sent_token: Option<&str>,
) -> Result<serde_json::Value> {
    let status = response.status();
    let text = response
        .text()
        .await
        .with_context(|| format!("{method} {url} response body read failed"))?;
    let parsed = serde_json::from_str::<serde_json::Value>(&text);

    if !status.is_success() {
        let diagnostic = match &parsed {
            Ok(body) => redact_json_body(body, sent_token).to_string(),
            Err(_) => "<non-JSON response body omitted>".to_owned(),
        };
        return Err(http_status_error(method, url, status, &diagnostic));
    }

    parsed.map_err(|error| {
        anyhow::anyhow!("{method} {} returned HTTP {status} but the response was not JSON (line {}, column {}); response body omitted",
            redact_url(url), error.line(), error.column())
    })
}

#[cfg(feature = "server-mode")]
fn redact_sent_token(text: &str, sent_token: Option<&str>) -> String {
    match sent_token.filter(|token| !token.is_empty()) {
        Some(token) => text.replace(token, "<redacted>"),
        None => text.to_owned(),
    }
}

#[cfg(feature = "server-mode")]
fn redact_json_body(body: &serde_json::Value, sent_token: Option<&str>) -> serde_json::Value {
    use serde_json::Value;
    match body {
        Value::String(text) => Value::String(redact_sent_token(text, sent_token)),
        Value::Array(values) => Value::Array(
            values
                .iter()
                .map(|value| redact_json_body(value, sent_token))
                .collect(),
        ),
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, value)| {
                    (
                        redact_sent_token(key, sent_token),
                        redact_json_body(value, sent_token),
                    )
                })
                .collect(),
        ),
        _ => body.clone(),
    }
}

#[cfg(feature = "server-mode")]
fn run_server_future<T>(future: impl Future<Output = Result<T>>) -> Result<T> {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        tokio::task::block_in_place(|| handle.block_on(future))
    } else {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .context("failed to build server-mode runtime")?
            .block_on(future)
    }
}

/// Returns `true` when the caller should route through the HTTP service
/// instead of connecting to Redis directly.
///
/// Checks the whole ordered candidate list (`server_urls`), not just the
/// single-URL `server_url` alias, so `AGENT_BUS_SERVER_URLS` alone (with no
/// `AGENT_BUS_SERVER_URL`) is enough to opt a command into server mode (#78).
#[cfg(feature = "server-mode")]
pub(crate) fn use_server_mode(settings: &Settings) -> bool {
    settings.hub_config_error.is_some() || !settings.server_urls.is_empty()
}

/// Probe one candidate hub's `/health` for [`resolve_configured_hub`]. Returns `None` on
/// any failure â€” unreachable, timeout, non-2xx, or an unparseable body â€”
/// [`resolve_configured_hub`] does not distinguish why a probe failed.
#[cfg(feature = "server-mode")]
fn probe_hub_health(settings: &Settings, url: &str) -> Option<ProbeInfo> {
    let client = client_for_settings(settings).ok()?;
    run_server_future(async { Ok(probe_hub_health_async(settings, &client, url).await) })
        .ok()
        .flatten()
}

/// The asynchronous `/health` probe shared by the serial walk and the
/// concurrent race: one authenticated GET bounded by the connect budget.
#[cfg(feature = "server-mode")]
async fn probe_hub_health_async(
    settings: &Settings,
    client: &reqwest::Client,
    url: &str,
) -> Option<ProbeInfo> {
    use agent_bus_core::redis_bus::{ROUTE_PROBE_HEADER, ROUTE_PROBE_VERSION};
    let health_url = format!("{url}/health");
    let health = match send_guarded_json(
        settings,
        client,
        reqwest::Method::GET,
        &health_url,
        None,
        Some(Duration::from_millis(settings.probe_connect_timeout_ms)),
        client
            .get(&health_url)
            .header(ROUTE_PROBE_HEADER, ROUTE_PROBE_VERSION),
    )
    .await
    {
        Ok(health) => health,
        Err(error) => {
            // send_json already scrubs the actual sent credential from
            // diagnostics; never log request headers or raw response bodies.
            tracing::debug!(hub = %redact_url(url), error = %format!("{error:#}"), "hub health probe failed");
            return None;
        }
    };
    Some(ProbeInfo {
        build_version: health
            .get("build_version")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        hub_identity: health
            .get("hub_identity")
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
    })
}

/// Resolve which hub backend `settings.server_urls` currently points at
/// (#78): the first reachable candidate (`Remote`, `authoritative` iff it was
/// index 0), `Offline` if candidates are configured but none answered, or
/// `Local` if none are configured at all. Never falls back to a local Redis
/// read/write when candidates were configured but unreachable â€” that is
/// exactly the split-brain island #78 reports.
#[cfg(feature = "server-mode")]
pub(crate) fn active_hub_backend(settings: &Settings) -> HubBackend {
    if let Some(probe) = hub_probe(settings)
        && let Some(backend) = run_race_future(resolve_configured_hub_concurrent(settings, &probe))
    {
        return backend;
    }
    resolve_configured_hub(settings, &mut |url: &str| probe_hub_health(settings, url))
}

/// An owned `/health` probe that the resolver can run for many candidates at
/// once, or `None` when the guarded HTTP client cannot be built (the serial
/// walk then reports every candidate as unreachable, as before).
#[cfg(feature = "server-mode")]
fn hub_probe(settings: &Settings) -> Option<AsyncProbe> {
    let client = client_for_settings(settings).ok()?;
    let settings = Arc::new(settings.clone());
    Some(Arc::new(move |url: String| -> ProbeFuture {
        let (settings, client) = (Arc::clone(&settings), Arc::clone(&client));
        Box::pin(async move { probe_hub_health_async(&settings, &client, &url).await })
    }))
}

/// Drive `future` to completion from synchronous code.
///
/// On a runtime of its own the runtime is torn down with
/// `shutdown_background`: a cancelled probe may still be inside a blocking
/// name lookup, and waiting for it would hand back the time the race saved.
#[cfg(feature = "server-mode")]
fn run_race_future<T>(future: impl Future<Output = T>) -> Option<T> {
    if tokio::runtime::Handle::try_current().is_ok() {
        return agent_bus_core::hub::block_on_ambient(future);
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    let output = runtime.block_on(future);
    runtime.shutdown_background();
    Some(output)
}

/// Render an `HubBackend::Offline` state as the loud, explicit error used by
/// CLI commands that must refuse rather than silently read or write a local
/// store when no configured hub candidate answered.
#[cfg(feature = "server-mode")]
pub(crate) fn offline_error(command: &str, tried: &[String]) -> anyhow::Error {
    anyhow::anyhow!(
        "{command}: offline: no authoritative hub reachable (tried {tried:?}). This client is \
         configured with remote hub candidates (AGENT_BUS_SERVER_URLS/AGENT_BUS_SERVER_URL) and \
         has no local bus of its own; refusing to silently read or write a local store and \
         report it as fleet state."
    )
}

/// Render the "claim pending" error used specifically for claim-authority
/// operations (`claim`, `renew-claim`, `release-claim`, `resolve`) -- the
/// operator's exact wording, distinct from `offline_error` because a caller
/// polling for a claim needs to know this is a retryable "not yet", not a
/// hard failure. Used both when no candidate answered at all AND when a
/// candidate answered but was not the authoritative (first-priority) one:
/// once a second, later hub tier exists (e.g. a Cloudflare-hosted fallback),
/// there must be exactly one claims authority, never a grant against
/// whichever candidate happened to answer.
#[cfg(feature = "server-mode")]
pub(crate) fn claim_pending_error(command: &str, tried: &[String]) -> anyhow::Error {
    anyhow::anyhow!(
        "{command}: claim pending: no authoritative hub reachable (tried {tried:?}); exclusive \
         claims cannot be granted, renewed, released or resolved against a non-authoritative \
         fallback or while offline. Retry once the first-priority hub in \
         AGENT_BUS_SERVER_URLS/AGENT_BUS_SERVER_URL is reachable."
    )
}

/// Resolve the base URL for an ordinary (non-claim-authority) HTTP request:
/// `send`/`read`/`presence`/`presence-list`/`batch-send`/`knock`/
/// `compact-context`. Any reachable candidate is fine here -- a fallback
/// answering is still the fleet, just not the highest-priority path to it.
/// Returns the loud offline error when no candidate answered.
///
/// # Errors
/// Returns [`offline_error`] when every candidate is unreachable, or an
/// internal error if called while in local-only mode (a caller bug: every
/// call site guards on [`use_server_mode`] first).
#[cfg(feature = "server-mode")]
pub(crate) fn resolve_hub_url(settings: &Settings, command: &str) -> Result<String> {
    reject_hub_config_error(settings)?;
    match active_hub_backend(settings) {
        HubBackend::Remote { url, .. } => Ok(url),
        HubBackend::Offline { tried, .. } => Err(offline_error(command, &tried)),
        HubBackend::Local => Err(anyhow::anyhow!(
            "{command}: resolve_hub_url called with no hub candidates configured (local-only \
             mode) -- this is a caller bug, not an offline condition; check use_server_mode first"
        )),
    }
}

/// Resolve the base URL for a claim-AUTHORITY operation: `claim`,
/// `renew-claim`, `release-claim`, `resolve`. Only the authoritative
/// (first-priority) candidate may grant, renew, release or resolve an
/// exclusive claim -- never a reachable-but-lower-priority fallback, and
/// never a silent local grant. Both "no candidate reachable" and "a
/// candidate answered but is not authoritative" yield the same "claim
/// pending" error: a caller polling for the claim should retry either way,
/// not distinguish the two.
///
/// # Errors
/// Returns [`claim_pending_error`] unless the authoritative candidate itself
/// answered, or an internal error if called while in local-only mode (a
/// caller bug: every call site guards on [`use_server_mode`] first).
#[cfg(feature = "server-mode")]
pub(crate) fn resolve_authoritative_claim_url(
    settings: &Settings,
    command: &str,
) -> Result<String> {
    reject_hub_config_error(settings)?;
    let backend = match hub_probe(settings)
        .and_then(|probe| run_race_future(resolve_authoritative_hub_concurrent(settings, &probe)))
    {
        Some(backend) => backend,
        None => {
            resolve_authoritative_hub(settings, &mut |url: &str| probe_hub_health(settings, url))
        }
    };
    match backend {
        HubBackend::Remote {
            url,
            authoritative: true,
            ..
        } => Ok(url),
        HubBackend::Remote { tried, .. } | HubBackend::Offline { tried, .. } => {
            Err(claim_pending_error(command, &tried))
        }
        HubBackend::Local => Err(anyhow::anyhow!(
            "{command}: resolve_authoritative_claim_url called with no hub candidates configured \
             (local-only mode) -- this is a caller bug, not an offline condition; check \
             use_server_mode first"
        )),
    }
}

#[cfg(feature = "server-mode")]
#[derive(serde::Deserialize)]
#[serde(tag = "event", rename_all = "lowercase")]
enum WatchEvent {
    Message {
        message: Box<crate::models::Message>,
    },
    Presence {
        presence: crate::models::Presence,
    },
    #[serde(other)]
    Other,
}

/// Decode the hub's LF or CRLF event-stream records across arbitrary HTTP chunks.
#[cfg(feature = "server-mode")]
#[derive(Default)]
struct WatchDecoder {
    line: Vec<u8>,
    data: Vec<u8>,
}

#[cfg(feature = "server-mode")]
impl WatchDecoder {
    fn consume(&mut self, segment: &[u8]) -> Result<Option<WatchEvent>> {
        // Allow a 1 MiB body even if every byte is JSON-escaped.
        anyhow::ensure!(
            self.line.len() + self.data.len() + segment.len() <= 8 * 1024 * 1024,
            "watch event too large"
        );
        let Some(end) = segment.strip_suffix(b"\n") else {
            self.line.extend_from_slice(segment);
            return Ok(None);
        };
        self.line.extend_from_slice(end);
        let line = self.line.strip_suffix(b"\r").unwrap_or(&self.line);
        let mut event = None;
        if line.is_empty() && !self.data.is_empty() {
            event = Some(
                serde_json::from_slice(&self.data)
                    .map_err(|_payload| anyhow::anyhow!("invalid watch event"))?,
            );
            self.data.clear();
        } else if let Some(value) = line.strip_prefix(b"data:") {
            self.data
                .extend_from_slice(value.strip_prefix(b" ").unwrap_or(value));
            self.data.push(b'\n');
        }
        self.line.clear();
        Ok(event)
    }
}

/// Stream the selected hub's notifications, with history from that same hub.
#[cfg(feature = "server-mode")]
pub(crate) fn watch_hub(
    settings: &Settings,
    agent: &str,
    history: u64,
    broadcast: bool,
    encoding: &crate::output::Encoding,
) -> Result<()> {
    use crate::models::{MAX_HISTORY_MINUTES, Message};
    use crate::output::{output_message, output_presence};

    let base = resolve_hub_url(settings, "watch")?;
    let endpoint = |path: &str| -> Result<reqwest::Url> {
        let mut url = reqwest::Url::parse(&format!("{base}/{path}"))?;
        url.query_pairs_mut()
            .append_pair("agent", agent)
            .append_pair("broadcast", if broadcast { "true" } else { "false" });
        Ok(url)
    };
    let matches = |to: &str| to == agent || (broadcast && to == "all");
    run_server_future(async {
        // The regular JSON client's total timeout would kill a healthy idle stream.
        // Bound connection and response headers instead. Never forward credentials.
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(settings.probe_connect_timeout_ms))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let url = endpoint("events")?;
        let request = authed_request(settings, url.as_str(), client.get(url.clone()))?
            .header(reqwest::header::ACCEPT, "text/event-stream");
        let mut response = tokio::time::timeout(SERVER_REQUEST_TIMEOUT, request.send())
            .await
            .context("watch stream handshake timed out")?
            .map_err(reqwest::Error::without_url)?;
        let mime = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .split(';')
            .next()
            .unwrap_or_default()
            .trim();
        anyhow::ensure!(
            response.status() == StatusCode::OK && mime.eq_ignore_ascii_case("text/event-stream"),
            "watch expected an event stream, got HTTP {}",
            response.status()
        );

        // Open the subscription before fetching history. Keep only the overlap
        // IDs, never an unbounded set of everything seen during a long watch.
        let mut replay = std::collections::HashSet::new();
        if history > 0 {
            let mut url = endpoint("messages")?;
            url.query_pairs_mut()
                .append_pair("since", &MAX_HISTORY_MINUTES.to_string())
                .append_pair("limit", &history.to_string());
            let messages = send_json(
                settings,
                &client,
                reqwest::Method::GET,
                url.as_str(),
                None,
                Some(SERVER_REQUEST_TIMEOUT),
            )
            .await?;
            let messages: Vec<Message> = serde_json::from_value(messages)
                .map_err(|_payload| anyhow::anyhow!("watch history is not a message list"))?;
            for msg in messages {
                if matches(&msg.to) {
                    output_message(&msg, encoding);
                    replay.insert(msg.id);
                }
            }
        }

        let mut decoder = WatchDecoder::default();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(reqwest::Error::without_url)?
        {
            for segment in chunk.split_inclusive(|&b| b == b'\n') {
                match decoder.consume(segment)? {
                    Some(WatchEvent::Message { message }) if matches(&message.to) => {
                        if !replay.remove(&message.id) {
                            output_message(&message, encoding);
                        }
                    }
                    Some(WatchEvent::Presence { mut presence }) if presence.agent == agent => {
                        if matches!(
                            encoding,
                            crate::output::Encoding::Human | crate::output::Encoding::Toon
                        ) {
                            for field in [
                                &mut presence.agent,
                                &mut presence.status,
                                &mut presence.timestamp_utc,
                                &mut presence.session_id,
                            ] {
                                field.retain(|ch| !ch.is_control());
                            }
                        }
                        output_presence(&presence, encoding);
                    }
                    _ => {}
                }
            }
        }
        anyhow::bail!("watch stream ended; reconcile missed events with a scoped read")
    })
}

/// Performs a `GET` request and returns the parsed JSON body.
///
/// # Errors
///
/// Returns an error if the URL is unreachable, the response is not 2xx,
/// or JSON deserialisation fails.
#[cfg(feature = "server-mode")]
pub(crate) fn http_get(url: &str) -> Result<serde_json::Value> {
    let settings = server_settings();
    let client = server_client()?;
    run_server_future(send_json(
        &settings,
        &client,
        reqwest::Method::GET,
        url,
        None,
        None,
    ))
}

/// Performs a `POST` request with a JSON body and returns the parsed JSON
/// response.
///
/// # Errors
///
/// Returns an error if the request fails, the server returns a non-2xx status,
/// or JSON deserialisation fails.
#[cfg(feature = "server-mode")]
pub(crate) fn http_post(url: &str, body: &serde_json::Value) -> Result<serde_json::Value> {
    let settings = server_settings();
    let client = server_client()?;
    run_server_future(send_json(
        &settings,
        &client,
        reqwest::Method::POST,
        url,
        Some(body),
        None,
    ))
}

/// Performs a `PUT` request with a JSON body and returns the parsed JSON
/// response.
///
/// # Errors
///
/// Returns an error on network failure, non-2xx response, or JSON error.
#[cfg(feature = "server-mode")]
pub(crate) fn http_put(url: &str, body: &serde_json::Value) -> Result<serde_json::Value> {
    let settings = server_settings();
    let client = server_client()?;
    run_server_future(send_json(
        &settings,
        &client,
        reqwest::Method::PUT,
        url,
        Some(body),
        None,
    ))
}

/// Send one consuming DELETE and decode its response without retrying.
///
/// # Errors
/// Returns an error on network failure, non-2xx response, or JSON error.
#[cfg(feature = "server-mode")]
pub(crate) fn http_delete(url: &str) -> Result<serde_json::Value> {
    let settings = server_settings();
    let client = client_with_retry_policy(&settings, false)?;
    run_server_future(send_json(
        &settings,
        &client,
        reqwest::Method::DELETE,
        url,
        None,
        None,
    ))
}

pub(crate) fn resolved_service_base_url(settings: &Settings, base_url: Option<&str>) -> String {
    #[cfg(feature = "server-mode")]
    {
        base_url
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned)
            .or_else(|| settings.server_url.clone())
            .unwrap_or_else(|| format!("http://{}:8400", settings.server_host))
    }

    #[cfg(not(feature = "server-mode"))]
    {
        let _ = (settings, base_url);
        "http://localhost:8400".to_owned()
    }
}

pub(crate) fn post_service_action(
    base_url: &str,
    action: &str,
    reason: Option<&str>,
) -> Result<serde_json::Value> {
    #[cfg(feature = "server-mode")]
    {
        let url = format!("{base_url}/admin/service/control");
        let mut payload = serde_json::json!({ "action": action });
        if let Some(reason) = reason.filter(|value| !value.trim().is_empty()) {
            payload["reason"] = serde_json::Value::String(reason.to_owned());
        }
        http_post(&url, &payload)
    }

    #[cfg(not(feature = "server-mode"))]
    {
        let _ = (base_url, action, reason);
        anyhow::bail!("service admin HTTP actions require the 'server-mode' feature")
    }
}

pub(crate) fn wait_for_health(base_url: &str, timeout_seconds: u64) -> Result<serde_json::Value> {
    #[cfg(feature = "server-mode")]
    {
        let base_url = base_url.to_owned();
        let settings = server_settings();
        reject_hub_config_error(&settings)?;
        run_server_future(async move {
            let deadline =
                tokio::time::Instant::now() + Duration::from_secs(timeout_seconds.max(1));
            let health_url = format!("{base_url}/health");

            loop {
                let request =
                    authed_request(&settings, &health_url, server_client()?.get(&health_url))?;
                if let Ok(response) = request.send().await
                    && response.status().is_success()
                {
                    let body: serde_json::Value = response
                        .json()
                        .await
                        .context("HTTP health response JSON decode failed")?;
                    if body.get("ok").and_then(serde_json::Value::as_bool) == Some(true) {
                        return Ok(body);
                    }
                }

                if tokio::time::Instant::now() >= deadline {
                    anyhow::bail!("timed out waiting for healthy service at {health_url}");
                }

                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        })
    }

    #[cfg(not(feature = "server-mode"))]
    {
        let _ = (base_url, timeout_seconds);
        anyhow::bail!("health polling requires the 'server-mode' feature")
    }
}

#[cfg(windows)]
pub(crate) fn query_windows_service_state(service_name: &str) -> Result<Option<String>> {
    let output = std::process::Command::new("sc.exe")
        .args(["query", service_name])
        .output()
        .with_context(|| format!("failed to query Windows service '{service_name}'"))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        let combined = format!("{stdout}\n{stderr}");
        if combined.contains("1060") || combined.contains("does not exist") {
            return Ok(None);
        }
        anyhow::bail!("sc.exe query {service_name} failed: {}", combined.trim());
    }

    for line in stdout.lines() {
        if let Some((_, rest)) = line.split_once(':')
            && line.contains("STATE")
        {
            let state = rest
                .split_whitespace()
                .nth(1)
                .map_or_else(|| rest.trim().to_owned(), str::to_owned);
            return Ok(Some(state));
        }
    }

    Ok(Some("UNKNOWN".to_owned()))
}

#[cfg(not(windows))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "signature must match the #[cfg(windows)] variant that can fail"
)]
pub(crate) fn query_windows_service_state(_service_name: &str) -> Result<Option<String>> {
    Ok(None)
}

#[cfg(windows)]
pub(crate) fn wait_for_windows_service_state(
    service_name: &str,
    desired_state: &str,
    timeout_seconds: u64,
) -> Result<String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(timeout_seconds.max(1));
    let desired = desired_state.to_uppercase();

    loop {
        match query_windows_service_state(service_name)? {
            Some(state) if state.eq_ignore_ascii_case(&desired) => return Ok(state),
            Some(_) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(500));
            }
            Some(state) => anyhow::bail!(
                "timed out waiting for Windows service '{service_name}' to reach {desired}; last state={state}"
            ),
            None => anyhow::bail!("Windows service '{service_name}' is not installed"),
        }
    }
}

#[cfg(not(windows))]
pub(crate) fn wait_for_windows_service_state(
    _service_name: &str,
    _desired_state: &str,
    _timeout_seconds: u64,
) -> Result<String> {
    anyhow::bail!("Windows service control is only supported on Windows")
}

#[cfg(windows)]
pub(crate) fn sc_action(service_name: &str, action: &str) -> Result<()> {
    let output = std::process::Command::new("sc.exe")
        .args([action, service_name])
        .output()
        .with_context(|| format!("failed to run sc.exe {action} {service_name}"))?;
    if output.status.success() {
        return Ok(());
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    anyhow::bail!(
        "sc.exe {action} {service_name} failed: {}",
        format!("{stdout}\n{stderr}").trim()
    )
}

#[cfg(not(windows))]
pub(crate) fn sc_action(_service_name: &str, _action: &str) -> Result<()> {
    anyhow::bail!("Windows service control is only supported on Windows")
}

pub(crate) fn service_status_payload(
    base_url: &str,
    configured_service_name: &str,
    windows_service_state: Option<&str>,
    admin_status: Option<&serde_json::Value>,
) -> serde_json::Value {
    serde_json::json!({
        "base_url": base_url,
        "service_name": configured_service_name,
        "windows_service_state": windows_service_state,
        "admin": admin_status,
    })
}

#[cfg(all(test, feature = "server-mode"))]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    struct GatedDns {
        gate: std::sync::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        started: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        finished: std::sync::mpsc::Sender<()>,
    }

    impl reqwest::dns::Resolve for GatedDns {
        fn resolve(&self, _name: reqwest::dns::Name) -> reqwest::dns::Resolving {
            let gate = self.gate.lock().unwrap().take().unwrap();
            let started = self.started.lock().unwrap().take().unwrap();
            let finished = self.finished.clone();
            let worker = tokio::task::spawn_blocking(move || {
                let _ = started.send(());
                let _ = gate.recv_timeout(Duration::from_secs(10));
                let _ = finished.send(());
            });
            Box::pin(async move {
                let _ = worker.await;
                Err(std::io::Error::other("owned gated DNS fixture completed").into())
            })
        }
    }

    fn assert_cli_runtime_releases_cancelled_dns(return_error: bool) {
        let (release, gate) = std::sync::mpsc::channel();
        let (started, ready) = tokio::sync::oneshot::channel();
        let (finished, worker_finished) = std::sync::mpsc::channel();
        let (action_done, action_returned) = std::sync::mpsc::channel();
        let (owner_done, owner_returned) = std::sync::mpsc::channel();
        let resolver = std::sync::Arc::new(GatedDns {
            gate: std::sync::Mutex::new(Some(gate)),
            started: std::sync::Mutex::new(Some(started)),
            finished,
        });
        let owner = std::thread::Builder::new()
            .stack_size(crate::MAIN_THREAD_STACK_BYTES)
            .spawn(move || {
                let result = crate::run_with_cli_runtime(|| {
                    let client = reqwest::Client::builder()
                        .no_proxy()
                        .dns_resolver(resolver)
                        .build()?;
                    let raced = run_race_future(async {
                        let request = client.get("http://owned-dns.invalid/health").send();
                        tokio::pin!(request);
                        tokio::select! {
                            response = &mut request => anyhow::bail!(
                                "request unexpectedly completed before gate release: {response:?}"
                            ),
                            started = ready => {
                                started.context("DNS worker did not signal readiness")?;
                                Ok(())
                            }
                        }
                    })
                    .context("ambient request race did not run")?;
                    raced?;
                    let _ = action_done.send(());
                    if return_error {
                        anyhow::bail!("synthetic command error");
                    }
                    Ok(())
                });
                let _ = owner_done.send(result.map_err(|error| error.to_string()));
            })
            .unwrap();

        // Gather observations before releasing the owned worker, but defer all
        // assertions until cleanup so a RED result cannot strand a DNS thread.
        let action_ready = action_returned.recv_timeout(Duration::from_secs(3));
        let returned = owner_returned.recv_timeout(Duration::from_secs(2));
        let worker_still_gated = matches!(
            worker_finished.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        );
        let _ = release.send(());
        let worker_reaped = worker_finished.recv_timeout(Duration::from_secs(12));
        let eventual_return = returned
            .is_err()
            .then(|| owner_returned.recv_timeout(Duration::from_secs(3)));
        let joined = owner.join();

        assert!(
            action_ready.is_ok(),
            "actual DNS worker/race never became ready"
        );
        assert!(worker_reaped.is_ok(), "owned DNS worker failed to finish");
        assert!(joined.is_ok(), "runtime owner thread panicked");
        assert!(
            worker_still_gated,
            "DNS worker ended before the owner observation"
        );
        assert!(
            returned.is_ok(),
            "runtime destruction waited for cancelled DNS: {eventual_return:?}"
        );
        let result = returned.unwrap();
        if return_error {
            assert_eq!(result.unwrap_err(), "synthetic command error");
        } else {
            assert!(result.is_ok(), "{result:?}");
        }
    }

    // Protects: successful CLI routing returns while a losing OS-style DNS worker is blocked.
    // Detects: ambient runtime destruction waiting for cancelled reqwest blocking resolution.
    // Needs: private gated resolver only; no live DNS, Redis, PostgreSQL or network endpoint.
    // Breadcrumb: crates/agent-bus-cli/src/lib.rs (run_with_cli_runtime).
    #[test]
    fn cli_runtime_success_returns_before_cancelled_dns_finishes() {
        assert_cli_runtime_releases_cancelled_dns(false);
    }

    // Protects: command errors propagate without waiting for a cancelled DNS worker.
    // Detects: error-return runtime teardown blocking after the ambient request race ends.
    // Needs: private gated resolver only; fixture always releases and joins its owned worker.
    // Breadcrumb: crates/agent-bus-cli/src/lib.rs (run_with_cli_runtime).
    #[test]
    fn cli_runtime_error_returns_before_cancelled_dns_finishes() {
        assert_cli_runtime_releases_cancelled_dns(true);
    }

    #[test]
    fn durable_replay_transport_classifies_auth_shape_and_lost_reply() {
        use agent_bus_core::outbox::{ReplayFailure, ReplayRequest, ReplayResponse};
        let request: ReplayRequest = serde_json::from_value(serde_json::json!({
            "request_id":"01900000-0000-7000-8000-000000000001",
            "origin_id":"00000000-0000-4000-8000-000000000002",
            "sequence":1,"created_ms":100,"expires_ms":0,"operation":"send","surface":"mcp",
            "arguments":{"sender":"fixture","recipient":"all","topic":"status","body":"one"}
        }))
        .unwrap();
        for (status, body, classification) in [
            (
                200,
                r#"{"status":"applied","result":{"id":"original"}}"#,
                "applied",
            ),
            (
                401,
                r#"{"error":"reflected synthetic-durable-token"}"#,
                "permanent",
            ),
            (503, r#"{"error":"unavailable"}"#, "transport"),
            (200, r#"{"status":"unsupported"}"#, "permanent"),
            (200, r#"{"status":"applied","result": "#, "transport"),
        ] {
            let (url, server) = capture_mock_body(status, String::new(), body);
            let url = url.replace("127.0.0.1", "localhost");
            let mut settings = isolated_settings();
            settings.auth_token = Some("synthetic-durable-token".to_owned());
            settings.server_urls = vec![url.clone()];
            let response = agent_bus_core::outbox_client::NativeReplayTransport::replay(
                &DurableReplayTransport(&settings),
                &url,
                "fixture-hub",
                &request,
                Duration::from_secs(2),
            );
            match classification {
                "applied" => assert_eq!(
                    response,
                    Ok(ReplayResponse::Applied {
                        result: serde_json::json!({"id":"original"})
                    })
                ),
                "permanent" => assert_eq!(response, Err(ReplayFailure::Permanent)),
                _ => assert_eq!(response, Err(ReplayFailure::Transport)),
            }
            let headers = server.join().unwrap();
            assert!(headers.contains("post /replay http/1.1"));
            assert!(headers.contains("authorization: bearer synthetic-durable-token"));
        }
    }

    fn isolated_settings() -> Settings {
        let mut settings = Settings::from_env();
        settings.server_url = None;
        settings.server_urls.clear();
        settings.hub_candidates.clear();
        settings.hub_config_error = None;
        settings.hub_cache_ttl_seconds = 0;
        settings.auth_token = None;
        settings.probe_connect_timeout_ms = 750;
        settings
    }

    // Protects the distinction between selecting a route and requesting a diagnostic.
    // Detects a missing probe hint or accidental suppression of operator metrics.
    // Needs two disposable HTTP peers. See probe_hub_health_async and send_json above.
    #[test]
    fn only_route_selection_requests_the_lightweight_health_response() {
        let (url, first) = capture_mock(200, String::new());
        let (other, second) = capture_mock(200, String::new());
        let mut settings = isolated_settings();
        settings.server_urls = vec![url.clone(), other.clone()];
        assert!(probe_hub_health(&settings, &url).is_some());
        let client = client_for_settings(&settings).expect("guarded client");
        run_server_future(send_json(
            &settings,
            &client,
            reqwest::Method::GET,
            &format!("{other}/health"),
            None,
            None,
        ))
        .expect("ordinary diagnostic");
        let route = first.join().expect("route fixture").to_ascii_lowercase();
        let full = second.join().expect("health fixture").to_ascii_lowercase();
        assert!(route.contains("x-agent-bus-probe: route-v1"));
        assert!(full.contains("get /health "));
        assert!(!full.contains("x-agent-bus-probe"));
    }

    fn capture_mock(
        status: u16,
        extra_headers: String,
    ) -> (String, std::thread::JoinHandle<String>) {
        let body = if status == 401 {
            r#"{"error":"reflected synthetic-cli-rejected-token"}"#
        } else {
            r#"{"ok":true}"#
        };
        capture_mock_body(status, extra_headers, body)
    }

    fn capture_mock_body(
        status: u16,
        extra_headers: String,
        body: &'static str,
    ) -> (String, std::thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind CLI fixture");
        listener.set_nonblocking(true).expect("nonblocking fixture");
        let address = listener.local_addr().expect("fixture address");
        let handle = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "CLI fixture accept timed out"
                        );
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("CLI fixture accept failed: {error}"),
                }
            };
            stream
                .set_nonblocking(false)
                .expect("blocking fixture stream");
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .expect("fixture read timeout");
            let mut reader = BufReader::new(stream.try_clone().expect("clone fixture stream"));
            let mut headers = String::new();
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).expect("read request header");
                if line.trim().is_empty() {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse::<usize>().expect("content length");
                }
                headers.push_str(&line);
            }
            reader
                .read_exact(&mut vec![0; length])
                .expect("drain request body");
            write!(stream, "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{extra_headers}\r\n{body}", body.len()).expect("write fixture response");
            stream.flush().expect("flush fixture response");
            headers.to_lowercase()
        });
        (format!("http://{address}"), handle)
    }

    #[test]
    fn real_cli_post_and_put_resolve_rotated_candidate_file_without_global_token() {
        use agent_bus_core::hub_candidates::{CandidateAuth, HubCandidate, HubRole};
        let (first, first_handle) = capture_mock(200, String::new());
        let (second, second_handle) = capture_mock(200, String::new());
        let file = tempfile::NamedTempFile::new().expect("synthetic token file");
        std::fs::write(file.path(), "cli-candidate-before").expect("write fixture token");
        let mut settings = isolated_settings();
        settings.auth_token = Some("global-onsite-must-not-leak".to_owned());
        settings.server_urls = vec![first.clone(), second.clone()];
        settings.hub_candidates = settings
            .server_urls
            .iter()
            .map(|url| HubCandidate {
                url: url.clone(),
                role: HubRole::Cloud,
                auth: CandidateAuth::TokenFile(file.path().to_string_lossy().into_owned()),
                sites: Vec::new(),
                hub: None,
            })
            .collect();
        let client = client_for_settings(&settings).expect("guarded client");
        let body = serde_json::json!({"fixture":true});
        run_server_future(send_json(
            &settings,
            &client,
            reqwest::Method::POST,
            &format!("{first}/messages"),
            Some(&body),
            None,
        ))
        .expect("first request");
        std::fs::write(file.path(), "cli-candidate-after").expect("rotate fixture token");
        run_server_future(send_json(
            &settings,
            &client,
            reqwest::Method::PUT,
            &format!("{second}/presence/fixture"),
            Some(&body),
            None,
        ))
        .expect("second request");
        let before = first_handle.join().expect("first fixture completion");
        let after = second_handle.join().expect("second fixture completion");
        assert!(before.starts_with("post /messages "));
        assert!(after.starts_with("put /presence/fixture "));
        assert!(before.contains("authorization: bearer cli-candidate-before\r\n"));
        assert!(after.contains("authorization: bearer cli-candidate-after\r\n"));
        assert!(!before.contains("global-onsite-must-not-leak"));
        assert!(!after.contains("global-onsite-must-not-leak"));
    }

    #[test]
    fn real_cli_get_does_not_follow_redirect_or_forward_onsite_token() {
        let target = TcpListener::bind("127.0.0.1:0").expect("bind redirect target");
        target.set_nonblocking(true).expect("nonblocking target");
        let (source, handle) = capture_mock(
            302,
            format!(
                "Location: http://{}/messages\r\n",
                target.local_addr().expect("target address")
            ),
        );
        let mut settings = isolated_settings();
        settings.auth_token = Some("synthetic-cli-onsite-token".to_owned());
        settings.server_urls = vec![source.clone()];
        let client = client_for_settings(&settings).expect("guarded client");
        let error = run_server_future(send_json(
            &settings,
            &client,
            reqwest::Method::GET,
            &format!("{source}/messages"),
            None,
            None,
        ))
        .expect_err("redirect must fail");
        assert!(error.to_string().contains("HTTP 302"));
        let headers = handle.join().expect("redirect fixture completion");
        assert!(headers.contains("authorization: bearer synthetic-cli-onsite-token\r\n"));
        assert_eq!(
            target
                .accept()
                .expect_err("redirect target must not connect")
                .kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn real_cli_request_rejects_invalid_configuration_before_connecting() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind invalid-config fixture");
        listener.set_nonblocking(true).expect("nonblocking fixture");
        let url = format!(
            "http://{}/health",
            listener.local_addr().expect("fixture address")
        );
        let mut settings = isolated_settings();
        settings.hub_config_error = Some("unknown hub option".to_owned());
        let client = client_for_settings(&settings).expect("guarded client");
        let error = run_server_future(send_json(
            &settings,
            &client,
            reqwest::Method::GET,
            &url,
            None,
            None,
        ))
        .expect_err("invalid configuration must fail");
        assert!(error.to_string().contains("unknown hub option"));
        assert!(
            use_server_mode(&settings),
            "invalid candidates must never choose local mode"
        );
        assert_eq!(
            listener
                .accept()
                .expect_err("invalid config must not connect")
                .kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn real_cli_unauthorized_response_keeps_candidate_auth_guidance_without_token() {
        let (url, handle) = capture_mock(401, "WWW-Authenticate: Bearer\r\n".to_owned());
        let mut settings = isolated_settings();
        settings.auth_token = Some("synthetic-cli-rejected-token".to_owned());
        settings.server_urls = vec![url.clone()];
        let client = client_for_settings(&settings).expect("guarded client");
        let error = run_server_future(send_json(
            &settings,
            &client,
            reqwest::Method::GET,
            &format!("{url}/messages"),
            None,
            None,
        ))
        .expect_err("401 must fail");
        assert!(error.to_string().contains("token_file/token_env"));
        assert!(error.to_string().contains("HTTP 401"));
        assert!(!error.to_string().contains("synthetic-cli-rejected-token"));
        let headers = handle.join().expect("401 fixture completion");
        assert!(headers.contains("authorization: bearer synthetic-cli-rejected-token\r\n"));
    }

    /// Fetch `body` from a one-shot fixture hub through the real CLI response
    /// decoder (`send_json`), as a `read --excerpt` against the cloud tier does.
    fn decode_through_cli(body: &'static str) -> Result<serde_json::Value> {
        let (url, handle) = capture_mock_body(200, String::new(), body);
        let mut settings = isolated_settings();
        settings.server_urls = vec![url.clone()];
        let client = client_for_settings(&settings)?;
        let result = run_server_future(send_json(
            &settings,
            &client,
            reqwest::Method::GET,
            &format!("{url}/messages?excerpt=200"),
            None,
            None,
        ));
        handle
            .join()
            .map_err(|_panic| anyhow::anyhow!("excerpt fixture thread panicked"))?;
        result
    }

    /// Why: agent-hub#231 forwards `excerpt` to the cloud tier, which cuts on
    /// Unicode scalar values. A cut that ends on a non-BMP character arrives as
    /// an intact surrogate pair and must decode to that character, so one such
    /// message cannot fail the whole read.
    #[test]
    fn an_excerpt_ending_on_a_non_bmp_character_decodes_with_the_pair_intact() {
        let body: &'static str =
            Box::leak(format!(r#"[{{"body":"{}😀…"}}]"#, "a".repeat(199)).into_boxed_str());
        let value = decode_through_cli(body).expect("a well-formed excerpt must decode");
        let text = value[0]["body"].as_str().expect("excerpt body");
        assert_eq!(text.chars().count(), 201, "199 ASCII + emoji + ellipsis");
        assert!(text.contains('\u{1F600}'));
        assert!(text.ends_with('\u{2026}'));
    }

    /// Why: this is the failure the Worker's old UTF-16 `slice` produced: a lone
    /// high surrogate escape. The decoder rejects it, and with it the whole read,
    /// which is why the Worker must cut on scalar values and never emit one.
    #[test]
    fn a_lone_surrogate_excerpt_is_rejected_by_the_response_decoder() {
        let body: &'static str =
            Box::leak(format!(r#"[{{"body":"{}\ud83d…"}}]"#, "a".repeat(199)).into_boxed_str());
        let error = decode_through_cli(body).expect_err("a lone surrogate is not valid JSON text");
        assert!(
            error.to_string().contains("was not JSON"),
            "unexpected error: {error}"
        );
    }

    #[test]
    fn cli_client_factory_reuses_the_exact_client_for_the_same_timeout() {
        let settings = isolated_settings();
        let first = client_for_settings(&settings).expect("first guarded client");
        let second = client_for_settings(&settings).expect("second guarded client");
        assert!(
            Arc::ptr_eq(&first, &second),
            "probes must reuse the actual TLS client and connection pool"
        );
        let mut changed = settings.clone();
        changed.probe_connect_timeout_ms += 1;
        let different = client_for_settings(&changed).expect("different timeout client");
        assert!(
            !Arc::ptr_eq(&first, &different),
            "different timeout policies require distinct clients"
        );
    }

    #[test]
    fn reflected_bearer_in_escaped_json_and_malformed_success_is_never_in_cli_errors() {
        for (status, body) in [
            (
                500,
                r#"{"error":"maintenance \u0061bc\/def", "\u0061bc\/def":"nested reflection \u0061bc\/def"}"#,
            ),
            (200, "not-json abc/def"),
        ] {
            let (url, handle) = capture_mock_body(status, String::new(), body);
            let mut settings = isolated_settings();
            settings.auth_token = Some("abc/def".to_owned());
            settings.server_urls = vec![url.clone()];
            let client = client_for_settings(&settings).expect("guarded client");
            let error = run_server_future(send_json(
                &settings,
                &client,
                reqwest::Method::GET,
                &format!("{url}/messages"),
                None,
                None,
            ))
            .expect_err("fixture response must fail");
            let message = format!("{error:#}");
            assert!(!message.contains("abc/def"), "sent token must be redacted");
            if status == 500 {
                assert!(
                    message.contains("maintenance"),
                    "useful diagnostic must remain"
                );
                assert!(
                    message.contains("<redacted>"),
                    "decoded keys and strings must be scrubbed"
                );
            } else {
                assert!(message.contains("response body omitted"));
            }
            let headers = handle.join().expect("reflection fixture completion");
            assert!(
                headers.contains("authorization: bearer abc/def\r\n"),
                "fixture must receive the token actually tested"
            );
        }
    }

    #[test]
    fn successful_cli_business_payload_is_not_changed_by_diagnostic_redaction() {
        let (url, handle) = capture_mock_body(200, String::new(), r#"{"business":"abc/def"}"#);
        let mut settings = isolated_settings();
        settings.auth_token = Some("abc/def".to_owned());
        settings.server_urls = vec![url.clone()];
        let client = client_for_settings(&settings).expect("guarded client");
        let value = run_server_future(send_json(
            &settings,
            &client,
            reqwest::Method::GET,
            &format!("{url}/messages"),
            None,
            None,
        ))
        .expect("valid business response");
        assert_eq!(
            value["business"], "abc/def",
            "only diagnostic copies may be scrubbed"
        );
        assert!(
            handle
                .join()
                .expect("fixture completion")
                .contains("authorization: bearer abc/def\r\n")
        );
    }

    #[test]
    fn http_status_error_explains_missing_bearer_token() {
        let message = http_status_error(
            "POST",
            "http://localhost:8400/messages",
            StatusCode::UNAUTHORIZED,
            "unauthorized: missing or invalid bearer token",
        )
        .to_string();

        assert!(message.contains("HTTP 401 Unauthorized"));
        assert!(message.contains("AGENT_BUS_AUTH_TOKEN"));
        assert!(message.contains("auth_token"));
    }

    #[test]
    fn http_status_error_preserves_non_auth_status_body() {
        let message = http_status_error(
            "GET",
            "http://localhost:8400/messages",
            StatusCode::SERVICE_UNAVAILABLE,
            "maintenance",
        )
        .to_string();

        assert!(message.contains("HTTP 503 Service Unavailable"));
        assert!(message.contains("maintenance"));
        assert!(!message.contains("requires bearer-token auth"));
    }

    /// Proves an `https://` candidate (e.g. a Cloudflare-hosted
    /// `https://agentbus.dtmventures.com` tier, item 5) is handled by an
    /// HTTPS-capable connector through the production `server_client()` used
    /// by every `server-mode` HTTP call (`http_get`/`http_post`/`http_put`),
    /// not a hand-rolled client.
    ///
    /// The real TCP peer records a TLS `ClientHello` before closing without a
    /// certificate. This proves TLS support independently of platform-specific
    /// connection-refused/timeout diagnostics, without trusting a test CA.
    #[test]
    fn server_client_accepts_https_candidates_for_the_cloud_hub_tier() {
        let mut settings = isolated_settings();
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind TLS fixture");
        listener
            .set_nonblocking(true)
            .expect("nonblocking TLS fixture");
        let url = format!("https://{}", listener.local_addr().expect("TLS address"));
        let peer = std::thread::spawn(move || {
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "TLS fixture accept timed out"
                        );
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("TLS fixture accept failed: {error}"),
                }
            };
            stream.set_nonblocking(false).expect("blocking TLS stream");
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .expect("TLS read deadline");
            let mut header = [0; 6];
            stream
                .read_exact(&mut header)
                .expect("read TLS ClientHello");
            header
        });
        settings.server_urls = vec![url.clone()];
        let client = client_for_settings(&settings).expect("guarded HTTPS client");
        let result = run_server_future(send_json(
            &settings,
            &client,
            reqwest::Method::GET,
            &format!("{url}/health"),
            None,
            None,
        ));
        let message = format!(
            "{:#}",
            result.expect_err("peer closes without a TLS certificate")
        );
        let header = peer.join().expect("TLS peer completion");
        assert_eq!(header[0], 0x16, "TLS handshake record required");
        assert_eq!(header[1], 0x03, "TLS record major version required");
        assert_eq!(header[5], 0x01, "TLS ClientHello required");
        assert!(u16::from_be_bytes([header[3], header[4]]) >= 4);

        assert!(
            !message.to_lowercase().contains("scheme is not http"),
            "https:// was rejected before any connection was attempted -- the \
             `rustls` feature is missing from agent-bus-cli's reqwest dependency; \
             got: {message}"
        );
    }
}

/// Stable-ID writes use the existing native candidate credential guard.
#[cfg(feature = "server-mode")]
pub(crate) fn durable_write(
    settings: &Settings,
    tool: &str,
    mut args: serde_json::Map<String, serde_json::Value>,
) -> Result<Option<serde_json::Value>> {
    if !agent_bus_core::outbox_client::durable_replay_configured(settings) {
        agent_bus_core::outbox_client::legacy_write_guard(settings, None)?;
        return Ok(None);
    }
    let operation = agent_bus_core::outbox::Operation::from_tool(tool)
        .ok_or_else(|| anyhow::anyhow!("unsupported durable operation"))?;
    // Existing REST optional-null fields become omitted MCP-schema arguments.
    args.retain(|_, value| !value.is_null());
    agent_bus_core::outbox_client::submit(
        settings,
        &DurableReplayTransport(settings),
        operation,
        agent_bus_core::outbox::ClientSurface::Cli,
        args,
        None,
    )
    .map(Some)
    .map_err(anyhow::Error::from)
}
#[cfg(feature = "server-mode")]
pub(crate) struct DurableReplayTransport<'a>(&'a Settings);
#[cfg(feature = "server-mode")]
impl agent_bus_core::outbox_client::NativeReplayTransport for DurableReplayTransport<'_> {
    fn replay(
        &self,
        url: &str,
        hub: &str,
        request: &agent_bus_core::outbox::ReplayRequest,
        timeout: Duration,
    ) -> std::result::Result<
        agent_bus_core::outbox::ReplayResponse,
        agent_bus_core::outbox::ReplayFailure,
    > {
        use agent_bus_core::outbox::ReplayFailure;
        run_server_future(async {
            Ok(async {
                let client = client_with_retry_policy(self.0, false)
                    .map_err(|_sanitized| ReplayFailure::Permanent)?;
                let url = format!("{}/replay", url.trim_end_matches('/'));
                let built = authed_request(self.0, &url, client.post(&url))
                    .map_err(|_sanitized| ReplayFailure::Permanent)?
                    .timeout(timeout)
                    .json(&agent_bus_core::outbox_hub::ReplayEnvelope {
                        hub_identity: hub.to_owned(),
                        request: request.clone(),
                    })
                    .build()
                    .map_err(|_sanitized| ReplayFailure::Permanent)?;
                let mut response = client.execute(built).await.map_err(|error| {
                    if error.is_connect() || error.is_timeout() || error.is_request() {
                        ReplayFailure::Transport
                    } else {
                        ReplayFailure::Permanent
                    }
                })?;
                if response.status().as_u16() == 503 {
                    return Err(ReplayFailure::Transport);
                }
                if !response.status().is_success() {
                    return Err(ReplayFailure::Permanent);
                }
                let mut bytes = Vec::new();
                while let Some(chunk) = response
                    .chunk()
                    .await
                    .map_err(|_sanitized| ReplayFailure::Transport)?
                {
                    if bytes.len().saturating_add(chunk.len())
                        > agent_bus_core::validation::MAX_BODY_LEN + 16_384
                    {
                        return Err(ReplayFailure::Permanent);
                    }
                    bytes.extend_from_slice(&chunk);
                }
                serde_json::from_slice(&bytes).map_err(|error| {
                    if error.is_eof() {
                        ReplayFailure::Transport
                    } else {
                        ReplayFailure::Permanent
                    }
                })
            }
            .await)
        })
        .map_err(|_sanitized| ReplayFailure::Permanent)?
    }
}

#[cfg(feature = "server-mode")]
pub(crate) fn durable_flush(settings: &Settings) -> Result<serde_json::Value> {
    agent_bus_core::outbox_client::flush_pending(settings, &DurableReplayTransport(settings), None)
        .map_err(anyhow::Error::from)
}
