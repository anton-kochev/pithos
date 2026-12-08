//! The run's browser network and detached Chromium sidecar. Same ownership
//! model as probes: durable intent before each mutation, strict inspection,
//! removal only by exact immutable ID, never adoption.

use super::*;
use std::{ffi::OsString, io::Read as _};

pub(super) const SERVER_TARGET: &str = "/run/pithos-browser/server.json";
/// The sidecar image's own entrypoint; the broker never overrides it.
const ENTRYPOINT: [&str; 4] = ["/usr/bin/tini", "--", "node", "runtime/server.mjs"];
const TMPFS: (&str, &str) = ("/tmp", "rw,nosuid,nodev,size=512m,mode=1777");
const SHM_BYTES: i64 = 512 << 20;
const MEMORY_BYTES: i64 = 2 << 30;
const PIDS: i64 = 512;
/// Interactive sidecars from releases before host mode published a loopback
/// viewer. New runs never do; the shape is kept only so recovery after an
/// upgrade still recognizes, and removes, such a sidecar.
const LEGACY_VIEWER_PORT: &str = "6080/tcp";
const READY_TIMEOUT: Duration = Duration::from_secs(65);
const READY_POLL: Duration = Duration::from_millis(250);
const NETWORK: &str = r#"{"id":{{json .Id}},"name":{{json .Name}},"driver":{{json .Driver}},"scope":{{json .Scope}},"internal":{{json .Internal}},"attachable":{{json .Attachable}},"ingress":{{json .Ingress}},"labels":{{json .Labels}},"containers":{{json .Containers}}}"#;

/// Host-selected sidecar inputs. `server` and `seccomp` are private host
/// files; `seccomp` must hold exactly the bundled profile.
pub struct BrowserInputs<'a> {
    pub image: &'a ImmutableImageId,
    pub identity: HostIdentity,
    pub server: &'a Path,
    pub seccomp: &'a Path,
}
impl std::fmt::Debug for BrowserInputs<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BrowserInputs([redacted])")
    }
}

/// A network this handle created and recorded. Only
/// [`ManagedDocker::create_run_network`] issues it.
#[derive(Debug)]
pub struct RunNetwork {
    name: String,
}
impl RunNetwork {
    pub fn name(&self) -> &str {
        &self.name
    }
}

fn bundled_seccomp() -> Result<Value, ProbeError> {
    let bytes = crate::browser::assets::FILES
        .iter()
        .find(|(name, _)| *name == "runtime/seccomp.json")
        .ok_or(ProbeError::Failed)?
        .1;
    serde_json::from_slice(bytes).map_err(|_| ProbeError::Failed)
}

/// Read a small private regular file without following links.
pub(super) fn private_file(path: &Path) -> Result<Vec<u8>, ProbeError> {
    let source = path.to_str().ok_or(ProbeError::Failed)?;
    if !absolute_path(source) || fs::canonicalize(path).ok().as_deref() != Some(path) {
        return Err(ProbeError::Failed);
    }
    trusted_directory(path.parent().ok_or(ProbeError::Failed)?)?;
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| ProbeError::Failed)?;
    let meta = file.metadata().map_err(|_| ProbeError::Failed)?;
    // SAFETY: scalar process query with no pointers or failure sentinel.
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.mode() & 0o077 != 0
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.len() > 1 << 20
    {
        return Err(ProbeError::Failed);
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(1 << 20)
        .read_to_end(&mut bytes)
        .map_err(|_| ProbeError::Failed)?;
    Ok(bytes)
}

fn active_browser_mounts(server: &Path) -> Result<MountPlan, ProbeError> {
    MountPlan::new(
        vec![BindMount {
            bind: crate::worktree_trust::mounts::HostBind {
                source: server.to_owned(),
                destination: SERVER_TARGET.into(),
                writable: false,
            },
            cached: false,
        }],
        vec![],
        BTreeMap::from([(TMPFS.0.into(), TMPFS.1.into())]),
        vec![],
    )
    .map_err(|_| ProbeError::Admission)
}

#[cfg(test)]
#[test]
fn active_browser_plan_has_one_readonly_bind_and_exact_fixed_tmpfs() {
    let root = tempfile::tempdir().unwrap();
    let server = root.path().canonicalize().unwrap().join("server.json");
    fs::write(&server, b"{}").unwrap();
    let plan = active_browser_mounts(&server).unwrap();
    assert_eq!(
        plan.args().unwrap(),
        vec![
            OsString::from("--mount"),
            OsString::from(format!(
                "type=bind,\"source={}\",\"target=/run/pithos-browser/server.json\",readonly",
                server.display()
            )),
            OsString::from("--tmpfs"),
            OsString::from("/tmp:rw,nosuid,nodev,size=512m,mode=1777")
        ]
    );
    assert!(plan.check_image_volumes(&Value::Null).is_ok());
    assert!(plan.check_image_volumes(&json!({"/tmp":{}})).is_err());
    let container = json!({"HostConfig":{"Mounts":[{"Type":"bind","Source":server,"Target":"/run/pithos-browser/server.json","ReadOnly":true}],"Tmpfs":{"/tmp":"rw,nosuid,nodev,size=512m,mode=1777"}},"Mounts":[{"Type":"bind","Source":server,"Destination":"/run/pithos-browser/server.json","RW":false,"Mode":"","Propagation":"rprivate"}]});
    let (configured, effective) = plan.observe(&container, &[]).unwrap();
    assert_eq!(configured, effective);
    assert_eq!(configured.len(), 1);
    assert!(!configured[0].writable);
    assert_eq!(configured[0].source, server);
    for (pointer, value) in [
        ("/HostConfig/Mounts/0/ReadOnly", json!(false)),
        ("/Mounts/0/RW", json!(true)),
        ("/HostConfig/Tmpfs", json!({"/tmp":"rw"})),
        ("/Mounts", json!([])),
    ] {
        let mut wrong = container.clone();
        *wrong.pointer_mut(pointer).unwrap() = value;
        assert!(plan.observe(&wrong, &[]).is_err(), "{pointer}");
    }
    let mut wrong = container;
    wrong["HostConfig"]["VolumesFrom"] = json!(["other:ro"]);
    assert!(plan.observe(&wrong, &[]).is_err());
}

