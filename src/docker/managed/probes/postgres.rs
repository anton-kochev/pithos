//! The run's Postgres container: official image by immutable ID, the app
//! profile (fixed non-root user, read-only root, no caps), data on tmpfs.
//! A tmpfs over each image `VOLUME` also keeps Docker from creating an
//! anonymous volume there.

use super::*;

const USER: (u32, u32) = (65532, 65532);
const HOST: &str = "pithos-postgres";
const TMPFS: (&str, &str) = ("/tmp", "rw,nosuid,nodev,size=256m,mode=1777");
/// The server's socket and lock directory, outside every `VOLUME`.
const SOCKETS: &str = "/var/run/postgresql";
const MEMORY_BYTES: i64 = 1 << 30;
const PIDS: i64 = 256;

/// Limits for a server allowing `max_connections`. Every connection is a server
/// process, and the data lives in tmpfs inside the same memory limit, so both
/// grow with it: 2 MiB per connection on top of 1 GiB (rounded up to whole GiB),
/// and 64 processes beyond the connections for Postgres' own. A suite of 1433
/// tests at 500 connections peaked at 1021 MiB and 69 processes.
fn limits(max_connections: Option<u32>) -> (i64, i64) {
    match max_connections {
        None => (MEMORY_BYTES, PIDS),
        Some(n) => {
            let extra_gib = (i64::from(n) * 2 + 1023) / 1024;
            ((1 + extra_gib) << 30, i64::from(n) + 64)
        }
    }
}

/// Host-validated inputs for the run's database container.
pub struct PostgresInputs<'a> {
    pub image: &'a PostgresImage,
    pub network: &'a RunNetwork,
    pub database: &'a str,
    /// Private `KEY=value` file with the password, database and PGDATA.
    pub env_file: &'a Path,
    /// `-c max_connections=<n>` on the server command; `None` keeps the default.
    pub max_connections: Option<u32>,
}

/// The server command: the image default, plus a connection limit when set.
fn server_command(max_connections: Option<u32>) -> Vec<String> {
    let mut command = vec!["postgres".to_owned()];
    if let Some(limit) = max_connections {
        command.extend(["-c".into(), format!("max_connections={limit}")]);
    }
    command
}

/// Every tmpfs target: the image's `VOLUME`s plus the socket directory.
fn tmpfs_targets(volumes: &[String]) -> Vec<&str> {
    let mut targets: Vec<&str> = volumes.iter().map(String::as_str).collect();
    targets.push(SOCKETS);
    targets
}

/// Expected (actual, configured) mount shapes, as Docker reports tmpfs.
pub(super) fn tmpfs_mounts(volumes: &[String]) -> Vec<(Value, Value)> {
    tmpfs_targets(volumes)
        .into_iter()
        .map(|target| {
            (
                json!({"Type":"tmpfs", "Source":"", "Destination":target, "RW":true}),
                json!({"Type":"tmpfs", "Target":target, "TmpfsOptions":{"Mode":0o1777}}),
            )
        })
        .collect()
}

fn active_postgres_mounts(volumes: &[String], declared: &Value) -> Result<MountPlan, ProbeError> {
    let declared_paths = declared.as_object().ok_or(ProbeError::Admission)?;
    if volumes.is_empty()
        || volumes.len() > 4
        || volumes.windows(2).any(|pair| pair[0] >= pair[1])
        || volumes
            .iter()
            .any(|path| !image_cache::postgres_volume(path))
        || declared_paths.len() != volumes.len()
        || !volumes.iter().all(|path| declared_paths.contains_key(path))
    {
        return Err(ProbeError::Admission);
    }
    let plan = MountPlan::new(
        vec![],
        vec![],
        BTreeMap::from([(TMPFS.0.into(), TMPFS.1.into())]),
        tmpfs_targets(volumes)
            .into_iter()
            .map(PathBuf::from)
            .collect(),
    )
    .map_err(|_| ProbeError::Admission)?;
    plan.check_image_volumes(declared)
        .map_err(|_| ProbeError::Admission)?;
    Ok(plan)
}

