//! Repository guard: `agent-bus-core` sources must not carry real fleet
//! network values.
//!
//! Why this exists: owner policy (2026-12-10) says real host IPs and MACs
//! never live in a repository. Hub candidates and `network_locations` come
//! from `~/.config/agent-bus/config.json` and the environment; a literal
//! address in a source file is either a leaked real value or a fixture that
//! should use a documentation range. This test fails on any such literal so a
//! leak cannot return unnoticed. The audit that motivated it found 26 hits in
//! doc comments and test fixtures, none in executable defaults.
//!
//! What is allowed, and why:
//! - loopback (`127.0.0.0/8`) and `0.0.0.0`: never identify a fleet host;
//! - the RFC 5737 documentation ranges `192.0.2.0/24`, `198.51.100.0/24`
//!   and `203.0.113.0/24`;
//! - the RFC 6598 constant `100.64.0.0/10`, which classifies tailnet routes
//!   (the bare network address is allowed only when followed by `/10`);
//! - MACs in the RFC 7042 documentation block `00:00:5E:00:53:xx`;
//! - the exact `(file, literal)` pairs in `tests/support/ipv4_allowlist.txt`,
//!   each with a written reason. Those are range-boundary values the
//!   private-versus-public host classifier must be tested against. An
//!   allowlist entry that no longer matches anything is itself a failure, so
//!   the list cannot grow stale.
//!
//! Failure output names `path:line` only. It never echoes the literal, so a
//! failing run on a branch with a real value does not copy that value into CI
//! logs.
//!
//! The positive controls at the bottom prove the scanner can fail: a check
//! that cannot fail is not a check. They build their offending literals from
//! parts at runtime because this file is scanned like every other source.

use std::collections::BTreeSet;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

const ALLOWLIST: &str = include_str!("support/ipv4_allowlist.txt");

/// One allowlisted `(file, literal)` pair and its stated reason.
#[derive(Debug, Clone, PartialEq, Eq)]
struct AllowEntry {
    file: String,
    literal: Ipv4Addr,
    reason: String,
}

/// Parse `file<TAB>literal<TAB>reason` lines; `#` starts a comment.
fn parse_allowlist(text: &str) -> Vec<AllowEntry> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            let mut fields = line.splitn(3, '\t');
            let file = fields.next().expect("allowlist file field");
            let literal = fields
                .next()
                .expect("allowlist literal field")
                .parse()
                .expect("allowlist literal must be an IPv4 address");
            let reason = fields.next().unwrap_or_default().trim();
            assert!(
                !reason.is_empty(),
                "allowlist entry for {file} needs a reason"
            );
            AllowEntry {
                file: file.to_owned(),
                literal,
                reason: reason.to_owned(),
            }
        })
        .collect()
}

/// `true` for the always-allowed addresses (loopback, unspecified, RFC 5737).
fn is_documentation_or_loopback(address: Ipv4Addr) -> bool {
    let [a, b, c, _] = address.octets();
    address.is_loopback()
        || address.is_unspecified()
        || (a, b, c) == (192, 0, 2)
        || (a, b, c) == (198, 51, 100)
        || (a, b, c) == (203, 0, 113)
}

/// One IPv4 literal found in a line: the parsed address and whether the
/// literal is immediately followed by `/10` (the CGNAT constant form).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Found {
    address: Ipv4Addr,
    slash_ten: bool,
}

/// Find dotted-quad IPv4 literals in `line`.
///
/// A literal is a maximal run of digits and dots with exactly four parts
/// that parses as an address. Longer runs (version strings such as `1.2.3.4.5`)
/// and runs glued to a preceding letter (`v1.2.3.4`) are ignored.
fn ipv4_literals(line: &str) -> Vec<Found> {
    let bytes = line.as_bytes();
    let mut found = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if !bytes[index].is_ascii_digit() {
            index += 1;
            continue;
        }
        let start = index;
        while index < bytes.len() && (bytes[index].is_ascii_digit() || bytes[index] == b'.') {
            index += 1;
        }
        let run = line[start..index].trim_end_matches('.');
        let glued_to_letter = start > 0 && bytes[start - 1].is_ascii_alphabetic();
        if glued_to_letter || run.split('.').count() != 4 {
            continue;
        }
        if let Ok(address) = run.parse::<Ipv4Addr>() {
            let end = start + run.len();
            found.push(Found {
                address,
                slash_ten: line[end..].starts_with("/10"),
            });
        }
    }
    found
}

/// Find colon-separated MAC literals (six hex pairs) in `line`.
fn mac_literals(line: &str) -> Vec<String> {
    let bytes = line.as_bytes();
    let mut found = Vec::new();
    let mut start = 0;
    while start + 17 <= bytes.len() {
        let window = &bytes[start..start + 17];
        let shaped = window.iter().enumerate().all(|(position, byte)| {
            if position % 3 == 2 {
                *byte == b':'
            } else {
                byte.is_ascii_hexdigit()
            }
        });
        let before_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let after_ok = start + 17 == bytes.len() || !bytes[start + 17].is_ascii_alphanumeric();
        if shaped && before_ok && after_ok {
            found.push(line[start..start + 17].to_owned());
            start += 17;
        } else {
            start += 1;
        }
    }
    found
}

