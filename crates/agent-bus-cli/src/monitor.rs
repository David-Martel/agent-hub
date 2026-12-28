//! Real-time session monitoring for active agent orchestration.
//!
//! Renders a continuously-refreshing terminal dashboard that shows:
//! - Per-agent message counts and completion state
//! - Aggregate finding severity counts (CRITICAL/HIGH/MEDIUM/LOW)
//!
//! # Example
//!
//! ```ignore
//! // Illustrative: these are crate-private items of this binary crate.
//! let settings = Settings::from_env();
//! monitor_session(&settings, Some("session:framework-upgrade"), 5).unwrap();
//! ```

use std::collections::HashMap;

use anyhow::Result;

use crate::models::Message;
use crate::redis_bus::bus_list_messages;
use crate::settings::Settings;

// ---------------------------------------------------------------------------
// Severity counters
// ---------------------------------------------------------------------------

/// Aggregated finding severity counts extracted from message bodies.
#[derive(Debug, Default, Clone, Copy)]
struct Severities {
    critical: u32,
    high: u32,
    medium: u32,
    low: u32,
}

impl Severities {
    /// Scan a message body for severity keywords and increment the matching counter.
    fn tally(&mut self, body: &str) {
        if body.contains("CRITICAL") {
            self.critical += 1;
        }
        if body.contains("HIGH") {
            self.high += 1;
        }
        if body.contains("MEDIUM") {
            self.medium += 1;
        }
        if body.contains("LOW") {
            self.low += 1;
        }
    }
}

// ---------------------------------------------------------------------------
// Per-agent summary
// ---------------------------------------------------------------------------

/// Message count and completion flag for a single agent.
#[derive(Debug, Default, Clone, Copy)]
struct AgentSummary {
    msg_count: usize,
    complete: bool,
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Monitor active agents and their findings in real-time.
///
/// Clears the terminal, fetches the 30-most-recent bus messages, filters by
/// `session_tag` if provided, and renders a compact dashboard.  Repeats every
/// `refresh_seconds`.  Runs until interrupted (Ctrl-C).
///
/// # Errors
///
/// A failed hub read ends the monitor instead of displaying local traffic.
/// Local Redis reads retain the existing retry behavior.
pub(crate) fn monitor_session(
    settings: &Settings,
    session_tag: Option<&str>,
    refresh_seconds: u64,
) -> Result<()> {
    #[cfg(feature = "server-mode")]
    if crate::server_mode::use_server_mode(settings) {
        return monitor_hub(settings, session_tag, refresh_seconds);
    }
    loop {
        // Clear screen (ANSI — works on Windows Terminal / VT100).
        print!("\x1B[2J\x1B[1;1H");

        // Fetch recent messages — ignore transient errors after the first iteration.
        let msgs = match bus_list_messages(settings, None, None, 30, 500, true) {
            Ok(m) => m,
            Err(err) => {
                eprintln!("[monitor] Redis read error: {err}");
                std::thread::sleep(std::time::Duration::from_secs(refresh_seconds));
                continue;
            }
        };

        let channels = crate::channels::channel_summary(settings).ok();
        show_snapshot(&msgs, session_tag, channels.as_ref());
        std::thread::sleep(std::time::Duration::from_secs(refresh_seconds));
    }
}

/// Resolve once per refresh so both panels always describe the same hub.
#[cfg(feature = "server-mode")]
fn monitor_hub(settings: &Settings, session_tag: Option<&str>, refresh_seconds: u64) -> Result<()> {
    use crate::server_mode::{http_get, resolve_hub_url};

    loop {
        let base = resolve_hub_url(settings, "monitor")?;
        let mut url = reqwest::Url::parse(&format!("{base}/messages?since=30&limit=500"))?;
        if let Some(tag) = session_tag {
            url.query_pairs_mut().append_pair("tag", tag);
        }
        let value = http_get(url.as_str())?;
        let msgs: Vec<Message> = serde_json::from_value(value)
            .map_err(|_payload| anyhow::anyhow!("monitor expected a message list"))?;
        // Older hubs may lack the optional channel summary.
        let channels = http_get(&format!("{base}/channels/summary"))
            .ok()
            .and_then(|value| serde_json::from_value(value).ok());
        print!("\x1B[2J\x1B[1;1H");
        show_snapshot(&msgs, session_tag, channels.as_ref());
        std::thread::sleep(std::time::Duration::from_secs(refresh_seconds.max(1)));
    }
}

fn show_snapshot(
    msgs: &[Message],
    session_tag: Option<&str>,
    channels: Option<&crate::channels::ChannelSummary>,
) {
    // Filter by session tag if provided.
    let filtered: Vec<&Message> = if let Some(tag) = session_tag {
        msgs.iter()
            .filter(|m| m.tags.iter().any(|t| t == tag))
            .collect()
    } else {
        msgs.iter().collect()
    };

    // Aggregate per-agent summaries and global severity counts.
    let mut agents: HashMap<&str, AgentSummary> = HashMap::new();
    let mut sev = Severities::default();

    for m in &filtered {
        let entry = agents.entry(m.from.as_str()).or_default();
        entry.msg_count += 1;
        if m.body.to_uppercase().contains("COMPLETE") {
            entry.complete = true;
        }
        sev.tally(&m.body);
    }

    render_dashboard(filtered.len(), &agents, sev, channels);
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

/// Width of the dashboard box (inner content, excluding border chars).
const BOX_WIDTH: usize = 47;

fn render_dashboard(
    total: usize,
    agents: &HashMap<&str, AgentSummary>,
    sev: Severities,
    channels: Option<&crate::channels::ChannelSummary>,
) {
    let header = format!(" Agent Hub Monitor | {total} messages ");
    println!("{}", box_top());
    println!("{}", box_row(&header));
    println!("{}", box_divider());

    // Sort agents alphabetically for a stable display order.
    let mut sorted: Vec<(&str, AgentSummary)> = agents.iter().map(|(k, v)| (*k, *v)).collect();
    sorted.sort_by_key(|(k, _)| *k);

    for (agent, summary) in &sorted {
        let status = if summary.complete { "+" } else { "~" };
        let row = format!(" {status} {agent:25} {:3} msgs", summary.msg_count);
        println!("{}", box_row(&row));
    }

    println!("{}", box_divider());
    let sev_row = format!(
        " C={} H={} M={} L={}",
        sev.critical, sev.high, sev.medium, sev.low
    );
    println!("{}", box_row(&sev_row));

    // --- Channel summary section ---
    if let Some(ch) = channels {
        println!("{}", box_divider());
        let ch_row = format!(
            " Channels: direct={} groups={} claims={}",
            ch.direct_channel_count,
            ch.groups.len(),
            ch.claims.len(),
        );
        println!("{}", box_row(&ch_row));
        if ch.contested_count > 0 {
            let contested_row = format!(" CONTESTED CLAIMS: {}", ch.contested_count);
            println!("{}", box_row(&contested_row));
        }
        for group in &ch.groups {
            let group_row = format!(
                "  grp:{:20} {:3} msgs {:2} members",
                group.name,
                group.message_count,
                group.members.len()
            );
            println!("{}", box_row(&group_row));
        }
    }
    // --------------------------------

    println!("{}", box_bottom());
}

fn box_top() -> String {
    format!("+-{}-+", "-".repeat(BOX_WIDTH))
}

fn box_bottom() -> String {
    format!("+-{}-+", "-".repeat(BOX_WIDTH))
}

fn box_divider() -> String {
    format!("+-{}-+", "-".repeat(BOX_WIDTH))
}

fn box_row(content: &str) -> String {
    // Agent and group names can come from the hub. Never split a UTF-8
    // sequence or let a control character change the terminal layout.
    let text: String = content
        .chars()
        .take(BOX_WIDTH)
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .collect();
    format!("| {text:<BOX_WIDTH$} |")
}

// ---------------------------------------------------------------------------
// Unit tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn severities_tally_increments_correct_counters() {
        let mut sev = Severities::default();
        sev.tally("CRITICAL issue found");
        sev.tally("HIGH severity");
        sev.tally("HIGH again");
        sev.tally("MEDIUM warning");
        sev.tally("LOW note");
        sev.tally("LOW note 2");
        assert_eq!(sev.critical, 1);
        assert_eq!(sev.high, 2);
        assert_eq!(sev.medium, 1);
        assert_eq!(sev.low, 2);
    }

