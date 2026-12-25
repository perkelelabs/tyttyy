//! Unix PTY creation, child spawning (`posix_spawn`), signal delivery, and termios helpers.

use std::ffi::{CStr, CString, OsStr};
use std::fs::File;
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsFd, AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr;

use rustix::fs::{Mode, OFlags};
use rustix::io::FdFlags;
use rustix::process::{Pid, Signal, WaitOptions};
use rustix::pty::OpenptFlags;
use rustix::termios::{self, InputModes, LocalModes, OptionalActions, Winsize};

use crate::proto::{ExitStatus, PtySize};

pub struct SpawnedPty {
    pub master: OwnedFd,
    pub pid: Pid,
    pub command: Vec<String>,
}

/// Convert `PtySize` to kernel `Winsize`.
pub fn to_winsize(size: PtySize) -> Winsize {
    Winsize {
        ws_row: size.rows.max(1),
        ws_col: size.cols.max(1),
        ws_xpixel: size.pixel_width,
        ws_ypixel: size.pixel_height,
    }
}

/// Open a non-blocking PTY master, configure `IUTF8` and window size, and spawn the
/// command in its own session with the slave as controlling terminal.
pub fn spawn_pty(
    command: &[String],
    cwd: Option<&str>,
    env: &[(String, String)],
    size: PtySize,
) -> io::Result<SpawnedPty> {
    let resolved_cmd = resolve_command(command, env);
    let master = open_master()?;
    rustix::io::fcntl_setfd(&master, FdFlags::CLOEXEC)?;
    set_nonblocking(&master)?;
    rustix::pty::grantpt(&master)?;
    rustix::pty::unlockpt(&master)?;
    let slave_path = rustix::pty::ptsname(&master, Vec::new())?;

    let slave = rustix::fs::open(
        slave_path.as_c_str(),
        OFlags::RDWR | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let mut attrs = termios::tcgetattr(&slave)?;
    attrs.input_modes |= InputModes::IUTF8;
    termios::tcsetattr(&slave, OptionalActions::Now, &attrs)?;
    termios::tcsetwinsize(&master, to_winsize(size))?;

    let pid = spawn_child(&resolved_cmd, cwd, env, &slave_path)?;
    drop(slave);

    let reported_cmd = if command.is_empty() {
        vec![resolved_cmd.program.clone()]
    } else {
        command.to_vec()
    };

    Ok(SpawnedPty {
        master,
        pid,
        command: reported_cmd,
    })
}

pub fn set_nonblocking(fd: impl AsFd) -> io::Result<()> {
    let flags = rustix::fs::fcntl_getfl(&fd)?;
    rustix::fs::fcntl_setfl(&fd, flags | OFlags::NONBLOCK)?;
    Ok(())
}

pub fn resize_pty(master: &OwnedFd, size: PtySize) -> io::Result<()> {
    termios::tcsetwinsize(master, to_winsize(size))?;
    Ok(())
}

pub fn query_winsize(master: &OwnedFd) -> io::Result<PtySize> {
    let ws = termios::tcgetwinsize(master)?;
    Ok(PtySize {
        rows: ws.ws_row.max(1),
        cols: ws.ws_col.max(1),
        pixel_width: ws.ws_xpixel,
        pixel_height: ws.ws_ypixel,
    })
}

pub fn is_tty(fd: &OwnedFd) -> bool {
    termios::isatty(fd)
}

/// Whether the PTY slave currently has terminal `ECHO` enabled (false for password prompts).
pub fn echo_enabled(master: &OwnedFd) -> bool {
    termios::tcgetattr(master)
        .map(|attrs| attrs.local_modes.contains(LocalModes::ECHO))
        .unwrap_or(true)
}

/// Metadata about the foreground process group on a PTY.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ForegroundInfo {
    pub pid: u32,
    pub name: String,
    pub names: Vec<String>,
}