/// Retain only host-private evidence of the env file consumed by create.
/// It never enters the resource manifest or the command line.
pub(super) struct PostgresEnv {
    path: PathBuf,
    bytes: Vec<u8>,
    entries: Vec<String>,
}
impl PostgresEnv {
    fn capture(
        path: &Path,
        database: &str,
        volumes: &[String],
        limit: Option<u32>,
    ) -> Result<Self, ProbeError> {
        if !crate::config::valid_database(database)
            || limit.is_some_and(|n| !(20..=1000).contains(&n))
            || volumes.is_empty()
        {
            return Err(ProbeError::Admission);
        }
        let bytes = browser::private_file(path)?;
        let text = std::str::from_utf8(&bytes).map_err(|_| ProbeError::Admission)?;
        let entries = text.lines().map(str::to_owned).collect::<Vec<_>>();
        if !text.ends_with('\n')
            || text.contains('\r')
            || entries.len() != 3
            || !entries
                .iter()
                .all(|entry| !entry.chars().any(char::is_control))
        {
            return Err(ProbeError::Admission);
        }
        let password = entries
            .iter()
            .find_map(|entry| entry.strip_prefix("POSTGRES_PASSWORD="))
            .filter(|value| !value.is_empty() && value.len() <= 128)
            .ok_or(ProbeError::Admission)?;
        if !entries.contains(&format!("POSTGRES_DB={database}"))
            || !entries.contains(&format!("PGDATA={}/pithos", postgres_data_root(volumes)))
            || password.starts_with(['\"', '\''])
        {
            return Err(ProbeError::Admission);
        }
        Ok(Self {
            path: path.to_owned(),
            bytes,
            entries,
        })
    }
    pub(super) fn verify_file(&self) -> Result<(), ProbeError> {
        if browser::private_file(&self.path)? != self.bytes {
            return Err(PreflightError::Changed.into());
        }
        Ok(())
    }
    pub(super) fn verify_container(&self, inspection: &Value) -> Result<(), ProbeError> {
        let env = inspection["config"]["Env"]
            .as_array()
            .ok_or(ProbeError::Indeterminate)?;
        if !self
            .entries
            .iter()
            .all(|entry| env.iter().any(|v| v.as_str() == Some(entry)))
        {
            return Err(ProbeError::Indeterminate);
        }
        Ok(())
    }
}
#[cfg(test)]
#[test]
fn active_postgres_env_is_exact_private_host_selected_input() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let path = root.join("postgres.env");
    let volumes = vec!["/var/lib/postgresql/data".into()];
    let original=b"POSTGRES_PASSWORD=fixture_only\nPOSTGRES_DB=fixture\nPGDATA=/var/lib/postgresql/data/pithos\n";
    fs::write(&path, original).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let env = PostgresEnv::capture(&path, "fixture", &volumes, Some(500)).unwrap();
    env.verify_file().unwrap();
    let good = json!({"config":{"Env":["POSTGRES_PASSWORD=fixture_only","POSTGRES_DB=fixture","PGDATA=/var/lib/postgresql/data/pithos","PG_MAJOR=17"]}});
    env.verify_container(&good).unwrap();
    let mut mismatch = good;
    mismatch["config"]["Env"][0] = json!("POSTGRES_PASSWORD=other");
    assert!(env.verify_container(&mismatch).is_err());
    for extra in [
        b"POSTGRES_DB=other\n".as_slice(),
        b"POSTGRES_HOST_AUTH_METHOD=trust\n",
        b"UNRELATED=1\n",
    ] {
        let mut changed = original.to_vec();
        changed.extend(extra);
        fs::write(&path, &changed).unwrap();
        assert!(env.verify_file().is_err());
        assert!(PostgresEnv::capture(&path, "fixture", &volumes, None).is_err());
    }
    fs::write(&path, original).unwrap();
    assert!(PostgresEnv::capture(&path, "other", &volumes, None).is_err());
    assert!(PostgresEnv::capture(&path, "fixture", &volumes, Some(10)).is_err());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(PostgresEnv::capture(&path, "fixture", &volumes, None).is_err());
}

