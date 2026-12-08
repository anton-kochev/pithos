//! Keep Pi's containers off the host's own services.
//!
//! Docker Desktop forwards `host.docker.internal` (and its raw IP) to the
//! Mac's loopback, and on Linux every host address answers a container. So
//! any host service without its own authentication is reachable from Pi's
//! code. The guard rejects a container's traffic to the host's addresses,
//! except the run's own Pithos ports and the ports the project allowlists.
//!
//! The rules live in the container's own network namespace, owned by a
//! holder container that starts first: the guarded container joins it with
//! `--network container:<holder>`, so the rules exist before Pi does. A
//! one-shot helper with only `NET_ADMIN` loads them; nothing Pi runs has that
//! capability, so nothing Pi runs can change them. Before Pi starts, a probe
//! from inside the namespace must fail to reach a canary listener on the
//! host, or the run stops.
//!
//! The holder's entrypoint is `cat` on its attached stdin. When Pithos's end
//! of that pipe closes, however Pithos exits, the holder stops and `--rm`
//! removes it.
use std::{
    collections::BTreeSet,
    ffi::OsString,
    io::{self, ErrorKind, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener},
    process::{Child, ChildStdin, Command, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

/// Builds a `docker` command with the caller's engine selection; the guard
/// appends its own arguments.
pub type Docker = Arc<dyn Fn() -> Command + Send + Sync>;

const SCRIPT: &str = include_str!("host_guard.py");
const PYTHON: &str = "/usr/bin/python3";
/// Docker Desktop's name for the host. Linux runs get it from `--add-host`.
pub const HOST_NAME: &str = "host.docker.internal";
const START_TIMEOUT: Duration = Duration::from_secs(20);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

// Offline active guard plan; production keeps the existing inactive owner.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(dead_code)]
pub(super) mod active_owner;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[allow(dead_code)]
mod active_plan;

#[derive(Debug, thiserror::Error)]
pub enum GuardError {
    #[error("host guard: {0}")]
    Io(#[from] io::Error),
    #[error(
        "host guard: this project image has no iptables because its base image predates the Pithos host guard. Run `pithos` without --no-build to refresh the base and rebuild, or `pithos rebuild-base` for a local base"
    )]
    MissingIptables,
    #[error("host guard: {0}")]
    Failed(&'static str),
    #[error(
        "host guard: a container could still reach the host at {0}; refusing to start unguarded"
    )]
    Reachable(String),
}

impl GuardError {
    /// The cause without addresses or OS detail, for callers that report
    /// only fixed text.
    pub fn summary(&self) -> &'static str {
        match self {
            Self::Io(_) => "cannot run Docker for the host guard",
            Self::MissingIptables => {
                "the project image has no iptables: its base image predates the Pithos host guard; refresh the base and rebuild"
            }
            Self::Failed(reason) => reason,
            Self::Reachable(_) => {
                "a container could still reach the host; refusing to start unguarded"
            }
        }
    }
}

/// What to guard: the holder's name, image and network-scoped options.
#[derive(Debug, Clone)]
pub struct GuardSpec {
    /// The holder container's name. The guarded container joins it.
    pub name: String,
    /// An image with `/usr/bin/python3`, `/bin/cat` and iptables: the run's
    /// dev image, built from the Pithos base.
    pub image: String,
    /// Options Docker refuses alongside `--network container:`: `--network`,
    /// `--network-alias`, `--hostname`, `--add-host`, `-p`, `--dns`.
    pub network_options: Vec<OsString>,
    pub labels: Vec<(String, String)>,
    /// Host TCP ports the guarded container may still reach.
    pub allowed_ports: BTreeSet<u16>,
}

/// A running holder whose namespace rejects traffic to the host.
pub struct HostGuard {
    name: String,
    id: String,
    client: Child,
    stdin: Option<ChildStdin>,
    docker: Docker,
    _transition: crate::worktree_trust::transition::TransitionGate,
}

impl std::fmt::Debug for HostGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostGuard")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