/// Return the short executable name (`comm`) of `pid`, if readable.
pub fn process_name(pid: u32) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
        let trimmed = comm.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    }
    #[cfg(target_os = "macos")]
    {
        let mut info = MaybeUninit::<libc::proc_bsdinfo>::zeroed();
        let size = i32::try_from(std::mem::size_of::<libc::proc_bsdinfo>()).ok()?;
        let written = unsafe {
            libc::proc_pidinfo(
                i32::try_from(pid).ok()?,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        if written != size {
            return None;
        }
        let info = unsafe { info.assume_init() };
        let bytes: Vec<u8> = info
            .pbi_comm
            .iter()
            .map(|&c| c.cast_unsigned())
            .take_while(|&b| b != 0)
            .collect();
        let name = String::from_utf8_lossy(&bytes).into_owned();
        (!name.is_empty()).then_some(name)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

#[cfg(target_os = "linux")]
fn parse_stat_pgrp(stat: &str) -> Option<u32> {
    let close = stat.rfind(')')?;
    let rest = stat.get(close + 1..)?;
    rest.split_ascii_whitespace().nth(2)?.parse::<u32>().ok()
}

#[cfg(target_os = "linux")]
fn process_pgrp(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    parse_stat_pgrp(&stat)
}

#[cfg(target_os = "linux")]
fn process_group_names(leader: u32) -> Option<Vec<String>> {
    use std::collections::{HashSet, VecDeque};

    let mut names = vec![process_name(leader)?];
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    visited.insert(leader);
    queue.push_back(leader);

    while let Some(pid) = queue.pop_front() {
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
            continue;
        };
        for entry in tasks.flatten() {
            let Ok(children) = std::fs::read_to_string(entry.path().join("children")) else {
                continue;
            };
            for child in children
                .split_ascii_whitespace()
                .filter_map(|s| s.parse::<u32>().ok())
            {
                if visited.len() >= 64 {
                    return Some(names);
                }
                if !visited.insert(child) {
                    continue;
                }
                if process_pgrp(child) != Some(leader) {
                    continue;
                }
                if let Some(name) = process_name(child)
                    && !names.contains(&name)
                {
                    names.push(name);
                }
                queue.push_back(child);
            }
        }
    }
    Some(names)
}

/// Return PID, name, and process-group names of the foreground process group on the PTY.
pub fn foreground_info(master: &OwnedFd) -> Option<ForegroundInfo> {
    let pgrp = termios::tcgetpgrp(master).ok()?;
    let pid = u32::try_from(pgrp.as_raw_pid()).ok().filter(|&p| p > 0)?;
    let name = process_name(pid)?;
    #[cfg(target_os = "linux")]
    let names = process_group_names(pid).unwrap_or_else(|| vec![name.clone()]);
    #[cfg(not(target_os = "linux"))]
    let names = vec![name.clone()];
    Some(ForegroundInfo { pid, name, names })
}

/// Return the name of the foreground process group leader on the PTY, if available.
pub fn foreground_process(master: &OwnedFd) -> Option<String> {
    foreground_info(master).map(|info| info.name)
}

/// Return the current working directory of `pid`, if readable.
pub fn process_cwd(pid: u32) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }
    #[cfg(target_os = "macos")]
    {
        let mut info = MaybeUninit::<libc::proc_vnodepathinfo>::zeroed();
        let size = i32::try_from(std::mem::size_of::<libc::proc_vnodepathinfo>()).ok()?;
        let written = unsafe {
            libc::proc_pidinfo(
                i32::try_from(pid).ok()?,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        if written != size {
            return None;
        }
        let info = unsafe { info.assume_init() };
        let path: Vec<u8> = info
            .pvi_cdir
            .vip_path
            .iter()
            .flatten()
            .map(|&c| c.cast_unsigned())
            .take_while(|&b| b != 0)
            .collect();
        (!path.is_empty()).then(|| PathBuf::from(OsStr::from_bytes(&path)))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = pid;
        None
    }
}

/// Non-blocking wait on `pid`.
pub fn try_wait(pid: Pid) -> io::Result<Option<ExitStatus>> {
    match rustix::process::waitpid(Some(pid), WaitOptions::NOHANG) {
        Ok(Some((_, status))) => {
            if let Some(code) = status.exit_status() {
                Ok(Some(ExitStatus::code(code)))
            } else if let Some(sig) = status.terminating_signal() {
                Ok(Some(ExitStatus::signal(sig)))
            } else {
                Ok(Some(ExitStatus::code(-1)))
            }
        }
        Ok(None) => Ok(None),
        Err(err) if err == rustix::io::Errno::CHILD => Ok(Some(ExitStatus::code(-1))),
        Err(err) => Err(err.into()),
    }
}

/// Send a signal to the child's process group (falling back to the child PID).
pub fn kill_process_group(pid: Pid, signal: i32) -> io::Result<()> {
    let sig = Signal::from_named_raw(signal).unwrap_or(Signal::TERM);
    match rustix::process::kill_process_group(pid, sig) {
        Ok(()) => Ok(()),
        Err(_) => rustix::process::kill_process(pid, sig).map_err(Into::into),
    }
}

/// Spawn a detached background process (`tyttyy __holder`) with a ready pipe.
/// Returns `Ok(())` once the child writes `"ok\n"` to the ready pipe.
pub fn spawn_detached_holder(exe: &Path, args: &[String], stderr_log: &Path) -> io::Result<()> {
    spawn_detached_holder_with_fds(exe, args, stderr_log, &[])
}

/// Like [`spawn_detached_holder`], keeping each descriptor in `inherit_fds` open across exec.
pub fn spawn_detached_holder_with_fds(
    exe: &Path,
    args: &[String],
    stderr_log: &Path,
    inherit_fds: &[RawFd],
) -> io::Result<()> {
    let (read_fd, write_fd) = rustix::pipe::pipe()?;
    rustix::io::fcntl_setfd(&read_fd, FdFlags::CLOEXEC)?;
    // `write_fd` stays inheritable across exec so the holder can report readiness.
    let log_file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(stderr_log)?;
    let log_fd = log_file.as_raw_fd();

    for &fd in inherit_fds {
        // SAFETY: caller owns `fd` for the duration of this spawn call.
        let borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
        let flags = rustix::io::fcntl_getfd(borrowed)?;
        rustix::io::fcntl_setfd(borrowed, flags & !FdFlags::CLOEXEC)?;
    }

    let mut all_args = Vec::with_capacity(args.len() + 3);
    if let Some((first, rest)) = args.split_first() {
        all_args.push(first.clone());
        all_args.push("--ready-fd".to_owned());
        all_args.push(write_fd.as_raw_fd().to_string());
        all_args.extend(rest.iter().cloned());
    } else {
        all_args.push("--ready-fd".to_owned());
        all_args.push(write_fd.as_raw_fd().to_string());
    }

    let exe_c = cstr(exe.as_os_str())?;
    let mut argv_c = Vec::with_capacity(all_args.len() + 1);
    argv_c.push(exe_c.clone());
    for a in &all_args {
        argv_c.push(cstr(OsStr::new(a))?);
    }
    let mut argv_ptrs: Vec<*mut libc::c_char> =
        argv_c.iter().map(|s| s.as_ptr().cast_mut()).collect();
    argv_ptrs.push(ptr::null_mut());

    let env_c = current_env_cstrings();
    let mut env_ptrs: Vec<*mut libc::c_char> =
        env_c.iter().map(|s| s.as_ptr().cast_mut()).collect();
    env_ptrs.push(ptr::null_mut());

    let mut attrs: MaybeUninit<libc::posix_spawnattr_t> = MaybeUninit::uninit();
    let mut actions: MaybeUninit<libc::posix_spawn_file_actions_t> = MaybeUninit::uninit();
    unsafe {
        let rc = libc::posix_spawnattr_init(attrs.as_mut_ptr());
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }
        let mut attrs = attrs.assume_init();
        let rc = libc::posix_spawn_file_actions_init(actions.as_mut_ptr());
        if rc != 0 {
            libc::posix_spawnattr_destroy(&mut attrs);
            return Err(io::Error::from_raw_os_error(rc));
        }
        let mut actions = actions.assume_init();

        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let mut flags: libc::c_short = 0;
        #[cfg(target_os = "linux")]
        {
            flags |= libc::POSIX_SPAWN_SETSID as libc::c_short;
        }
        #[cfg(target_os = "macos")]
        {
            // <spawn.h> has it and the libc crate does not.
            const POSIX_SPAWN_SETSID: libc::c_short = 0x0400;
            flags |= POSIX_SPAWN_SETSID;
        }
        libc::posix_spawnattr_setflags(&mut attrs, flags);

        let devnull = CString::new("/dev/null").unwrap();
        libc::posix_spawn_file_actions_addopen(
            &mut actions,
            0,
            devnull.as_ptr(),
            libc::O_RDONLY,
            0,
        );
        libc::posix_spawn_file_actions_adddup2(&mut actions, log_fd, 1);
        libc::posix_spawn_file_actions_adddup2(&mut actions, log_fd, 2);
        libc::posix_spawn_file_actions_addclose(&mut actions, read_fd.as_raw_fd());

        let mut pid: libc::pid_t = 0;
        let rc = libc::posix_spawn(
            &mut pid,
            exe_c.as_ptr(),
            &actions,
            &attrs,
            argv_ptrs.as_ptr(),
            env_ptrs.as_ptr(),
        );
        libc::posix_spawn_file_actions_destroy(&mut actions);
        libc::posix_spawnattr_destroy(&mut attrs);
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }
    }

    drop(write_fd);
    drop(log_file);

    // Wait for the holder to bind its socket and report readiness.
    let mut reader = io::BufReader::new(File::from(read_fd));
    let mut msg = String::new();
    io::BufRead::read_line(&mut reader, &mut msg)?;
    let trimmed = msg.trim();
    if trimmed == "ok" {
        Ok(())
    } else if trimmed.is_empty() {
        Err(io::Error::other(format!(
            "holder exited before reporting ready (see {})",
            stderr_log.display()
        )))
    } else {
        Err(io::Error::other(trimmed.to_owned()))
    }
}

