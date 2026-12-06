//! Output formatting and encoding modes.
//!
//! # Section guide
//!
//! This module is intentionally divided into two usage tiers that map to the
//! planned workspace split (Task 9):
//!
//! ## Shared formatters — used by CLI *and* HTTP/MCP transports
//!
//! These items have no dependency on CLI-only infrastructure (`clap`,
//! `println!`) and can be factored into a `agent-bus-output` library crate
//! without breaking any transport module:
//!
//! - [`Encoding`] enum
//! - [`format_health_toon`]
//! - [`format_message_toon`]
//! - [`format_presence_toon`]
//! - [`minimize_value`]
//! - [`encode_msgpack`] / [`decode_msgpack`] (codec helpers)
//!
//! ## CLI-only formatters — depend on terminal output or `clap`
//!
//! These call `println!` directly and are consumed exclusively by
//! `commands.rs`.  They should remain in the CLI binary crate when the
//! workspace is split:
//!
//! - [`output`]
//! - [`output_message`]
//! - [`output_messages`]
//! - [`output_presence`]

use std::fmt::Write as _;

use serde::Serialize;

use crate::models::{Health, Message, Presence};

// ---------------------------------------------------------------------------
// Shared — encoding enum (used by CLI, HTTP, and MCP)
// ---------------------------------------------------------------------------

/// Output encoding mode for CLI and HTTP responses.
///
/// # Variants
///
/// - `Json`: Pretty-printed JSON (debugging)
/// - `Compact`: Minified JSON (scripts/CI)
/// - `Minimal`: Short field names, defaults stripped (~50% fewer tokens vs JSON)
/// - `Human`: Table format for terminal reading
/// - `Toon`: Token-Optimized Object Notation — ultra-compact for LLM consumption (~70% fewer tokens vs JSON)
#[derive(Clone, Debug)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
pub enum Encoding {
    Json,
    Compact,
    Minimal,
    Human,
    /// Token-Optimized Object Notation: `@from→to #topic [tags] body`
    Toon,
}

// ---------------------------------------------------------------------------
// CLI-only — these functions call println! and are consumed by commands.rs
// ---------------------------------------------------------------------------

pub fn output<T: Serialize + ?Sized>(data: &T, encoding: &Encoding) {
    match encoding {
        Encoding::Json => {
            println!("{}", serde_json::to_string_pretty(data).unwrap_or_default());
        }
        Encoding::Compact => {
            println!("{}", serde_json::to_string(data).unwrap_or_default());
        }
        Encoding::Minimal => {
            let value = serde_json::to_value(data).unwrap_or_default();
            let minimized = minimize_value(&value);
            println!("{}", serde_json::to_string(&minimized).unwrap_or_default());
        }
        Encoding::Human | Encoding::Toon => {
            // Human and Toon fall back to compact for non-message/presence data
            println!("{}", serde_json::to_string(data).unwrap_or_default());
        }
    }
}

pub fn output_message(msg: &Message, encoding: &Encoding) {
    match encoding {
        Encoding::Human => {
            // F3: sanitize body before printing to guard against terminal-escape injections
            // from NUL bytes or raw control characters in stored message bodies.
            let mut header = String::new();
            for (separator, value) in [
                ("[", &msg.timestamp_utc),
                ("] ", &msg.from),
                (" -> ", &msg.to),
                (" | ", &msg.topic),
                (" | ", &msg.priority),
            ] {
                header.push_str(separator);
                push_flat(&mut header, value);
            }
            let safe_body = crate::validation::sanitize_for_human_display(&msg.body);
            println!("{header} | {safe_body}");
        }
        Encoding::Toon => {
            println!("{}", format_message_toon(msg));
        }
        _ => {
            output(msg, encoding);
        }
    }
}

pub fn output_messages(msgs: &[Message], encoding: &Encoding) {
    if matches!(encoding, Encoding::Human | Encoding::Toon) {
        for msg in msgs {
            output_message(msg, encoding);
        }
    } else {
        output(msgs, encoding);
    }
}