impl HostGuard {
    /// Start the holder, load the rules and prove them, or fail.
    pub fn start(spec: &GuardSpec) -> Result<Self, GuardError> {
        Self::start_with(spec, Arc::new(|| Command::new("docker")))
    }

    /// [`Self::start`] through the caller's Docker engine selection.
    pub fn start_with(spec: &GuardSpec, docker: Docker) -> Result<Self, GuardError> {
        let transition =
            crate::worktree_trust::transition::TransitionGate::enter_inactive_launch()?;
        let mut client = docker()
            .args(holder_args(spec))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let stdin = client.stdin.take();
        let mut guard = Self {
            name: spec.name.clone(),
            id: String::new(),
            client,
            stdin,
            docker,
            _transition: transition,
        };
        guard.wait_running()?;
        let facts = guard.discover()?;
        let host = host_addresses()?;
        let blocked = blocked_addresses(&host, &facts);
        if cfg!(target_os = "macos") && facts.names_resolved(HOST_NAME).is_empty() {
            return Err(GuardError::Failed(
                "Docker Desktop's host address (host.docker.internal) did not resolve in the container",
            ));
        }
        let rules = render(&blocked, &spec.allowed_ports, &facts.nameservers());
        guard.apply(&spec.image, &rules)?;
        guard.prove(&host, &blocked)?;
        Ok(guard)
    }

