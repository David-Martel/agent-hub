//! CLI command implementations.

use agent_bus_core::history_catalog::{history_catalog_status, migrate_history_catalog};
use anyhow::{Context as _, Result, anyhow};

use crate::models::{MAX_HISTORY_MINUTES, Message, Presence};
pub(crate) use crate::ops::MessageFilters;
use crate::ops::admin::{
    health as ops_health, list_pending_acks as ops_list_pending_acks,
    list_presence as ops_list_presence,
};
use crate::ops::channel::{
    PostDirectRequest, PostGroupRequest, ReadDirectRequest, ReadGroupRequest,
    post_direct as ops_post_direct, post_group as ops_post_group, read_direct as ops_read_direct,
    read_group as ops_read_group,
};
use crate::ops::claim::{
    ClaimResourceRequest, ListClaimsRequest, ReleaseClaimRequest, RenewClaimRequest,
    ResolveClaimRequest, claim_resource as ops_claim_resource, list_claims as ops_list_claims,
    parse_resource_scope, release_claim as ops_release_claim, renew_claim as ops_renew_claim,
    resolve_claim as ops_resolve_claim,
};
use crate::ops::inbox::{
    CompactContextRequest, CompactThreadRequest, SummarizeSessionRequest, SummarizeThreadRequest,
    compact_context as compact_context_op, compact_thread as compact_thread_op,
    summarize_session as ops_summarize_session, summarize_thread as ops_summarize_thread,
};
use crate::ops::task::{
    PushTaskCardRequest, VALID_TASK_PRIORITIES, peek_task_cards as ops_peek_task_cards,
    pull_task_card as ops_pull_task_card, push_task_card as ops_push_task_card,
};
use crate::ops::{
    AckMessageRequest, PostMessageRequest, PresenceRequest, ReadMessagesRequest,
    ValidatedBatchItem, ValidatedSendRequest, knock_metadata, list_messages_history, post_ack,
    post_message, set_presence, validated_batch_send, validated_post_message,
};
use crate::output::{
    Encoding, format_health_toon, output, output_message, output_messages, output_presence,
};
use crate::redis_bus::{bus_list_messages, connect};
#[cfg(feature = "server-mode")]
use crate::server_mode::{
    active_hub_backend, http_delete, http_get, http_post, http_put, offline_error,
    resolve_authoritative_claim_url, resolve_hub_url, use_server_mode,
};
use crate::server_mode::{
    post_service_action, query_windows_service_state, resolved_service_base_url, sc_action,
    service_status_payload, wait_for_health, wait_for_windows_service_state,
};
use crate::settings::{Settings, loopback_url_candidates};
#[cfg(feature = "server-mode")]
use crate::validation::{auto_fit_schema, validate_message_schema, validate_priority};
use crate::validation::{non_empty, parse_metadata_arg, resolve_message_schema};

#[cfg(test)]
use crate::ops::{extra_filter_fetch_limit, message_matches_filters};

// ---------------------------------------------------------------------------
// Argument structs (avoid cloning in Cmd match)
// ---------------------------------------------------------------------------

pub(crate) struct SendArgs<'a> {
    pub(crate) from_agent: &'a str,
    pub(crate) to_agent: &'a str,
    pub(crate) topic: &'a str,
    pub(crate) body: &'a str,
    pub(crate) thread_id: &'a Option<String>,
    pub(crate) tags: &'a [String],
    pub(crate) priority: &'a str,
    pub(crate) request_ack: bool,
    pub(crate) reply_to: &'a Option<String>,
    pub(crate) metadata: Option<&'a str>,
    pub(crate) schema: Option<&'a str>,
    pub(crate) encoding: &'a Encoding,
}

pub(crate) struct ReadArgs<'a> {
    pub(crate) agent: &'a Option<String>,
    pub(crate) from_agent: &'a Option<String>,
    pub(crate) topic: &'a Option<String>,
    pub(crate) repo: &'a Option<String>,
    pub(crate) session: &'a Option<String>,
    pub(crate) tags: &'a [String],
    pub(crate) thread_id: &'a Option<String>,
    pub(crate) since_minutes: u64,
    pub(crate) limit: usize,
    pub(crate) exclude_broadcast: bool,
    pub(crate) excerpt: Option<usize>,
    pub(crate) encoding: &'a Encoding,
}

/// Append `/messages/{message_id}/ack` path segments to `url` in place (#78).
#[cfg(feature = "server-mode")]
fn append_ack_path(url: &mut reqwest::Url, message_id: &str) -> Result<()> {
    let mut segments = url
        .path_segments_mut()
        .map_err(|()| anyhow::anyhow!("hub URL does not support path segments"))?;
    segments.extend(["messages", message_id, "ack"]);
    Ok(())
}

/// Build `<hub>/<segments...>?<query>` with every segment and query value
/// percent-encoded, so an id such as `a b/c` cannot change the route (#165).
#[cfg(feature = "server-mode")]
fn build_hub_url(base: &str, segments: &[&str], query: &[(&str, &str)]) -> Result<String> {
    let mut url = reqwest::Url::parse(base).context("invalid hub URL")?;
    url.path_segments_mut()
        .map_err(|()| anyhow::anyhow!("hub URL does not support path segments"))?
        .pop_if_empty()
        .extend(segments);
    if !query.is_empty() {
        url.query_pairs_mut().extend_pairs(query);
    }
    Ok(url.to_string())
}

#[cfg(feature = "server-mode")]
fn build_server_resource_url(base: &str, resource: &str, action: Option<&str>) -> Result<String> {
    let mut url = reqwest::Url::parse(base).context("invalid server URL")?;
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|()| anyhow::anyhow!("server URL does not support path segments"))?;
        segments.extend(["channels", "arbitrate", resource]);
        if let Some(action) = action {
            segments.push(action);
        }
    }
    Ok(url.to_string())
}

#[cfg(feature = "server-mode")]
fn build_server_direct_url(base: &str, other: &str) -> Result<reqwest::Url> {
    let mut url = reqwest::Url::parse(base).context("invalid server URL")?;
    url.path_segments_mut()
        .map_err(|()| anyhow::anyhow!("server URL does not support path segments"))?
        .pop_if_empty()
        .extend(["channels", "direct", other]);
    Ok(url)
}

#[cfg(feature = "server-mode")]
fn build_server_task_url(base: &str, agent: &str) -> Result<reqwest::Url> {
    validate_server_task_agent(agent)?;
    let mut url = reqwest::Url::parse(base).context("invalid server URL")?;
    url.path_segments_mut()
        .map_err(|()| anyhow::anyhow!("server URL does not support path segments"))?
        .pop_if_empty()
        .extend(["tasks", agent]);
    Ok(url)
}

#[cfg(feature = "server-mode")]
#[derive(serde::Deserialize)]
struct HubTaskPeekResponse {
    agent: String,
    tasks: Vec<crate::ops::task::TaskCard>,
    count: usize,
}

#[cfg(feature = "server-mode")]
fn validate_server_task_agent(agent: &str) -> Result<()> {
    if matches!(agent.trim(), "." | "..") {
        anyhow::bail!("--agent '.' and '..' are unsupported for HTTP task queues");
    }
    Ok(())
}

#[cfg(feature = "server-mode")]
fn decode_task_response<T: serde::de::DeserializeOwned>(
    value: serde_json::Value,
    context: &'static str,
) -> Result<T> {
    // Serde's unknown-variant/type errors include server-controlled values.
    // Omit that error chain entirely: values can reflect a sent bearer token.
    serde_json::from_value(value).map_err(|error| {
        anyhow::anyhow!(
            "{context} (category: {:?}; response value omitted)",
            error.classify()
        )
    })
}

fn validated_task_body(task: &str) -> Result<&str> {
    let body = non_empty(task, "--task")?;
    Ok(non_empty(body, "body")?)
}

/// Reject thread identifiers that URL path construction would normalize away.
fn validate_thread_command_id(thread_id: &str) -> Result<()> {
    if matches!(non_empty(thread_id, "thread_id")?, "." | "..") {
        anyhow::bail!("thread_id '.' and '..' are unsupported");
    }
    Ok(())
}

fn list_filtered_messages(
    settings: &Settings,
    agent: Option<&str>,
    from_agent: Option<&str>,
    since_minutes: u64,
    limit: usize,
    include_broadcast: bool,
    filters: &MessageFilters<'_>,
) -> Result<Vec<Message>> {
    Ok(list_messages_history(
        settings,
        &ReadMessagesRequest {
            agent,
            from_agent,
            since_minutes,
            limit,
            include_broadcast,
            filters: MessageFilters {
                repo: filters.repo,
                session: filters.session,
                tags: filters.tags,
                thread_id: filters.thread_id,
                topic: filters.topic,
            },
        },
    )?)
}

pub(crate) struct PresenceArgs<'a> {
    pub(crate) agent: &'a str,
    pub(crate) status: &'a str,
    pub(crate) session_id: &'a Option<String>,
    pub(crate) capabilities: &'a [String],
    pub(crate) ttl_seconds: u64,
    pub(crate) metadata: Option<&'a str>,
    pub(crate) encoding: &'a Encoding,
}

pub(crate) struct CompactContextArgs<'a> {
    pub(crate) agent: Option<&'a str>,
    pub(crate) repo: &'a Option<String>,
    pub(crate) session: &'a Option<String>,
    pub(crate) tags: &'a [String],
    pub(crate) thread_id: &'a Option<String>,
    pub(crate) since_minutes: u64,
    pub(crate) max_tokens: usize,
    pub(crate) encoding: &'a Encoding,
}

// ---------------------------------------------------------------------------
// Command implementations
// ---------------------------------------------------------------------------

pub(crate) fn cmd_history_migrate(settings: &Settings, encoding: &Encoding) -> Result<()> {
    let mut client = crate::postgres_store::connect_postgres(settings)?
        .context("history migrate requires a configured PostgreSQL database URL")?;
    let report =
        migrate_history_catalog(&mut client).context("failed to migrate history catalog")?;
    output(&report, encoding);
    Ok(())
}

pub(crate) fn cmd_history_status(settings: &Settings, encoding: &Encoding) -> Result<()> {
    let mut client = crate::postgres_store::connect_postgres(settings)?
        .context("history status requires a configured PostgreSQL database URL")?;
    let status =
        history_catalog_status(&mut client).context("failed to read history catalog status")?;
    output(&status, encoding);
    Ok(())
}

/// Report the detected network locations (and any ignored location config)
/// beside `backend`, so an operator can see why a route was preferred.
#[cfg(feature = "server-mode")]
fn insert_network_location(
    map: &mut serde_json::Map<String, serde_json::Value>,
    settings: &Settings,
) {
    map.insert(
        "network_locations".to_owned(),
        serde_json::to_value(agent_bus_core::hub::current_network_locations(settings))
            .unwrap_or(serde_json::Value::Null),
    );
    if let Some(error) = &settings.network_location_error {
        map.insert(
            "network_location_error".to_owned(),
            serde_json::Value::String(error.clone()),
        );
    }
}

pub(crate) fn cmd_health(settings: &Settings, encoding: &Encoding, require_storage: bool) {
    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        // #78: resolve the whole ordered candidate list, not just the first
        // URL, and report explicitly which one (if any) answered so an
        // island (a client silently reading its own local store while
        // believing it is talking to the fleet) is detectable from this
        // output alone.
        let backend = active_hub_backend(settings);
        match backend {
            agent_bus_core::hub::HubBackend::Remote { ref url, .. } => {
                match http_get(&format!("{url}/health")) {
                    Ok(mut val) => {
                        if let serde_json::Value::Object(ref mut map) = val {
                            map.insert("backend".to_owned(), backend.to_report());
                            insert_network_location(map, settings);
                        }
                        output(&val, encoding);
                        // Never exit 0 on an unhealthy bus: a probe that prints
                        // ok=false but returns success is a silent failure for
                        // any `agent-bus health && <deploy>` gate.
                        let ok = val
                            .get("ok")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false);
                        let storage_ready = val
                            .get("storage_ready")
                            .and_then(serde_json::Value::as_bool)
                            .unwrap_or(false);
                        if !ok || (require_storage && !storage_ready) {
                            std::process::exit(1);
                        }
                        return;
                    }
                    Err(e) => {
                        eprintln!("server-mode health failed against {url}: {e:#}");
                        std::process::exit(1);
                    }
                }
            }
            agent_bus_core::hub::HubBackend::Offline { .. } => {
                // Explicit, visible offline status — never a silent fallback
                // to a local Redis read presented as fleet health.
                let mut report = serde_json::json!({
                    "ok": false,
                    "database_ok": false,
                    "storage_ready": false,
                    "backend": backend.to_report(),
                });
                if let serde_json::Value::Object(ref mut map) = report {
                    insert_network_location(map, settings);
                }
                output(&report, encoding);
                std::process::exit(1);
            }
            agent_bus_core::hub::HubBackend::Local => {
                // use_server_mode() being true guarantees server_urls is
                // non-empty, so resolve_hub should never return Local here;
                // treat it as a loud error rather than panicking the process.
                eprintln!(
                    "internal error: active_hub_backend returned Local while server_urls is \
                     non-empty"
                );
                std::process::exit(1);
            }
        }
    }

    let health = ops_health(settings, None);
    if matches!(encoding, Encoding::Toon) {
        println!("{}", format_health_toon(&health));
    } else {
        let mut val = serde_json::to_value(&health).unwrap_or_default();
        if let serde_json::Value::Object(ref mut map) = val {
            map.insert("backend".to_owned(), serde_json::json!({"mode": "local"}));
        }
        output(&val, encoding);
    }
    // Exit code mirrors bus health so scripts/CI can gate on it. Redis-down
    // (ok=false) always fails; PostgreSQL-down (storage_ready=false) fails only
    // under --require-storage, preserving the degraded-live default.
    if !health.ok || (require_storage && !health.storage_ready) {
        std::process::exit(1);
    }
}

