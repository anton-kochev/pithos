//! `pithos info`: project config, fingerprint and image status.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::ExitCode;

use saphyr::YamlOwned;

use pithos::output::{Style, narrate};

#[derive(Debug, PartialEq, Eq)]
enum RebuildStatus {
    NotBuilt,
    Cached,
    RebuildNeeded,
    Unavailable,
}

fn rebuild_status(current_fp: &str, image: Option<&pithos::docker::ImageInfo>) -> RebuildStatus {
    match image {
        None => RebuildStatus::NotBuilt,
        Some(info) => match &info.fingerprint {
            Some(label) if label == current_fp => RebuildStatus::Cached,
            _ => RebuildStatus::RebuildNeeded,
        },
    }
}

fn summarize_config(yaml: &YamlOwned) -> String {
    let toolchains: Vec<String> = pithos::dockerfile::toolchain_names(yaml).collect();
    let apt_count = pithos::dockerfile::apt_package_count(yaml);
    let tc_part = if toolchains.is_empty() {
        "toolchains: none".to_string()
    } else {
        format!("toolchains: {}", toolchains.join(", "))
    };
    let apt_part = match apt_count {
        0 => "extras.apt: none".to_string(),
        1 => "extras.apt: 1 package".to_string(),
        n => format!("extras.apt: {n} packages"),
    };
    format!("{tc_part}; {apt_part}")
}

fn format_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    const TB: u64 = GB * 1024;
    if bytes >= TB {
        format!("{:.1} TB", bytes as f64 / TB as f64)
    } else if bytes >= GB {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.1} KB", bytes as f64 / KB as f64)
    } else {
        format!("{bytes} B")
    }
}

fn render_info(
    project: &str,
    config_summary: &str,
    fingerprint: &str,
    tag: &str,
    image: Option<&pithos::docker::ImageInfo>,
    status: RebuildStatus,
) -> String {
    let mut out = String::new();
    out.push_str(&format!("project:      {project}\n"));
    out.push_str(&format!("config:       {config_summary}\n"));
    out.push_str("scope:        browser-disabled (opt in per run/build with --browser)\n");
    out.push_str(&format!("fingerprint:  {fingerprint}\n"));
    out.push_str(&format!("image:        {tag}\n"));
    if let Some(info) = image {
        out.push_str(&format!("image id:     {}\n", info.id));
        out.push_str(&format!("image size:   {}\n", format_size(info.size_bytes)));
        out.push_str(&format!("created:      {}\n", info.created));
    }
    let status_str = match status {
        RebuildStatus::NotBuilt => "not-built",
        RebuildStatus::Cached => "cached",
        RebuildStatus::RebuildNeeded => "rebuild-needed",
        RebuildStatus::Unavailable => "unavailable",
    };
    out.push_str(&format!("status:       {status_str}\n"));
    out
}

pub(crate) fn run_info(
    cwd: &Path,
    yaml: &YamlOwned,
    pithos_bytes: &[u8],
    dockerfile_content: &str,
    style: Style,
) -> ExitCode {
    let project = match pithos::project::name_from_path(cwd) {
        Some(n) => n,
        None => {
            narrate(
                style,
                "» ERROR:",
                &format!("cannot derive project name from {}", cwd.display()),
            );
            return ExitCode::from(1);
        }
    };
    let tag = format!("pithos:{project}");
    match pithos::config::session_storage(yaml).expect("validated config") {
        pithos::config::SessionStorage::Project => println!(
            "sessions:     project ({})",
            cwd.join(".pi/sessions").display()
        ),
        pithos::config::SessionStorage::Volume => {
            println!("sessions:     volume (pithos-home-{project})")
        }
    }

    let mut installers = BTreeMap::new();
    for name in pithos::dockerfile::toolchain_names(yaml) {
        let Some(bytes) = pithos::embed::installer_bytes(&name) else {
            narrate(
                style,
                "» ERROR:",
                &format!(
                    "no baked installer for toolchain {name:?} \
                     (config validator and embed bundle are out of sync)"
                ),
            );
            return ExitCode::from(1);
        };
        installers.insert(name, bytes.to_vec());
    }
    let base_image_id = match pithos::docker::inspect_local_image_id(pithos::docker::BASE_IMAGE_REF)
    {
        Ok(id) => id,
        Err(e) => {
            narrate(style, "» ERROR:", &format!("{e}"));
            return ExitCode::from(1);
        }
    };
    let fingerprint = pithos::fingerprint::compute(
        dockerfile_content,
        pithos_bytes,
        &installers,
        pithos::embed::PI_LAUNCH_SH,
        pithos::embed::ENTRYPOINT_SH,
        &base_image_id,
    );

    let (image, status) = match pithos::docker::inspect_image(&tag) {
        Ok(img_opt) => {
            let status = rebuild_status(&fingerprint, img_opt.as_ref());
            (img_opt, status)
        }
        Err(e) => {
            narrate(
                style,
                "»",
                &format!("docker unreachable; image status unavailable: {e}"),
            );
            (None, RebuildStatus::Unavailable)
        }
    };

    let config_summary = summarize_config(yaml);
    let rendered = render_info(
        &project,
        &config_summary,
        &fingerprint,
        &tag,
        image.as_ref(),
        status,
    );
    print!("{rendered}");
    println!("egress:       {}", format_egress_status(yaml));
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    println!("llm auth:     {}", format_llm_status());
    ExitCode::SUCCESS
}

