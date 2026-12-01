//! Launching the dedicated host Chrome and guarding its profile.
use super::bridge::{Launch, Process};
use fs2::FileExt;
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::{
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
            process::CommandExt,
        },
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// Where macOS keeps Google Chrome, system-wide first.
const CHROME_APP: &str = "Applications/Google Chrome.app/Contents/MacOS/Google Chrome";

pub fn find_chrome(home: &Path) -> io::Result<PathBuf> {
    [Path::new("/").join(CHROME_APP), home.join(CHROME_APP)]
        .into_iter()
        .find(|path| path.is_file())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "Google Chrome is not installed in /Applications or ~/Applications; install it to use --browser=host",
            )
        })
}

/// Chrome's arguments. No `--enable-automation`: sign-in pages refuse a
/// browser that announces it, and the human uses this window too.
pub fn chrome_args(profile: &Path, egress_port: u16) -> Vec<OsString> {
    let mut user_data = OsString::from("--user-data-dir=");
    user_data.push(profile);
    vec![
        user_data,
        // CDP over inherited fds 3 and 4 only: no debugging port exists for
        // other processes or containers to find.
        "--remote-debugging-pipe".into(),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        // Every connection goes to Pithos's egress filter with its host name
        // unresolved (SOCKS5 resolves on the proxy side). It sends run hosts
        // to the gateway and refuses addresses that are the Mac's own, even
        // behind a public name. `<-loopback>` stops Chrome sending loopback
        // hosts direct, which it does by default.
        format!("--proxy-server=socks5://127.0.0.1:{egress_port}").into(),
        "--proxy-bypass-list=<-loopback>".into(),
        // Not loopback to Chrome, yet macOS connects it to the Mac's loopback.
        "--host-resolver-rules=MAP 0.0.0.0 ~NOTFOUND".into(),
        // WebRTC may send UDP around the proxy; keep it on proxied paths.
        "--force-webrtc-ip-handling-policy=disable_non_proxied_udp".into(),
    ]
}

pub struct ChromeLauncher {
    pub binary: PathBuf,
    pub profile: PathBuf,
    pub egress_port: u16,
    pub log: PathBuf,
}

impl Launch for ChromeLauncher {
    fn launch(&self) -> io::Result<Process> {
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&self.log)?;
        let mut command = Command::new(&self.binary);
        command
            .args(chrome_args(&self.profile, self.egress_port))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log);
        spawn_with_pipes(command)
    }
}