/// Write readiness status to the inherited ready fd and close it.
pub fn notify_ready(ready_fd: RawFd, msg: &str) {
    let mut f = unsafe { File::from_raw_fd(ready_fd) };
    let _ = io::Write::write_all(&mut f, format!("{msg}\n").as_bytes());
    let _ = io::Write::flush(&mut f);
}

/// Helper to create a wake pipe `(read, write)` with `CLOEXEC` and `NONBLOCK`.
pub fn wake_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    let (r, w) = rustix::pipe::pipe()?;
    rustix::io::fcntl_setfd(&r, FdFlags::CLOEXEC)?;
    rustix::io::fcntl_setfd(&w, FdFlags::CLOEXEC)?;
    set_nonblocking(&r)?;
    set_nonblocking(&w)?;
    Ok((r, w))
}

pub fn ring_wake(fd: &OwnedFd) {
    let _ = rustix::io::write(fd, &[1u8]);
}

pub fn drain_wake(fd: &OwnedFd) {
    let mut buf = [0u8; 64];
    while let Ok(n) = rustix::io::read(fd, &mut buf) {
        if n == 0 {
            break;
        }
    }
}

fn open_master() -> io::Result<OwnedFd> {
    #[cfg(target_os = "linux")]
    let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY;
    Ok(rustix::pty::openpt(flags)?)
}

