use super::*;

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn plain_bind_inventory_includes_exact_workspace_and_late_auxiliary_sources() {
    let layout = crate::docker::workspace::PiBinds::new(
        Path::new("/src/api-a"),
        Some(Path::new("/src/api/.git")),
    )
    .unwrap();
    let optional = [
        Bind {
            source: "/private/settings.json".into(),
            target: "/home/pi/.pi/agent/settings.json",
            read_only: false,
        },
        Bind {
            source: "/private/extensions.list".into(),
            target: "/etc/pithos/extensions.list",
            read_only: true,
        },
    ];
    let browser = [
        (
            "/private/client.json".into(),
            "/run/pithos-browser/client.json",
        ),
        ("/private/skills".into(), "/browser-skills"),
    ];
    let plan = plain_host_binds(
        layout,
        &optional,
        &browser,
        Some(Path::new("/private/search.sock")),
    );
    assert_eq!(
        plan.iter()
            .map(|bind| (
                bind.source.to_str().unwrap(),
                bind.destination.to_str().unwrap(),
                bind.writable
            ))
            .collect::<Vec<_>>(),
        vec![
            ("/src/api-a", "/src/api-a", true),
            ("/src/api/.git", "/src/api/.git", true),
            (
                "/private/settings.json",
                "/home/pi/.pi/agent/settings.json",
                true
            ),
            (
                "/private/extensions.list",
                "/etc/pithos/extensions.list",
                false
            ),
            (
                "/private/client.json",
                "/run/pithos-browser/client.json",
                false
            ),
            ("/private/skills", "/browser-skills", false),
            (
                "/private/search.sock",
                crate::web_search::SOCKET_TARGET,
                false
            ),
        ]
    );
}

#[test]
fn legacy_run_keeps_canonical_bind_spelling_for_equivalent_workspace_path() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().canonicalize().unwrap();
    let supplied = format!("{}/", workspace.display());
    let (target, resolved) = validated_workspace(Path::new(&supplied)).unwrap();
    assert_eq!(target, supplied);
    assert_eq!(resolved.as_os_str(), workspace.as_os_str());
    let args = render_run_args(
        "pithos:demo",
        "demo",
        super::super::workspace::PiBinds::new(&resolved, None).unwrap(),
        42,
        &[],
        Default::default(),
        &[],
        None,
    );
    assert!(
        args.windows(2)
            .any(|pair| pair[0] == "-w" && pair[1] == workspace.as_os_str())
    );
    assert!(args.windows(2).any(|pair| pair[0] == "--mount"
        && pair[1] == super::super::workspace::mount(workspace.to_str().unwrap())));
    assert!(args.windows(2).any(|pair| pair[0] == "-e"
        && pair[1] == format!("GIT_CONFIG_VALUE_0={}", workspace.display()).as_str()));
}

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
fn rendered_linked_layout_adds_only_git_and_keeps_workdir_and_git_trust_on_checkout() {
    let linked = Path::new("/src/api-a");
    let git = Path::new("/src/api/.git");
    let layout = crate::docker::workspace::PiBinds::new(linked, Some(git)).unwrap();
    let args = render_run_args(
        "scratch",
        "api-a",
        layout,
        123,
        &[],
        RunEnvironment::default(),
        &[],
        None,
    );
    let binds: Vec<_> = args
        .windows(2)
        .filter(|v| v[0] == "--mount")
        .map(|v| &v[1])
        .collect();
    assert_eq!(
        binds,
        [
            &crate::docker::workspace::mount("/src/api-a"),
            &crate::docker::workspace::mount("/src/api/.git")
        ]
    );
    assert!(args.windows(2).any(|v| v[0] == "-w" && v[1] == linked));
    assert!(args.iter().any(|a| a == "GIT_CONFIG_VALUE_0=/src/api-a"));
    assert!(!args.iter().any(|a| a == "GIT_CONFIG_VALUE_0=/src/api/.git"));
    assert!(
        args.windows(2).any(|v| v[0] == "-e"
            && v[1] == r#"PITHOS_LINKED_GIT_LAYOUT=["/src/api-a","/src/api/.git"]"#)
    );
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