pub fn output_presence(p: &Presence, encoding: &Encoding) {
    match encoding {
        Encoding::Human => {
            println!(
                "[{}] presence {}={} session={}",
                p.timestamp_utc, p.agent, p.status, p.session_id
            );
        }
        Encoding::Toon => {
            println!("{}", format_presence_toon(p));
        }
        _ => {
            output(p, encoding);
        }
    }
}

// ---------------------------------------------------------------------------
// Shared TOON formatters — used by CLI, HTTP handlers, and MCP responses
// ---------------------------------------------------------------------------

/// Format a [`Health`] value as a single TOON line.
///
/// # Example
///
/// ```text
/// ok=true r=561 p=492 v=1.0
/// ```
#[must_use]
pub fn format_health_toon(h: &Health) -> String {
    // Pre-size: "ok=false r=18446744073709551615 p=-9223372036854775808 v=1.0" ~ 70 chars
    let mut out = String::with_capacity(72);
    let _ = write!(out, "ok={} r=", h.ok);
    match h.stream_length {
        Some(n) => {
            let _ = write!(out, "{n}");
        }
        None => out.push('?'),
    }
    out.push_str(" p=");
    match h.pg_message_count {
        Some(n) => {
            let _ = write!(out, "{n}");
        }
        None => out.push('?'),
    }
    let _ = write!(out, " v={}", h.protocol_version);
    out
}

/// Append `s` with every control character (line breaks, ESC, NUL, ...) replaced
/// by a space, so a message header or TOON record stays on one line.
fn push_flat(out: &mut String, s: &str) {
    out.extend(s.chars().map(|c| if c.is_control() { ' ' } else { c }));
}

/// Format a [`Message`] as a single TOON line.
///
/// Format: `@from→to #topic [tag1,tag2] body-first-120-chars`
///
/// # Example
///
/// ```text
/// @claude→all #coordination [repo:agent-hub] Session announced: framework-v0.4
/// ```
#[must_use]
pub fn format_message_toon(msg: &Message) -> String {
    // Capacity estimate: fixed prefix (~10) + from + to + topic + tags + body preview.
    // Tags total + body preview ≤ 120 + reasonable tag length. Over-estimate to 256.
    let cap = 10 + msg.from.len() + msg.to.len() + msg.topic.len() + 256;
    let mut out = String::with_capacity(cap);
    // "→" is U+2192, a 3-byte UTF-8 sequence; write it as a literal char.
    out.push('@');
    push_flat(&mut out, &msg.from);
    out.push('→');
    push_flat(&mut out, &msg.to);
    out.push_str(" #");
    push_flat(&mut out, &msg.topic);
    if !msg.tags.is_empty() {
        out.push_str(" [");
        let mut first = true;
        for tag in &msg.tags {
            if !first {
                out.push(',');
            }
            push_flat(&mut out, tag);
            first = false;
        }
        out.push(']');
    }
    out.push(' ');
    // Body preview: up to 120 Unicode scalar values, avoiding a collect() allocation.
    for (i, ch) in msg.body.chars().enumerate() {
        if i == 120 {
            break;
        }
        out.push(if ch.is_control() { ' ' } else { ch });
    }
    out
}

/// Format a [`Presence`] record as a single TOON line.
///
/// Format: `~agent status [cap1,cap2] ttl=Ns`
///
/// # Example
///
/// ```text
/// ~claude online [orchestration] ttl=7200s
/// ```
#[must_use]
pub fn format_presence_toon(p: &Presence) -> String {
    let cap = 2 + p.agent.len() + 1 + p.status.len() + 64;
    let mut out = String::with_capacity(cap);
    out.push('~');
    push_flat(&mut out, &p.agent);
    out.push(' ');
    push_flat(&mut out, &p.status);
    if !p.capabilities.is_empty() {
        out.push_str(" [");
        let mut first = true;
        for c in &p.capabilities {
            if !first {
                out.push(',');
            }
            push_flat(&mut out, c);
            first = false;
        }
        out.push(']');
    }
    let _ = write!(out, " ttl={}s", p.ttl_seconds);
    out
}

