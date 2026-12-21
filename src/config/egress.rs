use super::ConfigError;
use saphyr::YamlOwned;
use std::{collections::BTreeSet, fmt, net::IpAddr};

/// At most this many custom allowlist patterns in `.pithos`.
const MAX_ALLOW_PATTERNS: usize = 128;

/// Validated domain pattern stored in lowercase ASCII without a trailing dot.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum DomainPattern {
    /// Matches one exact hostname (e.g. `api.nuget.org`).
    Exact(String),
    /// Matches strict subdomains of the stored base suffix (e.g. `example.com`
    /// for `*.example.com`, matching `a.example.com` and `a.b.example.com`,
    /// never bare `example.com`).
    Subdomain(String),
}

impl DomainPattern {
    /// Parse a domain or `*.domain.tld` wildcard pattern.
    pub fn parse(raw: &str) -> Result<Self, String> {
        if raw.is_empty() {
            return Err("empty domain entry".into());
        }
        if !raw.is_ascii()
            || raw
                .bytes()
                .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
        {
            return Err(format!(
                "invalid domain `{raw}`; use an ASCII hostname like `docs.rs` or `*.example.com`"
            ));
        }
        let lower = raw.to_ascii_lowercase();
        if lower.contains("://")
            || lower.contains('/')
            || lower.contains(':')
            || lower.contains('@')
            || lower.contains('[')
            || lower.contains(']')
        {
            return Err(format!(
                "invalid domain `{raw}`; omit schemes, ports, paths, and IP literals"
            ));
        }
        if let Some(base) = lower.strip_prefix("*.") {
            if base.contains('*') {
                return Err(format!(
                    "invalid wildcard `{raw}`; only a single leading `*.` is supported"
                ));
            }
            validate_hostname(base, raw)?;
            return Ok(Self::Subdomain(base.to_owned()));
        }
        if lower.contains('*') {
            return Err(format!(
                "invalid wildcard `{raw}`; wildcards must have the form `*.domain.tld`"
            ));
        }
        validate_hostname(&lower, raw)?;
        Ok(Self::Exact(lower))
    }

    /// True if `host` matches this pattern (case-insensitive, tolerating one
    /// optional trailing root dot on `host`).
    pub fn matches(&self, host: &str) -> bool {
        let host = host.strip_suffix('.').unwrap_or(host);
        if host.is_empty() || !host.is_ascii() || host.starts_with('.') {
            return false;
        }
        match self {
            Self::Exact(exact) => host.eq_ignore_ascii_case(exact),
            Self::Subdomain(base) => {
                host.len() > base.len() + 1
                    && host.as_bytes()[host.len() - base.len() - 1] == b'.'
                    && host.as_bytes()[host.len() - base.len()..]
                        .eq_ignore_ascii_case(base.as_bytes())
            }
        }
    }
}

impl fmt::Display for DomainPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exact(host) => f.write_str(host),
            Self::Subdomain(base) => write!(f, "*.{base}"),
        }
    }
}

fn validate_hostname(host: &str, original: &str) -> Result<(), String> {
    if host.is_empty() || host.len() > 253 {
        return Err(format!("invalid domain `{original}`"));
    }
    if host.parse::<IpAddr>().is_ok() {
        return Err(format!(
            "invalid domain `{original}`; raw IP addresses are not supported"
        ));
    }
    if host.starts_with('.') || host.ends_with('.') {
        return Err(format!(
            "invalid domain `{original}`; remove leading or trailing dots"
        ));
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 {
        return Err(format!(
            "invalid domain `{original}`; domain must include at least two labels (e.g. `example.com`)"
        ));
    }
    for label in &labels {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(format!("invalid domain `{original}`"));
        }
    }
    // Reject all-numeric TLDs (e.g. `1.2.3.4` or `*.1.2`).
    let tld = labels.last().expect("at least two labels");
    if !tld.bytes().any(|b| b.is_ascii_lowercase()) {
        return Err(format!(
            "invalid domain `{original}`; raw IP addresses and numeric TLDs are not supported"
        ));
    }
    Ok(())
}