    /// The guarded container's `--network` value, as Docker records it.
    pub fn network(&self) -> String {
        format!("container:{}", self.id)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// The holder's full container ID.
    pub fn id(&self) -> &str {
        &self.id
    }

    fn wait_running(&mut self) -> Result<(), GuardError> {
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            if self.client.try_wait()?.is_some() {
                return Err(GuardError::Failed(
                    "the holder container did not start; is the project image built from the current Pithos base?",
                ));
            }
            let reply = (self.docker)()
                .args([
                    "container",
                    "inspect",
                    "--format",
                    "{{.Id}} {{.State.Running}}",
                    &self.name,
                ])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()?;
            let text = String::from_utf8_lossy(&reply.stdout);
            if let (true, Some((id, "true"))) =
                (reply.status.success(), text.trim().split_once(' '))
            {
                if id.len() != 64 || !id.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(GuardError::Failed("unexpected holder container ID"));
                }
                self.id = id.to_owned();
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(GuardError::Failed(
                    "the holder container did not start in time",
                ));
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    fn discover(&self) -> Result<Facts, GuardError> {
        let output = run(&self.docker, exec_args(&self.name, "discover"), None)?;
        if !output.status.success() {
            return Err(GuardError::Failed("cannot inspect the container's network"));
        }
        serde_json::from_slice(&output.stdout)
            .map_err(|_| GuardError::Failed("unexpected network facts from the container"))
    }

    fn apply(&self, image: &str, rules: &Rules) -> Result<(), GuardError> {
        let input = serde_json::json!({"v4": rules.v4, "v6": rules.v6}).to_string();
        let output = run(
            &self.docker,
            helper_args(&self.name, image),
            Some(input.as_bytes()),
        )?;
        match output.status.code() {
            Some(0) => Ok(()),
            Some(3) => Err(GuardError::MissingIptables),
            _ => Err(GuardError::Failed("cannot load the firewall rules")),
        }
    }

    /// A canary on the host must stay unreachable on every blocked address.
    fn prove(&self, host: &[IpAddr], blocked: &BTreeSet<IpAddr>) -> Result<(), GuardError> {
        let canary = Canary::bind(host)?;
        let mut targets: Vec<(String, u16)> = blocked
            .iter()
            .map(|address| (address.to_string(), canary.port))
            .collect();
        targets.push((HOST_NAME.into(), canary.port));
        let input = serde_json::json!({ "targets": targets }).to_string();
        let output = run(
            &self.docker,
            exec_args(&self.name, "probe"),
            Some(input.as_bytes()),
        )?;
        if !output.status.success() {
            return Err(GuardError::Failed(
                "cannot probe the host from the container",
            ));
        }
        let reply: Probe = serde_json::from_slice(&output.stdout)
            .map_err(|_| GuardError::Failed("unexpected probe result from the container"))?;
        if let Some((address, _)) = reply.reached.first() {
            return Err(GuardError::Reachable(address.clone()));
        }
        if canary.was_reached()? {
            return Err(GuardError::Reachable("the canary port".into()));
        }
        Ok(())
    }
}

impl Drop for HostGuard {
    fn drop(&mut self) {
        // EOF on the holder's stdin ends `cat`; `--rm` removes the holder.
        drop(self.stdin.take());
        let deadline = Instant::now() + STOP_TIMEOUT;
        let exited = loop {
            if !matches!(self.client.try_wait(), Ok(None)) {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            thread::sleep(Duration::from_millis(50));
        };
        if !exited {
            let _ = (self.docker)()
                .args(["rm", "-f", &self.name])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let _ = self.client.kill();
            let _ = self.client.wait();
        }
        // `--rm` removes the holder after its client returns; wait for that,
        // so the network it joined has no endpoint left for its owner.
        while Instant::now() < deadline + STOP_TIMEOUT {
            let present = (self.docker)()
                .args(["container", "inspect", "--format", "{{.Id}}", &self.name])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success());
            if !present {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }
}

/// What only the container can see. See `host_guard.py discover`.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Facts {
    names: std::collections::BTreeMap<String, Vec<String>>,
    nameservers: Vec<String>,
    gateways: Vec<String>,
}

impl Facts {
    fn names_resolved(&self, name: &str) -> Vec<IpAddr> {
        parse_all(self.names.get(name).into_iter().flatten())
    }
    fn nameservers(&self) -> BTreeSet<IpAddr> {
        parse_all(&self.nameservers).into_iter().collect()
    }
}

fn parse_all<'a>(values: impl IntoIterator<Item = &'a String>) -> Vec<IpAddr> {
    values
        .into_iter()
        .filter_map(|value| value.parse::<IpAddr>().ok())
        .map(|address| address.to_canonical())
        .collect()
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Probe {
    reached: Vec<(String, u16)>,
}

/// Every address that reaches the host from the container. Loopback stays
/// out: inside the container it is the container's own.
fn blocked_addresses(host: &[IpAddr], facts: &Facts) -> BTreeSet<IpAddr> {
    host.iter()
        .copied()
        .chain(facts.names.values().flat_map(parse_all))
        .chain(parse_all(&facts.gateways))
        .map(|address| address.to_canonical())
        .filter(|address| {
            !address.is_loopback() && !address.is_unspecified() && !address.is_multicast()
        })
        .collect()
}

/// `iptables-restore` input for each family.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Rules {
    pub v4: String,
    pub v6: String,
}

/// Reject traffic to `blocked`, except TCP to `allowed` ports and DNS to a
/// blocked address that is also a nameserver. A family with nothing to block
/// renders empty and is not loaded, so a host without IPv6 netfilter works.
pub(crate) fn render(
    blocked: &BTreeSet<IpAddr>,
    allowed: &BTreeSet<u16>,
    nameservers: &BTreeSet<IpAddr>,
) -> Rules {
    let table = |v6: bool| {
        if !blocked.iter().any(|address| address.is_ipv6() == v6) {
            return String::new();
        }
        let mut text = String::from(
            "*filter\n:INPUT ACCEPT [0:0]\n:FORWARD ACCEPT [0:0]\n:OUTPUT ACCEPT [0:0]\n",
        );
        let prefix = if v6 { 128 } else { 32 };
        for address in blocked.iter().filter(|address| address.is_ipv6() == v6) {
            if nameservers.contains(address) {
                for protocol in ["udp", "tcp"] {
                    text.push_str(&format!(
                        "-A OUTPUT -d {address}/{prefix} -p {protocol} --dport 53 -j ACCEPT\n"
                    ));
                }
            }
            for port in allowed {
                text.push_str(&format!(
                    "-A OUTPUT -d {address}/{prefix} -p tcp --dport {port} -j ACCEPT\n"
                ));
            }
            // A reset answers TCP at once instead of waiting for a timeout.
            text.push_str(&format!(
                "-A OUTPUT -d {address}/{prefix} -p tcp -j REJECT --reject-with tcp-reset\n"
            ));
            text.push_str(&format!("-A OUTPUT -d {address}/{prefix} -j REJECT\n"));
        }
        text.push_str("COMMIT\n");
        text
    };
    Rules {
        v4: table(false),
        v6: table(true),
    }
}

fn holder_args(spec: &GuardSpec) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["run", "--rm", "-i", "--pull=never", "--name"]
        .into_iter()
        .map(OsString::from)
        .collect();
    args.push(spec.name.clone().into());
    for (key, value) in &spec.labels {
        args.extend(["--label".into(), format!("{key}={value}").into()]);
    }
    args.extend(spec.network_options.iter().cloned());
    args.extend(
        [
            "--read-only",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges",
            "--user",
            "501:20",
            "--memory=64m",
            "--pids-limit=32",
            "--entrypoint",
            "/bin/cat",
        ]
        .map(OsString::from),
    );
    args.push(spec.image.clone().into());
    args
}

fn helper_args(holder: &str, image: &str) -> Vec<OsString> {
    let network = format!("container:{holder}");
    [
        "run",
        "--rm",
        "-i",
        "--pull=never",
        "--network",
        &network,
        "--cap-drop=ALL",
        "--cap-add=NET_ADMIN",
        "--security-opt=no-new-privileges",
        "--user",
        "0:0",
        "--read-only",
        "--tmpfs",
        "/run",
        "--entrypoint",
        PYTHON,
        image,
        "-I",
        "-c",
        SCRIPT,
        "apply",
    ]
    .into_iter()
    .map(OsString::from)
    .collect()
}

/// Runs as the holder's own user, the same view Pi gets.
fn exec_args(holder: &str, mode: &str) -> Vec<OsString> {
    ["exec", "-i", holder, PYTHON, "-I", "-c", SCRIPT, mode]
        .into_iter()
        .map(OsString::from)
        .collect()
}

fn run(
    docker: &Docker,
    args: Vec<OsString>,
    input: Option<&[u8]>,
) -> io::Result<std::process::Output> {
    let mut child = docker()
        .args(args)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        stdin.write_all(input)?;
    }
    child.wait_with_output()
}