struct ResolvedCommand {
    program: String,
    argv0: String,
    args: Vec<String>,
}

fn resolve_command(command: &[String], env: &[(String, String)]) -> ResolvedCommand {
    if let Some((prog, rest)) = command.split_first() {
        return ResolvedCommand {
            program: prog.clone(),
            argv0: prog.clone(),
            args: rest.to_vec(),
        };
    }
    let shell = env
        .iter()
        .find(|(k, _)| k == "SHELL")
        .map(|(_, v)| v.clone())
        .or_else(|| std::env::var("SHELL").ok())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(passwd_shell);
    let base = Path::new(&shell)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "sh".to_owned());
    ResolvedCommand {
        program: shell,
        argv0: format!("-{base}"),
        args: Vec::new(),
    }
}

fn passwd_shell() -> String {
    if let Ok(passwd) = std::fs::read_to_string("/etc/passwd") {
        let uid = rustix::process::geteuid().as_raw().to_string();
        for line in passwd.lines() {
            let parts: Vec<&str> = line.split(':').collect();
            if parts.len() >= 7 && parts[2] == uid && !parts[6].is_empty() {
                return parts[6].to_owned();
            }
        }
    }
    "/bin/sh".to_owned()
}

fn spawn_child(
    cmd: &ResolvedCommand,
    cwd: Option<&str>,
    env: &[(String, String)],
    slave_path: &CStr,
) -> io::Result<Pid> {
    let prog_c = cstr(OsStr::new(&cmd.program))?;
    let argv0_c = cstr(OsStr::new(&cmd.argv0))?;
    let mut argv_c = Vec::with_capacity(cmd.args.len() + 1);
    argv_c.push(argv0_c);
    for a in &cmd.args {
        argv_c.push(cstr(OsStr::new(a))?);
    }
    let mut argv_ptrs: Vec<*mut libc::c_char> =
        argv_c.iter().map(|s| s.as_ptr().cast_mut()).collect();
    argv_ptrs.push(ptr::null_mut());

    let env_c = build_env_cstrings(env);
    let mut env_ptrs: Vec<*mut libc::c_char> =
        env_c.iter().map(|s| s.as_ptr().cast_mut()).collect();
    env_ptrs.push(ptr::null_mut());

    let cwd_c = match cwd {
        Some(dir) if !dir.is_empty() => Some(cstr(OsStr::new(dir))?),
        _ => None,
    };

    #[cfg(target_os = "linux")]
    unsafe {
        let mut attrs: MaybeUninit<libc::posix_spawnattr_t> = MaybeUninit::uninit();
        let mut actions: MaybeUninit<libc::posix_spawn_file_actions_t> = MaybeUninit::uninit();
        let rc = libc::posix_spawnattr_init(attrs.as_mut_ptr());
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }
        let mut attrs = attrs.assume_init();
        let rc = libc::posix_spawn_file_actions_init(actions.as_mut_ptr());
        if rc != 0 {
            libc::posix_spawnattr_destroy(&mut attrs);
            return Err(io::Error::from_raw_os_error(rc));
        }
        let mut actions = actions.assume_init();

        let mut sigmask: MaybeUninit<libc::sigset_t> = MaybeUninit::uninit();
        libc::sigemptyset(sigmask.as_mut_ptr());
        let sigmask = sigmask.assume_init();
        let mut sigdefault: MaybeUninit<libc::sigset_t> = MaybeUninit::uninit();
        libc::sigemptyset(sigdefault.as_mut_ptr());
        for sig in [
            libc::SIGHUP,
            libc::SIGINT,
            libc::SIGQUIT,
            libc::SIGPIPE,
            libc::SIGTERM,
            libc::SIGTSTP,
            libc::SIGTTIN,
            libc::SIGTTOU,
        ] {
            libc::sigaddset(sigdefault.as_mut_ptr(), sig);
        }
        let sigdefault = sigdefault.assume_init();

        libc::posix_spawnattr_setsigmask(&mut attrs, &sigmask);
        libc::posix_spawnattr_setsigdefault(&mut attrs, &sigdefault);
        libc::posix_spawnattr_setflags(
            &mut attrs,
            libc::POSIX_SPAWN_SETSID
                | libc::POSIX_SPAWN_SETSIGDEF as libc::c_short
                | libc::POSIX_SPAWN_SETSIGMASK as libc::c_short,
        );
        libc::posix_spawn_file_actions_addopen(
            &mut actions,
            0,
            slave_path.as_ptr(),
            libc::O_RDWR,
            0,
        );
        libc::posix_spawn_file_actions_adddup2(&mut actions, 0, 1);
        libc::posix_spawn_file_actions_adddup2(&mut actions, 0, 2);
        if let Some(dir) = &cwd_c {
            libc::posix_spawn_file_actions_addchdir_np(&mut actions, dir.as_ptr());
        }

        let mut pid: libc::pid_t = 0;
        let rc = libc::posix_spawnp(
            &mut pid,
            prog_c.as_ptr(),
            &actions,
            &attrs,
            argv_ptrs.as_ptr(),
            env_ptrs.as_ptr(),
        );
        libc::posix_spawn_file_actions_destroy(&mut actions);
        libc::posix_spawnattr_destroy(&mut attrs);
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }
        Pid::from_raw(pid).ok_or_else(|| io::Error::other("invalid child pid"))
    }

    #[cfg(not(target_os = "linux"))]
    unsafe {
        // On macOS, a dedicated holder process has no AppKit/CoreFoundation threads before
        // spawning its child, so fork+setsid+TIOCSCTTY is safe and avoids an extra helper.
        let pid = libc::fork();
        if pid < 0 {
            return Err(io::Error::last_os_error());
        }
        if pid == 0 {
            libc::setsid();
            for sig in [
                libc::SIGHUP,
                libc::SIGINT,
                libc::SIGQUIT,
                libc::SIGPIPE,
                libc::SIGTERM,
            ] {
                libc::signal(sig, libc::SIG_DFL);
            }
            let fd = libc::open(slave_path.as_ptr(), libc::O_RDWR);
            if fd < 0 {
                libc::_exit(126);
            }
            libc::ioctl(fd, libc::TIOCSCTTY as libc::c_ulong, 0);
            libc::dup2(fd, 0);
            libc::dup2(fd, 1);
            libc::dup2(fd, 2);
            if fd > 2 {
                libc::close(fd);
            }
            if let Some(dir) = &cwd_c
                && libc::chdir(dir.as_ptr()) != 0
            {
                libc::_exit(126);
            }
            #[cfg(not(target_vendor = "apple"))]
            libc::execvpe(prog_c.as_ptr(), argv_ptrs.as_ptr(), env_ptrs.as_ptr());
            #[cfg(target_vendor = "apple")]
            {
                *libc::_NSGetEnviron() = env_ptrs.as_ptr().cast_mut();
                libc::execvp(prog_c.as_ptr(), argv_ptrs.as_ptr().cast());
            }
            libc::_exit(127);
        }
        Pid::from_raw(pid).ok_or_else(|| io::Error::other("invalid child pid"))
    }
}

