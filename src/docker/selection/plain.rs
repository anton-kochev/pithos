//! Frozen CLI selection for active plain admission, not managed broker policy.
use crate::{
    docker::managed::{FrozenPath, parents_unchanged, trusted_parents},
    lifecycle::{Outcome, Supervisor},
};
use serde::{
    Deserialize,
    de::{IgnoredAny, MapAccess, Visitor},
};
use std::{
    collections::BTreeMap,
    ffi::{CString, OsStr, OsString},
    fs,
    io::{self, Read},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
    },
    path::{Component, Path, PathBuf},
    process::Command,
};

const CONTEXT_FORMAT: &str = r#"{"name":{{json .Name}},"host":{{json .Endpoints.docker.Host}},"skip_tls_verify":{{json .Endpoints.docker.SkipTLSVerify}},"tls":{{json .TLSMaterial}}}"#;

fn refused() -> io::Error {
    io::Error::other("plain Docker admission requires a stable local Unix selection")
}

pub(in crate::docker) struct PlainSnapshot {
    cwd: PathBuf,
    environment: BTreeMap<OsString, OsString>,
}

impl PlainSnapshot {
    pub(in crate::docker) fn capture() -> io::Result<Self> {
        Ok(Self {
            cwd: std::env::current_dir()?,
            environment: std::env::vars_os().collect(),
        })
    }

    #[cfg(test)]
    pub(in crate::docker) fn fixture(
        cwd: PathBuf,
        environment: BTreeMap<OsString, OsString>,
    ) -> Self {
        Self { cwd, environment }
    }

    fn value(&self, key: &str) -> Option<&OsStr> {
        self.environment
            .get(OsStr::new(key))
            .map(OsString::as_os_str)
            .filter(|v| !v.is_empty())
    }

    fn executable(&self) -> io::Result<FrozenPath> {
        let path = match self.environment.get(OsStr::new("PATH")) {
            Some(path) => path.clone(),
            None => default_search_path()?,
        };
        for dir in std::env::split_paths(&path) {
            let candidate = self.cwd.join(dir).join("docker");
            let metadata = match fs::metadata(&candidate) {
                Ok(metadata) => metadata,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound
                            | io::ErrorKind::NotADirectory
                            | io::ErrorKind::PermissionDenied
                    ) =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            };
            if !metadata.is_file() || metadata.mode() & 0o111 == 0 || !can_execute(&candidate)? {
                continue;
            }
            let resolved = candidate.canonicalize()?;
            let frozen = FrozenPath::capture(&resolved).map_err(|_| refused())?;
            if !frozen.metadata.is_file()
                || frozen.metadata.mode() & 0o111 == 0
                || frozen.metadata.mode() & 0o022 != 0
                || !owned(&frozen.metadata)
            {
                return Err(refused());
            }
            return Ok(frozen);
        }
        Err(refused())
    }

    fn config(&self) -> io::Result<ConfigRoot> {
        let supplied = if let Some(config) = self.value("DOCKER_CONFIG") {
            self.cwd.join(config)
        } else {
            let home = match self.value("HOME") {
                Some(home) => PathBuf::from(home),
                None => crate::worktree_trust::transition::account_home()?,
            };
            self.cwd.join(home).join(".docker")
        };
        // Docker's CLI config.SetDir uses filepath.Clean before opening
        // the path. Clean lexically before resolving symlinks to match it.
        let mut cleaned = PathBuf::from("/");
        for component in supplied.components() {
            match component {
                Component::RootDir | Component::CurDir => {}
                Component::ParentDir => {
                    cleaned.pop();
                }
                Component::Normal(part) => cleaned.push(part),
                Component::Prefix(_) => return Err(refused()),
            }
        }
        ConfigRoot::capture(cleaned)
    }

    fn invocation(&self, executable: &FrozenPath, config: &ConfigRoot) -> Command {
        let mut command = Command::new(&executable.resolved);
        command
            .env_clear()
            .envs(&self.environment)
            .current_dir(&self.cwd)
            .arg("--config")
            .arg(&config.path);
        command
    }
}