/// The host's own interface addresses, loopback included.
pub(crate) fn host_addresses() -> io::Result<Vec<IpAddr>> {
    let mut list: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs fills `list` with a list that freeifaddrs releases.
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let mut found = Vec::new();
    let mut cursor = list;
    while !cursor.is_null() {
        // SAFETY: `cursor` is a node of the list above, not yet freed.
        let entry = unsafe { &*cursor };
        let address = entry.ifa_addr;
        if !address.is_null() {
            // SAFETY: a non-null ifa_addr points to a sockaddr whose family
            // says which larger sockaddr it is; read_unaligned avoids
            // assuming that type's alignment.
            match i32::from(unsafe { (*address).sa_family }) {
                libc::AF_INET => {
                    let v4 = unsafe { address.cast::<libc::sockaddr_in>().read_unaligned() };
                    found.push(IpAddr::V4(Ipv4Addr::from(u32::from_be(v4.sin_addr.s_addr))));
                }
                libc::AF_INET6 => {
                    let v6 = unsafe { address.cast::<libc::sockaddr_in6>().read_unaligned() };
                    found.push(IpAddr::V6(Ipv6Addr::from(v6.sin6_addr.s6_addr)));
                }
                _ => {}
            }
        }
        cursor = entry.ifa_next;
    }
    // SAFETY: `list` came from getifaddrs and is freed once.
    unsafe { libc::freeifaddrs(list) };
    Ok(found)
}

/// Listeners on one port of every host address a container might reach.
struct Canary {
    port: u16,
    listeners: Vec<TcpListener>,
}

