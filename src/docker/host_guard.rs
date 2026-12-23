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
    /// Deny all direct outbound traffic and DNS (egress allowlist mode).
    pub egress_restricted: bool,
}

/// A running holder whose namespace rejects traffic to the host.
pub struct HostGuard {
    name: String,
    id: String,
    client: Child,
    stdin: Option<ChildStdin>,
    docker: Docker,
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
        let local_subnets = if has_custom_network(&spec.network_options) {
            facts.subnets()
        } else {
            BTreeSet::new()
        };
        let nameservers = facts.nameservers();
        let rules = render_with_egress(
            &blocked,
            &spec.allowed_ports,
            &nameservers,
            &local_subnets,
            spec.egress_restricted,
            facts.has_ipv6,
        );
        guard.apply(&spec.image, &rules)?;
        guard.prove(&host, &blocked, &nameservers, spec.egress_restricted)?;
        Ok(guard)
    }

    /// The guarded container's `--network` value, as Docker records it.
    pub fn network(&self) -> String {
        format!("container:{}", self.id)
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
    /// When `egress_restricted` is true, also verify:
    /// - discovered nameservers and Docker's embedded DNS (`127.0.0.11:53`) are
    ///   unreachable;
    /// - a direct outbound connect to a non-local address (`198.51.100.1:443`)
    ///   fails fast with a rejection (not a connection or timeout), which works
    ///   even on offline hosts;
    /// - `host.docker.internal` still resolves from `/etc/hosts`.
    fn prove(
        &self,
        host: &[IpAddr],
        blocked: &BTreeSet<IpAddr>,
        nameservers: &BTreeSet<IpAddr>,
        egress_restricted: bool,
    ) -> Result<(), GuardError> {
        let canary = Canary::bind(host)?;
        let mut targets: Vec<(String, u16)> = blocked
            .iter()
            .map(|address| (address.to_string(), canary.port))
            .collect();
        targets.push((HOST_NAME.into(), canary.port));
        let mut reject_targets: Vec<(&str, u16)> = Vec::new();
        let mut require_hosts: Vec<&str> = Vec::new();
        if egress_restricted {
            for ns in nameservers {
                targets.push((ns.to_string(), 53));
            }
            if !nameservers.contains(&IpAddr::V4(Ipv4Addr::new(127, 0, 0, 11))) {
                targets.push(("127.0.0.11".into(), 53));
            }
            // RFC 5737 TEST-NET-2: non-local public address that hits our
            // catch-all REJECT --reject-with tcp-reset rule offline or online.
            reject_targets.push(("198.51.100.1", 443));
            require_hosts.push(HOST_NAME);
        }
        let input = serde_json::json!({
            "targets": targets,
            "reject_targets": reject_targets,
            "require_hosts": require_hosts,
        })
        .to_string();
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
        if let Some((address, _)) = reply.unrejected.first() {
            return Err(GuardError::Reachable(address.clone()));
        }
        if !reply.unresolved.is_empty() {
            return Err(GuardError::Failed(
                "host.docker.internal did not resolve from /etc/hosts with DNS blocked",
            ));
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
    #[serde(default)]
    subnets: Vec<String>,
    #[serde(default)]
    has_ipv6: bool,
}

impl Facts {
    fn names_resolved(&self, name: &str) -> Vec<IpAddr> {
        parse_all(self.names.get(name).into_iter().flatten())
    }
    fn nameservers(&self) -> BTreeSet<IpAddr> {
        parse_all(&self.nameservers).into_iter().collect()
    }
    fn subnets(&self) -> BTreeSet<Cidr> {
        self.subnets
            .iter()
            .filter_map(|raw| parse_local_subnet(raw))
            .collect()
    }
}

/// A validated CIDR prefix for `iptables-restore`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Cidr {
    addr: IpAddr,
    prefix: u8,
}

impl std::fmt::Display for Cidr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.addr, self.prefix)
    }
}

/// Private (RFC 1918), link-local (RFC 3927, including cloud metadata
/// `169.254.169.254`), and IPv6 ULA / link-local ranges blocked after runtime
/// DNS, host-port, and dedicated-network exceptions.
const BLOCKED_V4_CIDRS: &[&str] = &[
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "169.254.0.0/16",
];
const BLOCKED_V6_CIDRS: &[&str] = &["fc00::/7", "fe80::/10"];