#[cfg(test)]
#[test]
fn active_postgres_plan_masks_exact_declared_volumes_and_sockets() {
    for root in ["/var/lib/postgresql/data", "/var/lib/postgresql"] {
        let volumes = vec![root.to_owned()];
        let declared = json!({root:{}});
        let plan = active_postgres_mounts(&volumes, &declared).unwrap();
        assert_eq!(plan.host_binds().count(), 0);
        let args = plan.args().unwrap();
        assert_eq!(
            args,
            vec![
                std::ffi::OsString::from("--mount"),
                format!("type=tmpfs,destination={root},tmpfs-mode=1777").into(),
                "--mount".into(),
                format!("type=tmpfs,destination={SOCKETS},tmpfs-mode=1777").into(),
                "--tmpfs".into(),
                format!("{}:{}", TMPFS.0, TMPFS.1).into()
            ]
        );
        let actual=tmpfs_targets(&volumes).into_iter().map(|target|json!({"Type":"tmpfs","Source":"","Destination":target,"Mode":"","RW":true,"Propagation":""})).collect::<Vec<_>>();
        let configured = tmpfs_targets(&volumes)
            .into_iter()
            .map(|target| json!({"Type":"tmpfs","Target":target,"TmpfsOptions":{"Mode":0o1777}}))
            .collect::<Vec<_>>();
        let container =
            json!({"HostConfig":{"Mounts":configured,"Tmpfs":{TMPFS.0:TMPFS.1}},"Mounts":actual});
        assert_eq!(plan.observe(&container, &[]).unwrap(), (vec![], vec![]));
        for (pointer, value) in [
            ("/HostConfig/Mounts/0/TmpfsOptions/Mode", json!(0o777)),
            ("/Mounts/0/Source", json!("unexpected")),
            ("/HostConfig/Tmpfs", json!({"/tmp":"rw"})),
            ("/Mounts", json!([])),
        ] {
            let mut wrong = container.clone();
            *wrong.pointer_mut(pointer).unwrap() = value;
            assert!(plan.observe(&wrong, &[]).is_err(), "{pointer}");
        }
        for wrong in [
            Value::Null,
            json!({}),
            json!({root:{"unexpected":true}}),
            json!({root:{},"/var/run/postgresql":{}}),
        ] {
            assert!(active_postgres_mounts(&volumes, &wrong).is_err());
        }
        assert!(active_postgres_mounts(&[root.to_owned(), root.to_owned()], &declared).is_err());
    }
    assert!(active_postgres_mounts(&[], &Value::Null).is_err());
    assert!(active_postgres_mounts(&["/tmp".into()], &json!({"/tmp":{}})).is_err());
}