// ---------------------------------------------------------------------------
// Tag shortening — compact/minimal encodings only
// ---------------------------------------------------------------------------

/// Shorten a single tag by replacing common prefixes with abbreviated forms.
///
/// | Long form       | Short form |
/// |-----------------|------------|
/// | `repo:X`        | `r:X`     |
/// | `session:X`     | `s:X`     |
/// | `thread_id:X`   | `t:X`     |
/// | `severity:X`    | `!X`      |
///
/// Tags that do not match a known prefix are returned unchanged.
#[must_use]
pub fn shorten_tag(tag: &str) -> String {
    if let Some(rest) = tag.strip_prefix("repo:") {
        return format!("r:{rest}");
    }
    if let Some(rest) = tag.strip_prefix("session:") {
        return format!("s:{rest}");
    }
    if let Some(rest) = tag.strip_prefix("thread_id:") {
        return format!("t:{rest}");
    }
    if let Some(rest) = tag.strip_prefix("severity:") {
        return format!("!{rest}");
    }
    tag.to_owned()
}

/// Shorten a slice of tags using [`shorten_tag`] rules.
///
/// Intended for compact and minimal encoding modes to reduce token cost of
/// repeated tag prefixes across multi-message reads.
#[must_use]
pub fn shorten_tags(tags: &[String]) -> Vec<String> {
    tags.iter().map(|t| shorten_tag(t)).collect()
}

/// Shorten tags within a [`serde_json::Value::Array`] of strings.
///
/// Non-string array elements are left unchanged.
fn shorten_tags_value(arr: &[serde_json::Value]) -> serde_json::Value {
    serde_json::Value::Array(
        arr.iter()
            .map(|v| {
                if let Some(s) = v.as_str() {
                    serde_json::Value::String(shorten_tag(s))
                } else {
                    minimize_value(v)
                }
            })
            .collect(),
    )
}

// ---------------------------------------------------------------------------
// Excerpt mode for long message bodies
// ---------------------------------------------------------------------------

/// Truncate a message body to at most `max_chars` Unicode scalar values.
///
/// If the body is already shorter than or equal to `max_chars`, it is returned
/// unchanged.  Otherwise, truncate to `max_chars` characters and append a
/// suffix indicating the original length.
///
/// # Examples
///
/// ```
/// use agent_bus_core::output::excerpt_body;
///
/// assert_eq!(excerpt_body("short", 100), "short");
/// let long = "a".repeat(200);
/// let result = excerpt_body(&long, 50);
/// assert!(result.starts_with("aaaa"));
/// assert!(result.contains("[truncated,"));
/// ```
#[must_use]
pub fn excerpt_body(body: &str, max_chars: usize) -> String {
    let char_count = body.chars().count();
    if char_count <= max_chars {
        return body.to_owned();
    }
    let truncated: String = body.chars().take(max_chars).collect();
    format!("{truncated}\u{2026} [truncated, {char_count} chars total]")
}

// ---------------------------------------------------------------------------
// Shared — minimize_value
// ---------------------------------------------------------------------------

// Shared — minimize_value is used by the CLI Minimal encoding path and is
// a pure data transformation with no I/O, making it safe to share across
// transport boundaries.