/// `health --verify-sets`: compare Redis and `PostgreSQL` by message id.
///
/// Runs after the count-based health output. Exits 1 when the sets differ or
/// cannot be read, so `agent-bus health --verify-sets && deploy` gates on it.
pub(crate) fn cmd_verify_sets(
    settings: &Settings,
    encoding: &Encoding,
    window_minutes: u32,
    full_scan: bool,
    max_listed: usize,
) {
    use agent_bus_core::store_consistency::{DEFAULT_SETTLE_SECONDS, Scope, check_stores};

    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        eprintln!(
            "--verify-sets reads the local Redis and PostgreSQL; run it on the hub host \
             (this client is configured for a remote hub)"
        );
        std::process::exit(2);
    }
    let scope = if full_scan {
        Scope::Full
    } else {
        Scope::Window(chrono::Duration::minutes(i64::from(window_minutes)))
    };
    match check_stores(
        settings,
        scope,
        chrono::Duration::seconds(DEFAULT_SETTLE_SECONDS),
        max_listed,
    ) {
        Ok(check) => {
            let val = serde_json::json!({ "store_consistency": check });
            output(&val, encoding);
            if !check.report.ok {
                eprintln!(
                    "store mismatch: {} Redis-only, {} PostgreSQL-only message ids",
                    check.report.redis_only_count, check.report.pg_only_count
                );
                std::process::exit(1);
            }
        }
        Err(error) => {
            eprintln!("store consistency check failed: {error:#}");
            std::process::exit(1);
        }
    }
}

/// `reconcile`: dry-run by default; `--apply` backfills Redis-only messages into PostgreSQL.
pub(crate) fn cmd_reconcile(
    settings: &Settings,
    encoding: &Encoding,
    apply: bool,
    window_minutes: u32,
    full_scan: bool,
    max_listed: usize,
    max_insert: usize,
) {
    use agent_bus_core::reconcile::reconcile;
    use agent_bus_core::store_consistency::{DEFAULT_SETTLE_SECONDS, Scope};

    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        eprintln!(
            "reconcile reads the local Redis and PostgreSQL; run it on the hub host \
             (this client is configured for a remote hub)"
        );
        std::process::exit(2);
    }
    let scope = if full_scan {
        Scope::Full
    } else {
        Scope::Window(chrono::Duration::minutes(i64::from(window_minutes)))
    };
    match reconcile(
        settings,
        scope,
        chrono::Duration::seconds(DEFAULT_SETTLE_SECONDS),
        max_listed,
        apply,
        max_insert,
    ) {
        Ok(report) => {
            let still_diverged = report
                .after
                .as_ref()
                .unwrap_or(&report.before)
                .report
                .redis_only_count
                > 0;
            output(&serde_json::json!({ "reconcile": report }), encoding);
            if !apply && report.planned_redis_to_pg > 0 {
                eprintln!(
                    "dry run: {} Redis-only messages would be inserted; re-run with --apply",
                    report.planned_redis_to_pg
                );
            }
            if apply && still_diverged {
                eprintln!("reconcile applied but Redis-only messages remain");
                std::process::exit(1);
            }
        }
        Err(error) => {
            eprintln!("reconcile failed: {error:#}");
            std::process::exit(1);
        }
    }
}

fn service_status_report(
    base_url: &str,
    service_name: &str,
    windows_service_state: Option<&str>,
    admin_result: Result<Option<serde_json::Value>>,
    local_windows_fallback: bool,
) -> Result<serde_json::Value> {
    let (admin_status, tier, admin_error) = match admin_result {
        Ok(Some(status)) if status.is_object() => (Some(status), "server_admin", None),
        Ok(Some(_)) => anyhow::bail!("server admin service status response must be a JSON object"),
        Ok(None) => (
            None,
            if windows_service_state.is_some() {
                "windows_service"
            } else {
                "server_mode_unavailable"
            },
            None,
        ),
        Err(error) if local_windows_fallback && windows_service_state.is_some() => {
            (None, "windows_service", Some(format!("{error:#}")))
        }
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "server-mode service status admin fetch failed against {}",
                    agent_bus_core::settings::redact_url(base_url)
                )
            });
        }
    };
    let mut report = service_status_payload(
        base_url,
        service_name,
        windows_service_state,
        admin_status.as_ref(),
    );
    report["tier"] = serde_json::json!(tier);
    if let Some(error) = admin_error {
        report["admin_error"] = serde_json::json!(error);
    }
    Ok(report)
}

#[expect(
    clippy::too_many_lines,
    reason = "service lifecycle command handles all maintenance actions in one place"
)]
pub(crate) fn cmd_service(
    settings: &Settings,
    action: &str,
    reason: Option<&str>,
    base_url: Option<&str>,
    service_name_override: Option<&str>,
    timeout_seconds: u64,
    encoding: &Encoding,
) -> Result<()> {
    let action = action.trim().to_lowercase();
    #[cfg(feature = "server-mode")]
    let local_windows_fallback = cfg!(windows)
        && !use_server_mode(settings)
        && base_url.is_none_or(|value| value.trim().is_empty());
    #[cfg(not(feature = "server-mode"))]
    let local_windows_fallback = false;
    let base_url = resolved_service_base_url(settings, base_url);
    let service_name = service_name_override
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(&settings.service_name);

    match action.as_str() {
        "status" => {
            let windows_service_state = query_windows_service_state(service_name)?;
            #[cfg(feature = "server-mode")]
            let admin_result = http_get(&format!("{base_url}/admin/service")).map(Some);
            #[cfg(not(feature = "server-mode"))]
            let admin_result = Ok(None);

            output(
                &service_status_report(
                    &base_url,
                    service_name,
                    windows_service_state.as_deref(),
                    admin_result,
                    local_windows_fallback,
                )?,
                encoding,
            );
            Ok(())
        }
        "pause" | "resume" | "flush" => {
            let result = post_service_action(&base_url, &action, reason)?;
            output(&result, encoding);
            Ok(())
        }
        "backup" => {
            let backup_dir = std::env::var("AGENT_BUS_BACKUP_DIR")
                .unwrap_or_else(|_| "backups/agent-bus".to_owned());
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |duration| duration.as_secs());
            let output_path = std::path::Path::new(&backup_dir)
                .join(format!("agent-bus-backup-{timestamp}.ndjson"));
            let tags: Vec<String> = Vec::new();
            let limit = usize::try_from(settings.stream_maxlen)
                .unwrap_or(usize::MAX)
                .min(100_000);
            cmd_backup(
                settings,
                &output_path.display().to_string(),
                None,
                None,
                None,
                &tags,
                None,
                MAX_HISTORY_MINUTES,
                limit,
                encoding,
            )
        }
        "stop" => {
            if query_windows_service_state(service_name)?.is_some() {
                let _ = post_service_action(&base_url, "pause", reason);
                let _ = post_service_action(&base_url, "flush", reason);
                sc_action(service_name, "stop")?;
                let state =
                    wait_for_windows_service_state(service_name, "STOPPED", timeout_seconds)?;
                output(
                    &serde_json::json!({
                        "ok": true,
                        "action": "stop",
                        "service_name": service_name,
                        "windows_service_state": state,
                    }),
                    encoding,
                );
            } else {
                let result = post_service_action(&base_url, "stop", reason)?;
                output(&result, encoding);
            }
            Ok(())
        }
        "start" => {
            sc_action(service_name, "start")?;
            let state = wait_for_windows_service_state(service_name, "RUNNING", timeout_seconds)?;
            let health = wait_for_health(&base_url, timeout_seconds)?;
            output(
                &serde_json::json!({
                    "ok": true,
                    "action": "start",
                    "service_name": service_name,
                    "windows_service_state": state,
                    "health": health,
                }),
                encoding,
            );
            Ok(())
        }
        "restart" => {
            let _ = post_service_action(&base_url, "pause", reason);
            let _ = post_service_action(&base_url, "flush", reason);
            if query_windows_service_state(service_name)?.is_some() {
                if let Some(state) = query_windows_service_state(service_name)?
                    && !state.eq_ignore_ascii_case("STOPPED")
                {
                    sc_action(service_name, "stop")?;
                    let _ =
                        wait_for_windows_service_state(service_name, "STOPPED", timeout_seconds)?;
                }
                sc_action(service_name, "start")?;
                let state =
                    wait_for_windows_service_state(service_name, "RUNNING", timeout_seconds)?;
                let health = wait_for_health(&base_url, timeout_seconds)?;
                output(
                    &serde_json::json!({
                        "ok": true,
                        "action": "restart",
                        "service_name": service_name,
                        "windows_service_state": state,
                        "health": health,
                    }),
                    encoding,
                );
            } else {
                let result = post_service_action(&base_url, "stop", reason)?;
                output(
                    &serde_json::json!({
                        "ok": true,
                        "action": "restart",
                        "service_name": service_name,
                        "note": "graceful stop requested for a non-service HTTP server; restart must be performed by the caller",
                        "result": result,
                    }),
                    encoding,
                );
            }
            Ok(())
        }
        _ => anyhow::bail!(
            "invalid service action '{action}'; expected status|pause|resume|flush|stop|start|restart|backup"
        ),
    }
}

pub(crate) fn cmd_send(settings: &Settings, args: &SendArgs<'_>) -> Result<()> {
    let meta = parse_metadata_arg(args.metadata)?;

    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        // Server-mode HTTP fallback: validate locally, then forward via HTTP.
        validate_priority(args.priority)?;
        let from = non_empty(args.from_agent, "--from-agent")?;
        let to = non_empty(args.to_agent, "--to-agent")?;
        let topic = non_empty(args.topic, "--topic")?;
        let body = non_empty(args.body, "--body")?;
        let effective_schema = resolve_message_schema("cli", args.schema, topic)?
            .map(agent_bus_core::validation::MessageSchema::as_str);
        let fitted_body = auto_fit_schema(body, effective_schema);
        validate_message_schema(&fitted_body, effective_schema)?;

        let durable = serde_json::json!({"sender":from,"recipient":to,"topic":topic,
            "body":body,"priority":args.priority,"request_ack":args.request_ack,
            "tags":args.tags,"metadata":meta,"schema":args.schema,
            "thread_id":args.thread_id,"reply_to":args.reply_to});
        if let Some(value) = crate::server_mode::durable_write(
            settings,
            "post_message",
            durable.as_object().context("durable send shape")?.clone(),
        )? {
            output(&value, args.encoding);
            return Ok(());
        }
        let base = resolve_hub_url(settings, "send")?;
        let url = format!("{base}/messages");
        let mut payload = serde_json::json!({
            "sender": from,
            "recipient": to,
            "topic": topic,
            "body": fitted_body,
            "priority": args.priority,
            "request_ack": args.request_ack,
            "tags": args.tags,
            "metadata": meta,
            "schema": effective_schema,
        });
        if let Some(tid) = args.thread_id.as_deref() {
            payload["thread_id"] = serde_json::Value::String(tid.to_owned());
        }
        if let Some(rt) = args.reply_to.as_deref() {
            payload["reply_to"] = serde_json::Value::String(rt.to_owned());
        }
        let val = http_post(&url, &payload)?;
        output(&val, args.encoding);
        return Ok(());
    }

    let mut conn = connect(settings)?;
    let msg = validated_post_message(
        &mut conn,
        settings,
        &ValidatedSendRequest {
            sender: args.from_agent,
            recipient: args.to_agent,
            topic: args.topic,
            body: args.body,
            priority: args.priority,
            schema: args.schema,
            tags: args.tags,
            thread_id: args.thread_id.as_deref(),
            reply_to: args.reply_to.as_deref(),
            request_ack: args.request_ack,
            metadata: &meta,
            transport: "cli",
            has_sse_subscribers: false,
        },
    )?;
    output(&msg, args.encoding);
    Ok(())
}

