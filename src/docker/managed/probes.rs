//! Fixed executable observations. These are not a universal admission token.
//!
//! Keep the manifest, this handle and any credential/home lease alive until
//! `is_settled()`, `!has_child()` and the caller's InteractiveChild are settled.
//! Drop never cleans up. No caller Docker ID or cleanup selection is accepted.
//! Pi accepts only host-selected argv through a fixed container policy, never
//! arbitrary Docker commands.

use super::*;
#[cfg(test)]
use crate::broker::resources::managed_home::ManagedHome;
use crate::broker::transport::HostAccess;
use crate::broker::{
    journal::State,
    resources::{
        GuardParentKind, LiveServiceDebts, PiBrowserSpec, PiExit, PiGuardDebt, PiHostAccess,
        ProbeKind, ProbeSpec, Resource, ResourceError, ResourceManifest, absolute_path, full_id,
        hex,
    },
};
use crate::docker::mount_plan::{BindMount, MountPlan, VolumeMount, VolumeObservation};
use crate::lifecycle::{InteractiveChild, InteractiveError, InteractiveReport};
use serde_json::{Value, json};
use std::os::unix::process::ExitStatusExt;

mod app;
mod fixed;
mod pi_guard;
pub(super) use pi_guard::ManagedGuardOwner;
mod postgres;
pub use postgres::PostgresInputs;
mod browser;
mod gateway;
pub use app::{AppInputs, AppLogs, AppState};
pub use browser::{BrowserInputs, RunNetwork};
pub use gateway::GatewayInputs;

/// Host-selected inputs for the fixed managed Pi container, never HTTP input.
/// The caller holds its HomeLease until local and daemon ownership settle.
pub struct PiInputs<'a> {
    pub volume: &'a VolumeName,
    pub image: &'a ImmutableImageId,
    pub identity: HostIdentity,
    pub workspace: &'a Path,
    pub credential: &'a crate::broker::credential::RunCredential,
    pub command: &'a [String],
    pub host_access: crate::broker::transport::HostAccess,
    /// Pithos's own host services Pi reaches past the host guard: the broker
    /// endpoint, web search and the host browser bridge.
    pub host_ports: &'a [u16],
    /// Workspace and browser runs: Pi joins the owned run network instead
    /// of the default bridge.
    pub network: Option<&'a RunNetwork>,
    /// Browser-enabled runs: the read-only browser client files. Requires
    /// `network`.
    pub browser: Option<PiBrowser<'a>>,
    /// Workspace runs: the broker's private Pi extension file.
    pub extension: Option<&'a Path>,
    /// Private copy of the `pi.extensions` manifest the entrypoint installs.
    pub extensions_list: Option<&'a Path>,
    /// Private `KEY=value` file for Pi's environment (the run's database).
    pub env_file: Option<&'a Path>,
}

/// Private host files for Pi's browser client.
pub struct PiBrowser<'a> {
    /// Private `client.json` with the sidecar capability URL.
    pub client: &'a Path,
    /// Directory holding the bundled skill, mounted read-only.
    pub skills: &'a Path,
}

/// Validated Pi policy plus transient argv; only the digest reaches storage.
pub(crate) struct PiSpec {
    resource: ProbeSpec,
    program: Vec<String>,
}

/// One-shot split-container evidence retained across a poisoned manifest
/// write. It authorizes recovery writes only, never repeating create or start.
pub(super) struct PiStartupEvidence {
    manifest: PathBuf,
    run: String,
    resource: Resource,
    receipt_owner: Option<crate::worktree_trust::admission::PendingUse>,
}
impl PiStartupEvidence {
    fn new(
        resources: &ResourceManifest,
        resource: Resource,
        receipt_owner: Option<crate::worktree_trust::admission::PendingUse>,
    ) -> Self {
        Self {
            manifest: resources.directory().to_owned(),
            run: resources.run_id().into(),
            resource,
            receipt_owner,
        }
    }
}

/// A positively dispatched local interactive attach, not a saved running row.
pub(super) struct PiAttached {
    directory: PathBuf,
    run: String,
    network_id: String,
    resource: Resource,
    invalidated: bool,
}
impl PiAttached {
    pub(super) fn invalidate(&mut self) {
        self.invalidated = true;
    }
}
/// Fresh positive detached-start proof, not reconstructible from storage.
pub(super) struct DetachedLive {
    directory: PathBuf,
    run: String,
    network_id: String,
    resource: Resource,
    pending: crate::worktree_trust::admission::PendingUse,
    postgres_env: Option<postgres::PostgresEnv>,
    invalidated: bool,
}
impl DetachedLive {
    fn matches_manifest(&self, resources: &ResourceManifest) -> bool {
        self.directory == resources.directory() && self.run == resources.run_id()
    }
    fn matches_resource(&self, r: &Resource) -> bool {
        same_claimed_resource(&self.resource, r)
            && self.resource.observed_id == r.observed_id
            && self.resource.guard_claim() == r.guard_claim()
    }
}

/// A retained noninteractive create or start client. Only the supervisor's
/// actual Finished report may close this association. A create owner permits
/// retrying a confirmed receipt write, never issuing start from recovery.
pub(super) struct ClaimedProbeFlight {
    evidence: PiStartupEvidence,
    completed: Option<crate::lifecycle::Report>,
}
impl ClaimedProbeFlight {
    fn new(
        resources: &ResourceManifest,
        resource: &Resource,
        receipt_owner: Option<crate::worktree_trust::admission::PendingUse>,
    ) -> Self {
        Self {
            evidence: PiStartupEvidence::new(resources, resource.clone(), receipt_owner),
            completed: None,
        }
    }
}
/// Live positive proof that a durable removal barrier has not dispatched rm.
/// Reopening a manifest cannot reconstruct this capability.
pub(super) struct ClaimedRemoval {
    manifest: PathBuf,
    run: String,
    resource: Resource,
}
impl ClaimedRemoval {
    fn new(resources: &ResourceManifest, resource: &Resource) -> Self {
        Self {
            manifest: resources.directory().to_owned(),
            run: resources.run_id().into(),
            resource: resource.clone(),
        }
    }
    fn matches(&self, resources: &ResourceManifest, r: &Resource) -> bool {
        self.manifest == resources.directory()
            && self.run == resources.run_id()
            && same_claimed_resource(&self.resource, r)
            && self.resource.observed_id == r.observed_id
    }
}
fn same_claimed_resource(saved: &Resource, r: &Resource) -> bool {
    saved.request_id == r.request_id
        && saved.name == r.name
        && saved.digest == r.digest
        && saved.image == r.image
        && saved.labels == r.labels
        && saved.selection == r.selection
        && saved.daemon_id == r.daemon_id
        && saved.mount_claim() == r.mount_claim()
}
fn confirmed_create_id(report: &crate::lifecycle::Report) -> Option<String> {
    if !matches!(report.outcome,Outcome::Exited(status) if status.success())
        || !report.stdout.is_complete()
        || !report.stderr.is_complete()
        || report.signal_error
        || report.wait_error
    {
        return None;
    }
    std::str::from_utf8(report.stdout.raw_bytes())
        .ok()
        .and_then(|line| line.strip_suffix('\n'))
        .filter(|id| full_id(id))
        .map(str::to_owned)
}
fn closed_probe_client(report: &Result<crate::lifecycle::Report, crate::lifecycle::Error>) -> bool {
    matches!(report,Ok(report) if matches!(report.outcome,Outcome::Exited(_)|Outcome::Stopped{..}))
        || matches!(
            report,
            Err(crate::lifecycle::Error::Cancelled(_)
                | crate::lifecycle::Error::Spawn(_)
                | crate::lifecycle::Error::InvalidLimits)
        )
}

const IMAGE_CMD: &str = r#"{"id":{{json .Id}},"cmd":{{json (index .Config "Cmd")}}}"#;
const IMAGE_VOLUMES: &str = r#"{"id":{{json .Id}},"volumes":{{json (index .Config "Volumes")}}}"#;
const CONTAINER: &str = r#"{"id":{{json .Id}},"name":{{json .Name}},"image":{{json .Image}},"config":{{json .Config}},"host":{{json .HostConfig}},"mounts":{{json .Mounts}},"state":{{json .State}}}"#;
const ACCOUNT: &str = r#"
import sys

def check():
    import os, pwd, grp, stat
    uid, gid = map(int, sys.argv[1:])
    if (os.geteuid(), os.getegid()) != (uid, gid) or not set(os.getgroups()) <= {gid}:
        return False
    if any(os.environ.get(k) != v for k, v in [('HOME','/home/pi'), ('USER','pi'), ('LOGNAME','pi')]):
        return False
    def database(path, fields):
        with open(path, 'rb') as f:
            text = f.read(65537)
        if len(text) > 65536:
            raise ValueError()
        rows = [line.split(':') for line in text.decode('utf-8').splitlines()]
        if any(len(row) != fields for row in rows):
            raise ValueError()
        return rows
    accounts = database('/etc/passwd', 7)
    groups = database('/etc/group', 4)
    pi = [r for r in accounts if r[0] == 'pi' or r[2] == str(uid)]
    if len(pi) != 1 or pi[0][0] != 'pi' or pi[0][2:4] != [str(uid), str(gid)] or pi[0][5:] != ['/home/pi', '/bin/bash']:
        return False
    if len([g for g in groups if g[2] == str(gid)]) != 1:
        return False
    if any('pi' in g[3].split(',') and g[2] != str(gid) for g in groups):
        return False
    account = pwd.getpwnam('pi')
    if account != pwd.getpwuid(uid) or (account.pw_uid, account.pw_gid, account.pw_dir) != (uid, gid, '/home/pi'):
        return False
    grp.getgrgid(gid)
    for path in ['/home/pi', '/opt/pi-npm']:
        if not os.path.isdir(path) or not os.access(path, os.R_OK | os.X_OK, effective_ids=True):
            return False
    for path in ['/opt/pi-npm/bin/pi', '/usr/bin/node', '/bin/bash', '/usr/bin/git', '/usr/bin/python3']:
        if not os.path.isfile(path) or not os.access(path, os.R_OK | os.X_OK, effective_ids=True):
            return False
    for path in ['/opt/cargo/bin/rustup']:
        if os.path.lexists(path) and not os.access(path, os.R_OK | os.X_OK, effective_ids=True):
            return False
    return True

try:
    success = check()
except BaseException:
    success = False
sys.exit(0 if success else 1)
"#;

/// Static failure; no output, paths or credential data in diagnostics.
#[derive(Debug, thiserror::Error)]
pub enum ProbeError {
    #[error("probe Docker observation unavailable")]
    Docker(#[from] PreflightError),
    #[error("probe durable ownership unavailable")]
    Resources(#[from] ResourceError),
    #[error("request already recorded; never replay")]
    Existing,
    #[error("credential path or identity unavailable")]
    Credential,
    #[error("probe failed")]
    Failed,
    #[error("the Pi home was rejected: {0}")]
    HomeRejected(HomeRejection),
    #[error("matching successful account, home and credential probes are required")]
    Admission,
    #[error("workspace must be a trusted canonical directory outside host control state")]
    Workspace,
    #[error("probe ownership or outcome indeterminate; retain evidence")]
    Indeterminate,
    #[error("host guard: {0}")]
    HostGuard(&'static str),
}

/// What the host guard needs for this run: an image with python3 and
/// iptables (the run's Pi image) and the project's `host_access` ports.
#[derive(Debug, Clone)]
pub(crate) struct GuardConfig {
    image: ImmutableImageId,
    ports: std::collections::BTreeSet<u16>,
}

/// The network a guarded container records: its holder's namespace.
fn network_mode(network: &str, holder: Option<&str>) -> String {
    holder.map_or_else(|| network.to_owned(), |id| format!("container:{id}"))
}

/// Why the home inspection rejected a home. Only the script's fixed reason
/// codes are read back, never its raw output, paths or inputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum HomeRejection {
    #[error("the check got invalid input")]
    Input,
    #[error("the scan took longer than 30 seconds")]
    Timeout,
    #[error("an entry is not owned by your user")]
    Owner,
    #[error(
        "it holds a FIFO or device file (list them: `docker run --rm -v <pithos-home volume>:/h alpine find /h -type p -o -type b -o -type c`)"
    )]
    SpecialFile,
    #[error("it holds a hard-linked file")]
    Hardlink,
    #[error(
        "`.pi`, `.pi/agent`, `.pi/agent/sessions` or the browser skill directory has the wrong shape"
    )]
    Layout,
    #[error("a directory lacks owner read and search (or, for Pi directories, write) permission")]
    Permissions,
    #[error("it changed during the scan; is another container using it?")]
    Changed,
    #[error("it holds over 100000 entries or nests deeper than 64 levels")]
    TooLarge,
    #[error("part of it could not be read")]
    Unreadable,
}

impl HomeRejection {
    /// Accept only the exact `<failure>: <code>` line `admit_home.py` writes.
    fn parse(stderr: &[u8]) -> Option<Self> {
        let code = stderr
            .strip_prefix(b"home requires explicit migration: ")?
            .strip_suffix(b"\n")?;
        Some(match code {
            b"input" => Self::Input,
            b"timeout" => Self::Timeout,
            b"owner" => Self::Owner,
            b"special-file" => Self::SpecialFile,
            b"hardlink" => Self::Hardlink,
            b"layout" => Self::Layout,
            b"permissions" => Self::Permissions,
            b"changed" => Self::Changed,
            b"too-large" => Self::TooLarge,
            b"unreadable" => Self::Unreadable,
            _ => return None,
        })
    }
}

/// Successful fixed observation, returned only after owned resource cleanup.
/// Not permission to launch or evidence of transport readiness.
#[derive(Debug)]
pub struct ProbeObservation {
    image: ImmutableImageId,
    identity: HostIdentity,
}
impl ProbeObservation {
    pub fn image(&self) -> &ImmutableImageId {
        &self.image
    }
    pub fn identity(&self) -> HostIdentity {
        self.identity
    }
}

fn command_digest(value: &Value) -> Result<String, ProbeError> {
    let bytes = serde_json::to_vec(value).map_err(|_| ProbeError::Indeterminate)?;
    Ok(hex(&Sha256::digest(bytes)))
}
/// Where Pi finds the sidecar capability URL and the bundled skill.
const PI_BROWSER_CLIENT: &str = "/run/pithos-browser/client.json";
const PI_BROWSER_SKILLS: &str = "/run/pithos-browser/skills";
/// Where Pi loads the broker's app tools from (`--extension`).
pub const PI_EXTENSION: &str = "/run/pithos-broker/extension.mjs";
/// Where the image entrypoint reads `pi.extensions` from, as in legacy runs.
const PI_EXTENSIONS_LIST: &str = "/etc/pithos/extensions.list";
const HOME_LABEL: &str = "io.pithos.broker.home";
const HOME_LABEL_VALUE: &str = "provisioned";

fn spec(
    image: &ImmutableImageId,
    identity: HostIdentity,
    operation: ProbeKind,
    program: &[String],
) -> Result<ProbeSpec, ProbeError> {
    Ok(ProbeSpec {
        image: image.as_str().into(),
        uid: identity.uid(),
        gid: identity.gid(),
        operation,
        program_digest: command_digest(&json!(program))?,
    })
}
fn mount_arg(operation: &ProbeKind) -> Result<Option<String>, ProbeError> {
    match operation {
        ProbeKind::Account => Ok(None),
        ProbeKind::Home { volume } => Ok(Some(format!(
            "type=volume,source={volume},target=/home/pi,readonly,volume-nocopy"
        ))),
        // Writable and without volume-nocopy: Docker copies the image's
        // /home/pi (owned by the host identity) into the still-empty volume.
        ProbeKind::Provision { volume } => {
            Ok(Some(format!("type=volume,source={volume},target=/home/pi")))
        }
        ProbeKind::Pi { .. }
        | ProbeKind::Network
        | ProbeKind::Browser { .. }
        | ProbeKind::BrowserGateway { .. }
        | ProbeKind::App { .. }
        | ProbeKind::Postgres { .. } => Err(ProbeError::Indeterminate),
        ProbeKind::Credential { source } => {
            let mut value =
                crate::sessions::bind_mount(Path::new(source), "/run/pithos-broker/client.json")
                    .map_err(|_| ProbeError::Credential)?;
            value.push(",readonly");
            Ok(Some(
                value.into_string().map_err(|_| ProbeError::Credential)?,
            ))
        }
    }
}
fn expected_network(operation: &ProbeKind) -> String {
    match operation {
        ProbeKind::Pi {
            network, holder, ..
        } => network_mode(network.as_deref().unwrap_or("bridge"), holder.as_deref()),
        _ => "none".into(),
    }
}
fn extra_hosts_match(operation: &ProbeKind, actual: &Value) -> bool {
    match operation {
        // A guarded Pi's holder carries the mapping.
        ProbeKind::Pi {
            host_access: PiHostAccess::LinuxHostGateway,
            gateway: Some(gateway),
            holder: None,
            ..
        } => actual == &json!([format!("host.docker.internal:{gateway}")]),
        _ => null_or_empty_array(actual),
    }
}

/// Docker Desktop may record a shared host path under its VM mount point
/// (`/host_mnt` + the host path). That is the same bind, only on macOS.
fn desktop_bind_source(mount: &Value) -> Value {
    let mut mount = mount.clone();
    if cfg!(target_os = "macos") && mount["Type"] == "bind" {
        if let Some(host) = mount["Source"]
            .as_str()
            .and_then(|source| source.strip_prefix("/host_mnt/"))
        {
            mount["Source"] = Value::String(format!("/{host}"));
        }
    }
    mount
}

// Call only after the full expected volume/bind inventory has matched. Keep
// the two observed bind lists distinct at the host admission boundary.
#[cfg(test)]
fn inspected_binds(
    value: &Value,
    configured: bool,
) -> Result<Vec<crate::worktree_trust::mounts::HostBind>, ProbeError> {
    let array = value.as_array().ok_or(ProbeError::Indeterminate)?;
    array
        .iter()
        .filter(|m| m["Type"] == "bind")
        .map(|m| {
            let m = desktop_bind_source(m);
            let source = m["Source"].as_str().ok_or(ProbeError::Indeterminate)?;
            let destination = m[if configured { "Target" } else { "Destination" }]
                .as_str()
                .ok_or(ProbeError::Indeterminate)?;
            let writable = if configured {
                !m.get("ReadOnly")
                    .map(|v| v.as_bool().ok_or(ProbeError::Indeterminate))
                    .transpose()?
                    .unwrap_or(false)
            } else {
                m["RW"].as_bool().ok_or(ProbeError::Indeterminate)?
            };
            Ok(crate::worktree_trust::mounts::HostBind {
                source: PathBuf::from(source),
                destination: PathBuf::from(destination),
                writable,
            })
        })
        .collect()
}

/// One source of truth for the final Pi's explicit host binds. The volume
/// remains separate: it is validated by managed home preflight, not a host path.
struct PiMountPlan<'a> {
    layout: crate::docker::workspace::PiBinds<'a>,
    auxiliary: Vec<(&'a str, &'static str)>,
}

impl<'a> PiMountPlan<'a> {
    fn new(
        layout: crate::docker::workspace::PiBinds<'a>,
        credential: &'a str,
        browser: Option<&'a PiBrowserSpec>,
        extension: Option<&'a str>,
        extensions_list: Option<&'a str>,
        web_search: Option<&'a str>,
    ) -> Self {
        let mut auxiliary = vec![(credential, "/run/pithos-broker/client.json")];
        if let Some(browser) = browser {
            auxiliary.extend([
                (browser.client_source.as_str(), PI_BROWSER_CLIENT),
                (browser.skills_source.as_str(), PI_BROWSER_SKILLS),
            ]);
        }
        for (source, target) in [
            (extension, PI_EXTENSION),
            (extensions_list, PI_EXTENSIONS_LIST),
            (web_search, crate::web_search::SOCKET_TARGET),
        ] {
            if let Some(source) = source {
                auxiliary.push((source, target));
            }
        }
        Self { layout, auxiliary }
    }

    fn protect_writable_sources(&self, controls: &[&Path]) -> Result<(), ProbeError> {
        use crate::docker::workspace::covers;
        // The shared Git grant adds a writable source, not permission to
        // expose private host state through that source or an alias of it.
        crate::web_search::guard_mounts(self.layout.targets())
            .map_err(|_| ProbeError::Workspace)?;
        let executable = std::env::current_exe().map_err(|_| ProbeError::Workspace)?;
        for source in self.layout.targets() {
            let source = Path::new(source);
            for control in controls
                .iter()
                .copied()
                .chain(self.auxiliary.iter().map(|(path, _)| Path::new(path)))
                .chain(std::iter::once(executable.as_path()))
            {
                let resolved = control.canonicalize().map_err(|_| ProbeError::Workspace)?;
                for path in [control, resolved.as_path()] {
                    if covers(source, path).map_err(|_| ProbeError::Workspace)?
                        || covers(path, source).map_err(|_| ProbeError::Workspace)?
                    {
                        return Err(ProbeError::Workspace);
                    }
                }
            }
        }
        Ok(())
    }

    fn active_mounts(&self, home: &str) -> Result<MountPlan, ProbeError> {
        let binds = self
            .binds()
            .map(|(source, dest, readonly)| BindMount {
                bind: crate::worktree_trust::mounts::HostBind {
                    source: source.into(),
                    destination: dest.into(),
                    writable: !readonly,
                },
                cached: false,
            })
            .collect();
        let volume = VolumeMount {
            name: VolumeName::new(home).map_err(|_| ProbeError::Admission)?,
            target: "/home/pi".into(),
            writable: true,
            nocopy: true,
        };
        MountPlan::new(binds, vec![volume], BTreeMap::new(), vec![])
            .map_err(|_| ProbeError::Admission)
    }
    fn run_args(
        &self,
        r: &Resource,
        network: &str,
        program: &[String],
        active_mounts: Option<&MountPlan>,
    ) -> Result<Vec<String>, ProbeError> {
        let ProbeKind::Pi {
            home_volume,
            env_source,
            ..
        } = &r.spec.operation
        else {
            return Err(ProbeError::Admission);
        };
        let mut args: Vec<String> = [
            "run",
            "-it",
            "--pull=never",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--entrypoint=/usr/local/bin/entrypoint.sh",
            "--user",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        args.extend([
            format!("{}:{}", r.spec.uid, r.spec.gid),
            "--name".into(),
            r.name.clone(),
            "--network".into(),
            network.to_owned(),
        ]);
        for (key, value) in &r.labels {
            args.extend(["--label".into(), format!("{key}={value}")]);
        }
        args.extend(["--workdir".into(), self.layout.workdir.to_owned()]);
        if let Some(mounts) = active_mounts {
            for arg in mounts.args().map_err(|_| ProbeError::Admission)? {
                args.push(arg.into_string().map_err(|_| ProbeError::Admission)?);
            }
        } else {
            for path in self.layout.targets() {
                let mount = crate::docker::workspace::mount(path)
                    .into_string()
                    .map_err(|_| ProbeError::Workspace)?;
                args.extend(["--mount".into(), mount]);
            }
            args.extend([
                "--mount".into(),
                format!("type=volume,source={home_volume},target=/home/pi,volume-nocopy"),
            ]);
            for (source, target) in &self.auxiliary {
                let mut mount = crate::sessions::bind_mount(Path::new(source), target)
                    .map_err(|_| ProbeError::Failed)?;
                mount.push(",readonly");
                args.extend([
                    "--mount".into(),
                    mount.into_string().map_err(|_| ProbeError::Failed)?,
                ]);
            }
        }
        // Docker reads the env file on the host; its values never enter argv.
        if let Some(source) = env_source {
            args.extend(["--env-file".into(), source.clone()]);
        }
        if let Some(entry) = self.layout.linked_environment() {
            args.extend(["-e".into(), entry]);
        }
        args.push(r.image.clone());
        args.extend_from_slice(program);
        Ok(args)
    }

    fn binds(&self) -> impl Iterator<Item = (&'a str, &'a str, bool)> + '_ {
        self.layout.targets().map(|path| (path, path, false)).chain(
            self.auxiliary
                .iter()
                .map(|&(source, target)| (source, target, true)),
        )
    }
}

fn mounts_match(r: &Resource, actual: &Value, configured: &Value) -> bool {
    let home = |volume: &str, readonly: bool| {
        (
            json!({"Type":"volume", "Name":volume, "Destination":"/home/pi", "RW":!readonly, "Driver":"local", "Propagation":""}),
            json!({"Type":"volume", "Source":volume, "Target":"/home/pi", "ReadOnly":readonly, "VolumeOptions":{"NoCopy":true}}),
        )
    };
    let bind = |source: &str, target: &str, readonly: bool| {
        (
            json!({"Type":"bind", "Source":source, "Destination":target, "RW":!readonly, "Propagation":"rprivate"}),
            json!({"Type":"bind", "Source":source, "Target":target, "ReadOnly":readonly}),
        )
    };
    let expected = match &r.spec.operation {
        ProbeKind::Account => return actual == &json!([]) && null_or_empty_array(configured),
        ProbeKind::Home { volume } => vec![home(volume, true)],
        ProbeKind::Provision { volume } => vec![(
            json!({"Type":"volume", "Name":volume, "Destination":"/home/pi", "RW":true, "Driver":"local", "Propagation":""}),
            json!({"Type":"volume", "Source":volume, "Target":"/home/pi", "ReadOnly":false}),
        )],
        ProbeKind::Credential { source } => {
            vec![bind(source, "/run/pithos-broker/client.json", true)]
        }
        ProbeKind::Browser { server_source, .. } => {
            vec![bind(server_source, browser::SERVER_TARGET, true)]
        }
        ProbeKind::Network => return false,
        ProbeKind::BrowserGateway { script_source, .. } => {
            vec![bind(script_source, gateway::SCRIPT_TARGET, true)]
        }
        ProbeKind::App { .. } => {
            return null_or_empty_array(actual) && null_or_empty_array(configured);
        }
        ProbeKind::Postgres { volumes, .. } => postgres::tmpfs_mounts(volumes),
        ProbeKind::Pi {
            home_volume,
            workspace,
            shared_git,
            credential_source,
            browser,
            extension_source,
            extensions_list_source,
            web_search_source,
            ..
        } => {
            let Ok(layout) = crate::docker::workspace::PiBinds::new(
                Path::new(workspace),
                shared_git.as_deref().map(Path::new),
            ) else {
                return false;
            };
            let plan = PiMountPlan::new(
                layout,
                credential_source,
                browser.as_deref(),
                extension_source.as_deref(),
                extensions_list_source.as_deref(),
                web_search_source.as_deref(),
            );
            let mut expected = vec![home(home_volume, false)];
            expected.extend(
                plan.binds()
                    .map(|(source, target, readonly)| bind(source, target, readonly)),
            );
            expected
        }
    };
    let Some(mounts) = actual.as_array().filter(|a| a.len() == expected.len()) else {
        return false;
    };
    let Some(hosts) = configured.as_array().filter(|a| a.len() == expected.len()) else {
        return false;
    };
    // Docker may reorder mounts. Distinct fixed destinations make each match
    // unique; cardinality excludes unexpected mounts and duplicate destinations.
    let hosts: Vec<Value> = hosts.iter().map(desktop_bind_source).collect();
    expected.iter().all(|(expected, host)| {
        mounts.iter().map(desktop_bind_source).any(|actual| {
            expected
                .as_object()
                .is_some_and(|fields| fields.iter().all(|(k, v)| actual.get(k) == Some(v)))
        }) && (hosts.contains(host)
            || (host["ReadOnly"] == false && {
                // Moby's mount.ReadOnly uses omitempty. Missing is the false
                // default, not unknown permission; all other fields remain exact.
                let mut omitted = host.clone();
                omitted
                    .as_object_mut()
                    .expect("fixed mount object")
                    .remove("ReadOnly");
                hosts.contains(&omitted)
            }))
    })
}

fn trusted_directory(path: &Path) -> Result<(), ProbeError> {
    let text = path.to_str().ok_or(ProbeError::Workspace)?;
    if !absolute_path(text) || fs::canonicalize(path).ok().as_deref() != Some(path) {
        return Err(ProbeError::Workspace);
    }
    // Root/current-UID stable parents only. A root-owned sticky temporary
    // directory is allowed above our private owner-controlled subtree.
    let uid = HostIdentity::effective()
        .map_err(|_| ProbeError::Workspace)?
        .uid();
    for parent in path.ancestors() {
        let m = fs::symlink_metadata(parent).map_err(|_| ProbeError::Workspace)?;
        let sticky_root = parent != path && m.uid() == 0 && m.mode() & 0o1000 != 0;
        if !m.is_dir()
            || ![0, uid].contains(&m.uid())
            || (m.mode() & 0o022 != 0 && !sticky_root)
            || (parent == path && m.uid() != uid)
        {
            return Err(ProbeError::Workspace);
        }
    }
    Ok(())
}

fn pi_credential_source(inputs: &PiInputs<'_>) -> Result<String, ProbeError> {
    // Also verifies that this credential belongs to the requested effective
    // identity. Its fixed probe header path is not a host-controlled option.
    inputs
        .credential
        .probe_argv(inputs.identity, inputs.image.as_str())
        .map_err(|_| ProbeError::Credential)?;
    let mount = inputs
        .credential
        .mount_arg()
        .map_err(|_| ProbeError::Credential)?
        .into_string()
        .map_err(|_| ProbeError::Credential)?;
    let source = mount
        .strip_prefix("type=bind,\"source=")
        .and_then(|v| v.strip_suffix("\",target=/run/pithos-broker/client.json,readonly"))
        .ok_or(ProbeError::Credential)?
        .replace("\"\"", "\"");
    if !absolute_path(&source)
        || fs::canonicalize(&source).ok().as_deref() != Some(Path::new(&source))
        || mount_arg(&ProbeKind::Credential {
            source: source.clone(),
        })?
        .as_deref()
            != Some(&mount)
    {
        return Err(ProbeError::Credential);
    }
    trusted_directory(Path::new(&source).parent().ok_or(ProbeError::Credential)?)
        .map_err(|_| ProbeError::Credential)?;
    Ok(source)
}

// One budget shared by every info/list/inspect/rm call in a cleanup attempt.
// Reserve the additive worst case, including stopping/reaping/drainage, before
// starting another command. Scheduling and kernel stalls are not hard-bounded.
struct CleanupBudget<'home> {
    deadline: std::time::Instant,
    calls_left: usize,
    #[cfg(test)]
    home: Option<&'home ManagedHome>,
    #[cfg(not(test))]
    _home: std::marker::PhantomData<&'home ()>,
}
impl<'home> CleanupBudget<'home> {
    fn new() -> Self {
        Self {
            deadline: std::time::Instant::now() + Duration::from_secs(32),
            calls_left: 128,
            #[cfg(test)]
            home: None,
            #[cfg(not(test))]
            _home: std::marker::PhantomData,
        }
    }
    fn verify_association(
        &self,
        _resources: &ResourceManifest,
        _gate: &crate::worktree_trust::transition::TransitionGate,
    ) -> Result<(), ProbeError> {
        #[cfg(test)]
        if let Some(home) = self.home {
            home.verify_binding(_resources, _gate)?;
        }
        Ok(())
    }
    fn account_for_guards<'a>(
        &mut self,
        resources: &ResourceManifest,
        retained_claims: impl Iterator<Item = &'a str>,
    ) {
        // Count unsettled durable lifetimes plus retained owners not yet
        // represented by them. Reopened subsets keep their original budget;
        // settled App history adds no owner.
        let guard_count = resources.unsettled_guard_count()
            + retained_claims
                .filter(|claim| {
                    resources
                        .guard_for_claim(claim)
                        .is_none_or(|(_, debt)| debt.settled)
                })
                .count();
        if guard_count >= 4 {
            self.calls_left = 256;
        } else if guard_count == 3 {
            self.calls_left = 192;
        }
    }
    fn limits(&mut self, base: Limits) -> Result<Limits, ProbeError> {
        let remaining = self
            .deadline
            .saturating_duration_since(std::time::Instant::now());
        let reserve = base.term_grace + base.reap_timeout + base.drain_timeout + base.poll_interval;
        let runtime = remaining
            .checked_sub(reserve)
            .filter(|v| !v.is_zero())
            .ok_or(ProbeError::Indeterminate)?;
        self.calls_left = self
            .calls_left
            .checked_sub(1)
            .ok_or(ProbeError::Indeterminate)?;
        Ok(Limits {
            runtime: base.runtime.min(runtime),
            ..base
        })
    }
}

impl ManagedDocker {
    /// Resolve the immutable image default before adding host-owned Pi options.
    pub(crate) fn resolve_pi_command(
        &mut self,
        image: &ImmutableImageId,
        command: &[String],
    ) -> Result<Vec<String>, ProbeError> {
        let program = if command.is_empty() {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct ImageCommand {
                id: String,
                cmd: Vec<String>,
            }
            let bytes = self.query(&["image", "inspect", "--format", IMAGE_CMD, image.as_str()])?;
            let config: ImageCommand =
                serde_json::from_slice(&bytes).map_err(|_| PreflightError::InvalidResponse)?;
            if config.id != image.as_str() {
                return Err(PreflightError::Changed.into());
            }
            config.cmd
        } else {
            command.to_vec()
        };
        if program.is_empty()
            || program.len() > 256
            || program[0].is_empty()
            || program.iter().any(|s| s.contains('\0'))
            || program
                .iter()
                .try_fold(0usize, |n, s| n.checked_add(s.len()))
                .is_none_or(|n| n > 65536)
        {
            return Err(PreflightError::InvalidInput.into());
        }
        Ok(program)
    }

    /// Start a fixed managed Pi container through the caller's interactive owner.
    /// Requires successful matching probes in this manifest, and an existing
    /// unused home. Caller MUST hold the exclusive HomeLease through cleanup.
    /// Workspace and host control paths must stay trusted and stable; no defence
    /// against hostile root/same-UID races is claimed. No readiness is inferred.
    /// Empty command uses the immutable image's explicitly queried Config.Cmd.
    ///
    /// On error retain all owners and inspect both child owners. After a real
    /// InteractivePoll::Finished, call record_pi_exit, then reconcile_resources.
    pub fn start_pi(
        &mut self,
        resources: &mut ResourceManifest,
        child: &mut InteractiveChild,
        request: &str,
        inputs: PiInputs<'_>,
    ) -> Result<(), ProbeError> {
        self.start_pi_with_search_socket(
            resources,
            child,
            request,
            inputs,
            None,
            #[cfg(test)]
            None,
        )
    }

    pub(crate) fn start_pi_with_search_socket(
        &mut self,
        resources: &mut ResourceManifest,
        child: &mut InteractiveChild,
        request: &str,
        inputs: PiInputs<'_>,
        web_search_socket: Option<&Path>,
        #[cfg(test)] home: Option<&ManagedHome>,
    ) -> Result<(), ProbeError> {
        if self.has_child()
            || self.active_probe.is_some()
            || self.active_pi.is_some()
            || self.claimed_probe_flight.is_some()
            || self.pi_startup_evidence.is_some()
            || (!self.guard_owners.is_empty()
                && self.browser_live.is_none()
                && self.postgres_live.is_none())
            || child.is_in_flight()
        {
            return Err(PreflightError::ChildPending.into());
        }
        if resources
            .records()
            .iter()
            .any(|r| r.request_id() == request)
        {
            return Err(ProbeError::Existing);
        }
        self.check_work()?;
        let source = pi_credential_source(&inputs)?;
        trusted_directory(inputs.workspace)?;
        let workspace = FrozenPath::capture(inputs.workspace).map_err(|_| ProbeError::Workspace)?;
        let layout = crate::docker::workspace::PiBinds::new(&workspace.resolved, None)
            .map_err(|_| ProbeError::Workspace)?;
        for control in [
            Path::new(&source),
            resources.directory(),
            &self.executable.resolved,
            &self.executable.supplied,
            &self.socket.resolved,
            &self.socket.supplied,
            &self.config.resolved,
            &self.config.supplied,
        ] {
            if control.starts_with(&workspace.resolved) {
                return Err(ProbeError::Workspace);
            }
        }
        self.check_daemon()?;
        let (postgres_sibling, browser_sibling) =
            if self.transition.state() == crate::worktree_trust::transition::PolicyState::Active {
                let expected = if self.has_detached_siblings(resources) {
                    inputs
                        .network
                        .map(|n| self.confirm_pi_network(resources, n))
                        .transpose()?
                } else {
                    None
                };
                self.confirm_live_siblings(resources, GuardParentKind::Pi, expected.as_deref())?
            } else {
                (None, None)
            };
        let selection = self.selection_digest();
        let admitted = |operation: &ProbeKind| {
            resources.resources().iter().any(|r| {
                r.spec.operation == *operation
                    && r.spec.image == inputs.image.as_str()
                    && r.spec.uid == inputs.identity.uid()
                    && r.spec.gid == inputs.identity.gid()
                    && r.selection == selection
                    && Some(&r.daemon_id) == self.daemon_id.as_ref()
                    && resources
                        .records()
                        .iter()
                        .any(|j| j.request_id() == r.request_id && j.state() == State::Succeeded)
            })
        };
        // The run network and sidecar are live owned services, not debt here.
        let service_admitted =
            resources.is_settled_except_services_with_siblings(LiveServiceDebts {
                pi: None,
                postgres: postgres_sibling.as_ref(),
                browser: browser_sibling.as_ref(),
            });
        if !service_admitted
            || !admitted(&ProbeKind::Account)
            || !admitted(&ProbeKind::Home {
                volume: inputs.volume.as_str().into(),
            })
            || !admitted(&ProbeKind::Credential {
                source: source.clone(),
            })
        {
            return Err(ProbeError::Admission);
        }
        let network = match inputs.network {
            None => None,
            Some(network) => {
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
                Some(network.name().to_owned())
            }
        };
        let browser = match (&inputs.browser, &network) {
            (None, _) => None,
            (Some(_), None) => return Err(ProbeError::Admission),
            (Some(b), Some(_)) => {
                browser::private_file(b.client)?;
                trusted_directory(b.skills)?;
                let [client, skills] = [b.client, b.skills].map(|p| p.to_str().map(str::to_owned));
                let (Some(client_source), Some(skills_source)) = (client, skills) else {
                    return Err(ProbeError::Failed);
                };
                if [&client_source, &skills_source]
                    .iter()
                    .any(|p| !absolute_path(p) || Path::new(p).starts_with(&workspace.resolved))
                {
                    return Err(ProbeError::Workspace);
                }
                Some(PiBrowserSpec {
                    client_source,
                    skills_source,
                })
            }
        };
        // Private host files only, never under the workspace Pi can rewrite.
        let private_source = |path: Option<&Path>| -> Result<Option<String>, ProbeError> {
            let Some(path) = path else {
                return Ok(None);
            };
            browser::private_file(path)?;
            let source = path.to_str().ok_or(ProbeError::Failed)?.to_owned();
            if Path::new(&source).starts_with(&workspace.resolved) {
                return Err(ProbeError::Workspace);
            }
            Ok(Some(source))
        };
        let extension_source = private_source(inputs.extension)?;
        let extensions_list_source = private_source(inputs.extensions_list)?;
        let env_source = private_source(inputs.env_file)?;
        let web_search_source = web_search_socket
            .map(|path| {
                use std::os::unix::fs::FileTypeExt;
                let source = path
                    .to_str()
                    .filter(|p| absolute_path(p))
                    .ok_or(ProbeError::Failed)?;
                if path.starts_with(&workspace.resolved)
                    || !fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket())
                {
                    return Err(ProbeError::Workspace);
                }
                Ok(source.to_owned())
            })
            .transpose()?;
        let plan = PiMountPlan::new(
            layout,
            &source,
            browser.as_ref(),
            extension_source.as_deref(),
            extensions_list_source.as_deref(),
            web_search_source.as_deref(),
        );
        // The account-wide state root is independent of this run's HOME.
        self.transition
            .protect_bind_sources(plan.binds().map(|(source, _, _)| Path::new(source)))
            .map_err(|_| PreflightError::WorktreeAdmission)?;
        self.probe_image(inputs.image, inputs.identity)?;
        let program = self.resolve_pi_command(inputs.image, inputs.command)?;
        // A container cannot join the default bridge and a user network at
        // once. With a browser, Pi lives only on the run network, where the
        // sidecar reaches its dev servers under the legacy alias. The holder
        // owns that network, the alias and the host mapping.
        let mut holder_options: Vec<String> = match &network {
            Some(network) => vec![
                "--network".into(),
                network.clone(),
                "--network-alias".into(),
                crate::browser::DEV_ALIAS.into(),
            ],
            None => vec!["--network=bridge".into()],
        };
        if let HostAccess::LinuxHostGateway(observed) = inputs.host_access {
            holder_options.extend([
                "--add-host".into(),
                format!("host.docker.internal:{}", observed.gateway()),
            ]);
        }
        let mut ports = self.project_ports();
        ports.extend(inputs.host_ports.iter().copied());
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(|_| ProbeError::Indeterminate)?;
        let name = format!("pithos-probe-{}", hex(&random));
        let (guard, holder_id, guard_claim) =
            if self.transition.state() == crate::worktree_trust::transition::PolicyState::Active {
                let expected = inputs
                    .network
                    .map(|network| self.confirm_pi_network(resources, network))
                    .transpose()?;
                let (id, claim) = self.start_active_pi_guard(
                    resources,
                    request,
                    &name,
                    &holder_options,
                    expected.as_deref(),
                    ports,
                    #[cfg(test)]
                    home,
                )?;
                (None, id, Some(claim))
            } else {
                let guard = self.start_guard(&holder_options, ports)?;
                let id = guard.id().to_owned();
                (Some(guard), id, None)
            };
        // Recheck current consumers and volume stability under the caller's
        // lease before taking the short account-wide admission transaction.
        self.preflight(inputs.volume, inputs.image, inputs.identity)?;
        trusted_directory(inputs.workspace)?;
        if !workspace.unchanged() || pi_credential_source(&inputs)? != source {
            return Err(PreflightError::Changed.into());
        }
        use crate::worktree_trust::{admission::AdmissionTxn, transition::PolicyState};
        let active_origin = if self.transition.state() == PolicyState::Active {
            if self.pi_mount_use.is_some() || self.app_mount_use.is_some() {
                return Err(PreflightError::ChildPending.into());
            }
            if self.has_detached_siblings(resources) {
                let expected = inputs
                    .network
                    .map(|network| self.confirm_pi_network(resources, network))
                    .transpose()?;
                self.confirm_live_siblings(resources, GuardParentKind::Pi, expected.as_deref())?;
            }
            Some(self.mount_origin()?)
        } else {
            None
        };
        let admission = active_origin
            .as_ref()
            .map(|_| {
                let txn = AdmissionTxn::open_active(&self.transition)?;
                txn.recover_released_prepared()?;
                txn.select_pi(&workspace.resolved)
            })
            .transpose()
            .map_err(|_| PreflightError::WorktreeAdmission)?;
        let common = admission
            .as_ref()
            .and_then(|admission| admission.common())
            .map(Path::to_owned);
        let layout = crate::docker::workspace::PiBinds::new(&workspace.resolved, common.as_deref())
            .map_err(|_| ProbeError::Workspace)?;
        let plan = PiMountPlan::new(
            layout,
            &source,
            browser.as_ref(),
            extension_source.as_deref(),
            extensions_list_source.as_deref(),
            web_search_source.as_deref(),
        );
        self.transition
            .protect_bind_sources(plan.binds().map(|(source, _, _)| Path::new(source)))
            .map_err(|_| PreflightError::WorktreeAdmission)?;
        let active_mounts = admission
            .as_ref()
            .map(|_| plan.active_mounts(inputs.volume.as_str()))
            .transpose()?;
        let pi = PiSpec {
            resource: spec(
                inputs.image,
                inputs.identity,
                ProbeKind::Pi {
                    home_volume: inputs.volume.as_str().into(),
                    workspace: workspace
                        .resolved
                        .to_str()
                        .ok_or(ProbeError::Workspace)?
                        .into(),
                    shared_git: common
                        .as_ref()
                        .map(|path| {
                            path.to_str()
                                .ok_or(ProbeError::Workspace)
                                .map(str::to_owned)
                        })
                        .transpose()?,
                    mount_claim: None,
                    guard_claim,
                    credential_source: source.clone(),
                    host_access: match inputs.host_access {
                        HostAccess::Offline => PiHostAccess::Offline,
                        HostAccess::DockerDesktop => PiHostAccess::DockerDesktop,
                        HostAccess::LinuxHostGateway(_) => PiHostAccess::LinuxHostGateway,
                    },
                    gateway: match inputs.host_access {
                        HostAccess::LinuxHostGateway(observed) => {
                            Some(observed.gateway().to_string())
                        }
                        _ => None,
                    },
                    network: network.clone(),
                    browser: browser.clone().map(Box::new),
                    extension_source: extension_source.clone(),
                    extensions_list_source: extensions_list_source.clone(),
                    env_source: env_source.clone(),
                    web_search_source: web_search_source.clone(),
                    holder: Some(holder_id.clone()),
                },
                &program,
            )?,
            program,
        };
        let mut r = Resource {
            request_id: request.into(),
            digest: pi.resource.digest()?,
            selection,
            daemon_id: self.daemon_id.clone().ok_or(PreflightError::Unavailable)?,
            labels: Resource::labels(resources.run_id(), request, &name),
            name,
            image: pi.resource.image.clone(),
            spec: pi.resource,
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
        };
        let args = plan.run_args(
            &r,
            &format!("container:{holder_id}"),
            &pi.program,
            active_mounts.as_ref(),
        )?;
        self.check_selection()?;
        self.check_work()?;
        // Preflight may have taken time; refuse to publish Pi intent if the
        // built-in bridge is no longer the one that bound the owned endpoint.
        #[cfg(target_os = "linux")]
        if let HostAccess::LinuxHostGateway(observed) = inputs.host_access {
            observed
                .recheck(self)
                .map_err(|_| PreflightError::Changed)?;
        }
        #[cfg(test)]
        let verify_parent =
            |docker: &Self, resources: &ResourceManifest| -> Result<(), ProbeError> {
                if let Some(home) = home {
                    let debt = resources
                        .guard(GuardParentKind::Pi)
                        .ok_or(ProbeError::Indeterminate)?;
                    home.verify_pi_guard_dispatch(resources, &docker.transition, debt)?;
                }
                Ok(())
            };
        #[cfg(test)]
        verify_parent(self, resources)?;
        let reserved = match (admission, active_origin) {
            (Some(admission), Some(origin)) => {
                let reserved = self.reserve_pi_mounts(
                    resources,
                    &plan,
                    active_mounts.as_ref().ok_or(ProbeError::Admission)?,
                    admission,
                    origin,
                    env_source.as_deref().map(Path::new),
                )?;
                if let ProbeKind::Pi { mount_claim, .. } = &mut r.spec.operation {
                    *mount_claim = Some(reserved.claim().to_owned());
                }
                r.digest = r.spec.digest()?;
                Some(reserved)
            }
            (None, None) => None,
            _ => return Err(ProbeError::Indeterminate),
        };
        #[cfg(test)]
        verify_parent(self, resources)?;
        resources.begin(r.clone())?;
        if let Some(guard) = guard {
            self.guards.push((r.name.clone(), guard));
        }
        if let Some(reserved) = reserved {
            if r.guard_claim().is_some() {
                if let Err(error) = self.link_active_pi_guard(
                    resources,
                    #[cfg(test)]
                    home.map(|home| (home, &r)),
                ) {
                    self.finish_pi_no_spawn(
                        resources,
                        &mut r,
                        reserved,
                        #[cfg(test)]
                        home,
                    )?;
                    return Err(error);
                }
            }
            let pending = self.create_reserved_pi(
                resources,
                &mut r,
                &args,
                reserved,
                active_mounts.as_ref().ok_or(ProbeError::Admission)?,
                #[cfg(test)]
                home,
            )?;
            self.pi_mount_use = Some((r.name.clone(), pending));
        }
        self.start_pi_child(
            resources,
            child,
            r,
            args,
            #[cfg(test)]
            home,
        )
    }

    fn reserve_pi_mounts(
        &self,
        resources: &ResourceManifest,
        plan: &PiMountPlan<'_>,
        mounts: &MountPlan,
        admission: crate::worktree_trust::admission::PiAdmission,
        origin: crate::worktree_trust::admission::EngineOrigin,
        env_source: Option<&Path>,
    ) -> Result<crate::worktree_trust::admission::ReservedPi, ProbeError> {
        let mut controls = vec![
            resources.directory(),
            self.executable.resolved.as_path(),
            self.executable.supplied.as_path(),
            self.socket.resolved.as_path(),
            self.socket.supplied.as_path(),
            self.config.resolved.as_path(),
            self.config.supplied.as_path(),
        ];
        controls.extend(env_source);
        plan.protect_writable_sources(&controls)?;
        let mut controls = controls.into_iter().map(Path::to_owned).collect::<Vec<_>>();
        controls.push(std::env::current_exe().map_err(|_| ProbeError::Workspace)?);
        controls
            .extend(crate::web_search::dynamic_control_paths().map_err(|_| ProbeError::Workspace)?);
        let binds = mounts.host_binds().cloned().collect::<Vec<_>>();
        controls.extend(
            binds
                .iter()
                .filter(|b| !b.writable)
                .map(|b| b.source.clone()),
        );
        admission
            .reserve_with_controls(&binds, origin, &controls)
            .map_err(|_| PreflightError::WorktreeAdmission.into())
    }

    fn start_pi_child(
        &mut self,
        resources: &mut ResourceManifest,
        child: &mut InteractiveChild,
        mut r: Resource,
        mut args: Vec<String>,
        #[cfg(test)] home: Option<&ManagedHome>,
    ) -> Result<(), ProbeError> {
        let split = r.mount_claim().is_some();
        let mut attached_network = None;
        if let Some(claim) = r.mount_claim() {
            self.check_work()?;
            self.check_daemon()?;
            let id = r.observed_id.clone().ok_or(ProbeError::Indeterminate)?;
            let (name, pending) = self
                .pi_mount_use
                .as_ref()
                .ok_or(ProbeError::Indeterminate)?;
            if name != &r.name
                || pending.claim() != claim
                || !pending.matches_created_id(&id)
                || !r.local_reaped
                || r.removed
            {
                return Err(ProbeError::Indeterminate);
            }
            pending
                .verify_sources()
                .map_err(|_| PreflightError::WorktreeAdmission)?;
            self.confirm_detached_siblings_for_pi(resources, &r)?;
            self.verify_active_pi_guard(resources, &r)?;
            if let ProbeKind::Pi {
                network: Some(network),
                guard_claim: Some(_),
                ..
            } = &r.spec.operation
            {
                attached_network = Some(self.confirm_owned_network_name(resources, network)?);
            }
            // A completed create is not evidence of attach closure. Persist
            // the new local ownership before the exact-ID start can execute.
            #[cfg(test)]
            if let Some(home) = home {
                home.verify_binding(resources, &self.transition)?;
            }
            r.local_reaped = false;
            if let Err(error) = resources.update(r.clone()) {
                // Failed barrier: no attach was attempted. Remember this
                // positive local closure even if the false flag was published.
                r.local_reaped = true;
                self.pi_startup_evidence = Some(PiStartupEvidence::new(resources, r, None));
                return Err(error.into());
            }
            // The durable attach barrier can take time. Check the original
            // engine and all admitted host identities again before dispatch.
            let final_check = (|| -> Result<(), ProbeError> {
                self.check_daemon()?;
                self.confirm_detached_siblings_for_pi(resources, &r)?;
                self.verify_active_pi_guard(resources, &r)?;
                if let (
                    Some(expected),
                    ProbeKind::Pi {
                        network: Some(network),
                        ..
                    },
                ) = (&attached_network, &r.spec.operation)
                {
                    if self.confirm_owned_network_name(resources, network)? != *expected {
                        return Err(PreflightError::Changed.into());
                    }
                }
                self.pi_mount_use
                    .as_ref()
                    .ok_or(ProbeError::Indeterminate)?
                    .1
                    .verify_sources()
                    .map_err(|_| PreflightError::WorktreeAdmission)?;
                #[cfg(test)]
                if let Some(home) = home {
                    let origin = crate::worktree_trust::admission::EngineOrigin::from_digest(
                        self.selection_digest(),
                        self.daemon_id.clone().ok_or(PreflightError::Unavailable)?,
                    )
                    .map_err(|_| ProbeError::Indeterminate)?;
                    home.verify_pi_dispatch(resources, &self.transition, &origin, &r)?;
                }
                Ok(())
            })();
            if let Err(error) = final_check {
                r.local_reaped = true;
                self.persist_pi_startup_associated(
                    resources,
                    r,
                    None,
                    #[cfg(test)]
                    home,
                )?;
                return Err(error);
            }
            args = vec!["start".into(), "-ai".into(), id];
        }
        self.active_pi = Some(r.name.clone());
        let mut command = self.command(&args);
        let start = if let Some(reason) = self.work_shutdown.reason() {
            Err(InteractiveError::Cancelled(reason))
        } else {
            child.start(&mut command)
        };
        if let Err(error) = start {
            // InteractiveChild documents all these errors as pre-exec. Busy
            // or any retained ownership is NOT evidence of no daemon effect.
            if !child.is_in_flight()
                && matches!(
                    error,
                    InteractiveError::Cancelled(_)
                        | InteractiveError::Spawn(_)
                        | InteractiveError::InvalidLimits
                        | InteractiveError::NotForeground
                        | InteractiveError::Terminal(_)
                )
            {
                r.local_reaped = true;
                self.active_pi = None;
                if split {
                    // The attach did not execute, but the exact created ID
                    // remains owned until original-engine removal is proved.
                    self.persist_pi_startup_associated(
                        resources,
                        r,
                        None,
                        #[cfg(test)]
                        home,
                    )?;
                } else {
                    r.not_spawned = true;
                    r.removed = true;
                    self.release_guard(&r.name);
                    let request = r.request_id.clone();
                    resources.update(r)?;
                    resources.finish(&request, State::Failed)?;
                }
                return Err(ProbeError::Failed);
            }
            self.quarantine(resources, &mut r)?;
            return Err(ProbeError::Indeterminate);
        }
        if let Some(network_id) = attached_network {
            self.pi_attached = Some(PiAttached {
                directory: resources.directory().to_owned(),
                run: resources.run_id().into(),
                network_id,
                resource: r,
                invalidated: false,
            });
        }
        Ok(())
    }

    /// Record only a real Finished report from the supplied interactive owner.
    /// Trusted runtime call: never pass RestoreFailed/UnresolvedReaping reports
    /// or synthesize a status. The report carries no daemon-exit authority.
    /// The random resource association prevents cross-manifest reap borrowing.
    pub fn record_pi_exit(
        &mut self,
        resources: &mut ResourceManifest,
        request: &str,
        report: &InteractiveReport,
    ) -> Result<(), ProbeError> {
        let mut r = resources
            .resources()
            .iter()
            .find(|r| {
                r.request_id == request
                    && Some(&r.name) == self.active_pi.as_ref()
                    && matches!(r.spec.operation, ProbeKind::Pi { .. })
            })
            .ok_or(ProbeError::Indeterminate)?
            .clone();
        // A real completion invalidates live admission even if publication
        // of the closure fails. Keep the local association for recovery.
        self.pi_attached = None;
        let (status, exited) = match report.outcome {
            Outcome::Exited(status) => (status, true),
            Outcome::Stopped { status, .. } => (status, false),
            _ => return Err(ProbeError::Indeterminate),
        };
        if report.terminal_error.is_some() {
            return Err(ProbeError::Indeterminate);
        }
        r.pi_exit = Some(PiExit {
            code: status.code(),
            signal: status.signal(),
            normal: exited
                && status.code().is_some()
                && report.signal_error.is_none()
                && report.wait_error.is_none(),
        });
        r.local_reaped = true;
        resources.update(r)?;
        self.active_pi = None;
        Ok(())
    }

    /// Fresh exact Pi predecessor observation for targeted App admission.
    fn confirm_live_pi(
        &mut self,
        resources: &ResourceManifest,
        network_id: &str,
    ) -> Result<Option<PiGuardDebt>, ProbeError> {
        use crate::worktree_trust::admission::EngineOrigin;
        let Some(mut live) = self.pi_attached.take() else {
            return if self.active_pi.is_none()
                && self.pi_mount_use.is_none()
                && resources
                    .guard(GuardParentKind::Pi)
                    .is_none_or(|debt| debt.settled)
            {
                Ok(None)
            } else {
                Err(ProbeError::Admission)
            };
        };
        let result = (|| {
            self.check_work()?;
            resources.verify_saved()?;
            if live.invalidated
                || live.directory != resources.directory()
                || live.run != resources.run_id()
                || live.network_id != network_id
                || self.active_pi.as_ref() != Some(&live.resource.name)
            {
                return Err(ProbeError::Admission);
            }
            let debt = resources
                .guard(GuardParentKind::Pi)
                .ok_or(ProbeError::Admission)?;
            let r = resources
                .resources()
                .iter()
                .find(|r| r.request_id == debt.request)
                .ok_or(ProbeError::Admission)?;
            let id = r.observed_id.as_deref().ok_or(ProbeError::Admission)?;
            let claim = r.mount_claim().ok_or(ProbeError::Admission)?;
            if debt.settled
                || !same_claimed_resource(&live.resource, r)
                || live.resource.observed_id != r.observed_id
                || live.resource.guard_claim() != r.guard_claim()
                || r.local_reaped
                || r.removed
                || r.removal_open
                || r.browser_stop_open
                || r.mount_settled
                || r.not_spawned
                || r.indeterminate
                || r.pi_exit.is_some()
                || r.daemon_exit.is_some()
                || !resources
                    .records()
                    .iter()
                    .any(|j| j.request_id() == r.request_id && j.state() == State::Running)
            {
                return Err(ProbeError::Admission);
            }
            let origin = self.mount_origin()?;
            if origin
                != EngineOrigin::from_digest(r.selection.clone(), r.daemon_id.clone())
                    .map_err(|_| ProbeError::Indeterminate)?
            {
                return Err(PreflightError::Changed.into());
            }
            let ProbeKind::Pi {
                network: Some(network),
                ..
            } = &r.spec.operation
            else {
                return Err(ProbeError::Admission);
            };
            if self.confirm_owned_network_name(resources, network)? != network_id {
                return Err(PreflightError::Changed.into());
            }
            self.verify_active_pi_guard(resources, r)?;
            let (inspection, _) =
                self.inspect_standard_resource(r, id, &mut CleanupBudget::new())?;
            let state = &inspection["state"];
            if state["Status"] != "running"
                || state["Running"] != true
                || state["Paused"] != false
                || state["Restarting"] != false
                || !null_or_empty_object(&inspection["host"]["Tmpfs"])
                || !null_or_empty_array(&inspection["host"]["DeviceRequests"])
                || !null_or_empty_array(&inspection["host"]["VolumesFrom"])
            {
                return Err(ProbeError::Indeterminate);
            }
            self.verify_active_pi_guard(resources, r)?;
            let (name, pending) = self.pi_mount_use.as_ref().ok_or(ProbeError::Admission)?;
            if name != &r.name {
                return Err(ProbeError::Admission);
            }
            pending
                .verify_live_receipt(claim, &origin, id)
                .map_err(|_| PreflightError::WorktreeAdmission)?;
            Ok(Some(debt.clone()))
        })();
        if result.is_err() {
            live.invalidated = true;
        }
        self.pi_attached = Some(live);
        result
    }

    /// Keep the containers Pi's code runs in, or that Pi steers, off the
    /// host. Holders run `image` (the run's Pi image, built from the Pithos
    /// base); `ports` are the project's `host_access` ports. Without this,
    /// guarded starts refuse.
    pub fn configure_host_guard(
        &mut self,
        image: &ImmutableImageId,
        ports: std::collections::BTreeSet<u16>,
    ) {
        self.guard = Some(GuardConfig {
            image: image.clone(),
            ports,
        });
    }

    fn project_ports(&self) -> std::collections::BTreeSet<u16> {
        self.guard
            .as_ref()
            .map(|guard| guard.ports.clone())
            .unwrap_or_default()
    }

    /// Start a holder on `network_options` through this handle's engine.
    fn start_guard(
        &self,
        network_options: &[String],
        ports: std::collections::BTreeSet<u16>,
    ) -> Result<crate::docker::host_guard::HostGuard, ProbeError> {
        use crate::docker::host_guard::{GuardSpec, HostGuard};
        if self.transition.state() == crate::worktree_trust::transition::PolicyState::Active {
            return Err(PreflightError::WorktreeAdmission.into());
        }
        let config = self
            .guard
            .as_ref()
            .ok_or(ProbeError::HostGuard("the host guard is not configured"))?;
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(|_| ProbeError::Failed)?;
        let executable = self.executable.resolved.clone();
        let endpoint = self.endpoint.clone();
        let directory = self.config.resolved.clone();
        let docker: crate::docker::host_guard::Docker = std::sync::Arc::new(move || {
            let mut command = Command::new(&executable);
            command
                .env_clear()
                .current_dir(&directory)
                .arg("--host")
                .arg(&endpoint)
                .arg("--config")
                .arg(&directory);
            command
        });
        let spec = GuardSpec {
            name: format!("pithos-guard-{}", hex(&random)),
            image: config.image.as_str().to_owned(),
            network_options: network_options.iter().map(Into::into).collect(),
            labels: vec![],
            allowed_ports: ports,
        };
        HostGuard::start_with(&spec, docker).map_err(|error| ProbeError::HostGuard(error.summary()))
    }

    /// The container is gone: its holder may go too.
    fn release_guard(&mut self, name: &str) {
        self.guards.retain(|(owner, _)| owner != name);
    }

    /// Reconcile all recorded resources; also usable after work shutdown.
    pub fn reconcile_resources(
        &mut self,
        resources: &mut ResourceManifest,
    ) -> Result<(), ProbeError> {
        self.reconcile_probes(resources)
    }

    /// Reconcile recorded resources without replay, even after work shutdown.
    /// Uses only this handle's frozen selection and recorded daemon identity.
    /// Poll retained children first. Recovery cannot infer that an unrecorded
    /// local reap happened before a crash: those records remain quarantined.
    /// Empty scans without a previously confirmed ID stay indeterminate forever.
    /// All control calls share a 32s scheduling deadline and finite call
    /// ceiling (128 normally, 192 for three or 256 for four guarded parents).
    /// Each call reserves stopping/reaping/drainage time. This cannot bound
    /// kernel/spawn/filesystem stalls or scheduler delays (see Supervisor).
    pub fn reconcile_probes(&mut self, resources: &mut ResourceManifest) -> Result<(), ProbeError> {
        self.reconcile_probes_associated(
            resources,
            #[cfg(test)]
            None,
        )
    }

    pub(crate) fn reconcile_probes_associated(
        &mut self,
        resources: &mut ResourceManifest,
        #[cfg(test)] home: Option<&ManagedHome>,
    ) -> Result<(), ProbeError> {
        let mut budget = CleanupBudget::new();
        #[cfg(test)]
        {
            budget.home = home;
        }
        budget.verify_association(resources, &self.transition)?;
        if self.has_child() || self.active_pi.is_some() {
            return Err(PreflightError::ChildPending.into());
        }
        self.release_detached_live_for_cleanup(resources)?;
        self.retry_pi_startup(resources)?;
        self.reconcile_claimed_probe_reap_associated(resources, &mut budget)?;
        budget.verify_association(resources, &self.transition)?;
        if self.transition.state() == crate::worktree_trust::transition::PolicyState::Active {
            crate::worktree_trust::admission::AdmissionTxn::open_active(&self.transition)
                .and_then(|txn| txn.recover_released_prepared())
                .map_err(|_| ProbeError::Indeterminate)?;
        }
        // Close the interactive consumer before the detached sibling so the
        // retained Pi receipt can settle independently. Networks come last.
        let mut ordered = resources.resources().to_vec();
        let active =
            self.transition.state() == crate::worktree_trust::transition::PolicyState::Active;
        if active {
            budget.account_for_guards(resources, self.guard_owners.keys().map(String::as_str));
        }
        ordered.sort_by_key(|r| match r.spec.operation {
            ProbeKind::Network => 4,
            ProbeKind::Postgres { .. } if active => 3,
            ProbeKind::Browser { .. } if active => 2,
            ProbeKind::App { .. } if active => 0,
            _ => 1,
        });
        for mut r in ordered {
            budget.verify_association(resources, &self.transition)?;
            if std::time::Instant::now() >= budget.deadline {
                return Err(ProbeError::Indeterminate);
            }
            if r.spec.operation == ProbeKind::Network {
                self.settle_active_app_guard(resources, &mut budget)?;
                self.settle_active_guard(
                    resources,
                    &mut budget,
                    crate::broker::resources::GuardParentKind::Browser,
                )?;
                self.settle_active_pi_guard(resources, &mut budget)?;
                self.settle_active_guard(
                    resources,
                    &mut budget,
                    crate::broker::resources::GuardParentKind::Postgres,
                )?;
            }
            if r.removed {
                // A crash can occur between durable removal, mount-claim
                // settlement and the journal terminal transition.
                self.release_guard(&r.name);
                self.settle_pi_mount_claim(resources, &mut r, &mut budget)?;
                if let Some(claim) = r.guard_claim() {
                    let (kind, _) = resources
                        .guard_for_claim(claim)
                        .ok_or(ProbeError::Indeterminate)?;
                    self.settle_active_guard_claim(resources, &mut budget, kind, claim)?
                }
                budget.verify_association(resources, &self.transition)?;
                resources.finish(&r.request_id, r.reconciled_state())?;
                continue;
            }
            if self.active_probe.as_deref() == Some(&r.name) {
                if r.mount_claim().is_some() {
                    return Err(ProbeError::Indeterminate);
                }
                r.local_reaped = true;
                resources.update(r.clone())?;
                self.active_probe = None;
            }
            if let Err(error) = self.cleanup_resource(resources, &mut r, &mut budget) {
                // Admission evidence may be temporarily unavailable (including
                // account lock contention). Keep split-create debt retryable;
                // its recovery checks never authorize replay or name adoption.
                if r.mount_claim().is_none() {
                    self.quarantine(resources, &mut r)?;
                }
                return Err(error);
            }
            if let Some(claim) = r.guard_claim() {
                let (kind, _) = resources
                    .guard_for_claim(claim)
                    .ok_or(ProbeError::Indeterminate)?;
                self.settle_active_guard_claim(resources, &mut budget, kind, claim)?;
            }
            budget.verify_association(resources, &self.transition)?;
            resources.finish(&r.request_id, r.reconciled_state())?;
        }
        // A prospective parent association can fail before creating its
        // consumer. Retry exact debt publication only after predecessors close.
        self.settle_active_app_guard(resources, &mut budget)?;
        self.settle_active_guard(
            resources,
            &mut budget,
            crate::broker::resources::GuardParentKind::Browser,
        )?;
        self.settle_active_pi_guard(resources, &mut budget)?;
        self.settle_active_guard(
            resources,
            &mut budget,
            crate::broker::resources::GuardParentKind::Postgres,
        )?;
        budget.verify_association(resources, &self.transition)?;
        if resources.is_settled() && self.guard_owners.is_empty() && self.app_mount_use.is_none() {
            Ok(())
        } else {
            Err(ProbeError::Indeterminate)
        }
    }

    fn quarantine(
        &self,
        resources: &mut ResourceManifest,
        r: &mut Resource,
    ) -> Result<(), ProbeError> {
        r.indeterminate = true;
        resources.update(r.clone())?;
        resources.finish(&r.request_id, State::Indeterminate)?;
        Ok(())
    }

    /// Inspect an *existing* home read-only as its matched non-root owner.
    /// Caller MUST hold the exclusive HomeLease, with outstanding-use evidence,
    /// across this call and later use. Metadata checks cannot exclude external
    /// root/noncooperating Docker writers. No fresh-volume path or repair exists.
    pub fn probe_home(
        &mut self,
        resources: &mut ResourceManifest,
        request: &str,
        volume: &VolumeName,
        image: &ImmutableImageId,
        identity: HostIdentity,
    ) -> Result<ProbeObservation, ProbeError> {
        self.probe_home_associated(
            resources,
            request,
            volume,
            image,
            identity,
            #[cfg(test)]
            None,
        )
    }

    pub(crate) fn probe_home_associated(
        &mut self,
        resources: &mut ResourceManifest,
        request: &str,
        volume: &VolumeName,
        image: &ImmutableImageId,
        identity: HostIdentity,
        #[cfg(test)] home: Option<&ManagedHome>,
    ) -> Result<ProbeObservation, ProbeError> {
        let program = vec![
            "-I".into(),
            "-S".into(),
            "-c".into(),
            include_str!("../admit_home.py").into(),
            "/home/pi".into(),
            identity.uid().to_string(),
            identity.gid().to_string(),
        ];
        let spec = spec(
            image,
            identity,
            ProbeKind::Home {
                volume: volume.as_str().into(),
            },
            &program,
        )?;
        if resources.known(request, &spec)? {
            return Err(ProbeError::Existing);
        }
        self.preflight(volume, image, identity)?;
        let before = self.inspect_volume(volume)?;
        self.probe_image(image, identity)?;
        if self.inspect_volume(volume)? != before {
            return Err(PreflightError::Changed.into());
        }
        self.run_probe(
            resources,
            request,
            spec,
            program,
            #[cfg(test)]
            home,
        )?;
        if self.inspect_volume(volume)? != before {
            return Err(PreflightError::Changed.into());
        }
        Ok(ProbeObservation {
            image: image.clone(),
            identity,
        })
    }

    /// Create a missing home volume and seed it from the image.
    ///
    /// Only a volume the broker labelled is ever seeded; any other existing
    /// volume is left for admission (and, if incompatible, explicit
    /// migration). Copy-up only fills an empty volume, so re-running after a
    /// crash between create and seed is safe.
    pub fn provision_home(
        &mut self,
        resources: &mut ResourceManifest,
        request: &str,
        volume: &VolumeName,
        image: &ImmutableImageId,
        identity: HostIdentity,
    ) -> Result<(), ProbeError> {
        self.provision_home_associated(
            resources,
            request,
            volume,
            image,
            identity,
            #[cfg(test)]
            None,
        )
    }

    pub(crate) fn provision_home_associated(
        &mut self,
        resources: &mut ResourceManifest,
        request: &str,
        volume: &VolumeName,
        image: &ImmutableImageId,
        identity: HostIdentity,
        #[cfg(test)] home: Option<&ManagedHome>,
    ) -> Result<(), ProbeError> {
        let bytes = self.query(&["volume", "ls", "--format", "{{json .Name}}"])?;
        let created = !json_lines(&bytes)?.contains(volume.as_str());
        if created {
            // The active lane has no durable owner for a volume-create
            // mutation yet. A generic query result cannot settle that debt.
            if self.active_worktree_admission() {
                return Err(PreflightError::WorktreeAdmission.into());
            }
            let label = format!("{HOME_LABEL}={HOME_LABEL_VALUE}");
            self.query(&["volume", "create", "--label", &label, volume.as_str()])?;
        }
        if !self.broker_home(volume)? {
            // `volume create` returns an existing volume unchanged: an
            // unlabelled result means someone else created it concurrently.
            return if created {
                Err(ProbeError::Indeterminate)
            } else {
                Ok(())
            };
        }
        self.probe_image(image, identity)?;
        let program: Vec<String> = ["-I", "-S", "-c", "pass"].map(str::to_owned).into();
        let spec = spec(
            image,
            identity,
            ProbeKind::Provision {
                volume: volume.as_str().into(),
            },
            &program,
        )?;
        if resources.known(request, &spec)? {
            return Err(ProbeError::Existing);
        }
        self.run_probe(
            resources,
            request,
            spec,
            program,
            #[cfg(test)]
            home,
        )?;
        Ok(())
    }

    /// True only for a home volume carrying the broker's own label.
    fn broker_home(&mut self, volume: &VolumeName) -> Result<bool, ProbeError> {
        let bytes = self.query(&[
            "volume",
            "inspect",
            "--format",
            r#"{"name":{{json .Name}},"labels":{{json .Labels}}}"#,
            volume.as_str(),
        ])?;
        let info: Value = serde_json::from_slice(&bytes).map_err(|_| ProbeError::Indeterminate)?;
        if info["name"] != volume.as_str() {
            return Err(ProbeError::Indeterminate);
        }
        Ok(info["labels"][HOME_LABEL] == HOME_LABEL_VALUE)
    }

    /// Execute RunCredential's fixed isolated probe through an exact-file
    /// read-only bind. Keep the credential file until both manifest and local
    /// children settle; an error never grants permission to unlink it.
    pub fn probe_credential(
        &mut self,
        resources: &mut ResourceManifest,
        request: &str,
        credential: &crate::broker::credential::RunCredential,
        image: &ImmutableImageId,
        identity: HostIdentity,
    ) -> Result<ProbeObservation, ProbeError> {
        self.probe_credential_associated(
            resources,
            request,
            credential,
            image,
            identity,
            #[cfg(test)]
            None,
        )
    }

    pub(crate) fn probe_credential_associated(
        &mut self,
        resources: &mut ResourceManifest,
        request: &str,
        credential: &crate::broker::credential::RunCredential,
        image: &ImmutableImageId,
        identity: HostIdentity,
        #[cfg(test)] home: Option<&ManagedHome>,
    ) -> Result<ProbeObservation, ProbeError> {
        let argv = credential
            .probe_argv(identity, image.as_str())
            .map_err(|_| ProbeError::Credential)?;
        let argv = argv
            .into_iter()
            .map(|v| v.into_string().map_err(|_| ProbeError::Credential))
            .collect::<Result<Vec<_>, _>>()?;
        let index = argv
            .iter()
            .position(|v| v == image.as_str())
            .ok_or(ProbeError::Credential)?;
        let program = argv[index + 1..].to_vec();
        let mount = credential
            .mount_arg()
            .map_err(|_| ProbeError::Credential)?
            .into_string()
            .map_err(|_| ProbeError::Credential)?;
        let source = mount
            .strip_prefix("type=bind,\"source=")
            .and_then(|v| v.strip_suffix("\",target=/run/pithos-broker/client.json,readonly"))
            .ok_or(ProbeError::Credential)?
            .replace("\"\"", "\"");
        if !source.starts_with('/') || source.len() > 4096 || source.chars().any(char::is_control) {
            return Err(ProbeError::Credential);
        }
        self.transition
            .protect_bind_sources([Path::new(&source)])
            .map_err(|_| PreflightError::WorktreeAdmission)?;
        let spec = spec(image, identity, ProbeKind::Credential { source }, &program)?;
        if mount_arg(&spec.operation)?.as_deref() != Some(&mount) {
            return Err(ProbeError::Credential);
        }
        if resources.known(request, &spec)? {
            return Err(ProbeError::Existing);
        }
        self.probe_image(image, identity)?;
        credential.mount_arg().map_err(|_| ProbeError::Credential)?;
        self.run_probe(
            resources,
            request,
            spec,
            program,
            #[cfg(test)]
            home,
        )?;
        Ok(ProbeObservation {
            image: image.clone(),
            identity,
        })
    }

    /// Execute the fixed isolated account/tool-access probe as the non-root host
    /// identity. Checks effective read/search/execute access, NOT write access:
    /// the image root is deliberately read-only. Home writability is not claimed.
    /// No mounts, host network, pull, image entrypoint or auto-remove.
    /// An existing request, even successful, returns `Existing` without execution.
    pub fn probe_account(
        &mut self,
        resources: &mut ResourceManifest,
        request_id: &str,
        image: &ImmutableImageId,
        identity: HostIdentity,
    ) -> Result<ProbeObservation, ProbeError> {
        self.probe_account_associated(
            resources,
            request_id,
            image,
            identity,
            #[cfg(test)]
            None,
        )
    }

    pub(crate) fn probe_account_associated(
        &mut self,
        resources: &mut ResourceManifest,
        request_id: &str,
        image: &ImmutableImageId,
        identity: HostIdentity,
        #[cfg(test)] home: Option<&ManagedHome>,
    ) -> Result<ProbeObservation, ProbeError> {
        let program = vec![
            "-I".into(),
            "-S".into(),
            "-c".into(),
            ACCOUNT.into(),
            identity.uid().to_string(),
            identity.gid().to_string(),
        ];
        let spec = spec(image, identity, ProbeKind::Account, &program)?;
        if resources.known(request_id, &spec)? {
            return Err(ProbeError::Existing);
        }
        self.probe_image(image, identity)?;
        self.run_probe(
            resources,
            request_id,
            spec,
            program,
            #[cfg(test)]
            home,
        )?;
        Ok(ProbeObservation {
            image: image.clone(),
            identity,
        })
    }

    fn check_work(&self) -> Result<(), ProbeError> {
        if self.work_shutdown.is_requested() {
            return Err(PreflightError::Unavailable.into());
        }
        Ok(())
    }

    fn probe_image(
        &mut self,
        image: &ImmutableImageId,
        identity: HostIdentity,
    ) -> Result<(), ProbeError> {
        self.check_work()?;
        let bytes = self.query(&["image", "inspect", "--format", IMAGE, image.as_str()])?;
        let info: ImageInfo =
            serde_json::from_slice(&bytes).map_err(|_| PreflightError::InvalidResponse)?;
        if info.id != image.as_str() || !info.supported(identity) {
            return Err(PreflightError::Unsupported.into());
        }
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Volumes {
            id: String,
            #[serde(deserialize_with = "Deserialize::deserialize")]
            volumes: Option<BTreeMap<String, Value>>,
        }
        let bytes = self.query(&[
            "image",
            "inspect",
            "--format",
            IMAGE_VOLUMES,
            image.as_str(),
        ])?;
        let info: Volumes =
            serde_json::from_slice(&bytes).map_err(|_| PreflightError::InvalidResponse)?;
        if info.id != image.as_str() || info.volumes.is_some_and(|v| !v.is_empty()) {
            return Err(PreflightError::Unsupported.into());
        }
        Ok(())
    }

    /// Capture the same frozen selection and freshly confirmed daemon used by
    /// the managed owner. A changed handle cannot supply new mount authority.
    pub fn mount_origin(
        &mut self,
    ) -> Result<crate::worktree_trust::admission::EngineOrigin, PreflightError> {
        self.check_daemon()?;
        crate::worktree_trust::admission::EngineOrigin::from_digest(
            self.selection_digest(),
            self.daemon_id.clone().ok_or(PreflightError::Unavailable)?,
        )
        .map_err(|_| PreflightError::InvalidResponse)
    }

    /// The managed manifest and account-wide bind claim must both precede
    /// creation. A short create client is not the interactive Pi owner.
    fn create_reserved_pi(
        &mut self,
        resources: &mut ResourceManifest,
        r: &mut Resource,
        args: &[String],
        mut reserved: crate::worktree_trust::admission::ReservedPi,
        mounts: &MountPlan,
        #[cfg(test)] home: Option<&ManagedHome>,
    ) -> Result<crate::worktree_trust::admission::PendingUse, ProbeError> {
        if !matches!(&r.spec.operation, ProbeKind::Pi { mount_claim: Some(claim), .. } if claim == reserved.claim())
            || args.first().map(String::as_str) != Some("run")
            || r.observed_id.is_some()
            || r.local_reaped
            || self.active_probe.is_some()
            || self.active_pi.is_some()
            || self.has_child()
        {
            return Err(ProbeError::Admission);
        }
        self.check_work()?;
        if !self.poll_pi_guard_health() {
            return Err(ProbeError::Indeterminate);
        }
        self.verify_active_pi_guard(resources, r)?;
        let origin = self.mount_origin()?;
        let recorded = crate::worktree_trust::admission::EngineOrigin::from_digest(
            r.selection.clone(),
            r.daemon_id.clone(),
        )
        .map_err(|_| ProbeError::Indeterminate)?;
        if origin != recorded || !reserved.matches_origin(&origin) {
            return Err(PreflightError::Changed.into());
        }
        let ProbeKind::Pi { home_volume, .. } = &r.spec.operation else {
            return Err(ProbeError::Admission);
        };
        let volume = VolumeName::new(home_volume).map_err(|_| ProbeError::Admission)?;
        let mut budget = CleanupBudget::new();
        let before = VolumeObservation::parse(
            &self.control_query(
                &[
                    "volume",
                    "inspect",
                    "--format",
                    VolumeObservation::FORMAT,
                    volume.as_str(),
                ],
                &mut budget,
            )?,
            &volume,
        )
        .map_err(|_| ProbeError::Indeterminate)?;
        #[cfg(test)]
        if let Some(home) = home {
            if let Err(error) = home.verify_pi_dispatch(resources, &self.transition, &origin, r) {
                self.finish_pi_no_spawn(resources, r, reserved, Some(home))?;
                return Err(error.into());
            }
        }
        if reserved.begin_create().is_err() {
            self.finish_pi_no_spawn(
                resources,
                r,
                reserved,
                #[cfg(test)]
                home,
            )?;
            return Err(PreflightError::WorktreeAdmission.into());
        }
        let mut create = args.to_vec();
        create[0] = "create".into();
        let mut command = self.command(&create);
        #[cfg(test)]
        tests::before_spawn(&mut command);
        let final_check = (|| -> Result<(), ProbeError> {
            if self.mount_origin()? != origin {
                return Err(PreflightError::Changed.into());
            }
            if !self.poll_pi_guard_health() {
                return Err(ProbeError::Indeterminate);
            }
            self.verify_active_pi_guard(resources, r)?;
            reserved
                .verify_sources()
                .map_err(|_| PreflightError::WorktreeAdmission)?;
            #[cfg(test)]
            if let Some(home) = home {
                home.verify_pi_dispatch(resources, &self.transition, &origin, r)?;
            }
            Ok(())
        })();
        if let Err(error) = final_check {
            self.finish_pi_no_spawn(
                resources,
                r,
                reserved,
                #[cfg(test)]
                home,
            )?;
            return Err(error);
        }
        let report = self.execute_claimed_client(&mut command);
        if self.probe_supervisor.is_in_flight() {
            self.claimed_probe_flight = Some(ClaimedProbeFlight::new(
                resources,
                r,
                Some(reserved.retain_for_cleanup()),
            ));
            return Err(ProbeError::Indeterminate);
        }
        if matches!(
            &report,
            Err(crate::lifecycle::Error::Cancelled(_)
                | crate::lifecycle::Error::Spawn(_)
                | crate::lifecycle::Error::InvalidLimits)
        ) {
            self.finish_pi_no_spawn(
                resources,
                r,
                reserved,
                #[cfg(test)]
                home,
            )?;
            return Err(ProbeError::Failed);
        }
        // No attach has been attempted. Retain positive create-client
        // closure and (when confirmed) its ID before any fallible publication.
        if !closed_probe_client(&report) {
            return Err(ProbeError::Indeterminate);
        }
        r.local_reaped = true;
        let id = report.as_ref().ok().and_then(confirmed_create_id);
        let Some(id) = id else {
            self.persist_pi_startup_associated(
                resources,
                r.clone(),
                None,
                #[cfg(test)]
                home,
            )?;
            return Err(ProbeError::Indeterminate);
        };
        let mut budget = CleanupBudget::new();
        if self.control_mount_origin(&mut budget).as_ref().ok() != Some(&origin) {
            r.local_reaped = false;
            let mut flight =
                ClaimedProbeFlight::new(resources, r, Some(reserved.retain_for_cleanup()));
            flight.completed = report.ok();
            self.claimed_probe_flight = Some(flight);
            return Err(PreflightError::Changed.into());
        }
        r.observed_id = Some(id.clone());
        #[cfg(test)]
        if let Some(home) = home {
            if let Err(error) = home.verify_binding(resources, &self.transition) {
                self.pi_startup_evidence = Some(PiStartupEvidence::new(
                    resources,
                    r.clone(),
                    Some(reserved.retain_for_cleanup()),
                ));
                return Err(error.into());
            }
        }
        if reserved.record_created(&id).is_err() {
            self.pi_startup_evidence = Some(PiStartupEvidence::new(
                resources,
                r.clone(),
                Some(reserved.retain_for_cleanup()),
            ));
            return Err(ProbeError::Indeterminate);
        }
        self.persist_pi_startup_associated(
            resources,
            r.clone(),
            None,
            #[cfg(test)]
            home,
        )?;
        let (inspection, _) = self.inspect_standard_resource(r, &id, &mut budget)?;
        if inspection["state"]["Status"] != "created" {
            return Err(ProbeError::Indeterminate);
        }
        let after = VolumeObservation::parse(
            &self.control_query(
                &[
                    "volume",
                    "inspect",
                    "--format",
                    VolumeObservation::FORMAT,
                    volume.as_str(),
                ],
                &mut budget,
            )?,
            &volume,
        )
        .map_err(|_| ProbeError::Indeterminate)?;
        if after != before {
            return Err(PreflightError::Changed.into());
        }
        let (configured, effective) = mounts
            .observe(
                &json!({"HostConfig":inspection["host"],"Mounts":inspection["mounts"]}),
                std::slice::from_ref(&after),
            )
            .map_err(|_| ProbeError::Indeterminate)?;
        #[cfg(test)]
        if let Some(home) = home {
            home.verify_binding(resources, &self.transition)?;
        }
        reserved
            .complete_creation(&configured, &effective)
            .map_err(|_| ProbeError::Indeterminate)
    }

    fn finish_pi_no_spawn(
        &mut self,
        resources: &mut ResourceManifest,
        r: &mut Resource,
        reserved: crate::worktree_trust::admission::ReservedPi,
        #[cfg(test)] home: Option<&ManagedHome>,
    ) -> Result<(), ProbeError> {
        // Persist the positive pre-exec result before deleting its separate
        // admission evidence, so a crash between the two writes can retry.
        r.not_spawned = true;
        r.local_reaped = true;
        r.removed = true;
        self.persist_pi_startup_associated(
            resources,
            r.clone(),
            None,
            #[cfg(test)]
            home,
        )?;
        let _claim = reserved.abandon();
        self.release_guard(&r.name);
        let mut budget = CleanupBudget::new();
        #[cfg(test)]
        {
            budget.home = home;
        }
        self.settle_pi_mount_claim(resources, r, &mut budget)
    }

    fn persist_pi_startup(
        &mut self,
        resources: &mut ResourceManifest,
        resource: Resource,
        receipt_owner: Option<crate::worktree_trust::admission::PendingUse>,
    ) -> Result<(), ProbeError> {
        self.persist_pi_startup_associated(
            resources,
            resource,
            receipt_owner,
            #[cfg(test)]
            None,
        )
    }

    fn persist_pi_startup_associated(
        &mut self,
        resources: &mut ResourceManifest,
        resource: Resource,
        receipt_owner: Option<crate::worktree_trust::admission::PendingUse>,
        #[cfg(test)] home: Option<&ManagedHome>,
    ) -> Result<(), ProbeError> {
        if self.pi_startup_evidence.is_some() {
            return Err(ProbeError::Indeterminate);
        }
        self.pi_startup_evidence = Some(PiStartupEvidence::new(resources, resource, receipt_owner));
        #[cfg(test)]
        if let Some(home) = home {
            home.verify_binding(resources, &self.transition)?;
        }
        self.retry_pi_startup(resources)
    }

    fn retry_pi_startup(&mut self, resources: &mut ResourceManifest) -> Result<(), ProbeError> {
        let Some(evidence) = self.pi_startup_evidence.as_mut() else {
            return Ok(());
        };
        let r = &evidence.resource;
        let saved = resources
            .resources()
            .iter()
            .find(|saved| saved.request_id == r.request_id)
            .ok_or(ProbeError::Indeterminate)?;
        if evidence.manifest != resources.directory()
            || evidence.run != resources.run_id()
            || !same_claimed_resource(saved, r)
            || saved.removal_open != r.removal_open
            || saved.pi_exit.is_some()
            || saved.indeterminate
            || (saved.removed && !r.removed)
            || (saved.not_spawned && !r.not_spawned)
            || saved.mount_settled
            || saved
                .observed_id
                .as_ref()
                .is_some_and(|id| Some(id) != r.observed_id.as_ref())
        {
            return Err(ProbeError::Indeterminate);
        }
        if let Some(owner) = evidence.receipt_owner.as_mut() {
            if Some(owner.claim()) != r.mount_claim() {
                return Err(ProbeError::Indeterminate);
            }
            owner
                .record_created(r.observed_id.as_deref().ok_or(ProbeError::Indeterminate)?)
                .map_err(|_| ProbeError::Indeterminate)?;
        }
        resources.update(r.clone())?;
        self.pi_startup_evidence = None;
        Ok(())
    }

    /// Called only for the probe supervisor's actual Finished result.
    pub(super) fn record_claimed_probe_reap(&mut self, report: crate::lifecycle::Report) {
        if let Some(flight) = self.claimed_probe_flight.as_mut() {
            if flight.completed.is_none() {
                flight.completed = Some(report);
            }
        }
    }
    fn reconcile_claimed_probe_reap(
        &mut self,
        resources: &mut ResourceManifest,
    ) -> Result<(), ProbeError> {
        self.reconcile_claimed_probe_reap_associated(resources, &mut CleanupBudget::new())
    }
    fn reconcile_claimed_probe_reap_associated(
        &mut self,
        resources: &mut ResourceManifest,
        budget: &mut CleanupBudget,
    ) -> Result<(), ProbeError> {
        let Some(flight) = self.claimed_probe_flight.as_ref() else {
            return Ok(());
        };
        let report = flight.completed.as_ref().ok_or(ProbeError::Indeterminate)?;
        let evidence = &flight.evidence;
        let r = &evidence.resource;
        let saved = resources
            .resources()
            .iter()
            .find(|saved| saved.request_id == r.request_id)
            .ok_or(ProbeError::Indeterminate)?;
        if evidence.manifest != resources.directory()
            || evidence.run != resources.run_id()
            || !same_claimed_resource(saved, r)
            || saved.observed_id != r.observed_id
            || saved.local_reaped
            || saved.removal_open
            || saved.removed
            || saved.mount_settled
            || saved.indeterminate
            || !matches!(report.outcome, Outcome::Exited(_) | Outcome::Stopped { .. })
        {
            return Err(ProbeError::Indeterminate);
        }
        let mut r = r.clone();
        let id = evidence
            .receipt_owner
            .as_ref()
            .and_then(|_| confirmed_create_id(report));
        if let Some(id) = id {
            let origin = crate::worktree_trust::admission::EngineOrigin::from_digest(
                r.selection.clone(),
                r.daemon_id.clone(),
            )
            .map_err(|_| ProbeError::Indeterminate)?;
            if self.control_mount_origin(budget)? != origin {
                return Err(PreflightError::Changed.into());
            }
            r.observed_id = Some(id);
        }
        budget.verify_association(resources, &self.transition)?;
        r.local_reaped = true;
        let flight = self
            .claimed_probe_flight
            .take()
            .ok_or(ProbeError::Indeterminate)?;
        let owner = if r.observed_id.is_some() {
            flight.evidence.receipt_owner
        } else {
            None
        };
        self.persist_pi_startup(resources, r, owner)
    }
    fn execute_claimed_client(
        &mut self,
        command: &mut Command,
    ) -> Result<crate::lifecycle::Report, crate::lifecycle::Error> {
        #[cfg(test)]
        if tests::defer_claimed_client() {
            // Fixture only: keep a real child owned and exercise later polling.
            // execute observes Busy without making a second spawn.
            self.probe_supervisor.start(command)?;
        }
        self.probe_supervisor.execute(command)
    }

    fn selection_digest(&self) -> String {
        frozen_selection_digest(
            &self.executable,
            &self.socket,
            &self.config,
            &self.config_file,
        )
    }
}
fn frozen_selection_digest(
    executable: &FrozenPath,
    socket: &FrozenPath,
    config: &FrozenPath,
    config_file: &Option<ConfigFile>,
) -> String {
    let mut hash = Sha256::new();
    for p in [executable, socket, config] {
        let m = &p.metadata;
        let value = format!(
            "{:?}:{:?}:{:?}",
            p.supplied,
            p.resolved,
            (
                m.dev(),
                m.ino(),
                m.mode(),
                m.uid(),
                m.gid(),
                m.len(),
                m.mtime(),
                m.mtime_nsec(),
                m.ctime(),
                m.ctime_nsec()
            )
        );
        hash.update(value.len().to_le_bytes());
        hash.update(value.as_bytes());
    }
    if let Some(config) = config_file {
        hash.update(config.digest);
    }
    hex(&hash.finalize())
}
impl ManagedDocker {
    fn command(&self, args: &[String]) -> Command {
        let mut command = Command::new(&self.executable.resolved);
        command
            .env_clear()
            .current_dir(&self.config.resolved)
            .arg("--host")
            .arg(&self.endpoint)
            .arg("--config")
            .arg(&self.config.resolved)
            .args(args);
        command
    }

    fn run_probe(
        &mut self,
        resources: &mut ResourceManifest,
        request: &str,
        spec: ProbeSpec,
        program: Vec<String>,
        #[cfg(test)] home: Option<&ManagedHome>,
    ) -> Result<(), ProbeError> {
        if self.has_child()
            || self.active_probe.is_some()
            || self.active_pi.is_some()
            || self.claimed_probe_flight.is_some()
        {
            return Err(PreflightError::ChildPending.into());
        }
        self.check_daemon()?;
        self.check_work()?;
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(|_| ProbeError::Indeterminate)?;
        let name = format!("pithos-probe-{}", hex(&random));
        let mut r = Resource {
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
        };
        let mut args: Vec<String> = [
            "run",
            "--pull=never",
            "--network=none",
            "--read-only",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--entrypoint=/usr/bin/python3",
            "--user",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        args.extend([
            format!("{}:{}", r.spec.uid, r.spec.gid),
            "--name".into(),
            r.name.clone(),
        ]);
        for (key, value) in &r.labels {
            args.extend(["--label".into(), format!("{key}={value}")]);
        }
        if self.transition.state() == crate::worktree_trust::transition::PolicyState::Active {
            return self.run_claimed_fixed_probe(
                resources,
                r,
                args,
                program,
                #[cfg(test)]
                home,
            );
        }
        if let Some(mount) = mount_arg(&r.spec.operation)? {
            args.extend(["--mount".into(), mount]);
        }
        args.push(r.image.clone());
        args.extend(program);
        self.check_selection()?;
        #[cfg(test)]
        tests::before_intent();
        self.check_work()?;
        resources.begin(r.clone())?; // Queued + bound manifest + Running, all durable before spawn.
        self.active_probe = Some(r.name.clone());
        let mut command = self.command(&args);
        #[cfg(test)]
        tests::before_spawn(&mut command);
        let report = self.probe_supervisor.execute(&mut command);
        if matches!(
            &report,
            Err(crate::lifecycle::Error::Cancelled(_)
                | crate::lifecycle::Error::Spawn(_)
                | crate::lifecycle::Error::InvalidLimits)
        ) {
            // Supervisor guarantees these errors precede exec. Setup/Busy or
            // incomplete reports are NOT no-spawn evidence. Persist before
            // declaring settlement; storage failures retain uncertainty.
            r.not_spawned = true;
            r.local_reaped = true;
            r.removed = true;
            resources.update(r)?;
            self.active_probe = None;
            resources.finish(request, State::Failed)?;
            return Err(ProbeError::Failed);
        }
        if self.probe_supervisor.is_in_flight() {
            self.quarantine(resources, &mut r)?;
            return Err(ProbeError::Indeterminate);
        }
        r.local_reaped = true;
        resources.update(r.clone())?;
        self.active_probe = None;
        let rejection = match (&r.spec.operation, &report) {
            (ProbeKind::Home { .. }, Ok(report)) if report.stderr.is_complete() => {
                HomeRejection::parse(report.stderr.raw_bytes())
            }
            _ => None,
        };
        let normal_success = report.is_ok_and(|report| {
            matches!(report.outcome, Outcome::Exited(status) if status.success())
                && report.stdout.is_complete()
                && report.stderr.is_complete()
                && !report.signal_error
                && !report.wait_error
        });
        let exit = match self.cleanup_resource(resources, &mut r, &mut CleanupBudget::new()) {
            Ok(exit) => exit,
            Err(error) => {
                self.quarantine(resources, &mut r)?;
                return Err(error);
            }
        };
        let success = normal_success && exit == Some(0);
        resources.finish(
            request,
            if success {
                State::Succeeded
            } else {
                State::Failed
            },
        )?;
        if success {
            Ok(())
        } else {
            Err(rejection.map_or(ProbeError::Failed, ProbeError::HomeRejected))
        }
    }

    // Cleanup uses a separately owned, never work-cancelled supervisor, but the
    // exact same captured executable/socket/config and permanently frozen daemon.
    fn control_execute(
        &mut self,
        args: &[&str],
        budget: &mut CleanupBudget,
    ) -> Result<Vec<u8>, ProbeError> {
        let mut command = self.prepare_control_command(args, budget)?;
        self.execute_prepared_control(&mut command)
    }
    fn prepare_control_command(
        &mut self,
        args: &[&str],
        budget: &mut CleanupBudget,
    ) -> Result<Command, ProbeError> {
        if self.has_child() {
            return Err(PreflightError::ChildPending.into());
        }
        self.check_selection()?;
        let command = self.command(&args.iter().map(|v| (*v).to_owned()).collect::<Vec<_>>());
        let limits = budget.limits(self.control_limits)?;
        self.control_supervisor =
            Supervisor::new(limits, Shutdown::new()).map_err(|_| ProbeError::Indeterminate)?;
        Ok(command)
    }
    fn execute_prepared_control(&mut self, command: &mut Command) -> Result<Vec<u8>, ProbeError> {
        let report = self
            .control_supervisor
            .execute(command)
            .map_err(|_| ProbeError::Indeterminate)?;
        self.check_selection()?;
        if !matches!(report.outcome, Outcome::Exited(status) if status.success())
            || !report.stdout.is_complete()
            || !report.stderr.is_complete()
            || report.signal_error
            || report.wait_error
        {
            return Err(ProbeError::Indeterminate);
        }
        Ok(report.stdout.raw_bytes().to_vec())
    }
    fn control_daemon(&mut self, budget: &mut CleanupBudget) -> Result<(), ProbeError> {
        let result = (|| {
            let bytes = self.control_execute(&["info", "--format", INFO], budget)?;
            self.accept_daemon(&bytes)?;
            Ok(())
        })();
        if result.is_err() {
            self.invalidate_live_services();
        }
        result
    }
    #[cfg(test)]
    pub(crate) fn active_home_cleanup_origin(
        &mut self,
    ) -> Result<crate::worktree_trust::admission::EngineOrigin, ProbeError> {
        self.control_mount_origin(&mut CleanupBudget::new())
    }

    fn control_mount_origin(
        &mut self,
        budget: &mut CleanupBudget,
    ) -> Result<crate::worktree_trust::admission::EngineOrigin, ProbeError> {
        self.control_daemon(budget)?;
        crate::worktree_trust::admission::EngineOrigin::from_digest(
            self.selection_digest(),
            self.daemon_id.clone().ok_or(PreflightError::Unavailable)?,
        )
        .map_err(|_| ProbeError::Indeterminate)
    }

    fn control_query(
        &mut self,
        args: &[&str],
        budget: &mut CleanupBudget,
    ) -> Result<Vec<u8>, ProbeError> {
        self.control_daemon(budget)?;
        let bytes = self.control_execute(args, budget)?;
        self.control_daemon(budget)?;
        Ok(bytes)
    }
    fn candidates(
        &mut self,
        r: &Resource,
        budget: &mut CleanupBudget,
    ) -> Result<BTreeSet<String>, ProbeError> {
        let name = format!("name=^/{}$", r.name);
        let bytes = self.control_query(
            &[
                "container",
                "ls",
                "--all",
                "--no-trunc",
                "--filter",
                &name,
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
    fn inspect_resource(
        &mut self,
        r: &Resource,
        id: &str,
        budget: &mut CleanupBudget,
    ) -> Result<Option<i64>, ProbeError> {
        if matches!(r.spec.operation, ProbeKind::Browser { .. }) {
            return self.inspect_browser(r, id, budget).map(|(exit, _)| exit);
        }
        if matches!(r.spec.operation, ProbeKind::BrowserGateway { .. }) {
            return self.inspect_gateway(r, id, budget);
        }
        if matches!(r.spec.operation, ProbeKind::App { .. }) {
            return self.inspect_app(r, id, budget).map(|state| state.exit_code);
        }
        if matches!(r.spec.operation, ProbeKind::Postgres { .. }) {
            return self.inspect_postgres(r, id, budget);
        }
        self.inspect_standard_resource(r, id, budget)
            .map(|(_, exit)| exit)
    }

    fn inspect_standard_resource(
        &mut self,
        r: &Resource,
        id: &str,
        budget: &mut CleanupBudget,
    ) -> Result<(Value, Option<i64>), ProbeError> {
        let bytes =
            self.control_query(&["container", "inspect", "--format", CONTAINER, id], budget)?;
        let v: Value = serde_json::from_slice(&bytes).map_err(|_| ProbeError::Indeterminate)?;
        let c = &v["config"];
        let h = &v["host"];
        let s = &v["state"];
        let pi = matches!(r.spec.operation, ProbeKind::Pi { .. });
        let entrypoint = if pi {
            "/usr/local/bin/entrypoint.sh"
        } else {
            "/usr/bin/python3"
        };
        if v["id"] != id
            || v["name"] != format!("/{}", r.name)
            || v["image"] != r.image
            || c["Image"] != r.image
            || c["User"] != format!("{}:{}", r.spec.uid, r.spec.gid)
            || c["Entrypoint"] != json!([entrypoint])
            || (pi
                && (c["Tty"] != true
                    || c["OpenStdin"] != true
                    || c["AttachStdin"] != true
                    || c["AttachStdout"] != true
                    || c["AttachStderr"] != true
                    // The attached foreground `docker run -i` sets StdinOnce.
                    || c["StdinOnce"] != true
                    || !matches!(&r.spec.operation, ProbeKind::Pi { workspace, .. } if c["WorkingDir"] == workspace.as_str())
                    || h["RestartPolicy"] != json!({"Name":"no","MaximumRetryCount":0})))
            || (r.helper_mount_claim.is_some()
                && (c["Tty"] != false
                    || c["OpenStdin"] != false
                    || c["StdinOnce"] != false
                    || h["RestartPolicy"] != json!({"Name":"no","MaximumRetryCount":0})))
            || command_digest(&c["Cmd"])? != r.spec.program_digest
            || !labels_match(&r.labels, &c["Labels"])
            || !null_or_empty_object(&c["Volumes"])
            || h["NetworkMode"] != expected_network(&r.spec.operation)
            || h["ReadonlyRootfs"] != !pi
            || h["Privileged"] != false
            || h["AutoRemove"] != false
            || h["CapDrop"] != json!(["ALL"])
            || !security_options_match(&h["SecurityOpt"])
            || ["CapAdd", "GroupAdd", "Binds", "Devices"]
                .iter()
                .any(|key| !null_or_empty_array(&h[key]))
            || h["PidMode"] != ""
            || h["IpcMode"] != "private"
            || h["UsernsMode"] != ""
            || !mounts_match(r, &v["mounts"], &h["Mounts"])
            || !extra_hosts_match(&r.spec.operation, &h["ExtraHosts"])
            || s["Error"] != ""
            || s["OOMKilled"] != false
            || s["Dead"] != false
        {
            return Err(ProbeError::Indeterminate);
        }
        let exit = match (s["Status"].as_str(), s["Running"].as_bool()) {
            (Some("exited"), Some(false)) => s["ExitCode"]
                .as_i64()
                .filter(|code| (0..=255).contains(code))
                .map(Some)
                .ok_or(ProbeError::Indeterminate),
            (Some("running"), Some(true)) | (Some("created"), Some(false)) => Ok(None),
            _ => Err(ProbeError::Indeterminate),
        }?;
        Ok((v, exit))
    }
    fn cleanup_resource(
        &mut self,
        resources: &mut ResourceManifest,
        r: &mut Resource,
        budget: &mut CleanupBudget,
    ) -> Result<Option<i64>, ProbeError> {
        if r.spec.operation == ProbeKind::Network {
            // No holder may stay attached to the network it is about to lose.
            self.guards.clear();
            return self.cleanup_network(resources, r, budget).map(|()| None);
        }
        if let Some(claim) = r.mount_claim().map(str::to_owned) {
            if r.observed_id.is_none() {
                use crate::worktree_trust::admission::AdmissionTxn;
                let txn = AdmissionTxn::open_active(&self.transition)
                    .map_err(|_| ProbeError::Indeterminate)?;
                let recorded = crate::worktree_trust::admission::EngineOrigin::from_digest(
                    r.selection.clone(),
                    r.daemon_id.clone(),
                )
                .map_err(|_| ProbeError::Indeterminate)?;
                if txn.prove_prepared_for(&claim, Some(&recorded)).is_ok() {
                    budget.verify_association(resources, &self.transition)?;
                    // Positive released PREPARED state proves no create. Move
                    // a queued resource into recovery before saving closure.
                    resources.enter_resource_recovery(&r.request_id)?;
                    r.not_spawned = true;
                    r.local_reaped = true;
                    r.removed = true;
                    resources.update(r.clone())?;
                    txn.settle_no_spawn_claim_for(&claim, &recorded)
                        .map_err(|_| ProbeError::Indeterminate)?;
                    r.mount_settled = true;
                    self.release_guard(&r.name);
                    resources.update(r.clone())?;
                    return Ok(None);
                }
                drop(txn);
                // A confirmed create receipt is published only after the
                // create client has reaped. Without a manifest ID, attach
                // cannot have crossed its durable start barrier. The receipt
                // can therefore restore both ID and create-client closure.
                if r.indeterminate
                    || r.selection != self.selection_digest()
                    || resources
                        .records()
                        .iter()
                        .any(|j| j.request_id() == r.request_id && j.state() == State::Queued)
                {
                    return Err(ProbeError::Indeterminate);
                }
                let origin = self.control_mount_origin(budget)?;
                if self.daemon_id.as_deref() != Some(&r.daemon_id) {
                    return Err(PreflightError::Changed.into());
                }
                let pending = AdmissionTxn::open_active(&self.transition)
                    .and_then(|txn| txn.recover_claim(&claim, &origin))
                    .map_err(|_| ProbeError::Indeterminate)?;
                r.observed_id = Some(
                    pending
                        .recovered_id()
                        .ok_or(ProbeError::Indeterminate)?
                        .to_owned(),
                );
                r.local_reaped = true;
                budget.verify_association(resources, &self.transition)?;
                resources.update(r.clone())?;
                // The manifest owns the recovery association now. Never
                // use a recovered handle to start a container.
                drop(pending);
            }
        }
        if self.selection_digest() != r.selection {
            return Err(PreflightError::Changed.into());
        }
        self.control_daemon(budget)?;
        if self.daemon_id.as_deref() != Some(r.daemon_id.as_str()) {
            self.changed = true;
            return Err(PreflightError::Changed.into());
        }
        if r.mount_claim().is_some() {
            return self.cleanup_claimed_container(resources, r, budget);
        }
        let ids = self.candidates(r, budget)?;
        let Some(id) = ids.first() else {
            if let Some(id) = &r.observed_id {
                if r.local_reaped && self.id_absent(id, budget)? {
                    r.removed = true;
                    self.release_guard(&r.name);
                    resources.update(r.clone())?;
                    self.settle_pi_mount_claim(resources, r, budget)?;
                    return Ok(None);
                }
            }
            return Err(ProbeError::Indeterminate);
        };
        if r.observed_id.as_ref().is_some_and(|old| old != id) {
            return Err(ProbeError::Indeterminate);
        }
        let exit = self.inspect_resource(r, id, budget)?;
        r.observed_id = Some(id.clone());
        resources.update(r.clone())?;
        if !r.local_reaped || self.has_child() {
            return Err(ProbeError::Indeterminate);
        }
        // Revalidate ownership immediately before removal. Never pass a name,
        // truncated ID, volume-removal flag or foreign daemon fallback to rm.
        let final_exit = self.inspect_resource(r, id, budget)?;
        self.control_query(&["container", "rm", "--force", id], budget)?;
        if !self.candidates(r, budget)?.is_empty() {
            return Err(ProbeError::Indeterminate);
        }
        // Also query the immutable ID: name absence alone could hide a rename.
        if !self.id_absent(id, budget)? {
            return Err(ProbeError::Indeterminate);
        }
        r.removed = true;
        self.release_guard(&r.name);
        // A changed exit observation cannot substantiate successful execution,
        // even when ownership was stable and removal has been confirmed.
        let confirmed_exit = if final_exit == exit { exit } else { None };
        if matches!(r.spec.operation, ProbeKind::Pi { .. }) {
            r.daemon_exit = confirmed_exit;
        }
        resources.update(r.clone())?;
        self.settle_pi_mount_claim(resources, r, budget)?;
        Ok(confirmed_exit)
    }

    fn mount_use_slot(
        &self,
        r: &Resource,
    ) -> &Option<(String, crate::worktree_trust::admission::PendingUse)> {
        if matches!(r.spec.operation, ProbeKind::App { .. }) {
            &self.app_mount_use
        } else {
            &self.pi_mount_use
        }
    }
    fn mount_use_slot_mut(
        &mut self,
        r: &Resource,
    ) -> &mut Option<(String, crate::worktree_trust::admission::PendingUse)> {
        if matches!(r.spec.operation, ProbeKind::App { .. }) {
            &mut self.app_mount_use
        } else {
            &mut self.pi_mount_use
        }
    }
    fn settle_pi_mount_claim(
        &mut self,
        resources: &mut ResourceManifest,
        r: &mut Resource,
        budget: &mut CleanupBudget,
    ) -> Result<(), ProbeError> {
        use crate::worktree_trust::admission::{AdmissionTxn, EngineOrigin};
        budget.verify_association(resources, &self.transition)?;
        let Some(claim) = r.mount_claim().map(str::to_owned) else {
            return Ok(());
        };
        if r.mount_settled {
            return Ok(());
        }
        if !r.removed || !r.local_reaped {
            return Err(ProbeError::Indeterminate);
        }
        if r.not_spawned {
            if r.observed_id.is_some() {
                return Err(ProbeError::Indeterminate);
            }
            let recorded = EngineOrigin::from_digest(r.selection.clone(), r.daemon_id.clone())
                .map_err(|_| ProbeError::Indeterminate)?;
            AdmissionTxn::open_active(&self.transition)
                .and_then(|txn| {
                    txn.settle_no_spawn_claim_for(&claim, &recorded)
                        .map_err(std::io::Error::other)
                })
                .map_err(|_| ProbeError::Indeterminate)?;
            r.mount_settled = true;
            resources.update(r.clone())?;
            return Ok(());
        }
        if self.selection_digest() != r.selection {
            return Err(PreflightError::Changed.into());
        }
        let id = r.observed_id.as_deref().ok_or(ProbeError::Indeterminate)?;
        let origin = self.control_mount_origin(budget)?;
        let recorded = EngineOrigin::from_digest(r.selection.clone(), r.daemon_id.clone())
            .map_err(|_| ProbeError::Indeterminate)?;
        if origin != recorded {
            return Err(PreflightError::Changed.into());
        }
        budget.verify_association(resources, &self.transition)?;
        let pending = match self.mount_use_slot_mut(r).take() {
            Some((name, pending)) if name == r.name && pending.claim() == claim => Some(pending),
            Some(other) => {
                *self.mount_use_slot_mut(r) = Some(other);
                return Err(ProbeError::Indeterminate);
            }
            None => AdmissionTxn::open_active(&self.transition)
                .and_then(|txn| txn.recover_claim(&claim, &origin))
                .ok(),
        };
        if let Some(mut pending) = pending {
            let result = pending.settle_closed(&origin, |args| {
                let error =
                    |_| std::io::Error::other("original managed Docker observation unavailable");
                if args == ["info", "--format", "{{.ID}}"] {
                    self.control_daemon(budget).map_err(error)?;
                    budget
                        .verify_association(resources, &self.transition)
                        .map_err(error)?;
                    Ok(format!(
                        "{}\n",
                        self.daemon_id
                            .as_deref()
                            .ok_or_else(|| std::io::Error::other("daemon unavailable"))?
                    )
                    .into_bytes())
                } else if args
                    == [
                        "container",
                        "ls",
                        "--all",
                        "--no-trunc",
                        "--filter",
                        &format!("id={id}"),
                        "--format",
                        "{{.ID}}",
                    ]
                {
                    let absent = self.id_absent(id, budget).map_err(error)?;
                    budget
                        .verify_association(resources, &self.transition)
                        .map_err(error)?;
                    Ok(if absent {
                        Vec::new()
                    } else {
                        format!("{id}\n").into_bytes()
                    })
                } else {
                    Err(std::io::Error::other("unexpected mount settlement query"))
                }
            });
            if result.is_err() {
                *self.mount_use_slot_mut(r) = Some((r.name.clone(), pending));
                return Err(ProbeError::Indeterminate);
            }
        } else {
            // A previous owner may have settled the claim before persisting
            // this manifest flag. Require the known ID's fresh absence, then
            // a durability barrier for the already absent intent itself.
            if !self.id_absent(id, budget)? {
                return Err(ProbeError::Indeterminate);
            }
            budget.verify_association(resources, &self.transition)?;
            AdmissionTxn::open_active(&self.transition)
                .and_then(|txn| txn.confirm_settled_claim(&claim, id))
                .map_err(|_| ProbeError::Indeterminate)?;
        }
        budget.verify_association(resources, &self.transition)?;
        r.mount_settled = true;
        resources.update(r.clone())?;
        Ok(())
    }

    fn id_absent(&mut self, id: &str, budget: &mut CleanupBudget) -> Result<bool, ProbeError> {
        let filter = format!("id={id}");
        let bytes = self.control_query(
            &[
                "container",
                "ls",
                "--all",
                "--no-trunc",
                "--filter",
                &filter,
                "--format",
                "{{json .ID}}",
            ],
            budget,
        )?;
        let ids = json_lines(&bytes)?;
        if ids.is_empty() {
            Ok(true)
        } else if ids.len() == 1 && ids.contains(id) {
            Ok(false)
        } else {
            Err(ProbeError::Indeterminate)
        }
    }
}
// Docker merges image LABELs into Config.Labels; unrelated image metadata is
// not ownership evidence. Our entire reserved namespace must still match.
fn labels_match(expected: &BTreeMap<String, String>, actual: &Value) -> bool {
    actual.as_object().is_some_and(|labels| {
        expected
            .iter()
            .all(|(key, value)| labels.get(key).and_then(Value::as_str) == Some(value))
            && labels.iter().all(|(key, value)| {
                value.is_string()
                    && (!key.starts_with("io.pithos.probe.") || expected.contains_key(key))
            })
    })
}

fn security_options_match(actual: &Value) -> bool {
    // Accept the bare flag and Docker's explicit true spelling.
    // Never accept duplicates, contradictory settings or other security options.
    actual == &json!(["no-new-privileges"]) || actual == &json!(["no-new-privileges:true"])
}

fn null_or_empty_array(v: &Value) -> bool {
    v.is_null() || v.as_array().is_some_and(Vec::is_empty)
}
fn null_or_empty_object(v: &Value) -> bool {
    v.is_null() || v.as_object().is_some_and(serde_json::Map::is_empty)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        cell::RefCell,
        os::unix::{fs::PermissionsExt, net::UnixListener},
    };
    type IntentHook = Box<dyn FnOnce()>;
    type SpawnHook = Box<dyn FnOnce(&mut Command)>;
    thread_local! {
        static INTENT: RefCell<Option<IntentHook>> = const { RefCell::new(None) };
        static SPAWN: RefCell<Option<SpawnHook>> = const { RefCell::new(None) };
        static DEFER_CLIENT:std::cell::Cell<usize>=const{std::cell::Cell::new(0)};
        static EXPIRE_REMOVE_BUDGET:std::cell::Cell<bool>=const{std::cell::Cell::new(false)};
        static EXPIRE_FIXED_STARTUP_BUDGET:std::cell::Cell<bool>=const{std::cell::Cell::new(false)};
    }
    pub(super) fn before_fixed_automatic_cleanup(budget: &mut CleanupBudget) {
        if EXPIRE_FIXED_STARTUP_BUDGET.with(|flag| flag.replace(false)) {
            budget.deadline = std::time::Instant::now();
        }
    }
    pub(super) fn before_claimed_removal_dispatch(budget: &mut CleanupBudget) {
        if EXPIRE_REMOVE_BUDGET.with(|flag| flag.replace(false)) {
            budget.deadline = std::time::Instant::now();
        }
    }
    pub(super) fn defer_claimed_client() -> bool {
        DEFER_CLIENT.with(|count| {
            let n = count.get();
            count.set(n.saturating_sub(1));
            n == 1
        })
    }
    pub(super) fn before_intent() {
        if let Some(hook) = INTENT.take() {
            hook();
        }
    }
    pub(super) fn before_spawn(command: &mut Command) {
        if let Some(hook) = SPAWN.take() {
            hook(command);
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        _socket: UnixListener,
        docker: ManagedDocker,
        resources: ResourceManifest,
    }
    fn image() -> ImmutableImageId {
        ImmutableImageId::new(&format!("sha256:{}", "a".repeat(64))).unwrap()
    }
    fn fixture(shutdown: Shutdown) -> Fixture {
        fixture_with_script(shutdown, "")
    }

    fn fixture_with_script(shutdown: Shutdown, extra: &str) -> Fixture {
        let dir = tempfile::tempdir_in(fs::canonicalize(std::env::temp_dir()).unwrap()).unwrap();
        for name in ["config", "run"] {
            fs::create_dir(dir.path().join(name)).unwrap();
            fs::set_permissions(dir.path().join(name), fs::Permissions::from_mode(0o700)).unwrap();
        }
        let socket = UnixListener::bind(dir.path().join("socket")).unwrap();
        let exe = dir.path().join("docker");
        let script = format!(
            r#"#!/usr/bin/python3
import json, sys, os
args=sys.argv[5:]
root=os.path.dirname(sys.argv[0])
if any(os.path.exists(os.path.join(root, marker)) for marker in ['combined-services','combined-app']):
    # Count every non-observation dispatch, including commands refused by this wrapper.
    if args[0] not in ('info','logs') and args[:2] not in (['image','inspect'],['volume','inspect'],['volume','ls'],['network','inspect'],['network','ls'],['container','inspect'],['container','ls']):
        with open(os.path.join(root,'fixture-mutations'),'a') as stream: stream.write(args[0]+'\n')
if args[0]=='info':
    if os.path.exists(os.path.join(os.path.dirname(sys.argv[0]),'daemon-observation-failure')): sys.exit(1)
    daemon='daemon-two' if os.path.exists(os.path.join(os.path.dirname(sys.argv[0]),'guard-adapter-daemon-change')) else 'daemon-one'
    print(json.dumps({{"id":daemon,"os_type":"linux","security_options":[]}}))
if args[:2]==['image','inspect'] and args[-1]=={image:?}:
    if args[3]=='{{{{json .}}}}': print(json.dumps({{"Id":{image:?},"Config":{{"Volumes":None}}}}))
    elif '\"Volumes\"' in args[3]: print(json.dumps({{"id":{image:?},"volumes":None}}))
    else: print(json.dumps({{"id":{image:?},"user":{user:?},"env":['HOME=/home/pi','USER=pi','LOGNAME=pi']}}))
if args[0]=='run': sys.exit(99)
"#,
            image = image().as_str(),
            user = HostIdentity::effective().unwrap().docker_user()
        );
        fs::write(&exe, format!("{script}\n{extra}\n")).unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
        let docker = ManagedDocker::new(
            &exe,
            &format!("unix://{}", dir.path().join("socket").display()),
            &dir.path().join("config"),
            shutdown,
        )
        .unwrap();
        let resources = ResourceManifest::open(&dir.path().join("run"), "run-1").unwrap();
        Fixture {
            _dir: dir,
            _socket: socket,
            docker,
            resources,
        }
    }

    fn active_runtime_home_setup(root: &std::path::Path) -> crate::broker::runtime::RuntimeSetup {
        use crate::broker::runtime::RuntimeSetup;
        for name in [
            "process-home",
            "runtime-manifest",
            "runtime-files",
            "workspace",
        ] {
            let path = root.join(name);
            fs::create_dir(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        RuntimeSetup {
            executable: root.join("docker"),
            socket: root.join("socket"),
            config: root.join("config"),
            run_directory: root.join("runtime-files"),
            manifest_directory: root.join("runtime-manifest"),
            lease_root: root.join("process-home/leases"),
            run_id: "managed-home-fixture".into(),
            volume: VolumeName::new("pi-home").unwrap(),
            image: image(),
            identity: HostIdentity::effective().unwrap(),
            workspace: root.join("workspace"),
            command: vec!["pi".into()],
            interactive_limits: crate::lifecycle::InteractiveLimits::default(),
            browser: None,
            stage_root: None,
            extensions: None,
            postgres: None,
            env: None,
            host_ports: Default::default(),
        }
    }

    #[test]
    fn active_runtime_home_uses_account_interlock_before_credential_creation() {
        use crate::{
            broker::{grant::HostGrant, runtime::BrokerRuntime, transport::BrokerEndpoint},
            docker::home_lease::ActivePlainHomeUse,
            worktree_trust::transition::TransitionGate,
        };
        for mode in ["shared-live", "shared-released", "free"] {
            let mut f = fixture_with_script(
                Shutdown::new(),
                r#"
if args[0] != 'info':
    open(os.path.join(root,'unexpected-home-work'),'a').write(args[0]+'\n')
    sys.exit(99)
"#,
            );
            let root = f._dir.path();
            let account = root.join("account");
            fs::create_dir(&account).unwrap();
            f.docker.transition = TransitionGate::active_fixture(&account).unwrap();
            let gate = TransitionGate::reopen_active_fixture(&account).unwrap();
            let setup = active_runtime_home_setup(root);
            let volume = setup.volume.clone();
            let shared = if mode == "free" {
                None
            } else {
                Some(
                    ActivePlainHomeUse::acquire_in_account(&gate, &volume, &"6".repeat(64), false)
                        .unwrap(),
                )
            };
            let shared = if mode == "shared-released" {
                drop(shared);
                None
            } else {
                shared
            };
            let endpoint =
                BrokerEndpoint::offline(std::net::TcpListener::bind("127.0.0.1:0").unwrap())
                    .unwrap();
            let result = BrokerRuntime::begin_with_docker(
                HostGrant::managed_pi_run(),
                endpoint,
                setup,
                f.docker,
            );
            let receipt = root.join("runtime-manifest/managed-home-v1.json");
            let credential = root.join("runtime-files/broker-client.json");
            if mode == "free" {
                let runtime = result.unwrap();
                let saved: serde_json::Value =
                    serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
                assert_eq!(saved["phase"], "held");
                assert_eq!(saved["marker"]["exclusive"], true);
                assert_eq!(
                    saved["marker"]["root"],
                    gate.active_home_root().unwrap().to_str().unwrap()
                );
                assert!(credential.is_file());
                assert!(
                    ActivePlainHomeUse::acquire_in_account(&gate, &volume, &"7".repeat(64), false)
                        .is_err()
                );
                drop(runtime);
                assert!(
                    ActivePlainHomeUse::acquire_in_account(&gate, &volume, &"8".repeat(64), false)
                        .is_err()
                );
            } else {
                assert!(result.is_err(), "active runtime admitted despite {mode}");
                assert!(!credential.exists());
            }
            assert!(!root.join("process-home/leases").exists());
            assert!(!root.join("unexpected-home-work").exists());
            drop(shared);
        }
    }

    #[test]
    fn active_runtime_home_reaps_retained_query_without_home_association() {
        use crate::{
            broker::{
                grant::HostGrant,
                runtime::{BrokerRuntime, RuntimePoll},
                transport::BrokerEndpoint,
            },
            worktree_trust::transition::TransitionGate,
        };
        let mut f = fixture(Shutdown::new());
        let root = f._dir.path();
        let account = root.join("account");
        fs::create_dir(&account).unwrap();
        f.docker.transition = TransitionGate::active_fixture(&account).unwrap();
        let setup = active_runtime_home_setup(root);
        let endpoint =
            BrokerEndpoint::offline(std::net::TcpListener::bind("127.0.0.1:0").unwrap()).unwrap();
        let address = endpoint.local_addr();
        f.docker.fixture_fail_query_setup = true;
        let failure = BrokerRuntime::begin_with_docker(
            HostGrant::managed_pi_run(),
            endpoint,
            setup,
            f.docker,
        )
        .err()
        .unwrap();
        let mut runtime = failure.recovery.unwrap();
        assert!(runtime.fixture_has_finite_child());
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while runtime.fixture_has_finite_child() && std::time::Instant::now() < deadline {
            assert_ne!(runtime.poll_cleanup(), RuntimePoll::Complete);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(
            !runtime.fixture_has_finite_child(),
            "invalid home evidence must not prevent actual finite-child reaping"
        );
        assert_eq!(runtime.poll_cleanup(), RuntimePoll::RecoveryRequired);
        assert!(
            std::net::TcpStream::connect(address).is_err(),
            "failed runtime must close its listener"
        );
        assert!(!root.join("runtime-manifest/managed-home-v1.json").exists());
        assert!(!root.join("runtime-files/broker-client.json").exists());
    }

    #[test]
    fn active_runtime_home_refuses_existing_run_without_rewriting_its_history() {
        use crate::{
            broker::{grant::HostGrant, runtime::BrokerRuntime, transport::BrokerEndpoint},
            worktree_trust::transition::TransitionGate,
        };
        let mut f = fixture(Shutdown::new());
        let root = f._dir.path();
        f.docker.check_daemon().unwrap();
        let spec = spec(
            &image(),
            HostIdentity::effective().unwrap(),
            ProbeKind::Account,
            &["fixture".into()],
        )
        .unwrap();
        let resource = f
            .docker
            .new_resource(&f.resources, "prior-account", spec)
            .unwrap();
        f.resources.begin(resource).unwrap();
        assert_eq!(f.resources.records()[0].state(), State::Running);
        let journal = root.join("run/journal.json");
        let resources = root.join("run/resources.json");
        let before = (fs::read(&journal).unwrap(), fs::read(&resources).unwrap());
        drop(f.resources);
        let account = root.join("account");
        fs::create_dir(&account).unwrap();
        f.docker.transition = TransitionGate::active_fixture(&account).unwrap();
        let mut setup = active_runtime_home_setup(root);
        setup.manifest_directory = root.join("run");
        setup.run_id = "run-1".into();
        let endpoint =
            BrokerEndpoint::offline(std::net::TcpListener::bind("127.0.0.1:0").unwrap()).unwrap();
        let result = BrokerRuntime::begin_with_docker(
            HostGrant::managed_pi_run(),
            endpoint,
            setup,
            f.docker,
        );
        assert!(result.is_err());
        assert_eq!(fs::read(&journal).unwrap(), before.0);
        assert_eq!(fs::read(&resources).unwrap(), before.1);
        assert!(!root.join("run/managed-home-v1.json").exists());
        assert!(!root.join("runtime-files/broker-client.json").exists());
    }

    #[test]
    fn active_runtime_home_invalid_receipt_closes_listener_but_retains_debt() {
        use crate::{
            broker::{
                grant::HostGrant,
                runtime::{BrokerRuntime, RuntimePoll},
                transport::BrokerEndpoint,
            },
            docker::home_lease::ActivePlainHomeUse,
            worktree_trust::transition::TransitionGate,
        };
        let mut f = fixture(Shutdown::new());
        let root = f._dir.path();
        let account = root.join("account");
        fs::create_dir(&account).unwrap();
        f.docker.transition = TransitionGate::active_fixture(&account).unwrap();
        let gate = TransitionGate::reopen_active_fixture(&account).unwrap();
        let setup = active_runtime_home_setup(root);
        let volume = setup.volume.clone();
        let endpoint =
            BrokerEndpoint::offline(std::net::TcpListener::bind("127.0.0.1:0").unwrap()).unwrap();
        let address = endpoint.local_addr();
        let mut runtime = BrokerRuntime::begin_with_docker(
            HostGrant::managed_pi_run(),
            endpoint,
            setup,
            f.docker,
        )
        .unwrap();
        let receipt = root.join("runtime-manifest/managed-home-v1.json");
        let original = fs::read(&receipt).unwrap();
        let credential = root.join("runtime-files/broker-client.json");
        fs::remove_file(&receipt).unwrap();
        assert_eq!(
            runtime.request_shutdown(crate::lifecycle::ShutdownReason::Requested),
            RuntimePoll::RecoveryRequired
        );
        assert!(std::net::TcpStream::connect(address).is_err());
        assert!(credential.is_file());
        assert!(!receipt.exists());
        assert!(
            ActivePlainHomeUse::acquire_in_account(&gate, &volume, &"7".repeat(64), false).is_err()
        );
        assert_eq!(runtime.poll_cleanup(), RuntimePoll::RecoveryRequired);
        fs::write(&receipt, original).unwrap();
        fs::set_permissions(&receipt, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(runtime.poll_cleanup(), RuntimePoll::Complete);
        assert!(!credential.exists());
        ActivePlainHomeUse::acquire_in_account(&gate, &volume, &"8".repeat(64), false)
            .unwrap()
            .finish()
            .unwrap();
    }

    #[test]
    fn active_runtime_home_closes_after_positive_no_dispatch() {
        use crate::{
            broker::{
                grant::HostGrant,
                runtime::{BrokerRuntime, RuntimePoll},
                transport::BrokerEndpoint,
            },
            docker::home_lease::ActivePlainHomeUse,
            worktree_trust::transition::TransitionGate,
        };
        let mut f = fixture_with_script(
            Shutdown::new(),
            r#"
if args[0] != 'info':
    open(os.path.join(root,'unexpected-home-work'),'a').write(args[0]+'\n')
    sys.exit(99)
"#,
        );
        let root = f._dir.path();
        let account = root.join("account");
        fs::create_dir(&account).unwrap();
        f.docker.transition = TransitionGate::active_fixture(&account).unwrap();
        let gate = TransitionGate::reopen_active_fixture(&account).unwrap();
        let setup = active_runtime_home_setup(root);
        let volume = setup.volume.clone();
        let endpoint =
            BrokerEndpoint::offline(std::net::TcpListener::bind("127.0.0.1:0").unwrap()).unwrap();
        let mut runtime = BrokerRuntime::begin_with_docker(
            HostGrant::managed_pi_run(),
            endpoint,
            setup,
            f.docker,
        )
        .unwrap();
        let path = root.join("runtime-manifest/managed-home-v1.json");
        let held: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(held["phase"], "held");
        assert_eq!(
            runtime.request_shutdown(crate::lifecycle::ShutdownReason::Requested),
            RuntimePoll::Complete
        );
        let closed: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(closed["phase"], "complete");
        assert_eq!(closed["claim"], held["claim"]);
        assert_eq!(closed["marker"], held["marker"]);
        assert!(!root.join("runtime-files/broker-client.json").exists());
        assert!(!root.join("unexpected-home-work").exists());
        ActivePlainHomeUse::acquire_in_account(&gate, &volume, &"a".repeat(64), false)
            .unwrap()
            .finish()
            .unwrap();
        assert_eq!(runtime.terminal_exit_code(), None);
    }

    #[test]
    fn active_runtime_home_refuses_unqualified_search_and_enters_cleanup() {
        use crate::{
            broker::{
                grant::HostGrant,
                runtime::{BrokerRuntime, RuntimePhase, RuntimePoll},
                transport::BrokerEndpoint,
            },
            docker::home_lease::ActivePlainHomeUse,
            worktree_trust::transition::TransitionGate,
        };
        let mut f = fixture_with_script(
            Shutdown::new(),
            include_str!("../../../tests/fixtures/managed_active_home.py"),
        );
        let root = f._dir.path();
        let account = root.join("account");
        fs::create_dir(&account).unwrap();
        f.docker.transition = TransitionGate::active_fixture(&account).unwrap();
        let gate = TransitionGate::reopen_active_fixture(&account).unwrap();
        let setup = active_runtime_home_setup(root);
        let volume = setup.volume.clone();
        let endpoint =
            BrokerEndpoint::offline(std::net::TcpListener::bind("127.0.0.1:0").unwrap()).unwrap();
        let mut runtime = BrokerRuntime::begin_with_docker(
            HostGrant::managed_pi_run(),
            endpoint,
            setup,
            f.docker,
        )
        .unwrap();
        runtime.fixture_configure_web_search();
        assert!(runtime.admit_and_start_pi().is_err());
        assert_eq!(runtime.phase(), RuntimePhase::RecoveryRequired);
        assert!(!root.join("home-fixture-observations").exists());
        assert_eq!(runtime.poll().unwrap(), RuntimePoll::Complete);
        assert!(!root.join("runtime-files/broker-client.json").exists());
        ActivePlainHomeUse::acquire_in_account(&gate, &volume, &"8".repeat(64), false)
            .unwrap()
            .finish()
            .unwrap();
    }

    #[test]
    fn active_runtime_home_requires_a_successful_cleanup_reconciliation() {
        use crate::{
            broker::{
                grant::HostGrant,
                runtime::{BrokerRuntime, RuntimePoll},
                transport::BrokerEndpoint,
            },
            docker::home_lease::ActivePlainHomeUse,
            worktree_trust::{admission::AdmissionTxn, transition::TransitionGate},
        };
        let mut f = fixture(Shutdown::new());
        let root = f._dir.path();
        let account = root.join("account");
        fs::create_dir(&account).unwrap();
        f.docker.transition = TransitionGate::active_fixture(&account).unwrap();
        let gate = TransitionGate::reopen_active_fixture(&account).unwrap();
        let setup = active_runtime_home_setup(root);
        let volume = setup.volume.clone();
        let endpoint =
            BrokerEndpoint::offline(std::net::TcpListener::bind("127.0.0.1:0").unwrap()).unwrap();
        let mut runtime = BrokerRuntime::begin_with_docker(
            HostGrant::managed_pi_run(),
            endpoint,
            setup,
            f.docker,
        )
        .unwrap();
        let reservation = AdmissionTxn::open_active(&gate).unwrap();
        assert_eq!(
            runtime.request_shutdown(crate::lifecycle::ShutdownReason::Requested),
            RuntimePoll::RecoveryRequired
        );
        drop(reservation);
        assert_eq!(
            runtime.poll().unwrap(),
            RuntimePoll::RecoveryRequired,
            "a failed cleanup reconciliation is not positive closure"
        );
        assert!(
            ActivePlainHomeUse::acquire_in_account(&gate, &volume, &"7".repeat(64), false).is_err()
        );
        assert_eq!(runtime.poll_cleanup(), RuntimePoll::Complete);
        ActivePlainHomeUse::acquire_in_account(&gate, &volume, &"8".repeat(64), false)
            .unwrap()
            .finish()
            .unwrap();
    }

    #[test]
    fn active_runtime_home_rechecks_at_actual_fixed_create_and_start_barriers() {
        use crate::{
            broker::{
                grant::HostGrant,
                runtime::{BrokerRuntime, RuntimePoll},
                transport::BrokerEndpoint,
            },
            docker::home_lease::ActivePlainHomeUse,
            worktree_trust::transition::TransitionGate,
        };
        for mode in ["create", "start"] {
            let mut f = fixture_with_script(
                Shutdown::new(),
                include_str!("../../../tests/fixtures/managed_active_home.py"),
            );
            let root = f._dir.path();
            let account = root.join("account");
            fs::create_dir(&account).unwrap();
            f.docker.transition = TransitionGate::active_fixture(&account).unwrap();
            let gate = TransitionGate::reopen_active_fixture(&account).unwrap();
            let setup = active_runtime_home_setup(root);
            let volume = setup.volume.clone();
            let endpoint =
                BrokerEndpoint::offline(std::net::TcpListener::bind("127.0.0.1:0").unwrap())
                    .unwrap();
            let mut runtime = BrokerRuntime::begin_with_docker(
                HostGrant::managed_pi_run(),
                endpoint,
                setup,
                f.docker,
            )
            .unwrap();
            let receipt = root.join("runtime-manifest/managed-home-v1.json");
            let held = fs::read(&receipt).unwrap();
            fs::write(root.join("saved-home-fixture.json"), &held).unwrap();
            fs::write(root.join("skip-home-check"), b"").unwrap();
            if mode == "create" {
                let receipt = receipt.clone();
                SPAWN.set(Some(Box::new(move |_| fs::remove_file(&receipt).unwrap())));
            } else {
                fs::write(root.join("drop-home-after-start-barrier"), b"").unwrap();
            }
            assert!(runtime.admit_and_start_pi().is_err());
            assert!(!receipt.exists());
            let calls = fs::read_to_string(root.join("home-fixture-observations")).unwrap();
            assert_eq!(
                calls.lines().filter(|call| *call == "create").count(),
                usize::from(mode == "start"),
                "{mode} boundary"
            );
            assert!(
                !calls.lines().any(|call| call == "start"),
                "{mode} boundary"
            );
            assert_eq!(runtime.poll_cleanup(), RuntimePoll::RecoveryRequired);
            assert!(
                ActivePlainHomeUse::acquire_in_account(&gate, &volume, &"7".repeat(64), false)
                    .is_err()
            );
            fs::write(&receipt, &held).unwrap();
            fs::set_permissions(&receipt, fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(runtime.poll_cleanup(), RuntimePoll::Complete);
            assert!(!root.join("fixed-1.json").exists());
            assert!(!root.join("fixed-started-1").exists());
            ActivePlainHomeUse::acquire_in_account(&gate, &volume, &"8".repeat(64), false)
                .unwrap()
                .finish()
                .unwrap();
        }
    }

    #[test]
    fn active_runtime_home_rechecks_association_before_first_fixed_dispatch() {
        use crate::{
            broker::{
                grant::HostGrant,
                runtime::{BrokerRuntime, RuntimePoll, StartStep},
                transport::BrokerEndpoint,
            },
            docker::home_lease::ActivePlainHomeUse,
            worktree_trust::transition::TransitionGate,
        };
        let mut f = fixture_with_script(
            Shutdown::new(),
            include_str!("../../../tests/fixtures/managed_active_home.py"),
        );
        let root = f._dir.path();
        let account = root.join("account");
        fs::create_dir(&account).unwrap();
        f.docker.transition = TransitionGate::active_fixture(&account).unwrap();
        let gate = TransitionGate::reopen_active_fixture(&account).unwrap();
        let setup = active_runtime_home_setup(root);
        let volume = setup.volume.clone();
        let endpoint =
            BrokerEndpoint::offline(std::net::TcpListener::bind("127.0.0.1:0").unwrap()).unwrap();
        let mut runtime = BrokerRuntime::begin_with_docker(
            HostGrant::managed_pi_run(),
            endpoint,
            setup,
            f.docker,
        )
        .unwrap();
        let receipt = root.join("runtime-manifest/managed-home-v1.json");
        let held = fs::read(&receipt).unwrap();
        let result = runtime.admit_and_start_pi_with(&mut |step| {
            assert_eq!(step, StartStep::Home);
            fs::remove_file(&receipt).unwrap();
        });
        assert!(result.is_err());
        assert!(!root.join("home-fixture-observations").exists());
        assert_eq!(runtime.poll_cleanup(), RuntimePoll::RecoveryRequired);
        assert!(
            ActivePlainHomeUse::acquire_in_account(&gate, &volume, &"7".repeat(64), false).is_err()
        );
        fs::write(&receipt, held).unwrap();
        fs::set_permissions(&receipt, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(runtime.poll_cleanup(), RuntimePoll::Complete);
        assert!(!root.join("home-fixture-observations").exists());
        ActivePlainHomeUse::acquire_in_account(&gate, &volume, &"8".repeat(64), false)
            .unwrap()
            .finish()
            .unwrap();
    }

    #[test]
    fn active_runtime_home_waits_for_actual_fixed_client_reaping() {
        use crate::{
            broker::{
                grant::HostGrant,
                runtime::{BrokerRuntime, RuntimePoll},
                transport::BrokerEndpoint,
            },
            docker::home_lease::ActivePlainHomeUse,
            worktree_trust::transition::TransitionGate,
        };
        for count in [1, 2] {
            let mut f = fixture_with_script(
                Shutdown::new(),
                include_str!("../../../tests/fixtures/managed_active_home.py"),
            );
            let root = f._dir.path();
            let account = root.join("account");
            fs::create_dir(&account).unwrap();
            f.docker.transition = TransitionGate::active_fixture(&account).unwrap();
            let gate = TransitionGate::reopen_active_fixture(&account).unwrap();
            let setup = active_runtime_home_setup(root);
            let volume = setup.volume.clone();
            let endpoint =
                BrokerEndpoint::offline(std::net::TcpListener::bind("127.0.0.1:0").unwrap())
                    .unwrap();
            let mut runtime = BrokerRuntime::begin_with_docker(
                HostGrant::managed_pi_run(),
                endpoint,
                setup,
                f.docker,
            )
            .unwrap();
            DEFER_CLIENT.with(|n| n.set(count));
            assert!(runtime.admit_and_start_pi().is_err());
            assert!(runtime.fixture_has_finite_child());
            assert!(
                ActivePlainHomeUse::acquire_in_account(&gate, &volume, &"7".repeat(64), false)
                    .is_err()
            );
            let receipt = root.join("runtime-manifest/managed-home-v1.json");
            let held: serde_json::Value =
                serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
            assert_eq!(held["phase"], "held");
            let deadline = std::time::Instant::now() + Duration::from_secs(8);
            let result = loop {
                let result = runtime.poll().unwrap();
                if result != RuntimePoll::Running || std::time::Instant::now() >= deadline {
                    break result;
                }
                std::thread::sleep(Duration::from_millis(5));
            };
            assert_eq!(result, RuntimePoll::Complete, "deferred client {count}");
            assert!(!runtime.fixture_has_finite_child());
            assert!(root.join("fixed-removed-1").exists());
            assert_eq!(root.join("fixed-started-1").exists(), count == 2);
            assert_eq!(runtime.terminal_exit_code(), None);
            ActivePlainHomeUse::acquire_in_account(&gate, &volume, &"8".repeat(64), false)
                .unwrap()
                .finish()
                .unwrap();
        }
    }

    #[test]
    fn active_runtime_home_retains_unknown_fixed_creation_even_after_empty_observation() {
        use crate::{
            broker::{
                grant::HostGrant,
                runtime::{BrokerRuntime, RuntimePoll},
                transport::BrokerEndpoint,
            },
            docker::home_lease::ActivePlainHomeUse,
            worktree_trust::transition::TransitionGate,
        };
        let mut f = fixture_with_script(
            Shutdown::new(),
            include_str!("../../../tests/fixtures/managed_active_home.py"),
        );
        let root = f._dir.path();
        let account = root.join("account");
        fs::create_dir(&account).unwrap();
        f.docker.transition = TransitionGate::active_fixture(&account).unwrap();
        let gate = TransitionGate::reopen_active_fixture(&account).unwrap();
        let setup = active_runtime_home_setup(root);
        let volume = setup.volume.clone();
        fs::write(root.join("fixed-lost-id"), b"").unwrap();
        let endpoint =
            BrokerEndpoint::offline(std::net::TcpListener::bind("127.0.0.1:0").unwrap()).unwrap();
        let mut runtime = BrokerRuntime::begin_with_docker(
            HostGrant::managed_pi_run(),
            endpoint,
            setup,
            f.docker,
        )
        .unwrap();
        assert!(runtime.admit_and_start_pi().is_err());
        let receipt = root.join("runtime-manifest/managed-home-v1.json");
        let held = fs::read(&receipt).unwrap();
        assert!(root.join("fixed-1.json").is_file());
        let manifest: serde_json::Value = serde_json::from_slice(
            &fs::read(root.join("runtime-manifest/resources.json")).unwrap(),
        )
        .unwrap();
        let rows = manifest["resources"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0]["observed_id"].is_null());
        assert_eq!(runtime.poll_cleanup(), RuntimePoll::RecoveryRequired);
        fs::remove_file(root.join("fixed-1.json")).unwrap();
        assert_eq!(runtime.poll_cleanup(), RuntimePoll::RecoveryRequired);
        assert_eq!(fs::read(&receipt).unwrap(), held);
        assert!(!root.join("fixed-rm-attempts").exists());
        assert!(
            ActivePlainHomeUse::acquire_in_account(&gate, &volume, &"7".repeat(64), false).is_err()
        );
        drop(runtime);
        assert!(
            ActivePlainHomeUse::acquire_in_account(&gate, &volume, &"8".repeat(64), false).is_err()
        );
    }

    #[test]
    fn active_runtime_home_retains_debt_after_uncertain_fixed_removal() {
        use crate::{
            broker::{
                grant::HostGrant,
                runtime::{BrokerRuntime, RuntimePoll},
                transport::BrokerEndpoint,
            },
            docker::home_lease::ActivePlainHomeUse,
            worktree_trust::transition::TransitionGate,
        };
        let mut f = fixture_with_script(
            Shutdown::new(),
            include_str!("../../../tests/fixtures/managed_active_home.py"),
        );
        let root = f._dir.path();
        let account = root.join("account");
        fs::create_dir(&account).unwrap();
        f.docker.transition = TransitionGate::active_fixture(&account).unwrap();
        let gate = TransitionGate::reopen_active_fixture(&account).unwrap();
        let setup = active_runtime_home_setup(root);
        let volume = setup.volume.clone();
        fs::write(root.join("fixed-rm-noeffect"), b"").unwrap();
        let endpoint =
            BrokerEndpoint::offline(std::net::TcpListener::bind("127.0.0.1:0").unwrap()).unwrap();
        let mut runtime = BrokerRuntime::begin_with_docker(
            HostGrant::managed_pi_run(),
            endpoint,
            setup,
            f.docker,
        )
        .unwrap();
        assert!(runtime.admit_and_start_pi().is_err());
        let receipt = root.join("runtime-manifest/managed-home-v1.json");
        let held = fs::read(&receipt).unwrap();
        let manifest: serde_json::Value = serde_json::from_slice(
            &fs::read(root.join("runtime-manifest/resources.json")).unwrap(),
        )
        .unwrap();
        let rows = manifest["resources"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["spec"]["operation"]["kind"], "provision");
        assert_eq!(rows[0]["observed_id"], "1".repeat(64));
        assert_eq!(rows[0]["local_reaped"], true);
        assert_eq!(rows[0]["removal_open"], true);
        assert_eq!(rows[0]["removed"], false);
        let claim = rows[0]["helper_mount_claim"].as_str().unwrap();
        let intent = account
            .join(".pithos-worktree-admission-v1/registry/uses")
            .join(claim);
        assert!(intent.is_file());
        let attempts = root.join("fixed-rm-attempts");
        assert_eq!(
            fs::read_to_string(&attempts).unwrap(),
            format!("{}\n", "1".repeat(64))
        );
        assert_eq!(runtime.poll_cleanup(), RuntimePoll::RecoveryRequired);
        assert_eq!(runtime.poll_cleanup(), RuntimePoll::RecoveryRequired);
        assert_eq!(fs::read(&receipt).unwrap(), held);
        assert!(intent.is_file());
        assert!(root.join("runtime-files/broker-client.json").is_file());
        assert!(
            ActivePlainHomeUse::acquire_in_account(&gate, &volume, &"7".repeat(64), false).is_err()
        );
        assert_eq!(fs::read_to_string(&attempts).unwrap().lines().count(), 1);
        // Generated original-engine exact-ID absence, not elapsed time or a
        // restarted owner, is the remaining positive removal evidence.
        fs::remove_file(root.join("fixed-1.json")).unwrap();
        assert_eq!(runtime.poll_cleanup(), RuntimePoll::Complete);
        assert!(!intent.exists());
        assert_eq!(fs::read_to_string(&attempts).unwrap().lines().count(), 1);
        let complete: serde_json::Value =
            serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
        assert_eq!(complete["phase"], "complete");
        ActivePlainHomeUse::acquire_in_account(&gate, &volume, &"8".repeat(64), false)
            .unwrap()
            .finish()
            .unwrap();
    }

    #[test]
    fn active_runtime_home_covers_real_fixed_probe_consumers() {
        check_active_runtime_home_fixed_consumers(false);
    }

    #[test]
    fn active_runtime_home_fixed_cleanup_has_independent_deadline() {
        check_active_runtime_home_fixed_consumers(true);
    }

    fn check_active_runtime_home_fixed_consumers(expire_startup: bool) {
        use crate::{
            broker::{
                grant::HostGrant,
                runtime::{BrokerRuntime, RuntimePoll, StartStep},
                transport::BrokerEndpoint,
            },
            docker::home_lease::ActivePlainHomeUse,
            worktree_trust::transition::TransitionGate,
        };
        let mut f = fixture_with_script(
            Shutdown::new(),
            include_str!("../../../tests/fixtures/managed_active_home.py"),
        );
        let root = f._dir.path();
        let account = root.join("account");
        fs::create_dir(&account).unwrap();
        f.docker.transition = TransitionGate::active_fixture(&account).unwrap();
        let gate = TransitionGate::reopen_active_fixture(&account).unwrap();
        let setup = active_runtime_home_setup(root);
        let volume = setup.volume.clone();
        let endpoint =
            BrokerEndpoint::offline(std::net::TcpListener::bind("127.0.0.1:0").unwrap()).unwrap();
        let mut runtime = BrokerRuntime::begin_with_docker(
            HostGrant::managed_pi_run(),
            endpoint,
            setup,
            f.docker,
        )
        .unwrap();
        let receipt = root.join("runtime-manifest/managed-home-v1.json");
        let held: serde_json::Value = serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
        let mut steps = Vec::new();
        EXPIRE_FIXED_STARTUP_BUDGET.with(|flag| flag.set(expire_startup));
        let result = runtime.admit_and_start_pi_with(&mut |step| steps.push(step));
        assert!(
            result.is_err(),
            "this increment still refuses final Pi dispatch"
        );
        let resources: serde_json::Value = serde_json::from_slice(
            &fs::read(root.join("runtime-manifest/resources.json")).unwrap(),
        )
        .unwrap();
        let rows = resources["resources"].as_array().unwrap();
        assert_eq!(
            rows.len(),
            4,
            "all actual fixed probes must run before the final Pi refusal: {result:?}"
        );
        assert_eq!(steps, vec![StartStep::Home, StartStep::Pi]);
        assert!(matches!(
            result,
            Err(crate::broker::runtime::RuntimeError::Lease)
        ));
        let journal: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join("runtime-manifest/journal.json")).unwrap())
                .unwrap();
        let records = journal["records"].as_array().unwrap();
        assert_eq!(records.len(), 4);
        assert!(records.iter().all(|record| record["state"] == "succeeded"));
        assert!(root.join("runtime-files/pi.env").is_file());
        for (index, kind) in ["provision", "account", "home", "credential"]
            .into_iter()
            .enumerate()
        {
            let row = &rows[index];
            assert_eq!(row["spec"]["operation"]["kind"], kind);
            assert_eq!(row["observed_id"], (index + 1).to_string().repeat(64));
            assert_eq!(row["local_reaped"], true);
            assert_eq!(row["removed"], true);
            assert_eq!(row["mount_settled"], true);
            let claim = row["helper_mount_claim"].as_str().unwrap();
            assert!(super::full_id(claim));
            let uses = account.join(".pithos-worktree-admission-v1/registry/uses");
            assert!(!uses.join(claim).exists());
            assert!(!uses.join("receipts").join(claim).exists());
            assert!(root.join(format!("fixed-started-{}", index + 1)).exists());
            assert!(root.join(format!("fixed-removed-{}", index + 1)).exists());
        }
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&fs::read(&receipt).unwrap()).unwrap(),
            held
        );
        assert!(
            ActivePlainHomeUse::acquire_in_account(&gate, &volume, &"a".repeat(64), false).is_err()
        );
        assert_eq!(runtime.poll_cleanup(), RuntimePoll::Complete);
        let closed: serde_json::Value =
            serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
        assert_eq!(closed["phase"], "complete");
        assert_eq!(closed["marker"], held["marker"]);
        assert!(!root.join("runtime-files/broker-client.json").exists());
        assert!(!root.join("runtime-files/pi.env").exists());
        assert_eq!(runtime.terminal_exit_code(), None);
        ActivePlainHomeUse::acquire_in_account(&gate, &volume, &"b".repeat(64), false)
            .unwrap()
            .finish()
            .unwrap();
    }

    #[test]
    fn active_managed_guard_retains_and_settles_only_exact_pre_parent_debt() {
        use crate::worktree_trust::transition::TransitionGate;
        for mode in [
            "unknown-create",
            "bad-inventory",
            "debt-failure",
            "expired-remove",
            "invalid-request",
            "browser-bad-inventory",
            "browser-reopened",
            "browser-debt-failure",
        ] {
            let mut f = fixture_with_script(
                Shutdown::new(),
                r#"
from pathlib import Path
root=Path(sys.argv[0]).parent
browser=any((root/mode).exists() for mode in ['browser-bad-inventory','browser-reopened','browser-debt-failure'])
def guard_debt(manifest):
    return next(e['debt'] for e in manifest['guard_debts'] if e['kind']=='browser') if browser else manifest['pi_guard']
if args[:2]==['network','inspect']:
    assert args[-1] in ['bridge','c'*64]
    print(json.dumps({'Name':'bridge','Id':'c'*64,'Driver':'bridge','Scope':'local'}))
if args[0]=='create':
    manifest=json.loads((root/'run/resources.json').read_text())
    debt=guard_debt(manifest);assert manifest['version']==(3 if browser else 2) and manifest['resources']==[] and not debt['settled']
    claim=debt['holder_claim'];assert 'io.pithos.guard.claim='+claim in args
    base=root/'account/.pithos-worktree-admission-v1'
    assert (base/'registry/uses/receipts'/claim).read_bytes()==b'creating-v1\n'
    assert json.loads((base/'guards'/claim/'state').read_text())['holder']['phase']['phase']=='create_open'
    assert not (root/'holder-created').exists();(root/'holder-created').touch();print('unknown' if (root/'unknown-create').exists() else 'a'*64)
if args[:2]==['container','inspect']:
    assert (root/'bad-inventory').exists() and args[-1]=='a'*64
    debt=guard_debt(json.loads((root/'run/resources.json').read_text()));claim=debt['holder_claim'];base=root/'account/.pithos-worktree-admission-v1';state=json.loads((base/'guards'/claim/'state').read_text());assert (base/'registry/uses/receipts'/claim).read_text()=='a'*64
    print(json.dumps({'Id':'a'*64,'Name':'/'+state['spec']['holder_name'],'Image':'sha256:'+'a'*64,'Config':{'Labels':{'io.pithos.guard.claim':claim}},'State':{'Status':'created','Running':False,'Paused':False,'Restarting':False,'Dead':False}}))
if args[:2]==['container','ls']:
    assert args[args.index('--filter')+1]=='id='+'a'*64
    if not (root/'holder-removed').exists():print('a'*64)
if args[:2]==['container','rm']:
    assert (root/'bad-inventory').exists() and args==['container','rm','a'*64] and not (root/'holder-removed').exists()
    debt=guard_debt(json.loads((root/'run/resources.json').read_text()));state=json.loads((root/'account/.pithos-worktree-admission-v1/guards'/debt['holder_claim']/'state').read_text());assert state['holder']['phase']=={'phase':'removal_open','id':'a'*64}
    (root/'holder-removed').touch()
if args[0] in ['start','exec']: raise AssertionError('no authority')
"#,
            );
            let root = f._dir.path();
            fs::create_dir(root.join("account")).unwrap();
            f.docker.transition = TransitionGate::active_fixture(&root.join("account")).unwrap();
            f.docker.configure_host_guard(&image(), BTreeSet::new());
            let name = format!("pithos-probe-{}", "a".repeat(32));
            fs::write(root.join(mode), b"").unwrap();
            if matches!(
                mode,
                "expired-remove" | "browser-bad-inventory" | "browser-reopened"
            ) {
                fs::write(root.join("bad-inventory"), b"").unwrap();
            }
            if mode.starts_with("browser-") {
                if mode == "browser-debt-failure" {
                    f.resources.fail_next_guard_debt();
                }
                assert!(
                    f.docker
                        .start_active_browser_guard(
                            &mut f.resources,
                            "browser",
                            &name,
                            &["--network=bridge".into()],
                            None,
                            BTreeSet::new(),
                            &[]
                        )
                        .is_err()
                );
                assert!(f.resources.pi_guard().is_none());
                if mode == "browser-debt-failure" {
                    assert!(f.resources.is_poisoned());
                    assert!(!root.join("holder-created").exists());
                    drop(f.resources);
                    f.resources = ResourceManifest::open(&root.join("run"), "run-1").unwrap();
                    assert!(f.resources.browser_guard().is_none());
                    assert!(
                        f.docker
                            .start_active_pi_guard(
                                &mut f.resources,
                                "pi",
                                &name,
                                &["--network=bridge".into()],
                                None,
                                BTreeSet::new(),
                                None,
                            )
                            .is_err()
                    );
                    assert!(
                        f.resources.pi_guard().is_none(),
                        "unpublished Browser ownership must block cross-kind admission"
                    );
                } else {
                    assert!(
                        root.join("holder-created").exists(),
                        "actual browser pre-parent guard create must be owned"
                    );
                    assert!(!f.resources.browser_guard().unwrap().settled);
                    if mode == "browser-reopened" {
                        f.docker.guard_owners.clear();
                        drop(f.resources);
                        f.resources = ResourceManifest::open(&root.join("run"), "run-1").unwrap();
                    }
                }
                f.docker.reconcile_resources(&mut f.resources).unwrap();
                assert_eq!(
                    root.join("holder-removed").exists(),
                    mode != "browser-debt-failure"
                );
                assert!(
                    f.resources.is_settled()
                        && f.resources.browser_guard().unwrap().settled
                        && f.docker.guard_owners.is_empty()
                );
                continue;
            }
            if mode == "debt-failure" {
                f.resources.fail_next_guard_debt();
            }
            let result = f.docker.start_active_pi_guard(
                &mut f.resources,
                if mode == "invalid-request" { "" } else { "pi" },
                &name,
                &["--network=bridge".into()],
                None,
                BTreeSet::new(),
                None,
            );
            assert!(result.is_err(), "{mode}");
            if mode == "invalid-request" {
                assert!(
                    f.docker.guard_owners.is_empty(),
                    "invalid request must not prepare a guard owner"
                );
                assert!(f.resources.pi_guard().is_none());
                assert!(!root.join("holder-created").exists());
                f.docker.reconcile_resources(&mut f.resources).unwrap();
                assert!(f.resources.is_settled());
                continue;
            }
            if mode == "debt-failure" {
                assert!(!root.join("holder-created").exists());
                assert!(f.resources.is_poisoned());
                drop(f.resources);
                f.resources = ResourceManifest::open(&root.join("run"), "run-1").unwrap();
                assert!(f.resources.pi_guard().is_none());
                assert!(
                    f.docker
                        .start_active_browser_guard(
                            &mut f.resources,
                            "browser",
                            &name,
                            &["--network=bridge".into()],
                            None,
                            BTreeSet::new(),
                            &[]
                        )
                        .is_err()
                );
                assert!(
                    f.resources.browser_guard().is_none(),
                    "unpublished Pi ownership must block cross-kind admission"
                );
            } else {
                assert!(
                    root.join("holder-created").exists(),
                    "the actual fixed create must see durable parent debt"
                );
                let debt = f.resources.pi_guard().unwrap();
                assert!(!debt.settled && f.resources.resources().is_empty());
                assert!(!f.resources.is_settled());
            }
            let debt = f.resources.pi_guard().cloned();
            if mode == "expired-remove" {
                EXPIRE_REMOVE_BUDGET.with(|flag| flag.set(true));
                assert!(
                    f.docker.reconcile_resources(&mut f.resources).is_err(),
                    "dispatch must be charged to the shared budget"
                );
                assert!(!root.join("holder-removed").exists());
                assert!(!f.resources.pi_guard().unwrap().settled);
            }
            let cleanup = f.docker.reconcile_resources(&mut f.resources);
            if mode == "unknown-create" {
                assert!(cleanup.is_err());
                assert_eq!(f.resources.pi_guard(), debt.as_ref());
                assert!(!f.resources.is_settled());
                assert!(!root.join("holder-removed").exists());
            } else {
                cleanup.unwrap();
                assert!(f.resources.is_settled());
                assert!(f.resources.pi_guard().unwrap().settled);
                assert_eq!(
                    root.join("holder-removed").exists(),
                    matches!(mode, "bad-inventory" | "expired-remove")
                );
                assert!(f.docker.guard_owners.is_empty());
            }
        }
    }
    fn active_browser_fixture(mode: &str) -> (Fixture, Result<(), ProbeError>) {
        let (f, _, result) = active_browser_fixture_on_network(mode);
        (f, result)
    }
    fn active_browser_fixture_on_network(
        mode: &str,
    ) -> (Fixture, RunNetwork, Result<(), ProbeError>) {
        use crate::worktree_trust::transition::TransitionGate;
        let mut f = fixture_with_script(
            Shutdown::new(),
            include_str!("../../../tests/fixtures/managed_active_browser.py"),
        );
        let root = f._dir.path();
        let account = root.join("account");
        fs::create_dir(&account).unwrap();
        f.docker.transition = TransitionGate::active_fixture(&account).unwrap();
        f.docker.configure_host_guard(&image(), BTreeSet::new());
        let network = f
            .docker
            .create_run_network(&mut f.resources, "network")
            .unwrap();
        let result = start_fixture_browser(&mut f, &network, mode);
        (f, network, result)
    }
    fn start_fixture_browser(
        f: &mut Fixture,
        network: &RunNetwork,
        mode: &str,
    ) -> Result<(), ProbeError> {
        let root = f._dir.path();
        let identity = HostIdentity::effective().unwrap();
        fs::write(root.join("browser-user"), identity.docker_user()).unwrap();
        fs::write(
            root.join("browser-fingerprint"),
            crate::browser::assets::fingerprint_with_identity(identity),
        )
        .unwrap();
        let server = root.join("server.json");
        let seccomp = root.join("seccomp.json");
        for (path, bytes) in [
            (&server, b"{}".as_slice()),
            (
                &seccomp,
                crate::browser::assets::FILES
                    .iter()
                    .find(|(name, _)| *name == "runtime/seccomp.json")
                    .unwrap()
                    .1,
            ),
        ] {
            fs::write(path, bytes).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        fs::write(root.join(mode), b"").unwrap();
        let browser_image = ImmutableImageId::new(&format!("sha256:{}", "f".repeat(64))).unwrap();
        if mode == "defer-create" || mode == "defer-start" {
            DEFER_CLIENT.with(|count| count.set(if mode == "defer-create" { 1 } else { 2 }));
        }
        f.docker.start_browser(
            &mut f.resources,
            "browser",
            network,
            BrowserInputs {
                image: &browser_image,
                identity,
                server: &server,
                seccomp: &seccomp,
            },
        )
    }
    fn active_postgres_fixture(
        mode: &str,
    ) -> (
        Fixture,
        crate::broker::postgres::PostgresFiles,
        Result<String, ProbeError>,
    ) {
        let (f, _, files, result) = active_postgres_fixture_on_network(mode);
        (f, files, result)
    }
    fn active_postgres_fixture_on_network(
        mode: &str,
    ) -> (
        Fixture,
        RunNetwork,
        crate::broker::postgres::PostgresFiles,
        Result<String, ProbeError>,
    ) {
        use crate::worktree_trust::transition::TransitionGate;
        let mut f = fixture_with_script(
            Shutdown::new(),
            include_str!("../../../tests/fixtures/managed_active_browser.py"),
        );
        let root = f._dir.path();
        let account = root.join("account");
        fs::create_dir(&account).unwrap();
        f.docker.transition = TransitionGate::active_fixture(&account).unwrap();
        f.docker.configure_host_guard(&image(), BTreeSet::new());
        fs::write(root.join("postgres-fixture"), b"").unwrap();
        fs::write(root.join(mode), b"").unwrap();
        let network = f
            .docker
            .create_run_network(&mut f.resources, "network")
            .unwrap();
        let pg = PostgresImage {
            id: ImmutableImageId::new(&format!(
                "sha256:{}",
                if mode == "combined-services" {
                    "9"
                } else {
                    "f"
                }
                .repeat(64)
            ))
            .unwrap(),
            volumes: vec!["/var/lib/postgresql/data".into()],
        };
        let files = crate::broker::postgres::PostgresFiles::create(
            &root.join("run"),
            "fixture",
            pg.data_root(),
        )
        .unwrap();
        if mode == "defer-create" || mode == "defer-start" {
            DEFER_CLIENT.with(|count| count.set(if mode == "defer-create" { 1 } else { 2 }));
        }
        if mode == "env-change-after-barrier" {
            let path = files.env_path().to_owned();
            SPAWN.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move |_| {
                    let mut bytes = fs::read(&path).unwrap();
                    bytes.extend(b"UNRELATED=1\n");
                    fs::write(path, bytes).unwrap();
                }))
            });
        }
        let result = f.docker.start_postgres(
            &mut f.resources,
            "postgres",
            PostgresInputs {
                image: &pg,
                network: &network,
                database: "fixture",
                env_file: files.env_path(),
                max_connections: Some(500),
            },
        );
        (f, network, files, result)
    }
    fn active_app_fixture() -> (Fixture, RunNetwork) {
        use crate::worktree_trust::transition::TransitionGate;
        let mut f = fixture_with_script(
            Shutdown::new(),
            include_str!("../../../tests/fixtures/managed_active_browser.py"),
        );
        let root = f._dir.path();
        fs::create_dir(root.join("account")).unwrap();
        f.docker.transition = TransitionGate::active_fixture(&root.join("account")).unwrap();
        f.docker.configure_host_guard(&image(), BTreeSet::new());
        fs::write(root.join("app-fixture"), b"").unwrap();
        fs::write(
            root.join("app-host"),
            crate::broker::app::app_host("run-1", "fixture"),
        )
        .unwrap();
        let network = f
            .docker
            .create_run_network(&mut f.resources, "network")
            .unwrap();
        (f, network)
    }
    fn start_fixture_app(
        f: &mut Fixture,
        network: &RunNetwork,
        request: &str,
    ) -> Result<String, ProbeError> {
        let app_image = ImmutableImageId::new(&format!("sha256:{}", "3".repeat(64))).unwrap();
        f.docker.start_app(
            &mut f.resources,
            request,
            AppInputs {
                image: &app_image,
                app: "fixture",
                network,
                command: &["fixture-program".into()],
            },
        )
    }
    #[test]
    fn active_standalone_app_start_and_stop_own_each_request_independently() {
        let (mut f, network) = active_app_fixture();
        let root = f._dir.path().to_owned();
        let mut previous: Option<(String, String)> = None;
        for (request, id, marker) in [
            ("app-one", "d".repeat(64), "app"),
            ("app-two", "5".repeat(64), "second-app"),
        ] {
            assert_eq!(
                start_fixture_app(&mut f, &network, request).unwrap(),
                crate::broker::app::app_host("run-1", "fixture")
            );
            let r = f
                .resources
                .resources()
                .iter()
                .find(|r| r.request_id == request)
                .unwrap()
                .clone();
            assert_eq!(r.observed_id.as_deref(), Some(id.as_str()));
            assert!(r.local_reaped && !r.removed && !r.mount_settled);
            let claim = r.guard_claim().unwrap();
            let (kind, debt) = f.resources.guard_for_claim(claim).unwrap();
            assert_eq!(kind, GuardParentKind::App);
            assert_eq!(debt.request, request);
            assert!(!debt.settled);
            let use_root = root.join("account/.pithos-worktree-admission-v1/registry/uses");
            let use_record: Value =
                serde_json::from_slice(&fs::read(use_root.join(r.mount_claim().unwrap())).unwrap())
                    .unwrap();
            assert_eq!(use_record["zero_host_binds"], true);
            assert_eq!(use_record["binds"], json!([]));
            if let Some((old_request, old_claim)) = &previous {
                assert_ne!(claim, old_claim);
                f.docker.stop_app(&mut f.resources, old_request).unwrap();
                assert!(!f.resources.guard_for_claim(claim).unwrap().1.settled);
            }
            assert!(f.docker.app_status(&f.resources, request).unwrap().running);
            assert!(start_fixture_app(&mut f, &network, "blocked-app").is_err());
            assert!(
                !f.resources
                    .resources()
                    .iter()
                    .any(|row| row.request_id == "blocked-app")
            );
            assert!(root.join(format!("{marker}-started")).exists());
            f.docker.stop_app(&mut f.resources, request).unwrap();
            let closed = f
                .resources
                .resources()
                .iter()
                .find(|row| row.request_id == request)
                .unwrap();
            assert!(closed.removed && closed.local_reaped && closed.mount_settled);
            assert!(f.resources.guard_for_claim(claim).unwrap().1.settled);
            assert!(
                root.join(if marker == "app" {
                    "holder-eof"
                } else {
                    "second-app-holder-eof"
                })
                .exists()
            );
            assert!(root.join(format!("{marker}-stopped")).exists());
            assert!(
                root.join("container-c.json").exists(),
                "targeted stop must retain run network"
            );
            previous = Some((request.to_owned(), claim.to_owned()));
        }
        f.docker.reconcile_probes(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
        assert!(f.docker.guard_owners.is_empty());
        assert!(!root.join("container-c.json").exists());
    }
    #[test]
    fn targeted_app_cleanup_does_not_borrow_the_pi_mount_receipt_slot() {
        let (mut f, network) = active_app_fixture();
        start_fixture_app(&mut f, &network, "app-one").unwrap();
        // Independent fixture creation gives us a real retained Pi receipt.
        // This test pins owner-slot routing, not simultaneous Pi admission.
        let (mut pi, pi_row, pi_pending) = active_created_fixture();
        let pi_claim = pi_pending.claim().to_owned();
        f.docker.pi_mount_use = Some((pi_row.name.clone(), pi_pending));
        let root = f._dir.path();
        fs::write(root.join("stop-noeffect"), b"").unwrap();
        assert!(f.docker.stop_app(&mut f.resources, "app-one").is_err());
        let app_row = f
            .resources
            .resources()
            .iter()
            .find(|r| r.request_id == "app-one")
            .unwrap();
        let (app_name, app_pending) = f.docker.app_mount_use.as_ref().unwrap();
        assert_eq!(app_name, &app_row.name);
        assert_eq!(Some(app_pending.claim()), app_row.mount_claim());
        assert_eq!(f.docker.pi_mount_use.as_ref().unwrap().1.claim(), pi_claim);
        assert!(
            f.docker
                .app_status(&f.resources, "app-one")
                .unwrap()
                .running
        );
        let state_path = root.join("container-d.json");
        let mut closed: Value = serde_json::from_slice(&fs::read(&state_path).unwrap()).unwrap();
        closed["State"]["Status"] = json!("exited");
        closed["State"]["Running"] = json!(false);
        fs::write(state_path, serde_json::to_vec(&closed).unwrap()).unwrap();
        f.docker.stop_app(&mut f.resources, "app-one").unwrap();
        assert!(f.docker.app_mount_use.is_none());
        let (name, pending) = f.docker.pi_mount_use.take().unwrap();
        assert_eq!(name, pi_row.name);
        assert_eq!(pending.claim(), pi_claim);
        assert!(pending.matches_created_id(pi_row.observed_id.as_deref().unwrap()));
        pi.docker.pi_mount_use = Some((name, pending));
        pi.docker.reconcile_probes(&mut pi.resources).unwrap();
        assert!(pi.resources.is_settled());
        f.docker.reconcile_resources(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
    }
    #[test]
    fn active_app_status_and_logs_require_exact_current_receipt() {
        let (mut f, network) = active_app_fixture();
        start_fixture_app(&mut f, &network, "app-one").unwrap();
        assert!(
            f.docker
                .app_status(&f.resources, "app-one")
                .unwrap()
                .running
        );
        let logs = f.docker.app_logs(&f.resources, "app-one", 999).unwrap();
        assert_eq!(logs.text, "fixture output\nfixture stderr\n");
        assert!(!logs.truncated);
        let r = f
            .resources
            .resources()
            .iter()
            .find(|r| r.request_id == "app-one")
            .unwrap();
        let root = f._dir.path();
        let receipt = root
            .join("account/.pithos-worktree-admission-v1/registry/uses/receipts")
            .join(r.mount_claim().unwrap());
        let saved = fs::read(&receipt).unwrap();
        fs::remove_file(&receipt).unwrap();
        fs::remove_file(root.join("app-logs-read")).unwrap();
        assert!(
            f.docker.app_status(&f.resources, "app-one").is_err(),
            "app status must require current receipt"
        );
        assert!(f.docker.app_logs(&f.resources, "app-one", 999).is_err());
        assert!(!root.join("app-logs-read").exists());
        fs::write(&receipt, saved).unwrap();
        fs::set_permissions(&receipt, fs::Permissions::from_mode(0o600)).unwrap();
        f.docker.reconcile_resources(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
    }
    #[test]
    fn active_app_targeted_stop_after_deferred_start_keeps_cleanup_authority() {
        let (mut f, network) = active_app_fixture();
        let root = f._dir.path().to_owned();
        DEFER_CLIENT.with(|count| count.set(2));
        assert!(start_fixture_app(&mut f, &network, "app-one").is_err());
        assert!(f.docker.has_child());
        assert!(f.docker.stop_app(&mut f.resources, "app-one").is_err());
        assert!(
            !f.resources
                .resources()
                .iter()
                .find(|r| r.request_id == "app-one")
                .unwrap()
                .local_reaped
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while f.docker.has_child() && std::time::Instant::now() < deadline {
            f.docker.poll_child();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!f.docker.has_child());
        f.resources.fail_next_startup_closure();
        assert!(f.docker.stop_app(&mut f.resources, "app-one").is_err());
        assert!(f.resources.is_poisoned());
        assert!(!root.join("app-stopped").exists() && !root.join("holder-eof").exists());
        drop(f.resources);
        f.resources = ResourceManifest::open(&root.join("run"), "run-1").unwrap();
        f.docker.stop_app(&mut f.resources, "app-one").unwrap();
        assert!(root.join("app-stopped").exists() && root.join("holder-eof").exists());
        assert!(root.join("container-c.json").exists());
        f.docker.reconcile_resources(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
    }
    #[test]
    fn active_app_targeted_stop_reconciles_published_no_spawn_before_settlement() {
        let (mut f, network) = active_app_fixture();
        let root = f._dir.path().to_owned();
        f.resources.fail_next_no_spawn_directory_sync();
        let missing = root.join("no-such-directory");
        SPAWN.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |command| {
                command.current_dir(missing);
            }))
        });
        assert!(start_fixture_app(&mut f, &network, "app-one").is_err());
        assert!(f.resources.is_poisoned() && f.docker.pi_startup_evidence.is_some());
        assert!(!root.join("container-d.json").exists() && !root.join("app-started").exists());
        drop(f.resources);
        f.resources = ResourceManifest::open(&root.join("run"), "run-1").unwrap();
        let r = f
            .resources
            .resources()
            .iter()
            .find(|r| r.request_id == "app-one")
            .unwrap();
        assert!(r.removed && r.local_reaped && r.not_spawned && !r.mount_settled);
        f.docker.stop_app(&mut f.resources, "app-one").unwrap();
        assert!(
            f.docker.pi_startup_evidence.is_none(),
            "targeted stop must retire its published no-spawn evidence"
        );
        assert!(!root.join("container-d.json").exists() && !root.join("app-started").exists());
        assert!(root.join("holder-eof").exists() && root.join("container-c.json").exists());
        // Reopening the journal moves the network's Running entry to
        // Reconciling. That remains cleanup-only, even with the live adapter.
        assert!(start_fixture_app(&mut f, &network, "app-two").is_err());
        assert!(!root.join("container-5.json").exists());
        f.docker.reconcile_resources(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
        assert!(!root.join("container-c.json").exists());
    }
    #[test]
    fn stopping_old_app_does_not_consume_later_lifetime_local_closure() {
        let (mut f, network) = active_app_fixture();
        start_fixture_app(&mut f, &network, "app-one").unwrap();
        f.docker.stop_app(&mut f.resources, "app-one").unwrap();
        DEFER_CLIENT.with(|count| count.set(2));
        assert!(start_fixture_app(&mut f, &network, "app-two").is_err());
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while f.docker.has_child() && std::time::Instant::now() < deadline {
            f.docker.poll_child();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!f.docker.has_child());
        let flight = f.docker.claimed_probe_flight.as_ref().unwrap();
        assert_eq!(flight.evidence.resource.request_id, "app-two");
        assert!(flight.completed.is_some());
        f.docker.stop_app(&mut f.resources, "app-one").unwrap();
        assert!(
            f.docker
                .claimed_probe_flight
                .as_ref()
                .unwrap()
                .completed
                .is_some()
        );
        let r = f
            .resources
            .resources()
            .iter()
            .find(|r| r.request_id == "app-two")
            .unwrap();
        assert!(!r.local_reaped && !r.removed);
        f.docker.stop_app(&mut f.resources, "app-two").unwrap();
        assert!(f.docker.claimed_probe_flight.is_none());
        f.docker.reconcile_resources(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
    }
    #[test]
    fn active_app_uncertain_stop_retains_exact_lifetime_until_observed_closed() {
        let (mut f, network) = active_app_fixture();
        let root = f._dir.path().to_owned();
        fs::write(root.join("stop-noeffect"), b"").unwrap();
        start_fixture_app(&mut f, &network, "app-one").unwrap();
        assert!(f.docker.stop_app(&mut f.resources, "app-one").is_err());
        let r = f
            .resources
            .resources()
            .iter()
            .find(|r| r.request_id == "app-one")
            .unwrap();
        assert!(r.browser_stop_open && !r.removed && !r.mount_settled && !r.indeterminate);
        let claim = r.guard_claim().unwrap().to_owned();
        let path = root.join("container-d.json");
        assert!(root.join("app-stopped").exists() && !root.join("holder-eof").exists());
        let before = fs::read(&path).unwrap();
        drop(f.resources);
        f.resources = ResourceManifest::open(&root.join("run"), "run-1").unwrap();
        fs::remove_file(root.join("app-stopped")).unwrap();
        assert!(f.docker.stop_app(&mut f.resources, "app-one").is_err());
        assert!(!root.join("app-stopped").exists(), "stop is not replayed");
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(!f.resources.guard_for_claim(&claim).unwrap().1.settled);
        let mut closed: Value = serde_json::from_slice(&before).unwrap();
        closed["State"]["Status"] = json!("exited");
        closed["State"]["Running"] = json!(false);
        fs::write(path, serde_json::to_vec(&closed).unwrap()).unwrap();
        f.docker.stop_app(&mut f.resources, "app-one").unwrap();
        assert!(!root.join("app-stopped").exists());
        assert!(root.join("holder-eof").exists() && root.join("container-c.json").exists());
        assert!(f.resources.guard_for_claim(&claim).unwrap().1.settled);
        f.docker.reconcile_resources(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
    }
    #[test]
    fn active_app_refuses_detached_predecessors_without_attached_pi() {
        let (mut f, network, result) = active_browser_fixture_on_network("ok");
        result.unwrap();
        fs::write(f._dir.path().join("app-image-only"), b"").unwrap();
        assert!(matches!(
            start_fixture_app(&mut f, &network, "app-one"),
            Err(ProbeError::Docker(PreflightError::ChildPending))
        ));
        assert!(!f.resources.has_unsettled_app_guard() && f.docker.guard_owners.len() == 1);
        f.docker.reconcile_resources(&mut f.resources).unwrap();
        let (mut f, network, mut files, result) = active_postgres_fixture_on_network("ok");
        result.unwrap();
        fs::write(f._dir.path().join("app-image-only"), b"").unwrap();
        assert!(matches!(
            start_fixture_app(&mut f, &network, "app-one"),
            Err(ProbeError::Docker(PreflightError::ChildPending))
        ));
        assert!(!f.resources.has_unsettled_app_guard() && f.docker.guard_owners.len() == 1);
        f.docker.reconcile_resources(&mut f.resources).unwrap();
        files.cleanup().unwrap();
    }
    #[test]
    fn active_app_pre_parent_publication_failure_reconciles_exact_never_dispatched_owner() {
        let (mut f, network) = active_app_fixture();
        let root = f._dir.path().to_owned();
        f.resources.fail_next_guard_debt();
        assert!(start_fixture_app(&mut f, &network, "app-one").is_err());
        assert!(f.resources.is_poisoned());
        assert_eq!(f.docker.guard_owners.len(), 1);
        let claim = f.docker.guard_owners.keys().next().unwrap().clone();
        assert!(!root.join("container-a.json").exists());
        drop(f.resources);
        f.resources = ResourceManifest::open(&root.join("run"), "run-1").unwrap();
        assert!(f.resources.guard_for_claim(&claim).is_none());
        assert!(start_fixture_app(&mut f, &network, "app-two").is_err());
        assert!(!root.join("container-a.json").exists());
        f.docker.reconcile_resources(&mut f.resources).unwrap();
        assert!(f.resources.is_settled() && f.docker.guard_owners.is_empty());
        let (kind, debt) = f.resources.guard_for_claim(&claim).unwrap();
        assert_eq!(kind, GuardParentKind::App);
        assert_eq!(debt.request, "app-one");
        assert!(debt.settled);
        assert!(!root.join("container-d.json").exists() && !root.join("container-c.json").exists());
    }
    #[test]
    fn active_app_failed_start_preserves_exact_cleanup_debt() {
        for mode in [
            "bad-image-volumes",
            "lost-start-response",
            "lost-browser-id",
            "unhealthy-browser",
            "defer-create",
        ] {
            let (mut f, network) = active_app_fixture();
            let root = f._dir.path().to_owned();
            fs::write(root.join(mode), b"").unwrap();
            if mode == "defer-create" {
                DEFER_CLIENT.with(|count| count.set(1));
            }
            assert!(
                start_fixture_app(&mut f, &network, "app-one").is_err(),
                "{mode}"
            );
            if mode == "bad-image-volumes" {
                assert!(
                    f.resources.unsettled_app_guard().is_none() && f.docker.guard_owners.is_empty()
                );
                assert!(!root.join("container-a.json").exists());
            }
            if mode == "defer-create" {
                assert!(f.docker.has_child());
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while f.docker.has_child() && std::time::Instant::now() < deadline {
                    f.docker.poll_child();
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert!(!f.docker.has_child());
            }
            if mode == "lost-browser-id" {
                assert!(f.docker.reconcile_resources(&mut f.resources).is_err());
                assert!(
                    f.resources.has_unsettled_app_guard() && root.join("container-c.json").exists()
                );
                assert!(!root.join("app-started").exists() && !root.join("holder-eof").exists());
                continue;
            }
            f.docker.reconcile_resources(&mut f.resources).unwrap();
            assert!(f.resources.is_settled(), "{mode}");
            assert!(!root.join("container-c.json").exists());
            if mode == "defer-create" {
                assert!(!root.join("app-started").exists());
            }
            if mode == "lost-start-response" || mode == "unhealthy-browser" {
                assert!(root.join("app-started").exists() && root.join("app-stopped").exists());
            }
        }
    }
    #[test]
    fn failed_borrowed_guard_engine_observation_invalidates_preceding_postgres_proof() {
        let (mut f, network, mut files, result) =
            active_postgres_fixture_on_network("combined-services");
        result.unwrap();
        start_fixture_browser(&mut f, &network, "ok").unwrap();
        let root = f._dir.path();
        let row = f
            .resources
            .resources()
            .iter()
            .find(|r| r.request_id == "browser")
            .unwrap()
            .clone();
        let net = f
            .docker
            .confirm_owned_run_network(&f.resources, &network)
            .unwrap();
        let marker = root.join("daemon-observation-failure");
        fs::write(&marker, b"").unwrap();
        assert!(f.docker.verify_active_pi_guard(&f.resources, &row).is_err());
        fs::remove_file(marker).unwrap();
        assert!(
            f.docker
                .confirm_live_siblings(&f.resources, GuardParentKind::Browser, Some(&net))
                .is_err(),
            "failed shared engine observation must invalidate preceding PG proof"
        );
        f.docker.reconcile_resources(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
        files.cleanup().unwrap();
    }
    #[test]
    fn combined_pre_parent_publication_failure_retries_only_after_predecessors_settle() {
        for parent in [GuardParentKind::Browser, GuardParentKind::Pi] {
            let (mut f, network, mut files, result) =
                active_postgres_fixture_on_network("combined-services");
            result.unwrap();
            let (mut f, mut credential) = if parent == GuardParentKind::Browser {
                f.resources.fail_next_guard_debt();
                assert!(start_fixture_browser(&mut f, &network, "ok").is_err());
                (f, None)
            } else {
                start_fixture_browser(&mut f, &network, "ok").unwrap();
                let shutdown = Shutdown::new();
                shutdown.request(crate::lifecycle::ShutdownReason::Requested);
                let (f, credential, child, result) =
                    start_pair_pi(f, &network, shutdown, true, false, None);
                assert!(result.is_err() && !child.is_in_flight());
                (f, Some(credential))
            };
            let root = f._dir.path();
            assert!(f.resources.is_poisoned());
            assert!(f.resources.guard(parent).is_none());
            assert_eq!(
                f.docker.guard_owners.len(),
                if parent == GuardParentKind::Browser {
                    2
                } else {
                    3
                }
            );
            assert!(
                !root.join("holder-eof").exists()
                    && !root.join("browser-holder-eof").exists()
                    && !root.join("pi-holder-eof").exists()
            );
            assert!(
                !root
                    .join(if parent == GuardParentKind::Browser {
                        "container-e.json"
                    } else {
                        "container-6.json"
                    })
                    .exists()
            );
            drop(f.resources);
            f.resources = ResourceManifest::open(&root.join("run"), "run-1").unwrap();
            assert!(f.resources.guard(parent).is_none());
            f.docker.reconcile_resources(&mut f.resources).unwrap();
            assert!(f.resources.is_settled() && f.docker.guard_owners.is_empty());
            assert!(f.resources.guard(parent).unwrap().settled);
            assert!(root.join("holder-eof").exists());
            assert_eq!(
                root.join("browser-holder-eof").exists(),
                parent == GuardParentKind::Pi
            );
            assert!(files.env_path().exists());
            files.cleanup().unwrap();
            if let Some(credential) = credential.as_mut() {
                credential.cleanup().unwrap();
            }
        }
    }
    #[test]
    fn combined_uncertain_browser_stop_keeps_postgres_and_both_guards_until_observed_closure() {
        let (mut f, network, mut files, result) =
            active_postgres_fixture_on_network("combined-services");
        result.unwrap();
        start_fixture_browser(&mut f, &network, "ok").unwrap();
        let root = f._dir.path();
        let marker = root.join("stop-noeffect");
        fs::write(&marker, b"").unwrap();
        assert!(f.docker.reconcile_resources(&mut f.resources).is_err());
        assert!(root.join("browser-stopped").exists() && !root.join("postgres-stopped").exists());
        assert!(!root.join("holder-eof").exists() && !root.join("browser-holder-eof").exists());
        assert!(files.env_path().exists());
        let row = f
            .resources
            .resources()
            .iter()
            .find(|r| r.request_id == "browser")
            .unwrap();
        assert!(row.browser_stop_open && !row.removed && !row.mount_settled);
        drop(f.resources);
        f.resources = ResourceManifest::open(&root.join("run"), "run-1").unwrap();
        assert!(f.docker.reconcile_resources(&mut f.resources).is_err());
        fs::remove_file(marker).unwrap();
        let path = root.join("container-5.json");
        let mut value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        value["State"]["Running"] = json!(false);
        value["State"]["Status"] = json!("exited");
        fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
        f.docker.reconcile_resources(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
        assert!(
            root.join("holder-eof").exists()
                && root.join("browser-holder-eof").exists()
                && root.join("postgres-stopped").exists()
        );
        files.cleanup().unwrap();
    }
    #[test]
    fn browser_admission_rechecks_live_postgres_at_each_detached_boundary() {
        for phase in [
            "before-guard",
            "before-parent",
            "before-barrier",
            "after-barrier",
            "after-start",
            "before-promotion",
        ] {
            let (mut f, network, mut files, result) =
                active_postgres_fixture_on_network("combined-services");
            result.unwrap();
            let root = f._dir.path().to_owned();
            let marker = root.join(format!("pg-observation-{phase}"));
            fs::write(&marker, b"").unwrap();
            let result = start_fixture_browser(&mut f, &network, "ok");
            assert!(result.is_err(), "{phase}");
            assert!(f.docker.browser_live.is_none());
            assert_eq!(
                f.resources.browser_guard().is_some(),
                phase != "before-guard"
            );
            let row = f
                .resources
                .resources()
                .iter()
                .find(|r| r.request_id == "browser");
            assert_eq!(
                row.is_some(),
                matches!(
                    phase,
                    "before-barrier" | "after-barrier" | "after-start" | "before-promotion"
                )
            );
            if let Some(row) = row {
                assert_eq!(row.observed_id.as_deref(), Some("5".repeat(64).as_str()));
                assert!(row.local_reaped && !row.removed);
            }
            assert_eq!(
                root.join("browser-started").exists(),
                matches!(phase, "after-start" | "before-promotion")
            );
            assert_eq!(
                root.join("browser-healthy-observed").exists(),
                phase == "before-promotion"
            );
            assert!(!root.join("holder-eof").exists() && !root.join("browser-holder-eof").exists());
            fs::remove_file(marker).unwrap();
            let net = f
                .docker
                .confirm_owned_run_network(&f.resources, &network)
                .unwrap();
            assert!(
                f.docker
                    .confirm_live_siblings(&f.resources, GuardParentKind::Browser, Some(&net))
                    .is_err(),
                "{phase}: must not revive sibling proof"
            );
            f.docker.reconcile_resources(&mut f.resources).unwrap();
            assert!(f.resources.is_settled());
            assert!(root.join("holder-eof").exists());
            assert_eq!(
                root.join("browser-holder-eof").exists(),
                phase != "before-guard"
            );
            assert!(files.env_path().exists());
            files.cleanup().unwrap();
        }
    }
    #[test]
    fn combined_pi_admission_rechecks_each_sibling_before_parent_and_attach_barriers() {
        for (kind, phase) in [
            ("postgres", "parent"),
            ("browser", "before-attach"),
            ("postgres", "after-attach-barrier"),
        ] {
            let (mut f, network, mut files, started) =
                active_postgres_fixture_on_network("combined-services");
            started.unwrap();
            start_fixture_browser(&mut f, &network, "ok").unwrap();
            let net = f
                .docker
                .confirm_owned_run_network(&f.resources, &network)
                .unwrap();
            let marker = f._dir.path().join(format!("pi-observation-{kind}-{phase}"));
            fs::write(&marker, b"").unwrap();
            let shutdown = Shutdown::new();
            shutdown.request(crate::lifecycle::ShutdownReason::Requested);
            let (mut f, mut credential, child, result) =
                start_pair_pi(f, &network, shutdown, false, false, None);
            assert!(result.is_err() && !child.is_in_flight());
            let root = f._dir.path();
            assert!(f.resources.pi_guard().is_some());
            let row = f
                .resources
                .resources()
                .iter()
                .find(|r| r.request_id == "runtime-pi-v1");
            assert_eq!(row.is_some(), phase != "parent");
            if let Some(row) = row {
                assert!(
                    row.local_reaped
                        && !row.removed
                        && row.observed_id.as_deref() == Some("8".repeat(64).as_str())
                );
            }
            assert!(
                !root.join("pi-started").exists()
                    && !root.join("holder-eof").exists()
                    && !root.join("browser-holder-eof").exists()
                    && !root.join("pi-holder-eof").exists()
            );
            fs::remove_file(marker).unwrap();
            assert!(
                f.docker
                    .confirm_live_siblings(&f.resources, GuardParentKind::Pi, Some(&net))
                    .is_err(),
                "{kind} {phase}: failure must be sticky"
            );
            f.docker.reconcile_resources(&mut f.resources).unwrap();
            assert!(f.resources.is_settled());
            assert!(
                root.join("holder-eof").exists()
                    && root.join("browser-holder-eof").exists()
                    && root.join("pi-holder-eof").exists()
            );
            files.cleanup().unwrap();
            credential.cleanup().unwrap();
        }
    }
    #[test]
    fn active_managed_three_services_settle_exact_owners_and_network_in_one_attempt() {
        let (mut f, network, mut files, started) =
            active_postgres_fixture_on_network("combined-services");
        started.unwrap();
        start_fixture_browser(&mut f, &network, "ok").unwrap();
        let shutdown = Shutdown::new();
        shutdown.request(crate::lifecycle::ShutdownReason::Requested);
        let (mut f, mut credential, child, result) =
            start_pair_pi(f, &network, shutdown, false, false, None);
        assert!(result.is_err() && !child.is_in_flight());
        let root = f._dir.path();
        assert!(root.join("container-8.json").exists(), "{result:?}");
        assert_eq!(f.docker.guard_owners.len(), 3);
        let calls = root.join("fixture-calls");
        let before = fs::read_to_string(&calls).unwrap().lines().count();
        let outcome = f.docker.reconcile_resources(&mut f.resources);
        let used = fs::read_to_string(&calls).unwrap().lines().count() - before;
        assert!(
            outcome.is_ok(),
            "{outcome:?}, reconciliation CLI calls: {used}"
        );
        assert!(used <= 192, "one bounded reconciliation: {used} CLI calls");
        eprintln!("three-service reconciliation: {used} CLI calls");
        assert!(f.resources.is_settled() && f.docker.guard_owners.is_empty());
        for id in ['a', 'b', 'c', 'd', 'e', '4', '5', '6', '7', '8'] {
            assert!(!root.join(format!("container-{id}.json")).exists(), "{id}");
        }
        assert!(
            root.join("holder-eof").exists()
                && root.join("browser-holder-eof").exists()
                && root.join("pi-holder-eof").exists()
        );
        assert!(files.env_path().exists());
        files.cleanup().unwrap();
        credential.cleanup().unwrap();
    }
    #[test]
    fn local_app_stage_copies_snapshot_without_dispatching_a_client() {
        use crate::worktree_trust::{
            admission::{AdmissionTxn, EngineOrigin},
            mounts::HostBind,
        };
        let mut f = fixture_with_script(
            Shutdown::new(),
            r#"open(os.path.join(os.path.dirname(sys.argv[0]),'build-client-called'),'a').close()"#,
        );
        let root = f._dir.path();
        let account = root.join("account");
        let workspace = root.join("workspace");
        let stages = root.join("stage");
        for path in [&account, &workspace, &stages] {
            fs::create_dir(path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let config = root.join("config/config.json");
        fs::write(&config, b"{}").unwrap();
        fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
        let alias = root.join("aliases");
        fs::create_dir(&alias).unwrap();
        for name in ["docker", "socket", "config"] {
            std::os::unix::fs::symlink(root.join(name), alias.join(name)).unwrap();
        }
        f.docker = ManagedDocker::new(
            &alias.join("docker"),
            &format!("unix://{}", alias.join("socket").display()),
            &alias.join("config"),
            Shutdown::new(),
        )
        .unwrap();
        fs::write(
            workspace.join("Dockerfile"),
            b"FROM scratch\nCOPY input /input\n",
        )
        .unwrap();
        fs::write(workspace.join("input"), b"fixture contents").unwrap();
        fs::write(workspace.join(".dockerignore"), b"ignored\n").unwrap();
        f.docker.transition =
            crate::worktree_trust::transition::TransitionGate::active_fixture(&account).unwrap();
        let calls = root.join("build-client-called");
        if calls.exists() {
            fs::remove_file(&calls).unwrap();
        }
        let before_account = account.clone();
        let before_alias = alias.clone();
        let before_config = root.join("config");
        super::super::image_build::before_fixture_stage_copy(move || {
            let gate = crate::worktree_trust::transition::TransitionGate::reopen_active_fixture(
                &before_account,
            )
            .unwrap();
            let origin = EngineOrigin::new([9; 32], "fixture-other".into()).unwrap();
            for path in [&before_alias, &before_config] {
                assert!(
                    AdmissionTxn::open_active(&gate)
                        .unwrap()
                        .reserve_helper(&[HostBind::same_path(path)], origin.clone())
                        .is_err()
                );
            }
        });
        let before_stages = stages.clone();
        let before_uses = account.join(".pithos-worktree-admission-v1/registry/uses");
        crate::worktree_trust::admission::before_fixture_stage_mkdir(move || {
            assert!(fs::read_dir(before_stages).unwrap().next().is_none());
            let markers: Vec<_> = fs::read_dir(&before_uses)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| path.is_file())
                .collect();
            assert_eq!(markers.len(), 1);
            let marker = &markers[0];
            let record: serde_json::Value =
                serde_json::from_slice(&fs::read(marker).unwrap()).unwrap();
            assert_eq!(record["kind"], "app-stage-v1");
            assert_eq!(
                fs::read(
                    before_uses
                        .join("receipts")
                        .join(marker.file_name().unwrap())
                )
                .unwrap(),
                b"app-stage-open-v1\n"
            );
        });
        let mut owner = super::super::image_build::stage_active_app_only(
            &mut f.docker,
            crate::docker::AppBuild {
                workspace: &workspace,
                run_id: "run-1",
                app: "api",
                dockerfile: "Dockerfile",
                context: ".",
            },
            &stages,
        )
        .expect("active local-only stage");
        let child = stages.join(format!("pithos-image-{}", owner.claim()));
        assert_eq!(
            fs::read(child.join("context/input")).unwrap(),
            b"fixture contents"
        );
        assert_eq!(
            fs::read(child.join("context/Dockerfile")).unwrap(),
            b"FROM scratch\nCOPY input /input\n"
        );
        assert_eq!(
            fs::read(child.join("context/.dockerignore")).unwrap(),
            b"ignored\n"
        );
        assert_eq!(fs::read(child.join("config/config.json")).unwrap(), b"{}");
        for path in [
            &child,
            &child.join("context"),
            &child.join("config"),
            &child.join("buildx"),
        ] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o7777,
                0o700
            );
        }
        let uses = account.join(".pithos-worktree-admission-v1/registry/uses");
        let marker = uses.join(owner.claim());
        let receipt = uses.join("receipts").join(owner.claim());
        let record: serde_json::Value =
            serde_json::from_slice(&fs::read(&marker).unwrap()).unwrap();
        assert_eq!(
            record["stage_root"]["named"]["path"],
            stages.to_str().unwrap()
        );
        let saved: BTreeSet<_> = record["controls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|control| control["named"]["path"].as_str().unwrap())
            .collect();
        for path in [
            root.join("docker"),
            root.join("socket"),
            root.join("config"),
            config.clone(),
            alias.join("docker"),
            alias.join("socket"),
            alias.join("config"),
            alias.join("config/config.json"),
            std::env::current_exe().unwrap(),
        ] {
            assert!(
                saved.contains(path.to_str().unwrap()),
                "missing control {}",
                path.display()
            );
        }
        assert_eq!(fs::read(&receipt).unwrap(), b"app-stage-open-v1\n");
        let txn = || AdmissionTxn::open_active(&f.docker.transition).unwrap();
        let origin = EngineOrigin::new([8; 32], "fixture-other".into()).unwrap();
        assert!(
            txn()
                .reserve_helper(&[HostBind::same_path(&stages)], origin.clone())
                .is_err()
        );
        assert!(
            txn()
                .reserve_helper(&[HostBind::same_path(&workspace)], origin.clone())
                .is_ok()
        );
        assert!(!calls.exists() && !f.docker.has_child());
        owner.finish_staging().unwrap();
        assert!(fs::read_dir(&stages).unwrap().next().is_none());
        assert!(!marker.exists() && !receipt.exists());
        assert!(
            txn()
                .reserve_helper(&[HostBind::same_path(&stages)], origin)
                .is_ok()
        );
        assert_eq!(fs::read(config).unwrap(), b"{}");
        assert!(!calls.exists());
    }

    #[test]
    fn local_app_stage_cancel_and_snapshot_errors_close_only_local_attempt() {
        for mode in [
            "already-cancelled",
            "reserved-cancelled",
            "opened-cancelled",
            "invalid-recipe",
            "selection-changed",
        ] {
            let shutdown = Shutdown::new();
            let mut f = fixture_with_script(
                shutdown.clone(),
                r#"open(os.path.join(os.path.dirname(sys.argv[0]),'build-client-called'),'a').close()"#,
            );
            let root = f._dir.path();
            let account = root.join("account");
            let workspace = root.join("workspace");
            let stages = root.join("stage");
            for path in [&account, &workspace, &stages] {
                fs::create_dir(path).unwrap();
                fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
            }
            fs::write(workspace.join("Dockerfile"), b"FROM scratch\n").unwrap();
            fs::write(workspace.join("input"), b"fixture input").unwrap();
            f.docker.transition =
                crate::worktree_trust::transition::TransitionGate::active_fixture(&account)
                    .unwrap();
            let calls = root.join("build-client-called");
            if calls.exists() {
                fs::remove_file(&calls).unwrap();
            }
            let signal = crate::lifecycle::ShutdownReason::Requested;
            let uses = account.join(".pithos-worktree-admission-v1/registry/uses");
            match mode {
                "already-cancelled" => shutdown.request(signal),
                "reserved-cancelled" => {
                    let uses = uses.clone();
                    let shutdown = shutdown.clone();
                    super::super::image_build::before_fixture_stage_copy(move || {
                        let markers: Vec<_> = fs::read_dir(&uses)
                            .unwrap()
                            .map(|entry| entry.unwrap().path())
                            .filter(|path| path.is_file())
                            .collect();
                        assert_eq!(markers.len(), 1);
                        assert_eq!(
                            fs::read(uses.join("receipts").join(markers[0].file_name().unwrap()))
                                .unwrap(),
                            b"app-stage-prepared-v1\n"
                        );
                        shutdown.request(signal);
                    });
                }
                "opened-cancelled" => {
                    let shutdown = shutdown.clone();
                    crate::worktree_trust::admission::before_fixture_stage_mkdir(move || {
                        shutdown.request(signal)
                    });
                }
                "selection-changed" => {
                    let config = root.join("config/config.json");
                    fs::write(&config, b"{}").unwrap();
                    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
                }
                _ => {}
            }
            let result = super::super::image_build::stage_active_app_only(
                &mut f.docker,
                crate::docker::AppBuild {
                    workspace: &workspace,
                    run_id: "run-1",
                    app: "api",
                    dockerfile: if mode == "invalid-recipe" {
                        "absent"
                    } else {
                        "Dockerfile"
                    },
                    context: ".",
                },
                &stages,
            );
            let expected = match mode {
                "invalid-recipe" => PreflightError::InvalidInput,
                "selection-changed" => PreflightError::Changed,
                _ => PreflightError::Unavailable,
            };
            assert!(
                matches!(result, Err(failure) if failure.error == expected && failure.retained.is_none()),
                "{mode}"
            );
            assert!(!calls.exists() && !f.docker.has_child());
            assert!(fs::read_dir(&stages).unwrap().next().is_none());
            if mode == "already-cancelled" {
                assert!(!uses.exists());
            } else {
                assert_eq!(fs::read_dir(&uses).unwrap().count(), 1);
                assert!(
                    fs::read_dir(uses.join("receipts"))
                        .unwrap()
                        .next()
                        .is_none()
                );
            }
        }
    }

    #[test]
    fn local_app_stage_contention_retains_same_owner_until_cleanup() {
        use crate::worktree_trust::{admission::AdmissionTxn, transition::TransitionGate};
        use std::{cell::RefCell, rc::Rc};
        for mode in ["reserved", "copied"] {
            let mut f = fixture_with_script(
                Shutdown::new(),
                r#"open(os.path.join(os.path.dirname(sys.argv[0]),'build-client-called'),'a').close()"#,
            );
            let root = f._dir.path();
            let account = root.join("account");
            let workspace = root.join("workspace");
            let stage = root.join("stage");
            for path in [&account, &workspace, &stage] {
                fs::create_dir(path).unwrap();
                fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
            }
            fs::write(workspace.join("Dockerfile"), b"FROM scratch\n").unwrap();
            fs::write(workspace.join("input"), b"fixture").unwrap();
            f.docker.transition = TransitionGate::active_fixture(&account).unwrap();
            let held = Rc::new(RefCell::new(None));
            let acquire = {
                let held = held.clone();
                let account = account.clone();
                move || {
                    let gate = TransitionGate::reopen_active_fixture(&account).unwrap();
                    *held.borrow_mut() = Some(AdmissionTxn::open_active(&gate).unwrap());
                }
            };
            if mode == "reserved" {
                super::super::image_build::before_fixture_stage_copy(acquire);
            } else {
                super::super::image_build::after_fixture_stage_copy(acquire);
            }
            let result = super::super::image_build::stage_active_app_only(
                &mut f.docker,
                crate::docker::AppBuild {
                    workspace: &workspace,
                    run_id: "run-1",
                    app: "api",
                    dockerfile: "Dockerfile",
                    context: ".",
                },
                &stage,
            );
            let mut failure = match result {
                Err(failure) => failure,
                Ok(_) => panic!("busy reservation must refuse staging completion"),
            };
            assert_eq!(failure.error, PreflightError::WorktreeAdmission);
            let mut owner = failure
                .retained
                .take()
                .expect("the live cleanup owner survives temporary contention");
            let uses = account.join(".pithos-worktree-admission-v1/registry/uses");
            let marker = uses.join(owner.claim());
            let receipt = uses.join("receipts").join(owner.claim());
            assert!(marker.exists());
            let child = stage.join(format!("pithos-image-{}", owner.claim()));
            if mode == "reserved" {
                assert!(!child.exists());
                assert_eq!(fs::read(&receipt).unwrap(), b"app-stage-prepared-v1\n");
            } else {
                assert_eq!(fs::read(child.join("context/input")).unwrap(), b"fixture");
                assert_eq!(fs::read(&receipt).unwrap(), b"app-stage-open-v1\n");
            }
            drop(held.borrow_mut().take());
            assert_eq!(
                owner.finish_staging().unwrap(),
                crate::worktree_trust::admission::SettlementOutcome::Settled
            );
            assert!(!child.exists() && !marker.exists() && !receipt.exists());
            assert!(!root.join("build-client-called").exists() && !f.docker.has_child());
        }
    }

    #[test]
    fn local_app_stage_actual_fixture_client_keeps_stage_until_reap_and_cleanup() {
        use crate::worktree_trust::{
            admission::{AdmissionTxn, EngineOrigin},
            mounts::HostBind,
            transition::TransitionGate,
        };
        let mut f = fixture_with_script(
            Shutdown::new(),
            r#"
import pathlib, time
root=pathlib.Path(sys.argv[0]).parent
with (root/'client-calls').open('a') as stream: stream.write(args[0]+'\n')
assert args[0]=='build'
context=pathlib.Path(args[-1]); stage=context.parent; claim=stage.name.removeprefix('pithos-image-')
uses=root/'account/.pithos-worktree-admission-v1/registry/uses'
assert (uses/'receipts'/claim).read_bytes()==b'app-stage-client-open-v1\n'
assert (uses/claim).is_file()
assert pathlib.Path.cwd()==stage/'config'
assert sys.argv[4]==str(stage/'config')
assert os.environ['BUILDX_CONFIG']==str(stage/'buildx')
assert pathlib.Path(args[args.index('-f')+1])==stage/'recipe/Dockerfile'
assert (stage/'recipe/Dockerfile').read_bytes()==b'FROM scratch\n'
assert (stage/'recipe/Dockerfile.dockerignore').read_bytes()==b'ignored\n'
assert (context/'input').read_bytes()==b'fixture payload'
assert args[args.index('--iidfile')+1]==str(stage/'image.iid')
(root/'client-ready').touch()
deadline=time.monotonic()+8
while not (root/'release-client').exists():
    assert time.monotonic()<deadline
    time.sleep(.02)
assert (context/'input').read_bytes()==b'fixture payload'
"#,
        );
        let root = f._dir.path();
        let account = root.join("account");
        let workspace = root.join("workspace");
        let stage = root.join("stage");
        for path in [&account, &workspace, &stage] {
            fs::create_dir(path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::create_dir(workspace.join("src")).unwrap();
        fs::create_dir(workspace.join("recipes")).unwrap();
        fs::write(workspace.join("recipes/Dockerfile"), b"FROM scratch\n").unwrap();
        fs::write(
            workspace.join("recipes/Dockerfile.dockerignore"),
            b"ignored\n",
        )
        .unwrap();
        fs::write(workspace.join("src/input"), b"fixture payload").unwrap();
        f.docker.transition = TransitionGate::active_fixture(&account).unwrap();
        let input = || crate::docker::AppBuild {
            workspace: &workspace,
            run_id: "run-1",
            app: "api",
            dockerfile: "recipes/Dockerfile",
            context: "src",
        };
        f.docker
            .start_fixture_app_build(input(), &stage)
            .expect("start one actual local finite fixture client");
        let claim = f.docker.fixture_build_claim().unwrap().to_owned();
        let child = stage.join(format!("pithos-image-{claim}"));
        let uses = account.join(".pithos-worktree-admission-v1/registry/uses");
        let receipt = uses.join("receipts").join(&claim);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while !root.join("client-ready").exists() {
            assert!(std::time::Instant::now() < deadline && f.docker.has_child());
            f.docker.poll_child();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(fs::read(&receipt).unwrap(), b"app-stage-client-open-v1\n");
        assert!(f.docker.settle_fixture_app_build().is_err());
        assert!(f.docker.start_fixture_app_build(input(), &stage).is_err());
        let origin = EngineOrigin::new([8; 32], "fixture-other".into()).unwrap();
        assert!(
            AdmissionTxn::open_active(&f.docker.transition)
                .unwrap()
                .reserve_helper(&[HostBind::same_path(&stage)], origin.clone())
                .is_err()
        );
        let disjoint = AdmissionTxn::open_active(&f.docker.transition)
            .unwrap()
            .reserve_helper(&[HostBind::same_path(&workspace)], origin)
            .unwrap()
            .retain_for_cleanup();
        let disjoint_claim = disjoint.claim().to_owned();
        let disjoint_marker = uses.join(&disjoint_claim);
        let before = fs::read(&disjoint_marker).unwrap();
        fs::write(root.join("release-client"), b"").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while f.docker.has_child() {
            assert!(std::time::Instant::now() < deadline);
            f.docker.poll_child();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let report = f
            .docker
            .fixture_build_report()
            .expect("retain actual terminal report after local reap");
        assert!(
            matches!(report.outcome, crate::lifecycle::Outcome::Exited(status) if status.success())
        );
        assert!(report.stdout.is_complete() && report.stderr.is_complete());
        assert!(child.is_dir() && uses.join(&claim).is_file());
        assert!(
            matches!(
                f.docker.ensure_postgres_image("16.2", &workspace, &stage),
                Err(PreflightError::ChildPending)
            ),
            "the retained fixture owns the build lane until settlement"
        );
        assert!(matches!(
            f.docker
                .ensure_browser_image(HostIdentity::effective().unwrap(), &workspace, &stage),
            Err(PreflightError::ChildPending)
        ));
        let yaml = crate::config::load(b"toolchains: {}\n").unwrap();
        assert!(matches!(
            f.docker.ensure_identity_image(
                &yaml,
                b"toolchains: {}\n",
                HostIdentity::effective().unwrap(),
                &workspace,
                &stage
            ),
            Err(PreflightError::ChildPending)
        ));
        assert!(
            matches!(super::super::image_build::stage_active_app_only(&mut f.docker, input(), &stage), Err(failure) if failure.error == PreflightError::ChildPending)
        );
        assert_eq!(
            f.docker.start_fixture_app_build(input(), &stage),
            Err(PreflightError::ChildPending)
        );
        assert_eq!(f.docker.fixture_build_claim(), Some(claim.as_str()));
        assert!(
            matches!(f.docker.fixture_build_report().unwrap().outcome, crate::lifecycle::Outcome::Exited(status) if status.success())
        );
        let busy = AdmissionTxn::open_active(&f.docker.transition).unwrap();
        assert!(f.docker.settle_fixture_app_build().is_err());
        assert_eq!(f.docker.fixture_build_claim(), Some(claim.as_str()));
        assert!(child.is_dir());
        drop(busy);
        crate::worktree_trust::fail_next_publication_sync();
        assert!(f.docker.settle_fixture_app_build().is_err());
        assert!(!child.exists() && uses.join(&claim).exists());
        assert_eq!(fs::read(&receipt).unwrap(), b"app-stage-cleaned-v1\n");
        assert!(f.docker.fixture_build_report().is_some());
        assert_eq!(
            f.docker.settle_fixture_app_build().unwrap(),
            crate::worktree_trust::admission::SettlementOutcome::Settled
        );
        assert!(!child.exists() && !uses.join(&claim).exists() && !receipt.exists());
        assert!(f.docker.fixture_build_claim().is_none());
        assert_eq!(fs::read(disjoint_marker).unwrap(), before);
        assert_eq!(fs::read(root.join("client-calls")).unwrap(), b"build\n");
        drop(disjoint);
        AdmissionTxn::open_active(&f.docker.transition)
            .unwrap()
            .settle_prepared_claim(&disjoint_claim)
            .unwrap();
    }

    #[test]
    fn local_app_stage_fixture_client_predispatch_failure_keeps_exact_cleanup_owner() {
        use crate::worktree_trust::{admission::AdmissionTxn, transition::TransitionGate};
        use std::{cell::RefCell, rc::Rc};
        for mode in [
            "before-rename",
            "after-rename",
            "cancel",
            "selection",
            "stage-policy",
            "stage-contention",
            "contention",
            "no-exec",
        ] {
            let shutdown = Shutdown::new();
            let mut f = fixture_with_script(
                shutdown.clone(),
                r#"open(os.path.join(os.path.dirname(sys.argv[0]),'client-called'),'a').close()"#,
            );
            let root = f._dir.path();
            let account = root.join("account");
            let workspace = root.join("workspace");
            let stage = root.join("stage");
            for path in [&account, &workspace, &stage] {
                fs::create_dir(path).unwrap();
                fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
            }
            fs::write(workspace.join("Dockerfile"), b"FROM scratch\n").unwrap();
            if mode == "no-exec" {
                let exe = root.join("docker");
                fs::write(&exe, b"#!/no-pithos-fixture-interpreter\n").unwrap();
                f.docker = ManagedDocker::new(
                    &exe,
                    &format!("unix://{}", root.join("socket").display()),
                    &root.join("config"),
                    shutdown.clone(),
                )
                .unwrap();
            }
            f.docker.transition = TransitionGate::active_fixture(&account).unwrap();
            let held = Rc::new(RefCell::new(None));
            match mode {
                "before-rename" => super::super::image_build::after_fixture_stage_copy(
                    crate::worktree_trust::fail_next_replacement,
                ),
                "after-rename" => super::super::image_build::after_fixture_stage_copy(
                    crate::worktree_trust::fail_next_publication_sync,
                ),
                "cancel" => {
                    let shutdown = shutdown.clone();
                    super::super::image_build::after_fixture_client_barrier(move || {
                        shutdown.request(crate::lifecycle::ShutdownReason::Requested)
                    });
                }
                "selection" => {
                    let config = root.join("config/config.json");
                    super::super::image_build::after_fixture_client_barrier(move || {
                        fs::write(&config, b"{}").unwrap();
                        fs::set_permissions(config, fs::Permissions::from_mode(0o600)).unwrap();
                    });
                }
                "stage-policy" => {
                    let stage = stage.clone();
                    super::super::image_build::after_fixture_client_barrier(move || {
                        let child = fs::read_dir(stage).unwrap().next().unwrap().unwrap().path();
                        fs::set_permissions(child, fs::Permissions::from_mode(0o750)).unwrap();
                    });
                }
                "contention" | "stage-contention" => {
                    let held = held.clone();
                    let account = account.clone();
                    let hold_registry = move || {
                        let gate = TransitionGate::reopen_active_fixture(&account).unwrap();
                        *held.borrow_mut() = Some(AdmissionTxn::open_active(&gate).unwrap());
                    };
                    if mode == "stage-contention" {
                        super::super::image_build::after_fixture_stage_copy(hold_registry);
                    } else {
                        super::super::image_build::after_fixture_client_barrier(hold_registry);
                    }
                }
                _ => {}
            }
            let input = || crate::docker::AppBuild {
                workspace: &workspace,
                run_id: "run-1",
                app: "api",
                dockerfile: "Dockerfile",
                context: ".",
            };
            let expected = match mode {
                "cancel" | "no-exec" => PreflightError::Unavailable,
                "selection" => PreflightError::Changed,
                _ => PreflightError::WorktreeAdmission,
            };
            assert_eq!(
                f.docker.start_fixture_app_build(input(), &stage),
                Err(expected),
                "{mode}"
            );
            assert!(!f.docker.has_child() && !root.join("client-called").exists());
            assert!(f.docker.fixture_build_report().is_none());
            let claim = f.docker.fixture_build_claim().unwrap().to_owned();
            let child = stage.join(format!("pithos-image-{claim}"));
            let uses = account.join(".pithos-worktree-admission-v1/registry/uses");
            let receipt = uses.join("receipts").join(&claim);
            let expected_receipt: &[u8] = if matches!(mode, "before-rename" | "stage-contention") {
                b"app-stage-open-v1\n"
            } else {
                b"app-stage-client-open-v1\n"
            };
            assert_eq!(fs::read(&receipt).unwrap(), expected_receipt, "{mode}");
            assert!(child.is_dir());
            assert_eq!(
                f.docker.start_fixture_app_build(input(), &stage),
                Err(PreflightError::ChildPending)
            );
            assert!(matches!(
                f.docker.ensure_postgres_image("16.2", &workspace, &stage),
                Err(PreflightError::ChildPending)
            ));
            if matches!(mode, "contention" | "stage-contention" | "stage-policy") {
                assert!(f.docker.settle_fixture_app_build().is_err());
                assert_eq!(f.docker.fixture_build_claim(), Some(claim.as_str()));
                drop(held.borrow_mut().take());
                if mode == "stage-policy" {
                    fs::set_permissions(&child, fs::Permissions::from_mode(0o700)).unwrap();
                }
            }
            assert_eq!(
                f.docker.settle_fixture_app_build().unwrap(),
                crate::worktree_trust::admission::SettlementOutcome::Settled,
                "{mode}"
            );
            assert!(!child.exists() && !uses.join(claim).exists() && !receipt.exists());
            assert!(f.docker.fixture_build_claim().is_none());
            assert!(!root.join("client-called").exists());
        }
    }

    #[test]
    fn local_app_stage_fixture_client_failure_still_requires_actual_reap() {
        use crate::lifecycle::{Limits, Outcome, ShutdownReason, StopReason, Supervisor};
        use crate::worktree_trust::transition::TransitionGate;
        use std::time::{Duration, Instant};
        for mode in ["nonzero", "cancel", "timeout", "setup-fault", "wait-fault"] {
            let shutdown = Shutdown::new();
            let mut f = fixture_with_script(
                shutdown.clone(),
                r#"
import pathlib, time
root=pathlib.Path(sys.argv[0]).parent
assert args[0]=='build'
context=pathlib.Path(args[-1]); assert (context/'Dockerfile').is_file()
(root/'client-ready').touch()
deadline=time.monotonic()+8
while not (root/'release-client').exists():
    assert time.monotonic()<deadline
    time.sleep(.01)
assert (context/'Dockerfile').is_file()
sys.exit(17 if (root/'nonzero').exists() else 0)
"#,
            );
            let root = f._dir.path();
            let account = root.join("account");
            let workspace = root.join("workspace");
            let stage = root.join("stage");
            for path in [&account, &workspace, &stage] {
                fs::create_dir(path).unwrap();
                fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
            }
            fs::write(workspace.join("Dockerfile"), b"FROM scratch\n").unwrap();
            if mode == "nonzero" {
                fs::write(root.join("nonzero"), b"").unwrap();
            }
            f.docker.transition = TransitionGate::active_fixture(&account).unwrap();
            f.docker.build_supervisor = Supervisor::new(
                Limits {
                    runtime: if mode == "timeout" {
                        Duration::from_millis(500)
                    } else {
                        Duration::from_secs(5)
                    },
                    term_grace: Duration::from_millis(20),
                    reap_timeout: Duration::from_millis(100),
                    ..Limits::default()
                },
                shutdown.clone(),
            )
            .unwrap();
            if mode == "setup-fault" {
                super::super::image_build::fail_fixture_client_setup();
            }
            let input = || crate::docker::AppBuild {
                workspace: &workspace,
                run_id: "run-1",
                app: "api",
                dockerfile: "Dockerfile",
                context: ".",
            };
            let start = f.docker.start_fixture_app_build(input(), &stage);
            if mode == "setup-fault" {
                assert_eq!(start, Err(PreflightError::Unavailable));
            } else {
                start.unwrap();
            }
            let claim = f.docker.fixture_build_claim().unwrap().to_owned();
            let child = stage.join(format!("pithos-image-{claim}"));
            let uses = account.join(".pithos-worktree-admission-v1/registry/uses");
            let receipt = uses.join("receipts").join(&claim);
            assert!(f.docker.has_child() && f.docker.fixture_build_report().is_none());
            assert!(f.docker.settle_fixture_app_build().is_err());
            assert!(child.exists());
            if mode != "setup-fault" {
                let deadline = Instant::now() + Duration::from_secs(2);
                while !root.join("client-ready").exists() {
                    assert!(Instant::now() < deadline && f.docker.has_child(), "{mode}");
                    f.docker.poll_child();
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            match mode {
                "nonzero" => fs::write(root.join("release-client"), b"").unwrap(),
                "cancel" => shutdown.request(ShutdownReason::Requested),
                "wait-fault" => {
                    assert_eq!(
                        f.docker.fixture_build_wait_failure(),
                        super::super::PreflightChildState::Running
                    );
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while f.docker.poll_child() != super::super::PreflightChildState::Unresolved {
                        assert!(Instant::now() < deadline && f.docker.has_child());
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    assert!(f.docker.fixture_build_report().is_none());
                    assert!(f.docker.settle_fixture_app_build().is_err());
                    assert!(child.exists() && uses.join(&claim).exists());
                    assert_eq!(fs::read(&receipt).unwrap(), b"app-stage-client-open-v1\n");
                    fs::write(root.join("release-client"), b"").unwrap();
                }
                _ => {}
            }
            let deadline = Instant::now() + Duration::from_secs(3);
            while f.docker.has_child() {
                assert!(Instant::now() < deadline, "{mode}");
                f.docker.poll_child();
                std::thread::sleep(Duration::from_millis(5));
            }
            let report = f.docker.fixture_build_report().unwrap();
            match mode {
                "nonzero" => assert!(
                    matches!(report.outcome, Outcome::Exited(status) if status.code()==Some(17))
                ),
                "cancel" => assert!(matches!(
                    report.outcome,
                    Outcome::Stopped {
                        reason: StopReason::Shutdown(ShutdownReason::Requested),
                        ..
                    }
                )),
                "timeout" => assert!(matches!(
                    report.outcome,
                    Outcome::Stopped {
                        reason: StopReason::RuntimeDeadline,
                        ..
                    }
                )),
                "setup-fault" => assert!(matches!(
                    report.outcome,
                    Outcome::Stopped {
                        reason: StopReason::SetupFailure,
                        ..
                    }
                )),
                "wait-fault" => {
                    assert!(report.wait_error);
                    assert!(matches!(
                        report.outcome,
                        Outcome::Stopped {
                            reason: StopReason::IoFailure,
                            ..
                        }
                    ));
                }
                _ => unreachable!(),
            }
            assert!(child.is_dir() && uses.join(&claim).exists());
            assert_eq!(
                f.docker.settle_fixture_app_build().unwrap(),
                crate::worktree_trust::admission::SettlementOutcome::Settled
            );
            assert!(!child.exists() && !uses.join(claim).exists() && !receipt.exists());
        }
    }

    #[test]
    fn active_unqualified_app_build_refuses_before_staging_or_client_work() {
        let mut f = fixture_with_script(
            Shutdown::new(),
            r#"open(os.path.join(os.path.dirname(sys.argv[0]),'build-client-called'),'a').close()"#,
        );
        let root = f._dir.path();
        let account = root.join("account");
        let workspace = root.join("workspace");
        let stage = root.join("stage");
        for path in [&account, &workspace, &stage] {
            fs::create_dir(path).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::write(workspace.join("Dockerfile"), b"FROM scratch\n").unwrap();
        f.docker.transition =
            crate::worktree_trust::transition::TransitionGate::active_fixture(&account).unwrap();
        let calls = root.join("build-client-called");
        if calls.exists() {
            fs::remove_file(&calls).unwrap();
        }
        let result = f.docker.build_app(
            crate::docker::AppBuild {
                workspace: &workspace,
                run_id: "run-1",
                app: "api",
                dockerfile: "Dockerfile",
                context: ".",
            },
            &stage,
        );
        assert!(
            matches!(result, Err(PreflightError::WorktreeAdmission)),
            "{result:?}"
        );
        assert!(!calls.exists() && fs::read_dir(&stage).unwrap().next().is_none());
    }
    #[test]
    fn active_app_debt_without_exact_guard_owner_refuses_network_cleanup() {
        let mut f = fixture_with_script(
            Shutdown::new(),
            include_str!("../../../tests/fixtures/managed_active_browser.py"),
        );
        let root = f._dir.path();
        let account = root.join("account");
        fs::create_dir(&account).unwrap();
        f.docker.transition =
            crate::worktree_trust::transition::TransitionGate::active_fixture(&account).unwrap();
        let _network = f
            .docker
            .create_run_network(&mut f.resources, "network")
            .unwrap();
        f.docker.mount_origin().unwrap();
        let debt = PiGuardDebt {
            holder_claim: "e".repeat(64),
            request: "app-one".into(),
            name: format!("pithos-probe-{}", "e".repeat(32)),
            selection: f.docker.selection_digest(),
            daemon_id: f.docker.daemon_id.clone().unwrap(),
            settled: false,
        };
        f.resources
            .reserve_guard(GuardParentKind::App, debt, None)
            .unwrap();
        assert!(matches!(
            f.docker.reconcile_resources(&mut f.resources),
            Err(ProbeError::HostGuard(_))
        ));
        assert!(root.join("container-c.json").exists() && !f.resources.is_settled());
    }
    #[test]
    fn active_managed_postgres_then_browser_keep_independent_live_owners() {
        let (mut f, network, mut files, result) =
            active_postgres_fixture_on_network("combined-services");
        result.unwrap();
        start_fixture_browser(&mut f, &network, "ok").unwrap();
        let root = f._dir.path();
        let net = f
            .docker
            .confirm_owned_run_network(&f.resources, &network)
            .unwrap();
        let post = f
            .resources
            .guard(GuardParentKind::Postgres)
            .unwrap()
            .clone();
        let browser = f.resources.guard(GuardParentKind::Browser).unwrap().clone();
        assert_ne!(post.holder_claim, browser.holder_claim);
        assert_eq!(
            f.docker
                .confirm_live_siblings(&f.resources, GuardParentKind::Pi, Some(&net))
                .unwrap(),
            (Some(post), Some(browser))
        );
        assert_eq!(f.docker.guard_owners.len(), 2);
        assert!(root.join("container-d.json").exists() && root.join("container-5.json").exists());
        assert!(!root.join("holder-eof").exists() && !root.join("browser-holder-eof").exists());
        assert!(
            !fs::read_to_string(root.join("run/resources.json"))
                .unwrap()
                .contains(files.password())
        );
        f.docker.reconcile_resources(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
        assert!(root.join("holder-eof").exists() && root.join("browser-holder-eof").exists());
        files.cleanup().unwrap();
    }
    #[test]
    fn active_managed_postgres_uses_real_detached_client_and_exact_parent_claim() {
        let (mut f, mut files, result) = active_postgres_fixture("ok");
        assert_eq!(result.unwrap(), "pithos-postgres");
        let root = f._dir.path();
        let r = f
            .resources
            .resources()
            .iter()
            .find(|r| r.request_id == "postgres")
            .unwrap();
        assert!(
            r.local_reaped && !r.removed && r.mount_claim().is_some() && r.guard_claim().is_some()
        );
        let claim = r.mount_claim().unwrap();
        let marker: Value = serde_json::from_slice(
            &fs::read(
                root.join("account/.pithos-worktree-admission-v1/registry/uses")
                    .join(claim),
            )
            .unwrap(),
        )
        .unwrap();
        assert!(marker["zero_host_binds"] == true);
        assert!(root.join("postgres-started").exists() && !root.join("holder-eof").exists());
        assert!(
            !fs::read_to_string(root.join("run/resources.json"))
                .unwrap()
                .contains(files.password())
        );
        f.docker.reconcile_resources(&mut f.resources).unwrap();
        assert!(
            f.resources.is_settled()
                && root.join("postgres-stopped").exists()
                && root.join("holder-eof").exists()
        );
        assert!(files.env_path().exists());
        files.cleanup().unwrap();
    }
    #[test]
    fn active_managed_postgres_failed_start_retains_only_exact_cleanup_authority() {
        for mode in [
            "bad-image-volumes",
            "env-change-after-barrier",
            "mismatch-postgres-env",
            "postgres-created-after-start",
            "lost-start-response",
            "defer-create",
            "defer-start",
            "lost-browser-id",
            "bad-browser-inventory",
        ] {
            let (mut f, mut files, result) = active_postgres_fixture(mode);
            assert!(result.is_err(), "{mode}");
            let root = f._dir.path();
            assert!(!root.join("holder-eof").exists());
            if mode == "bad-image-volumes" {
                assert!(
                    f.resources
                        .guard(crate::broker::resources::GuardParentKind::Postgres)
                        .is_none()
                        && f.docker.guard_owners.is_empty()
                );
            }
            if mode == "env-change-after-barrier" {
                let r = f
                    .resources
                    .resources()
                    .iter()
                    .find(|r| r.request_id == "postgres")
                    .unwrap();
                assert!(r.not_spawned && r.local_reaped && r.removed && r.mount_settled);
                assert!(!root.join("container-d.json").exists());
            }
            if mode.starts_with("defer-") {
                assert!(f.docker.has_child());
                assert!(f.docker.reconcile_resources(&mut f.resources).is_err());
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while f.docker.has_child() && std::time::Instant::now() < deadline {
                    f.docker.poll_child();
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert!(!f.docker.has_child());
                f.resources.fail_next_startup_closure();
                assert!(f.docker.reconcile_resources(&mut f.resources).is_err());
                drop(f.resources);
                f.resources = ResourceManifest::open(&root.join("run"), "run-1").unwrap();
            }
            if matches!(mode, "lost-browser-id" | "bad-browser-inventory") {
                assert!(f.docker.reconcile_resources(&mut f.resources).is_err());
                assert!(
                    !root.join("postgres-started").exists() && !root.join("holder-eof").exists()
                );
                assert!(files.env_path().exists());
                continue;
            }
            f.docker.reconcile_resources(&mut f.resources).unwrap();
            assert!(f.resources.is_settled());
            assert_eq!(
                root.join("holder-eof").exists(),
                mode != "bad-image-volumes"
            );
            assert_eq!(
                root.join("postgres-started").exists(),
                matches!(
                    mode,
                    "postgres-created-after-start" | "lost-start-response" | "defer-start"
                )
            );
            assert_eq!(
                root.join("postgres-stopped").exists(),
                matches!(mode, "lost-start-response" | "defer-start")
            );
            assert!(files.env_path().exists());
            files.cleanup().unwrap();
        }
    }
    #[test]
    fn active_managed_postgres_settles_an_observed_oom_exit_before_guard_release() {
        let (mut f, mut files, result) = active_postgres_fixture("ok");
        result.unwrap();
        let root = f._dir.path();
        let path = root.join("container-d.json");
        let mut stopped: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        stopped["State"]["Status"] = json!("exited");
        stopped["State"]["Running"] = json!(false);
        stopped["State"]["OOMKilled"] = json!(true);
        stopped["State"]["ExitCode"] = json!(137);
        fs::write(path, serde_json::to_vec(&stopped).unwrap()).unwrap();
        f.docker.reconcile_resources(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
        assert!(!root.join("postgres-stopped").exists());
        assert!(root.join("removed-d").exists() && root.join("holder-eof").exists());
        assert!(files.env_path().exists());
        files.cleanup().unwrap();
    }
    #[test]
    fn active_managed_postgres_uncertain_stop_never_replays_and_retains_env() {
        let (mut f, mut files, result) = active_postgres_fixture("stop-noeffect");
        result.unwrap();
        let root = f._dir.path();
        assert!(f.docker.reconcile_resources(&mut f.resources).is_err());
        let r = f
            .resources
            .resources()
            .iter()
            .find(|r| r.request_id == "postgres")
            .unwrap();
        assert!(r.browser_stop_open && !r.removed && !r.mount_settled && files.env_path().exists());
        assert!(root.join("postgres-stopped").exists() && !root.join("holder-eof").exists());
        let path = root.join("container-d.json");
        let before = fs::read(&path).unwrap();
        drop(f.resources);
        f.resources = ResourceManifest::open(&root.join("run"), "run-1").unwrap();
        assert!(f.docker.reconcile_resources(&mut f.resources).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
        let mut closed: Value = serde_json::from_slice(&before).unwrap();
        closed["State"]["Status"] = json!("exited");
        closed["State"]["Running"] = json!(false);
        fs::write(path, serde_json::to_vec(&closed).unwrap()).unwrap();
        f.docker.reconcile_resources(&mut f.resources).unwrap();
        assert!(f.resources.is_settled() && root.join("holder-eof").exists());
        files.cleanup().unwrap();
    }
    #[test]
    fn active_managed_browser_uses_real_detached_client_and_exact_parent_claim() {
        let (mut f, result) = active_browser_fixture("ok");
        result.unwrap();
        let root = f._dir.path();
        assert!(root.join("browser-started").exists());
        let r = f
            .resources
            .resources()
            .iter()
            .find(|r| r.request_id == "browser")
            .unwrap();
        assert!(r.local_reaped && !r.removed && r.mount_claim().is_some());
        assert_eq!(r.observed_id.as_deref(), Some("d".repeat(64).as_str()));
        assert!(f.docker.poll_pi_guard_health());
        assert!(!root.join("holder-eof").exists());
        f.docker.reconcile_resources(&mut f.resources).unwrap();
        assert!(root.join("browser-stopped").exists() && root.join("holder-eof").exists());
        assert!(f.resources.is_settled());
    }
    #[test]
    fn live_browser_admission_requires_actual_healthy_detached_owner_and_is_sticky() {
        let (mut f, result) = active_browser_fixture("ok");
        result.unwrap();
        let id = "c".repeat(64);
        assert_eq!(
            f.docker
                .confirm_live_browser(&f.resources, Some(&id))
                .unwrap()
                .as_ref(),
            f.resources.browser_guard()
        );
        let state_path = f._dir.path().join("container-d.json");
        let good = fs::read(&state_path).unwrap();
        let mut bad: Value = serde_json::from_slice(&good).unwrap();
        bad["State"]["Health"]["Status"] = json!("unhealthy");
        fs::write(&state_path, serde_json::to_vec(&bad).unwrap()).unwrap();
        assert!(
            f.docker
                .confirm_live_browser(&f.resources, Some(&id))
                .is_err()
        );
        fs::write(&state_path, good).unwrap();
        assert!(
            f.docker
                .confirm_live_browser(&f.resources, Some(&id))
                .is_err(),
            "failed live proof cannot be regained by a later healthy observation"
        );
        f.docker.reconcile_resources(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
        let (mut f, result) = active_browser_fixture("lost-start-response");
        assert!(result.is_err());
        assert!(
            f.docker
                .confirm_live_browser(&f.resources, Some(&id))
                .is_err(),
            "a healthy service and closed start client are not positive detach success"
        );
        f.docker.reconcile_resources(&mut f.resources).unwrap();
        for missing in [false, true] {
            let (mut f, result) = active_browser_fixture("ok");
            result.unwrap();
            let claim = f
                .resources
                .resources()
                .iter()
                .find(|r| r.request_id == "browser")
                .unwrap()
                .mount_claim()
                .unwrap()
                .to_owned();
            let receipt = f
                ._dir
                .path()
                .join("account/.pithos-worktree-admission-v1/registry/uses/receipts")
                .join(claim);
            let good = fs::read(&receipt).unwrap();
            if missing {
                fs::remove_file(&receipt).unwrap();
            } else {
                fs::write(&receipt, "9".repeat(64)).unwrap();
            }
            assert!(
                f.docker
                    .confirm_live_browser(&f.resources, Some(&id))
                    .is_err(),
                "live Browser receipt must be freshly confirmed"
            );
            fs::write(&receipt, good).unwrap();
            fs::set_permissions(&receipt, fs::Permissions::from_mode(0o600)).unwrap();
            assert!(
                f.docker
                    .confirm_live_browser(&f.resources, Some(&id))
                    .is_err(),
                "restoring receipt cannot revive failed proof"
            );
            f.docker.reconcile_resources(&mut f.resources).unwrap();
        }
        let (mut f, result) = active_browser_fixture("ok");
        result.unwrap();
        let name = format!("pithos-probe-{}", "e".repeat(32));
        assert!(
            f.docker
                .start_active_pi_guard(
                    &mut f.resources,
                    "pi",
                    &name,
                    &["--network=bridge".into()],
                    Some(&"9".repeat(64)),
                    BTreeSet::new(),
                    None,
                )
                .is_err()
        );
        assert_eq!(f.docker.guard_owners.len(), 1);
        assert!(f.resources.pi_guard().is_none());
        assert!(
            f.docker
                .confirm_live_browser(&f.resources, Some(&id))
                .is_err()
        );
        f.docker.reconcile_resources(&mut f.resources).unwrap();
    }
    #[test]
    fn active_managed_browser_failed_start_never_replays_or_releases_guard_early() {
        for mode in [
            "unhealthy-browser",
            "lost-start-response",
            "lost-browser-id",
            "bad-browser-inventory",
            "defer-create",
            "defer-start",
        ] {
            let (mut f, result) = active_browser_fixture(mode);
            assert!(result.is_err(), "{mode}");
            let root = f._dir.path();
            assert!(!root.join("holder-eof").exists());
            if mode.starts_with("defer-") {
                assert!(f.docker.has_child());
                assert!(f.docker.reconcile_resources(&mut f.resources).is_err());
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while f.docker.has_child() && std::time::Instant::now() < deadline {
                    f.docker.poll_child();
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert!(!f.docker.has_child());
                f.resources.fail_next_startup_closure();
                assert!(f.docker.reconcile_resources(&mut f.resources).is_err());
                drop(f.resources);
                f.resources = ResourceManifest::open(&root.join("run"), "run-1").unwrap();
            }
            if matches!(mode, "lost-browser-id" | "bad-browser-inventory") {
                assert!(f.docker.reconcile_resources(&mut f.resources).is_err());
                assert!(
                    !root.join("browser-started").exists() && !root.join("holder-eof").exists()
                );
                assert!(!f.resources.browser_guard().unwrap().settled);
                continue;
            }
            f.docker.reconcile_resources(&mut f.resources).unwrap();
            assert!(f.resources.is_settled() && root.join("holder-eof").exists());
            assert_eq!(
                root.join("browser-started").exists(),
                mode != "defer-create"
            );
            assert_eq!(
                root.join("browser-stopped").exists(),
                mode != "defer-create"
            );
        }
    }
    #[test]
    fn active_managed_browser_uncertain_stop_is_observation_only() {
        let (mut f, result) = active_browser_fixture("stop-noeffect");
        result.unwrap();
        let root = f._dir.path();
        assert!(f.docker.reconcile_resources(&mut f.resources).is_err());
        assert!(root.join("browser-stopped").exists());
        let r = f
            .resources
            .resources()
            .iter()
            .find(|r| r.request_id == "browser")
            .unwrap();
        assert!(r.browser_stop_open && !r.removed && !r.mount_settled);
        assert!(!root.join("holder-eof").exists());
        let original_state = root.join("container-d.json");
        let before = fs::read(&original_state).unwrap();
        assert!(f.docker.reconcile_resources(&mut f.resources).is_err());
        drop(f.resources);
        f.resources = ResourceManifest::open(&root.join("run"), "run-1").unwrap();
        assert!(f.docker.reconcile_resources(&mut f.resources).is_err());
        assert_eq!(fs::read(&original_state).unwrap(), before);
        assert!(!root.join("holder-eof").exists());
        // Independent observation of the already issued stop completing.
        let mut closed: Value = serde_json::from_slice(&before).unwrap();
        closed["State"]["Status"] = json!("exited");
        closed["State"]["Running"] = json!(false);
        fs::write(&original_state, serde_json::to_vec(&closed).unwrap()).unwrap();
        f.docker.reconcile_resources(&mut f.resources).unwrap();
        assert!(f.resources.is_settled() && root.join("holder-eof").exists());
    }
    #[test]
    fn retained_browser_guard_refuses_changed_parent_association_before_link() {
        use crate::{
            broker::resources::GuardParentKind, worktree_trust::transition::TransitionGate,
        };
        let mut f = fixture_with_script(
            Shutdown::new(),
            include_str!("../../../tests/fixtures/managed_active_browser.py"),
        );
        let root = f._dir.path();
        let account = root.join("account");
        fs::create_dir(&account).unwrap();
        f.docker.transition = TransitionGate::active_fixture(&account).unwrap();
        f.docker.configure_host_guard(&image(), BTreeSet::new());
        let network = f
            .docker
            .create_run_network(&mut f.resources, "network")
            .unwrap();
        let network_id = f
            .docker
            .confirm_owned_run_network(&f.resources, &network)
            .unwrap();
        let name = format!("pithos-probe-{}", "a".repeat(32));
        let (holder, claim) = f
            .docker
            .start_active_browser_guard(
                &mut f.resources,
                "browser",
                &name,
                &[
                    "--network".into(),
                    network.name().into(),
                    "--network-alias".into(),
                    "browser".into(),
                ],
                Some(&network_id),
                BTreeSet::new(),
                &[],
            )
            .unwrap();
        let manifest_path = root.join("run/resources.json");
        let journal_path = root.join("run/journal.json");
        let manifest = fs::read(&manifest_path).unwrap();
        let journal = fs::read(&journal_path).unwrap();
        drop(f.resources);
        let mut wrong: Value = serde_json::from_slice(&manifest).unwrap();
        wrong["guard_debts"][0]["debt"]["request"] = json!("changed-parent");
        fs::write(&manifest_path, serde_json::to_vec(&wrong).unwrap()).unwrap();
        f.resources = ResourceManifest::open(&root.join("run"), "run-1").unwrap();
        let mut r = f
            .docker
            .new_resource(
                &f.resources,
                "changed-parent",
                spec(
                    &image(),
                    HostIdentity::effective().unwrap(),
                    ProbeKind::Browser {
                        network: network.name().into(),
                        server_source: root.join("server.json").to_str().unwrap().into(),
                        viewer: false,
                        holder: Some(holder),
                        guard_claim: Some(claim.clone()),
                    },
                    &[],
                )
                .unwrap(),
            )
            .unwrap();
        r.name = name.clone();
        r.labels = Resource::labels("run-1", "changed-parent", &name);
        r.helper_mount_claim = Some("e".repeat(64));
        f.resources.begin(r).unwrap();
        assert!(
            f.docker
                .link_active_guard(&f.resources, GuardParentKind::Browser)
                .is_err()
        );
        let state: Value = serde_json::from_slice(
            &fs::read(
                account
                    .join(".pithos-worktree-admission-v1/guards")
                    .join(&claim)
                    .join("state"),
            )
            .unwrap(),
        )
        .unwrap();
        assert!(
            state["consumer"].is_null(),
            "retained parent identity mismatch must not publish a link"
        );
        drop(f.resources);
        fs::write(&manifest_path, manifest).unwrap();
        fs::write(&journal_path, journal).unwrap();
        f.resources = ResourceManifest::open(&root.join("run"), "run-1").unwrap();
        f.docker.reconcile_resources(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
    }
    #[test]
    fn unsupported_active_legacy_container_dispatch_refuses_before_intent() {
        use crate::worktree_trust::transition::TransitionGate;
        let mut f = fixture_with_script(Shutdown::new(), "");
        let account = f._dir.path().join("account");
        fs::create_dir(&account).unwrap();
        f.docker.transition = TransitionGate::active_fixture(&account).unwrap();
        f.docker.check_daemon().unwrap();
        let mut r = f
            .docker
            .new_resource(
                &f.resources,
                "gateway",
                spec(
                    &image(),
                    HostIdentity::effective().unwrap(),
                    ProbeKind::BrowserGateway {
                        network: format!("pithos-probe-{}", "c".repeat(32)),
                        script_source: "/fixture/gateway.mjs".into(),
                    },
                    &["fixture".into()],
                )
                .unwrap(),
            )
            .unwrap();
        assert!(matches!(
            f.docker
                .spawn_owned(&mut f.resources, &mut r, &["run".into()]),
            Err(ProbeError::Docker(PreflightError::WorktreeAdmission))
        ));
        assert!(f.resources.records().is_empty() && f.resources.resources().is_empty());
        f.docker.configure_host_guard(&image(), BTreeSet::new());
        assert!(matches!(
            f.docker
                .start_guard(&["--network=bridge".into()], BTreeSet::new()),
            Err(ProbeError::Docker(PreflightError::WorktreeAdmission))
        ));
    }
    #[test]
    fn active_owned_run_network_requires_recorded_identity_and_labels_with_live_services() {
        let mut f = fixture_with_script(
            Shutdown::new(),
            r#"
from pathlib import Path
root=Path(sys.argv[0]).parent
if args[:2]==['network','create']:
    print('c'*64)
if args[:2]==['network','inspect']:
    r,=json.loads((root/'run/resources.json').read_text())['resources'];assert args[-1]=='c'*64
    print(json.dumps({'id':'b'*64 if (root/'network-id-change').exists() else 'c'*64,'name':r['name'],'driver':'bridge','scope':'local','internal':False,'attachable':False,'ingress':False,'labels':{} if (root/'network-label-change').exists() else r['labels'],'containers':{'a'*64:{}} if (root/'network-live').exists() else {}}))
"#,
        );
        let network = f
            .docker
            .create_run_network(&mut f.resources, "network")
            .unwrap();
        let root = f._dir.path();
        fs::write(root.join("network-live"), b"").unwrap();
        assert_eq!(
            f.docker
                .confirm_owned_run_network(&f.resources, &network)
                .unwrap(),
            "c".repeat(64)
        );
        for mode in ["network-id-change", "network-label-change"] {
            let marker = root.join(mode);
            fs::write(&marker, b"").unwrap();
            assert!(
                f.docker
                    .confirm_owned_run_network(&f.resources, &network)
                    .is_err()
            );
            fs::remove_file(marker).unwrap();
        }
        assert_eq!(
            f.docker
                .confirm_owned_run_network(&f.resources, &network)
                .unwrap(),
            "c".repeat(64)
        );
    }
    #[test]
    fn managed_guard_adapter_uses_frozen_selection_and_bounded_original_engine_observations() {
        use crate::docker::host_guard::active_owner::GuardDocker;
        let mut f = fixture_with_script(
            Shutdown::new(),
            r#"
if args[0]=='container':
    assert args[1:]==['ls','--all','--no-trunc','--filter','id='+'a'*64,'--format','{{.ID}}']
    print('a'*64)
"#,
        );
        let expected = f.docker.mount_origin().unwrap();
        let mut budget = CleanupBudget::new();
        {
            let mut adapter = f.docker.guard_adapter(&mut budget).unwrap();
            assert_eq!(adapter.origin().unwrap(), expected);
            assert_eq!(
                adapter.query(&["info", "--format", "{{.ID}}"]).unwrap(),
                b"daemon-one\n"
            );
            assert_eq!(
                adapter
                    .query(&[
                        "container",
                        "ls",
                        "--all",
                        "--no-trunc",
                        "--filter",
                        &format!("id={}", "a".repeat(64)),
                        "--format",
                        "{{.ID}}"
                    ])
                    .unwrap(),
                format!("{}\n", "a".repeat(64)).into_bytes()
            );
            let command = adapter
                .command(&["start".into(), "-ai".into(), "a".repeat(64).into()])
                .unwrap();
            assert_eq!(command.get_program(), f._dir.path().join("docker"));
        }
        budget.deadline = std::time::Instant::now();
        assert!(
            f.docker
                .guard_adapter(&mut budget)
                .unwrap()
                .origin()
                .is_err()
        );
        let mut budget = CleanupBudget::new();
        assert_eq!(
            f.docker
                .guard_adapter(&mut budget)
                .unwrap()
                .origin()
                .unwrap(),
            expected
        );
        let marker = f._dir.path().join("guard-adapter-daemon-change");
        fs::write(&marker, b"").unwrap();
        assert!(
            f.docker
                .guard_adapter(&mut budget)
                .unwrap()
                .query(&["info", "--format", "{{.ID}}"])
                .is_err()
        );
        fs::remove_file(marker).unwrap();
        assert!(
            f.docker
                .guard_adapter(&mut budget)
                .unwrap()
                .origin()
                .is_err()
        );
        assert!(f.docker.mount_origin().is_err());
    }
    fn active_fixed_probe_fixture(mode: &str) -> Fixture {
        use crate::worktree_trust::transition::TransitionGate;
        let mut f = fixture_with_script(
            Shutdown::new(),
            r#"
from pathlib import Path
root=Path(sys.argv[0]).parent
if args[0]=='info' and (root/'created').exists() and (root/'origin-unavailable').exists():
    (root/'origin-unavailable').unlink();sys.exit(1)
if args[0]=='create':
    r,=json.loads((root/'run/resources.json').read_text())['resources']
    op=r['spec']['operation'];kind=op['kind']
    assert kind in ['account','home','provision','credential']
    claim=r['helper_mount_claim']
    receipt=root/'account'/'.pithos-worktree-admission-v1'/'registry'/'uses'/'receipts'/claim
    assert receipt.read_bytes()==b'creating-v1\n'
    assert r['observed_id'] is None and not r['local_reaped']
    assert '--pull=never' in args and '--network=none' in args and '--read-only' in args and '--rm' not in args
    import csv
    mounts=[];configured=[]
    for i,arg in enumerate(args):
        if arg!='--mount': continue
        values=dict((p.split('=',1)+[''])[:2] for p in next(csv.reader([args[i+1]])))
        typ,source,target=values['type'],values['source'],values['target']
        readonly='readonly' in values
        m={'Type':typ,'Source':source,'Destination':target,'RW':not readonly,'Mode':'','Propagation':'rprivate'}
        h={'Type':typ,'Source':source,'Target':target,'ReadOnly':readonly}
        if typ=='volume':
            assert kind in ['home','provision'] and source==op['volume'] and target=='/home/pi'
            assert readonly==(kind=='home') and ('volume-nocopy' in values)==(kind=='home')
            m.update({'Name':source,'Driver':'local','Propagation':'','Source':'/var/lib/docker/volumes/'+source+'/_data'})
            if 'volume-nocopy' in values: h['VolumeOptions']={'NoCopy':True}
        else:
            assert typ=='bind' and kind=='credential' and source==op['source'] and target=='/run/pithos-broker/client.json' and readonly
        mounts.append(m);configured.append(h)
    assert len(mounts)==(0 if kind=='account' else 1)
    if (root/'bad-mount').exists(): mounts.append({'Type':'volume','Name':'unexpected','Destination':'/unexpected','RW':True})
    def opt(key): return args[args.index(key)+1]
    config={'Image':r['image'],'User':opt('--user'),'Entrypoint':['/usr/bin/python3'],'Cmd':args[args.index(r['image'])+1:],'Labels':dict(args[i+1].split('=',1) for i,a in enumerate(args) if a=='--label'),'Volumes':None,'Tty':False,'OpenStdin':False,'StdinOnce':False}
    host={'NetworkMode':'none','RestartPolicy':{'Name':'no','MaximumRetryCount':0},'ReadonlyRootfs':True,'Privileged':False,'AutoRemove':False,'CapDrop':['ALL'],'SecurityOpt':['no-new-privileges'],'PidMode':'','IpcMode':'private','UsernsMode':'','Mounts':configured}
    state={'Status':'created','Running':False,'Paused':False,'Restarting':False,'Error':'','OOMKilled':False,'Dead':False,'ExitCode':0}
    (root/'inspection.json').write_text(json.dumps({'id':'e'*64,'name':'/'+opt('--name'),'image':r['image'],'config':config,'host':host,'mounts':mounts,'state':state}))
    assert not (root/'create-attempted').exists()
    (root/'create-attempted').touch(); (root/'created').touch()
    print('unconfirmed' if (root/'lost-id').exists() else 'e'*64)
if args[:2]==['volume','ls']: print(json.dumps('pi-home'))
if args[:2]==['volume','inspect']:
    name=args[-1]
    if '"labels"' in args[3]: print(json.dumps({'name':name,'labels':{'io.pithos.broker.home':'provisioned'}}))
    else:
        changed=(root/'created').exists() and (root/'changed-volume').exists()
        if (root/'changed-volume-after-barrier').exists() and (root/'created').exists():
            row,=json.loads((root/'run/resources.json').read_text())['resources']
            changed=changed or (row['observed_id'] is not None and not row['local_reaped'])
        volume={'name':name,'driver':'local','scope':'local','options':None,'created_at':'changed' if changed else 'fixture'}
        if '"mountpoint"' in args[3]: volume['mountpoint']='/var/lib/docker/volumes/'+name+'/_data'
        print(json.dumps(volume))
if args[:2]==['container','inspect']:
    assert args[-1]=='e'*64 and (root/'created').exists()
    r,=json.loads((root/'run/resources.json').read_text())['resources']
    assert r['observed_id']=='e'*64
    receipt=root/'account'/'.pithos-worktree-admission-v1'/'registry'/'uses'/'receipts'/r['helper_mount_claim']
    assert receipt.read_bytes()==b'e'*64
    if r.get('removal_open',False) and (root/'remove-check-unavailable').exists():
        (root/'remove-check-unavailable').unlink();sys.exit(1)
    print((root/'inspection.json').read_text())
if args[0]=='start':
    r,=json.loads((root/'run/resources.json').read_text())['resources']
    assert args==['start','-a','e'*64] and r['observed_id']=='e'*64 and not r['local_reaped']
    assert not (root/'started').exists()
    (root/'started').touch()
    inspection=json.loads((root/'inspection.json').read_text());inspection['state']['Status']='exited'
    if (root/'running').exists(): inspection['state'].update({'Status':'running','Running':True})
    if (root/'home-rejected').exists(): inspection['state']['ExitCode']=1
    (root/'inspection.json').write_text(json.dumps(inspection))
    if (root/'home-rejected').exists():
        print('home requires explicit migration: owner',file=sys.stderr);sys.exit(1)
if args[:2]==['container','ls']:
    selected=args[args.index('--filter')+1]
    if selected.startswith('volume='): assert selected=='volume=pi-home'
    else: assert selected=='id='+'e'*64
    if (root/'created').exists(): print(json.dumps('e'*64))
if args[:2]==['container','rm']:
    with (root/'remove-invocations').open('a') as log: log.write('rm\n')
    r,=json.loads((root/'run/resources.json').read_text())['resources']
    assert args==['container','rm','e'*64] and r['observed_id']=='e'*64 and r['local_reaped'] and r['removal_open']
    assert not (root/'remove-attempted').exists();(root/'remove-attempted').touch()
    if (root/'rm-noeffect').exists(): sys.exit(1)
    (root/'created').unlink()
    if (root/'rm-lost').exists(): sys.exit(1)
"#,
        );
        let root = f._dir.path();
        let account = root.join("account");
        fs::create_dir(&account).unwrap();
        f.docker.transition = TransitionGate::active_fixture(&account).unwrap();
        fs::write(root.join(mode), b"").unwrap();
        f
    }

    #[test]
    fn active_home_provision_refuses_unqualified_missing_volume_creation() {
        use crate::worktree_trust::transition::TransitionGate;
        let mut f = fixture_with_script(
            Shutdown::new(),
            r#"
if args[:2]==['volume','create']:
    open(os.path.join(root,'volume-created'),'w').close(); print('pi-home')
if args[:2]==['volume','inspect']:
    print(json.dumps({'name':'pi-home','labels':None}))
"#,
        );
        let root = f._dir.path();
        let account = root.join("account");
        fs::create_dir(&account).unwrap();
        f.docker.transition = TransitionGate::active_fixture(&account).unwrap();
        let result = f.docker.provision_home(
            &mut f.resources,
            "provision",
            &VolumeName::new("pi-home").unwrap(),
            &image(),
            HostIdentity::effective().unwrap(),
        );
        assert!(matches!(
            result,
            Err(ProbeError::Docker(PreflightError::WorktreeAdmission))
        ));
        assert!(!root.join("volume-created").exists());
        assert!(f.resources.records().is_empty());
        assert!(f.resources.resources().is_empty());
    }

    #[test]
    fn active_account_probe_checks_empty_mount_plan_before_start_and_settles_exact_removal() {
        let mut f = active_fixed_probe_fixture("ok");
        f.docker
            .probe_account(
                &mut f.resources,
                "account",
                &image(),
                HostIdentity::effective().unwrap(),
            )
            .unwrap();
        let r = &f.resources.resources()[0];
        assert!(r.removed && r.local_reaped && r.mount_settled && r.removal_open);
        assert_eq!(r.observed_id.as_deref(), Some("e".repeat(64).as_str()));
        let root = f._dir.path();
        assert!(
            root.join("create-attempted").exists()
                && root.join("started").exists()
                && root.join("remove-attempted").exists()
                && !root.join("created").exists()
        );
        assert!(f.resources.is_settled());
        assert!(
            !root
                .join("account/.pithos-worktree-admission-v1/registry/uses")
                .join(r.mount_claim().unwrap())
                .exists()
        );
    }

    #[test]
    fn active_fixed_probe_wrappers_preserve_home_copyup_and_credential_mount_contracts() {
        let uid = HostIdentity::effective().unwrap();
        let volume = VolumeName::new("pi-home").unwrap();
        for kind in ["home", "provision", "credential"] {
            let mut f = active_fixed_probe_fixture("ok");
            match kind {
                "home" => {
                    f.docker
                        .probe_home(&mut f.resources, kind, &volume, &image(), uid)
                        .unwrap();
                }
                "provision" => {
                    f.docker
                        .provision_home(&mut f.resources, kind, &volume, &image(), uid)
                        .unwrap();
                }
                "credential" => {
                    let dir = f._dir.path().join("credential");
                    fs::create_dir(&dir).unwrap();
                    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
                    let mut credential = crate::broker::credential::RunCredential::create(
                        &dir,
                        "http://localhost:1234",
                    )
                    .unwrap();
                    f.docker
                        .probe_credential(&mut f.resources, kind, &credential, &image(), uid)
                        .unwrap();
                    assert!(f.resources.is_settled());
                    credential.cleanup().unwrap();
                }
                _ => unreachable!(),
            }
            let r = &f.resources.resources()[0];
            assert!(
                r.helper_mount_claim.is_some() && r.mount_settled && r.removed && r.removal_open
            );
            assert!(f.resources.is_settled());
        }
    }

    #[test]
    fn active_fixed_probe_home_rejection_comes_from_execution_after_cleanup() {
        let mut f = active_fixed_probe_fixture("home-rejected");
        let volume = VolumeName::new("pi-home").unwrap();
        let result = f.docker.probe_home(
            &mut f.resources,
            "home",
            &volume,
            &image(),
            HostIdentity::effective().unwrap(),
        );
        assert!(matches!(
            result,
            Err(ProbeError::HomeRejected(HomeRejection::Owner))
        ));
        assert!(f.resources.is_settled());
        assert!(f._dir.path().join("started").exists());
        assert!(f._dir.path().join("remove-attempted").exists());
    }

    #[test]
    fn active_fixed_probe_retains_real_create_or_start_reap_for_cleanup_only() {
        for count in [1, 2] {
            let mut f = active_fixed_probe_fixture("ok");
            DEFER_CLIENT.with(|n| n.set(count));
            assert!(matches!(
                f.docker.probe_account(
                    &mut f.resources,
                    "account",
                    &image(),
                    HostIdentity::effective().unwrap()
                ),
                Err(ProbeError::Indeterminate)
            ));
            assert!(f.docker.has_child());
            assert!(f.docker.claimed_probe_flight.is_some());
            assert!(!f.resources.resources()[0].local_reaped);
            assert!(f.docker.reconcile_probes(&mut f.resources).is_err());
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while f.docker.has_child() && std::time::Instant::now() < deadline {
                f.docker.poll_child();
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(!f.docker.has_child());
            assert!(!f.resources.resources()[0].local_reaped);
            f.resources.fail_next_startup_closure();
            assert!(f.docker.reconcile_probes(&mut f.resources).is_err());
            assert!(f.docker.pi_startup_evidence.is_some());
            drop(f.resources);
            f.resources = ResourceManifest::open(&f._dir.path().join("run"), "run-1").unwrap();
            f.docker.reconcile_probes(&mut f.resources).unwrap();
            assert!(f.resources.is_settled());
            assert_eq!(f.resources.records()[0].state(), State::Failed);
            assert_eq!(f._dir.path().join("started").exists(), count == 2);
            assert!(f._dir.path().join("remove-attempted").exists());
        }
    }

    #[test]
    fn active_fixed_credential_probe_rechecks_control_after_create_barrier() {
        let mut f = active_fixed_probe_fixture("ok");
        let dir = f._dir.path().join("credential");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        let credential =
            crate::broker::credential::RunCredential::create(&dir, "http://localhost:1234")
                .unwrap();
        SPAWN.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |_| {
                let path = dir.join("broker-client.json");
                fs::rename(&path, dir.join("retired.json")).unwrap();
            }))
        });
        let result = f.docker.probe_credential(
            &mut f.resources,
            "credential",
            &credential,
            &image(),
            HostIdentity::effective().unwrap(),
        );
        assert!(matches!(
            result,
            Err(ProbeError::Docker(PreflightError::WorktreeAdmission))
        ));
        assert!(!f._dir.path().join("create-attempted").exists());
        let r = &f.resources.resources()[0];
        assert!(r.not_spawned && r.local_reaped && r.removed && r.mount_settled);
        f.docker.reconcile_probes(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
    }

    #[test]
    fn active_fixed_probe_keeps_confirmed_create_when_original_engine_observation_fails() {
        let mut f = active_fixed_probe_fixture("origin-unavailable");
        assert!(
            f.docker
                .probe_account(
                    &mut f.resources,
                    "account",
                    &image(),
                    HostIdentity::effective().unwrap()
                )
                .is_err()
        );
        let root = f._dir.path();
        assert!(root.join("created").exists() && !root.join("started").exists());
        assert!(f.resources.resources()[0].observed_id.is_none());
        f.docker.reconcile_probes(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
        assert!(!root.join("started").exists());
        assert!(root.join("remove-attempted").exists());
    }

    #[test]
    fn active_fixed_probe_can_retry_positively_unissued_removal_after_barrier() {
        let mut f = active_fixed_probe_fixture("remove-check-unavailable");
        assert!(
            f.docker
                .probe_account(
                    &mut f.resources,
                    "account",
                    &image(),
                    HostIdentity::effective().unwrap()
                )
                .is_err()
        );
        let root = f._dir.path();
        assert!(root.join("created").exists() && !root.join("remove-attempted").exists());
        assert!(f.resources.resources()[0].removal_open);
        drop(f.resources);
        f.resources = ResourceManifest::open(&root.join("run"), "run-1").unwrap();
        f.docker.reconcile_probes(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
        assert!(root.join("remove-attempted").exists());
    }

    #[test]
    fn active_fixed_probe_keeps_unissued_removal_when_control_budget_expires() {
        let mut f = active_fixed_probe_fixture("ok");
        EXPIRE_REMOVE_BUDGET.with(|flag| flag.set(true));
        assert!(
            f.docker
                .probe_account(
                    &mut f.resources,
                    "account",
                    &image(),
                    HostIdentity::effective().unwrap()
                )
                .is_err()
        );
        let root = f._dir.path();
        assert!(root.join("created").exists() && !root.join("remove-attempted").exists());
        assert!(f.resources.resources()[0].removal_open);
        f.docker.reconcile_probes(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
        assert!(root.join("remove-attempted").exists());
    }

    #[test]
    fn active_fixed_probe_reopened_owner_cannot_reconstruct_unissued_removal_proof() {
        let mut f = active_fixed_probe_fixture("remove-check-unavailable");
        assert!(
            f.docker
                .probe_account(
                    &mut f.resources,
                    "account",
                    &image(),
                    HostIdentity::effective().unwrap()
                )
                .is_err()
        );
        let root = f._dir.path();
        assert!(f.resources.resources()[0].removal_open);
        drop(f.docker);
        drop(f.resources);
        f.docker = ManagedDocker::new(
            &root.join("docker"),
            &format!("unix://{}", root.join("socket").display()),
            &root.join("config"),
            Shutdown::new(),
        )
        .unwrap();
        f.docker.transition =
            crate::worktree_trust::transition::TransitionGate::reopen_active_fixture(
                &root.join("account"),
            )
            .unwrap();
        f.resources = ResourceManifest::open(&root.join("run"), "run-1").unwrap();
        assert!(f.docker.reconcile_probes(&mut f.resources).is_err());
        assert!(root.join("created").exists() && !root.join("remove-attempted").exists());
        fs::remove_file(root.join("created")).unwrap();
        f.docker.reconcile_probes(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
    }

    #[test]
    fn active_fixed_probe_rechecks_volume_after_durable_start_barrier() {
        let mut f = active_fixed_probe_fixture("changed-volume-after-barrier");
        let volume = VolumeName::new("pi-home").unwrap();
        assert!(matches!(
            f.docker.probe_home(
                &mut f.resources,
                "home",
                &volume,
                &image(),
                HostIdentity::effective().unwrap()
            ),
            Err(ProbeError::Docker(PreflightError::Changed))
        ));
        let r = &f.resources.resources()[0];
        assert!(r.local_reaped && !r.removed && !r.not_spawned && r.observed_id.is_some());
        assert!(!f._dir.path().join("started").exists());
        f.docker.reconcile_probes(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
    }

    #[test]
    fn active_fixed_probe_uncertainty_retains_debt_and_only_reobserves_removal() {
        for mode in ["lost-id", "bad-mount", "running", "rm-noeffect"] {
            let mut f = active_fixed_probe_fixture(mode);
            let root = f._dir.path();
            assert!(
                f.docker
                    .probe_account(
                        &mut f.resources,
                        "account",
                        &image(),
                        HostIdentity::effective().unwrap()
                    )
                    .is_err(),
                "{mode}"
            );
            let r = &f.resources.resources()[0];
            assert!(!r.mount_settled && !r.removed);
            assert_eq!(r.observed_id.is_some(), mode != "lost-id");
            assert_eq!(
                root.join("started").exists(),
                matches!(mode, "running" | "rm-noeffect")
            );
            assert_eq!(
                root.join("remove-attempted").exists(),
                mode == "rm-noeffect"
            );
            assert_eq!(r.removal_open, mode == "rm-noeffect");
            assert!(f.docker.reconcile_probes(&mut f.resources).is_err());
            assert!(!f.resources.is_settled());
            if mode == "rm-noeffect" {
                assert_eq!(fs::read(root.join("remove-invocations")).unwrap(), b"rm\n");
                fs::remove_file(root.join("created")).unwrap();
                drop(f.resources);
                f.resources = ResourceManifest::open(&root.join("run"), "run-1").unwrap();
                f.docker.reconcile_probes(&mut f.resources).unwrap();
                assert!(f.resources.is_settled());
                assert_eq!(f.resources.records()[0].state(), State::Failed);
                assert_eq!(fs::read(root.join("remove-invocations")).unwrap(), b"rm\n");
            }
        }
    }

    fn active_creation_fixture(
        mode: &str,
    ) -> (
        Fixture,
        Resource,
        Result<crate::worktree_trust::admission::PendingUse, ProbeError>,
    ) {
        use crate::worktree_trust::{
            admission::AdmissionTxn,
            transition::{ACTIVE_CONTROL_DIR, TransitionGate},
        };
        let mut f = fixture_with_script(
            Shutdown::new(),
            r#"
from pathlib import Path
root=Path(sys.argv[0]).parent
if args[0]=='info' and (root/'change-control-after-barrier').exists():
    rows=json.loads((root/'run/resources.json').read_text())['resources']
    if len(rows)==1 and rows[0]['observed_id'] and not rows[0]['local_reaped'] and (root/'env').exists():
        (root/'env').rename(root/'env-retired')
if args[0]=='create':
    r,=json.loads((root/'run/resources.json').read_text())['resources']
    assert r['observed_id'] is None and not r['local_reaped']
    assert args[args.index('--name')+1]==r['name']
    claim=r['spec']['operation']['mount_claim']
    receipt=root/'account'/'.pithos-worktree-admission-v1'/'registry'/'uses'/'receipts'/claim
    assert receipt.read_bytes()==b'creating-v1\n'
    import csv
    op=r['spec']['operation']
    def opt(key): return args[args.index(key)+1]
    assert '-it' in args and '--pull=never' in args and '--rm' not in args
    assert args[args.index(r['image'])+1:]==['pi']
    mounts=[]; configured=[]
    for i,arg in enumerate(args):
        if arg!='--mount': continue
        values=dict((p.split('=',1)+[''])[:2] for p in next(csv.reader([args[i+1]])))
        kind,source,dest=values['type'],values['source'],values['target']
        readonly='readonly' in values
        m={'Type':kind,'Source':source,'Destination':dest,'RW':not readonly,'Propagation':'rprivate','Mode':''}
        h={'Type':kind,'Source':source,'Target':dest,'ReadOnly':readonly}
        if kind=='volume':
            assert 'volume-nocopy' in values
            m.update({'Name':source,'Driver':'local','Propagation':'','Source':'/var/lib/docker/volumes/'+source+'/_data'})
            h['VolumeOptions']={'NoCopy':True}
        mounts.append(m); configured.append(h)
    hints=[args[i+1] for i,arg in enumerate(args) if arg=='-e']
    common=op.get('shared_git')
    expected_hint=common and Path(common).parent!=Path(op['workspace'])
    if expected_hint:
        assert len(hints)==1 and hints[0].startswith('PITHOS_LINKED_GIT_LAYOUT=')
        assert json.loads(hints[0].split('=',1)[1])==[op['workspace'],common]
    else: assert not hints
    if op.get('env_source'): assert opt('--env-file')==op['env_source']
    if (root/'bad-volume').exists():
        next(m for m in mounts if m['Type']=='volume')['Source']='/var/lib/docker/volumes/unexpected/_data'
    if (root/'bad-mount').exists(): mounts[0]['RW']=False
    if (root/'bad-configured').exists(): configured[0]['ReadOnly']=True
    config={'Image':r['image'],'User':opt('--user'),'Entrypoint':[next(a.split('=',1)[1] for a in args if a.startswith('--entrypoint='))], 'Cmd':args[args.index(r['image'])+1:], 'Labels':dict(args[i+1].split('=',1) for i,a in enumerate(args) if a=='--label'),'Volumes':None,'Tty':True,'OpenStdin':True,'AttachStdin':True,'AttachStdout':True,'AttachStderr':True,'StdinOnce':True,'WorkingDir':opt('--workdir')}
    host={'NetworkMode':opt('--network'),'RestartPolicy':{'Name':'no','MaximumRetryCount':0},'ReadonlyRootfs':False,'Privileged':False,'AutoRemove':False,'CapDrop':[next(a.split('=',1)[1] for a in args if a.startswith('--cap-drop='))],'SecurityOpt':[next(a.split('=',1)[1] for a in args if a.startswith('--security-opt='))],'PidMode':'','IpcMode':'private','UsernsMode':'','Mounts':configured}
    if (root/'bad-tmpfs').exists(): host['Tmpfs']={'/unexpected':'rw'}
    state={'Status':'created','Running':False,'Paused':False,'Restarting':False,'Error':'','OOMKilled':False,'Dead':False,'ExitCode':0}
    (root/'inspection.json').write_text(json.dumps({'id':'d'*64,'name':'/'+opt('--name'),'image':r['image'],'config':config,'host':host,'mounts':mounts,'state':state}))
    assert not (root/'create-attempted').exists()
    (root/'create-attempted').touch()
    (root/'created').touch()
    print('unconfirmed' if (root/'lost-id').exists() else 'd'*64)
if args[:2]==['volume','inspect']:
    name=args[-1]
    changed=(root/'created').exists() and (root/'changed-volume').exists()
    print(json.dumps({'name':name,'driver':'local','scope':'local','options':None,'mountpoint':'/var/lib/docker/volumes/'+name+'/_data','created_at':'changed' if changed else 'fixture'}))
if args[:2]==['container','inspect']:
    assert args[-1]=='d'*64 and (root/'created').exists()
    r,=json.loads((root/'run/resources.json').read_text())['resources']
    assert r['observed_id']=='d'*64
    claim=r['spec']['operation']['mount_claim']
    receipt=root/'account'/'.pithos-worktree-admission-v1'/'registry'/'uses'/'receipts'/claim
    assert receipt.read_bytes()==b'd'*64
    print((root/'inspection.json').read_text())
if args[0]=='start':
    import os
    r,=json.loads((root/'run/resources.json').read_text())['resources']
    assert args==['start','-ai','d'*64] and r['observed_id']=='d'*64 and not r['local_reaped']
    assert all(os.isatty(fd) for fd in [0,1,2]) and os.tcgetpgrp(0)==os.getpgrp()
    receipt=root/'account'/'.pithos-worktree-admission-v1'/'registry'/'uses'/'receipts'/r['spec']['operation']['mount_claim']
    assert receipt.read_bytes()==b'd'*64
    inspection=json.loads((root/'inspection.json').read_text())
    assert inspection['state']['Status']=='created'
    inspection['state']['Status']='exited'
    (root/'inspection.json').write_text(json.dumps(inspection))
    (root/'attached').touch()
if args[:2]==['container','ls']:
    r,=json.loads((root/'run/resources.json').read_text())['resources']
    requested=args[args.index('--filter')+1]
    assert requested=='id='+'d'*64
    if (root/'created').exists(): print(json.dumps('d'*64))
if args[:2]==['container','rm']:
    r,=json.loads((root/'run/resources.json').read_text())['resources']
    assert r['observed_id']=='d'*64 and r['local_reaped']
    assert args==['container','rm','d'*64] and r['removal_open']
    (root/'created').unlink()
"#,
        );
        let root = f._dir.path();
        let account = root.join("account");
        let workspace = root.join("workspace");
        let credential = root.join("client.json");
        fs::create_dir(&account).unwrap();
        fs::write(&credential, b"{}").unwrap();
        f.docker.transition = TransitionGate::active_fixture(&account).unwrap();
        let registered = matches!(
            mode,
            "trusted-primary" | "trusted-linked" | "untrusted-linked"
        );
        let primary = if mode == "trusted-primary" {
            workspace.clone()
        } else {
            root.join("primary")
        };
        fs::create_dir(&primary).unwrap();
        if registered {
            let git = |args: &[&str]| {
                let output = Command::new("git")
                    .current_dir(&primary)
                    .env_clear()
                    .env("PATH", "/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin")
                    .env("GIT_CONFIG_NOSYSTEM", "1")
                    .env("GIT_CONFIG_GLOBAL", "/dev/null")
                    .args([
                        "-c",
                        "user.name=Fixture",
                        "-c",
                        "user.email=fixture@example.invalid",
                    ])
                    .args(args)
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
            };
            git(&["init", "--quiet"]);
            git(&["commit", "--allow-empty", "--quiet", "-m", "fixture"]);
            if workspace != primary {
                git(&[
                    "worktree",
                    "add",
                    "--quiet",
                    "-b",
                    "fixture-linked",
                    workspace.to_str().unwrap(),
                ]);
            }
            if mode != "untrusted-linked" {
                crate::worktree_trust::prepare_active_grant(&f.docker.transition, &primary)
                    .unwrap()
                    .grant()
                    .unwrap();
            }
        } else {
            fs::create_dir(&workspace).unwrap();
        }
        let origin = f.docker.mount_origin().unwrap();
        let admission = AdmissionTxn::open_active(&f.docker.transition)
            .unwrap()
            .select_pi(&workspace)
            .unwrap();
        let common = admission.common().map(Path::to_owned);
        assert_eq!(
            common,
            (registered && mode != "untrusted-linked").then(|| primary.join(".git"))
        );
        let extensions = root.join("extensions.list");
        let extension = root.join("extension.mjs");
        let env_file = root.join("env");
        let skills = root.join("skills");
        let browser_client = root.join("browser-client.json");
        for path in [&extensions, &extension, &env_file, &browser_client] {
            fs::write(path, b"").unwrap();
        }
        fs::create_dir(&skills).unwrap();
        let socket = root.join("search.sock");
        let _search = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let browser = PiBrowserSpec {
            client_source: browser_client.to_str().unwrap().into(),
            skills_source: skills.to_str().unwrap().into(),
        };
        let layout = crate::docker::workspace::PiBinds::new(&workspace, common.as_deref()).unwrap();
        let plan = PiMountPlan::new(
            layout,
            credential.to_str().unwrap(),
            Some(&browser),
            extension.to_str(),
            extensions.to_str(),
            socket.to_str(),
        );
        let mounts = plan.active_mounts("pi-home").unwrap();
        let reserved = f
            .docker
            .reserve_pi_mounts(
                &f.resources,
                &plan,
                &mounts,
                admission,
                origin,
                Some(&env_file),
            )
            .unwrap();
        let claim = reserved.claim().to_owned();
        let marker = account
            .join(ACTIVE_CONTROL_DIR)
            .join("registry/uses")
            .join(&claim);
        let saved: Value = serde_json::from_slice(&fs::read(marker).unwrap()).unwrap();
        let control_names = saved["controls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["named"]["path"].as_str().unwrap())
            .collect::<BTreeSet<_>>();
        let mut expected = crate::web_search::dynamic_control_paths().unwrap();
        expected.extend([
            env_file.clone(),
            f.resources.directory().to_owned(),
            f.docker.executable.resolved.clone(),
            f.docker.socket.resolved.clone(),
            f.docker.config.resolved.clone(),
            std::env::current_exe().unwrap(),
        ]);
        expected.extend(
            mounts
                .host_binds()
                .filter(|b| !b.writable)
                .map(|b| b.source.clone()),
        );
        assert!(
            expected
                .iter()
                .all(|p| control_names.contains(p.to_str().unwrap()))
        );
        assert_eq!(
            saved["binds"]
                .as_array()
                .unwrap()
                .iter()
                .map(|b| b["bind"].clone())
                .collect::<Vec<_>>(),
            mounts.host_binds().map(|b| json!(b)).collect::<Vec<_>>()
        );
        let network = format!("pithos-probe-{}", "e".repeat(32));
        let operation = serde_json::from_value::<ProbeKind>(json!({"kind":"pi","home_volume":"pi-home","workspace":workspace,"shared_git":common,"mount_claim":claim,"credential_source":credential,"host_access":"offline","network":network,"browser":browser,"extension_source":extension,"extensions_list_source":extensions,"env_source":env_file,"web_search_source":socket})).unwrap();
        let program = vec!["pi".to_owned()];
        let mut r = f
            .docker
            .new_resource(
                &f.resources,
                "pi",
                spec(
                    &image(),
                    HostIdentity::effective().unwrap(),
                    operation,
                    &program,
                )
                .unwrap(),
            )
            .unwrap();
        if matches!(
            mode,
            "bad-mount"
                | "bad-configured"
                | "lost-id"
                | "bad-volume"
                | "bad-tmpfs"
                | "changed-volume"
        ) {
            fs::write(root.join(mode), b"").unwrap();
        }
        let args = plan
            .run_args(&r, &network, &program, Some(&mounts))
            .unwrap();
        if mode == "orphan" {
            drop(reserved);
            return (f, r, Err(ProbeError::Failed));
        }
        f.resources.begin(r.clone()).unwrap();
        if mode == "prepared" {
            drop(reserved);
            return (f, r, Err(ProbeError::Failed));
        }
        if mode == "cancel-before" {
            f.docker
                .work_shutdown
                .request(crate::lifecycle::ShutdownReason::Requested);
        }
        if matches!(mode, "create-write-failure" | "noexec-write-failure") {
            f.resources.fail_next_startup_closure();
        }
        if mode == "receipt-write-failure" {
            SPAWN.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(|_| {
                    crate::worktree_trust::fail_next_publication_sync()
                }))
            });
        }
        if matches!(mode, "spawn-failure" | "noexec-write-failure") {
            let missing = root.join("no-such-directory");
            SPAWN.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move |command| {
                    command.current_dir(missing);
                }))
            });
        }
        let result =
            f.docker
                .create_reserved_pi(&mut f.resources, &mut r, &args, reserved, &mounts, None);
        if mode != "ok" && !registered {
            return (f, r, result);
        }
        let pending = result.unwrap();
        assert_eq!(pending.claim(), claim);
        assert_eq!(r.observed_id, Some("d".repeat(64)));
        assert!(r.local_reaped && !r.removed);
        assert!(root.join("created").exists());
        assert!(
            account
                .join(ACTIVE_CONTROL_DIR)
                .join("registry/uses")
                .join(claim)
                .is_file()
        );
        (f, r, Ok(pending))
    }

    fn active_created_fixture() -> (
        Fixture,
        Resource,
        crate::worktree_trust::admission::PendingUse,
    ) {
        let (f, r, result) = active_creation_fixture("ok");
        (f, r, result.unwrap())
    }

    #[test]
    fn active_managed_pi_cancel_before_create_settles_positive_prepared_claim() {
        let (mut f, r, result) = active_creation_fixture("cancel-before");
        assert!(result.is_err());
        assert!(!f._dir.path().join("created").exists());
        f.docker.reconcile_probes(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
        assert!(
            !f._dir
                .path()
                .join("account")
                .join(crate::worktree_trust::transition::ACTIVE_CONTROL_DIR)
                .join("registry/uses")
                .join(r.mount_claim().unwrap())
                .exists()
        );
    }

    #[test]
    fn active_managed_pi_positive_create_spawn_failure_settles_without_container() {
        let (mut f, r, result) = active_creation_fixture("spawn-failure");
        assert!(result.is_err());
        assert!(r.not_spawned && r.removed && r.mount_settled);
        assert!(!f._dir.path().join("created").exists());
        f.docker.reconcile_probes(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
    }

    #[test]
    fn active_managed_pi_retains_unconfirmed_create_or_mismatched_inventory() {
        for mode in ["lost-id", "bad-mount", "bad-configured"] {
            let (mut f, r, result) = active_creation_fixture(mode);
            assert!(result.is_err(), "{mode}");
            assert_eq!(r.observed_id.is_some(), mode != "lost-id");
            assert!(
                f.docker.reconcile_probes(&mut f.resources).is_err(),
                "{mode}"
            );
            assert!(!f.resources.is_settled());
            assert!(!f._dir.path().join("attached").exists());
            assert!(f._dir.path().join("created").exists());
            assert!(
                f._dir
                    .path()
                    .join("account")
                    .join(crate::worktree_trust::transition::ACTIVE_CONTROL_DIR)
                    .join("registry/uses")
                    .join(r.mount_claim().unwrap())
                    .exists()
            );
        }
    }

    #[test]
    fn active_managed_pi_requires_full_mount_volume_observations() {
        for mode in ["bad-volume", "bad-tmpfs", "changed-volume"] {
            let (f, r, result) = active_creation_fixture(mode);
            assert!(result.is_err(), "{mode}");
            assert_eq!(r.observed_id, Some("d".repeat(64)));
            assert!(!f._dir.path().join("attached").exists());
            assert!(!f.resources.is_settled());
        }
    }

    #[test]
    fn active_claimed_probe_open_client_cannot_infer_closure_from_a_legacy_name() {
        let (mut f, mut r, pending) = active_created_fixture();
        f.docker.pi_mount_use = Some((r.name.clone(), pending));
        r.local_reaped = false;
        f.resources.update(r.clone()).unwrap();
        // The legacy marker records which resource was launched, not a
        // positive completion of the claimed resource's local client.
        f.docker.active_probe = Some(r.name.clone());
        assert!(f.docker.reconcile_probes(&mut f.resources).is_err());
        assert!(!f.resources.resources()[0].local_reaped);
        assert!(f._dir.path().join("created").exists());
    }

    #[test]
    fn active_managed_pi_cleanup_requires_closed_stopped_exact_receipt_and_one_attempt() {
        let (mut f, r, pending) = active_created_fixture();
        let root = f._dir.path();
        f.docker.pi_mount_use = Some((r.name.clone(), pending));
        let mut inspection: Value =
            serde_json::from_slice(&fs::read(root.join("inspection.json")).unwrap()).unwrap();
        inspection["state"]["Status"] = json!("running");
        inspection["state"]["Running"] = json!(true);
        fs::write(
            root.join("inspection.json"),
            serde_json::to_vec(&inspection).unwrap(),
        )
        .unwrap();
        assert!(f.docker.reconcile_probes(&mut f.resources).is_err());
        assert!(root.join("created").exists());
        assert!(!f.resources.resources()[0].removal_open);
        inspection["state"]["Status"] = json!("exited");
        inspection["state"]["Running"] = json!(false);
        fs::write(
            root.join("inspection.json"),
            serde_json::to_vec(&inspection).unwrap(),
        )
        .unwrap();
        let receipt = root
            .join("account/.pithos-worktree-admission-v1/registry/uses/receipts")
            .join(r.mount_claim().unwrap());
        fs::write(&receipt, b"unconfirmed").unwrap();
        assert!(f.docker.reconcile_probes(&mut f.resources).is_err());
        assert!(root.join("created").exists());
        assert!(!f.resources.resources()[0].removal_open);
        fs::write(&receipt, "d".repeat(64)).unwrap();
        f.docker.reconcile_probes(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
        assert!(f.resources.resources()[0].removal_open);
    }

    #[test]
    fn active_managed_pi_cancelled_attach_keeps_created_id_for_cleanup() {
        let (mut f, r, pending) = active_created_fixture();
        f.docker.pi_mount_use = Some((r.name.clone(), pending));
        let shutdown = Shutdown::new();
        shutdown.request(crate::lifecycle::ShutdownReason::Requested);
        let mut child =
            InteractiveChild::new(crate::lifecycle::InteractiveLimits::default(), shutdown)
                .unwrap();
        assert!(
            f.docker
                .start_pi_child(&mut f.resources, &mut child, r, vec!["run".into()], None)
                .is_err()
        );
        let saved = &f.resources.resources()[0];
        assert!(saved.local_reaped && !saved.not_spawned && !saved.removed);
        assert!(saved.observed_id.is_some());
        assert!(!f._dir.path().join("attached").exists());
        f.docker.reconcile_probes(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
    }

    #[test]
    fn active_managed_pi_rechecks_controls_after_the_attach_barrier() {
        let (mut f, r, pending) = active_created_fixture();
        f.docker.pi_mount_use = Some((r.name.clone(), pending));
        fs::write(f._dir.path().join("change-control-after-barrier"), b"").unwrap();
        let shutdown = Shutdown::new();
        shutdown.request(crate::lifecycle::ShutdownReason::Requested);
        let mut child =
            InteractiveChild::new(crate::lifecycle::InteractiveLimits::default(), shutdown)
                .unwrap();
        assert!(matches!(
            f.docker
                .start_pi_child(&mut f.resources, &mut child, r, vec!["run".into()], None),
            Err(ProbeError::Docker(PreflightError::WorktreeAdmission))
        ));
        assert!(
            f._dir.path().join("env-retired").exists(),
            "must reobserve after durable attach barrier"
        );
        let saved = &f.resources.resources()[0];
        assert!(saved.local_reaped && !saved.removed && !saved.not_spawned);
        assert_eq!(saved.observed_id, Some("d".repeat(64)));
        assert!(!child.is_in_flight());
        assert!(!f._dir.path().join("attached").exists());
    }

    #[test]
    fn active_managed_pi_retries_confirmed_create_receipt_without_repeating_create() {
        let (mut f, r, result) = active_creation_fixture("receipt-write-failure");
        assert!(result.is_err());
        assert!(!f.resources.resources()[0].local_reaped);
        assert!(f.resources.resources()[0].observed_id.is_none());
        assert!(f._dir.path().join("created").exists());
        f.docker.reconcile_probes(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
        assert_eq!(f.resources.resources()[0].observed_id, r.observed_id);
        assert!(!f._dir.path().join("created").exists());
        assert!(!f._dir.path().join("attached").exists());
    }

    #[test]
    fn active_managed_pi_retries_positive_startup_evidence_after_manifest_write_failure() {
        for mode in [
            "create-write-failure",
            "noexec-write-failure",
            "attach-write-failure",
        ] {
            let (mut f, r, result) = active_creation_fixture(if mode == "attach-write-failure" {
                "ok"
            } else {
                mode
            });
            if mode == "attach-write-failure" {
                f.docker.pi_mount_use = Some((r.name.clone(), result.unwrap()));
                let shutdown = Shutdown::new();
                shutdown.request(crate::lifecycle::ShutdownReason::Requested);
                let mut child =
                    InteractiveChild::new(crate::lifecycle::InteractiveLimits::default(), shutdown)
                        .unwrap();
                f.resources.fail_next_startup_closure();
                assert!(
                    f.docker
                        .start_pi_child(&mut f.resources, &mut child, r, vec!["run".into()], None)
                        .is_err()
                );
                assert!(!child.is_in_flight());
            } else {
                assert!(result.is_err());
            }
            assert!(f.resources.is_poisoned(), "{mode}");
            let directory = f.resources.directory().to_owned();
            let run = f.resources.run_id().to_owned();
            drop(f.resources);
            f.resources = ResourceManifest::open(&directory, &run).unwrap();
            assert!(!f.resources.resources()[0].local_reaped, "{mode}");
            f.docker.reconcile_probes(&mut f.resources).unwrap();
            assert!(f.resources.is_settled(), "{mode}");
            assert!(!f._dir.path().join("attached").exists());
            assert!(!f._dir.path().join("created").exists());
        }
    }

    #[test]
    fn active_managed_pi_recovery_settles_a_released_known_claim() {
        let (mut f, r, pending) = active_created_fixture();
        let claim = pending.claim().to_owned();
        drop(pending);
        f.docker.reconcile_probes(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
        assert!(f.resources.resources()[0].mount_settled);
        assert!(
            !f._dir
                .path()
                .join("account")
                .join(crate::worktree_trust::transition::ACTIVE_CONTROL_DIR)
                .join("registry/uses")
                .join(claim)
                .exists()
        );
        assert_eq!(f.resources.resources()[0].observed_id, r.observed_id);
    }

    #[test]
    fn active_managed_pi_recovers_exact_receipt_before_manifest_id_publication() {
        let (mut f, mut r, pending) = active_created_fixture();
        let claim = pending.claim().to_owned();
        drop(pending);
        // Snapshot that precedes publishing the confirmed create in the manifest.
        r.observed_id = None;
        r.local_reaped = false;
        f.resources.update(r).unwrap();
        f.docker.reconcile_probes(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
        assert_eq!(f.resources.resources()[0].observed_id, Some("d".repeat(64)));
        assert!(
            !f._dir
                .path()
                .join("account")
                .join(crate::worktree_trust::transition::ACTIVE_CONTROL_DIR)
                .join("registry/uses")
                .join(claim)
                .exists()
        );
        assert!(!f._dir.path().join("attached").exists());
    }

    #[test]
    fn active_managed_pi_prepared_recovery_retries_after_admission_contention() {
        let (mut f, _, _) = active_creation_fixture("prepared");
        let txn = crate::worktree_trust::admission::AdmissionTxn::open_active(&f.docker.transition)
            .unwrap();
        assert!(f.docker.reconcile_probes(&mut f.resources).is_err());
        assert_eq!(f.resources.records()[0].state(), State::Running);
        drop(txn);
        f.docker.reconcile_probes(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
    }

    #[test]
    fn active_managed_pi_reclaims_released_prepared_intent_without_losing_manifest_proof() {
        use crate::worktree_trust::{admission::AdmissionTxn, transition::ACTIVE_CONTROL_DIR};
        for mode in ["orphan", "prepared"] {
            let (mut f, r, _) = active_creation_fixture(mode);
            let uses = f
                ._dir
                .path()
                .join("account")
                .join(ACTIVE_CONTROL_DIR)
                .join("registry/uses");
            let claim = r.mount_claim().unwrap();
            assert!(uses.join(claim).exists());
            AdmissionTxn::open_active(&f.docker.transition)
                .unwrap()
                .recover_released_prepared()
                .unwrap();
            assert!(!uses.join(claim).exists());
            assert_eq!(
                fs::read(uses.join("receipts").join(claim)).unwrap(),
                b"prepared-v1\n"
            );
            if mode == "prepared" {
                f.docker.reconcile_probes(&mut f.resources).unwrap();
                assert!(f.resources.is_settled());
                assert!(!uses.join("receipts").join(claim).exists());
            }
        }
    }

    #[test]
    fn active_managed_pi_recovers_a_queued_prepared_resource() {
        let (mut f, r, _) = active_creation_fixture("prepared");
        let directory = f.resources.directory().to_owned();
        let path = directory.join("journal.json");
        let run = f.resources.run_id().to_owned();
        let mut journal: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        journal["records"][0]["state"] = "queued".into();
        fs::write(&path, serde_json::to_vec(&journal).unwrap()).unwrap();
        drop(f.resources);
        f.resources = ResourceManifest::open(&directory, &run).unwrap();
        assert_eq!(f.resources.records()[0].state(), State::Queued);
        f.docker.reconcile_probes(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
        drop(f.resources);
        let reopened = ResourceManifest::open(&directory, &run).unwrap();
        assert!(reopened.is_settled());
        assert_eq!(reopened.resources()[0].mount_claim(), r.mount_claim());
    }

    #[test]
    fn active_managed_pi_retries_final_mount_settlement_publication_after_reopen() {
        let (mut f, r, pending) = active_created_fixture();
        let claim = pending.claim().to_owned();
        f.docker.pi_mount_use = Some((r.name.clone(), pending));
        f.resources.fail_next_mount_settlement();
        assert!(f.docker.reconcile_probes(&mut f.resources).is_err());
        assert!(f.resources.is_poisoned());
        assert!(!f._dir.path().join("created").exists());
        assert!(
            !f._dir
                .path()
                .join("account")
                .join(crate::worktree_trust::transition::ACTIVE_CONTROL_DIR)
                .join("registry/uses")
                .join(claim)
                .exists()
        );
        let directory = f.resources.directory().to_owned();
        let run = f.resources.run_id().to_owned();
        drop(f.resources);
        f.resources = ResourceManifest::open(&directory, &run).unwrap();
        let saved = &f.resources.resources()[0];
        assert!(saved.removed && saved.local_reaped && !saved.mount_settled);
        assert_eq!(f.resources.records()[0].state(), State::Reconciling);
        f.docker.reconcile_probes(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
        drop(f.resources);
        assert!(
            ResourceManifest::open(&directory, &run)
                .unwrap()
                .is_settled()
        );
    }

    #[test]
    fn active_managed_pi_approved_layout_drives_rendered_and_observed_mounts() {
        for mode in ["trusted-primary", "trusted-linked", "untrusted-linked"] {
            let (mut f, r, pending) = active_creation_fixture(mode);
            let pending = pending.unwrap();
            let inspection: Value =
                serde_json::from_slice(&fs::read(f._dir.path().join("inspection.json")).unwrap())
                    .unwrap();
            let binds = inspected_binds(&inspection["mounts"], false).unwrap();
            let writable: Vec<_> = binds
                .iter()
                .filter(|bind| bind.writable)
                .map(|bind| bind.source.clone())
                .collect();
            let workspace = f._dir.path().join("workspace");
            let expected = match mode {
                "trusted-primary" => vec![workspace.clone(), workspace.join(".git")],
                "trusted-linked" => vec![workspace, f._dir.path().join("primary/.git")],
                _ => vec![workspace],
            };
            assert_eq!(writable, expected);
            assert_eq!(binds.iter().filter(|bind| !bind.writable).count(), 6);
            f.docker.pi_mount_use = Some((r.name.clone(), pending));
            f.docker.reconcile_probes(&mut f.resources).unwrap();
            assert!(f.resources.is_settled());
        }
    }

    #[test]
    fn active_managed_pi_creates_and_inspects_before_authorizing_attach() {
        let _ = active_created_fixture();
    }

    #[test]
    fn active_managed_pi_removal_settles_the_exact_admission_claim() {
        let (mut f, r, pending) = active_created_fixture();
        let claim = pending.claim().to_owned();
        f.docker.pi_mount_use = Some((r.name.clone(), pending));
        f.docker.reconcile_probes(&mut f.resources).unwrap();
        assert!(f.resources.is_settled());
        assert!(!f._dir.path().join("created").exists());
        assert!(
            !f._dir
                .path()
                .join("account")
                .join(crate::worktree_trust::transition::ACTIVE_CONTROL_DIR)
                .join("registry/uses")
                .join(claim)
                .exists()
        );
    }

    fn guarded_pi_fixture(
        shutdown: Shutdown,
        slow: bool,
    ) -> (
        Fixture,
        crate::broker::credential::RunCredential,
        InteractiveChild,
        Result<(), ProbeError>,
    ) {
        use crate::worktree_trust::transition::TransitionGate;
        let mut f = fixture_with_script(
            if shutdown.is_requested() {
                Shutdown::new()
            } else {
                shutdown.clone()
            },
            include_str!("../../../tests/fixtures/managed_active_guard.py"),
        );
        let root = f._dir.path();
        for name in ["account", "workspace", "credential"] {
            fs::create_dir(root.join(name)).unwrap();
            fs::set_permissions(root.join(name), fs::Permissions::from_mode(0o700)).unwrap();
        }
        f.docker.transition = TransitionGate::active_fixture(&root.join("account")).unwrap();
        f.docker.configure_host_guard(&image(), BTreeSet::new());
        let credential = crate::broker::credential::RunCredential::create(
            root.join("credential"),
            "http://localhost:1234",
        )
        .unwrap();
        let identity = HostIdentity::effective().unwrap();
        f.docker.check_daemon().unwrap();
        // Supply settled earlier probe facts; the focused fixture executes the
        // actual final dispatcher, both guard members and final Pi clients.
        for (i, operation) in [
            ProbeKind::Account,
            ProbeKind::Home {
                volume: "pi-home".into(),
            },
            ProbeKind::Credential {
                source: root
                    .join("credential/broker-client.json")
                    .to_str()
                    .unwrap()
                    .into(),
            },
        ]
        .into_iter()
        .enumerate()
        {
            let request = format!("admitted-{i}");
            let mut r = f
                .docker
                .new_resource(
                    &f.resources,
                    &request,
                    spec(&image(), identity, operation, &["fixture".into()]).unwrap(),
                )
                .unwrap();
            f.resources.begin(r.clone()).unwrap();
            r.observed_id = Some(format!("{}", i + 1).repeat(64));
            r.local_reaped = true;
            r.removed = true;
            f.resources.update(r).unwrap();
            f.resources.finish(&request, State::Succeeded).unwrap();
        }
        if slow {
            fs::write(root.join("slow-pi"), b"").unwrap();
        }
        let mut child =
            InteractiveChild::new(crate::lifecycle::InteractiveLimits::default(), shutdown)
                .unwrap();
        let result = f.docker.start_pi(
            &mut f.resources,
            &mut child,
            "runtime-pi-v1",
            PiInputs {
                volume: &VolumeName::new("pi-home").unwrap(),
                image: &image(),
                identity,
                workspace: &root.join("workspace"),
                credential: &credential,
                command: &["pi".into()],
                host_access: HostAccess::Offline,
                host_ports: &[],
                network: None,
                browser: None,
                extension: None,
                extensions_list: None,
                env_file: None,
            },
        );
        (f, credential, child, result)
    }
    fn active_browser_pi_pair_fixture(
        shutdown: Shutdown,
        publication_failure: bool,
        slow: bool,
    ) -> (
        Fixture,
        crate::broker::credential::RunCredential,
        InteractiveChild,
        Result<(), ProbeError>,
    ) {
        active_browser_pi_pair_fixture_with_network_failure(
            shutdown,
            publication_failure,
            slow,
            None,
        )
    }
    fn active_browser_pi_pair_fixture_with_network_failure(
        shutdown: Shutdown,
        publication_failure: bool,
        slow: bool,
        fail_network: Option<&str>,
    ) -> (
        Fixture,
        crate::broker::credential::RunCredential,
        InteractiveChild,
        Result<(), ProbeError>,
    ) {
        let (f, network, browser) = active_browser_fixture_on_network("ok");
        browser.unwrap();
        start_pair_pi(
            f,
            &network,
            shutdown,
            publication_failure,
            slow,
            fail_network,
        )
    }
    fn start_pair_pi(
        f: Fixture,
        network: &RunNetwork,
        shutdown: Shutdown,
        publication_failure: bool,
        slow: bool,
        fail_network: Option<&str>,
    ) -> (
        Fixture,
        crate::broker::credential::RunCredential,
        InteractiveChild,
        Result<(), ProbeError>,
    ) {
        start_pair_pi_with_endpoint(
            f,
            network,
            shutdown,
            publication_failure,
            slow,
            fail_network,
            "http://localhost:1234",
        )
    }
    fn start_pair_pi_with_endpoint(
        mut f: Fixture,
        network: &RunNetwork,
        shutdown: Shutdown,
        publication_failure: bool,
        slow: bool,
        fail_network: Option<&str>,
        endpoint: &str,
    ) -> (
        Fixture,
        crate::broker::credential::RunCredential,
        InteractiveChild,
        Result<(), ProbeError>,
    ) {
        let root = f._dir.path();
        for name in ["workspace", "credential"] {
            fs::create_dir(root.join(name)).unwrap();
            fs::set_permissions(root.join(name), fs::Permissions::from_mode(0o700)).unwrap();
        }
        let credential =
            crate::broker::credential::RunCredential::create(root.join("credential"), endpoint)
                .unwrap();
        let identity = HostIdentity::effective().unwrap();
        for (i, operation) in [
            ProbeKind::Account,
            ProbeKind::Home {
                volume: "pi-home".into(),
            },
            ProbeKind::Credential {
                source: root
                    .join("credential/broker-client.json")
                    .to_str()
                    .unwrap()
                    .into(),
            },
        ]
        .into_iter()
        .enumerate()
        {
            let request = format!("admitted-{i}");
            let mut r = f
                .docker
                .new_resource(
                    &f.resources,
                    &request,
                    spec(&image(), identity, operation, &["fixture".into()]).unwrap(),
                )
                .unwrap();
            f.resources.begin(r.clone()).unwrap();
            r.observed_id = Some(format!("{}", i + 1).repeat(64));
            r.local_reaped = true;
            r.removed = true;
            f.resources.update(r).unwrap();
            f.resources.finish(&request, State::Succeeded).unwrap();
        }
        let mut child =
            InteractiveChild::new(crate::lifecycle::InteractiveLimits::default(), shutdown)
                .unwrap();
        if publication_failure {
            f.resources.fail_next_guard_debt();
        }
        if slow {
            fs::write(root.join("slow-pi-pair"), b"").unwrap();
        }
        let mut start = || {
            f.docker.start_pi(
                &mut f.resources,
                &mut child,
                "runtime-pi-v1",
                PiInputs {
                    volume: &VolumeName::new("pi-home").unwrap(),
                    image: &image(),
                    identity,
                    workspace: &root.join("workspace"),
                    credential: &credential,
                    command: &["pi".into()],
                    host_access: HostAccess::Offline,
                    host_ports: &[],
                    network: Some(network),
                    browser: None,
                    extension: None,
                    extensions_list: None,
                    env_file: None,
                },
            )
        };
        if let Some(marker) = fail_network {
            fs::write(root.join(marker), b"").unwrap();
            assert!(start().is_err());
            fs::remove_file(root.join(marker)).unwrap();
        }
        let result = start();
        (f, credential, child, result)
    }
    #[test]
    fn live_postgres_sibling_requires_current_receipt_env_and_running_observations() {
        for mode in ["env", "receipt", "state"] {
            let (mut f, network, mut files, result) = active_postgres_fixture_on_network("ok");
            result.unwrap();
            let id = f
                .docker
                .confirm_owned_run_network(&f.resources, &network)
                .unwrap();
            let pg = f
                .resources
                .guard(GuardParentKind::Postgres)
                .unwrap()
                .clone();
            assert_eq!(
                f.docker
                    .confirm_live_siblings(&f.resources, GuardParentKind::Pi, Some(&id))
                    .unwrap(),
                (Some(pg.clone()), None)
            );
            let root = f._dir.path();
            let row = f
                .resources
                .resources()
                .iter()
                .find(|r| r.request_id == pg.request)
                .unwrap();
            let path = match mode {
                "env" => files.env_path().to_owned(),
                "receipt" => root
                    .join("account/.pithos-worktree-admission-v1/registry/uses/receipts")
                    .join(row.mount_claim().unwrap()),
                _ => root.join("container-d.json"),
            };
            let original = fs::read(&path).unwrap();
            match mode {
                "env" => {
                    let mut changed = original.clone();
                    changed.extend(b"UNRELATED=1\n");
                    fs::write(&path, changed).unwrap();
                }
                "receipt" => fs::remove_file(&path).unwrap(),
                _ => {
                    let mut changed: Value = serde_json::from_slice(&original).unwrap();
                    changed["State"]["Running"] = json!(false);
                    changed["State"]["Status"] = json!("exited");
                    fs::write(&path, serde_json::to_vec(&changed).unwrap()).unwrap();
                }
            }
            assert!(
                f.docker
                    .confirm_live_siblings(&f.resources, GuardParentKind::Pi, Some(&id))
                    .is_err(),
                "{mode}"
            );
            if mode == "receipt" {
                use std::io::Write;
                use std::os::unix::fs::OpenOptionsExt;
                fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(&path)
                    .unwrap()
                    .write_all(&original)
                    .unwrap();
            } else {
                fs::write(&path, original).unwrap();
            }
            assert!(
                f.docker
                    .confirm_live_siblings(&f.resources, GuardParentKind::Pi, Some(&id))
                    .is_err(),
                "restored evidence must not recreate live proof: {mode}"
            );
            f.docker.reconcile_resources(&mut f.resources).unwrap();
            assert!(f.resources.is_settled());
            files.cleanup().unwrap();
        }
    }
    #[test]
    fn active_managed_postgres_and_pi_admit_only_a_fresh_running_sibling_and_settle_independently()
    {
        for mode in [
            "ok",
            "lost-start-response",
            "postgres-exited",
            "publication-failure",
            "daemon-observation-failure",
            "network-observation-failure",
            "network-selection-failure",
        ] {
            let (f, network, mut files, started) =
                active_postgres_fixture_on_network(if mode == "lost-start-response" {
                    mode
                } else {
                    "ok"
                });
            assert_eq!(started.is_ok(), mode != "lost-start-response");
            if mode == "postgres-exited" {
                let path = f._dir.path().join("container-d.json");
                let mut value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                value["State"]["Status"] = json!("exited");
                value["State"]["Running"] = json!(false);
                fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
            }
            let shutdown = Shutdown::new();
            shutdown.request(crate::lifecycle::ShutdownReason::Requested);
            let (mut f, mut credential, child, result) = start_pair_pi(
                f,
                &network,
                shutdown,
                mode == "publication-failure",
                false,
                mode.ends_with("-failure")
                    .then_some(mode)
                    .filter(|name| *name != "publication-failure"),
            );
            assert!(result.is_err() && !child.is_in_flight());
            let root = f._dir.path();
            assert_eq!(
                root.join("container-8.json").exists(),
                mode == "ok",
                "{mode} {result:?}"
            );
            if mode == "publication-failure" {
                assert!(f.resources.is_poisoned() && f.docker.guard_owners.len() == 2);
                drop(f.resources);
                f.resources = ResourceManifest::open(&root.join("run"), "run-1").unwrap();
            } else {
                assert_eq!(f.resources.pi_guard().is_some(), mode == "ok");
            }
            assert!(!root.join("holder-eof").exists());
            f.docker.reconcile_resources(&mut f.resources).unwrap();
            assert!(
                f.resources.is_settled()
                    && f.docker.guard_owners.is_empty()
                    && root.join("holder-eof").exists()
            );
            assert!(files.env_path().exists());
            files.cleanup().unwrap();
            credential.cleanup().unwrap();
        }
    }
    #[test]
    fn actual_pi_admission_engine_observation_failure_permanently_invalidates_live_browser_proof() {
        for marker in [
            "daemon-observation-failure",
            "network-observation-failure",
            "network-selection-failure",
        ] {
            let shutdown = Shutdown::new();
            shutdown.request(crate::lifecycle::ShutdownReason::Requested);
            let (mut f, mut credential, child, result) =
                active_browser_pi_pair_fixture_with_network_failure(
                    shutdown,
                    false,
                    false,
                    Some(marker),
                );
            assert!(result.is_err() && !child.is_in_flight());
            assert!(
                f.resources.pi_guard().is_none(),
                "restored engine observation cannot revive failed live Browser proof: {marker}"
            );
            assert_eq!(f.docker.guard_owners.len(), 1);
            f.docker.reconcile_resources(&mut f.resources).unwrap();
            assert!(f.resources.is_settled());
            credential.cleanup().unwrap();
        }
    }
    #[test]
    fn active_managed_browser_and_pi_keep_independent_guard_debt_through_cancel_and_publication_failure()
     {
        for publication_failure in [false, true] {
            let shutdown = Shutdown::new();
            shutdown.request(crate::lifecycle::ShutdownReason::Requested);
            let (mut f, mut credential, child, result) =
                active_browser_pi_pair_fixture(shutdown, publication_failure, false);
            assert!(result.is_err() && !child.is_in_flight(), "{result:?}");
            let root = f._dir.path();
            assert!(!root.join("holder-eof").exists() && !root.join("pi-holder-eof").exists());
            assert!(root.join("browser-started").exists());
            assert_eq!(
                root.join("container-8.json").exists(),
                !publication_failure,
                "{result:?}, resources {:?}",
                f.resources
                    .resources()
                    .iter()
                    .map(|r| (&r.request_id, &r.observed_id))
                    .collect::<Vec<_>>()
            );
            if publication_failure {
                assert!(f.resources.is_poisoned());
                assert_eq!(f.docker.guard_owners.len(), 2);
                drop(f.resources);
                f.resources = ResourceManifest::open(&root.join("run"), "run-1").unwrap();
                assert!(f.resources.pi_guard().is_none());
            } else {
                assert!(f.resources.pi_guard().is_some());
                assert_ne!(
                    f.resources.pi_guard().unwrap().holder_claim,
                    f.resources.browser_guard().unwrap().holder_claim
                );
            }
            f.docker.reconcile_resources(&mut f.resources).unwrap();
            assert!(f.resources.is_settled() && f.docker.guard_owners.is_empty());
            assert!(
                f.resources.pi_guard().unwrap().settled
                    && f.resources.browser_guard().unwrap().settled
            );
            assert!(root.join("holder-eof").exists());
            assert_eq!(root.join("pi-holder-eof").exists(), !publication_failure);
            credential.cleanup().unwrap();
        }
    }
    #[test]
    fn active_managed_guarded_dispatch_closes_consumer_before_holder_on_cancelled_attach() {
        let shutdown = Shutdown::new();
        shutdown.request(crate::lifecycle::ShutdownReason::Requested);
        let (mut f, mut credential, child, result) = guarded_pi_fixture(shutdown, false);
        let root = f._dir.path();
        assert!(matches!(result, Err(ProbeError::Failed)), "{result:?}");
        assert!(!child.is_in_flight());
        assert!(root.join("canary").exists());
        assert!(!root.join("pi-started").exists());
        assert!(!root.join("holder-eof").exists());
        let r = f
            .resources
            .resources()
            .iter()
            .find(|r| r.request_id == "runtime-pi-v1")
            .unwrap();
        assert!(r.local_reaped && !r.removed && r.guard_claim().is_some());
        assert!(f.docker.poll_pi_guard_health());
        f.docker.reconcile_resources(&mut f.resources).unwrap();
        assert!(
            root.join("removed-d").exists()
                && root.join("holder-eof").exists()
                && root.join("removed-a").exists()
        );
        assert!(f.resources.pi_guard().unwrap().settled && f.resources.is_settled());
        assert!(f.docker.guard_owners.is_empty());
        credential.cleanup().unwrap();
    }
    fn fixture_http_request(
        runtime: &mut crate::broker::runtime::BrokerRuntime,
        token: Option<&str>,
        route: &str,
        body: Option<&Value>,
    ) -> (u16, Value) {
        use crate::broker::runtime::RuntimePoll;
        use std::{
            io::{Read, Write},
            net::TcpStream,
            time::{Duration, Instant},
        };
        let mut stream =
            TcpStream::connect_timeout(&runtime.local_addr(), Duration::from_secs(2)).unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let method = if body.is_some() { "POST" } else { "GET" };
        let mut request = format!(
            "{method} {route} HTTP/1.1\r\nHost: {}\r\n",
            runtime.advertised_authority()
        );
        if let Some(token) = token {
            request.push_str(&format!("Authorization: Bearer {token}\r\n"));
        }
        let data = body.map(|value| serde_json::to_vec(value).unwrap());
        if let Some(data) = &data {
            request.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                data.len()
            ));
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).unwrap();
        if let Some(data) = &data {
            stream.write_all(data).unwrap();
        }
        stream.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(45);
        let mut response = Vec::new();
        loop {
            assert_eq!(runtime.poll().unwrap(), RuntimePoll::Running);
            let mut bytes = [0; 4096];
            match stream.read(&mut bytes) {
                Ok(0) => break,
                Ok(n) => response.extend_from_slice(&bytes[..n]),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => panic!("fixture response read failed: {error}"),
            }
            assert!(response.len() <= 256 * 1024 && Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
        let response = std::str::from_utf8(&response).unwrap();
        let (header, body) = response.split_once("\r\n\r\n").unwrap();
        let status = header
            .strip_prefix("HTTP/1.1 ")
            .unwrap()
            .split_whitespace()
            .next()
            .unwrap()
            .parse()
            .unwrap();
        (status, serde_json::from_str(body).unwrap())
    }
    #[test]
    fn active_managed_pi_attaches_exact_id_and_settles_after_real_local_reap() {
        use crate::lifecycle::{InteractiveLimits, InteractivePoll};
        use std::{
            fs::File,
            io::{self, Read},
            os::{fd::FromRawFd, unix::process::CommandExt},
            time::{Duration, Instant},
        };
        const MODE: &str = "PITHOS_FIXTURE_ACTIVE_PI_PTY";
        if let Ok(mode) = std::env::var(MODE) {
            if mode.starts_with("managed-home-") {
                use crate::{
                    broker::{
                        grant::HostGrant,
                        runtime::{BrokerRuntime, RuntimePoll, StartStep},
                        transport::BrokerEndpoint,
                    },
                    docker::home_lease::ActivePlainHomeUse,
                    worktree_trust::transition::TransitionGate,
                };
                let script = format!(
                    "{}\n{}",
                    include_str!("../../../tests/fixtures/managed_active_home.py"),
                    include_str!("../../../tests/fixtures/managed_active_guard.py")
                );
                let mut f = fixture_with_script(Shutdown::new(), &script);
                let root = f._dir.path();
                let account = root.join("account");
                fs::create_dir(&account).unwrap();
                f.docker.transition = TransitionGate::active_fixture(&account).unwrap();
                let gate = TransitionGate::reopen_active_fixture(&account).unwrap();
                let setup = active_runtime_home_setup(root);
                let volume = setup.volume.clone();
                f.docker.fixture_home_scope =
                    crate::broker::resources::managed_home::ConsumerScope::FixedAndPi;
                fs::write(root.join("home-final-pi"), b"").unwrap();
                fs::write(root.join("slow-pi"), b"").unwrap();
                let endpoint =
                    BrokerEndpoint::offline(std::net::TcpListener::bind("127.0.0.1:0").unwrap())
                        .unwrap();
                let mut runtime = BrokerRuntime::begin_with_docker(
                    HostGrant::managed_pi_run(),
                    endpoint,
                    setup,
                    f.docker,
                )
                .unwrap();
                let receipt = root.join("runtime-manifest/managed-home-v1.json");
                let held_bytes = fs::read(&receipt).unwrap();
                let held: serde_json::Value = serde_json::from_slice(&held_bytes).unwrap();
                assert_eq!(held["scope"], "fixed-and-pi");
                if matches!(
                    mode.as_str(),
                    "managed-home-create-barrier"
                        | "managed-home-attach-barrier"
                        | "managed-home-guard-barrier"
                        | "managed-home-before-guard-attach"
                        | "managed-home-before-guard-rules"
                        | "managed-home-before-parent"
                        | "managed-home-before-link"
                ) {
                    fs::write(root.join("skip-home-check"), b"").unwrap();
                    fs::write(root.join("saved-home-fixture.json"), &held_bytes).unwrap();
                    if mode == "managed-home-attach-barrier" {
                        fs::write(root.join("drop-home-after-pi-attach-barrier"), b"").unwrap();
                    } else if mode == "managed-home-guard-barrier" {
                        fs::write(root.join("drop-home-after-guard-create-barrier"), b"").unwrap();
                    } else if mode == "managed-home-before-guard-attach" {
                        fs::write(root.join("drop-home-before-guard-attach"), b"").unwrap();
                    } else if mode == "managed-home-before-guard-rules" {
                        fs::write(root.join("drop-home-before-guard-rules"), b"").unwrap();
                    } else if mode == "managed-home-before-parent" {
                        fs::write(root.join("drop-home-before-pi-parent"), b"").unwrap();
                    } else if mode == "managed-home-before-link" {
                        fs::write(root.join("drop-home-before-pi-link"), b"").unwrap();
                    }
                    let result = runtime.admit_and_start_pi_with(&mut |step| {
                        if step == StartStep::Pi && mode == "managed-home-create-barrier" {
                            let receipt = receipt.clone();
                            SPAWN.set(Some(Box::new(move |_| fs::remove_file(&receipt).unwrap())));
                        }
                    });
                    assert!(result.is_err(), "final Pi barrier must refuse");
                    assert!(!receipt.exists());
                    if mode == "managed-home-guard-barrier" {
                        assert!(
                            !root.join("container-a.json").exists(),
                            "guard holder create must not dispatch with invalid home association"
                        );
                    }
                    assert_eq!(
                        root.join("home-final-pi-create-dispatched").exists(),
                        mode == "managed-home-attach-barrier"
                    );
                    assert!(!root.join("home-final-pi-attach-dispatched").exists());
                    let path = root.join("runtime-manifest/resources.json");
                    let retained = fs::read(&path).unwrap();
                    let state: serde_json::Value = serde_json::from_slice(&retained).unwrap();
                    if matches!(
                        mode.as_str(),
                        "managed-home-guard-barrier"
                            | "managed-home-before-parent"
                            | "managed-home-before-guard-attach"
                            | "managed-home-before-guard-rules"
                    ) {
                        assert_eq!(state["resources"].as_array().unwrap().len(), 4);
                    } else {
                        let row = state["resources"].as_array().unwrap().last().unwrap();
                        assert_eq!(row["local_reaped"], false);
                        assert_eq!(row["removed"], false);
                        assert_ne!(row["mount_settled"], true);
                        let claim = row["spec"]["operation"]["mount_claim"].as_str().unwrap();
                        assert!(
                            account
                                .join(".pithos-worktree-admission-v1/registry/uses/receipts")
                                .join(claim)
                                .is_file()
                        );
                    }
                    if matches!(
                        mode.as_str(),
                        "managed-home-before-parent"
                            | "managed-home-before-link"
                            | "managed-home-before-guard-attach"
                            | "managed-home-before-guard-rules"
                    ) {
                        let claim = state["pi_guard"]["holder_claim"].as_str().unwrap();
                        let record: serde_json::Value = serde_json::from_slice(
                            &fs::read(
                                account
                                    .join(".pithos-worktree-admission-v1/guards")
                                    .join(claim)
                                    .join("state"),
                            )
                            .unwrap(),
                        )
                        .unwrap();
                        assert!(record["consumer"].is_null());
                        if mode == "managed-home-before-guard-attach" {
                            assert_eq!(record["holder"]["phase"]["phase"], "created_closed");
                        }
                        if mode == "managed-home-before-guard-rules" {
                            assert!(record["rules"].is_null());
                        }
                    }
                    assert_eq!(runtime.poll_cleanup(), RuntimePoll::RecoveryRequired);
                    assert_eq!(fs::read(&path).unwrap(), retained);
                    assert!(
                        ActivePlainHomeUse::acquire_in_account(
                            &gate,
                            &volume,
                            &"7".repeat(64),
                            false
                        )
                        .is_err()
                    );
                    fs::write(&receipt, &held_bytes).unwrap();
                    fs::set_permissions(&receipt, fs::Permissions::from_mode(0o600)).unwrap();
                    assert_eq!(runtime.poll_cleanup(), RuntimePoll::Complete);
                    assert_eq!(
                        root.join("holder-eof").exists(),
                        !matches!(
                            mode.as_str(),
                            "managed-home-guard-barrier" | "managed-home-before-guard-attach"
                        )
                    );
                    assert!(
                        !root.join("container-a.json").exists()
                            && !root.join("container-d.json").exists()
                    );
                    assert_eq!(runtime.terminal_exit_code(), None);
                    ActivePlainHomeUse::acquire_in_account(&gate, &volume, &"8".repeat(64), false)
                        .unwrap()
                        .finish()
                        .unwrap();
                    return;
                }
                runtime.admit_and_start_pi().unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                while !root.join("pi-started").exists() {
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(5));
                }
                let path = root.join("runtime-manifest/resources.json");
                let live: serde_json::Value =
                    serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                let rows = live["resources"].as_array().unwrap();
                assert_eq!(rows.len(), 5);
                assert!(rows[..4].iter().all(|row| row["mount_settled"] == true
                    && row["local_reaped"] == true
                    && row["removed"] == true));
                let pi = &rows[4];
                assert_eq!(pi["spec"]["operation"]["kind"], "pi");
                assert_eq!(pi["observed_id"], "d".repeat(64));
                assert_eq!(pi["local_reaped"], false);
                assert_ne!(pi["spec"]["operation"]["mount_claim"], held["claim"]);
                assert_ne!(live["pi_guard"]["holder_claim"], held["claim"]);
                assert_eq!(live["pi_guard"]["settled"], false);
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&fs::read(&receipt).unwrap())
                        .unwrap(),
                    held
                );
                assert!(
                    ActivePlainHomeUse::acquire_in_account(&gate, &volume, &"7".repeat(64), false)
                        .is_err()
                );
                let mut result = if matches!(
                    mode.as_str(),
                    "managed-home-loss" | "managed-home-local-guard-reap"
                ) {
                    fs::remove_file(&receipt).unwrap();
                    if mode == "managed-home-local-guard-reap" {
                        fs::write(root.join("holder-delayed-drain"), b"").unwrap();
                        fs::write(root.join("holder-early-exit"), b"").unwrap();
                        let deadline = Instant::now() + Duration::from_secs(5);
                        while !root.join("holder-lost").exists() {
                            assert!(Instant::now() < deadline);
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                    runtime.poll().unwrap()
                } else if mode == "managed-home-guard-loss" {
                    fs::write(root.join("holder-early-exit"), b"").unwrap();
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while !root.join("holder-lost").exists() {
                        assert!(Instant::now() < deadline);
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    runtime.poll().unwrap()
                } else {
                    if mode == "managed-home-rm-noeffect" {
                        fs::write(root.join("home-pi-rm-noeffect"), b"").unwrap();
                    } else if mode == "managed-home-report-barrier" {
                        let receipt = receipt.clone();
                        runtime.fixture_before_pi_report(move || fs::remove_file(receipt).unwrap());
                    } else if matches!(
                        mode.as_str(),
                        "managed-home-cleanup-barrier"
                            | "managed-home-cleanup-observed"
                            | "managed-home-guard-removal-open"
                    ) {
                        fs::write(root.join("skip-home-check"), b"").unwrap();
                        fs::write(root.join("saved-home-fixture.json"), &held_bytes).unwrap();
                        let flag = match mode.as_str() {
                            "managed-home-cleanup-barrier" => "drop-home-after-pi-removal-barrier",
                            "managed-home-guard-removal-open" => {
                                "drop-home-before-holder-removal-open"
                            }
                            _ => "drop-home-after-pi-removal",
                        };
                        fs::write(root.join(flag), b"").unwrap();
                    }
                    runtime.request_shutdown(crate::lifecycle::ShutdownReason::Requested)
                };
                let deadline = Instant::now() + Duration::from_secs(15);
                while result == RuntimePoll::Running {
                    assert!(Instant::now() < deadline);
                    assert!(runtime.terminal_exit_code().is_none());
                    std::thread::sleep(Duration::from_millis(5));
                    result = runtime.poll().unwrap();
                }
                if matches!(
                    mode.as_str(),
                    "managed-home-loss"
                        | "managed-home-report-barrier"
                        | "managed-home-local-guard-reap"
                ) {
                    assert_eq!(result, RuntimePoll::RecoveryRequired);
                    if mode == "managed-home-local-guard-reap" {
                        assert!(
                            runtime.fixture_guard_holder_reaped(),
                            "ordinary polling must collect the holder after finite drain before reporting recovery"
                        );
                    }
                    assert!(
                        runtime.fixture_pending_pi_report(),
                        "retain actual local Finished report separately from durable closure"
                    );
                    assert_eq!(
                        serde_json::from_slice::<serde_json::Value>(&fs::read(&path).unwrap())
                            .unwrap(),
                        live
                    );
                    assert!(!root.join("holder-eof").exists() && !root.join("removed-d").exists());
                    assert!(root.join("runtime-files/broker-client.json").is_file());
                    assert!(runtime.terminal_exit_code().is_none());
                    assert!(
                        ActivePlainHomeUse::acquire_in_account(
                            &gate,
                            &volume,
                            &"9".repeat(64),
                            false
                        )
                        .is_err()
                    );
                    fs::write(&receipt, &held_bytes).unwrap();
                    fs::set_permissions(&receipt, fs::Permissions::from_mode(0o600)).unwrap();
                    result = runtime.poll_cleanup();
                }
                if matches!(
                    mode.as_str(),
                    "managed-home-cleanup-barrier" | "managed-home-cleanup-observed"
                ) {
                    assert_eq!(result, RuntimePoll::RecoveryRequired);
                    assert!(!receipt.exists());
                    let current: serde_json::Value =
                        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                    let pi = current["resources"].as_array().unwrap().last().unwrap();
                    assert_eq!(pi["local_reaped"], true);
                    assert_eq!(pi["removal_open"], true);
                    assert_eq!(pi["removed"], false);
                    assert_ne!(pi["mount_settled"], true);
                    assert_eq!(
                        root.join("container-d.json").exists(),
                        mode == "managed-home-cleanup-barrier"
                    );
                    assert_eq!(
                        root.join("home-pi-rm-attempts").exists(),
                        mode == "managed-home-cleanup-observed"
                    );
                    assert!(!root.join("holder-eof").exists());
                    assert!(root.join("runtime-files/broker-client.json").is_file());
                    assert!(runtime.terminal_exit_code().is_none());
                    assert!(
                        ActivePlainHomeUse::acquire_in_account(
                            &gate,
                            &volume,
                            &"9".repeat(64),
                            false
                        )
                        .is_err()
                    );
                    fs::write(&receipt, &held_bytes).unwrap();
                    fs::set_permissions(&receipt, fs::Permissions::from_mode(0o600)).unwrap();
                    result = runtime.poll_cleanup();
                    assert_eq!(
                        fs::read_to_string(root.join("home-pi-rm-attempts"))
                            .unwrap()
                            .lines()
                            .count(),
                        1
                    );
                }
                if mode == "managed-home-guard-removal-open" {
                    assert_eq!(result, RuntimePoll::RecoveryRequired);
                    assert!(!receipt.exists());
                    assert!(root.join("container-a.json").is_file());
                    assert!(root.join("holder-eof").is_file());
                    let claim = live["pi_guard"]["holder_claim"].as_str().unwrap();
                    let record: serde_json::Value = serde_json::from_slice(
                        &fs::read(
                            account
                                .join(".pithos-worktree-admission-v1/guards")
                                .join(claim)
                                .join("state"),
                        )
                        .unwrap(),
                    )
                    .unwrap();
                    assert_eq!(record["holder"]["phase"]["phase"], "closed");
                    assert!(root.join("runtime-files/broker-client.json").is_file());
                    assert!(runtime.terminal_exit_code().is_none());
                    fs::write(&receipt, &held_bytes).unwrap();
                    fs::set_permissions(&receipt, fs::Permissions::from_mode(0o600)).unwrap();
                    result = runtime.poll_cleanup();
                }
                if mode == "managed-home-rm-noeffect" {
                    assert_eq!(result, RuntimePoll::RecoveryRequired);
                    assert!(
                        root.join("container-d.json").is_file()
                            && !root.join("holder-eof").exists()
                    );
                    assert_eq!(fs::read(&receipt).unwrap(), held_bytes);
                    assert!(runtime.terminal_exit_code().is_none());
                    assert!(
                        ActivePlainHomeUse::acquire_in_account(
                            &gate,
                            &volume,
                            &"9".repeat(64),
                            false
                        )
                        .is_err()
                    );
                    let attempts = root.join("home-pi-rm-attempts");
                    assert_eq!(fs::read_to_string(&attempts).unwrap().lines().count(), 1);
                    assert_eq!(runtime.poll_cleanup(), RuntimePoll::RecoveryRequired);
                    assert_eq!(fs::read_to_string(&attempts).unwrap().lines().count(), 1);
                    fs::remove_file(root.join("container-d.json")).unwrap();
                    result = runtime.poll_cleanup();
                    assert_eq!(fs::read_to_string(&attempts).unwrap().lines().count(), 1);
                }
                assert_eq!(result, RuntimePoll::Complete);
                assert_eq!(
                    runtime.terminal_exit_code(),
                    Some(u8::from(matches!(
                        mode.as_str(),
                        "managed-home-loss"
                            | "managed-home-guard-loss"
                            | "managed-home-report-barrier"
                            | "managed-home-local-guard-reap"
                            | "managed-home-cleanup-barrier"
                            | "managed-home-cleanup-observed"
                            | "managed-home-guard-removal-open"
                    )))
                );
                let closed: serde_json::Value =
                    serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
                assert_eq!(closed["phase"], "complete");
                assert_eq!(closed["marker"], held["marker"]);
                let settled: serde_json::Value =
                    serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                assert_eq!(settled["pi_guard"]["settled"], true);
                assert!(settled["resources"].as_array().unwrap().iter().all(
                    |row| row["local_reaped"] == true
                        && row["removed"] == true
                        && row["mount_settled"] == true
                ));
                for name in ["removed-a", "removed-b"] {
                    assert!(root.join(name).exists(), "{name}");
                }
                assert!(root.join("removed-d").exists() || mode == "managed-home-rm-noeffect");
                assert!(
                    root.join("holder-eof").exists()
                        || (matches!(
                            mode.as_str(),
                            "managed-home-guard-loss" | "managed-home-local-guard-reap"
                        ) && root.join("holder-lost").exists())
                );
                assert!(
                    !root.join("runtime-files/broker-client.json").exists()
                        && !root.join("runtime-files/pi.env").exists()
                );
                ActivePlainHomeUse::acquire_in_account(&gate, &volume, &"8".repeat(64), false)
                    .unwrap()
                    .finish()
                    .unwrap();
                return;
            }
            if matches!(
                mode.as_str(),
                "three-services-app"
                    | "three-services-app-api"
                    | "three-services-app-api-finite"
                    | "three-services-app-api-loss"
                    | "three-services-app-postgres-only"
                    | "three-services-app-browser-only"
                    | "three-services-app-pg-parent"
                    | "three-services-app-browser-barrier"
                    | "three-services-app-pg-promotion"
                    | "three-services-app-debt"
            ) {
                let normal = matches!(
                    mode.as_str(),
                    "three-services-app"
                        | "three-services-app-postgres-only"
                        | "three-services-app-browser-only"
                );
                let (f, network, mut files) = if mode == "three-services-app-browser-only" {
                    let (f, network, result) = active_browser_fixture_on_network("ok");
                    result.unwrap();
                    (f, network, None)
                } else {
                    let pg_only = mode == "three-services-app-postgres-only";
                    let (mut f, network, files, result) =
                        active_postgres_fixture_on_network(if pg_only {
                            "ok"
                        } else {
                            "combined-services"
                        });
                    result.unwrap();
                    if !pg_only {
                        start_fixture_browser(&mut f, &network, "ok").unwrap();
                    }
                    (f, network, Some(files))
                };
                let endpoint = mode.starts_with("three-services-app-api").then(|| {
                    crate::broker::transport::BrokerEndpoint::offline(
                        std::net::TcpListener::bind("127.0.0.1:0").unwrap(),
                    )
                    .unwrap()
                });
                let authority = endpoint
                    .as_ref()
                    .map(|endpoint| format!("http://{}", endpoint.advertised_authority()))
                    .unwrap_or_else(|| "http://localhost:1234".into());
                let shutdown = f.docker.shutdown_token();
                let (mut f, mut credential, mut child, result) = start_pair_pi_with_endpoint(
                    f, &network, shutdown, false, true, None, &authority,
                );
                result.unwrap();
                let root = f._dir.path().to_owned();
                let deadline = Instant::now() + Duration::from_secs(8);
                while !root.join("pi-started").exists() {
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(5));
                }
                fs::write(root.join("combined-app"), b"").unwrap();
                fs::write(
                    root.join("app-host"),
                    crate::broker::app::app_host("run-1", "fixture"),
                )
                .unwrap();
                let saved = f
                    .resources
                    .resources()
                    .iter()
                    .filter(|r| {
                        matches!(
                            r.spec.operation,
                            ProbeKind::Pi { .. }
                                | ProbeKind::Browser { .. }
                                | ProbeKind::Postgres { .. }
                        )
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                let subset = mode.ends_with("-only");
                assert_eq!(saved.len(), if subset { 2 } else { 3 });
                let pi = f.resources.guard(GuardParentKind::Pi).unwrap().clone();
                let pg = f.resources.guard(GuardParentKind::Postgres).cloned();
                let browser = f.resources.guard(GuardParentKind::Browser).cloned();
                let exact = LiveServiceDebts {
                    pi: Some(&pi),
                    postgres: pg.as_ref(),
                    browser: browser.as_ref(),
                };
                assert!(f.resources.is_settled_except_app_predecessors(exact));
                assert!(
                    !f.resources
                        .is_settled_except_app_predecessors(LiveServiceDebts {
                            postgres: None,
                            browser: None,
                            ..exact
                        })
                );
                assert!(
                    !f.resources
                        .is_settled_except_app_predecessors(LiveServiceDebts { pi: None, ..exact })
                );
                let receipts =
                    root.join("account/.pithos-worktree-admission-v1/registry/uses/receipts");
                let prior_receipts = saved
                    .iter()
                    .map(|r| fs::read(receipts.join(r.mount_claim().unwrap())).unwrap())
                    .collect::<Vec<_>>();
                if let Some(endpoint) = endpoint {
                    use crate::broker::runtime::{BrokerRuntime, RuntimePoll};
                    let token = credential.token().expose_secret().to_owned();
                    let credential_file = root.join("credential/broker-client.json");
                    let credential_doc: Value =
                        serde_json::from_slice(&fs::read(&credential_file).unwrap()).unwrap();
                    assert_eq!(credential_doc["endpoint"], authority);
                    drop(credential_doc);
                    let mut runtime = BrokerRuntime::guarded_poll_fixture(
                        &root,
                        f.docker,
                        f.resources,
                        credential,
                        child,
                        image(),
                        files,
                        Some(endpoint),
                    );
                    let status =
                        fixture_http_request(&mut runtime, Some(&token), "/v1/status", None);
                    assert_eq!(status, (200, json!({"version":1,"phase":"ready"})));
                    let run = |id: &str, app: &str| json!({"request_id":id,"app":app,"command":["fixture-program"]});
                    let path = root.join("run/resources.json");
                    let before = fs::read(&path).unwrap();
                    let mutations = || {
                        fs::read_to_string(root.join("fixture-mutations"))
                            .unwrap()
                            .lines()
                            .count()
                    };
                    // Only the mutating operations are counted by this check;
                    // ordinary read-only lifecycle polls are not forbidden.
                    let before_mutations = mutations();
                    assert_eq!(
                        fixture_http_request(
                            &mut runtime,
                            None,
                            "/v1/apps/run",
                            Some(&run("one", "fixture"))
                        )
                        .0,
                        401
                    );
                    assert_eq!(
                        fixture_http_request(
                            &mut runtime,
                            Some(&token),
                            "/v1/apps/run",
                            Some(&run("one", "fixture"))
                        )
                        .0,
                        403
                    );
                    assert_eq!(fs::read(&path).unwrap(), before);
                    assert_eq!(mutations(), before_mutations);
                    let image =
                        ImmutableImageId::new(&format!("sha256:{}", "3".repeat(64))).unwrap();
                    runtime.fixture_workspace_apps(network, image);
                    fs::write(root.join("workspace/Dockerfile"), "FROM scratch\n").unwrap();
                    let app = |runtime: &mut BrokerRuntime, route: &str, body: &Value| {
                        fixture_http_request(runtime, Some(&token), route, Some(body))
                    };
                    let build = app(
                        &mut runtime,
                        "/v1/apps/build",
                        &json!({"request_id":"build","app":"other","dockerfile":"Dockerfile","context":"."}),
                    );
                    assert_eq!(
                        build,
                        (
                            422,
                            json!({"error":"build_failed","detail":"WorktreeAdmission"})
                        )
                    );
                    assert_eq!(
                        fs::read_dir(root.join("app-fixture-stage"))
                            .unwrap()
                            .count(),
                        0
                    );
                    assert_eq!(
                        app(&mut runtime, "/v1/apps/run", &run("unknown", "other")).0,
                        404
                    );
                    assert_eq!(fs::read(&path).unwrap(), before);
                    assert_eq!(mutations(), before_mutations);
                    let stop = json!({"request_id":"stop-one","app":"fixture"});
                    let query = json!({"app":"fixture"});
                    let host = crate::broker::app::app_host("run-1", "fixture");
                    let finite = mode.ends_with("-finite");
                    let loss = mode.ends_with("-loss");
                    if finite {
                        fs::write(root.join("defer-app-start-response"), b"").unwrap();
                        DEFER_CLIENT.with(|count| count.set(2));
                        assert_ne!(
                            app(&mut runtime, "/v1/apps/run", &run("one", "fixture")).0,
                            200
                        );
                        assert_eq!(app(&mut runtime, "/v1/apps/status", &query).0, 503);
                        assert!(runtime.fixture_has_finite_child());
                        fs::write(root.join("release-app-start-response"), b"").unwrap();
                        let deadline = Instant::now() + Duration::from_secs(10);
                        while runtime.fixture_has_finite_child() {
                            assert_eq!(runtime.poll().unwrap(), RuntimePoll::Running);
                            assert!(Instant::now() < deadline);
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        assert_eq!(app(&mut runtime, "/v1/apps/stop", &stop).0, 200);
                        assert!(
                            root.join("app-holder-eof").exists()
                                && !root.join("pi-holder-eof").exists()
                        );
                    } else {
                        for id in ["one", "two"] {
                            let answer = app(&mut runtime, "/v1/apps/run", &run(id, "fixture"));
                            assert_eq!(
                                answer,
                                (200, json!({"app":"fixture","host":host,"running":true}))
                            );
                            let after = fs::read(&path).unwrap();
                            let running_status = (
                                200,
                                json!({"app":"fixture","host":host,"running":true,"exit_code":null,"health":"healthy"}),
                            );
                            assert_eq!(
                                app(&mut runtime, "/v1/apps/run", &run(id, "fixture")),
                                running_status
                            );
                            assert_eq!(
                                app(&mut runtime, "/v1/apps/run", &run("unexpected", "fixture")).0,
                                409
                            );
                            assert_eq!(fs::read(&path).unwrap(), after);
                            assert_eq!(
                                app(&mut runtime, "/v1/apps/status", &query),
                                running_status
                            );
                            assert_eq!(
                                app(
                                    &mut runtime,
                                    "/v1/apps/logs",
                                    &json!({"app":"fixture","tail":200})
                                ),
                                (
                                    200,
                                    json!({"app":"fixture","text":"fixture output\nfixture stderr\n","truncated":false})
                                )
                            );
                            if id == "one" {
                                assert_eq!(
                                    app(&mut runtime, "/v1/apps/stop", &stop),
                                    (200, json!({"app":"fixture","stopped":true}))
                                );
                                assert_eq!(
                                    app(&mut runtime, "/v1/apps/status", &query),
                                    (
                                        200,
                                        json!({"app":"fixture","host":host,"running":false,"stopped":true})
                                    )
                                );
                            } else {
                                assert_eq!(
                                    app(&mut runtime, "/v1/apps/stop", &stop),
                                    (200, json!({"app":"fixture","stopped":true}))
                                );
                                assert_eq!(
                                    app(&mut runtime, "/v1/apps/status", &query),
                                    running_status
                                );
                                assert!(!root.join("second-app-stopped").exists());
                            }
                            let current: Value =
                                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                            for (row, receipt) in saved.iter().zip(&prior_receipts) {
                                let observed = current["resources"]
                                    .as_array()
                                    .unwrap()
                                    .iter()
                                    .find(|r| r["request_id"] == row.request_id)
                                    .unwrap();
                                assert_eq!(*observed, serde_json::to_value(row).unwrap());
                                assert_eq!(
                                    fs::read(receipts.join(row.mount_claim().unwrap())).unwrap(),
                                    *receipt
                                );
                            }
                        }
                    }
                    let mut state = if loss {
                        fs::write(root.join("app-holder-early-exit"), b"").unwrap();
                        runtime.poll().unwrap()
                    } else {
                        runtime.request_shutdown(crate::lifecycle::ShutdownReason::Requested)
                    };
                    let deadline = Instant::now() + Duration::from_secs(35);
                    while state != RuntimePoll::Complete {
                        assert_eq!(state, RuntimePoll::Running);
                        assert!(Instant::now() < deadline);
                        std::thread::sleep(Duration::from_millis(5));
                        state = runtime.poll().unwrap();
                    }
                    assert_eq!(runtime.terminal_exit_code(), Some(if loss { 1 } else { 0 }));
                    assert!(
                        std::net::TcpStream::connect_timeout(
                            &runtime.local_addr(),
                            Duration::from_millis(500)
                        )
                        .is_err()
                    );
                    assert!(!credential_file.exists() && !root.join("run/postgres.env").exists());
                    assert!(!fs::read_dir(&root).unwrap().any(|entry| {
                        entry
                            .unwrap()
                            .file_name()
                            .to_string_lossy()
                            .starts_with("container-")
                    }));
                    for marker in ["holder-eof", "browser-holder-eof", "pi-holder-eof"] {
                        assert!(root.join(marker).exists());
                    }
                    assert!(
                        root.join(if loss {
                            "app-holder-lost"
                        } else if finite {
                            "app-holder-eof"
                        } else {
                            "second-app-holder-eof"
                        })
                        .exists()
                    );
                    return;
                }
                if mode == "three-services-app-debt" {
                    f.resources.fail_next_guard_debt();
                    assert!(start_fixture_app(&mut f, &network, "app-one").is_err());
                    assert!(f.resources.is_poisoned() && f.docker.guard_owners.len() == 4);
                    assert!(!root.join("container-f.json").exists());
                    drop(f.resources);
                    f.resources = ResourceManifest::open(&root.join("run"), "run-1").unwrap();
                    assert!(!f.resources.has_unsettled_app_guard());
                    assert!(start_fixture_app(&mut f, &network, "app-two").is_err());
                } else if !normal {
                    let marker = match mode.as_str() {
                        "three-services-app-pg-parent" => "app-observation-postgres-before-parent",
                        "three-services-app-browser-barrier" => {
                            "app-observation-browser-after-barrier"
                        }
                        _ => "app-observation-postgres-before-promotion",
                    };
                    fs::write(root.join(marker), b"").unwrap();
                    assert!(start_fixture_app(&mut f, &network, "app-one").is_err());
                    assert!(f.docker.pi_attached.as_ref().unwrap().invalidated);
                    assert!(
                        f.docker.postgres_live.as_ref().unwrap().invalidated
                            && f.docker.browser_live.as_ref().unwrap().invalidated
                    );
                    let row = f
                        .resources
                        .resources()
                        .iter()
                        .find(|r| r.request_id == "app-one");
                    if mode == "three-services-app-pg-parent" {
                        assert!(row.is_none() && f.resources.has_unsettled_app_guard());
                    } else {
                        assert!(row.is_some_and(|r| r.local_reaped
                            && r.observed_id.is_some()
                            && !r.removed));
                    }
                    assert_eq!(
                        root.join("app-started").exists(),
                        mode == "three-services-app-pg-promotion"
                    );
                    fs::remove_file(root.join(marker)).unwrap();
                    assert!(start_fixture_app(&mut f, &network, "app-two").is_err());
                } else {
                    for request in ["app-one", "app-two"] {
                        assert!(child.is_in_flight() && f.docker.poll_pi_guard_health());
                        start_fixture_app(&mut f, &network, request).unwrap();
                        assert!(f.docker.app_status(&f.resources, request).unwrap().running);
                        assert_eq!(
                            f.docker.app_logs(&f.resources, request, 999).unwrap().text,
                            "fixture output\nfixture stderr\n"
                        );
                        assert_eq!(f.resources.unsettled_guard_count(), saved.len() + 1);
                        if request == "app-one" {
                            f.docker.stop_app(&mut f.resources, request).unwrap();
                            assert_eq!(f.resources.unsettled_guard_count(), saved.len());
                        }
                        for (r, receipt) in saved.iter().zip(&prior_receipts) {
                            let current = f
                                .resources
                                .resources()
                                .iter()
                                .find(|row| row.request_id == r.request_id)
                                .unwrap();
                            assert_eq!(
                                serde_json::to_vec(current).unwrap(),
                                serde_json::to_vec(r).unwrap()
                            );
                            assert_eq!(
                                fs::read(receipts.join(r.mount_claim().unwrap())).unwrap(),
                                *receipt
                            );
                        }
                        assert!(
                            !root.join("pi-holder-eof").exists()
                                && !root.join("holder-eof").exists()
                                && !root.join("browser-holder-eof").exists()
                        );
                    }
                }
                child.request_shutdown(crate::lifecycle::ShutdownReason::Requested);
                let deadline = Instant::now() + Duration::from_secs(8);
                let report = loop {
                    match child.poll() {
                        InteractivePoll::Finished(report) => break report,
                        _ => {
                            assert!(Instant::now() < deadline);
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                };
                f.docker
                    .record_pi_exit(&mut f.resources, "runtime-pi-v1", &report)
                    .unwrap();
                if normal {
                    // Reopen the durable snapshot and test the exact budget
                    // selection without any retained guard claims. The two App
                    // lifetimes include one settled history entry.
                    drop(f.resources);
                    f.resources = ResourceManifest::open(&root.join("run"), "run-1").unwrap();
                    let mut recovered = CleanupBudget::new();
                    let deadline = recovered.deadline;
                    recovered.account_for_guards(&f.resources, std::iter::empty());
                    assert_eq!(recovered.calls_left, if subset { 192 } else { 256 });
                    assert_eq!(recovered.deadline, deadline);
                }
                let before = fs::read_to_string(root.join("fixture-calls"))
                    .unwrap()
                    .lines()
                    .count();
                let result = f.docker.reconcile_resources(&mut f.resources);
                let used = fs::read_to_string(root.join("fixture-calls"))
                    .unwrap()
                    .lines()
                    .count()
                    - before;
                assert!(
                    result.is_ok() && used <= if subset { 192 } else { 256 },
                    "combined App/Pi/Browser/Postgres cleanup {result:?}, {used} calls"
                );
                eprintln!("combined App cleanup: {used} calls");
                assert!(f.resources.is_settled() && f.docker.guard_owners.is_empty());
                for marker in ["pi-holder-eof", "holder-eof"] {
                    assert!(root.join(marker).exists());
                }
                if !subset {
                    assert!(root.join("browser-holder-eof").exists());
                }
                if normal {
                    assert!(root.join("second-app-holder-eof").exists());
                } else if mode != "three-services-app-debt" {
                    assert!(root.join("app-holder-eof").exists());
                }
                assert!(!root.join("container-c.json").exists());
                credential.cleanup().unwrap();
                if let Some(files) = files.as_mut() {
                    files.cleanup().unwrap();
                }
                return;
            }
            if matches!(
                mode.as_str(),
                "app-pi-runtime"
                    | "app-pi-wait-fault"
                    | "app-pi-local-finished"
                    | "app-pi-finite-client"
            ) {
                use crate::broker::{
                    api::ApiRequest,
                    runtime::{BrokerRuntime, RuntimePoll},
                };
                let (f, network) = active_app_fixture();
                fs::write(f._dir.path().join("app-pi"), b"").unwrap();
                let shutdown = f.docker.shutdown_token();
                let (f, credential, child, result) =
                    start_pair_pi(f, &network, shutdown, false, true, None);
                result.unwrap();
                let root = f._dir.path().to_owned();
                let deadline = Instant::now() + Duration::from_secs(8);
                while !root.join("pi-started").exists() {
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(5));
                }
                let mut runtime = BrokerRuntime::guarded_poll_fixture(
                    &root,
                    f.docker,
                    f.resources,
                    credential,
                    child,
                    image(),
                    None,
                    None,
                );
                let run = |id: &str, app: &str| ApiRequest::Run {
                    request_id: id.into(),
                    app: app.into(),
                    command: vec!["fixture-program".into()],
                };
                assert_eq!(runtime.fixture_app_request(run("one", "fixture")).0, 403);
                assert!(!root.join("container-a.json").exists());
                let app_image =
                    ImmutableImageId::new(&format!("sha256:{}", "3".repeat(64))).unwrap();
                runtime.fixture_workspace_apps(network, app_image);
                if mode == "app-pi-local-finished" {
                    fs::write(root.join("pi-local-only-exit"), b"").unwrap();
                    let deadline = Instant::now() + Duration::from_secs(20);
                    loop {
                        match runtime.poll().unwrap() {
                            RuntimePoll::RecoveryRequired => break,
                            RuntimePoll::Running => {}
                            RuntimePoll::Complete => {
                                panic!("running daemon Pi was removed without closure")
                            }
                        }
                        assert!(Instant::now() < deadline);
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    assert!(root.join("pi-local-exiting").exists());
                    assert_eq!(runtime.fixture_app_request(run("one", "fixture")).0, 503);
                    assert!(!root.join("container-a.json").exists());
                    let path = root.join("container-8.json");
                    let mut observation: Value =
                        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                    assert_eq!(observation["State"]["Running"], true);
                    observation["State"]["Status"] = json!("exited");
                    observation["State"]["Running"] = json!(false);
                    fs::write(path, serde_json::to_vec(&observation).unwrap()).unwrap();
                    assert!(matches!(runtime.poll_cleanup(), RuntimePoll::Complete));
                    assert!(root.join("pi-holder-eof").exists());
                    return;
                }
                if mode == "app-pi-finite-client" {
                    fs::write(root.join("defer-app-start-response"), b"").unwrap();
                    DEFER_CLIENT.with(|count| count.set(2));
                    assert_ne!(runtime.fixture_app_request(run("one", "fixture")).0, 200);
                    assert_eq!(
                        runtime
                            .fixture_app_request(ApiRequest::AppStatus {
                                app: "fixture".into()
                            })
                            .0,
                        503
                    );
                    fs::write(root.join("release-app-start-response"), b"").unwrap();
                    let deadline = Instant::now() + Duration::from_secs(10);
                    assert!(runtime.fixture_has_finite_child());
                    while runtime.fixture_has_finite_child() {
                        assert!(matches!(runtime.poll().unwrap(), RuntimePoll::Running));
                        assert!(Instant::now() < deadline);
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    // No request polled the finite owner in the quiet loop.
                    let answer = runtime.fixture_app_request(ApiRequest::Stop {
                        request_id: "pending-stop".into(),
                        app: "fixture".into(),
                    });
                    assert_eq!(answer.0, 200, "{answer:?}");
                    assert!(
                        root.join("holder-eof").exists() && !root.join("pi-holder-eof").exists()
                    );
                    let mut state =
                        runtime.request_shutdown(crate::lifecycle::ShutdownReason::Requested);
                    let deadline = Instant::now() + Duration::from_secs(20);
                    while !matches!(state, RuntimePoll::Complete) {
                        assert!(matches!(state, RuntimePoll::Running));
                        assert!(Instant::now() < deadline);
                        std::thread::sleep(Duration::from_millis(5));
                        state = runtime.poll().unwrap();
                    }
                    assert!(root.join("pi-holder-eof").exists());
                    return;
                }
                if mode == "app-pi-wait-fault" {
                    runtime.fixture_pi_wait_failure();
                    // A retained wait-faulted local child must not authorize
                    // a new App despite the daemon still reporting Pi running.
                    let answer = runtime.fixture_app_request(run("one", "fixture"));
                    assert_eq!(
                        answer.0, 503,
                        "faulted local owner admitted App: {answer:?}"
                    );
                    assert!(!root.join("container-a.json").exists());
                    assert!(
                        root.join("container-8.json").exists()
                            && !root.join("pi-holder-eof").exists()
                    );
                    fs::write(root.join("pi-fixture-exit"), b"").unwrap();
                    let deadline = Instant::now() + Duration::from_secs(20);
                    loop {
                        match runtime.poll().unwrap() {
                            RuntimePoll::Complete => break,
                            RuntimePoll::Running => {}
                            RuntimePoll::RecoveryRequired => {
                                panic!("unexpected wait-fault recovery")
                            }
                        }
                        assert!(Instant::now() < deadline);
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    assert_eq!(runtime.terminal_exit_code(), Some(1));
                    assert!(
                        root.join("pi-holder-eof").exists()
                            && !root.join("container-c.json").exists()
                    );
                    return;
                }
                let build = runtime.fixture_app_request(ApiRequest::Build {
                    request_id: "build-other".into(),
                    app: "other".into(),
                    dockerfile: "Dockerfile".into(),
                    context: ".".into(),
                });
                assert_eq!(build.0, 422);
                assert_eq!(build.1["detail"], "WorktreeAdmission");
                assert_eq!(runtime.fixture_app_request(run("other", "other")).0, 404);
                for id in ["one", "two"] {
                    let answer = runtime.fixture_app_request(run(id, "fixture"));
                    assert_eq!(answer.0, 200, "{answer:?}");
                    assert_eq!(answer.1["running"], true);
                    let status = runtime.fixture_app_request(ApiRequest::AppStatus {
                        app: "fixture".into(),
                    });
                    assert_eq!((status.0, status.1["running"].as_bool()), (200, Some(true)));
                    let logs = runtime.fixture_app_request(ApiRequest::Logs {
                        app: "fixture".into(),
                        tail: 200,
                    });
                    assert_eq!(logs.0, 200);
                    assert_eq!(logs.1["text"], "fixture output\nfixture stderr\n");
                    assert!(matches!(runtime.poll().unwrap(), RuntimePoll::Running));
                    if id == "one" {
                        assert_eq!(
                            runtime
                                .fixture_app_request(ApiRequest::Stop {
                                    request_id: "stop-one".into(),
                                    app: "fixture".into()
                                })
                                .0,
                            200
                        );
                        assert!(
                            root.join("holder-eof").exists()
                                && !root.join("pi-holder-eof").exists()
                        );
                    }
                }
                // The second App's actual held client exits. Ready polling
                // must stop Pi, reconcile both owners, and report a fault.
                fs::write(root.join("browser-holder-early-exit"), b"").unwrap();
                let deadline = Instant::now() + Duration::from_secs(25);
                loop {
                    match runtime.poll().unwrap() {
                        RuntimePoll::Complete => break,
                        RuntimePoll::Running => {}
                        RuntimePoll::RecoveryRequired => panic!("unexpected app runtime recovery"),
                    }
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert_eq!(runtime.terminal_exit_code(), Some(1));
                assert!(root.join("holder-lost").exists() && root.join("pi-holder-eof").exists());
                assert!(
                    !root.join("container-c.json").exists()
                        && !root.join("credential/broker-client.json").exists()
                );
                assert_eq!(runtime.fixture_app_request(run("after", "fixture")).0, 503);
                return;
            }
            if matches!(
                mode.as_str(),
                "app-pi"
                    | "app-pi-cleanup"
                    | "app-pi-debt-failure"
                    | "app-pi-receipt"
                    | "app-pi-shape"
                    | "app-pi-late"
            ) {
                let (f, network) = active_app_fixture();
                fs::write(f._dir.path().join("app-pi"), b"").unwrap();
                let (mut f, mut credential, mut child, result) =
                    start_pair_pi(f, &network, Shutdown::new(), false, true, None);
                result.unwrap();
                let root = f._dir.path().to_owned();
                let deadline = Instant::now() + Duration::from_secs(8);
                while !root.join("pi-started").exists() {
                    assert!(Instant::now() < deadline);
                    assert!(child.is_in_flight());
                    std::thread::sleep(Duration::from_millis(5));
                }
                let pi_row = f
                    .resources
                    .resources()
                    .iter()
                    .find(|r| r.request_id == "runtime-pi-v1")
                    .unwrap()
                    .clone();
                let receipt = root
                    .join("account/.pithos-worktree-admission-v1/registry/uses/receipts")
                    .join(pi_row.mount_claim().unwrap());
                let saved_receipt = fs::read(&receipt).unwrap();
                let saved_pi = serde_json::to_vec(&pi_row).unwrap();
                let debt = f.resources.pi_guard().unwrap().clone();
                assert!(
                    f.resources
                        .is_settled_except_app_predecessors(LiveServiceDebts {
                            pi: Some(&debt),
                            ..Default::default()
                        })
                );
                assert!(
                    !f.resources
                        .is_settled_except_app_predecessors(LiveServiceDebts::default())
                );
                assert!(
                    !f.resources
                        .is_settled_except_services_with_siblings(LiveServiceDebts {
                            pi: Some(&debt),
                            ..Default::default()
                        })
                );
                let mut other = debt.clone();
                other.holder_claim = "0".repeat(64);
                assert!(
                    !f.resources
                        .is_settled_except_app_predecessors(LiveServiceDebts {
                            pi: Some(&other),
                            ..Default::default()
                        })
                );
                if mode == "app-pi-debt-failure" {
                    f.resources.fail_next_guard_debt();
                    assert!(start_fixture_app(&mut f, &network, "app-one").is_err());
                    assert!(f.resources.is_poisoned() && f.docker.guard_owners.len() == 2);
                    assert!(!root.join("container-a.json").exists());
                    drop(f.resources);
                    f.resources = ResourceManifest::open(&root.join("run"), "run-1").unwrap();
                    assert!(!f.resources.has_unsettled_app_guard());
                    assert!(start_fixture_app(&mut f, &network, "app-two").is_err());
                } else if matches!(mode.as_str(), "app-pi-receipt" | "app-pi-shape") {
                    let state_path = root.join("container-8.json");
                    let before = fs::read(&state_path).unwrap();
                    if mode == "app-pi-receipt" {
                        fs::remove_file(&receipt).unwrap();
                    } else {
                        let mut paused: Value = serde_json::from_slice(&before).unwrap();
                        paused["State"]["Paused"] = json!(true);
                        fs::write(&state_path, serde_json::to_vec(&paused).unwrap()).unwrap();
                    }
                    assert!(start_fixture_app(&mut f, &network, "app-one").is_err());
                    assert!(f.docker.pi_attached.as_ref().unwrap().invalidated);
                    assert!(
                        !f.resources.has_unsettled_app_guard()
                            && !root.join("container-a.json").exists()
                    );
                    if mode == "app-pi-receipt" {
                        fs::write(&receipt, &saved_receipt).unwrap();
                        fs::set_permissions(&receipt, fs::Permissions::from_mode(0o600)).unwrap();
                    } else {
                        fs::write(&state_path, before).unwrap();
                    }
                    assert!(start_fixture_app(&mut f, &network, "app-two").is_err());
                } else if mode == "app-pi-late" {
                    fs::write(root.join("app-pi-late-observation"), b"").unwrap();
                    assert!(start_fixture_app(&mut f, &network, "app-one").is_err());
                    let app = f
                        .resources
                        .resources()
                        .iter()
                        .find(|r| r.request_id == "app-one")
                        .unwrap();
                    assert!(app.observed_id.is_some() && app.local_reaped && !app.removed);
                    assert!(
                        !root.join("app-started").exists()
                            && f.docker.pi_attached.as_ref().unwrap().invalidated
                    );
                    fs::remove_file(root.join("app-pi-late-observation")).unwrap();
                    f.docker.stop_app(&mut f.resources, "app-one").unwrap();
                    assert!(start_fixture_app(&mut f, &network, "app-two").is_err());
                    assert_eq!(fs::read(&receipt).unwrap(), saved_receipt);
                    assert!(!root.join("pi-holder-eof").exists());
                } else {
                    let live = f.docker.pi_attached.take().unwrap();
                    assert!(start_fixture_app(&mut f, &network, "saved-only").is_err());
                    assert!(!f.resources.has_unsettled_app_guard());
                    f.docker.pi_attached = Some(live);
                    for request in ["app-one", "app-two"] {
                        assert!(child.is_in_flight() && f.docker.poll_pi_guard_health());
                        start_fixture_app(&mut f, &network, request).unwrap();
                        assert!(f.docker.app_status(&f.resources, request).unwrap().running);
                        assert!(start_fixture_app(&mut f, &network, "blocked-active-app").is_err());
                        assert_eq!(
                            f.docker.app_logs(&f.resources, request, 999).unwrap().text,
                            "fixture output\nfixture stderr\n"
                        );
                        if mode == "app-pi-cleanup" {
                            if request == "app-two" {
                                break;
                            }
                            fs::write(root.join("stop-noeffect"), b"").unwrap();
                            assert!(f.docker.stop_app(&mut f.resources, request).is_err());
                            assert!(
                                f.docker.app_mount_use.is_some() && f.docker.pi_mount_use.is_some()
                            );
                            let path = root.join("container-d.json");
                            let mut closed: Value =
                                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
                            closed["State"]["Status"] = json!("exited");
                            closed["State"]["Running"] = json!(false);
                            fs::write(path, serde_json::to_vec(&closed).unwrap()).unwrap();
                            fs::remove_file(root.join("stop-noeffect")).unwrap();
                        }
                        f.docker.stop_app(&mut f.resources, request).unwrap();
                        assert_eq!(fs::read(&receipt).unwrap(), saved_receipt);
                        assert_eq!(
                            f.docker.pi_mount_use.as_ref().unwrap().1.claim(),
                            pi_row.mount_claim().unwrap()
                        );
                        assert_eq!(
                            serde_json::to_vec(
                                f.resources
                                    .resources()
                                    .iter()
                                    .find(|r| r.request_id == "runtime-pi-v1")
                                    .unwrap()
                            )
                            .unwrap(),
                            saved_pi
                        );
                        assert!(
                            !root.join("pi-holder-eof").exists()
                                && root.join("container-8.json").exists()
                        );
                    }
                    if mode == "app-pi" {
                        fs::write(root.join("network-observation-failure"), b"").unwrap();
                        assert!(start_fixture_app(&mut f, &network, "network-failure").is_err());
                        fs::remove_file(root.join("network-observation-failure")).unwrap();
                        assert!(
                            f.docker.pi_attached.as_ref().unwrap().invalidated,
                            "failed owned network observation must invalidate Pi attach proof"
                        );
                        assert!(start_fixture_app(&mut f, &network, "restored-network").is_err());
                        assert!(!f.resources.has_unsettled_app_guard());
                    }
                }
                child.request_shutdown(crate::lifecycle::ShutdownReason::Requested);
                let deadline = Instant::now() + Duration::from_secs(8);
                let report = loop {
                    match child.poll() {
                        InteractivePoll::Finished(report) => break report,
                        _ => {
                            assert!(Instant::now() < deadline);
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                };
                f.docker
                    .record_pi_exit(&mut f.resources, "runtime-pi-v1", &report)
                    .unwrap();
                f.docker.reconcile_resources(&mut f.resources).unwrap();
                assert!(f.resources.is_settled() && root.join("pi-holder-eof").exists());
                if mode == "app-pi-cleanup" {
                    assert!(root.join("second-app-holder-eof").exists());
                }
                if mode == "app-pi-debt-failure" {
                    assert!(f.docker.guard_owners.is_empty());
                    assert!(f.resources.guard(GuardParentKind::Pi).unwrap().settled);
                }
                assert!(!root.join("container-c.json").exists());
                credential.cleanup().unwrap();
                return;
            }
            if matches!(
                mode.as_str(),
                "browser-pair"
                    | "browser-pair-loss"
                    | "postgres-pair"
                    | "postgres-pair-loss"
                    | "three-services"
                    | "three-services-pg-loss"
                    | "three-services-browser-loss"
            ) {
                use crate::broker::runtime::{BrokerRuntime, RuntimePoll};
                let loss = mode.ends_with("-loss");
                let combined = mode.starts_with("three-services");
                let browser_loss = mode == "three-services-browser-loss";
                let postgres = combined || mode.starts_with("postgres-");
                let early_exit = if mode == "three-services-pg-loss" {
                    "postgres-holder-early-exit"
                } else {
                    "browser-holder-early-exit"
                };
                let (f, credential, child, result, files) = if postgres {
                    let (mut f, network, files, started) =
                        active_postgres_fixture_on_network(if combined {
                            "combined-services"
                        } else {
                            "ok"
                        });
                    started.unwrap();
                    if combined {
                        start_fixture_browser(&mut f, &network, "ok").unwrap();
                    }
                    let (f, credential, child, result) =
                        start_pair_pi(f, &network, Shutdown::new(), false, loss, None);
                    (f, credential, child, result, Some(files))
                } else {
                    let (f, credential, child, result) =
                        active_browser_pi_pair_fixture(Shutdown::new(), false, loss);
                    (f, credential, child, result, None)
                };
                result.unwrap();
                let root = f._dir.path();
                let mut runtime = BrokerRuntime::guarded_poll_fixture(
                    root,
                    f.docker,
                    f.resources,
                    credential,
                    child,
                    image(),
                    files,
                    None,
                );
                let deadline = Instant::now() + Duration::from_secs(if combined { 32 } else { 20 });
                loop {
                    if loss && root.join("pi-started").exists() && !root.join(early_exit).exists() {
                        fs::write(root.join(early_exit), b"").unwrap();
                    }
                    match runtime.poll().unwrap() {
                        RuntimePoll::Complete => break,
                        RuntimePoll::Running => {}
                        RuntimePoll::RecoveryRequired => panic!("unexpected combined recovery"),
                    };
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert_eq!(runtime.terminal_exit_code(), Some(if loss { 1 } else { 0 }));
                assert!(
                    root.join("pi-holder-eof").exists()
                        && root
                            .join(if postgres {
                                "postgres-stopped"
                            } else {
                                "browser-stopped"
                            })
                            .exists()
                );
                assert!(!root.join("run/postgres.env").exists());
                assert_eq!(root.join("holder-lost").exists(), loss && !browser_loss);
                assert_eq!(root.join("holder-eof").exists(), !loss || browser_loss);
                if combined {
                    assert!(root.join("browser-stopped").exists());
                    assert_eq!(root.join("browser-holder-lost").exists(), browser_loss);
                    assert_eq!(root.join("browser-holder-eof").exists(), !browser_loss);
                    for id in ['e', '4', '5'] {
                        assert!(!root.join(format!("container-{id}.json")).exists());
                    }
                }
                for id in ['a', 'b', 'c', 'd', '6', '7', '8'] {
                    assert!(!root.join(format!("container-{id}.json")).exists());
                }
                assert!(!root.join("credential/broker-client.json").exists());
                return;
            }
            if mode != "1" {
                let loss = matches!(mode.as_str(), "guarded-loss" | "guarded-runtime-loss");
                let (mut f, mut credential, mut child, result) =
                    guarded_pi_fixture(Shutdown::new(), loss);
                result.unwrap();
                let root = f._dir.path();
                let deadline = Instant::now() + Duration::from_secs(8);
                if mode == "guarded-runtime-loss" {
                    use crate::broker::runtime::{BrokerRuntime, RuntimePoll};
                    let mut runtime = BrokerRuntime::guarded_poll_fixture(
                        root,
                        f.docker,
                        f.resources,
                        credential,
                        child,
                        image(),
                        None,
                        None,
                    );
                    loop {
                        if root.join("pi-started").exists()
                            && !root.join("holder-early-exit").exists()
                        {
                            fs::write(root.join("holder-early-exit"), b"").unwrap();
                        }
                        match runtime.poll().unwrap() {
                            RuntimePoll::Complete => break,
                            RuntimePoll::Running => {}
                            RuntimePoll::RecoveryRequired => panic!("unexpected recovery"),
                        };
                        assert!(Instant::now() < deadline);
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    assert!(root.join("holder-lost").exists());
                    assert_eq!(
                        runtime.terminal_exit_code(),
                        Some(1),
                        "guard loss cannot publish a clean cancellation exit"
                    );
                    assert!(root.join("removed-a").exists() && root.join("removed-d").exists());
                    assert!(!root.join("credential/broker-client.json").exists());
                    return;
                }
                let mut lost = false;
                let report = loop {
                    if loss
                        && root.join("pi-started").exists()
                        && !root.join("holder-early-exit").exists()
                    {
                        fs::write(root.join("holder-early-exit"), b"").unwrap();
                    }
                    if !f.docker.poll_pi_guard_health() {
                        assert!(loss);
                        lost = true;
                        child.request_shutdown(crate::lifecycle::ShutdownReason::Requested);
                    }
                    match child.poll() {
                        InteractivePoll::Finished(report) => break report,
                        _ => {
                            assert!(Instant::now() < deadline);
                            std::thread::sleep(Duration::from_millis(5));
                        }
                    }
                };
                assert_eq!(lost, loss);
                assert!(!root.join("removed-a").exists());
                assert!(!root.join("holder-eof").exists());
                f.docker
                    .record_pi_exit(&mut f.resources, "runtime-pi-v1", &report)
                    .unwrap();
                f.docker.reconcile_resources(&mut f.resources).unwrap();
                assert!(f.resources.is_settled());
                assert_eq!(
                    f.resources
                        .records()
                        .iter()
                        .find(|j| j.request_id() == "runtime-pi-v1")
                        .unwrap()
                        .state(),
                    if loss {
                        State::Failed
                    } else {
                        State::Succeeded
                    }
                );
                assert!(root.join("removed-a").exists() && root.join("removed-d").exists());
                assert_eq!(root.join("holder-eof").exists(), !loss);
                credential.cleanup().unwrap();
                return;
            }
            let (mut f, r, pending) = active_created_fixture();
            let claim = pending.claim().to_owned();
            let root = f._dir.path();
            f.docker.pi_mount_use = Some((r.name.clone(), pending));
            let mut child =
                InteractiveChild::new(InteractiveLimits::default(), Shutdown::new()).unwrap();
            f.docker
                .start_pi_child(&mut f.resources, &mut child, r, vec!["run".into()], None)
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            let report = loop {
                match child.poll() {
                    InteractivePoll::Finished(report) => break report,
                    _ => {
                        assert!(Instant::now() < deadline);
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
            };
            f.docker
                .record_pi_exit(&mut f.resources, "pi", &report)
                .unwrap();
            f.docker.reconcile_probes(&mut f.resources).unwrap();
            assert_eq!(f.resources.records()[0].state(), State::Succeeded);
            assert!(root.join("attached").exists());
            assert!(f.resources.is_settled());
            assert!(
                !root
                    .join("account")
                    .join(crate::worktree_trust::transition::ACTIVE_CONTROL_DIR)
                    .join("registry/uses")
                    .join(claim)
                    .exists()
            );
            return;
        }
        // Exercise InteractiveChild with a real isolated foreground terminal,
        // without mutating the developer account's admission state.
        for mode in [
            "1",
            "guarded",
            "guarded-loss",
            "guarded-runtime-loss",
            "browser-pair",
            "browser-pair-loss",
            "postgres-pair",
            "postgres-pair-loss",
            "three-services",
            "three-services-pg-loss",
            "three-services-browser-loss",
            "three-services-app",
            "three-services-app-api",
            "three-services-app-api-finite",
            "three-services-app-api-loss",
            "three-services-app-postgres-only",
            "three-services-app-browser-only",
            "three-services-app-pg-parent",
            "three-services-app-browser-barrier",
            "three-services-app-pg-promotion",
            "three-services-app-debt",
            "app-pi",
            "app-pi-cleanup",
            "app-pi-debt-failure",
            "app-pi-receipt",
            "app-pi-shape",
            "app-pi-late",
            "app-pi-runtime",
            "app-pi-wait-fault",
            "app-pi-local-finished",
            "app-pi-finite-client",
            "managed-home-final",
            "managed-home-create-barrier",
            "managed-home-attach-barrier",
            "managed-home-guard-barrier",
            "managed-home-before-guard-attach",
            "managed-home-before-guard-rules",
            "managed-home-before-parent",
            "managed-home-before-link",
            "managed-home-guard-removal-open",
            "managed-home-report-barrier",
            "managed-home-local-guard-reap",
            "managed-home-cleanup-barrier",
            "managed-home-cleanup-observed",
            "managed-home-loss",
            "managed-home-guard-loss",
            "managed-home-rm-noeffect",
        ] {
            let (mut master, mut slave) = (-1, -1);
            // SAFETY: valid descriptor output slots, no optional output storage.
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
            // SAFETY: successful openpty returned new owned descriptors.
            let (mut master_file, slave_file) =
                unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
            for fd in [master, slave] {
                assert_ne!(
                    unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
                    -1
                );
            }
            assert_ne!(
                unsafe { libc::fcntl(master, libc::F_SETFL, libc::O_NONBLOCK) },
                -1
            );
            let mut command = Command::new(std::env::current_exe().unwrap());
            command.args(["--exact", "docker::managed::probes::tests::active_managed_pi_attaches_exact_id_and_settles_after_real_local_reap", "--nocapture"]).env(MODE,mode).stdin(slave_file.try_clone().unwrap()).stdout(slave_file.try_clone().unwrap()).stderr(slave_file);
            // SAFETY: child uses only async-signal-safe session/terminal calls.
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let mut child = command.spawn().unwrap();
            let deadline = Instant::now()
                + Duration::from_secs(if mode.starts_with("three-services") {
                    65
                } else if mode.contains("-pair")
                    || mode.starts_with("app-pi")
                    || mode.starts_with("managed-home-")
                {
                    40
                } else {
                    15
                });
            let mut output = Vec::new();
            loop {
                let mut bytes = [0; 4096];
                for _ in 0..16 {
                    match master_file.read(&mut bytes) {
                        Ok(0) => break,
                        Ok(n) => output.extend_from_slice(&bytes[..n]),
                        Err(e)
                            if e.kind() == io::ErrorKind::WouldBlock
                                || e.raw_os_error() == Some(libc::EIO) =>
                        {
                            break;
                        }
                        Err(e) => panic!("PTY read: {e}"),
                    }
                }
                assert!(output.len() < 128 * 1024);
                if let Some(status) = child.try_wait().unwrap() {
                    assert!(status.success(), "{}", String::from_utf8_lossy(&output));
                    break;
                }
                if Instant::now() >= deadline {
                    unsafe {
                        libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
                    }
                    child.wait().unwrap();
                    panic!("PTY fixture deadline: {}", String::from_utf8_lossy(&output));
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    #[test]
    fn active_pi_writable_common_excludes_private_control_and_auxiliary_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let workspace = root.join("linked");
        let common = root.join("primary/.git");
        let control = common.join("private-state");
        let credential = root.join("client.json");
        fs::create_dir(&workspace).unwrap();
        fs::create_dir_all(&control).unwrap();
        fs::write(&credential, b"{}").unwrap();
        let layout = crate::docker::workspace::PiBinds::new(&workspace, Some(&common)).unwrap();
        let plan = PiMountPlan::new(layout, credential.to_str().unwrap(), None, None, None, None);
        plan.protect_writable_sources(&[]).unwrap();
        assert!(plan.protect_writable_sources(&[&control]).is_err());
        let alias = root.join("private-alias");
        std::os::unix::fs::symlink(&control, &alias).unwrap();
        assert!(plan.protect_writable_sources(&[&alias]).is_err());
        let aux = control.join("client.json");
        fs::write(&aux, b"{}").unwrap();
        let plan = PiMountPlan::new(layout, aux.to_str().unwrap(), None, None, None, None);
        assert!(plan.protect_writable_sources(&[]).is_err());
    }

    #[test]
    fn managed_pi_bind_plan_contains_all_selected_sources_and_modes() {
        let layout = crate::docker::workspace::PiBinds::new(
            Path::new("/src/api-a"),
            Some(Path::new("/src/api/.git")),
        )
        .unwrap();
        let browser = PiBrowserSpec {
            client_source: "/private/client.json".into(),
            skills_source: "/private/skills".into(),
        };
        let plan = PiMountPlan::new(
            layout,
            "/private/credential",
            Some(&browser),
            Some("/private/extension"),
            Some("/private/extensions.list"),
            Some("/private/search.sock"),
        );
        assert_eq!(
            plan.binds().collect::<Vec<_>>(),
            vec![
                ("/src/api-a", "/src/api-a", false),
                ("/src/api/.git", "/src/api/.git", false),
                (
                    "/private/credential",
                    "/run/pithos-broker/client.json",
                    true
                ),
                ("/private/client.json", PI_BROWSER_CLIENT, true),
                ("/private/skills", PI_BROWSER_SKILLS, true),
                ("/private/extension", PI_EXTENSION, true),
                ("/private/extensions.list", PI_EXTENSIONS_LIST, true),
                (
                    "/private/search.sock",
                    crate::web_search::SOCKET_TARGET,
                    true
                ),
            ]
        );
    }

    #[test]
    fn managed_shared_git_requires_the_exact_recorded_mount_in_both_inventories() {
        let mut operation = json!({"kind":"pi", "home_volume":"pi-home", "workspace":"/src/api-a", "shared_git":"/src/api/.git", "credential_source":"/credential", "host_access":"offline"});
        let resource = |operation: &Value| {
            serde_json::from_value::<Resource>(json!({
            "request_id":"p", "digest":"unused", "selection":"unused", "daemon_id":"unused", "name":"unused", "labels":{}, "image":"unused",
            "spec":{"image":"unused","uid":501,"gid":20,"operation":operation,"program_digest":"unused"},
            "observed_id":null,"local_reaped":false,"removed":false,"indeterminate":false
        })).unwrap()
        };
        let actual = json!([
            {"Type":"volume","Name":"pi-home","Destination":"/home/pi","RW":true,"Driver":"local","Propagation":""},
            {"Type":"bind","Source":"/src/api-a","Destination":"/src/api-a","RW":true,"Propagation":"rprivate"},
            {"Type":"bind","Source":"/credential","Destination":"/run/pithos-broker/client.json","RW":false,"Propagation":"rprivate"},
            {"Type":"bind","Source":"/src/api/.git","Destination":"/src/api/.git","RW":true,"Propagation":"rprivate"}
        ]);
        let configured = json!([
            {"Type":"volume","Source":"pi-home","Target":"/home/pi","VolumeOptions":{"NoCopy":true}},
            {"Type":"bind","Source":"/src/api-a","Target":"/src/api-a"},
            {"Type":"bind","Source":"/credential","Target":"/run/pithos-broker/client.json","ReadOnly":true},
            {"Type":"bind","Source":"/src/api/.git","Target":"/src/api/.git"}
        ]);
        let r = resource(&operation);
        assert!(mounts_match(&r, &actual, &configured));
        for (key, value) in [
            ("Source", json!("/src/other/.git")),
            ("RW", json!(false)),
            ("Destination", json!("/src/api")),
        ] {
            let mut changed = actual.clone();
            changed[3][key] = value;
            assert!(!mounts_match(&r, &changed, &configured));
        }
        let mut changed = configured.clone();
        changed[3]["Source"] = json!("/src/other/.git");
        assert!(!mounts_match(&r, &actual, &changed));
        // The approved primary uses the same two exact mounts, with the Git
        // directory nested at its original location rather than external.
        operation["workspace"] = "/src/api".into();
        let mut primary_actual = actual.clone();
        primary_actual[1]["Source"] = "/src/api".into();
        primary_actual[1]["Destination"] = "/src/api".into();
        let mut primary_configured = configured.clone();
        primary_configured[1]["Source"] = "/src/api".into();
        primary_configured[1]["Target"] = "/src/api".into();
        assert!(mounts_match(
            &resource(&operation),
            &primary_actual,
            &primary_configured
        ));
        operation.as_object_mut().unwrap().remove("shared_git");
        assert!(!mounts_match(
            &resource(&operation),
            &primary_actual,
            &primary_configured
        ));
    }

    #[test]
    fn home_rejection_reads_only_exact_fixed_reason_lines() {
        assert_eq!(
            HomeRejection::parse(b"home requires explicit migration: special-file\n"),
            Some(HomeRejection::SpecialFile)
        );
        assert_eq!(
            HomeRejection::parse(b"home requires explicit migration: owner\n"),
            Some(HomeRejection::Owner)
        );
        for stderr in [
            &b"home requires explicit migration\n"[..],
            b"home requires explicit migration: special-file",
            b"home requires explicit migration: /home/pi/secret\n",
            b"home requires explicit migration: owner\nextra\n",
            b"",
        ] {
            assert_eq!(HomeRejection::parse(stderr), None, "{stderr:?}");
        }
    }

    #[test]
    fn fixed_account_script_checks_real_effective_permissions() {
        // Only image-path/NSS boundaries are redirected. The exact production
        // program executes in isolated Python and access(2) checks real files.
        let harness = r#"
import builtins, grp, os, pwd, sys
script, root = sys.argv[1:]
uid, gid = os.geteuid(), os.getegid()
real_open, real_access = builtins.open, os.access
isdir, isfile, lexists = os.path.isdir, os.path.isfile, os.path.lexists
builtins.open = lambda p, *a, **k: real_open(root+p, *a, **k)
os.path.isdir = lambda p: isdir(root+p)
os.path.isfile = lambda p: isfile(root+p)
os.path.lexists = lambda p: lexists(root+p)
def access(p, mode, *, effective_ids=False):
    assert effective_ids and mode == os.R_OK | os.X_OK
    return real_access(root+p, mode, effective_ids=effective_ids)
os.access = access
account = pwd.struct_passwd(('pi','x',uid,gid,'','/home/pi','/bin/bash'))
pwd.getpwnam = lambda name: account
pwd.getpwuid = lambda value: account
grp.getgrgid = lambda value: grp.struct_group(('pi','x',gid,[]))
# The container drops supplementary groups; a macOS host user keeps several.
os.getgroups = lambda: [gid]
sys.argv = ['probe', str(uid), str(gid)]
exec(compile(script, '<fixed-account>', 'exec'))
"#;
        let identity = HostIdentity::effective().unwrap();
        for case in [
            "readonly-home",
            "unreadable-node",
            "nonexecutable-pi",
            "unsearchable-home",
            "missing-home",
            "bad-passwd",
            "duplicate-account",
            "oversize-passwd",
            "supplementary-membership",
            "broken-rustup",
        ] {
            let root = tempfile::tempdir().unwrap();
            for dir in [
                "etc",
                "home/pi",
                "opt/pi-npm/bin",
                "opt/cargo/bin",
                "usr/bin",
                "bin",
            ] {
                fs::create_dir_all(root.path().join(dir)).unwrap();
            }
            for tool in [
                "opt/pi-npm/bin/pi",
                "usr/bin/node",
                "bin/bash",
                "usr/bin/git",
                "usr/bin/python3",
            ] {
                let path = root.path().join(tool);
                fs::write(&path, b"fixture").unwrap();
                fs::set_permissions(&path, fs::Permissions::from_mode(0o500)).unwrap();
            }
            let passwd = format!(
                "pi:x:{}:{}::/home/pi:/bin/bash\n",
                identity.uid(),
                identity.gid()
            );
            fs::write(root.path().join("etc/passwd"), &passwd).unwrap();
            fs::write(
                root.path().join("etc/group"),
                format!("pi:x:{}:\n", identity.gid()),
            )
            .unwrap();
            let home = root.path().join("home/pi");
            match case {
                "readonly-home" => {
                    fs::set_permissions(&home, fs::Permissions::from_mode(0o500)).unwrap()
                }
                "unreadable-node" => fs::set_permissions(
                    root.path().join("usr/bin/node"),
                    fs::Permissions::from_mode(0o100),
                )
                .unwrap(),
                "nonexecutable-pi" => fs::set_permissions(
                    root.path().join("opt/pi-npm/bin/pi"),
                    fs::Permissions::from_mode(0o400),
                )
                .unwrap(),
                "unsearchable-home" => {
                    fs::set_permissions(&home, fs::Permissions::from_mode(0o400)).unwrap()
                }
                "missing-home" => fs::remove_dir(&home).unwrap(),
                "bad-passwd" => fs::write(root.path().join("etc/passwd"), "malformed").unwrap(),
                "duplicate-account" => {
                    fs::write(root.path().join("etc/passwd"), passwd.repeat(2)).unwrap()
                }
                "oversize-passwd" => {
                    fs::write(root.path().join("etc/passwd"), "x".repeat(65537)).unwrap()
                }
                "supplementary-membership" => fs::write(
                    root.path().join("etc/group"),
                    format!(
                        "pi:x:{}:\nextra:x:{}:pi\n",
                        identity.gid(),
                        identity.gid() + 1
                    ),
                )
                .unwrap(),
                "broken-rustup" => {
                    std::os::unix::fs::symlink("missing", root.path().join("opt/cargo/bin/rustup"))
                        .unwrap()
                }
                _ => unreachable!(),
            }
            let output = Command::new("/usr/bin/python3")
                .env_clear()
                .env("HOME", "/home/pi")
                .env("USER", "pi")
                .env("LOGNAME", "pi")
                .args(["-I", "-S", "-c", harness, ACCOUNT])
                .arg(root.path())
                .output()
                .unwrap();
            assert_eq!(output.status.success(), case == "readonly-home", "{case}");
            assert!(
                output.stdout.is_empty() && output.stderr.is_empty(),
                "{case}"
            );
            if home.exists() {
                fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
            }
        }
    }

    #[test]
    fn cleanup_budget_reserves_shutdown_and_caps_all_calls() {
        let base = ManagedDocker::default_limits();
        let mut budget = CleanupBudget::new();
        for _ in 0..128 {
            assert!(budget.limits(base).is_ok());
        }
        assert!(budget.limits(base).is_err());
        let mut budget = CleanupBudget::new();
        budget.deadline = std::time::Instant::now() + Duration::from_secs(2);
        assert!(budget.limits(base).unwrap().runtime < Duration::from_secs(1));
        budget.deadline = std::time::Instant::now();
        assert!(budget.limits(base).is_err());
    }

    #[test]
    fn cancellation_at_intent_boundary_writes_nothing() {
        let shutdown = Shutdown::new();
        let mut f = fixture(shutdown.clone());
        INTENT.set(Some(Box::new(move || {
            shutdown.request(crate::lifecycle::ShutdownReason::Requested)
        })));
        assert!(
            f.docker
                .probe_account(
                    &mut f.resources,
                    "account-1",
                    &image(),
                    HostIdentity::effective().unwrap()
                )
                .is_err()
        );
        assert!(
            f.resources.records().is_empty(),
            "known cancellation still published intent"
        );
        assert!(f.resources.is_settled());
        assert!(!f.docker.has_child());
    }

    #[test]
    fn local_reap_evidence_cannot_transfer_to_another_manifest_request() {
        let mut f = fixture(Shutdown::new());
        let run = f._dir.path().join("run");
        SPAWN.set(Some(Box::new(move |command| {
            *command = Command::new("/nonexistent/pithos-probe-executable");
            // Fail publication after durable intent, preserving the adapter's
            // outstanding local association for recovery.
            fs::rename(run.join("resources.json"), run.join("saved-resources.json")).unwrap();
            fs::create_dir(run.join("resources.json")).unwrap();
        })));
        assert!(
            f.docker
                .probe_account(
                    &mut f.resources,
                    "account-1",
                    &image(),
                    HostIdentity::effective().unwrap()
                )
                .is_err()
        );
        assert!(!f.resources.is_settled());
        assert!(!f.docker.has_child());
        let path = f._dir.path().join("other-run");
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        let mut other = ResourceManifest::open(&path, "run-2").unwrap();
        let mut r = f.resources.resources()[0].clone();
        r.name = format!("pithos-probe-{}", "f".repeat(32));
        r.labels = Resource::labels("run-2", &r.request_id, &r.name);
        other.begin(r).unwrap();
        assert!(f.docker.reconcile_probes(&mut other).is_err());
        assert!(
            !other.resources()[0].local_reaped,
            "another manifest borrowed local reap evidence by request ID"
        );
        assert!(f.docker.active_probe.is_some());
    }

    #[test]
    fn known_start_failures_do_not_invent_daemon_debt() {
        for cancel in [false, true] {
            let shutdown = Shutdown::new();
            let mut f = fixture(shutdown.clone());
            SPAWN.set(Some(Box::new(move |command| {
                if cancel {
                    shutdown.request(crate::lifecycle::ShutdownReason::Requested);
                } else {
                    *command = Command::new("/nonexistent/pithos-probe-executable");
                }
            })));
            assert!(
                f.docker
                    .probe_account(
                        &mut f.resources,
                        "account-1",
                        &image(),
                        HostIdentity::effective().unwrap()
                    )
                    .is_err()
            );
            assert!(
                f.resources.is_settled(),
                "known no-spawn left uncertain daemon debt (cancel={cancel})"
            );
            assert!(!f.docker.has_child());
            assert_eq!(f.resources.records()[0].state(), State::Failed);
            let file = f._dir.path().join("run/resources.json");
            let v: Value = serde_json::from_slice(&fs::read(file).unwrap()).unwrap();
            assert_eq!(v["resources"][0]["not_spawned"], true);
            assert_eq!(v["resources"][0]["observed_id"], Value::Null);
            assert!(matches!(
                f.docker.probe_account(
                    &mut f.resources,
                    "account-1",
                    &image(),
                    HostIdentity::effective().unwrap()
                ),
                Err(ProbeError::Existing)
            ));
            drop(f.resources);
            assert!(
                ResourceManifest::open(&f._dir.path().join("run"), "run-1")
                    .unwrap()
                    .is_settled()
            );
        }
    }
}
