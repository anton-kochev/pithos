//! Fixed active guard container plans. No readiness or start authority is
//! implied by constructing or inspecting a plan.
use super::*;
use crate::broker::resources::full_id;
use crate::docker::{ImmutableImageId, mount_plan::MountPlan};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(super) const CLAIM_LABEL: &str = "io.pithos.guard.claim";
fn refused() -> io::Error {
    io::Error::other("guard container does not match its fixed plan")
}
fn name_ok(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HolderNetwork {
    name: Option<String>,
    id: String,
    alias: Option<String>,
    hostname: Option<String>,
    host_mapping: Option<String>,
}
impl HolderNetwork {
    // The existing plain and managed callers produce these fixed options.
    // Interpret them once, then render from typed fields; never append argv
    // from repository configuration to the active guard create command.
    fn parse(options: &[OsString], id: &str) -> io::Result<Self> {
        if !full_id(id) {
            return Err(refused());
        }
        let mut parsed = Self::parse_options(options)?;
        parsed.id = id.into();
        Ok(parsed)
    }
    fn parse_options(options: &[OsString]) -> io::Result<Self> {
        if options.len() > 8 {
            return Err(refused());
        }
        let mut result = Self {
            name: None,
            id: String::new(),
            alias: None,
            hostname: None,
            host_mapping: None,
        };
        let mut options = options.iter();
        while let Some(option) = options.next() {
            let option = option.to_str().ok_or_else(refused)?;
            let (flag, value) = if let Some((flag, value)) = option.split_once('=') {
                (flag, value)
            } else {
                (
                    option,
                    options
                        .next()
                        .and_then(|value| value.to_str())
                        .ok_or_else(refused)?,
                )
            };
            let slot = match flag {
                "--network" if name_ok(value) && !matches!(value, "host" | "none" | "default") => {
                    &mut result.name
                }
                "--network-alias" if name_ok(value) => &mut result.alias,
                "--hostname" if name_ok(value) => &mut result.hostname,
                "--add-host"
                    if value
                        .strip_prefix("host.docker.internal:")
                        .is_some_and(|host| {
                            host == "host-gateway"
                                || host
                                    .parse::<Ipv4Addr>()
                                    .is_ok_and(|ip| ip.is_private() && ip.to_string() == host)
                        }) =>
                {
                    &mut result.host_mapping
                }
                _ => return Err(refused()),
            };
            if slot.replace(value.into()).is_some() {
                return Err(refused());
            }
        }
        if result.alias.is_some() && result.name.as_deref().is_none_or(|name| name == "bridge") {
            return Err(refused());
        }
        Ok(result)
    }
    fn args(&self) -> Vec<OsString> {
        let mut args = vec![];
        for (flag, value) in [
            ("--hostname", &self.hostname),
            ("--add-host", &self.host_mapping),
            ("--network", &self.name),
            ("--network-alias", &self.alias),
        ] {
            if let Some(value) = value {
                args.extend([flag.into(), value.into()]);
            }
        }
        args
    }
    fn expected_mode(&self, actual: &Value) -> bool {
        match self.name.as_deref() {
            Some(name) => actual == name,
            None => matches!(actual.as_str(), Some("default" | "bridge")),
        }
    }
    fn check_endpoint(
        &self,
        network_settings: &Value,
        container_name: &str,
        container_id: &str,
        running: bool,
    ) -> bool {
        let Some(entries) = network_settings["Networks"].as_object() else {
            return false;
        };
        if entries.len() != 1 {
            return false;
        }
        let Some(endpoint) = entries.get(self.name.as_deref().unwrap_or("bridge")) else {
            return false;
        };
        if endpoint["NetworkID"] != self.id && (running || endpoint["NetworkID"] != "") {
            return false;
        }
        match (&self.alias, endpoint.get("Aliases")) {
            (None, None | Some(Value::Null)) => true,
            (expected, Some(Value::Array(aliases))) => {
                let names = aliases
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<BTreeSet<_>>();
                names.len() == aliases.len()
                    && expected
                        .as_ref()
                        .is_none_or(|alias| names.contains(alias.as_str()))
                    && names.iter().all(|name| {
                        *name == container_name
                            || *name == container_id
                            || *name == &container_id[..12]
                            || expected.as_deref() == Some(*name)
                    })
            }
            _ => false,
        }
    }
}

enum Role {
    Holder(HolderNetwork),
    Rules { holder: String },
}
pub(super) struct GuardPlan {
    pub(super) name: String,
    pub(super) image: ImmutableImageId,
    labels: BTreeMap<String, String>,
    role: Role,
    pub(super) mounts: MountPlan,
}
impl GuardPlan {
    pub(super) fn is_holder(&self) -> bool {
        matches!(self.role, Role::Holder(_))
    }
    pub(super) fn selected_network(spec: &GuardSpec) -> io::Result<String> {
        // Parse the fixed options before the engine resolves the name. A
        // create plan still requires the independently observed full ID.
        Ok(HolderNetwork::parse_options(&spec.network_options)?
            .name
            .unwrap_or_else(|| "bridge".into()))
    }
    pub(super) fn holder(
        spec: &GuardSpec,
        image: &ImmutableImageId,
        network_id: &str,
        volumes: &Value,
    ) -> io::Result<Self> {
        Self::new(
            &spec.name,
            image,
            &spec.labels,
            Role::Holder(HolderNetwork::parse(&spec.network_options, network_id)?),
            volumes,
        )
    }
    pub(super) fn rules(
        name: &str,
        image: &ImmutableImageId,
        holder: &str,
        volumes: &Value,
    ) -> io::Result<Self> {
        if !full_id(holder) {
            return Err(refused());
        }
        Self::new(
            name,
            image,
            &[],
            Role::Rules {
                holder: holder.into(),
            },
            volumes,
        )
    }
    fn new(
        name: &str,
        image: &ImmutableImageId,
        labels: &[(String, String)],
        role: Role,
        volumes: &Value,
    ) -> io::Result<Self> {
        if !name_ok(name) || labels.len() > 16 {
            return Err(refused());
        }
        let mut owned = BTreeMap::new();
        for (key, value) in labels {
            if !name_ok(key)
                || key == CLAIM_LABEL
                || value.len() > 4096
                || value.chars().any(char::is_control)
                || owned.insert(key.clone(), value.clone()).is_some()
            {
                return Err(refused());
            }
        }
        let tmpfs = if matches!(role, Role::Rules { .. }) {
            BTreeMap::from([("/run".into(), String::new())])
        } else {
            BTreeMap::new()
        };
        let mounts = MountPlan::new(vec![], vec![], tmpfs, vec![])?;
        mounts.check_image_volumes(volumes)?;
        Ok(Self {
            name: name.into(),
            image: image.clone(),
            labels: owned,
            role,
            mounts,
        })
    }
    fn program(&self) -> &[&str] {
        match self.role {
            Role::Holder(_) => &[],
            Role::Rules { .. } => &["-I", "-c", SCRIPT, "apply"],
        }
    }
    fn user(&self) -> &str {
        match self.role {
            Role::Holder(_) => "501:20",
            Role::Rules { .. } => "0:0",
        }
    }
    fn entrypoint(&self) -> &str {
        match self.role {
            Role::Holder(_) => "/bin/cat",
            Role::Rules { .. } => PYTHON,
        }
    }
    fn labels(&self, claim: &str) -> io::Result<BTreeMap<String, String>> {
        if !full_id(claim) {
            return Err(refused());
        }
        let mut labels = self.labels.clone();
        labels.insert(CLAIM_LABEL.into(), claim.into());
        Ok(labels)
    }
    pub(super) fn args(&self, claim: &str) -> io::Result<Vec<OsString>> {
        let mut args: Vec<OsString> = [
            "create",
            "--restart=no",
            "-i",
            "--pull=never",
            "--name",
            &self.name,
        ]
        .map(OsString::from)
        .into();
        for stream in ["stdin", "stdout", "stderr"] {
            args.extend(["--attach".into(), stream.into()]);
        }
        for (key, value) in self.labels(claim)? {
            args.extend(["--label".into(), format!("{key}={value}").into()]);
        }
        match &self.role {
            Role::Holder(network) => args.extend(network.args()),
            Role::Rules { holder } => {
                args.extend(["--network".into(), format!("container:{holder}").into()])
            }
        }
        args.extend(
            [
                "--read-only",
                "--cap-drop=ALL",
                "--security-opt=no-new-privileges",
                "--user",
                self.user(),
            ]
            .map(OsString::from),
        );
        match self.role {
            Role::Holder(_) => args.extend(["--memory=64m", "--pids-limit=32"].map(OsString::from)),
            Role::Rules { .. } => args.push("--cap-add=NET_ADMIN".into()),
        }
        args.extend(self.mounts.args()?);
        args.extend(["--entrypoint", self.entrypoint(), self.image.as_str()].map(OsString::from));
        args.extend(self.program().iter().map(OsString::from));
        Ok(args)
    }
    fn inspect_policy(&self, value: &Value, id: &str, claim: &str) -> io::Result<()> {
        if !full_id(id) {
            return Err(refused());
        }
        let config = &value["Config"];
        let host = &value["HostConfig"];
        let state = &value["State"];
        let holder = matches!(self.role, Role::Holder(_));
        let labels = config["Labels"].as_object().ok_or_else(refused)?;
        let expected = self.labels(claim)?;
        let empty_array = |v: &Value| v.is_null() || v.as_array().is_some_and(Vec::is_empty);
        let empty_object =
            |v: &Value| v.is_null() || v.as_object().is_some_and(|obj| obj.is_empty());
        let command = json!(self.program());
        if value["Id"] != id
            || value["Name"] != format!("/{}", self.name)
            || value["Image"] != self.image.as_str()
            || config["Image"] != self.image.as_str()
            || config["User"] != self.user()
            || config["Entrypoint"] != json!([self.entrypoint()])
            || (config["Cmd"] != command && !(holder && config["Cmd"].is_null()))
            || value["Path"] != self.entrypoint()
            || value["Args"] != command
            || config["Tty"] != false
            || config["OpenStdin"] != true
            || config["StdinOnce"] != true
            || ["AttachStdin", "AttachStdout", "AttachStderr"]
                .iter()
                .any(|key| config[*key] != true)
            || !expected
                .iter()
                .all(|(key, value)| labels.get(key).and_then(Value::as_str) == Some(value))
            || labels.iter().any(|(key, value)| {
                !value.is_string()
                    || (key.starts_with("io.pithos.guard.") && !expected.contains_key(key))
            })
            || config.get("Volumes").is_none()
            || !empty_object(&config["Volumes"])
            || host["RestartPolicy"] != json!({"Name":"no","MaximumRetryCount":0})
            || host["AutoRemove"] != false
            || host["ReadonlyRootfs"] != true
            || host["Privileged"] != false
            || host["CapDrop"] != json!(["ALL"])
            || (if holder {
                !empty_array(&host["CapAdd"])
            } else {
                host["CapAdd"] != json!(["NET_ADMIN"])
            })
            || !matches!(&host["SecurityOpt"],v if *v==json!(["no-new-privileges"])||*v==json!(["no-new-privileges:true"]))
            || [
                "GroupAdd",
                "Devices",
                "DeviceRequests",
                "Dns",
                "DnsOptions",
                "DnsSearch",
                "Links",
            ]
            .iter()
            .any(|key| !empty_array(&host[*key]))
            || !empty_object(&host["PortBindings"])
            || host["PublishAllPorts"] != false
            || host["PidMode"] != ""
            || host["IpcMode"] != "private"
            || host["UsernsMode"] != ""
            || ["Paused", "Restarting", "Dead", "OOMKilled"]
                .iter()
                .any(|key| state[*key] != false)
            || state["Error"] != ""
        {
            return Err(refused());
        }
        match &self.role {
            Role::Holder(network) => {
                if host["Memory"] != 64 * 1024 * 1024
                    || host["PidsLimit"] != 32
                    || !network.expected_mode(&host["NetworkMode"])
                    || network
                        .hostname
                        .as_ref()
                        .is_some_and(|name| config["Hostname"] != name.as_str())
                    || !match &network.host_mapping {
                        Some(value) => host["ExtraHosts"] == json!([value]),
                        None => empty_array(&host["ExtraHosts"]),
                    }
                {
                    return Err(refused());
                }
            }
            Role::Rules { holder } => {
                if host["NetworkMode"] != format!("container:{holder}")
                    || !empty_array(&host["ExtraHosts"])
                {
                    return Err(refused());
                }
            }
        }
        self.mounts.observe(value, &[])?;
        Ok(())
    }
    pub(super) fn inspect_created(&self, value: &Value, id: &str, claim: &str) -> io::Result<()> {
        self.inspect_policy(value, id, claim)?;
        if value["State"]["Status"] != "created" || value["State"]["Running"] != false {
            return Err(refused());
        }
        // A named alias must be reflected in the created endpoint request.
        // Its bound network identity is independently checked after start.
        if let Role::Holder(network) = &self.role {
            let entries = value["NetworkSettings"]
                .get("Networks")
                .ok_or_else(refused)?;
            let not_assigned =
                entries.is_null() || entries.as_object().is_some_and(|map| map.is_empty());
            if (!not_assigned || network.alias.is_some())
                && !network.check_endpoint(&value["NetworkSettings"], &self.name, id, false)
            {
                return Err(refused());
            }
        }
        Ok(())
    }
    pub(super) fn inspect_running_holder(
        &self,
        value: &Value,
        id: &str,
        claim: &str,
    ) -> io::Result<()> {
        let Role::Holder(network) = &self.role else {
            return Err(refused());
        };
        self.inspect_policy(value, id, claim)?;
        if value["State"]["Status"] != "running"
            || value["State"]["Running"] != true
            || !network.check_endpoint(&value["NetworkSettings"], &self.name, id, true)
        {
            return Err(refused());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn holder_inspection(image: &str, id: &str, claim: &str) -> Value {
        // Independent fixed-role fixture; do not derive expected config from
        // the plan's renderer/accessors under test.
        json!({"Id":id,"Name":"/pithos-holder","Image":image,"Path":"/bin/cat","Args":[],"Config":{"Image":image,"User":"501:20","Entrypoint":["/bin/cat"],"Cmd":null,"Labels":{"io.pithos.guard.claim":claim},"Volumes":null,"Tty":false,"OpenStdin":true,"StdinOnce":true,"AttachStdin":true,"AttachStdout":true,"AttachStderr":true,"Hostname":"pithos-demo"},"HostConfig":{"RestartPolicy":{"Name":"no","MaximumRetryCount":0},"AutoRemove":false,"ReadonlyRootfs":true,"Privileged":false,"CapDrop":["ALL"],"CapAdd":null,"SecurityOpt":["no-new-privileges"],"PublishAllPorts":false,"PidMode":"","IpcMode":"private","UsernsMode":"","Memory":67108864,"PidsLimit":32,"NetworkMode":"bridge","ExtraHosts":null,"Tmpfs":null,"Mounts":null},"Mounts":[],"NetworkSettings":{"Networks":{"bridge":{"NetworkID":"","Aliases":null}}},"State":{"Status":"created","Running":false,"Paused":false,"Restarting":false,"Dead":false,"OOMKilled":false,"Error":""}})
    }
    fn rules_inspection(image: &str, id: &str, claim: &str, holder: &str) -> Value {
        let mut value = holder_inspection(image, id, claim);
        value["Name"] = json!("/pithos-rules");
        value["Config"]["User"] = json!("0:0");
        value["Config"]["Entrypoint"] = json!(["/usr/bin/python3"]);
        value["Path"] = json!("/usr/bin/python3");
        value["Args"] = json!(["-I", "-c", SCRIPT, "apply"]);
        value["Config"]["Cmd"] = value["Args"].clone();
        value["HostConfig"]["Memory"] = json!(0);
        value["HostConfig"]["PidsLimit"] = json!(0);
        value["HostConfig"]["NetworkMode"] = json!(format!("container:{holder}"));
        value["HostConfig"]["CapAdd"] = json!(["NET_ADMIN"]);
        value["HostConfig"]["Tmpfs"] = json!({"/run":""});
        value["NetworkSettings"]["Networks"] = json!({});
        value
    }
    #[test]
    fn active_guard_plans_render_fixed_policy_and_verify_exact_created_inventories() {
        let image = ImmutableImageId::new(&format!("sha256:{}", "a".repeat(64))).unwrap();
        let id = "b".repeat(64);
        let claim = "c".repeat(64);
        let spec = GuardSpec {
            name: "pithos-holder".into(),
            image: "old-tag".into(),
            network_options: vec![
                "--network=bridge".into(),
                "--hostname".into(),
                "pithos-demo".into(),
            ],
            labels: vec![],
            allowed_ports: BTreeSet::new(),
        };
        let plans = [
            GuardPlan::holder(&spec, &image, &id, &json!(null)).unwrap(),
            GuardPlan::rules("pithos-rules", &image, &id, &json!({})).unwrap(),
        ];
        let name_label = format!("io.pithos.guard.claim={claim}");
        let holder_network = format!("container:{id}");
        let expected = [
            vec![
                "create",
                "--restart=no",
                "-i",
                "--pull=never",
                "--name",
                "pithos-holder",
                "--attach",
                "stdin",
                "--attach",
                "stdout",
                "--attach",
                "stderr",
                "--label",
                &name_label,
                "--hostname",
                "pithos-demo",
                "--network",
                "bridge",
                "--read-only",
                "--cap-drop=ALL",
                "--security-opt=no-new-privileges",
                "--user",
                "501:20",
                "--memory=64m",
                "--pids-limit=32",
                "--entrypoint",
                "/bin/cat",
                image.as_str(),
            ],
            vec![
                "create",
                "--restart=no",
                "-i",
                "--pull=never",
                "--name",
                "pithos-rules",
                "--attach",
                "stdin",
                "--attach",
                "stdout",
                "--attach",
                "stderr",
                "--label",
                &name_label,
                "--network",
                &holder_network,
                "--read-only",
                "--cap-drop=ALL",
                "--security-opt=no-new-privileges",
                "--user",
                "0:0",
                "--cap-add=NET_ADMIN",
                "--tmpfs",
                "/run",
                "--entrypoint",
                "/usr/bin/python3",
                image.as_str(),
                "-I",
                "-c",
                SCRIPT,
                "apply",
            ],
        ];
        let fixtures = [
            holder_inspection(image.as_str(), &id, &claim),
            rules_inspection(image.as_str(), &id, &claim, &id),
        ];
        for (i, plan) in plans.iter().enumerate() {
            let args = plan.args(&claim).unwrap();
            assert_eq!(
                args,
                expected[i].iter().map(OsString::from).collect::<Vec<_>>()
            );
            assert_eq!(args[0], "create");
            assert!(
                args.contains(&"--restart=no".into())
                    && args.contains(&"-i".into())
                    && args.contains(&"--read-only".into())
                    && !args.contains(&"--rm".into())
                    && !args.contains(&"-t".into())
            );
            assert!(
                args.contains(&OsString::from(image.as_str())) && !args.contains(&"old-tag".into())
            );
            assert_eq!(args.contains(&"--cap-add=NET_ADMIN".into()), i == 1);
            assert_eq!(args.windows(2).any(|a| a == ["--tmpfs", "/run"]), i == 1);
            assert_eq!(plan.mounts.host_binds().count(), 0);
            assert!(args.contains(&OsString::from(format!("{CLAIM_LABEL}={claim}"))));
            let created = fixtures[i].clone();
            plan.inspect_created(&created, &id, &claim).unwrap();
            if i == 0 {
                let mut wrong = created.clone();
                wrong["NetworkSettings"]["Networks"]["bridge"]["NetworkID"] = json!("f".repeat(64));
                assert!(plan.inspect_created(&wrong, &id, &claim).is_err());
                let mut not_assigned = created.clone();
                not_assigned["NetworkSettings"]["Networks"] = json!({});
                assert!(plan.inspect_created(&not_assigned, &id, &claim).is_ok());
            }
            for (pointer, replacement) in [
                ("/Id", json!("short")),
                ("/Config/Tty", json!(true)),
                ("/Config/Volumes", json!({"/implicit":{}})),
                ("/HostConfig/AutoRemove", json!(true)),
                ("/HostConfig/NetworkMode", json!("none")),
                ("/HostConfig/ReadonlyRootfs", json!(false)),
                ("/HostConfig/CapDrop", json!([])),
                ("/HostConfig/CapAdd", json!(["SYS_ADMIN"])),
                ("/HostConfig/PublishAllPorts", json!(true)),
                ("/HostConfig/Tmpfs", json!({"/other":""})),
                ("/Mounts", json!([{"Type":"volume","Name":"unexpected"}])),
                ("/State/Running", json!(true)),
            ] {
                let mut wrong = created.clone();
                *wrong.pointer_mut(pointer).unwrap() = replacement;
                assert!(
                    plan.inspect_created(&wrong, &id, &claim).is_err(),
                    "{pointer}"
                );
            }
            assert!(
                plan.inspect_created(&created, &id, &"d".repeat(64))
                    .is_err()
            );
        }
    }
    #[test]
    fn active_guard_holder_requires_the_bound_network_and_alias_before_readiness() {
        let image = ImmutableImageId::new(&format!("sha256:{}", "a".repeat(64))).unwrap();
        let network = "b".repeat(64);
        let id = "d".repeat(64);
        let claim = "c".repeat(64);
        let spec = GuardSpec {
            name: "pithos-holder".into(),
            image: "tag".into(),
            network_options: vec![
                "--network".into(),
                "run-net".into(),
                "--network-alias".into(),
                "pithos-dev".into(),
            ],
            labels: vec![],
            allowed_ports: BTreeSet::new(),
        };
        let plan = GuardPlan::holder(&spec, &image, &network, &json!(null)).unwrap();
        let mut value = holder_inspection(image.as_str(), &id, &claim);
        value["HostConfig"]["NetworkMode"] = json!("run-net");
        value["NetworkSettings"]["Networks"] =
            json!({"run-net":{"NetworkID":"","Aliases":["pithos-dev"]}});
        plan.inspect_created(&value, &id, &claim).unwrap();
        value["State"]["Status"] = json!("running");
        value["State"]["Running"] = json!(true);
        assert!(plan.inspect_running_holder(&value, &id, &claim).is_err());
        value["NetworkSettings"]["Networks"]["run-net"]["NetworkID"] = json!(network);
        plan.inspect_running_holder(&value, &id, &claim).unwrap();
        value["NetworkSettings"]["Networks"]["run-net"]["Aliases"] = json!(["pithos-holder"]);
        assert!(plan.inspect_running_holder(&value, &id, &claim).is_err());
    }

    #[test]
    fn active_guard_holder_checks_default_bridge_and_host_mapping_forms() {
        let image = ImmutableImageId::new(&format!("sha256:{}", "a".repeat(64))).unwrap();
        let id = "b".repeat(64);
        let claim = "c".repeat(64);
        for (explicit, host) in [
            (false, "host.docker.internal:host-gateway"),
            (true, "host.docker.internal:172.17.0.1"),
        ] {
            let mut options = vec![
                "--hostname".into(),
                "pithos-demo".into(),
                "--add-host".into(),
                host.into(),
            ];
            if explicit {
                options.push("--network=bridge".into());
            }
            let spec = GuardSpec {
                name: "pithos-holder".into(),
                image: "tag".into(),
                network_options: options,
                labels: vec![("dev.pithos.guard".into(), "demo".into())],
                allowed_ports: BTreeSet::new(),
            };
            let plan = GuardPlan::holder(&spec, &image, &id, &json!(null)).unwrap();
            let mut fixture = holder_inspection(image.as_str(), &id, &claim);
            fixture["HostConfig"]["ExtraHosts"] = json!([host]);
            fixture["Config"]["Labels"]["dev.pithos.guard"] = json!("demo");
            if !explicit {
                fixture["HostConfig"]["NetworkMode"] = json!("default");
            }
            plan.inspect_created(&fixture, &id, &claim).unwrap();
            fixture["HostConfig"]["ExtraHosts"] = json!(null);
            assert!(plan.inspect_created(&fixture, &id, &claim).is_err());
        }
    }
    #[test]
    fn active_guard_plan_accepts_only_the_fixed_host_selected_network_options() {
        let image = ImmutableImageId::new(&format!("sha256:{}", "a".repeat(64))).unwrap();
        let mut spec = GuardSpec {
            name: "pithos-demo-net".into(),
            image: "mutable-tag".into(),
            network_options: vec![
                "--hostname".into(),
                "pithos-demo".into(),
                "--add-host".into(),
                "host.docker.internal:host-gateway".into(),
                "--network".into(),
                "run-net".into(),
                "--network-alias".into(),
                "pithos-dev".into(),
            ],
            labels: vec![("dev.pithos.browser-run".into(), "fixture".into())],
            allowed_ports: BTreeSet::new(),
        };
        let id = "b".repeat(64);
        assert!(GuardPlan::holder(&spec, &image, &id, &json!(null)).is_ok());
        assert!(GuardPlan::holder(&spec, &image, &id, &json!({"/implicit":{}})).is_err());
        assert!(GuardPlan::holder(&spec, &image, "short", &json!(null)).is_err());
        spec.network_options
            .extend(["--network".into(), "bridge".into()]);
        assert!(GuardPlan::holder(&spec, &image, &id, &json!(null)).is_err());
        spec.network_options = vec!["--network".into(), "host".into()];
        assert!(GuardPlan::holder(&spec, &image, &id, &json!(null)).is_err());
    }
}