#[cfg(feature = "server-mode")]
fn read_remote_messages(
    settings: &Settings,
    args: &ReadArgs<'_>,
    command: &str,
) -> Result<serde_json::Value> {
    let base = resolve_hub_url(settings, command)?;
    let mut url = reqwest::Url::parse(&format!("{base}/messages"))
        .context("invalid server URL for message read")?;
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("since", &args.since_minutes.to_string());
        query.append_pair("limit", &args.limit.to_string());
        if let Some(agent) = args.agent.as_deref() {
            query.append_pair("agent", agent);
        }
        if let Some(from) = args.from_agent.as_deref() {
            query.append_pair("from", from);
        }
        if let Some(topic) = args.topic.as_deref() {
            query.append_pair("topic", topic);
        }
        if let Some(repo) = args.repo.as_deref() {
            query.append_pair("repo", repo);
        }
        if let Some(session) = args.session.as_deref() {
            query.append_pair("session", session);
        }
        for tag in args.tags {
            query.append_pair("tag", tag);
        }
        if let Some(thread_id) = args.thread_id.as_deref() {
            query.append_pair("thread_id", thread_id);
        }
        if args.exclude_broadcast {
            query.append_pair("broadcast", "false");
        }
        // The hub truncates for us (`?excerpt=N`); the local path below does not run.
        if let Some(excerpt) = args.excerpt {
            query.append_pair("excerpt", &excerpt.to_string());
        }
    }
    http_get(url.as_str())
}

pub(crate) fn cmd_read(settings: &Settings, args: &ReadArgs<'_>) -> Result<()> {
    let filters = MessageFilters {
        repo: args.repo.as_deref(),
        session: args.session.as_deref(),
        tags: args.tags,
        thread_id: args.thread_id.as_deref(),
        topic: args.topic.as_deref(),
    };

    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        let val = read_remote_messages(settings, args, "read")?;
        if matches!(args.encoding, Encoding::Human | Encoding::Toon) {
            let Ok(messages) = serde_json::from_value::<Vec<Message>>(val) else {
                anyhow::bail!("hub read response is not a message list");
            };
            output_messages(&messages, args.encoding);
        } else {
            output(&val, args.encoding);
        }
        return Ok(());
    }

    let mut msgs = list_filtered_messages(
        settings,
        args.agent.as_deref(),
        args.from_agent.as_deref(),
        args.since_minutes,
        args.limit,
        !args.exclude_broadcast,
        &filters,
    )?;
    if let Some(max_chars) = args.excerpt {
        for msg in &mut msgs {
            msg.body = crate::output::excerpt_body(&msg.body, max_chars);
        }
    }
    output_messages(&msgs, args.encoding);
    Ok(())
}

pub(crate) fn cmd_watch(
    settings: &Settings,
    agent: &str,
    history: u64,
    exclude_broadcast: bool,
    encoding: &Encoding,
) -> Result<()> {
    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        return crate::server_mode::watch_hub(
            settings,
            agent,
            history,
            !exclude_broadcast,
            encoding,
        );
    }

    // Load history first (chronological order)
    if history > 0 {
        let msgs = bus_list_messages(
            settings,
            Some(agent),
            None,
            MAX_HISTORY_MINUTES,
            usize::try_from(history).unwrap_or(usize::MAX),
            !exclude_broadcast,
        )?;
        for msg in &msgs {
            output_message(msg, encoding);
        }
    }

    // Subscribe to pub/sub. Use the same deterministic loopback fallback as
    // command/pool connections so `localhost` works with IPv4-only Redis.
    let mut last_error = None;
    let mut conn = None;
    for candidate in loopback_url_candidates(&settings.redis_url) {
        match redis::Client::open(candidate.as_str()).and_then(|client| client.get_connection()) {
            Ok(connection) => {
                conn = Some(connection);
                break;
            }
            Err(err) => {
                last_error = Some(err);
            }
        }
    }
    let mut conn = conn.ok_or_else(|| {
        anyhow!(
            "Redis watch connection failed{}",
            last_error.map_or_else(String::new, |err| format!(": {err}"))
        )
    })?;
    let mut pubsub = conn.as_pubsub();
    pubsub
        .subscribe(&settings.channel_key)
        .context("SUBSCRIBE failed")?;

    let include_broadcast = !exclude_broadcast;
    loop {
        let msg = pubsub.get_message().context("pub/sub receive error")?;
        let payload: String = msg.get_payload().context("pub/sub payload decode")?;
        let Ok(event) = serde_json::from_str::<serde_json::Value>(&payload) else {
            continue;
        };
        match event.get("event").and_then(|e| e.as_str()) {
            Some("message") => {
                let Some(msg_val) = event.get("message") else {
                    continue;
                };
                let Ok(bus_msg) = serde_json::from_value::<Message>(msg_val.clone()) else {
                    continue;
                };
                let to_matches = bus_msg.to == agent;
                let broadcast_matches = include_broadcast && bus_msg.to == "all";
                if to_matches || broadcast_matches {
                    output_message(&bus_msg, encoding);
                }
            }
            Some("presence") => {
                let Some(p_val) = event.get("presence") else {
                    continue;
                };
                let Ok(presence) = serde_json::from_value::<Presence>(p_val.clone()) else {
                    continue;
                };
                output_presence(&presence, encoding);
            }
            _ => {}
        }
    }
}

pub(crate) fn cmd_ack(
    settings: &Settings,
    agent: &str,
    message_id: &str,
    body: &str,
    encoding: &Encoding,
) -> Result<()> {
    // #78: `ack` used to always write to local Redis, even when a remote hub
    // was configured, although `POST /messages/{id}/ack` already existed on
    // the hub. Route through the resolved hub when one is configured; never
    // silently apply the ack to a local store when candidates are configured
    // but unreachable (an offline ack is a lost ack, not a local one).
    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        let durable = serde_json::json!({"agent":agent,"message_id":message_id,"body":body});
        if let Some(value) = crate::server_mode::durable_write(
            settings,
            "ack_message",
            durable.as_object().context("durable ack shape")?.clone(),
        )? {
            output(&value, encoding);
            return Ok(());
        }
        return match active_hub_backend(settings) {
            agent_bus_core::hub::HubBackend::Remote { url, .. } => {
                let mut ack_url = reqwest::Url::parse(&url).context("invalid hub URL")?;
                append_ack_path(&mut ack_url, message_id)?;
                let val = http_post(
                    ack_url.as_str(),
                    &serde_json::json!({ "agent": agent, "body": body }),
                )?;
                output(&val, encoding);
                Ok(())
            }
            agent_bus_core::hub::HubBackend::Offline { tried, .. } => {
                Err(offline_error("ack", &tried))
            }
            agent_bus_core::hub::HubBackend::Local => Err(anyhow!(
                "internal error: active_hub_backend returned Local while server_urls is non-empty"
            )),
        };
    }

    let mut conn = connect(settings)?;
    let ack = post_ack(
        &mut conn,
        settings,
        &AckMessageRequest {
            agent,
            message_id,
            body,
            has_sse_subscribers: false,
        },
    )?;
    output(&ack.message, encoding);
    Ok(())
}

/// List messages awaiting acknowledgement.
///
/// Scans Redis for all `agent_bus:pending_ack:*` keys and prints the results.
/// Entries older than 60 seconds are flagged as STALE. When a remote hub is
/// configured (#165) the list comes from `GET /pending-acks` instead and no
/// local Redis is opened.
///
/// # Errors
///
/// Returns an error if the Redis connection or SCAN commands fail, or, in
/// remote mode, if no hub answers or the hub's reply is malformed.
pub(crate) fn cmd_pending_acks(
    settings: &Settings,
    agent: Option<&str>,
    encoding: &Encoding,
) -> Result<()> {
    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        let base = resolve_hub_url(settings, "pending-acks")?;
        let query: Vec<(&str, &str)> = agent.map(|agent| ("agent", agent)).into_iter().collect();
        let url = build_hub_url(&base, &["pending-acks"], &query)?;
        let value = http_get(&url)?;
        let pending: Vec<agent_bus_core::redis_bus::PendingAck> =
            decode_task_response(value, "hub returned a malformed /pending-acks body")?;
        render_pending_acks(&pending, encoding);
        return Ok(());
    }

    let mut conn = connect(settings)?;
    let pending = ops_list_pending_acks(&mut conn, agent)?;
    render_pending_acks(&pending, encoding);
    Ok(())
}

/// Print pending acks as the human table or the machine encodings.
fn render_pending_acks(pending: &[agent_bus_core::redis_bus::PendingAck], encoding: &Encoding) {
    if matches!(encoding, Encoding::Human) {
        if pending.is_empty() {
            println!("No pending acknowledgements.");
        } else {
            println!(
                "{:<38}  {:<12}  {:<26}  STATUS",
                "MESSAGE ID", "RECIPIENT", "SENT AT"
            );
            println!("{}", "-".repeat(90));
            for p in pending {
                let status = if p.stale { "STALE" } else { "waiting" };
                println!(
                    "{:<38}  {:<12}  {:<26}  {}",
                    p.message_id, p.recipient, p.sent_at, status
                );
            }
            println!("\n{} pending ack(s)", pending.len());
        }
    } else {
        output(pending, encoding);
    }
}

pub(crate) fn cmd_presence(settings: &Settings, args: &PresenceArgs<'_>) -> Result<()> {
    let agent = non_empty(args.agent, "--agent")?;
    let meta = parse_metadata_arg(args.metadata)?;

    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        let durable = serde_json::json!({"agent":agent,"status":args.status,
            "ttl_seconds":args.ttl_seconds,"capabilities":args.capabilities,
            "metadata":meta,"session_id":args.session_id});
        if let Some(value) = crate::server_mode::durable_write(
            settings,
            "set_presence",
            durable
                .as_object()
                .context("durable presence shape")?
                .clone(),
        )? {
            output(&value, args.encoding);
            return Ok(());
        }
        let base = resolve_hub_url(settings, "presence")?;
        let url = format!("{base}/presence/{agent}");
        let mut payload = serde_json::json!({
            "status": args.status,
            "ttl_seconds": args.ttl_seconds,
            "capabilities": args.capabilities,
            "metadata": meta,
        });
        if let Some(sid) = args.session_id.as_deref() {
            payload["session_id"] = serde_json::Value::String(sid.to_owned());
        }
        let val = http_put(&url, &payload)?;
        output(&val, args.encoding);
        return Ok(());
    }

    let mut conn = connect(settings)?;
    let presence = set_presence(
        &mut conn,
        settings,
        &PresenceRequest {
            agent,
            status: args.status,
            session_id: args.session_id.as_deref(),
            capabilities: args.capabilities,
            ttl_seconds: args.ttl_seconds,
            metadata: &meta,
        },
    )?;
    output_presence(&presence, args.encoding);
    Ok(())
}

pub(crate) fn cmd_prune(
    settings: &Settings,
    older_than_days: u64,
    encoding: &Encoding,
) -> Result<()> {
    let msgs = crate::postgres_store::prune_old_messages(settings, older_than_days)?;
    let presence = crate::postgres_store::prune_old_presence(settings, older_than_days)?;
    let result = serde_json::json!({
        "messages_deleted": msgs,
        "presence_events_deleted": presence,
        "older_than_days": older_than_days,
    });
    output(&result, encoding);
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    clippy::ref_option,
    reason = "keeps CLI dispatch stable while filters are threaded through existing command shape"
)]
pub(crate) fn cmd_export(
    settings: &Settings,
    agent: Option<&str>,
    from_agent: Option<&str>,
    repo: &Option<String>,
    session: &Option<String>,
    tags: &[String],
    thread_id: &Option<String>,
    since_minutes: u64,
    limit: usize,
) -> Result<()> {
    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        anyhow::ensure!(
            (1..=500).contains(&limit),
            "remote export requires --limit between 1 and 500; run export on the selected hub for larger history archives (remote pagination is not available)"
        );
        let receiver = agent.map(str::to_owned);
        let sender = from_agent.map(str::to_owned);
        let args = ReadArgs {
            agent: &receiver,
            from_agent: &sender,
            topic: &None,
            repo,
            session,
            tags,
            thread_id,
            since_minutes,
            limit,
            exclude_broadcast: false,
            excerpt: None,
            encoding: &Encoding::Json,
        };
        let value = read_remote_messages(settings, &args, "export")?;
        let messages = value
            .as_array()
            .context("remote export expected a message array from the selected hub")?;
        anyhow::ensure!(
            messages.len() <= limit && messages.iter().all(serde_json::Value::is_object),
            "remote export received an invalid message array from the selected hub"
        );
        for message in messages {
            println!("{}", serde_json::to_string(message)?);
        }
        eprintln!("Exported {} messages from selected hub", messages.len());
        return Ok(());
    }

    let filters = MessageFilters {
        repo: repo.as_deref(),
        session: session.as_deref(),
        tags,
        thread_id: thread_id.as_deref(),
        topic: None,
    };
    let msgs = list_filtered_messages(
        settings,
        agent,
        from_agent,
        since_minutes,
        limit,
        true,
        &filters,
    )?;
    for msg in &msgs {
        println!("{}", serde_json::to_string(msg)?);
    }
    eprintln!("Exported {} messages", msgs.len());
    Ok(())
}

