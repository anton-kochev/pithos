use super::*;

#[test]
fn initialization_mounts_only_home_without_host_environment_or_tty() {
    let args = initialize_home_args("pithos:demo", "pithos-home-demo");
    assert_eq!(
        args[..12],
        [
            "run",
            "--rm",
            "--network",
            "none",
            "--user",
            "0:0",
            "--entrypoint",
            "/usr/bin/python3",
            "-v",
            "pithos-home-demo:/home/pi",
            "pithos:demo",
            "-c"
        ]
    );
    assert_eq!(args.len(), 13);
    assert_eq!(args[12], include_str!("../initialize_home.py"));
}

/// Requires a Docker daemon and an existing base image. No registry pull is
/// performed by the test itself; set PITHOS_TEST_IMAGE to a locally built image.
#[test]
#[ignore = "requires Docker and a Pithos base image"]
fn docker_home_initialization_repairs_and_preserves_nested_sessions() {
    let image = std::env::var("PITHOS_TEST_IMAGE")
        .unwrap_or_else(|_| "ghcr.io/anton-kochev/pithos:base".into());
    let project = format!("home-regression-{}", std::process::id());
    let volume = format!("pithos-home-{project}");
    struct Cleanup(String);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = Command::new("docker")
                .args(["volume", "rm", "-f", &self.0])
                .output();
        }
    }
    let _cleanup = Cleanup(volume.clone());
    let sessions = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Explicit test-fixture ownership, never a production host mutation.
        std::fs::set_permissions(sessions.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::write(sessions.path().join("sentinel"), "retained").unwrap();
    let home = format!("{volume}:/home/pi");
    let run_shell = |script: &str| {
        let output = Command::new("docker")
            .args([
                "run",
                "--rm",
                "--network",
                "none",
                "--user",
                "0:0",
                "--entrypoint",
                "sh",
                "-v",
                &home,
                &image,
                "-ec",
                script,
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    for attempt in 0..3 {
        if attempt == 1 {
            // After fresh startup, reproduce the reported broken volume and
            // retain a private file whose ownership must not change.
            run_shell(
                "rm /home/pi/.pi/agent/settings.json; chown 0:0 /home/pi/.pi /home/pi/.pi/agent; chmod 755 /home/pi/.pi /home/pi/.pi/agent; printf secret > /home/pi/.pi/credential-sentinel; chmod 600 /home/pi/.pi/credential-sentinel",
            );
        }
        initialize_home(&image, &project, None).unwrap();
        let mount =
            crate::sessions::bind_mount(sessions.path(), "/home/pi/.pi/agent/sessions").unwrap();
        let output = Command::new("docker").args(["run", "--rm", "--network", "none",
            "--user", "501:20", "-v", &home, "--mount"]).arg(mount)
            .args([&image, "sh", "-ec", "test $(id -u) = 501; test $(id -g) = 20; test -w /home/pi/.pi/agent/settings.json; jq -e 'type == \"object\"' /home/pi/.pi/agent/settings.json; test $(cat /home/pi/.pi/agent/sessions/sentinel) = retained"]).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    run_shell(
        "test $(cat /home/pi/.pi/credential-sentinel) = secret; test $(stat -c %u:%a /home/pi/.pi/credential-sentinel) = 0:600; mv /home/pi/.pi/agent /home/pi/.pi/saved-agent; ln -s saved-agent /home/pi/.pi/agent",
    );
    assert!(initialize_home(&image, &project, None).is_err());
    run_shell("test -L /home/pi/.pi/agent; test -f /home/pi/.pi/saved-agent/settings.json");
    assert_eq!(
        std::fs::read_to_string(sessions.path().join("sentinel")).unwrap(),
        "retained"
    );
}

#[test]
fn container_session_dir_preserves_explicit_pi_option() {
    let mut args = assemble_run_args(
        "pithos:demo",
        "demo",
        Path::new("/tmp/demo"),
        None,
        None,
        RunEnvironment::default(),
        &["pi".into(), "--session-dir".into(), "/custom".into()],
    );
    insert_session_dir(
        &mut args,
        Path::new("/tmp/a space,comma:colon/.pi/sessions"),
        "/tmp/demo",
    );
    assert_eq!(
        args[1..3],
        [
            "-e",
            "PI_CODING_AGENT_SESSION_DIR=/tmp/a space,comma:colon/.pi/sessions/--tmp-demo--"
        ]
    );
    assert_eq!(&args[args.len() - 3..], ["pi", "--session-dir", "/custom"]);
}

#[test]
fn assemble_run_args_emits_core_flags() {
    let args = assemble_run_args(
        "pithos:demo",
        "demo",
        Path::new("/tmp/x"),
        None,
        None,
        RunEnvironment::default(),
        &[],
    );
    assert!(args.contains(&OsString::from("--rm")));
    assert!(args.contains(&OsString::from("-it")));
    assert!(!args.contains(&OsString::from("--init")));
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--user" && w[1] == "501:20")
    );
    assert_eq!(args.last(), Some(&OsString::from("pithos:demo")));
}

#[test]
fn assemble_run_args_enables_truecolor_in_container() {
    let args = assemble_run_args(
        "pithos:demo",
        "demo",
        Path::new("/tmp/x"),
        None,
        None,
        RunEnvironment::default(),
        &[],
    );
    assert!(
        args.windows(2)
            .any(|w| w[0] == "-e" && w[1] == "COLORTERM=truecolor"),
        "missing -e COLORTERM=truecolor pair in {args:?}"
    );
}

#[test]
fn assemble_run_args_names_container_and_hostname_from_project_and_pid() {
    let pid = std::process::id();
    let args = assemble_run_args(
        "pithos:demo",
        "demo",
        Path::new("/tmp/x"),
        None,
        None,
        RunEnvironment::default(),
        &[],
    );
    let expected_name = format!("pithos-demo-{pid}");
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--name" && w[1] == *expected_name.as_str()),
        "missing --name pithos-demo-<pid> pair in {args:?}"
    );
    let holder = holder_network_options("demo", RunEnvironment::default());
    assert_eq!(holder, ["--hostname", "pithos-demo"]);
    if GUARDED {
        // Pi's container joins its holder, which carries the hostname.
        let network = format!("container:pithos-demo-{pid}-net");
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--network" && w[1] == *network.as_str()),
            "missing --network {network} in {args:?}"
        );
        assert!(!args.iter().any(|arg| arg == "--hostname"));
    } else {
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--hostname" && w[1] == "pithos-demo"),
            "missing --hostname pithos-demo pair in {args:?}"
        );
    }
}