fn default_search_path() -> io::Result<OsString> {
    let mut buffer = [0u8; 4096];
    // SAFETY: confstr writes at most the specified buffer size, including NUL.
    let len = unsafe { libc::confstr(libc::_CS_PATH, buffer.as_mut_ptr().cast(), buffer.len()) };
    if len == 0 || len > buffer.len() || buffer[len - 1] != 0 {
        return Err(refused());
    }
    Ok(OsString::from_vec(buffer[..len - 1].to_vec()))
}

fn can_execute(path: &Path) -> io::Result<bool> {
    let path = CString::new(path.as_os_str().as_bytes()).map_err(|_| refused())?;
    // SAFETY: valid NUL-terminated path; faccessat checks the effective UID/GID.
    if unsafe { libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::X_OK, libc::AT_EACCESS) } == 0
    {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    if matches!(
        error.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
    ) {
        Ok(false)
    } else {
        Err(error)
    }
}

fn owned(metadata: &fs::Metadata) -> bool {
    // SAFETY: a scalar effective account query.
    [0, unsafe { libc::geteuid() }].contains(&metadata.uid())
}

/// The normal CLI config may contain more than static broker settings and
/// may not exist yet. Pin the existing directory/ancestors, not its contents.
struct ConfigRoot {
    supplied: PathBuf,
    path: PathBuf,
    anchor: PathBuf,
    parents: Vec<(PathBuf, fs::Metadata)>,
}

impl ConfigRoot {
    fn resolve(supplied: &Path) -> io::Result<(PathBuf, PathBuf)> {
        let mut cursor = supplied;
        let mut tail = Vec::new();
        let anchor = loop {
            match cursor.canonicalize() {
                Ok(path) => break path,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    if fs::symlink_metadata(cursor).is_ok() {
                        return Err(refused());
                    }
                    tail.push(cursor.file_name().ok_or_else(refused)?.to_owned());
                    cursor = cursor.parent().ok_or_else(refused)?;
                }
                Err(error) => return Err(error),
            }
        };
        let mut path = anchor.clone();
        for component in tail.into_iter().rev() {
            path.push(component);
        }
        Ok((path, anchor))
    }

    fn capture(supplied: PathBuf) -> io::Result<Self> {
        let (path, anchor) = Self::resolve(&supplied)?;
        if !anchor.is_dir() {
            return Err(refused());
        }
        let parents = trusted_parents(&anchor.join("config.json")).map_err(|_| refused())?;
        let root = Self {
            supplied,
            path,
            anchor,
            parents,
        };
        if !root.unchanged() {
            return Err(refused());
        }
        Ok(root)
    }

    fn unchanged(&self) -> bool {
        parents_unchanged(&self.parents)
            && Self::resolve(&self.supplied)
                .is_ok_and(|(path, anchor)| path == self.path && anchor == self.anchor)
    }

    // Docker chooses proxy settings by exact daemon host, falling back to
    // the default profile. Do not silently change endpoint-specific settings
    // when a Desktop socket alias must be replaced by its canonical path.
    fn alias_proxy_free(&self, observed: &str, endpoint: &str) -> io::Result<()> {
        if observed == endpoint {
            return Ok(());
        }
        let file = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(self.path.join("config.json"))
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        };
        const MAX_CONFIG: usize = 1024 * 1024;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.len() > MAX_CONFIG as u64 {
            return Err(refused());
        }
        let mut bytes = Vec::new();
        file.take(MAX_CONFIG as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > MAX_CONFIG {
            return Err(refused());
        }
        if bytes.iter().all(u8::is_ascii_whitespace) {
            return Ok(());
        }
        let proxies: ProxyKeys = serde_json::from_slice(&bytes).map_err(|_| refused())?;
        if proxies.0.contains_key(observed) || proxies.0.contains_key(endpoint) {
            return Err(refused());
        }
        Ok(())
    }
}