/// `export --all`: stream the complete history of both stores as NDJSON.
pub(crate) fn cmd_export_all(settings: &Settings, page_size: usize) -> Result<()> {
    use std::io::Write as _;

    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        anyhow::bail!(
            "export --all reads the local Redis and PostgreSQL; run it on the hub host \
             (this client is configured for a remote hub)"
        );
    }
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    let summary = agent_bus_core::export::export_all(settings, page_size, |msg| {
        let line = serde_json::to_string(msg).map_err(|e| {
            agent_bus_core::error::AgentBusError::Internal(format!("serialize message: {e}"))
        })?;
        writeln!(out, "{line}").map_err(|e| {
            agent_bus_core::error::AgentBusError::Internal(format!("write export line: {e}"))
        })
    })?;
    out.flush()?;
    eprintln!(
        "Exported {} messages ({} from PostgreSQL, {} Redis-only; {} Redis entries already in PostgreSQL)",
        summary.pg_messages + summary.redis_only,
        summary.pg_messages,
        summary.redis_only,
        summary.redis_duplicates
    );
    Ok(())
}

pub(crate) fn cmd_presence_history(
    settings: &Settings,
    agent: Option<&str>,
    since_minutes: u64,
    limit: usize,
    encoding: &Encoding,
) -> Result<()> {
    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        let base = resolve_hub_url(settings, "presence-history")?;
        let since = since_minutes.to_string();
        let max = limit.to_string();
        let mut query: Vec<(&str, &str)> =
            agent.map(|agent| ("agent", agent)).into_iter().collect();
        query.extend([("since", since.as_str()), ("limit", max.as_str())]);
        let url = build_hub_url(&base, &["presence", "history"], &query)?;
        let value = http_get(&url)?;
        let events: Vec<Presence> =
            decode_task_response(value, "hub returned a malformed /presence/history body")?;
        render_presence_events(&events, encoding);
        return Ok(());
    }

    let events = crate::postgres_store::list_presence_history_postgres(
        settings,
        agent,
        since_minutes,
        limit,
    )?;
    render_presence_events(&events, encoding);
    Ok(())
}

/// Print presence events one per line (human) or as one machine-encoded array.
fn render_presence_events(events: &[Presence], encoding: &Encoding) {
    if matches!(encoding, Encoding::Human) {
        for p in events {
            output_presence(p, encoding);
        }
    } else {
        output(&events, encoding);
    }
}

pub(crate) fn cmd_presence_list(settings: &Settings, encoding: &Encoding) -> Result<()> {
    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        let base = resolve_hub_url(settings, "presence-list")?;
        let url = format!("{base}/presence");
        let val = http_get(&url)?;
        output(&val, encoding);
        return Ok(());
    }

    let mut conn = connect(settings)?;
    let results = ops_list_presence(&mut conn, settings)?;
    if matches!(encoding, Encoding::Human) {
        for p in &results {
            output_presence(p, encoding);
        }
    } else {
        output(&results, encoding);
    }
    Ok(())
}

/// Display a real-time session monitoring dashboard.
///
/// Delegates to [`crate::monitor::monitor_session`].  Runs until interrupted.
///
/// # Errors
///
/// Returns an error if the initial Redis connection fails.
pub(crate) fn cmd_monitor(settings: &Settings, session: Option<&str>, refresh: u64) -> Result<()> {
    crate::monitor::monitor_session(settings, session, refresh)
}

/// Backfill all Redis stream messages into `PostgreSQL`.
///
/// Reads up to `limit` entries from Redis via `XRANGE` (oldest-first, no filter)
/// and inserts any that are missing from the database using `ON CONFLICT DO NOTHING`.
/// Progress is written to stderr; the final count JSON goes to stdout.
///
/// # Errors
///
/// Returns an error if Redis is unreachable or any database write fails.
pub(crate) fn cmd_sync(settings: &Settings, limit: usize, encoding: &Encoding) -> Result<()> {
    eprintln!("Reading messages from Redis stream...");
    let messages = crate::redis_bus::bus_read_all_from_redis(settings, limit)?;
    eprintln!("Found {} messages in Redis", messages.len());

    eprintln!("Syncing to PostgreSQL...");
    let (checked, inserted) = crate::postgres_store::sync_redis_to_postgres(settings, &messages)?;

    let result = serde_json::json!({
        "redis_messages": messages.len(),
        "checked": checked,
        "newly_inserted": inserted,
        "already_in_pg": checked - inserted,
    });
    output(&result, encoding);
    Ok(())
}

/// Export bus messages matching an optional tag or sender filter to an NDJSON
/// journal file on disk.
///
/// The export is idempotent: messages already present in the file (matched by
/// `id`) are skipped. Progress is reported to stderr.
///
/// # Errors
///
/// Returns an error if the query fails or the journal file cannot be written.
#[expect(
    clippy::too_many_arguments,
    clippy::ref_option,
    reason = "keeps CLI dispatch stable while filters are threaded through existing command shape"
)]
pub(crate) fn cmd_journal(
    settings: &Settings,
    repo: &Option<String>,
    session: &Option<String>,
    tags: &[String],
    thread_id: &Option<String>,
    from_agent: Option<&str>,
    since_minutes: u64,
    limit: usize,
    output: &str,
) -> Result<()> {
    let filters = MessageFilters {
        repo: repo.as_deref(),
        session: session.as_deref(),
        tags,
        thread_id: thread_id.as_deref(),
        topic: None,
    };
    let messages = list_filtered_messages(
        settings,
        None,
        from_agent,
        since_minutes,
        limit,
        true,
        &filters,
    )?;

    let path = std::path::Path::new(output);
    let count = crate::journal::export_journal(&messages, path)?;
    eprintln!(
        "Exported {count} new messages to {output} ({} total in query)",
        messages.len()
    );
    Ok(())
}

/// Sync findings between Claude and Codex sessions.
///
/// Discovers the Codex agent ID from `~/.codex/config.toml`, reads recent bus
/// messages addressed to Codex, normalizes finding-type messages, and outputs
/// a JSON summary.  Does not post any messages.
///
/// # Errors
///
/// Returns an error if the home directory is unavailable or the Redis query fails.
pub(crate) fn cmd_codex_sync(settings: &Settings, limit: usize, encoding: &Encoding) -> Result<()> {
    let (summary, findings) = crate::codex_bridge::run_codex_sync(settings, limit)?;

    // Combine summary and findings into a single output object.
    let mut result = serde_json::to_value(&summary).unwrap_or_default();
    if let serde_json::Value::Object(ref mut map) = result {
        let findings_val: Vec<serde_json::Value> = findings
            .iter()
            .map(|f| {
                serde_json::json!({
                    "message_id": f.message_id,
                    "from": f.from_agent,
                    "topic": f.topic,
                    "severity": f.severity,
                    "timestamp": f.timestamp,
                    "tags": f.tags,
                    "body": f.body,
                })
            })
            .collect();
        map.insert(
            "findings".to_owned(),
            serde_json::Value::Array(findings_val),
        );
    }
    output(&result, encoding);
    Ok(())
}

/// Export recent messages to NDJSON for portable backups.
#[expect(clippy::too_many_arguments, reason = "maps directly to CLI filters")]
pub(crate) fn cmd_backup(
    settings: &Settings,
    output_path: &str,
    from_agent: Option<&str>,
    repo: Option<&str>,
    session: Option<&str>,
    tags: &[String],
    thread_id: Option<&str>,
    since_minutes: u64,
    limit: usize,
    encoding: &Encoding,
) -> Result<()> {
    use std::io::Write as _;

    let filters = MessageFilters {
        repo,
        session,
        tags,
        thread_id,
        topic: None,
    };
    let messages = list_filtered_messages(
        settings,
        None,
        from_agent,
        since_minutes,
        limit,
        true,
        &filters,
    )?;

    let path = std::path::Path::new(output_path);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create backup directory: {}", parent.display()))?;
    }
    let mut file = std::fs::File::create(path)
        .with_context(|| format!("failed to create backup file: {}", path.display()))?;
    for message in &messages {
        writeln!(file, "{}", serde_json::to_string(message)?)
            .with_context(|| format!("failed to write backup file: {}", path.display()))?;
    }
    output(
        &serde_json::json!({
            "ok": true,
            "path": path.display().to_string(),
            "messages": messages.len(),
        }),
        encoding,
    );
    Ok(())
}

/// Validate a message NDJSON backup.
pub(crate) fn cmd_validate_backup(input_path: &str, encoding: &Encoding) -> Result<()> {
    use std::io::BufRead as _;

    let path = std::path::Path::new(input_path);
    let file = std::fs::File::open(path)
        .with_context(|| format!("failed to open backup file: {}", path.display()))?;
    let reader = std::io::BufReader::new(file);
    let mut seen = std::collections::HashSet::new();
    let mut duplicates = Vec::new();
    let mut count = 0usize;
    for (line_no, line) in reader.lines().enumerate() {
        let line = line.with_context(|| format!("line {}: read failed", line_no + 1))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let message: Message = serde_json::from_str(trimmed)
            .with_context(|| format!("line {}: invalid message JSON", line_no + 1))?;
        if !seen.insert(message.id.clone()) {
            duplicates.push(message.id);
        }
        count += 1;
    }
    let ok = duplicates.is_empty();
    output(
        &serde_json::json!({
            "ok": ok,
            "path": path.display().to_string(),
            "messages": count,
            "duplicates": duplicates,
        }),
        encoding,
    );
    if !ok {
        anyhow::bail!("backup validation failed: duplicate message ids");
    }
    Ok(())
}

/// Append a send request to the local offline spool.
#[expect(
    clippy::too_many_arguments,
    reason = "maps directly to send CLI arguments"
)]
pub(crate) fn cmd_spool_send(
    from_agent: &str,
    to_agent: &str,
    topic: &str,
    body: &str,
    thread_id: Option<&str>,
    tags: &[String],
    priority: &str,
    request_ack: bool,
    reply_to: Option<&str>,
    metadata: Option<&str>,
    schema: Option<&str>,
    spool_path: &str,
    encoding: &Encoding,
) -> Result<()> {
    use std::io::Write as _;

    let from = non_empty(from_agent, "--from-agent")?;
    let to = non_empty(to_agent, "--to-agent")?;
    let topic = non_empty(topic, "--topic")?;
    let body = non_empty(body, "--body")?;
    // Reject invalid explicit names before creating or appending an offline spool.
    resolve_message_schema("cli", schema, topic)?;
    let meta = parse_metadata_arg(metadata)?;
    let path = std::path::Path::new(spool_path);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create spool directory: {}", parent.display()))?;
    }
    let entry = serde_json::json!({
        "sender": from,
        "recipient": to,
        "topic": topic,
        "body": body,
        "tags": tags,
        "priority": priority,
        "thread_id": thread_id,
        "request_ack": request_ack,
        "reply_to": reply_to,
        "metadata": meta,
        "schema": schema,
    });
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .with_context(|| format!("failed to open spool file: {}", path.display()))?;
    writeln!(file, "{entry}")
        .with_context(|| format!("failed to write spool file: {}", path.display()))?;
    output(
        &serde_json::json!({
            "ok": true,
            "spooled": 1,
            "path": path.display().to_string(),
        }),
        encoding,
    );
    Ok(())
}

/// Replay a local offline spool with the existing batch-send path.
pub(crate) fn cmd_spool_replay(
    settings: &Settings,
    spool_path: &str,
    delete_on_success: bool,
    encoding: &Encoding,
) -> Result<()> {
    cmd_batch_send(settings, spool_path, encoding)?;
    if delete_on_success {
        std::fs::remove_file(spool_path)
            .with_context(|| format!("failed to delete spool file: {spool_path}"))?;
    }
    Ok(())
}

/// Send multiple messages from a NDJSON file (one JSON object per line).
///
/// Each line must be a JSON object with `sender`, `recipient`, `topic`, and `body`
/// fields. Optional fields: `tags`, `priority`, `thread_id`, `request_ack`,
/// `reply_to`, `metadata`, `schema`.
///
/// Pass `file = "-"` to read from stdin.
///
/// # Errors
///
/// Returns an error if the file cannot be opened, any line fails JSON parsing,
/// or any message fails validation or the transport write fails.
pub(crate) fn cmd_batch_send(settings: &Settings, file: &str, encoding: &Encoding) -> Result<()> {
    use std::io::BufRead as _;

    #[derive(serde::Deserialize)]
    struct BatchLine {
        sender: String,
        recipient: String,
        topic: String,
        body: String,
        #[serde(default)]
        tags: Vec<String>,
        #[serde(default = "crate::models::default_priority")]
        priority: String,
        #[serde(default)]
        thread_id: Option<String>,
        #[serde(default)]
        request_ack: bool,
        #[serde(default)]
        reply_to: Option<String>,
        #[serde(default)]
        metadata: Option<serde_json::Value>,
        #[serde(default)]
        schema: Option<String>,
    }

    let lines: Vec<String> = if file == "-" {
        let stdin = std::io::stdin();
        stdin.lock().lines().collect::<std::io::Result<_>>()?
    } else {
        let f = std::fs::File::open(file)
            .with_context(|| format!("failed to open batch file: {file}"))?;
        std::io::BufReader::new(f)
            .lines()
            .collect::<std::io::Result<_>>()?
    };

    // Parse all lines into batch items, skipping blanks and comments.
    let mut items: Vec<ValidatedBatchItem> = Vec::new();
    for (line_no, line) in lines.iter().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        let entry: BatchLine = serde_json::from_str(line)
            .with_context(|| format!("line {}: JSON parse error", line_no + 1))?;
        items.push(ValidatedBatchItem {
            sender: entry.sender,
            recipient: entry.recipient,
            topic: entry.topic,
            body: entry.body,
            priority: entry.priority,
            schema: entry.schema,
            tags: entry.tags,
            thread_id: entry.thread_id,
            reply_to: entry.reply_to,
            request_ack: entry.request_ack,
            metadata: entry
                .metadata
                .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new())),
        });
    }

    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        return batch_send_via_server(settings, &items, encoding);
    }

    let mut conn = connect(settings)?;
    let posted = validated_batch_send(&mut conn, settings, &items, "cli", false)?;

    let ids: Vec<String> = posted.iter().map(|m| m.message.id.clone()).collect();
    let result = serde_json::json!({
        "sent": ids.len(),
        "ids": ids,
    });
    output(&result, encoding);
    Ok(())
}

