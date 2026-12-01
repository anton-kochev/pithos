//! Non-secret run information for the human-only Pi `/browser` command.
use super::BrowserMode;
use std::{io, path::Path};

pub const EXTENSION_ASSET: &str = "skills/browser-command.mjs";
pub const METADATA_FILE: &str = "browser.json";
pub const LEGACY_EXTENSION: &str = "/home/pi/.agents/skills/pithos-browser/browser-command.mjs";
pub const BROKER_EXTENSION: &str = "/run/pithos-browser/skills/browser-command.mjs";

/// Serialize display metadata only. Host runs show the dedicated profile path,
/// which is informational: the profile is never mounted into a container.
pub fn metadata(mode: BrowserMode, profile: Option<&Path>) -> io::Result<Vec<u8>> {
    let value = match (mode, profile) {
        (BrowserMode::Headless, None) => serde_json::json!({"version": 2, "mode": "headless"}),
        (BrowserMode::Host, Some(profile)) => serde_json::json!({
            "version": 2,
            "mode": "host",
            "profile": profile.to_str().ok_or_else(|| io::Error::other("browser profile path is not UTF-8"))?,
        }),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "browser mode and profile do not match",
            ));
        }
    };
    serde_json::to_vec(&value).map_err(io::Error::other)
}
