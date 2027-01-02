//! State directory paths, socket permissions, peer credential checks, and session IDs.

use std::env;
use std::fs;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::proto::SessionSummary;

static ID_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Resolve the tyttyy state directory:
/// 1. `TYTTYY_STATE_DIR`
/// 2. `$XDG_STATE_HOME/tyttyy`
/// 3. `$HOME/.local/state/tyttyy`
pub fn state_dir() -> io::Result<PathBuf> {
    // With administrator rights nothing of the environment counts, which the user can change:
    // the tests, which may run over SSH, are the exception.
    #[cfg(windows)]
    if crate::elevated::is_elevated()
        && !(cfg!(debug_assertions) && env::var_os("TYTTYY_STATE_DIR").is_some())
    {
        return crate::elevated::state_dir();
    }
    if let Some(dir) = env::var_os("TYTTYY_STATE_DIR").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    if let Some(xdg) = env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(xdg).join("tyttyy"));
    }
    default_state_dir()
}

#[cfg(unix)]
fn default_state_dir() -> io::Result<PathBuf> {
    let home = env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not set"))?;
    Ok(PathBuf::from(home).join(".local/state/tyttyy"))
}

/// `%LOCALAPPDATA%\tyttyy`: only the user, SYSTEM and administrators get in there.
#[cfg(windows)]
fn default_state_dir() -> io::Result<PathBuf> {
    let local = env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "LOCALAPPDATA is not set"))?;
    Ok(PathBuf::from(local).join("tyttyy"))
}

/// The devices that get in through `tyttyy listen` and `pytty`.
pub fn devices_file() -> Option<PathBuf> {
    let set = |key: &str| {
        env::var_os(key)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    #[cfg(unix)]
    let config = set("XDG_CONFIG_HOME").or_else(|| Some(set("HOME")?.join(".config")))?;
    // pytty names the same file.
    #[cfg(windows)]
    let config = set("APPDATA")?;
    Some(config.join("tyttyy/devices"))
}

/// This program, to start it again. A front or a listener can run for months while an update
/// replaces the file: then it is the new one at the same place.
pub fn own_exe() -> io::Result<PathBuf> {
    let exe = env::current_exe()?;
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        use std::os::unix::fs::MetadataExt;

        let running = PathBuf::from("/proc/self/exe");
        if let Some(original) = exe.as_os_str().as_bytes().strip_suffix(b" (deleted)") {
            // The kernel appends this suffix after replacement. An unrelated executable
            // can also exist at the literal suffixed path.
            if let Ok(file) = exe.metadata() {
                let current = running.metadata()?;
                if file.dev() == current.dev() && file.ino() == current.ino() {
                    return Ok(exe);
                }
            }
            let new = PathBuf::from(std::ffi::OsString::from_vec(original.to_vec()));
            return Ok(if new.exists() { new } else { running });
        }
        if !exe.exists() {
            return Ok(running);
        }
    }
    Ok(exe)
}

pub fn sessions_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("sessions")
}

pub fn socket_path(state_dir: &Path, session_id: &str) -> PathBuf {
    sessions_dir(state_dir).join(format!("{session_id}.sock"))
}

/// Create `dir` and enforce mode `0700`.
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    // On Windows the folder has the access rules of its parent.
    #[cfg(unix)]
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// Ensure both `<state_dir>` and `<state_dir>/sessions` exist with mode `0700`.
pub fn ensure_state_dirs(state_dir: &Path) -> io::Result<PathBuf> {
    ensure_private_dir(state_dir)?;
    let sessions = sessions_dir(state_dir);
    ensure_private_dir(&sessions)?;
    Ok(sessions)
}

#[cfg(unix)]
/// Set Unix socket file permissions to `0600`.
pub fn set_private_socket(path: &Path) -> io::Result<()> {
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}

/// Return current wall-clock time in Unix milliseconds.
pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Generate a compact, time-ordered, unique 16-hex-char session ID (fits easily under the
/// 104-byte Unix socket path limit).
pub fn generate_session_id() -> String {
    let ts_ms = now_unix_ms();
    let pid = std::process::id() as u64;
    let seq = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mix =
        (pid.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ seq.wrapping_add(0x517c_c1b7)) & 0x000f_ffff;
    let high = (ts_ms & 0x0000_0fff_ffff_ffff) << 20;
    let id = high | mix;
    format!("{id:016x}")
}

/// Validate that a session ID is safe to use as a filename stem.
pub fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[cfg(unix)]
/// Verify that the peer on a Unix domain socket runs as the same effective UID.
pub fn check_peer_uid(stream: &UnixStream) -> io::Result<()> {
    let my_uid = rustix::process::geteuid().as_raw();
    let peer_uid = peer_uid(stream)?;
    if peer_uid != my_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("peer uid {peer_uid} does not match current uid {my_uid}"),
        ));
    }
    Ok(())
}