/// Send a batch of pre-validated messages through the HTTP server-mode endpoint.
///
/// # Errors
///
/// Returns an error if the HTTP POST to `/messages/batch` fails.
#[cfg(feature = "server-mode")]
fn batch_send_via_server(
    settings: &Settings,
    items: &[ValidatedBatchItem],
    encoding: &Encoding,
) -> Result<()> {
    let base = resolve_hub_url(settings, "batch-send")?;
    let url = format!("{base}/messages/batch");
    let messages: Vec<serde_json::Value> = items
        .iter()
        .map(|item| {
            serde_json::json!({
                "sender": item.sender,
                "recipient": item.recipient,
                "topic": item.topic,
                "body": item.body,
                "priority": item.priority,
                "schema": item.schema,
                "tags": item.tags,
                "thread_id": item.thread_id,
                "reply_to": item.reply_to,
                "request_ack": item.request_ack,
                "metadata": item.metadata,
            })
        })
        .collect();
    let val = http_post(&url, &serde_json::json!({ "messages": messages }))?;
    let ids: Vec<String> = val
        .get("ids")
        .and_then(serde_json::Value::as_array)
        .map(|ids| {
            ids.iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let result = serde_json::json!({
        "sent": ids.len(),
        "ids": ids,
    });
    output(&result, encoding);
    Ok(())
}

// ---------------------------------------------------------------------------
// Channel command implementations
// ---------------------------------------------------------------------------

/// Post a private direct message between two agents.
///
/// # Errors
///
/// Returns an error if the agents or body are empty, or if Redis write fails.
#[expect(
    clippy::too_many_arguments,
    reason = "maps directly to CLI positional parameters"
)]
pub(crate) fn cmd_post_direct(
    settings: &Settings,
    from_agent: &str,
    to_agent: &str,
    topic: &str,
    body: &str,
    thread_id: Option<&str>,
    tags: &[String],
    encoding: &Encoding,
) -> Result<()> {
    let from = non_empty(from_agent, "--from-agent")?;
    let to = non_empty(to_agent, "--to-agent")?;
    let body = non_empty(body, "--body")?;
    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        let base = resolve_hub_url(settings, "post-direct")?;
        let url = build_server_direct_url(&base, to)?;
        let value = http_post(
            url.as_str(),
            &serde_json::json!({
                "sender": from,
                "topic": topic,
                "body": body,
                "thread_id": thread_id,
                "tags": tags,
            }),
        )?;
        let message: Message =
            serde_json::from_value(value).context("hub post-direct response is not a message")?;
        output(&message, encoding);
        return Ok(());
    }
    let msg = ops_post_direct(
        settings,
        &PostDirectRequest {
            from_agent: from,
            to_agent: to,
            topic,
            body,
            thread_id,
            tags,
        },
    )?;
    output(&msg, encoding);
    Ok(())
}

/// Read direct messages between two agents.
///
/// # Errors
///
/// Returns an error if Redis query fails.
pub(crate) fn cmd_read_direct(
    settings: &Settings,
    agent_a: &str,
    agent_b: &str,
    limit: usize,
    encoding: &Encoding,
) -> Result<()> {
    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        let base = resolve_hub_url(settings, "read-direct")?;
        let mut url = build_server_direct_url(&base, agent_b)?;
        url.query_pairs_mut()
            .append_pair("agent", agent_a)
            .append_pair("limit", &limit.to_string());
        let messages: Vec<Message> = serde_json::from_value(http_get(url.as_str())?)
            .context("hub read-direct response is not a message list")?;
        output_messages(&messages, encoding);
        return Ok(());
    }
    let msgs = ops_read_direct(
        settings,
        &ReadDirectRequest {
            agent_a,
            agent_b,
            limit,
        },
    )?;
    output_messages(&msgs, encoding);
    Ok(())
}

/// Post a message to a named group channel.
///
/// # Errors
///
/// Returns an error if the group does not exist or Redis write fails.
pub(crate) fn cmd_post_group(
    settings: &Settings,
    group: &str,
    from_agent: &str,
    topic: &str,
    body: &str,
    thread_id: Option<&str>,
    encoding: &Encoding,
) -> Result<()> {
    let group = non_empty(group, "--group")?;
    let from = non_empty(from_agent, "--from-agent")?;
    let body = non_empty(body, "--body")?;
    let msg = ops_post_group(
        settings,
        &PostGroupRequest {
            group,
            from_agent: from,
            topic,
            body,
            thread_id,
        },
    )?;
    output(&msg, encoding);
    Ok(())
}

/// Read messages from a named group channel.
///
/// # Errors
///
/// Returns an error if Redis query fails.
pub(crate) fn cmd_read_group(
    settings: &Settings,
    group: &str,
    limit: usize,
    encoding: &Encoding,
) -> Result<()> {
    let msgs = ops_read_group(settings, &ReadGroupRequest { group, limit })?;
    output_messages(&msgs, encoding);
    Ok(())
}

/// Claim ownership of a resource.
///
/// # Errors
///
/// Returns an error if the resource or agent are empty, or if Redis write fails.
#[expect(
    clippy::too_many_arguments,
    reason = "CLI surface maps directly to claim flags"
)]
pub(crate) fn cmd_claim(
    settings: &Settings,
    resource: &str,
    agent: &str,
    reason: &str,
    mode: &str,
    namespace: Option<&str>,
    scope_kind: Option<&str>,
    scope_path: Option<&str>,
    repo_scopes: &[String],
    thread_id: Option<&str>,
    lease_ttl_seconds: u64,
    scope: Option<&str>,
    encoding: &Encoding,
) -> Result<()> {
    let parsed_scope = scope.map(parse_resource_scope).transpose()?;

    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        // #78 + operator addendum: an exclusive claim is the one write that
        // must never be granted against anything but the authoritative hub
        // -- not offline, and not a reachable-but-lower-priority fallback
        // either, since a second hub tier (e.g. a future Cloudflare-hosted
        // candidate) must never let two different hubs believe they can both
        // grant the same claim.
        let durable = serde_json::json!({"resource":resource,"agent":agent,"reason":reason,
            "mode":mode,"namespace":namespace,"scope_kind":scope_kind,"scope_path":scope_path,
            "repo_scopes":repo_scopes,"thread_id":thread_id,
            "lease_ttl_seconds":lease_ttl_seconds,"scope":scope});
        if let Some(value) = crate::server_mode::durable_write(
            settings,
            "claim_resource",
            durable.as_object().context("durable claim shape")?.clone(),
        )? {
            output(&value, encoding);
            return Ok(());
        }
        let base = resolve_authoritative_claim_url(settings, "claim")?;
        let request_url = build_server_resource_url(&base, resource, None)?;
        let val = http_post(
            &request_url,
            &serde_json::json!({
                "agent": agent,
                "priority_argument": reason,
                "mode": mode,
                "namespace": namespace,
                "scope_kind": scope_kind,
                "scope_path": scope_path,
                "repo_scopes": repo_scopes,
                "thread_id": thread_id,
                "lease_ttl_seconds": lease_ttl_seconds.max(1),
                "scope": scope,
            }),
        )?;
        output(&val, encoding);
        return Ok(());
    }

    let claim = ops_claim_resource(
        settings,
        &ClaimResourceRequest {
            resource,
            agent,
            reason,
            mode,
            namespace,
            scope_kind,
            scope_path,
            repo_scopes,
            thread_id,
            lease_ttl_seconds,
            scope: parsed_scope,
        },
    )?;
    output(&claim, encoding);
    Ok(())
}

pub(crate) fn cmd_renew_claim(
    settings: &Settings,
    resource: &str,
    agent: &str,
    lease_ttl_seconds: u64,
    encoding: &Encoding,
) -> Result<()> {
    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        let base = resolve_authoritative_claim_url(settings, "renew-claim")?;
        let url = build_server_resource_url(&base, resource, Some("renew"))?;
        let val = http_post(
            &url,
            &serde_json::json!({
                "agent": agent,
                "lease_ttl_seconds": lease_ttl_seconds.max(1),
            }),
        )?;
        output(&val, encoding);
        return Ok(());
    }

    let claim = ops_renew_claim(
        settings,
        &RenewClaimRequest {
            resource,
            agent,
            lease_ttl_seconds,
        },
    )?;
    output(&claim, encoding);
    Ok(())
}

pub(crate) fn cmd_release_claim(
    settings: &Settings,
    resource: &str,
    agent: &str,
    encoding: &Encoding,
) -> Result<()> {
    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        let base = resolve_authoritative_claim_url(settings, "release-claim")?;
        let url = build_server_resource_url(&base, resource, Some("release"))?;
        let val = http_post(&url, &serde_json::json!({ "agent": agent }))?;
        output(&val, encoding);
        return Ok(());
    }

    let state = ops_release_claim(settings, &ReleaseClaimRequest { resource, agent })?;
    output(&state, encoding);
    Ok(())
}