/// Opt-in deny-by-default outbound egress allowlist in `.pithos`.
///
/// ```yaml
/// egress:
///   defaults: true
///   allow:
///     - "docs.rs"
///     - "*.example.com"
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressConfig {
    /// Include default hosts (`pi.dev`, PyPI, and registries for declared
    /// toolchains / npm Pi extensions). Defaults to `true`.
    pub defaults: bool,
    /// User-configured domain patterns from `egress.allow`.
    pub allow: Vec<DomainPattern>,
}

impl Default for EgressConfig {
    fn default() -> Self {
        Self {
            defaults: true,
            allow: Vec::new(),
        }
    }
}

/// Extract and validate the optional runtime-only `egress` policy.
/// Returns `Ok(None)` when `egress` is absent (existing unrestricted mode).
pub fn egress(doc: &YamlOwned) -> Result<Option<EgressConfig>, ConfigError> {
    let section = doc.as_mapping().and_then(|m| {
        m.iter()
            .find(|(k, _)| k.as_str() == Some("egress"))
            .map(|(_, v)| v)
    });
    let Some(section) = section else {
        return Ok(None);
    };
    let mapping = section
        .as_mapping()
        .ok_or_else(|| ConfigError::Egress("must be a mapping".into()))?;
    let mut config = EgressConfig::default();
    for (key, value) in mapping {
        let Some(name) = key.as_str() else {
            return Err(ConfigError::Egress("keys must be strings".into()));
        };
        match name {
            "defaults" => {
                config.defaults = value.as_bool().ok_or_else(|| {
                    ConfigError::Egress("defaults must be a boolean (true or false)".into())
                })?;
            }
            "allow" => {
                let list = value.as_sequence().ok_or_else(|| {
                    ConfigError::Egress("allow must be a list of domain patterns".into())
                })?;
                if list.len() > MAX_ALLOW_PATTERNS {
                    return Err(ConfigError::Egress(format!(
                        "at most {MAX_ALLOW_PATTERNS} allow entries"
                    )));
                }
                let mut seen = BTreeSet::new();
                let mut patterns = Vec::with_capacity(list.len());
                for item in list {
                    let raw = item.as_str().ok_or_else(|| {
                        ConfigError::Egress("each allow entry must be a domain string".into())
                    })?;
                    let pattern = DomainPattern::parse(raw).map_err(ConfigError::Egress)?;
                    if !seen.insert(pattern.clone()) {
                        return Err(ConfigError::Egress(format!(
                            "allow lists `{pattern}` twice"
                        )));
                    }
                    patterns.push(pattern);
                }
                config.allow = patterns;
            }
            other => {
                return Err(ConfigError::Egress(format!(
                    "unknown key `{other}`; valid keys: allow, defaults"
                )));
            }
        }
    }
    Ok(Some(config))
}

