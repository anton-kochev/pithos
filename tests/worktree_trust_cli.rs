//! Host trust commands must not turn normal launch or piped input into approval.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::{
    fs,
    io::{Read, Write},
    os::fd::FromRawFd,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

fn git(cwd: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(cwd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn trust_needs_interactive_host_consent_and_no_config_or_daemon() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let home = root.join("home");
    let primary = root.join("primary");
    fs::create_dir(&home).unwrap();
    fs::create_dir(&primary).unwrap();
    git(
        &primary,
        &["init", "--quiet", "--template=", "--initial-branch=main"],
    );
    let output = assert_cmd::Command::cargo_bin("pithos")
        .unwrap()
        .current_dir(&primary)
        .env_clear()
        .env("HOME", &home)
        .env("PATH", "/nonexistent")
        .args(["worktree", "trust"])
        .write_stdin("yes\n")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("interactive host terminal"), "{stderr}");
    assert!(!home.join(".config").exists());
    assert!(!primary.join(".pithos").exists());
    assert!(!primary.join(".pithos.d").exists());
}

// A real terminal on a disposable host fixture, not a model or a live grant.
fn trust_terminal(primary: &Path, home: &Path, answer: &[u8]) -> (bool, String) {
    let (mut master, mut slave) = (-1, -1);
    // SAFETY: successful openpty returns two fresh descriptors.
    assert_eq!(
        unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        },
        0
    );
    // SAFETY: the descriptors are now exclusively owned by these Files.
    let (mut term, input) =
        unsafe { (fs::File::from_raw_fd(master), fs::File::from_raw_fd(slave)) };
    // SAFETY: owned descriptors; master must not leak into the CLI.
    assert_ne!(
        unsafe { libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC) },
        -1
    );
    assert_ne!(
        unsafe { libc::fcntl(slave, libc::F_SETFD, libc::FD_CLOEXEC) },
        -1
    );
    assert_ne!(
        unsafe { libc::fcntl(master, libc::F_SETFL, libc::O_NONBLOCK) },
        -1
    );
    let mut child = Command::new(env!("CARGO_BIN_EXE_pithos"))
        .current_dir(primary)
        .env_clear()
        .env("HOME", home)
        .env("PATH", "/nonexistent")
        .args(["worktree", "trust"])
        .stdin(input.try_clone().unwrap())
        .stderr(input.try_clone().unwrap())
        .stdout(input)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut bytes = Vec::new();
    let mut answered = false;
    loop {
        let mut buf = [0; 4096];
        match term.read(&mut buf) {
            Ok(n) => bytes.extend_from_slice(&buf[..n]),
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.raw_os_error() == Some(libc::EIO) => {}
            Err(e) => panic!("fixture terminal: {e}"),
        }
        if !answered && String::from_utf8_lossy(&bytes).contains("[y/N]") {
            term.write_all(answer).unwrap();
            answered = true;
        }
        if let Some(status) = child.try_wait().unwrap() {
            return (
                status.success(),
                String::from_utf8_lossy(&bytes).into_owned(),
            );
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "fixture trust command timed out: {}",
                String::from_utf8_lossy(&bytes)
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn symlinked_host_home_uses_the_same_private_permission_store() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let home = root.join("home");
    let alias = root.join("home-alias");
    let primary = root.join("primary");
    fs::create_dir(&home).unwrap();
    fs::create_dir(&primary).unwrap();
    std::os::unix::fs::symlink(&home, &alias).unwrap();
    git(
        &primary,
        &["init", "--quiet", "--template=", "--initial-branch=main"],
    );
    let (accepted, display) = trust_terminal(&primary, &alias, b"y\n");
    assert!(accepted, "{display}");
    let store = home.join(".config/pithos/worktrees");
    assert_eq!(fs::read_dir(&store).unwrap().count(), 1);
    assert_cmd::Command::cargo_bin("pithos")
        .unwrap()
        .current_dir(&primary)
        .env_clear()
        .env("HOME", &home)
        .env("PATH", "/nonexistent")
        .args(["worktree", "untrust"])
        .assert()
        .success();
    assert_eq!(fs::read_dir(&store).unwrap().count(), 0);
}

#[test]
fn decline_then_trust_then_untrust_changes_only_private_permission_state() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let home = root.join("home");
    let primary = root.join("primary");
    fs::create_dir(&home).unwrap();
    fs::create_dir(&primary).unwrap();
    git(
        &primary,
        &["init", "--quiet", "--template=", "--initial-branch=main"],
    );
    let store = home.join(".config/pithos/worktrees");
    let config = fs::read(primary.join(".git/config")).unwrap();
    let (accepted, display) = trust_terminal(&primary, &home, b"n\n");
    assert!(!accepted, "{display}");
    assert!(
        display.contains("current and future registered worktrees"),
        "{display}"
    );
    assert!(
        display.contains(&primary.display().to_string()),
        "{display}"
    );
    assert!(!store.exists());
    let (accepted, display) = trust_terminal(&primary, &home, b"y\n");
    assert!(accepted, "{display}");
    assert_eq!(fs::read_dir(&store).unwrap().count(), 1);
    assert_cmd::Command::cargo_bin("pithos")
        .unwrap()
        .current_dir(&primary)
        .env_clear()
        .env("HOME", &home)
        .env("PATH", "/nonexistent")
        .args(["worktree", "untrust"])
        .assert()
        .success();
    assert_eq!(fs::read_dir(&store).unwrap().count(), 0);
    assert_eq!(fs::read(primary.join(".git/config")).unwrap(), config);
    assert!(!primary.join(".pithos").exists());
    assert!(!primary.join(".pithos.d").exists());
}