#[test]
fn assemble_run_args_mounts_the_workspace_at_its_host_path_and_works_there() {
    // Same path inside and out: build outputs, caches and error messages that
    // carry absolute paths stay valid on both sides of the mount.
    for (host, mount) in [
        (
            "/tmp/demo-ws",
            "type=bind,\"source=/tmp/demo-ws\",\"target=/tmp/demo-ws\"",
        ),
        (
            "/Users/a b/x,y:z\"q",
            "type=bind,\"source=/Users/a b/x,y:z\"\"q\",\"target=/Users/a b/x,y:z\"\"q\"",
        ),
    ] {
        let args = assemble_run_args(
            "pithos:demo",
            "demo",
            Path::new(host),
            None,
            None,
            RunEnvironment::default(),
            &[],
        );
        assert!(
            args.windows(2).any(|w| w[0] == "--mount" && w[1] == mount),
            "missing same-path workspace mount in {args:?}"
        );
        assert!(
            args.windows(2).any(|w| w[0] == "-w" && w[1] == host),
            "missing -w {host} in {args:?}"
        );
        assert!(
            args.iter()
                .all(|a| !a.to_string_lossy().contains("/workspace")),
            "no fixed /workspace target may remain: {args:?}"
        );
        // Git refuses repositories owned by another UID; trust exactly this one.
        for pair in [
            ["-e", "GIT_CONFIG_COUNT=1"],
            ["-e", "GIT_CONFIG_KEY_0=safe.directory"],
        ] {
            assert!(
                args.windows(2).any(|w| w[0] == pair[0] && w[1] == pair[1]),
                "{pair:?} in {args:?}"
            );
        }
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-e" && w[1] == format!("GIT_CONFIG_VALUE_0={host}").as_str()),
            "missing safe.directory value in {args:?}"
        );
    }
}

