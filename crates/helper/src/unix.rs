//! Per-user Linux paths and process information shared by the helper's Unix backends.

use std::{
    fs, io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};

pub fn uid() -> u32 {
    // SAFETY: geteuid takes no arguments.
    unsafe { libc::geteuid() }
}

pub fn xdg(variable: &str, fallback: &str) -> PathBuf {
    std::env::var_os(variable)
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| {
            std::env::home_dir()
                .expect("cannot determine home directory")
                .join(fallback)
        })
}

/// Protect the helper's state, including logs and spool files written by older builds.
pub fn private_state_dir(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let handle = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(dir)?;
    let meta = handle.metadata()?;
    if meta.uid() != uid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unexpected Vilicus state directory owner",
        ));
    }
    if meta.mode() & 0o077 != 0 {
        handle.set_permissions(fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub fn runtime_dir() -> io::Result<PathBuf> {
    if let Some(dir) = crate::onboarding_test::directory() {
        return Ok(dir.to_owned());
    }
    // Keep the socket paths short enough for sockaddr_un, even with a long home path.
    let uid = uid();
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute() && dir.as_os_str().len() <= 45)
        .map(|dir| dir.join("vilicus"))
        .unwrap_or_else(|| PathBuf::from(format!("/tmp/vilicus-{uid}")));
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let metadata = fs::symlink_metadata(&dir)?;
    if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "unsafe Vilicus runtime directory",
        ));
    }
    Ok(dir)
}

pub struct Process {
    pub parent: u32,
    /// The process session: its leader's pid.
    pub session: u32,
    pub started: u64,
    pub state: u8,
}

pub fn process(pid: u32) -> Option<Process> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The parenthesized name may contain both spaces and closing parentheses.
    let (_, fields) = stat.rsplit_once(')')?;
    let mut fields = fields.split_whitespace();
    Some(Process {
        state: *fields.next()?.as_bytes().first()?,
        parent: fields.next()?.parse().ok()?,
        session: fields.nth(1)?.parse().ok()?,
        started: fields.nth(15)?.parse().ok()?,
    })
}

/// The running processes of process session `session` except its leader: pid and start time.
pub fn session_members(session: u32) -> Vec<(u32, u64)> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let pids = entries.filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok());
    pids.filter(|pid| *pid != session)
        .filter_map(|pid| Some((pid, process(pid)?)))
        .filter(|(_, p)| p.session == session && !matches!(p.state, b'Z' | b'X'))
        .map(|(pid, p)| (pid, p.started))
        .collect()
}

/// Kills process `pid`, started at `started`, if it is still that one, in `session`.
pub fn kill_member(session: u32, pid: u32, started: u64) {
    // SAFETY: a plain call; without a signal it only opens the process.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
    let Some(fd) = i32::try_from(fd).ok().filter(|fd| *fd >= 0) else {
        return;
    };
    // SAFETY: just opened, and owned by nothing else.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    // Checked after opening: whatever gets the pid later, `fd` stays this process.
    if process(pid).is_some_and(|p| p.session == session && p.started == started) {
        // SAFETY: `fd` is a valid pidfd, and a null siginfo is allowed.
        unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                fd.as_raw_fd(),
                libc::SIGKILL,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_state_becomes_private_and_symlinks_are_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("vilicus");
        fs::create_dir(&state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o755)).unwrap();
        private_state_dir(&state).unwrap();
        assert_eq!(fs::metadata(&state).unwrap().mode() & 0o777, 0o700);
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&state, &link).unwrap();
        assert!(private_state_dir(&link).is_err());
    }
}