#[cfg(test)]
#[test]
fn active_postgres_shape_distinguishes_running_and_checks_full_policy() {
    for (root, limit) in [
        ("/var/lib/postgresql/data", None),
        ("/var/lib/postgresql", Some(500)),
    ] {
        let volumes = vec![root.to_owned()];
        let id = "b".repeat(64);
        let name = format!("pithos-probe-{}", "a".repeat(32));
        let image = format!("sha256:{}", "e".repeat(64));
        let holder = "f".repeat(64);
        let labels = Resource::labels("run-1", "postgres", &name);
        let spec = ProbeSpec {
            image: image.clone(),
            uid: USER.0,
            gid: USER.1,
            operation: ProbeKind::Postgres {
                network: format!("pithos-probe-{}", "c".repeat(32)),
                database: "fixture".into(),
                volumes: volumes.clone(),
                env_source: "/private/postgres.env".into(),
                max_connections: limit,
                guard_claim: None,
                holder: Some(holder.clone()),
            },
            program_digest: command_digest(&json!([])).unwrap(),
        };
        let r = Resource {
            request_id: "postgres".into(),
            digest: spec.digest().unwrap(),
            selection: "1".repeat(64),
            daemon_id: "daemon-one".into(),
            name: name.clone(),
            labels: labels.clone(),
            image: image.clone(),
            spec,
            helper_mount_claim: Some("2".repeat(64)),
            observed_id: Some(id.clone()),
            not_spawned: false,
            local_reaped: true,
            removed: false,
            removal_open: false,
            browser_stop_open: false,
            mount_settled: false,
            indeterminate: false,
            pi_exit: None,
            daemon_exit: None,
        };
        let actual=tmpfs_targets(&volumes).into_iter().map(|target|json!({"Type":"tmpfs","Source":"","Destination":target,"Mode":"","RW":true,"Propagation":""})).collect::<Vec<_>>();
        let configured = tmpfs_targets(&volumes)
            .into_iter()
            .map(|target| json!({"Type":"tmpfs","Target":target,"TmpfsOptions":{"Mode":0o1777}}))
            .collect::<Vec<_>>();
        let v = json!({"id":id,"name":format!("/{name}"),"image":image,"config":{"Image":image,"User":"65532:65532","Entrypoint":["docker-entrypoint.sh"],"Cmd":server_command(limit),"Env":["POSTGRES_PASSWORD=fixture_only","POSTGRES_DB=fixture",format!("PGDATA={root}/pithos")],"Tty":false,"OpenStdin":false,"StdinOnce":false,"Labels":labels,"Volumes":{root:{}}},"host":{"NetworkMode":format!("container:{holder}"),"ReadonlyRootfs":true,"Privileged":false,"AutoRemove":false,"RestartPolicy":{"Name":"no","MaximumRetryCount":0},"CapDrop":["ALL"],"SecurityOpt":["no-new-privileges"],"PidMode":"","IpcMode":"private","UsernsMode":"","Tmpfs":{TMPFS.0:TMPFS.1},"Memory":limits(limit).0,"PidsLimit":limits(limit).1,"PublishAllPorts":false,"Mounts":configured},"mounts":actual,"state":{"Status":"running","Running":true,"Paused":false,"Restarting":false,"OOMKilled":false,"Dead":false,"Error":"","ExitCode":0}});
        assert_eq!(postgres_shape(&r, &id, &v).unwrap(), PostgresState::Running);
        for (pointer, value) in [
            ("/host/IpcMode", json!("host")),
            ("/host/DeviceRequests", json!([{}])),
            ("/config/Volumes", json!({})),
            ("/mounts/0/Mode", json!("rw")),
            (
                "/config/Env",
                json!([
                    "POSTGRES_PASSWORD=fixture_only",
                    "POSTGRES_DB=fixture",
                    "POSTGRES_DB=other",
                    format!("PGDATA={root}/pithos")
                ]),
            ),
            ("/state/Paused", json!(true)),
            ("/state/OOMKilled", json!(true)),
            ("/state/OOMKilled", Value::Null),
        ] {
            let mut wrong = v.clone();
            let (parent, key) = pointer.rsplit_once('/').unwrap();
            wrong.pointer_mut(parent).unwrap()[key] = value;
            assert!(postgres_shape(&r, &id, &wrong).is_err(), "{pointer}");
        }
        let mut explicit = v.clone();
        explicit["host"]["Mounts"][0]["ReadOnly"] = json!(false);
        assert_eq!(
            postgres_shape(&r, &id, &explicit).unwrap(),
            PostgresState::Running
        );
        explicit["host"]["Mounts"][0]["ReadOnly"] = json!(true);
        assert!(postgres_shape(&r, &id, &explicit).is_err());
        let mut created = v;
        created["state"]["Status"] = json!("created");
        created["state"]["Running"] = json!(false);
        assert_eq!(
            postgres_shape(&r, &id, &created).unwrap(),
            PostgresState::Created
        );
        created["state"]["OOMKilled"] = json!(true);
        assert!(postgres_shape(&r, &id, &created).is_err());
        created["state"]["Status"] = json!("exited");
        created["state"]["ExitCode"] = json!(137);
        assert_eq!(
            postgres_shape(&r, &id, &created).unwrap(),
            PostgresState::Exited(137)
        );
    }
}