/// `true` for a MAC in the RFC 7042 documentation block `00:00:5E:00:53:xx`.
fn is_documentation_mac(mac: &str) -> bool {
    mac.len() == 17 && mac[..14].eq_ignore_ascii_case("00:00:5E:00:53")
}

/// One violation: where it is and what kind. The literal is never stored.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Violation {
    file: String,
    line: usize,
    kind: &'static str,
}

/// Scan `text` as the file `file`, returning violations and the allowlist
/// entries that were exercised (by index).
fn scan_text(
    file: &str,
    text: &str,
    allowlist: &[AllowEntry],
    used: &mut BTreeSet<usize>,
) -> Vec<Violation> {
    let mut violations = Vec::new();
    for (zero_based, line) in text.lines().enumerate() {
        let line_number = zero_based + 1;
        for literal in ipv4_literals(line) {
            if is_documentation_or_loopback(literal.address) {
                continue;
            }
            if literal.address == Ipv4Addr::new(100, 64, 0, 0) && literal.slash_ten {
                continue;
            }
            if let Some(position) = allowlist
                .iter()
                .position(|entry| entry.file == file && entry.literal == literal.address)
            {
                used.insert(position);
                continue;
            }
            violations.push(Violation {
                file: file.to_owned(),
                line: line_number,
                kind: "IPv4 literal outside the documentation ranges",
            });
        }
        for mac in mac_literals(line) {
            if !is_documentation_mac(&mac) {
                violations.push(Violation {
                    file: file.to_owned(),
                    line: line_number,
                    kind: "MAC literal outside the RFC 7042 documentation block",
                });
            }
        }
    }
    violations
}