#[test]
fn assemble_run_args_binds_named_home_volume() {
    let args = assemble_run_args(
        "pithos:demo",
        "demo",
        Path::new("/tmp/x"),
        None,
        None,
        RunEnvironment::default(),
        &[],
    );
    assert!(
        args.windows(2)
            .any(|w| w[0] == "-v" && w[1] == "pithos-home-demo:/home/pi"),
        "missing home-volume bind in {args:?}"
    );
}

#[test]
fn assemble_run_args_every_dash_v_is_followed_by_a_bind_spec() {
    let td = tempfile::tempdir().unwrap();
    let cfg = td.path().join("pi-config");
    std::fs::create_dir_all(&cfg).unwrap();
    std::fs::write(cfg.join("settings.json"), "{}").unwrap();
    std::fs::create_dir_all(cfg.join("skills")).unwrap();
    std::fs::create_dir_all(cfg.join("prompts")).unwrap();
    std::fs::create_dir_all(cfg.join("themes")).unwrap();

    let args = assemble_run_args(
        "pithos:demo",
        "demo",
        Path::new("/tmp/x"),
        Some(td.path()),
        None,
        RunEnvironment::default(),
        &[],
    );
    for (i, arg) in args.iter().enumerate() {
        if arg == "-v" {
            assert!(i + 1 < args.len(), "dangling -v at index {i} in {args:?}");
            let spec = &args[i + 1];
            assert!(!spec.is_empty(), "empty bind spec after -v at index {i}");
            assert!(
                spec.to_string_lossy().contains(':'),
                "bind spec {spec:?} after -v at index {i} missing ':' separator"
            );
        }
    }
}

#[test]
fn assemble_run_args_does_not_import_workspace_env_file() {
    let td = tempfile::tempdir().unwrap();
    let command = vec![
        "app".to_string(),
        "--env-file".to_string(),
        "manual.env".to_string(),
    ];
    let commands = [Vec::new(), command.clone(), tmux_wrap(&command)];

    for present in [false, true] {
        if present {
            std::fs::write(
                td.path().join(".env"),
                "PITHOS_TEST_SECRET=synthetic-canary-value\n",
            )
            .unwrap();
        }
        for cmd in &commands {
            let args = assemble_run_args(
                "pithos:demo",
                "demo",
                td.path(),
                None,
                None,
                RunEnvironment::default(),
                cmd,
            );
            let image = args.iter().position(|arg| arg == "pithos:demo").unwrap();
            let options = &args[..image];
            assert!(!options.contains(&OsString::from("--env-file")));
            let environment: Vec<_> = options
                .windows(2)
                .filter(|pair| pair[0] == "-e" || pair[0] == "--env")
                .map(|pair| pair[1].to_string_lossy().into_owned())
                .collect();
            let workspace = td.path().to_str().unwrap();
            let mut expected_env = vec!["COLORTERM=truecolor".to_string()];
            expected_env.extend(crate::docker::workspace::git_safe_directory(workspace));
            assert_eq!(environment, expected_env);
            assert!(args.iter().all(|arg| {
                let text = arg.to_string_lossy();
                !text.contains("PITHOS_TEST_SECRET") && !text.contains("synthetic-canary-value")
            }));
            // A caller's --env-file is an opaque application argument, not a
            // Docker option. Preserve it, including through the tmux wrapper.
            let expected: Vec<OsString> = cmd.iter().map(OsString::from).collect();
            assert_eq!(&args[image + 1..], expected);
        }
    }
}