fn cstr(s: &OsStr) -> io::Result<CString> {
    CString::new(s.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "interior NUL byte"))
}

fn current_env_cstrings() -> Vec<CString> {
    std::env::vars_os()
        .filter_map(|(k, v)| {
            let mut buf = Vec::with_capacity(k.len() + 1 + v.len());
            buf.extend_from_slice(k.as_bytes());
            buf.push(b'=');
            buf.extend_from_slice(v.as_bytes());
            CString::new(buf).ok()
        })
        .collect()
}

fn build_env_cstrings(overrides: &[(String, String)]) -> Vec<CString> {
    let mut map: std::collections::BTreeMap<Vec<u8>, Vec<u8>> = std::collections::BTreeMap::new();
    for (k, v) in std::env::vars_os() {
        map.insert(k.as_bytes().to_vec(), v.as_bytes().to_vec());
    }
    for (k, v) in overrides {
        map.insert(k.as_bytes().to_vec(), v.as_bytes().to_vec());
    }
    map.entry(b"TERM".to_vec())
        .or_insert_with(|| b"xterm-256color".to_vec());
    map.into_iter()
        .filter_map(|(k, v)| {
            let mut buf = Vec::with_capacity(k.len() + 1 + v.len());
            buf.extend_from_slice(&k);
            buf.push(b'=');
            buf.extend_from_slice(&v);
            CString::new(buf).ok()
        })
        .collect()
}
