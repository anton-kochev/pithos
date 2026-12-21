//! Shared egress allowlist policy and bounded per-run denial log.
//! Used by both the standalone egress `CONNECT` proxy and `llm_broker`'s
//! blind-tunnel branch so both enforce the exact same rules.

use crate::config::DomainPattern;
use std::{
    collections::BTreeMap,
    fs::File,
    io::Write,
    net::IpAddr,
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_DENIED_HOSTS: usize = 256;
const MAX_LOG_BYTES: usize = 1024 * 1024;
const MAX_TARGET_LOG_LEN: usize = 255;

/// GitHub broker's intercepted, token-injecting hosts. Force-blocked on the
/// egress path when the GitHub broker is active so `github.com` /
/// `api.github.com` never get a second, unpoliced path.
const GITHUB_BROKER_INTERCEPTED: [&str; 2] = ["github.com", "api.github.com"];

struct DeniedLog {
    counts: BTreeMap<String, usize>,
    overflow: usize,
    file: Option<File>,
    bytes_written: usize,
}

impl DeniedLog {
    fn new(file: Option<File>) -> Self {
        Self {
            counts: BTreeMap::new(),
            overflow: 0,
            file,
            bytes_written: 0,
        }
    }

    fn record(&mut self, target: &str, reason: &str) {
        let safe = sanitize_target(target);
        if let Some(count) = self.counts.get_mut(&safe) {
            *count = count.saturating_add(1);
        } else if self.counts.len() < MAX_DENIED_HOSTS {
            self.counts.insert(safe.clone(), 1);
        } else {
            self.overflow = self.overflow.saturating_add(1);
        }
        if let Some(file) = self.file.as_mut() {
            if self.bytes_written < MAX_LOG_BYTES {
                let line = format!("{} DENIED {safe} ({reason})\n", utc_timestamp());
                if self.bytes_written + line.len() <= MAX_LOG_BYTES
                    && file.write_all(line.as_bytes()).is_ok()
                {
                    let _ = file.flush();
                    self.bytes_written += line.len();
                }
            }
        }
    }

    fn summary_lines(&self) -> Vec<String> {
        if self.counts.is_empty() && self.overflow == 0 {
            return Vec::new();
        }
        let noun = if self.counts.len() == 1 && self.overflow == 0 {
            "host"
        } else {
            "hosts"
        };
        let mut lines = vec![format!(
            "blocked {} {noun} during this run:",
            self.counts.len()
        )];
        for (host, count) in &self.counts {
            lines.push(format!("  {host} ({count}x)"));
        }
        if self.overflow > 0 {
            lines.push(format!(
                "  ... and {} more denied requests (unique-host cap reached)",
                self.overflow
            ));
        }
        lines.push("add needed domains to egress.allow in .pithos".into());
        lines
    }
}

/// Evaluates `CONNECT` targets against the run's domain allowlist and records
/// denials to both an in-memory summary and an optional host-only log file.
pub(crate) struct EgressPolicy {
    allowed: Vec<DomainPattern>,
    github_broker_active: bool,
    denied: Mutex<DeniedLog>,
}

impl EgressPolicy {
    pub(crate) fn new(
        allowed: Vec<DomainPattern>,
        github_broker_active: bool,
        log_file: Option<File>,
    ) -> Self {
        Self {
            allowed,
            github_broker_active,
            denied: Mutex::new(DeniedLog::new(log_file)),
        }
    }

    /// Validate a lowercased `CONNECT` target (`host:port`). Returns the bare
    /// allowed hostname on success, or an actionable `403` plain-text body on
    /// denial (also recording the denial).
    pub(crate) fn check_connect(&self, target: &str) -> Result<String, String> {
        let Some((raw_host, "443")) = target.rsplit_once(':') else {
            self.record_denial(target, "port != 443");
            return Err(format!(
                "pithos egress: blocked {} (only port 443 is allowed through the egress proxy).\n",
                sanitize_target(target)
            ));
        };
        let bare = raw_host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(raw_host);
        let host = bare.strip_suffix('.').unwrap_or(bare);
        if host.is_empty()
            || raw_host.starts_with('[')
            || host.parse::<IpAddr>().is_ok()
            || !host.is_ascii()
        {
            self.record_denial(bare, "raw IP or invalid host");
            return Err(format!(
                "pithos egress: blocked {} (raw IP destinations are not allowed; use a hostname in egress.allow).\n",
                sanitize_target(bare)
            ));
        }
        if self.github_broker_active && GITHUB_BROKER_INTERCEPTED.contains(&host) {
            self.record_denial(host, "handled by GitHub broker");
            return Err(format!(
                "pithos egress: blocked {host} (handled by the GitHub broker; use git or gh instead of direct HTTPS).\n"
            ));
        }
        if self.allowed.iter().any(|pattern| pattern.matches(host)) {
            return Ok(host.to_owned());
        }
        self.record_denial(host, "not in egress.allow");
        Err(format!(
            "pithos egress: blocked {host} (not in egress.allow). Add \"{host}\" to egress.allow in .pithos to permit it.\n"
        ))
    }

    pub(crate) fn record_denial(&self, target: &str, reason: &str) {
        if let Ok(mut log) = self.denied.lock() {
            log.record(target, reason);
        }
    }

    #[allow(dead_code)] // Wired into run exit summary in commit 4.
    pub(crate) fn summary_lines(&self) -> Vec<String> {
        self.denied
            .lock()
            .map(|log| log.summary_lines())
            .unwrap_or_default()
    }
}

fn sanitize_target(target: &str) -> String {
    target
        .chars()
        .filter(|c| c.is_ascii_graphic())
        .take(MAX_TARGET_LOG_LEN)
        .collect()
}

fn utc_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs()) as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    // Howard Hinnant's civil-from-days algorithm (UTC, Gregorian).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn patterns(items: &[&str]) -> Vec<DomainPattern> {
        items
            .iter()
            .map(|s| DomainPattern::parse(s).unwrap())
            .collect()
    }

    #[test]
    fn allowlist_matches_exact_and_wildcards_and_refuses_ips_and_non_443() {
        let policy = EgressPolicy::new(patterns(&["docs.rs", "*.example.com"]), false, None);
        assert_eq!(policy.check_connect("docs.rs:443").unwrap(), "docs.rs");
        assert_eq!(
            policy.check_connect("sub.example.com:443").unwrap(),
            "sub.example.com"
        );
        assert!(policy.check_connect("example.com:443").is_err());
        assert!(
            policy
                .check_connect("docs.rs:80")
                .unwrap_err()
                .contains("only port 443")
        );
        assert!(
            policy
                .check_connect("1.1.1.1:443")
                .unwrap_err()
                .contains("raw IP")
        );
        assert!(
            policy
                .check_connect("[2606:4700::1111]:443")
                .unwrap_err()
                .contains("raw IP")
        );
        let denied_msg = policy.check_connect("evil.org:443").unwrap_err();
        assert!(denied_msg.contains("evil.org"), "{denied_msg}");
        assert!(denied_msg.contains("egress.allow"), "{denied_msg}");
    }

    #[test]
    fn github_broker_force_blocks_only_intercepted_hosts() {
        let policy = EgressPolicy::new(
            patterns(&[
                "github.com",
                "*.github.com",
                "objects.githubusercontent.com",
            ]),
            true,
            None,
        );
        for blocked in ["github.com:443", "api.github.com:443"] {
            let err = policy.check_connect(blocked).unwrap_err();
            assert!(err.contains("GitHub broker"), "{blocked}: {err}");
        }
        // Token-free download hosts follow the normal allowlist.
        assert_eq!(
            policy.check_connect("codeload.github.com:443").unwrap(),
            "codeload.github.com"
        );
        assert_eq!(
            policy
                .check_connect("objects.githubusercontent.com:443")
                .unwrap(),
            "objects.githubusercontent.com"
        );
    }

    #[test]
    fn denied_log_writes_live_file_deduplicates_and_caps_entries() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("egress-denied.log");
        let file = File::create(&path).unwrap();
        let policy = EgressPolicy::new(vec![], false, Some(file));

        let _ = policy.check_connect("bad.example:443");
        let _ = policy.check_connect("bad.example:443");
        let _ = policy.check_connect("other.example:80");

        let logged = fs::read_to_string(&path).unwrap();
        assert_eq!(logged.lines().count(), 3, "{logged}");
        assert!(logged.contains("DENIED bad.example (not in egress.allow)"));
        assert!(logged.contains("DENIED other.example:80 (port != 443)"));

        let summary = policy.summary_lines().join("\n");
        assert!(summary.contains("blocked 2 hosts"), "{summary}");
        assert!(summary.contains("bad.example (2x)"), "{summary}");
        assert!(summary.contains("other.example:80 (1x)"), "{summary}");

        for i in 0..(MAX_DENIED_HOSTS + 10) {
            let _ = policy.check_connect(&format!("h{i}.evil.test:443"));
        }
        let capped = policy.summary_lines().join("\n");
        assert!(capped.contains("unique-host cap reached"), "{capped}");
    }
}