#[cfg(test)]
#[test]
fn active_browser_shape_requires_exact_mounts_and_running_for_health() {
    let dir = tempfile::tempdir().unwrap();
    let server = dir.path().canonicalize().unwrap().join("server.json");
    fs::write(&server, b"{}").unwrap();
    let id = "b".repeat(64);
    let name = format!("pithos-probe-{}", "a".repeat(32));
    let image = format!("sha256:{}", "e".repeat(64));
    let holder = "f".repeat(64);
    let labels = Resource::labels("run-1", "browser", &name);
    let spec = ProbeSpec {
        image: image.clone(),
        uid: 501,
        gid: 20,
        operation: ProbeKind::Browser {
            network: format!("pithos-probe-{}", "d".repeat(32)),
            server_source: server.to_str().unwrap().into(),
            viewer: false,
            guard_claim: Some("c".repeat(64)),
            holder: Some(holder.clone()),
        },
        program_digest: command_digest(&json!([])).unwrap(),
    };
    let r = Resource {
        request_id: "browser".into(),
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
    let v = json!({"id":id,"name":format!("/{name}"),"image":image,"config":{"Image":image,"User":"501:20","Entrypoint":ENTRYPOINT,"Cmd":null,"Tty":false,"OpenStdin":false,"StdinOnce":false,"Labels":labels,"Volumes":null},"host":{"NetworkMode":format!("container:{holder}"),"ReadonlyRootfs":true,"Privileged":false,"AutoRemove":false,"RestartPolicy":{"Name":"no","MaximumRetryCount":0},"CapDrop":["ALL"],"SecurityOpt":["no-new-privileges",format!("seccomp={}",bundled_seccomp().unwrap())],"PidMode":"","IpcMode":"private","UsernsMode":"","Tmpfs":{TMPFS.0:TMPFS.1},"ShmSize":SHM_BYTES,"Memory":MEMORY_BYTES,"PidsLimit":PIDS,"PublishAllPorts":false,"Mounts":[{"Type":"bind","Source":server,"Target":SERVER_TARGET,"ReadOnly":true}]},"mounts":[{"Type":"bind","Source":server,"Destination":SERVER_TARGET,"RW":false,"Mode":"","Propagation":"rprivate"}],"state":{"Status":"running","Running":true,"Paused":false,"Restarting":false,"Dead":false,"OOMKilled":false,"Error":"","Health":{"Status":"healthy"},"ExitCode":0}});
    assert_eq!(
        browser_shape(&r, &id, &v).unwrap(),
        (None, Some("healthy".into()))
    );
    for (pointer, value) in [
        ("/host/VolumesFrom", json!(["other:ro"])),
        ("/mounts/0/Mode", json!("rw")),
        ("/config/Cmd", json!("not an argv")),
        ("/state/Paused", json!(true)),
        ("/host/PublishAllPorts", json!(true)),
        ("/host/IpcMode", json!("host")),
        ("/host/DeviceRequests", json!([{}])),
    ] {
        let mut wrong = v.clone();
        let (parent, key) = pointer.rsplit_once('/').unwrap();
        wrong.pointer_mut(parent).unwrap()[key] = value;
        assert!(browser_shape(&r, &id, &wrong).is_err(), "{pointer}");
    }
    let mut created = v;
    created["state"]["Status"] = json!("created");
    created["state"]["Running"] = json!(false);
    assert_eq!(browser_shape(&r, &id, &created).unwrap(), (None, None));
}

pub(super) fn check_browser_profile(path: &Path) -> Result<(), ProbeError> {
    let actual: Value =
        serde_json::from_slice(&private_file(path)?).map_err(|_| ProbeError::Failed)?;
    if actual != bundled_seccomp()? {
        return Err(ProbeError::Failed);
    }
    Ok(())
}

fn security_match(actual: &Value) -> Result<bool, ProbeError> {
    let bundled = bundled_seccomp()?;
    let Some([flag, seccomp]) = actual.as_array().map(Vec::as_slice) else {
        return Ok(false);
    };
    Ok(matches!(
        flag.as_str(),
        Some("no-new-privileges" | "no-new-privileges:true")
    ) && seccomp
        .as_str()
        .and_then(|v| v.strip_prefix("seccomp="))
        .and_then(|v| serde_json::from_str::<Value>(v).ok())
        .is_some_and(|v| v == bundled))
}

impl ManagedDocker {
    pub(super) fn owned_request(
        &self,
        resources: &ResourceManifest,
        request: &str,
    ) -> Result<(), ProbeError> {
        // A running Pi is not in the way: services and apps run beside it.
        if self.has_child() || self.active_probe.is_some() {
            return Err(PreflightError::ChildPending.into());
        }
        if resources
            .records()
            .iter()
            .any(|r| r.request_id() == request)
        {
            return Err(ProbeError::Existing);
        }
        Ok(())
    }

    pub(super) fn new_resource(
        &self,
        resources: &ResourceManifest,
        request: &str,
        spec: ProbeSpec,
    ) -> Result<Resource, ProbeError> {
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(|_| ProbeError::Indeterminate)?;
        let name = format!("pithos-probe-{}", hex(&random));
        Ok(Resource {
            request_id: request.into(),
            digest: spec.digest()?,
            selection: self.selection_digest(),
            daemon_id: self.daemon_id.clone().ok_or(PreflightError::Unavailable)?,
            labels: Resource::labels(resources.run_id(), request, &name),
            name,
            image: spec.image.clone(),
            spec,
            helper_mount_claim: None,
            observed_id: None,
            not_spawned: false,
            local_reaped: false,
            removed: false,
            removal_open: false,
            browser_stop_open: false,
            mount_settled: false,
            indeterminate: false,
            pi_exit: None,
            daemon_exit: None,
        })
    }

    /// Record intent, run one short mutating client, and settle the local
    /// child. Returns its stdout only on a complete, successful exit. Any other
    /// outcome leaves the durable record for reconciliation.
    pub(super) fn spawn_owned(
        &mut self,
        resources: &mut ResourceManifest,
        r: &mut Resource,
        args: &[String],
    ) -> Result<Vec<u8>, ProbeError> {
        // Networks are not container mount consumers. All active container
        // starts must have their own split-create admission owner.
        if self.transition.state() == crate::worktree_trust::transition::PolicyState::Active
            && r.spec.operation != ProbeKind::Network
        {
            return Err(PreflightError::WorktreeAdmission.into());
        }
        self.check_selection()?;
        self.check_work()?;
        resources.begin(r.clone())?;
        self.active_probe = Some(r.name.clone());
        let mut command = self.command(args);
        let report = self.probe_supervisor.execute(&mut command);
        if matches!(
            &report,
            Err(crate::lifecycle::Error::Cancelled(_)
                | crate::lifecycle::Error::Spawn(_)
                | crate::lifecycle::Error::InvalidLimits)
        ) {
            // Supervisor guarantees these errors precede exec.
            r.not_spawned = true;
            r.local_reaped = true;
            r.removed = true;
            resources.update(r.clone())?;
            self.active_probe = None;
            resources.finish(&r.request_id, State::Failed)?;
            return Err(ProbeError::Failed);
        }
        if self.probe_supervisor.is_in_flight() {
            self.quarantine(resources, r)?;
            return Err(ProbeError::Indeterminate);
        }
        r.local_reaped = true;
        resources.update(r.clone())?;
        self.active_probe = None;
        let report = report.map_err(|_| ProbeError::Failed)?;
        if !matches!(report.outcome, Outcome::Exited(status) if status.success())
            || !report.stdout.is_complete()
            || !report.stderr.is_complete()
            || report.signal_error
            || report.wait_error
        {
            return Err(ProbeError::Failed);
        }
        Ok(report.stdout.raw_bytes().to_vec())
    }

    /// The one full ID a create command printed, recorded as observed.
    pub(super) fn observe_created(
        &mut self,
        resources: &mut ResourceManifest,
        r: &mut Resource,
        stdout: &[u8],
    ) -> Result<String, ProbeError> {
        let id = std::str::from_utf8(stdout)
            .ok()
            .map(str::trim_end)
            .filter(|id| full_id(id))
            .ok_or(ProbeError::Failed)?
            .to_owned();
        r.observed_id = Some(id.clone());
        resources.update(r.clone())?;
        Ok(id)
    }

    /// Create the run's private bridge network, recorded before creation.
    pub fn create_run_network(
        &mut self,
        resources: &mut ResourceManifest,
        request: &str,
    ) -> Result<RunNetwork, ProbeError> {
        self.owned_request(resources, request)?;
        self.check_work()?;
        self.check_daemon()?;
        let identity = HostIdentity::effective().map_err(|_| ProbeError::Failed)?;
        let spec = ProbeSpec {
            image: String::new(),
            uid: identity.uid(),
            gid: identity.gid(),
            operation: ProbeKind::Network,
            program_digest: command_digest(&json!([]))?,
        };
        let mut r = self.new_resource(resources, request, spec)?;
        let mut args: Vec<String> = ["network", "create", "--driver", "bridge"]
            .map(str::to_owned)
            .to_vec();
        for (key, value) in &r.labels {
            args.extend(["--label".into(), format!("{key}={value}")]);
        }
        args.push(r.name.clone());
        let stdout = self.spawn_owned(resources, &mut r, &args)?;
        let id = self.observe_created(resources, &mut r, &stdout)?;
        self.inspect_network(&r, &id, &mut CleanupBudget::new())?;
        Ok(RunNetwork { name: r.name })
    }

    /// Start the hardened sidecar detached on `network` and wait until it is
    /// healthy. On error the record stays for reconciliation.
    pub fn start_browser(
        &mut self,
        resources: &mut ResourceManifest,
        request: &str,
        network: &RunNetwork,
        inputs: BrowserInputs<'_>,
    ) -> Result<(), ProbeError> {
        self.owned_request(resources, request)?;
        self.check_work()?;
        let owned = resources.resources().iter().any(|r| {
            r.spec.operation == ProbeKind::Network
                && r.name == network.name
                && r.observed_id.is_some()
                && !r.removed
                && !r.indeterminate
        });
        if !owned {
            self.invalidate_live_services();
            return Err(ProbeError::Admission);
        }
        let server = inputs.server.to_str().ok_or(ProbeError::Failed)?.to_owned();
        private_file(inputs.server)?;
        self.transition
            .protect_bind_sources([inputs.server])
            .map_err(|_| PreflightError::WorktreeAdmission)?;
        check_browser_profile(inputs.seccomp)?;
        self.check_daemon()?;
        image_cache::verify_browser_candidate(
            self,
            inputs.image,
            inputs.identity,
            &crate::browser::assets::fingerprint_with_identity(inputs.identity),
        )?;
        if self.transition.state() == crate::worktree_trust::transition::PolicyState::Active {
            return self.start_claimed_browser(resources, request, network, inputs, server);
        }
        // Pi drives this Chromium, which could otherwise open the host's own
        // services through host.docker.internal. Like the apps, it gets only
        // the project's allowlist.
        let guard = self.start_guard(
            &[
                "--network".into(),
                network.name.clone(),
                "--network-alias".into(),
                "browser".into(),
            ],
            self.project_ports(),
        )?;
        let spec = spec(
            inputs.image,
            inputs.identity,
            ProbeKind::Browser {
                network: network.name.clone(),
                server_source: server.clone(),
                viewer: false,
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
        let mut seccomp = OsString::from("seccomp=");
        seccomp.push(inputs.seccomp);
        let mut mount = crate::sessions::bind_mount(inputs.server, SERVER_TARGET)
            .map_err(|_| ProbeError::Failed)?;
        mount.push(",readonly");
        args.extend([
            "--network".into(),
            guard.network(),
            "--user".into(),
            inputs.identity.docker_user(),
            "--cap-drop=ALL".into(),
            "--security-opt=no-new-privileges".into(),
            "--security-opt".into(),
            seccomp.into_string().map_err(|_| ProbeError::Failed)?,
            "--read-only".into(),
            "--shm-size=512m".into(),
            "--memory=2g".into(),
            format!("--pids-limit={PIDS}"),
            "--tmpfs".into(),
            format!("{}:{}", TMPFS.0, TMPFS.1),
            "--mount".into(),
            mount.into_string().map_err(|_| ProbeError::Failed)?,
        ]);
        args.push(r.image.clone());
        // The bundled profile file is read by the CLI; recheck it last.
        if private_file(inputs.seccomp)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            != Some(bundled_seccomp()?)
        {
            return Err(ProbeError::Failed);
        }
        self.guards.push((r.name.clone(), guard));
        let stdout = self.spawn_owned(resources, &mut r, &args)?;
        let id = self.observe_created(resources, &mut r, &stdout)?;
        let deadline = std::time::Instant::now() + READY_TIMEOUT;
        loop {
            self.check_work()?;
            let (exit, health) = self.inspect_browser(&r, &id, &mut CleanupBudget::new())?;
            match (exit, health.as_deref()) {
                (None, Some("healthy")) => return Ok(()),
                (None, Some("starting")) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(READY_POLL)
                }
                _ => return Err(ProbeError::Failed),
            }
        }
    }

    #[cfg(test)]
    pub(super) fn confirm_live_browser(
        &mut self,
        resources: &ResourceManifest,
        network_id: Option<&str>,
    ) -> Result<Option<PiGuardDebt>, ProbeError> {
        self.confirm_live_service(resources, GuardParentKind::Browser, network_id)
    }
    pub(super) fn has_detached_siblings(&self, resources: &ResourceManifest) -> bool {
        self.browser_live.is_some()
            || self.postgres_live.is_some()
            || [GuardParentKind::Postgres, GuardParentKind::Browser]
                .into_iter()
                .any(|kind| resources.guard(kind).is_some_and(|debt| !debt.settled))
    }
    pub(super) fn confirm_live_siblings(
        &mut self,
        resources: &ResourceManifest,
        parent: GuardParentKind,
        network_id: Option<&str>,
    ) -> Result<(Option<PiGuardDebt>, Option<PiGuardDebt>), ProbeError> {
        if parent == GuardParentKind::Postgres {
            return Ok((None, None));
        }
        let result = (|| {
            Ok((
                self.confirm_live_service(resources, GuardParentKind::Postgres, network_id)?,
                if matches!(parent, GuardParentKind::Pi | GuardParentKind::App) {
                    self.confirm_live_service(resources, GuardParentKind::Browser, network_id)?
                } else {
                    None
                },
            ))
        })();
        if result.is_err() {
            self.invalidate_live_services();
        }
        result
    }
    fn confirm_live_service(
        &mut self,
        resources: &ResourceManifest,
        kind: GuardParentKind,
        network_id: Option<&str>,
    ) -> Result<Option<PiGuardDebt>, ProbeError> {
        let live = match kind {
            GuardParentKind::Browser => self.browser_live.take(),
            GuardParentKind::Postgres => self.postgres_live.take(),
            _ => return Err(ProbeError::Admission),
        };
        let Some(mut live) = live else {
            return if resources.guard(kind).is_none_or(|g| g.settled) {
                Ok(None)
            } else {
                Err(ProbeError::Admission)
            };
        };
        let result = (|| {
            resources.verify_saved()?;
            if live.invalidated
                || !live.matches_manifest(resources)
                || network_id != Some(live.network_id.as_str())
            {
                return Err(ProbeError::Admission);
            }
            let debt = resources.guard(kind).ok_or(ProbeError::Admission)?;
            let r = resources
                .resources()
                .iter()
                .find(|r| r.request_id == debt.request)
                .ok_or(ProbeError::Admission)?;
            let id = r.observed_id.as_deref().ok_or(ProbeError::Admission)?;
            if debt.settled
                || !live.matches_resource(r)
                || !r.local_reaped
                || r.removed
                || r.removal_open
                || r.browser_stop_open
                || r.mount_settled
                || r.not_spawned
                || r.indeterminate
                || !live.pending.matches_created_id(id)
                || Some(live.pending.claim()) != r.mount_claim()
                || !resources
                    .records()
                    .iter()
                    .any(|j| j.request_id() == r.request_id && j.state() == State::Running)
            {
                return Err(ProbeError::Admission);
            }
            let origin = self.mount_origin()?;
            if origin
                != crate::worktree_trust::admission::EngineOrigin::from_digest(
                    r.selection.clone(),
                    r.daemon_id.clone(),
                )
                .map_err(|_| ProbeError::Indeterminate)?
            {
                return Err(PreflightError::Changed.into());
            }
            let network = match (kind, &r.spec.operation) {
                (GuardParentKind::Browser, ProbeKind::Browser { network, .. })
                | (GuardParentKind::Postgres, ProbeKind::Postgres { network, .. }) => network,
                _ => return Err(ProbeError::Admission),
            };
            if self.confirm_owned_network_name(resources, network)? != live.network_id {
                return Err(PreflightError::Changed.into());
            }
            self.verify_active_pi_guard(resources, r)?;
            live.pending
                .verify_live_receipt(r.mount_claim().ok_or(ProbeError::Admission)?, &origin, id)
                .map_err(|_| PreflightError::WorktreeAdmission)?;
            match (kind, &live.postgres_env) {
                (GuardParentKind::Browser, None) => {
                    if self.inspect_browser(r, id, &mut CleanupBudget::new())?
                        != (None, Some("healthy".into()))
                    {
                        return Err(ProbeError::Failed);
                    }
                }
                (GuardParentKind::Postgres, Some(env)) => {
                    env.verify_file()?;
                    let (inspection, state) =
                        self.inspect_postgres_resource(r, id, &mut CleanupBudget::new())?;
                    if state != postgres::PostgresState::Running {
                        return Err(ProbeError::Failed);
                    }
                    env.verify_container(&inspection)?;
                }
                _ => return Err(ProbeError::Admission),
            }
            self.verify_active_pi_guard(resources, r)?;
            Ok(Some(debt.clone()))
        })();
        if result.is_err() {
            live.invalidated = true;
        }
        match kind {
            GuardParentKind::Browser => self.browser_live = Some(live),
            GuardParentKind::Postgres => self.postgres_live = Some(live),
            _ => unreachable!(),
        };
        result
    }
    pub(super) fn confirm_detached_siblings_for_pi(
        &mut self,
        resources: &ResourceManifest,
        r: &Resource,
    ) -> Result<(), ProbeError> {
        if !matches!(r.spec.operation, ProbeKind::Pi { .. }) {
            return Ok(());
        }
        if !self.has_detached_siblings(resources) {
            return Ok(());
        }
        let result = (|| {
            let ProbeKind::Pi {
                network: Some(network),
                ..
            } = &r.spec.operation
            else {
                return Err(ProbeError::Admission);
            };
            let id = self.confirm_owned_network_name(resources, network)?;
            self.confirm_live_siblings(resources, GuardParentKind::Pi, Some(&id))?;
            Ok(())
        })();
        if result.is_err() {
            self.invalidate_live_services();
        }
        result
    }
    pub(super) fn release_detached_live_for_cleanup(
        &mut self,
        resources: &ResourceManifest,
    ) -> Result<(), ProbeError> {
        for live in [self.browser_live.as_ref(), self.postgres_live.as_ref()]
            .into_iter()
            .flatten()
        {
            resources.verify_saved()?;
            if !live.matches_manifest(resources)
                || !resources
                    .resources()
                    .iter()
                    .any(|r| live.matches_resource(r))
            {
                return Err(ProbeError::Indeterminate);
            }
        }
        // Releasing the local admission leases preserves exact durable
        // receipts. Cleanup can recover them, but never recover start proof.
        self.browser_live = None;
        self.postgres_live = None;
        Ok(())
    }
    /// The active sidecar owns its finite create/start clients independently
    /// of its running service and its held network guard.
    fn start_claimed_browser(
        &mut self,
        resources: &mut ResourceManifest,
        request: &str,
        network: &RunNetwork,
        inputs: BrowserInputs<'_>,
        server: String,
    ) -> Result<(), ProbeError> {
        use crate::{
            broker::resources::GuardParentKind,
            worktree_trust::admission::{AdmissionTxn, EngineOrigin},
        };
        if self.pi_startup_evidence.is_some()
            || self.claimed_probe_flight.is_some()
            || self.pi_mount_use.is_some()
            || self.app_mount_use.is_some()
            || self.active_pi.is_some()
            || self.browser_live.is_some()
        {
            return Err(PreflightError::ChildPending.into());
        }
        let mounts = active_browser_mounts(inputs.server)?;
        let expected_network = self.confirm_pi_network(resources, network)?;
        let origin = self.mount_origin()?;
        let mut r = self.new_resource(
            resources,
            request,
            spec(
                inputs.image,
                inputs.identity,
                ProbeKind::Browser {
                    network: network.name.clone(),
                    server_source: server,
                    viewer: false,
                    guard_claim: None,
                    holder: None,
                },
                &[],
            )?,
        )?;
        let recorded = EngineOrigin::from_digest(r.selection.clone(), r.daemon_id.clone())
            .map_err(|_| ProbeError::Indeterminate)?;
        if origin != recorded {
            self.invalidate_live_services();
            return Err(PreflightError::Changed.into());
        }
        let mut controls = vec![
            resources.directory().to_owned(),
            inputs.server.to_owned(),
            inputs.seccomp.to_owned(),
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
        let (holder, guard_claim) = self.start_active_browser_guard(
            resources,
            request,
            &r.name,
            &[
                "--network".into(),
                network.name.clone(),
                "--network-alias".into(),
                "browser".into(),
            ],
            Some(&expected_network),
            self.project_ports(),
            &controls,
        )?;
        if let ProbeKind::Browser {
            holder: slot,
            guard_claim: claim,
            ..
        } = &mut r.spec.operation
        {
            *slot = Some(holder.clone());
            *claim = Some(guard_claim);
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
            inputs.identity.docker_user(),
            "--cap-drop=ALL".into(),
            "--security-opt=no-new-privileges".into(),
            "--security-opt".into(),
            format!(
                "seccomp={}",
                inputs.seccomp.to_str().ok_or(ProbeError::Failed)?
            ),
            "--read-only".into(),
            "--shm-size=512m".into(),
            "--memory=2g".into(),
            format!("--pids-limit={PIDS}"),
        ]);
        for arg in mounts.args().map_err(|_| ProbeError::Admission)? {
            args.push(arg.into_string().map_err(|_| ProbeError::Admission)?);
        }
        args.push(r.image.clone());
        self.confirm_browser_boundary(resources, network, &expected_network, &origin)?;
        let binds = mounts.host_binds().cloned().collect::<Vec<_>>();
        let txn = AdmissionTxn::open_active(&self.transition)
            .map_err(|_| PreflightError::WorktreeAdmission)?;
        txn.recover_released_prepared()
            .map_err(|_| PreflightError::WorktreeAdmission)?;
        let reserved = txn
            .reserve_helper_with_controls(&binds, origin.clone(), &controls)
            .map_err(|_| PreflightError::WorktreeAdmission)?;
        r.helper_mount_claim = Some(reserved.claim().to_owned());
        self.check_work()?;
        resources.begin(r.clone())?;
        if let Err(error) = self.link_active_guard(resources, GuardParentKind::Browser) {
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
            fixed::ClaimedCreateInput::Browser(inputs.seccomp),
        )?;
        let id = r.observed_id.clone().ok_or(ProbeError::Indeterminate)?;
        let claim = r.mount_claim().ok_or(ProbeError::Indeterminate)?.to_owned();
        self.check_work()?;
        self.confirm_browser_boundary(resources, network, &expected_network, &origin)?;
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
            self.confirm_browser_boundary(resources, network, &expected_network, &origin)?;
            self.verify_active_pi_guard(resources, &r)?;
            let (inspection, _, _) =
                self.inspect_browser_resource(&r, &id, &mut CleanupBudget::new())?;
            if inspection["state"]["Status"] != "created" {
                return Err(ProbeError::Indeterminate);
            }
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
        let deadline = std::time::Instant::now() + READY_TIMEOUT;
        loop {
            self.check_work()?;
            self.confirm_browser_boundary(resources, network, &expected_network, &origin)?;
            self.verify_active_pi_guard(resources, &r)?;
            pending
                .verify_live_receipt(&claim, &origin, &id)
                .map_err(|_| PreflightError::WorktreeAdmission)?;
            let (exit, health) = self.inspect_browser(&r, &id, &mut CleanupBudget::new())?;
            match (exit, health.as_deref()) {
                (None, Some("healthy")) => {
                    self.confirm_browser_boundary(resources, network, &expected_network, &origin)?;
                    self.verify_active_pi_guard(resources, &r)?;
                    self.browser_live = Some(DetachedLive {
                        directory: resources.directory().to_owned(),
                        run: resources.run_id().into(),
                        network_id: expected_network,
                        resource: r,
                        pending,
                        postgres_env: None,
                        invalidated: false,
                    });
                    return Ok(());
                }
                (None, Some("starting")) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(READY_POLL)
                }
                _ => return Err(ProbeError::Failed),
            }
        }
    }

    // Full sibling proof must stay outside the Browser create reservation.
    fn confirm_browser_boundary(
        &mut self,
        resources: &ResourceManifest,
        network: &RunNetwork,
        expected_network: &str,
        origin: &crate::worktree_trust::admission::EngineOrigin,
    ) -> Result<(), ProbeError> {
        let result = (|| {
            if self.mount_origin()? != *origin
                || self.confirm_pi_network(resources, network)? != expected_network
            {
                return Err(PreflightError::Changed.into());
            }
            self.confirm_live_siblings(
                resources,
                GuardParentKind::Browser,
                Some(expected_network),
            )?;
            Ok(())
        })();
        if result.is_err() {
            self.invalidate_live_services();
        }
        result
    }
    /// Strict sidecar shape. Returns the exit code once exited, and the
    /// health status while running.
    pub(super) fn inspect_browser(
        &mut self,
        r: &Resource,
        id: &str,
        budget: &mut CleanupBudget,
    ) -> Result<(Option<i64>, Option<String>), ProbeError> {
        self.inspect_browser_resource(r, id, budget)
            .map(|(_, exit, health)| (exit, health))
    }
    pub(super) fn inspect_browser_resource(
        &mut self,
        r: &Resource,
        id: &str,
        budget: &mut CleanupBudget,
    ) -> Result<(Value, Option<i64>, Option<String>), ProbeError> {
        let bytes =
            self.control_query(&["container", "inspect", "--format", CONTAINER, id], budget)?;
        let v: Value = serde_json::from_slice(&bytes).map_err(|_| ProbeError::Indeterminate)?;
        let (exit, health) = browser_shape(r, id, &v)?;
        Ok((v, exit, health))
    }
}
// Active observations also require the recorded server source to remain
// available at its canonical path; a saved container shape alone is not readiness.
fn browser_shape(
    r: &Resource,
    id: &str,
    v: &Value,
) -> Result<(Option<i64>, Option<String>), ProbeError> {
    let ProbeKind::Browser {
        network,
        server_source,
        viewer,
        holder,
        guard_claim,
    } = &r.spec.operation
    else {
        return Err(ProbeError::Indeterminate);
    };
    let (c, h, s) = (&v["config"], &v["host"], &v["state"]);
    let ports = if *viewer {
        json!({LEGACY_VIEWER_PORT: [{"HostIp": "127.0.0.1", "HostPort": ""}]})
    } else {
        json!({})
    };
    if v["id"] != id
        || v["name"] != format!("/{}", r.name)
        || v["image"] != r.image
        || c["Image"] != r.image
        || c["User"] != format!("{}:{}", r.spec.uid, r.spec.gid)
        || c["Entrypoint"] != json!(ENTRYPOINT)
        || command_digest(&json!(c["Cmd"].as_array().cloned().unwrap_or_default()))?
            != r.spec.program_digest
        || c["Tty"] != false
        || c["OpenStdin"] != false
        || !labels_match(&r.labels, &c["Labels"])
        || !null_or_empty_object(&c["Volumes"])
        || h["NetworkMode"] != network_mode(network, holder.as_deref())
        || h["ReadonlyRootfs"] != true
        || h["Privileged"] != false
        || h["AutoRemove"] != false
        || h["RestartPolicy"] != json!({"Name":"no","MaximumRetryCount":0})
        || h["CapDrop"] != json!(["ALL"])
        || !security_match(&h["SecurityOpt"])?
        || ["CapAdd", "GroupAdd", "Binds", "Devices", "ExtraHosts"]
            .iter()
            .any(|key| !null_or_empty_array(&h[key]))
        || h["PidMode"] != ""
        || h["UsernsMode"] != ""
        || h["Tmpfs"] != json!({TMPFS.0: TMPFS.1})
        || h["ShmSize"] != SHM_BYTES
        || h["Memory"] != MEMORY_BYTES
        || h["PidsLimit"] != PIDS
        || (if *viewer {
            h["PortBindings"] != ports
        } else {
            !null_or_empty_object(&h["PortBindings"])
        })
        || !mounts_match(r, &v["mounts"], &h["Mounts"])
        || s["Error"] != ""
        || s["OOMKilled"] != false
        || s["Dead"] != false
    {
        return Err(ProbeError::Indeterminate);
    }
    let active = guard_claim.is_some();
    if active {
        if c["StdinOnce"] != false
            || (!c["Cmd"].is_null() && !c["Cmd"].is_array())
            || h["PublishAllPorts"] != false
            || h["IpcMode"] != "private"
            || !null_or_empty_array(&h["DeviceRequests"])
            || s["Paused"] != false
            || s["Restarting"] != false
        {
            return Err(ProbeError::Indeterminate);
        }
        active_browser_mounts(Path::new(server_source))?
            .observe(&json!({"HostConfig":h,"Mounts":v["mounts"]}), &[])
            .map_err(|_| ProbeError::Indeterminate)?;
    }
    let health = s["Health"]["Status"].as_str().map(str::to_owned);
    match (s["Status"].as_str(), s["Running"].as_bool()) {
        (Some("exited"), Some(false)) => s["ExitCode"]
            .as_i64()
            .filter(|code| (0..=255).contains(code))
            .map(|code| (Some(code), health))
            .ok_or(ProbeError::Indeterminate),
        (Some("running"), Some(true)) => Ok((None, health)),
        (Some("created"), Some(false)) => Ok((None, if active { None } else { health })),
        _ => Err(ProbeError::Indeterminate),
    }
}

impl ManagedDocker {
    fn inspect_network(
        &mut self,
        r: &Resource,
        id: &str,
        budget: &mut CleanupBudget,
    ) -> Result<(), ProbeError> {
        self.inspect_network_shape(r, id, budget, true)
    }
    /// An owned-network observation used by Pi admission is also part of
    /// any retained live sibling proof, even if it fails before that proof's
    /// full verification can run.
    pub(super) fn confirm_pi_network(
        &mut self,
        resources: &ResourceManifest,
        network: &RunNetwork,
    ) -> Result<String, ProbeError> {
        let result = self.confirm_owned_run_network(resources, network);
        if result.is_err() {
            self.invalidate_live_services();
        }
        result
    }
    pub(in crate::docker::managed) fn invalidate_live_services(&mut self) {
        if let Some(pi) = self.pi_attached.as_mut() {
            pi.invalidated = true;
        }
        for service in [self.browser_live.as_mut(), self.postgres_live.as_mut()]
            .into_iter()
            .flatten()
        {
            service.invalidated = true;
        }
    }
    pub(super) fn confirm_owned_run_network(
        &mut self,
        resources: &ResourceManifest,
        network: &RunNetwork,
    ) -> Result<String, ProbeError> {
        self.confirm_owned_network_name(resources, &network.name)
    }
    pub(super) fn confirm_owned_network_name(
        &mut self,
        resources: &ResourceManifest,
        network: &str,
    ) -> Result<String, ProbeError> {
        resources.verify_saved()?;
        let r = resources
            .resources()
            .iter()
            .find(|r| {
                r.spec.operation == ProbeKind::Network
                    && r.name == network
                    && r.local_reaped
                    && !r.removed
                    && !r.indeterminate
            })
            .ok_or(ProbeError::Admission)?;
        let id = r
            .observed_id
            .as_deref()
            .filter(|id| full_id(id))
            .ok_or(ProbeError::Admission)?;
        if r.selection != self.selection_digest()
            || !resources
                .records()
                .iter()
                .any(|j| j.request_id() == r.request_id && j.state() == State::Running)
        {
            return Err(ProbeError::Admission);
        }
        self.check_daemon()?;
        if self.daemon_id.as_deref() != Some(&r.daemon_id) {
            return Err(PreflightError::Changed.into());
        }
        self.inspect_network_shape(r, id, &mut CleanupBudget::new(), false)?;
        Ok(id.into())
    }
    fn inspect_network_shape(
        &mut self,
        r: &Resource,
        id: &str,
        budget: &mut CleanupBudget,
        require_empty: bool,
    ) -> Result<(), ProbeError> {
        let bytes = self.control_query(&["network", "inspect", "--format", NETWORK, id], budget)?;
        let v: Value = serde_json::from_slice(&bytes).map_err(|_| ProbeError::Indeterminate)?;
        let labels = serde_json::to_value(&r.labels).map_err(|_| ProbeError::Indeterminate)?;
        if v["id"] != id
            || v["name"] != r.name.as_str()
            || v["driver"] != "bridge"
            || v["scope"] != "local"
            || v["internal"] != false
            || v["attachable"] != false
            || v["ingress"] != false
            || v["labels"] != labels
            // Creation and removal require an empty network; verification
            // for another consumer also accepts existing attached services.
            || (if require_empty{!null_or_empty_object(&v["containers"])}else{!v["containers"].is_null()&&!v["containers"].is_object()})
        {
            return Err(ProbeError::Indeterminate);
        }
        Ok(())
    }

    fn network_ids(
        &mut self,
        filter: &str,
        budget: &mut CleanupBudget,
    ) -> Result<BTreeSet<String>, ProbeError> {
        let bytes = self.control_query(
            &[
                "network",
                "ls",
                "--no-trunc",
                "--filter",
                filter,
                "--format",
                "{{json .ID}}",
            ],
            budget,
        )?;
        let ids = json_lines(&bytes)?;
        if ids.iter().any(|id| !full_id(id)) || ids.len() > 1 {
            return Err(ProbeError::Indeterminate);
        }
        Ok(ids)
    }

    pub(super) fn cleanup_network(
        &mut self,
        resources: &mut ResourceManifest,
        r: &mut Resource,
        budget: &mut CleanupBudget,
    ) -> Result<(), ProbeError> {
        if self.selection_digest() != r.selection {
            return Err(PreflightError::Changed.into());
        }
        self.control_daemon(budget)?;
        if self.daemon_id.as_deref() != Some(r.daemon_id.as_str()) {
            self.changed = true;
            return Err(PreflightError::Changed.into());
        }
        let by_name = format!("name=^{}$", r.name);
        let ids = self.network_ids(&by_name, budget)?;
        let Some(id) = ids.first().cloned() else {
            if let Some(id) = r.observed_id.clone() {
                if r.local_reaped && self.network_ids(&format!("id={id}"), budget)?.is_empty() {
                    r.removed = true;
                    resources.update(r.clone())?;
                    return Ok(());
                }
            }
            return Err(ProbeError::Indeterminate);
        };
        if r.observed_id.as_ref().is_some_and(|old| *old != id) || !r.local_reaped {
            return Err(ProbeError::Indeterminate);
        }
        self.inspect_network(r, &id, budget)?;
        r.observed_id = Some(id.clone());
        resources.update(r.clone())?;
        self.control_query(&["network", "rm", &id], budget)?;
        if !self.network_ids(&by_name, budget)?.is_empty()
            || !self.network_ids(&format!("id={id}"), budget)?.is_empty()
        {
            return Err(ProbeError::Indeterminate);
        }
        r.removed = true;
        resources.update(r.clone())?;
        Ok(())
    }
}
