use super::ConfigError;
use saphyr::YamlOwned;
use std::collections::BTreeSet;

/// At most this many ports; each opens the host to Pi on that port.
const MAX_PORTS: usize = 32;

/// Host TCP ports Pi's containers may reach past the host guard, e.g. a
/// database on the Mac at `host.docker.internal:5432`.
///
/// ```yaml
/// host_access:
///   ports: [5432]
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostAccess {
    pub ports: BTreeSet<u16>,
}

/// Extract and validate the runtime-only host allowlist.
pub fn host_access(doc: &YamlOwned) -> Result<HostAccess, ConfigError> {
    let section = doc.as_mapping().and_then(|m| {
        m.iter()
            .find(|(k, _)| k.as_str() == Some("host_access"))
            .map(|(_, v)| v)
    });
    let Some(section) = section else {
        return Ok(HostAccess::default());
    };
    let mapping = section
        .as_mapping()
        .ok_or_else(|| ConfigError::HostAccess("must be a mapping".into()))?;
    let mut ports = None;
    for (key, value) in mapping {
        if key.as_str() != Some("ports") {
            return Err(ConfigError::HostAccess(
                "unknown key; valid key: ports".into(),
            ));
        }
        let list = value.as_sequence().ok_or_else(|| {
            ConfigError::HostAccess("ports must be a list of port numbers".into())
        })?;
        if list.len() > MAX_PORTS {
            return Err(ConfigError::HostAccess(format!(
                "at most {MAX_PORTS} ports"
            )));
        }
        let mut found = BTreeSet::new();
        for item in list {
            let port = item
                .as_integer()
                .and_then(|port| u16::try_from(port).ok())
                .filter(|port| *port > 0)
                .ok_or_else(|| {
                    ConfigError::HostAccess("each port must be a number from 1 to 65535".into())
                })?;
            if !found.insert(port) {
                return Err(ConfigError::HostAccess(format!(
                    "port {port} is listed twice"
                )));
            }
        }
        ports = Some(found);
    }
    let ports =
        ports.ok_or_else(|| ConfigError::HostAccess("missing required key ports".into()))?;
    Ok(HostAccess { ports })
}

#[cfg(test)]
mod tests {
    use super::*;
    use saphyr::LoadableYamlNode;

    fn parse(text: &str) -> Result<HostAccess, ConfigError> {
        host_access(&YamlOwned::load_from_str(text).unwrap().remove(0))
    }

    #[test]
    fn absent_means_no_extra_ports() {
        assert_eq!(parse("toolchains: {}\n").unwrap(), HostAccess::default());
    }

    #[test]
    fn listed_ports_are_collected() {
        let access = parse("toolchains: {}\nhost_access:\n  ports: [5432, 6379]\n").unwrap();
        assert_eq!(access.ports, BTreeSet::from([5432, 6379]));
        assert_eq!(
            parse("toolchains: {}\nhost_access:\n  ports: []\n").unwrap(),
            HostAccess::default()
        );
    }

    #[test]
    fn malformed_allowlists_are_refused() {
        for text in [
            "host_access: [5432]\n",
            "host_access:\n  port: [5432]\n",
            "host_access: {}\n",
            "host_access:\n  ports: 5432\n",
            "host_access:\n  ports: [0]\n",
            "host_access:\n  ports: [65536]\n",
            "host_access:\n  ports: [-1]\n",
            "host_access:\n  ports: [\"5432\"]\n",
            "host_access:\n  ports: [5432, 5432]\n",
        ] {
            let error = parse(&format!("toolchains: {{}}\n{text}")).unwrap_err();
            assert!(
                matches!(error, ConfigError::HostAccess(_)),
                "{text:?} gave {error}"
            );
        }
        let many = (1..=33)
            .map(|p| p.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        assert!(
            parse(&format!(
                "toolchains: {{}}\nhost_access:\n  ports: [{many}]\n"
            ))
            .is_err()
        );
    }
}