impl ManagedDocker {
    /// Start Postgres detached on the run network; returns its host name.
    /// It must be running right after start; readiness is the client's job.
    pub fn start_postgres(
        &mut self,
        resources: &mut ResourceManifest,
        request: &str,
        inputs: PostgresInputs<'_>,
    ) -> Result<String, ProbeError> {
        self.owned_request(resources, request)?;
        self.check_work()?;
        let owned = resources.resources().iter().any(|r| {
            r.spec.operation == ProbeKind::Network
                && r.name == inputs.network.name()
                && r.observed_id.is_some()
                && !r.removed
                && !r.indeterminate
        });
        if !owned {
            return Err(ProbeError::Admission);
        }
        // The password file is private, host-owned and outside the workspace.
        browser::private_file(inputs.env_file)?;
        let env_source = inputs
            .env_file
            .to_str()
            .ok_or(ProbeError::Failed)?
            .to_owned();
        self.check_daemon()?;
        let user = HostIdentity::new(USER.0, USER.1).map_err(|_| ProbeError::Failed)?;
        let volumes = inputs.image.volumes.clone();
        if self.transition.state() == crate::worktree_trust::transition::PolicyState::Active {
            return self.start_claimed_postgres(resources, request, inputs, user, env_source);
        }
        // Pi can reach the database with SQL; keep it off the host too.
        let guard = self.start_guard(
            &[
                "--network".into(),
                inputs.network.name().to_owned(),
                "--network-alias".into(),
                HOST.into(),
            ],
            Default::default(),
        )?;
        let spec = spec(
            &inputs.image.id,
            user,
            ProbeKind::Postgres {
                network: inputs.network.name().to_owned(),
                database: inputs.database.to_owned(),
                volumes: volumes.clone(),
                env_source: env_source.clone(),
                max_connections: inputs.max_connections,
                guard_claim: None,
                holder: Some(guard.id().to_owned()),
            },
            &[],
        )?;
        let mut r = self.new_resource(resources, request, spec)?;
        let mut args: Vec<String> = ["run", "-d", "--pull=never", "--name"]
            .map(str::to_owned)
            .to_vec();
        args.push(r.name.clone());
        for (key, value) in &r.labels {
            args.extend(["--label".into(), format!("{key}={value}")]);
        }
        args.extend([
            "--network".into(),
            guard.network(),
            "--user".into(),
            user.docker_user(),
            "--cap-drop=ALL".into(),
            "--security-opt=no-new-privileges".into(),
            "--read-only".into(),
            format!("--memory={}g", limits(inputs.max_connections).0 >> 30),
            format!("--pids-limit={}", limits(inputs.max_connections).1),
            "--tmpfs".into(),
            format!("{}:{}", TMPFS.0, TMPFS.1),
        ]);
        for target in tmpfs_targets(&volumes) {
            args.extend([
                "--mount".into(),
                format!("type=tmpfs,destination={target},tmpfs-mode=1777"),
            ]);
        }
        args.extend(["--env-file".into(), env_source, r.image.clone()]);
        if let Some(limit) = inputs.max_connections {
            args.extend(server_command(Some(limit)));
        }
        self.guards.push((r.name.clone(), guard));
        let stdout = self.spawn_owned(resources, &mut r, &args)?;
        let id = self.observe_created(resources, &mut r, &stdout)?;
        match self.inspect_postgres(&r, &id, &mut CleanupBudget::new())? {
            None => Ok(HOST.into()),
            Some(_) => Err(ProbeError::Failed),
        }
    }