#[cfg(unix)]
#[cfg(target_os = "linux")]
pub(crate) fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    use std::os::fd::AsRawFd;
    // Not with rustix: it fails when the pid is 0, which is a process outside of this container.
    let mut cred = libc::ucred {
        pid: 0,
        uid: libc::uid_t::MAX,
        gid: libc::gid_t::MAX,
    };
    let mut len = size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: cred and len live through the call and have the size that it writes.
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&raw mut cred).cast(),
            &mut len,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(cred.uid)
}

#[cfg(unix)]
#[cfg(target_os = "macos")]
pub(crate) fn peer_uid(stream: &UnixStream) -> io::Result<u32> {
    use std::os::fd::AsRawFd;
    let mut uid: libc::uid_t = 0;
    let mut gid: libc::gid_t = 0;
    let rc = unsafe { libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(uid)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
pub(crate) fn peer_uid(_stream: &UnixStream) -> io::Result<u32> {
    Ok(rustix::process::geteuid().as_raw())
}

/// Resolve a user-supplied session query by exact ID, unique name, or unique ID prefix.
pub fn resolve_session_id<'a>(
    sessions: &'a [SessionSummary],
    query: &str,
) -> Result<&'a SessionSummary, String> {
    if let Some(exact) = sessions.iter().find(|s| s.id == query) {
        return Ok(exact);
    }
    let name_matches: Vec<_> = sessions
        .iter()
        .filter(|s| s.name.as_deref() == Some(query))
        .collect();
    if name_matches.len() == 1 {
        return Ok(name_matches[0]);
    }
    if name_matches.len() > 1 {
        return Err(format!("ambiguous session name '{query}'"));
    }
    let prefix_matches: Vec<_> = sessions
        .iter()
        .filter(|s| s.id.starts_with(query))
        .collect();
    match prefix_matches.as_slice() {
        [only] => Ok(only),
        [] => Err(format!("session '{query}' not found")),
        _ => Err(format!("ambiguous session prefix '{query}'")),
    }
}

/// Parse holder retention time in seconds (`TYTTYY_RETENTION_SECS` override, default 24 h).
pub fn retention_secs() -> u64 {
    env::var("TYTTYY_RETENTION_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(24 * 60 * 60)
}

/// Parse holder ring buffer capacity in bytes (`TYTTYY_RING_BYTES` override, default 4 MiB).
pub fn ring_bytes() -> usize {
    env::var("TYTTYY_RING_BYTES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n >= 64)
        .unwrap_or(crate::ring::DEFAULT_RING_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::{PtySize, SessionLifecycle};

    fn make_session(id: &str, name: Option<&str>) -> SessionSummary {
        SessionSummary {
            id: id.into(),
            name: name.map(str::to_owned),
            command: vec![],
            cwd: None,
            size: PtySize::default(),
            tags: vec![],
            created_unix_ms: 0,
            status_unix_ms: 0,
            state: SessionLifecycle::Running,
            has_writer: false,
            viewer_count: 0,
            status: None,
            offset: 0,
            title: String::new(),
            foreground_process: None,
            echo_enabled: true,
        }
    }

    #[test]
    fn generates_unique_valid_ids() {
        let a = generate_session_id();
        let b = generate_session_id();
        assert_ne!(a, b);
        assert!(valid_session_id(&a));
        assert!(valid_session_id(&b));
        assert_eq!(a.len(), 16);
    }

    #[test]
    fn resolves_by_id_name_or_prefix() {
        let sessions = vec![
            make_session("0100000000000001", Some("alpha")),
            make_session("0100000000000002", Some("beta")),
            make_session("0200000000000003", Some("dup")),
            make_session("0200000000000004", Some("dup")),
        ];
        assert_eq!(
            resolve_session_id(&sessions, "0100000000000001")
                .unwrap()
                .id,
            "0100000000000001"
        );
        assert_eq!(
            resolve_session_id(&sessions, "beta").unwrap().id,
            "0100000000000002"
        );
        assert_eq!(
            resolve_session_id(&sessions, "0100000000000002")
                .unwrap()
                .id,
            "0100000000000002"
        );
        assert!(resolve_session_id(&sessions, "01").is_err());
        assert!(resolve_session_id(&sessions, "dup").is_err());
        assert!(resolve_session_id(&sessions, "missing").is_err());
    }
}