/// List ownership claims with optional filters.
///
/// # Errors
///
/// Returns an error if Redis scan fails.
pub(crate) fn cmd_claims(
    settings: &Settings,
    resource: Option<&str>,
    status_str: Option<&str>,
    encoding: &Encoding,
) -> Result<()> {
    // #78: `claims` used to always read local Redis, even when a remote hub
    // was configured — the exact split-brain island the issue reports. Route
    // through the resolved hub when one is configured; never silently fall
    // back to a local read when candidates are configured but unreachable.
    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        return match active_hub_backend(settings) {
            agent_bus_core::hub::HubBackend::Remote { url, .. } => {
                let mut claims_url =
                    reqwest::Url::parse(&format!("{url}/claims")).context("invalid hub URL")?;
                {
                    let mut pairs = claims_url.query_pairs_mut();
                    if let Some(resource) = resource {
                        pairs.append_pair("resource", resource);
                    }
                    if let Some(status) = status_str {
                        pairs.append_pair("status", status);
                    }
                }
                let val = http_get(claims_url.as_str())?;
                output(&val, encoding);
                Ok(())
            }
            agent_bus_core::hub::HubBackend::Offline { tried, .. } => {
                Err(offline_error("claims", &tried))
            }
            agent_bus_core::hub::HubBackend::Local => Err(anyhow!(
                "internal error: active_hub_backend returned Local while server_urls is non-empty"
            )),
        };
    }

    let claims = ops_list_claims(
        settings,
        &ListClaimsRequest {
            resource,
            status: status_str,
        },
    )?;
    output(
        &serde_json::json!({"claims": claims, "count": claims.len()}),
        encoding,
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Session management command implementations (Task 4.2 / 4.3)
// ---------------------------------------------------------------------------

/// Summarise all messages belonging to a session.
///
/// Reads all messages tagged `session:<id>` from the last 7 days (up to
/// 10 000 entries) and produces a compact JSON summary with:
/// - `session`: the session ID
/// - `message_count`: total messages in the session
/// - `agents`: sorted list of all unique senders
/// - `topics`: map of topic → count
/// - `severity_counts`: map of CRITICAL/HIGH/MEDIUM/LOW → count
/// - `time_range`: `{first, last}` ISO-8601 timestamps (null when empty)
///
/// # Errors
///
/// Returns an error if the Redis (or `PostgreSQL`) query fails.
pub(crate) fn cmd_session_summary(
    settings: &Settings,
    session: &str,
    encoding: &Encoding,
) -> Result<()> {
    let summary = ops_summarize_session(
        settings,
        &SummarizeSessionRequest {
            agent: None,
            repo: None,
            session: Some(session),
            since_minutes: 10_080,
            limit: 10_000,
        },
    )?;
    output(&summary, encoding);
    Ok(())
}

/// Return a numeric rank for a severity string.
///
/// Higher rank = higher severity.  Unknown strings rank as 0 (below LOW).
fn severity_rank(s: &str) -> u8 {
    match s {
        "CRITICAL" => 4,
        "HIGH" => 3,
        "MEDIUM" => 2,
        "LOW" => 1,
        _ => 0,
    }
}

/// Deduplicate findings grouped by file path.
///
/// Reads recent messages (optionally filtered by session tag or sender agent),
/// scans each message body for path-like tokens (containing `/` or `\` and a
/// `.ext`), then groups findings by path.  For each path the output reports:
/// - `path`: the file path token
/// - `count`: how many messages mention it
/// - `max_severity`: highest severity seen (CRITICAL > HIGH > MEDIUM > LOW)
/// - `agents`: sorted unique sender IDs that mentioned this path
///
/// # Errors
///
/// Returns an error if the Redis (or `PostgreSQL`) query fails.
pub(crate) fn cmd_dedup(
    settings: &Settings,
    session: Option<&str>,
    agent: Option<&str>,
    since_minutes: u64,
    encoding: &Encoding,
) -> Result<()> {
    use std::collections::HashMap;

    let filters = MessageFilters {
        repo: None,
        session,
        tags: &[],
        thread_id: None,
        topic: None,
    };
    let msgs =
        list_filtered_messages(settings, None, agent, since_minutes, 10_000, true, &filters)?;

    // path → (count, max_severity_str, BTreeSet<agent>)
    let mut by_path: HashMap<String, (u64, &'static str, std::collections::BTreeSet<String>)> =
        HashMap::new();

    for msg in &msgs {
        // Extract severity from body for this message.
        let mut msg_severity: &'static str = "LOW";
        for line in msg.body.lines() {
            let upper = line.to_uppercase();
            if let Some(rest) = upper.strip_prefix("SEVERITY:") {
                let level = rest.trim();
                let s: &'static str = if level.starts_with("CRITICAL") {
                    "CRITICAL"
                } else if level.starts_with("HIGH") {
                    "HIGH"
                } else if level.starts_with("MEDIUM") {
                    "MEDIUM"
                } else {
                    "LOW"
                };
                if severity_rank(s) > severity_rank(msg_severity) {
                    msg_severity = s;
                }
            }
        }

        // Scan body tokens for path-like strings.
        for token in msg.body.split_whitespace() {
            let has_separator = token.contains(['/', '\\']);
            // Must contain a dot after the last separator (file extension).
            let last_sep = token.rfind(['/', '\\']).unwrap_or(0);
            let after_sep = &token[last_sep..];
            if !has_separator || !after_sep.contains('.') {
                continue;
            }
            // Strip common punctuation that isn't part of the path.
            let path = token.trim_matches(|c: char| matches!(c, ',' | ';' | ':' | ')' | '('));
            if path.is_empty() {
                continue;
            }
            let entry = by_path.entry(path.to_owned()).or_insert((
                0,
                "LOW",
                std::collections::BTreeSet::new(),
            ));
            entry.0 += 1;
            if severity_rank(msg_severity) > severity_rank(entry.1) {
                entry.1 = msg_severity;
            }
            entry.2.insert(msg.from.clone());
        }
    }

    // Build sorted output (by path for determinism).
    let mut rows: Vec<_> = by_path
        .into_iter()
        .map(|(path, (count, max_sev, agents))| {
            serde_json::json!({
                "path": path,
                "count": count,
                "max_severity": max_sev,
                "agents": agents.into_iter().collect::<Vec<_>>(),
            })
        })
        .collect();
    rows.sort_by(|a, b| {
        a["path"]
            .as_str()
            .unwrap_or("")
            .cmp(b["path"].as_str().unwrap_or(""))
    });

    let result = serde_json::json!({
        "session": session,
        "since_minutes": since_minutes,
        "unique_paths": rows.len(),
        "findings": rows,
    });
    output(&result, encoding);
    Ok(())
}

/// Resolve a contested claim by naming a winner.
///
/// # Errors
///
/// Returns an error if no claims exist for the resource, or if Redis write fails.
pub(crate) fn cmd_resolve(
    settings: &Settings,
    resource: &str,
    winner: &str,
    reason: &str,
    resolved_by: &str,
    encoding: &Encoding,
) -> Result<()> {
    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        let base = resolve_authoritative_claim_url(settings, "resolve")?;
        let url = build_server_resource_url(&base, resource, Some("resolve"))?;
        let val = http_put(
            &url,
            &serde_json::json!({
                "winner": winner,
                "reason": reason,
                "resolved_by": resolved_by,
            }),
        )?;
        output(&val, encoding);
        return Ok(());
    }

    let state = ops_resolve_claim(
        settings,
        &ResolveClaimRequest {
            resource,
            winner,
            reason,
            resolved_by,
        },
    )?;
    output(&state, encoding);
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "CLI surface maps directly to knock flags"
)]
pub(crate) fn cmd_knock(
    settings: &Settings,
    from_agent: &str,
    to_agent: &str,
    body: &str,
    thread_id: Option<&str>,
    tags: &[String],
    request_ack: bool,
    encoding: &Encoding,
) -> Result<()> {
    let body = non_empty(body, "--body")?;
    let from = non_empty(from_agent, "--from-agent")?;
    let to = non_empty(to_agent, "--to-agent")?;
    let metadata = knock_metadata(request_ack);

    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        let base = resolve_hub_url(settings, "knock")?;
        let url = format!("{base}/knock");
        let val = http_post(
            &url,
            &serde_json::json!({
                "sender": from,
                "recipient": to,
                "body": body,
                "thread_id": thread_id,
                "tags": tags,
                "request_ack": request_ack,
            }),
        )?;
        output(&val, encoding);
        return Ok(());
    }

    let mut conn = connect(settings)?;
    let msg = post_message(
        &mut conn,
        settings,
        &PostMessageRequest {
            sender: from,
            recipient: to,
            topic: "knock",
            body,
            thread_id,
            tags,
            priority: "urgent",
            request_ack,
            reply_to: None,
            metadata: &metadata,
            has_sse_subscribers: true,
        },
    )?;
    output(&msg, encoding);
    Ok(())
}

pub(crate) fn cmd_token_count(text: Option<&str>, encoding: &Encoding) -> Result<()> {
    use std::io::Read as _;

    let input: String = if let Some(t) = text {
        t.to_owned()
    } else {
        let mut buf = String::new();
        std::io::stdin()
            .read_to_string(&mut buf)
            .context("reading stdin for token-count")?;
        buf
    };

    let chars = input.chars().count();
    let tokens = crate::token::estimate_tokens(&input);
    let result = serde_json::json!({
        "characters": chars,
        "estimated_tokens": tokens,
    });
    output(&result, encoding);
    Ok(())
}

pub(crate) fn cmd_compact_context(
    settings: &Settings,
    args: &CompactContextArgs<'_>,
) -> Result<()> {
    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        let base = resolve_hub_url(settings, "compact-context")?;
        let mut payload = serde_json::json!({
            "since_minutes": args.since_minutes,
            "max_tokens": args.max_tokens,
            "tags": args.tags,
        });
        if let Some(agent) = args.agent {
            payload["agent"] = serde_json::Value::String(agent.to_owned());
        }
        if let Some(repo) = args.repo.as_deref() {
            payload["repo"] = serde_json::Value::String(repo.to_owned());
        }
        if let Some(session) = args.session.as_deref() {
            payload["session"] = serde_json::Value::String(session.to_owned());
        }
        if let Some(thread_id) = args.thread_id.as_deref() {
            payload["thread_id"] = serde_json::Value::String(thread_id.to_owned());
        }
        let url = format!("{base}/compact-context");
        let val = http_post(&url, &payload)?;
        output(&val, args.encoding);
        return Ok(());
    }

    // Compact recent context is a latency-sensitive, token-oriented read path.
    // Pull directly from Redis with metadata filters so the output reflects the
    // current live stream without incurring PostgreSQL fallback chatter.
    let mut conn = connect(settings)?;
    let result = compact_context_op(
        &mut conn,
        settings,
        &CompactContextRequest {
            agent: args.agent,
            filters: MessageFilters {
                repo: args.repo.as_deref(),
                session: args.session.as_deref(),
                tags: args.tags,
                thread_id: args.thread_id.as_deref(),
                topic: None,
            },
            since_minutes: args.since_minutes,
            max_tokens: args.max_tokens,
        },
    )?;
    output(&result.messages, args.encoding);
    Ok(())
}

// ---------------------------------------------------------------------------
// Thread summary / compact command implementations
// ---------------------------------------------------------------------------

/// Summarize all messages within a single thread.
///
/// Retrieves messages tagged with the given `thread_id` from durable history
/// and aggregates them into a [`SessionSummary`].
///
/// # Errors
///
/// Returns an error if the Redis (or `PostgreSQL`) query fails.
pub(crate) fn cmd_summarize_thread(
    settings: &Settings,
    thread_id: &str,
    since_minutes: u64,
    limit: usize,
    encoding: &Encoding,
) -> Result<()> {
    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        let base = resolve_hub_url(settings, "summarize-thread")?;
        let since = since_minutes.to_string();
        let limit = limit.to_string();
        let url = build_hub_url(
            &base,
            &["thread-summary"],
            &[
                ("thread_id", thread_id),
                ("since_minutes", &since),
                ("limit", &limit),
            ],
        )?;
        output(&http_get(&url)?, encoding);
        return Ok(());
    }

    let summary = ops_summarize_thread(
        settings,
        &SummarizeThreadRequest {
            thread_id,
            since_minutes,
            limit,
        },
    )?;
    output(&summary, encoding);
    Ok(())
}

/// Compact messages within a single thread to fit a token budget.
///
/// Fetches recent messages for the given `thread_id` from the live Redis
/// stream, then trims them to the token budget.
///
/// # Errors
///
/// Returns an error if the Redis connection or stream read fails.
pub(crate) fn cmd_compact_thread(
    settings: &Settings,
    thread_id: &str,
    token_budget: usize,
    since_minutes: u64,
    limit: usize,
    encoding: &Encoding,
) -> Result<()> {
    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        let base = resolve_hub_url(settings, "compact-thread")?;
        let url = build_hub_url(&base, &["compact-thread"], &[])?;
        let reply = http_post(
            &url,
            &serde_json::json!({
                "thread_id": thread_id,
                "token_budget": token_budget,
                "since_minutes": since_minutes,
                "limit": limit,
            }),
        )?;
        // Local mode prints only the message list; keep the remote output identical.
        let messages = reply
            .get("messages")
            .cloned()
            .context("hub returned a /compact-thread body without `messages`")?;
        output(&messages, encoding);
        return Ok(());
    }

    let mut conn = connect(settings)?;
    let result = compact_thread_op(
        &mut conn,
        settings,
        &CompactThreadRequest {
            thread_id,
            token_budget,
            since_minutes,
            limit,
        },
    )?;
    output(&result.messages, encoding);
    Ok(())
}

// ---------------------------------------------------------------------------
// Task queue command implementations
// ---------------------------------------------------------------------------

/// Push a structured [`TaskCard`] to the tail of an agent's task queue.
///
/// Outputs the created `TaskCard` JSON on success.
///
/// # Errors
///
/// Returns an error if the Redis connection or `RPUSH` fails, or if `agent`
/// or `task` is empty, or if `priority` is invalid.
#[expect(clippy::too_many_arguments)]
pub(crate) fn cmd_push_task(
    settings: &Settings,
    agent: &str,
    task: &str,
    encoding: &Encoding,
    repo: Option<&str>,
    priority: &str,
    tags: &[String],
    depends_on: &[String],
    reply_to: Option<&str>,
    created_by: &str,
) -> Result<()> {
    let agent = non_empty(agent, "--agent")?;
    // Use the core field name for body size/NUL validation on both transports.
    let body = validated_task_body(task)?;
    let created_by = non_empty(created_by, "created_by")?;
    crate::validation::reject_nul_bytes(agent, "agent")?;
    if !VALID_TASK_PRIORITIES.contains(&priority) {
        anyhow::bail!(
            "invalid task priority '{priority}'; must be one of: {}",
            VALID_TASK_PRIORITIES.join(", ")
        );
    }
    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        validate_server_task_agent(agent)?;
        let base = resolve_hub_url(settings, "push-task")?;
        let url = build_server_task_url(&base, agent)?;
        let value = http_post(
            url.as_str(),
            &serde_json::json!({
                "task": body, "repo": repo, "priority": priority,
                "tags": tags, "depends_on": depends_on, "reply_to": reply_to,
                "created_by": created_by,
            }),
        )?;
        let card: crate::ops::task::TaskCard =
            decode_task_response(value, "hub push-task response is not a task card")?;
        output(&serde_json::to_value(&card)?, encoding);
        return Ok(());
    }
    let card = ops_push_task_card(
        settings,
        &PushTaskCardRequest {
            agent,
            body,
            created_by,
            priority,
            repo,
            paths: &[],
            depends_on,
            reply_to,
            tags,
        },
    )?;
    output(&serde_json::to_value(&card)?, encoding);
    Ok(())
}