fn pipe() -> io::Result<(File, File)> {
    let mut fds = [0; 2];
    // SAFETY: `fds` is a valid two-element buffer for pipe(2) to fill.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: pipe(2) succeeded, so both descriptors are open and owned here.
    let (read, write) = unsafe { (File::from_raw_fd(fds[0]), File::from_raw_fd(fds[1])) };
    for fd in fds {
        // SAFETY: fcntl on a descriptor this function owns.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok((read, write))
}

/// Spawn `command` with a CDP pipe on fds 3 (it reads) and 4 (it writes), in
/// its own process group so terminal signals and cleanup address it alone.
pub fn spawn_with_pipes(mut command: Command) -> io::Result<Process> {
    let (child_reads, input) = pipe()?;
    let (output, child_writes) = pipe()?;
    let (read_fd, write_fd) = (child_reads.as_raw_fd(), child_writes.as_raw_fd());
    // SAFETY: the closure runs in the forked child before exec and calls only
    // async-signal-safe functions. Duplicating above 10 first means placing
    // one end on 3 or 4 cannot overwrite the other.
    unsafe {
        command.pre_exec(move || {
            let read = libc::fcntl(read_fd, libc::F_DUPFD, 10);
            let write = libc::fcntl(write_fd, libc::F_DUPFD, 10);
            if read < 0 || write < 0 || libc::dup2(read, 3) < 0 || libc::dup2(write, 4) < 0 {
                return Err(io::Error::last_os_error());
            }
            libc::close(read);
            libc::close(write);
            if libc::setpgid(0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn()?;
    // Only Chrome may hold its ends; then our ends see EOF when it exits.
    drop((child_reads, child_writes));
    Ok(Process {
        child,
        input,
        output,
    })
}

/// The dedicated profile, held exclusively for one run. Chrome itself would
/// hand a second launch on the same profile to the first and exit.
pub struct HostProfile {
    profile: PathBuf,
    _lock: File,
}

fn private_dir(path: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let meta = fs::symlink_metadata(path)?;
    // SAFETY: scalar process query with no pointers or failure sentinel.
    let uid = unsafe { libc::geteuid() };
    if !meta.is_dir() || meta.uid() != uid || meta.permissions().mode() & 0o077 != 0 {
        return Err(io::Error::other(format!(
            "{} must be a real directory owned by you with mode 0700",
            path.display()
        )));
    }
    Ok(())
}

impl HostProfile {
    /// `state` is `~/.config/pithos/browser`. Its parents may be links (for
    /// example a managed dotfiles directory); it and the profile may not.
    pub fn acquire(state: &Path) -> io::Result<Self> {
        if let Some(parent) = state.parent() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
        }
        private_dir(state)?;
        let profile = state.join("profile");
        private_dir(&profile)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(state.join("lock"))?;
        match lock.try_lock_exclusive() {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return Err(io::Error::other(
                    "another Pithos run is using the host browser; finish it first",
                ));
            }
            Err(error) => return Err(error),
        }
        Ok(Self {
            profile,
            _lock: lock,
        })
    }

    pub fn profile(&self) -> &Path {
        &self.profile
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chrome_gets_a_pipe_a_private_profile_and_a_split_proxy() {
        let args = chrome_args(Path::new("/Users/x/.config/pithos/browser/profile"), 49152);
        let args: Vec<_> = args.iter().map(|a| a.to_str().unwrap()).collect();
        assert_eq!(
            args,
            [
                "--user-data-dir=/Users/x/.config/pithos/browser/profile",
                "--remote-debugging-pipe",
                "--no-first-run",
                "--no-default-browser-check",
                "--proxy-server=socks5://127.0.0.1:49152",
                "--proxy-bypass-list=<-loopback>",
                "--host-resolver-rules=MAP 0.0.0.0 ~NOTFOUND",
                "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
            ]
        );
        assert!(!args.iter().any(|a| a.contains("remote-debugging-port")));
        assert!(!args.iter().any(|a| a.contains("enable-automation")));
    }

    #[test]
    fn the_profile_is_private_and_held_by_one_run() {
        let home = tempfile::tempdir().unwrap();
        let state = home.path().join(".config/pithos/browser");
        let first = HostProfile::acquire(&state).unwrap();
        assert_eq!(first.profile(), state.join("profile"));
        for dir in [&state, &state.join("profile")] {
            assert_eq!(
                fs::metadata(dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        let second = HostProfile::acquire(&state).err().unwrap();
        assert!(second.to_string().contains("another Pithos run"));
        drop(first);
        HostProfile::acquire(&state).unwrap();
    }

    #[test]
    fn a_shared_or_linked_profile_directory_is_refused() {
        let home = tempfile::tempdir().unwrap();
        let state = home.path().join("browser");
        fs::create_dir(&state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(HostProfile::acquire(&state).is_err());
        let other = home.path().join("elsewhere");
        fs::create_dir(&other).unwrap();
        let linked = home.path().join("linked");
        std::os::unix::fs::symlink(&other, &linked).unwrap();
        assert!(HostProfile::acquire(&linked).is_err());
    }

    #[test]
    fn piped_children_see_eof_when_the_parent_closes_its_end() {
        let mut command = Command::new("python3");
        command.args([
            "-I",
            "-c",
            "import os,sys\nos.write(4, os.read(3, 64))\nsys.exit(0 if os.read(3, 1) == b'' else 3)",
        ]);
        let Process {
            mut child,
            input,
            mut output,
        } = spawn_with_pipes(command).unwrap();
        use std::io::{Read, Write};
        (&input).write_all(b"ping").unwrap();
        let mut echoed = [0; 4];
        output.read_exact(&mut echoed).unwrap();
        assert_eq!(&echoed, b"ping");
        drop(input);
        assert!(child.wait().unwrap().success());
    }
}