fn format_egress_status(yaml: &YamlOwned) -> String {
    let config = pithos::config::egress(yaml).expect("validated config");
    format_egress_status_for(config.as_ref(), cfg!(target_os = "macos"))
}

fn format_egress_status_for(config: Option<&pithos::config::EgressConfig>, macos: bool) -> String {
    let Some(config) = config else {
        return "unrestricted (default)".into();
    };
    if !macos {
        return "allowlist configured (macOS only; launch refused on this OS)".into();
    }
    let custom: Vec<String> = config.allow.iter().map(ToString::to_string).collect();
    match (config.defaults, custom.is_empty()) {
        (true, true) => "allowlist (defaults only)".into(),
        (true, false) => format!(
            "allowlist (defaults + {} custom: {})",
            custom.len(),
            custom.join(", ")
        ),
        (false, true) => "allowlist (custom only: none)".into(),
        (false, false) => format!("allowlist (custom only: {})", custom.join(", ")),
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn format_llm_status() -> String {
    use pithos::llm_broker::HostStatus;
    match pithos::llm_broker::host_status() {
        HostStatus::Unconfigured => "not configured (credentials live in project volume)".into(),
        HostStatus::UnsafePath => {
            "unavailable (~/.config/pithos/llm must be 0700 and auth.json 0600)".into()
        }
        HostStatus::Invalid(reason) => format!("unavailable ({reason})"),
        HostStatus::Configured(entries) => {
            let names: Vec<String> = entries
                .iter()
                .map(|e| {
                    if e.missing_client {
                        format!("{} (needs re-import)", e.provider.as_str())
                    } else {
                        e.provider.as_str().to_owned()
                    }
                })
                .collect();
            if cfg!(target_os = "macos") {
                format!("host-held ({})", names.join(", "))
            } else {
                format!(
                    "stored on host ({}; active on macOS only)",
                    names.join(", ")
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use saphyr::LoadableYamlNode;

    #[test]
    fn rebuild_status_not_built_when_no_image() {
        assert_eq!(rebuild_status("abc", None), RebuildStatus::NotBuilt);
    }

    #[test]
    fn rebuild_status_cached_when_fingerprint_matches() {
        let img = pithos::docker::ImageInfo {
            id: "sha256:x".into(),
            size_bytes: 1,
            created: "now".into(),
            fingerprint: Some("abc".into()),
        };
        assert_eq!(rebuild_status("abc", Some(&img)), RebuildStatus::Cached);
    }

    #[test]
    fn rebuild_status_rebuild_needed_when_fingerprint_differs() {
        let img = pithos::docker::ImageInfo {
            id: "sha256:x".into(),
            size_bytes: 1,
            created: "now".into(),
            fingerprint: Some("other".into()),
        };
        assert_eq!(
            rebuild_status("abc", Some(&img)),
            RebuildStatus::RebuildNeeded
        );
    }

    #[test]
    fn rebuild_status_rebuild_needed_when_label_absent() {
        let img = pithos::docker::ImageInfo {
            id: "sha256:x".into(),
            size_bytes: 1,
            created: "now".into(),
            fingerprint: None,
        };
        assert_eq!(
            rebuild_status("abc", Some(&img)),
            RebuildStatus::RebuildNeeded
        );
    }

    #[test]
    fn format_size_bytes_below_kb() {
        assert_eq!(format_size(512), "512 B");
    }

    #[test]
    fn format_size_kb() {
        assert_eq!(format_size(2048), "2.0 KB");
    }

    #[test]
    fn format_size_mb() {
        assert_eq!(format_size(5 * 1024 * 1024), "5.0 MB");
    }

    #[test]
    fn format_size_gb() {
        assert_eq!(format_size(2 * 1024 * 1024 * 1024), "2.0 GB");
    }

    #[test]
    fn summarize_config_lists_toolchains_and_apt_count() {
        let yaml = saphyr::YamlOwned::load_from_str(
            "toolchains:\n  rust: \"1.85.0\"\n  dotnet: \"10.0.102\"\nextras:\n  apt: [git, libssl3]\n",
        )
        .unwrap()
        .into_iter()
        .next()
        .unwrap();
        let s = summarize_config(&yaml);
        assert!(s.contains("dotnet"), "{s}");
        assert!(s.contains("rust"), "{s}");
        assert!(s.contains("2 packages"), "{s}");
    }

    #[test]
    fn summarize_config_with_no_toolchains_and_no_apt() {
        let yaml = saphyr::YamlOwned::load_from_str("toolchains: {}\n")
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let s = summarize_config(&yaml);
        assert!(s.contains("toolchains: none"), "{s}");
        assert!(s.contains("extras.apt: none"), "{s}");
    }

    #[test]
    fn summarize_config_has_no_persistent_browser_state() {
        let yaml = pithos::config::load(b"toolchains: {}").unwrap();
        assert_eq!(
            summarize_config(&yaml),
            "toolchains: none; extras.apt: none"
        );
    }

    #[test]
    fn summarize_config_with_single_apt_uses_singular_package() {
        let yaml = saphyr::YamlOwned::load_from_str("toolchains: {}\nextras:\n  apt: [git]\n")
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let s = summarize_config(&yaml);
        assert!(s.contains("1 package"), "{s}");
        assert!(!s.contains("1 packages"), "{s}");
    }

    #[test]
    fn render_info_includes_all_fields_when_image_present() {
        let img = pithos::docker::ImageInfo {
            id: "sha256:abc".into(),
            size_bytes: 1024 * 1024,
            created: "2026-04-24T10:30:00Z".into(),
            fingerprint: Some("ff".into()),
        };
        let out = render_info(
            "widgets",
            "toolchains: rust; extras.apt: none",
            "ff",
            "pithos:widgets",
            Some(&img),
            RebuildStatus::Cached,
        );
        assert!(out.contains("project:      widgets"), "{out}");
        assert!(out.contains("fingerprint:  ff"), "{out}");
        assert!(out.contains("image:        pithos:widgets"), "{out}");
        assert!(out.contains("image id:     sha256:abc"), "{out}");
        assert!(out.contains("image size:   1.0 MB"), "{out}");
        assert!(out.contains("created:      2026-04-24T10:30:00Z"), "{out}");
        assert!(out.contains("status:       cached"), "{out}");
    }

    #[test]
    fn render_info_omits_image_rows_when_not_built() {
        let out = render_info(
            "widgets",
            "toolchains: none; extras.apt: none",
            "ff",
            "pithos:widgets",
            None,
            RebuildStatus::NotBuilt,
        );
        assert!(out.contains("status:       not-built"), "{out}");
        assert!(!out.contains("image id:"), "{out}");
        assert!(!out.contains("image size:"), "{out}");
        assert!(!out.contains("created:"), "{out}");
    }

    #[test]
    fn render_info_shows_unavailable_status_when_daemon_unreachable() {
        let out = render_info(
            "widgets",
            "toolchains: rust; extras.apt: none",
            "ff",
            "pithos:widgets",
            None,
            RebuildStatus::Unavailable,
        );
        assert!(out.contains("status:       unavailable"), "{out}");
        assert!(!out.contains("image id:"), "{out}");
    }

    #[test]
    fn format_egress_status_describes_off_macos_and_non_macos_modes() {
        assert_eq!(
            format_egress_status_for(None, true),
            "unrestricted (default)"
        );
        assert_eq!(
            format_egress_status_for(None, false),
            "unrestricted (default)"
        );

        let defaults_only = pithos::config::EgressConfig::default();
        assert_eq!(
            format_egress_status_for(Some(&defaults_only), true),
            "allowlist (defaults only)"
        );
        assert_eq!(
            format_egress_status_for(Some(&defaults_only), false),
            "allowlist configured (macOS only; launch refused on this OS)"
        );

        let with_custom = pithos::config::EgressConfig {
            defaults: true,
            allow: vec![
                pithos::config::DomainPattern::parse("docs.rs").unwrap(),
                pithos::config::DomainPattern::parse("*.example.com").unwrap(),
            ],
        };
        assert_eq!(
            format_egress_status_for(Some(&with_custom), true),
            "allowlist (defaults + 2 custom: docs.rs, *.example.com)"
        );

        let custom_only_empty = pithos::config::EgressConfig {
            defaults: false,
            allow: vec![],
        };
        assert_eq!(
            format_egress_status_for(Some(&custom_only_empty), true),
            "allowlist (custom only: none)"
        );

        let custom_only = pithos::config::EgressConfig {
            defaults: false,
            allow: vec![pithos::config::DomainPattern::parse("docs.rs").unwrap()],
        };
        assert_eq!(
            format_egress_status_for(Some(&custom_only), true),
            "allowlist (custom only: docs.rs)"
        );
    }
}
