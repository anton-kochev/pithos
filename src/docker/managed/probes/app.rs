//! Project app containers on the run network: durable intent before `run`,
//! strict inspection, bounded logs, removal only by exact immutable ID.

use super::*;

/// Every app runs as this fixed non-root user, never the image's choice.
const APP_USER: (u32, u32) = (65532, 65532);
const TMPFS: (&str, &str) = ("/tmp", "rw,nosuid,nodev,size=256m,mode=1777");
const MEMORY_BYTES: i64 = 1 << 30;
const PIDS: i64 = 256;
const START_TIMEOUT: Duration = Duration::from_secs(60);
const START_POLL: Duration = Duration::from_millis(250);
const MAX_TAIL: u16 = 200;
const MAX_LOG_BYTES: usize = 64 * 1024;

/// Host-validated inputs for one app container.
pub struct AppInputs<'a> {
    pub image: &'a ImmutableImageId,
    pub app: &'a str,
    pub network: &'a RunNetwork,
    /// Empty uses the image's own command.
    pub command: &'a [String],
}

/// Observed container state, not HTTP readiness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppState {
    pub running: bool,
    pub exit_code: Option<i64>,
    pub health: Option<String>,
}

/// A bounded prefix of the app's combined stdout/stderr tail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppLogs {
    pub text: String,
    pub truncated: bool,
}

#[derive(PartialEq, Eq)]
struct AppPredecessors {
    pi: Option<PiGuardDebt>,
    postgres: Option<PiGuardDebt>,
    browser: Option<PiGuardDebt>,
}
impl AppPredecessors {
    fn debts(&self) -> LiveServiceDebts<'_> {
        LiveServiceDebts {
            pi: self.pi.as_ref(),
            postgres: self.postgres.as_ref(),
            browser: self.browser.as_ref(),
        }
    }
}