// Ignore all credential values. Duplicate/case-variant proxy fields must not
// hide an endpoint-specific profile under a different JSON interpretation.
struct ProxyKeys(BTreeMap<String, IgnoredAny>);
impl<'de> Deserialize<'de> for ProxyKeys {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ConfigVisitor;
        impl<'de> Visitor<'de> for ConfigVisitor {
            type Value = ProxyKeys;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("Docker CLI config object")
            }
            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut proxies = None;
                while let Some(key) = map.next_key::<String>()? {
                    // Be conservative about Go's Unicode field-name folding
                    // when rewriting the endpoint could change proxy choice.
                    if !key.is_ascii() {
                        return Err(serde::de::Error::custom("ambiguous config field"));
                    }
                    if key.eq_ignore_ascii_case("proxies") {
                        if proxies.is_some() {
                            return Err(serde::de::Error::custom("duplicate proxy settings"));
                        }
                        proxies = Some(
                            map.next_value::<Option<BTreeMap<String, IgnoredAny>>>()?
                                .unwrap_or_default(),
                        );
                    } else {
                        map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(ProxyKeys(proxies.unwrap_or_default()))
            }
        }
        deserializer.deserialize_map(ConfigVisitor)
    }
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct ContextObservation {
    name: String,
    host: String,
    skip_tls_verify: Option<bool>,
    tls: serde_json::Value,
}

impl ContextObservation {
    fn read(supervisor: &mut Supervisor, command: &mut Command) -> io::Result<Self> {
        command.args(["context", "inspect", "--format", CONTEXT_FORMAT]);
        let bytes = read_control(supervisor, command)?;
        let value: Self = serde_json::from_slice(&bytes).map_err(|_| refused())?;
        if value.name.is_empty()
            || value.name.len() > 256
            || value.name.chars().any(char::is_control)
            || value.skip_tls_verify == Some(true)
            || !(value.tls.is_null() || value.tls.as_object().is_some_and(|v| v.is_empty()))
        {
            return Err(refused());
        }
        Ok(value)
    }
}

/// The caller keeps its supervisor even on error, including an unresolved
/// read-only child. A partial result never supplies selection evidence.
fn read_control(supervisor: &mut Supervisor, command: &mut Command) -> io::Result<Vec<u8>> {
    let report = supervisor.execute(command).map_err(|_| refused())?;
    if !matches!(report.outcome,Outcome::Exited(status) if status.success())
        || report.signal_error
        || report.wait_error
        || !report.stdout.is_complete()
        || !report.stderr.is_complete()
        || !report.stderr.raw_bytes().is_empty()
    {
        return Err(refused());
    }
    Ok(report.stdout.raw_bytes().to_vec())
}

/// Live read-side owner. A different observed daemon or invalidated path
/// permanently disqualifies this handle, even if the old selection returns.
pub(in crate::docker) struct PlainEngine {
    selection: PlainSelection,
    daemon: Option<String>,
    changed: bool,
}

impl PlainEngine {
    pub(in crate::docker) fn new(selection: PlainSelection) -> Self {
        Self {
            selection,
            daemon: None,
            changed: false,
        }
    }

    /// Both spellings matter when an active plan checks its writable sources
    /// against the original CLI's host control locations. The resolved config
    /// path is included even if the directory does not exist yet.
    pub(in crate::docker) fn control_paths(&self) -> Vec<PathBuf> {
        let selected = &self.selection;
        vec![
            selected.executable.resolved.clone(),
            selected.socket.resolved.clone(),
            PathBuf::from(
                selected
                    .observed_endpoint
                    .strip_prefix("unix://")
                    .expect("validated local endpoint"),
            ),
            selected.config.supplied.clone(),
            selected.config.path.clone(),
        ]
    }

    fn verify(&mut self) -> io::Result<()> {
        if self.changed || self.selection.verify().is_err() {
            self.changed = true;
            return Err(refused());
        }
        Ok(())
    }

    pub(in crate::docker) fn command(
        &mut self,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    ) -> io::Result<Command> {
        self.verify()?;
        self.selection
            .command(args)
            .inspect_err(|_| self.changed = true)
    }

    pub(in crate::docker) fn origin(
        &mut self,
        supervisor: &mut Supervisor,
    ) -> io::Result<crate::worktree_trust::admission::EngineOrigin> {
        use crate::worktree_trust::admission::EngineOrigin;
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Daemon {
            id: String,
            os_type: String,
        }
        let mut command = self.command([
            "info",
            "--format",
            r#"{"id":{{json .ID}},"os_type":{{json .OSType}}}"#,
        ])?;
        let result = read_control(supervisor, &mut command);
        self.verify()?;
        let observed: Daemon = serde_json::from_slice(&result?).map_err(|_| refused())?;
        if observed.os_type != "linux" || self.daemon.as_ref().is_some_and(|id| id != &observed.id)
        {
            self.changed = true;
            return Err(refused());
        }
        let origin = EngineOrigin::new(self.selection.digest(), observed.id.clone())?;
        self.daemon = Some(observed.id);
        Ok(origin)
    }