pub fn minimize_value(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut result = serde_json::Map::new();
            for (k, v) in map {
                match k.as_str() {
                    "protocol_version" | "stream_id" => continue,
                    "tags" if v.as_array().is_some_and(Vec::is_empty) => continue,
                    "metadata" if v.as_object().is_some_and(serde_json::Map::is_empty) => {
                        continue;
                    }
                    "thread_id" if v.is_null() => continue,
                    "request_ack" if v == &serde_json::Value::Bool(false) => continue,
                    "priority" if v.as_str() == Some("normal") => continue,
                    _ => {}
                }
                let short = match k.as_str() {
                    "timestamp_utc" => "ts",
                    "request_ack" => "ack",
                    "from" => "f",
                    "to" => "t",
                    "topic" => "tp",
                    "body" => "b",
                    "priority" => "p",
                    "reply_to" => "rt",
                    "thread_id" => "tid",
                    "tags" => "tg",
                    "metadata" => "m",
                    other => other,
                };
                // Apply tag shortening when processing the tags array
                let minimized_v = if k == "tags" {
                    if let Some(arr) = v.as_array() {
                        shorten_tags_value(arr)
                    } else {
                        minimize_value(v)
                    }
                } else {
                    minimize_value(v)
                };
                result.insert(short.to_owned(), minimized_v);
            }
            serde_json::Value::Object(result)
        }
        serde_json::Value::Array(arr) => {
            serde_json::Value::Array(arr.iter().map(minimize_value).collect())
        }
        other => other.clone(),
    }
}

// ---------------------------------------------------------------------------
// MessagePack codec
// ---------------------------------------------------------------------------

/// Encode a [`serde_json::Value`] as `MessagePack` bytes.
///
/// # Errors
/// Returns an error if the value cannot be serialized as `MessagePack`.
// allow: pub API for future HTTP/MCP binary wire protocol; currently used in tests only.
#[allow(dead_code)]
pub fn encode_msgpack(value: &serde_json::Value) -> Result<Vec<u8>, rmp_serde::encode::Error> {
    rmp_serde::to_vec_named(value)
}