#[test]
fn assemble_run_args_binds_only_existing_layer3_items() {
    let td = tempfile::tempdir().unwrap();
    let cfg = td.path().join("pi-config");
    std::fs::create_dir_all(cfg.join("skills")).unwrap();
    std::fs::create_dir_all(cfg.join("prompts")).unwrap();

    let args = assemble_run_args(
        "pithos:demo",
        "demo",
        Path::new("/tmp/x"),
        Some(td.path()),
        None,
        RunEnvironment::default(),
        &[],
    );

    let skills_bind = format!(
        "type=bind,\"source={}/pi-config/skills\",target=/home/pi/.pi/agent/skills,consistency=cached",
        td.path().display()
    );
    let prompts_bind = format!(
        "type=bind,\"source={}/pi-config/prompts\",target=/home/pi/.pi/agent/prompts,consistency=cached",
        td.path().display()
    );
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--mount" && w[1] == skills_bind.as_str()),
        "missing skills bind in {args:?}"
    );
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--mount" && w[1] == prompts_bind.as_str()),
        "missing prompts bind in {args:?}"
    );
    assert!(
        !args
            .iter()
            .any(|a| a.to_string_lossy().contains("settings.json")),
        "settings.json bind should be absent when file does not exist: {args:?}"
    );
    assert!(
        !args.iter().any(|a| a.to_string_lossy().contains("themes")),
        "themes bind should be absent when dir does not exist: {args:?}"
    );

    let args_none = assemble_run_args(
        "pithos:demo",
        "demo",
        Path::new("/tmp/x"),
        None,
        None,
        RunEnvironment::default(),
        &[],
    );
    assert!(
        !args_none
            .iter()
            .any(|a| a.to_string_lossy().contains("/pi-config/")),
        "no pi-config binds expected when pithos_repo is None: {args_none:?}"
    );
}

#[test]
fn assemble_run_args_appends_cmd_after_image_tag() {
    let cmd: Vec<String> = vec!["bash".into(), "-c".into(), "echo hi".into()];
    let args = assemble_run_args(
        "pithos:proj",
        "proj",
        Path::new("/work"),
        None,
        None,
        RunEnvironment::default(),
        &cmd,
    );
    let n = args.len();
    assert!(n >= 4);
    assert_eq!(args[n - 3], OsString::from("bash"));
    assert_eq!(args[n - 2], OsString::from("-c"));
    assert_eq!(args[n - 1], OsString::from("echo hi"));
    assert_eq!(args[n - 4], OsString::from("pithos:proj"));
}

#[test]
fn assemble_run_args_omits_cmd_when_empty() {
    let args = assemble_run_args(
        "pithos:proj",
        "proj",
        Path::new("/work"),
        None,
        None,
        RunEnvironment::default(),
        &[],
    );
    assert_eq!(args.last(), Some(&OsString::from("pithos:proj")));
}

#[test]
fn docker_run_command_supplies_clipboard_url_through_child_environment() {
    let command = docker_run_command(
        &[OsString::from("run")],
        Some("http://host.docker.internal:49152/token"),
    );
    let value = command
        .get_envs()
        .find(|(key, _)| *key == "PITHOS_CLIPBOARD_URL")
        .and_then(|(_, value)| value);
    assert_eq!(
        value,
        Some(std::ffi::OsStr::new(
            "http://host.docker.internal:49152/token"
        ))
    );
}