    /// Read-only engine evidence. Mutation/interactive owners must retain
    /// their own client outcome, rather than lose it through this interface.
    pub(in crate::docker) fn query(
        &mut self,
        supervisor: &mut Supervisor,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    ) -> io::Result<Vec<u8>> {
        let before = self.origin(supervisor)?;
        let mut command = self.command(args)?;
        let result = read_control(supervisor, &mut command);
        self.verify()?;
        if supervisor.is_in_flight() || self.origin(supervisor)? != before {
            return Err(refused());
        }
        result
    }

    pub(in crate::docker) fn id_absent(
        &mut self,
        supervisor: &mut Supervisor,
        id: &str,
    ) -> io::Result<bool> {
        if id.len() != 64
            || !id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(refused());
        }
        let filter = format!("id={id}");
        let bytes = self.query(
            supervisor,
            [
                "container",
                "ls",
                "--all",
                "--no-trunc",
                "--filter",
                &filter,
                "--format",
                "{{.ID}}",
            ],
        )?;
        if bytes.is_empty() {
            Ok(true)
        } else if bytes == format!("{id}\n").as_bytes() {
            Ok(false)
        } else {
            Err(refused())
        }
    }
}

pub(in crate::docker) struct PlainSelection {
    snapshot: PlainSnapshot,
    executable: FrozenPath,
    socket: FrozenPath,
    config: ConfigRoot,
    observed_endpoint: String,
    endpoint: String,
}

impl PlainSelection {
    pub(in crate::docker) fn discover(
        snapshot: PlainSnapshot,
        supervisor: &mut Supervisor,
    ) -> io::Result<Self> {
        if ["DOCKER_TLS", "DOCKER_TLS_VERIFY"]
            .iter()
            .any(|key| snapshot.value(key).is_some())
        {
            return Err(refused());
        }
        let executable = snapshot.executable()?;
        let config = snapshot.config()?;
        // Ask the actual CLI which context it selected. Named contexts and
        // DOCKER_HOST/DOCKER_CONTEXT precedence remain Docker's decision.
        let first =
            ContextObservation::read(supervisor, &mut snapshot.invocation(&executable, &config))?;
        let socket_path = first.host.strip_prefix("unix://").ok_or_else(refused)?;
        if !socket_path.starts_with('/')
            || socket_path.len() > 4096
            || socket_path.chars().any(char::is_control)
            || socket_path[1..]
                .split('/')
                .any(|part| matches!(part, "" | "." | ".."))
        {
            return Err(refused());
        }
        let supplied = Path::new(socket_path);
        let (socket, endpoint) = match FrozenPath::capture(supplied) {
            Ok(socket) => (socket, first.host.clone()),
            Err(_) => {
                // E.g. the root:daemon Docker Desktop alias. Never use an
                // unsafe naming ancestor for the eventual Docker connection.
                let resolved = supplied.canonicalize()?;
                let socket = FrozenPath::capture(&resolved).map_err(|_| refused())?;
                let endpoint = format!("unix://{}", resolved.to_str().ok_or_else(refused)?);
                config.alias_proxy_free(&first.host, &endpoint)?;
                (socket, endpoint)
            }
        };
        if !socket.metadata.file_type().is_socket() || !owned(&socket.metadata) {
            return Err(refused());
        }
        if !executable.unchanged() || !config.unchanged() {
            return Err(refused());
        }
        let second =
            ContextObservation::read(supervisor, &mut snapshot.invocation(&executable, &config))?;
        if first != second {
            return Err(refused());
        }
        let selection = Self {
            snapshot,
            executable,
            socket,
            config,
            observed_endpoint: first.host,
            endpoint,
        };
        selection.verify()?;
        Ok(selection)
    }

    fn verify(&self) -> io::Result<()> {
        if !self.executable.unchanged() || !self.socket.unchanged() || !self.config.unchanged() {
            return Err(refused());
        }
        let alias = Path::new(
            self.observed_endpoint
                .strip_prefix("unix://")
                .ok_or_else(refused)?,
        );
        if alias.canonicalize()? != self.socket.resolved {
            return Err(refused());
        }
        self.config
            .alias_proxy_free(&self.observed_endpoint, &self.endpoint)
    }