/// Pop and return the next task from an agent's queue as a [`TaskCard`].
///
/// Outputs the `TaskCard` JSON, or `{"agent": "<id>", "task": null}` when the
/// queue is empty. Legacy plain-string entries are wrapped in a minimal card.
///
/// # Errors
///
/// Returns an error if the Redis connection or `LPOP` fails.
pub(crate) fn cmd_pull_task(settings: &Settings, agent: &str, encoding: &Encoding) -> Result<()> {
    let agent = non_empty(agent, "--agent")?;
    crate::validation::reject_nul_bytes(agent, "agent")?;
    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        validate_server_task_agent(agent)?;
        let base = resolve_hub_url(settings, "pull-task")?;
        let url = build_server_task_url(&base, agent)?;
        // LPOP consumes work. Send once; even a lost response must never cause
        // a retry or a second consume against another candidate/local store.
        let value = http_delete(url.as_str())?;
        if value.as_object().is_some_and(|object| object.len() == 2)
            && value.get("agent").and_then(serde_json::Value::as_str) == Some(agent)
            && value.get("task") == Some(&serde_json::Value::Null)
        {
            output(&serde_json::json!({"agent": agent, "task": null}), encoding);
        } else {
            let card: crate::ops::task::TaskCard = decode_task_response(
                value,
                "hub pull-task response is not a task card or empty queue envelope",
            )?;
            output(&serde_json::to_value(&card)?, encoding);
        }
        return Ok(());
    }
    let card = ops_pull_task_card(settings, agent)?;
    match card {
        Some(c) => output(&serde_json::to_value(&c)?, encoding),
        None => output(&serde_json::json!({"agent": agent, "task": null}), encoding),
    }
    Ok(())
}

/// Peek at the pending tasks in an agent's queue without consuming them.
///
/// Outputs `{"agent": "<id>", "tasks": [...], "count": N}` where each task is
/// a full [`TaskCard`] JSON object. Legacy plain-string entries are wrapped in
/// minimal cards.
///
/// # Errors
///
/// Returns an error if the Redis connection or `LRANGE` fails.
pub(crate) fn cmd_peek_tasks(
    settings: &Settings,
    agent: &str,
    limit: usize,
    encoding: &Encoding,
) -> Result<()> {
    let agent = non_empty(agent, "--agent")?;
    crate::validation::reject_nul_bytes(agent, "agent")?;
    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        validate_server_task_agent(agent)?;
        let base = resolve_hub_url(settings, "peek-tasks")?;
        let mut url = build_server_task_url(&base, agent)?;
        url.query_pairs_mut()
            .append_pair("limit", &limit.to_string());
        let response: HubTaskPeekResponse = decode_task_response(
            http_get(url.as_str())?,
            "hub peek-tasks response is not a task list envelope",
        )?;
        if response.agent != agent
            || response.count != response.tasks.len()
            || (limit != 0 && response.tasks.len() > limit)
        {
            anyhow::bail!("hub peek-tasks response has an inconsistent agent, count, or limit");
        }
        output(
            &serde_json::json!({"agent": agent, "tasks": response.tasks, "count": response.count}),
            encoding,
        );
        return Ok(());
    }
    let cards = ops_peek_task_cards(settings, agent, limit)?;
    let count = cards.len();
    output(
        &serde_json::json!({"agent": agent, "tasks": cards, "count": count}),
        encoding,
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Subscriptions
// ---------------------------------------------------------------------------

/// Create a subscription for an agent.
///
/// # Errors
///
/// Returns an error if `agent` is empty, `priority_min` is invalid, or if
/// the Redis connection fails.
#[expect(clippy::too_many_arguments)]
pub(crate) fn cmd_subscribe(
    settings: &Settings,
    agent: &str,
    repos: &[String],
    sessions: &[String],
    threads: &[String],
    tags: &[String],
    topics: &[String],
    priority_min: Option<&str>,
    resources: &[String],
    ttl: Option<u64>,
    encoding: &Encoding,
) -> Result<()> {
    use crate::ops::subscription::{SubscribeRequest, subscribe as ops_subscribe};

    let scopes = agent_bus_core::models::SubscriptionScopes {
        repos: repos.to_vec(),
        sessions: sessions.to_vec(),
        threads: threads.to_vec(),
        tags: tags.to_vec(),
        topics: topics.to_vec(),
        priority_min: priority_min.map(str::to_owned),
        resources: resources.to_vec(),
    };

    let sub = ops_subscribe(
        settings,
        &SubscribeRequest {
            agent,
            scopes: &scopes,
            ttl_seconds: ttl,
        },
    )?;

    output(&serde_json::to_value(&sub)?, encoding);
    Ok(())
}

/// Delete a subscription by ID.
///
/// # Errors
///
/// Returns an error if `agent` or `id` is empty, or if the Redis
/// connection fails.
pub(crate) fn cmd_unsubscribe(
    settings: &Settings,
    agent: &str,
    id: &str,
    encoding: &Encoding,
) -> Result<()> {
    use crate::ops::subscription::unsubscribe as ops_unsubscribe;

    let deleted = ops_unsubscribe(settings, agent, id)?;
    output(
        &serde_json::json!({"agent": agent, "id": id, "deleted": deleted}),
        encoding,
    );
    Ok(())
}

/// List all active subscriptions for an agent.
///
/// # Errors
///
/// Returns an error if `agent` is empty or the Redis connection fails.
pub(crate) fn cmd_subscriptions(
    settings: &Settings,
    agent: &str,
    encoding: &Encoding,
) -> Result<()> {
    use crate::ops::subscription::list_subscriptions as ops_list_subscriptions;

    let subs = ops_list_subscriptions(settings, agent)?;
    let count = subs.len();
    output(
        &serde_json::json!({"agent": agent, "subscriptions": subs, "count": count}),
        encoding,
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Inventory
// ---------------------------------------------------------------------------

pub(crate) fn cmd_inventory(
    settings: &Settings,
    repo: Option<&str>,
    encoding: &Encoding,
) -> Result<()> {
    use crate::ops::inventory::{list_active_repos_and_sessions, repo_inventory};

    let mut conn = connect(settings).context("inventory: Redis connection failed")?;

    if let Some(repo_name) = repo {
        let non_empty_repo = non_empty(repo_name, "--repo")?;
        let result = repo_inventory(&mut conn, settings, non_empty_repo)?;
        output(&result, encoding);
    } else {
        let result = list_active_repos_and_sessions(&mut conn, settings)?;
        output(&result, encoding);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Thread commands (Part A)
// ---------------------------------------------------------------------------

/// Create a new conversation thread.
///
/// # Errors
///
/// Returns an error if `created_by` is empty, a supplied thread ID is dot-only,
/// or the Redis connection fails.
pub(crate) fn cmd_thread_create(
    settings: &Settings,
    thread_id: Option<&str>,
    created_by: &str,
    repo: Option<&str>,
    topic: Option<&str>,
    encoding: &Encoding,
) -> Result<()> {
    use crate::ops::thread::{CreateThreadRequest, create_thread as ops_create_thread};

    if let Some(id) = thread_id.filter(|id| !id.trim().is_empty()) {
        validate_thread_command_id(id)?;
    }

    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        let created_by = non_empty(created_by, "created_by")?;
        let base = resolve_hub_url(settings, "thread-create")?;
        let url = build_hub_url(&base, &["threads"], &[])?;
        let mut payload = serde_json::json!({ "created_by": created_by });
        for (key, value) in [("thread_id", thread_id), ("repo", repo), ("topic", topic)] {
            if let Some(value) = value.filter(|value| !value.trim().is_empty()) {
                payload[key] = serde_json::Value::String(value.to_owned());
            }
        }
        output(&http_post(&url, &payload)?, encoding);
        return Ok(());
    }

    let thread = ops_create_thread(
        settings,
        &CreateThreadRequest {
            thread_id,
            created_by,
            repo,
            topic,
        },
    )?;

    output(&serde_json::to_value(&thread)?, encoding);
    Ok(())
}

/// Join a conversation thread.
///
/// # Errors
///
/// Returns an error if `thread_id` or `agent` is empty, the ID is dot-only,
/// the thread does not exist, or the Redis connection fails.
pub(crate) fn cmd_thread_join(
    settings: &Settings,
    thread_id: &str,
    agent: &str,
    encoding: &Encoding,
) -> Result<()> {
    use crate::ops::thread::{ThreadMemberRequest, join_thread as ops_join_thread};

    validate_thread_command_id(thread_id)?;

    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        return thread_member_remote(settings, "thread-join", "join", thread_id, agent, encoding);
    }

    let thread = ops_join_thread(settings, &ThreadMemberRequest { thread_id, agent })?;

    output(&serde_json::to_value(&thread)?, encoding);
    Ok(())
}

/// Leave a conversation thread.
///
/// # Errors
///
/// Returns an error if `thread_id` or `agent` is empty, the ID is dot-only,
/// the thread does not exist, or the Redis connection fails.
pub(crate) fn cmd_thread_leave(
    settings: &Settings,
    thread_id: &str,
    agent: &str,
    encoding: &Encoding,
) -> Result<()> {
    use crate::ops::thread::{ThreadMemberRequest, leave_thread as ops_leave_thread};

    validate_thread_command_id(thread_id)?;

    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        return thread_member_remote(
            settings,
            "thread-leave",
            "leave",
            thread_id,
            agent,
            encoding,
        );
    }

    let thread = ops_leave_thread(settings, &ThreadMemberRequest { thread_id, agent })?;

    output(&serde_json::to_value(&thread)?, encoding);
    Ok(())
}

/// Join or leave a thread on the remote hub (`PUT /threads/{id}/{action}?agent=`).
#[cfg(feature = "server-mode")]
fn thread_member_remote(
    settings: &Settings,
    command: &str,
    action: &str,
    thread_id: &str,
    agent: &str,
    encoding: &Encoding,
) -> Result<()> {
    let thread_id = non_empty(thread_id, "thread_id")?;
    let agent = non_empty(agent, "agent")?;
    let base = resolve_hub_url(settings, command)?;
    let url = build_hub_url(&base, &["threads", thread_id, action], &[("agent", agent)])?;
    output(&http_put(&url, &serde_json::json!({}))?, encoding);
    Ok(())
}

/// List all threads.
///
/// # Errors
///
/// Returns an error if the Redis connection fails.
pub(crate) fn cmd_thread_list(settings: &Settings, encoding: &Encoding) -> Result<()> {
    use crate::ops::thread::list_threads as ops_list_threads;

    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        let base = resolve_hub_url(settings, "thread-list")?;
        let url = build_hub_url(&base, &["threads"], &[])?;
        output(&http_get(&url)?, encoding);
        return Ok(());
    }

    let threads = ops_list_threads(settings)?;
    let count = threads.len();
    output(
        &serde_json::json!({"threads": threads, "count": count}),
        encoding,
    );
    Ok(())
}

/// Close a conversation thread.
///
/// # Errors
///
/// Returns an error if `thread_id` is empty or dot-only, the thread does not
/// exist, or the Redis connection fails.
pub(crate) fn cmd_thread_close(
    settings: &Settings,
    thread_id: &str,
    encoding: &Encoding,
) -> Result<()> {
    use crate::ops::thread::close_thread as ops_close_thread;

    validate_thread_command_id(thread_id)?;

    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        let thread_id = non_empty(thread_id, "thread_id")?;
        let base = resolve_hub_url(settings, "thread-close")?;
        let url = build_hub_url(&base, &["threads", thread_id, "close"], &[])?;
        output(&http_put(&url, &serde_json::json!({}))?, encoding);
        return Ok(());
    }

    let thread = ops_close_thread(settings, thread_id)?;
    output(&serde_json::to_value(&thread)?, encoding);
    Ok(())
}

// ---------------------------------------------------------------------------
// Ack deadline commands (Part B)
// ---------------------------------------------------------------------------

