//! Host mode's gateway on the run network: the Pi image's own Node runs the
//! bundled script, locked down like an app, with one port published on Mac
//! loopback for the host Chrome. Same ownership model as every probe.

use super::*;

pub(super) const SCRIPT_TARGET: &str = "/run/pithos-browser/gateway.mjs";
const ENTRYPOINT: [&str; 1] = ["/usr/bin/node"];
const PORT: &str = "8080/tcp";
const MEMORY_BYTES: i64 = 128 << 20;
const PIDS: i64 = 64;
const START_TIMEOUT: Duration = Duration::from_secs(30);
const START_POLL: Duration = Duration::from_millis(100);

/// The run's Pi image and the private copy of the bundled gateway script.
pub struct GatewayInputs<'a> {
    pub image: &'a ImmutableImageId,
    pub identity: HostIdentity,
    pub script: &'a Path,
}
impl std::fmt::Debug for GatewayInputs<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("GatewayInputs([redacted])")
    }
}

fn bundled_script() -> Result<&'static [u8], ProbeError> {
    crate::browser::assets::FILES
        .iter()
        .find(|(name, _)| *name == "runtime/gateway.mjs")
        .map(|(_, bytes)| *bytes)
        .ok_or(ProbeError::Failed)
}

impl ManagedDocker {
    /// Start the gateway detached on `network` and return its Mac loopback
    /// port once it runs. On error the record stays for reconciliation.
    pub fn start_gateway(
        &mut self,
        resources: &mut ResourceManifest,
        request: &str,
        network: &RunNetwork,
        inputs: GatewayInputs<'_>,
    ) -> Result<u16, ProbeError> {
        self.owned_request(resources, request)?;
        self.check_work()?;
        let owned = resources.resources().iter().any(|r| {
            r.spec.operation == ProbeKind::Network
                && r.name == network.name()
                && r.observed_id.is_some()
                && !r.removed
                && !r.indeterminate
        });
        if !owned {
            return Err(ProbeError::Admission);
        }
        let script = inputs.script.to_str().ok_or(ProbeError::Failed)?.to_owned();
        if browser::private_file(inputs.script)? != bundled_script()? {
            return Err(ProbeError::Failed);
        }
        self.transition
            .protect_bind_sources([inputs.script])
            .map_err(|_| PreflightError::WorktreeAdmission)?;
        self.check_daemon()?;
        let spec = spec(
            inputs.image,
            inputs.identity,
            ProbeKind::BrowserGateway {
                network: network.name().to_owned(),
                script_source: script,
            },
            &[SCRIPT_TARGET.to_owned()],
        )?;
        let mut r = self.new_resource(resources, request, spec)?;
        let mut args: Vec<String> = ["run", "-d", "--pull=never", "--name"]
            .map(str::to_owned)
            .to_vec();
        args.push(r.name.clone());
        for (key, value) in &r.labels {
            args.extend(["--label".into(), format!("{key}={value}")]);
        }
        let mut mount = crate::sessions::bind_mount(inputs.script, SCRIPT_TARGET)
            .map_err(|_| ProbeError::Failed)?;
        mount.push(",readonly");
        args.extend([
            "--network".into(),
            network.name().to_owned(),
            "--user".into(),
            inputs.identity.docker_user(),
            "--cap-drop=ALL".into(),
            "--security-opt=no-new-privileges".into(),
            "--read-only".into(),
            "--memory=128m".into(),
            format!("--pids-limit={PIDS}"),
            "-p".into(),
            "127.0.0.1::8080".into(),
            "--entrypoint".into(),
            ENTRYPOINT[0].into(),
            "--mount".into(),
            mount.into_string().map_err(|_| ProbeError::Failed)?,
            r.image.clone(),
            SCRIPT_TARGET.into(),
        ]);
        let stdout = self.spawn_owned(resources, &mut r, &args)?;
        let id = self.observe_created(resources, &mut r, &stdout)?;
        let deadline = std::time::Instant::now() + START_TIMEOUT;
        loop {
            self.check_work()?;
            match self.inspect_gateway(&r, &id, &mut CleanupBudget::new())? {
                None if self.gateway_running(&id)? => break,
                None if std::time::Instant::now() < deadline => std::thread::sleep(START_POLL),
                _ => return Err(ProbeError::Failed),
            }
        }
        let bytes = self.query(&[
            "container",
            "inspect",
            "--format",
            r#"{"id":{{json .Id}},"ports":{{json .NetworkSettings.Ports}}}"#,
            &id,
        ])?;
        let v: Value = serde_json::from_slice(&bytes).map_err(|_| ProbeError::Failed)?;
        let port = match v["ports"][PORT].as_array().map(Vec::as_slice) {
            Some([binding]) if binding["HostIp"] == "127.0.0.1" => binding["HostPort"]
                .as_str()
                .and_then(|p| p.parse::<u16>().ok())
                .filter(|p| *p > 0),
            _ => None,
        };
        match (v["id"] == id.as_str(), port) {
            (true, Some(port)) => Ok(port),
            _ => Err(ProbeError::Failed),
        }
    }

    fn gateway_running(&mut self, id: &str) -> Result<bool, ProbeError> {
        let bytes = self.query(&[
            "container",
            "inspect",
            "--format",
            "{{json .State.Running}}",
            id,
        ])?;
        Ok(bytes.trim_ascii() == b"true")
    }

    /// Strict gateway shape. Returns the exit code once exited.
    pub(super) fn inspect_gateway(
        &mut self,
        r: &Resource,
        id: &str,
        budget: &mut CleanupBudget,
    ) -> Result<Option<i64>, ProbeError> {
        let ProbeKind::BrowserGateway { network, .. } = &r.spec.operation else {
            return Err(ProbeError::Indeterminate);
        };
        let bytes =
            self.control_query(&["container", "inspect", "--format", CONTAINER, id], budget)?;
        let v: Value = serde_json::from_slice(&bytes).map_err(|_| ProbeError::Indeterminate)?;
        let (c, h, s) = (&v["config"], &v["host"], &v["state"]);
        if v["id"] != id
            || v["name"] != format!("/{}", r.name)
            || v["image"] != r.image
            || c["Image"] != r.image
            || c["User"] != format!("{}:{}", r.spec.uid, r.spec.gid)
            || c["Entrypoint"] != json!(ENTRYPOINT)
            || command_digest(&c["Cmd"])? != r.spec.program_digest
            || c["Tty"] != false
            || c["OpenStdin"] != false
            || !labels_match(&r.labels, &c["Labels"])
            || h["NetworkMode"] != network.as_str()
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
            || h["PortBindings"] != json!({PORT: [{"HostIp": "127.0.0.1", "HostPort": ""}]})
            || h["PidMode"] != ""
            || h["UsernsMode"] != ""
            || !null_or_empty_object(&h["Tmpfs"])
            || h["Memory"] != MEMORY_BYTES
            || h["PidsLimit"] != PIDS
            || !mounts_match(r, &v["mounts"], &h["Mounts"])
            || s["Error"] != ""
            || s["OOMKilled"] != false
            || s["Dead"] != false
        {
            return Err(ProbeError::Indeterminate);
        }
        match (s["Status"].as_str(), s["Running"].as_bool()) {
            (Some("exited"), Some(false)) => s["ExitCode"]
                .as_i64()
                .filter(|code| (0..=255).contains(code))
                .map(Some)
                .ok_or(ProbeError::Indeterminate),
            (Some("running"), Some(true)) | (Some("created"), Some(false)) => Ok(None),
            _ => Err(ProbeError::Indeterminate),
        }
    }
}
