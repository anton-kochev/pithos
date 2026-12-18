use super::ConfigError;
use saphyr::YamlOwned;

/// At most this many branch patterns.
const MAX_PATTERNS: usize = 32;
/// Branches Pi may push when `.pithos` doesn't say: the `--clone` branches.
pub const DEFAULT_PUSH_BRANCHES: &str = "pithos-clone-*";

/// What the host GitHub broker lets a run do in this project.
///
/// ```yaml
/// github:
///   push_branches: ["pithos-clone-*", "agent/*"]
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubPolicy {
    /// Branch names, or prefixes ending in one `*`. Empty means no pushes.
    pub push_branches: Vec<String>,
}

impl Default for GithubPolicy {
    fn default() -> Self {
        Self {
            push_branches: vec![DEFAULT_PUSH_BRANCHES.into()],
        }
    }
}

/// Extract and validate the runtime-only GitHub policy.
pub fn github(doc: &YamlOwned) -> Result<GithubPolicy, ConfigError> {
    let section = doc.as_mapping().and_then(|m| {
        m.iter()
            .find(|(k, _)| k.as_str() == Some("github"))
            .map(|(_, v)| v)
    });
    let Some(section) = section else {
        return Ok(GithubPolicy::default());
    };
    let mapping = section
        .as_mapping()
        .ok_or_else(|| ConfigError::Github("must be a mapping".into()))?;
    let mut policy = GithubPolicy::default();
    for (key, value) in mapping {
        if key.as_str() != Some("push_branches") {
            return Err(ConfigError::Github(
                "unknown key; valid key: push_branches".into(),
            ));
        }
        let list = value.as_sequence().ok_or_else(|| {
            ConfigError::Github("push_branches must be a list of branch patterns".into())
        })?;
        if list.len() > MAX_PATTERNS {
            return Err(ConfigError::Github(format!(
                "at most {MAX_PATTERNS} push_branches"
            )));
        }
        let mut patterns = Vec::new();
        for item in list {
            let pattern = item.as_str().filter(|p| valid_pattern(p)).ok_or_else(|| {
                ConfigError::Github(
                    "each push_branches entry must be a branch name, optionally ending in one `*`"
                        .into(),
                )
            })?;
            if patterns.iter().any(|p| p == pattern) {
                return Err(ConfigError::Github(format!(
                    "push_branches lists {pattern} twice"
                )));
            }
            patterns.push(pattern.to_owned());
        }
        policy.push_branches = patterns;
    }
    Ok(policy)
}

fn valid_pattern(pattern: &str) -> bool {
    let name = pattern.strip_suffix('*').unwrap_or(pattern);
    (pattern == "*" || !name.is_empty())
        && pattern.len() <= 200
        && !name.starts_with(['-', '/', '.'])
        && !name.contains("..")
        && !name.contains("//")
        && !name.ends_with(".lock")
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'/'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use saphyr::LoadableYamlNode;

    fn parse(text: &str) -> Result<GithubPolicy, ConfigError> {
        github(&YamlOwned::load_from_str(text).unwrap().remove(0))
    }

    #[test]
    fn absent_means_clone_branches_only() {
        assert_eq!(
            parse("toolchains: {}\n").unwrap().push_branches,
            ["pithos-clone-*"]
        );
    }

    #[test]
    fn listed_patterns_replace_the_default() {
        let policy = parse("github:\n  push_branches: [\"agent/*\", feature/x]\n").unwrap();
        assert_eq!(policy.push_branches, ["agent/*", "feature/x"]);
        assert!(
            parse("github:\n  push_branches: []\n")
                .unwrap()
                .push_branches
                .is_empty()
        );
        assert!(parse("github: {}\n").unwrap() == GithubPolicy::default());
    }

    #[test]
    fn malformed_policies_are_refused() {
        for text in [
            "github: [x]\n",
            "github:\n  push: [x]\n",
            "github:\n  push_branches: x\n",
            "github:\n  push_branches: [1]\n",
            "github:\n  push_branches: [\"a*b\"]\n",
            "github:\n  push_branches: [\"**\"]\n",
            "github:\n  push_branches: [\"\"]\n",
            "github:\n  push_branches: [\"-x\"]\n",
            "github:\n  push_branches: [\"a..b\"]\n",
            "github:\n  push_branches: [\"a b\"]\n",
            "github:\n  push_branches: [x, x]\n",
        ] {
            let error = parse(text).unwrap_err();
            assert!(
                matches!(error, ConfigError::Github(_)),
                "{text:?} gave {error}"
            );
        }
    }
}