/// Every `.rs` file under the crate directory, skipping build output.
fn rust_sources(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let entries = std::fs::read_dir(&directory).expect("readable crate directory");
        for entry in entries {
            let path = entry.expect("directory entry").path();
            if path.is_dir() {
                if path.file_name().is_some_and(|name| name != "target") {
                    pending.push(path);
                }
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

fn relative_slashed(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .expect("path under crate root")
        .to_string_lossy()
        .replace('\\', "/")
}

/// Why: the audit found real fleet values in source fixtures and doc comments.
/// Detects: any IPv4 or MAC literal that is not a documentation value, an
/// explicit allowlist entry, or the CGNAT constant, anywhere in the crate.
#[test]
fn agent_bus_core_sources_hold_no_real_addresses() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let allowlist = parse_allowlist(ALLOWLIST);
    let mut used = BTreeSet::new();
    let mut violations = Vec::new();
    let sources = rust_sources(&root);
    assert!(
        sources.len() > 20,
        "scanner found only {} sources; the walk is broken",
        sources.len()
    );
    for path in &sources {
        let text = std::fs::read_to_string(path).expect("UTF-8 source");
        violations.extend(scan_text(
            &relative_slashed(&root, path),
            &text,
            &allowlist,
            &mut used,
        ));
    }
    let report: Vec<String> = violations
        .iter()
        .map(|violation| format!("{}:{}: {}", violation.file, violation.line, violation.kind))
        .collect();
    assert!(
        report.is_empty(),
        "real-looking addresses in tracked sources (use RFC 5737 / RFC 3849 / RFC 7042 values, \
         or read them from config):\n{}",
        report.join("\n")
    );
    let stale: Vec<String> = allowlist
        .iter()
        .enumerate()
        .filter(|(position, _)| !used.contains(position))
        .map(|(_, entry)| format!("{} {} ({})", entry.file, entry.literal, entry.reason))
        .collect();
    assert!(
        stale.is_empty(),
        "allowlist entries no longer match any source line; delete them:\n{}",
        stale.join("\n")
    );
}

/// Why: every allowlisted file must exist, or a rename silently disables its
/// entries. Detects: an allowlist path that points nowhere.
#[test]
fn allowlist_paths_exist() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    for entry in parse_allowlist(ALLOWLIST) {
        assert!(
            root.join(&entry.file).is_file(),
            "allowlist names a missing file: {}",
            entry.file
        );
    }
}

#[cfg(test)]
mod controls {
    use super::*;

    /// Build `a.b.c.d` at runtime so this file holds no literal of its own.
    fn dotted(a: u8, b: u8, c: u8, d: u8) -> String {
        format!("{a}.{b}.{c}.{d}")
    }

    fn scan(text: &str, allowlist: &[AllowEntry]) -> (Vec<Violation>, BTreeSet<usize>) {
        let mut used = BTreeSet::new();
        let violations = scan_text("src/example.rs", text, allowlist, &mut used);
        (violations, used)
    }

    /// Positive control: a private LAN address must be reported, with its line.
    #[test]
    fn flags_a_private_lan_address() {
        let text = format!(
            "let ok = 1;\nlet hub = \"http://{}:8400\";\n",
            dotted(10, 0, 0, 7)
        );
        let (violations, _) = scan(&text, &[]);
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].line, 2);
    }

    /// Positive control: public and tailnet-range addresses are reported too.
    #[test]
    fn flags_public_and_tailnet_addresses() {
        for address in [
            dotted(8, 8, 8, 8),
            dotted(100, 100, 1, 1),
            dotted(100, 64, 0, 0),
        ] {
            let (violations, _) = scan(&format!("\"{address}\""), &[]);
            assert_eq!(violations.len(), 1, "{address}");
        }
    }

    /// Negative control: documentation, loopback and unspecified pass.
    #[test]
    fn accepts_documentation_loopback_and_unspecified() {
        for address in [
            dotted(192, 0, 2, 1),
            dotted(198, 51, 100, 254),
            dotted(203, 0, 113, 8),
            dotted(127, 0, 0, 1),
            dotted(127, 9, 9, 9),
            dotted(0, 0, 0, 0),
        ] {
            let (violations, _) = scan(&format!("http://{address}:1"), &[]);
            assert!(violations.is_empty(), "{address}");
        }
    }

    /// The CGNAT constant passes only in its `/10` form.
    #[test]
    fn accepts_the_cgnat_constant_only_as_a_slash_ten() {
        let constant = format!("Cidr::parse(\"{}/10\")", dotted(100, 64, 0, 0));
        assert_eq!(scan(&constant, &[]).0.len(), 0);
        let wrong_prefix = format!("Cidr::parse(\"{}/16\")", dotted(100, 64, 0, 0));
        assert_eq!(scan(&wrong_prefix, &[]).0.len(), 1);
    }

    /// An address inside an IPv4-mapped IPv6 literal is still found.
    #[test]
    fn finds_ipv4_mapped_ipv6_literals() {
        let text = format!("\"::ffff:{}\"", dotted(10, 1, 2, 3));
        assert_eq!(scan(&text, &[]).0.len(), 1);
    }

    /// Version strings and longer dotted runs are not addresses.
    #[test]
    fn ignores_versions_and_longer_dotted_runs() {
        for text in ["version = \"1.2.3\"", "v1.2.3.4", "1.2.3.4.5", "ratio 1.5"] {
            assert!(scan(text, &[]).0.is_empty(), "{text}");
        }
    }

    /// An allowlisted `(file, literal)` pair passes and is reported as used;
    /// the same literal in another file does not pass.
    #[test]
    fn allowlist_is_scoped_to_file_and_literal() {
        let literal = Ipv4Addr::new(172, 16, 0, 1);
        let allowlist = vec![AllowEntry {
            file: "src/example.rs".to_owned(),
            literal,
            reason: "range boundary".to_owned(),
        }];
        let text = format!("\"{literal}\"");
        let (violations, used) = scan(&text, &allowlist);
        assert_eq!(violations.len(), 0);
        assert_eq!(used.len(), 1);
        let mut other_used = BTreeSet::new();
        let elsewhere = scan_text("src/other.rs", &text, &allowlist, &mut other_used);
        assert_eq!(elsewhere.len(), 1);
        assert!(other_used.is_empty());
        let other_literal = format!("\"{}\"", dotted(172, 16, 0, 2));
        assert_eq!(scan(&other_literal, &allowlist).0.len(), 1);
    }

    /// Violation reports never carry the literal itself.
    #[test]
    fn violations_do_not_store_the_literal() {
        let address = dotted(10, 20, 30, 40);
        let (violations, _) = scan(&format!("\"{address}\""), &[]);
        assert!(!format!("{violations:?}").contains(&address));
    }

    /// MACs: the RFC 7042 block passes, others are reported.
    #[test]
    fn macs_must_be_in_the_documentation_block() {
        assert_eq!(scan("00:00:5E:00:53:af", &[]).0.len(), 0);
        assert_eq!(scan("00:00:5e:00:53:01", &[]).0.len(), 0);
        let real_looking = ["a4", "bb", "6d", "12", "34", "56"].join(":");
        let (violations, _) = scan(&real_looking, &[]);
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].kind.split(' ').next(), Some("MAC"));
    }

    /// The shipped allowlist parses, and every entry carries a reason.
    #[test]
    fn shipped_allowlist_parses_with_reasons() {
        for entry in parse_allowlist(ALLOWLIST) {
            assert_ne!(entry.reason.len(), 0);
            assert!(
                !is_documentation_or_loopback(entry.literal),
                "{}",
                entry.file
            );
        }
    }
}
