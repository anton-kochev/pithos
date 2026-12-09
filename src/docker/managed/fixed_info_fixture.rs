//! Private generated finite-client fixture; never a production Docker selection.

use super::*;

use std::{
    io::{self, Write},
    os::unix::{fs::DirBuilderExt, net::UnixListener},
};

// Only the finite info observation is modeled. No Docker connection,
// subprocess, arbitrary command, plugin or daemon consumer is created.
const CLIENT: &[u8] = br#"#!/bin/sh
printf '%s\n' "${5-}" >> "${0%/*}/calls"
[ "$#" = 7 ] && [ "$1" = --host ] && [ "$3" = --config ] && [ "$5" = info ] && [ "$6" = --format ] || exit 99
printf '%s\n' '{"id":"generated-info-fixture","os_type":"linux","security_options":[]}'
"#;

pub(crate) struct GeneratedInfoFixture {
    executable: FrozenPath,
    socket: FrozenPath,
    executable_pin: fs::File,
    _listener: UnixListener,
}

impl GeneratedInfoFixture {
    pub(crate) fn create(parent: &Path) -> Result<Self, PreflightError> {
        let invalid = |_: io::Error| PreflightError::InvalidSelection;
        if parent.canonicalize().map_err(invalid)? != parent || !parent.is_dir() {
            return Err(PreflightError::InvalidSelection);
        }
        let root = parent.join("finite-info-client");
        trusted_parents(&root)?;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&root)
            .map_err(invalid)?;
        let path = root.join("docker");
        let mut writer = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
            .map_err(invalid)?;
        writer
            .write_all(CLIENT)
            .and_then(|_| writer.sync_all())
            .map_err(invalid)?;
        let created = writer.metadata().map_err(invalid)?;
        let executable_pin = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
            .map_err(invalid)?;
        if !same_metadata(&executable_pin.metadata().map_err(invalid)?, &created) {
            return Err(PreflightError::Changed);
        }
        // A retained writable descriptor would prevent actual execution.
        drop(writer);
        let socket_path = root.join("docker.sock");
        let listener = UnixListener::bind(&socket_path).map_err(invalid)?;
        let executable = FrozenPath::capture(&path)?;
        let socket = FrozenPath::capture(&socket_path)?;
        Ok(Self {
            executable,
            socket,
            executable_pin,
            _listener: listener,
        })
    }
    pub(crate) fn executable(&self) -> &Path {
        &self.executable.resolved
    }
    pub(crate) fn socket(&self) -> &Path {
        &self.socket.resolved
    }
    fn verify(&self, selection: &FrozenHostSelection) -> Result<(), PreflightError> {
        self.verify_paths(&selection.executable, &selection.socket)
    }
    pub(super) fn verify_paths(
        &self,
        executable: &FrozenPath,
        socket: &FrozenPath,
    ) -> Result<(), PreflightError> {
        let invalid = |_: io::Error| PreflightError::Changed;
        if executable.resolved != self.executable.resolved
            || socket.resolved != self.socket.resolved
            || !same_metadata(&executable.metadata, &self.executable.metadata)
            || !same_metadata(&socket.metadata, &self.socket.metadata)
            || !self.executable.unchanged()
            || !self.socket.unchanged()
            || !executable.unchanged()
            || !socket.unchanged()
            || !same_metadata(
                &self.executable_pin.metadata().map_err(invalid)?,
                &self.executable.metadata,
            )
        {
            return Err(PreflightError::Changed);
        }
        let mut file = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(self.executable())
            .map_err(invalid)?;
        let mut bytes = Vec::new();
        if !same_metadata(
            &file.metadata().map_err(invalid)?,
            &self.executable.metadata,
        ) {
            return Err(PreflightError::Changed);
        }
        (&mut file)
            .take(CLIENT.len() as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(invalid)?;
        if bytes != CLIENT
            || !same_metadata(
                &file.metadata().map_err(invalid)?,
                &self.executable.metadata,
            )
            || !self.executable.unchanged()
            || !self.socket.unchanged()
        {
            return Err(PreflightError::Changed);
        }
        Ok(())
    }
    pub(crate) fn calls_path(&self) -> PathBuf {
        self.executable().with_file_name("calls")
    }
}

#[test]
fn generated_info_fixture_matches_only_its_own_frozen_selection() {
    use std::os::unix::fs::DirBuilderExt;
    let root = tempfile::tempdir().unwrap();
    let root = root.path().canonicalize().unwrap();
    let config = root.join("config");
    fs::DirBuilder::new().mode(0o700).create(&config).unwrap();
    let other = root.join("other");
    fs::DirBuilder::new().mode(0o700).create(&other).unwrap();
    let fixture = GeneratedInfoFixture::create(&root).expect("generation-owned finite fixture");
    let second = GeneratedInfoFixture::create(&other).unwrap();
    let freeze = |fixture: &GeneratedInfoFixture| {
        ManagedDocker::freeze_host_selection(
            fixture.executable(),
            &format!("unix://{}", fixture.socket().display()),
            &config,
        )
        .unwrap()
    };
    let selected = freeze(&fixture);
    fixture.verify(&selected).unwrap();
    assert_eq!(
        fixture._listener.local_addr().unwrap().as_pathname(),
        Some(fixture.socket())
    );
    assert_eq!(
        second._listener.local_addr().unwrap().as_pathname(),
        Some(second.socket())
    );
    assert!(fixture.verify(&freeze(&second)).is_err());
    assert!(second.verify(&selected).is_err());

    // Keep the same path but change the generated file's contents.
    fs::write(fixture.executable(), b"#!/bin/sh\nexit 99\n").unwrap();
    let changed = freeze(&fixture);
    assert_eq!(changed.executable.resolved, selected.executable.resolved);
    assert!(fixture.verify(&changed).is_err());

    // Even the exact generated bytes at the same name are not the retained
    // generated identity after the file has been replaced.
    let saved = second.executable().with_file_name("saved-docker");
    fs::rename(second.executable(), &saved).unwrap();
    fs::write(second.executable(), CLIENT).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(second.executable(), fs::Permissions::from_mode(0o700)).unwrap();
    let replacement = freeze(&second);
    assert_eq!(fs::read(second.executable()).unwrap(), CLIENT);
    assert_eq!(replacement.executable.resolved, second.executable.resolved);
    assert!(second.verify(&replacement).is_err());
    assert!(!fixture.calls_path().exists() && !second.calls_path().exists());
}