    #[test]
    fn severities_tally_ignores_unrelated_body() {
        let mut sev = Severities::default();
        sev.tally("everything looks fine");
        assert_eq!(sev.critical, 0);
        assert_eq!(sev.high, 0);
        assert_eq!(sev.medium, 0);
        assert_eq!(sev.low, 0);
    }

    #[test]
    fn box_row_pads_short_content_to_box_width() {
        let row = box_row("hi");
        // | + space + BOX_WIDTH chars + space + |
        assert_eq!(row.len(), BOX_WIDTH + 4);
    }

    #[test]
    fn box_row_truncates_long_content_to_box_width() {
        let long = "x".repeat(BOX_WIDTH + 20);
        let row = box_row(&long);
        assert_eq!(row.len(), BOX_WIDTH + 4);
    }

    #[test]
    fn box_top_bottom_divider_have_consistent_width() {
        let top = box_top();
        let bottom = box_bottom();
        let div = box_divider();
        assert_eq!(top.len(), bottom.len());
        assert_eq!(top.len(), div.len());
    }

    #[test]
    fn agent_summary_complete_flag_set_on_complete_keyword() {
        let mut summary = AgentSummary::default();
        summary.msg_count += 1;
        // Simulate the check in monitor_session
        if "task is COMPLETE now".to_uppercase().contains("COMPLETE") {
            summary.complete = true;
        }
        assert!(summary.complete);
    }

    #[test]
    fn render_dashboard_does_not_panic_with_empty_agents() {
        let agents = HashMap::new();
        let sev = Severities::default();
        // Should complete without panic.
        render_dashboard(0, &agents, sev, None);
    }

    #[test]
    fn render_dashboard_does_not_panic_with_channel_summary() {
        use crate::channels::{ChannelSummary, GroupInfo};
        let agents = HashMap::new();
        let sev = Severities::default();
        let summary = ChannelSummary {
            direct_channel_count: 2,
            groups: vec![GroupInfo {
                name: "test-group".to_owned(),
                members: vec!["claude".to_owned()],
                created_at: "2026-01-01T00:00:00.000000Z".to_owned(),
                created_by: "claude".to_owned(),
                message_count: 5,
            }],
            claims: vec![],
            contested_count: 0,
        };
        // Should complete without panic.
        render_dashboard(0, &agents, sev, Some(&summary));
    }
}