#[test]
fn assemble_run_args_inherits_clipboard_bridge_url_without_exposing_value() {
    let args = assemble_run_args(
        "pithos:proj",
        "proj",
        Path::new("/work"),
        None,
        None,
        RunEnvironment {
            host_ports: &[49152],
            clipboard_url: Some("http://host.docker.internal:49152/token"),
            clipboard_shim: Some(Path::new("/tmp/pithos-xclip")),
            browser: None,
            github_push_branches: None,
            ..RunEnvironment::default()
        },
        &[],
    );
    assert!(
        args.windows(2)
            .any(|w| { w[0] == "-e" && w[1] == "PITHOS_CLIPBOARD_URL" }),
        "missing inherited PITHOS_CLIPBOARD_URL env in {args:?}"
    );
    assert!(
        args.iter()
            .all(|arg| !arg.to_string_lossy().contains("49152/token")),
        "clipboard bearer token leaked into docker argv: {args:?}"
    );
    assert!(
        args.windows(2).any(|w| w
            == [
                "--mount",
                "type=bind,\"source=/tmp/pithos-xclip\",target=/usr/local/bin/xclip,readonly"
            ]),
        "missing clipboard shim bind in {args:?}"
    );
    if cfg!(target_os = "linux") {
        // The holder owns the namespace, so the mapping lives on it.
        let holder = holder_network_options(
            "proj",
            RunEnvironment {
                clipboard_url: Some("http://host.docker.internal:49152/token"),
                ..RunEnvironment::default()
            },
        );
        assert!(
            holder
                .windows(2)
                .any(|w| { w[0] == "--add-host" && w[1] == "host.docker.internal:host-gateway" }),
            "missing host-gateway mapping in {holder:?}"
        );
        assert!(!args.iter().any(|arg| arg == "--add-host"));
    }
}

// tmux_wrap — named-session observability wrapper

#[test]
fn tmux_wrap_empty_cmd_materializes_pi_launch_argv() {
    // Arrange
    let cmd: Vec<String> = vec![];

    // Act
    let wrapped = tmux_wrap(&cmd);

    // Assert
    assert_eq!(
        wrapped,
        vec![
            "tmux".to_string(),
            "new-session".to_string(),
            "-A".to_string(),
            "-s".to_string(),
            "pithos".to_string(),
            "/usr/local/bin/pi-launch".to_string(),
        ]
    );
}

#[test]
fn tmux_wrap_single_cmd_appends_verbatim() {
    // Arrange
    let cmd: Vec<String> = vec!["bash".into()];

    // Act
    let wrapped = tmux_wrap(&cmd);

    // Assert
    assert_eq!(
        wrapped,
        vec![
            "tmux".to_string(),
            "new-session".to_string(),
            "-A".to_string(),
            "-s".to_string(),
            "pithos".to_string(),
            "bash".to_string(),
        ]
    );
}

#[test]
fn tmux_wrap_multi_arg_cmd_appends_all_verbatim() {
    // Arrange
    let cmd: Vec<String> = vec!["bash".into(), "-lc".into(), "echo hi".into()];

    // Act
    let wrapped = tmux_wrap(&cmd);

    // Assert
    assert_eq!(
        wrapped,
        vec![
            "tmux".to_string(),
            "new-session".to_string(),
            "-A".to_string(),
            "-s".to_string(),
            "pithos".to_string(),
            "bash".to_string(),
            "-lc".to_string(),
            "echo hi".to_string(),
        ]
    );
}

// assemble_build_args — argv shape for `docker build`

#[test]
fn assemble_run_args_mounts_extensions_manifest_when_file_exists() {
    // Arrange
    let td = tempfile::tempdir().unwrap();
    let manifest = td.path().join("extensions.list");
    std::fs::write(&manifest, "dotnet\nrust\n").unwrap();

    // Act
    let args = assemble_run_args(
        "pithos:demo",
        "demo",
        Path::new("/tmp/x"),
        None,
        Some(&manifest),
        RunEnvironment::default(),
        &[],
    );

    // Assert
    let expected_bind = format!(
        "type=bind,\"source={}\",target=/etc/pithos/extensions.list,readonly",
        manifest.display()
    );
    assert!(
        args.windows(2)
            .any(|w| w[0] == "--mount" && w[1] == expected_bind.as_str()),
        "missing extensions-manifest bind in {args:?}"
    );
}

