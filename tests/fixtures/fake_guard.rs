//! The host guard's Docker calls, for fake Docker engines in tests.
#![allow(dead_code)]
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

/// Put `fake-guard` next to the fake `docker` in `dir`.
pub fn install(dir: &Path) {
    let path = dir.join("fake-guard");
    fs::write(&path, include_bytes!("fake-guard.py")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A fake `docker` shell script's first line after its shebang.
/// Builtins only: tests may run with `PATH` limited to the fake's directory.
/// Only commands the guard uses pay for a Python start, which macOS's
/// `/usr/bin/python3` shim makes slow.
pub const SH_HOOK: &str = "case \"$1\" in run|container|exec|rm) \"${0%/*}/fake-guard\" \"$@\"; status=$?; [ \"$status\" = 100 ] || exit \"$status\";; esac\n";

/// A fake `docker` Python script's first lines after its shebang.
pub const PY_HOOK: &str = "import os as _os, sys as _sys\n\
_guard = {'__name__': 'fake_guard'}\n\
exec(open(_os.path.join(_os.path.dirname(_os.path.realpath(_sys.argv[0])), 'fake-guard')).read(), _guard)\n\
_code = _guard['handle'](_sys.argv)\n\
if _code is not None:\n    _sys.exit(_code)\n";

/// The options of the holder whose namespace `network` (`container:<id>`)
/// names, as the fake guard in `dir` recorded them.
pub fn holder(dir: &Path, network: &str) -> Vec<String> {
    let name = holder_name(dir, network);
    serde_json::from_str(&fs::read_to_string(dir.join("fake-guard-holders").join(name)).unwrap())
        .unwrap()
}

/// The TCP ports holder `name` lets through to the host, from the rules
/// the fake guard's helper received.
pub fn allowed_ports(dir: &Path, name: &str) -> Vec<u16> {
    let rules: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(dir.join("fake-guard-rules").join(name)).unwrap())
            .unwrap();
    let mut ports: Vec<u16> = ["v4", "v6"]
        .iter()
        .flat_map(|family| rules[family].as_str().unwrap_or_default().lines())
        .filter_map(|line| {
            let (_, rest) = line.split_once("-p tcp --dport ")?;
            rest.strip_suffix(" -j ACCEPT")?.parse().ok()
        })
        .collect();
    ports.sort_unstable();
    ports.dedup();
    ports
}

/// The name of the holder whose namespace `network` (`container:<id>`) names.
pub fn holder_name(dir: &Path, network: &str) -> String {
    use sha2::{Digest, Sha256};
    let id = network
        .strip_prefix("container:")
        .unwrap_or_else(|| panic!("not a guarded network: {network}"));
    for entry in fs::read_dir(dir.join("fake-guard-holders")).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        let digest: String = Sha256::digest(name.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if digest == id {
            return name;
        }
    }
    panic!("no holder recorded for {network}");
}

/// `script` with `hook` right after its shebang line.
pub fn hooked(script: &str, hook: &str) -> String {
    match script.split_once('\n') {
        Some((shebang, rest)) if shebang.starts_with("#!") => format!("{shebang}\n{hook}{rest}"),
        _ => format!("{hook}{script}"),
    }
}
