//! Complete explicit mount plan for a future plain split-create owner.
use super::{Bind, plain_host_binds};
use crate::{
    docker::{
        managed::VolumeName,
        mount_plan::{BindMount, MountPlan, VolumeMount, absolute},
        selection::plain::PlainEngine,
        workspace::PiBinds,
    },
    lifecycle::Supervisor,
    worktree_trust::{
        admission::{AdmissionTxn, EngineOrigin, ReservedPi},
        mounts::HostBind,
        transition::TransitionGate,
    },
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    ffi::OsString,
    io,
    path::{Path, PathBuf},
};

fn refused() -> io::Error {
    io::Error::other("plain container mount inventory is not the admitted plan")
}

pub(super) use crate::docker::mount_plan::VolumeObservation as PlainHomeVolume;

impl PlainHomeVolume {
    pub(super) fn inspect(
        engine: &mut PlainEngine,
        supervisor: &mut Supervisor,
        name: &VolumeName,
    ) -> io::Result<Self> {
        let bytes = engine.query(
            supervisor,
            ["volume", "inspect", "--format", Self::FORMAT, name.as_str()],
        )?;
        Self::parse(&bytes, name)
    }
}

pub(super) struct ActiveMounts {
    mounts: MountPlan,
    same_path_count: usize,
    home: VolumeName,
}