    pub(super) fn confirm_postgres_image(
        &mut self,
        image: &str,
        volumes: &[String],
        budget: &mut CleanupBudget,
    ) -> Result<MountPlan, ProbeError> {
        let bytes = self.control_query(
            &["image", "inspect", "--format", IMAGE_VOLUMES, image],
            budget,
        )?;
        let observation: Value =
            serde_json::from_slice(&bytes).map_err(|_| ProbeError::Indeterminate)?;
        if observation["id"] != image {
            return Err(PreflightError::Changed.into());
        }
        active_postgres_mounts(volumes, &observation["volumes"])
    }
    /// Postgres has no bind or named-volume mounts, but its fixed complete
    /// tmpfs plan and host-read env file still need admission and a receipt.
    fn start_claimed_postgres(
        &mut self,
        resources: &mut ResourceManifest,
        request: &str,
        inputs: PostgresInputs<'_>,
        user: HostIdentity,
        env_source: String,
    ) -> Result<String, ProbeError> {
        use crate::{
            broker::resources::GuardParentKind,
            worktree_trust::admission::{AdmissionTxn, EngineOrigin},
        };
        if self.pi_startup_evidence.is_some()
            || self.claimed_probe_flight.is_some()
            || self.pi_mount_use.is_some()
            || self.app_mount_use.is_some()
            || self.active_pi.is_some()
            || self.postgres_live.is_some()
            || self.browser_live.is_some()
        {
            return Err(PreflightError::ChildPending.into());
        }
        let volumes = inputs.image.volumes.clone();
        let env = PostgresEnv::capture(
            inputs.env_file,
            inputs.database,
            &volumes,
            inputs.max_connections,
        )?;
        let mounts = self.confirm_postgres_image(
            inputs.image.id.as_str(),
            &volumes,
            &mut CleanupBudget::new(),
        )?;
        let expected_network = self.confirm_owned_run_network(resources, inputs.network)?;
        let origin = self.mount_origin()?;
        let mut r = self.new_resource(
            resources,
            request,
            spec(
                &inputs.image.id,
                user,
                ProbeKind::Postgres {
                    network: inputs.network.name().to_owned(),
                    database: inputs.database.to_owned(),
                    volumes: volumes.clone(),
                    env_source: env_source.clone(),
                    max_connections: inputs.max_connections,
                    holder: None,
                    guard_claim: None,
                },
                &[],
            )?,
        )?;
        if EngineOrigin::from_digest(r.selection.clone(), r.daemon_id.clone())
            .map_err(|_| ProbeError::Indeterminate)?
            != origin
        {
            return Err(PreflightError::Changed.into());
        }
        let mut controls = vec![
            resources.directory().to_owned(),
            inputs.env_file.to_owned(),
            self.executable.supplied.clone(),
            self.executable.resolved.clone(),
            self.socket.supplied.clone(),
            self.socket.resolved.clone(),
            self.config.supplied.clone(),
            self.config.resolved.clone(),
            std::env::current_exe().map_err(|_| ProbeError::Workspace)?,
        ];
        controls
            .extend(crate::web_search::dynamic_control_paths().map_err(|_| ProbeError::Workspace)?);
        let (holder, claim) = self.start_active_postgres_guard(
            resources,
            request,
            &r.name,
            &[
                "--network".into(),
                inputs.network.name().to_owned(),
                "--network-alias".into(),
                HOST.into(),
            ],
            &expected_network,
            &controls,
        )?;
        if let ProbeKind::Postgres {
            holder: slot,
            guard_claim,
            ..
        } = &mut r.spec.operation
        {
            *slot = Some(holder.clone());
            *guard_claim = Some(claim);
        }
        r.digest = r.spec.digest()?;
        let mut args: Vec<String> = ["create", "--pull=never", "--restart=no", "--name"]
            .map(str::to_owned)
            .to_vec();
        args.push(r.name.clone());
        for (key, value) in &r.labels {
            args.extend(["--label".into(), format!("{key}={value}")]);
        }
        args.extend([
            "--network".into(),
            format!("container:{holder}"),
            "--user".into(),
            user.docker_user(),
            "--cap-drop=ALL".into(),
            "--security-opt=no-new-privileges".into(),
            "--read-only".into(),
            format!("--memory={}g", limits(inputs.max_connections).0 >> 30),
            format!("--pids-limit={}", limits(inputs.max_connections).1),
        ]);
        for arg in mounts.args().map_err(|_| ProbeError::Admission)? {
            args.push(arg.into_string().map_err(|_| ProbeError::Admission)?);
        }
        args.extend(["--env-file".into(), env_source, r.image.clone()]);
        if let Some(limit) = inputs.max_connections {
            args.extend(server_command(Some(limit)));
        }
        if self.mount_origin()? != origin
            || self.confirm_owned_run_network(resources, inputs.network)? != expected_network
        {
            return Err(PreflightError::Changed.into());
        }
        let txn = AdmissionTxn::open_active(&self.transition)
            .map_err(|_| PreflightError::WorktreeAdmission)?;
        txn.recover_released_prepared()
            .map_err(|_| PreflightError::WorktreeAdmission)?;
        let reserved = txn
            .reserve_helper_with_controls(&[], origin.clone(), &controls)
            .map_err(|_| PreflightError::WorktreeAdmission)?;
        r.helper_mount_claim = Some(reserved.claim().to_owned());
        self.check_work()?;
        resources.begin(r.clone())?;
        if let Err(error) = self.link_active_guard(resources, GuardParentKind::Postgres) {
            self.finish_fixed_no_spawn(resources, &mut r, reserved)?;
            return Err(error);
        }
        let pending = self.create_fixed_probe(
            resources,
            &mut r,
            &args,
            reserved,
            &origin,
            &mounts,
            None,
            &[],
            &mut CleanupBudget::new(),
            fixed::ClaimedCreateInput::Postgres(&env),
        )?;
        let id = r.observed_id.clone().ok_or(ProbeError::Indeterminate)?;
        let claim = r.mount_claim().ok_or(ProbeError::Indeterminate)?.to_owned();
        self.check_work()?;
        self.verify_active_pi_guard(resources, &r)?;
        pending
            .verify_live_receipt(&claim, &origin, &id)
            .map_err(|_| PreflightError::WorktreeAdmission)?;
        r.local_reaped = false;
        if let Err(error) = resources.update(r.clone()) {
            r.local_reaped = true;
            self.pi_startup_evidence = Some(PiStartupEvidence::new(resources, r, None));
            return Err(error.into());
        }
        let final_check = (|| -> Result<(), ProbeError> {
            if self.mount_origin()? != origin {
                return Err(PreflightError::Changed.into());
            }
            self.verify_active_pi_guard(resources, &r)?;
            self.confirm_postgres_image(&r.image, &volumes, &mut CleanupBudget::new())?;
            let (inspection, state) =
                self.inspect_postgres_resource(&r, &id, &mut CleanupBudget::new())?;
            if state != PostgresState::Created {
                return Err(ProbeError::Indeterminate);
            }
            env.verify_container(&inspection)?;
            env.verify_file()?;
            pending
                .verify_live_receipt(&claim, &origin, &id)
                .map_err(|_| PreflightError::WorktreeAdmission)?;
            Ok(())
        })();
        if let Err(error) = final_check {
            r.local_reaped = true;
            self.persist_pi_startup(resources, r, None)?;
            return Err(error);
        }
        let report = self.execute_claimed_client(&mut self.command(&["start".into(), id.clone()]));
        if self.probe_supervisor.is_in_flight() {
            self.claimed_probe_flight = Some(ClaimedProbeFlight::new(resources, &r, None));
            return Err(ProbeError::Indeterminate);
        }
        if !closed_probe_client(&report) {
            return Err(ProbeError::Indeterminate);
        }
        r.local_reaped = true;
        self.persist_pi_startup(resources, r.clone(), None)?;
        if report
            .as_ref()
            .ok()
            .and_then(confirmed_create_id)
            .as_deref()
            != Some(&id)
        {
            return Err(ProbeError::Failed);
        }
        self.check_work()?;
        self.verify_active_pi_guard(resources, &r)?;
        if self.mount_origin()? != origin {
            return Err(PreflightError::Changed.into());
        }
        pending
            .verify_live_receipt(&claim, &origin, &id)
            .map_err(|_| PreflightError::WorktreeAdmission)?;
        let (inspection, state) =
            self.inspect_postgres_resource(&r, &id, &mut CleanupBudget::new())?;
        if state != PostgresState::Running {
            return Err(ProbeError::Failed);
        }
        env.verify_container(&inspection)?;
        self.verify_active_pi_guard(resources, &r)?;
        self.postgres_live = Some(DetachedLive {
            directory: resources.directory().to_owned(),
            run: resources.run_id().into(),
            network_id: expected_network,
            resource: r,
            pending,
            postgres_env: Some(env),
            invalidated: false,
        });
        Ok(HOST.into())
    }