impl Canary {
    fn bind(host: &[IpAddr]) -> io::Result<Self> {
        // Docker Desktop forwards the host's name to the Mac's loopback; on
        // Linux loopback is out of a container's reach, but listening there
        // costs nothing.
        let first = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = first.local_addr()?.port();
        let mut listeners = vec![first];
        for address in host {
            if address.is_loopback() || address.is_multicast() || address.is_unspecified() {
                continue;
            }
            // Link-local v6 needs a scope; a container can't name it anyway.
            if let IpAddr::V6(v6) = address {
                if v6.segments()[0] & 0xffc0 == 0xfe80 {
                    continue;
                }
            }
            if let Ok(listener) = TcpListener::bind(SocketAddr::new(*address, port)) {
                listeners.push(listener);
            }
        }
        for listener in &listeners {
            listener.set_nonblocking(true)?;
        }
        Ok(Self { port, listeners })
    }

    fn was_reached(&self) -> io::Result<bool> {
        for listener in &self.listeners {
            match listener.accept() {
                // An accepted connection is the evidence; never read from it.
                // Linux doesn't pass non-blocking mode to accepted sockets,
                // so a read would wait on a client that sends nothing.
                Ok(_) => return Ok(true),
                Err(error) if error.kind() == ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set<T: Ord + Clone>(values: &[T]) -> BTreeSet<T> {
        values.iter().cloned().collect()
    }
    fn ip(value: &str) -> IpAddr {
        value.parse().unwrap()
    }

    #[test]
    fn rules_allow_listed_ports_then_reject_each_host_address() {
        let rules = render(
            &set(&[ip("192.168.65.254"), ip("fdc4:f303:9324::254")]),
            &set(&[5432, 49152]),
            &BTreeSet::new(),
        );
        assert_eq!(
            rules.v4,
            "*filter\n:INPUT ACCEPT [0:0]\n:FORWARD ACCEPT [0:0]\n:OUTPUT ACCEPT [0:0]\n\
             -A OUTPUT -d 192.168.65.254/32 -p tcp --dport 5432 -j ACCEPT\n\
             -A OUTPUT -d 192.168.65.254/32 -p tcp --dport 49152 -j ACCEPT\n\
             -A OUTPUT -d 192.168.65.254/32 -p tcp -j REJECT --reject-with tcp-reset\n\
             -A OUTPUT -d 192.168.65.254/32 -j REJECT\n\
             COMMIT\n"
        );
        assert_eq!(
            rules.v6,
            "*filter\n:INPUT ACCEPT [0:0]\n:FORWARD ACCEPT [0:0]\n:OUTPUT ACCEPT [0:0]\n\
             -A OUTPUT -d fdc4:f303:9324::254/128 -p tcp --dport 5432 -j ACCEPT\n\
             -A OUTPUT -d fdc4:f303:9324::254/128 -p tcp --dport 49152 -j ACCEPT\n\
             -A OUTPUT -d fdc4:f303:9324::254/128 -p tcp -j REJECT --reject-with tcp-reset\n\
             -A OUTPUT -d fdc4:f303:9324::254/128 -j REJECT\n\
             COMMIT\n"
        );
    }

    #[test]
    fn a_blocked_nameserver_still_answers_dns() {
        let rules = render(
            &set(&[ip("10.0.0.1")]),
            &BTreeSet::new(),
            &set(&[ip("10.0.0.1"), ip("1.1.1.1")]),
        );
        let lines: Vec<_> = rules.v4.lines().skip(4).collect();
        assert_eq!(
            lines,
            [
                "-A OUTPUT -d 10.0.0.1/32 -p udp --dport 53 -j ACCEPT",
                "-A OUTPUT -d 10.0.0.1/32 -p tcp --dport 53 -j ACCEPT",
                "-A OUTPUT -d 10.0.0.1/32 -p tcp -j REJECT --reject-with tcp-reset",
                "-A OUTPUT -d 10.0.0.1/32 -j REJECT",
                "COMMIT",
            ]
        );
        // An unblocked nameserver needs no exception.
        assert!(!rules.v4.contains("1.1.1.1"));
    }

    #[test]
    fn a_family_with_nothing_to_block_is_left_alone() {
        let rules = render(&set(&[ip("10.0.0.1")]), &set(&[80]), &BTreeSet::new());
        assert!(rules.v4.contains("10.0.0.1"));
        assert_eq!(rules.v6, "");
        assert_eq!(
            render(&BTreeSet::new(), &set(&[80]), &BTreeSet::new()),
            Rules {
                v4: String::new(),
                v6: String::new()
            }
        );
    }

    #[test]
    fn blocked_addresses_join_host_names_and_gateways_without_loopback() {
        let facts = Facts {
            names: [
                (
                    "host.docker.internal".to_owned(),
                    vec![
                        "192.168.65.254".to_owned(),
                        "fdc4:f303:9324::254".to_owned(),
                    ],
                ),
                ("gateway.docker.internal".to_owned(), vec![]),
            ]
            .into(),
            nameservers: vec!["192.168.65.7".into()],
            gateways: vec!["172.17.0.1".into(), "not-an-ip".into()],
        };
        let host = [
            ip("127.0.0.1"),
            ip("::1"),
            ip("192.168.1.245"),
            ip("::ffff:10.1.2.3"),
            ip("0.0.0.0"),
            ip("224.0.0.1"),
        ];
        assert_eq!(
            blocked_addresses(&host, &facts),
            set(&[
                ip("10.1.2.3"),
                ip("172.17.0.1"),
                ip("192.168.1.245"),
                ip("192.168.65.254"),
                ip("fdc4:f303:9324::254"),
            ])
        );
    }

    #[test]
    fn the_holder_carries_the_network_options_and_holds_nothing_else() {
        let spec = GuardSpec {
            name: "pithos-demo-1-net".into(),
            image: "pithos-demo:abc".into(),
            network_options: ["--network", "run-net", "--network-alias", "pithos-app"]
                .map(OsString::from)
                .to_vec(),
            labels: vec![("dev.pithos.browser-run".into(), "id".into())],
            allowed_ports: BTreeSet::new(),
        };
        let args: Vec<_> = holder_args(&spec)
            .into_iter()
            .map(|arg| arg.into_string().unwrap())
            .collect();
        assert_eq!(
            args,
            [
                "run",
                "--rm",
                "-i",
                "--pull=never",
                "--name",
                "pithos-demo-1-net",
                "--label",
                "dev.pithos.browser-run=id",
                "--network",
                "run-net",
                "--network-alias",
                "pithos-app",
                "--read-only",
                "--cap-drop=ALL",
                "--security-opt=no-new-privileges",
                "--user",
                "501:20",
                "--memory=64m",
                "--pids-limit=32",
                "--entrypoint",
                "/bin/cat",
                "pithos-demo:abc",
            ]
        );
    }

    #[test]
    fn only_the_one_shot_helper_gets_net_admin() {
        let helper: Vec<_> = helper_args("holder", "image")
            .into_iter()
            .map(|arg| arg.into_string().unwrap())
            .collect();
        assert!(helper.contains(&"--cap-add=NET_ADMIN".to_owned()));
        assert!(helper.contains(&"--rm".to_owned()));
        assert!(
            helper
                .windows(2)
                .any(|w| w == ["--network", "container:holder"])
        );
        assert_eq!(helper.last().unwrap(), "apply");
        let spec = GuardSpec {
            name: "h".into(),
            image: "i".into(),
            network_options: vec![],
            labels: vec![],
            allowed_ports: BTreeSet::new(),
        };
        for args in [holder_args(&spec), exec_args("h", "probe")] {
            // The embedded script mentions NET_ADMIN; only options matter.
            assert!(
                !args
                    .iter()
                    .any(|arg| arg.to_string_lossy().starts_with("--cap-add"))
            );
            assert!(!args.iter().any(|arg| arg == "--privileged"));
        }
    }

    #[test]
    fn host_addresses_include_loopback() {
        let found = host_addresses().unwrap();
        assert!(
            found.contains(&IpAddr::V4(Ipv4Addr::LOCALHOST)),
            "{found:?}"
        );
    }

    #[test]
    fn the_canary_notices_a_connection() {
        let canary = Canary::bind(&[]).unwrap();
        assert!(!canary.was_reached().unwrap());
        let _stream = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, canary.port)).unwrap();
        thread::sleep(Duration::from_millis(50));
        assert!(canary.was_reached().unwrap());
    }
}
