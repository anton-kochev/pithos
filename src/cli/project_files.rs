//! Reading `.pithos` and writing generated files under `.pithos.d`.

use std::fs;
use std::io;
use std::path::Path;
use std::process::ExitCode;

use pithos::output::{Style, narrate};

use super::prompt::prompt_confirm_default_yes;

// Content written when the user accepts the prompt to create a missing `.pithos`.
// Mirrors the example in the prompt narration; validates cleanly through `pithos::config::load`.
const MINIMAL_PITHOS: &str = "toolchains: {}\n";

pub(crate) fn read_pithos(cwd: &Path, style: Style) -> Result<Vec<u8>, ExitCode> {
    let path = cwd.join(".pithos");
    match read_project_file(&path) {
        Ok(b) => Ok(b),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            narrate(style, "» ERROR:", ".pithos not found");
            narrate(
                style,
                "»",
                "Create a minimal .pithos here? It will contain:",
            );
            narrate(style, "»", "");
            narrate(style, "»", "  toolchains: {}");
            narrate(style, "»", "");
            if prompt_confirm_default_yes("Create .pithos? [Y/n]:", style) {
                match create_minimal_pithos(&path) {
                    Ok(()) => {
                        narrate(style, "»", &format!("Created {}.", path.display()));
                        Ok(MINIMAL_PITHOS.as_bytes().to_vec())
                    }
                    Err(e) => {
                        narrate(
                            style,
                            "» ERROR:",
                            &format!("cannot write {}: {e}", path.display()),
                        );
                        Err(ExitCode::from(1))
                    }
                }
            } else {
                narrate(style, "»", "aborted; .pithos not created.");
                Err(ExitCode::from(2))
            }
        }
        Err(e) => {
            narrate(style, "» ERROR:", &format!("{}: {e}", path.display()));
            Err(ExitCode::from(1))
        }
    }
}

fn create_minimal_pithos(path: &Path) -> io::Result<()> {
    use std::io::Write;
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?
        .write_all(MINIMAL_PITHOS.as_bytes())
}

fn read_project_file(path: &Path) -> io::Result<Vec<u8>> {
    use std::io::Read;
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = options.open(path)?;
    let metadata = file.metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err(io::Error::other(
                "expected a .pithos file with no hard links",
            ));
        }
    }
    if !metadata.is_file() {
        return Err(io::Error::other("expected a regular .pithos file"));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub(crate) fn write_dockerfile(path: &Path, content: &str, style: Style) -> Result<(), ExitCode> {
    if let Some(parent) = path.parent() {
        if let Err(e) = fs::create_dir_all(parent) {
            narrate(
                style,
                "» ERROR:",
                &format!("cannot create {}: {e}", parent.display()),
            );
            return Err(ExitCode::from(1));
        }
    }
    if let Err(e) = write_generated_file(path, content) {
        narrate(
            style,
            "» ERROR:",
            &format!("cannot write {}: {e}", path.display()),
        );
        return Err(ExitCode::from(1));
    }
    Ok(())
}

#[cfg(unix)]
fn write_generated_file(path: &Path, content: &str) -> io::Result<()> {
    use std::{
        ffi::CString,
        io::Write,
        os::fd::{AsRawFd, FromRawFd},
        os::unix::fs::{MetadataExt, OpenOptionsExt},
    };
    // The project can edit .pithos.d. Pin the directory and refuse links so
    // regenerating its artifacts cannot overwrite a file outside the mount.
    let parent = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path.parent().expect("generated file has a parent"))?;
    let name = CString::new(
        path.file_name()
            .expect("generated file has a name")
            .as_encoded_bytes(),
    )?;
    // SAFETY: live directory descriptor and NUL-terminated name. A successful
    // openat returns a new, exclusively owned descriptor.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
            0o666 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful openat transferred ownership of this descriptor.
    let mut file = unsafe { fs::File::from_raw_fd(fd) };
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(io::Error::other(
            "expected a regular file with no hard links",
        ));
    }
    file.set_len(0)?;
    file.write_all(content.as_bytes())
}

#[cfg(not(unix))]
fn write_generated_file(path: &Path, content: &str) -> io::Result<()> {
    fs::write(path, content)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creating_a_project_config_preserves_a_file_that_already_exists() {
        let temp = tempfile::tempdir().unwrap();
        let pithos = temp.path().join(".pithos");
        fs::write(&pithos, "# written while the prompt is open\n").unwrap();
        assert_eq!(
            create_minimal_pithos(&pithos).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(
            fs::read_to_string(&pithos).unwrap(),
            "# written while the prompt is open\n"
        );
    }
}