fn is_blocked_private_or_link_local(address: IpAddr) -> bool {
    match address.to_canonical() {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            a == 10
                || (a == 172 && (16..=31).contains(&b))
                || (a == 192 && b == 168)
                || (a == 169 && b == 254)
        }
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
        }
    }
}

fn parse_local_subnet(raw: &str) -> Option<Cidr> {
    let (addr_str, prefix_str) = raw.split_once('/')?;
    let addr = addr_str.parse::<IpAddr>().ok()?.to_canonical();
    let prefix: u8 = prefix_str.parse().ok()?;
    if addr.is_loopback() || addr.is_unspecified() || addr.is_multicast() {
        return None;
    }
    match addr {
        IpAddr::V4(v4) => {
            if !(8..=32).contains(&prefix) || v4.is_link_local() {
                return None;
            }
        }
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            if !(16..=128).contains(&prefix) || (first & 0xffc0) == 0xfe80 {
                return None;
            }
        }
    }
    Some(Cidr { addr, prefix })
}

/// True when the holder attaches to a dedicated user-defined Docker network
/// (for example the per-run `--browser` bridge), where peer containers need
/// to talk to each other on their directly connected subnet.
fn has_custom_network(options: &[OsString]) -> bool {
    let mut iter = options.iter();
    while let Some(arg) = iter.next() {
        let text = arg.to_string_lossy();
        let value = if text == "--network" || text == "--net" {
            iter.next().map(|v| v.to_string_lossy())
        } else if let Some(rest) = text.strip_prefix("--network=") {
            Some(std::borrow::Cow::Borrowed(rest))
        } else if let Some(rest) = text.strip_prefix("--net=") {
            Some(std::borrow::Cow::Borrowed(rest))
        } else {
            None
        };
        if let Some(name) = value {
            if !name.is_empty()
                && !matches!(name.as_ref(), "bridge" | "default" | "none" | "host")
                && !name.starts_with("container:")
            {
                return true;
            }
        }
    }
    false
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
    #[serde(default)]
    unrejected: Vec<(String, u16)>,
    #[serde(default)]
    unresolved: Vec<String>,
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

/// Reject traffic to `blocked` host addresses and private / link-local /
/// metadata CIDRs, while keeping runtime-discovered nameservers (port 53),
/// TCP to `allowed` host ports, and (for dedicated user networks) peer
/// container subnets reachable.
///
/// IPv4 always loads the private/link-local CIDR blocks. IPv6 renders empty
/// when no IPv6 addresses were discovered so hosts without IPv6 netfilter
/// continue to work.
#[cfg(test)]
pub(crate) fn render(
    blocked: &BTreeSet<IpAddr>,
    allowed: &BTreeSet<u16>,
    nameservers: &BTreeSet<IpAddr>,
    local_subnets: &BTreeSet<Cidr>,
) -> Rules {
    render_with_egress(blocked, allowed, nameservers, local_subnets, false, false)
}

/// Render `iptables-restore` / `ip6tables-restore` rules.
///
/// When `egress_restricted` is false, OUTPUT stays ACCEPT and rejects only
/// `blocked` host addresses (except `allowed` ports and DNS) and private /
/// link-local / metadata CIDRs. When `egress_restricted` is true, OUTPUT uses
/// a DROP policy with catch-all fail-fast REJECT, blocks Docker's embedded DNS
/// (`127.0.0.11:53`) before `-o lo`, emits no port-53 ACCEPT rules, and loads
/// IPv6 deny-all rules whenever the container has IPv6 (`has_ipv6`).
pub(crate) fn render_with_egress(
    blocked: &BTreeSet<IpAddr>,
    allowed: &BTreeSet<u16>,
    nameservers: &BTreeSet<IpAddr>,
    local_subnets: &BTreeSet<Cidr>,
    egress_restricted: bool,
    has_ipv6: bool,
) -> Rules {
    let table = |v6: bool| {
        let has_v6_activity = blocked.iter().any(|a| a.is_ipv6())
            || nameservers
                .iter()
                .any(|a| a.is_ipv6() && !a.is_loopback() && is_blocked_private_or_link_local(*a))
            || local_subnets.iter().any(|s| s.addr.is_ipv6());
        if v6 && !has_v6_activity && !(egress_restricted && has_ipv6) {
            return String::new();
        }
        let policy = if egress_restricted { "DROP" } else { "ACCEPT" };
        let mut text = format!(
            "*filter\n:INPUT ACCEPT [0:0]\n:FORWARD ACCEPT [0:0]\n:OUTPUT {policy} [0:0]\n"
        );
        // Block Docker's embedded DNS on user-defined networks (`127.0.0.11`).
        // Docker's nat OUTPUT chain DNATs `127.0.0.11:53` to a random ephemeral
        // port before filter OUTPUT sees the packet, so we must reject all
        // ports/protocols to `127.0.0.11/32` before `-o lo -j ACCEPT`.
        // Synthesized TCP RSTs for blocked outbound sockets are addressed to
        // the socket's own source IP (not `127.0.0.11`), so they still hit
        // `-o lo -j ACCEPT` below.
        if egress_restricted && !v6 {
            text.push_str("-A OUTPUT -d 127.0.0.11/32 -p tcp -j REJECT --reject-with tcp-reset\n");
            text.push_str("-A OUTPUT -d 127.0.0.11/32 -j REJECT\n");
        }
        // Accept loopback-routed traffic first: `REJECT --reject-with tcp-reset`
        // re-enters OUTPUT with a synthesized RST addressed to our own eth0 IP
        // (e.g. 172.17.x.y), which would otherwise hit the 172.16.0.0/12 block
        // and leave blocked connections timing out instead of resetting.
        text.push_str("-A OUTPUT -o lo -j ACCEPT\n");
        // On IPv6, Neighbor Discovery (ICMPv6 types 133-136, RFC 4890) replaces
        // ARP; allow it so allowed IPv6 host ports still resolve link-layer
        // addresses. NDP packets are link-local (hop limit 255) and never route
        // off the local bridge.
        if egress_restricted && v6 {
            for icmp_type in 133..=136 {
                text.push_str(&format!(
                    "-A OUTPUT -p icmpv6 --icmpv6-type {icmp_type} -j ACCEPT\n"
                ));
            }
        }
        let prefix = if v6 { 128 } else { 32 };
        // 1. Allow DNS to any runtime-discovered nameserver when egress is
        //    unrestricted. Restricted mode blocks all DNS to stop DNS exfil.
        if !egress_restricted {
            for ns in nameservers.iter().filter(|ns| {
                ns.is_ipv6() == v6
                    && !ns.is_loopback()
                    && (blocked.contains(ns) || is_blocked_private_or_link_local(**ns))
            }) {
                for protocol in ["udp", "tcp"] {
                    text.push_str(&format!(
                        "-A OUTPUT -d {ns}/{prefix} -p {protocol} --dport 53 -j ACCEPT\n"
                    ));
                }
            }
        }
        // 2. Allow explicitly permitted host ports, then reject every other
        //    packet to host-reaching addresses (including bridge gateways,
        //    before any peer-subnet allow rule below).
        for address in blocked.iter().filter(|address| address.is_ipv6() == v6) {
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
        // 3. On dedicated user-defined networks (e.g. --browser), allow peer
        //    containers on the directly connected subnet. Its gateway was
        //    already rejected in step 2.
        for subnet in local_subnets.iter().filter(|s| s.addr.is_ipv6() == v6) {
            text.push_str(&format!("-A OUTPUT -d {subnet} -j ACCEPT\n"));
        }
        // 4. Reject everything else (restricted mode) or remaining RFC 1918,
        //    link-local, and cloud metadata ranges (unrestricted mode).
        if egress_restricted {
            text.push_str("-A OUTPUT -p tcp -j REJECT --reject-with tcp-reset\n");
            text.push_str("-A OUTPUT -j REJECT\n");
        } else {
            let cidrs = if v6 {
                BLOCKED_V6_CIDRS
            } else {
                BLOCKED_V4_CIDRS
            };
            for cidr in cidrs {
                text.push_str(&format!(
                    "-A OUTPUT -d {cidr} -p tcp -j REJECT --reject-with tcp-reset\n"
                ));
                text.push_str(&format!("-A OUTPUT -d {cidr} -j REJECT\n"));
            }
        }
        text.push_str("COMMIT\n");
        text
    };
    Rules {
        v4: table(false),
        v6: table(true),
    }
}

fn has_host_gateway_mapping(options: &[OsString]) -> bool {
    let prefix = format!("{HOST_NAME}:");
    let mut iter = options.iter();
    while let Some(arg) = iter.next() {
        let text = arg.to_string_lossy();
        let value = if text == "--add-host" {
            iter.next().map(|v| v.to_string_lossy())
        } else {
            text.strip_prefix("--add-host=")
                .map(std::borrow::Cow::Borrowed)
        };
        if value.is_some_and(|v| v.starts_with(&prefix)) {
            return true;
        }
    }
    false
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
    if spec.egress_restricted && !has_host_gateway_mapping(&spec.network_options) {
        args.extend([
            "--add-host".into(),
            format!("{HOST_NAME}:host-gateway").into(),
        ]);
    }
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
    fn rules_allow_listed_ports_then_reject_host_and_private_ranges() {
        let rules = render(
            &set(&[ip("192.168.65.254"), ip("fdc4:f303:9324::254")]),
            &set(&[5432, 49152]),
            &BTreeSet::new(),
            &BTreeSet::new(),
        );
        assert_eq!(
            rules.v4,
            "*filter\n:INPUT ACCEPT [0:0]\n:FORWARD ACCEPT [0:0]\n:OUTPUT ACCEPT [0:0]\n\
             -A OUTPUT -o lo -j ACCEPT\n\
             -A OUTPUT -d 192.168.65.254/32 -p tcp --dport 5432 -j ACCEPT\n\
             -A OUTPUT -d 192.168.65.254/32 -p tcp --dport 49152 -j ACCEPT\n\
             -A OUTPUT -d 192.168.65.254/32 -p tcp -j REJECT --reject-with tcp-reset\n\
             -A OUTPUT -d 192.168.65.254/32 -j REJECT\n\
             -A OUTPUT -d 10.0.0.0/8 -p tcp -j REJECT --reject-with tcp-reset\n\
             -A OUTPUT -d 10.0.0.0/8 -j REJECT\n\
             -A OUTPUT -d 172.16.0.0/12 -p tcp -j REJECT --reject-with tcp-reset\n\
             -A OUTPUT -d 172.16.0.0/12 -j REJECT\n\
             -A OUTPUT -d 192.168.0.0/16 -p tcp -j REJECT --reject-with tcp-reset\n\
             -A OUTPUT -d 192.168.0.0/16 -j REJECT\n\
             -A OUTPUT -d 169.254.0.0/16 -p tcp -j REJECT --reject-with tcp-reset\n\
             -A OUTPUT -d 169.254.0.0/16 -j REJECT\n\
             COMMIT\n"
        );
        assert_eq!(
            rules.v6,
            "*filter\n:INPUT ACCEPT [0:0]\n:FORWARD ACCEPT [0:0]\n:OUTPUT ACCEPT [0:0]\n\
             -A OUTPUT -o lo -j ACCEPT\n\
             -A OUTPUT -d fdc4:f303:9324::254/128 -p tcp --dport 5432 -j ACCEPT\n\
             -A OUTPUT -d fdc4:f303:9324::254/128 -p tcp --dport 49152 -j ACCEPT\n\
             -A OUTPUT -d fdc4:f303:9324::254/128 -p tcp -j REJECT --reject-with tcp-reset\n\
             -A OUTPUT -d fdc4:f303:9324::254/128 -j REJECT\n\
             -A OUTPUT -d fc00::/7 -p tcp -j REJECT --reject-with tcp-reset\n\
             -A OUTPUT -d fc00::/7 -j REJECT\n\
             -A OUTPUT -d fe80::/10 -p tcp -j REJECT --reject-with tcp-reset\n\
             -A OUTPUT -d fe80::/10 -j REJECT\n\
             COMMIT\n"
        );
    }

    #[test]
    fn loopback_accept_precedes_every_reject_for_v4_and_v6() {
        let rules = render(
            &set(&[ip("192.168.65.254"), ip("fdc4:f303:9324::254")]),
            &BTreeSet::new(),
            &BTreeSet::new(),
            &BTreeSet::new(),
        );
        for (family, table) in [("v4", &rules.v4), ("v6", &rules.v6)] {
            let output_rules: Vec<_> = table
                .lines()
                .filter(|line| line.starts_with("-A OUTPUT "))
                .collect();
            assert_eq!(
                output_rules.first().copied(),
                Some("-A OUTPUT -o lo -j ACCEPT"),
                "{family} first OUTPUT rule must accept lo"
            );
            let lo_pos = table
                .find("-A OUTPUT -o lo -j ACCEPT")
                .expect("lo ACCEPT rule");
            let first_reject = table.find(" -j REJECT").expect("at least one REJECT rule");
            assert!(
                lo_pos < first_reject,
                "{family} lo ACCEPT must precede every REJECT"
            );
        }
    }

    #[test]
    fn runtime_discovered_private_and_blocked_nameservers_still_answer_dns() {
        let rules = render(
            &set(&[ip("10.0.0.1")]),
            &BTreeSet::new(),
            &set(&[
                ip("10.0.0.1"),
                ip("192.168.65.7"),
                ip("127.0.0.11"),
                ip("1.1.1.1"),
            ]),
            &BTreeSet::new(),
        );
        let lines: Vec<_> = rules.v4.lines().skip(4).collect();
        // Both blocked host nameservers (10.0.0.1) and private-range
        // nameservers (192.168.65.7) get DNS exceptions before any REJECT.
        assert_eq!(
            lines[..7],
            [
                "-A OUTPUT -o lo -j ACCEPT",
                "-A OUTPUT -d 10.0.0.1/32 -p udp --dport 53 -j ACCEPT",
                "-A OUTPUT -d 10.0.0.1/32 -p tcp --dport 53 -j ACCEPT",
                "-A OUTPUT -d 192.168.65.7/32 -p udp --dport 53 -j ACCEPT",
                "-A OUTPUT -d 192.168.65.7/32 -p tcp --dport 53 -j ACCEPT",
                "-A OUTPUT -d 10.0.0.1/32 -p tcp -j REJECT --reject-with tcp-reset",
                "-A OUTPUT -d 10.0.0.1/32 -j REJECT",
            ]
        );
        // Public and loopback nameservers need no exception.
        assert!(!rules.v4.contains("1.1.1.1"));
        assert!(!rules.v4.contains("127.0.0.11"));
    }

    #[test]
    fn ipv6_stays_empty_without_ipv6_activity_while_ipv4_blocks_private_cidrs() {
        let rules = render(
            &set(&[ip("10.0.0.1")]),
            &set(&[80]),
            &BTreeSet::new(),
            &BTreeSet::new(),
        );
        assert!(rules.v4.contains("10.0.0.1"));
        assert!(rules.v4.contains("169.254.0.0/16"));
        assert_eq!(rules.v6, "");

        let v4_only = render(
            &BTreeSet::new(),
            &set(&[80]),
            &BTreeSet::new(),
            &BTreeSet::new(),
        );
        assert!(v4_only.v4.contains("10.0.0.0/8"));
        assert!(v4_only.v4.contains("172.16.0.0/12"));
        assert!(v4_only.v4.contains("192.168.0.0/16"));
        assert!(v4_only.v4.contains("169.254.0.0/16"));
        assert_eq!(v4_only.v6, "");
    }

    #[test]
    fn dedicated_network_allows_peer_subnet_after_rejecting_its_gateway() {
        let subnet = parse_local_subnet("172.18.0.0/16").unwrap();
        let rules = render(
            &set(&[ip("172.18.0.1"), ip("192.168.65.254")]),
            &set(&[49152]),
            &set(&[ip("127.0.0.11")]),
            &set(&[subnet]),
        );
        let gateway_reject = rules
            .v4
            .find("-A OUTPUT -d 172.18.0.1/32 -j REJECT")
            .expect("gateway reject");
        let peer_accept = rules
            .v4
            .find("-A OUTPUT -d 172.18.0.0/16 -j ACCEPT")
            .expect("peer subnet accept");
        let private_reject = rules
            .v4
            .find("-A OUTPUT -d 172.16.0.0/12 -j REJECT")
            .expect("RFC 1918 reject");
        assert!(gateway_reject < peer_accept);
        assert!(peer_accept < private_reject);
    }

    #[test]
    fn has_custom_network_distinguishes_dedicated_networks_from_defaults() {
        assert!(has_custom_network(
            &["--network", "pithos-browser-1"].map(OsString::from)
        ));
        assert!(has_custom_network(
            &["--network=pithos-browser-1"].map(OsString::from)
        ));
        assert!(!has_custom_network(
            &["--hostname", "pithos-demo"].map(OsString::from)
        ));
        assert!(!has_custom_network(
            &["--network", "bridge"].map(OsString::from)
        ));
        assert!(!has_custom_network(
            &["--network", "container:holder"].map(OsString::from)
        ));
    }

    #[test]
    fn parse_local_subnet_rejects_broad_or_special_prefixes() {
        assert_eq!(
            parse_local_subnet("172.18.0.0/16").map(|c| c.to_string()),
            Some("172.18.0.0/16".to_owned())
        );
        assert!(parse_local_subnet("0.0.0.0/0").is_none());
        assert!(parse_local_subnet("127.0.0.0/8").is_none());
        assert!(parse_local_subnet("169.254.0.0/16").is_none());
        assert!(parse_local_subnet("10.0.0.0/4").is_none());
        assert!(parse_local_subnet("not-a-cidr").is_none());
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
            subnets: vec![],
            has_ipv6: false,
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
            egress_restricted: false,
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
            egress_restricted: false,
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

    #[test]
    fn egress_restricted_drops_all_outbound_and_blocks_dns_for_v4_and_v6() {
        let rules = render_with_egress(
            &set(&[ip("192.168.65.254")]),
            &set(&[49152]),
            &set(&[ip("192.168.65.7"), ip("127.0.0.11")]),
            &BTreeSet::new(),
            true,
            true,
        );
        assert_eq!(
            rules.v4,
            "*filter\n:INPUT ACCEPT [0:0]\n:FORWARD ACCEPT [0:0]\n:OUTPUT DROP [0:0]\n\
             -A OUTPUT -d 127.0.0.11/32 -p tcp -j REJECT --reject-with tcp-reset\n\
             -A OUTPUT -d 127.0.0.11/32 -j REJECT\n\
             -A OUTPUT -o lo -j ACCEPT\n\
             -A OUTPUT -d 192.168.65.254/32 -p tcp --dport 49152 -j ACCEPT\n\
             -A OUTPUT -d 192.168.65.254/32 -p tcp -j REJECT --reject-with tcp-reset\n\
             -A OUTPUT -d 192.168.65.254/32 -j REJECT\n\
             -A OUTPUT -p tcp -j REJECT --reject-with tcp-reset\n\
             -A OUTPUT -j REJECT\n\
             COMMIT\n"
        );
        assert_eq!(
            rules.v6,
            "*filter\n:INPUT ACCEPT [0:0]\n:FORWARD ACCEPT [0:0]\n:OUTPUT DROP [0:0]\n\
             -A OUTPUT -o lo -j ACCEPT\n\
             -A OUTPUT -p icmpv6 --icmpv6-type 133 -j ACCEPT\n\
             -A OUTPUT -p icmpv6 --icmpv6-type 134 -j ACCEPT\n\
             -A OUTPUT -p icmpv6 --icmpv6-type 135 -j ACCEPT\n\
             -A OUTPUT -p icmpv6 --icmpv6-type 136 -j ACCEPT\n\
             -A OUTPUT -p tcp -j REJECT --reject-with tcp-reset\n\
             -A OUTPUT -j REJECT\n\
             COMMIT\n"
        );
        // Without kernel IPv6 and no v6 addresses, v6 table stays empty.
        let no_v6 = render_with_egress(
            &set(&[ip("192.168.65.254")]),
            &set(&[49152]),
            &BTreeSet::new(),
            &BTreeSet::new(),
            true,
            false,
        );
        assert_eq!(no_v6.v6, "");
    }

    #[test]
    fn egress_restricted_holder_adds_host_gateway_once() {
        let mut spec = GuardSpec {
            name: "h".into(),
            image: "i".into(),
            network_options: vec![],
            labels: vec![],
            allowed_ports: BTreeSet::new(),
            egress_restricted: true,
        };
        let args: Vec<_> = holder_args(&spec)
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect();
        assert!(
            args.windows(2)
                .any(|w| w == ["--add-host", "host.docker.internal:host-gateway"]),
            "{args:?}"
        );

        spec.network_options = ["--add-host", "host.docker.internal:host-gateway"]
            .map(OsString::from)
            .to_vec();
        let deduped: Vec<_> = holder_args(&spec)
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect();
        assert_eq!(
            deduped.iter().filter(|a| *a == "--add-host").count(),
            1,
            "{deduped:?}"
        );
    }
}
