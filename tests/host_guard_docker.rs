//! The host guard against a real Docker engine.
//!
//! Run: `PITHOS_HOST_GUARD_DOCKER_TEST=1 PITHOS_HOST_GUARD_IMAGE=<image> cargo test --test host_guard_docker -- --ignored`
//! The image must be built from a Pithos base that has iptables.
#![cfg(any(target_os = "linux", target_os = "macos"))]
use pithos::docker::host_guard::{GuardSpec, HostGuard};
use std::{
    collections::BTreeSet,
    net::{Ipv4Addr, TcpListener},
    process::{Command, Stdio},
};

fn enabled() -> Option<String> {
    if std::env::var("PITHOS_HOST_GUARD_DOCKER_TEST").as_deref() != Ok("1") {
        return None;
    }
    std::env::var("PITHOS_HOST_GUARD_IMAGE").ok()
}

fn exists(name: &str) -> bool {
    Command::new("docker")
        .args(["container", "inspect", name])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

/// Run `script` with python3 inside the guarded namespace; return stdout.
fn inside(holder: &str, image: &str, user: &str, extra: &[&str], script: &str) -> String {
    let network = format!("container:{holder}");
    let mut args = vec![
        "run",
        "--rm",
        "--pull=never",
        "--network",
        &network,
        "--user",
        user,
    ];
    args.extend_from_slice(extra);
    args.extend(["--entrypoint", "/usr/bin/python3", image, "-c", script]);
    let output = Command::new("docker").args(&args).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[test]
#[ignore = "requires Docker, PITHOS_HOST_GUARD_DOCKER_TEST=1 and PITHOS_HOST_GUARD_IMAGE"]
fn the_host_is_out_of_reach_except_allowed_ports() {
    let Some(image) = enabled() else { return };
    let secret = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let allowed = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let (secret_port, allowed_port) = (
        secret.local_addr().unwrap().port(),
        allowed.local_addr().unwrap().port(),
    );
    let name = format!("pithos-guard-test-{}", std::process::id());
    let mut network_options = Vec::new();
    if cfg!(target_os = "linux") {
        network_options.extend([
            "--add-host".into(),
            "host.docker.internal:host-gateway".into(),
        ]);
    }
    let guard = HostGuard::start(&GuardSpec {
        name: name.clone(),
        image: image.clone(),
        network_options,
        labels: vec![("dev.pithos.host-guard-test".into(), "1".into())],
        allowed_ports: BTreeSet::from([allowed_port]),
        egress_restricted: false,
    })
    .unwrap();
    assert!(exists(&name));

    let probe = format!(
        r#"
import socket
def reach(port):
    try:
        socket.create_connection(("host.docker.internal", port), timeout=3).close()
        return "open"
    except OSError:
        return "closed"
print(reach({secret_port}), reach({allowed_port}))
"#
    );
    // As Pi: uid 501, no capabilities.
    let seen = inside(&name, &image, "501:20", &["--cap-drop=ALL"], &probe);
    if cfg!(target_os = "macos") {
        assert_eq!(seen.trim(), "closed open", "Pi's view");
    } else {
        // Loopback listeners are out of a Linux container's reach anyway.
        assert!(seen.trim().starts_with("closed"), "Pi's view: {seen}");
    }

    // Root with Docker's default capabilities (as `sudo` gives in the dev
    // image) still cannot touch the rules: NET_ADMIN is not a default.
    let flush = r#"
import subprocess
r = subprocess.run(["iptables", "-F", "OUTPUT"], capture_output=True)
print(r.returncode)
"#;
    let code = inside(&name, &image, "0:0", &[], flush);
    assert_ne!(code.trim(), "0", "root without NET_ADMIN flushed the rules");
    let seen = inside(&name, &image, "501:20", &["--cap-drop=ALL"], &probe);
    assert!(
        seen.trim().starts_with("closed"),
        "after the flush attempt: {seen}"
    );

    drop(guard);
    assert!(!exists(&name), "the holder outlived its guard");
    drop((secret, allowed));
}

#[test]
#[ignore = "requires Docker, PITHOS_HOST_GUARD_DOCKER_TEST=1 and PITHOS_HOST_GUARD_OLD_IMAGE (a base without iptables)"]
fn an_image_without_iptables_is_refused_and_leaves_nothing_behind() {
    if std::env::var("PITHOS_HOST_GUARD_DOCKER_TEST").as_deref() != Ok("1") {
        return;
    }
    let Ok(image) = std::env::var("PITHOS_HOST_GUARD_OLD_IMAGE") else {
        return;
    };
    let name = format!("pithos-guard-old-{}", std::process::id());
    let error = HostGuard::start(&GuardSpec {
        name: name.clone(),
        image,
        network_options: vec![],
        labels: vec![],
        allowed_ports: BTreeSet::new(),
        egress_restricted: false,
    })
    .unwrap_err();
    assert!(
        matches!(
            error,
            pithos::docker::host_guard::GuardError::MissingIptables
        ),
        "{error}"
    );
    assert!(!exists(&name), "a refused guard left its holder");
}

/// The browser path: the holder joins a user network under an alias, the
/// guarded container serves on it, and a peer on that network reaches it.
#[test]
#[ignore = "requires Docker, PITHOS_HOST_GUARD_DOCKER_TEST=1 and PITHOS_HOST_GUARD_IMAGE"]
fn a_peer_reaches_the_guarded_container_through_the_holders_alias() {
    let Some(image) = enabled() else { return };
    let id = std::process::id();
    let network = format!("pithos-guard-net-{id}");
    let docker = |args: &[&str]| {
        Command::new("docker")
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap()
    };
    assert!(docker(&["network", "create", &network]).status.success());
    let name = format!("pithos-guard-alias-{id}");
    let guard = HostGuard::start(&GuardSpec {
        name: name.clone(),
        image: image.clone(),
        network_options: ["--network", &network, "--network-alias", "pithos-app"]
            .map(Into::into)
            .to_vec(),
        labels: vec![],
        allowed_ports: BTreeSet::new(),
        egress_restricted: false,
    });
    let server = format!("pithos-guard-server-{id}");
    let result = guard.as_ref().map(|guard| {
        let started = docker(&[
            "run", "-d", "--rm", "--pull=never", "--name", &server, "--network", &guard.network(),
            "--user", "501:20", "--entrypoint", "/usr/bin/python3", &image, "-m", "http.server", "8000",
        ]);
        assert!(started.status.success(), "{}", String::from_utf8_lossy(&started.stderr));
        let fetch = docker(&[
            "run", "--rm", "--pull=never", "--network", &network, "--entrypoint", "/usr/bin/python3",
            &image, "-c",
            "import time, urllib.request\nfor _ in range(50):\n    try:\n        print(urllib.request.urlopen('http://pithos-app:8000/', timeout=2).status); break\n    except OSError: time.sleep(0.2)",
        ]);
        String::from_utf8_lossy(&fetch.stdout).trim().to_owned()
    }).map_err(|error| error.to_string());
    docker(&["rm", "-f", &server]);
    drop(guard);
    docker(&["network", "rm", &network]);
    assert_eq!(result.unwrap(), "200");
}