    /// Strict Postgres shape. `None` while running, `Some(code)` once exited.
    pub(super) fn inspect_postgres(
        &mut self,
        r: &Resource,
        id: &str,
        budget: &mut CleanupBudget,
    ) -> Result<Option<i64>, ProbeError> {
        self.inspect_postgres_resource(r, id, budget)
            .map(|(_, state)| state.exit_code())
    }
    pub(super) fn inspect_postgres_resource(
        &mut self,
        r: &Resource,
        id: &str,
        budget: &mut CleanupBudget,
    ) -> Result<(Value, PostgresState), ProbeError> {
        let bytes =
            self.control_query(&["container", "inspect", "--format", CONTAINER, id], budget)?;
        let v: Value = serde_json::from_slice(&bytes).map_err(|_| ProbeError::Indeterminate)?;
        let state = postgres_shape(r, id, &v)?;
        Ok((v, state))
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PostgresState {
    Created,
    Running,
    Exited(i64),
}
impl PostgresState {
    pub(super) fn exit_code(self) -> Option<i64> {
        match self {
            Self::Exited(code) => Some(code),
            _ => None,
        }
    }
}
fn postgres_shape(r: &Resource, id: &str, v: &Value) -> Result<PostgresState, ProbeError> {
    let ProbeKind::Postgres {
        network,
        database,
        volumes,
        max_connections,
        holder,
        ..
    } = &r.spec.operation
    else {
        return Err(ProbeError::Indeterminate);
    };
    let (c, h, s) = (&v["config"], &v["host"], &v["state"]);
    let env: Vec<&str> = c["Env"]
        .as_array()
        .map(|e| e.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let data = postgres_data_root(volumes);
    let env_ok = env.contains(&format!("POSTGRES_DB={database}").as_str())
        && env.contains(&format!("PGDATA={data}/pithos").as_str())
        && env
            .iter()
            .filter(|e| e.starts_with("POSTGRES_PASSWORD="))
            .count()
            == 1;
    if v["id"] != id
        || v["name"] != format!("/{}", r.name)
        || v["image"] != r.image
        || c["Image"] != r.image
        || c["User"] != format!("{}:{}", r.spec.uid, r.spec.gid)
        || c["Entrypoint"] != json!(["docker-entrypoint.sh"])
        || c["Cmd"] != json!(server_command(*max_connections))
        || !env_ok
        || c["Tty"] != false
        || c["OpenStdin"] != false
        || !labels_match(&r.labels, &c["Labels"])
        || h["NetworkMode"] != network_mode(network, holder.as_deref())
        || h["ReadonlyRootfs"] != true
        || h["Privileged"] != false
        || h["PublishAllPorts"] != false
        || h["AutoRemove"] != false
        || h["RestartPolicy"] != json!({"Name":"no","MaximumRetryCount":0})
        || h["CapDrop"] != json!(["ALL"])
        || !security_options_match(&h["SecurityOpt"])
        || ["CapAdd", "GroupAdd", "Binds", "Devices", "ExtraHosts"]
            .iter()
            .any(|key| !null_or_empty_array(&h[key]))
        || !null_or_empty_object(&h["PortBindings"])
        || h["PidMode"] != ""
        || h["UsernsMode"] != ""
        || h["Tmpfs"] != json!({TMPFS.0: TMPFS.1})
        || h["Memory"] != limits(*max_connections).0
        || h["PidsLimit"] != limits(*max_connections).1
        || (r.mount_claim().is_none() && !mounts_match(r, &v["mounts"], &h["Mounts"]))
        || s["Error"] != ""
        || s["Dead"] != false
    {
        return Err(ProbeError::Indeterminate);
    }
    if r.mount_claim().is_some() {
        if (r.spec.uid, r.spec.gid) != USER
            || c["StdinOnce"] != false
            || h["IpcMode"] != "private"
            || !null_or_empty_array(&h["DeviceRequests"])
            // An OOM exit is still an owned, stopped container. It must
            // remain removable, but never count as successful startup.
            || !(s["OOMKilled"] == false
                || s["OOMKilled"] == true && s["Status"] == "exited" && s["Running"] == false)
            || s["Paused"] != false
            || s["Restarting"] != false
            || !c["Env"]
                .as_array()
                .is_some_and(|rows| rows.iter().all(Value::is_string))
            || ["POSTGRES_DB=", "PGDATA=", "POSTGRES_PASSWORD="]
                .iter()
                .any(|key| env.iter().filter(|entry| entry.starts_with(key)).count() != 1)
            || env.contains(&"POSTGRES_PASSWORD=")
        {
            return Err(ProbeError::Indeterminate);
        }
        active_postgres_mounts(volumes, &c["Volumes"])?
            .observe(&json!({"HostConfig":h,"Mounts":v["mounts"]}), &[])
            .map_err(|_| ProbeError::Indeterminate)?;
    }
    match (s["Status"].as_str(), s["Running"].as_bool()) {
        (Some("running"), Some(true)) => Ok(PostgresState::Running),
        (Some("exited"), Some(false)) => s["ExitCode"]
            .as_i64()
            .filter(|code| (0..=255).contains(code))
            .map(PostgresState::Exited)
            .ok_or(ProbeError::Indeterminate),
        (Some("created"), Some(false)) => Ok(PostgresState::Created),
        _ => Err(ProbeError::Indeterminate),
    }
}
