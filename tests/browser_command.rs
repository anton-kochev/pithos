//! Non-secret `/browser` display metadata shared by both browser launch paths.
use pithos::browser::{BrowserMode, command};
use serde_json::json;
use std::path::Path;

#[test]
fn command_extension_is_embedded_without_run_metadata() {
    let files = pithos::browser::assets::FILES;
    assert!(files.iter().any(|(name, bytes)| {
        *name == "skills/browser-command.mjs"
            && *bytes == include_bytes!("../browser/skills/browser-command.mjs")
    }));
    assert!(
        !files
            .iter()
            .any(|(name, _)| name.ends_with(command::METADATA_FILE))
    );
    assert!(!files.iter().any(|(name, _)| name.contains("viewer")));
}

#[cfg(unix)]
#[test]
fn non_utf8_profile_path_returns_an_error_instead_of_panicking() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let path = Path::new(OsStr::from_bytes(b"/host/\xff/profile"));
    assert!(command::metadata(BrowserMode::Host, Some(path)).is_err());
}

#[test]
fn metadata_contains_only_display_fields_for_each_mode() {
    let path = Path::new("/host/a project/日本語/profile");
    let bytes = command::metadata(BrowserMode::Host, Some(path)).unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(),
        json!({"version": 2, "mode": "host", "profile": path})
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(
            &command::metadata(BrowserMode::Headless, None).unwrap()
        )
        .unwrap(),
        json!({"version": 2, "mode": "headless"})
    );
    assert!(command::metadata(BrowserMode::Host, None).is_err());
    assert!(command::metadata(BrowserMode::Headless, Some(path)).is_err());
}
