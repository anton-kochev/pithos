//! Typed, explicit runtime mount inventory for active Docker owners.
use super::VolumeName;
use crate::worktree_trust::mounts::HostBind;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    io,
    path::{Path, PathBuf},
};

fn refused() -> io::Error {
    io::Error::other("container mount inventory is not the admitted plan")
}
pub(super) fn absolute(path: &Path) -> io::Result<&str> {
    path.to_str()
        .filter(|s| crate::broker::resources::absolute_path(s))
        .ok_or_else(refused)
}
fn target_field(key: &str, target: &Path) -> io::Result<String> {
    let target = absolute(target)?;
    Ok(if target.contains([',', '"']) {
        format!("\"{key}={}\"", target.replace('"', "\"\""))
    } else {
        format!("{key}={target}")
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BindMount {
    pub bind: HostBind,
    pub cached: bool,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct VolumeMount {
    pub name: VolumeName,
    pub target: PathBuf,
    pub writable: bool,
    pub nocopy: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct VolumeObservation {
    name: String,
    driver: String,
    scope: String,
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    options: Option<BTreeMap<String, String>>,
    mountpoint: PathBuf,
    created_at: Option<String>,
}

impl VolumeObservation {
    pub(super) const FORMAT: &'static str = r#"{"name":{{json .Name}},"driver":{{json .Driver}},"scope":{{json .Scope}},"options":{{json .Options}},"mountpoint":{{json .Mountpoint}},"created_at":{{json .CreatedAt}}}"#;
    pub(super) fn supported(&self, name: &VolumeName) -> bool {
        self.name == name.as_str()
            && self.driver == "local"
            && self.scope == "local"
            && self.options.as_ref().is_none_or(BTreeMap::is_empty)
            && absolute(&self.mountpoint).is_ok()
            && self
                .created_at
                .as_ref()
                .is_none_or(|stamp| stamp.len() <= 128 && !stamp.chars().any(char::is_control))
    }
    pub(super) fn parse(bytes: &[u8], name: &VolumeName) -> io::Result<Self> {
        let volume: Self = serde_json::from_slice(bytes).map_err(|_| refused())?;
        if !volume.supported(name) {
            return Err(refused());
        }
        Ok(volume)
    }
}

pub(super) struct MountPlan {
    binds: Vec<BindMount>,
    volumes: Vec<VolumeMount>,
    tmpfs: BTreeMap<String, String>,
    structured_tmpfs: Vec<PathBuf>,
}
impl MountPlan {
    pub(super) fn new(
        binds: Vec<BindMount>,
        volumes: Vec<VolumeMount>,
        tmpfs: BTreeMap<String, String>,
        structured_tmpfs: Vec<PathBuf>,
    ) -> io::Result<Self> {
        let mut targets = BTreeSet::<PathBuf>::new();
        for volume in &volumes {
            absolute(&volume.target)?;
            if !targets.insert(volume.target.clone()) {
                return Err(refused());
            }
        }
        for planned in &binds {
            let bind = &planned.bind;
            absolute(&bind.source)?;
            absolute(&bind.destination)?;
            if bind.source.canonicalize()? != bind.source
                || (planned.cached && !bind.writable)
                || !targets.insert(bind.destination.clone())
            {
                return Err(refused());
            }
        }
        for target in &structured_tmpfs {
            absolute(target)?;
            if !targets.insert(target.clone()) {
                return Err(refused());
            }
        }
        for (target, options) in &tmpfs {
            absolute(Path::new(target))?;
            if target.contains(':')
                || options.chars().any(char::is_control)
                || !targets.insert(target.into())
            {
                return Err(refused());
            }
        }
        Ok(Self {
            binds,
            volumes,
            tmpfs,
            structured_tmpfs,
        })
    }
    pub(super) fn args(&self) -> io::Result<Vec<OsString>> {
        let mut args = Vec::new();
        for volume in &self.volumes {
            let mut option = format!(
                "type=volume,source={},{}",
                volume.name.as_str(),
                target_field("target", &volume.target)?
            );
            if !volume.writable {
                option.push_str(",readonly");
            }
            if volume.nocopy {
                option.push_str(",volume-nocopy");
            }
            args.extend(["--mount".into(), option.into()]);
        }
        for planned in &self.binds {
            let bind = &planned.bind;
            let source = absolute(&bind.source)?.replace('"', "\"\"");
            let target = absolute(&bind.destination)?.replace('"', "\"\"");
            let mut option = format!("type=bind,\"source={source}\",\"target={target}\"");
            if !bind.writable {
                option.push_str(",readonly");
            }
            if planned.cached {
                option.push_str(",consistency=cached");
            }
            args.extend(["--mount".into(), option.into()]);
        }
        for target in &self.structured_tmpfs {
            args.extend([
                "--mount".into(),
                format!(
                    "type=tmpfs,{},tmpfs-mode=1777",
                    target_field("destination", target)?
                )
                .into(),
            ]);
        }
        for (target, options) in &self.tmpfs {
            // An empty option string represents Docker's bare --tmpfs path.
            // Preserve the existing rules helper's default options verbatim.
            let arg = if options.is_empty() {
                target.clone()
            } else {
                format!("{target}:{options}")
            };
            args.extend(["--tmpfs".into(), arg.into()]);
        }
        Ok(args)
    }
    /// Only explicit structured tmpfs masks may cover declared image volumes
    /// (the supported Postgres plan). Never accept an anonymous volume.
    pub(super) fn check_image_volumes(&self, declared: &Value) -> io::Result<()> {
        if declared.is_null() {
            return Ok(());
        }
        let declared = declared.as_object().ok_or_else(refused)?;
        for (target, entry) in declared {
            absolute(Path::new(target))?;
            if !entry.as_object().is_some_and(|m| m.is_empty())
                || !self
                    .structured_tmpfs
                    .iter()
                    .any(|mask| mask == Path::new(target))
            {
                return Err(refused());
            }
        }
        Ok(())
    }
    pub(super) fn host_binds(&self) -> impl Iterator<Item = &HostBind> {
        self.binds.iter().map(|p| &p.bind)
    }
    pub(super) fn observe(
        &self,
        container: &Value,
        volumes: &[VolumeObservation],
    ) -> io::Result<(Vec<HostBind>, Vec<HostBind>)> {
        let host = container
            .get("HostConfig")
            .and_then(Value::as_object)
            .ok_or_else(refused)?;
        for key in ["Binds", "VolumesFrom"] {
            if !host
                .get(key)
                .is_none_or(|v| v.is_null() || v.as_array().is_some_and(Vec::is_empty))
            {
                return Err(refused());
            }
        }
        let tmpfs = host.get("Tmpfs");
        if !(if self.tmpfs.is_empty() {
            tmpfs.is_none_or(|v| v.is_null() || v.as_object().is_some_and(|m| m.is_empty()))
        } else {
            tmpfs == Some(&json!(self.tmpfs))
        }) {
            return Err(refused());
        }
        if !host
            .get("VolumeDriver")
            .is_none_or(|v| v.is_null() || v.as_str() == Some(""))
        {
            return Err(refused());
        }
        let names: BTreeSet<_> = self.volumes.iter().map(|v| v.name.as_str()).collect();
        if names.len() != volumes.len()
            || names
                .iter()
                .any(|name| volumes.iter().filter(|v| v.name == **name).count() != 1)
        {
            return Err(refused());
        }
        let empty =
            self.volumes.is_empty() && self.binds.is_empty() && self.structured_tmpfs.is_empty();
        let configured = mount_array(host.get("Mounts"), empty)?;
        let actual = mount_array(Some(container.get("Mounts").ok_or_else(refused)?), empty)?;
        Ok((
            self.observe_inventory(configured, true, volumes)?,
            self.observe_inventory(actual, false, volumes)?,
        ))
    }
    fn observe_inventory(
        &self,
        mounts: &[Value],
        configured: bool,
        volumes: &[VolumeObservation],
    ) -> io::Result<Vec<HostBind>> {
        if mounts.len() != self.volumes.len() + self.binds.len() + self.structured_tmpfs.len() {
            return Err(refused());
        }
        let mut seen = BTreeSet::new();
        let mut observed = Vec::new();
        let target_key = if configured { "Target" } else { "Destination" };
        for mount in mounts {
            let target = mount[target_key]
                .as_str()
                .filter(|s| crate::broker::resources::absolute_path(s))
                .ok_or_else(refused)?;
            if !seen.insert(target) {
                return Err(refused());
            }
            if let Some(bind) = self
                .binds
                .iter()
                .find(|p| p.bind.destination == Path::new(target))
            {
                observed.push(observe_bind(mount, bind, target, configured)?);
                continue;
            }
            if self.structured_tmpfs.iter().any(|p| p == Path::new(target)) {
                let wanted = if configured {
                    let mut wanted =
                        json!({"Type":"tmpfs","Target":target,"TmpfsOptions":{"Mode":0o1777}});
                    if mount.get("ReadOnly").is_some() {
                        wanted["ReadOnly"] = json!(false);
                    }
                    wanted
                } else {
                    let mut wanted = json!({"Type":"tmpfs","Source":"","Destination":target,"RW":true,"Mode":"","Propagation":""});
                    for key in ["Name", "Driver"] {
                        if mount.get(key).is_some() {
                            wanted[key] = json!("");
                        }
                    }
                    wanted
                };
                if *mount != wanted {
                    return Err(refused());
                }
                continue;
            }
            let plan = self
                .volumes
                .iter()
                .find(|v| v.target == Path::new(target))
                .ok_or_else(refused)?;
            let volume = volumes
                .iter()
                .find(|v| v.supported(&plan.name))
                .ok_or_else(refused)?;
            let wanted = if configured {
                let mut wanted =
                    json!({"Type":"volume","Source":plan.name.as_str(),"Target":target});
                if !plan.writable || mount.get("ReadOnly").is_some() {
                    wanted["ReadOnly"] = json!(!plan.writable);
                }
                if plan.nocopy {
                    wanted["VolumeOptions"] = json!({"NoCopy":true});
                }
                wanted
            } else {
                json!({"Type":"volume","Name":plan.name.as_str(),"Driver":"local","Source":absolute(&volume.mountpoint)?,"Destination":target,"RW":plan.writable,"Mode":"","Propagation":""})
            };
            if *mount != wanted {
                return Err(refused());
            }
        }
        Ok(observed)
    }
}
fn observe_bind(
    mount: &Value,
    planned: &BindMount,
    target: &str,
    configured: bool,
) -> io::Result<HostBind> {
    if mount["Type"] != "bind" {
        return Err(refused());
    }
    let source = desktop_source(mount["Source"].as_str().ok_or_else(refused)?);
    absolute(&source)?;
    let writable = if configured {
        !mount
            .get("ReadOnly")
            .map(|v| v.as_bool().ok_or_else(refused))
            .transpose()?
            .unwrap_or(false)
    } else {
        mount["RW"].as_bool().ok_or_else(refused)?
    };
    let bind = HostBind {
        source,
        destination: target.into(),
        writable,
    };
    if bind != planned.bind {
        return Err(refused());
    }
    let wanted = if configured {
        let mut wanted = json!({"Type":"bind","Source":mount["Source"],"Target":target});
        if !writable || mount.get("ReadOnly").is_some() {
            wanted["ReadOnly"] = json!(!writable);
        }
        if planned.cached {
            wanted["Consistency"] = json!("cached");
        }
        wanted
    } else {
        let mut wanted = json!({"Type":"bind","Source":mount["Source"],"Destination":target,"RW":writable,"Mode":"","Propagation":"rprivate"});
        for key in ["Name", "Driver"] {
            if mount.get(key).is_some() {
                wanted[key] = json!("");
            }
        }
        wanted
    };
    if *mount != wanted {
        return Err(refused());
    }
    Ok(bind)
}
fn desktop_source(source: &str) -> PathBuf {
    if cfg!(target_os = "macos") {
        if let Some(host) = source.strip_prefix("/host_mnt/") {
            return format!("/{host}").into();
        }
    }
    source.into()
}
fn mount_array(value: Option<&Value>, empty: bool) -> io::Result<&[Value]> {
    match value {
        None | Some(Value::Null) if empty => Ok(&[]),
        Some(Value::Array(entries)) => Ok(entries),
        _ => Err(refused()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    fn volume() -> VolumeObservation {
        serde_json::from_value(json!({"name":"pithos-home-demo","driver":"local","scope":"local","options":null,"mountpoint":"/var/lib/docker/volumes/demo/_data","created_at":"2026-12-08T00:00:00Z"})).unwrap()
    }
    #[test]
    fn helper_plan_preserves_bare_run_tmpfs_without_implicit_volume_authority() {
        let plan = MountPlan::new(
            vec![],
            vec![],
            BTreeMap::from([("/run".into(), String::new())]),
            vec![],
        )
        .unwrap();
        assert_eq!(plan.args().unwrap(), ["--tmpfs", "/run"]);
        assert_eq!(plan.host_binds().count(), 0);
        let observed = json!({"HostConfig":{"Tmpfs":{"/run":""},"Mounts":null},"Mounts":[]});
        assert_eq!(plan.observe(&observed, &[]).unwrap(), (vec![], vec![]));
        let mut wrong = observed.clone();
        wrong["HostConfig"]["Tmpfs"]["/run"] = json!("rw");
        assert!(plan.observe(&wrong, &[]).is_err());
        assert!(
            plan.observe(&json!({"HostConfig":{},"Mounts":[]}), &[])
                .is_err()
        );
        assert!(plan.check_image_volumes(&json!({"/run":{}})).is_err());
    }

    #[test]
    fn helper_plan_accepts_only_explicit_tmpfs_masks_for_declared_image_volumes() {
        let tmpfs = BTreeMap::from([("/tmp".into(), "rw,nosuid,nodev,size=256m,mode=1777".into())]);
        let declared = json!({"/var/lib/postgresql/data":{}});
        let plan = MountPlan::new(
            vec![],
            vec![],
            tmpfs.clone(),
            vec![
                "/var/lib/postgresql/data".into(),
                "/var/run/postgresql".into(),
            ],
        )
        .unwrap();
        assert_eq!(
            plan.args().unwrap(),
            [
                "--mount",
                "type=tmpfs,destination=/var/lib/postgresql/data,tmpfs-mode=1777",
                "--mount",
                "type=tmpfs,destination=/var/run/postgresql,tmpfs-mode=1777",
                "--tmpfs",
                "/tmp:rw,nosuid,nodev,size=256m,mode=1777"
            ]
        );
        plan.check_image_volumes(&declared).unwrap();
        assert!(plan.check_image_volumes(&json!({"/other":{}})).is_err());
        assert!(
            plan.check_image_volumes(&json!({"/var/lib/postgresql/data":null}))
                .is_err()
        );
        let actual = json!({"HostConfig":{"Tmpfs":tmpfs,"Mounts":[{"Type":"tmpfs","Target":"/var/lib/postgresql/data","TmpfsOptions":{"Mode":1023}},{"Type":"tmpfs","Target":"/var/run/postgresql","TmpfsOptions":{"Mode":1023}}]},"Mounts":[{"Type":"tmpfs","Source":"","Destination":"/var/run/postgresql","RW":true,"Mode":"","Propagation":""},{"Type":"tmpfs","Source":"","Destination":"/var/lib/postgresql/data","RW":true,"Mode":"","Propagation":""}]});
        assert_eq!(plan.observe(&actual, &[]).unwrap(), (vec![], vec![]));
        for (p, value) in [
            ("/HostConfig/Tmpfs/~1tmp", json!("rw")),
            ("/HostConfig/Mounts/0/TmpfsOptions/Mode", json!(0)),
            ("/Mounts/1/Type", json!("volume")),
            (
                "/Mounts/1/Source",
                json!("/var/lib/docker/volumes/fixture/_data"),
            ),
            ("/Mounts/0/RW", json!(false)),
        ] {
            let mut wrong = actual.clone();
            *wrong.pointer_mut(p).unwrap() = value;
            assert!(plan.observe(&wrong, &[]).is_err(), "accepted {p}");
        }
        assert!(MountPlan::new(vec![], vec![], tmpfs.clone(), vec!["/tmp".into()]).is_err());
        let empty = MountPlan::new(vec![], vec![], BTreeMap::new(), vec![]).unwrap();
        assert!(empty.check_image_volumes(&declared).is_err());
        assert!(empty.check_image_volumes(&json!(null)).is_ok());
    }

    #[test]
    fn explicit_helper_plan_confirms_both_bind_inventories_and_preserves_csv() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let writable = root.join("work,space\"x");
        std::fs::create_dir(&writable).unwrap();
        let config = root.join("config.json");
        std::fs::write(&config, b"{}").unwrap();
        let binds = vec![
            HostBind {
                source: writable.clone(),
                destination: "/sessions".into(),
                writable: true,
            },
            HostBind {
                source: config.clone(),
                destination: "/run/client.json".into(),
                writable: false,
            },
        ];
        let plan = MountPlan::new(
            vec![
                BindMount {
                    bind: binds[0].clone(),
                    cached: true,
                },
                BindMount {
                    bind: binds[1].clone(),
                    cached: false,
                },
            ],
            vec![],
            BTreeMap::new(),
            vec![],
        )
        .unwrap();
        let args = plan.args().unwrap();
        assert_eq!(
            args[1],
            format!(
                "type=bind,\"source={}\",\"target=/sessions\",consistency=cached",
                writable.to_str().unwrap().replace('"', "\"\"")
            )
            .as_str()
        );
        assert_eq!(
            args[3],
            format!(
                "type=bind,\"source={}\",\"target=/run/client.json\",readonly",
                config.display()
            )
            .as_str()
        );
        let actual = json!({"HostConfig":{"Mounts":[{"Type":"bind","Source":writable,"Target":"/sessions","Consistency":"cached"},{"Type":"bind","Source":config,"Target":"/run/client.json","ReadOnly":true}]},"Mounts":[{"Type":"bind","Source":config,"Destination":"/run/client.json","RW":false,"Mode":"","Propagation":"rprivate"},{"Type":"bind","Source":writable,"Destination":"/sessions","RW":true,"Mode":"","Propagation":"rprivate"}]});
        let (configured, effective) = plan.observe(&actual, &[]).unwrap();
        assert_eq!(configured, binds);
        assert_eq!(effective, vec![binds[1].clone(), binds[0].clone()]);
        for (p, v) in [
            ("/HostConfig/Mounts/0/Consistency", json!("delegated")),
            ("/HostConfig/Mounts/1/ReadOnly", json!(false)),
            ("/Mounts/0/Mode", json!("rw")),
            ("/Mounts/1/Propagation", json!("rshared")),
            ("/Mounts/1/Source", json!("/other")),
        ] {
            let mut wrong = actual.clone();
            *wrong.pointer_mut(p).unwrap() = v;
            assert!(plan.observe(&wrong, &[]).is_err(), "accepted {p}");
        }
        let mut duplicate = actual.clone();
        duplicate["Mounts"][0] = duplicate["Mounts"][1].clone();
        assert!(plan.observe(&duplicate, &[]).is_err());
    }

    #[test]
    fn explicit_helper_plan_checks_volume_only_and_empty_bind_inventories() {
        let name = VolumeName::new("pithos-home-demo").unwrap();
        let plan = MountPlan::new(
            vec![],
            vec![VolumeMount {
                name,
                target: "/legacy".into(),
                writable: false,
                nocopy: true,
            }],
            BTreeMap::new(),
            vec![],
        )
        .unwrap();
        assert_eq!(
            plan.args().unwrap(),
            [
                "--mount",
                "type=volume,source=pithos-home-demo,target=/legacy,readonly,volume-nocopy"
            ]
        );
        let actual = json!({"HostConfig":{"Mounts":[{"Type":"volume","Source":"pithos-home-demo","Target":"/legacy","ReadOnly":true,"VolumeOptions":{"NoCopy":true}}],"Binds":null,"VolumesFrom":null},"Mounts":[{"Type":"volume","Name":"pithos-home-demo","Source":"/var/lib/docker/volumes/demo/_data","Destination":"/legacy","Driver":"local","Mode":"","RW":false,"Propagation":""}]});
        let v = volume();
        assert_eq!(
            plan.observe(&actual, std::slice::from_ref(&v)).unwrap(),
            (vec![], vec![])
        );
        for (pointer, replacement) in [
            ("/HostConfig/Mounts/0/ReadOnly", json!(false)),
            ("/HostConfig/Mounts/0/VolumeOptions/NoCopy", json!(false)),
            ("/Mounts/0/Source", json!("/other")),
            ("/Mounts/0/RW", json!(true)),
            ("/Mounts/0/Driver", json!("other")),
        ] {
            let mut wrong = actual.clone();
            *wrong.pointer_mut(pointer).unwrap() = replacement;
            assert!(
                plan.observe(&wrong, std::slice::from_ref(&v)).is_err(),
                "accepted {pointer}"
            );
        }
        assert!(plan.observe(&actual, &[]).is_err());
        let mut changed = v.clone();
        changed.options = Some(BTreeMap::from([("device".into(), "fixture".into())]));
        assert!(plan.observe(&actual, &[changed]).is_err());
        let empty = MountPlan::new(vec![], vec![], BTreeMap::new(), vec![]).unwrap();
        assert!(empty.args().unwrap().is_empty());
        // The engine omits an empty configured Mounts field, but the
        // effective inventory still has to be observed independently.
        assert_eq!(
            empty
                .observe(&json!({"HostConfig":{},"Mounts":[]}), &[])
                .unwrap(),
            (vec![], vec![])
        );
        assert!(empty.observe(&json!({"HostConfig":{}}), &[]).is_err());
        assert!(empty.observe(&actual, &[]).is_err());
    }
}