    fn digest(&self) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        fn part(hash: &mut Sha256, bytes: &[u8]) {
            hash.update((bytes.len() as u64).to_le_bytes());
            hash.update(bytes);
        }
        part(&mut hash, b"pithos-plain-engine-v1");
        part(&mut hash, self.observed_endpoint.as_bytes());
        part(&mut hash, self.endpoint.as_bytes());
        for frozen in [&self.executable, &self.socket] {
            part(&mut hash, frozen.resolved.as_os_str().as_encoded_bytes());
            let m = &frozen.metadata;
            for value in [
                m.dev(),
                m.ino(),
                m.mode() as u64,
                m.uid() as u64,
                m.gid() as u64,
                m.len(),
            ] {
                hash.update(value.to_le_bytes());
            }
            for value in [m.ctime(), m.ctime_nsec(), m.mtime(), m.mtime_nsec()] {
                hash.update(value.to_le_bytes());
            }
        }
        part(&mut hash, self.config.path.as_os_str().as_encoded_bytes());
        // No per-run environment or config contents enter durable origins.
        // Config root identity, not mutable preferences, distinguishes the
        // captured location during later original-selection recovery.
        part(&mut hash, self.config.anchor.as_os_str().as_encoded_bytes());
        if let Some((_, m)) = self
            .config
            .parents
            .iter()
            .find(|(path, _)| path == &self.config.anchor)
        {
            for value in [
                m.dev(),
                m.ino(),
                m.mode() as u64,
                m.uid() as u64,
                m.gid() as u64,
            ] {
                hash.update(value.to_le_bytes());
            }
        }
        hash.finalize().into()
    }

    pub(in crate::docker) fn command(
        &self,
        args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    ) -> io::Result<Command> {
        self.verify()?;
        let mut command = self.snapshot.invocation(&self.executable, &self.config);
        command
            .env_remove("DOCKER_HOST")
            .env_remove("DOCKER_CONTEXT")
            // --config pins Docker's lookup. Keep DOCKER_CONFIG itself for
            // credential helpers that also use the captured environment.
            .args(["--host", &self.endpoint])
            .args(args);
        Ok(command)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lifecycle::{Limits, Shutdown};
    use std::{
        fs,
        os::unix::{fs::PermissionsExt, net::UnixListener},
    };

    fn supervisor() -> Supervisor {
        Supervisor::new(Limits::default(), Shutdown::new()).unwrap()
    }

    struct Fixture {
        root: tempfile::TempDir,
        socket: PathBuf,
        _listener: UnixListener,
    }

    impl Fixture {
        fn new() -> Self {
            let root = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
            let socket = root.path().join("docker.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            for dir in ["bin", "prefs", "home"] {
                fs::create_dir(root.path().join(dir)).unwrap();
            }
            let docker = root.path().join("bin/docker");
            fs::write(&docker,format!("#!/bin/sh\n[ \"$1\" = --config ] || exit 81\n[ \"$2\" = '{}' ] || exit 82\n[ \"$DOCKER_CONTEXT\" = desktop-linux ] || exit 83\n[ \"$DOCKER_HOST\" = unix:///ignored.sock ] || exit 84\n[ \"$3\" = context ] && [ \"$4\" = inspect ] || exit 85\nprintf '%s\\n' '{}'\n",root.path().join("prefs").display(),serde_json::json!({"name":"desktop-linux","host":format!("unix://{}",socket.display()),"skip_tls_verify":false,"tls":{}}))).unwrap();
            fs::set_permissions(docker, fs::Permissions::from_mode(0o700)).unwrap();
            fs::write(root.path().join("prefs/config.json"),br#"{"currentContext":"other","credsStore":"desktop","proxies":{"default":{}},"detachKeys":"ctrl-e,e"}"#).unwrap();
            Self {
                root,
                socket,
                _listener: listener,
            }
        }
        fn cli(&self, script: &str) {
            fs::write(
                self.root.path().join("bin/docker"),
                format!("#!/bin/sh\n{script}\n"),
            )
            .unwrap();
        }

        fn context(&self, name: &str, host: &str) {
            self.cli(&format!(
                "[ \"$3\" = context ] && [ \"$4\" = inspect ] || exit 85\nprintf '%s\\n' '{}'",
                serde_json::json!({"name":name,"host":host,"skip_tls_verify":false,"tls":{}})
            ));
        }

        fn snapshot(&self) -> PlainSnapshot {
            PlainSnapshot {
                cwd: self.root.path().to_owned(),
                environment: BTreeMap::from([
                    ("PATH".into(), "bin:/usr/bin:/bin".into()),
                    (
                        "HOME".into(),
                        self.root.path().join("home").into_os_string(),
                    ),
                    ("DOCKER_CONFIG".into(), "prefs".into()),
                    ("DOCKER_CONTEXT".into(), "desktop-linux".into()),
                    ("DOCKER_HOST".into(), "unix:///ignored.sock".into()),
                    ("DOCKER_API_VERSION".into(), "1.48".into()),
                    ("FIXTURE_SETTING".into(), "preserved".into()),
                ]),
            }
        }
    }

    #[test]
    fn plain_engine_confirms_exact_id_absence_only_on_unchanged_original_daemon() {
        let f = Fixture::new();
        let endpoint = format!("unix://{}", f.socket.display());
        fs::write(f.root.path().join("daemon"), "original").unwrap();
        let id = "a".repeat(64);
        f.cli(&format!(r#"
if [ "$3" = context ]; then printf '%s\n' '{}'; exit 0; fi
[ "$3" = --host ] && [ "$4" = '{}' ] || exit 71
[ -z "$DOCKER_HOST" ] && [ -z "$DOCKER_CONTEXT" ] || exit 72
case "$5" in
info) printf '{{"id":"%s","os_type":"linux"}}\n' "$(/bin/cat daemon)" ;;
container) [ "$6" = ls ] && [ "$7" = --all ] && [ "$8" = --no-trunc ] && [ "$9" = --filter ] && [ "${{10}}" = 'id={id}' ] || exit 73
  if [ -e present ]; then printf '%s\n' '{id}'; fi
  if [ -e bad-list ]; then printf 'short-id\n'; fi
  if [ -e changed ]; then printf 'replacement' > daemon; fi
  if [ -e warning ]; then echo 'fixture warning' >&2; fi ;;
*) exit 74 ;;
esac
"#,serde_json::json!({"name":"desktop-linux","host":endpoint,"skip_tls_verify":false,"tls":{}}),endpoint));
        let mut sup = supervisor();
        let mut engine =
            PlainEngine::new(PlainSelection::discover(f.snapshot(), &mut sup).unwrap());
        let original = engine.origin(&mut sup).unwrap();
        let controls = engine.control_paths();
        for path in [
            f.root.path().join("bin/docker"),
            f.root.path().join("prefs"),
            f.socket.clone(),
        ] {
            assert!(controls.contains(&path));
        }
        assert_eq!(engine.origin(&mut sup).unwrap(), original);
        assert!(engine.id_absent(&mut sup, &id).unwrap());
        fs::write(f.root.path().join("present"), b"").unwrap();
        assert!(!engine.id_absent(&mut sup, &id).unwrap());
        fs::remove_file(f.root.path().join("present")).unwrap();
        fs::write(f.root.path().join("bad-list"), b"").unwrap();
        assert!(engine.id_absent(&mut sup, &id).is_err());
        fs::remove_file(f.root.path().join("bad-list")).unwrap();
        assert!(engine.id_absent(&mut sup, "aaaaaaaaaaaa").is_err());
        fs::write(f.root.path().join("changed"), b"").unwrap();
        assert!(engine.id_absent(&mut sup, &id).is_err());
        fs::remove_file(f.root.path().join("changed")).unwrap();
        fs::write(f.root.path().join("daemon"), "original").unwrap();
        assert!(
            engine.origin(&mut sup).is_err(),
            "a changed owner cannot regain authority"
        );
        let mut other = PlainEngine::new(PlainSelection::discover(f.snapshot(), &mut sup).unwrap());
        assert_eq!(other.origin(&mut sup).unwrap(), original);
        assert!(other.id_absent(&mut sup, &id).unwrap());
        fs::write(f.root.path().join("changed"), b"").unwrap();
        fs::write(f.root.path().join("warning"), b"").unwrap();
        assert!(other.id_absent(&mut sup, &id).is_err());
        fs::remove_file(f.root.path().join("changed")).unwrap();
        fs::remove_file(f.root.path().join("warning")).unwrap();
        fs::write(f.root.path().join("daemon"), "original").unwrap();
        assert!(
            other.origin(&mut sup).is_err(),
            "even a failed evidence query must check the observed original daemon again when its client has closed"
        );
    }

    #[test]
    fn plain_selection_cleans_relative_config_as_the_docker_cli_does() {
        let f = Fixture::new();
        let other = f.root.path().join("other/nested");
        fs::create_dir_all(&other).unwrap();
        std::os::unix::fs::symlink(&other, f.root.path().join("alias")).unwrap();
        let mut snapshot = f.snapshot();
        snapshot
            .environment
            .insert("DOCKER_CONFIG".into(), "alias/../prefs".into());
        let selection = PlainSelection::discover(snapshot, &mut supervisor()).unwrap();
        assert_eq!(
            selection.command(["info"]).unwrap().get_args().nth(1),
            Some(f.root.path().join("prefs").as_os_str())
        );
    }

    #[test]
    fn plain_selection_rejects_tls_environment_for_local_admission() {
        let f = Fixture::new();
        for key in ["DOCKER_TLS", "DOCKER_TLS_VERIFY"] {
            let mut snapshot = f.snapshot();
            snapshot.environment.insert(key.into(), "1".into());
            assert!(PlainSelection::discover(snapshot, &mut supervisor()).is_err());
        }
    }

    #[test]
    fn plain_selection_preserves_default_config_and_trusted_socket_alias() {
        let f = Fixture::new();
        let alias = f.root.path().join("socket-alias");
        std::os::unix::fs::symlink(&f.socket, &alias).unwrap();
        let endpoint = format!("unix://{}", alias.display());
        f.context("default", &endpoint);
        let mut snapshot = f.snapshot();
        snapshot
            .environment
            .insert("DOCKER_CONFIG".into(), "".into());
        snapshot
            .environment
            .insert("DOCKER_CONTEXT".into(), "".into());
        snapshot.environment.remove(OsStr::new("DOCKER_HOST"));
        let selection = PlainSelection::discover(snapshot, &mut supervisor()).unwrap();
        let config = f.root.path().join("home/.docker");
        let command = selection.command(["info"]).unwrap();
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [
                OsString::from("--config"),
                config.clone().into_os_string(),
                "--host".into(),
                endpoint.into(),
                "info".into()
            ]
        );
        assert!(
            !config.exists(),
            "read-only selection must not create CLI configuration"
        );
    }

    #[test]
    fn plain_selection_can_pin_canonical_transport_for_an_unsafe_socket_alias() {
        let f = Fixture::new();
        let aliases = f.root.path().join("aliases");
        fs::create_dir(&aliases).unwrap();
        let alias = aliases.join("docker.sock");
        std::os::unix::fs::symlink(&f.socket, &alias).unwrap();
        fs::set_permissions(&aliases, fs::Permissions::from_mode(0o770)).unwrap();
        let endpoint = format!("unix://{}", alias.display());
        f.context("default", &endpoint);
        let selection = PlainSelection::discover(f.snapshot(), &mut supervisor()).unwrap();
        let command = selection.command(["info"]).unwrap();
        assert_eq!(
            command.get_args().nth(3),
            Some(OsStr::new(&format!("unix://{}", f.socket.display())))
        );
        // A changed proxy profile for the alias must not be silently discarded
        // by switching the Docker CLI's endpoint spelling.
        fs::write(f.root.path().join("prefs/config.json"),serde_json::to_vec(&serde_json::json!({"proxies":{endpoint:{"httpProxy":"http://proxy.example.invalid:8080"}}})).unwrap()).unwrap();
        assert!(selection.command(["info"]).is_err());
        assert!(PlainSelection::discover(f.snapshot(), &mut supervisor()).is_err());
        // The CLI may use Unicode case folding for config field names. In
        // alias-fallback mode, do not guess at unfamiliar field spellings.
        fs::write(
            f.root.path().join("prefs/config.json"),
            "{\"préférences\":{}}",
        )
        .unwrap();
        assert!(PlainSelection::discover(f.snapshot(), &mut supervisor()).is_err());
    }

    #[test]
    fn plain_selection_refuses_unsupported_or_ambiguous_cli_observations() {
        let f = Fixture::new();
        for endpoint in [
            "ssh://example.invalid",
            "tcp://127.0.0.1:2375",
            "unix://relative",
            "unix:///missing.sock",
        ] {
            f.context("fixture", endpoint);
            assert!(PlainSelection::discover(f.snapshot(), &mut supervisor()).is_err());
        }
        for value in ["not-json", "{}", "{} {}"] {
            f.cli(&format!("printf '%s\\n' '{value}'"));
            assert!(PlainSelection::discover(f.snapshot(), &mut supervisor()).is_err());
        }
        let context = serde_json::json!({"name":"fixture","host":format!("unix://{}",f.socket.display()),"skip_tls_verify":false,"tls":{}});
        for (field, value) in [
            ("skip_tls_verify", serde_json::json!(true)),
            ("tls", serde_json::json!({"docker":["ca.pem"]})),
        ] {
            let mut unsupported = context.clone();
            unsupported[field] = value;
            f.cli(&format!("printf '%s\\n' '{}'", unsupported));
            assert!(PlainSelection::discover(f.snapshot(), &mut supervisor()).is_err());
        }
        f.cli(&format!(
            "printf '%s\\n' '{}'; echo 'fixture warning' >&2",
            context
        ));
        assert!(PlainSelection::discover(f.snapshot(), &mut supervisor()).is_err());
        f.cli(&format!("if [ -e seen ]; then printf '%s\\n' '{}'; else : > seen; printf '%s\\n' '{}'; fi",serde_json::json!({"name":"other","host":format!("unix://{}",f.socket.display()),"skip_tls_verify":false,"tls":{}}),context));
        assert!(PlainSelection::discover(f.snapshot(), &mut supervisor()).is_err());
    }

    #[test]
    fn plain_selection_uses_first_actually_executable_path_candidate() {
        // Root can execute with any of the execute bits set, unlike a normal
        // owning account. The fixture targets ordinary non-root CLI search.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let f = Fixture::new();
        let first = f.root.path().join("first");
        fs::create_dir(&first).unwrap();
        fs::write(first.join("docker"), b"#!/bin/sh\nexit 91\n").unwrap();
        fs::set_permissions(first.join("docker"), fs::Permissions::from_mode(0o010)).unwrap();
        let mut snapshot = f.snapshot();
        snapshot
            .environment
            .insert("PATH".into(), "first:bin:/usr/bin:/bin".into());
        let selection = PlainSelection::discover(snapshot, &mut supervisor()).unwrap();
        assert_eq!(
            selection.command(["info"]).unwrap().get_program(),
            f.root.path().join("bin/docker")
        );
    }

    #[test]
    fn plain_selection_keeps_normal_cli_context_and_config_but_freezes_local_endpoint() {
        let f = Fixture::new();
        let config = f.root.path().join("prefs/config.json");
        let original = fs::read(&config).unwrap();
        let selection = PlainSelection::discover(f.snapshot(), &mut supervisor()).unwrap();
        let command = selection.command(["info"]).unwrap();
        assert_eq!(command.get_program(), f.root.path().join("bin/docker"));
        let args = command.get_args().collect::<Vec<_>>();
        assert_eq!(
            args,
            [
                OsString::from("--config"),
                f.root.path().join("prefs").into_os_string(),
                "--host".into(),
                format!("unix://{}", f.socket.display()).into(),
                "info".into()
            ]
        );
        let env = command.get_envs().collect::<BTreeMap<_, _>>();
        assert!(
            env.get(std::ffi::OsStr::new("DOCKER_CONTEXT"))
                .copied()
                .flatten()
                .is_none()
        );
        assert!(
            env.get(std::ffi::OsStr::new("DOCKER_HOST"))
                .copied()
                .flatten()
                .is_none()
        );
        assert_eq!(
            env.get(OsStr::new("DOCKER_CONFIG")).copied().flatten(),
            Some(OsStr::new("prefs"))
        );
        assert_eq!(
            env.get(std::ffi::OsStr::new("FIXTURE_SETTING"))
                .copied()
                .flatten(),
            Some(std::ffi::OsStr::new("preserved"))
        );
        assert_eq!(
            env.get(std::ffi::OsStr::new("DOCKER_API_VERSION"))
                .copied()
                .flatten(),
            Some(std::ffi::OsStr::new("1.48"))
        );
        assert_eq!(fs::read(config).unwrap(), original);
    }
}