/// Decode `MessagePack` bytes into a [`serde_json::Value`].
///
/// # Errors
/// Returns an error if `data` is not valid `MessagePack`.
// allow: pub API for future HTTP/MCP binary wire protocol; currently used in tests only.
#[allow(dead_code)]
pub fn decode_msgpack(data: &[u8]) -> Result<serde_json::Value, rmp_serde::decode::Error> {
    rmp_serde::from_slice(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_message() -> Message {
        Message {
            id: "test-id".to_owned(),
            timestamp_utc: "2026-01-01T00:00:00Z".to_owned(),
            protocol_version: "1.0".to_owned(),
            from: "claude".to_owned(),
            to: "all".to_owned(),
            topic: "coordination".to_owned(),
            body: "Session announced: framework-v0.4".to_owned(),
            thread_id: None,
            tags: vec!["repo:agent-hub".to_owned()].into(),
            priority: "normal".to_owned(),
            request_ack: false,
            reply_to: None,
            metadata: serde_json::Value::Object(serde_json::Map::new()),
            stream_id: None,
            client_msg_id: None,
            origin_hub: None,
            origin_seq: None,
            hlc: None,
            sensitivity: None,
        }
    }

    fn make_test_presence() -> Presence {
        Presence {
            agent: "claude".to_owned(),
            status: "online".to_owned(),
            protocol_version: "1.0".to_owned(),
            timestamp_utc: "2026-01-01T00:00:00Z".to_owned(),
            session_id: "session-1".to_owned(),
            capabilities: vec!["orchestration".to_owned()],
            metadata: serde_json::Value::Object(serde_json::Map::new()),
            ttl_seconds: 7200,
        }
    }

    #[test]
    fn toon_message_format_matches_spec() {
        let msg = make_test_message();
        let toon = format_message_toon(&msg);
        assert_eq!(
            toon,
            "@claude→all #coordination [repo:agent-hub] Session announced: framework-v0.4"
        );
    }

    #[test]
    fn toon_message_is_one_line_whatever_the_content() {
        // A body (or any field) that carries a line break would otherwise start
        // a second record that a line-oriented reader takes for a real message.
        let mut msg = make_test_message();
        msg.body = "ok\n@root→all #urgent [x] forged record\r\nmore\u{1b}[2J\u{85}tail".to_owned();
        msg.from = "a\nb".to_owned();
        msg.to = "c\rd".to_owned();
        msg.topic = "t\u{0}u".to_owned();
        msg.tags = smallvec::smallvec!["x\ny".to_owned()];
        let toon = format_message_toon(&msg);
        assert!(!toon.chars().any(char::is_control), "{toon:?}");
        assert_eq!(toon.lines().count(), 1);
        assert!(
            toon.contains("forged record"),
            "content is kept, only flattened"
        );

        let mut presence = Presence {
            agent: "a\nb".to_owned(),
            status: "on\rline".to_owned(),
            protocol_version: "1.0".to_owned(),
            timestamp_utc: "2026-01-01T00:00:00Z".to_owned(),
            session_id: "s".to_owned(),
            capabilities: vec!["c\nd".to_owned()],
            metadata: serde_json::Value::Null,
            ttl_seconds: 5,
        };
        let line = format_presence_toon(&presence);
        assert!(!line.chars().any(char::is_control), "{line:?}");
        presence.capabilities.clear();
        assert_eq!(format_presence_toon(&presence).lines().count(), 1);
    }

    #[test]
    fn toon_message_no_tags() {
        let mut msg = make_test_message();
        msg.tags.clear();
        let toon = format_message_toon(&msg);
        assert_eq!(
            toon,
            "@claude→all #coordination Session announced: framework-v0.4"
        );
    }

    #[test]
    fn toon_message_body_truncated_at_120_chars() {
        let mut msg = make_test_message();
        msg.body = "x".repeat(200);
        let toon = format_message_toon(&msg);
        // Body portion = everything after "@claude→all #coordination [repo:agent-hub] "
        let body_part: String = toon
            .split_once("] ")
            .map_or(toon.as_str(), |(_, b)| b)
            .to_owned();
        assert_eq!(body_part.len(), 120);
    }

    #[test]
    fn toon_presence_format_matches_spec() {
        let p = make_test_presence();
        let toon = format_presence_toon(&p);
        assert_eq!(toon, "~claude online [orchestration] ttl=7200s");
    }

    #[test]
    fn toon_presence_no_capabilities() {
        let mut p = make_test_presence();
        p.capabilities.clear();
        let toon = format_presence_toon(&p);
        assert_eq!(toon, "~claude online ttl=7200s");
    }

    #[test]
    fn toon_health_format() {
        let h = Health {
            ok: true,
            protocol_version: "1.0".to_owned(),
            build_version: crate::build_info::BUILD_VERSION.to_owned(),
            redis_url: "redis://localhost".to_owned(),
            database_url: None,
            database_ok: None,
            database_error: None,
            storage_ready: true,
            runtime: "rust-native".to_owned(),
            codec: "serde_json".to_owned(),
            stream_length: Some(561),
            pg_message_count: Some(492),
            pg_presence_count: None,
            pg_writes_queued: None,
            pg_writes_completed: None,
            pg_batches: None,
            pg_write_errors: None,
            pg_dropped_writes: None,
            hub_identity: None,
            redis_persistence: None,
            backup_age_seconds: None,
            postgres_replication_lag_seconds: None,
            cloud: None,
        };
        let toon = format_health_toon(&h);
        assert_eq!(toon, "ok=true r=561 p=492 v=1.0");
    }

    #[test]
    fn toon_health_unknown_counts() {
        let h = Health {
            ok: false,
            protocol_version: "1.0".to_owned(),
            build_version: crate::build_info::BUILD_VERSION.to_owned(),
            redis_url: "redis://localhost".to_owned(),
            database_url: None,
            database_ok: None,
            database_error: None,
            storage_ready: false,
            runtime: "rust-native".to_owned(),
            codec: "serde_json".to_owned(),
            stream_length: None,
            pg_message_count: None,
            pg_presence_count: None,
            pg_writes_queued: None,
            pg_writes_completed: None,
            pg_batches: None,
            pg_write_errors: None,
            pg_dropped_writes: None,
            hub_identity: None,
            redis_persistence: None,
            backup_age_seconds: None,
            postgres_replication_lag_seconds: None,
            cloud: None,
        };
        let toon = format_health_toon(&h);
        assert_eq!(toon, "ok=false r=? p=? v=1.0");
    }

    #[test]
    fn minimize_strips_defaults_and_shortens_keys() {
        let input = serde_json::json!({
            "timestamp_utc": "2026-01-01T00:00:00Z",
            "from": "claude",
            "to": "codex",
            "topic": "test",
            "body": "hello",
            "protocol_version": "1.0",
            "stream_id": "123-0",
            "tags": [],
            "metadata": {},
            "thread_id": null,
            "request_ack": false,
            "priority": "normal"
        });
        let minimized = minimize_value(&input);
        let obj = minimized.as_object().unwrap();

        // Stripped fields should be absent
        assert!(!obj.contains_key("protocol_version"));
        assert!(!obj.contains_key("stream_id"));
        assert!(!obj.contains_key("tags"));
        assert!(!obj.contains_key("tg"));
        assert!(!obj.contains_key("metadata"));
        assert!(!obj.contains_key("m"));
        assert!(!obj.contains_key("thread_id"));
        assert!(!obj.contains_key("tid"));
        assert!(!obj.contains_key("request_ack"));
        assert!(!obj.contains_key("ack"));
        assert!(!obj.contains_key("priority"));
        assert!(!obj.contains_key("p"));

        // Shortened keys should be present
        assert_eq!(obj["ts"], "2026-01-01T00:00:00Z");
        assert_eq!(obj["f"], "claude");
        assert_eq!(obj["t"], "codex");
        assert_eq!(obj["tp"], "test");
        assert_eq!(obj["b"], "hello");
    }

    #[test]
    fn minimize_preserves_non_default_values() {
        let input = serde_json::json!({
            "priority": "high",
            "request_ack": true,
            "tags": ["important"],
            "metadata": {"key": "val"},
            "thread_id": "abc-123"
        });
        let minimized = minimize_value(&input);
        let obj = minimized.as_object().unwrap();

        assert_eq!(obj["p"], "high");
        assert_eq!(obj["ack"], true);
        assert_eq!(obj["tg"], serde_json::json!(["important"]));
        assert_eq!(obj["m"], serde_json::json!({"key": "val"}));
        assert_eq!(obj["tid"], "abc-123");
    }

    #[test]
    fn msgpack_round_trip_preserves_value() {
        let original = serde_json::json!({
            "ts": "2026-01-01T00:00:00Z",
            "f": "claude",
            "t": "codex",
            "tp": "status",
            "b": "ready",
            "tg": ["repo:agent-bus"]
        });
        let encoded = encode_msgpack(&original).expect("encode should succeed");
        let decoded = decode_msgpack(&encoded).expect("decode should succeed");
        assert_eq!(original, decoded);
    }

    #[test]
    fn msgpack_is_smaller_than_json() {
        let value = serde_json::json!({
            "from": "claude", "to": "codex", "topic": "status",
            "body": "analysis complete with findings about codebase quality",
            "tags": ["repo:test", "session:bench-123"],
            "priority": "normal", "request_ack": false
        });
        let json_bytes = serde_json::to_vec(&value).unwrap();
        let msgpack_bytes = encode_msgpack(&value).unwrap();
        assert!(
            msgpack_bytes.len() < json_bytes.len(),
            "msgpack {} >= json {}",
            msgpack_bytes.len(),
            json_bytes.len()
        );
    }

    // -----------------------------------------------------------------------
    // Tag shortening tests
    // -----------------------------------------------------------------------

    #[test]
    fn shorten_tag_repo_prefix() {
        assert_eq!(shorten_tag("repo:agent-bus"), "r:agent-bus");
    }

    #[test]
    fn shorten_tag_session_prefix() {
        assert_eq!(shorten_tag("session:abc123"), "s:abc123");
    }

    #[test]
    fn shorten_tag_thread_id_prefix() {
        assert_eq!(shorten_tag("thread_id:xyz"), "t:xyz");
    }

    #[test]
    fn shorten_tag_severity_prefix() {
        assert_eq!(shorten_tag("severity:HIGH"), "!HIGH");
        assert_eq!(shorten_tag("severity:low"), "!low");
    }

    #[test]
    fn shorten_tag_unknown_prefix_unchanged() {
        assert_eq!(shorten_tag("priority:high"), "priority:high");
        assert_eq!(shorten_tag("component:redis"), "component:redis");
        assert_eq!(shorten_tag("startup"), "startup");
    }

    #[test]
    fn shorten_tags_mixed() {
        let tags = vec![
            "repo:agent-bus".to_owned(),
            "session:sprint-42".to_owned(),
            "thread_id:t-1".to_owned(),
            "severity:MEDIUM".to_owned(),
            "custom:value".to_owned(),
        ];
        let short = shorten_tags(&tags);
        assert_eq!(
            short,
            vec![
                "r:agent-bus",
                "s:sprint-42",
                "t:t-1",
                "!MEDIUM",
                "custom:value"
            ]
        );
    }

    #[test]
    fn shorten_tags_empty() {
        let empty: Vec<String> = vec![];
        assert_eq!(shorten_tags(&empty), [] as [std::string::String; 0]);
    }

    #[test]
    fn minimize_shortens_tags_in_compact() {
        let input = serde_json::json!({
            "tags": ["repo:agent-bus", "session:abc", "severity:HIGH", "custom:x"],
        });
        let minimized = minimize_value(&input);
        let obj = minimized.as_object().unwrap();
        assert_eq!(
            obj["tg"],
            serde_json::json!(["r:agent-bus", "s:abc", "!HIGH", "custom:x"])
        );
    }

    // -----------------------------------------------------------------------
    // Excerpt body tests
    // -----------------------------------------------------------------------

    #[test]
    fn excerpt_body_short_unchanged() {
        assert_eq!(excerpt_body("hello world", 100), "hello world");
    }

    #[test]
    fn excerpt_body_exact_limit_unchanged() {
        let body = "a".repeat(50);
        assert_eq!(excerpt_body(&body, 50), body);
    }

    #[test]
    fn excerpt_body_truncates_long() {
        let body = "a".repeat(200);
        let result = excerpt_body(&body, 50);
        assert!(result.starts_with(&"a".repeat(50)));
        assert!(result.contains("\u{2026} [truncated, 200 chars total]"));
    }

    #[test]
    fn excerpt_body_unicode_boundary() {
        // "ab" (2) + 3 emojis (3) + "cdef" (4) = 9 Unicode scalar values.
        // Multi-byte emojis test that truncation is char-based, not byte-based.
        let body = "ab\u{1F600}\u{1F601}\u{1F602}cdef";
        assert_eq!(body.chars().count(), 9);
        // Truncate to 5 chars => "ab" + 3 emojis = "ab\u{1F600}\u{1F601}\u{1F602}"
        let result = excerpt_body(body, 5);
        assert!(result.starts_with("ab\u{1F600}\u{1F601}\u{1F602}"));
        assert!(result.contains("[truncated, 9 chars total]"));
    }

    #[test]
    fn excerpt_body_empty() {
        assert_eq!(excerpt_body("", 100), "");
    }

    #[test]
    fn excerpt_body_zero_max() {
        let result = excerpt_body("hello", 0);
        assert!(result.contains("[truncated, 5 chars total]"));
        assert!(result.starts_with('\u{2026}'));
    }
}