#[cfg(test)]
#[test]
fn active_app_has_no_bind_or_image_volume_and_inspects_exact_policy() {
    let plan = active_app_mounts(&Value::Null).unwrap();
    assert_eq!(plan.host_binds().count(), 0);
    assert_eq!(
        plan.args().unwrap(),
        vec![
            std::ffi::OsString::from("--tmpfs"),
            format!("{}:{}", TMPFS.0, TMPFS.1).into()
        ]
    );
    assert!(active_app_mounts(&json!({"/data":{}})).is_err());
    let id = "b".repeat(64);
    let name = format!("pithos-probe-{}", "a".repeat(32));
    let image = format!("sha256:{}", "e".repeat(64));
    let holder = "f".repeat(64);
    let network = format!("pithos-probe-{}", "c".repeat(32));
    let labels = Resource::labels("run-1", "app", &name);
    let command = json!(["fixture"]);
    let spec = ProbeSpec {
        image: image.clone(),
        uid: APP_USER.0,
        gid: APP_USER.1,
        operation: ProbeKind::App {
            network,
            logical: "api".into(),
            host: "fixture-api".into(),
            guard_claim: Some("3".repeat(64)),
            holder: Some(holder.clone()),
        },
        program_digest: command_digest(&command).unwrap(),
    };
    let r = Resource {
        request_id: "app".into(),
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
    let v = json!({"id":id,"name":format!("/{name}"),"image":image,"config":{"Image":image,"User":"65532:65532","Cmd":command,"Entrypoint":null,"Tty":false,"OpenStdin":false,"StdinOnce":false,"Labels":labels,"Volumes":null},"host":{"NetworkMode":format!("container:{holder}"),"ReadonlyRootfs":true,"Privileged":false,"AutoRemove":false,"RestartPolicy":{"Name":"no","MaximumRetryCount":0},"CapDrop":["ALL"],"SecurityOpt":["no-new-privileges"],"PidMode":"","IpcMode":"private","UsernsMode":"","Tmpfs":{TMPFS.0:TMPFS.1},"Memory":MEMORY_BYTES,"PidsLimit":PIDS,"PublishAllPorts":false,"Mounts":[]},"mounts":[],"state":{"Status":"running","Running":true,"Paused":false,"Restarting":false,"OOMKilled":false,"Dead":false,"Error":"","ExitCode":0}});
    assert!(app_shape(&r, &id, &v).unwrap().running);
    for (pointer, value) in [
        ("/host/IpcMode", json!("host")),
        ("/host/DeviceRequests", json!([{}])),
        ("/host/VolumesFrom", json!(["unexpected"])),
        (
            "/host/Mounts",
            json!([{"Type":"volume","Target":"/unexpected"}]),
        ),
        ("/host/Tmpfs", json!({})),
        ("/config/Volumes", json!({"/unexpected":{}})),
        ("/config/StdinOnce", json!(true)),
        ("/config/Entrypoint", json!([false])),
        ("/state/Paused", json!(true)),
        ("/state/Restarting", json!(true)),
        ("/state/OOMKilled", json!(true)),
        ("/state/Health", json!({"Status":"unknown"})),
    ] {
        let mut wrong = v.clone();
        let (parent, key) = pointer.rsplit_once('/').unwrap();
        wrong.pointer_mut(parent).unwrap()[key] = value;
        assert!(app_shape(&r, &id, &wrong).is_err(), "{pointer}");
    }
    let mut missing = v.clone();
    missing.as_object_mut().unwrap().remove("mounts");
    assert!(
        app_shape(&r, &id, &missing).is_err(),
        "missing effective inventory is not an empty inventory"
    );
    missing = v.clone();
    missing["config"].as_object_mut().unwrap().remove("Volumes");
    assert!(
        app_shape(&r, &id, &missing).is_err(),
        "missing image-volume observation"
    );
    let mut explicit_empty = v.clone();
    explicit_empty["mounts"] = Value::Null;
    assert!(app_shape(&r, &id, &explicit_empty).unwrap().running);
    let mut closed = v;
    closed["state"]["Status"] = json!("exited");
    closed["state"]["Running"] = json!(false);
    closed["state"]["OOMKilled"] = json!(true);
    closed["state"]["ExitCode"] = json!(137);
    assert_eq!(app_shape(&r, &id, &closed).unwrap().exit_code, Some(137));
}

impl ManagedDocker {
    fn app_record(
        &self,
        resources: &ResourceManifest,
        request: &str,
    ) -> Result<Resource, ProbeError> {
        resources
            .resources()
            .iter()
            .find(|r| r.request_id == request && matches!(r.spec.operation, ProbeKind::App { .. }))
            .cloned()
            .ok_or(ProbeError::Failed)
    }

    /// Start an app detached on the run network and wait until it runs (and
    /// is healthy, if the image defines a health check). Returns its host
    /// name there. An app that exits stays recorded for status and logs.
    pub fn start_app(
        &mut self,
        resources: &mut ResourceManifest,
        request: &str,
        inputs: AppInputs<'_>,
    ) -> Result<String, ProbeError> {
        self.owned_request(resources, request)?;
        if !crate::broker::app::valid_app_name(inputs.app)
            || !crate::broker::app::valid_app_command(inputs.command)
        {
            return Err(PreflightError::InvalidInput.into());
        }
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
        self.check_daemon()?;
        let run = resources.run_id().to_owned();
        image_cache::verify_app(self, inputs.image, &run, inputs.app)?;
        let host = crate::broker::app::app_host(&run, inputs.app);
        let user = HostIdentity::new(APP_USER.0, APP_USER.1).map_err(|_| ProbeError::Failed)?;
        if self.transition.state() == crate::worktree_trust::transition::PolicyState::Active {
            return self.start_claimed_app(resources, request, inputs, user, host);
        }
        // The app is Pi's code: it reaches the host only on the project's
        // `host_access` ports. Its holder owns the network and the alias.
        let guard = self.start_guard(
            &[
                "--network".into(),
                inputs.network.name().to_owned(),
                "--network-alias".into(),
                host.clone(),
            ],
            self.project_ports(),
        )?;
        let spec = spec(
            inputs.image,
            user,
            ProbeKind::App {
                network: inputs.network.name().to_owned(),
                logical: inputs.app.to_owned(),
                host: host.clone(),
                guard_claim: None,
                holder: Some(guard.id().to_owned()),
            },
            inputs.command,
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
            "--memory=1g".into(),
            format!("--pids-limit={PIDS}"),
            "--tmpfs".into(),
            format!("{}:{}", TMPFS.0, TMPFS.1),
            r.image.clone(),
        ]);
        args.extend(inputs.command.iter().cloned());
        self.guards.push((r.name.clone(), guard));
        let stdout = self.spawn_owned(resources, &mut r, &args)?;
        let id = self.observe_created(resources, &mut r, &stdout)?;
        let deadline = std::time::Instant::now() + START_TIMEOUT;
        loop {
            self.check_work()?;
            let state = self.inspect_app(&r, &id, &mut CleanupBudget::new())?;
            match (state.running, state.health.as_deref()) {
                (true, None | Some("healthy")) => return Ok(host),
                (true, Some("starting")) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(START_POLL)
                }
                _ => return Err(ProbeError::Failed),
            }
        }
    }

    pub(super) fn confirm_app_image(
        &mut self,
        image: &str,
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
        active_app_mounts(
            observation
                .get("volumes")
                .ok_or(ProbeError::Indeterminate)?,
        )
    }

    fn confirm_app_predecessors(
        &mut self,
        resources: &ResourceManifest,
        network: &str,
    ) -> Result<AppPredecessors, ProbeError> {
        let pi = self.confirm_live_pi(resources, network)?;
        if pi.is_none() && self.has_detached_siblings(resources) {
            return Err(PreflightError::ChildPending.into());
        }
        let (postgres, browser) =
            self.confirm_live_siblings(resources, GuardParentKind::App, Some(network))?;
        Ok(AppPredecessors {
            pi,
            postgres,
            browser,
        })
    }

    // Standalone App or an exact attached Pi with its independently live
    // Postgres/Browser predecessors on the same owned network.
    fn start_claimed_app(
        &mut self,
        resources: &mut ResourceManifest,
        request: &str,
        inputs: AppInputs<'_>,
        user: HostIdentity,
        host: String,
    ) -> Result<String, ProbeError> {
        use crate::worktree_trust::admission::{AdmissionTxn, EngineOrigin};
        if self.pi_startup_evidence.is_some()
            || self.claimed_probe_flight.is_some()
            || self.app_mount_use.is_some()
            || self.has_child()
            || self.active_probe.is_some()
        {
            return Err(PreflightError::ChildPending.into());
        }
        let mounts = self.confirm_app_image(inputs.image.as_str(), &mut CleanupBudget::new())?;
        let expected_network = self.confirm_pi_network(resources, inputs.network)?;
        let predecessors = self.confirm_app_predecessors(resources, &expected_network)?;
        if !resources.is_settled_except_app_predecessors(predecessors.debts()) {
            return Err(ProbeError::Admission);
        }
        let origin = self.mount_origin()?;
        let mut r = self.new_resource(
            resources,
            request,
            spec(
                inputs.image,
                user,
                ProbeKind::App {
                    network: inputs.network.name().to_owned(),
                    logical: inputs.app.to_owned(),
                    host: host.clone(),
                    guard_claim: None,
                    holder: None,
                },
                inputs.command,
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
        let (holder, claim) = self.start_active_guard(
            resources,
            GuardParentKind::App,
            request,
            &r.name,
            &[
                "--network".into(),
                inputs.network.name().to_owned(),
                "--network-alias".into(),
                host.clone(),
            ],
            Some(&expected_network),
            self.project_ports(),
            &controls,
            #[cfg(test)]
            None,
        )?;
        if let ProbeKind::App {
            holder: slot,
            guard_claim,
            ..
        } = &mut r.spec.operation
        {
            *slot = Some(holder.clone());
            *guard_claim = Some(claim.clone());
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
            "--memory=1g".into(),
            format!("--pids-limit={PIDS}"),
        ]);
        for arg in mounts.args().map_err(|_| ProbeError::Admission)? {
            args.push(arg.into_string().map_err(|_| ProbeError::Admission)?);
        }
        args.push(r.image.clone());
        args.extend(inputs.command.iter().cloned());
        if self.mount_origin()? != origin
            || self.confirm_pi_network(resources, inputs.network)? != expected_network
        {
            self.invalidate_live_services();
            return Err(PreflightError::Changed.into());
        }
        if self.confirm_app_predecessors(resources, &expected_network)? != predecessors {
            self.invalidate_live_services();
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
        if let Err(error) = self.link_active_guard_claim(resources, GuardParentKind::App, &claim) {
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
            fixed::ClaimedCreateInput::App,
        )?;
        let id = r.observed_id.clone().ok_or(ProbeError::Indeterminate)?;
        self.confirm_app_start_boundary(
            resources,
            &r,
            &origin,
            &expected_network,
            &pending,
            &id,
            &predecessors,
        )?;
        r.local_reaped = false;
        if let Err(error) = resources.update(r.clone()) {
            r.local_reaped = true;
            self.pi_startup_evidence = Some(PiStartupEvidence::new(resources, r, None));
            return Err(error.into());
        }
        let final_check = (|| -> Result<(), ProbeError> {
            self.confirm_app_image(&r.image, &mut CleanupBudget::new())?;
            let (inspection, _) = self.inspect_app_resource(&r, &id, &mut CleanupBudget::new())?;
            if inspection["state"]["Status"] != "created" {
                return Err(ProbeError::Indeterminate);
            }
            self.confirm_app_start_boundary(
                resources,
                &r,
                &origin,
                &expected_network,
                &pending,
                &id,
                &predecessors,
            )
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
        let deadline = std::time::Instant::now() + START_TIMEOUT;
        loop {
            self.confirm_app_start_boundary(
                resources,
                &r,
                &origin,
                &expected_network,
                &pending,
                &id,
                &predecessors,
            )?;
            let state = self.inspect_app(&r, &id, &mut CleanupBudget::new())?;
            match (state.running, state.health.as_deref()) {
                (true, None | Some("healthy")) => {
                    self.confirm_app_start_boundary(
                        resources,
                        &r,
                        &origin,
                        &expected_network,
                        &pending,
                        &id,
                        &predecessors,
                    )?;
                    return Ok(host);
                }
                (true, Some("starting")) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(START_POLL)
                }
                _ => return Err(ProbeError::Failed),
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn confirm_app_start_boundary(
        &mut self,
        resources: &ResourceManifest,
        r: &Resource,
        origin: &crate::worktree_trust::admission::EngineOrigin,
        expected_network: &str,
        pending: &crate::worktree_trust::admission::PendingUse,
        id: &str,
        predecessors: &AppPredecessors,
    ) -> Result<(), ProbeError> {
        self.check_work()?;
        let ProbeKind::App { network, .. } = &r.spec.operation else {
            return Err(ProbeError::Admission);
        };
        let observed_network = self.confirm_owned_network_name(resources, network);
        if observed_network.as_deref().ok() != Some(expected_network) {
            self.invalidate_live_services();
            return Err(observed_network
                .err()
                .unwrap_or_else(|| PreflightError::Changed.into()));
        }
        if self.mount_origin()? != *origin
            || &self.confirm_app_predecessors(resources, expected_network)? != predecessors
        {
            self.invalidate_live_services();
            return Err(PreflightError::Changed.into());
        }
        self.verify_active_pi_guard(resources, r)?;
        pending
            .verify_live_receipt(r.mount_claim().ok_or(ProbeError::Admission)?, origin, id)
            .map_err(|_| PreflightError::WorktreeAdmission.into())
    }

    // Status and logs may use a recovered receipt to observe an exact ID,
    // but they must not turn the observation into fresh launch authority.
    fn verify_app_observation(
        &mut self,
        resources: &ResourceManifest,
        r: &Resource,
        id: &str,
        budget: &mut CleanupBudget,
    ) -> Result<(), ProbeError> {
        use crate::worktree_trust::admission::{AdmissionTxn, EngineOrigin};
        let Some(claim) = r.mount_claim() else {
            return Ok(());
        };
        resources.verify_saved()?;
        if !r.local_reaped || r.removed || r.indeterminate || r.mount_settled {
            return Err(ProbeError::Indeterminate);
        }
        let origin = self.control_mount_origin(budget)?;
        if origin
            != EngineOrigin::from_digest(r.selection.clone(), r.daemon_id.clone())
                .map_err(|_| ProbeError::Indeterminate)?
        {
            return Err(PreflightError::Changed.into());
        }
        if let Some((name, pending)) = &self.app_mount_use {
            if name != &r.name {
                return Err(ProbeError::Indeterminate);
            }
            pending
                .verify_removal_receipt(claim, &origin, id)
                .map_err(|_| ProbeError::Indeterminate)
        } else {
            let pending = AdmissionTxn::open_active(&self.transition)
                .and_then(|txn| txn.recover_claim(claim, &origin))
                .map_err(|_| ProbeError::Indeterminate)?;
            pending
                .verify_removal_receipt(claim, &origin, id)
                .map_err(|_| ProbeError::Indeterminate)
        }
    }

    /// Current state of a recorded, not yet removed app.
    pub fn app_status(
        &mut self,
        resources: &ResourceManifest,
        request: &str,
    ) -> Result<AppState, ProbeError> {
        let r = self.app_record(resources, request)?;
        let id = r
            .observed_id
            .clone()
            .filter(|_| !r.removed && !r.indeterminate);
        let id = id.ok_or(ProbeError::Failed)?;
        let mut budget = CleanupBudget::new();
        self.verify_app_observation(resources, &r, &id, &mut budget)?;
        let state = self.inspect_app(&r, &id, &mut budget)?;
        self.verify_app_observation(resources, &r, &id, &mut budget)?;
        Ok(state)
    }

    /// The last `tail` lines (at most 200) of stdout then stderr, capped at
    /// 64 KiB. Log text is app output: untrusted, never parsed.
    pub fn app_logs(
        &mut self,
        resources: &ResourceManifest,
        request: &str,
        tail: u16,
    ) -> Result<AppLogs, ProbeError> {
        let r = self.app_record(resources, request)?;
        let id = r
            .observed_id
            .clone()
            .filter(|_| !r.removed && !r.indeterminate);
        let id = id.ok_or(ProbeError::Failed)?;
        // A running Pi is not in the way: services and apps run beside it.
        if self.has_child() || self.active_probe.is_some() {
            return Err(PreflightError::ChildPending.into());
        }
        self.check_work()?;
        self.check_daemon()?;
        // Revalidate ownership before reading from the ID.
        let mut budget = CleanupBudget::new();
        self.inspect_app(&r, &id, &mut budget)?;
        self.verify_app_observation(resources, &r, &id, &mut budget)?;
        let tail = tail.clamp(1, MAX_TAIL).to_string();
        let mut command = self.command(&["logs".into(), "--tail".into(), tail, id.clone()]);
        let report = self
            .probe_supervisor
            .execute(&mut command)
            .map_err(|_| ProbeError::Failed)?;
        self.check_selection()?;
        if !matches!(report.outcome, Outcome::Exited(status) if status.success())
            || report.signal_error
            || report.wait_error
        {
            return Err(ProbeError::Failed);
        }
        self.verify_app_observation(resources, &r, &id, &mut budget)?;
        let mut bytes = report.stdout.raw_bytes().to_vec();
        bytes.extend_from_slice(report.stderr.raw_bytes());
        let mut truncated = !report.stdout.is_complete() || !report.stderr.is_complete();
        if bytes.len() > MAX_LOG_BYTES {
            bytes.truncate(MAX_LOG_BYTES);
            truncated = true;
        }
        let mut text = String::from_utf8_lossy(&bytes).into_owned();
        while text.len() > MAX_LOG_BYTES {
            text.pop();
        }
        Ok(AppLogs { text, truncated })
    }

    /// Remove a recorded app by exact immutable ID. Stopping an already
    /// removed app is success; anything that is not an app is refused.
    pub fn stop_app(
        &mut self,
        resources: &mut ResourceManifest,
        request: &str,
    ) -> Result<(), ProbeError> {
        let mut r = self.app_record(resources, request)?;
        if r.removed && r.mount_claim().is_none() {
            return Ok(());
        }
        // A running Pi is not in the way for ordinary apps. The active
        // standalone owner does not borrow another consumer's receipt.
        if self.has_child() || self.active_probe.is_some() {
            return Err(PreflightError::ChildPending.into());
        }
        let mut budget = CleanupBudget::new();
        if r.mount_claim().is_some() {
            resources.verify_saved()?;
            if !r.removed || !r.mount_settled {
                // A no-spawn write may have reached disk before its directory
                // sync failed. Retire matching evidence before mount settlement,
                // including a reopened removed row. A settled historical App
                // must not consume a later request's retained local client.
                for evidence in [
                    self.pi_startup_evidence.as_ref(),
                    self.claimed_probe_flight
                        .as_ref()
                        .map(|flight| &flight.evidence),
                ]
                .into_iter()
                .flatten()
                {
                    if evidence.manifest != resources.directory()
                        || evidence.run != resources.run_id()
                        || !same_claimed_resource(&evidence.resource, &r)
                    {
                        return Err(ProbeError::Indeterminate);
                    }
                }
                self.retry_pi_startup(resources)?;
                self.reconcile_claimed_probe_reap(resources)?;
                r = self.app_record(resources, request)?;
            }
        }
        if r.removed {
            self.settle_pi_mount_claim(resources, &mut r, &mut budget)?;
        } else if let Err(error) = self.cleanup_resource(resources, &mut r, &mut budget) {
            if r.mount_claim().is_none() {
                self.quarantine(resources, &mut r)?;
            }
            return Err(error);
        }
        if let Some(claim) = r.guard_claim() {
            self.settle_active_guard_claim(resources, &mut budget, GuardParentKind::App, claim)?;
        }
        resources.finish(&r.request_id, r.reconciled_state())?;
        Ok(())
    }

    /// Strict app shape: the fixed policy and nothing else.
    pub(super) fn inspect_app(
        &mut self,
        r: &Resource,
        id: &str,
        budget: &mut CleanupBudget,
    ) -> Result<AppState, ProbeError> {
        self.inspect_app_resource(r, id, budget)
            .map(|(_, state)| state)
    }
    pub(super) fn inspect_app_resource(
        &mut self,
        r: &Resource,
        id: &str,
        budget: &mut CleanupBudget,
    ) -> Result<(Value, AppState), ProbeError> {
        let bytes =
            self.control_query(&["container", "inspect", "--format", CONTAINER, id], budget)?;
        let v: Value = serde_json::from_slice(&bytes).map_err(|_| ProbeError::Indeterminate)?;
        let state = app_shape(r, id, &v)?;
        Ok((v, state))
    }
}
fn active_app_mounts(declared: &Value) -> Result<MountPlan, ProbeError> {
    let plan = MountPlan::new(
        vec![],
        vec![],
        BTreeMap::from([(TMPFS.0.into(), TMPFS.1.into())]),
        vec![],
    )
    .map_err(|_| ProbeError::Admission)?;
    plan.check_image_volumes(declared)
        .map_err(|_| ProbeError::Admission)?;
    Ok(plan)
}
fn app_shape(r: &Resource, id: &str, v: &Value) -> Result<AppState, ProbeError> {
    let ProbeKind::App {
        network, holder, ..
    } = &r.spec.operation
    else {
        return Err(ProbeError::Indeterminate);
    };
    let (c, h, s) = (&v["config"], &v["host"], &v["state"]);
    // An empty command means the image's own; only an explicit one is pinned.
    let explicit = r.spec.program_digest != command_digest(&json!([]))?;
    if v["id"] != id
        || v["name"] != format!("/{}", r.name)
        || v["image"] != r.image
        || c["Image"] != r.image
        || c["User"] != format!("{}:{}", r.spec.uid, r.spec.gid)
        || (explicit && command_digest(&c["Cmd"])? != r.spec.program_digest)
        || c["Tty"] != false
        || c["OpenStdin"] != false
        || !labels_match(&r.labels, &c["Labels"])
        || !null_or_empty_object(&c["Volumes"])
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
        || h["Memory"] != MEMORY_BYTES
        || h["PidsLimit"] != PIDS
        || (r.mount_claim().is_none() && !mounts_match(r, &v["mounts"], &h["Mounts"]))
        || s["Error"] != ""
        || s["Dead"] != false
    {
        return Err(ProbeError::Indeterminate);
    }
    if r.mount_claim().is_some() {
        if (r.spec.uid, r.spec.gid) != APP_USER
            || c["StdinOnce"] != false
            || h["IpcMode"] != "private"
            || !null_or_empty_array(&h["DeviceRequests"])
            || s["Paused"] != false
            || s["Restarting"] != false
            || !(s["OOMKilled"] == false
                || s["OOMKilled"] == true && s["Status"] == "exited" && s["Running"] == false)
            || ["Cmd", "Entrypoint"].iter().any(|key| {
                !c.get(key).is_some_and(|v| {
                    v.is_null()
                        || v.as_array()
                            .is_some_and(|rows| rows.iter().all(Value::is_string))
                })
            })
            || !s["Health"].is_null()
                && !matches!(
                    s["Health"]["Status"].as_str(),
                    Some("starting" | "healthy" | "unhealthy")
                )
        {
            return Err(ProbeError::Indeterminate);
        }
        let declared = c.get("Volumes").ok_or(ProbeError::Indeterminate)?;
        let effective = v.get("mounts").ok_or(ProbeError::Indeterminate)?;
        active_app_mounts(declared)?
            .observe(&json!({"HostConfig":h,"Mounts":effective}), &[])
            .map_err(|_| ProbeError::Indeterminate)?;
    }
    let health = s["Health"]["Status"].as_str().map(str::to_owned);
    match (s["Status"].as_str(), s["Running"].as_bool()) {
        (Some("exited"), Some(false)) => s["ExitCode"]
            .as_i64()
            .filter(|code| (0..=255).contains(code))
            .map(|code| AppState {
                running: false,
                exit_code: Some(code),
                health,
            })
            .ok_or(ProbeError::Indeterminate),
        (Some("running"), Some(true)) => Ok(AppState {
            running: true,
            exit_code: None,
            health,
        }),
        (Some("created"), Some(false)) => Ok(AppState {
            running: false,
            exit_code: None,
            health,
        }),
        _ => Err(ProbeError::Indeterminate),
    }
}