#[test]
fn assemble_run_args_omits_extensions_manifest_when_file_missing() {
    // Arrange
    // Path is well-formed but the file does not exist — probe must
    // skip the mount silently (mirrors the pi-config item behavior).
    let td = tempfile::tempdir().unwrap();
    let manifest = td.path().join("nope.list");
    assert!(!manifest.exists());

    // Act
    let args = assemble_run_args(
        "pithos:demo",
        "demo",
        Path::new("/tmp/x"),
        None,
        Some(&manifest),
        RunEnvironment::default(),
        &[],
    );

    // Assert
    assert!(
        !args
            .iter()
            .any(|a| a.to_string_lossy().contains("/etc/pithos/extensions.list")),
        "extensions-manifest bind should be absent when file does not exist: {args:?}"
    );
}

fn render_with_shared_git(shared_git: Option<&str>) -> Vec<OsString> {
    render_run_args(
        "pithos:demo",
        "demo",
        Path::new("/src/api-a"),
        1,
        &[],
        RunEnvironment::default(),
        &[],
        None,
        shared_git,
        None,
    )
}

#[test]
fn render_run_args_mounts_shared_git_right_after_the_workspace() {
    let args = render_with_shared_git(Some("/src/api/.git"));
    let at = args
        .iter()
        .position(|a| *a == super::super::workspace::mount("/src/api-a"))
        .expect("workspace mount");
    assert_eq!(
        args[at + 1..at + 3],
        [
            OsString::from("--mount"),
            super::super::workspace::mount("/src/api/.git")
        ]
    );
    assert!(
        args.windows(2).any(|w| w[0] == "-e"
            && w[1] == r#"PITHOS_LINKED_GIT_LAYOUT=["/src/api-a","/src/api/.git"]"#),
        "missing layout env in {args:?}"
    );
}

#[test]
fn render_run_args_without_shared_git_adds_nothing() {
    let args = render_with_shared_git(None);
    assert!(
        !args
            .iter()
            .any(|a| a.to_string_lossy().contains("/src/api/.git")
                || a.to_string_lossy().contains("PITHOS_LINKED_GIT_LAYOUT")),
        "{args:?}"
    );
    assert_eq!(args.iter().filter(|a| *a == "--mount").count(), 1);
}

#[test]
fn render_run_args_drops_capabilities_and_sets_no_new_privileges() {
    let args = render_with_shared_git(None);
    assert!(
        args.iter().any(|a| a == "--cap-drop=ALL"),
        "missing --cap-drop=ALL in {args:?}"
    );
    assert!(
        args.iter().any(|a| a == "--security-opt=no-new-privileges"),
        "missing --security-opt=no-new-privileges in {args:?}"
    );
}

#[test]
fn render_run_args_for_clone_mounts_named_volume_and_uses_clone_container_name() {
    let clone = super::super::clone::CloneMount {
        id: "a7f3c91b",
        volume: "pithos-clone-demo-a7f3c91b",
    };
    let args = render_run_args(
        "pithos:demo",
        "demo",
        Path::new("/src/demo"),
        1,
        &[],
        RunEnvironment::default(),
        &[],
        Some("pithos-demo-clone-a7f3c91b-net"),
        None,
        Some(clone),
    );
    let strs: Vec<_> = args.iter().map(|a| a.to_string_lossy()).collect();
    assert!(
        strs.windows(2)
            .any(|w| w == ["--name", "pithos-demo-clone-a7f3c91b"]),
        "missing clone container name in {strs:?}"
    );
    assert!(
        strs.iter().any(|a| a.contains("type=volume")
            && a.contains("source=pithos-clone-demo-a7f3c91b")
            && a.contains("target=/src/demo")),
        "missing clone volume mount in {strs:?}"
    );
    assert!(
        !strs
            .iter()
            .any(|a| a.contains("type=bind") && a.contains("source=/src/demo")),
        "host checkout must not be bind-mounted in clone mode: {strs:?}"
    );
}

#[test]
fn personal_instructions_mount_read_only_as_global_agents_file_only_when_present() {
    let home = tempfile::tempdir().unwrap();
    assert!(personal_instructions(Some(home.path())).is_none());
    assert!(personal_instructions(None).is_none());
    assert!(personal_instructions(Some(Path::new("relative"))).is_none());

    let file = home.path().join(PERSONAL_INSTRUCTIONS);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "# My rules\n").unwrap();
    let bind = personal_instructions(Some(home.path())).unwrap();
    assert_eq!(bind.source, file);
    assert_eq!(bind.target, "/home/pi/.pi/agent/AGENTS.md");
    assert!(bind.read_only);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn git_config_values_stay_out_of_the_docker_argv() {
    let mut args: Vec<OsString> = [
        "run",
        "-e",
        "GIT_CONFIG_COUNT=1",
        "-e",
        "GIT_CONFIG_KEY_0=safe.directory",
        "-e",
        "GIT_CONFIG_VALUE_0=/w",
        "img",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    let mut env = Vec::new();
    let pairs = vec![
        (
            "http.https://github.com/.proxy".to_string(),
            "http://pithos:SECRET@h:1".to_string(),
        ),
        (
            "url.https://github.com/.insteadOf".to_string(),
            "git@github.com:".to_string(),
        ),
    ];
    append_git_config(&mut args, &mut env, &pairs);
    assert!(
        args.iter()
            .all(|arg| !arg.to_string_lossy().contains("SECRET")),
        "{args:?}"
    );
    assert!(
        args.windows(2).any(|w| w == ["-e", "GIT_CONFIG_COUNT"]),
        "{args:?}"
    );
    assert!(
        args.windows(2).any(|w| w == ["-e", "GIT_CONFIG_VALUE_1"]),
        "{args:?}"
    );
    assert!(
        args.windows(2).any(|w| w == ["-e", "GIT_CONFIG_KEY_2"]),
        "{args:?}"
    );
    assert!(
        args.iter()
            .any(|arg| arg == "GIT_CONFIG_KEY_0=safe.directory")
    );
    assert!(env.contains(&("GIT_CONFIG_COUNT".into(), "3".into())));
    assert!(env.contains(&(
        "GIT_CONFIG_VALUE_1".into(),
        "http://pithos:SECRET@h:1".into()
    )));
    assert!(env.contains(&(
        "GIT_CONFIG_KEY_2".into(),
        "url.https://github.com/.insteadOf".into()
    )));
    assert_eq!(args.last().map(|a| a.to_str().unwrap()), Some("img"));

    let mut untouched = args.clone();
    append_git_config(&mut untouched, &mut env, &[]);
    assert_eq!(untouched, args);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn egress_mounts_pithos_readonly_in_bind_and_clone_modes_and_keeps_tokens_out_of_argv() {
    let egress = crate::config::EgressConfig::default();
    let env_with_egress = RunEnvironment {
        egress: Some(&egress),
        ..RunEnvironment::default()
    };

    // Normal bind-mount mode: workspace bind followed by readonly .pithos bind.
    let bind_args = render_run_args(
        "pithos:demo",
        "demo",
        Path::new("/src/demo"),
        1,
        &[],
        env_with_egress,
        &[],
        Some("pithos-demo-1-net"),
        None,
        None,
    );
    let ro_mount = "type=bind,\"source=/src/demo/.pithos\",\"target=/src/demo/.pithos\",readonly";
    assert!(
        bind_args
            .windows(2)
            .any(|w| w[0] == "--mount" && w[1] == ro_mount),
        "missing readonly .pithos mount in bind mode: {bind_args:?}"
    );

    // Clone mode: clone volume mount followed by readonly host .pithos bind.
    let clone = crate::docker::clone::CloneMount {
        id: "a7f3c91b",
        volume: "pithos-clone-demo-a7f3c91b",
    };
    let clone_args = render_run_args(
        "pithos:demo",
        "demo",
        Path::new("/src/demo"),
        1,
        &[],
        env_with_egress,
        &[],
        Some("pithos-demo-clone-a7f3c91b-net"),
        None,
        Some(clone),
    );
    assert!(
        clone_args
            .windows(2)
            .any(|w| w[0] == "--mount" && w[1] == ro_mount),
        "missing readonly .pithos mount in clone mode: {clone_args:?}"
    );

    // Mode off: no .pithos readonly mount.
    let off_args = render_run_args(
        "pithos:demo",
        "demo",
        Path::new("/src/demo"),
        1,
        &[],
        RunEnvironment::default(),
        &[],
        Some("pithos-demo-1-net"),
        None,
        None,
    );
    assert!(
        !off_args.iter().any(|a| a == ro_mount),
        "unexpected .pithos mount when egress is off: {off_args:?}"
    );

    // Egress env attachment passes only variable names in docker argv, never
    // proxy tokens, across both standalone and LLM-shared modes.
    let mut args = vec![OsString::from("run"), OsString::from("img")];
    let vars = vec![
        (
            "HTTPS_PROXY".to_string(),
            "http://pithos:SECRET_TOKEN_CANARY@host.docker.internal:12345".to_string(),
        ),
        (
            "https_proxy".to_string(),
            "http://pithos:SECRET_TOKEN_CANARY@host.docker.internal:12345".to_string(),
        ),
        (
            "NO_PROXY".to_string(),
            "localhost,127.0.0.1,::1,host.docker.internal".to_string(),
        ),
        (
            "no_proxy".to_string(),
            "localhost,127.0.0.1,::1,host.docker.internal".to_string(),
        ),
    ];
    attach_env_names(&mut args, &vars);
    assert!(
        args.iter()
            .all(|a| !a.to_string_lossy().contains("SECRET_TOKEN_CANARY")),
        "proxy token leaked into docker argv: {args:?}"
    );
    for key in ["HTTPS_PROXY", "https_proxy", "NO_PROXY", "no_proxy"] {
        assert!(
            args.windows(2).any(|w| w == ["-e", key]),
            "missing -e {key} in {args:?}"
        );
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn llm_and_egress_combinations_select_single_port_or_standalone_cleanly() {
    use crate::egress_proxy::PreparedEgress;
    let workspace = tempfile::tempdir().unwrap();
    let cfg = crate::config::EgressConfig::default();

    // (LLM=off, Egress=on): standalone proxy owns its own port and proxy URL.
    let prepared_standalone =
        PreparedEgress::prepare_for_test(&cfg, &[], &[], false, workspace.path()).unwrap();
    let standalone = prepared_standalone.start_standalone().unwrap();
    assert!(standalone.is_standalone());
    let standalone_port = standalone.host_port().expect("standalone port");
    let standalone_env = standalone.environment(None);
    assert!(standalone_env.iter().any(|(k, v)| {
        k == "HTTPS_PROXY" && v.ends_with(&format!("@host.docker.internal:{standalone_port}"))
    }));
    assert!(
        standalone_env
            .iter()
            .any(|(k, v)| k == "PITHOS_EGRESS_STATUS" && v == "ready")
    );

    // (LLM=on, Egress=on): shared with LLM broker -> no second port; env uses
    // the LLM broker's proxy URL.
    let prepared_shared =
        PreparedEgress::prepare_for_test(&cfg, &[], &["auth.openai.com"], false, workspace.path())
            .unwrap();
    let shared = prepared_shared.into_shared_with_llm();
    assert!(!shared.is_standalone());
    assert_eq!(shared.host_port(), None);
    let llm_url = "http://pithos:LLM_TOKEN@host.docker.internal:55555";
    let shared_env = shared.environment(Some(llm_url));
    assert!(
        shared_env
            .iter()
            .any(|(k, v)| k == "HTTPS_PROXY" && v == llm_url)
    );
    assert!(
        shared_env
            .iter()
            .any(|(k, v)| k == "NO_PROXY" && v.contains("host.docker.internal"))
    );
    assert!(
        shared_env
            .iter()
            .any(|(k, v)| k == "PITHOS_EGRESS_STATUS" && v == "ready")
    );
}