impl ActiveMounts {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn reserve_for_launch(
        gate: &TransitionGate,
        workspace: &Path,
        pi_args: Option<&[String]>,
        optional: &[Bind],
        browser: &[(PathBuf, &'static str)],
        web_socket: Option<&Path>,
        home: VolumeName,
        origin: EngineOrigin,
        controls: &[PathBuf],
    ) -> io::Result<(Self, ReservedPi)> {
        let txn = AdmissionTxn::open_active(gate)?;
        txn.recover_released_prepared()?;
        // Same host-side classification as run_inner. A raw command that
        // happens to execute Pi is not a normal Pithos Pi launch.
        let admission = if pi_args.is_some() {
            txn.select_pi(workspace)?
        } else {
            txn.select_ordinary_workspace(workspace)?
        };
        let layout = PiBinds::new(workspace, admission.common()).map_err(io::Error::other)?;
        let plan = Self::new(layout, optional, browser, web_socket, home)?;
        plan.protect_sources(gate, controls)?;
        let binds = plan.mounts.host_binds().cloned().collect::<Vec<_>>();
        let mut controls = controls.to_vec();
        controls.push(std::env::current_exe()?);
        controls.extend(crate::web_search::dynamic_control_paths()?);
        controls.extend(
            binds
                .iter()
                .filter(|b| !b.writable)
                .map(|b| b.source.clone()),
        );
        let reserved = admission.reserve_with_controls(&binds, origin, &controls)?;
        Ok((plan, reserved))
    }

    fn protect_sources(&self, gate: &TransitionGate, controls: &[PathBuf]) -> io::Result<()> {
        gate.protect_bind_sources(self.mounts.host_binds().map(|b| b.source.as_path()))?;
        crate::web_search::guard_mounts(
            self.mounts
                .host_binds()
                .filter(|b| b.writable)
                .map(|b| b.source.as_path()),
        )
        .map_err(io::Error::other)?;
        let executable = std::env::current_exe()?;
        for (index, bind) in self
            .mounts
            .host_binds()
            .enumerate()
            .filter(|(_, b)| b.writable)
        {
            for control in controls.iter().chain(std::iter::once(&executable)) {
                disjoint_source(&bind.source, control)?;
            }
            for (other_index, other) in self.mounts.host_binds().enumerate() {
                // The sole planned nested location is trusted primary/.git.
                // Auxiliary sources must not be exposed via a writable view.
                if index != other_index
                    && (index >= self.same_path_count || other_index >= self.same_path_count)
                {
                    disjoint_source(&bind.source, &other.source)?;
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn create_args(
        &self,
        image: &crate::docker::managed::ImmutableImageId,
        project: &str,
        pid: u32,
        claim: &str,
        environment: super::RunEnvironment<'_>,
        cmd: &[String],
        holder: Option<&str>,
    ) -> io::Result<Vec<OsString>> {
        if !crate::broker::resources::full_id(claim)
            || self.home.as_str() != format!("pithos-home-{project}")
        {
            return Err(refused());
        }
        let layout = self.layout()?;
        // Unlike legacy docker run, retain creation until exact inspection
        // and removal have been independently confirmed by the host owner.
        let prefix = vec![
            "create".into(),
            "--pull=never".into(),
            "--restart=no".into(),
            "--label".into(),
            format!("dev.pithos.mount-claim={claim}").into(),
        ];
        Ok(super::render_container_args(
            prefix,
            image.as_str(),
            project,
            layout,
            pid,
            &self.args()?,
            environment,
            cmd,
            holder,
        ))
    }

    pub(super) fn layout(&self) -> io::Result<PiBinds<'_>> {
        let mut binds = self.mounts.host_binds();
        let workspace = &binds.next().ok_or_else(refused)?.destination;
        let common = if self.same_path_count == 2 {
            Some(binds.next().ok_or_else(refused)?.destination.as_path())
        } else {
            None
        };
        PiBinds::new(workspace, common).map_err(|_| refused())
    }

    fn new(
        layout: PiBinds<'_>,
        optional: &[Bind],
        browser: &[(std::path::PathBuf, &'static str)],
        web_socket: Option<&Path>,
        home: VolumeName,
    ) -> io::Result<Self> {
        let mut binds = plain_host_binds(layout, optional, browser, web_socket);
        let same_path_count = layout.targets().count();
        for (index, bind) in binds.iter_mut().enumerate() {
            bind.source = bind.source.canonicalize()?;
            absolute(&bind.source)?;
            absolute(&bind.destination)?;
            if index < same_path_count && bind.source.as_os_str() != bind.destination.as_os_str() {
                return Err(refused());
            }
        }
        let planned = binds
            .into_iter()
            .enumerate()
            .map(|(index, bind)| BindMount {
                cached: bind.writable && index >= same_path_count,
                bind,
            })
            .collect();
        let mounts = MountPlan::new(
            planned,
            vec![VolumeMount {
                name: home.clone(),
                target: "/home/pi".into(),
                writable: true,
                nocopy: false,
            }],
            BTreeMap::new(),
            vec![],
        )?;
        Ok(Self {
            mounts,
            same_path_count,
            home,
        })
    }

    fn args(&self) -> io::Result<Vec<OsString>> {
        self.mounts.args()
    }

    /// Compare both inventories, not just the visible host binds. Unexpected
    /// image volumes, legacy bind expressions and alternate volume mounts are
    /// not part of this plan. The caller must bracket creation with matching
    /// inspections of the supported local home volume on the original engine.
    pub(super) fn observe(
        &self,
        container: &Value,
        volume: &PlainHomeVolume,
    ) -> io::Result<(Vec<HostBind>, Vec<HostBind>)> {
        self.mounts.observe(container, std::slice::from_ref(volume))
    }
}

fn disjoint_source(writable: &Path, control: &Path) -> io::Result<()> {
    use crate::docker::workspace::covers;
    absolute(control)?;
    fn check(a: &Path, b: &Path) -> io::Result<()> {
        if a.starts_with(b) || covers(a, b)? {
            return Err(io::Error::other(
                "writable plain bind overlaps a private host source",
            ));
        }
        match covers(b, a) {
            Ok(true) => Err(io::Error::other(
                "writable plain bind overlaps a private host source",
            )),
            Ok(false) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
    check(writable, control)?;
    match control.canonicalize() {
        Ok(resolved) => check(writable, &resolved),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{fs, path::PathBuf};

    #[test]
    fn plain_active_home_volume_requires_the_named_local_option_free_volume() {
        let name = VolumeName::new("pithos-home-demo").unwrap();
        let valid = json!({"name":"pithos-home-demo","driver":"local","scope":"local","options":null,"mountpoint":"/var/lib/docker/volumes/demo/_data","created_at":"2026-12-08T01:02:03Z"});
        let check = |value: Value| {
            serde_json::from_value::<PlainHomeVolume>(value).is_ok_and(|v| v.supported(&name))
        };
        assert!(check(valid.clone()));
        let mut empty = valid.clone();
        empty["options"] = json!({});
        assert!(check(empty));
        for (key, replacement) in [
            ("name", json!("another-home")),
            ("driver", json!("other")),
            ("scope", json!("global")),
            ("options", json!({"fixture":"not-empty"})),
            ("mountpoint", json!("relative")),
            ("mountpoint", json!("/var/lib/docker/../other")),
            ("created_at", json!("not\nvalid")),
        ] {
            let mut wrong = valid.clone();
            wrong[key] = replacement;
            assert!(!check(wrong), "unexpected volume metadata: {key}");
        }
        let mut missing = valid.clone();
        missing.as_object_mut().unwrap().remove("options");
        assert!(!check(missing));
    }

    #[test]
    fn plain_active_admission_uses_host_target_and_excludes_private_sources() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let account = root.join("account");
        fs::create_dir(&account).unwrap();
        let gate = TransitionGate::active_fixture(&account).unwrap();
        let primary = root.join("primary");
        let linked = root.join("linked");
        // Real isolated Git registration, no changes to the working repository.
        let git = |cwd: &Path, args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(cwd)
                .env_clear()
                .env("PATH", "/usr/bin:/bin")
                .env("HOME", &account)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "fixture git: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        fs::create_dir(&primary).unwrap();
        git(&primary, &["init", "-q", "--initial-branch=main"]);
        git(
            &primary,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "fixture",
            ],
        );
        git(
            &primary,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "linked",
                linked.to_str().unwrap(),
            ],
        );
        crate::worktree_trust::prepare_active_grant(&gate, &primary)
            .unwrap()
            .grant()
            .unwrap();
        let common = primary.join(".git");
        let origin = EngineOrigin::new([4; 32], "fixture-daemon".into()).unwrap();
        let reserve = |workspace: &Path,
                       pi_args: Option<&[String]>,
                       controls: &[PathBuf],
                       optional: &[Bind]| {
            ActiveMounts::reserve_for_launch(
                &gate,
                workspace,
                pi_args,
                optional,
                &[],
                None,
                VolumeName::new("pithos-home-demo").unwrap(),
                origin.clone(),
                controls,
            )
        };
        // Even an absent custom Docker config path is a protected source path.
        assert!(reserve(&linked, Some(&[]), &[common.join("private-config")], &[]).is_err());
        assert!(reserve(&primary, Some(&[]), std::slice::from_ref(&linked), &[]).is_ok());
        let file = common.join("fixture-aux");
        fs::write(&file, b"fixture").unwrap();
        assert!(
            reserve(
                &linked,
                Some(&[]),
                &[],
                &[Bind {
                    source: file,
                    target: "/etc/pithos/extensions.list",
                    read_only: true
                }]
            )
            .is_err()
        );
        // Raw `-- pi` and raw commands do not use the normal Pi selection.
        let (raw, reserved) = reserve(&linked, None, &[], &[]).unwrap();
        assert_eq!(
            raw.mounts.host_binds().cloned().collect::<Vec<_>>(),
            [HostBind::same_path(&linked)]
        );
        assert_eq!(raw.same_path_count, 1);
        drop(reserved);
        assert!(reserve(&primary, None, &[], &[]).is_err());
        let (normal, reserved) = reserve(&linked, Some(&[]), &[], &[]).unwrap();
        assert_eq!(
            normal.mounts.host_binds().cloned().collect::<Vec<_>>(),
            [HostBind::same_path(&linked), HostBind::same_path(&common)]
        );
        drop(reserved);
    }

    #[test]
    fn plain_active_create_uses_the_same_mount_plan_and_normal_run_identity() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let workspace = root.join("linked");
        let common = root.join("primary/.git");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir_all(&common).unwrap();
        let layout = PiBinds::new(&workspace, Some(&common)).unwrap();
        let plan = ActiveMounts::new(
            layout,
            &[],
            &[],
            None,
            VolumeName::new("pithos-home-demo").unwrap(),
        )
        .unwrap();
        let image =
            crate::docker::managed::ImmutableImageId::new(&format!("sha256:{}", "a".repeat(64)))
                .unwrap();
        let claim = "b".repeat(64);
        let cmd = vec!["pi-launch".to_owned(), "--offline".to_owned()];
        let args = plan
            .create_args(
                &image,
                "demo",
                42,
                &claim,
                super::super::RunEnvironment {
                    clipboard_url: Some("fixture"),
                    ..Default::default()
                },
                &cmd,
                Some("pithos-demo-42-net"),
            )
            .unwrap();
        assert_eq!(args[0], "create");
        assert!(!args.contains(&"--rm".into()));
        assert!(args.contains(&"-it".into()));
        assert!(args.contains(&"--pull=never".into()));
        assert!(args.contains(&"--restart=no".into()));
        for (flag, value) in [
            ("--name", "pithos-demo-42"),
            ("--network", "container:pithos-demo-42-net"),
            ("--user", "501:20"),
            ("-w", workspace.to_str().unwrap()),
            ("--label", &format!("dev.pithos.mount-claim={claim}")),
        ] {
            assert!(
                args.windows(2)
                    .any(|pair| pair[0] == flag && pair[1] == value),
                "missing {flag}"
            );
        }
        let mounts = args
            .windows(2)
            .filter(|pair| pair[0] == "--mount")
            .flat_map(|pair| pair.iter().cloned())
            .collect::<Vec<_>>();
        assert_eq!(mounts, plan.args().unwrap());
        for entry in [
            "COLORTERM=truecolor".to_owned(),
            "PITHOS_CLIPBOARD_URL".into(),
            layout.linked_environment().unwrap(),
            format!("GIT_CONFIG_VALUE_0={}", workspace.display()),
        ] {
            assert!(
                args.windows(2)
                    .any(|pair| pair[0] == "-e" && pair[1] == entry.as_str())
            );
        }
        assert_eq!(
            args[args.len() - 3..],
            [image.as_str(), "pi-launch", "--offline"]
        );
        assert!(
            plan.create_args(&image, "demo", 42, "short", Default::default(), &cmd, None)
                .is_err()
        );
    }

    #[test]
    fn plain_active_same_path_mount_keeps_workspace_csv_quoting_and_defaults() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let workspace = root.join("work space,x:y\"z");
        fs::create_dir(&workspace).unwrap();
        let common = workspace.join(".git");
        fs::create_dir(&common).unwrap();
        let layout = PiBinds::new(&workspace, Some(&common)).unwrap();
        let plan = ActiveMounts::new(
            layout,
            &[],
            &[],
            None,
            VolumeName::new("pithos-home-demo").unwrap(),
        )
        .unwrap();
        let args = plan.args().unwrap();
        assert_eq!(
            args[3],
            crate::docker::workspace::mount(workspace.to_str().unwrap())
        );
        assert_eq!(
            args[5],
            crate::docker::workspace::mount(common.to_str().unwrap())
        );
    }

    #[test]
    fn plain_active_plan_renders_and_confirms_all_bind_and_home_volume_mounts() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let checkout = root.join("linked");
        let common = root.join("primary/.git");
        for path in [&checkout, &common] {
            fs::create_dir_all(path).unwrap();
        }
        let settings = root.join("settings.json");
        fs::write(&settings, b"{}").unwrap();
        let client = root.join("client.json");
        fs::write(&client, b"{}").unwrap();
        let socket = root.join("socket");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let layout = PiBinds::new(&checkout, Some(&common)).unwrap();
        let home = "pithos-home-demo";
        let plan = ActiveMounts::new(
            layout,
            &[Bind {
                source: settings.clone(),
                target: "/home/pi/.pi/agent/settings.json",
                read_only: false,
            }],
            &[(client.clone(), "/run/pithos-browser/client.json")],
            Some(&socket),
            VolumeName::new(home).unwrap(),
        )
        .unwrap();
        let expected = vec![
            HostBind::same_path(&checkout),
            HostBind::same_path(&common),
            HostBind {
                source: settings,
                destination: PathBuf::from("/home/pi/.pi/agent/settings.json"),
                writable: true,
            },
            HostBind {
                source: client,
                destination: PathBuf::from("/run/pithos-browser/client.json"),
                writable: false,
            },
            HostBind {
                source: socket,
                destination: PathBuf::from(crate::web_search::SOCKET_TARGET),
                writable: false,
            },
        ];
        assert_eq!(
            plan.mounts.host_binds().cloned().collect::<Vec<_>>(),
            expected
        );
        let args = plan.args().unwrap();
        assert_eq!(args.len(), 12);
        assert_eq!(
            &args[..2],
            [
                "--mount",
                "type=volume,source=pithos-home-demo,target=/home/pi"
            ]
        );
        for (index, (pair, bind)) in args[2..].chunks_exact(2).zip(&expected).enumerate() {
            assert_eq!(pair[0], "--mount");
            let suffix = if !bind.writable {
                ",readonly"
            } else if index >= 2 {
                ",consistency=cached"
            } else {
                ""
            };
            let expected = format!(
                "type=bind,\"source={}\",\"target={}\"{suffix}",
                bind.source.display(),
                bind.destination.display()
            );
            assert_eq!(pair[1], expected.as_str());
        }
        let mut configured = vec![json!({"Type":"volume","Source":home,"Target":"/home/pi"})];
        let mut effective = vec![
            json!({"Type":"volume","Name":home,"Driver":"local","Source":"/var/lib/docker/volumes/demo/_data","Destination":"/home/pi","RW":true,"Mode":"","Propagation":""}),
        ];
        for (index, bind) in expected.iter().enumerate() {
            let mut mount = json!({"Type":"bind","Source":bind.source,"Target":bind.destination});
            if !bind.writable {
                mount["ReadOnly"] = json!(true);
            } else if index >= 2 {
                mount["Consistency"] = json!("cached");
            }
            configured.push(mount);
            effective.push(json!({"Type":"bind","Source":bind.source,"Destination":bind.destination,"RW":bind.writable,"Mode":"","Propagation":"rprivate"}));
        }
        effective.reverse();
        let actual = json!({"HostConfig":{"Mounts":configured,"Binds":null,"VolumesFrom":null,"Tmpfs":null},"Mounts":effective});
        let volume:PlainHomeVolume=serde_json::from_value(json!({"name":home,"driver":"local","scope":"local","options":null,"mountpoint":"/var/lib/docker/volumes/demo/_data","created_at":"2026-12-08T01:02:03Z"})).unwrap();
        let (configured, effective) = plan.observe(&actual, &volume).unwrap();
        assert_eq!(configured, expected);
        assert_eq!(effective, expected.into_iter().rev().collect::<Vec<_>>());

        // Check each inventory independently, including the named volume.
        for (pointer, replacement) in [
            ("/HostConfig/Mounts/1/Source", json!(common)),
            (
                "/HostConfig/Mounts/1/Target",
                json!(format!("{}/.", checkout.display())),
            ),
            ("/HostConfig/Mounts/4/ReadOnly", json!(false)),
            ("/HostConfig/Mounts/0/Source", json!("other-home")),
            ("/Mounts/5/RW", json!(false)),
            ("/Mounts/5/Name", json!("other-home")),
            (
                "/Mounts/5/Source",
                json!("/var/lib/docker/volumes/other/_data"),
            ),
            (
                "/Mounts/4/Source",
                json!(format!("{}/.", checkout.display())),
            ),
            ("/Mounts/4/Propagation", json!("rshared")),
            ("/Mounts/4/Mode", json!("ro")),
            ("/Mounts/5/Mode", json!(false)),
            ("/HostConfig/Binds", json!(["/other:/other"])),
            ("/HostConfig/VolumesFrom", json!(["other"])),
            ("/HostConfig/Tmpfs", json!({"/other":"rw"})),
            ("/HostConfig/Binds", json!({})),
            ("/HostConfig/Tmpfs", json!([])),
        ] {
            let mut wrong = actual.clone();
            *wrong.pointer_mut(pointer).unwrap() = replacement;
            assert!(
                plan.observe(&wrong, &volume).is_err(),
                "wrong inventory: {pointer}"
            );
        }
        let mut extra = actual.clone();
        extra["Mounts"].as_array_mut().unwrap().push(json!({"Type":"volume","Name":"implicit","Destination":"/image-volume","RW":true,"Driver":"local"}));
        assert!(plan.observe(&extra, &volume).is_err());
        for (index, key, value) in [
            (4, "Name", json!("unexpected")),
            (4, "Driver", json!(false)),
            (0, "Unknown", json!(true)),
            (5, "Unknown", json!(true)),
        ] {
            let mut wrong = actual.clone();
            wrong["Mounts"][index][key] = value;
            assert!(
                plan.observe(&wrong, &volume).is_err(),
                "unexpected effective field: {key}"
            );
        }
        let mut explicit_defaults = actual.clone();
        explicit_defaults["Mounts"][4]["Name"] = json!("");
        explicit_defaults["Mounts"][4]["Driver"] = json!("");
        assert!(plan.observe(&explicit_defaults, &volume).is_ok());
        let mut missing_mode = actual.clone();
        missing_mode["Mounts"][4]
            .as_object_mut()
            .unwrap()
            .remove("Mode");
        assert!(plan.observe(&missing_mode, &volume).is_err());
        let mut repeated = actual.clone();
        repeated["Mounts"][0] = repeated["Mounts"][1].clone();
        assert!(plan.observe(&repeated, &volume).is_err());
    }
}