/// List overdue ack deadlines.
///
/// # Errors
///
/// Returns an error if the Redis connection fails.
pub(crate) fn cmd_overdue_acks(settings: &Settings, encoding: &Encoding) -> Result<()> {
    use crate::ops::ack_deadline::check_overdue_acks as ops_check_overdue_acks;

    #[cfg(feature = "server-mode")]
    if use_server_mode(settings) {
        let base = resolve_hub_url(settings, "overdue-acks")?;
        let url = build_hub_url(&base, &["overdue-acks"], &[])?;
        output(&http_get(&url)?, encoding);
        return Ok(());
    }

    let overdue = ops_check_overdue_acks(settings)?;
    let count = overdue.len();
    output(
        &serde_json::json!({"overdue_acks": overdue, "count": count}),
        encoding,
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_message() -> Message {
        Message {
            id: "msg-1".to_owned(),
            timestamp_utc: "2026-03-22T00:00:00Z".to_owned(),
            protocol_version: crate::models::PROTOCOL_VERSION.to_owned(),
            from: "claude".to_owned(),
            to: "codex".to_owned(),
            topic: "status".to_owned(),
            body: "hello".to_owned(),
            thread_id: Some("thread-123".to_owned()),
            tags: smallvec::smallvec![
                "repo:agent-bus".to_owned(),
                "session:sprint-42".to_owned(),
                "kind:finding".to_owned(),
            ],
            priority: "normal".to_owned(),
            request_ack: false,
            reply_to: None,
            metadata: serde_json::Value::Null,
            stream_id: None,
            client_msg_id: None,
            origin_hub: None,
            origin_seq: None,
            hlc: None,
            sensitivity: None,
        }
    }

    #[test]
    fn message_matches_repo_session_tag_and_thread_filters() {
        let msg = make_message();
        let repo = Some("agent-bus");
        let session = Some("sprint-42");
        let tags = vec!["kind:finding".to_owned()];
        let thread_id = Some("thread-123");
        let filters = MessageFilters {
            repo,
            session,
            tags: &tags,
            thread_id,
            topic: None,
        };

        assert!(message_matches_filters(&msg, &filters));
    }

    #[test]
    fn message_matches_filters_rejects_missing_tag() {
        let msg = make_message();
        let repo = Some("agent-bus");
        let session = Some("sprint-42");
        let tags = vec!["kind:other".to_owned()];
        let thread_id = Some("thread-123");
        let filters = MessageFilters {
            repo,
            session,
            tags: &tags,
            thread_id,
            topic: None,
        };

        assert!(!message_matches_filters(&msg, &filters));
    }

    #[test]
    fn extra_filter_fetch_limit_expands_only_for_message_filters() {
        let repo = Some("agent-bus");
        let session = None;
        let tags: Vec<String> = Vec::new();
        let thread_id = None;
        let filters = MessageFilters {
            repo,
            session,
            tags: &tags,
            thread_id,
            topic: None,
        };

        let expanded = extra_filter_fetch_limit(10, &filters);
        assert!(expanded >= 10);
        assert!(expanded >= crate::models::XREVRANGE_MIN_FETCH);
    }

    #[cfg(feature = "server-mode")]
    #[test]
    fn build_server_resource_url_encodes_embedded_path_separators() {
        let url = build_server_resource_url(
            "http://localhost:8400/api/v1",
            "repo/path with spaces/file.rs",
            Some("resolve"),
        )
        .expect("resource URL should build");

        assert_eq!(
            url,
            "http://localhost:8400/api/v1/channels/arbitrate/repo%2Fpath%20with%20spaces%2Ffile.rs/resolve"
        );
    }

    #[test]
    fn severity_rank_orders_known_levels_and_unknowns() {
        assert_eq!(severity_rank("CRITICAL"), 4);
        assert_eq!(severity_rank("HIGH"), 3);
        assert_eq!(severity_rank("MEDIUM"), 2);
        assert_eq!(severity_rank("LOW"), 1);
        assert_eq!(severity_rank("unexpected"), 0);
    }

    fn test_settings() -> Settings {
        Settings::from_env()
    }

    #[test]
    fn service_status_report_labels_no_server_metadata_explicitly() {
        let report = service_status_report("fixture", "fixture", None, Ok(None), false)
            .expect("feature-disabled metadata report");
        assert_eq!(report["tier"], "server_mode_unavailable");
        assert!(report["admin"].is_null());
    }

    #[test]
    fn service_status_report_rejects_null_admin_response_even_with_windows_fallback() {
        let error = service_status_report(
            "fixture",
            "fixture",
            Some("RUNNING"),
            Ok(Some(serde_json::Value::Null)),
            true,
        )
        .expect_err("a malformed HTTP success must not claim verified status");
        assert!(error.to_string().contains("must be a JSON object"));
    }

    #[test]
    fn service_status_report_preserves_local_windows_state_with_visible_admin_failure() {
        let report = service_status_report(
            "fixture",
            "fixture",
            Some("STOPPED"),
            Err(anyhow::anyhow!("fixture admin unavailable")),
            true,
        )
        .expect("local Windows status remains available without its HTTP daemon");
        assert_eq!(report["tier"], "windows_service");
        assert_eq!(report["windows_service_state"], "STOPPED");
        assert_eq!(report["admin_error"], "fixture admin unavailable");
        assert!(report["admin"].is_null());
    }

    #[test]
    fn service_status_report_never_substitutes_local_windows_state_for_remote_failure() {
        let error = service_status_report(
            "fixture",
            "fixture",
            Some("RUNNING"),
            Err(anyhow::anyhow!("fixture HTTP401")),
            false,
        )
        .expect_err("remote status cannot be proven by a local service");
        let diagnostic = format!("{error:#}");
        assert!(diagnostic.contains("server-mode service status admin fetch failed"));
        assert!(diagnostic.contains("fixture HTTP401"));
    }

    #[test]
    fn cmd_service_rejects_unknown_action_before_side_effects() {
        let err = cmd_service(
            &test_settings(),
            "bogus",
            None,
            Some("http://localhost:8400"),
            None,
            1,
            &Encoding::Json,
        )
        .expect_err("invalid service action must fail");

        assert!(err.to_string().contains("invalid service action"));
    }

    #[test]
    fn cmd_validate_backup_rejects_duplicate_message_ids() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("backup.ndjson");
        let message = make_message();
        let line = serde_json::to_string(&message).expect("message json");
        std::fs::write(&path, format!("{line}\n{line}\n")).expect("write backup");

        let err = cmd_validate_backup(&path.display().to_string(), &Encoding::Json)
            .expect_err("duplicate message ids must fail validation");

        assert!(err.to_string().contains("duplicate message ids"));
    }

    #[test]
    fn cmd_push_task_rejects_blank_agent_before_queue_access() {
        let err = cmd_push_task(
            &test_settings(),
            "   ",
            "do the thing",
            &Encoding::Json,
            None,
            "normal",
            &[],
            &[],
            None,
            "codex",
        )
        .expect_err("blank agent must fail");

        assert!(err.to_string().contains("--agent"));
    }

    #[test]
    fn cmd_push_task_rejects_blank_task_before_queue_access() {
        let err = cmd_push_task(
            &test_settings(),
            "codex",
            "   ",
            &Encoding::Json,
            None,
            "normal",
            &[],
            &[],
            None,
            "codex",
        )
        .expect_err("blank task must fail");

        assert!(err.to_string().contains("--task"));
    }

    #[test]
    fn cmd_pull_task_rejects_blank_agent_before_queue_access() {
        let err = cmd_pull_task(&test_settings(), "   ", &Encoding::Json)
            .expect_err("blank agent must fail");

        assert!(err.to_string().contains("--agent"));
    }

    #[test]
    fn cmd_peek_tasks_rejects_blank_agent_before_queue_access() {
        let err = cmd_peek_tasks(&test_settings(), "   ", 5, &Encoding::Json)
            .expect_err("blank agent must fail");

        assert!(err.to_string().contains("--agent"));
    }

    #[test]
    fn task_body_validates_trimmed_utf8_byte_boundary_and_nul() {
        let body = "é".repeat(crate::validation::MAX_BODY_LEN / 2);
        assert_eq!(validated_task_body(&body).unwrap(), body);
        assert_eq!(validated_task_body(&format!("  {body}\n")).unwrap(), body);
        let err = validated_task_body(&format!("{body}x")).expect_err("one byte over limit");
        assert!(err.to_string().contains("body exceeds maximum length"));
        let err = validated_task_body("hello\0world").expect_err("embedded NUL must fail");
        assert!(err.to_string().contains("NUL"));
    }

    #[test]
    fn task_commands_reject_nul_identity_before_queue_access() {
        let settings = test_settings();
        let pull = cmd_pull_task(&settings, "agent\0other", &Encoding::Json).unwrap_err();
        let peek = cmd_peek_tasks(&settings, "agent\0other", 10, &Encoding::Json).unwrap_err();
        assert!(pull.to_string().contains("NUL"));
        assert!(peek.to_string().contains("NUL"));
    }

    #[cfg(feature = "server-mode")]
    #[test]
    fn task_url_preserves_base_path_and_encodes_agent_as_one_segment() {
        let url = build_server_task_url("https://hub.example/api/", "carbon/room ?#").unwrap();
        assert_eq!(
            url.as_str(),
            "https://hub.example/api/tasks/carbon%2Froom%20%3F%23"
        );
    }

    #[cfg(feature = "server-mode")]
    #[test]
    fn task_url_rejects_dot_only_identity_before_normalization() {
        for agent in [".", "..", "  .  ", "  ..  "] {
            let err = build_server_task_url("https://hub.example/api/", agent).unwrap_err();
            assert!(err.to_string().contains("unsupported for HTTP task queues"));
        }
    }

    #[test]
    fn cmd_knock_rejects_blank_body_before_bus_access() {
        let err = cmd_knock(
            &test_settings(),
            "codex",
            "claude",
            "   ",
            None,
            &[],
            false,
            &Encoding::Json,
        )
        .expect_err("blank knock body must fail");

        assert!(err.to_string().contains("--body"));
    }

    #[test]
    fn cmd_presence_rejects_blank_agent_before_presence_write() {
        let session_id = Some("session-123".to_owned());
        let err = cmd_presence(
            &test_settings(),
            &PresenceArgs {
                agent: "   ",
                status: "online",
                session_id: &session_id,
                capabilities: &[],
                ttl_seconds: 60,
                metadata: None,
                encoding: &Encoding::Json,
            },
        )
        .expect_err("blank agent must fail");

        assert!(err.to_string().contains("--agent"));
    }

    #[test]
    fn cmd_claim_rejects_invalid_scope_before_bus_access() {
        let err = cmd_claim(
            &test_settings(),
            "src/main.rs",
            "codex",
            "editing",
            "exclusive",
            None,
            None,
            None,
            &[],
            None,
            60,
            Some("planet"),
            &Encoding::Json,
        )
        .expect_err("invalid scope must fail");

        assert!(err.to_string().contains("invalid scope"));
    }

    #[test]
    fn cmd_thread_create_rejects_blank_created_by_before_bus_access() {
        let err = cmd_thread_create(
            &test_settings(),
            Some("thread-1"),
            "   ",
            Some("agent-bus"),
            Some("review"),
            &Encoding::Json,
        )
        .expect_err("blank created_by must fail");

        assert!(err.to_string().contains("created_by"));
    }

    /// Protects: unsupported thread IDs are rejected consistently in local CLI mode.
    /// Detects: create or membership commands reaching Redis for dot-only identifiers.
    /// Needs: closed-port settings; the expected validation diagnostic must precede I/O.
    /// Breadcrumb: crates/agent-bus-cli/src/ (commands.rs, `validate_thread_command_id`).
    #[test]
    fn thread_commands_reject_dot_only_ids_before_local_bus_access() {
        for id in [".", "..", " . ", " .. "] {
            let settings = test_settings();
            for (command, result) in [
                (
                    "thread-create",
                    cmd_thread_create(&settings, Some(id), "fixture", None, None, &Encoding::Json),
                ),
                (
                    "thread-join",
                    cmd_thread_join(&settings, id, "fixture", &Encoding::Json),
                ),
                (
                    "thread-leave",
                    cmd_thread_leave(&settings, id, "fixture", &Encoding::Json),
                ),
                (
                    "thread-close",
                    cmd_thread_close(&settings, id, &Encoding::Json),
                ),
            ] {
                let diagnostic = result
                    .expect_err("dot-only ID must fail before accessing a backend")
                    .to_string();
                assert!(
                    diagnostic.contains("unsupported"),
                    "{command} did not reject {id:?} before backend access: {diagnostic}"
                );
            }
        }
    }

    #[test]
    fn cmd_thread_join_rejects_blank_thread_id_before_bus_access() {
        let err = cmd_thread_join(&test_settings(), "   ", "codex", &Encoding::Json)
            .expect_err("blank thread_id must fail");

        assert!(err.to_string().contains("thread_id"));
    }

    #[test]
    fn cmd_thread_join_rejects_blank_agent_before_bus_access() {
        let err = cmd_thread_join(&test_settings(), "thread-1", "   ", &Encoding::Json)
            .expect_err("blank agent must fail");

        assert!(err.to_string().contains("agent"));
    }

    #[test]
    fn cmd_thread_leave_rejects_blank_thread_id_before_bus_access() {
        let err = cmd_thread_leave(&test_settings(), "   ", "codex", &Encoding::Json)
            .expect_err("blank thread_id must fail");

        assert!(err.to_string().contains("thread_id"));
    }

    #[test]
    fn cmd_thread_leave_rejects_blank_agent_before_bus_access() {
        let err = cmd_thread_leave(&test_settings(), "thread-1", "   ", &Encoding::Json)
            .expect_err("blank agent must fail");

        assert!(err.to_string().contains("agent"));
    }

    #[test]
    fn cmd_thread_close_rejects_blank_thread_id_before_bus_access() {
        let err = cmd_thread_close(&test_settings(), "   ", &Encoding::Json)
            .expect_err("blank thread_id must fail");

        assert!(err.to_string().contains("thread_id"));
    }
}