/// Default hosts added when `egress.defaults` is `true`, derived from the base
/// image (Pi + Python) and the project's declared `toolchains` and
/// `pi.extensions`. Never includes GitHub or LLM provider inference hosts.
pub fn default_egress_hosts(doc: &YamlOwned) -> Vec<DomainPattern> {
    let mut hosts = BTreeSet::new();
    for base in ["pi.dev", "pypi.org", "files.pythonhosted.org"] {
        hosts.insert(DomainPattern::Exact(base.to_owned()));
    }
    if let Some(toolchains) = doc
        .as_mapping()
        .and_then(|m| {
            m.iter()
                .find(|(k, _)| k.as_str() == Some("toolchains"))
                .map(|(_, v)| v)
        })
        .and_then(|v| v.as_mapping())
    {
        for (key, _) in toolchains {
            match key.as_str() {
                Some("rust") => {
                    for host in ["crates.io", "index.crates.io", "static.crates.io"] {
                        hosts.insert(DomainPattern::Exact(host.to_owned()));
                    }
                }
                Some("node") => {
                    hosts.insert(DomainPattern::Exact("registry.npmjs.org".to_owned()));
                }
                Some("dotnet") => {
                    hosts.insert(DomainPattern::Exact("api.nuget.org".to_owned()));
                }
                Some("go") => {
                    for host in ["proxy.golang.org", "sum.golang.org"] {
                        hosts.insert(DomainPattern::Exact(host.to_owned()));
                    }
                }
                _ => {}
            }
        }
    }
    let has_npm_extension = doc
        .as_mapping()
        .and_then(|m| {
            m.iter()
                .find(|(k, _)| k.as_str() == Some("pi"))
                .map(|(_, v)| v)
        })
        .and_then(|pi| pi.as_mapping())
        .and_then(|m| {
            m.iter()
                .find(|(k, _)| k.as_str() == Some("extensions"))
                .map(|(_, v)| v)
        })
        .and_then(|ext| ext.as_mapping())
        .is_some_and(|exts| {
            exts.iter()
                .any(|(_, v)| v.as_str().is_some_and(|spec| spec.starts_with("npm:")))
        });
    if has_npm_extension {
        hosts.insert(DomainPattern::Exact("registry.npmjs.org".to_owned()));
    }
    hosts.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use saphyr::LoadableYamlNode;

    fn load_doc(text: &str) -> YamlOwned {
        YamlOwned::load_from_str(text).unwrap().remove(0)
    }

    fn parse(text: &str) -> Result<Option<EgressConfig>, ConfigError> {
        egress(&load_doc(text))
    }

    #[test]
    fn absent_means_egress_is_off() {
        assert_eq!(parse("toolchains: {}\n").unwrap(), None);
    }

    #[test]
    fn empty_mapping_enables_defaults_with_no_custom_entries() {
        assert_eq!(
            parse("toolchains: {}\negress: {}\n").unwrap(),
            Some(EgressConfig {
                defaults: true,
                allow: vec![],
            })
        );
    }

    #[test]
    fn custom_allowlist_and_defaults_flag_parse_and_normalize() {
        let parsed = parse(
            "toolchains: {}\negress:\n  defaults: false\n  allow:\n    - Docs.RS\n    - \"*.Example.COM\"\n",
        )
        .unwrap()
        .unwrap();
        assert!(!parsed.defaults);
        assert_eq!(
            parsed.allow,
            vec![
                DomainPattern::Exact("docs.rs".into()),
                DomainPattern::Subdomain("example.com".into()),
            ]
        );
        assert_eq!(parsed.allow[0].to_string(), "docs.rs");
        assert_eq!(parsed.allow[1].to_string(), "*.example.com");
    }

    #[test]
    fn domain_pattern_matching_respects_exact_and_strict_subdomain_rules() {
        let exact = DomainPattern::parse("api.nuget.org").unwrap();
        assert!(exact.matches("api.nuget.org"));
        assert!(exact.matches("API.NUGET.ORG"));
        assert!(exact.matches("api.nuget.org."));
        assert!(!exact.matches("sub.api.nuget.org"));
        assert!(!exact.matches("nuget.org"));
        assert!(!exact.matches(""));

        let wild = DomainPattern::parse("*.example.com").unwrap();
        assert!(wild.matches("a.example.com"));
        assert!(wild.matches("a.b.example.com"));
        assert!(wild.matches("A.B.EXAMPLE.COM."));
        assert!(!wild.matches("example.com"));
        assert!(!wild.matches("notexample.com"));
        assert!(!wild.matches(".example.com"));
        assert!(!wild.matches("example.com.evil.org"));
    }

    #[test]
    fn malformed_egress_configs_and_patterns_are_refused() {
        for text in [
            "egress: true\n",
            "egress: ~\n",
            "egress: [docs.rs]\n",
            "egress:\n  unknown: true\n",
            "egress:\n  42: true\n",
            "egress:\n  defaults: \"true\"\n",
            "egress:\n  allow: docs.rs\n",
            "egress:\n  allow: [123]\n",
            "egress:\n  allow: [\"\"]\n",
            "egress:\n  allow: [\"*\"]\n",
            "egress:\n  allow: [\"*.*\"]\n",
            "egress:\n  allow: [\"*.com\"]\n",
            "egress:\n  allow: [\"*.org\"]\n",
            "egress:\n  allow: [\"*.*.example.com\"]\n",
            "egress:\n  allow: [\"a*b.example.com\"]\n",
            "egress:\n  allow: [\"example.*\"]\n",
            "egress:\n  allow: [\"localhost\"]\n",
            "egress:\n  allow: [\"https://docs.rs\"]\n",
            "egress:\n  allow: [\"docs.rs/path\"]\n",
            "egress:\n  allow: [\"docs.rs:443\"]\n",
            "egress:\n  allow: [\"user@docs.rs\"]\n",
            "egress:\n  allow: [\"1.1.1.1\"]\n",
            "egress:\n  allow: [\"[::1]\"]\n",
            "egress:\n  allow: [\"*.1.2\"]\n",
            "egress:\n  allow: [\".example.com\"]\n",
            "egress:\n  allow: [\"example.com.\"]\n",
            "egress:\n  allow: [\"a..example.com\"]\n",
            "egress:\n  allow: [\"-a.example.com\"]\n",
            "egress:\n  allow: [\"a-.example.com\"]\n",
            "egress:\n  allow: [\"docs.rs \"]\n",
            "egress:\n  allow: [\"docs.rs\", \"DOCS.RS\"]\n",
        ] {
            let error = parse(&format!("toolchains: {{}}\n{text}")).unwrap_err();
            assert!(
                matches!(error, ConfigError::Egress(_)),
                "{text:?} gave {error}"
            );
        }
        let many: Vec<String> = (0..=MAX_ALLOW_PATTERNS)
            .map(|i| format!("\"h{i}.example.com\""))
            .collect();
        assert!(
            parse(&format!(
                "toolchains: {{}}\negress:\n  allow: [{}]\n",
                many.join(", ")
            ))
            .is_err()
        );
    }

    #[test]
    fn default_hosts_derive_from_toolchains_and_npm_extensions_without_brokers() {
        let bare = load_doc("toolchains: {}\n");
        let bare_hosts: Vec<String> = default_egress_hosts(&bare)
            .into_iter()
            .map(|p| p.to_string())
            .collect();
        assert_eq!(
            bare_hosts,
            vec!["files.pythonhosted.org", "pi.dev", "pypi.org"]
        );

        let npm_ext = load_doc(
            "toolchains: {}\npi:\n  version: \"1.10.0\"\n  extensions:\n    \"@pithos-kit/web\": npm:0.4.0\n",
        );
        let npm_ext_hosts: Vec<String> = default_egress_hosts(&npm_ext)
            .into_iter()
            .map(|p| p.to_string())
            .collect();
        assert!(npm_ext_hosts.contains(&"registry.npmjs.org".to_owned()));

        let all = load_doc(
            "toolchains:\n  rust: \"1.100.0\"\n  node: \"22\"\n  dotnet: \"10.0.102\"\n  go: \"1.22.0\"\n",
        );
        let all_hosts: Vec<String> = default_egress_hosts(&all)
            .into_iter()
            .map(|p| p.to_string())
            .collect();
        assert_eq!(
            all_hosts,
            vec![
                "api.nuget.org",
                "crates.io",
                "files.pythonhosted.org",
                "index.crates.io",
                "pi.dev",
                "proxy.golang.org",
                "pypi.org",
                "registry.npmjs.org",
                "static.crates.io",
                "sum.golang.org",
            ]
        );
        for excluded in [
            "github.com",
            "api.github.com",
            "api.openai.com",
            "chatgpt.com",
            "generativelanguage.googleapis.com",
            "storage.googleapis.com",
        ] {
            assert!(
                !all_hosts.contains(&excluded.to_owned()),
                "{excluded} must not be in default egress hosts"
            );
        }
    }
}
